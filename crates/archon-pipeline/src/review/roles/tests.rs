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
    let cr_a = RoleAssignment {
        role: VerificationRole::CodeReviewer,
        vendor: "claude-code".into(),
    };
    let tester_a = RoleAssignment {
        role: VerificationRole::Tester,
        vendor: "claude-code".into(),
    };
    let tester_b = RoleAssignment {
        role: VerificationRole::Tester,
        vendor: "codex".into(),
    };
    let qa_a = RoleAssignment {
        role: VerificationRole::Qa,
        vendor: "claude-code".into(),
    };

    // none = 0
    assert!(
        validate_selection(
            &[],
            SelectionCheck {
                level: ReviewLevel::None,
                touches_code: true,
                multiple_vendors_available: true,
            },
        )
        .is_ok()
    );

    // standard + code: needs >= 1 and must include code_reviewer
    assert!(
        validate_selection(
            std::slice::from_ref(&qa_a),
            SelectionCheck {
                level: ReviewLevel::Standard,
                touches_code: true,
                multiple_vendors_available: true,
            },
        )
        .is_err()
    );
    assert!(
        validate_selection(
            std::slice::from_ref(&cr_a),
            SelectionCheck {
                level: ReviewLevel::Standard,
                touches_code: true,
                multiple_vendors_available: true,
            },
        )
        .is_ok()
    );

    // standard + docs-only: QA alone is allowed
    assert!(is_docs_only(&["docs/configuration.md", "README.md"]));
    assert!(!is_docs_only(&["docs/configuration.md", "src/lib.rs"]));
    assert!(
        validate_selection(
            std::slice::from_ref(&qa_a),
            SelectionCheck {
                level: ReviewLevel::Standard,
                touches_code: false,
                multiple_vendors_available: true,
            },
        )
        .is_ok()
    );

    // strict: needs >= 2 roles from different vendors where available
    assert!(
        validate_selection(
            std::slice::from_ref(&cr_a),
            SelectionCheck {
                level: ReviewLevel::Strict,
                touches_code: true,
                multiple_vendors_available: true,
            },
        )
        .is_err()
    );
    assert!(
        validate_selection(
            &[cr_a.clone(), tester_a.clone()],
            SelectionCheck {
                level: ReviewLevel::Strict,
                touches_code: true,
                multiple_vendors_available: true,
            },
        )
        .is_err()
    );
    assert!(
        validate_selection(
            &[cr_a.clone(), tester_a.clone()],
            SelectionCheck {
                level: ReviewLevel::Strict,
                touches_code: true,
                multiple_vendors_available: false,
            },
        )
        .is_ok()
    );
    assert!(
        validate_selection(
            &[cr_a.clone(), tester_b.clone()],
            SelectionCheck {
                level: ReviewLevel::Strict,
                touches_code: true,
                multiple_vendors_available: true,
            },
        )
        .is_ok()
    );

    // duplicate role rejected
    assert!(
        validate_selection(
            &[cr_a.clone(), cr_a],
            SelectionCheck {
                level: ReviewLevel::Standard,
                touches_code: true,
                multiple_vendors_available: false,
            },
        )
        .is_err()
    );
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
    let before_recheck = evaluate_role_rounds(
        &ledger,
        H2,
        SelectionCheck {
            level: ReviewLevel::Strict,
            touches_code: true,
            multiple_vendors_available: true,
        },
        &[],
        linear_ancestor,
        |_, _| Ok(vec!["src/internal.rs".into()]),
    )
    .unwrap();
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
    let after_recheck = evaluate_role_rounds(
        &ledger,
        H2,
        SelectionCheck {
            level: ReviewLevel::Strict,
            touches_code: true,
            multiple_vendors_available: true,
        },
        &[],
        linear_ancestor,
        |_, _| Ok(vec!["src/internal.rs".into()]),
    )
    .unwrap();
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
    let eval = evaluate_role_rounds(
        &ledger,
        H2,
        SelectionCheck {
            level: ReviewLevel::Strict,
            touches_code: true,
            multiple_vendors_available: true,
        },
        &[],
        linear_ancestor,
        |_, _| Ok(vec!["src/engine.rs".into(), "tests/smoke.rs".into()]),
    )
    .unwrap();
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
