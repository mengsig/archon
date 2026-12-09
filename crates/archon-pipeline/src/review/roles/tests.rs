use super::*;
use archon_core::autonomy::ReviewLevel;
use serde_json::json;
use std::collections::BTreeSet;

const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";
const H3: &str = "3333333333333333333333333333333333333333";
const H4: &str = "4444444444444444444444444444444444444444";

fn linear_ancestor(a: &str, b: &str) -> Result<bool, String> {
    let order = [H1, H2, H3, H4];
    let pos = |h: &str| order.iter().position(|c| same_commit_id(c, h));
    Ok(match (pos(a), pos(b)) {
        (Some(i), Some(j)) => i <= j,
        _ => false,
    })
}

fn verdict_record(
    (agent, role, vendor): (&str, VerificationRole, &str),
    head: &str,
    outcome: RoleOutcome,
    findings: Vec<RoleFinding>,
    resolved: Vec<&str>,
    scope_paths: Vec<&str>,
) -> RoleReviewRecord {
    RoleReviewRecord {
        agent: agent.into(),
        stage_run: "stg_1".into(),
        role: Some(role),
        model: format!("{vendor}/model"),
        vendor: vendor.into(),
        head: Some(head.into()),
        base: match head {
            H2 => Some(H1.into()),
            H3 => Some(H2.into()),
            _ => None,
        },
        kind: RoleRecordKind::Verdict {
            outcome,
            findings,
            resolved_findings: resolved.into_iter().map(str::to_owned).collect(),
            unresolved_findings: Vec::new(),
            scope_paths: scope_paths.into_iter().map(str::to_owned).collect(),
        },
    }
}

fn finding(id: &str, role: VerificationRole, blocking: bool, loc: &str) -> RoleFinding {
    RoleFinding {
        id: id.into(),
        role,
        blocking,
        summary: format!("issue {id}"),
        location: Some(loc.into()),
        evidence: Some("repro".into()),
    }
}

#[test]
fn role_selection_honours_level_minimums_vendor_diversity_and_code_reviewer_rule() {
    use VerificationRole::{CodeReviewer, Qa, Tester};
    let assignment = |role, vendor: &str| RoleAssignment {
        role,
        vendor: vendor.into(),
    };
    let code = assignment(CodeReviewer, "alpha");
    let qa = assignment(Qa, "alpha");
    let standard = SelectionCheck {
        level: ReviewLevel::Standard,
        touches_code: true,
        multiple_vendors_available: true,
    };
    let strict = SelectionCheck {
        level: ReviewLevel::Strict,
        ..standard
    };
    assert!(
        validate_selection(
            &[],
            SelectionCheck {
                level: ReviewLevel::None,
                ..standard
            }
        )
        .is_ok()
    );
    assert!(validate_selection(std::slice::from_ref(&qa), standard).is_err());
    assert!(validate_selection(std::slice::from_ref(&code), standard).is_ok());
    assert!(
        validate_selection(
            &[qa],
            SelectionCheck {
                touches_code: false,
                ..standard
            }
        )
        .is_ok()
    );
    assert!(is_docs_only(&["docs/configuration.md", "README.md"]));
    assert!(!is_docs_only(&["docs/configuration.md", "src/lib.rs"]));
    assert!(validate_selection(std::slice::from_ref(&code), strict).is_err());
    let same_vendor = [code.clone(), assignment(Tester, "alpha")];
    assert!(validate_selection(&same_vendor, strict).is_err());
    assert!(
        validate_selection(
            &same_vendor,
            SelectionCheck {
                multiple_vendors_available: false,
                ..strict
            }
        )
        .is_ok()
    );
    assert!(validate_selection(&[code.clone(), assignment(Tester, "beta")], strict).is_ok());
    assert!(validate_selection(&[code.clone(), code], standard).is_err());
}

#[test]
fn recommendations_never_trigger_a_fix_cycle() {
    let data = json!({
        "role": "code_reviewer",
        "outcome": "ACCEPTED_WITH_RECOMMENDATIONS",
        "head": H1,
        "findings": [
            {"id": "CR-1", "summary": "prefer a helper function", "location": "src/lib.rs:12"}
        ]
    });
    let verdict = RoleVerdict::parse(
        "agt_cr",
        "Looks good.\nVERDICT: ACCEPTED_WITH_RECOMMENDATIONS",
        Some(&data),
    )
    .unwrap();
    assert_eq!(verdict.outcome, RoleOutcome::AcceptedWithRecommendations);
    assert!(!verdict.findings[0].blocking);
    assert!(verdict.to_verdict().pass);

    let mut ledger = ReviewBudgetLedger::default();
    ledger.record_outcome(verdict_record(
        ("agt_cr", VerificationRole::CodeReviewer, "claude-code"),
        H1,
        RoleOutcome::AcceptedWithRecommendations,
        verdict.findings,
        vec![],
        vec![],
    ));
    let eval = evaluate_role_rounds(
        &ledger,
        H1,
        SelectionCheck {
            level: ReviewLevel::Standard,
            touches_code: true,
            multiple_vendors_available: false,
        },
        &[],
        linear_ancestor,
        |_, _| Ok(vec![]),
    )
    .unwrap();
    assert!(eval.passed);
    assert!(eval.open_blockers.is_empty());
    assert!(eval.roles_needing_recheck.is_empty());
    assert_eq!(eval.recommendations.len(), 1);
}

fn evaluate_fix(ledger: &ReviewBudgetLedger, changed: &[&str]) -> RoleEvaluation {
    let strict = SelectionCheck {
        level: ReviewLevel::Strict,
        touches_code: true,
        multiple_vendors_available: true,
    };
    evaluate_role_rounds(ledger, H2, strict, &[], linear_ancestor, |_, _| {
        Ok(changed.iter().map(|s| s.to_string()).collect())
    })
    .unwrap()
}

#[test]
fn only_blocking_roles_recheck_when_fix_stays_outside_accepted_scopes() {
    let mut ledger = ReviewBudgetLedger::default();
    ledger.record_outcome(verdict_record(
        ("agt_cr", VerificationRole::CodeReviewer, "claude-code"),
        H1,
        RoleOutcome::Blocked,
        vec![finding(
            "CR-1",
            VerificationRole::CodeReviewer,
            true,
            "src/internal.rs:40",
        )],
        vec![],
        vec![],
    ));
    ledger.record_outcome(verdict_record(
        ("agt_qa", VerificationRole::Qa, "codex"),
        H1,
        RoleOutcome::Accepted,
        vec![],
        vec![],
        vec!["docs/guide.md"],
    ));
    ledger.record_outcome(verdict_record(
        ("agt_t", VerificationRole::Tester, "codex"),
        H1,
        RoleOutcome::Accepted,
        vec![],
        vec![],
        vec!["tests/e2e.rs"],
    ));

    // Lead commits H2 fixing only src/internal.rs (does not touch docs or tests).
    let before_recheck = evaluate_fix(&ledger, &["src/internal.rs"]);
    assert!(!before_recheck.passed);
    assert_eq!(
        before_recheck.roles_needing_recheck,
        BTreeSet::from([VerificationRole::CodeReviewer])
    );

    // Only CodeReviewer re-checks on H2 and resolves CR-1.
    ledger.record_outcome(verdict_record(
        ("agt_cr", VerificationRole::CodeReviewer, "claude-code"),
        H2,
        RoleOutcome::Accepted,
        vec![],
        vec!["CR-1"],
        vec![],
    ));
    let after_recheck = evaluate_fix(&ledger, &["src/internal.rs"]);
    assert!(after_recheck.passed);
    assert!(after_recheck.roles_needing_recheck.is_empty());
    assert!(after_recheck.open_blockers.is_empty());
}

#[test]
fn acceptance_is_invalidated_when_fix_touches_accepted_role_scope() {
    let mut ledger = ReviewBudgetLedger::default();
    // CodeReviewer accepted H1, QA blocked on H1.
    ledger.record_outcome(verdict_record(
        ("agt_cr", VerificationRole::CodeReviewer, "claude-code"),
        H1,
        RoleOutcome::Accepted,
        vec![],
        vec![],
        vec![],
    ));
    ledger.record_outcome(verdict_record(
        ("agt_qa", VerificationRole::Qa, "codex"),
        H1,
        RoleOutcome::Blocked,
        vec![finding(
            "QA-1",
            VerificationRole::Qa,
            true,
            "docs/configuration.md:10",
        )],
        vec![],
        vec!["docs/configuration.md"],
    ));
    ledger.record_outcome(verdict_record(
        ("agt_t", VerificationRole::Tester, "codex"),
        H1,
        RoleOutcome::Accepted,
        vec![],
        vec![],
        vec!["tests/smoke.rs"],
    ));

    // Fix H2 edits code AND tests/smoke.rs, materially touching CodeReviewer & Tester scopes.
    ledger.record_outcome(verdict_record(
        ("agt_qa", VerificationRole::Qa, "codex"),
        H2,
        RoleOutcome::Accepted,
        vec![],
        vec!["QA-1"],
        vec!["docs/configuration.md"],
    ));
    let eval = evaluate_fix(&ledger, &["src/engine.rs", "tests/smoke.rs"]);
    assert!(!eval.passed);
    assert_eq!(
        eval.roles_needing_recheck,
        BTreeSet::from([VerificationRole::CodeReviewer, VerificationRole::Tester])
    );
    assert!(matches!(
        eval.role_states[&VerificationRole::CodeReviewer],
        RoleStatus::Invalidated { .. }
    ));
    assert!(matches!(
        eval.role_states[&VerificationRole::Tester],
        RoleStatus::Invalidated { .. }
    ));
}

#[test]
fn persistent_budget_caps_at_three_reviewed_heads_and_infra_spends_no_head() {
    let mut ledger = ReviewBudgetLedger::default();
    // Infra failure spends spawn count, NOT a reviewed head.
    ledger.record_outcome(RoleReviewRecord {
        agent: "agt_infra".into(),
        stage_run: "stg_1".into(),
        role: Some(VerificationRole::CodeReviewer),
        model: "codex/model".into(),
        vendor: "codex".into(),
        head: Some(H1.into()),
        base: None,
        kind: RoleRecordKind::Infra {
            reason: "crashed".into(),
        },
    });
    assert_eq!(ledger.reviewed_heads.len(), 0);
    assert_eq!(ledger.spawned_reviewers.len(), 1);
    assert!(ledger.has_only_infra());

    for (agent, head) in [("agt_1", H1), ("agt_2", H2), ("agt_3", H3)] {
        assert!(ledger.can_review_head(head));
        ledger.record_outcome(verdict_record(
            (agent, VerificationRole::CodeReviewer, "claude-code"),
            head,
            RoleOutcome::Blocked,
            vec![finding(
                "CR-1",
                VerificationRole::CodeReviewer,
                true,
                "src/a.rs:1",
            )],
            vec![],
            vec![],
        ));
    }
    assert_eq!(ledger.reviewed_heads.len(), 3);
    assert_eq!(ledger.fix_batches, 2);
    assert!(ledger.is_exhausted());
    assert!(!ledger.can_review_head(H4));
    assert!(!ledger.has_only_infra());
}

#[test]
fn conflicting_or_malformed_replies_are_infrastructure() {
    let data = json!({"role":"tester", "head":H1, "outcome":"ACCEPTED", "findings":[]});
    assert!(RoleVerdict::parse("reader", "VERDICT: FAIL", Some(&data)).is_err());
    let mut malformed = data.clone();
    malformed["findings"] = json!([{"summary":"regression", "blocking":"yes"}]);
    assert!(RoleVerdict::parse("reader", "VERDICT: ACCEPTED", Some(&malformed)).is_err());
    malformed = data;
    malformed["outcome"] = json!("unknown");
    assert!(RoleVerdict::parse("reader", "VERDICT: ACCEPTED", Some(&malformed)).is_err());
}

#[test]
fn resolving_a_blocker_requires_a_delta_that_includes_the_fix() {
    let role = VerificationRole::CodeReviewer;
    let reader = ("reader", role, "vendor");
    let mut ledger = ReviewBudgetLedger::default();
    ledger.record_outcome(verdict_record(
        reader,
        H1,
        RoleOutcome::Blocked,
        vec![finding("CR-1", role, true, "src/lib.rs:3")],
        vec![],
        vec![],
    ));
    for base in [None, Some(H2.to_owned()), Some(H1.to_owned())] {
        let mut history = ledger.clone();
        let mut fix = verdict_record(
            reader,
            H3,
            RoleOutcome::Accepted,
            vec![],
            vec!["CR-1"],
            vec![],
        );
        fix.base = base.clone();
        history.record_outcome(fix);
        let eval = evaluate_role_rounds(
            &history,
            H3,
            SelectionCheck {
                level: ReviewLevel::Standard,
                touches_code: true,
                multiple_vendors_available: false,
            },
            &[],
            linear_ancestor,
            |_, _| Ok(vec![]),
        )
        .unwrap();
        assert_eq!(eval.passed, base.as_deref() == Some(H1));
        assert_eq!(eval.open_blockers.is_empty(), eval.passed);
    }
}

#[test]
fn a_readable_verdict_without_a_role_label_counts_as_the_code_review() {
    for (summary, data) in [
        (
            "Looks good.\nVERDICT: ACCEPTED_WITH_RECOMMENDATIONS",
            json!({"outcome": "ACCEPTED_WITH_RECOMMENDATIONS", "head": H1, "findings": []}),
        ),
        (
            "Nothing found.",
            json!({"outcome": "pass", "head": H1, "findings": []}),
        ),
        (
            "VERDICT: ACCEPTED",
            json!({"assigned_role": "reviewer", "head": H1, "findings": []}),
        ),
    ] {
        let verdict = RoleVerdict::parse("agt_cr", summary, Some(&data)).unwrap();
        assert_eq!(verdict.role, VerificationRole::CodeReviewer, "{data}");
        assert!(verdict.outcome.is_accepted(), "{data}");
        assert_eq!((verdict.head.as_str(), verdict.coverage_error), (H1, None));
    }
    let named = json!({"role": "tester", "assigned_role": "qa", "outcome": "ACCEPTED",
        "head": H1, "findings": []});
    assert!(RoleVerdict::parse("agt_t", "VERDICT: ACCEPTED", Some(&named)).is_err());
}

#[test]
fn a_role_is_read_from_the_top_level_a_nested_review_or_the_assignment() {
    let read = |summary: &str, labels: Value| {
        let mut data = json!({"outcome": "ACCEPTED", "head": H1, "findings": []});
        for (key, value) in labels.as_object().expect("role labels") {
            data[key] = value.clone();
        }
        RoleVerdict::parse("agt_r", summary, Some(&data)).map(|v| v.role)
    };
    use VerificationRole::*;
    for (labels, role) in [
        (json!({"role": "qa"}), Qa),
        (json!({"review": {"role": "qa"}}), Qa),
        (
            json!({"role": "reviewer", "review": {"role": "tester"}}),
            Tester,
        ),
        (
            json!({"role": "review_agent", "review": {"role": "qa"}}),
            Qa,
        ),
        (json!({"role": "qa", "review": {"role": "tester"}}), Qa),
        (json!({"role": "reviewer", "assigned_role": "qa"}), Qa),
        (json!({"review": {"verdict": "pass"}}), CodeReviewer),
        (json!({"role": "reviewer"}), CodeReviewer),
        (json!({"role": ""}), CodeReviewer),
        (json!({"role": 7}), CodeReviewer),
        (json!({"role": "documentation_editor"}), CodeReviewer),
    ] {
        assert_eq!(
            read("VERDICT: ACCEPTED", labels.clone()),
            Ok(role),
            "{labels}"
        );
    }
    let prose = "Role: qa\nVERDICT: ACCEPTED";
    assert_eq!(read(prose, json!({})), Ok(CodeReviewer), "never from prose");
    for (labels, bound) in [
        (
            json!({"role": "code_reviewer", "assigned_role": "documentation_editor"}),
            None,
        ),
        (
            json!({"review": {"role": "qa"}, "assigned_role": "code_reviewer"}),
            Some(CodeReviewer),
        ),
        (json!({"role": "tester", "assigned_role": "qa"}), Some(Qa)),
    ] {
        assert!(
            read("VERDICT: ACCEPTED", labels.clone()).is_err(),
            "{labels}"
        );
        // A conflict stays bound to its assignment so a correction can repair it.
        assert_eq!(
            VerificationRole::of_result(Some(&labels)),
            bound,
            "{labels}"
        );
    }
}

#[test]
fn role_labels_with_markup_or_a_description_are_read() {
    for (raw, role) in [
        ("`qa`", VerificationRole::Qa),
        ("**tester**", VerificationRole::Tester),
        (
            "code reviewer (logic, security)",
            VerificationRole::CodeReviewer,
        ),
        ("QA \u{2014} brief check", VerificationRole::Qa),
        ("\"code_reviewer\"", VerificationRole::CodeReviewer),
    ] {
        assert_eq!(VerificationRole::parse(raw), Some(role), "{raw}");
    }
    assert_eq!(VerificationRole::parse("reviewer"), None);
}

#[test]
fn an_accepted_verdict_that_lists_a_blocker_counts_as_blocked() {
    let blocker = json!([{"id": "QA-1", "blocking": true, "summary": "brief not met"}]);
    let unresolved = json!([{"id": "QA-0", "resolved": false}]);
    for (findings, resolved) in [(blocker, json!([])), (json!([]), unresolved)] {
        let data = json!({"role": "qa", "outcome": "ACCEPTED", "head": H1,
            "findings": findings, "resolved_findings": resolved});
        let verdict = RoleVerdict::parse("agt_qa", "VERDICT: ACCEPTED", Some(&data)).unwrap();
        assert_eq!(verdict.outcome, RoleOutcome::Blocked, "{data}");
        assert_eq!(verdict.findings.len(), findings_len(&data));
        assert!(!verdict.to_verdict().pass, "{data}");
    }
}

fn findings_len(data: &Value) -> usize {
    data["findings"].as_array().map_or(0, Vec::len)
}

/// A code-review verdict at `head` that read from `base`, which is the whole
/// change when `base` is the fork point `H1`.
fn code_review_at(
    agent: &str,
    (base, head): (&str, &str),
    outcome: RoleOutcome,
    blocker: Option<&str>,
    resolved: Vec<&str>,
) -> RoleReviewRecord {
    let role = VerificationRole::CodeReviewer;
    let findings = blocker
        .map(|id| vec![finding(id, role, true, "src/lib.rs:7")])
        .unwrap_or_default();
    let mut record = verdict_record(
        (agent, role, "vendor"),
        head,
        outcome,
        findings,
        resolved,
        vec![],
    );
    record.base = Some(base.into());
    record
}

fn evaluate_change(ledger: &ReviewBudgetLedger, head: &str) -> RoleEvaluation {
    let standard = SelectionCheck {
        level: ReviewLevel::Standard,
        touches_code: true,
        multiple_vendors_available: false,
    };
    let forks = [H1.to_owned()];
    evaluate_role_rounds(ledger, head, standard, &forks, linear_ancestor, |_, _| {
        Ok(vec![])
    })
    .unwrap()
}

/// Round 1 blocks with X; round 2, a delta, blocks with Y and is silent on X.
fn two_blocked_rounds() -> ReviewBudgetLedger {
    let mut ledger = ReviewBudgetLedger::default();
    let first = code_review_at("agt_r1", (H1, H2), RoleOutcome::Blocked, Some("X"), vec![]);
    let second = code_review_at("agt_r2", (H2, H3), RoleOutcome::Blocked, Some("Y"), vec![]);
    assert!(ledger.record_outcome(first) && ledger.record_outcome(second));
    let eval = evaluate_change(&ledger, H3);
    assert_eq!(eval.open_blockers.len(), 2, "both blockers are open");
    ledger
}

#[test]
fn a_whole_change_acceptance_at_the_latest_head_resolves_earlier_blockers_it_does_not_raise() {
    let mut ledger = two_blocked_rounds();
    let accepted = RoleOutcome::AcceptedWithRecommendations;
    ledger.record_outcome(code_review_at(
        "agt_r3",
        (H1, H4),
        accepted,
        None,
        vec!["Y"],
    ));
    let eval = evaluate_change(&ledger, H4);
    assert!(eval.open_blockers.is_empty(), "{:?}", eval.open_blockers);
    assert!(eval.passed);
}

#[test]
fn a_delta_acceptance_resolves_only_the_blockers_it_names() {
    let mut ledger = two_blocked_rounds();
    let accepted = RoleOutcome::AcceptedWithRecommendations;
    ledger.record_outcome(code_review_at(
        "agt_r3",
        (H3, H4),
        accepted,
        None,
        vec!["Y"],
    ));
    let eval = evaluate_change(&ledger, H4);
    let open: Vec<&str> = eval
        .open_blockers
        .keys()
        .map(|(_, id)| id.as_str())
        .collect();
    assert_eq!(open, ["X"]);
    assert!(!eval.passed);
}

#[test]
fn a_whole_change_acceptance_of_an_older_head_resolves_no_blocker_of_a_newer_head() {
    let mut ledger = ReviewBudgetLedger::default();
    ledger.record_outcome(code_review_at(
        "agt_r1",
        (H1, H3),
        RoleOutcome::Blocked,
        Some("X"),
        vec![],
    ));
    ledger.record_outcome(code_review_at(
        "agt_r2",
        (H1, H2),
        RoleOutcome::Accepted,
        None,
        vec![],
    ));
    let eval = evaluate_change(&ledger, H3);
    let open: Vec<&str> = eval
        .open_blockers
        .keys()
        .map(|(_, id)| id.as_str())
        .collect();
    assert_eq!(open, ["X"]);
    assert!(!eval.passed);
}

#[test]
fn a_late_whole_change_acceptance_of_an_older_head_resolves_nothing_a_newer_review_left_open() {
    let mut ledger = ReviewBudgetLedger::default();
    ledger.record_outcome(code_review_at(
        "agt_r1",
        (H1, H2),
        RoleOutcome::Blocked,
        Some("X"),
        vec![],
    ));
    ledger.record_outcome(code_review_at(
        "agt_r2",
        (H2, H4),
        RoleOutcome::Accepted,
        None,
        vec![],
    ));
    let before = evaluate_change(&ledger, H4);
    assert!(!before.passed, "the H4 delta left X open");
    ledger.record_outcome(code_review_at(
        "agt_r3",
        (H1, H3),
        RoleOutcome::Accepted,
        None,
        vec![],
    ));
    let after = evaluate_change(&ledger, H4);
    assert_eq!(after.open_blockers, before.open_blockers);
    assert!(!after.passed);
}

#[test]
fn a_whole_change_acceptance_of_an_older_head_resolves_nothing_extra_at_a_newer_head() {
    let mut ledger = ReviewBudgetLedger::default();
    ledger.record_outcome(code_review_at(
        "agt_r1",
        (H1, H2),
        RoleOutcome::Blocked,
        Some("X"),
        vec![],
    ));
    ledger.record_outcome(code_review_at(
        "agt_r2",
        (H1, H3),
        RoleOutcome::Accepted,
        None,
        vec![],
    ));
    assert!(evaluate_change(&ledger, H3).passed, "it resolves X at H3");
    let eval = evaluate_change(&ledger, H4);
    let open: Vec<&str> = eval
        .open_blockers
        .keys()
        .map(|(_, id)| id.as_str())
        .collect();
    assert_eq!(open, ["X"], "it resolves nothing unnamed at H4");
    assert!(!eval.passed);
}

#[test]
fn repeated_late_whole_review_must_keep_newer_blocker() {
    let mut ledger = ReviewBudgetLedger::default();
    for row in [
        code_review_at("r1", (H1, H2), RoleOutcome::Blocked, Some("X"), vec![]),
        code_review_at("r2", (H2, H4), RoleOutcome::Accepted, None, vec![]),
        code_review_at("r3", (H1, H3), RoleOutcome::Accepted, None, vec![]),
    ] {
        assert!(ledger.record_outcome(row));
    }
    assert!(!evaluate_change(&ledger, H4).passed);
    assert!(ledger.record_outcome(code_review_at(
        "r4",
        (H1, H3),
        RoleOutcome::Accepted,
        None,
        vec![]
    )));
    let result = evaluate_change(&ledger, H4);
    assert!(
        !result.passed,
        "H4 passed={} with open={:?}",
        result.passed, result.open_blockers
    );
}

#[test]
fn named_late_whole_review_must_keep_newer_blocker() {
    let mut ledger = ReviewBudgetLedger::default();
    for row in [
        code_review_at("r1", (H1, H2), RoleOutcome::Blocked, Some("X"), vec![]),
        code_review_at("r2", (H2, H4), RoleOutcome::Accepted, None, vec![]),
    ] {
        assert!(ledger.record_outcome(row));
    }
    assert!(!evaluate_change(&ledger, H4).passed);
    assert!(ledger.record_outcome(code_review_at(
        "r3",
        (H1, H3),
        RoleOutcome::Accepted,
        None,
        vec!["X"]
    )));
    let result = evaluate_change(&ledger, H4);
    assert!(
        !result.passed,
        "H4 passed={} with open={:?}",
        result.passed, result.open_blockers
    );
}

/// The chain fork H1 → A=H2 → B=H3 → C=H4: a whole read of A raises R1, a delta
/// A→B resolves it when `fixed`, and a delta A→C reads past B.
fn chain_a_b_c(fixed: bool) -> [RoleReviewRecord; 3] {
    let resolved = if fixed { vec!["R1"] } else { vec![] };
    let accepted = RoleOutcome::Accepted;
    [
        code_review_at("agt_a", (H1, H2), RoleOutcome::Blocked, Some("R1"), vec![]),
        code_review_at("agt_b", (H2, H3), accepted, None, resolved),
        code_review_at("agt_c", (H2, H4), accepted, None, vec![]),
    ]
}

/// Every delta lands before a newer review of its role reads past it: forward,
/// reverse, and the mixed orders where waiting deltas meet their anchor together.
const LEDGER_ORDERS: [[usize; 3]; 4] = [[0, 1, 2], [2, 1, 0], [1, 2, 0], [1, 0, 2]];

fn evaluate_in_order(records: &[RoleReviewRecord; 3], order: [usize; 3]) -> RoleEvaluation {
    let mut ledger = ReviewBudgetLedger::default();
    for index in order {
        assert!(ledger.record_outcome(records[index].clone()));
    }
    evaluate_change(&ledger, H4)
}

#[test]
fn ledger_order_cannot_drop_a_delta_s_resolution() {
    let records = chain_a_b_c(true);
    for order in LEDGER_ORDERS {
        let eval = evaluate_in_order(&records, order);
        assert!(
            eval.open_blockers.is_empty(),
            "{order:?}: {:?}",
            eval.open_blockers
        );
        assert!(
            eval.unanchored.is_empty(),
            "{order:?}: {:?}",
            eval.unanchored
        );
        assert!(eval.passed, "{order:?}");
    }
}

#[test]
fn a_chain_that_never_resolves_its_blocker_is_refused_in_every_ledger_order() {
    let records = chain_a_b_c(false);
    let all_orders = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    for order in all_orders {
        let eval = evaluate_in_order(&records, order);
        let open: Vec<&str> = eval
            .open_blockers
            .keys()
            .map(|(_, id)| id.as_str())
            .collect();
        assert_eq!(open, ["R1"], "{order:?}");
        assert!(!eval.passed, "{order:?}");
    }
}

/// A delta A→C by `agent` that explicitly leaves R1 unresolved and raises nothing.
fn unresolved_at_c(agent: &str) -> RoleReviewRecord {
    let mut record = code_review_at(agent, (H2, H4), RoleOutcome::Blocked, None, vec![]);
    let RoleRecordKind::Verdict {
        unresolved_findings,
        ..
    } = &mut record.kind
    else {
        unreachable!("code_review_at builds a verdict");
    };
    unresolved_findings.push("R1".into());
    record
}

#[test]
fn a_blocker_a_newer_review_leaves_unresolved_stays_open_in_every_ledger_order() {
    let [a, b, _] = chain_a_b_c(true);
    let silent = code_review_at("agt_c2", (H2, H4), RoleOutcome::Accepted, None, vec![]);
    let c = unresolved_at_c("agt_c");
    let ledgers = [
        vec![a.clone(), b.clone(), c.clone()],
        vec![c.clone(), b.clone(), a.clone()],
        vec![a.clone(), b.clone(), c.clone(), silent.clone()],
        vec![c, silent, b, a],
    ];
    for records in ledgers {
        let mut ledger = ReviewBudgetLedger::default();
        for record in records {
            assert!(ledger.record_outcome(record));
        }
        assert!(ledger.validate().is_ok());
        let eval = evaluate_change(&ledger, H4);
        let open: Vec<&str> = eval
            .open_blockers
            .keys()
            .map(|(_, id)| id.as_str())
            .collect();
        assert_eq!(open, ["R1"], "{:?}", ledger.records);
        assert!(!eval.passed);
    }
}

#[test]
fn a_delta_landing_after_a_newer_review_read_past_it_resolves_nothing() {
    let records = chain_a_b_c(true);
    for order in [[0, 2, 1], [2, 0, 1]] {
        let eval = evaluate_in_order(&records, order);
        assert!(
            eval.open_blockers
                .contains_key(&(VerificationRole::CodeReviewer, "R1".into())),
            "{order:?}"
        );
        assert!(!eval.passed, "{order:?}");
    }
}

#[test]
fn a_silent_whole_acceptance_cannot_clear_a_blocker_left_unresolved_at_its_head() {
    let [a, b, _] = chain_a_b_c(true);
    let c = unresolved_at_c("agt_c");
    let whole = code_review_at("agt_whole", (H1, H4), RoleOutcome::Accepted, None, vec![]);
    let records = [a, b, c, whole];
    for order in [[0, 1, 2, 3], [0, 2, 1, 3], [2, 0, 1, 3], [2, 1, 0, 3]] {
        let mut ledger = ReviewBudgetLedger::default();
        for index in order {
            assert!(ledger.record_outcome(records[index].clone()));
        }
        assert!(ledger.validate().is_ok());
        let eval = evaluate_change(&ledger, H4);
        let open: Vec<&str> = eval
            .open_blockers
            .keys()
            .map(|(_, id)| id.as_str())
            .collect();
        assert_eq!(open, ["R1"], "{order:?}");
        assert!(!eval.passed, "{order:?}");
    }
}

#[test]
fn a_reopened_blocker_resolves_by_a_later_delta_that_names_it() {
    let mut ledger = ReviewBudgetLedger::default();
    let mut reopen = code_review_at("agt_b2", (H2, H3), RoleOutcome::Blocked, None, vec![]);
    let RoleRecordKind::Verdict {
        unresolved_findings,
        ..
    } = &mut reopen.kind
    else {
        unreachable!("code_review_at builds a verdict");
    };
    unresolved_findings.push("R1".into());
    let [a, b, _] = chain_a_b_c(true);
    let fix = code_review_at("agt_c", (H3, H4), RoleOutcome::Accepted, None, vec!["R1"]);
    for record in [a, b, reopen] {
        assert!(ledger.record_outcome(record));
    }
    assert!(!evaluate_change(&ledger, H3).passed, "R1 is reopened at B");
    assert!(ledger.record_outcome(fix));
    let eval = evaluate_change(&ledger, H4);
    assert!(eval.open_blockers.is_empty(), "{:?}", eval.open_blockers);
    assert!(eval.passed);
}
