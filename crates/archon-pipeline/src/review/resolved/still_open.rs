//! Whether a reviewer's note on a `resolved_findings` entry says its finding is
//! still open: a status such as `open`, a phrase such as `still open` or
//! `partially fixed`, or a negated fix such as `not fixed yet` or `hasn't been resolved`.

/// Characters that end a clause; each clause is read on its own.
const CLAUSE_ENDS: [char; 9] = [';', '.', ',', '!', '?', ':', '\n', '(', ')'];

/// A clause that is only one of these says the finding is not fixed.
const OPEN_STATUSES: [&str; 13] = [
    "open",
    "reopened",
    "unresolved",
    "unfixed",
    "partial",
    "pending",
    "deferred",
    "todo",
    "wip",
    "in progress",
    "blocked",
    "outstanding",
    "not yet",
];

/// Words that, before an [`OPEN_STATES`] word, say the finding persists.
const STILL: [&str; 6] = ["still", "remains", "remain", "left", "stays", "stay"];

const OPEN_STATES: [&str; 8] = [
    "open",
    "unresolved",
    "unfixed",
    "broken",
    "failing",
    "fails",
    "outstanding",
    "reproduces",
];

/// Words that, before a [`FIX_WORDS`] word, say the fix is incomplete.
const PARTLY: [&str; 3] = ["partially", "partly", "half"];

/// Negations, their apostrophes dropped; `no` is left out so `no longer` reads as fixed.
const NEGATIONS: [&str; 15] = [
    "not", "never", "isnt", "wasnt", "hasnt", "havent", "hadnt", "doesnt", "didnt", "arent",
    "werent", "cannot", "cant", "wont", "nor",
];

/// Words a negation may stand apart from its fix word by, as in `not yet been fully fixed`.
const FILLERS: [&str; 12] = [
    "yet",
    "been",
    "be",
    "being",
    "fully",
    "really",
    "actually",
    "properly",
    "completely",
    "entirely",
    "quite",
    "truly",
];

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

/// Whether `note` says, in any of its clauses, that the finding is not fixed.
pub(super) fn says_open(note: &str) -> bool {
    let lowered = note.to_lowercase().replace(['\'', '\u{2019}'], "");
    lowered.split(CLAUSE_ENDS).any(|clause| {
        let words: Vec<&str> = clause
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        clause_says_open(&words)
    })
}

fn clause_says_open(words: &[&str]) -> bool {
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
    if OPEN_STATUSES.contains(&words.join(" ").as_str()) {
        return true;
    }
    words.iter().enumerate().any(|(at, word)| {
        let next = words.get(at + 1).copied().unwrap_or_default();
        let reopened = *word == "reopened" || (*word == "re" && next == "opened");
        let persists = STILL.contains(word) && OPEN_STATES.contains(&next);
        let partly = PARTLY.contains(word) && FIX_WORDS.contains(&next);
        let negated = NEGATIONS.contains(word) && negates_fix(&words[at + 1..]);
        reopened || persists || partly || negated
    })
}

/// Whether `rest`, the words after a negation, starts with a fix word past any [`FILLERS`].
fn negates_fix(rest: &[&str]) -> bool {
    rest.iter()
        .find(|word| !FILLERS.contains(word))
        .is_some_and(|word| FIX_WORDS.contains(word))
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
            "Partially fixed: the lock is still held on one path",
            "hasn't been resolved",
            "has not yet been fully addressed",
            "doesn't fix the race",
            "won't fix",
            "The guard was added, but the panic still reproduces.",
            "re-opened after c3",
            "in progress",
            "Pending",
            "Fixed? Not yet.",
        ] {
            assert!(says_open(note), "{note}");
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
            "not only fixed but covered by a test",
            "Fixed: the lock is not held across the await",
            "the file is opened once",
            "",
        ] {
            assert!(!says_open(note), "{note}");
        }
    }
}
