//! A reviewer's decision is read from one place only: the end of its final
//! message, once trailing whitespace and one closing code fence are dropped.
//! That end is a `VERDICT: PASS|FAIL` line or one top-level JSON object, and
//! the block just before it when that is the other form; earlier text is never read.

use serde_json::Value;

const FENCE: &str = "```";

/// What the end of a message states about the decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stated {
    /// No verdict at all: prose, or a JSON object with no `verdict`.
    Nothing,
    /// A verdict that cannot be read: hedged, contradicted, malformed or several.
    Unreadable,
    /// `PASS` (`true`) or `FAIL` (`false`).
    Verdict(bool),
}

/// The end of a message: what it states and the JSON object in it, if any.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Ending {
    pub stated: Stated,
    pub json: Option<Value>,
}

/// One block at the end of a text: a line, a JSON object, or JSON that is not one object.
enum Block<'a> {
    Line(&'a str),
    Json(Value),
    Broken,
}

/// Read the end of `message`.
pub(super) fn read(message: &str) -> Ending {
    let text = without_closing_fence(message.trim_end());
    let (last, before) = last_block(text);
    let (prior, _) = last_block(without_fences(before));
    let ending = match last {
        Block::Broken => unreadable(None),
        Block::Json(json) => json_ending(json, &prior),
        Block::Line(line) => line_ending(line, prior),
    };
    assert!(
        ending.stated != Stated::Nothing
            || ending
                .json
                .as_ref()
                .is_none_or(|j| j.get("verdict").is_none()),
        "a JSON verdict is never read as no verdict"
    );
    ending
}

fn unreadable(json: Option<Value>) -> Ending {
    Ending {
        stated: Stated::Unreadable,
        json,
    }
}

/// The verdict the block just before the end states: `Err` when it is a
/// JSON `verdict` that is not `pass` or `fail`.
fn prior_verdict(prior: &Block) -> Result<Option<bool>, ()> {
    match prior {
        Block::Line(line) => Ok(verdict_line(line)),
        Block::Json(json) => match json.get("verdict") {
            None => Ok(None),
            Some(word) => decision_word(word).map(Some).ok_or(()),
        },
        Block::Broken => Ok(None),
    }
}

/// `said` when `earlier` is absent or agrees with it, else unreadable.
fn agreed(said: bool, earlier: Result<Option<bool>, ()>, json: Option<Value>) -> Ending {
    match earlier {
        Ok(earlier) if earlier.is_none_or(|before| before == said) => Ending {
            stated: Stated::Verdict(said),
            json,
        },
        _ => unreadable(json),
    }
}

/// A final JSON object: its `verdict`, or else a verdict line just before it;
/// both must agree when both are given.
fn json_ending(json: Value, prior: &Block) -> Ending {
    assert!(json.is_object(), "a JSON block is an object");
    let earlier = prior_verdict(prior);
    let Some(word) = json.get("verdict") else {
        return match earlier {
            Ok(Some(said)) => agreed(said, Ok(None), Some(json)),
            Ok(None) => Ending {
                stated: Stated::Nothing,
                json: Some(json),
            },
            Err(()) => unreadable(Some(json)),
        };
    };
    match decision_word(word) {
        Some(said) => agreed(said, earlier, Some(json)),
        None => unreadable(Some(json)),
    }
}

/// A final line: a verdict line, with any JSON object or verdict line just before it agreeing.
fn line_ending(line: &str, prior: Block) -> Ending {
    let earlier = prior_verdict(&prior);
    let Some(said) = verdict_line(line) else {
        let after_verdict = !matches!(earlier, Ok(None));
        return match after_verdict || looks_like_verdict(line) {
            true => unreadable(None),
            false => Ending {
                stated: Stated::Nothing,
                json: None,
            },
        };
    };
    let json = match prior {
        Block::Json(json) => Some(json),
        Block::Line(_) | Block::Broken => None,
    };
    agreed(said, earlier, json)
}

/// Whether a non-canonical line still tries to state a verdict. Any line
/// mentioning `verdict` fails closed as unreadable unless it is an unambiguous
/// submission/recording acknowledgment (e.g. "Submitted the review verdict.").
fn looks_like_verdict(line: &str) -> bool {
    let plain: String = line
        .chars()
        .filter(|c| !matches!(c, '*' | '_' | '`' | '"'))
        .collect();
    let lower = plain
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if !lower.contains("verdict") {
        return false;
    }
    !is_verdict_acknowledgment(&lower)
}

/// True only for wrap-up acknowledgments that report submitting or recording a
/// verdict without stating what the verdict is.
fn is_verdict_acknowledgment(lower: &str) -> bool {
    assert!(lower.contains("verdict"));
    if [
        "verdict:",
        "verdict :",
        "verdict=",
        "verdict =",
        "verdict -",
        "verdict —",
        "verdict –",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
    {
        return false;
    }
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let acknowledged = words.iter().any(|w| {
        matches!(
            *w,
            "submitted" | "recorded" | "logged" | "filed" | "saved" | "reported" | "sent"
        )
    });
    if !acknowledged {
        return false;
    }
    let mut found = false;
    for (index, &word) in words.iter().enumerate() {
        if word != "verdict" {
            continue;
        }
        found = true;
        if words.get(index + 1).is_some_and(|next| {
            matches!(
                *next,
                "is" | "was" | "are" | "were" | "stands" | "remains" | "reads" | "says" | "shows"
            )
        }) {
            return false;
        }
        let before = &words[index.saturating_sub(3)..index];
        let after = words[index + 1..]
            .iter()
            .take_while(|w| !matches!(**w, "after" | "before" | "when" | "while" | "once"));
        if before.iter().chain(after).any(|w| is_decision_word(w)) {
            return false;
        }
    }
    found
}

fn is_decision_word(word: &str) -> bool {
    matches!(
        word,
        "pass"
            | "passes"
            | "passed"
            | "passing"
            | "fail"
            | "fails"
            | "failed"
            | "failing"
            | "failure"
            | "approve"
            | "approved"
            | "reject"
            | "rejected"
            | "unable"
            | "block"
            | "blocked"
            | "pending"
            | "conditional"
    )
}

/// The last block of `text` and the text before it.
fn last_block(text: &str) -> (Block<'_>, &str) {
    if text.ends_with('}') {
        match final_object(text) {
            Some(Ok((start, json))) => return (Block::Json(json), &text[..start]),
            Some(Err(())) => return (Block::Broken, ""),
            None => {}
        }
    }
    match text.rsplit_once('\n') {
        Some((before, line)) => (Block::Line(line.trim()), before),
        None => (Block::Line(text.trim()), ""),
    }
}

/// `text` without one last line that only closes a code fence.
fn without_closing_fence(text: &str) -> &str {
    let Some((body, last)) = text.rsplit_once('\n') else {
        return text;
    };
    match last.trim() == FENCE {
        true => body.trim_end(),
        false => text,
    }
}

/// `text` without its trailing blank lines and fence lines (```, ```json).
fn without_fences(mut text: &str) -> &str {
    loop {
        text = text.trim_end();
        match text.rsplit_once('\n') {
            Some((body, last)) if last.trim_start().starts_with(FENCE) => text = body,
            None if text.trim_start().starts_with(FENCE) => return "",
            _ => return text,
        }
    }
}

/// `PASS` or `FAIL` as stated by `line`: `VERDICT: <word>`, optionally opened
/// by `Review`, with markdown emphasis and case ignored.
pub(super) fn verdict_line(line: &str) -> Option<bool> {
    let plain: String = line
        .chars()
        .filter(|c| !matches!(c, '*' | '_' | '`'))
        .collect();
    let words = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = words.to_ascii_lowercase();
    let rest = lower.strip_prefix("review ").unwrap_or(&lower);
    let word = rest.strip_prefix("verdict:")?.trim_start();
    match word {
        "pass" => Some(true),
        "fail" => Some(false),
        _ => None,
    }
}

/// `pass` or `fail`, case and surrounding space ignored, as a JSON string.
pub(super) fn decision_word(value: &Value) -> Option<bool> {
    let word = value.as_str()?.trim();
    if word.eq_ignore_ascii_case("pass") {
        return Some(true);
    }
    word.eq_ignore_ascii_case("fail").then_some(false)
}

/// The single JSON object that runs to the end of `text` and where it starts:
/// the earliest line opening with `{` from which the rest is JSON. `Err` when
/// the rest is several JSON values; `None` when no such line exists.
fn final_object(text: &str) -> Option<Result<(usize, Value), ()>> {
    let starts = line_starts(text).filter(|&at| text[at..].trim_start().starts_with('{'));
    for at in starts {
        let stream = serde_json::Deserializer::from_str(&text[at..]).into_iter::<Value>();
        let Ok(mut values) = stream.collect::<Result<Vec<_>, _>>() else {
            continue;
        };
        debug_assert!(!values.is_empty(), "a line opening with `{{` holds a value");
        if values.len() != 1 || !values[0].is_object() {
            return Some(Err(()));
        }
        return values.pop().map(|value| Ok((at, value)));
    }
    None
}

/// Byte offsets of each line's start in `text`.
fn line_starts(text: &str) -> impl Iterator<Item = usize> + '_ {
    std::iter::once(0).chain(text.match_indices('\n').map(|(at, _)| at + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stated(message: &str) -> Stated {
        read(message).stated
    }

    #[test]
    fn a_verdict_line_reads_with_emphasis_case_and_a_review_prefix() {
        for (message, pass) in [
            ("VERDICT: PASS", true),
            ("VERDICT: FAIL", false),
            ("Notes\r\n \tVERDICT: PASS \r\n\n", true),
            ("**VERDICT: FAIL**", false),
            ("__VERDICT: FAIL__", false),
            ("_verdict: pass_", true),
            ("`VERDICT: PASS`", true),
            ("verdict: fail", false),
            ("Review verdict: **fail**", false),
            ("**Review verdict:** PASS", true),
            ("VERDICT:FAIL", false),
            ("Findings above.\n```\nVERDICT: PASS\n```", true),
            (
                "An earlier draft said FAIL.\n\nAll fixed.\nVERDICT: PASS",
                true,
            ),
            ("VERDICT: PASS\nVERDICT: PASS", true),
        ] {
            assert_eq!(stated(message), Stated::Verdict(pass), "{message:?}");
        }
    }

    #[test]
    fn a_final_json_object_reads_bare_or_fenced_and_pairs_with_a_verdict_line() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let bare = json!({"verdict":"pass","head":head,"base":head,"risk":"low"}).to_string();
        let ending = read(&bare);
        assert_eq!(ending.stated, Stated::Verdict(true));
        assert_eq!(ending.json.unwrap()["head"], head);
        let fail = json!({"verdict":"fail","head":head,"findings":[{"title":"lost write"}]});
        let pretty = serde_json::to_string_pretty(&fail).unwrap();
        let fenced = format!("Review verdict: **fail**\n```json\n{pretty}\n```\n");
        assert_eq!(stated(&fenced), Stated::Verdict(false));
        let headed = format!("Review head: {head}\nReview base: {head}\n{bare}");
        assert_eq!(stated(&headed), Stated::Verdict(true));
        let quoted = json!({"verdict":"FAIL","findings":[{"title":"says \"verdict\": pass"}]});
        assert_eq!(stated(&quoted.to_string()), Stated::Verdict(false));
        let record = json!({"head":head,"findings":[{"title":"lost write"}]});
        for message in [
            format!("```json\n{record}\n```\nVERDICT: FAIL"),
            format!("VERDICT: FAIL\n{record}"),
        ] {
            let ending = read(&message);
            assert_eq!(ending.stated, Stated::Verdict(false), "{message}");
            assert_eq!(ending.json, Some(record.clone()), "{message}");
        }
    }

    #[test]
    fn a_json_object_without_a_verdict_states_none_but_is_kept() {
        let json = json!({"head":"7654321","findings":[]});
        let ending = read(&format!("Done.\n{json}"));
        assert_eq!(ending.stated, Stated::Nothing);
        assert_eq!(ending.json, Some(json));
        assert_eq!(stated("All files read."), Stated::Nothing);
        assert_eq!(stated(""), Stated::Nothing);
        for wrap_up in [
            "Submitted the review verdict.",
            "Submitted the review verdict after the tests passed.",
            "Submitted the review verdict after tests passed.",
            "Verdict submitted.",
            "Review complete; verdict recorded in structured output.",
            "I have recorded the review verdict via complete_task.",
        ] {
            assert_eq!(stated(wrap_up), Stated::Nothing, "{wrap_up:?}");
        }
    }

    #[test]
    fn anything_else_at_the_end_is_unreadable() {
        for message in [
            "VERDICT: FAIL\nOne blocker: the retry drops writes, so the verdict stands.",
            "VERDICT: FAIL\nOne blocker: the retry drops pending writes.",
            "VERDICT: PASS\nPending CI, though.",
            "```json\n{\"verdict\":\"fail\",\"head\":\"1234567\",\"findings\":[]}\n```\nFix the retry bug before shipping.",
            "Final verdict is FAIL.",
            "The verdict is FAIL.",
            "The verdict is a failure.",
            "The verdict is that this change fails review.",
            "The verdict is PASS if CI passes.",
            "I have submitted the FAIL review verdict.",
            "Submitted the review verdict as a failure.",
            "VERDICT: PASS if CI is green",
            "VERDICT: PASS once CI passes",
            "VERDICT: PASS pending CI",
            "VERDICT: PASS or FAIL",
            "VERDICT: PASS / FAIL",
            "VERDICT: PASS.",
            "VERDICT FAIL",
            "VERDICT : PASS",
            "{\"verdict\": \"fail\",",
            "verdict: approved",
            "## VERDICT: PASS",
            "VERDICT: FAIL\nVERDICT: PASS",
            "VERDICT: PASS\n\n**VERDICT: FAIL**",
            "{\"verdict\":\"fail\"}\n{\"verdict\":\"pass\"}",
            "{\"verdict\":\"unable\",\"reason\":\"no sandbox\"}",
            "{\"verdict\":true}",
            "VERDICT: FAIL\n{\"verdict\":\"pass\",\"findings\":[]}",
            "VERDICT: FAIL\n```json\n{\"verdict\":\"pass\"}\n```",
            "```json\n{\"verdict\":\"fail\"}\n```\nVERDICT: PASS",
            "```json\n{\"verdict\":\"fail\"}\n```\n```json\n{\"verdict\":\"pass\"}\n```",
            "{\"verdict\":\"approved\"}\nVERDICT: PASS",
        ] {
            assert_eq!(stated(message), Stated::Unreadable, "{message:?}");
        }
    }

    #[test]
    fn a_nested_verdict_alone_states_none() {
        for message in [
            "{\"summary\":\"done\",\"structured\":{\"verdict\":\"pass\"}}",
            "{\"review\":{\"verdict\":\"pass\"}}",
        ] {
            assert_eq!(stated(message), Stated::Nothing, "{message:?}");
        }
    }
}
