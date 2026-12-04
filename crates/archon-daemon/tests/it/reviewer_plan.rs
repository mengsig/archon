//! A reviewer plan (`<stage>.review`) its stage cannot use is refused where
//! it is named (enqueue, `update_item`), where the item is steered, and again
//! at dispatch, with an error naming the key, the value and the rule.

use crate::common;

use archon_core::autonomy::AutonomyPatch;
use archon_core::config::Config;
use archon_core::model::{Effort, ModelPlanDraft};
use archon_core::model_tier::{CatalogModel, ModelCatalog, Tier};
use archon_core::protocol::{EnqueueRequest, ItemPatch, PauseTarget, Reply, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::steer::Steer;
use common::{Harness, REPO_NAME};
use serde_json::json;

pub(super) const BALANCED: &str = "claude-code/claude-sonnet-5";
pub(super) const FAST: &str = "claude-code/claude-haiku-5";

pub(super) async fn harness(config: Config) -> Harness {
    let h = Harness::with_config(config).await;
    let entry = |model: &str, tier| CatalogModel {
        model: model.parse().unwrap(),
        tier: Some(tier),
        is_default: false,
    };
    let models = vec![entry(FAST, Tier::Fast), entry(BALANCED, Tier::Balanced)];
    h.set_catalog(ModelCatalog::new(models)).await;
    h
}

pub(super) fn draft(plan: serde_json::Value) -> ModelPlanDraft {
    serde_json::from_value(plan).expect("a plan draft")
}

/// The implementer on [`BALANCED`] and its reviewer on `reviewer` at `effort`.
fn reviewed_plan(reviewer: &str, effort: &str) -> ModelPlanDraft {
    draft(json!({
        "implement": [{"model": BALANCED, "effort": "medium"}],
        "implement.review": [{"model": reviewer, "effort": effort}],
    }))
}

fn request(pipeline: &str, plan: ModelPlanDraft, knobs: &str) -> EnqueueRequest {
    EnqueueRequest {
        request_excerpt: None,
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some(pipeline.into()),
        title: "a reviewed change".into(),
        brief: "brief".into(),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: plan,
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: AutonomyPatch::parse_list(knobs).expect("knobs"),
        origin: None,
    }
}

pub(super) async fn enqueue(
    h: &Harness,
    plan: ModelPlanDraft,
    knobs: &str,
) -> Result<QueueItem, String> {
    match h
        .cli(Request::Enqueue(request("direct", plan, knobs)))
        .await
    {
        Ok(Reply::Item(item)) => Ok(item),
        Ok(other) => panic!("enqueue replied {other:?}"),
        Err(error) => Err(error.to_string()),
    }
}

async fn update(h: &Harness, item: &QueueItem, patch: ItemPatch) -> Result<QueueItem, String> {
    let request = Request::UpdateItem {
        item: item.id.clone(),
        patch,
    };
    match h.cli(request).await {
        Ok(Reply::Item(item)) => Ok(item),
        Ok(other) => panic!("update replied {other:?}"),
        Err(error) => Err(error.to_string()),
    }
}

fn pause() -> Request {
    Request::Pause(PauseTarget::Global { hard: false })
}

#[tokio::test]
async fn enqueue_refuses_a_reviewer_plan_its_stage_cannot_use() {
    let mut config = Config::default();
    config.models.deny = vec![FAST.parse().unwrap()];
    config.models.max_effort = Some(Effort::High);
    let h = harness(config).await;

    let error = enqueue(&h, reviewed_plan(BALANCED, "low"), "review=none")
        .await
        .unwrap_err();
    assert!(error.contains("model_plan \"implement.review\""), "{error}");
    assert!(
        error.contains("delegates no reviewers at review level none"),
        "{error}"
    );

    let error = enqueue(&h, reviewed_plan(FAST, "low"), "review=standard")
        .await
        .unwrap_err();
    let named = format!("reviewer 1 ({FAST} at effort low) cannot be delegated");
    assert!(error.contains(&named), "{error}");
    assert!(error.contains("is not allowed"), "{error}");

    let error = enqueue(&h, reviewed_plan(BALANCED, "x_high"), "review=standard")
        .await
        .unwrap_err();
    assert!(
        error.contains("\"implement.review\": reviewer 1"),
        "{error}"
    );
    assert!(
        error.contains("exceeds the configured maximum high"),
        "{error}"
    );

    let item = enqueue(&h, reviewed_plan(BALANCED, "low"), "review=standard").await;
    assert!(item.is_ok(), "a usable reviewer plan is taken: {item:?}");
}

#[tokio::test]
async fn update_item_refuses_a_reviewer_plan_for_a_stage_that_delegates_none() {
    let h = harness(Config::default()).await;
    h.cli(pause()).await.expect("pause");
    let plan = draft(json!({"implement": [{"model": BALANCED, "effort": "medium"}]}));
    let item = enqueue(&h, plan, "review=none").await.expect("enqueued");

    let named = ItemPatch {
        model_plan: Some(reviewed_plan(BALANCED, "low")),
        ..ItemPatch::default()
    };
    let error = update(&h, &item, named.clone()).await.unwrap_err();
    assert!(error.contains("\"implement.review\""), "{error}");
    assert!(
        error.contains("delegates no reviewers at review level none"),
        "{error}"
    );
    assert!(
        !h.item(&item.id)
            .await
            .model_plan
            .0
            .contains_key("implement.review"),
        "nothing is stored"
    );

    let raised = ItemPatch {
        autonomy: Some(AutonomyPatch::parse_list("review=standard").expect("knobs")),
        ..ItemPatch::default()
    };
    update(&h, &item, raised)
        .await
        .expect("the review is raised");
    let updated = update(&h, &item, named)
        .await
        .expect("now the stage delegates reviewers");
    assert_eq!(
        updated.model_plan.0["implement.review"][0]
            .model
            .to_string(),
        BALANCED
    );
}

#[tokio::test]
async fn a_steer_refuses_a_reviewer_plan_the_narrowed_policy_denies() {
    let h = harness(Config::default()).await;
    h.cli(pause()).await.expect("pause");
    let item = enqueue(&h, reviewed_plan(FAST, "low"), "review=standard")
        .await
        .expect("enqueued");
    h.repo_config(&format!("[models]\ndeny = [\"{FAST}\"]\n"));

    let steer = Steer {
        stage: Some("implement".into()),
        effort: Some(Effort::Low),
        ..Steer::default()
    };
    let request = Request::SteerItem {
        item: item.id.clone(),
        steer,
    };
    let error = h.cli(request).await.unwrap_err().to_string();
    assert!(
        error.contains("model_plan \"implement.review\": reviewer 1"),
        "{error}"
    );
    assert!(
        error.contains(&format!("model {FAST} is not allowed")),
        "{error}"
    );
    let stored = h.item(&item.id).await;
    assert_eq!(
        stored.model_plan.0["implement"][0].effort,
        Effort::Medium,
        "nothing changed"
    );
}

#[tokio::test]
async fn dispatch_refuses_a_reviewer_plan_the_policy_denied_after_enqueue() {
    let h = harness(Config::default()).await;
    h.cli(pause()).await.expect("pause");
    let item = enqueue(&h, reviewed_plan(FAST, "low"), "review=standard")
        .await
        .expect("enqueued");
    h.repo_config(&format!("[models]\ndeny = [\"{FAST}\"]\n"));
    h.cli(Request::Resume(PauseTarget::Global { hard: false }))
        .await
        .expect("resume");
    h.dispatch().await;

    assert!(h.backend.requests().is_empty(), "no agent was spawned");
    let state = h.state(&item.id).await;
    let QueueState::Failed { error, .. } = &state else {
        panic!("the item fails at dispatch: {state:?}");
    };
    assert!(
        error.contains("model_plan \"implement.review\": reviewer 1"),
        "{error}"
    );
    assert!(
        error.contains(&format!("model {FAST} is not allowed")),
        "{error}"
    );
}

#[tokio::test]
async fn a_live_note_is_refused_while_a_stored_reviewer_is_denied() {
    let h = harness(Config::default()).await;
    let item = enqueue(&h, reviewed_plan(FAST, "low"), "review=standard")
        .await
        .expect("enqueued");
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Running { .. }
    ));
    h.repo_config(&format!("[models]\ndeny = [\"{FAST}\"]\n"));

    let steer = Steer {
        note: Some("keep the old layout".into()),
        ..Steer::default()
    };
    let request = Request::SteerItem {
        item: item.id.clone(),
        steer,
    };
    let error = h.cli(request).await.unwrap_err().to_string();
    assert!(
        error.contains("model_plan \"implement.review\": reviewer 1"),
        "{error}"
    );
    assert!(
        error.contains(&format!("model {FAST} is not allowed")),
        "{error}"
    );
    assert!(
        !h.item(&item.id).await.brief.contains("keep the old layout"),
        "nothing changed"
    );
}

#[tokio::test]
async fn an_update_keeping_a_denied_reviewer_is_refused_until_the_plan_replaces_it() {
    let h = harness(Config::default()).await;
    h.cli(pause()).await.expect("pause");
    let item = enqueue(&h, reviewed_plan(FAST, "low"), "review=standard")
        .await
        .expect("enqueued");
    h.repo_config(&format!("[models]\ndeny = [\"{FAST}\"]\n"));

    let retitled = ItemPatch {
        title: Some("a retitled change".into()),
        ..ItemPatch::default()
    };
    let error = update(&h, &item, retitled).await.unwrap_err();
    assert!(
        error.contains("\"implement.review\": reviewer 1"),
        "{error}"
    );
    assert!(error.contains("is not allowed"), "{error}");
    assert_eq!(
        h.item(&item.id).await.title,
        "a reviewed change",
        "nothing stored"
    );

    let replaced = ItemPatch {
        model_plan: Some(reviewed_plan(BALANCED, "low")),
        ..ItemPatch::default()
    };
    let updated = update(&h, &item, replaced)
        .await
        .expect("a plan that fixes it");
    assert_eq!(
        updated.model_plan.0["implement.review"][0]
            .model
            .to_string(),
        BALANCED
    );
}

#[tokio::test]
async fn an_unknown_reviewer_model_is_refused_naming_its_slot() {
    let h = harness(Config::default()).await;
    let unknown = "claude-code/no-such-model";
    let error = enqueue(&h, reviewed_plan(unknown, "low"), "review=standard")
        .await
        .unwrap_err();
    assert!(error.contains(unknown), "{error}");
    assert!(
        error.contains("in model_plan \"implement.review\", reviewer 1"),
        "{error}"
    );
}

const PLANNED_THEN_REVIEWED: &str = r#"[pipeline]
name = "planned-then-reviewed"
description = "A plan, the change that holds the review, a pass and a gated check"
version = 1
workspace = "worktree"
requires_repo = true

[pipeline.review]
level = "standard"
stage = "implement"

[[stage]]
id = "plan"
kind = "work"
prompt = "implement.md"
timeout_minutes = 60

[[stage]]
id = "implement"
kind = "work"
prompt = "implement.md"
timeout_minutes = 60

[[stage]]
id = "polish"
kind = "work"
prompt = "implement.md"
timeout_minutes = 60

[[stage]]
id = "check"
kind = "test"
prompt = "implement.md"
gate = "all_pass"
timeout_minutes = 60
"#;

fn three_stage_plan(review: Option<&str>) -> ModelPlanDraft {
    let mut plan = json!({
        "plan": [{"model": BALANCED, "effort": "medium"}],
        "implement": [{"model": BALANCED, "effort": "medium"}],
        "polish": [{"model": BALANCED, "effort": "medium"}],
        "check": [{"model": BALANCED, "effort": "medium"}],
    });
    if let Some(model) = review {
        plan["implement.review"] = json!([{"model": model, "effort": "low"}]);
    }
    draft(plan)
}

#[tokio::test]
async fn a_running_update_cannot_name_reviewers_for_a_holder_a_steer_removed() {
    let h = harness(Config::default()).await;
    h.add_pipeline("planned-then-reviewed", PLANNED_THEN_REVIEWED);
    let asked = request(
        "planned-then-reviewed",
        three_stage_plan(None),
        "review=standard",
    );
    let item = match h.cli(Request::Enqueue(asked)).await {
        Ok(Reply::Item(item)) => item,
        other => panic!("enqueue replied {other:?}"),
    };
    h.dispatch().await;
    assert_eq!(h.running().await[0].stage_id, "plan");
    let skip = Steer {
        stage: Some("implement".into()),
        abort: Some(archon_core::steer::Then::Skip),
        ..Steer::default()
    };
    let request = Request::SteerItem {
        item: item.id.clone(),
        steer: skip,
    };
    h.cli(request).await.expect("the holder is removed");
    let review = h.item(&item.id).await.autonomy.review;
    assert_eq!(
        review,
        archon_core::autonomy::ReviewLevel::Standard,
        "the gated check keeps the review"
    );

    let named = ItemPatch {
        model_plan: Some(three_stage_plan(Some(BALANCED))),
        ..ItemPatch::default()
    };
    let request = Request::UpdateItem {
        item: item.id.clone(),
        patch: named,
    };
    let error = h.cli(request).await.unwrap_err().to_string();
    assert!(error.contains("\"implement.review\""), "{error}");
    assert!(
        error.contains("a steer removed stage \"implement\" from the run"),
        "{error}"
    );
}

#[tokio::test]
async fn a_reviewer_tier_no_provider_serves_is_refused_naming_its_slot() {
    let h = harness(Config::default()).await;
    let plan = draft(json!({
        "implement": [{"model": BALANCED, "effort": "medium"}],
        "implement.review": [
            {"model": BALANCED, "effort": "low"},
            {"tier": "balanced", "provider": "no-such-provider", "effort": "low"},
        ],
    }));
    let error = enqueue(&h, plan, "review=strict").await.unwrap_err();
    assert!(error.contains("no-such-provider"), "{error}");
    assert!(
        error.contains("in model_plan \"implement.review\", reviewer 2"),
        "{error}"
    );
}

#[tokio::test]
async fn dispatch_names_the_reviewer_slot_of_a_tier_no_allowed_model_serves() {
    let h = harness(Config::default()).await;
    h.cli(pause()).await.expect("pause");
    let provider = FAST.split('/').next().expect("a provider");
    let plan = draft(json!({
        "implement": [{"model": BALANCED, "effort": "medium"}],
        "implement.review": [
            {"model": BALANCED, "effort": "low"},
            {"tier": "fast", "provider": provider, "effort": "low"},
        ],
    }));
    let item = enqueue(&h, plan, "review=strict").await.expect("enqueued");
    assert_eq!(
        item.model_plan.0["implement.review"][1].model.to_string(),
        FAST,
        "the tier resolves to the fast model at enqueue"
    );
    h.repo_config(&format!("[models]\ndeny = [\"{FAST}\"]\n"));
    h.cli(Request::Resume(PauseTarget::Global { hard: false }))
        .await
        .expect("resume");
    h.dispatch().await;

    let state = h.state(&item.id).await;
    let QueueState::Failed { error, .. } = &state else {
        panic!("the item fails at dispatch: {state:?}");
    };
    assert!(
        error.contains("in model_plan \"implement.review\", reviewer 2"),
        "{error}"
    );
}

#[tokio::test]
async fn a_running_update_with_a_stageless_reviewer_key_is_refused() {
    let h = harness(Config::default()).await;
    let item = enqueue(&h, reviewed_plan(BALANCED, "low"), "review=standard")
        .await
        .expect("enqueued");
    h.dispatch().await;
    let plan = draft(json!({
        "implement": [{"model": BALANCED, "effort": "medium"}],
        ".review": [{"model": BALANCED, "effort": "low"}],
    }));
    let patch = ItemPatch {
        model_plan: Some(plan),
        ..ItemPatch::default()
    };
    let error = update(&h, &item, patch).await.unwrap_err();
    assert!(error.contains("\".review\""), "{error}");
}
