//! Stage effort defaults, the reason an effort above them needs, and per-stage timeouts.
use crate::common;

use archon_core::error::ArchonError;
use archon_core::model::{Effort, ModelChoiceDraft, ModelPlanDraft};
use archon_core::protocol::{EnqueueRequest, ItemPatch, Reply, RepoRef, Request};
use archon_core::queue::QueueItem;
use archon_core::steer::Steer;
use common::{Harness, MODEL, PIPELINE, REPO_NAME};

fn draft(stage: &str, effort: Option<Effort>) -> ModelPlanDraft {
    let choice = ModelChoiceDraft {
        model: Some(MODEL.parse().unwrap()),
        effort,
        ..Default::default()
    };
    ModelPlanDraft([(stage.to_owned(), vec![choice])].into())
}

fn reason(stage: &str) -> Option<archon_core::model::ModelReasons> {
    Some([(stage.to_owned(), "hard to verify by tests".to_owned())].into())
}

fn enqueue(plan: ModelPlanDraft, reasons: Option<archon_core::model::ModelReasons>) -> Request {
    Request::Enqueue(EnqueueRequest {
        request_excerpt: None,
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some(PIPELINE.into()),
        title: "Plan".into(),
        brief: "Apply the supplied fix.".into(),
        priority: Default::default(),
        depends_on: vec![],
        tags: vec![],
        model_plan: plan,
        model_reasons: reasons,
        budget_usd: None,
        idempotency_key: None,
        autonomy: Default::default(),
        origin: None,
    })
}

async fn item(h: &Harness, request: Request) -> QueueItem {
    match h.cli(request).await.expect("accepted") {
        Reply::Item(item) => item,
        other => panic!("replied {other:?}"),
    }
}

async fn refusal(h: &Harness, request: Request) -> String {
    match h.cli(request).await.expect_err("refused") {
        ArchonError::Invalid(message) => message,
        other => panic!("expected Invalid, got {other:?}"),
    }
}

async fn default_of(h: &Harness, queued: &QueueItem, stage: &str) -> Effort {
    let Reply::ItemDetail(detail) = h
        .cli(Request::GetItem {
            item: queued.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("detail");
    };
    detail.default_efforts[stage]
}

#[tokio::test]
async fn an_omitted_effort_is_the_stage_default_not_high() {
    let h = Harness::new().await;
    let queued = item(&h, enqueue(draft("implement", None), None)).await;
    let default = default_of(&h, &queued, "implement").await;
    assert_eq!(queued.model_plan.0["implement"][0].effort, default);
    assert_ne!(default, Effort::High);
}

#[tokio::test]
async fn an_effort_above_the_default_needs_a_reason_for_that_stage() {
    let h = Harness::new().await;
    let queued = item(&h, enqueue(draft("implement", None), None)).await;
    let default = default_of(&h, &queued, "implement").await;
    assert_eq!(default, Effort::Medium, "the test pipeline's default");

    let high = || draft("implement", Some(Effort::High));
    let error = refusal(&h, enqueue(high(), None)).await;
    assert!(
        error.contains("implement") && error.contains("medium"),
        "{error}"
    );
    let elsewhere = refusal(&h, enqueue(high(), reason("review"))).await;
    assert!(elsewhere.contains("implement"), "{elsewhere}");

    let patch = |reasons| Request::UpdateItem {
        item: queued.id.clone(),
        patch: ItemPatch {
            model_plan: Some(high()),
            model_reasons: reasons,
            ..Default::default()
        },
    };
    assert!(refusal(&h, patch(None)).await.contains("implement"));
    h.cli(patch(reason("implement")))
        .await
        .expect("with reason");

    let steer = |effort| Request::SteerItem {
        item: queued.id.clone(),
        steer: Steer {
            stage: Some("implement".into()),
            effort: Some(effort),
            ..Steer::default()
        },
    };
    h.cli(steer(Effort::Low)).await.expect("lower needs none");

    let accepted = item(&h, enqueue(high(), reason("implement"))).await;
    assert_eq!(accepted.model_plan.0["implement"][0].effort, Effort::High);
}

#[tokio::test]
async fn a_lower_effort_needs_no_reason() {
    let h = Harness::new().await;
    let low = item(&h, enqueue(draft("implement", Some(Effort::Low)), None)).await;
    assert_eq!(low.model_plan.0["implement"][0].effort, Effort::Low);
}

#[tokio::test]
async fn a_steer_above_the_default_is_refused_without_a_reason() {
    let h = Harness::new().await;
    let queued = item(&h, enqueue(draft("implement", None), None)).await;
    let error = refusal(
        &h,
        Request::SteerItem {
            item: queued.id.clone(),
            steer: Steer {
                stage: Some("implement".into()),
                effort: Some(Effort::XHigh),
                ..Steer::default()
            },
        },
    )
    .await;
    assert!(error.contains("implement"), "{error}");
}

fn with_timeouts(minutes: &[(&str, u32)]) -> Request {
    let Request::Enqueue(mut request) = enqueue(ModelPlanDraft::default(), None) else {
        unreachable!()
    };
    request.stage_timeouts = minutes.iter().map(|&(s, m)| (s.to_owned(), m)).collect();
    Request::Enqueue(request)
}

#[tokio::test]
async fn stage_timeouts_stay_within_the_configured_maximum() {
    let h = Harness::new().await;
    let queued = item(&h, with_timeouts(&[("implement", 120)])).await;
    assert_eq!(queued.stage_timeouts["implement"], 120);
    assert_eq!(h.item(&queued.id).await.stage_timeouts["implement"], 120);

    let most = archon_core::config::Config::default()
        .limits
        .max_stage_timeout_minutes;
    for minutes in [0, most + 1] {
        let error = refusal(&h, with_timeouts(&[("implement", minutes)])).await;
        assert!(
            error.contains("implement") && error.contains(&most.to_string()),
            "{error}"
        );
    }
    let unknown = refusal(&h, with_timeouts(&[("nowhere", 30)])).await;
    assert!(unknown.contains("nowhere"), "{unknown}");

    let update = |minutes| Request::UpdateItem {
        item: queued.id.clone(),
        patch: ItemPatch {
            stage_timeouts: [("implement".to_owned(), minutes)].into(),
            ..Default::default()
        },
    };
    h.cli(update(90)).await.expect("within the maximum");
    assert_eq!(h.item(&queued.id).await.stage_timeouts["implement"], 90);
    assert!(refusal(&h, update(most + 1)).await.contains("implement"));
}

#[tokio::test]
async fn a_steer_merges_bounded_timeouts_for_future_spawns() {
    let h = Harness::new().await;
    let queued = item(&h, with_timeouts(&[("implement", 120)])).await;
    let steer = |minutes| Request::SteerItem {
        item: queued.id.clone(),
        steer: Steer {
            stage_timeouts: [("implement".to_owned(), minutes)].into(),
            ..Steer::default()
        },
    };
    h.cli(steer(180)).await.expect("timeout steer accepted");
    assert_eq!(h.item(&queued.id).await.stage_timeouts["implement"], 180);
    for minutes in [0, 1441] {
        assert!(refusal(&h, steer(minutes)).await.contains("implement"));
    }
    assert_eq!(h.item(&queued.id).await.stage_timeouts["implement"], 180);
}

/// A deprecated `stage_timeouts` override is kept but sets no deadline: only
/// the hang guard stops a stage.
#[tokio::test]
async fn an_override_sets_the_spawned_agent_no_deadline() {
    let h = Harness::new().await;
    item(&h, with_timeouts(&[("implement", 180)])).await;
    h.dispatch().await;
    assert_eq!(h.running().await.len(), 1, "the stage runs");
    let request = &h.backend.requests()[0];
    assert_eq!(request.deadline, None);
    assert!(
        !request.instructions.contains("180 minutes"),
        "{}",
        request.instructions
    );
}

#[tokio::test]
async fn retrying_with_above_default_effort_requires_a_reason() {
    let h = Harness::new().await;
    let queued = item(&h, enqueue(draft("implement", None), None)).await;
    h.cli(Request::CancelItem {
        item: queued.id.clone(),
        reason: None,
    })
    .await
    .unwrap();
    let retry = |reasons| Request::RetryItem {
        item: queued.id.clone(),
        model_plan: Some(draft("implement", Some(Effort::High))),
        model_reasons: reasons,
        fresh: false,
        brief_append: None,
        stage_timeouts: Default::default(),
    };
    assert!(refusal(&h, retry(None)).await.contains("implement"));
    h.cli(retry(reason("implement")))
        .await
        .expect("reasoned retry");
}

const REVIEWER: &str = "claude-code/claude-haiku-5-5";

fn reviewer_enqueue() -> Request {
    let Request::Enqueue(mut request) = enqueue(draft("implement", None), None) else {
        unreachable!()
    };
    request.pipeline = Some("direct".into());
    request.autonomy.review = Some(archon_core::autonomy::ReviewLevel::Standard);
    request.model_plan.0.insert(
        "implement.review".into(),
        vec![ModelChoiceDraft {
            model: Some(REVIEWER.parse().unwrap()),
            effort: Some(Effort::Low),
            ..Default::default()
        }],
    );
    Request::Enqueue(request)
}

#[tokio::test]
async fn reviewer_keys_pass_through_enqueue_and_reach_the_stage_contract() {
    let h = Harness::new().await;
    let queued = item(&h, reviewer_enqueue()).await;
    assert_eq!(
        queued.model_plan.0["implement.review"][0].model.to_string(),
        REVIEWER
    );
    h.dispatch().await;
    let request = &h.backend.requests()[0];
    assert!(
        request.instructions.contains(REVIEWER),
        "{}",
        request.instructions
    );
}

#[tokio::test]
async fn unnamed_reviewers_receive_the_profile_in_the_spawn_contract() {
    use archon_core::model_tier::{CatalogModel, ModelCatalog, Tier};
    let mut config = archon_core::config::Config::default();
    config.review.default_tier = Tier::Strong;
    config.review.default_effort = Effort::Medium;
    let h = Harness::with_config(config).await;
    h.set_catalog(ModelCatalog::new(vec![
        CatalogModel {
            model: MODEL.parse().unwrap(),
            tier: None,
            is_default: false,
        },
        CatalogModel {
            model: "codex/reviewer".parse().unwrap(),
            tier: Some(Tier::Strong),
            is_default: true,
        },
    ]))
    .await;
    let Request::Enqueue(mut request) = reviewer_enqueue() else {
        unreachable!()
    };
    request.model_plan.0.remove("implement.review");
    let queued = item(&h, Request::Enqueue(request)).await;
    assert!(!queued.model_plan.0.contains_key("implement.review"));
    h.dispatch().await;
    let requests = h.backend.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .instructions
            .contains("codex/reviewer at tier strong and effort medium"),
        "{}",
        requests[0].instructions
    );
}

#[tokio::test]
async fn enqueue_refuses_a_reviewer_outside_the_model_policy() {
    let mut config = archon_core::config::Config::default();
    config.models.deny.push(REVIEWER.parse().unwrap());
    let h = Harness::with_config(config).await;
    let error = h.cli(reviewer_enqueue()).await.expect_err("policy refusal");
    assert!(matches!(error, ArchonError::Policy(_)), "{error}");
    assert!(error.to_string().contains(REVIEWER), "{error}");
    assert!(h.running().await.is_empty());
}

#[tokio::test]
async fn a_running_runs_timeout_steer_applies_to_the_next_spawn() {
    let h = Harness::new().await;
    let queued = item(&h, with_timeouts(&[("implement", 120)])).await;
    h.dispatch().await;
    let deadline = h.backend.requests()[0].deadline;
    h.cli(Request::SteerItem {
        item: queued.id.clone(),
        steer: Steer {
            stage_timeouts: [("implement".into(), 180), ("review".into(), 75)].into(),
            ..Default::default()
        },
    })
    .await
    .expect("running timeout steer");
    assert_eq!(h.item(&queued.id).await.stage_timeouts["implement"], 180);
    assert!(
        h.backend.updates().is_empty(),
        "the current deadline stays put"
    );
    assert_eq!(h.backend.requests()[0].deadline, deadline);
    h.settle_running(|_| common::completed("implemented")).await;
    h.dispatch().await;
    let reviews = h.running().await;
    assert_eq!(reviews.len(), 2, "both review slots are running");
    let requests = h.backend.requests();
    for review in reviews {
        assert_eq!(review.stage_id, "review");
        // Fan-out requests can reach the backend in either order.
        let request = requests
            .iter()
            .find(|r| r.idempotency_key == review.id.as_str())
            .expect("this review's spawn");
        assert_eq!(request.deadline, None, "a timeout steer sets no deadline");
    }
}

const BLIND_REVIEWER: &str = "codex/gpt-6-luna";

fn blind_reviewers() -> ModelPlanDraft {
    let mut plan = draft("implement", None);
    plan.0.insert(
        "implement.review".into(),
        vec![ModelChoiceDraft {
            model: Some(BLIND_REVIEWER.parse().unwrap()),
            effort: Some(Effort::Low),
            ..Default::default()
        }],
    );
    plan
}

fn budgeted(mut request: Request, plan: Option<ModelPlanDraft>) -> Request {
    let Request::Enqueue(inner) = &mut request else {
        unreachable!()
    };
    inner.budget_usd = Some(1.0);
    if let Some(plan) = plan {
        inner.model_plan = plan;
    }
    request
}

fn assert_names_the_fixes(message: &str) {
    assert!(message.contains(BLIND_REVIEWER), "{message}");
    assert!(message.contains("reports no dollar cost"), "{message}");
    assert!(message.contains("drop the item budget"), "{message}");
    assert!(message.contains("claude-code reviewer"), "{message}");
}

#[tokio::test]
async fn enqueue_refuses_a_budget_with_a_reviewer_that_reports_no_cost() {
    let h = Harness::new().await;
    let message = refusal(&h, budgeted(reviewer_enqueue(), Some(blind_reviewers()))).await;
    assert_names_the_fixes(&message);
    item(&h, reviewer_enqueue()).await;
    let mut unbudgeted = reviewer_enqueue();
    if let Request::Enqueue(request) = &mut unbudgeted {
        request.model_plan = blind_reviewers();
    }
    item(&h, unbudgeted).await;
    item(&h, budgeted(reviewer_enqueue(), None)).await;
}

#[tokio::test]
async fn update_refuses_a_budget_on_an_item_whose_reviewer_reports_no_cost() {
    let h = Harness::new().await;
    let Request::Enqueue(mut request) = reviewer_enqueue() else {
        unreachable!()
    };
    request.model_plan = blind_reviewers();
    let queued = item(&h, Request::Enqueue(request)).await;
    let update = |patch| Request::UpdateItem {
        item: queued.id.clone(),
        patch,
    };
    let message = refusal(
        &h,
        update(ItemPatch {
            budget_usd: Some(1.0),
            ..Default::default()
        }),
    )
    .await;
    assert_names_the_fixes(&message);
    assert_eq!(h.item(&queued.id).await.budget_usd, None);
}

#[tokio::test]
async fn update_refuses_a_blind_reviewer_plan_on_a_budgeted_item() {
    let h = Harness::new().await;
    let queued = item(&h, budgeted(reviewer_enqueue(), None)).await;
    let message = refusal(
        &h,
        Request::UpdateItem {
            item: queued.id.clone(),
            patch: ItemPatch {
                model_plan: Some(blind_reviewers()),
                ..Default::default()
            },
        },
    )
    .await;
    assert_names_the_fixes(&message);
    let kept = h.item(&queued.id).await;
    assert_eq!(
        kept.model_plan.0["implement.review"][0].model.to_string(),
        REVIEWER
    );
}

#[tokio::test]
async fn retry_refuses_a_new_blind_reviewer_plan_on_a_budgeted_item() {
    let h = Harness::new().await;
    let queued = item(&h, budgeted(reviewer_enqueue(), None)).await;
    h.cli(Request::CancelItem {
        item: queued.id.clone(),
        reason: None,
    })
    .await
    .unwrap();
    let message = refusal(
        &h,
        Request::RetryItem {
            item: queued.id.clone(),
            model_plan: Some(blind_reviewers()),
            model_reasons: None,
            fresh: false,
            brief_append: None,
            stage_timeouts: Default::default(),
        },
    )
    .await;
    assert_names_the_fixes(&message);
}

fn review_and_budget(review: archon_core::autonomy::ReviewLevel) -> ItemPatch {
    ItemPatch {
        budget_usd: Some(1.0),
        autonomy: Some(archon_core::autonomy::AutonomyPatch {
            review: Some(review),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_combined_update_is_checked_against_the_review_it_leaves() {
    use archon_core::autonomy::ReviewLevel;
    let h = Harness::new().await;
    let Request::Enqueue(mut request) = reviewer_enqueue() else {
        unreachable!()
    };
    request.model_plan = blind_reviewers();
    let queued = item(&h, Request::Enqueue(request)).await;
    let update = |patch| Request::UpdateItem {
        item: queued.id.clone(),
        patch,
    };
    let message = refusal(&h, update(review_and_budget(ReviewLevel::Strict))).await;
    assert_names_the_fixes(&message);
    h.cli(update(review_and_budget(ReviewLevel::None)))
        .await
        .expect("no review owed, so no reviewer to refuse");
}
