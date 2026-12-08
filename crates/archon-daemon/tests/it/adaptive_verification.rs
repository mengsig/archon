//! End-to-end daemon tests for Adaptive Verification v1:
//! role selection, recommendations without fix cycles, selective/scope-invalidated
//! re-check, persistent budget across retries/respawns/restarts, infra-only and
//! infra+blocker delivery from Archon's records, and the `legacy` baseline switch.

use archon_core::aether_ids::AetherAgentId;
use archon_core::autonomy::{AutonomyPatch, ReviewLevel};
use archon_core::config::{Config, ReviewStrategy};
use archon_core::model_tier::{CatalogModel, ModelCatalog, Tier};
use archon_core::protocol::{EnqueueRequest, Reply, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun, review_budget_key};
use archon_daemon::executor;
use serde_json::{Value, json};

use crate::common::delivery::{FakeGh, add_origin, origin_of, pushed, record};
use crate::common::{Harness, MODEL, REVIEW_MODEL, git};

fn roles_config() -> Config {
    let mut config = Config::default();
    assert_eq!(
        config.review.strategy,
        ReviewStrategy::Roles,
        "default review strategy must be roles"
    );
    config.review.auto_repair = false;
    config.learning.explore_rate = 0.0;
    config
}

async fn roles_harness() -> Harness {
    let h = Harness::with_config(roles_config()).await;
    let catalog = ModelCatalog::new(vec![
        CatalogModel {
            model: MODEL.parse().unwrap(),
            tier: Some(Tier::Balanced),
            is_default: false,
        },
        CatalogModel {
            model: REVIEW_MODEL.parse().unwrap(),
            tier: Some(Tier::Strong),
            is_default: false,
        },
    ]);
    h.set_catalog(catalog).await;
    h
}

async fn enqueue_adaptive(h: &Harness, level: ReviewLevel) -> QueueItem {
    add_origin(h);
    let request = EnqueueRequest {
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(crate::common::REPO_NAME.into())),
        pipeline: Some("adaptive".into()),
        title: "adaptive verification change".into(),
        brief: "Original item brief verbatim for QA verification.".into(),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: Default::default(),
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: AutonomyPatch {
            review: Some(level),
            ..Default::default()
        },
        origin: None,
    };
    let Reply::Item(item) = h.cli(Request::Enqueue(request)).await.unwrap() else {
        panic!("enqueue must return item");
    };
    h.dispatch().await;
    item
}

fn commit_file(workspace: &std::path::Path, rel: &str, content: &str, msg: &str) -> Value {
    let path = workspace.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, content).unwrap();
    git(workspace, &["add", rel]);
    git(workspace, &["commit", "-qm", msg]);
    record(workspace)
}

fn role_outcome(
    role: &str,
    outcome: &str,
    head: &str,
    base: Option<&str>,
    findings: Value,
    resolved: Value,
    scope_paths: Value,
) -> StageOutcome {
    let mut data = json!({
        "role": role,
        "outcome": outcome,
        "head": head,
        "findings": findings,
        "resolved_findings": resolved,
        "scope_paths": scope_paths,
    });
    if let Some(base) = base {
        data["base"] = json!(base);
    }
    StageOutcome::Completed {
        summary: format!("Role {role} finished.\nVERDICT: {outcome}"),
        structured: Some(data),
    }
}

fn lead_agent(stage: &StageRun) -> AetherAgentId {
    stage.aether_agent.clone().expect("running stage has lead")
}

/// Persistent review budget is NOT reset by stage retry, respawned pipeline,
/// replacement reviewers, or daemon restarts; exhaustion with open blockers
/// delivers a draft PR listing open finding IDs with NO automatic re-entry.
#[tokio::test]
async fn budget_not_reset_by_retry_respawn_or_restart() {
    let mut h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run1 = h.run(&item.id).await;
    let stage1 = h.running().await.remove(0);
    let lead1 = lead_agent(&stage1);

    // Head 1: code_reviewer blocks with CR-1.
    let h1 = commit_file(
        &run1.workspace,
        "src/lib.rs",
        "pub fn v() -> u8 { 1 }\n",
        "h1",
    );
    let r1 = h.backend.delegate(&lead1, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &r1,
        role_outcome(
            "code_reviewer",
            "BLOCKED",
            h1["commit"].as_str().unwrap(),
            None,
            json!([{"id": "CR-1", "blocking": true, "location": "src/lib.rs:1", "summary": "returns 1"}]),
            json!([]),
            json!(["src/lib.rs"]),
        ),
    );
    executor::reviewer_settled(&h.ctx, &lead1, &r1)
        .await
        .unwrap();

    // Head 2: fix still blocked with CR-1.
    let h2 = commit_file(
        &run1.workspace,
        "src/lib.rs",
        "pub fn v() -> u8 { 2 }\n",
        "h2",
    );
    let r2 = h.backend.delegate(&lead1, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &r2,
        role_outcome(
            "code_reviewer",
            "BLOCKED",
            h2["commit"].as_str().unwrap(),
            Some(h1["commit"].as_str().unwrap()),
            json!([{"id": "CR-1", "blocking": true, "location": "src/lib.rs:1", "summary": "still wrong"}]),
            json!([]),
            json!(["src/lib.rs"]),
        ),
    );
    executor::reviewer_settled(&h.ctx, &lead1, &r2)
        .await
        .unwrap();

    // Daemon restart + stage retry (new pipeline run on same item).
    let mut next_cfg = roles_config();
    next_cfg.github.binary = h.ctx.config.github.binary.clone();
    h.restart_with(next_cfg);
    archon_daemon::executor::recover(&h.ctx).await.unwrap();
    let ledger_raw = h
        .ctx
        .store
        .lock()
        .await
        .kv_get(&review_budget_key(&item.id))
        .unwrap()
        .expect("durable budget survives restart");
    let ledger: archon_pipeline::review::roles::ReviewBudgetLedger =
        serde_json::from_str(&ledger_raw).unwrap();
    assert_eq!(
        ledger.reviewed_heads.len(),
        2,
        "2 heads persisted across restart"
    );
    assert_eq!(ledger.fix_batches, 1);

    // Uncommitted work prevents draft delivery. Retry the item in a new pipeline.
    std::fs::write(run1.workspace.join("src/lib.rs"), "unfinished fix").unwrap();
    h.settle_running(|_| StageOutcome::Failed {
        error: "stopped for retry".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));

    h.cli(Request::RetryItem {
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

    let run2 = h
        .ctx
        .store
        .lock()
        .await
        .runs_for_item(&item.id)
        .unwrap()
        .into_iter()
        .last()
        .unwrap();
    assert_ne!(run2.id, run1.id, "retry created a respawned pipeline run");
    let stage2 = h.running().await.remove(0);
    let lead2 = lead_agent(&stage2);

    // Head 3 (3rd and final reviewed head across both runs): still blocked with CR-1.
    let h3 = commit_file(
        &run2.workspace,
        "src/lib.rs",
        "pub fn v() -> u8 { 3 }\n",
        "h3",
    );
    let r3 = h.backend.delegate(&lead2, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &r3,
        role_outcome(
            "code_reviewer",
            "BLOCKED",
            h3["commit"].as_str().unwrap(),
            Some(h2["commit"].as_str().unwrap()),
            json!([{"id": "CR-1", "blocking": true, "location": "src/lib.rs:1", "summary": "still broken"}]),
            json!([]),
            json!(["src/lib.rs"]),
        ),
    );
    executor::reviewer_settled(&h.ctx, &lead2, &r3)
        .await
        .unwrap();

    // Head 4 must be REFUSED by the persistent slot check (budget NOT reset by retry/respawn/restart).
    let _h4 = commit_file(
        &run2.workspace,
        "src/lib.rs",
        "pub fn v() -> u8 { 4 }\n",
        "h4",
    );
    let r4 = h.backend.delegate(&lead2, REVIEW_MODEL);
    let children = h.ctx.backend.descendants(&lead2).await.unwrap();
    let refusal = executor::adaptive_reviewer_slot(&h.ctx, &stage2, &lead2, &r4, &children, 1)
        .await
        .unwrap();
    assert!(
        refusal
            .as_deref()
            .is_some_and(|why| why.contains("budget exhausted")),
        "4th head must be refused across retry/respawn/restart: {refusal:?}"
    );
    h.backend.stop_delegated(
        &r4,
        StageOutcome::Cancelled {
            reason: Some("budget exhausted".into()),
        },
    );

    // Reset back to head 3 and submit ship record: budget exhausted with open blocker CR-1 -> draft PR, NO auto re-entry.
    git(
        &run2.workspace,
        &["reset", "--quiet", "--hard", h3["commit"].as_str().unwrap()],
    );
    let ship = record(&run2.workspace);
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Exhausted budget with CR-1 open.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert!(
        gh.is_draft(1),
        "exhaustion with open blockers delivers a draft PR"
    );
    let (_, body) = gh.pr_labels(1);
    assert!(
        body.contains("CR-1"),
        "draft PR body must list open finding ID: {body}"
    );
    assert_eq!(
        h.running().await.len(),
        0,
        "no automatic re-entry after draft delivery"
    );
}

/// ACCEPTED_WITH_RECOMMENDATIONS never triggers a fix cycle and records
/// recommendations on the PR body without forcing a draft PR.
#[tokio::test]
async fn recommendations_never_trigger_fix_cycle_and_land_on_pr_body() {
    let h = Harness::with_config(Config::default()).await;
    let marker = h.dir.path().join("checked-head");
    let command = format!("git rev-parse HEAD > '{}'", marker.display());
    crate::fast_check_gate::fast_check(&h, &command).await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    let h1 = commit_file(
        &run.workspace,
        "src/lib.rs",
        "pub fn ok() -> bool { true }\n",
        "feat",
    );
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &reviewer,
        role_outcome(
            "code_reviewer",
            "ACCEPTED_WITH_RECOMMENDATIONS",
            h1["commit"].as_str().unwrap(),
            None,
            json!([{"id": "REC-1", "blocking": false, "location": "src/lib.rs:1", "summary": "add doc comment"}]),
            json!([]),
            json!(["src/lib.rs"]),
        ),
    );
    executor::reviewer_settled(&h.ctx, &lead, &reviewer)
        .await
        .unwrap();
    assert!(
        h.backend.messages().is_empty(),
        "recommendations must never send a fix-cycle notification: {:?}",
        h.backend.messages()
    );

    let precheck = Request::SubmitVerdict {
        caller: Some(lead.clone()),
        restating: false,
        summary: "Done.".into(),
        structured: Some(h1.clone()),
    };
    assert!(matches!(
        crate::verdict_restatement::forwarded_reply(&h, &lead, precheck)
            .await
            .unwrap(),
        Reply::Ok
    ));
    let state = crate::fast_check_gate::settled(&h, &item.id, h1.clone()).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert_eq!(
        std::fs::read_to_string(marker).unwrap().trim(),
        h1["commit"].as_str().unwrap()
    );
    assert!(
        !gh.is_draft(1),
        "recommendations alone must open a ready PR, not draft"
    );
    let (_, body) = gh.pr_labels(1);
    assert!(
        body.contains("REC-1") && body.contains("add doc comment"),
        "recommendations must be recorded on the PR body: {body}"
    );
}

/// Role selection honours review-level minimums (`none`=0, `standard`>=1, `strict`>=2
/// across vendors when available) and the code-reviewer rule (required for code,
/// optional for docs-only).
#[tokio::test]
async fn role_selection_honours_review_level_minimums_and_code_reviewer_rule() {
    // 1. Standard code change without code_reviewer is refused.
    {
        let h = roles_harness().await;
        let gh = FakeGh::install(&h);
        let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
        let run = h.run(&item.id).await;
        let stage = h.running().await.remove(0);
        let lead = lead_agent(&stage);

        let h1 = commit_file(&run.workspace, "src/lib.rs", "pub fn x() {}\n", "code");
        let qa = h.backend.delegate(&lead, REVIEW_MODEL);
        h.backend.complete_delegated_with(
            &qa,
            role_outcome(
                "qa",
                "ACCEPTED",
                h1["commit"].as_str().unwrap(),
                None,
                json!([]),
                json!([]),
                json!([]),
            ),
        );
        h.settle_running(|_| StageOutcome::Completed {
            summary: "Done.".into(),
            structured: Some(h1.clone()),
        })
        .await;
        h.dispatch().await;
        assert_eq!(
            gh.count("pr create"),
            0,
            "code change without code_reviewer must not ship"
        );
        let settled = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
        let unverified = settled.structured.as_ref().unwrap()["review"]["unverified"]
            .as_str()
            .expect("review refusal recorded");
        assert!(
            unverified.contains("code_reviewer"),
            "refusal must cite code_reviewer rule: {unverified}"
        );
    }

    // 2. Standard docs-only change with QA alone passes.
    {
        let h = roles_harness().await;
        let gh = FakeGh::install(&h);
        let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
        let run = h.run(&item.id).await;
        let stage = h.running().await.remove(0);
        let lead = lead_agent(&stage);

        let h1 = commit_file(&run.workspace, "docs/guide.md", "# Guide\n", "docs");
        let qa = h.backend.delegate(&lead, REVIEW_MODEL);
        h.backend.complete_delegated_with(
            &qa,
            role_outcome(
                "qa",
                "ACCEPTED",
                h1["commit"].as_str().unwrap(),
                None,
                json!([]),
                json!([]),
                json!(["docs/guide.md"]),
            ),
        );
        h.settle_running(|_| StageOutcome::Completed {
            summary: "Docs updated.".into(),
            structured: Some(h1.clone()),
        })
        .await;
        h.dispatch().await;
        assert!(matches!(
            h.state(&item.id).await,
            QueueState::Succeeded { .. }
        ));
        assert_eq!(gh.count("pr create"), 1);
    }

    // 3. Strict requires >=2 roles from different vendors when multiple vendors are available.
    {
        let h = roles_harness().await;
        let gh = FakeGh::install(&h);
        let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
        let run = h.run(&item.id).await;
        let stage = h.running().await.remove(0);
        let lead = lead_agent(&stage);

        let h1 = commit_file(
            &run.workspace,
            "src/lib.rs",
            "pub fn strict() {}\n",
            "strict",
        );
        // Only 1 role (same vendor) -> refused if settled now.
        let cr = h.backend.delegate(&lead, REVIEW_MODEL);
        h.backend.complete_delegated_with(
            &cr,
            role_outcome(
                "code_reviewer",
                "ACCEPTED",
                h1["commit"].as_str().unwrap(),
                None,
                json!([]),
                json!([]),
                json!(["src/lib.rs"]),
            ),
        );
        // Add a second role on the OTHER vendor -> strict passes!
        let tester = h.backend.delegate(&lead, MODEL);
        h.backend.complete_delegated_with(
            &tester,
            role_outcome(
                "tester",
                "ACCEPTED",
                h1["commit"].as_str().unwrap(),
                None,
                json!([]),
                json!([]),
                json!(["src/lib.rs"]),
            ),
        );
        h.settle_running(|_| StageOutcome::Completed {
            summary: "Strict verified.".into(),
            structured: Some(h1.clone()),
        })
        .await;
        h.dispatch().await;
        assert!(matches!(
            h.state(&item.id).await,
            QueueState::Succeeded { .. }
        ));
        assert_eq!(gh.count("pr create"), 1);
    }

    // 4. Review level none requires 0 roles.
    {
        let h = roles_harness().await;
        let gh = FakeGh::install(&h);
        let item = enqueue_adaptive(&h, ReviewLevel::None).await;
        let run = h.run(&item.id).await;
        let h1 = commit_file(&run.workspace, "src/lib.rs", "pub fn none() {}\n", "none");
        h.settle_running(|_| StageOutcome::Completed {
            summary: "No review owed.".into(),
            structured: Some(h1.clone()),
        })
        .await;
        h.dispatch().await;
        assert!(matches!(
            h.state(&item.id).await,
            QueueState::Succeeded { .. }
        ));
        assert_eq!(gh.count("pr create"), 1);
    }
}

/// Only blocking roles re-check when a fix does not touch accepted roles' scopes;
/// acceptance IS invalidated when a fix touches an accepted role's scope materially.
#[tokio::test]
async fn only_blocking_roles_recheck_and_scope_invalidation_forces_recheck() {
    // Case A: fix touches src/core.rs (NOT tester's scope src/api.rs) -> only code_reviewer re-checks.
    {
        let h = roles_harness().await;
        let gh = FakeGh::install(&h);
        let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
        let run = h.run(&item.id).await;
        let stage = h.running().await.remove(0);
        let lead = lead_agent(&stage);

        let h1 = commit_file(
            &run.workspace,
            "src/core.rs",
            "pub fn a() -> u8 { 0 }\n",
            "h1",
        );
        let cr = h.backend.delegate(&lead, REVIEW_MODEL);
        let tester = h.backend.delegate(&lead, MODEL);
        h.backend.complete_delegated_with(
            &cr,
            role_outcome(
                "code_reviewer",
                "BLOCKED",
                h1["commit"].as_str().unwrap(),
                None,
                json!([{"id": "CR-1", "blocking": true, "location": "src/core.rs:1", "summary": "returns 0"}]),
                json!([]),
                json!(["src/core.rs"]),
            ),
        );
        h.backend.complete_delegated_with(
            &tester,
            role_outcome(
                "tester",
                "ACCEPTED",
                h1["commit"].as_str().unwrap(),
                None,
                json!([]),
                json!([]),
                json!(["src/api.rs"]),
            ),
        );
        executor::reviewer_settled(&h.ctx, &lead, &cr)
            .await
            .unwrap();
        executor::reviewer_settled(&h.ctx, &lead, &tester)
            .await
            .unwrap();

        // Fix touches ONLY src/core.rs.
        let h2 = commit_file(
            &run.workspace,
            "src/core.rs",
            "pub fn a() -> u8 { 1 }\n",
            "h2",
        );
        let cr2 = h.backend.delegate(&lead, REVIEW_MODEL);
        let extra = h.backend.delegate(&lead, MODEL);
        let children = h.ctx.backend.descendants(&lead).await.unwrap();
        // Only 1 role (code_reviewer) needs re-check; spawning a 2nd reviewer for head 2 is refused.
        assert!(
            executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &cr2, &children, 2)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &extra, &children, 2)
                .await
                .unwrap()
                .is_some(),
            "only blocking roles should re-check on head 2"
        );
        h.backend.complete_delegated_with(
            &cr2,
            role_outcome(
                "code_reviewer",
                "ACCEPTED",
                h2["commit"].as_str().unwrap(),
                Some(h1["commit"].as_str().unwrap()),
                json!([]),
                json!([{"id": "CR-1", "resolved": true, "evidence": "returns 1"}]),
                json!(["src/core.rs"]),
            ),
        );
        // Cancel the unused extra agent before finishing.
        h.backend.stop_delegated(
            &extra,
            StageOutcome::Cancelled {
                reason: Some("not needed".into()),
            },
        );
        h.settle_running(|_| StageOutcome::Completed {
            summary: "Fixed CR-1.".into(),
            structured: Some(h2.clone()),
        })
        .await;
        h.dispatch().await;
        assert!(matches!(
            h.state(&item.id).await,
            QueueState::Succeeded { .. }
        ));
        assert_eq!(gh.count("pr create"), 1);
    }

    // Case B: fix touches src/api.rs (INSIDE tester's scope) -> tester acceptance is invalidated!
    {
        let h = roles_harness().await;
        let gh = FakeGh::install(&h);
        let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
        let run = h.run(&item.id).await;
        let stage = h.running().await.remove(0);
        let lead = lead_agent(&stage);

        let h1 = commit_file(
            &run.workspace,
            "src/api.rs",
            "pub fn api() -> u8 { 0 }\n",
            "h1",
        );
        let cr = h.backend.delegate(&lead, REVIEW_MODEL);
        let tester = h.backend.delegate(&lead, MODEL);
        h.backend.complete_delegated_with(
            &cr,
            role_outcome(
                "code_reviewer",
                "BLOCKED",
                h1["commit"].as_str().unwrap(),
                None,
                json!([{"id": "CR-2", "blocking": true, "location": "src/api.rs:1", "summary": "bad"}]),
                json!([]),
                json!(["src/api.rs"]),
            ),
        );
        h.backend.complete_delegated_with(
            &tester,
            role_outcome(
                "tester",
                "ACCEPTED",
                h1["commit"].as_str().unwrap(),
                None,
                json!([]),
                json!([]),
                json!(["src/api.rs"]),
            ),
        );

        // Fix modifies src/api.rs, materially touching tester's scope.
        let h2 = commit_file(
            &run.workspace,
            "src/api.rs",
            "pub fn api() -> u8 { 2 }\n",
            "h2",
        );
        let cr2 = h.backend.delegate(&lead, REVIEW_MODEL);
        h.backend.complete_delegated_with(
            &cr2,
            role_outcome(
                "code_reviewer",
                "ACCEPTED",
                h2["commit"].as_str().unwrap(),
                Some(h1["commit"].as_str().unwrap()),
                json!([]),
                json!([{"id": "CR-2", "resolved": true, "evidence": "returns 2"}]),
                json!(["src/api.rs"]),
            ),
        );
        // Settling without re-checking invalidated tester must be refused!
        h.settle_running(|_| StageOutcome::Completed {
            summary: "Fixed CR-2.".into(),
            structured: Some(h2.clone()),
        })
        .await;
        h.dispatch().await;
        assert_eq!(
            gh.count("pr create"),
            0,
            "invalidated tester must block shipping"
        );
        let settled = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
        let unverified = settled.structured.as_ref().unwrap()["review"]["unverified"]
            .as_str()
            .expect("review refusal recorded");
        assert!(
            unverified.contains("tester"),
            "refusal should name invalidated role: {unverified}"
        );
    }
}

/// Infra-only review history + committed head + clean tree -> delivered with
/// outage note, whatever arbitrary text the lead failed with.
#[tokio::test]
async fn infra_only_history_with_committed_head_delivers_with_note() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    let h1 = commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.stop_delegated(
        &reviewer,
        StageOutcome::Failed {
            error: "provider HTTP 503 upstream timeout".into(),
            infra: true,
        },
    );

    // Lead fails with arbitrary text that does NOT match any `delivery::reported` prefix!
    h.settle_running(|_| StageOutcome::Failed {
        error: "bailing out because my subagent died unexpectedly".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!(
            "infra-only history + committed head must deliver with note: {:?}",
            h.state(&item.id).await
        );
    };
    assert!(
        summary.contains("Review could not be completed")
            && summary.contains("delivered unreviewed"),
        "summary must carry outage note: {summary}"
    );
    assert_eq!(
        pushed(&origin_of(&h), &run.branch).as_deref(),
        h1["commit"].as_str()
    );
    assert_eq!(gh.count("pr create"), 1);
    assert!(!gh.is_draft(1));
}

/// Infra outcome + known open blocker + committed head -> draft PR listing open
/// finding IDs (known open blockers take precedence over infra-only delivery).
#[tokio::test]
async fn infra_plus_open_blocker_delivers_draft_pr() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    let h1 = commit_file(&run.workspace, "src/lib.rs", "pub fn buggy() {}\n", "work");
    let cr = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &cr,
        role_outcome(
            "code_reviewer",
            "BLOCKED",
            h1["commit"].as_str().unwrap(),
            None,
            json!([{"id": "CR-42", "blocking": true, "location": "src/lib.rs:1", "summary": "missing check"}]),
            json!([]),
            json!(["src/lib.rs"]),
        ),
    );
    let tester = h.backend.delegate(&lead, MODEL);
    h.backend.stop_delegated(
        &tester,
        StageOutcome::Failed {
            error: "sandbox crashed".into(),
            infra: true,
        },
    );

    h.settle_running(|_| StageOutcome::Failed {
        error: "tester crashed while code_reviewer had blockers".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert!(
        matches!(h.state(&item.id).await, QueueState::Succeeded { .. }),
        "infra + open blocker delivers as draft PR: {:?}",
        h.state(&item.id).await
    );
    assert!(
        gh.is_draft(1),
        "must open as draft PR when open blockers exist"
    );
    let (_, body) = gh.pr_labels(1);
    assert!(
        body.contains("CR-42"),
        "draft PR must list open finding ID: {body}"
    );
    assert_eq!(h.running().await.len(), 0, "no auto re-entry after draft");
}

/// Infra-only history with NO committed work beyond base (or dirty tree) stays Failed.
#[tokio::test]
async fn no_committed_work_stays_failed() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    // No commit beyond base; reviewer crashes.
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.stop_delegated(
        &reviewer,
        StageOutcome::Failed {
            error: "provider outage".into(),
            infra: true,
        },
    );
    h.settle_running(|_| StageOutcome::Failed {
        error: "reviewer died".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
    assert_eq!(gh.count("pr create"), 0);
    assert!(pushed(&origin_of(&h), &run.branch).is_none());
}

/// Baseline switch: `[review] strategy = "legacy"` still runs the old gate, and
/// in-flight runs without a stored strategy still settle under legacy after upgrading
/// to default `"roles"`.
#[tokio::test]
async fn legacy_knob_and_inflight_legacy_runs_settle_under_old_gate() {
    // 1. Explicit `strategy = "legacy"` runs the legacy gate.
    let mut legacy_cfg = Config::default();
    legacy_cfg.review.strategy = ReviewStrategy::Legacy;
    legacy_cfg.review.auto_repair = false;
    legacy_cfg.learning.explore_rate = 0.0;
    let h = Harness::with_config(legacy_cfg).await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let req = h.backend.requests()[0].clone();
    assert!(
        req.instructions.contains("VERDICT: PASS"),
        "legacy strategy must render legacy contract"
    );
    assert!(
        !req.instructions
            .contains("VERDICT: ACCEPTED_WITH_RECOMMENDATIONS"),
        "legacy strategy must not render role contract"
    );
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let h1 = commit_file(
        &run.workspace,
        "src/lib.rs",
        "pub fn legacy() {}\n",
        "legacy",
    );
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated(
        &reviewer,
        json!({"verdict": "pass", "head": h1["commit"], "findings": []}),
    );
    let mut ship = h1.clone();
    ship["review"] = json!({"verdict": "pass", "reviewers": [reviewer.as_str()]});
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Legacy pass.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert_eq!(gh.count("pr create"), 1);

    // Simulate a run whose frozen manifest and stored spawn predate review strategies.
    //    restarting under default `strategy = "roles"`: it MUST still settle under legacy!
    let mut h2 = Harness::new().await;
    let gh2 = FakeGh::install(&h2);
    let item2 = enqueue_adaptive(&h2, ReviewLevel::Standard).await;
    let run2 = h2.run(&item2.id).await;
    let stage2 = h2.running().await.remove(0);
    {
        let mut store = h2.ctx.store.lock().await;
        let manifest = h2
            .ctx
            .paths
            .data_dir
            .join("pipeline-runs")
            .join(run2.id.as_str())
            .join("adaptive/pipeline.toml");
        let frozen = std::fs::read_to_string(&manifest).unwrap();
        assert!(frozen.contains("strategy = \"legacy\""));
        std::fs::write(manifest, frozen.replace("strategy = \"legacy\"", "")).unwrap();
        let spawn_key = format!("spawn_request:{}", stage2.id);
        let raw = store.kv_get(&spawn_key).unwrap().unwrap();
        let mut spawn: Value = serde_json::from_str(&raw).unwrap();
        spawn.as_object_mut().unwrap().remove("review_strategy");
        store.kv_set(&spawn_key, &spawn.to_string()).unwrap();
    }
    let mut upgraded = roles_config();
    upgraded.github.binary = h2.ctx.config.github.binary.clone();
    h2.restart_with(upgraded);
    archon_daemon::executor::recover(&h2.ctx).await.unwrap();
    let lead2 = lead_agent(&stage2);
    let commit2 = commit_file(
        &run2.workspace,
        "src/lib.rs",
        "pub fn inflight() {}\n",
        "inflight",
    );
    let rev2 = h2.backend.delegate(&lead2, REVIEW_MODEL);
    h2.backend.complete_delegated(
        &rev2,
        json!({"verdict": "pass", "head": commit2["commit"], "findings": []}),
    );
    let mut ship2 = commit2.clone();
    ship2["review"] = json!({"verdict": "pass", "reviewers": [rev2.as_str()]});
    h2.settle_running(|_| StageOutcome::Completed {
        summary: "In-flight legacy pass.".into(),
        structured: Some(ship2.clone()),
    })
    .await;
    h2.dispatch().await;
    assert!(
        matches!(h2.state(&item2.id).await, QueueState::Succeeded { .. }),
        "in-flight legacy run must still settle after upgrading to default roles strategy: {:?}",
        h2.state(&item2.id).await
    );
    assert_eq!(gh2.count("pr create"), 1);
}

#[tokio::test]
async fn overlapping_reviewer_callbacks_keep_both_item_reservations() {
    let h = roles_harness().await;
    let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    commit_file(&run.workspace, "src/lib.rs", "fn a() {}", "work");
    let a = h.backend.delegate(&lead, MODEL);
    let b = h.backend.delegate(&lead, REVIEW_MODEL);
    let children = h.ctx.backend.descendants(&lead).await.unwrap();
    let slots = async {
        tokio::join!(
            executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &a, &children[..1], 2),
            executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &b, &children[1..], 2)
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
    assert_eq!(ledger.spawned_reviewers.len(), 2);
    assert!(
        ledger.spawned_reviewers.contains(&a.to_string())
            && ledger.spawned_reviewers.contains(&b.to_string())
    );
}

#[tokio::test]
async fn mixed_readable_and_infra_results_do_not_excuse_a_failed_lead() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let ship = commit_file(&run.workspace, "src/lib.rs", "fn a() {}", "work");
    let cr = h.backend.delegate(&lead, MODEL);
    h.backend.complete_delegated_with(
        &cr,
        role_outcome(
            "code_reviewer",
            "ACCEPTED",
            ship["commit"].as_str().unwrap(),
            None,
            json!([]),
            json!([]),
            json!([]),
        ),
    );
    let tester = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend
        .stop_delegated(&tester, StageOutcome::Cancelled { reason: None });
    h.settle_running(|_| StageOutcome::Failed {
        error: "Reviewer infrastructure: outage".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
    assert_eq!(gh.count("pr create"), 0);
}

#[tokio::test]
async fn corrupt_item_review_records_propagate_through_outage_recovery() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    commit_file(&run.workspace, "docs/a.md", "work", "work");
    let key = review_budget_key(&item.id);
    h.ctx.store.lock().await.kv_set(&key, "{}").unwrap();
    let error = executor::stage_settled(
        &h.ctx,
        &lead,
        StageOutcome::Failed {
            error: "Reviewer infrastructure: unavailable".into(),
            infra: false,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, archon_core::error::ArchonError::Corrupt(_)),
        "{error}"
    );
    assert_eq!(h.kv(&key).await.as_deref(), Some("{}"));
    assert_eq!(gh.count("pr create"), 0);
}

#[tokio::test]
async fn original_reviewer_session_can_clear_its_blocker_only_on_the_fixed_head() {
    use archon_aether::{
        AetherBackend, AetherClient, AetherLink,
        fake::{self, FakeAether, Scripted},
    };
    use archon_core::ports::AgentBackend;
    use std::sync::Arc;

    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let reviewer = h.backend.delegate(&lead, MODEL);
    let children = h.ctx.backend.descendants(&lead).await.unwrap();
    let task = children[0].task.as_ref().unwrap();
    let first = commit_file(&run.workspace, "src/lib.rs", "fn a() {}", "work");
    let first = first["commit"].as_str().unwrap();
    let findings = json!([{"id":"CR-1","summary":"missing check","blocking":true}]);
    h.backend.complete_delegated_with(
        &reviewer,
        role_outcome(
            "code_reviewer",
            "BLOCKED",
            first,
            None,
            findings,
            json!([]),
            json!([]),
        ),
    );
    executor::reviewer_settled(&h.ctx, &lead, &reviewer)
        .await
        .unwrap();
    let fixed = commit_file(&run.workspace, "src/lib.rs", "fn checked() {}", "fix");
    let result = json!({"role":"code_reviewer","outcome":"ACCEPTED","base":first,"head":fixed["commit"],"findings":[],"resolved_findings":[{"id":"CR-1","resolved":true}]});
    let temp = tempfile::tempdir().unwrap();
    let wire = FakeAether::start(&temp.path().join("warm.sock"))
        .await
        .unwrap();
    let status =
        json!({"state":"completed","result":{"summary":"VERDICT: BLOCKED","artifacts":[]}});
    let mut original = fake::task(
        task.as_str(),
        Some(reviewer.as_str()),
        fake::FAKE_RUN,
        status,
    );
    original["objective"] = format!("Review role: code_reviewer\nReview head: {first}").into();
    wire.set_default("get_task", Scripted::reply("task", original));
    let text = format!("Review result: {result}\nVERDICT: ACCEPTED");
    for (seq, kind) in [
        (
            2,
            json!({"type":"agent.message","role":"assistant","content":[{"type":"text","text":text}]}),
        ),
        (1, json!({"type":"task.completed"})),
    ] {
        let mut event = fake::event(Some(reviewer.as_str()), Some(task.as_str()), kind);
        event["seq"] = seq.into();
        event["at"] = "2026-01-02T12:00:00Z".into();
        wire.script("get_events", Scripted::reply("events", json!([event])));
    }
    let link = Arc::new(AetherLink::new());
    link.replace(Some(Arc::new(
        AetherClient::connect(&wire.endpoint()).await.unwrap(),
    )))
    .unwrap();
    let backend = AetherBackend::new(link, h.ctx.config.models.policy());
    let reply = backend
        .review_outcome(&reviewer, task)
        .await
        .unwrap()
        .unwrap();
    h.backend.complete_delegated_with(&reviewer, reply);
    h.settle_running(|_| StageOutcome::Completed {
        summary: "fixed".into(),
        structured: Some(fixed.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert_eq!(
        pushed(&origin_of(&h), &run.branch).as_deref(),
        fixed["commit"].as_str()
    );
    assert!(!gh.is_draft(1));
}
