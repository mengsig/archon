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

/// The #622 merge-review probes: a complete structured acceptance must not stand when
/// its summary states another verdict or another role or range anywhere at top level.
#[test]
fn a_structured_acceptance_never_outvotes_its_own_summary() {
    const OTHER: &str = "1111111111111111111111111111111111111111";
    let data = accepted();
    let edited = |key: &str, value: Value| {
        let mut record = accepted();
        record[key] = value;
        record
    };
    let mut blocking = edited("outcome", json!("BLOCKED"));
    blocking["findings"] = json!([{"id": "B1", "blocking": true, "summary": "a bug"}]);
    let mut listed_blocker = accepted();
    listed_blocker["findings"] = json!([{"id": "B2", "blocking": true, "summary": "a bug"}]);
    for summary in [
        "VERDICT: BLOCKED\nFound a bug.\nVERDICT: ACCEPTED".to_owned(),
        "VERDICT: BLOCKED\n\nOn reflection the rest reads fine.".to_owned(),
        "**Verdict:** BLOCKED — a bug\n\nVERDICT: ACCEPTED".to_owned(),
        "Verdict: the change looks fine\nVERDICT: ACCEPTED".to_owned(),
        "VERDICT: ACCEPTED, pending CI\n\nVERDICT: ACCEPTED".to_owned(),
        format!(
            "Reviewed.\nReview result: {}\nVERDICT: ACCEPTED",
            edited("head", json!(OTHER))
        ),
        format!(
            "Reviewed.\nReview result: {}\nVERDICT: ACCEPTED",
            edited("base", json!(OTHER))
        ),
        format!(
            "Reviewed.\nReview result: {}\nVERDICT: ACCEPTED",
            edited("role", json!("qa"))
        ),
        format!(
            "Reviewed.\nReview result: {}\nVERDICT: ACCEPTED",
            edited("head", json!("HEAD"))
        ),
        format!("Reviewed.\nReview result: {blocking}\nVERDICT: ACCEPTED"),
        format!("Reviewed.\nReview result: {listed_blocker}\nVERDICT: ACCEPTED"),
        "Review result: see the structured record\nVERDICT: ACCEPTED".to_owned(),
        format!("VERDICT: BLOCKED\n```json\n{data}\n```"),
        format!("VERDICT: BLOCKED\n\n{data}\n"),
        // A blocking verdict at any depth leaves an acceptance ambiguous, examples too.
        "A quoted example:\n```\nVERDICT: BLOCKED\n```\nVERDICT: ACCEPTED".to_owned(),
        format!("```json\n{data}\nVERDICT: BLOCKED\n```\nDone."),
        "> VERDICT: BLOCKED\n\nVERDICT: ACCEPTED".to_owned(),
        "> VERDICT: BLOCKED was the old call\n\nVERDICT: ACCEPTED".to_owned(),
        "    VERDICT: FAIL\n\nVERDICT: ACCEPTED".to_owned(),
        "+ Verdict: BLOCKED\n\nVERDICT: ACCEPTED".to_owned(),
        "1. Verdict: BLOCKED\n\nVERDICT: ACCEPTED".to_owned(),
        format!("1. Verdict: BLOCKED\n\nReview result: {data}\nVERDICT: ACCEPTED"),
        // A blocking record at any depth contradicts the acceptance too.
        format!("Reviewed.\n```json\nReview result: {blocking}\n```\nVERDICT: ACCEPTED"),
        format!("Notes:\n  - Review result: {listed_blocker}\n\nVERDICT: ACCEPTED"),
        format!("> Review result: {blocking}\n\nVERDICT: ACCEPTED"),
        format!("Notes:\n\n    Review result: {blocking}\n\nVERDICT: ACCEPTED"),
        format!(
            "Reviewed.\n```json\n{}\n```\nVERDICT: ACCEPTED",
            serde_json::to_string_pretty(&listed_blocker).unwrap()
        ),
    ] {
        let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&data));
        assert!(read.is_err(), "must be unreadable: {summary}\n{read:?}");
    }
    for summary in [
        "VERDICT: ACCEPTED".to_owned(),
        "**Verdict:** Accepted.\n\nVERDICT: ACCEPTED".to_owned(),
        format!("Reviewed.\nReview result: {data}\nVERDICT: ACCEPTED"),
        format!(
            "Reviewed.\nReview result: {}\nVERDICT: ACCEPTED",
            edited("head", json!(&HEAD[..12]))
        ),
    ] {
        let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&data));
        assert!(read.is_ok_and(|v| v.outcome.is_accepted()), "{summary}");
    }
}

/// A verdict line counts only as top-level prose: one closing an unclosed fence or
/// lazily continuing a block quote is an example, never the reviewer's outcome.
#[test]
fn a_quoted_final_verdict_line_states_no_outcome() {
    let mut data = accepted();
    data.as_object_mut().unwrap().remove("outcome");
    for summary in [
        "Example of the format:\n```\nVERDICT: ACCEPTED",
        "> The format is\nVERDICT: ACCEPTED",
        "Notes:\n    VERDICT: ACCEPTED",
        "Examples:\n- VERDICT: ACCEPTED",
        "Examples:\n1. Verdict: ACCEPTED",
        "Done.\n**Verdict:** Accepted",
        "Done.\n## verdict: pass",
        "Done.\n* Verdict: accepted",
    ] {
        let read = RoleVerdict::parse("agt_reviewer", summary, Some(&data));
        assert!(read.is_err(), "no outcome stated: {summary}\n{read:?}");
    }
    let read = RoleVerdict::parse("agt_reviewer", "Fine.\nVERDICT: ACCEPTED", Some(&data));
    assert!(read.is_ok_and(|v| v.outcome.is_accepted()));
}

/// The #622 re-review probes: a text record must resolve exactly what its result resolves,
/// and a result with no base (a whole-change review) states no base in its text either.
#[test]
fn a_text_record_states_the_resolutions_and_range_its_result_does() {
    let mut data = accepted();
    data["resolved_findings"] = json!(["R1"]);
    let mut kept_open = data.clone();
    kept_open["resolved_findings"] = json!([{"id": "R1", "resolved": false}]);
    let mut none_resolved = data.clone();
    none_resolved["resolved_findings"] = json!([]);
    for record in [&kept_open, &none_resolved] {
        let summary = format!("Re-checked.\nReview result: {record}\nVERDICT: ACCEPTED");
        let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&data));
        assert!(read.is_err(), "resolutions disagree: {summary}\n{read:?}");
    }
    let summary = format!("Re-checked.\nReview result: {data}\nVERDICT: ACCEPTED");
    let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&data)).unwrap();
    assert_eq!(read.resolved_findings, ["R1"]);
    let mut whole = accepted();
    whole.as_object_mut().unwrap().remove("base");
    let summary = format!(
        "Reviewed.\nReview result: {}\nVERDICT: ACCEPTED",
        accepted()
    );
    let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&whole));
    assert!(
        read.is_err(),
        "a stated base is no whole-change review: {read:?}"
    );
    let summary = format!("Reviewed.\nReview result: {whole}\nVERDICT: ACCEPTED");
    let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&whole));
    assert!(read.is_ok_and(|v| v.base.is_none()));
}

/// A record at any depth may not reopen a finding the result resolves.
#[test]
fn a_nested_record_never_reopens_what_the_result_resolves() {
    let mut data = accepted();
    data["resolved_findings"] = json!(["R1"]);
    let mut reopened = accepted();
    reopened["resolved_findings"] = json!([{"id": "R1", "resolved": false}]);
    let mut open = accepted();
    open["unresolved_findings"] = json!(["R1"]);
    for record in [&reopened, &open] {
        let summary = format!("> Review result: {record}\n\nVERDICT: ACCEPTED");
        let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&data));
        assert!(read.is_err(), "a reopened finding: {summary}");
    }
    let summary = format!("> Review result: {data}\n\nVERDICT: ACCEPTED");
    let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&data));
    assert!(read.is_ok_and(|v| v.outcome.is_accepted()), "{summary}");
    let unable = json!({"verdict": "unable", "reason": "the sandbox failed"});
    assert!(
        !super::claims_blocker("", Some(&unable)),
        "unable is an outage"
    );
}

#[test]
fn blocking_records_at_depth_keep_the_review_owed() {
    let mut record = accepted();
    record["outcome"] = json!("BLOCKED");
    record["findings"] = json!([{"id": "B1", "blocking": true, "summary": "a bug"}]);
    assert_blocking_records([
        (
            "A",
            format!("Reviewed.\n```json\nReview result: {record}\n```"),
        ),
        ("B", format!("Reviewed.\n```json\n{record}\n```")),
        ("C", format!("Reviewed.\n  - Review result: {record}")),
        ("E/3", format!("> Review result: {record}")),
        ("4", format!("Reviewed.\n\n    Review result: {record}")),
    ]);

    let pretty = serde_json::to_string_pretty(&record).unwrap();
    let quoted = format!("> {}", pretty.replace('\n', "\n> "));
    let indented = format!("    {}", pretty.replace('\n', "\n    "));
    assert_blocking_records([
        ("CR4-2 quoted fence", format!("> ```json\n{quoted}\n> ```")),
        ("CR4-2 indent", format!("Reviewed.\n\n{indented}")),
        (
            "CR4-2 fenced label",
            format!("```json\nReview result:\n{pretty}\n```"),
        ),
        ("CR4-2 quoted label", format!("> Review result:\n{quoted}")),
    ]);

    let mut data = accepted();
    data["findings"] = json!([{"id": "N1", "blocking": false, "summary": "an advisory"}]);
    let pretty = serde_json::to_string_pretty(&data).unwrap();
    let quoted = format!("> {}", pretty.replace('\n', "\n> "));
    let summary = format!("> Review result:\n{quoted}\n\nVERDICT: ACCEPTED");
    assert!(!super::claims_blocker(&summary, Some(&data)));
    let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&data)).unwrap();
    assert!(read.outcome.is_accepted());
    assert_eq!(read.findings.len(), 1);
}

#[test]
fn an_open_id_cannot_be_overruled_by_an_acceptance() {
    let mut open = accepted();
    open["unresolved_findings"] = json!(["X1"]);
    let mut unresolved = accepted();
    unresolved["resolved_findings"] = json!([{"id": "X1", "resolved": false}]);
    assert_blocking_records([
        ("26 / CR4-1 top level", format!("Review result: {open}")),
        ("27 / CR4-1 quote", format!("> Review result: {unresolved}")),
        ("CR4-1 fenced", format!("```json\n{open}\n```")),
    ]);
}

#[test]
fn a_structured_open_id_cannot_be_overruled_by_an_acceptance() {
    let mut data = accepted();
    data["unresolved_findings"] = json!(["X1"]);
    let summary = "VERDICT: ACCEPTED";
    assert!(super::claims_blocker(summary, Some(&data)));
    let read = RoleVerdict::parse("agt_reviewer", summary, Some(&data));
    assert!(read.is_err(), "the open ID keeps the review owed: {read:?}");
}

fn assert_blocking_records(cases: impl IntoIterator<Item = (&'static str, String)>) {
    let data = accepted();
    let mut readable = Vec::new();
    let mut not_claimed = Vec::new();
    for (probe, record) in cases {
        let summary = format!("{record}\n\nVERDICT: ACCEPTED");
        if RoleVerdict::parse("agt_reviewer", &summary, Some(&data)).is_ok() {
            readable.push(probe);
        }
        if !super::claims_blocker(&summary, Some(&data)) {
            not_claimed.push(probe);
        }
    }
    assert!(
        readable.is_empty() && not_claimed.is_empty(),
        "readable despite a blocker: {readable:?}; missing blocker claim: {not_claimed:?}"
    );
}

/// A list item's verdict must agree with the outcome, but a list never states one.
#[test]
fn a_listed_verdict_must_agree_but_states_nothing() {
    let data = accepted();
    for summary in [
        "- Verdict: BLOCKED\n\nVERDICT: ACCEPTED",
        "Notes:\n* VERDICT: BLOCKED\nVERDICT: ACCEPTED",
        "- Verdict: BLOCKED because of data loss\nVERDICT: ACCEPTED",
        "- Verdict: BLOCKED (1 blocking finding)\n\nVERDICT: ACCEPTED",
        "* **Verdict:** **BLOCKED** - data loss",
        "## Review\n- Role: code_reviewer\n- Verdict: BLOCKED — the migration drops the index\n",
        "* Verdict: FAIL, tests do not pass\n\nVERDICT: PASS",
        "- Verdict: not accepted\nVERDICT: ACCEPTED",
    ] {
        let read = RoleVerdict::parse("agt_reviewer", summary, Some(&data));
        assert!(read.is_err(), "a listed blocker disagrees: {summary}");
    }
    for summary in [
        "- Verdict: PASS or FAIL\nVERDICT: ACCEPTED",
        "- Verdict: ACCEPTED\nVERDICT: ACCEPTED",
        "**Verdict:** Accepted\nVERDICT: ACCEPTED",
    ] {
        let read = RoleVerdict::parse("agt_reviewer", summary, Some(&data));
        assert!(read.is_ok_and(|v| v.outcome.is_accepted()), "{summary}");
    }
}

/// What reads as a blocker claim keeps an unreadable result owed rather than an outage.
#[test]
fn a_blocker_is_claimed_by_a_verdict_a_finding_or_a_record() {
    use super::claims_blocker;
    let mut listed = accepted();
    listed["findings"] = json!([{"id": "B1", "blocking": true, "summary": "a bug"}]);
    assert!(claims_blocker(
        "VERDICT: BLOCKED\nVERDICT: ACCEPTED",
        Some(&accepted())
    ));
    assert!(claims_blocker("VERDICT: ACCEPTED", Some(&listed)));
    let summary = format!("Review result: {listed}\nVERDICT: ACCEPTED");
    assert!(claims_blocker(&summary, None));
    assert!(claims_blocker("", Some(&json!({"verdict": "fail"}))));
    assert!(!claims_blocker("VERDICT: ACCEPTED", Some(&accepted())));
    for summary in [
        "> VERDICT: BLOCKED\nVERDICT: ACCEPTED".to_owned(),
        "```\nVERDICT: BLOCKED\n```\nVERDICT: ACCEPTED".to_owned(),
        "+ Verdict: BLOCKED\nVERDICT: ACCEPTED".to_owned(),
        format!("Review result: {{not json\nReview result: {listed}\nVERDICT: ACCEPTED"),
    ] {
        assert!(claims_blocker(&summary, None), "{summary}");
    }
    let mut open = accepted();
    open["unresolved_findings"] = json!(["R1"]);
    let mut flagged = accepted();
    flagged["findings"] = json!([{"id": "B3", "blocking": "true"}]);
    for structured in [json!({"outcome": "REJECTED"}), open, flagged] {
        assert!(claims_blocker("", Some(&structured)), "{structured}");
    }
    assert!(claims_blocker("VERDICT: BLOCKED - data loss", None));
    assert!(!claims_blocker(
        "- Verdict: PASS or FAIL\nVERDICT: ACCEPTED",
        Some(&accepted())
    ));
}
