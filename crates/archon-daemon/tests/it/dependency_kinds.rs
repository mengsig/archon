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
use common::delivery::{FakeGh, add_origin, change, origin_of, record};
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
/// record, and stack rows that name no producing run or pull request.
async fn as_unrecorded(h: &Harness, child: &QueueItem) {
    let mut store = h.ctx.store.lock().await;
    store
        .kv_delete(&format!("stack_fork:{}", child.id))
        .unwrap();
    for mut row in store.stack_parents(&child.id).unwrap() {
        row.parent_run = None;
        row.pull_request = None;
        store.save_stack_parent(&row).unwrap();
    }
    assert_eq!(store.stack_fork(&child.id).unwrap(), None);
}

/// A stack recorded before forks kept their delivery still shows the pull
/// request its parent delivered after that parent is retried on its branch.
#[tokio::test]
async fn a_retried_parent_leaves_the_pull_request_an_unrecorded_stack_shows() {
    let (h, _gh) = delivering().await;
    let (parent, child) = stacked_child(&h).await;
    as_unrecorded(&h, &child).await;
    h.cli(retry(&parent, false)).await.expect("retried");
    h.dispatch().await;
    let rerun = newest_run(&h, &parent).await;
    let delivered = h.ctx.store.lock().await.run_pull_request(&rerun.id);
    assert!(delivered.unwrap().is_none(), "nothing delivered yet");

    let shown = links(&h, &child.id).await;
    let [DependencyLink::Stacks { pull_request, .. }] = shown.as_slice() else {
        panic!("still stacked on its parent: {shown:?}");
    };
    let number = pull_request.as_ref().map(|pr| pr.number);
    assert_eq!(number, Some(1), "the pull request it forked from");
}

/// A branch that forked from the base before forks were recorded keeps
/// stacking on nothing when retried, though its parent delivered since.
#[tokio::test]
async fn an_unrecorded_branch_that_stacked_on_nothing_keeps_to_it_on_retry() {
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
    running(&h, &child).await;
    let again = newest_run(&h, &child).await;
    assert_eq!(
        (&again.branch, &again.workspace),
        (&first.branch, &first.workspace)
    );
    let stacked = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert!(stacked.is_empty(), "{stacked:?}");
    assert!(
        !again.workspace.join("change.txt").exists(),
        "none merged in"
    );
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

/// A stack recorded before forks kept their delivery is held to its parent's
/// open pull request too: a retry on its branch that now ships locally is refused.
#[tokio::test]
async fn an_unrecorded_stack_on_an_open_pull_request_refuses_local_delivery_on_retry() {
    let (h, _gh) = delivering().await;
    let (_, child) = stacked_child(&h).await;
    let started = h.run(&child.id).await.id;
    as_unrecorded(&h, &child).await;
    cancel(&h, &child).await;
    ship_by(&h, ShipMode::Local).await;

    h.cli(retry(&child, false)).await.expect("retried");
    h.dispatch().await;
    let QueueState::Failed { error, .. } = h.state(&child.id).await else {
        panic!("refused: {:?}", h.state(&child.id).await);
    };
    assert!(error.contains("https://github.com/o/r/pull/1"), "{error}");
    assert_eq!(newest_run(&h, &child).await.id, started, "no run started");
}

/// A stack recorded before forks kept their delivery, whose parent's branch
/// last delivered locally, retries locally though an older pull request of
/// that branch is still open: the newest delivery is what the branch carries.
#[tokio::test]
async fn an_unrecorded_stack_on_a_newer_local_delivery_retries_locally() {
    let (h, _gh) = delivering().await;
    let (parent, child) = stacked_child(&h).await;
    as_unrecorded(&h, &child).await;
    cancel(&h, &child).await;
    ship_by(&h, ShipMode::Local).await;
    {
        let mut store = h.ctx.store.lock().await;
        let mut local = store.runs_for_item(&parent.id).unwrap().remove(0);
        local.id = archon_core::id::PipelineRunId::new();
        local.started_at = archon_core::now();
        local.shipped = true;
        local.state = archon_core::run::RunState::Succeeded {
            summary: "committed locally".into(),
        };
        store.insert_run(&local).unwrap();
        store
            .kv_set(&format!("run_ship:{}", local.id), "local")
            .unwrap();
    }

    h.cli(retry(&child, false)).await.expect("retried");
    h.dispatch().await;
    running(&h, &child).await;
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
    gh.merge_unseen(1, &h.run(&parent.id).await.branch);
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
}

/// A new local child of a parent whose pull request merged on GitHub is
/// refused while the local base lacks that merge: it would start without it.
#[tokio::test]
async fn a_local_child_of_a_merge_its_local_base_lacks_is_refused() {
    let (h, gh) = delivering().await;
    let parent = enqueue_after(&h, "Parent", &[]).await;
    h.dispatch().await;
    settle(&h, &parent, change).await;
    succeeded(&h, &parent).await;
    ship_by(&h, ShipMode::Local).await;
    gh.merge_unseen(1, &h.run(&parent.id).await.branch);

    let child = enqueue_after(&h, "Child", &[&parent]).await;
    h.dispatch().await;
    let QueueState::Failed { error, .. } = h.state(&child.id).await else {
        panic!("refused: {:?}", h.state(&child.id).await);
    };
    assert!(error.contains("does not hold it yet"), "{error}");
    assert!(error.contains("https://github.com/o/r/pull/1"), "{error}");
    let runs = h.ctx.store.lock().await.runs_for_item(&child.id).unwrap();
    assert!(runs.is_empty(), "no run started: {runs:?}");
}

/// A branch a start abandoned before its run began, left at a commit the
/// child's fork no longer makes, is forked anew from the parent it stacks on.
#[tokio::test]
async fn a_branch_an_abandoned_start_left_is_forked_anew() {
    let (h, _gh) = delivering().await;
    let parent = enqueue_after(&h, "Parent", &[]).await;
    let child = enqueue_after(&h, "Child", &[&parent]).await;
    let manager = archon_daemon::worktree::WorktreeManager::new(
        h.ctx.paths.worktrees.clone(),
        h.ctx.config.worktrees.branch_prefix.clone(),
    );
    let branch = manager.branch_name(&child.id, &child.title, 0);
    let stale = git(
        &h.repo,
        &[
            "commit-tree",
            "main^{tree}",
            "-p",
            "main",
            "-m",
            "Abandoned",
        ],
    );
    git(&h.repo, &["branch", &branch, &stale]);

    h.dispatch().await;
    settle(&h, &parent, change).await;
    succeeded(&h, &parent).await;
    running(&h, &child).await;
    let started = newest_run(&h, &child).await;
    assert_eq!(started.branch, branch, "the branch the start left");
    let parent_head = git(&h.repo, &["rev-parse", &h.run(&parent.id).await.branch]);
    let head = git(&started.workspace, &["rev-parse", "HEAD"]);
    assert_eq!(head, parent_head, "forked from the parent, not {stale}");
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
