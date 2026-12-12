use super::RoleVerdict;
use serde_json::{Value, json};

const HEAD: &str = "40955168897bbd9d415ffdd84f5e742f50f4e40e";
const BASE: &str = "2087897afeaff94fbdd40babaf3363b9a77c31cd";

fn accepted() -> Value {
    json!({"role": "code_reviewer", "outcome": "ACCEPTED", "head": HEAD, "base": BASE,
        "findings": [], "resolved_findings": []})
}

const BLOCKED_RECORD: &str = r#"{"outcome":"BLOCKED","findings":[{"id":"B1","blocking":true}]}"#;

fn refuses_summary_blocker(body: &str) {
    let summary = format!("{body}\n\nVERDICT: ACCEPTED");
    let role = RoleVerdict::parse("agt_reviewer", &summary, Some(&accepted())).unwrap_err();
    assert!(
        role.contains("summary claims a blocking finding or outcome"),
        "{role}"
    );
    let passed = json!({"verdict": "pass", "head": HEAD, "base": BASE, "findings": []});
    let plain =
        super::Verdict::read_result(&summary, Some(&passed), &Default::default()).unwrap_err();
    assert!(plain.contains("lists a blocking finding"), "{plain}");
}

#[test]
fn a_blocking_record_with_trailing_prose_disputes_acceptance() {
    refuses_summary_blocker(&format!("> Review result: {BLOCKED_RECORD} (round 1)"));
}

#[test]
fn a_blocking_record_in_a_fenced_array_disputes_acceptance() {
    refuses_summary_blocker(&format!("```json\n[{BLOCKED_RECORD}]\n```"));
}

#[test]
fn a_second_record_on_the_same_line_disputes_acceptance() {
    refuses_summary_blocker(&format!("> {} {BLOCKED_RECORD}", accepted()));
}

#[test]
fn a_bare_blocking_finding_disputes_acceptance() {
    refuses_summary_blocker(r#"> {"id":"B1","blocking":true}"#);
}

#[test]
fn a_blocked_outcome_nested_under_a_key_disputes_acceptance() {
    refuses_summary_blocker(r#"> {"review":{"outcome":"BLOCKED"}}"#);
}

#[test]
fn a_blocker_inside_a_malformed_outer_record_disputes_acceptance() {
    refuses_summary_blocker(
        "```json\n{,\n  \"outcome\": \"BLOCKED\",\n  \"findings\": [\n    {\"id\": \"B1\", \"blocking\": true}\n  ]\n}\n```",
    );
}

#[test]
fn nested_open_findings_dispute_acceptance() {
    for open in [
        r#"{"unresolved_findings":["B1"]}"#,
        r#"{"resolved_findings":[{"id":"B1","resolved":false}]}"#,
        r#"{"resolutions":[{"id":"B1","status":"pending"}]}"#,
    ] {
        refuses_summary_blocker(&format!("> {{\"review\": [\n> {open}\n> ]}}"));
    }
}

#[test]
fn duplicate_members_cannot_shadow_a_nested_blocker() {
    for record in [
        r#"> {"review":{"id":"B1","blocking":true},"revi\u0065w":{"findings":[]}}"#,
        r#"> [{"id":"B1","blocking":true,"blocking":false}]"#,
    ] {
        refuses_summary_blocker(record);
    }
}

#[test]
fn nested_legacy_verdict_aliases_dispute_acceptance() {
    for key in ["result", "status"] {
        let record = json!({"review": {key: "FAIL"}});
        refuses_summary_blocker(&format!("> {record}"));
    }
}

#[test]
fn a_stated_acceptance_with_a_structured_blocker_still_checks_the_summary() {
    let mut data = accepted();
    data["findings"] = json!([{
        "id":"B2","blocking":true,"summary":"Formatting",
        "location":"src/old.rs:1","category":"style"
    }]);
    let mut verdict = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data)).unwrap();
    assert!(
        !verdict.outcome.is_accepted(),
        "the structured finding blocks"
    );
    let scope = super::CarriedScope::new(
        BASE,
        (&["src/new.rs".into()], &["src/old.rs".into()]),
        Default::default(),
    );
    assert_eq!(verdict.freeze(&scope), ["B2"]);
    assert!(
        verdict.outcome.is_accepted(),
        "the style finding is outside scope"
    );

    let summary = format!("{BLOCKED_RECORD}\nVERDICT: ACCEPTED");
    let why = RoleVerdict::parse("agt_reviewer", &summary, Some(&data)).unwrap_err();
    assert!(
        why.contains("summary claims a blocking finding or outcome"),
        "{why}"
    );
}

#[test]
fn advisory_findings_and_prose_in_a_json_string_leave_acceptance_readable() {
    let report = json!({
        "findings": [{"id":"A1","blocking":false,"severity":"high","summary":"An advisory"}],
        "resolved_findings": [{"id":"B1","resolved":true,"status":"fixed"}],
        "evidence": BLOCKED_RECORD,
    });
    let summary = format!("> Review result: [{report}]\n\nVERDICT: ACCEPTED");
    let role = RoleVerdict::parse("agt_reviewer", &summary, Some(&accepted())).unwrap();
    assert!(role.outcome.is_accepted() && role.coverage_error.is_none());
    let passed = json!({"verdict": "pass", "head": HEAD, "base": BASE, "findings": []});
    let plain = super::Verdict::read_result(&summary, Some(&passed), &Default::default()).unwrap();
    assert!(plain.pass && plain.coverage_error.is_none());
}

#[test]
fn summary_examples_and_verdicts_require_the_reviewers_structured_findings() {
    let data = accepted();
    let assigned = json!({"assigned_role": "code_reviewer", "base": BASE, "head": HEAD});
    for summary in [
        format!("Here is an example. Review result: {data}"),
        format!("VERDICT: BLOCKED. Review result: {data}"),
        format!("Tests passed for an empty object {{}}. Review result: {data}"),
        format!("VERDICT: ACCEPTED\n\n{data}"),
        format!("{data}\nVERDICT: ACCEPTED"),
        format!("Example:\n```json\n{data}\n```"),
        format!("Outcome JSON: {data}"),
    ] {
        assert!(
            RoleVerdict::parse("agt_reviewer", &summary, Some(&assigned)).is_err(),
            "{summary}"
        );
    }
    let summary = "Verified empty input {}.\nVERDICT: ACCEPTED";
    let read = RoleVerdict::parse("agt_reviewer", summary, Some(&data)).unwrap();
    assert_eq!(
        (read.head.as_str(), read.base.as_deref()),
        (HEAD, Some(BASE))
    );
    assert!(read.outcome.is_accepted() && read.coverage_error.is_none());
}

#[test]
fn an_entry_listed_as_resolved_is_resolved_unless_it_says_otherwise() {
    // haiku bundle-22: objects under `resolved_findings` with evidence and no flag.
    let mut data = accepted();
    data["resolved_findings"] = json!([
        {"id": "R1", "evidence": "next_id is assigned after the check"},
        {"id": "R2", "status": "open"},
        {"id": "R3", "resolved": false},
        {"id": "R4", "resolved": true, "status": "open"},
    ]);
    let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data)).unwrap();
    assert_eq!(read.resolved_findings, ["R1"]);
    assert_eq!(read.unresolved_findings, ["R2", "R3", "R4"]);
    let mut data = accepted();
    data.as_object_mut().unwrap().remove("resolved_findings");
    data["resolutions"] = json!([{"id": "R1", "evidence": "a neutral list says neither"}]);
    let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data));
    assert!(read.is_err(), "a neutral resolution must state its status");
    for malformed in [
        json!({"id": "R1", "resolved": "false"}),
        json!({"id": "R1", "status": 5}),
        json!({"id": "R1", "status": 5, "resolved": true}),
        json!({"id": "R1", "status": "fixed", "resolved": "false"}),
    ] {
        let mut data = accepted();
        data["resolved_findings"] = json!([malformed]);
        let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data));
        assert!(
            read.is_err(),
            "a malformed flag never resolves: {malformed}"
        );
    }
}

#[test]
fn a_resolution_names_its_id_alone_or_before_its_evidence() {
    // luna bundle-10: `"R1: <evidence>"` resolved R1.
    let mut data = accepted();
    data["resolved_findings"] = json!(["R1: cursor positions are now validated", "agt_a:2"]);
    let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data)).unwrap();
    assert_eq!(read.resolved_findings, ["R1", "agt_a:2"]);
    for vague in ["Fixed the cursor bug", "R1 is fixed now", "R 1: fixed"] {
        data["resolved_findings"] = json!([vague]);
        let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data));
        assert!(read.is_err(), "{vague}");
    }
}
