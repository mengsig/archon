use archon_core::model::Effort;
use archon_pipeline::review::roles::{
    ReviewBudgetLedger, RoleOutcome, RoleRecordKind, VerificationRole,
};

use super::*;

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

/// A reviewer the watchdog found ineligible (over the effort cap, clamp unfinished, or
/// cancelled by policy) is never a verdict, even one the ledger recorded before the mark,
/// nor an outage: it is recorded voided.
#[tokio::test]
async fn an_ineligible_reviewer_s_acceptance_is_voided_not_a_verdict() {
    let h = roles_harness().await;
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let lead = lead_agent(&h.running().await.remove(0));
    let built = commit_file(&run.workspace, "src/lib.rs", "pub fn v() {}", "change");
    let head = built["commit"].as_str().unwrap();
    let accepted = || {
        labelled(
            head,
            "ACCEPTED",
            json!([]),
            json!({"role": "code_reviewer"}),
        )
    };
    let ledger = || async {
        let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
        serde_json::from_str::<ReviewBudgetLedger>(&raw).unwrap()
    };
    let early = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(&early, accepted());
    executor::reviewer_settled(&h.ctx, &lead, &early)
        .await
        .unwrap();
    assert_eq!(recorded(&ledger().await, &early).1, RoleOutcome::Accepted);
    let marks = [
        (
            early.clone(),
            "link_over_cap_",
            "x_high:high",
            "above the policy cap high",
        ),
        (
            h.backend.delegate(&lead, REVIEW_MODEL),
            "link_clamp_",
            "x_high:high:resume",
            "above the policy cap high",
        ),
        (
            h.backend.delegate(&lead, REVIEW_MODEL),
            "link_cancelled_",
            "1",
            "policy cancelled",
        ),
    ];
    for (agent, prefix, value, _) in &marks {
        let key = format!("{prefix}{agent}");
        h.ctx.store.lock().await.kv_set(&key, value).unwrap();
        if agent != &early {
            h.backend.complete_delegated_with(agent, accepted());
        }
    }
    let capped = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(&capped, accepted());
    executor::reviewer_settled(&h.ctx, &lead, &capped)
        .await
        .unwrap();
    let ledger = ledger().await;
    for (agent, _, _, why) in &marks {
        let kinds: Vec<_> = ledger
            .records
            .iter()
            .filter(|r| r.agent == agent.as_str())
            .collect();
        assert!(!kinds.is_empty(), "{agent} is recorded: {ledger:?}");
        for record in kinds {
            let RoleRecordKind::Ineligible { reason, .. } = &record.kind else {
                panic!("an ineligible review is voided: {ledger:?}");
            };
            assert!(reason.contains(why), "{reason}");
        }
    }
    assert_eq!(
        recorded(&ledger, &capped),
        (
            Some(VerificationRole::CodeReviewer),
            RoleOutcome::Accepted,
            0
        ),
        "a fresh reviewer at the cap counts"
    );
    assert_eq!(ledger.reviewed_heads, [head.to_owned()]);
    assert!(!ledger.has_any_infra(), "a voided review is no outage");
}

/// Review 5 of #622, QA-9: an over-cap tester's BLOCKED T1 stands as blocker evidence beside
/// an eligible code acceptance at the same head, as base kept it; only its acceptance is void.
#[tokio::test]
async fn an_over_cap_tester_s_blocker_stands_beside_an_eligible_acceptance() {
    let h = roles_harness().await;
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let lead = lead_agent(&h.running().await.remove(0));
    let built = commit_file(&run.workspace, "src/lib.rs", "pub fn v() {}", "change");
    let head = built["commit"].as_str().unwrap();
    let code = h.backend.delegate(&lead, REVIEW_MODEL);
    let accepted = labelled(
        head,
        "ACCEPTED",
        json!([]),
        json!({"role": "code_reviewer"}),
    );
    h.backend.complete_delegated_with(&code, accepted);
    let tester = h.backend.delegate(&lead, REVIEW_MODEL);
    let marker = format!("link_over_cap_{tester}");
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&marker, "x_high:high")
        .unwrap();
    let t1 = json!([{"id": "T1", "blocking": true, "summary": "the suite fails"}]);
    let blocked = labelled(head, "BLOCKED", t1, json!({"role": "tester"}));
    h.backend.complete_delegated_with(&tester, blocked);
    for agent in [&code, &tester] {
        executor::reviewer_settled(&h.ctx, &lead, agent)
            .await
            .unwrap();
    }
    let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
    let ledger = serde_json::from_str::<ReviewBudgetLedger>(&raw).unwrap();
    assert_eq!(
        recorded(&ledger, &tester),
        (Some(VerificationRole::Tester), RoleOutcome::Blocked, 1),
        "the over-cap tester's blocker stands: {ledger:?}"
    );
    let passed = h.state(&item.id).await;
    assert!(
        !matches!(passed, QueueState::Succeeded { .. }),
        "T1 is open: {passed:?}"
    );
}

/// The #622 merge-review probe: before the watchdog ever sees a reviewer (its
/// `agent.created` not yet replayed after a reconnect), a review Aether still holds
/// above the policy's effort cap is read as voided, durably, never as a verdict.
#[tokio::test]
async fn an_over_cap_review_read_before_the_watchdog_counts_for_nothing() {
    let mut config = roles_config();
    config.models.max_effort = Some(Effort::High);
    let h = roles_harness_with(config).await;
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let lead = lead_agent(&h.running().await.remove(0));
    let built = commit_file(&run.workspace, "src/lib.rs", "pub fn v() {}", "change");
    let head = built["commit"].as_str().unwrap();
    let accepted = || {
        labelled(
            head,
            "ACCEPTED",
            json!([]),
            json!({"role": "code_reviewer"}),
        )
    };
    let over_cap = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.set_delegated_effort(&over_cap, Effort::XHigh);
    h.backend.complete_delegated_with(&over_cap, accepted());
    let marker = format!("link_over_cap_{over_cap}");
    assert_eq!(h.kv(&marker).await, None, "the watchdog never checked it");
    executor::reviewer_settled(&h.ctx, &lead, &over_cap)
        .await
        .unwrap();
    let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
    let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();
    let own: Vec<_> = ledger
        .records
        .iter()
        .filter(|r| r.agent == over_cap.as_str())
        .collect();
    assert!(
        own.iter()
            .all(|r| !matches!(r.kind, RoleRecordKind::Verdict { .. })),
        "an over-cap acceptance counted: {ledger:?}"
    );
    assert!(ledger.reviewed_heads.is_empty(), "{ledger:?}");
    assert_eq!(h.kv(&marker).await.as_deref(), Some("x_high:high"));
    let capped = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.set_delegated_effort(&capped, Effort::High);
    h.backend.complete_delegated_with(&capped, accepted());
    executor::reviewer_settled(&h.ctx, &lead, &capped)
        .await
        .unwrap();
    let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
    let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        recorded(&ledger, &capped).1,
        RoleOutcome::Accepted,
        "a reviewer at the cap counts"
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
