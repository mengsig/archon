//! The adaptive reviewer's final non-empty line states its decision.

use super::{ReviewFinding, Value, Verdict, commit_of};

const REQUIRED: &str = "the final non-empty line must be exactly VERDICT: PASS or VERDICT: FAIL";

pub fn explicit_verdict(summary: &str) -> Result<bool, String> {
    match summary.trim_end().lines().next_back().map(str::trim) {
        Some("VERDICT: PASS") => Ok(true),
        Some("VERDICT: FAIL") => Ok(false),
        _ => Err(REQUIRED.to_owned()),
    }
}

pub fn explicit_blocker(data: &Value) -> bool {
    data.get("findings")
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|f| blocking_flag(f) == Some(true)))
}

fn blocking_flag(finding: &Value) -> Option<bool> {
    finding.get("blocking").and_then(Value::as_bool)
}

fn coordinate(data: Option<&Value>, label: &str) -> Result<Option<String>, String> {
    let Some(data) = data else { return Ok(None) };
    let parse = |value: &Value| {
        if value.is_null() {
            return Ok(None);
        }
        commit_of(Some(value))
            .map(Some)
            .ok_or_else(|| format!("review coverage has an unresolved {label} {value}"))
    };
    let reported = parse(&data[label])?;
    let assigned = parse(&data["assigned_range"][label])?;
    super::same_commit(label, reported.as_ref(), assigned.clone(), "assigned range")?;
    Ok(reported.into_iter().chain(assigned).max_by_key(String::len))
}

pub fn stated_range(data: Option<&Value>) -> Value {
    let field = |label| match coordinate(data, label) {
        Ok(value) => serde_json::json!(value),
        Err(why) => Value::String(why),
    };
    serde_json::json!({"head":field("head"), "base":field("base")})
}

impl Verdict {
    /// Read the decision independently of the evidence of which diff it covered.
    pub fn explicit(summary: &str, structured: Option<&Value>) -> Result<Self, String> {
        let pass = explicit_verdict(summary)?;
        let reported_head = coordinate(structured, "head");
        let reported_base = coordinate(structured, "base");
        let mut coverage_error = reported_head
            .as_ref()
            .err()
            .or(reported_base.as_ref().err())
            .cloned();
        let head = reported_head.ok().flatten().unwrap_or_else(|| {
            coverage_error.get_or_insert_with(|| "the reviewed commit is unavailable".into());
            "unattributed".into()
        });
        let base = reported_base.ok().flatten();
        let list = structured.and_then(|s| s.get("findings")?.as_array());
        let findings = list
            .into_iter()
            .flatten()
            .filter_map(|value| {
                let flag = blocking_flag(value);
                if flag.is_none() && super::describe(value).is_none() {
                    return None;
                }
                Some(ReviewFinding {
                    blocking: flag == Some(true),
                    ..ReviewFinding::from_value(value)
                })
            })
            .collect();
        let resolved = structured.and_then(|s| s.get("resolved_findings"));
        let mut review = Self::from_findings(pass, head, base, findings, list.is_some(), resolved);
        review.coverage_error = coverage_error;
        Ok(review)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "1234567890abcdef";

    #[test]
    fn only_the_final_non_empty_line_decides() {
        for (text, expected) in [
            ("VERDICT: PASS", Some(true)),
            ("VERDICT: FAIL", Some(false)),
            ("Notes\r\n \tVERDICT: PASS \r\n\n", Some(true)),
            ("VERDICT: PASS\nFollow-up noted.", None),
            ("VERDICT: PASS\n**VERDICT: FAIL**", None),
            ("VERDICT: PASS\nVERDICT: FAIL because tests failed", None),
            ("VERDICT: PASS\nVERDICT FAIL", None),
            ("```\nVERDICT: PASS\n```", None),
            ("VERDICT: pass", None),
            ("", None),
            ("VERDICT: PASS\nVERDICT: FAIL", Some(false)),
            (
                "VERDICT FAIL and PASS are the labels under test.\nVERDICT: PASS",
                Some(true),
            ),
        ] {
            assert_eq!(explicit_verdict(text).ok(), expected, "{text:?}");
        }
    }

    #[test]
    fn a_delta_never_widens_to_a_whole_read() {
        for word in ["PASS", "FAIL"] {
            for data in [
                Value::Null,
                json!({"head":HEAD, "base":42}),
                json!({"head":HEAD, "base":"1234567", "assigned_range":{"base":"abcdef0"}}),
                json!({"head":"opaque", "assigned_range":{"head":HEAD}}),
            ] {
                let review = Verdict::explicit(&format!("VERDICT: {word}"), Some(&data)).unwrap();
                assert_eq!(review.pass, word == "PASS");
                assert!(review.coverage_error.is_some());
            }
        }
    }

    #[test]
    fn only_structured_or_assigned_coordinates_establish_coverage() {
        let summary = r#"{"head":"abcdef1","base":"abcdef0"}
head: abcdef1
base: abcdef0
Review range:
```json
{"head":"abcdef1","base":"abcdef0"}
```
VERDICT: PASS"#;
        let range = json!({"head":HEAD,"base":"1234567"});
        for data in [range.clone(), json!({"assigned_range":range})] {
            let review = Verdict::explicit(summary, Some(&data)).unwrap();
            assert!(review.pass && review.coverage_error.is_none());
            assert_eq!(review.head, HEAD);
            assert_eq!(review.base.as_deref(), Some("1234567"));
        }
        let review = Verdict::explicit(summary, None).unwrap();
        assert!(review.pass && review.coverage_error.is_some());
    }

    #[test]
    fn only_structured_findings_with_a_true_flag_block() {
        let blocked = json!({"findings":[{"title":"crashes", "blocking":true}]});
        let summary = format!(
            "Only non-blocking findings remain.\n```json\n{blocked}\n```\n{blocked}\nVERDICT: PASS"
        );
        let meta =
            json!({"findings":[{}, {"title":"follow up"}, {"blocking":"true"}], "status":"failed"});
        let parsed = Verdict::explicit(&summary, Some(&meta)).unwrap();
        assert!(parsed.pass);
        assert_eq!(parsed.findings, Some(1));
        let parsed = Verdict::explicit(&summary, Some(&blocked)).unwrap();
        assert!(!parsed.pass);
        assert_eq!(parsed.blocking_findings, ["crashes"]);
    }

    #[test]
    fn status_and_shape_do_not_decide_the_verdict() {
        let advisory = "Only non-blocking findings remain.\nVERDICT: PASS";
        for meta in [
            Value::Null,
            json!([]),
            json!({"status":"failed","verdict":"unable","findings":42}),
            json!({"findings":[{"blocking":false}]}),
        ] {
            let parsed = Verdict::explicit(advisory, Some(&meta)).unwrap();
            assert!(parsed.pass);
            assert!(parsed.coverage_error.is_some());
        }
        assert!(Verdict::explicit("Done.", Some(&json!({"verdict":"pass"}))).is_err());
    }
}
