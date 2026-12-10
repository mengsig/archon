//! `direct`, the quick build, holds no review: an item queued on it with a
//! review level before that change runs at none, with a note in its brief,
//! and a steer that switches to it may not ask for a review level.

use crate::common;

use archon_core::autonomy::{AutonomyPatch, ReviewLevel};
use archon_core::error::ArchonError;
use archon_core::model::{Effort, ModelChoice};
use archon_core::protocol::{EnqueueRequest, ItemPatch, PauseTarget, Reply, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::StageOutcome;
use archon_core::steer::Steer;
use common::{Harness, REPO_NAME};

/// What a 1.x item queued on `direct` at `standard` stored.
const LEGACY_REVIEWERS: &str = "implement.review";

fn enqueue_request(pipeline: &str, review: Option<ReviewLevel>) -> Request {
    Request::Enqueue(EnqueueRequest {
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some(pipeline.into()),
        title: format!("a change through {pipeline}"),
        brief: "brief".into(),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: Default::default(),
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: AutonomyPatch {
            review,
            ..AutonomyPatch::default()
        },
        origin: None,
    })
}

async fn enqueue(h: &Harness, pipeline: &str, review: Option<ReviewLevel>) -> QueueItem {
    match h
        .cli(enqueue_request(pipeline, review))
        .await
        .expect("enqueue")
    {
        Reply::Item(item) => item,
        other => panic!("enqueue replied {other:?}"),
    }
}

fn global() -> PauseTarget {
    PauseTarget::Global { hard: false }
}

/// Store `id` as a `direct` item queued with review `standard` and a
/// reviewer choice: what an item from before direct became the quick
/// build holds.
async fn make_legacy(h: &Harness, id: &archon_core::id::QueueItemId) {
    make_legacy_on(h, id, common::MODEL).await;
}

/// [`make_legacy`] with its reviewer pinned to `model`.
async fn make_legacy_on(h: &Harness, id: &archon_core::id::QueueItemId, model: &str) {
    let mut store = h.ctx.store.lock().await;
    let mut item = store.item(id).unwrap();
    assert_eq!(item.pipeline, "direct");
    item.autonomy.review = ReviewLevel::Standard;
    let reviewer = ModelChoice::pinned(model.parse().unwrap(), Effort::Low);
    let plan = &mut item.model_plan.legacy_mut().0;
    plan.insert(LEGACY_REVIEWERS.into(), vec![reviewer]);
    store.update_item(&item).unwrap();
}

/// The item records its review was dropped, and its run builds only.
async fn assert_dropped(h: &Harness, item: &QueueItem) {
    let stored = h.item(&item.id).await;
    assert_eq!(stored.autonomy.review, ReviewLevel::None);
    assert!(!stored.model_plan.0.contains_key(LEGACY_REVIEWERS));
    assert!(
        stored
            .brief
            .contains("its review level was dropped to none"),
        "{}",
        stored.brief
    );
    let request = h.backend.requests().pop().expect("the lead started");
    assert_builds_only(&request.instructions);
}

/// A lead's whole contract builds only: no review, and no Delegation or
/// worker rule that would send it a reviewer.
fn assert_builds_only(instructions: &str) {
    assert!(instructions.contains("\n## Build only\n"), "{instructions}");
    assert!(
        instructions.contains("\n## Delegation\n"),
        "the lead may delegate workers"
    );
    for taught in [
        "## Review on record",
        "delegate the reviewers",
        "reviewer's hand-off",
        "every child but a reviewer",
        "pass this base to reviewers",
    ] {
        assert!(
            !instructions.contains(taught),
            "{taught:?} in {instructions}"
        );
    }
}

fn switch_to(item: &QueueItem, pipeline: &str, review: Option<ReviewLevel>) -> Request {
    let steer = Steer {
        switch_pipeline: Some(pipeline.into()),
        autonomy: review.map(|level| AutonomyPatch {
            review: Some(level),
            ..AutonomyPatch::default()
        }),
        ..Steer::default()
    };
    Request::SteerItem {
        item: item.id.clone(),
        steer,
    }
}

/// An item switched onto `direct` runs it as the quick build, and a later
/// update asking it for a review level is refused as on `direct` itself.
#[tokio::test]
async fn an_item_switched_to_direct_builds_only_and_refuses_a_review_update() {
    let h = Harness::new().await;
    h.cli(Request::Pause(global())).await.expect("pause");
    let item = enqueue(&h, "adaptive", Some(ReviewLevel::None)).await;
    h.orchestrator(switch_to(&item, "direct", None))
        .await
        .expect("the switch is taken");
    let update = Request::UpdateItem {
        item: item.id.clone(),
        patch: ItemPatch {
            autonomy: Some(AutonomyPatch {
                review: Some(ReviewLevel::Standard),
                ..AutonomyPatch::default()
            }),
            ..ItemPatch::default()
        },
    };
    let refused = h.orchestrator(update).await.expect_err("update refused");
    assert_names_adaptive(&refused);
    h.cli(Request::Resume(global())).await.expect("resume");
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Running { .. }
    ));
    let request = h.backend.requests().pop().expect("the lead started");
    assert_builds_only(&request.instructions);
}

/// A switch from `direct` to `adaptive` may ask for the review it now holds.
#[tokio::test]
async fn a_switch_from_direct_to_adaptive_takes_a_review_level() {
    let h = Harness::new().await;
    h.cli(Request::Pause(global())).await.expect("pause");
    let item = enqueue(&h, "direct", None).await;
    let switch = switch_to(&item, "adaptive", Some(ReviewLevel::Standard));
    h.orchestrator(switch).await.expect("the switch is taken");
    let stored = h.item(&item.id).await;
    assert_eq!(stored.autonomy.review, ReviewLevel::Standard);
    assert_eq!(
        stored.pipeline, "direct",
        "an item keeps its own pipeline's name"
    );
    h.cli(Request::Resume(global())).await.expect("resume");
    h.dispatch().await;
    let request = h
        .backend
        .requests()
        .pop()
        .expect("the adaptive lead started");
    assert!(request.instructions.contains("## Review on record"));
    assert!(!request.instructions.contains("review level is `none`"));
}

#[tokio::test]
async fn inserted_direct_stage_keeps_its_build_contract_and_worker_limit() {
    use archon_core::model_tier::{CatalogModel, ModelCatalog, Tier};
    let h = Harness::new().await;
    let balanced = CatalogModel {
        model: common::MODEL.parse().unwrap(),
        tier: Some(Tier::Balanced),
        is_default: true,
    };
    h.set_catalog(ModelCatalog::new(vec![balanced])).await;
    h.cli(Request::Pause(global())).await.unwrap();
    let item = enqueue(&h, "direct", None).await;
    let insert = archon_core::steer::InsertStage {
        from: Some("direct".into()),
        stage: "implement".into(),
        after: None,
    };
    h.orchestrator(Request::SteerItem {
        item: item.id.clone(),
        steer: Steer {
            insert_stage: Some(insert),
            ..Default::default()
        },
    })
    .await
    .unwrap();
    h.cli(Request::Resume(global())).await.unwrap();
    h.dispatch().await;
    let request = h
        .backend
        .requests()
        .pop()
        .expect("the inserted lead started");
    assert_builds_only(&request.instructions);
    let workers = request
        .delegation_policy
        .expect("build workers are allowed");
    assert_eq!(workers.max_parallel, Some(2));
    assert!(workers.exempt_roles.is_empty());
}

/// A legacy `direct` item still queued with a review level dispatches as
/// the quick build: its run starts and the item says the level was dropped.
#[tokio::test]
async fn a_queued_legacy_direct_item_runs_with_its_review_dropped() {
    let h = Harness::new().await;
    h.cli(Request::Pause(global())).await.expect("pause");
    let item = enqueue(&h, "direct", None).await;
    make_legacy(&h, &item.id).await;
    h.cli(Request::Resume(global())).await.expect("resume");
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Running { .. }
    ));
    assert_dropped(&h, &item).await;
}

/// A legacy reviewer pinned to a model no longer offered holds nothing: the
/// run never delegates it, so the item dispatches all the same.
#[tokio::test]
async fn an_unavailable_legacy_reviewer_does_not_hold_a_direct_item() {
    let h = Harness::new().await;
    h.cli(Request::Pause(global())).await.expect("pause");
    let item = enqueue(&h, "direct", None).await;
    make_legacy_on(&h, &item.id, "claude-code/retired-reviewer").await;
    h.cli(Request::Resume(global())).await.expect("resume");
    h.dispatch().await;
    assert!(
        matches!(h.state(&item.id).await, QueueState::Running { .. }),
        "{:?}",
        h.state(&item.id).await
    );
    assert_dropped(&h, &item).await;
}

/// A legacy `direct` item that failed is retried as the quick build, its
/// kept plan without the reviewer choice its pipeline no longer takes.
#[tokio::test]
async fn a_retried_legacy_direct_item_runs_with_its_review_dropped() {
    let h = Harness::new().await;
    let item = enqueue(&h, "direct", None).await;
    h.dispatch().await;
    h.settle_running(|_| StageOutcome::Failed {
        error: "it broke".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
    make_legacy(&h, &item.id).await;
    let retry = Request::RetryItem {
        autonomy: None,
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        fresh: false,
        brief_append: None,
        stage_timeouts: Default::default(),
    };
    h.cli(retry).await.expect("the retry is taken");
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Running { .. }
    ));
    assert_dropped(&h, &item).await;
}

/// A steer switching an item to `direct` may not ask for a review level
/// there; the item is left as it was.
#[tokio::test]
async fn a_switch_to_direct_with_a_review_level_is_refused() {
    let h = Harness::new().await;
    h.cli(Request::Pause(global())).await.expect("pause");
    let item = enqueue(&h, "adaptive", Some(ReviewLevel::Standard)).await;
    for level in [ReviewLevel::Standard, ReviewLevel::Strict] {
        let request = switch_to(&item, "direct", Some(level));
        let refused = h.orchestrator(request).await.expect_err("refused");
        assert_names_adaptive(&refused);
    }
    let kept = h.item(&item.id).await;
    assert_eq!(kept.pipeline, "adaptive");
    assert_eq!(kept.autonomy.review, ReviewLevel::Standard);
}

fn assert_names_adaptive(refused: &ArchonError) {
    assert!(matches!(refused, ArchonError::Invalid(_)), "{refused:?}");
    let message = refused.to_string();
    assert!(
        message.contains("only builds and holds no review"),
        "{message}"
    );
    assert!(message.contains("use `adaptive`"), "{message}");
}

/// `direct` takes no review level from enqueue or an item update; review
/// none is taken, and the refused update leaves the item as it was.
#[tokio::test]
async fn direct_refuses_a_review_level_from_enqueue_and_update() {
    let h = Harness::new().await;
    h.cli(Request::Pause(global())).await.expect("pause");
    for level in [ReviewLevel::Standard, ReviewLevel::Strict] {
        let refused = h.cli(enqueue_request("direct", Some(level))).await;
        assert_names_adaptive(&refused.expect_err("enqueue refused"));
    }
    let item = enqueue(&h, "direct", Some(ReviewLevel::None)).await;
    assert_eq!(item.autonomy.review, ReviewLevel::None);
    let update = Request::UpdateItem {
        item: item.id.clone(),
        patch: ItemPatch {
            autonomy: Some(AutonomyPatch {
                review: Some(ReviewLevel::Standard),
                ..AutonomyPatch::default()
            }),
            ..ItemPatch::default()
        },
    };
    let refused = h.orchestrator(update).await.expect_err("update refused");
    assert_names_adaptive(&refused);
    assert_eq!(h.item(&item.id).await.autonomy.review, ReviewLevel::None);
}
