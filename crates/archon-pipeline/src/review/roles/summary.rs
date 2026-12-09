//! The role verdict a reviewer wrote into its summary when its `structured`
//! result states none, bound to the assignment Archon recorded beside it.

use archon_core::run::summary_json;
use serde_json::{Map, Value};

use super::RoleOutcome;

/// Opens a role result restated on one line, as a warm re-check gives it.
const RESULT_LABEL: &str = "Review result:";

/// `structured` replaced by the role verdict JSON `summary` carries: a `Review result:`
/// line, the summary's own JSON, or an object closing it after its last `VERDICT:` line.
/// `None` when `structured` states an outcome or findings, or the summary holds no verdict.
pub(super) fn summary_verdict(
    summary: &str,
    structured: Option<&Value>,
) -> Result<Option<Value>, String> {
    if structured.is_some_and(|data| states_outcome(data) || data.get("findings").is_some()) {
        return Ok(None);
    }
    let given = match labelled(summary).or_else(|| own_json(summary)) {
        Some(given) => given,
        None => match after_verdict_line(summary)? {
            Some(given) => given,
            None => return Ok(None),
        },
    };
    assert!(
        states_outcome(&given),
        "only a stated outcome replaces structured"
    );
    let bound = with_assignment(given, structured);
    assert!(
        bound.get("assigned_range").is_none_or(Value::is_object),
        "an assigned range is an object"
    );
    Ok(Some(bound))
}

fn states_outcome(data: &Value) -> bool {
    data.is_object() && (data.get("outcome").is_some() || data.get("verdict").is_some())
}

fn verdict_object(text: &str) -> Option<Value> {
    let data = serde_json::from_str::<Value>(text.trim()).ok()?;
    states_outcome(&data).then_some(data)
}

/// The last `Review result: {…}` line's object.
fn labelled(summary: &str) -> Option<Value> {
    let line = summary
        .lines()
        .map(str::trim)
        .rfind(|line| line.starts_with(RESULT_LABEL))?;
    verdict_object(&line[RESULT_LABEL.len()..])
}

/// The whole summary, its one fenced block or the object opening it, as JSON.
fn own_json(summary: &str) -> Option<Value> {
    summary_json(summary).filter(states_outcome)
}

/// The object that follows the last `VERDICT:` line and ends the summary; `Err`
/// when that line is unreadable or names another outcome than the object.
fn after_verdict_line(summary: &str) -> Result<Option<Value>, String> {
    let mut offset = 0;
    let mut found = None;
    for line in summary.split_inclusive('\n') {
        if line.trim_start().starts_with("VERDICT:") {
            found = Some((offset, offset + line.len()));
        }
        offset += line.len();
    }
    assert_eq!(offset, summary.len(), "every line is walked");
    let Some((start, end)) = found else {
        return Ok(None);
    };
    let Some(given) = verdict_object(&summary[end..]) else {
        return Ok(None);
    };
    let Some(line) = RoleOutcome::from_final_line(&summary[start..end]) else {
        return Err("unreadable verdict line".into());
    };
    match RoleOutcome::from_structured(Some(&given)) {
        Some(stated) if stated != line => Err(format!(
            "verdict line `{line}` disagrees with outcome `{stated}` in the JSON after it"
        )),
        _ => Ok(Some(given)),
    }
}

/// `given` with the role and range Archon assigned, taken from `structured`. A
/// range `given` states otherwise stays beside it, so the parse refuses a mismatch.
fn with_assignment(mut given: Value, structured: Option<&Value>) -> Value {
    let fields = given
        .as_object_mut()
        .expect("a stated verdict is an object");
    fields.remove("assigned_role");
    fields.remove("assigned_range");
    let Some(known) = structured.and_then(Value::as_object) else {
        return given;
    };
    if let Some(role) = known.get("assigned_role") {
        fields.insert("assigned_role".into(), role.clone());
    }
    let mut range = Map::new();
    for key in ["head", "base"] {
        let assigned = known.get("assigned_range").and_then(|r| r.get(key));
        let Some(assigned) = assigned.or_else(|| known.get(key)).filter(|v| !v.is_null()) else {
            continue;
        };
        match fields.get(key) {
            None | Some(Value::Null) => {
                fields.insert(key.into(), assigned.clone());
            }
            Some(stated) if stated != assigned => {
                range.insert(key.into(), assigned.clone());
            }
            Some(_) => {}
        }
    }
    if !range.is_empty() {
        fields.insert("assigned_range".into(), Value::Object(range));
    }
    given
}

#[cfg(test)]
mod tests {
    use super::super::{RoleOutcome, RoleVerdict, VerificationRole};
    use serde_json::{Value, json};

    const HEAD: &str = "40955168897bbd9d415ffdd84f5e742f50f4e40e";
    const BASE: &str = "2087897afeaff94fbdd40babaf3363b9a77c31cd";

    /// What Aether hands Archon for a reviewer that completed without `structured`.
    fn assigned(role: &str) -> Value {
        json!({"assigned_role": role, "head": HEAD, "base": BASE})
    }

    fn stated(role: &str, outcome: &str, findings: Value) -> Value {
        json!({"role": role, "outcome": outcome, "head": HEAD, "base": BASE,
            "findings": findings, "resolved_findings": []})
    }

    fn blocker() -> Value {
        json!([{"id": "F1", "blocking": true, "location": "api.py:28",
            "summary": "a malformed cursor raises TypeError", "evidence": "after=['x',1]"}])
    }

    fn advice() -> Value {
        json!([{"id": "R1", "blocking": false, "summary": "no fsync before replace"}])
    }

    fn parse(summary: &str, role: &str) -> Result<RoleVerdict, String> {
        RoleVerdict::parse("agt_reviewer", summary, Some(&assigned(role)))
    }

    #[test]
    fn a_verdict_object_closing_the_summary_after_its_verdict_line_is_read() {
        // haiku bundle-3 (no blank line) and bundle-8 / bundle-1 (a blank line).
        for (outcome, findings, gap) in [
            ("BLOCKED", blocker(), "\n"),
            ("ACCEPTED_WITH_RECOMMENDATIONS", advice(), "\n\n"),
        ] {
            let json = stated("code_reviewer", outcome, findings);
            let summary = format!("Prose: VERDICT {outcome}.\n\nVERDICT: {outcome}{gap}{json}");
            let parsed = parse(&summary, "code_reviewer").unwrap();
            assert_eq!(parsed.outcome.as_str(), outcome);
            assert_eq!(parsed.role, VerificationRole::CodeReviewer);
            assert_eq!(
                (parsed.head.as_str(), parsed.base.as_deref()),
                (HEAD, Some(BASE))
            );
            assert_eq!(parsed.findings.len(), 1);
            assert!(parsed.coverage_error.is_none());
        }
    }

    #[test]
    fn a_review_result_line_or_a_leading_object_before_the_verdict_line_is_read() {
        // haiku bundle-15 (lowercase outcome) and luna bundle-14 (implicit completion).
        let labelled = format!(
            "Prose.\n\nReview result: {}\n\nVERDICT: BLOCKED",
            stated("qa", "blocked", blocker())
        );
        let parsed = parse(&labelled, "qa").unwrap();
        assert_eq!(
            (parsed.role, parsed.outcome),
            (VerificationRole::Qa, RoleOutcome::Blocked)
        );
        assert!(parsed.findings[0].blocking);
        let leading = format!(
            "{}\n\nVERDICT: ACCEPTED",
            stated("code_reviewer", "ACCEPTED", json!([]))
        );
        let parsed = parse(&leading, "code_reviewer").unwrap();
        assert_eq!(parsed.outcome, RoleOutcome::Accepted);
        assert!(parsed.findings.is_empty() && parsed.coverage_error.is_none());
    }

    #[test]
    fn a_summary_verdict_is_held_to_its_verdict_line_and_its_assignment() {
        let accepted = stated("code_reviewer", "ACCEPTED", json!([]));
        let disagreeing = [
            format!("VERDICT: BLOCKED\n{accepted}"),
            format!("Review result: {accepted}\nVERDICT: BLOCKED"),
            format!("VERDICT: MAYBE\n{accepted}"),
        ];
        for summary in disagreeing {
            assert!(parse(&summary, "code_reviewer").is_err(), "{summary}");
        }
        assert!(parse(&format!("VERDICT: ACCEPTED\n{accepted}"), "qa").is_err());
        let elsewhere = json!({"assigned_role": "code_reviewer", "head": "abcdef1234567"});
        let summary = format!("VERDICT: ACCEPTED\n{accepted}");
        let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&elsewhere)).unwrap();
        assert!(read.coverage_error.is_some(), "another head than assigned");
        let advised = stated("code_reviewer", "ACCEPTED", blocker());
        let read = parse(&format!("VERDICT: ACCEPTED\n{advised}"), "code_reviewer").unwrap();
        assert_eq!(
            read.outcome,
            RoleOutcome::Blocked,
            "a listed blocker blocks"
        );
    }

    #[test]
    fn prose_glued_json_or_a_structured_verdict_is_never_replaced() {
        // luna bundle-14's QA: the object and its verdict words share a line.
        let glued = format!("{}Verdict: BLOCKED.", stated("qa", "BLOCKED", blocker()));
        assert!(parse(&glued, "qa").is_err());
        assert!(parse("No blocking findings.\n\nVERDICT: ACCEPTED", "qa").is_err());
        let mut structured = stated("code_reviewer", "BLOCKED", blocker());
        structured["assigned_role"] = json!("code_reviewer");
        let accepted = stated("code_reviewer", "ACCEPTED", json!([]));
        let summary = format!("Review result: {accepted}");
        let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&structured)).unwrap();
        assert_eq!(
            read.outcome,
            RoleOutcome::Blocked,
            "structured states the verdict"
        );
    }

    #[test]
    fn a_resolution_names_its_id_alone_or_before_its_evidence() {
        // luna bundle-10: `"R1: <evidence>"` resolved R1.
        let mut data = stated("code_reviewer", "ACCEPTED", json!([]));
        data["resolved_findings"] = json!(["R1: cursor positions are now validated", "agt_a:2"]);
        let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data)).unwrap();
        assert_eq!(read.resolved_findings, ["R1", "agt_a:2"]);
        for vague in ["Fixed the cursor bug", "R1 is fixed now", "R 1: fixed"] {
            data["resolved_findings"] = json!([vague]);
            let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data));
            assert!(read.is_err(), "{vague}");
        }
    }
}
