//! Whether a reviewer's note on a `resolved_findings` entry says its finding is
//! still open. Each clause is read for what it states of the finding: open now
//! (`is unresolved`, `still open`, `partially fixed`, `not yet fixed`), open once
//! (`reopened`, `didn't fix it`) or fixed. A statement marked past (`previously`,
//! `was`, `had been` before it, `until` or `before` after it) is open once. A note
//! says open when it states the finding open now, or open once with no fix after.

/// Characters that end a clause; each clause is read on its own.
const CLAUSE_ENDS: [char; 9] = [';', '.', ',', '!', '?', ':', '\n', '(', ')'];

/// A short clause starting with one of these states the finding open now: `Open`, `pending review`.
const STATUSES: [&[&str]; 12] = [
    &["open"],
    &["unresolved"],
    &["unfixed"],
    &["partial"],
    &["pending"],
    &["deferred"],
    &["todo"],
    &["wip"],
    &["blocked"],
    &["outstanding"],
    &["in", "progress"],
    &["not", "yet"],
];

/// The most words a status clause has, so `partial writes are retried` is no status.
const STATUS_CLAUSE_WORDS: usize = 3;

/// Before an [`OPEN_STATES`] word, these state the finding open now: `is unresolved`, `stays open`.
const PREDICATES: [&str; 9] = [
    "is", "are", "still", "remains", "remain", "stays", "stay", "left", "keeps",
];

const OPEN_STATES: [&str; 11] = [
    "open",
    "unresolved",
    "unfixed",
    "reopened",
    "partial",
    "pending",
    "outstanding",
    "broken",
    "failing",
    "fails",
    "reproduces",
];

/// Before a fix word or an [`OPEN_STATES`] word, these state the fix incomplete.
const PARTLY: [&str; 8] = [
    "partially",
    "partly",
    "half",
    "mostly",
    "largely",
    "almost",
    "nearly",
    "somewhat",
];

/// Before a fix word, past any [`FILLERS`], these and the [`MODALS`] state the
/// finding open now: `not yet fixed`, `hasn't been resolved`. Apostrophes are dropped.
const NEGATIONS: [&str; 12] = [
    "not", "never", "isnt", "hasnt", "havent", "doesnt", "dont", "arent", "cannot", "cant", "wont",
    "nor",
];

/// A fix these come before is yet to be made: `will be fixed`, `needs a fix`.
const MODALS: [&str; 7] = [
    "will", "should", "must", "needs", "need", "awaiting", "awaits",
];

/// Before a fix word, these state a fix that did not take: `didn't fix it in c2`.
const NOT_THEN: [&str; 5] = ["wasnt", "werent", "didnt", "hadnt", "couldnt"];

/// Words a negation may stand apart from its fix word by: `not yet been fully fixed`.
const FILLERS: [&str; 15] = [
    "yet",
    "been",
    "be",
    "being",
    "to",
    "a",
    "an",
    "fully",
    "really",
    "actually",
    "properly",
    "completely",
    "entirely",
    "quite",
    "truly",
];

/// What a negation, modal or qualifier may come before: `not fixed`, `needs a fix`.
const FIX_WORDS: [&str; 10] = [
    "fixed",
    "fix",
    "fixes",
    "resolved",
    "resolve",
    "resolves",
    "addressed",
    "address",
    "addresses",
    "solved",
];

/// The fix words that state a fix was made: `fixed`, `c3 resolves it`. A noun
/// such as `the fix` states nothing of whether it held.
const FIXED: [&str; 8] = [
    "fixed",
    "fixes",
    "resolved",
    "resolves",
    "addressed",
    "addresses",
    "solved",
    "solves",
];

/// Words stating the finding came back after a fix, which a later fix settles.
const REOPENINGS: [&str; 3] = ["reopened", "reverted", "regressed"];

/// Nouns naming a fix: `the fix failed`, `the patch doesn't work`.
const FIX_NOUNS: [&str; 4] = ["fix", "fixes", "patch", "workaround"];

/// Words between a fix noun and what it did: `the fix attempt has failed`.
const FIX_LINKS: [&str; 13] = [
    "attempt", "attempts", "has", "have", "had", "was", "were", "is", "are", "also", "itself",
    "does", "did",
];

/// After a fix noun, these state it does not hold now: `the fix fails`, `is incomplete`.
const FAILS_NOW: [&str; 6] = [
    "fails",
    "breaks",
    "regresses",
    "incomplete",
    "insufficient",
    "ineffective",
];

/// After a fix noun, these state it did not hold: `the fix failed`.
const FAILED_THEN: [&str; 2] = ["failed", "broke"];

/// After a fix noun and a negation, these state it does not hold: `the fix doesn't work`.
const HOLDS: [&str; 9] = [
    "work",
    "works",
    "hold",
    "holds",
    "help",
    "helps",
    "enough",
    "sufficient",
    "complete",
];

/// Words before a statement that mark it past: `previously reopened`, `was unresolved`.
const PAST: [&str; 9] = [
    "previously",
    "formerly",
    "originally",
    "initially",
    "earlier",
    "once",
    "was",
    "were",
    "had",
];

/// Words after a statement that mark it past: `unresolved until c3`.
const UNTIL: [&str; 2] = ["until", "before"];

/// What a run of words states of the finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    OpenNow,
    /// Open at some point, which a fix stated after it settles.
    OpenOnce,
    Fixed,
}

/// Whether `note` says the finding is not fixed.
pub(super) fn says_open(note: &str) -> bool {
    let mut open_once = false;
    for said in statements(note) {
        match said {
            Said::OpenNow => return true,
            Said::OpenOnce => open_once = true,
            Said::Fixed => open_once = false,
        }
    }
    open_once
}

/// What each clause of `note` states, in order.
fn statements(note: &str) -> Vec<Said> {
    let lowered = note.to_lowercase().replace(['\'', '\u{2019}'], "");
    let mut said = Vec::new();
    for clause in lowered.split(CLAUSE_ENDS) {
        let words: Vec<&str> = clause
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        read_clause(&words, &mut said);
    }
    said
}

fn read_clause(words: &[&str], said: &mut Vec<Said>) {
    assert!(
        words
            .iter()
            .all(|word| word.chars().all(char::is_alphanumeric)),
        "a clause is split into words"
    );
    assert!(
        words
            .iter()
            .all(|word| !word.chars().any(char::is_uppercase)),
        "words are lowercased to match the lowercase tables"
    );
    let status = (words.len() <= STATUS_CLAUSE_WORDS)
        .then(|| STATUSES.iter().find(|status| words.starts_with(status)))
        .flatten();
    if let Some(status) = status {
        let until = words.get(status.len()).is_some_and(|w| UNTIL.contains(w));
        said.push(if until { Said::OpenOnce } else { Said::OpenNow });
        return;
    }
    let mut at = 0;
    while at < words.len() {
        let (stated, used) = statement_at(words, at);
        assert!(
            used >= 1 && at + used <= words.len(),
            "each step reads at least one word of the clause"
        );
        let past =
            past_before(&words[..at]) || words.get(at + used).is_some_and(|w| UNTIL.contains(w));
        said.extend(stated.map(|s| {
            if s == Said::OpenNow && past {
                Said::OpenOnce
            } else {
                s
            }
        }));
        at += used;
    }
}

/// What the words from `at` state, if anything, and how many words that reads.
fn statement_at(words: &[&str], at: usize) -> (Option<Said>, usize) {
    assert!(at < words.len(), "a statement starts inside its clause");
    let word = words[at];
    assert!(!word.is_empty(), "a clause holds no empty word");
    let next = words.get(at + 1).copied().unwrap_or_default();
    if word == "no" && next == "longer" {
        return (Some(Said::Fixed), 2);
    }
    if FIX_NOUNS.contains(&word)
        && let Some((said, used)) = failed_fix(&words[at + 1..])
    {
        return (Some(said), used + 1);
    }
    let negated = NEGATIONS.contains(&word) || MODALS.contains(&word) || NOT_THEN.contains(&word);
    if let Some(used) = negated.then(|| fix_after(&words[at + 1..])).flatten() {
        let then = NOT_THEN.contains(&word);
        return (
            Some(if then { Said::OpenOnce } else { Said::OpenNow }),
            used + 1,
        );
    }
    let partly = FIX_WORDS.contains(&next) || OPEN_STATES.contains(&next);
    if (PARTLY.contains(&word) && partly)
        || (PREDICATES.contains(&word) && OPEN_STATES.contains(&next))
    {
        return (Some(Said::OpenNow), 2);
    }
    if REOPENINGS.contains(&word) {
        return (Some(Said::OpenOnce), 1);
    }
    if word == "re" && next == "opened" {
        return (Some(Said::OpenOnce), 2);
    }
    let fixed = FIXED.contains(&word);
    (fixed.then_some(Said::Fixed), 1)
}

/// What `rest`, the words after a fix noun, state of that fix when it did not
/// hold, and how many words that reads: `failed`, `is incomplete`, `doesn't work`.
fn failed_fix(rest: &[&str]) -> Option<(Said, usize)> {
    let at = rest.iter().position(|word| !FIX_LINKS.contains(word))?;
    let (links, word) = (&rest[..at], rest[at]);
    assert!(links.iter().all(|link| FIX_LINKS.contains(link)));
    let past = NOT_THEN.contains(&word)
        || links
            .iter()
            .any(|link| PAST.contains(link) || *link == "did");
    let said = if past { Said::OpenOnce } else { Said::OpenNow };
    if FAILS_NOW.contains(&word) {
        return Some((said, at + 1));
    }
    if FAILED_THEN.contains(&word) {
        return Some((Said::OpenOnce, at + 1));
    }
    let negated = NEGATIONS.contains(&word) || NOT_THEN.contains(&word);
    if !negated || !rest.get(at + 1).is_some_and(|next| HOLDS.contains(next)) {
        return None;
    }
    assert!(
        at + 2 <= rest.len(),
        "the negation and what does not hold are read"
    );
    Some((said, at + 2))
}

/// How many words of `rest`, the words after a negation, reach a fix word past any [`FILLERS`].
fn fix_after(rest: &[&str]) -> Option<usize> {
    let at = rest.iter().position(|word| !FILLERS.contains(word))?;
    FIX_WORDS.contains(&rest[at]).then_some(at + 1)
}

/// Whether the words `before` a statement mark it past: `was`, `previously`, `had been`.
fn past_before(before: &[&str]) -> bool {
    match before {
        [.., marker, "been"] | [.., marker] => PAST.contains(marker),
        [] => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_saying_the_finding_is_open_are_read_as_open() {
        for note in [
            "open",
            "Still-Open",
            "not_fixed",
            "not fixed yet; still open",
            "The finding is unresolved",
            "It is still unresolved.",
            "Unresolved (pending review)",
            "remains partially open",
            "Mostly fixed; one path left",
            "Partially fixed: the lock is still held on one path",
            "hasn't been resolved",
            "has not yet been fully addressed",
            "doesn't fix the race",
            "won't fix",
            "will be fixed in a follow-up",
            "The guard was added, but the panic still reproduces.",
            "in progress",
            "Pending",
            "Fixed? Not yet.",
            "Still open on Windows; fixed on Linux",
            "The finding stays open",
            "It stays unresolved",
            "Fixed, but the fix is incomplete",
            "the fix does not work",
            "The patch doesn't hold under load",
        ] {
            assert!(says_open(note), "{note}");
        }
    }

    /// A reopening, or a fix that did not take, is history once a fix is stated after it.
    #[test]
    fn a_reopening_is_open_unless_a_fix_follows_it() {
        for open in [
            "Reopened",
            "re-opened after c3",
            "Remains reopened",
            "Fixed in c3, then reopened in c4",
            "has been reopened",
            "Previously reopened",
            "didn't fix the race",
            "Reopened; fix failed",
            "Reopened, and the fix didn't work",
            "Fixed in c3, reverted in c4",
            "Fixed, then regressed",
        ] {
            assert!(says_open(open), "{open}");
        }
        for fixed in [
            "Previously reopened, but fixed in c3",
            "Reopened in c2, fixed in c3",
            "had been reopened; c4 resolves it",
            "was unresolved until c3; fixed",
            "Unresolved before c3, now fixed",
            "was partially fixed in c2; fully fixed in c3",
            "didn't fix it in c2; c3 fixes it",
            "The first fix failed; c3 fixes it",
            "the fix was incomplete; fixed in c4",
            "Regressed in c2, resolved in c3",
        ] {
            assert!(!says_open(fixed), "{fixed}");
        }
    }

    #[test]
    fn notes_confirming_the_fix_are_not_read_as_open() {
        for note in [
            "fixed",
            "resolved in c3",
            "null check added",
            "The panic can't happen now; fixed.",
            "no longer reproduces",
            "no longer open",
            "not only fixed but covered by a test",
            "Fixed: the lock is not held across the await",
            "Fixed the unresolved import",
            "Fixed in the fix commit",
            "the fix adds a guard; c3 also fixes the race",
            "partial writes are now retried",
            "the file is opened once",
            "",
        ] {
            assert!(!says_open(note), "{note}");
        }
    }
}
