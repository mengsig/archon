use super::RoleVerdict;
use serde_json::{Value, json};

const HEAD: &str = "40955168897bbd9d415ffdd84f5e742f50f4e40e";
const BASE: &str = "2087897afeaff94fbdd40babaf3363b9a77c31cd";

fn accepted() -> Value {
    json!({"role": "code_reviewer", "outcome": "ACCEPTED", "head": HEAD, "base": BASE,
        "findings": [], "resolved_findings": []})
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
