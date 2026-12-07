//! A reviewer's decision is read from one place only: the end of its final
//! message, once trailing whitespace and one closing code fence are dropped.
//! That end is either a `VERDICT: PASS|FAIL` line or one top-level JSON object
//! with a string `verdict`; anything else, earlier text included, is no verdict.

use serde_json::Value;

const FENCE: &str = "```";

/// The decision a message's end states, and the JSON object it ends with, if any.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Ending {
    pub pass: bool,
    pub json: Option<Value>,
}

/// The decision at the end of `message`, or `None` when that end states none readably.
pub(super) fn read(message: &str) -> Option<Ending> {
    let text = without_closing_fence(message.trim_end());
    if !text.ends_with('}') {
        let pass = verdict_line(text.lines().next_back()?)?;
        return Some(Ending { pass, json: None });
    }
    let (start, json) = final_object(text)?;
    let pass = decision_word(json.get("verdict")?)?;
    // A verdict line labelling the object must agree with it: two verdicts are none.
    let label = text[..start]
        .lines()
        .rev()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find(|line| !line.starts_with(FENCE));
    if label
        .and_then(verdict_line)
        .is_some_and(|said| said != pass)
    {
        return None;
    }
    assert!(json.is_object(), "only an object carries a verdict");
    Some(Ending {
        pass,
        json: Some(json),
    })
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

/// The single JSON object that runs to the end of `text`, and where it starts:
/// the earliest line opening with `{` from which the rest is JSON. Two values
/// there are several verdicts, so none is read.
fn final_object(text: &str) -> Option<(usize, Value)> {
    let starts = line_starts(text).filter(|&at| text[at..].trim_start().starts_with('{'));
    for at in starts {
        let stream = serde_json::Deserializer::from_str(&text[at..]).into_iter::<Value>();
        let Ok(mut values) = stream.collect::<Result<Vec<_>, _>>() else {
            continue;
        };
        if values.len() != 1 || !values[0].is_object() {
            return None;
        }
        return values.pop().map(|value| (at, value));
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

    fn decision(message: &str) -> Option<bool> {
        read(message).map(|ending| ending.pass)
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
            ("An earlier draft said VERDICT: FAIL.\nVERDICT: PASS", true),
        ] {
            assert_eq!(decision(message), Some(pass), "{message:?}");
        }
    }

    #[test]
    fn a_final_json_object_reads_bare_or_fenced() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let bare = json!({"verdict":"pass","head":head,"base":head,"risk":"low"}).to_string();
        let ending = read(&bare).unwrap();
        assert!(ending.pass);
        assert_eq!(ending.json.unwrap()["head"], head);
        let fenced = format!(
            "Review verdict: **fail**\n```json\n{}\n```\n",
            serde_json::to_string_pretty(&json!({"verdict":"fail","head":head,
                "findings":[{"title":"lost write","blocking":true}]}))
            .unwrap()
        );
        assert_eq!(decision(&fenced), Some(false));
        let headed = format!("Review head: {head}\nReview base: {head}\n{bare}");
        assert_eq!(decision(&headed), Some(true));
        let quoted = json!({"verdict":"FAIL","findings":[{"title":"says \"verdict\": pass"}]});
        assert_eq!(decision(&quoted.to_string()), Some(false));
    }

    #[test]
    fn anything_else_at_the_end_is_no_verdict() {
        for message in [
            "",
            "VERDICT: FAIL\nOne blocker: the retry drops writes.",
            "VERDICT: PASS\nA blocker remains.",
            "Review complete: **FAIL**.",
            "VERDICT: PASS if CI is green",
            "VERDICT: PASS once CI passes",
            "VERDICT: PASS pending CI",
            "VERDICT: PASS or FAIL",
            "VERDICT: PASS / FAIL",
            "VERDICT: PASS.",
            "verdict: approved",
            "## VERDICT: PASS",
            "{\"verdict\":\"fail\"}\n{\"verdict\":\"pass\"}",
            "{\"summary\":\"done\",\"structured\":{\"verdict\":\"pass\"}}",
            "{\"review\":{\"verdict\":\"pass\"}}",
            "{\"verdict\":\"unable\",\"reason\":\"no sandbox\"}",
            "{\"verdict\":true}",
            "VERDICT: FAIL\n{\"verdict\":\"pass\",\"findings\":[]}",
            "VERDICT: FAIL\n```json\n{\"verdict\":\"pass\"}\n```",
            "{\"verdict\":\"pass\"\n",
            "Done. }",
            "```\nVERDICT: PASS\n```\n```",
        ] {
            assert_eq!(read(message), None, "{message:?}");
        }
    }
}
