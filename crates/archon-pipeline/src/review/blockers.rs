//! JSON in reviewer summaries can dispute a pass, including JSON that cannot supply a verdict.

use std::borrow::Cow;

use serde_json::Value;

use super::{
    Said,
    roles::{RoleOutcome, closed_resolution_status},
    wrapped_summary,
};

pub(super) fn summary_blocks(summary: &str, follow_up: &dyn Fn(&Value) -> bool) -> bool {
    text_blocks(summary, follow_up)
        || wrapped_summary(summary).is_some_and(|inner| text_blocks(&inner, follow_up))
}

fn text_blocks(summary: &str, follow_up: &dyn Fn(&Value) -> bool) -> bool {
    let text = without_quote_prefixes(summary);
    let mut rest = text.as_ref();
    while let Some(start) = rest.find(['{', '[']) {
        let candidate = &rest[start..];
        let mut parser = serde_json::Deserializer::from_str(candidate).into_iter::<Value>();
        let consumed = match parser.next().expect("an opening delimiter starts a value") {
            Ok(value) => {
                assert!(value.is_object() || value.is_array());
                if value_blocks(&value, follow_up) {
                    return true;
                }
                parser.byte_offset()
            }
            // A malformed container can still hold complete objects or arrays.
            Err(_) => 1,
        };
        assert!((1..=candidate.len()).contains(&consumed));
        rest = &candidate[consumed..];
    }
    false
}

fn without_quote_prefixes(summary: &str) -> Cow<'_, str> {
    if !summary
        .lines()
        .any(|line| line.trim_start().starts_with('>'))
    {
        return Cow::Borrowed(summary);
    }
    let mut text = String::with_capacity(summary.len());
    for line in summary.lines() {
        text.push_str(line.trim_start_matches([' ', '\t', '>']));
        text.push('\n');
    }
    Cow::Owned(text)
}

fn value_blocks(value: &Value, follow_up: &dyn Fn(&Value) -> bool) -> bool {
    match value {
        Value::Object(fields) => {
            record_blocks(value)
                || ((Said::blocks(value) || value["blocking"] == "true") && !follow_up(value))
                || fields.values().any(|child| value_blocks(child, follow_up))
        }
        Value::Array(items) => items.iter().any(|child| value_blocks(child, follow_up)),
        _ => false,
    }
}

fn record_blocks(value: &Value) -> bool {
    let states_blocked = ["outcome", "verdict"]
        .into_iter()
        .filter_map(|key| value[key].as_str())
        .any(|word| RoleOutcome::parse_word(word) == Some(RoleOutcome::Blocked));
    states_blocked
        || (value.get("verdict").is_some() && Said::as_worded(value) == Some(Said::Fail))
        || value["unresolved_findings"]
            .as_array()
            .is_some_and(|ids| !ids.is_empty())
        || (value["id"].is_string()
            && (value["resolved"] == false
                || value["status"]
                    .as_str()
                    .is_some_and(|status| status.trim().eq_ignore_ascii_case("open"))))
        || ["resolved_findings", "resolutions"]
            .into_iter()
            .filter_map(|key| value[key].as_array())
            .flatten()
            .any(|entry| {
                entry["id"].is_string()
                    && entry["status"]
                        .as_str()
                        .is_some_and(|status| !closed_resolution_status(status))
            })
}
