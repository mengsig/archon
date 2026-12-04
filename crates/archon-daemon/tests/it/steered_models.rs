//! A model named for a stage while its item waits is the model that runs:
//! a steer, an `update_item` model plan and a reviewer plan each pin it, and
//! no tier resolves it to another model at dispatch.

use crate::common;

use archon_core::autonomy::AutonomyPatch;
use archon_core::config::Config;
use archon_core::id::QueueItemId;
use archon_core::model::{Effort, ModelChoice, ModelPlanDraft};
use archon_core::model_tier::{CatalogModel, ModelCatalog, Tier};
use archon_core::protocol::{EnqueueRequest, ItemPatch, PauseTarget, Reply, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::steer::Steer;
use common::{Harness, PIPELINE, REPO_NAME};

const BALANCED: &str = "claude-code/claude-sonnet-5";
const FAST: &str = "claude-code/claude-haiku-5";

fn catalog() -> ModelCatalog {
    let entry = |model: &str, tier| CatalogModel {
        model: model.parse().unwrap(),
        tier: Some(tier),
        is_default: false,
    };
    ModelCatalog::new(vec![
        entry(FAST, Tier::Fast),
        entry(BALANCED, Tier::Balanced),
    ])
}

async fn harness() -> Harness {
    let h = Harness::with_config(Config::default()).await;
    h.set_catalog(catalog()).await;
    h
}

/// Every key of `keys` asks for the balanced tier, which is [`BALANCED`].
fn balanced(keys: &[&str]) -> ModelPlanDraft {
    let tier = serde_json::json!([{"tier": "balanced", "provider": "claude-code"}]);
    let plan: serde_json::Map<_, _> = keys.iter().map(|k| ((*k).into(), tier.clone())).collect();
    serde_json::from_value(plan.into()).unwrap()
}

fn request(pipeline: &str, plan: ModelPlanDraft, list: &str) -> EnqueueRequest {
    EnqueueRequest {
        request_excerpt: None,
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some(pipeline.into()),
        title: "an answer".into(),
        brief: "brief".into(),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: plan,
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: AutonomyPatch::parse_list(list).expect("knobs"),
        origin: None,
    }
}

async fn enqueue(h: &Harness, pipeline: &str, plan: ModelPlanDraft, list: &str) -> QueueItem {
    let request = request(pipeline, plan, list);
    match h.cli(Request::Enqueue(request)).await {
        Ok(Reply::Item(item)) => item,
        other => panic!("enqueue replied {other:?}"),
    }
}

fn global() -> PauseTarget {
    PauseTarget::Global { hard: false }
}

/// Dispatch while paused starts nothing; after resume it starts the item.
async fn resume_and_dispatch(h: &Harness, item: &QueueItemId) {
    h.dispatch().await;
    assert_eq!(
        h.state(item).await,
        QueueState::Queued,
        "paused: nothing starts"
    );
    h.cli(Request::Resume(global())).await.expect("resume");
    h.dispatch().await;
    assert!(
        matches!(h.state(item).await, QueueState::Running { .. }),
        "resumed: the item runs"
    );
}

fn fast(effort: Effort) -> ModelChoice {
    ModelChoice::pinned(FAST.parse().unwrap(), effort)
}

#[tokio::test]
async fn a_model_steered_onto_a_paused_item_is_the_model_dispatch_runs() {
    let h = harness().await;
    h.cli(Request::Pause(global())).await.expect("pause");
    let plan = balanced(&["implement", "review", "ship"]);
    let item = enqueue(&h, PIPELINE, plan, "").await;
    let asked = &item.model_plan.0["implement"][0];
    assert_eq!(asked.model.to_string(), BALANCED, "the tier resolves");
    assert!(asked.tier.is_some(), "and is kept to resolve again");

    let steer = Steer {
        stage: Some("implement".into()),
        model: Some(FAST.parse().unwrap()),
        effort: Some(Effort::Low),
        ..Steer::default()
    };
    let request = Request::SteerItem {
        item: item.id.clone(),
        steer,
    };
    let Ok(Reply::Item(steered)) = h.cli(request).await else {
        panic!("the steer is taken");
    };
    assert_eq!(steered.model_plan.0["implement"], [fast(Effort::Low)]);

    resume_and_dispatch(&h, &item.id).await;
    let stages = h.stages(&item.id).await;
    assert_eq!(stages.len(), 1, "the implementer runs");
    assert_eq!(
        stages[0].choice,
        fast(Effort::Low),
        "the steered model runs"
    );
    let spawned = h.backend.requests().pop().expect("a spawn");
    assert_eq!(spawned.choice, fast(Effort::Low), "Aether is asked for it");
    let stored = h.item(&item.id).await;
    assert_eq!(stored.model_plan.0["implement"], [fast(Effort::Low)]);
    let review = &stored.model_plan.0["review"][0];
    assert_eq!(
        review.model.to_string(),
        BALANCED,
        "an unsteered tier stays"
    );
}

#[tokio::test]
async fn an_update_item_model_plan_and_reviewer_plan_pin_their_models_through_dispatch() {
    let h = harness().await;
    h.cli(Request::Pause(global())).await.expect("pause");
    let plan = balanced(&["implement", "implement.review"]);
    let item = enqueue(&h, "direct", plan, "review=standard").await;
    let reviewer = &item.model_plan.0["implement.review"][0];
    assert!(reviewer.tier.is_some(), "the reviewers ask by tier");

    let pinned = serde_json::json!({
        "implement": [{"model": FAST, "effort": "low"}],
        "implement.review": [{"model": FAST, "effort": "low"}],
    });
    let patch = ItemPatch {
        model_plan: Some(serde_json::from_value(pinned).unwrap()),
        ..ItemPatch::default()
    };
    let request = Request::UpdateItem {
        item: item.id.clone(),
        patch,
    };
    let Ok(Reply::Item(updated)) = h.cli(request).await else {
        panic!("the update is taken");
    };
    assert_eq!(
        updated.model_plan.0["implement.review"],
        [fast(Effort::Low)]
    );

    resume_and_dispatch(&h, &item.id).await;
    let spawned = h.backend.requests().pop().expect("the implementer");
    assert_eq!(spawned.choice, fast(Effort::Low), "the planned model runs");
    // A planned low reviewer effort is raised to the reviewer floor, medium.
    let named = format!("taken in turn: {FAST} at effort medium.");
    assert!(
        spawned.instructions.contains(&named),
        "its reviewers run on the planned model: {}",
        spawned.instructions
    );
    let stored = h.item(&item.id).await;
    assert_eq!(stored.model_plan.0["implement.review"], [fast(Effort::Low)]);
}

#[tokio::test]
async fn request_checks_worker_and_reviewer_pins_before_policy_and_storage() {
    use archon_aether::fake::Scripted;
    use serde_json::json;
    let h = Harness::new().await;
    let canonical = "claude-code/claude-opus-5-5";
    let listed = json!([
        {"model": canonical, "configured": true, "aliases": ["opus"]},
        {"model": "codex/gpt-6-astra", "configured": true}
    ]);
    h.catalog_server
        .set_default("list_models", Scripted::reply("models", listed));
    let item = enqueue(
        &h,
        "direct",
        serde_json::from_value(json!({
            "implement": [{"model":"claude-code/opus"}]
        }))
        .unwrap(),
        "review=none",
    )
    .await;
    assert_eq!(
        h.item(&item.id).await.model_plan.0["implement"][0]
            .model
            .to_string(),
        canonical
    );
    for key in ["implement", "implement.workers", "implement.review"] {
        let unknown = "codex/gpt-6.1-astra";
        let patch = ItemPatch {
            model_plan: Some(
                serde_json::from_value(json!({ (key): [{"model": unknown}] })).unwrap(),
            ),
            ..Default::default()
        };
        let error = h
            .cli(Request::UpdateItem {
                item: item.id.clone(),
                patch,
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(unknown) && error.contains("nearest: codex/gpt-6-astra"),
            "{error}"
        );
    }
    h.repo_config(&format!("[models]\ndeny = [\"{canonical}\"]\n"));
    let steer = Steer {
        model: Some("claude-code/opus".parse().unwrap()),
        stage: Some("implement".into()),
        ..Default::default()
    };
    let error = h
        .cli(Request::SteerItem {
            item: item.id.clone(),
            steer,
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(canonical) && error.contains("not allowed"),
        "{error}"
    );
}

#[tokio::test]
async fn a_superseded_pin_stays_pinned_and_the_reply_names_its_successor() {
    use archon_aether::fake::Scripted;
    use serde_json::json;
    let h = Harness::new().await;
    let old = "claude-code/claude-fable-5-1";
    let successor = "claude-code/claude-fable-5-2";
    h.catalog_server.set_default(
        "list_models",
        Scripted::reply(
            "models",
            json!([
                {"model": old, "configured": true, "superseded_by": "claude-fable-5-2"},
                {"model": successor, "configured": true}
            ]),
        ),
    );
    let plan = serde_json::from_value(json!({"implement": [{"model": old}]})).unwrap();
    let item = enqueue(&h, "direct", plan, "review=none").await;
    assert_eq!(item.model_plan.0["implement"][0].model.to_string(), old);
    let warning = item.model_plan.catalog_check.as_ref().unwrap().to_string();
    assert!(
        warning.contains(old) && warning.contains(successor),
        "{warning}"
    );
    assert_eq!(
        h.item(&item.id).await.model_plan.catalog_check,
        item.model_plan.catalog_check
    );
}

#[tokio::test]
async fn an_outage_defers_an_explicit_pin_but_cannot_resolve_a_tier() {
    use archon_aether::fake::Scripted;
    use serde_json::json;
    let h = Harness::new().await;
    h.catalog_server.set_default(
        "list_models",
        Scripted::refuse("unavailable", "catalog offline"),
    );
    let plan = serde_json::from_value(json!({"implement": [{"model": FAST}]})).unwrap();
    let item = enqueue(&h, "direct", plan, "review=none").await;
    let deferred = item.model_plan.catalog_check.as_ref().unwrap();
    assert!(deferred.to_string().contains("not checked"));
    assert!(deferred.to_string().contains("catalog offline"));
    let Reply::ItemDetail(detail) = h
        .cli(Request::GetItem {
            item: item.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("expected item detail");
    };
    assert_eq!(
        detail.item.model_plan.catalog_check.as_ref(),
        Some(deferred)
    );
    let patch = ItemPatch {
        model_plan: Some(balanced(&["implement"])),
        ..Default::default()
    };
    let refused = h
        .cli(Request::UpdateItem {
            item: item.id.clone(),
            patch,
        })
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("tier"), "{refused}");
    h.dispatch().await;
    assert!(h.stages(&item.id).await.is_empty());
    h.set_learning_models(vec!["codex/gpt-6-astra".parse().unwrap()])
        .await;
    h.dispatch().await;
    assert!(h.state(&item.id).await.is_model_pin_block());
    assert_eq!(
        h.item(&item.id).await.model_plan.0["implement"][0]
            .model
            .to_string(),
        FAST
    );
    assert!(h.stages(&item.id).await.is_empty());
}

#[tokio::test]
async fn enqueue_refuses_an_unknown_model_and_names_the_nearest_listed_id() {
    let h = Harness::new().await;
    let unknown = "codex/gpt-6.1-astra";
    h.set_learning_models(vec!["codex/gpt-6-astra".parse().unwrap()])
        .await;
    let plan =
        serde_json::from_value(serde_json::json!({"implement": [{"model": unknown}]})).unwrap();
    let error = h
        .cli(Request::Enqueue(request("direct", plan, "review=none")))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains(unknown), "{error}");
    assert!(error.contains("nearest: codex/gpt-6-astra"), "{error}");
    assert!(h.backend.requests().is_empty());
}

#[tokio::test]
async fn a_policy_denying_an_alias_refuses_the_canonical_pin() {
    use archon_aether::fake::Scripted;
    use serde_json::json;
    let h = Harness::new().await;
    let canonical = "claude-code/claude-opus-5-5";
    h.catalog_server.set_default(
        "list_models",
        Scripted::reply(
            "models",
            json!([
                {"model": canonical, "configured": true, "aliases": ["opus"]}
            ]),
        ),
    );
    h.repo_config("[models]\ndeny = [\"claude-code/opus\"]\n");
    let plan = serde_json::from_value(json!({"implement": [{"model": canonical}]})).unwrap();
    let error = h
        .cli(Request::Enqueue(request("direct", plan, "review=none")))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(canonical) && error.contains("not allowed"),
        "{error}"
    );
    assert!(h.backend.requests().is_empty());
}

#[tokio::test]
async fn a_keyed_replay_returns_its_item_after_the_pinned_model_left_the_catalog() {
    let h = harness().await;
    let pin =
        |model: &str| serde_json::from_value(serde_json::json!({"implement": [{"model": model}]}));
    let mut asked = request("direct", pin(FAST).unwrap(), "review=none");
    asked.idempotency_key = Some("lost-reply".into());
    let Ok(Reply::Item(first)) = h.cli(Request::Enqueue(asked.clone())).await else {
        panic!("the first enqueue is stored");
    };

    h.set_catalog(common::catalog::untiered(["codex/sol".parse().unwrap()]))
        .await;
    let refused = h
        .cli(Request::Enqueue(request(
            "direct",
            pin(FAST).unwrap(),
            "review=none",
        )))
        .await;
    assert!(
        refused.is_err(),
        "an unkeyed enqueue of the retired pin is refused"
    );

    let Ok(Reply::Item(again)) = h.cli(Request::Enqueue(asked.clone())).await else {
        panic!("the replay returns the stored item");
    };
    assert_eq!(again.id, first.id);

    asked.brief = "another brief".into();
    let conflict = h
        .cli(Request::Enqueue(asked))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        conflict.contains("already used for a different request"),
        "{conflict}"
    );
}

/// A fingerprint from before `asked_plan` kept the plan the enqueue filled;
/// its replay is matched by that plan, not by the catalog of now.
#[tokio::test]
async fn a_legacy_keyed_replay_returns_its_item_after_the_pinned_model_left_the_catalog() {
    let h = harness().await;
    let pin = serde_json::from_value(serde_json::json!({"implement": [{"model": FAST}]}));
    let mut asked = request("direct", pin.unwrap(), "review=none");
    asked.idempotency_key = Some("legacy".into());
    let Ok(Reply::Item(first)) = h.cli(Request::Enqueue(asked.clone())).await else {
        panic!("the first enqueue is stored");
    };
    let filled = serde_json::to_string(first.model_plan.plan()).unwrap();
    let conn = rusqlite::Connection::open(&h.ctx.paths.store).unwrap();
    let changed = conn.execute(
        "UPDATE items SET request = json_set(json_remove(request, '$.asked_plan'),
                                             '$.model_plan', json(?1))",
        [filled],
    );
    assert_eq!(
        changed.unwrap(),
        1,
        "the fingerprint as an older store wrote it"
    );

    h.set_catalog(common::catalog::untiered(["codex/sol".parse().unwrap()]))
        .await;
    let Ok(Reply::Item(again)) = h.cli(Request::Enqueue(asked.clone())).await else {
        panic!("the replay returns the stored item");
    };
    assert_eq!(again.id, first.id);

    asked.brief = "another brief".into();
    let conflict = h
        .cli(Request::Enqueue(asked))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        conflict.contains("already used for a different request"),
        "{conflict}"
    );
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    assert_eq!(items.len(), 1, "no second item");
}

/// Under a fingerprint from before `asked_plan`, only the plan it stored keeps
/// its models past the catalog check; another plan is checked as any enqueue.
#[tokio::test]
async fn a_legacy_key_with_another_plan_gets_no_catalog_exemption() {
    let h = harness().await;
    let pin = |effort: &str| {
        let plan = serde_json::json!({"implement": [{"model": FAST, "effort": effort}]});
        serde_json::from_value(plan).unwrap()
    };
    let mut asked = request("direct", pin("medium"), "review=none");
    asked.idempotency_key = Some("legacy".into());
    let first = h.cli(Request::Enqueue(asked.clone())).await;
    let Ok(Reply::Item(first)) = first else {
        panic!("the first enqueue is stored: {first:?}");
    };
    let filled = serde_json::to_string(first.model_plan.plan()).unwrap();
    let conn = rusqlite::Connection::open(&h.ctx.paths.store).unwrap();
    let changed = conn.execute(
        "UPDATE items SET request = json_set(json_remove(request, '$.asked_plan'),
                                             '$.model_plan', json(?1))",
        [filled],
    );
    assert_eq!(
        changed.unwrap(),
        1,
        "the fingerprint as an older store wrote it"
    );

    h.set_catalog(common::catalog::untiered(["codex/sol".parse().unwrap()]))
        .await;
    asked.model_plan = pin("low");
    let refused = h
        .cli(Request::Enqueue(asked))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains(FAST) && refused.contains("not connected"),
        "the catalog refuses the retired pin: {refused}"
    );
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    assert_eq!(items.len(), 1, "no second item");
}

/// A fingerprint kept from before `asked_plan` holds the alias it was asked with;
/// and its replay judges that alias as its canonical id, as the allowlist names it.
#[tokio::test]
async fn a_legacy_keyed_alias_replay_passes_a_canonical_allowlist() {
    use archon_aether::fake::Scripted;
    use serde_json::json;
    let h = Harness::new().await;
    let (canonical, alias) = ("claude-code/claude-opus-5-5", "claude-code/opus");
    let rows = json!([{"model": canonical, "configured": true, "aliases": ["opus"]}]);
    h.catalog_server
        .set_default("list_models", Scripted::reply("models", rows));
    h.repo_config(&format!("[models]\nallow = [\"{canonical}\"]\n"));
    let pin = serde_json::from_value(json!({"implement": [{"model": alias}]}));
    let mut asked = request("direct", pin.unwrap(), "review=none");
    asked.idempotency_key = Some("legacy-alias".into());
    let first = h.cli(Request::Enqueue(asked.clone())).await;
    let Ok(Reply::Item(first)) = first else {
        panic!("the first enqueue is stored: {first:?}");
    };
    let mut legacy = first.model_plan.plan().clone();
    for choice in legacy.0.values_mut().flatten() {
        assert_eq!(choice.model.to_string(), canonical, "stored canonical");
        choice.model = alias.parse().unwrap();
    }
    let conn = rusqlite::Connection::open(&h.ctx.paths.store).unwrap();
    let changed = conn.execute(
        "UPDATE items SET request = json_set(json_remove(request, '$.asked_plan'),
                                             '$.model_plan', json(?1))",
        [serde_json::to_string(&legacy).unwrap()],
    );
    assert_eq!(changed.unwrap(), 1, "the alias as 1.6.3 stored it");

    let again = h.cli(Request::Enqueue(asked)).await;
    let Ok(Reply::Item(again)) = again else {
        panic!("the replay returns the stored item: {again:?}");
    };
    assert_eq!(again.id, first.id);
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    assert_eq!(items.len(), 1, "no second item");
}

/// The next action a waiting item names for `item`.
async fn next_action(h: &Harness, item: &QueueItemId) -> String {
    let request = Request::GetItem { item: item.clone() };
    let Ok(Reply::ItemDetail(detail)) = h.cli(request).await else {
        panic!("expected item detail");
    };
    detail
        .waiting_reason
        .expect("a waiting item says why")
        .next_action
}

/// A queued item whose pin left the catalog is re-planned in place, as retry
/// refuses a queued item; once dispatch blocks it, retry takes its new plan.
#[tokio::test]
async fn a_pin_that_left_the_catalog_names_the_command_its_state_takes() {
    let h = harness().await;
    let pin = serde_json::from_value(serde_json::json!({"implement": [{"model": FAST}]}));
    let Ok(Reply::Item(item)) = h
        .cli(Request::Enqueue(request(
            "direct",
            pin.unwrap(),
            "review=none",
        )))
        .await
    else {
        panic!("the enqueue is stored");
    };
    let retired = common::catalog::untiered(["codex/sol".parse().unwrap()]);
    common::catalog::answer(&h.catalog_server, &retired);
    let generation = h.ctx.aether.generation().unwrap();
    let store = h.ctx.store.lock().await;
    store.record_model_catalog(retired, archon_core::now(), Some(generation));
    drop(store);
    assert_eq!(h.state(&item.id).await, QueueState::Queued);
    let queued = next_action(&h, &item.id).await;
    assert!(queued.contains("update_item"), "{queued}");

    h.dispatch().await;
    assert!(h.state(&item.id).await.is_model_pin_block());
    let blocked = next_action(&h, &item.id).await;
    assert!(blocked.contains("archon queue retry"), "{blocked}");
}

/// The reviewer rule line of a lead's contract `instructions`.
fn reviewer_rule(instructions: &str) -> &str {
    let rule = instructions
        .lines()
        .find(|line| line.starts_with("- Delegate every reviewer with role `reviewer`"));
    rule.unwrap_or_else(|| panic!("no reviewer rule: {instructions}"))
}

/// The `stage` lead of a `pipeline` item at low effort under `reviewers`, a
/// `<stage>.review` plan or none, as dispatched: its reviewer rule line.
async fn low_lead_reviewer_rule(pipeline: &str, stage: &str, reviewers: Option<&str>) -> String {
    let h = harness().await;
    common::delivery::add_origin(&h);
    let mut plan = serde_json::json!({stage: [{"model": FAST, "effort": "low"}]});
    if let Some(effort) = reviewers {
        plan[format!("{stage}.review")] = serde_json::json!([{"model": FAST, "effort": effort}]);
    }
    let mut request = request(
        pipeline,
        serde_json::from_value(plan).unwrap(),
        "review=standard",
    );
    let why = serde_json::json!({format!("{stage}.review"): "the change is risky"});
    request.model_reasons = reviewers.map(|_| serde_json::from_value(why).unwrap());
    let Ok(Reply::Item(item)) = h.cli(Request::Enqueue(request)).await else {
        panic!("{pipeline}: the item is taken");
    };
    h.dispatch().await;
    assert!(
        matches!(h.state(&item.id).await, QueueState::Running { .. }),
        "{pipeline}: the lead runs"
    );
    let spawned = h.backend.requests().pop().expect("the lead");
    assert_eq!(
        spawned.choice,
        fast(Effort::Low),
        "{pipeline}: the lead runs at low"
    );
    reviewer_rule(&spawned.instructions).to_owned()
}

/// A lead at low effort still delegates its reviewers at medium or higher, in
/// direct and adaptive alike, whether a plan names them low or none names them;
/// an explicit higher review effort stays as planned.
#[tokio::test]
async fn a_low_effort_lead_delegates_reviewers_at_medium_or_higher() {
    for (pipeline, stage) in [("direct", "implement"), ("adaptive", "build")] {
        for planned in [None, Some("low")] {
            let rule = low_lead_reviewer_rule(pipeline, stage, planned).await;
            assert!(
                rule.contains("effort medium"),
                "{pipeline} {planned:?}: {rule}"
            );
            assert!(
                rule.contains("never below `medium`"),
                "{pipeline} {planned:?}: {rule}"
            );
            assert!(
                !rule.contains("effort low"),
                "{pipeline} {planned:?}: {rule}"
            );
            assert!(!rule.contains("`low`"), "{pipeline} {planned:?}: {rule}");
        }
        let high = low_lead_reviewer_rule(pipeline, stage, Some("high")).await;
        let named = format!("taken in turn: {FAST} at effort high.");
        assert!(
            high.contains(&named),
            "{pipeline}: an explicit high stays: {high}"
        );
        assert!(
            high.contains("An effort above `medium` named here is that reviewer's least"),
            "{pipeline}: the rubric never lowers an explicit high: {high}"
        );
    }
}
