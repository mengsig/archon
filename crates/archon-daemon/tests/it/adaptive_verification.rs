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
    roles_harness_with(roles_config()).await
}

async fn roles_harness_with(config: Config) -> Harness {
    let h = Harness::with_config(config).await;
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

mod budget;
mod carried_scope;
mod delivery;
mod follow_up_issues;
mod selection;
mod strategy;
mod warm;
