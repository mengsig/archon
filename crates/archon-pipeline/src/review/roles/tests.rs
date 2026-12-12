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
        category: None,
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
            unreadable: false,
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

/// Every ordering of `0..len`, so a test can record a ledger in each.
fn permutations(len: usize) -> Vec<Vec<usize>> {
    let mut orders = vec![Vec::new()];
    for next in 0..len {
        orders = orders
            .into_iter()
            .flat_map(|order: Vec<usize>| {
                (0..=order.len()).map(move |at| {
                    let mut longer = order.clone();
                    longer.insert(at, next);
                    longer
                })
            })
            .collect();
    }
    orders
}

/// `records` recorded in `order` into a valid ledger, evaluated at H4.
fn evaluate_in_order(records: &[RoleReviewRecord], order: &[usize]) -> RoleEvaluation {
    let mut ledger = ReviewBudgetLedger::default();
    for &index in order {
        assert!(ledger.record_outcome(records[index].clone()));
    }
    assert!(ledger.validate().is_ok(), "{order:?}");
    evaluate_change(&ledger, H4)
}

fn open_ids(eval: &RoleEvaluation) -> Vec<&str> {
    eval.open_blockers
        .keys()
        .map(|(_, id)| id.as_str())
        .collect()
}

/// A delta by `agent` over `range` that explicitly leaves R1 unresolved and raises nothing.
fn unresolved_r1(agent: &str, (base, head): (&str, &str)) -> RoleReviewRecord {
    let structured = json!({"base": base, "head": head, "findings": [],
        "resolved_findings": [{"id": "R1", "resolved": false}]});
    let parsed = RoleVerdict::parse(agent, "VERDICT: BLOCKED", Some(&structured)).unwrap();
    assert_eq!(parsed.unresolved_findings, ["R1"]);
    let mut record = code_review_at(agent, (base, head), parsed.outcome, None, vec![]);
    record.kind = RoleRecordKind::Verdict {
        outcome: parsed.outcome,
        findings: parsed.findings,
        resolved_findings: parsed.resolved_findings,
        unresolved_findings: parsed.unresolved_findings,
        scope_paths: parsed.scope_paths,
    };
    record
}

#[test]
fn ledger_order_cannot_drop_a_delta_s_resolution() {
    let records = chain_a_b_c(true);
    let orders = permutations(records.len());
    assert_eq!(orders.len(), 6);
    for order in orders {
        let eval = evaluate_in_order(&records, &order);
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
    for order in permutations(records.len()) {
        let eval = evaluate_in_order(&records, &order);
        assert_eq!(open_ids(&eval), ["R1"], "{order:?}");
        assert!(!eval.passed, "{order:?}");
    }
}

/// Each fixture ledger evaluates to one result in every order it can be recorded in.
#[test]
fn blocker_state_is_the_same_in_every_ledger_order() {
    let [a, b, c] = chain_a_b_c(true);
    let unresolved = unresolved_r1("agt_c", (H2, H4));
    let silent_c2 = RoleReviewRecord {
        agent: "agt_c2".into(),
        ..c.clone()
    };
    let whole = code_review_at("agt_whole", (H1, H4), RoleOutcome::Accepted, None, vec![]);
    let reopen = unresolved_r1("agt_b2", (H2, H3));
    let fix = code_review_at("agt_fix", (H3, H4), RoleOutcome::Accepted, None, vec!["R1"]);
    let late_named_whole = vec![
        code_review_at("r1", (H1, H2), RoleOutcome::Blocked, Some("X"), vec![]),
        code_review_at("r2", (H2, H4), RoleOutcome::Accepted, None, vec![]),
        code_review_at("r3", (H1, H3), RoleOutcome::Accepted, None, vec!["X"]),
    ];
    let fixtures: [(&str, Vec<RoleReviewRecord>, &[&str]); 7] = [
        ("A,B,C", vec![a.clone(), b.clone(), c], &[]),
        (
            "A,B,C(unresolved)",
            vec![a.clone(), b.clone(), unresolved.clone()],
            &["R1"],
        ),
        (
            "A,B,C(unresolved),C2(silent)",
            vec![a.clone(), b.clone(), unresolved.clone(), silent_c2],
            &["R1"],
        ),
        (
            "A,B,C(unresolved),W(silent whole)",
            vec![a.clone(), b.clone(), unresolved, whole],
            &["R1"],
        ),
        (
            "A,B,B2(reopens)",
            vec![a.clone(), b.clone(), reopen.clone()],
            &["R1"],
        ),
        ("A,B,B2(reopens),C(resolves)", vec![a, b, reopen, fix], &[]),
        ("late named whole read", late_named_whole, &["X"]),
    ];
    for (name, records, open) in fixtures {
        let orders = permutations(records.len());
        let first = evaluate_in_order(&records, &orders[0]);
        assert_eq!(open_ids(&first), open, "{name}");
        assert_eq!(first.passed, open.is_empty(), "{name}");
        for order in &orders[1..] {
            let eval = evaluate_in_order(&records, order);
            assert_eq!(eval.passed, first.passed, "{name} {order:?}");
            assert_eq!(eval.open_blockers, first.open_blockers, "{name} {order:?}");
            assert_eq!(eval.role_states, first.role_states, "{name} {order:?}");
        }
    }
}

/// The first reviewer probe: R1 stays open where C lists it unresolved or raises
/// it again, also beside a silent acceptance of C and in reverse ledger order.
#[test]
fn reviewer_probe_an_explicit_unresolved_listing_keeps_its_blocker_open() {
    let [a, b, c] = chain_a_b_c(true);
    let unresolved = unresolved_r1("agt_c", (H2, H4));
    let silent_c2 = RoleReviewRecord {
        agent: "agt_c2".into(),
        ..c
    };
    let reraised = code_review_at("agt_c", (H2, H4), RoleOutcome::Blocked, Some("R1"), vec![]);
    let cases: [(Vec<RoleReviewRecord>, &[usize]); 3] = [
        (vec![a.clone(), b.clone(), unresolved.clone()], &[2, 1, 0]),
        (
            vec![a.clone(), b.clone(), unresolved, silent_c2],
            &[2, 3, 1, 0],
        ),
        (vec![a, b, reraised], &[2, 1, 0]),
    ];
    for (records, order) in cases {
        let eval = evaluate_in_order(&records, order);
        assert_eq!(open_ids(&eval), ["R1"], "{order:?}");
        assert!(!eval.passed, "{order:?}");
    }
}

/// The second reviewer probe: a silent whole acceptance of C cannot clear R1
/// that C itself lists as unresolved, whatever order A, B and C landed in.
#[test]
fn a_silent_whole_acceptance_cannot_clear_a_blocker_left_unresolved_at_its_head() {
    let [a, b, _] = chain_a_b_c(true);
    let c = unresolved_r1("agt_c", (H2, H4));
    let whole = code_review_at("agt_whole", (H1, H4), RoleOutcome::Accepted, None, vec![]);
    let records = [a, b, c, whole];
    for order in [[0, 1, 2, 3], [0, 2, 1, 3], [2, 0, 1, 3], [2, 1, 0, 3]] {
        let eval = evaluate_in_order(&records, &order);
        assert_eq!(open_ids(&eval), ["R1"], "{order:?}");
        assert!(!eval.passed, "{order:?}");
    }
}

#[test]
fn a_late_delta_stays_refused_when_a_newer_review_lists_its_blocker_unresolved() {
    let [a, b, _] = chain_a_b_c(true);
    let records = [a, b, unresolved_r1("agt_c", (H2, H4))];
    for order in [[0, 2, 1], [2, 0, 1]] {
        let eval = evaluate_in_order(&records, &order);
        assert_eq!(open_ids(&eval), ["R1"], "{order:?}");
        assert!(!eval.passed, "{order:?}");
    }
}

#[test]
fn a_silent_whole_acceptance_keeps_a_blocker_a_newer_head_lists_unresolved() {
    let [a, _, _] = chain_a_b_c(true);
    let whole = code_review_at("agt_whole", (H1, H3), RoleOutcome::Accepted, None, vec![]);
    let mut ledger = ReviewBudgetLedger::default();
    assert!(ledger.record_outcome(a) && ledger.record_outcome(whole));
    assert!(evaluate_change(&ledger, H3).passed, "it clears R1 at H3");
    assert!(ledger.record_outcome(unresolved_r1("agt_c", (H2, H4))));
    let eval = evaluate_change(&ledger, H3);
    assert_eq!(open_ids(&eval), ["R1"]);
    assert!(!eval.passed);
}

#[test]
fn a_reopened_blocker_resolves_by_a_later_delta_that_names_it() {
    let mut ledger = ReviewBudgetLedger::default();
    let reopen = unresolved_r1("agt_b2", (H2, H3));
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

const MERGE: &str = "5555555555555555555555555555555555555555";

/// H1 → H2 → {H3, H4} → MERGE: H3 and H4 are sibling lines that MERGE joins.
fn sibling_ancestor(a: &str, b: &str) -> Result<bool, String> {
    Ok(a == b
        || a == H1
        || (a == H2 && matches!(b, H3 | H4 | MERGE))
        || (matches!(a, H3 | H4) && b == MERGE))
}

/// Evaluates `records` in `order` at MERGE, which keeps H3's tree and drops H4's fix.
fn evaluate_merge(
    records: &[RoleReviewRecord],
    order: &[usize],
    level: ReviewLevel,
) -> RoleEvaluation {
    let mut ledger = ReviewBudgetLedger::default();
    for &index in order {
        assert!(ledger.record_outcome(records[index].clone()));
    }
    assert!(ledger.validate().is_ok(), "{order:?}");
    let check = SelectionCheck {
        level,
        touches_code: true,
        multiple_vendors_available: true,
    };
    let paths = |from: &str, to: &str| {
        assert_eq!(to, MERGE);
        Ok(match from {
            H2 => vec!["src/other.rs".to_owned()],
            H3 => vec![],
            H4 => vec!["src/bug.rs".to_owned(), "src/other.rs".to_owned()],
            _ => panic!("unexpected accepted head {from}"),
        })
    };
    let forks = [H1.to_owned()];
    evaluate_role_rounds(&ledger, MERGE, check, &forks, sibling_ancestor, paths).unwrap()
}

/// A whole read of H2 raises R1, sibling deltas from H2 to H3 and H4 name R1 when
/// fixed, and a tester of another vendor accepts H2.
fn sibling_fixes(h3_fixed: bool, h4_fixed: bool) -> [RoleReviewRecord; 4] {
    let names = |fixed: bool| if fixed { vec!["R1"] } else { vec![] };
    let accepted = RoleOutcome::Accepted;
    let tester = ("agt_tester", VerificationRole::Tester, "other-vendor");
    [
        code_review_at("agt_a", (H1, H2), RoleOutcome::Blocked, Some("R1"), vec![]),
        code_review_at("agt_left", (H2, H3), accepted, None, names(h3_fixed)),
        code_review_at("agt_right", (H2, H4), accepted, None, names(h4_fixed)),
        verdict_record(tester, H2, accepted, vec![], vec![], vec![]),
    ]
}

#[test]
fn a_merge_keeping_a_sibling_line_without_the_fix_keeps_its_blocker_open() {
    let records = sibling_fixes(false, true);
    for (level, len) in [(ReviewLevel::Standard, 3), (ReviewLevel::Strict, 4)] {
        let orders = permutations(len);
        assert_eq!(orders.len(), if len == 3 { 6 } else { 24 });
        for order in orders {
            let eval = evaluate_merge(&records, &order, level);
            assert!(!eval.passed, "{level:?} {order:?} passed");
            assert_eq!(open_ids(&eval), ["R1"], "{level:?} {order:?}");
        }
    }
}

#[test]
fn a_merge_of_sibling_lines_that_each_fix_a_blocker_resolves_it() {
    let records = sibling_fixes(true, true);
    for order in permutations(4) {
        let eval = evaluate_merge(&records, &order, ReviewLevel::Strict);
        assert!(eval.open_blockers.is_empty(), "{order:?}");
        assert!(eval.passed, "{order:?}: {:?}", eval.selection_error);
    }
}

#[test]
fn a_whole_acceptance_from_a_refresh_fork_clears_an_earlier_blocker() {
    let standard = SelectionCheck {
        level: ReviewLevel::Standard,
        touches_code: true,
        multiple_vendors_available: false,
    };
    // H3 is the branch head a refresh merged into, so H3→H4 reads H4 whole.
    let forks = [H1.to_owned(), H3.to_owned()];
    let accepted = RoleOutcome::Accepted;
    let records = [
        code_review_at("agt_a", (H1, H2), RoleOutcome::Blocked, Some("R1"), vec![]),
        code_review_at("agt_refresh", (H3, H4), accepted, None, vec![]),
    ];
    for order in permutations(records.len()) {
        let mut ledger = ReviewBudgetLedger::default();
        for &index in &order {
            assert!(ledger.record_outcome(records[index].clone()));
        }
        assert!(ledger.validate().is_ok(), "{order:?}");
        let eval = evaluate_role_rounds(&ledger, H4, standard, &forks, linear_ancestor, |_, _| {
            Ok(vec![])
        })
        .unwrap();
        assert!(eval.open_blockers.is_empty(), "{order:?}");
        assert!(eval.passed, "{order:?}");
    }
}

/// The vendor of the record a pass credits for `role`: its last record at the role's head.
fn credited_vendor<'l>(
    ledger: &'l ReviewBudgetLedger,
    eval: &RoleEvaluation,
    role: VerificationRole,
) -> &'l str {
    let RoleStatus::Accepted { head, .. } = &eval.role_states[&role] else {
        panic!("{role} is not accepted");
    };
    let record = ledger
        .records
        .iter()
        .rev()
        .find(|r| r.role == Some(role) && r.head.as_ref() == Some(head))
        .expect("an accepted role has a record at its head");
    &record.vendor
}

#[test]
fn strict_vendor_diversity_counts_the_reviewers_a_pass_credits() {
    let strict = SelectionCheck {
        level: ReviewLevel::Strict,
        touches_code: true,
        multiple_vendors_available: true,
    };
    let code = VerificationRole::CodeReviewer;
    let tester = VerificationRole::Tester;
    let accepted = RoleOutcome::Accepted;
    let records = [
        verdict_record(
            ("agt_code_a", code, "a"),
            H2,
            accepted,
            vec![],
            vec![],
            vec![],
        ),
        verdict_record(
            ("agt_code_z", code, "z"),
            H2,
            accepted,
            vec![],
            vec![],
            vec![],
        ),
        verdict_record(
            ("agt_tester", tester, "z"),
            H2,
            accepted,
            vec![],
            vec![],
            vec![],
        ),
    ];
    let forks = [H1.to_owned()];
    for order in permutations(records.len()) {
        let mut ledger = ReviewBudgetLedger::default();
        for &index in &order {
            assert!(ledger.record_outcome(records[index].clone()));
        }
        assert!(ledger.validate().is_ok(), "{order:?}");
        let eval = evaluate_role_rounds(&ledger, H2, strict, &forks, linear_ancestor, |_, _| {
            Ok(vec![])
        })
        .unwrap();
        let diverse =
            credited_vendor(&ledger, &eval, code) != credited_vendor(&ledger, &eval, tester);
        assert_eq!(
            eval.passed, diverse,
            "{order:?}: {:?}",
            eval.selection_error
        );
    }
}

#[test]
fn an_unreadable_result_replaces_an_outage_recorded_for_the_same_reviewer() {
    let no_verdict = |reason: &str, unreadable| RoleReviewRecord {
        agent: "agt_cr".into(),
        stage_run: "stg_1".into(),
        role: None,
        model: "codex/model".into(),
        vendor: "codex".into(),
        head: None,
        base: None,
        kind: RoleRecordKind::Infra {
            reason: reason.into(),
            unreadable,
        },
    };
    // A record written before the flag existed reads as an outage.
    let mut ledger: ReviewBudgetLedger = serde_json::from_value(serde_json::json!({
        "reviewed_heads": [], "fix_batches": 0, "spawned_reviewers": ["agt_cr"],
        "reservations": {}, "draft_delivered": false,
        "records": [{"agent": "agt_cr", "stage_run": "stg_1", "model": "codex/model",
                     "vendor": "codex", "kind": {"kind": "infra", "reason": "malformed"}}]
    }))
    .unwrap();
    assert!(ledger.records[0].kind.is_outage());
    assert!(ledger.record_outcome(no_verdict("malformed", true)));
    assert_eq!(ledger.records.len(), 1);
    assert!(ledger.records[0].kind.is_unreadable());
    // An outage seen later never hides the unreadable result.
    assert!(!ledger.record_outcome(no_verdict("result lookup failed", false)));
    assert!(ledger.records[0].kind.is_unreadable());
    let saved = serde_json::to_value(&ledger).unwrap();
    assert_eq!(saved["records"][0]["kind"]["unreadable"], true);
}

#[test]
fn a_reread_unreadable_result_moves_after_the_verdict_its_reviewer_gave_since() {
    let no_verdict = |reason: &str, unreadable| RoleReviewRecord {
        agent: "agt_cr".into(),
        stage_run: "stg_1".into(),
        role: Some(VerificationRole::CodeReviewer),
        model: "codex/model".into(),
        vendor: "codex".into(),
        head: None,
        base: None,
        kind: RoleRecordKind::Infra {
            reason: reason.into(),
            unreadable,
        },
    };
    let blocked = verdict_record(
        ("agt_cr", VerificationRole::CodeReviewer, "codex"),
        H1,
        RoleOutcome::Blocked,
        vec![finding(
            "CR-1",
            VerificationRole::CodeReviewer,
            true,
            "a.rs:1",
        )],
        vec![],
        vec![],
    );
    for first in [
        no_verdict("timed out", false),
        no_verdict("malformed", true),
    ] {
        let mut ledger = ReviewBudgetLedger::default();
        assert!(ledger.record_outcome(first));
        assert!(ledger.record_outcome(blocked.clone()));
        assert!(ledger.record_outcome(no_verdict("malformed re-check", true)));
        assert_eq!(ledger.records.len(), 2);
        assert!(matches!(
            ledger.records[0].kind,
            RoleRecordKind::Verdict { .. }
        ));
        assert!(ledger.records[1].kind.is_unreadable());
        // Read again, it stays put after the verdict.
        assert!(!ledger.record_outcome(no_verdict("malformed re-check", true)));
        assert_eq!(ledger.records.len(), 2);
    }
}
