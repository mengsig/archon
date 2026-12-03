//! Prose after a pass that reports a problem the pass would deny:
//! `Changes needed in X`, `Issues found: …`, `Still broken on Y`.

use crate::run::{BlockerMentions, DENIES};

const PROBLEMS: [&str; 10] = [
    "issue", "issues", "problem", "problems", "bug", "bugs", "error", "errors", "defect", "defects",
];
const CHANGES: [&str; 8] = [
    "change",
    "changes",
    "fix",
    "fixes",
    "work",
    "rework",
    "revisions",
    "edits",
];
/// Reports a finding; `noted` is left out so `non-blocking issues noted` stays a pass.
const FOUND: [&str; 4] = ["found", "detected", "identified", "discovered"];
const REMAIN: [&str; 7] = [
    "remain",
    "remains",
    "remaining",
    "persist",
    "persists",
    "exist",
    "exists",
];
/// Where a problem may also linger (`Bug still present`) that a change may not.
const LINGER: [&str; 4] = ["open", "present", "there", "unfixed"];
const NEEDED: [&str; 2] = ["needed", "necessary"];
const STILL: [&str; 4] = ["still", "remain", "remains", "remaining"];
const BROKEN: [&str; 10] = [
    "broken", "failing", "failed", "fails", "crashing", "crashes", "hangs", "panics", "hanging",
    "wrong",
];
const CHECKS: [&str; 8] = [
    "test", "tests", "check", "checks", "ci", "build", "lint", "suite",
];
const RED: [&str; 2] = ["red", "broken"];

/// Words that may open or modify a noun phrase (`Two new issues`, `Further work`).
const MODIFIERS: [&str; 31] = [
    "a",
    "an",
    "some",
    "several",
    "few",
    "many",
    "multiple",
    "more",
    "further",
    "additional",
    "new",
    "other",
    "minor",
    "major",
    "serious",
    "real",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "needed",
    "blocking",
    "critical",
    "remaining",
    "open",
    "known",
    "outstanding",
];
/// Words that make a noun after them refer to something already said or fixed.
const REFERENTIAL: [&str; 17] = [
    "the", "this", "that", "these", "those", "its", "their", "which", "of", "in", "from", "by",
    "with", "to", "fix", "fixes", "fixed",
];
/// Other nouns a denial may list beside [`PROBLEMS`] (`no blockers or issues`).
const LISTED: [&str; 5] = [
    "blocker",
    "blockers",
    "regression",
    "regressions",
    "findings",
];
/// Words that join the nouns of a denial (`none of the`, `without any`, `issues or bugs`).
const LINKS: [&str; 8] = ["or", "nor", "any", "of", "the", "those", "these", "all"];
/// Words that, opening a noun phrase, list what is left (`Remaining issues: …`).
const LISTING: [&str; 4] = ["remaining", "open", "known", "outstanding"];
/// Words allowed between a noun and the verb that reports it.
const FILLERS: [&str; 18] = [
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "have",
    "has",
    "also",
    "still",
    "currently",
    "now",
    "will",
    "would",
    "should",
    "may",
    "might",
    "could",
];
const MAX_FILLERS: usize = 3;
/// A report followed by one of these (`Issues found: none`) reports nothing.
const ZERO: [&str; 5] = ["none", "zero", "0", "nil", "nothing"];
/// A report directly followed by one of these (`issues found and fixed`) is closed.
const CLOSED: [&str; 5] = ["fixed", "resolved", "addressed", "corrected", "handled"];

/// Whether `explanation` reports changes needed, issues found or remaining, or
/// something still broken, unless denied before it or zeroed after (or on `next_line`).
pub(crate) fn reports_problem(
    explanation: &str,
    next_line: &str,
    mentions: BlockerMentions,
) -> bool {
    let tokens = |text: &str| -> Vec<(Vec<Vec<String>>, bool)> {
        text.split_inclusive(['.', ';', ':', '!', '?', '—', '–', '(', ')', '\n'])
            .map(|sentence| {
                (
                    sentence.split(',').map(words_of).collect::<Vec<_>>(),
                    sentence.ends_with(':'),
                )
            })
            .filter(|(clauses, _)| clauses.iter().any(|clause| !clause.is_empty()))
            .collect()
    };
    let sentences = tokens(explanation);
    let peek: Vec<String> = tokens(next_line)
        .into_iter()
        .flat_map(|(clauses, _)| clauses)
        .next()
        .unwrap_or_default();
    if sentences.is_empty() {
        return false;
    }
    let mut clauses: Vec<(&[String], bool, bool)> = Vec::new();
    for (sentence, introduces_count) in &sentences {
        let mut denying = false;
        for (index, clause) in sentence.iter().enumerate() {
            clauses.push((
                clause,
                denying,
                *introduces_count && index + 1 == sentence.len(),
            ));
            denying = denied_before(&as_strs(clause), denying);
        }
    }
    let evaluated = clauses.len();
    clauses.push((&peek, false, false));
    (0..evaluated).any(|at| {
        let (clause, carried, introduces_count) = clauses[at];
        let words = as_strs(clause);
        let Some(report) = clause_report(&words, carried, mentions) else {
            return false;
        };
        let end = report.end;
        let next = as_strs(clauses[at + 1].0);
        let after = if end < words.len() {
            &words[end..]
        } else if !report.blocker || introduces_count {
            &next[..]
        } else {
            &[]
        };
        !report.zeroed(after) && !closed(&words[end..])
    })
}

fn words_of(clause: &str) -> Vec<String> {
    clause
        .to_lowercase()
        .replace("n/a", "none")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

fn as_strs(words: &[String]) -> Vec<&str> {
    words.iter().map(String::as_str).collect()
}

struct ClauseReport {
    end: usize,
    blocker: bool,
}

impl ClauseReport {
    fn zeroed(&self, after: &[&str]) -> bool {
        let Some((count, rest)) = after.split_first() else {
            return false;
        };
        if !(ZERO.contains(count) || DENIES.contains(count))
            || rest.iter().any(|w| CLOSED.contains(w))
        {
            return false;
        }
        if !self.blocker || rest.is_empty() {
            return true;
        }
        let qualifiers = rest
            .iter()
            .take_while(|w| ["of", "the", "open", "remaining"].contains(w))
            .count();
        let predicate = match &rest[qualifiers..] {
            ["blocker" | "blockers", predicate @ ..]
            | ["blocking", "finding" | "findings", predicate @ ..] => predicate,
            predicate if ZERO.contains(count) => predicate,
            _ => return false,
        };
        if predicate.is_empty() {
            return true;
        }
        let end = follows(predicate, &[&FOUND, &REMAIN, &LINGER]).unwrap_or(0);
        match &predicate[end..] {
            [] => true,
            [
                "in" | "on" | "at" | "within" | "across" | "during" | "for",
                scope @ ..,
            ] => {
                !scope.is_empty()
                    && !scope.split(|w| BREAKS.contains(w)).skip(1).any(|claim| {
                        claim
                            .iter()
                            .any(|w| REMAIN.contains(w) || LINGER.contains(w))
                    })
            }
            _ => false,
        }
    }
}

/// Whether the report is closed in its own words (`found and fixed`).
fn closed(after: &[&str]) -> bool {
    let skipped = after
        .iter()
        .take_while(|w| ["and", "then"].contains(w))
        .count();
    after.get(skipped).is_some_and(|w| CLOSED.contains(w))
}

/// Where in `words` the first report ends (just past its verb), if any.
fn clause_report(words: &[&str], carried: bool, mentions: BlockerMentions) -> Option<ClauseReport> {
    let lead = words.iter().take_while(|w| is_modifier(w)).count();
    let carried = carried && !words[..lead].iter().any(|w| counts(w));
    let first = words.get(lead).copied().unwrap_or_default();
    let rest = words.get(lead + 1..).unwrap_or_default();
    let listed = words[..lead].iter().any(|w| LISTING.contains(w));
    let problem = problem_at(words, lead, mentions);
    let opening = if problem && carried {
        None
    } else if problem && listed {
        Some(0)
    } else if problem {
        follows(rest, &[&FOUND, &REMAIN, &LINGER])
    } else if CHANGES.contains(&first) {
        follows(rest, &[&NEEDED, &REMAIN])
    } else {
        None
    };
    let report = opening
        .map(|end| ClauseReport {
            end: lead + 1 + end,
            blocker: problem && !PROBLEMS.contains(&first),
        })
        .or_else(|| (0..words.len()).find_map(|at| report_at(words, at, carried, mentions)));
    assert!(
        report.as_ref().is_none_or(|r| r.end <= words.len()),
        "a report ends in its clause"
    );
    report
}

/// The end of the report the word at `at` starts, if no denial directly precedes it.
fn report_at(
    words: &[&str],
    at: usize,
    carried: bool,
    mentions: BlockerMentions,
) -> Option<ClauseReport> {
    let word = words[at];
    let rest = &words[at + 1..];
    let problem = problem_at(words, at, mentions);
    let end = if problem {
        let found: &[&str] = if starts_phrase(&words[..at]) {
            &FOUND
        } else {
            &[]
        };
        follows(rest, &[found, &REMAIN, &LINGER]).or_else(|| {
            if PROBLEMS.contains(&word) {
                return None;
            }
            if stated_fix(rest) == Some(Fix::Proposed) {
                return Some(0);
            }
            let predicate = words[..at]
                .iter()
                .rev()
                .find(|w| !is_modifier(w) && !["the", "still", "currently", "now"].contains(w));
            let present =
                predicate.is_some_and(|w| ["is", "are"].contains(w) || REMAIN.contains(w));
            present.then_some(0)
        })
    } else if CHANGES.contains(&word) {
        follows(rest, &[&NEEDED, &REMAIN])
    } else if FOUND.contains(&word) {
        let lead = rest.iter().take_while(|w| is_modifier(w)).count();
        problem_at(words, at + 1 + lead, mentions).then_some(lead + 1)
    } else if STILL.contains(&word) {
        follows(rest, &[&BROKEN])
    } else if CHECKS.contains(&word) {
        follows(rest, &[&RED])
    } else {
        None
    }?;
    assert!(at + 1 + end <= words.len(), "a report ends in its clause");
    let carried = carried && problem && !words[..at].iter().any(|w| counts(w));
    let denied = denied_before(&words[..at], carried)
        || ((STILL.contains(&word) || CHECKS.contains(&word)) && subject_denied(&words[..at]));
    let noun = if FOUND.contains(&word) {
        words[at + end]
    } else {
        word
    };
    let blocker = (problem || FOUND.contains(&word)) && !PROBLEMS.contains(&noun);
    (!denied).then_some(ClauseReport {
        end: at + 1 + end,
        blocker,
    })
}

fn problem_at(words: &[&str], at: usize, mentions: BlockerMentions) -> bool {
    let Some(word) = words.get(at) else {
        return false;
    };
    let blocker = match *word {
        "blocker" | "blockers" => true,
        "finding" | "findings" => at > 0 && words[at - 1] == "blocking",
        _ => return PROBLEMS.contains(word),
    };
    if mentions != BlockerMentions::SettledDelta || !blocker {
        return false;
    }
    stated_fix(&words[at + 1..]) != Some(Fix::Completed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fix {
    Completed,
    Proposed,
}

fn stated_fix(words: &[&str]) -> Option<Fix> {
    let mut fix = Fix::Completed;
    for word in words {
        if CLOSED.contains(word) {
            return Some(fix);
        }
        match *word {
            "will" | "would" | "shall" | "should" | "may" | "might" | "can" | "could" => {
                fix = Fix::Proposed;
            }
            "is" | "are" | "was" | "were" | "be" | "been" | "have" | "has" | "had" | "all"
            | "both" | "each" | "already" | "also" | "currently" | "now" | "still" => {}
            _ => return None,
        }
    }
    None
}

/// Words that end a clause's denial: what follows them is a new claim.
const BREAKS: [&str; 8] = [
    "and", "but", "while", "yet", "though", "although", "however", "except",
];

/// A word that denies the problem after it.
fn denies(word: &str) -> bool {
    DENIES.contains(&word) || ["nothing", "without", "neither"].contains(&word)
}

/// Whether a denial leads the subject of a `still broken` or `tests red` (`none of the tests
/// are still broken`); a problem noun or a conjunction between them breaks it.
fn subject_denied(before: &[&str]) -> bool {
    for word in before.iter().rev() {
        if denies(word) {
            return true;
        }
        if PROBLEMS.contains(word) || LISTED.contains(word) || BREAKS.contains(word) {
            return false;
        }
    }
    false
}

/// Whether a noun after `before` opens its own phrase (`and bugs were found`),
/// not the object of an earlier verb (`fixes the bugs found`).
fn starts_phrase(before: &[&str]) -> bool {
    !before.iter().any(|w| REFERENTIAL.contains(w))
}

/// Whether the words before a report, past modifiers, fillers and a noun list,
/// deny it; with none left, `carried` from the clauses before.
fn denied_before(before: &[&str], carried: bool) -> bool {
    let skipped = |w: &&str| {
        is_modifier(w)
            || FILLERS.contains(w)
            || LINKS.contains(w)
            || PROBLEMS.contains(w)
            || LISTED.contains(w)
    };
    match before.iter().rev().find(|w| !skipped(w)) {
        Some(w) => denies(w),
        None => carried,
    }
}

/// Whether `word` counts or qualifies a noun (`3 bugs`): a new claim, not a list item.
fn counts(word: &str) -> bool {
    is_modifier(word) && word != "blocking" && word != "critical"
}

fn is_modifier(word: &str) -> bool {
    MODIFIERS.contains(&word) || (word != "0" && word.bytes().all(|b| b.is_ascii_digit()))
}

/// The length of the prefix of `rest` that ends in a word of `verbs`, after
/// up to [`MAX_FILLERS`] [`FILLERS`].
fn follows(rest: &[&str], verbs: &[&[&str]]) -> Option<usize> {
    assert!(!verbs.is_empty(), "verb sets to look for");
    let skipped = rest
        .iter()
        .take(MAX_FILLERS)
        .take_while(|w| FILLERS.contains(w))
        .count();
    let word = rest.get(skipped)?;
    verbs
        .iter()
        .any(|set| set.contains(word))
        .then_some(skipped + 1)
}
