//! A same-repository dependency is built on only when it delivered a branch
//! of its own (ARCHITECTURE §8.8): one that shipped nothing is waited for,
//! and its dependent starts from the base with no pull request looked up.
//! A bare `origin` and the stateful fake `gh`.

use crate::common;

use archon_core::catalog::StageKind;
use archon_core::dependency::DependencyLink;
use archon_core::id::{QueueItemId, StageRunId};
use archon_core::merge::MergeState;
use archon_core::model::ModelPlan;
use archon_core::notify::NotificationKind;
use archon_core::protocol::{Clearable, EnqueueRequest, Reply, RepoPatch, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::repo::ShipMode;
use archon_core::run::{StageOutcome, StageState};
use archon_daemon::executor::coordination::reconcile;
use archon_queue::store::stacks::{StackFork, StackParent};
use common::delivery::{FakeGh, add_origin, change, origin_of, pushed, record};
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
        request_excerpt: None,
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

/// The running stage of `item`'s newest run completes with the record `ship`
/// writes in its worktree; the dispatcher then delivers it and starts what it unblocked.
async fn settle(h: &Harness, item: &QueueItem, ship: impl FnOnce(&std::path::Path) -> Value) {
    let run = newest_run(h, item).await;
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

#[tokio::test]
async fn a_pruned_ship_stage_without_a_delivery_mode_cannot_supply_a_fork() {
    let (h, _gh) = delivering().await;
    ship_by(&h, ShipMode::Local).await;
    let parent = h.enqueue("Legacy local ship stage").await;
    h.dispatch().await;
    let run = h.run(&parent.id).await;
    common::initiative::commit(&run.workspace, "parent.txt", "required change");
    common::initiative::finish_item(&h, &parent.id).await;
    {
        let mut store = h.ctx.store.lock().await;
        assert!(store.run(&run.id).unwrap().shipped);
        assert!(store.run_pull_request(&run.id).unwrap().is_none());
        store.kv_delete(&format!("run_ship:{}", run.id)).unwrap();
        store.kv_delete(&format!("run_vars:{}", run.id)).unwrap();
    }

    for mode in [ShipMode::Pr, ShipMode::Local] {
        ship_by(&h, mode).await;
        let child = enqueue_after(&h, "Use the legacy delivery", &[&parent]).await;
        let shown = links(&h, &child.id).await;
        h.dispatch().await;
        let QueueState::Failed { error, .. } = h.state(&child.id).await else {
            panic!("started a child without proof of how its parent delivered");
        };
        assert!(
            error.contains(&format!("archon queue retry {} --fresh", parent.id)),
            "{error}"
        );
        let store = h.ctx.store.lock().await;
        assert!(store.runs_for_item(&child.id).unwrap().is_empty());
        assert!(store.stack_fork(&child.id).unwrap().is_none());
        assert_eq!(
            shown,
            [DependencyLink::Undecided {
                item: parent.id.clone()
            }]
        );
    }
}

fn retry(item: &QueueItem, fresh: bool) -> Request {
    Request::RetryItem {
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        fresh,
        brief_append: None,
        stage_timeouts: Default::default(),
    }
}

async fn cancel(h: &Harness, item: &QueueItem) {
    let cancel = Request::CancelItem {
        item: item.id.clone(),
        reason: None,
    };
    h.cli(cancel).await.expect("cancel");
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Cancelled { .. }), "{state:?}");
}

async fn newest_run(h: &Harness, item: &QueueItem) -> archon_core::run::PipelineRun {
    let runs = h.ctx.store.lock().await.runs_for_item(&item.id).unwrap();
    runs.into_iter().last().expect("the item ran")
}

async fn ship_by(h: &Harness, ship: ShipMode) {
    let patch = RepoPatch {
        ship: Some(ship),
        ..RepoPatch::default()
    };
    let update = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch,
    };
    h.cli(update).await.expect("the repository's ship mode");
}

/// A parent that opened pull request #1, and its child running stacked on it.
async fn stacked_child(h: &Harness) -> (QueueItem, QueueItem) {
    let parent = enqueue_after(h, "Parent", &[]).await;
    let child = enqueue_after(h, "Child", &[&parent]).await;
    h.dispatch().await;
    settle(h, &parent, change).await;
    succeeded(h, &parent).await;
    running(h, &child).await;
    let stacked = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert_eq!(stacked.len(), 1, "{stacked:?}");
    (parent, child)
}

#[tokio::test]
async fn a_recovered_run_shows_its_stack_after_the_branch_prefix_changes() {
    let (mut h, _gh) = delivering().await;
    let (_parent, child) = stacked_child(&h).await;
    let run = h.run(&child.id).await;
    let expected = links(&h, &child.id).await;
    assert!(matches!(
        expected.as_slice(),
        [DependencyLink::Stacks { .. }]
    ));

    let mut config = h.ctx.config.clone();
    config.worktrees.branch_prefix = "new-prefix/".into();
    h.restart_with(config);
    archon_daemon::executor::recover(&h.ctx).await.unwrap();

    running(&h, &child).await;
    assert_eq!(h.run(&child.id).await.branch, run.branch);
    assert_eq!(links(&h, &child.id).await, expected);
}

#[tokio::test]
async fn a_finished_item_shows_its_recorded_fork_after_the_branch_prefix_changes() {
    let (mut h, _gh) = delivering().await;
    let (parent, child) = stacked_child(&h).await;
    cancel(&h, &child).await;
    let expected = links(&h, &child.id).await;
    assert!(matches!(
        expected.as_slice(),
        [DependencyLink::Stacks { .. }]
    ));
    h.cli(retry(&parent, false)).await.expect("parent requeued");
    assert!(matches!(h.state(&parent.id).await, QueueState::Queued));

    let mut config = h.ctx.config.clone();
    config.worktrees.branch_prefix = "new-prefix/".into();
    h.restart_with(config);

    assert_eq!(links(&h, &child.id).await, expected);
}

/// Archon saw pull request #1 merge.
async fn merge_first_pull_request(h: &Harness) {
    let merged = "pr_settled:github.com/o/r#1";
    h.ctx.store.lock().await.kv_set(merged, "MERGED").unwrap();
}

/// An ordinary retry after a fresh one keeps the stack its branch forked on,
/// though its parent's pull request merged since: the branch still carries
/// that parent's commits, so the stack is never found anew.
#[tokio::test]
async fn an_ordinary_retry_after_a_fresh_one_keeps_the_stack_its_branch_carries() {
    let (h, _gh) = delivering().await;
    let (parent, child) = stacked_child(&h).await;
    cancel(&h, &child).await;
    h.cli(retry(&child, true)).await.expect("retried fresh");
    h.dispatch().await;
    running(&h, &child).await;
    let fresh = newest_run(&h, &child).await;
    let parent_head = git(&h.repo, &["rev-parse", &h.run(&parent.id).await.branch]);
    assert_eq!(git(&fresh.workspace, &["rev-parse", "HEAD"]), parent_head);
    cancel(&h, &child).await;
    merge_first_pull_request(&h).await;

    h.cli(retry(&child, false)).await.expect("retried");
    h.dispatch().await;
    let again = newest_run(&h, &child).await;
    assert_ne!(again.id, fresh.id, "a run started");
    assert_eq!(again.branch, fresh.branch, "on the same branch");
    let kept = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    let [kept] = kept.as_slice() else {
        panic!("the stack its branch carries is kept: {kept:?}");
    };
    assert_eq!(kept.parent_item, parent.id);
    let shown = links(&h, &child.id).await;
    let [DependencyLink::Stacks { item, .. }] = shown.as_slice() else {
        panic!("still stacked on its parent: {shown:?}");
    };
    assert_eq!(item, &parent.id);
}

/// A retry of a parent on its own branch leaves the pull request its child
/// stacked on shown: the child forked from what the parent's earlier run
/// delivered, which the new run, with no pull request yet, does not change.
#[tokio::test]
async fn a_retried_parent_leaves_the_pull_request_its_child_stacked_on() {
    let (h, _gh) = delivering().await;
    let (parent, child) = stacked_child(&h).await;
    let branch = h.run(&parent.id).await.branch;
    h.cli(retry(&parent, false))
        .await
        .expect("the parent is retried");
    h.dispatch().await;
    let rerun = newest_run(&h, &parent).await;
    assert_eq!(rerun.branch, branch, "on its own branch");
    let delivered = h.ctx.store.lock().await.run_pull_request(&rerun.id);
    assert!(
        delivered.unwrap().is_none(),
        "the new run delivered nothing yet"
    );

    let shown = links(&h, &child.id).await;
    let [
        DependencyLink::Stacks {
            item, pull_request, ..
        },
    ] = shown.as_slice()
    else {
        panic!("still stacked on its parent: {shown:?}");
    };
    assert_eq!(item, &parent.id);
    let number = pull_request.as_ref().map(|pr| pr.number);
    assert_eq!(number, Some(1), "the pull request it forked from");
}

/// Make `child`'s fork look as one made before forks were recorded: no fork
/// record under either key, and stack rows that name no producing run or
/// pull request.
async fn as_unrecorded(h: &Harness, child: &QueueItem) {
    let mut store = h.ctx.store.lock().await;
    let runs = store.runs_for_item(&child.id).unwrap();
    assert!(!runs.is_empty(), "a run started on the branch");
    store
        .kv_delete(&format!("stack_fork:{}", child.id))
        .unwrap();
    for run in &runs {
        let key = format!("stack_fork:{}@{}", child.id, run.branch);
        store.kv_delete(&key).unwrap();
        let left = store.branch_stack_fork(&child.id, &run.branch).unwrap();
        assert_eq!(left, None, "no record of `{}` is left", run.branch);
    }
    for mut row in store.stack_parents(&child.id).unwrap() {
        row.parent_run = None;
        row.pull_request = None;
        store.save_stack_parent(&row).unwrap();
    }
}

/// The blocker a refused start left `item` failed with.
async fn refused(h: &Harness, item: &QueueItem) -> String {
    match h.state(&item.id).await {
        QueueState::Failed { error, .. } => error,
        other => panic!("{} was not refused: {other:?}", item.title),
    }
}

/// The branch a run of `item` starts on after `fresh` fresh retries.
fn branch_of(h: &Harness, item: &QueueItem, fresh: u32) -> String {
    let manager = archon_daemon::worktree::WorktreeManager::new(
        h.ctx.paths.worktrees.clone(),
        h.ctx.config.worktrees.branch_prefix.clone(),
    );
    manager.branch_name(&item.id, &item.title, fresh)
}

/// A branch forked before forks were recorded shows the stack rows Archon
/// keeps with no pull request claimed for them, and any other dependency in
/// its repository as unrecorded: nothing says what the branch carries of it.
#[tokio::test]
async fn an_unrecorded_branch_claims_no_pull_request_and_no_other_dependency() {
    let (h, _gh) = delivering().await;
    let measured = enqueue_after(&h, "Measure", &[]).await;
    h.dispatch().await;
    settle(&h, &measured, no_change).await;
    succeeded(&h, &measured).await;
    let built = enqueue_after(&h, "Build", &[]).await;
    h.dispatch().await;
    settle(&h, &built, change).await;
    succeeded(&h, &built).await;
    let child = enqueue_after(&h, "Child", &[&measured, &built]).await;
    h.dispatch().await;
    running(&h, &child).await;
    as_unrecorded(&h, &child).await;

    let shown = links(&h, &child.id).await;
    let [
        DependencyLink::Unrecorded { item: unknown },
        DependencyLink::Stacks {
            item, pull_request, ..
        },
    ] = shown.as_slice()
    else {
        panic!("one unrecorded, one stack row: {shown:?}");
    };
    assert_eq!((unknown, item), (&measured.id, &built.id));
    assert_eq!(pull_request, &None, "its row pins no pull request");
    let start = DependencyLink::starts_from(&shown).expect("said once");
    assert!(start.contains("retry it fresh"), "{start}");
}

/// A branch forked before forks were recorded is not started on again while
/// its item has a dependency it could have built on: nothing proves which of
/// their changes it carries, though the parent delivered since. The retry is
/// refused and says to retry fresh, which forks a branch that records it.
#[tokio::test]
async fn an_unrecorded_branch_with_a_dependency_is_refused_until_retried_fresh() {
    let (h, _gh) = delivering().await;
    let parent = enqueue_after(&h, "Measure", &[]).await;
    let child = enqueue_after(&h, "Act on it", &[&parent]).await;
    h.dispatch().await;
    settle(&h, &parent, no_change).await;
    running(&h, &child).await;
    let first = h.run(&child.id).await;
    as_unrecorded(&h, &child).await;
    cancel(&h, &child).await;
    h.cli(retry(&parent, false)).await.expect("parent retried");
    h.dispatch().await;
    settle(&h, &parent, change).await;
    succeeded(&h, &parent).await;

    h.cli(retry(&child, false)).await.expect("child retried");
    h.dispatch().await;
    let error = refused(&h, &child).await;
    assert!(error.contains("forked before Archon recorded"), "{error}");
    assert!(error.contains("--fresh"), "{error}");
    assert_eq!(newest_run(&h, &child).await.id, first.id, "no run started");
    let unknown = DependencyLink::Unrecorded {
        item: parent.id.clone(),
    };
    assert_eq!(links(&h, &child.id).await, vec![unknown]);

    h.cli(retry(&child, true)).await.expect("retried fresh");
    h.dispatch().await;
    running(&h, &child).await;
    let fresh = newest_run(&h, &child).await;
    assert_eq!(fresh.branch, branch_of(&h, &child, 1), "a new branch");
    let parent_branch = newest_run(&h, &parent).await.branch;
    let parent_head = git(&h.repo, &["rev-parse", &parent_branch]);
    assert_eq!(git(&fresh.workspace, &["rev-parse", "HEAD"]), parent_head);
    let shown = links(&h, &child.id).await;
    let [
        DependencyLink::Stacks {
            item, pull_request, ..
        },
    ] = shown.as_slice()
    else {
        panic!("the fresh branch records its stack: {shown:?}");
    };
    assert_eq!(item, &parent.id);
    assert!(pull_request.is_some(), "pinned with the fork: {shown:?}");
}

/// A branch forked before forks were recorded whose item has no dependency
/// provably builds on nothing: it is retried on as it always was, and
/// nothing is recorded for it after the fact.
#[tokio::test]
async fn an_unrecorded_branch_with_no_dependency_is_retried_on() {
    let (h, _gh) = delivering().await;
    let item = enqueue_after(&h, "Alone", &[]).await;
    h.dispatch().await;
    running(&h, &item).await;
    let first = h.run(&item.id).await;
    as_unrecorded(&h, &item).await;
    cancel(&h, &item).await;

    h.cli(retry(&item, false)).await.expect("retried");
    h.dispatch().await;
    running(&h, &item).await;
    let again = newest_run(&h, &item).await;
    assert_ne!(again.id, first.id, "a run started");
    assert_eq!(
        (&again.branch, &again.workspace),
        (&first.branch, &first.workspace)
    );
    let store = h.ctx.store.lock().await;
    let fork = store.branch_stack_fork(&item.id, &first.branch).unwrap();
    assert_eq!(fork, None, "nothing is recorded after the fact");
    drop(store);
    settle(&h, &item, change).await;
    succeeded(&h, &item).await;
}

/// A queued fresh retry shows what its new branch will do, not what the old
/// one did: undecided until it starts, then waiting for a parent whose pull
/// request merged meanwhile, from the base.
#[tokio::test]
async fn a_queued_fresh_retry_shows_its_new_branch_undecided() {
    let (h, _gh) = delivering().await;
    let (parent, child) = stacked_child(&h).await;
    cancel(&h, &child).await;
    merge_first_pull_request(&h).await;
    h.cli(retry(&child, true)).await.expect("retried fresh");

    let undecided = DependencyLink::Undecided {
        item: parent.id.clone(),
    };
    assert_eq!(links(&h, &child.id).await, vec![undecided]);
    h.dispatch().await;
    running(&h, &child).await;
    let fresh = newest_run(&h, &child).await;
    assert_eq!(
        git(&fresh.workspace, &["rev-parse", "HEAD"]),
        origin_main(&h)
    );
    let waits = DependencyLink::Waits { item: parent.id };
    assert_eq!(links(&h, &child.id).await, vec![waits]);
}

/// A parent that delivered pull request #1 is not stacked on once the
/// repository ships locally: the child's local branch would carry its
/// unmerged commits, so the start is refused and says why.
#[tokio::test]
async fn a_parent_s_open_pull_request_refuses_a_child_that_now_ships_locally() {
    let (h, _gh) = delivering().await;
    let parent = enqueue_after(&h, "Parent", &[]).await;
    h.dispatch().await;
    settle(&h, &parent, change).await;
    succeeded(&h, &parent).await;
    ship_by(&h, ShipMode::Local).await;

    let child = enqueue_after(&h, "Child", &[&parent]).await;
    h.dispatch().await;
    let QueueState::Failed { error, .. } = h.state(&child.id).await else {
        panic!("refused: {:?}", h.state(&child.id).await);
    };
    assert!(error.contains("https://github.com/o/r/pull/1"), "{error}");
    assert!(error.contains("now ships locally"), "{error}");
    let stacked = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert!(
        stacked.is_empty(),
        "a refused start records no stack: {stacked:?}"
    );
}

/// A retry on a branch that forked from pull request #1 is refused once the
/// repository ships locally, as a new fork would be: that branch carries
/// the pull request's unmerged commits.
#[tokio::test]
async fn a_retry_on_a_branch_carrying_an_open_pull_request_refuses_local_delivery() {
    let (h, _gh) = delivering().await;
    let (parent, child) = stacked_child(&h).await;
    let started = h.run(&child.id).await.id;
    cancel(&h, &child).await;
    ship_by(&h, ShipMode::Local).await;

    h.cli(retry(&child, false)).await.expect("retried");
    h.dispatch().await;
    let QueueState::Failed { error, .. } = h.state(&child.id).await else {
        panic!("refused: {:?}", h.state(&child.id).await);
    };
    assert!(error.contains("https://github.com/o/r/pull/1"), "{error}");
    assert!(error.contains("now ships locally"), "{error}");
    assert_eq!(newest_run(&h, &child).await.id, started, "no run started");
    let kept = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert_eq!(kept.len(), 1, "the branch's fork stays: {kept:?}");
    assert_eq!(kept[0].parent_item, parent.id);
}

/// A stack kept from before forks were recorded is refused on retry whatever
/// the repository ships by: its rows pin no delivery to check a mode against,
/// so no mode is guessed for it from what its parent delivered since.
#[tokio::test]
async fn an_unrecorded_stack_is_refused_on_retry_in_either_ship_mode() {
    for local in [false, true] {
        let (h, _gh) = delivering().await;
        let (parent, child) = stacked_child(&h).await;
        let started = h.run(&child.id).await.id;
        as_unrecorded(&h, &child).await;
        cancel(&h, &child).await;
        if local {
            ship_by(&h, ShipMode::Local).await;
        }

        h.cli(retry(&child, false)).await.expect("retried");
        h.dispatch().await;
        let error = refused(&h, &child).await;
        assert!(error.contains("forked before Archon recorded"), "{error}");
        assert!(error.contains("--fresh"), "{error}");
        assert_eq!(newest_run(&h, &child).await.id, started, "no run started");
        let kept = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
        assert_eq!(kept.len(), 1, "its rows stay: {kept:?}");
        assert_eq!(kept[0].parent_item, parent.id);
    }
}

/// A retry on a branch carrying a parent's pull request ships locally once
/// that pull request merged, though Archon never saw it merge: GitHub is
/// asked about that very pull request, needing no listing, and its row settles.
#[tokio::test]
async fn a_retry_on_a_branch_whose_parent_merged_unseen_ships_locally() {
    let (h, gh) = delivering().await;
    let (parent, child) = stacked_child(&h).await;
    let forked = h.run(&child.id).await.branch;
    cancel(&h, &child).await;
    ship_by(&h, ShipMode::Local).await;
    let delivered = h.run(&parent.id).await.branch;
    gh.merge_unseen(1, &delivered, &git(&h.repo, &["rev-parse", &delivered]));
    gh.fail_next("pr list", "no git remotes found");

    h.cli(retry(&child, false)).await.expect("retried");
    h.dispatch().await;
    running(&h, &child).await;
    assert_eq!(
        newest_run(&h, &child).await.branch,
        forked,
        "the same branch"
    );
    let seen = h
        .ctx
        .store
        .lock()
        .await
        .kv_get("pr_settled:github.com/o/r#1");
    assert_eq!(
        seen.unwrap().as_deref(),
        Some("MERGED"),
        "recorded once asked"
    );
    let kept = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert!(kept[0].merged && !kept[0].is_open(), "settled: {kept:?}");

    // The settled row then delivers the child locally and reconciles quietly.
    settle(&h, &child, change).await;
    succeeded(&h, &child).await;
    archon_daemon::executor::coordination::reconcile(&h.ctx)
        .await
        .expect("a settled row asks GitHub nothing");
    let shown = links(&h, &child.id).await;
    let [DependencyLink::Stacks { item, merged, .. }] = shown.as_slice() else {
        panic!("still the stack its branch carries: {shown:?}");
    };
    assert_eq!((item, *merged), (&parent.id, true));
    let start = DependencyLink::starts_from(&shown).expect("said once");
    assert!(start.starts_with("is for the base"), "{start}");
}

/// A parent that delivered pull request #1, which then merged on GitHub
/// unseen by Archon, in a repository that ships locally since. Returns the
/// parent, its branch and the head the pull request merged at.
async fn merged_unseen_parent(h: &Harness, gh: &FakeGh) -> (QueueItem, String, String) {
    let parent = enqueue_after(h, "Parent", &[]).await;
    h.dispatch().await;
    settle(h, &parent, change).await;
    succeeded(h, &parent).await;
    ship_by(h, ShipMode::Local).await;
    let branch = h.run(&parent.id).await.branch;
    let head = git(&h.repo, &["rev-parse", &branch]);
    gh.merge_unseen(1, &branch, &head);
    (parent, branch, head)
}

/// A new local child of a parent whose pull request merged on GitHub is
/// refused while the commit it would start from lacks that merge, and the
/// branch that start made is deleted with its worktree. Once the local base
/// holds the change, here squashed, an ordinary retry starts from it.
#[tokio::test]
async fn a_local_child_of_a_merge_its_local_base_lacks_is_refused() {
    let (h, gh) = delivering().await;
    let (parent, delivered, _head) = merged_unseen_parent(&h, &gh).await;

    let child = enqueue_after(&h, "Child", &[&parent]).await;
    h.dispatch().await;
    let error = refused(&h, &child).await;
    assert!(error.contains("does not hold it yet"), "{error}");
    assert!(error.contains("https://github.com/o/r/pull/1"), "{error}");
    let runs = h.ctx.store.lock().await.runs_for_item(&child.id).unwrap();
    assert!(runs.is_empty(), "no run started: {runs:?}");
    let branch = branch_of(&h, &child, 0);
    let left = git(&h.repo, &["branch", "--list", &branch]);
    assert!(left.is_empty(), "the branch the start made is gone: {left}");
    let trees = git(&h.repo, &["worktree", "list", "--porcelain"]);
    assert!(!trees.contains(&branch), "and its worktree: {trees}");

    git(&h.repo, &["merge", "--quiet", "--squash", &delivered]);
    git(
        &h.repo,
        &["commit", "--quiet", "-m", "Change the thing (#1)"],
    );
    h.cli(retry(&child, false)).await.expect("retried");
    h.dispatch().await;
    running(&h, &child).await;
    let started = newest_run(&h, &child).await;
    assert_eq!(started.branch, branch, "the same branch, forked anew");
    let base = git(&h.repo, &["rev-parse", "main"]);
    assert_eq!(git(&started.workspace, &["rev-parse", "HEAD"]), base);
    let waits = DependencyLink::Waits { item: parent.id };
    assert_eq!(links(&h, &child.id).await, vec![waits]);
}

/// The landing check reads the commit the child's worktree checked out, not
/// a branch name: a remote-tracking base that holds the merge starts the
/// child, though the local `main` beside it lacks that merge.
#[tokio::test]
async fn a_local_child_starts_from_a_remote_tracking_base_that_holds_the_merge() {
    let (h, gh) = delivering().await;
    let (parent, _delivered, head) = merged_unseen_parent(&h, &gh).await;
    let landed = format!("{head}:refs/heads/main");
    git(&h.repo, &["push", "--quiet", "origin", &landed]);
    git(&h.repo, &["fetch", "--quiet", "origin"]);
    assert_ne!(git(&h.repo, &["rev-parse", "main"]), head, "main is stale");
    let patch = RepoPatch {
        base_branch: Clearable::Set("origin/main".into()),
        ..RepoPatch::default()
    };
    let update = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch,
    };
    h.cli(update).await.expect("a remote-tracking base");

    let child = enqueue_after(&h, "Child", &[&parent]).await;
    h.dispatch().await;
    running(&h, &child).await;
    let started = h.run(&child.id).await;
    assert_eq!(git(&started.workspace, &["rev-parse", "HEAD"]), head);
    let waits = DependencyLink::Waits { item: parent.id };
    assert_eq!(links(&h, &child.id).await, vec![waits]);
}

/// A local child starts once its base holds a merged parent's change as a
/// squash, though the head the pull request merged at was pushed from
/// another checkout and is no object here: it is fetched by the pull
/// request's own ref and compared.
#[tokio::test]
async fn a_local_child_starts_on_a_squash_of_a_head_only_origin_holds() {
    let (h, gh) = delivering().await;
    let parent = enqueue_after(&h, "Parent", &[]).await;
    h.dispatch().await;
    settle(&h, &parent, change).await;
    succeeded(&h, &parent).await;
    ship_by(&h, ShipMode::Local).await;
    let delivered = h.run(&parent.id).await.branch;
    let other = h.dir.path().join("other-clone");
    let (origin, clone) = (origin_of(&h), other.to_str().expect("utf-8"));
    git(
        &h.repo,
        &["clone", "--quiet", origin.to_str().unwrap(), clone],
    );
    git(&other, &["checkout", "--quiet", &delivered]);
    std::fs::write(other.join("late.txt"), "pushed from elsewhere\n").unwrap();
    git(&other, &["add", "late.txt"]);
    git(&other, &["commit", "--quiet", "-m", "Add a late change"]);
    let head = git(&other, &["rev-parse", "HEAD"]);
    git(
        &other,
        &["push", "--quiet", "origin", "HEAD:refs/pull/1/head"],
    );
    git(&other, &["checkout", "--quiet", "main"]);
    git(&other, &["merge", "--quiet", "--squash", &head]);
    git(
        &other,
        &["commit", "--quiet", "-m", "Change the thing (#1)"],
    );
    git(&other, &["push", "--quiet", "origin", "main"]);
    git(&h.repo, &["pull", "--quiet", "--ff-only", "origin", "main"]);
    gh.merge_unseen(1, &delivered, &head);
    let known = git(&h.repo, &["rev-list", "--all"]);
    assert!(!known.contains(&head), "the merged head is no commit here");

    let child = enqueue_after(&h, "Child", &[&parent]).await;
    h.dispatch().await;
    running(&h, &child).await;
    let started = h.run(&child.id).await;
    let base = git(&h.repo, &["rev-parse", "main"]);
    assert_eq!(git(&started.workspace, &["rev-parse", "HEAD"]), base);
    assert!(started.workspace.join("late.txt").exists(), "the squash");
    let waits = DependencyLink::Waits { item: parent.id };
    assert_eq!(links(&h, &child.id).await, vec![waits]);
}

/// A branch of the child's name that no run of it started on, as an
/// interrupted start may leave, is never forked over or deleted: nothing
/// records what it holds or whose it is. The start is refused with the
/// branch as it was, and a fresh retry runs on a new one.
#[tokio::test]
async fn a_branch_no_run_started_on_is_kept_and_its_start_refused() {
    let (h, _gh) = delivering().await;
    let parent = enqueue_after(&h, "Parent", &[]).await;
    let child = enqueue_after(&h, "Child", &[&parent]).await;
    let branch = branch_of(&h, &child, 0);
    let stale = git(&h.repo, &["rev-parse", "main"]);
    git(&h.repo, &["branch", &branch, &stale]);

    h.dispatch().await;
    settle(&h, &parent, change).await;
    succeeded(&h, &parent).await;
    let error = refused(&h, &child).await;
    assert!(error.contains("exists, but no run of"), "{error}");
    assert!(error.contains("--fresh"), "{error}");
    assert_eq!(
        git(&h.repo, &["rev-parse", &branch]),
        stale,
        "kept as it was"
    );
    let store = h.ctx.store.lock().await;
    let runs = store.runs_for_item(&child.id).unwrap();
    assert!(runs.is_empty(), "no run started: {runs:?}");
    let fork = store.branch_stack_fork(&child.id, &branch).unwrap();
    assert_eq!(fork, None, "no fork is recorded for it");
    let rows = store.stack_parents(&child.id).unwrap();
    assert!(rows.is_empty(), "nor a stack: {rows:?}");
    drop(store);

    h.cli(retry(&child, true)).await.expect("retried fresh");
    h.dispatch().await;
    running(&h, &child).await;
    let fresh = newest_run(&h, &child).await;
    assert_eq!(fresh.branch, branch_of(&h, &child, 1), "a new branch");
    let parent_head = git(&h.repo, &["rev-parse", &h.run(&parent.id).await.branch]);
    assert_eq!(git(&fresh.workspace, &["rev-parse", "HEAD"]), parent_head);
    assert_eq!(git(&h.repo, &["rev-parse", &branch]), stale, "still kept");
}

/// A ship that writes `text` to the one file every such parent edits.
fn edit_shared(text: &'static str) -> impl FnOnce(&std::path::Path) -> Value {
    move |workspace| {
        std::fs::write(workspace.join("shared.txt"), text).expect("write");
        git(workspace, &["add", "shared.txt"]);
        git(
            workspace,
            &["commit", "--quiet", "-m", "Edit the shared file"],
        );
        record(workspace)
    }
}

/// A child of two parents that edit the same line forks from the first and
/// records the merge of the second that conflicted, so its agent is told to make it.
#[tokio::test]
async fn a_second_parent_that_conflicts_is_recorded_for_the_child_s_agent() {
    let (h, _gh) = delivering().await;
    let one = enqueue_after(&h, "One", &[]).await;
    h.dispatch().await;
    settle(&h, &one, edit_shared("one\n")).await;
    succeeded(&h, &one).await;
    let two = enqueue_after(&h, "Two", &[]).await;
    h.dispatch().await;
    settle(&h, &two, edit_shared("two\n")).await;
    succeeded(&h, &two).await;

    let child = enqueue_after(&h, "Child", &[&one, &two]).await;
    h.dispatch().await;
    running(&h, &child).await;
    let stacked = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    let [first, second] = stacked.as_slice() else {
        panic!("stacked on both: {stacked:?}");
    };
    assert_eq!(
        (&first.parent_item, &second.parent_item),
        (&one.id, &two.id)
    );
    assert_eq!(first.conflict, None, "forked from, not merged");
    assert!(second.conflict.is_some(), "the merge left to the agent");
}

/// A parent that delivered locally is not passed over once the repository
/// ships by pull request: no pull request holds its change, so the child,
/// which would start from the base without it, is refused and told why.
#[tokio::test]
async fn a_parent_s_local_delivery_refuses_a_child_that_now_ships_by_pull_request() {
    let (h, _gh) = delivering().await;
    ship_by(&h, ShipMode::Local).await;
    let parent = enqueue_after(&h, "Parent", &[]).await;
    h.dispatch().await;
    settle(&h, &parent, change).await;
    succeeded(&h, &parent).await;
    let parent_branch = h.run(&parent.id).await.branch;
    ship_by(&h, ShipMode::Pr).await;

    let child = enqueue_after(&h, "Child", &[&parent]).await;
    h.dispatch().await;
    let QueueState::Failed { error, .. } = h.state(&child.id).await else {
        panic!("refused: {:?}", h.state(&child.id).await);
    };
    assert!(error.contains("delivered its change locally"), "{error}");
    assert!(error.contains(&parent_branch), "{error}");
}

/// In a `local` repository a parent that needed no change is only waited
/// for: its child starts from the base and stacks on nothing.
#[tokio::test]
async fn a_local_parent_that_needed_no_change_is_waited_for() {
    let (h, _gh) = delivering().await;
    ship_by(&h, ShipMode::Local).await;
    let parent = enqueue_after(&h, "Measure", &[]).await;
    let child = enqueue_after(&h, "Act on it", &[&parent]).await;
    h.dispatch().await;
    settle(&h, &parent, no_change).await;
    succeeded(&h, &parent).await;

    running(&h, &child).await;
    let base = git(&h.repo, &["rev-parse", "main"]);
    let child_run = h.run(&child.id).await;
    assert_eq!(git(&child_run.workspace, &["rev-parse", "HEAD"]), base);
    let waits = DependencyLink::Waits { item: parent.id };
    assert_eq!(links(&h, &child.id).await, vec![waits.clone()]);
    let start = DependencyLink::starts_from(&[waits]);
    assert_eq!(start.as_deref(), Some("starts from the base"));
}

/// With one parent that shipped nothing and one with a pull request, the
/// child stacks on the second only, and says once where it starts.
#[tokio::test]
async fn mixed_parents_stack_on_the_delivered_one_and_wait_for_the_other() {
    let (h, _gh) = delivering().await;
    let measured = enqueue_after(&h, "Measure", &[]).await;
    h.dispatch().await;
    settle(&h, &measured, no_change).await;
    succeeded(&h, &measured).await;
    let built = enqueue_after(&h, "Build", &[]).await;
    h.dispatch().await;
    settle(&h, &built, change).await;
    succeeded(&h, &built).await;

    let child = enqueue_after(&h, "Child", &[&measured, &built]).await;
    h.dispatch().await;
    running(&h, &child).await;
    let built_branch = h.run(&built.id).await.branch;
    let child_run = h.run(&child.id).await;
    let built_head = git(&h.repo, &["rev-parse", &built_branch]);
    assert_eq!(
        git(&child_run.workspace, &["rev-parse", "HEAD"]),
        built_head
    );
    let shown = links(&h, &child.id).await;
    let [
        DependencyLink::Waits { item: waited },
        DependencyLink::Stacks { item, .. },
    ] = shown.as_slice()
    else {
        panic!("waits for one, stacks on the other: {shown:?}");
    };
    assert_eq!((waited, item), (&measured.id, &built.id));
    let start = DependencyLink::starts_from(&shown).expect("a start");
    let on = format!("starts from PR #1 ({}, `{built_branch}`)", built.id);
    assert_eq!(start, on);
}

/// One more commit on `branch` of `repo`, whose worktree is gone since it was delivered.
fn later_commit(repo: &std::path::Path, branch: &str) -> String {
    let tip = git(repo, &["rev-parse", branch]);
    let tree = format!("{tip}^{{tree}}");
    let moved = git(
        repo,
        &["commit-tree", &tree, "-p", &tip, "-m", "A later change"],
    );
    git(
        repo,
        &["update-ref", &format!("refs/heads/{branch}"), &moved],
    );
    moved
}

/// Reconciliation leaves a delivered child alone while a stack row of its
/// names no producing run: the pull request GitHub lists for the parent's
/// branch now, here a later one, says nothing of what the child forked from.
/// Nothing is merged, settled or retargeted, and a fresh retry is asked for.
#[tokio::test]
async fn reconciliation_refuses_a_stack_row_that_names_no_delivery() {
    let (h, gh) = delivering().await;
    let (parent, child) = stacked_child(&h).await;
    settle(&h, &child, change).await;
    succeeded(&h, &child).await;
    as_unrecorded(&h, &child).await;
    let (parent_run, child_run) = (h.run(&parent.id).await, h.run(&child.id).await);
    let delivered = git(&h.repo, &["rev-parse", &child_run.branch]);
    let rows = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert_eq!(gh.base_of(&child_run.branch), parent_run.branch);

    // Pull request #1 merged; the parent's branch then moved on under a later one.
    gh.merge_unseen(1, &parent_run.branch, &rows[0].parent_sha);
    gh.open(&parent_run.branch, "main");
    let moved = later_commit(&h.repo, &parent_run.branch);
    assert_ne!(moved, rows[0].parent_sha, "the parent's branch moved");
    let asked = gh.calls().len();
    archon_daemon::executor::coordination::reconcile(&h.ctx)
        .await
        .expect("the pass goes on to other items");

    let now = git(&h.repo, &["rev-parse", &child_run.branch]);
    assert_eq!(now, delivered, "nothing was merged into the child");
    let on_origin = pushed(&origin_of(&h), &child_run.branch);
    assert_eq!(on_origin, Some(delivered), "nothing was pushed");
    let kept = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert_eq!(kept, rows, "its rows are as they were");
    assert_eq!(gh.base_of(&child_run.branch), parent_run.branch);
    let edits = gh.calls().split_off(asked);
    assert!(!edits.iter().any(|c| c.starts_with("pr edit")), "{edits:?}");
    let blockers = h.notices(NotificationKind::Blocker).await;
    let fresh = format!("archon queue retry {} --fresh", child.id);
    assert!(blockers.iter().any(|b| b.contains(&fresh)), "{blockers:?}");
}

/// A restack fix of a branch forked before forks were recorded is refused at
/// its start as a retry of its owner is: the owner's rows name no delivery,
/// so the fix never works over a stack nothing proves, and says how to recover.
#[tokio::test]
async fn a_fix_of_an_unrecorded_branch_is_refused_as_its_owner_is() {
    let (h, _gh) = delivering().await;
    let (parent, child) = stacked_child(&h).await;
    settle(&h, &child, change).await;
    succeeded(&h, &child).await;
    as_unrecorded(&h, &child).await;
    let sha = git(&h.repo, &["rev-parse", &h.run(&parent.id).await.branch]);
    let fix = {
        let mut store = h.ctx.store.lock().await;
        let owner = store.item(&child.id).unwrap();
        let run = store.runs_for_item(&child.id).unwrap().pop().unwrap();
        let stacked = store.stack_parents(&child.id).unwrap().remove(0);
        assert_eq!(stacked.parent_run, None, "a row that names no delivery");
        let fix = store.enqueue_stack_fix(&owner, &run, &stacked, &sha, "change.txt");
        store.item(&fix.unwrap()).unwrap()
    };
    let spawned = h.backend.requests().len();

    h.dispatch().await;
    let error = refused(&h, &fix).await;
    assert!(error.contains("forked before Archon recorded"), "{error}");
    let fresh = format!("archon queue retry {} --fresh", child.id);
    assert!(
        error.contains(&fresh),
        "names the owner's recovery: {error}"
    );
    let runs = h.ctx.store.lock().await.runs_for_item(&fix.id).unwrap();
    assert!(runs.is_empty(), "no run of the fix started: {runs:?}");
    assert_eq!(h.backend.requests().len(), spawned, "no agent was started");
}

/// A restack's lookup of a parent's pull request, slow enough that the child
/// forks anew meanwhile, settles nothing of the new fork: its row, pinned to
/// the parent's newer run, stays open, so the new branch stays stacked.
#[tokio::test]
async fn a_stale_parent_settle_leaves_a_fresh_fork_s_row() {
    let (h, gh) = delivering().await;
    let (parent, child) = stacked_child(&h).await;
    let first = h.run(&parent.id).await;
    let read = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert_eq!(read[0].parent_run.as_ref(), Some(&first.id), "{read:?}");
    h.cli(retry(&parent, false)).await.expect("retried");
    h.dispatch().await;
    let rerun = newest_run(&h, &parent).await;
    assert_ne!(rerun.id, first.id, "the parent runs again");
    let fork = StackFork {
        branch: format!("{}-fresh", h.run(&child.id).await.branch),
        review: None,
    };
    let fresh = StackParent {
        parent_run: Some(rerun.id.clone()),
        pull_request: None,
        ..read[0].clone()
    };
    let head = git(&h.repo, &["rev-parse", &first.branch]);
    gh.merge_listed(1, &first.branch, &head);

    gh.hold(&format!("--head {}", first.branch));
    let fork_meanwhile = async {
        gh.held().await;
        let mut store = h.ctx.store.lock().await;
        let rows = std::slice::from_ref(&fresh);
        store.record_stack_fork(&child.id, &fork, rows).unwrap();
        drop(store);
        gh.release();
    };
    let (reconciled, ()) = tokio::join!(reconcile(&h.ctx), fork_meanwhile);
    reconciled.expect("the pass goes on");

    let rows = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert_eq!(rows, vec![fresh], "the fresh fork's row stands, still open");
}

/// A record pass that claims no change and also carries a `local_commit` of
/// its agent's own, null or a commit, shipped nothing: in either mode the
/// child only waits for it and starts from the base.
#[tokio::test]
async fn a_no_change_claim_with_its_own_local_commit_is_waited_for() {
    for (ship, claimed) in [
        (ShipMode::Pr, Value::Null),
        (ShipMode::Local, Value::Null),
        (ShipMode::Local, json!("0".repeat(40))),
    ] {
        let (h, _gh) = delivering().await;
        ship_by(&h, ship).await;
        let parent = enqueue_after(&h, "Measure", &[]).await;
        let child = enqueue_after(&h, "Act on it", &[&parent]).await;
        h.dispatch().await;
        let claim = |_: &std::path::Path| json!({"no_change": {"reason": "measured only"}, "local_commit": claimed});
        settle(&h, &parent, claim).await;
        succeeded(&h, &parent).await;

        running(&h, &child).await;
        let waits = DependencyLink::Waits {
            item: parent.id.clone(),
        };
        assert_eq!(links(&h, &child.id).await, vec![waits], "{ship:?}");
        assert!(
            h.ctx
                .store
                .lock()
                .await
                .stack_parents(&child.id)
                .unwrap()
                .is_empty()
        );

        // A run from before archond kept how it delivered is read from its results.
        let run = newest_run(&h, &parent).await;
        let kept = format!("run_delivered:{}", run.id);
        assert!(h.ctx.store.lock().await.kv_get(&kept).unwrap().is_some());
        h.ctx.store.lock().await.kv_delete(&kept).unwrap();
        let later = enqueue_after(&h, "Later", &[&parent]).await;
        let waits = DependencyLink::Waits {
            item: parent.id.clone(),
        };
        assert_eq!(links(&h, &later.id).await, vec![waits], "{ship:?}");
    }
}

/// A local delivery whose ship record carried a `local_commit` of its agent's
/// own is stacked on by the commit archond wrote over it, which still proves
/// the delivery of a run from before archond kept how it delivered, once its
/// outcome and mode are pruned.
#[tokio::test]
async fn a_local_delivery_is_proved_by_the_commit_archond_recorded() {
    let (h, _gh) = delivering().await;
    ship_by(&h, ShipMode::Local).await;
    let parent = enqueue_after(&h, "Parent", &[]).await;
    h.dispatch().await;
    let claim = |workspace: &std::path::Path| {
        let mut record = change(workspace);
        record["local_commit"] = json!("0".repeat(40));
        record
    };
    settle(&h, &parent, claim).await;
    succeeded(&h, &parent).await;
    let run = newest_run(&h, &parent).await;
    let head = git(&h.repo, &["rev-parse", &run.branch]);
    {
        let mut store = h.ctx.store.lock().await;
        let stages = store.stage_runs(&run.id).unwrap();
        let recorded = stages.iter().rev().find_map(|s| {
            let commit = s.structured.as_ref()?.get("local_commit")?;
            commit.as_str().map(str::to_owned)
        });
        assert_eq!(
            recorded,
            Some(head.clone()),
            "archond's commit, not the agent's"
        );
        for key in ["ship", "run_ship", "run_vars", "run_delivered"] {
            store.kv_delete(&format!("{key}:{}", run.id)).unwrap();
        }
    }

    let child = enqueue_after(&h, "Child", &[&parent]).await;
    h.dispatch().await;
    running(&h, &child).await;
    let child_run = h.run(&child.id).await;
    assert_eq!(git(&child_run.workspace, &["rev-parse", "HEAD"]), head);
    let shown = links(&h, &child.id).await;
    let [DependencyLink::Stacks { item, branch, .. }] = shown.as_slice() else {
        panic!("the child stacks on its parent's branch: {shown:?}");
    };
    assert_eq!((item, branch), (&parent.id, &run.branch));
}

async fn local_delivery_with_no_change_result(h: &Harness) -> QueueItem {
    ship_by(h, ShipMode::Local).await;
    let parent = enqueue_after(h, "Parent", &[]).await;
    h.dispatch().await;
    let run = newest_run(h, &parent).await;
    {
        let mut store = h.ctx.store.lock().await;
        let stages = store.stage_runs(&run.id).unwrap();
        let mut verify = stages.last().expect("the record stage").clone();
        verify.id = StageRunId::new();
        verify.stage_id = "verify".into();
        verify.kind = Some(StageKind::Test);
        verify.aether_agent = None;
        verify.aether_task = None;
        verify.state = StageState::Completed;
        verify.finished_at = Some(archon_core::now());
        let claim = json!({"verdict": "pass", "no_change": {"reason": "nothing of mine"}});
        verify.structured = Some(claim);
        store.upsert_stage_run(&verify).unwrap();
    }
    settle(h, &parent, change).await;
    succeeded(h, &parent).await;
    {
        let mut store = h.ctx.store.lock().await;
        for key in ["ship", "run_ship", "run_vars"] {
            store.kv_delete(&format!("{key}:{}", run.id)).unwrap();
        }
    }
    parent
}

/// Another stage's "no change" result beside the record a local delivery
/// shipped never hides that delivery: archond kept how it delivered.
#[tokio::test]
async fn a_later_no_change_result_never_hides_a_local_delivery() {
    let (h, _gh) = delivering().await;
    let parent = local_delivery_with_no_change_result(&h).await;
    let run = newest_run(&h, &parent).await;
    let head = git(&h.repo, &["rev-parse", &run.branch]);

    let child = enqueue_after(&h, "Child", &[&parent]).await;
    h.dispatch().await;
    running(&h, &child).await;
    let child_run = h.run(&child.id).await;
    assert_eq!(git(&child_run.workspace, &["rev-parse", "HEAD"]), head);

    let kept = format!("run_delivered:{}", run.id);
    h.ctx.store.lock().await.kv_delete(&kept).unwrap();
    let other = enqueue_after(&h, "Another child", &[&parent]).await;
    h.dispatch().await;
    let QueueState::Failed { error, .. } = h.state(&other.id).await else {
        panic!("started on a guess: {:?}", h.state(&other.id).await);
    };
    let retry = format!("archon queue retry {} --fresh", parent.id);
    assert!(error.contains(&retry), "{error}");
}

#[tokio::test]
async fn an_unreadable_legacy_delivery_record_never_turns_a_parent_into_a_wait() {
    let (h, _gh) = delivering().await;
    let parent = local_delivery_with_no_change_result(&h).await;
    let run = newest_run(&h, &parent).await;
    assert_ne!(git(&h.repo, &["rev-parse", &run.branch]), origin_main(&h));
    {
        let mut store = h.ctx.store.lock().await;
        store
            .kv_delete(&format!("run_delivered:{}", run.id))
            .unwrap();
        let db = rusqlite::Connection::open(&h.ctx.paths.store).unwrap();
        let changed = db
            .execute(
                "UPDATE stage_runs SET data = '{' WHERE run = ?1
             AND json_extract(data, '$.structured.local_commit') IS NOT NULL",
                [run.id.as_str()],
            )
            .unwrap();
        assert_eq!(
            changed, 1,
            "only the stage with the local delivery is unreadable"
        );
    }

    let child = enqueue_after(&h, "Child", &[&parent]).await;
    let shown = links(&h, &child.id).await;
    h.dispatch().await;
    let error = refused(&h, &child).await;
    let retry = format!("archon queue retry {} --fresh", parent.id);
    assert!(error.contains(&retry), "{error}");
    assert_eq!(shown, vec![DependencyLink::Undecided { item: parent.id }]);
}

const FLIP: &str = "flip";

fn flip_toml(workspace: &str) -> String {
    format!(
        r#"[pipeline]
name = "flip"
description = "a pipeline whose workspace changes"
version = 1
workspace = "{workspace}"

[[stage]]
id = "implement"
kind = "work"
prompt = "implement.md"
timeout_minutes = 30
"#
    )
}

/// A queued ordinary retry whose pipeline now checks no branch out only
/// waits for its parent, though its last run stacked on it: no branch of it
/// is built on.
#[tokio::test]
async fn a_queued_retry_into_a_branchless_pipeline_only_waits() {
    let (h, _gh) = delivering().await;
    let parent = enqueue_after(&h, "Parent", &[]).await;
    h.dispatch().await;
    settle(&h, &parent, change).await;
    succeeded(&h, &parent).await;
    h.add_pipeline(FLIP, &flip_toml("worktree"));
    let mut plan = ModelPlan::default();
    let model = common::choice(common::MODEL, archon_core::model::Effort::Medium);
    plan.0.insert("implement".into(), vec![model]);
    let mut asked = common::enqueue_request(REPO_NAME, FLIP, "Child", plan);
    asked.depends_on = vec![parent.id.clone()];
    let Reply::Item(child) = h.cli(Request::Enqueue(asked)).await.expect("enqueue") else {
        panic!("enqueue replied no item");
    };
    h.dispatch().await;
    running(&h, &child).await;
    let shown = links(&h, &child.id).await;
    assert!(
        matches!(shown.as_slice(), [DependencyLink::Stacks { .. }]),
        "{shown:?}"
    );
    cancel(&h, &child).await;

    h.add_pipeline(FLIP, &flip_toml("scratch"));
    h.cli(retry(&child, false)).await.expect("retried");
    let waits = DependencyLink::Waits { item: parent.id };
    assert_eq!(links(&h, &child.id).await, vec![waits]);
}

/// A child's pull request is not merged over its pinned parent because the
/// operator's local base holds the parent's head: GitHub's base may not.
#[tokio::test]
async fn a_local_base_holding_the_parent_does_not_settle_a_pull_request_child() {
    let (h, _gh) = delivering().await;
    let (_parent, child) = stacked_child(&h).await;
    settle(&h, &child, change).await;
    succeeded(&h, &child).await;
    let base = git(&h.repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let mut row = h.ctx.store.lock().await.stack_parents(&child.id).unwrap()[0].clone();
    assert!(row.parent_run.is_some() && row.is_open(), "{row:?}");
    row.repository_base = Some(base.clone());
    h.ctx.store.lock().await.save_stack_parent(&row).unwrap();
    git(
        &h.repo,
        &["update-ref", &format!("refs/heads/{base}"), &row.parent_sha],
    );

    let reply = h
        .cli(crate::operator_merge::merge_item(&child, false))
        .await;
    let merge = crate::operator_merge::merge_of(reply);
    let MergeState::Refused { reason } = &merge.state else {
        panic!("the parent's pull request is not seen merged: {merge:?}");
    };
    assert!(reason.contains("not merged yet"), "{reason}");
    let rows = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert!(rows[0].is_open(), "{rows:?}");
}
