//! A same-repository dependency is built on only when it delivered a branch
//! of its own (ARCHITECTURE §8.8): one that shipped nothing is waited for,
//! and its dependent starts from the base with no pull request looked up.
//! A bare `origin` and the stateful fake `gh`.

use crate::common;

use archon_core::dependency::DependencyLink;
use archon_core::id::QueueItemId;
use archon_core::model::ModelPlan;
use archon_core::protocol::{EnqueueRequest, Reply, RepoPatch, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::repo::ShipMode;
use archon_core::run::StageOutcome;
use common::delivery::{FakeGh, add_origin, change, origin_of};
use common::{Harness, PIPELINE, REPO_NAME, completed, git};
use serde_json::{Value, json};

async fn delivering() -> (Harness, FakeGh) {
    let h = Harness::new().await;
    add_origin(&h);
    let gh = FakeGh::install(&h);
    (h, gh)
}

/// Enqueue `title` into `direct`, which archond ships, after every item of `after`.
async fn enqueue_after(h: &Harness, title: &str, after: &[&QueueItem]) -> QueueItem {
    let request = EnqueueRequest {
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some("direct".into()),
        title: title.into(),
        brief: format!("brief for {title}"),
        priority: Default::default(),
        depends_on: after.iter().map(|item| item.id.clone()).collect(),
        tags: Vec::new(),
        model_plan: ModelPlan::default().into(),
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: Default::default(),
        origin: None,
    };
    match h.cli(Request::Enqueue(request)).await.expect("enqueue") {
        Reply::Item(item) => item,
        other => panic!("enqueue replied {other:?}"),
    }
}

/// The running stage of `item` completes with the record `ship` writes in its
/// worktree; the dispatcher then delivers it and starts what it unblocked.
async fn settle(h: &Harness, item: &QueueItem, ship: impl FnOnce(&std::path::Path) -> Value) {
    let run = h.run(&item.id).await;
    let stage = h
        .running()
        .await
        .into_iter()
        .find(|stage| stage.run == run.id)
        .expect("the item's stage runs");
    let outcome = StageOutcome::Completed {
        summary: "Done; cargo test passes".into(),
        structured: Some(ship(&run.workspace)),
    };
    let agent = stage.aether_agent.clone().expect("an agent");
    archon_daemon::executor::stage_settled(&h.ctx, &agent, outcome)
        .await
        .expect("stage settles");
    h.dispatch().await;
}

fn no_change(_: &std::path::Path) -> Value {
    json!({"no_change": {"reason": "measured only; nothing to change"}})
}

async fn succeeded(h: &Harness, item: &QueueItem) {
    let state = h.state(&item.id).await;
    assert!(
        matches!(state, QueueState::Succeeded { .. }),
        "{}: {state:?}",
        item.title
    );
}

async fn running(h: &Harness, item: &QueueItem) {
    let state = h.state(&item.id).await;
    assert_eq!(state.kind(), "running", "{}: {state:?}", item.title);
}

/// How `get_item` shows `item`'s dependencies.
async fn links(h: &Harness, item: &QueueItemId) -> Vec<DependencyLink> {
    let asked = Request::GetItem { item: item.clone() };
    match h.cli(asked).await.expect("get_item") {
        Reply::ItemDetail(detail) => detail.dependencies,
        other => panic!("get_item replied {other:?}"),
    }
}

fn origin_main(h: &Harness) -> String {
    git(&origin_of(h), &["rev-parse", "main"])
}

/// A measurement item that ships nothing is only waited for: its dependent
/// starts from the base without asking GitHub for a pull request, and the
/// items after that one run and stack as usual.
#[tokio::test]
async fn a_parent_that_shipped_nothing_is_waited_for_and_its_descendants_run() {
    let (h, gh) = delivering().await;
    let parent = enqueue_after(&h, "Measure", &[]).await;
    let child = enqueue_after(&h, "Act on it", &[&parent]).await;
    let grandchild = enqueue_after(&h, "Build on that", &[&child]).await;
    h.dispatch().await;
    assert_eq!(
        links(&h, &child.id).await,
        vec![DependencyLink::Undecided {
            item: parent.id.clone()
        }]
    );
    let parent_branch = h.run(&parent.id).await.branch;
    settle(&h, &parent, no_change).await;
    succeeded(&h, &parent).await;

    running(&h, &child).await;
    let child_run = h.run(&child.id).await;
    assert_eq!(
        git(&child_run.workspace, &["rev-parse", "HEAD"]),
        origin_main(&h)
    );
    let stacked = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert!(stacked.is_empty(), "{stacked:?}");
    let looked_up = gh.calls().into_iter().any(|c| c.contains(&parent_branch));
    assert!(!looked_up, "no pull request is asked for: {:?}", gh.calls());
    assert_eq!(
        links(&h, &child.id).await,
        vec![DependencyLink::Waits {
            item: parent.id.clone()
        }]
    );

    settle(&h, &child, change).await;
    succeeded(&h, &child).await;
    running(&h, &grandchild).await;
    let grandchild_run = h.run(&grandchild.id).await;
    assert!(grandchild_run.workspace.join("change.txt").exists());
    let shown = links(&h, &grandchild.id).await;
    let [
        DependencyLink::Stacks {
            item,
            pull_request,
            merged: false,
            closed: false,
            ..
        },
    ] = shown.as_slice()
    else {
        panic!("the grandchild stacks on the child's pull request: {shown:?}");
    };
    assert_eq!(item, &child.id);
    let pr = pull_request.as_ref().expect("its pull request");
    assert_eq!(pr.url(), "https://github.com/o/r/pull/1");
}

/// A parent with a pull request of its own is stacked on as before: the child
/// forks from its branch, and is shown stacked on that pull request.
#[tokio::test]
async fn a_parent_with_its_own_pull_request_is_stacked_on() {
    let (h, _gh) = delivering().await;
    let parent = enqueue_after(&h, "Parent", &[]).await;
    let child = enqueue_after(&h, "Child", &[&parent]).await;
    h.dispatch().await;
    settle(&h, &parent, change).await;
    succeeded(&h, &parent).await;

    running(&h, &child).await;
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    let parent_head = git(&h.repo, &["rev-parse", &parent_run.branch]);
    assert_eq!(
        git(&child_run.workspace, &["rev-parse", "HEAD"]),
        parent_head
    );
    let shown = links(&h, &child.id).await;
    let [DependencyLink::Stacks { item, branch, .. }] = shown.as_slice() else {
        panic!("the child stacks on its parent: {shown:?}");
    };
    assert_eq!((item, branch), (&parent.id, &parent_run.branch));
}

/// A parent whose pull request Archon already saw merged when its child
/// starts is no stack parent, as before: the child starts from the base.
#[tokio::test]
async fn a_parent_merged_before_its_child_starts_is_not_stacked_on() {
    let (h, _gh) = delivering().await;
    let parent = enqueue_after(&h, "Parent", &[]).await;
    h.dispatch().await;
    settle(&h, &parent, change).await;
    succeeded(&h, &parent).await;
    let merged = "pr_settled:github.com/o/r#1";
    h.ctx.store.lock().await.kv_set(merged, "MERGED").unwrap();

    let child = enqueue_after(&h, "Child", &[&parent]).await;
    h.dispatch().await;
    running(&h, &child).await;
    let child_run = h.run(&child.id).await;
    assert_eq!(
        git(&child_run.workspace, &["rev-parse", "HEAD"]),
        origin_main(&h)
    );
    let stacked = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert!(stacked.is_empty(), "{stacked:?}");
    assert_eq!(
        links(&h, &child.id).await,
        vec![DependencyLink::Waits { item: parent.id }]
    );
}

/// In a `local` repository a parent whose own ship stage committed its branch
/// recorded no `local_commit`, yet delivered that branch: it is stacked on,
/// though an earlier stage of it said no change was needed.
#[tokio::test]
async fn a_local_parent_shipped_by_its_own_ship_stage_is_stacked_on() {
    let h = Harness::new().await;
    let patch = RepoPatch {
        ship: Some(ShipMode::Local),
        ..RepoPatch::default()
    };
    let local = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch,
    };
    h.cli(local).await.expect("ship locally");
    let parent = h.enqueue("Parent").await;
    let mut asked = common::enqueue_request(REPO_NAME, PIPELINE, "Child", common::plan());
    asked.depends_on = vec![parent.id.clone()];
    let Reply::Item(child) = h.cli(Request::Enqueue(asked)).await.expect("enqueue") else {
        panic!("enqueue replied no item");
    };
    h.dispatch().await;
    let parent_run = h.run(&parent.id).await;
    change(&parent_run.workspace);
    let claimed = StageOutcome::Completed {
        summary: "implemented".into(),
        structured: Some(json!({"no_change": {"reason": "nothing of its own to change"}})),
    };
    h.settle_running(|_| claimed.clone()).await;
    h.dispatch().await;
    h.settle_running(|_| common::verdict(true)).await;
    h.dispatch().await;
    h.settle_running(|_| completed("committed locally")).await;
    h.dispatch().await;
    succeeded(&h, &parent).await;

    running(&h, &child).await;
    let child_run = h.run(&child.id).await;
    let parent_head = git(&h.repo, &["rev-parse", &parent_run.branch]);
    assert_eq!(
        git(&child_run.workspace, &["rev-parse", "HEAD"]),
        parent_head
    );
    let shown = links(&h, &child.id).await;
    let [DependencyLink::Stacks { item, branch, .. }] = shown.as_slice() else {
        panic!("the child stacks on its parent's branch: {shown:?}");
    };
    assert_eq!((item, branch), (&parent.id, &parent_run.branch));
}
