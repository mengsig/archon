use archon_core::model::Effort;
use archon_pipeline::review::roles::{
    ReviewBudgetLedger, RoleOutcome, RoleRecordKind, VerificationRole,
};

use super::*;

async fn accept_role(
    h: &Harness,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    ship: &Value,
    role: &str,
    scopes: &[&str],
) {
    let head = ship["commit"].as_str().unwrap();
    assert!(!role.is_empty());
    let accepted = role_outcome(
        role,
        "ACCEPTED",
        head,
        None,
        json!([]),
        json!([]),
        json!(scopes),
    );
    h.backend.complete_delegated_with(reviewer, accepted);
    executor::reviewer_settled(&h.ctx, lead, reviewer)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_refused_reviewer_cannot_remove_the_strict_vendor_requirement() {
    for qa_models in [[MODEL, REVIEW_MODEL], [REVIEW_MODEL, MODEL]] {
        let h = roles_harness().await;
        let gh = FakeGh::install(&h);
        let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
        let stage = h.running().await.remove(0);
        let lead = lead_agent(&stage);
        let run = h.run(&item.id).await;
        let ship = commit_file(&run.workspace, "src/lib.rs", "pub fn a() {}", "work");
        seed_role_acceptances(&h, &lead, &ship, &[], qa_models).await;
        submit_role_ship(&h, &ship).await;
        assert_eq!(gh.count("pr create"), 0, "{:?}", h.state(&item.id).await);
    }
}

#[tokio::test]
async fn a_refused_qa_read_still_contributes_scope_to_invalidation() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let run = h.run(&item.id).await;
    let before = commit_file(&run.workspace, "src/lib.rs", "pub fn a() {}", "work");
    seed_role_acceptances(
        &h,
        &lead,
        &before,
        &["src/special.rs"],
        [MODEL, REVIEW_MODEL],
    )
    .await;
    let after = commit_file(
        &run.workspace,
        "src/special.rs",
        "pub fn b() {}",
        "change QA scope",
    );
    let code = h.backend.delegate(&lead, REVIEW_MODEL);
    accept_role(&h, &lead, &code, &after, "code_reviewer", &[]).await;
    assert_ne!(before["commit"], after["commit"]);
    submit_role_ship(&h, &after).await;
    assert_eq!(gh.count("pr create"), 0, "{:?}", h.state(&item.id).await);
}

async fn seed_role_acceptances(
    h: &Harness,
    lead: &AetherAgentId,
    ship: &Value,
    qa_scope: &[&str],
    [eligible_qa_model, refused_qa_model]: [&str; 2],
) {
    assert_ne!(eligible_qa_model, refused_qa_model);
    assert!(ship["commit"].is_string());
    let code = h.backend.delegate(lead, REVIEW_MODEL);
    accept_role(h, lead, &code, ship, "code_reviewer", &[]).await;
    let qa = h.backend.delegate(lead, eligible_qa_model);
    accept_role(h, lead, &qa, ship, "qa", &[]).await;
    let other = h.backend.delegate(lead, refused_qa_model);
    h.backend.set_delegated_effort(&other, None);
    accept_role(h, lead, &other, ship, "qa", qa_scope).await;
}

async fn submit_role_ship(h: &Harness, ship: &Value) {
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Reviewed.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
}

#[tokio::test]
async fn publication_names_the_eligible_review_even_if_a_refused_record_is_later() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let run = h.run(&item.id).await;
    let ship = commit_file(&run.workspace, "src/lib.rs", "pub fn a() {}", "work");
    let code = h.backend.delegate(&lead, REVIEW_MODEL);
    accept_role(&h, &lead, &code, &ship, "code_reviewer", &[]).await;
    let refused = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.set_delegated_effort(&refused, None);
    accept_role(&h, &lead, &refused, &ship, "code_reviewer", &[]).await;
    submit_role_ship(&h, &ship).await;
    assert_eq!(gh.count("pr create"), 1, "{:?}", h.state(&item.id).await);
    let saved = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert_eq!(
        saved.structured.unwrap()["review"]["reviewers"],
        json!([code])
    );
}

#[tokio::test]
async fn three_whole_reads_of_one_role_fill_the_initial_capacity() {
    let h = roles_harness().await;
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let run = h.run(&item.id).await;
    let ship = commit_file(&run.workspace, "src/lib.rs", "pub fn a() {}", "work");
    for _ in 0..3 {
        let code = h.backend.delegate(&lead, REVIEW_MODEL);
        let children = h.ctx.backend.descendants(&lead).await.unwrap();
        assert_eq!(
            executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &code, &children, 1)
                .await
                .unwrap(),
            None
        );
        accept_role(&h, &lead, &code, &ship, "code_reviewer", &[]).await;
    }
    let fourth = h.backend.delegate(&lead, REVIEW_MODEL);
    let children = h.ctx.backend.descendants(&lead).await.unwrap();
    let refusal = executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &fourth, &children, 1)
        .await
        .unwrap();
    assert!(refusal.is_some_and(|why| why.contains("already has its 3 role reviewer(s)")));
}

#[tokio::test]
async fn a_legacy_qa_pass_refused_under_a_tighter_cap_cannot_ship_code_without_review() {
    legacy_qa_refusal_holds(false).await;
    legacy_qa_refusal_holds(true).await;
}

async fn legacy_qa_refusal_holds(code_on_later_head: bool) {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let mut ship = commit_file(&run.workspace, "src/lib.rs", "pub fn a() {}", "work");
    let qa = h.backend.delegate(&lead, REVIEW_MODEL);
    let accepted = labelled(
        ship["commit"].as_str().unwrap(),
        "ACCEPTED",
        json!([]),
        json!({"role":"qa"}),
    );
    h.backend.complete_delegated_with(&qa, accepted);
    assert!(h.kv(&format!("link_eligible_{qa}")).await.is_none());
    h.repo_config("[models]\nmax_effort = \"low\"\n");
    executor::reviewer_settled(&h.ctx, &lead, &qa)
        .await
        .unwrap();
    if code_on_later_head {
        h.repo_config("[models]\nmax_effort = \"high\"\n");
        let before = ship["commit"].clone();
        ship = commit_file(&run.workspace, "src/lib.rs", "pub fn b() {}", "more work");
        assert_ne!(ship["commit"], before);
        let code = h.backend.delegate(&lead, REVIEW_MODEL);
        let accepted = labelled(
            ship["commit"].as_str().unwrap(),
            "ACCEPTED",
            json!([]),
            json!({"role":"code_reviewer"}),
        );
        h.backend.complete_delegated_with(&code, accepted);
        executor::reviewer_settled(&h.ctx, &lead, &code)
            .await
            .unwrap();
    }
    h.settle_running(|_| StageOutcome::Completed {
        summary: "QA reviewed the change.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
    assert_eq!(gh.count("pr create"), 0, "{:?}", h.state(&item.id).await);
}

#[tokio::test]
async fn role_gate_counts_only_the_eligible_replacement() {
    let mut config = roles_config();
    config.models.max_effort = Some(Effort::High);
    let h = Harness::with_config(config).await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let ship = commit_file(&run.workspace, "src/lib.rs", "pub fn a() {}", "work");
    let head = ship["commit"].as_str().unwrap();
    for effort in [Some(Effort::Max), None, Some(Effort::High)] {
        let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
        h.backend.set_delegated_effort(&reviewer, effort);
        if effort == Some(Effort::High) {
            let children = h.ctx.backend.descendants(&lead).await.unwrap();
            assert_eq!(
                executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &reviewer, &children, 1)
                    .await
                    .unwrap(),
                None
            );
        }
        let accepted = labelled(head, "ACCEPTED", json!([]), json!({"role":"code_reviewer"}));
        h.backend.complete_delegated_with(&reviewer, accepted);
        executor::reviewer_settled(&h.ctx, &lead, &reviewer)
            .await
            .unwrap();
        let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
        let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();
        if effort == Some(Effort::High) {
            assert_eq!(recorded(&ledger, &reviewer).1, RoleOutcome::Accepted);
        } else {
            assert!(
                matches!(
                    ledger.records.last().unwrap().kind,
                    RoleRecordKind::PolicyRefused { .. }
                ),
                "{ledger:?}"
            );
            assert!(!ledger.has_any_infra(), "{ledger:?}");
        }
        assert_eq!(ledger.reviewed_heads, [head]);
    }
    h.settle_running(|_| StageOutcome::Completed {
        summary: "The replacement reviewed the change.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert_eq!(gh.count("pr create"), 1);
}

/// A refused role reviewer's blocker still counts: a cap tightened before the
/// daemon first reads a completed QA block cannot turn it into a verified pass.
#[tokio::test]
async fn a_cap_tightened_before_a_block_is_read_keeps_the_blocker() {
    let mut config = roles_config();
    config.models.max_effort = Some(Effort::High);
    let h = Harness::with_config(config).await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let ship = commit_file(&run.workspace, "src/lib.rs", "pub fn a() {}", "work");
    let head = ship["commit"].as_str().unwrap();
    let code = h.backend.delegate(&lead, REVIEW_MODEL);
    let qa = h.backend.delegate(&lead, REVIEW_MODEL);
    let children = h.ctx.backend.descendants(&lead).await.unwrap();
    for reviewer in [&code, &qa] {
        let slot = executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, reviewer, &children, 1);
        assert_eq!(slot.await.unwrap(), None);
    }
    let accepted = labelled(
        head,
        "ACCEPTED",
        json!([]),
        json!({"role": "code_reviewer"}),
    );
    h.backend.complete_delegated_with(&code, accepted);
    executor::reviewer_settled(&h.ctx, &lead, &code)
        .await
        .unwrap();
    let blocker =
        json!([{"id": "QA-1", "blocking": true, "location": "src/lib.rs:1", "summary": "broken"}]);
    let blocked = labelled(head, "BLOCKED", blocker, json!({"role": "qa"}));
    h.backend.complete_delegated_with(&qa, blocked);
    h.repo_config("[models]\nmax_effort = \"low\"\n");
    executor::reviewer_settled(&h.ctx, &lead, &qa)
        .await
        .unwrap();
    let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
    let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();
    assert_eq!(recorded(&ledger, &qa).1, RoleOutcome::Blocked, "{ledger:?}");

    h.settle_running(|_| StageOutcome::Completed {
        summary: "Reviewed.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(
        !matches!(h.state(&item.id).await, QueueState::Succeeded { .. }),
        "{:?}",
        h.state(&item.id).await
    );
    assert_eq!(gh.count("pr create"), 0);
}

#[tokio::test]
async fn reviewer_reservation_replays_only_on_its_issued_head() {
    let h = roles_harness().await;
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let first = commit_file(&run.workspace, "src/lib.rs", "pub fn a() {}", "one");
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    let children = h.ctx.backend.descendants(&lead).await.unwrap();
    let check = || executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &reviewer, &children, 1);
    assert_eq!(check().await.unwrap(), None);
    assert_eq!(check().await.unwrap(), None);
    let second = commit_file(&run.workspace, "src/lib.rs", "pub fn b() {}", "two");
    assert_ne!(first["commit"], second["commit"]);
    let refusal = check()
        .await
        .unwrap()
        .expect("the old reservation cannot be replayed");
    assert!(
        refusal.contains("assigned to another stage or head"),
        "{refusal}"
    );
    let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
    let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();
    assert_eq!(ledger.reservations[reviewer.as_str()].1, first["commit"]);
}

async fn blocked_head(
    h: &Harness,
    run: &archon_core::run::PipelineRun,
    lead: &AetherAgentId,
    value: u8,
    base: Option<&str>,
) -> String {
    let source = format!("pub fn v() -> u8 {{ {value} }}");
    let built = commit_file(&run.workspace, "src/lib.rs", &source, "reviewed change");
    let head = built["commit"].as_str().unwrap();
    let agent = h.backend.delegate(lead, REVIEW_MODEL);
    let findings = json!([{"id": "CR-1", "blocking": true, "location": "src/lib.rs:1", "summary": "still broken"}]);
    h.backend.complete_delegated_with(
        &agent,
        role_outcome(
            "code_reviewer",
            "BLOCKED",
            head,
            base,
            findings,
            json!([]),
            json!(["src/lib.rs"]),
        ),
    );
    executor::reviewer_settled(&h.ctx, lead, &agent)
        .await
        .unwrap();
    head.to_owned()
}

async fn restart_and_retry(h: &mut Harness, item: &QueueItem, run: &archon_core::run::PipelineRun) {
    let mut cfg = roles_config();
    cfg.github.binary = h.ctx.config.github.binary.clone();
    h.restart_with(cfg);
    executor::recover(&h.ctx).await.unwrap();
    let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
    let ledger: archon_pipeline::review::roles::ReviewBudgetLedger =
        serde_json::from_str(&raw).unwrap();
    assert_eq!(ledger.reviewed_heads.len(), 2);
    assert_eq!(ledger.fix_batches, 1);
    std::fs::write(run.workspace.join("src/lib.rs"), "unfinished fix").unwrap();
    h.settle_running(|_| StageOutcome::Failed {
        error: "stopped for retry".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
    h.cli(Request::RetryItem {
        autonomy: None,
        item: item.id.clone(),
        fresh: false,
        model_plan: None,
        model_reasons: None,
        brief_append: None,
        stage_timeouts: Default::default(),
    })
    .await
    .unwrap();
    h.dispatch().await;
}

#[tokio::test]
async fn budget_not_reset_by_retry_respawn_or_restart() {
    let mut h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let first_run = h.run(&item.id).await;
    let lead = lead_agent(&h.running().await.remove(0));
    let h1 = blocked_head(&h, &first_run, &lead, 1, None).await;
    let h2 = blocked_head(&h, &first_run, &lead, 2, Some(&h1)).await;
    restart_and_retry(&mut h, &item, &first_run).await;
    let stage = h.running().await.remove(0);
    let run = h.ctx.store.lock().await.run(&stage.run).unwrap();
    assert_ne!(run.id, first_run.id);
    let lead = lead_agent(&stage);
    let h3 = blocked_head(&h, &run, &lead, 3, Some(&h2)).await;
    commit_file(
        &run.workspace,
        "src/lib.rs",
        "fn unreviewed() {}",
        "fourth head",
    );
    let extra = h.backend.delegate(&lead, MODEL);
    let children = h.ctx.backend.descendants(&lead).await.unwrap();
    let refused = executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &extra, &children, 1)
        .await
        .unwrap();
    assert!(
        refused
            .as_deref()
            .is_some_and(|why| why.contains("budget exhausted")),
        "{refused:?}"
    );
    h.backend
        .stop_delegated(&extra, StageOutcome::Cancelled { reason: refused });
    git(&run.workspace, &["reset", "--quiet", "--hard", &h3]);
    let ship = record(&run.workspace);
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Budget exhausted.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert!(gh.is_draft(1));
    assert!(gh.pr_labels(1).1.contains("CR-1"));
    assert!(h.running().await.is_empty());
}

#[tokio::test]
async fn overlapping_reviewer_callbacks_keep_both_item_reservations() {
    let h = roles_harness().await;
    let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let built = commit_file(&run.workspace, "src/lib.rs", "fn a() {}", "work");
    let head = built["commit"].as_str().unwrap();
    let terminal = |role, model| {
        let reader = h.backend.delegate(&lead, model);
        h.backend.complete_delegated_with(
            &reader,
            role_outcome(
                role,
                "ACCEPTED",
                head,
                None,
                json!([]),
                json!([]),
                json!([]),
            ),
        );
    };
    terminal("code_reviewer", MODEL);
    let a = h.backend.delegate(&lead, MODEL);
    let crashed = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend
        .stop_delegated(&crashed, StageOutcome::Cancelled { reason: None });
    let b = h.backend.delegate(&lead, REVIEW_MODEL);
    let children = h.ctx.backend.descendants(&lead).await.unwrap();
    let slots = async {
        tokio::join!(
            executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &a, &children[..2], 2),
            executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &b, &children[2..], 2)
        )
    };
    let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(5), slots)
        .await
        .unwrap();
    assert_eq!(first.unwrap(), None);
    assert_eq!(second.unwrap(), None);
    let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
    let ledger: archon_pipeline::review::roles::ReviewBudgetLedger =
        serde_json::from_str(&raw).unwrap();
    assert_eq!(ledger.spawned_reviewers.len(), 4);
    assert_eq!(ledger.records.len(), 2);
    assert_eq!(ledger.reviewed_heads, [head]);
    assert_eq!(ledger.reservations.len(), 2);
    let extra = h.backend.delegate(&lead, MODEL);
    assert!(
        executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &extra, &[], 2)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        ledger.spawned_reviewers.contains(&a.to_string())
            && ledger.spawned_reviewers.contains(&b.to_string())
    );
}

/// A readable verdict is never infra: a missing role label counts as the code
/// review, and an accepted outcome that lists a blocker counts as BLOCKED.
#[tokio::test]
async fn unlabelled_and_contradictory_role_verdicts_are_recorded_as_verdicts() {
    let h = roles_harness().await;
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let lead = lead_agent(&h.running().await.remove(0));
    let built = commit_file(&run.workspace, "src/lib.rs", "pub fn v() {}", "change");
    let head = built["commit"].as_str().unwrap();
    let blocker = json!([{"id": "QA-1", "blocking": true, "summary": "brief not met"}]);
    let cases = [
        (json!({}), "ACCEPTED_WITH_RECOMMENDATIONS", json!([])),
        (json!({"role": "reviewer"}), "ACCEPTED", json!([])),
        (json!({"review": {"role": "qa"}}), "ACCEPTED", json!([])),
        (json!({"role": "qa"}), "ACCEPTED", blocker),
    ];
    let mut agents = Vec::new();
    for (labels, outcome, findings) in cases {
        let agent = h.backend.delegate(&lead, REVIEW_MODEL);
        h.backend
            .complete_delegated_with(&agent, labelled(head, outcome, findings, labels));
        executor::reviewer_settled(&h.ctx, &lead, &agent)
            .await
            .unwrap();
        agents.push(agent);
    }
    let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
    let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();
    assert_eq!(ledger.records.len(), agents.len(), "{ledger:?}");
    let read: Vec<_> = agents
        .iter()
        .map(|agent| recorded(&ledger, agent))
        .collect();
    use RoleOutcome::*;
    use VerificationRole::*;
    assert_eq!(
        read,
        [
            (Some(CodeReviewer), AcceptedWithRecommendations, 0),
            (Some(CodeReviewer), Accepted, 0),
            (Some(Qa), Accepted, 0),
            (Some(Qa), Blocked, 1),
        ]
    );
}

/// A readable role result on `head` whose role labels are exactly `labels`.
fn labelled(head: &str, outcome: &str, findings: Value, labels: Value) -> StageOutcome {
    let mut result = role_outcome("qa", outcome, head, None, findings, json!([]), json!([]));
    let StageOutcome::Completed {
        structured: Some(data),
        ..
    } = &mut result
    else {
        unreachable!("a role outcome is completed with data")
    };
    data.as_object_mut().unwrap().remove("role");
    for (key, value) in labels.as_object().expect("role labels") {
        data[key] = value.clone();
    }
    result
}

/// The role, outcome and finding count `agent`'s verdict was recorded with.
fn recorded(
    ledger: &ReviewBudgetLedger,
    agent: &AetherAgentId,
) -> (Option<VerificationRole>, RoleOutcome, usize) {
    let found = ledger.records.iter().find(|r| r.agent == agent.as_str());
    let record = found.expect("a record per reviewer");
    match &record.kind {
        RoleRecordKind::Verdict {
            outcome, findings, ..
        } => (record.role, *outcome, findings.len()),
        other => panic!("readable verdict recorded as {other:?}"),
    }
}

#[tokio::test]
async fn local_roles_delivery_at_the_cap_ships_the_branch_with_its_note_and_seals_the_budget() {
    for recorded in [false, true] {
        check_local_capped_delivery(recorded).await;
    }
}

/// A capped local delivery ships with its note and seals the review budget,
/// also when a restart replays an outcome recorded before the budget was sealed.
async fn check_local_capped_delivery(recorded: bool) {
    use archon_core::protocol::{Clearable, RepoPatch, TiersPatch};
    use archon_core::repo::ShipMode;
    let mut h = roles_harness().await;
    let _gh = FakeGh::install(&h);
    let fast_check = if recorded {
        Clearable::Set("true".into())
    } else {
        Clearable::default()
    };
    let local = RepoPatch {
        ship: Some(ShipMode::Local),
        tiers: TiersPatch {
            fast_check,
            ..TiersPatch::default()
        },
        ..RepoPatch::default()
    };
    h.cli(Request::RepoUpdate {
        repo: RepoRef(crate::common::REPO_NAME.into()),
        patch: local,
    })
    .await
    .unwrap();
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let lead = lead_agent(&h.running().await.remove(0));
    let first = blocked_head(&h, &run, &lead, 1, None).await;
    let second = blocked_head(&h, &run, &lead, 2, Some(&first)).await;
    let head = blocked_head(&h, &run, &lead, 3, Some(&second)).await;
    let data = record(&run.workspace);
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Changed it.".into(),
        structured: Some(data.clone()),
    })
    .await;
    if recorded {
        record_unsealed_local_delivery(&h, &run, &head).await;
        h.restart();
        executor::recover(&h.ctx).await.unwrap();
    }
    h.dispatch().await;
    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!(
            "the capped local delivery ships: {:?}",
            h.state(&item.id).await
        );
    };
    assert!(
        summary.contains(&format!("SHIPPED: commit {head} on the run branch")),
        "{summary}"
    );
    assert!(
        summary.contains("Review cap reached after 3 reviewed head(s)"),
        "{summary}"
    );
    assert!(
        summary.contains("Open blocking findings: CR-1."),
        "{summary}"
    );
    let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
    let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();
    assert!(
        ledger.draft_delivered,
        "the delivery seals the item's review budget (recorded: {recorded})"
    );
}

/// The run waits on its fast check; record its local delivery as shipped
/// without sealing the review budget, as a crash right after it would leave it.
async fn record_unsealed_local_delivery(
    h: &Harness,
    run: &archon_core::run::PipelineRun,
    head: &str,
) {
    let mut store = h.ctx.store.lock().await;
    let run = store.run(&run.id).unwrap();
    assert!(!run.state.is_terminal(), "the delivery waits for its check");
    let mut stage = store.stage_runs(&run.id).unwrap().pop().unwrap();
    stage.structured.as_mut().unwrap()["local_commit"] = head.into();
    store.upsert_stage_run(&stage).unwrap();
    let shipped = json!({"outcome": "shipped", "commit": head});
    store
        .kv_set(&format!("ship:{}", run.id), &shipped.to_string())
        .unwrap();
    let raw = store
        .kv_get(&review_budget_key(&run.item))
        .unwrap()
        .unwrap();
    let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();
    assert!(!ledger.draft_delivered, "nothing sealed the budget yet");
}
