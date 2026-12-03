//! `swarm` is no built-in: naming it, new or already queued, is refused with
//! what replaces it, and a queue holding such an item keeps running.

use crate::common;

use std::collections::BTreeMap;

use archon_core::model::{Effort, ModelPlan};
use archon_core::queue::QueueState;
use common::{Harness, MODEL, choice};

/// One agent for each stage of the example pipeline's `plan`, `build`, `integrate`.
fn swarm_plan() -> ModelPlan {
    let stages = ["plan", "build", "integrate"]
        .map(|stage| (stage.to_owned(), vec![choice(MODEL, Effort::Medium)]));
    ModelPlan(BTreeMap::from(stages))
}

#[tokio::test]
async fn enqueuing_on_the_retired_swarm_is_refused_naming_adaptive() {
    let h = Harness::new().await;
    let error = h
        .enqueue_in("swarm", "split it", common::plan())
        .await
        .expect_err("swarm is no built-in")
        .to_string();
    assert!(error.contains("adaptive"), "{error}");
    assert!(error.contains("docs/examples/pipelines/swarm"), "{error}");
    assert!(h.running().await.is_empty());
}

#[tokio::test]
async fn a_queued_pre_upgrade_swarm_item_fails_naming_adaptive_while_the_queue_runs() {
    let h = Harness::new().await;
    // The upgrade: `swarm` was a built-in, so the item stored its name; now it is gone.
    h.install_example("swarm");
    let stale = h
        .enqueue_in("swarm", "queued before the upgrade", swarm_plan())
        .await
        .expect("enqueue while swarm resolves");
    let sound = h.enqueue("queued on a valid pipeline").await;
    let dir = h.repo.join(".archon/pipelines/swarm");
    std::fs::remove_dir_all(dir).expect("remove the swarm pipeline");
    assert_eq!(h.item(&stale.id).await.pipeline, "swarm");

    h.dispatch().await;
    let QueueState::Failed { error, .. } = h.state(&stale.id).await else {
        panic!("an item on a retired built-in cannot start");
    };
    assert!(error.contains("adaptive"), "{error}");
    let running = h.running().await;
    assert_eq!(running.len(), 1, "{running:?}");
    assert_eq!(h.state(&sound.id).await.kind(), "running");
}
