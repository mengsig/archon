//! A record a reviewer wrote as text counts only when it is the whole message.

use serde_json::Value;

/// What may stand before a record on its line.
const RECORD_LABELS: [&str; 5] = ["", "review result:", "review record:", "result:", "record:"];

/// The JSON object `text` is: nothing around it but blank lines, bare code fences,
/// `VERDICT:` lines and an unindented result label. One quoted among prose is none.
pub fn message_object(text: &str) -> Option<Value> {
    let start = text.find('{')?;
    let mut parsed = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
    let record = parsed.next()?.ok()?;
    let end = start + parsed.byte_offset();
    assert!(end > start, "a parsed object consumes its text");
    assert!(record.is_object(), "a value opened by `{{` is an object");
    let line_start = text[..start].rfind('\n').map_or(0, |at| at + 1);
    let before = &text[line_start..start];
    let indented = before.starts_with(char::is_whitespace);
    let label = before.trim_end().to_ascii_lowercase();
    let (tail, after) = text[end..].split_once('\n').unwrap_or((&text[end..], ""));
    let wrapping = |line: &str| {
        let line = line.trim();
        line.is_empty() || is_fence(line) || is_verdict_line(line)
    };
    let labelled = RECORD_LABELS.contains(&label.as_str());
    let alone = !indented
        && tail.trim().is_empty()
        && text[..line_start].lines().all(wrapping)
        && after.lines().all(wrapping);
    (labelled && alone).then_some(record)
}

/// A bare code fence of backticks or tildes, untagged or tagged `json`.
fn is_fence(line: &str) -> bool {
    let tag = line
        .strip_prefix("```")
        .or_else(|| line.strip_prefix("~~~"));
    tag.is_some_and(|tag| tag.is_empty() || tag.eq_ignore_ascii_case("json"))
}

/// A `VERDICT:` line naming one verdict word and nothing else.
fn is_verdict_line(line: &str) -> bool {
    line.strip_prefix("VERDICT:").is_some_and(|word| {
        let word = word.trim();
        !word.is_empty() && word.chars().all(|c| c.is_ascii_uppercase() || c == '_')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_message_is_a_record() {
        let record = r#"{"verdict": "pass"}"#;
        for text in [
            record.to_owned(),
            format!("```json\n{record}\n```"),
            format!("~~~json\n{record}\n~~~"),
            format!("Review result: {record}"),
            format!("record: {record}\nVERDICT: PASS"),
        ] {
            assert!(message_object(&text).is_some(), "{text}");
        }
        for text in [
            format!("Example format:\n```json\n{record}\n```"),
            format!("For example, a reviewer might submit.\n{record}"),
            format!("```text\n{record}\n```"),
            format!("Example:\n~~~\n{record}\n~~~"),
            format!("{record}\nThat is the shape."),
            format!("{record} VERDICT: PASS"),
            format!("  {record}\nVERDICT: PASS"),
        ] {
            assert_eq!(message_object(&text), None, "{text}");
        }
    }
}
