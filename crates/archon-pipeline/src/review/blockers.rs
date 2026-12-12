//! JSON in reviewer summaries can dispute a pass, including JSON that cannot supply a verdict.

mod json;

use std::borrow::Cow;

use json::SummaryValue;
use serde_json::Value;

use super::{
    Said,
    roles::{RoleOutcome, closed_resolution_status},
    wrapped_summary,
};

pub(super) fn summary_blocks(
    summary: &str,
    follow_up: &dyn Fn(&Value) -> bool,
    judged_failure: Option<&Value>,
) -> bool {
    let blocks = |value: &Value| value_blocks(value, follow_up, judged_failure);
    text_blocks(summary, &blocks)
        || wrapped_summary(summary).is_some_and(|inner| text_blocks(&inner, &blocks))
}

fn text_blocks(summary: &str, blocks: &impl Fn(&Value) -> bool) -> bool {
    let text = without_quote_prefixes(summary);
    let mut rest = text.as_ref();
    while let Some(start) = rest.find(['{', '[']) {
        let candidate = &rest[start..];
        let mut parser = serde_json::Deserializer::from_str(candidate).into_iter::<SummaryValue>();
        let consumed = match parser.next().expect("an opening delimiter starts a value") {
            Ok(value) => {
                assert!(value.data.is_object() || value.data.is_array());
                if value.duplicate_keys || blocks(&value.data) {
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

fn value_blocks(
    value: &Value,
    follow_up: &dyn Fn(&Value) -> bool,
    judged_failure: Option<&Value>,
) -> bool {
    let blocks = |child| value_blocks(child, follow_up, judged_failure);
    match value {
        Value::Object(fields) => {
            (states_blocked(value) && Some(value) != judged_failure)
                || leaves_finding_open(value)
                || ((Said::blocks(value) || value["blocking"] == "true") && !follow_up(value))
                || fields.values().any(blocks)
        }
        Value::Array(items) => items.iter().any(blocks),
        _ => false,
    }
}

fn states_blocked(value: &Value) -> bool {
    ["outcome", "verdict", "result", "status"]
        .into_iter()
        .filter_map(|key| value[key].as_str())
        .any(|word| {
            RoleOutcome::parse_word(word) == Some(RoleOutcome::Blocked)
                || Said::of_phrase(word) == Some(Said::Fail)
        })
        || Said::as_worded(value) == Some(Said::Fail)
}

fn leaves_finding_open(value: &Value) -> bool {
    value["unresolved_findings"]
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
