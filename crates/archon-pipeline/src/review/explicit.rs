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
        .is_some_and(|list| list.iter().any(|f| evidenced_blocker(f, false)))
}

fn blocking_flag(finding: &Value) -> Option<bool> {
    finding.get("blocking").and_then(Value::as_bool)
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn evidenced_blocker(finding: &Value, later: bool) -> bool {
    let eligible = matches!(
        text(finding, "category"),
        Some("correctness" | "safety" | "security" | "data-loss" | "brief" | "operator-rule")
    );
    let major = text(finding, "severity") == Some("major") && text(finding, "impact").is_some();
    let proof = text(finding, "trace").is_some()
        || ["command", "expected", "observed"]
            .iter()
            .all(|k| text(&finding["probe"], k).is_some());
    blocking_flag(finding) == Some(true)
        && eligible
        && (!later || major)
        && text(finding, "failure_scenario").is_some()
        && text(finding, "path").is_some()
        && finding["line"].as_u64().is_some_and(|n| n > 0)
        && proof
        && text(finding, "suggested_patch").is_some()
        && finding["siblings"].as_array().is_some_and(|sites| {
            sites
                .iter()
                .all(|s| s.as_str().is_some_and(|s| !s.trim().is_empty()))
        })
}

fn finding(value: &Value, later: bool) -> Option<ReviewFinding> {
    if blocking_flag(value).is_none() && super::describe(value).is_none() {
        return None;
    }
    let mut finding = ReviewFinding::from_value(value);
    finding.blocking = evidenced_blocker(value, later);
    if finding.blocking {
        finding
            .description
            .push_str(&format!(" — evidence: {value}"));
    }
    Some(finding)
}

/// The IDs a review of `head` resolved with evidence. An entry with no `head`
/// resolves at the head this review read; one naming another, or no string, does not.
/// It counts only when `resolved` is absent or true and `status` is absent, `resolved` or `withdrawn`.
fn resolutions(data: Option<&Value>, head: &str) -> Vec<String> {
    data.and_then(|s| s["resolved_findings"].as_array())
        .into_iter()
        .flatten()
        .filter(|entry| {
            let at_head = match entry.get("head") {
                None | Some(Value::Null) => true,
                Some(Value::String(named)) => named.eq_ignore_ascii_case(head),
                Some(_) => false,
            };
            let unrefuted = match entry.get("resolved") {
                None | Some(Value::Null) => true,
                Some(flag) => flag.as_bool() == Some(true),
            };
            let status = match entry.get("status") {
                None | Some(Value::Null) => true,
                Some(word) => matches!(word.as_str(), Some("resolved" | "withdrawn")),
            };
            at_head && unrefuted && status && text(entry, "evidence").is_some()
        })
        .filter_map(|entry| text(entry, "id").map(str::to_owned))
        .collect()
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
        Self::explicit_round(summary, structured, false)
    }

    pub fn explicit_round(
        summary: &str,
        structured: Option<&Value>,
        later: bool,
    ) -> Result<Self, String> {
        Self::parse_explicit(summary, structured, Some(later))
    }

    /// Preserve the contract of reviews issued before the evidence fields were introduced.
    pub fn legacy_explicit(summary: &str, structured: Option<&Value>) -> Result<Self, String> {
        Self::parse_explicit(summary, structured, None)
    }

    fn parse_explicit(
        summary: &str,
        structured: Option<&Value>,
        later: Option<bool>,
    ) -> Result<Self, String> {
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
        let findings: Vec<_> = list
            .into_iter()
            .flatten()
            .filter_map(|value| {
                let mut f = finding(value, later.unwrap_or(false))?;
                if later.is_none() {
                    f.blocking = blocking_flag(value) == Some(true);
                }
                Some(f)
            })
            .collect();
        let effective_pass = pass
            || (later.is_some() && !findings.is_empty() && findings.iter().all(|f| !f.blocking));
        let resolved = if later.is_some() {
            resolutions(structured, &head)
        } else {
            ReviewFinding::resolved(structured.and_then(|s| s.get("resolved_findings")))
        };
        let mut review =
            Self::from_findings(effective_pass, head, base, findings, list.is_some(), None);
        review.trivial_commits = super::trivial_commits(structured)?;
        review.resolved_findings = resolved;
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
    fn evidence_free_blocking_flags_become_follow_ups() {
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
        assert!(parsed.pass);
        assert_eq!(parsed.blocking, Some(0));
        assert_eq!(parsed.listed_findings[0].description, "crashes");
    }

    fn major() -> Value {
        json!({"blocking":true,"title":"write lost","category":"data-loss",
            "failure_scenario":"a retry discards pending writes","path":"src/retry.rs","line":12,
            "trace":"timeout -> retry -> empty queue","suggested_patch":"retain pending writes",
            "siblings":["src/recovery.rs:18"],"severity":"major","impact":"operator changes are lost"})
    }

    #[test]
    fn every_required_piece_of_blocker_evidence_is_checked() {
        let classify = |f: Value, later| {
            let record = json!({"head":HEAD,"findings":[f]});
            Verdict::explicit_round("VERDICT: FAIL", Some(&record), later).unwrap()
        };
        for field in [
            "failure_scenario",
            "path",
            "line",
            "trace",
            "suggested_patch",
            "siblings",
            "category",
        ] {
            let mut finding = major();
            finding.as_object_mut().unwrap().remove(field);
            let verdict = classify(finding, false);
            assert!(verdict.pass, "{field}");
            assert_eq!(verdict.blocking, Some(0));
        }
        let mut observed = major();
        observed.as_object_mut().unwrap().remove("impact");
        assert!(!classify(observed.clone(), false).pass);
        assert!(classify(observed, true).pass);
        let verified = classify(major(), true);
        assert!(!verified.pass);
        assert!(verified.blocking_findings[0].contains("src/recovery.rs:18"));
    }

    /// The live round-three pass: every finding `blocking: false` though classified a
    /// regression, and resolutions that name no `head` of their own.
    fn follow_up_pass(resolved: Value) -> Value {
        let follow_up = |id: &str, category: &str| {
            json!({"id": id, "blocking": false, "category": category,
                "classification": "regression", "summary": format!("{id} follow-up"),
                "remedy": "a later change", "failure_scenario": "a refused refresh pushes"})
        };
        json!({"verdict": "pass", "head": HEAD, "base": "abcdef0",
            "findings": [follow_up("N1", "correctness"), follow_up("N2", "docs"),
                follow_up("N3", "efficiency"), follow_up("N4", "test-gap")],
            "resolved_findings": resolved})
    }

    #[test]
    fn a_later_pass_with_only_follow_ups_passes_and_resolves_at_its_own_head() {
        let resolved = json!([
            {"id": "agt_a:1", "evidence": "spec.rs keeps the policy", "status": "resolved"},
            {"id": "agt_a:2", "head": HEAD, "evidence": "steer.rs validates"},
            {"id": "agt_a:3", "head": "fedcba9876543210", "evidence": "another head"},
            {"id": "agt_a:4", "status": "resolved"},
            {"id": "agt_a:5", "evidence": "still open", "status": "open"},
            {"id": "agt_a:6", "head": [HEAD], "evidence": "a list is no head"},
            {"id": "agt_a:7", "head": "", "evidence": "an empty head"},
            {"id": "agt_a:8", "resolved": false, "evidence": "still panics"},
            {"id": "agt_a:9", "status": false, "evidence": "a flag is no status"},
            {"id": "agt_a:10", "resolved": "yes", "evidence": "a string is no flag"},
            {"id": "agt_a:11", "head": HEAD, "resolved": false, "evidence": "still broken"},
        ]);
        let record = follow_up_pass(resolved);
        for later in [false, true] {
            let verdict = Verdict::explicit_round("Verified.\nVERDICT: PASS", Some(&record), later);
            let verdict = verdict.unwrap();
            assert!(verdict.pass && verdict.coverage_error.is_none());
            assert_eq!((verdict.findings, verdict.blocking), (Some(4), Some(0)));
            assert!(verdict.listed_findings.iter().all(|f| !f.blocking));
            assert_eq!(verdict.resolved_findings, ["agt_a:1", "agt_a:2"]);
        }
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
