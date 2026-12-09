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
    let mut store = h.ctx.store.lock().await;
    let mut item = store.item(id).unwrap();
    assert_eq!(item.pipeline, "direct");
    item.autonomy.review = ReviewLevel::Standard;
    let reviewer = ModelChoice::pinned(common::MODEL.parse().unwrap(), Effort::Low);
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
    assert!(request.instructions.contains("\n## Build only\n"));
    assert!(!request.instructions.contains("## Review on record"));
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
        let steer = Steer {
            switch_pipeline: Some("direct".into()),
            autonomy: Some(AutonomyPatch {
                review: Some(level),
                ..AutonomyPatch::default()
            }),
            ..Steer::default()
        };
        let request = Request::SteerItem {
            item: item.id.clone(),
            steer,
        };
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
    assert!(message.contains("is the quick build"), "{message}");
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
