//! Fresh bases and refreshes (ARCHITECTURE §13): a new branch forks from
//! `origin`'s base, `refresh_item` merges a moved base into the same branch
//! and pull request with its review read from the new merge base, and a
//! delivered pull request's checks that never started are told apart from
//! checks that failed (§8.7). A bare `origin` and a fake `gh`; nothing real.

use crate::common;

use std::path::{Path, PathBuf};

use archon_core::autonomy::{AutonomyPatch, ReviewLevel};
use archon_core::error::ArchonError;
use archon_core::id::RequestId;
use archon_core::notify::NotificationKind;
use archon_core::plan_origin::{Authority, PlanSource};
use archon_core::protocol::{ClientKind, EnqueueRequest, Reply, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::PipelineRun;
use archon_daemon::triggers::{self, TriggerEvent};
use archon_daemon::{executor, handlers};
use common::delivery::{FakeGh, add_origin, origin_of, pass_by, pushed, record, shipped_by};
use common::{Harness, REPO_NAME, REVIEW_MODEL, git};
use serde_json::{Value, json};

const PR_ONE: &str = "https://github.com/o/r/pull/1";

async fn delivering() -> (Harness, FakeGh) {
    let h = Harness::new().await;
    add_origin(&h);
    let gh = FakeGh::install(&h);
    (h, gh)
}

/// Enqueue a `direct` change whose review owes one reviewer.
async fn enqueue(h: &Harness, title: &str) -> QueueItem {
    enqueue_in(h, "direct", title, Some(ReviewLevel::Standard)).await
}

/// Enqueue a change into `pipeline` at `review`, or the pipeline's own level.
async fn enqueue_in(
    h: &Harness,
    pipeline: &str,
    title: &str,
    review: Option<ReviewLevel>,
) -> QueueItem {
    let request = EnqueueRequest {
        request_excerpt: None,
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some(pipeline.into()),
        title: title.into(),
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
    };
    match h.cli(Request::Enqueue(request)).await.expect("enqueue") {
        Reply::Item(item) => item,
        other => panic!("enqueue replied {other:?}"),
    }
}

/// Commit `file` as `content` on `origin`'s `main` from a clone of its own;
/// the harness repository's `main` stays where it was.
fn advance_origin(h: &Harness, file: &str, content: &str) -> String {
    let clone = h.dir.path().join(format!("upstream-{file}"));
    let origin = origin_of(h);
    git(
        h.dir.path(),
        &[
            "clone",
            "--quiet",
            origin.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    std::fs::write(clone.join(file), content).unwrap();
    git(&clone, &["add", file]);
    git(&clone, &["commit", "--quiet", "-m", "Upstream change"]);
    git(&clone, &["push", "--quiet", "origin", "HEAD:main"]);
    git(&clone, &["rev-parse", "HEAD"])
}

/// The running lead commits a change and passes it with one reviewer that
/// read it from `base` (or the whole change); the dispatcher then runs.
async fn settle_reviewed(h: &Harness, base: Option<&str>) {
    settle_judged(h, base, Value::Null).await;
}

/// [`settle_reviewed`], the lead proposing the `risk` level it names.
async fn settle_judged(h: &Harness, base: Option<&str>, risk: Value) {
    let lead = h.running().await.remove(0);
    let agent = lead.aether_agent.clone().unwrap();
    let reviewer = h.backend.delegate(&agent, REVIEW_MODEL);
    let mut extra = pass_by(std::slice::from_ref(&reviewer));
    if !risk.is_null() {
        extra["risk"] = risk;
    }
    let built = shipped_by(h, &lead, "Built; reviewed", extra).await;
    let head = match &built {
        archon_core::run::StageOutcome::Completed {
            structured: Some(record),
            ..
        } => record["commit"].clone(),
        other => panic!("a completed change: {other:?}"),
    };
    let mut verdict = json!({"verdict": "pass", "head": head, "findings": []});
    if let Some(base) = base {
        verdict["base"] = json!(base);
    }
    h.backend.complete_delegated(&reviewer, verdict);
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;
}

/// The running lead hands in the branch as its merge left it, naming no
/// reviewer; the dispatcher then runs.
async fn settle_merged(h: &Harness) {
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let built = archon_core::run::StageOutcome::Completed {
        summary: "Merged the base".into(),
        structured: Some(record(&workspace)),
    };
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;
}

/// Run `act` in a worktree of `branch` made for it, then remove that worktree.
fn on_branch(h: &Harness, branch: &str, act: impl FnOnce(&Path)) {
    let tree = h.dir.path().join("by-hand");
    let path = tree.to_str().unwrap();
    git(&h.repo, &["worktree", "add", "--quiet", path, branch]);
    act(&tree);
    git(&h.repo, &["worktree", "remove", path]);
}

async fn shipped(h: &Harness, title: &str) -> (QueueItem, PipelineRun) {
    let item = enqueue(h, title).await;
    h.dispatch().await;
    settle_reviewed(h, None).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let run = h.run(&item.id).await;
    (item, run)
}

async fn refresh(h: &Harness, item: &QueueItem) -> Result<QueueItem, ArchonError> {
    let request = Request::RefreshItem {
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        stage_timeouts: Default::default(),
    };
    match h.orchestrator(request).await? {
        Reply::Item(item) => Ok(item),
        other => panic!("refresh replied {other:?}"),
    }
}

/// What a refresh agent does: merge `sha`, resolving the conflict on `file`.
fn merge_by_hand(tree: &Path, sha: &str, file: &str, content: &str) {
    let merging = std::process::Command::new("git")
        .arg("-C")
        .arg(tree)
        .args([
            "-c",
            "user.name=Archon Test",
            "-c",
            "user.email=test@archon.invalid",
        ])
        .args(["merge", "--quiet", sha])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        !merging.status.success(),
        "the base conflicts with the change"
    );
    std::fs::write(tree.join(file), content).unwrap();
    git(tree, &["add", file]);
    git(tree, &["commit", "--quiet", "--no-edit"]);
}

/// A new branch forks from what GitHub's base holds, fetched through the
/// shadow, and the operator's clean checkout of `main`, behind it, is
/// fast-forwarded to it (#341) with nothing to tell.
#[tokio::test]
async fn a_new_branch_forks_from_origin_s_base_and_fast_forwards_the_clean_local_one() {
    let (h, _gh) = delivering().await;
    let upstream = advance_origin(&h, "upstream.txt", "merged on GitHub\n");
    let item = enqueue(&h, "on a fresh base").await;
    h.dispatch().await;
    let run = h.run(&item.id).await;
    assert_eq!(git(&run.workspace, &["rev-parse", "HEAD"]), upstream);
    assert!(run.workspace.join("upstream.txt").exists());
    assert_eq!(
        git(&h.repo, &["rev-parse", "main"]),
        upstream,
        "fast-forwarded"
    );
    assert_eq!(git(&h.repo, &["rev-parse", "HEAD"]), upstream);
    assert!(h.repo.join("upstream.txt").exists(), "the checkout follows");
    let tracked = ["status", "--porcelain", "--untracked-files=no"];
    assert_eq!(git(&h.repo, &tracked), "", "nothing left changed");
    assert_eq!(git(&h.repo, &["branch", "--show-current"]), "main");
    assert_eq!(git(&h.repo, &["rev-parse", "origin/main"]), upstream);
    assert!(h.notices(NotificationKind::Decision).await.is_empty());
}

/// A fetch that fails forks from the local base, and the item's feed says so.
#[tokio::test]
async fn a_base_that_cannot_be_fetched_forks_from_the_local_one_with_a_warning() {
    let h = Harness::new().await;
    FakeGh::install(&h);
    let gone: PathBuf = h.dir.path().join("gone.git");
    git(
        &h.repo,
        &["remote", "add", "origin", gone.to_str().unwrap()],
    );
    let local = git(&h.repo, &["rev-parse", "main"]);
    let item = enqueue(&h, "offline").await;
    h.dispatch().await;
    let run = h.run(&item.id).await;
    assert_eq!(git(&run.workspace, &["rev-parse", "HEAD"]), local);
    let said = h.notices(NotificationKind::Decision).await;
    let warned =
        |n: &&String| n.contains("Could not fetch `origin/main`") && n.contains(item.id.as_str());
    assert_eq!(said.iter().filter(warned).count(), 1, "{said:?}");
}

pub(crate) fn retry(item: &QueueItem, fresh: bool) -> Request {
    Request::RetryItem {
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        fresh,
        brief_append: None,
        stage_timeouts: Default::default(),
    }
}

/// The running stage gives up; the dispatcher then runs.
async fn give_up(h: &Harness) {
    let gave_up = |_: &archon_core::run::StageRun| archon_core::run::StageOutcome::Failed {
        error: "gave up".into(),
        infra: false,
    };
    assert_eq!(h.settle_running(gave_up).await.len(), 1, "one stage ran");
    h.dispatch().await;
}

/// A finished refresh retried after its owner was retried fresh works on a
/// branch the owner left: what Archon records of the owner's stack is its new
/// branch's, so the refresh is refused at its start and neither branch moves.
#[tokio::test]
async fn a_refresh_retried_after_its_owner_s_fresh_retry_is_refused() {
    let (h, _gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    advance_origin(&h, "upstream.txt", "merged on GitHub\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    assert_eq!(h.run(&fix.id).await.branch, run.branch, "the same branch");
    give_up(&h).await;
    let state = h.state(&fix.id).await;
    assert!(matches!(state, QueueState::Failed { .. }), "{state:?}");

    h.cli(retry(&owner, true)).await.expect("retried fresh");
    h.dispatch().await;
    let runs = h.ctx.store.lock().await.runs_for_item(&owner.id).unwrap();
    let newer = runs.last().expect("the owner ran again").clone();
    assert_ne!(newer.branch, run.branch, "a fresh retry forks a new branch");
    give_up(&h).await;
    let left = git(&h.repo, &["rev-parse", &run.branch]);
    let now = git(&h.repo, &["rev-parse", &newer.branch]);
    let spawned = h.backend.requests().len();

    h.cli(retry(&fix, false)).await.expect("a finished fix");
    h.dispatch().await;
    let QueueState::Failed { error, .. } = h.state(&fix.id).await else {
        panic!("the refresh of a branch its owner left was not refused");
    };
    let works_on = format!("works on `{}`", newer.branch);
    assert!(error.contains(&works_on), "{error}");
    let recover = format!("archon queue refresh {}", owner.id);
    assert!(error.contains(&recover), "names the recovery: {error}");
    let runs = h.ctx.store.lock().await.runs_for_item(&fix.id).unwrap();
    assert_eq!(runs.len(), 1, "no second run of the refresh: {runs:?}");
    assert_eq!(h.backend.requests().len(), spawned, "no agent was started");
    assert_eq!(git(&h.repo, &["rev-parse", &run.branch]), left);
    assert_eq!(git(&h.repo, &["rev-parse", &newer.branch]), now);
}

/// A fresh retry leaves the owner's branch when it is accepted, before a run
/// starts on the new one: cancelled while it waits, the owner's next start
/// still takes the new branch, so a refresh of the old one is refused.
#[tokio::test]
async fn a_refresh_retried_after_a_fresh_retry_that_never_started_is_refused() {
    let (h, _gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    advance_origin(&h, "upstream.txt", "merged on GitHub\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    give_up(&h).await;

    h.cli(retry(&owner, true)).await.expect("retried fresh");
    let cancel = Request::CancelItem {
        item: owner.id.clone(),
        reason: None,
    };
    h.cli(cancel).await.expect("cancelled before it started");
    let runs = h.ctx.store.lock().await.runs_for_item(&owner.id).unwrap();
    let newest = runs.last().expect("the owner's delivery");
    assert_eq!(newest.branch, run.branch, "no run on the new branch");
    let left = git(&h.repo, &["rev-parse", &run.branch]);
    let spawned = h.backend.requests().len();

    h.cli(retry(&fix, false)).await.expect("a finished fix");
    h.dispatch().await;
    let QueueState::Failed { error, .. } = h.state(&fix.id).await else {
        panic!("the refresh of a branch its owner left was not refused");
    };
    let works_on = format!("works on `{}-fresh1`", run.branch);
    assert!(error.contains(&works_on), "{error}");
    let recover = format!("archon queue retry {}", owner.id);
    assert!(error.contains(&recover), "names the recovery: {error}");
    let runs = h.ctx.store.lock().await.runs_for_item(&fix.id).unwrap();
    assert_eq!(runs.len(), 1, "no second run of the refresh: {runs:?}");
    assert_eq!(h.backend.requests().len(), spawned, "no agent was started");
    assert_eq!(git(&h.repo, &["rev-parse", &run.branch]), left);
}

async fn finish_branchless_retry(h: &Harness, owner: &QueueItem) {
    use archon_core::run::RunState;

    h.cli(retry(owner, false)).await.expect("owner requeued");
    let mut store = h.ctx.store.lock().await;
    let now = archon_core::now();
    store
        .transition_item(&owner.id, QueueState::Dispatching, now)
        .unwrap();
    let mut run = PipelineRun {
        id: archon_core::id::PipelineRunId::new(),
        item: owner.id.clone(),
        pipeline: owner.pipeline.clone(),
        state: RunState::Running {
            stage_id: "implement".into(),
            attempt: 1,
        },
        started_at: now,
        finished_at: None,
        branch: String::new(),
        workspace: h.ctx.paths.scratch.join(owner.id.as_str()),
        shipped: false,
        team_root: None,
        aether_run: None,
        cost_usd: 0.0,
    };
    store.insert_run(&run).unwrap();
    let running = QueueState::Running {
        run: run.id.clone(),
    };
    store.transition_item(&owner.id, running, now).unwrap();
    let summary = "scratch work complete".to_owned();
    run.finish(
        RunState::Succeeded {
            summary: summary.clone(),
        },
        now,
    )
    .unwrap();
    let done = QueueState::Succeeded {
        run: run.id.clone(),
        summary,
    };
    store.finish_run(&run, done.clone(), now).unwrap();
    assert_eq!(store.item(&owner.id).unwrap().state, done);
    let runs = store.runs_for_item(&owner.id).unwrap();
    assert_eq!(
        runs.last(),
        Some(&run),
        "the newest owner run is branchless"
    );
}

/// An owner whose newest run had no branch, as one of a scratch pipeline has
/// none, left no branch: the refresh of its worktree branch starts as before.
#[tokio::test]
async fn a_refresh_starts_though_its_owner_s_newest_run_had_no_branch() {
    let (h, _gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    advance_origin(&h, "upstream.txt", "merged on GitHub\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    give_up(&h).await;
    finish_branchless_retry(&h, &owner).await;
    let spawned = h.backend.requests().len();

    h.cli(retry(&fix, false)).await.expect("a finished fix");
    h.dispatch().await;
    let state = h.state(&fix.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    let runs = h.ctx.store.lock().await.runs_for_item(&fix.id).unwrap();
    assert_eq!(runs.len(), 2, "the refresh ran again: {runs:?}");
    assert_eq!(runs[1].branch, run.branch, "on its owner's branch");
    assert!(h.backend.requests().len() > spawned, "its agent started");
}

/// A refresh merges the moved base into the same branch, its conflict
/// resolved by its agent; a review read only from the new base covers it,
/// and it ships into the pull request the branch already has.
#[tokio::test]
async fn a_refresh_merges_the_new_base_into_the_same_branch_and_pull_request() {
    let (h, gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    let local = git(&h.repo, &["rev-parse", "main"]);
    let upstream = advance_origin(&h, "change.txt", "upstream wording\n");

    let fix = refresh(&h, &owner).await.expect("queued");
    assert_eq!(fix.title, format!("Refresh {} onto main", owner.id));
    assert!(
        fix.brief.contains(&format!("git merge {upstream}")),
        "{}",
        fix.brief
    );
    assert!(
        fix.brief.contains("read-only context") && fix.brief.ends_with("> brief\n"),
        "the owner's brief is quoted, not asked for: {}",
        fix.brief
    );
    assert_eq!(
        fix.autonomy.review,
        ReviewLevel::Standard,
        "a code conflict"
    );
    assert!(fix.brief.contains("merge resolution only"), "{}", fix.brief);
    assert_eq!(
        refresh(&h, &owner).await.unwrap().id,
        fix.id,
        "asked twice, queued once"
    );
    assert_eq!(
        git(&h.repo, &["rev-parse", "main"]),
        local,
        "the operator's main stays"
    );

    h.dispatch().await;
    let fixing = h.run(&fix.id).await;
    assert_eq!(fixing.branch, run.branch, "the same branch");
    let before = git(&fixing.workspace, &["rev-parse", "HEAD"]);
    merge_by_hand(
        &fixing.workspace,
        &upstream,
        "change.txt",
        "both wordings\n",
    );
    assert_eq!(git(&fixing.workspace, &["rev-parse", "HEAD^1"]), before);
    settle_reviewed(&h, Some(&before)).await;

    let state = h.state(&fix.id).await;
    assert!(
        matches!(state, QueueState::Succeeded { .. }),
        "one read of the resolution from the merge's first parent: {state:?}"
    );
    let head = git(&h.repo, &["rev-parse", &run.branch]);
    git(&h.repo, &["merge-base", "--is-ancestor", &upstream, &head]);
    assert_eq!(pushed(&origin_of(&h), &run.branch), Some(head.clone()));
    assert_eq!(
        gh.count("pr create"),
        1,
        "never a second pull request: {:?}",
        gh.calls()
    );
    let summary = match state {
        QueueState::Succeeded { summary, .. } => summary,
        _ => unreachable!(),
    };
    assert!(
        summary.ends_with(&format!("SHIPPED: {PR_ONE} (commit {head})")),
        "{summary}"
    );
    let again = refresh(&h, &owner).await.unwrap_err().to_string();
    assert!(again.contains("nothing to refresh"), "{again}");
}

fn green_checks() -> Value {
    json!([{"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "SUCCESS"}])
}

/// The merge `archon merge` of `owner` asks for and its outcome.
async fn merge_owner(h: &Harness, owner: &QueueItem) -> archon_core::merge::MergeRequest {
    let merge = Request::MergeItem {
        item: owner.id.clone(),
        ignore_checks: false,
        chat: false,
    };
    match h.cli(merge).await {
        Ok(Reply::Merge(merge)) => *merge,
        other => panic!("a merge request: {other:?}"),
    }
}

/// A sibling's change to `change.txt` lands on GitHub's base after `owner`
/// shipped, so its pull request conflicts and its merge is refused naming
/// `refresh_item`; the reviewed refresh then resolves the conflict into the
/// same pull request. Returns the owner, the refresh and the refreshed head.
async fn refreshed_over_a_sibling(h: &Harness, gh: &FakeGh) -> (QueueItem, QueueItem, String) {
    use archon_core::merge::MergeState;
    let (owner, run) = shipped(h, "the change").await;
    let stale = git(&h.repo, &["rev-parse", &run.branch]);
    let sibling = advance_origin(h, "change.txt", "the sibling's wording\n");
    gh.show(&stale, "CONFLICTING", green_checks());
    let refused = merge_owner(h, &owner).await;
    let MergeState::Refused { reason } = &refused.state else {
        panic!("refused: {refused:?}")
    };
    assert!(
        reason.contains("`refresh_item`") && reason.contains("stale branch"),
        "{reason}"
    );
    assert!(!gh.merged(), "nothing merged while it conflicts");

    let fix = refresh(h, &owner).await.expect("queued");
    h.dispatch().await;
    let fixing = h.run(&fix.id).await;
    assert_eq!(fixing.branch, run.branch, "the same branch");
    let before = git(&fixing.workspace, &["rev-parse", "HEAD"]);
    merge_by_hand(&fixing.workspace, &sibling, "change.txt", "both wordings\n");
    settle_reviewed(h, Some(&before)).await;
    let state = h.state(&fix.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let head = git(&h.repo, &["rev-parse", &run.branch]);
    git(&h.repo, &["merge-base", "--is-ancestor", &sibling, &head]);
    assert_eq!(gh.count("pr create"), 1, "the same pull request");
    gh.show(&head, "MERGEABLE", green_checks());
    (owner, fix, head)
}

/// Sibling items of a backlog edit the same file: once the later one's
/// reviewed refresh resolves the conflict, its pull request merges at the
/// refreshed head, not refused as moved since its own review.
#[tokio::test]
async fn a_pull_request_a_sibling_conflicts_with_merges_once_refreshed() {
    use archon_core::merge::MergeState;
    let (h, gh) = delivering().await;
    let (owner, _, head) = refreshed_over_a_sibling(&h, &gh).await;
    let landed = merge_owner(&h, &owner).await;
    assert!(
        matches!(landed.state, MergeState::Merged { .. }),
        "{landed:?}"
    );
    assert_eq!(landed.head, head, "the refreshed head, not the stale one");
    assert!(gh.merged());
}

/// A refresh's head stands for the owner's review only when archond verified
/// a review of that very commit: its review setting alone proves nothing.
#[tokio::test]
async fn a_refreshed_head_no_verified_review_passed_is_not_merged() {
    use archon_core::merge::MergeState;
    let (h, gh) = delivering().await;
    let (owner, fix, head) = refreshed_over_a_sibling(&h, &gh).await;
    let fixing = h.run(&fix.id).await;
    let key = format!("run_review:{}", fixing.id);
    let mut store = h.ctx.store.lock().await;
    assert!(
        store.run_review(&fixing.id).unwrap().is_some(),
        "archond verified it"
    );
    store.kv_delete(&key).unwrap();
    drop(store);

    let refused = merge_owner(&h, &owner).await;
    let MergeState::Refused { reason } = &refused.state else {
        panic!("refused: {refused:?}")
    };
    assert_ne!(
        refused.head, head,
        "held to the owner's own review: {refused:?}"
    );
    assert!(reason.contains("does not carry over"), "{reason}");
    assert!(!gh.merged(), "nothing unreviewed merged");
}

/// After [`refreshed_over_a_sibling`], a second refresh merges a base change
/// to another file cleanly, owing no reviewer. Returns the owner, the first
/// refresh, its head and the second refresh's head.
async fn refreshed_twice(h: &Harness, gh: &FakeGh) -> (QueueItem, QueueItem, String, String) {
    let (owner, first, resolved) = refreshed_over_a_sibling(h, gh).await;
    let upstream = advance_origin(h, "other.txt", "elsewhere\n");
    let second = refresh(h, &owner).await.expect("queued");
    assert_eq!(second.autonomy.review, ReviewLevel::None, "a clean merge");
    h.dispatch().await;
    let fixing = h.run(&second.id).await;
    git(
        &fixing.workspace,
        &["merge", "--quiet", "--no-edit", &upstream],
    );
    settle_merged(h).await;
    let state = h.state(&second.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let head = git(&h.repo, &["rev-parse", &fixing.branch]);
    assert_eq!(git(&h.repo, &["rev-parse", &format!("{head}^1")]), resolved);
    gh.show(&head, "MERGEABLE", green_checks());
    let pr = json!({"url": PR_ONE, "baseRefName": "main", "baseRefOid": upstream});
    gh.headed(1, &pr);
    (owner, first, resolved, head)
}

/// A clean refresh after the verified one merges too: the verified refresh's
/// head stands for the review, and the review carries over the clean merge.
#[tokio::test]
async fn a_clean_refresh_after_a_verified_one_merges_with_the_review_carried() {
    use archon_core::merge::MergeState;
    let (h, gh) = delivering().await;
    let (owner, _, resolved, head) = refreshed_twice(&h, &gh).await;
    let landed = merge_owner(&h, &owner).await;
    assert!(
        matches!(landed.state, MergeState::Merged { .. }),
        "{landed:?}"
    );
    assert_eq!(landed.head, head, "the pull request's head");
    let carried = landed
        .carried
        .as_ref()
        .expect("carried over the clean merge");
    assert_eq!(carried.reviewed, resolved, "from the verified refresh");
}

/// One unproven delivery breaks the chain: no later fix's head stands for
/// the review, so the resolution it held is never merged unreviewed.
#[tokio::test]
async fn an_unproven_refresh_before_a_clean_one_is_not_merged() {
    use archon_core::merge::MergeState;
    let (h, gh) = delivering().await;
    let (owner, first, resolved, head) = refreshed_twice(&h, &gh).await;
    let run = h.run(&first.id).await;
    h.ctx
        .store
        .lock()
        .await
        .kv_delete(&format!("run_review:{}", run.id))
        .unwrap();

    let refused = merge_owner(&h, &owner).await;
    let MergeState::Refused { reason } = &refused.state else {
        panic!("refused: {refused:?}")
    };
    assert!(
        refused.head != resolved && refused.head != head,
        "held to the owner's own review: {refused:?}"
    );
    assert!(reason.contains("does not carry over"), "{reason}");
    assert!(!gh.merged(), "nothing unreviewed merged");
}

/// A `ship = local` repository under `grant_merge`: a sibling's change to
/// `change.txt` lands on `main`, and a reviewed refresh resolves it on the
/// owner's branch. Returns the owner, the refresh and the refreshed head.
async fn refreshed_locally_over_a_sibling(h: &Harness) -> (QueueItem, QueueItem, String) {
    use archon_core::protocol::RepoPatch;
    use archon_core::repo::ShipMode;
    let patch = RepoPatch {
        ship: Some(ShipMode::Local),
        grant_merge: Some(true),
        ..RepoPatch::default()
    };
    let update = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch,
    };
    h.cli(update).await.expect("ship = local, grant_merge");
    let (owner, run) = shipped(h, "the change").await;
    std::fs::write(h.repo.join("change.txt"), "the sibling's wording\n").unwrap();
    git(&h.repo, &["add", "change.txt"]);
    git(&h.repo, &["commit", "--quiet", "-m", "A sibling lands"]);
    let moved = git(&h.repo, &["rev-parse", "main"]);

    let fix = refresh(h, &owner).await.expect("queued");
    assert_eq!(
        fix.autonomy.review,
        ReviewLevel::Standard,
        "a code conflict"
    );
    h.dispatch().await;
    let fixing = h.run(&fix.id).await;
    assert_eq!(fixing.branch, run.branch, "the same branch");
    let before = git(&fixing.workspace, &["rev-parse", "HEAD"]);
    merge_by_hand(&fixing.workspace, &moved, "change.txt", "both wordings\n");
    settle_reviewed(h, Some(&before)).await;
    let state = h.state(&fix.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    (owner, fix, git(&h.repo, &["rev-parse", &run.branch]))
}

fn request_merge(owner: &QueueItem) -> Request {
    Request::RequestMerge {
        item: owner.id.clone(),
        reason: Some("the operator said: merge it".into()),
    }
}

/// Under `grant_merge` a verified refresh's head lands with no question.
#[tokio::test]
async fn a_granted_local_merge_lands_a_verified_refresh_at_once() {
    use archon_core::merge::MergeState;
    let h = Harness::new().await;
    let (owner, _, head) = refreshed_locally_over_a_sibling(&h).await;
    let Ok(Reply::Merge(merge)) = h.orchestrator(request_merge(&owner)).await else {
        panic!("a merge request")
    };
    assert!(
        matches!(merge.state, MergeState::Merged { .. }),
        "{merge:?}"
    );
    assert_eq!(merge.head, head, "the refreshed head");
    assert_eq!(git(&h.repo, &["rev-parse", "main"]), head);
}

/// A refresh no verified review passed is no reviewed head: the grant does
/// not cover it, so the operator is asked and nothing lands meanwhile.
#[tokio::test]
async fn a_granted_local_merge_of_an_unproven_refresh_asks_the_operator() {
    use archon_core::merge::MergeState;
    let h = Harness::new().await;
    let (owner, fix, head) = refreshed_locally_over_a_sibling(&h).await;
    let run = h.run(&fix.id).await;
    h.ctx
        .store
        .lock()
        .await
        .kv_delete(&format!("run_review:{}", run.id))
        .unwrap();
    let main = git(&h.repo, &["rev-parse", "main"]);

    let Ok(Reply::Merge(merge)) = h.orchestrator(request_merge(&owner)).await else {
        panic!("a merge request")
    };
    assert_eq!(merge.state, MergeState::AwaitingOperator, "{merge:?}");
    assert_eq!(merge.head, head, "the branch's head, put to the operator");
    assert_eq!(git(&h.repo, &["rev-parse", "main"]), main, "nothing landed");
}

#[tokio::test]
async fn evidence_attributes_refresh_usage_to_the_refresh_stage() {
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "the change").await;
    let upstream = advance_origin(&h, "change.txt", "upstream wording\n");
    let fix = refresh(&h, &owner).await.unwrap();
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let run = h.run(&fix.id).await;
    assert_eq!(stage.run, run.id);
    let charge = archon_queue::store::SpendRow {
        agent: stage.aether_agent.clone().unwrap(),
        item: Some(fix.id.clone()),
        cost_usd: 1.5,
        cost_basis: archon_core::cost::CostBasis::ProviderReported,
        cost_complete: Some(true),
        estimated_cost_usd: 0.0,
        input_tokens: 1,
        output_tokens: 1,
        at: archon_core::now(),
    };
    h.ctx.store.lock().await.record_spend(&charge).unwrap();

    let first_parent = git(&run.workspace, &["rev-parse", "HEAD"]);
    merge_by_hand(&run.workspace, &upstream, "change.txt", "both wordings\n");
    settle_reviewed(&h, Some(&first_parent)).await;
    let day = stage.started_at.with_timezone(&chrono::Local).date_naive();
    let range = archon_core::cost::DayRange {
        since: day,
        until: day,
    };
    let query = archon_core::model_evidence::ModelEvidenceQuery {
        stage: Some(stage.stage_id.clone()),
        ..Default::default()
    };
    let store = h.ctx.store.lock().await;
    let report = store
        .model_evidence(&query, &range, false, |_, _| Ok(false))
        .unwrap();
    assert!(report.rows.iter().any(|row| row.p90_cost_usd == Some(1.5)));
    assert_eq!(store.spend_for_item(&owner.id, false).unwrap(), 0.0);
    assert!(store.unlinked_spend().unwrap().is_empty());
}

/// A refresh's prompts hand reviewers the base commit it merges, never the
/// old fork, whose diff would hold every upstream commit the merge brings in.
#[tokio::test]
async fn a_refresh_reviews_from_the_base_it_merges_not_the_old_fork() {
    let (h, _gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    let old_fork = git(&h.repo, &["merge-base", &run.branch, "origin/main"]);
    let upstream = advance_origin(&h, "upstream.txt", "upstream\n");
    let fix = refresh(&h, &owner).await.expect("queued");

    h.dispatch().await;
    let mut requests = h.backend.requests();
    requests.retain(|request| request.labels["archon.item"] == fix.id.as_str());
    let prompt = &requests[0].objective;
    assert!(
        prompt.contains(&format!("the base (`{upstream}`) and head commits")),
        "{prompt}"
    );
    assert!(!prompt.contains(&old_fork), "{prompt}");
}

/// A refresh judges the whole change again: its level replaces the label
/// the pull request had, lower or higher.
#[tokio::test]
async fn a_refresh_relabels_the_pull_request_by_its_own_call() {
    let (h, gh) = delivering().await;
    let owner = enqueue(&h, "the change").await;
    h.dispatch().await;
    settle_judged(&h, None, json!({"level": "low", "why": "A wording fix."})).await;
    assert_eq!(gh.pr_labels(1).0, ["risk: low"]);
    let upstream = advance_origin(&h, "change.txt", "upstream wording\n");

    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    let fixing = h.run(&fix.id).await;
    merge_by_hand(
        &fixing.workspace,
        &upstream,
        "change.txt",
        "both wordings\n",
    );
    let medium = json!({"level": "medium", "why": "The merge changes what it prints."});
    settle_judged(&h, Some(&upstream), medium).await;

    let state = h.state(&fix.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let (labels, body) = gh.pr_labels(1);
    assert_eq!(labels, ["risk: medium"], "{:?}", gh.calls());
    assert!(
        gh.calls()
            .iter()
            .any(|c| c.ends_with("--add-label risk: medium --remove-label risk: low"))
    );
    assert!(
        body.starts_with("<!-- archon-summary -->\nRisk level: medium\n"),
        "{body}"
    );
    assert!(
        body.contains("<!-- archon-risk -->\n## Risk: medium\n"),
        "{body}"
    );
    for marker in [
        "<!-- archon-summary -->",
        "<!-- archon-evidence -->",
        "<!-- archon-risk -->",
    ] {
        assert_eq!(body.matches(marker).count(), 1, "{marker} replaced: {body}");
    }
    let none = "No before/after evidence: `implement` gave no `evidence`.";
    assert_eq!(body.matches(none).count(), 1, "{body}");
    let stored = h.ctx.store.lock().await.item(&fix.id).unwrap().risk;
    assert_eq!(stored, Some(archon_core::risk::RiskLevel::Medium));
}

/// A refresh whose agent did not merge the base delivers nothing.
#[tokio::test]
async fn a_refresh_that_did_not_merge_the_base_pushes_nothing() {
    let (h, _gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    let delivered = pushed(&origin_of(&h), &run.branch);
    let upstream = advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    settle_merged(&h).await;
    let error = match h.state(&fix.id).await {
        QueueState::Failed { error, .. } => error,
        other => panic!("the refresh fails: {other:?}"),
    };
    assert!(
        error.contains(&format!("has not merged `main` at {upstream}")),
        "{error}"
    );
    assert_eq!(
        pushed(&origin_of(&h), &run.branch),
        delivered,
        "nothing pushed"
    );
}

/// In `local` mode too, a refresh that did not merge the local base is refused.
#[tokio::test]
async fn a_local_refresh_that_did_not_merge_the_base_fails() {
    use archon_core::protocol::RepoPatch;
    use archon_core::repo::ShipMode;
    let h = Harness::new().await;
    let local = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch: RepoPatch {
            ship: Some(ShipMode::Local),
            ..RepoPatch::default()
        },
    };
    h.cli(local).await.unwrap();
    let (owner, _) = shipped(&h, "the change").await;
    std::fs::write(h.repo.join("upstream.txt"), "elsewhere\n").unwrap();
    git(&h.repo, &["add", "upstream.txt"]);
    git(&h.repo, &["commit", "--quiet", "-m", "Local base moves"]);
    let moved = git(&h.repo, &["rev-parse", "main"]);
    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    settle_merged(&h).await;
    let error = match h.state(&fix.id).await {
        QueueState::Failed { error, .. } => error,
        other => panic!("the refresh fails: {other:?}"),
    };
    assert!(
        error.contains(&format!("has not merged `main` at {moved}")),
        "{error}"
    );
}

/// A reviewed local item whose base moved merges with no retry once its
/// refresh, a clean merge its owner's review covers, brought the branch up to date.
#[tokio::test]
async fn a_refreshed_local_branch_merges_at_the_refresh_s_reviewed_head() {
    use archon_core::merge::MergeState;
    use archon_core::protocol::RepoPatch;
    use archon_core::repo::ShipMode;
    let h = Harness::new().await;
    let local = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch: RepoPatch {
            ship: Some(ShipMode::Local),
            ..RepoPatch::default()
        },
    };
    h.cli(local).await.unwrap();
    let (owner, run) = shipped(&h, "the change").await;
    std::fs::write(h.repo.join("upstream.txt"), "elsewhere\n").unwrap();
    git(&h.repo, &["add", "upstream.txt"]);
    git(&h.repo, &["commit", "--quiet", "-m", "Local base moves"]);
    let moved = git(&h.repo, &["rev-parse", "main"]);

    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    let fixing = h.run(&fix.id).await;
    assert_eq!(fixing.branch, run.branch, "the same branch");
    git(
        &fixing.workspace,
        &["merge", "--quiet", "--no-edit", &moved],
    );
    assert_eq!(fix.autonomy.review, ReviewLevel::None, "a clean merge");
    settle_merged(&h).await;
    let state = h.state(&fix.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let head = git(&h.repo, &["rev-parse", &run.branch]);

    let merge = Request::MergeItem {
        item: owner.id.clone(),
        ignore_checks: false,
        chat: false,
    };
    let merge = match h.cli(merge).await.expect("merge") {
        Reply::Merge(merge) => *merge,
        other => panic!("a merge request: {other:?}"),
    };
    assert!(
        matches!(merge.state, MergeState::Merged { .. }),
        "{merge:?}"
    );
    assert_eq!(merge.head, head, "the refreshed head, not the stale one");
    assert_eq!(git(&h.repo, &["rev-parse", "main"]), head);
    git(&h.repo, &["merge-base", "--is-ancestor", &moved, &head]);
}

/// Only a finished item with a branch of its own is refreshed.
#[tokio::test]
async fn a_refresh_is_refused_for_work_that_is_not_finished_or_is_a_refresh() {
    let (h, _gh) = delivering().await;
    let running = enqueue(&h, "still running").await;
    h.dispatch().await;
    let refused = refresh(&h, &running).await.unwrap_err().to_string();
    assert!(
        refused.contains("only a finished item is refreshed"),
        "{refused}"
    );
    settle_reviewed(&h, None).await;
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &running).await.expect("finished now");
    let nested = refresh(&h, &fix).await.unwrap_err().to_string();
    assert!(nested.contains("refresh that item instead"), "{nested}");
}

/// A refresh's lead whose engine died past waking is replaced by a fresh
/// agent, which archives it; the owner's completed agents stay in view.
#[tokio::test]
async fn a_refresh_archives_the_lead_its_cold_retry_replaced() {
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "the change").await;
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    assert_eq!(lead.run, h.run(&fix.id).await.id, "the refresh runs");
    let agent = lead.aether_agent.clone().expect("spawned");
    let died = || archon_core::run::StageOutcome::Failed {
        error: "engine died".into(),
        infra: true,
    };
    for _ in 0..2 {
        h.backend.fail_agent(&agent);
        h.settle_running(|_| died()).await;
        h.dispatch().await;
    }
    let cold = h.running().await.remove(0);
    assert_ne!(cold.aether_agent.as_ref(), Some(&agent), "a fresh agent");
    h.archive().await;
    assert_eq!(h.backend.archived(), [agent]);
}

/// The pull request a run delivered to ended and its branch carries a newer
/// one: that one is not the run's, so nothing is refreshed.
#[tokio::test]
async fn a_refresh_is_refused_once_the_run_s_own_pull_request_ended() {
    let (h, gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    gh.open(&run.branch, "main");
    let refused = refresh(&h, &owner).await.unwrap_err().to_string();
    assert!(
        refused.contains("was delivered to is not open"),
        "{refused}"
    );
    assert_eq!(gh.count("pr create"), 1, "{:?}", gh.calls());
}

/// Move the watch of `run`'s checks to `minutes` after its delivery, due now.
async fn age_watch(h: &Harness, run: &PipelineRun, minutes: i64) {
    let key = format!("ship_checks:{}", run.id);
    let mut watch: Value = serde_json::from_str(&h.kv(&key).await.expect("watched")).unwrap();
    let delivered = archon_core::now() - chrono::Duration::minutes(minutes);
    watch["delivered_at"] = json!(delivered);
    watch["next_at"] = json!("2000-01-01T00:00:00Z");
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &watch.to_string())
        .unwrap();
}

fn job(name: &str, bucket: &str, started: &str, id: u64) -> Value {
    json!({"name": name, "bucket": bucket, "startedAt": started,
        "link": format!("https://github.com/o/r/actions/runs/1/job/{id}")})
}

async fn pr_checks_news(h: &Harness) -> Vec<(String, String)> {
    let held = triggers::held(&h.ctx).await.unwrap();
    held.into_iter()
        .filter_map(|event| match event {
            TriggerEvent::PrChecks { state, detail, .. } => Some((state, detail)),
            _ => None,
        })
        .collect()
}

/// Checks GitHub never started for billing, as GitHub reports them.
fn billing_refusal(gh: &FakeGh) -> &'static str {
    let started = "2026-10-15T09:20:44Z";
    gh.set_checks(&json!([
        job("lint", "fail", started, 11),
        job("test", "fail", started, 12)
    ]));
    let why = "The job was not started because recent account payments have failed";
    gh.set_annotations(&json!([{"message": why, "annotation_level": "failure"}]));
    why
}

/// Move the quiet `not_started` line of `run`'s watch `minutes` into the past.
async fn age_not_started(h: &Harness, run: &PipelineRun, minutes: i64) {
    let key = format!("ship_checks:{}", run.id);
    let mut watch: Value = serde_json::from_str(&h.kv(&key).await.expect("watched")).unwrap();
    assert!(watch["not_started_at"].is_string(), "told quietly first");
    watch["not_started_at"] = json!(archon_core::now() - chrono::Duration::minutes(minutes));
    watch["next_at"] = json!("2000-01-01T00:00:00Z");
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &watch.to_string())
        .unwrap();
}

/// Whether each held `pr_checks` event waits quietly, oldest first.
async fn pr_checks_quiet(h: &Harness) -> Vec<bool> {
    let raw = h.kv("trigger_outbox").await.expect("news is held");
    let outbox: Value = serde_json::from_str(&raw).unwrap();
    let pending = outbox["pending"].as_array().expect("pending news");
    pending
        .iter()
        .filter(|news| news["type"] == "pr_checks")
        .map(|news| news["quiet"] == json!(true))
        .collect()
}

/// Jobs GitHub never started for billing are a `not_started` event, never a
/// failure of the change: a quiet feed line first, and the operator's
/// blocker and a wake once they stay unstarted half an hour; told once.
#[tokio::test]
async fn checks_github_never_started_are_not_reported_as_failing() {
    let (h, gh) = delivering().await;
    let (_, run) = shipped(&h, "the change").await;
    let why = billing_refusal(&gh);
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    assert!(
        gh.count("pr checks") == 0,
        "the first look waits for checks to appear"
    );

    age_watch(&h, &run, 3).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    let news = pr_checks_news(&h).await;
    assert_eq!(news.len(), 1, "{news:?}");
    assert_eq!(news[0].0, "not_started");
    assert!(
        news[0].1.starts_with("lint, test: The job was not started"),
        "{news:?}"
    );
    assert_eq!(pr_checks_quiet(&h).await, [true], "a quiet line");
    let blockers = h.notices(NotificationKind::Blocker).await;
    assert!(
        !blockers.iter().any(|n| n.contains("never started")),
        "{blockers:?}"
    );

    age_not_started(&h, &run, 10).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    assert_eq!(pr_checks_news(&h).await.len(), 1, "not yet long enough");

    age_not_started(&h, &run, 31).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    let blockers = h.notices(NotificationKind::Blocker).await;
    let told = |n: &&String| n.contains("never started") && n.contains(why) && n.contains(PR_ONE);
    assert_eq!(blockers.iter().filter(told).count(), 1, "{blockers:?}");
    let news = pr_checks_news(&h).await;
    assert_eq!(news.len(), 2, "{news:?}");
    assert_eq!(news[1].0, "not_started");
    assert_eq!(pr_checks_quiet(&h).await, [true, false], "then a wake");
    let failed = h.notices(NotificationKind::Outcome).await;
    assert!(
        !failed.iter().any(|n| n.contains("checks of")),
        "{failed:?}"
    );
    assert_eq!(
        h.kv(&format!("ship_checks:{}", run.id)).await,
        None,
        "told once"
    );
}

/// Under a repository's `checks = "waived"`, checks that never started are
/// a quiet feed line only: no wake, no blocker, and the watch ends.
#[tokio::test]
async fn waived_checks_that_never_started_are_a_quiet_line_only() {
    use archon_core::settings::{ChecksMode, OperatorSettings};
    let (h, gh) = delivering().await;
    let waive = Request::SetSettings {
        legacy_proposals: false,
        repo: Some(RepoRef(REPO_NAME.into())),
        settings: OperatorSettings {
            checks: Some(ChecksMode::Waived),
            ..OperatorSettings::default()
        },
    };
    h.cli(waive).await.expect("waived");
    let (_, run) = shipped(&h, "the change").await;
    billing_refusal(&gh);
    age_watch(&h, &run, 3).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    let news = pr_checks_news(&h).await;
    assert_eq!(news.len(), 1, "{news:?}");
    assert_eq!(news[0].0, "not_started");
    assert_eq!(pr_checks_quiet(&h).await, [true], "no wake");
    let blockers = h.notices(NotificationKind::Blocker).await;
    assert!(
        !blockers.iter().any(|n| n.contains("never started")),
        "{blockers:?}"
    );
    assert_eq!(h.kv(&format!("ship_checks:{}", run.id)).await, None);
}

/// A pull request that has no checks half an hour after delivery is a quiet
/// `absent` line, watched or waived alike, and the watch ends.
#[tokio::test]
async fn absent_checks_are_a_quiet_line_watched_or_waived() {
    use archon_core::settings::{ChecksMode, OperatorSettings};
    for mode in [None, Some(ChecksMode::Waived)] {
        let (h, gh) = delivering().await;
        let settings = OperatorSettings {
            checks: mode,
            ..OperatorSettings::default()
        };
        let repo = Some(RepoRef(REPO_NAME.into()));
        h.cli(Request::SetSettings {
            repo,
            settings,
            legacy_proposals: false,
        })
        .await
        .unwrap();
        let (_, run) = shipped(&h, "the change").await;
        gh.set_checks(&json!([]));
        age_watch(&h, &run, 3).await;
        executor::coordination::reconcile(&h.ctx).await.unwrap();
        assert!(
            pr_checks_news(&h).await.is_empty(),
            "{mode:?}: checks may yet appear"
        );

        age_watch(&h, &run, 31).await;
        executor::coordination::reconcile(&h.ctx).await.unwrap();
        let news = pr_checks_news(&h).await;
        assert_eq!(news.len(), 1, "{mode:?}: {news:?}");
        assert_eq!(news[0].0, "absent");
        assert_eq!(pr_checks_quiet(&h).await, [true], "{mode:?}: no wake");
        assert_eq!(h.kv(&format!("ship_checks:{}", run.id)).await, None);
    }
}

/// Checks that ran and failed are a `failed` event; pending ones are looked
/// at again later, and one queued half an hour never started.
#[tokio::test]
async fn failing_pending_and_queued_checks_are_told_apart() {
    let (h, gh) = delivering().await;
    let (_, run) = shipped(&h, "the change").await;
    let key = format!("ship_checks:{}", run.id);
    gh.set_checks(&json!([
        job("lint", "pass", "2026-10-15T09:20:44Z", 11),
        job("test", "pending", "0001-01-01T00:00:00Z", 12)
    ]));
    age_watch(&h, &run, 3).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    let watch: Value = serde_json::from_str(&h.kv(&key).await.expect("still watched")).unwrap();
    let next: chrono::DateTime<chrono::Utc> =
        serde_json::from_value(watch["next_at"].clone()).unwrap();
    assert!(next > archon_core::now(), "looked at again later");
    assert!(pr_checks_news(&h).await.is_empty());

    age_watch(&h, &run, 31).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    let news = pr_checks_news(&h).await;
    assert_eq!(news.len(), 1, "{news:?}");
    assert_eq!(news[0].0, "not_started");
    assert!(news[0].1.contains("no runner"), "{news:?}");

    let (_, second) = shipped(&h, "another change").await;
    gh.set_checks(&json!([job("test", "fail", "2026-10-15T09:20:44Z", 13)]));
    gh.set_annotations(&json!([{"message": "Process completed with exit code 101."}]));
    age_watch(&h, &second, 3).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    let news = pr_checks_news(&h).await;
    assert_eq!(news.len(), 2, "{news:?}");
    assert_eq!(news[1], ("failed".to_owned(), "failed: test".to_owned()));
    let outcomes = h.notices(NotificationKind::Outcome).await;
    assert!(
        outcomes.iter().any(|n| n.contains("failed after delivery")),
        "{outcomes:?}"
    );
}

/// Passing checks end the watch with nothing said.
#[tokio::test]
async fn passing_checks_end_the_watch_quietly() {
    let (h, gh) = delivering().await;
    let (_, run) = shipped(&h, "the change").await;
    let mut check = job("test", "pass", "2026-10-15T09:20:44Z", 11);
    check["completedAt"] = json!("2026-10-15T09:23:18Z");
    gh.set_checks(&json!([check]));
    age_watch(&h, &run, 3).await;
    let before = gh.count("pr checks");
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    assert_eq!(gh.count("pr checks"), before + 1);
    assert_eq!(h.kv(&format!("ship_checks:{}", run.id)).await, None);
    assert!(pr_checks_news(&h).await.is_empty());
    let conn = rusqlite::Connection::open(&h.ctx.paths.store).unwrap();
    let (started, finished): (String, String) = conn
        .query_row(
            "SELECT checks_started_at, checks_finished_at FROM run_pull_requests WHERE run = ?1",
            [run.id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(started, "2026-10-15T09:20:44.000000000Z");
    assert_eq!(finished, "2026-10-15T09:23:18.000000000Z");
}

/// A watch whose repository was removed ends quietly, and the pass returns:
/// it once held the store's lock while ending the watch and hung archond.
#[tokio::test]
async fn a_watch_of_a_removed_repository_ends_without_hanging_the_pass() {
    let (h, gh) = delivering().await;
    let (item, run) = shipped(&h, "the change").await;
    {
        let mut store = h.ctx.store.lock().await;
        store.remove_repo(item.repo.as_ref().unwrap()).unwrap();
    }
    age_watch(&h, &run, 3).await;
    let pass = executor::coordination::reconcile(&h.ctx);
    tokio::time::timeout(std::time::Duration::from_secs(30), pass)
        .await
        .expect("the pass returns instead of deadlocking on the store")
        .unwrap();
    assert_eq!(h.kv(&format!("ship_checks:{}", run.id)).await, None);
    assert_eq!(gh.count("pr checks"), 0, "{:?}", gh.calls());
    assert!(pr_checks_news(&h).await.is_empty());
}

/// Past the probes a billing refusal stops the other Actions jobs too, not a
/// check outside Actions; a probe GitHub refuses leaves its check failed.
#[tokio::test]
async fn many_unstarted_jobs_and_refused_probes_are_told_right() {
    let (h, gh) = delivering().await;
    let (_, run) = shipped(&h, "the change").await;
    let started = "2026-10-15T09:20:44Z";
    let mut jobs: Vec<Value> = (0..10)
        .map(|i| job(&format!("job{i}"), "fail", started, 20 + i))
        .collect();
    gh.set_checks(&json!(jobs));
    let why = "The job was not started because recent account payments have failed";
    gh.set_annotations(&json!([{"message": why}]));
    age_watch(&h, &run, 3).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    let news = pr_checks_news(&h).await;
    assert_eq!(news.len(), 1, "{news:?}");
    assert_eq!(news[0].0, "not_started");
    assert!(
        news[0].1.contains("job9"),
        "all ten never started: {news:?}"
    );

    let external = "https://ci.example.com/build/7";
    jobs.push(
        json!({"name": "external", "bucket": "fail", "startedAt": started, "link": external}),
    );
    gh.set_checks(&json!(jobs));
    let (_, second) = shipped(&h, "another change").await;
    age_watch(&h, &second, 3).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    let news = pr_checks_news(&h).await;
    assert_eq!(news.len(), 2, "{news:?}");
    let ran = ("failed".to_owned(), "failed: external".to_owned());
    assert_eq!(news[1], ran, "a check outside Actions ran and failed");

    let (_, third) = shipped(&h, "a third change").await;
    gh.set_checks(&json!([job("test", "fail", started, 40)]));
    gh.set_annotations(&json!("not annotations"));
    age_watch(&h, &third, 3).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    let news = pr_checks_news(&h).await;
    assert_eq!(news.len(), 3, "{news:?}");
    assert_eq!(news[2], ("failed".to_owned(), "failed: test".to_owned()));
}

/// A refresh runs on the stage defaults and `[limits]
/// refresh_stage_timeout_minutes`, not the plan, reasons and stage timeouts
/// its owner was given for other work.
#[tokio::test]
async fn a_refresh_runs_the_stage_defaults_not_its_owner_s_overrides() {
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "overridden change").await;
    let defaults = owner.model_plan.clone();
    let mut stored = h.ctx.store.lock().await.item(&owner.id).unwrap();
    let pricey = vec![common::choice(
        REVIEW_MODEL,
        archon_core::model::Effort::Max,
    )];
    assert_ne!(defaults.choices_for("implement"), Some(pricey.as_slice()));
    stored
        .model_plan
        .legacy_mut()
        .0
        .insert("implement".into(), pricey);
    stored.model_reasons = Some([("implement".into(), "a hard change".into())].into());
    stored.stage_timeouts = [("implement".to_owned(), 45)].into();
    h.ctx.store.lock().await.update_item(&stored).unwrap();
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.unwrap();
    assert_eq!(fix.pipeline, "direct");
    assert_eq!(*fix.model_plan, *defaults, "the stage defaults");
    let note = format!("for the refresh of {}", owner.id);
    for (key, entries) in crate::plan_origins::shown(&h, &fix).await {
        for origin in entries {
            for field in [&origin.model, &origin.effort] {
                assert_eq!(field.by, Authority::Daemon, "{key}: not the owner's pin");
                assert!(!field.is_pin(), "{key}: {field:?}");
                let said = field.note.as_deref().unwrap_or_default();
                assert!(said.starts_with(&note), "{key}: {said}");
            }
        }
    }
    assert_eq!(fix.model_reasons, None);
    assert_eq!(
        fix.stage_timeouts,
        [("implement".to_owned(), 30)].into(),
        "the refresh timeout, not the owner's 45"
    );
    h.dispatch().await;
    assert_eq!(h.running().await[0].stage_id, "implement");
}

/// A refresh asked for a plan, reasons and stage timeouts runs on them,
/// checked as an enqueue's are.
#[tokio::test]
async fn a_refresh_takes_the_plan_and_stage_timeouts_it_is_given() {
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "the change").await;
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let asked = |stage: &str, minutes: u32| Request::RefreshItem {
        item: owner.id.clone(),
        model_plan: Some(
            serde_json::from_value(
                json!({"implement": [{"model": REVIEW_MODEL, "effort": "high"}]}),
            )
            .unwrap(),
        ),
        model_reasons: Some([("implement".into(), "conflicts to resolve".into())].into()),
        stage_timeouts: [(stage.to_owned(), minutes)].into(),
    };
    let refused = h
        .orchestrator(asked("ship_it", 30))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("stage_timeouts names stage \"ship_it\""),
        "{refused}"
    );
    let unknown = Request::RefreshItem {
        item: owner.id.clone(),
        model_plan: Some(
            serde_json::from_value(json!({
                "implement": [{"model": "codex/gpt-6.1-astra"}]
            }))
            .unwrap(),
        ),
        model_reasons: None,
        stage_timeouts: Default::default(),
    };
    let refusal = h.orchestrator(unknown).await.unwrap_err().to_string();
    assert!(refusal.contains("codex/gpt-6.1-astra"), "{refusal}");
    assert!(refusal.contains("nearest"), "{refusal}");
    let two = [("medium", REVIEW_MODEL), ("low", REVIEW_MODEL)]
        .map(|(effort, model)| json!({"model": model, "effort": effort}));
    let too_many = Request::RefreshItem {
        item: owner.id.clone(),
        model_plan: Some(serde_json::from_value(json!({"implement": two})).unwrap()),
        model_reasons: None,
        stage_timeouts: Default::default(),
    };
    let refused = h.orchestrator(too_many).await.unwrap_err().to_string();
    assert!(
        refused.contains("1 to 1 model choice(s), not 2"),
        "{refused}"
    );
    let Reply::Item(fix) = h.orchestrator(asked("implement", 30)).await.unwrap() else {
        panic!("a refresh item");
    };
    let high = common::choice(REVIEW_MODEL, archon_core::model::Effort::High);
    assert_eq!(
        fix.model_plan.choices_for("implement"),
        Some([high].as_slice())
    );
    assert_eq!(
        fix.model_reasons.as_ref().unwrap()["implement"],
        "conflicts to resolve"
    );
    let implement = &crate::plan_origins::shown(&h, &fix).await["implement"][0];
    for field in [&implement.model, &implement.effort] {
        assert_eq!(
            (field.source, field.by),
            (PlanSource::Explicit, Authority::Orchestrator)
        );
        let named = format!("for the refresh of {}", owner.id);
        let said = field.note.as_deref().unwrap_or_default();
        assert!(said.starts_with(&named), "{said}");
    }
    assert_eq!(fix.stage_timeouts, [("implement".to_owned(), 30)].into());
}

#[tokio::test]
async fn a_refresh_turns_off_proposal_and_report_but_keeps_other_knobs() {
    use archon_core::autonomy::{ProposalMode, ReportMode};
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "gated change").await;
    let mut stored = h.ctx.store.lock().await.item(&owner.id).unwrap();
    stored.autonomy.proposal = ProposalMode::Lavish;
    stored.autonomy.report = ReportMode::WithPr;
    h.ctx.store.lock().await.update_item(&stored).unwrap();
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.unwrap();
    assert_eq!(fix.autonomy.proposal, ProposalMode::Off);
    assert_eq!(fix.autonomy.report, ReportMode::Off);
    assert_eq!(
        fix.autonomy.review,
        ReviewLevel::None,
        "a clean merge owes no reviewer"
    );
    assert_eq!(fix.autonomy.merge, stored.autonomy.merge);
    assert_eq!(fix.autonomy.tools, stored.autonomy.tools);
    h.dispatch().await;
    assert_eq!(h.running().await[0].stage_id, "implement");
}

#[tokio::test]
async fn a_refresh_after_a_retry_survives_template_expiry_and_legacy_missing_metadata() {
    for legacy in [false, true] {
        let (h, _gh) = delivering().await;
        let owner = enqueue(&h, "retry change").await;
        h.dispatch().await;
        h.cli(Request::CancelItem {
            item: owner.id.clone(),
            reason: None,
        })
        .await
        .unwrap();
        h.cli(Request::RetryItem {
            item: owner.id.clone(),
            model_plan: None,
            model_reasons: None,
            fresh: false,
            brief_append: None,
            stage_timeouts: Default::default(),
        })
        .await
        .unwrap();
        h.dispatch().await;
        settle_reviewed(&h, None).await;
        let run = h
            .ctx
            .store
            .lock()
            .await
            .runs_for_item(&owner.id)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            h.ctx
                .store
                .lock()
                .await
                .runs_for_item(&owner.id)
                .unwrap()
                .len(),
            2
        );
        if legacy {
            h.ctx
                .store
                .lock()
                .await
                .kv_delete(&format!("run_base:{}", run.id))
                .unwrap();
        }
        archon_daemon::prune::prune_once(&h.ctx, archon_core::now())
            .await
            .unwrap();
        assert_eq!(h.kv(&format!("run_vars:{}", run.id)).await, None);
        assert_eq!(
            h.kv(&format!("run_base:{}", run.id)).await.as_deref(),
            Some("main")
        );
        if legacy {
            h.ctx
                .store
                .lock()
                .await
                .kv_delete(&format!("run_base:{}", run.id))
                .unwrap();
        }
        advance_origin(&h, "upstream.txt", "elsewhere\n");
        let fix = refresh(&h, &owner).await.unwrap();
        h.dispatch().await;
        assert_eq!(h.run(&fix.id).await.branch, run.branch);
        assert!(matches!(h.state(&fix.id).await, QueueState::Running { .. }));
    }
}

#[tokio::test]
async fn a_refresh_defaults_missing_or_disallowed_models_and_refuses_an_empty_policy() {
    for missing in [false, true] {
        let (h, _gh) = delivering().await;
        let (owner, _) = shipped(&h, "model fallback").await;
        let mut stored = h.ctx.store.lock().await.item(&owner.id).unwrap();
        stored.model_plan.legacy_mut().0.clear();
        if !missing {
            stored.model_plan.legacy_mut().0.insert(
                "build".into(),
                vec![common::choice(
                    "blocked/model",
                    archon_core::model::Effort::Medium,
                )],
            );
        }
        h.ctx.store.lock().await.update_item(&stored).unwrap();
        h.repo_config("[models]\ndeny = [\"blocked/model\"]\n");
        advance_origin(&h, "upstream.txt", "elsewhere\n");
        let fix = refresh(&h, &owner).await.unwrap();
        assert_ne!(
            fix.model_plan.choices_for("implement").unwrap()[0]
                .model
                .to_string(),
            "blocked/model"
        );
        h.dispatch().await;
        assert!(matches!(h.state(&fix.id).await, QueueState::Running { .. }));
    }
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "no permitted model").await;
    h.repo_config("[models]\nallow = [\"blocked/model\"]\ndeny = [\"blocked/model\"]\n");
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let error = refresh(&h, &owner).await.unwrap_err().to_string();
    assert!(
        error.contains("no model allowed for refresh stage"),
        "{error}"
    );
    assert!(
        !h.ctx
            .store
            .lock()
            .await
            .has_pending_stack_fix(&owner.id)
            .unwrap()
    );
}

/// A clean merge owes no reviewer: the owner's passing review stands, and the
/// branch as the merge left it ships.
#[tokio::test]
async fn a_refresh_of_a_clean_merge_ships_with_no_reviewer() {
    let (h, _gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    let upstream = advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    assert_eq!(fix.autonomy.review, ReviewLevel::None);

    h.dispatch().await;
    let fixing = h.run(&fix.id).await;
    let merging = ["merge", "--quiet", "--no-edit", upstream.as_str()];
    git(&fixing.workspace, &merging);
    settle_merged(&h).await;

    let state = h.state(&fix.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let head = git(&h.repo, &["rev-parse", &run.branch]);
    assert_eq!(pushed(&origin_of(&h), &run.branch), Some(head));
}

/// The owner's run records the review archond verified: the shipped commit
/// and its tree, which a clean refresh's waiver stands on.
#[tokio::test]
async fn a_shipped_run_records_the_review_archond_verified() {
    let (h, _gh) = delivering().await;
    let (_, run) = shipped(&h, "the change").await;
    let head = git(&h.repo, &["rev-parse", &run.branch]);
    let tree = git(&h.repo, &["rev-parse", &format!("{head}^{{tree}}")]);
    let verified = h.ctx.store.lock().await.run_review(&run.id).unwrap();
    assert_eq!(
        verified,
        Some(archon_queue::RunReview {
            head,
            tree,
            allows_same_tree_commit: true,
        })
    );
}

/// A run recorded before archond kept its verified review holds none, so a
/// clean refresh of it keeps one reviewer, with no error.
#[tokio::test]
async fn a_run_without_a_verified_review_on_record_waives_no_reviewer() {
    let (h, _gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    let key = format!("run_review:{}", run.id);
    let mut store = h.ctx.store.lock().await;
    assert!(store.kv_get(&key).unwrap().is_some(), "the review is kept");
    store.kv_delete(&key).unwrap();
    assert_eq!(store.run_review(&run.id).unwrap(), None);
    drop(store);
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    assert_eq!(fix.autonomy.review, ReviewLevel::Standard);
}

/// A ship stage that owes no reviewer (the `refactor` pipeline's review is a
/// later stage of its own) may claim a pass, but archond verified none: a
/// clean refresh of its branch keeps one reviewer.
#[tokio::test]
async fn a_claimed_review_no_gate_verified_waives_no_reviewer() {
    let (h, _gh) = delivering().await;
    let owner = enqueue_in(&h, "refactor", "the refactor", None).await;
    assert_ne!(
        owner.autonomy.review,
        ReviewLevel::None,
        "the item owes a review"
    );
    let passed = |summary: &str| archon_core::run::StageOutcome::Completed {
        summary: format!("{summary}\nVERDICT: pass"),
        structured: None,
    };
    h.dispatch().await;
    h.settle_running(|_| passed("Baseline taken")).await;
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    assert_eq!(lead.stage_id, "refactor", "the stage recording the ship");
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let extra = pass_by(std::slice::from_ref(&reviewer));
    let built = shipped_by(&h, &lead, "Refactored; reviewed", extra).await;
    let head = match &built {
        archon_core::run::StageOutcome::Completed {
            structured: Some(record),
            ..
        } => record["commit"].clone(),
        other => panic!("a completed change: {other:?}"),
    };
    h.backend.complete_delegated(
        &reviewer,
        json!({"verdict": "pass", "head": head, "findings": []}),
    );
    h.settle_running(|_| built.clone()).await;
    for _ in 0..2 {
        h.dispatch().await;
        h.settle_running(|_| passed("Checked")).await;
    }
    h.dispatch().await;
    let state = h.state(&owner.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let run = h.run(&owner.id).await;
    assert_eq!(h.ctx.store.lock().await.run_review(&run.id).unwrap(), None);

    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    assert_eq!(fix.autonomy.review, owner.autonomy.review, "no waiver");
    let target = h.ctx.store.lock().await.stack_fix(&fix.id).unwrap();
    let refresh = target.and_then(|target| target.refresh).expect("a refresh");
    assert_eq!(refresh.from, None, "read whole from the base");
}

/// A refresh that owes no reviewer may not change code beyond its merge:
/// none would have read it.
#[tokio::test]
async fn a_refresh_owing_no_reviewer_fails_when_it_changes_code_beyond_the_merge() {
    let (h, _gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    let delivered = pushed(&origin_of(&h), &run.branch);
    let upstream = advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    let fixing = h.run(&fix.id).await;
    let merging = ["merge", "--quiet", "--no-edit", upstream.as_str()];
    git(&fixing.workspace, &merging);
    std::fs::write(fixing.workspace.join("CHANGELOG.md"), "noted\n").unwrap();
    std::fs::write(fixing.workspace.join("fix.rs"), "fn fixed() {}\n").unwrap();
    git(&fixing.workspace, &["add", "CHANGELOG.md", "fix.rs"]);
    git(&fixing.workspace, &["commit", "--quiet", "-m", "Fix more"]);
    settle_merged(&h).await;

    let error = match h.state(&fix.id).await {
        QueueState::Failed { error, .. } => error,
        other => panic!("the refresh fails: {other:?}"),
    };
    assert!(
        error.contains("changes code beyond that merge: fix.rs."),
        "only the code is named: {error}"
    );
    assert_eq!(
        pushed(&origin_of(&h), &run.branch),
        delivered,
        "nothing pushed"
    );
}

/// What `submit_verdict` answers the running lead about to finish with `structured`.
async fn precheck(h: &Harness, structured: &Value) -> Result<Reply, ArchonError> {
    let lead = h.running().await.remove(0);
    let agent = lead.aether_agent.expect("a running lead has an agent");
    let submit = Request::SubmitVerdict {
        summary: "Merged the base".into(),
        structured: Some(structured.clone()),
        restating: false,
        caller: Some(agent.clone()),
    };
    let tracked = Request::Tracked {
        request_id: RequestId::new(),
        idempotency_key: None,
        request: Box::new(submit),
    };
    let request = Request::ForAgent {
        caller: agent,
        request: Box::new(tracked),
    };
    Box::pin(handlers::handle(&h.ctx, ClientKind::ArchonMcp, request)).await
}

#[tokio::test]
async fn a_refresh_record_naming_another_tree_is_a_counted_correction() {
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "the change").await;
    let upstream = advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    let fixing = h.run(&fix.id).await;
    let merging = ["merge", "--quiet", "--no-edit", upstream.as_str()];
    git(&fixing.workspace, &merging);
    let right = record(&fixing.workspace);
    let mut wrong = right.clone();
    wrong["tree"] = git(&fixing.workspace, &["rev-parse", "HEAD~1^{tree}"]).into();

    for left in ["2 correction(s) left", "1 correction(s) left"] {
        let told = precheck(&h, &wrong).await;
        let Err(ArchonError::Invalid(told)) = told else {
            panic!("a record of another tree is refused: {told:?}");
        };
        assert!(told.contains("`commit` and `tree` are wrong"), "{told}");
        let tree = right["tree"].as_str().expect("a recorded tree");
        assert!(told.contains(tree) && told.contains(left), "{told}");
    }
    let accepted = precheck(&h, &right).await;
    assert!(accepted.is_ok(), "{accepted:?}");
}

/// A merge conflicting only in the changelog owes no reviewer either.
#[tokio::test]
async fn a_refresh_conflicting_only_in_the_changelog_ships_with_no_reviewer() {
    let (h, _gh) = delivering().await;
    let owner = enqueue(&h, "the change").await;
    h.dispatch().await;
    let workspace = h.run(&owner.id).await.workspace;
    std::fs::write(workspace.join("CHANGELOG.md"), "ours\n").unwrap();
    git(&workspace, &["add", "CHANGELOG.md"]);
    git(&workspace, &["commit", "--quiet", "-m", "Note the change"]);
    settle_reviewed(&h, None).await;
    let upstream = advance_origin(&h, "CHANGELOG.md", "theirs\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    assert_eq!(fix.autonomy.review, ReviewLevel::None, "prose only");

    h.dispatch().await;
    let fixing = h.run(&fix.id).await;
    merge_by_hand(
        &fixing.workspace,
        &upstream,
        "CHANGELOG.md",
        "ours\ntheirs\n",
    );
    settle_merged(&h).await;

    let state = h.state(&fix.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

/// A branch head no passing review handed in (a commit made after the owner
/// shipped) waives nothing: the refresh keeps its owner's review, read whole.
#[tokio::test]
async fn a_refresh_of_a_branch_moved_since_its_review_keeps_the_owner_s_review() {
    let (h, _gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    on_branch(&h, &run.branch, |tree| {
        std::fs::write(tree.join("later.rs"), "fn later() {}\n").unwrap();
        git(tree, &["add", "later.rs"]);
        git(tree, &["commit", "--quiet", "-m", "Unreviewed"]);
    });
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    assert_eq!(fix.autonomy.review, ReviewLevel::Standard);
    let target = h.ctx.store.lock().await.stack_fix(&fix.id).unwrap();
    let refresh = target.and_then(|target| target.refresh).expect("a refresh");
    assert_eq!(refresh.from, None, "no start but the base");
    assert!(
        fix.brief.contains("keeps its owner's review level")
            && !fix.brief.contains("merge resolution only"),
        "{}",
        fix.brief
    );
}

/// Git shows no resolution of an octopus merge, so a refresh owing no
/// reviewer may not hand one in.
#[tokio::test]
async fn a_refresh_owing_no_reviewer_fails_on_an_octopus_merge() {
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "the change").await;
    let upstream = advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    let tree = h.run(&fix.id).await.workspace;
    git(&tree, &["checkout", "--quiet", "-b", "side", "HEAD~1"]);
    std::fs::write(tree.join("side.md"), "notes\n").unwrap();
    git(&tree, &["add", "side.md"]);
    git(&tree, &["commit", "--quiet", "-m", "Side"]);
    git(&tree, &["checkout", "--quiet", "-"]);
    let octopus = ["merge", "--quiet", "--no-edit", upstream.as_str(), "side"];
    git(&tree, &octopus);
    let parents = git(&tree, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(parents.split(' ').count(), 4, "three parents: {parents}");
    settle_merged(&h).await;

    let error = match h.state(&fix.id).await {
        QueueState::Failed { error, .. } => error,
        other => panic!("the refresh fails: {other:?}"),
    };
    assert!(
        error.contains("beyond that merge: the octopus merge"),
        "{error}"
    );
}

/// Moving code into `docs/` removes it: a rename is read as both its paths.
#[tokio::test]
async fn a_refresh_owing_no_reviewer_fails_when_it_moves_code_into_docs() {
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "the change").await;
    let upstream = advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    let tree = h.run(&fix.id).await.workspace;
    git(&tree, &["merge", "--quiet", "--no-edit", upstream.as_str()]);
    std::fs::create_dir(tree.join("docs")).unwrap();
    git(&tree, &["mv", "change.txt", "docs/change.md"]);
    git(&tree, &["commit", "--quiet", "-m", "Move it"]);
    settle_merged(&h).await;

    let error = match h.state(&fix.id).await {
        QueueState::Failed { error, .. } => error,
        other => panic!("the refresh fails: {other:?}"),
    };
    assert!(error.contains("beyond that merge: change.txt."), "{error}");
}

/// Code a side branch brings in through a clean merge is code the refresh
/// changed too: one owing no reviewer fails.
#[tokio::test]
async fn a_refresh_owing_no_reviewer_fails_when_a_merged_side_branch_brings_code() {
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "the change").await;
    let upstream = advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    assert_eq!(fix.autonomy.review, ReviewLevel::None);
    h.dispatch().await;
    let tree = h.run(&fix.id).await.workspace;
    git(&tree, &["checkout", "--quiet", "-b", "side"]);
    std::fs::write(tree.join("side.rs"), "fn side() {}\n").unwrap();
    git(&tree, &["add", "side.rs"]);
    git(&tree, &["commit", "--quiet", "-m", "Side"]);
    git(&tree, &["checkout", "--quiet", "-"]);
    git(&tree, &["merge", "--quiet", "--no-edit", upstream.as_str()]);
    git(&tree, &["merge", "--quiet", "--no-edit", "side"]);
    settle_merged(&h).await;

    let error = match h.state(&fix.id).await {
        QueueState::Failed { error, .. } => error,
        other => panic!("the refresh fails: {other:?}"),
    };
    assert!(error.contains("beyond that merge: side.rs."), "{error}");
}

/// A refresh whose branch took the base in after it was queued has nothing to
/// merge: it ends at dispatch, with no run, no checks and no reviewer.
#[tokio::test]
async fn a_refresh_with_nothing_to_merge_ends_at_once() {
    let (h, _gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    let upstream = advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    let merging = ["merge", "--quiet", "--no-edit", upstream.as_str()];
    on_branch(&h, &run.branch, |tree| {
        git(tree, &merging);
    });

    h.dispatch().await;
    let reason = match h.state(&fix.id).await {
        QueueState::Cancelled {
            reason: Some(reason),
        } => reason,
        other => panic!("the refresh ends: {other:?}"),
    };
    assert!(reason.starts_with("nothing to merge"), "{reason}");
    assert!(reason.contains("no checks and no reviewer"), "{reason}");
    let runs = h.ctx.store.lock().await.runs_for_item(&fix.id).unwrap();
    assert!(runs.is_empty(), "no run started: {runs:?}");
    assert!(h.running().await.is_empty(), "no agent");
}

/// A refresh whose pipelines no longer load still has nothing to merge once
/// its branch took the base in: it ends at once, as before the model catalog.
#[tokio::test]
async fn a_refresh_with_nothing_to_merge_ends_though_its_pipelines_no_longer_load() {
    let (h, _gh) = delivering().await;
    let (owner, run) = shipped(&h, "the change").await;
    let upstream = advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    let merging = ["merge", "--quiet", "--no-edit", upstream.as_str()];
    on_branch(&h, &run.branch, |tree| {
        git(tree, &merging);
    });
    let broken = h.repo.join(".archon/pipelines").join(&fix.pipeline);
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("pipeline.toml"), "not a pipeline").unwrap();

    h.dispatch().await;
    let reason = match h.state(&fix.id).await {
        QueueState::Cancelled {
            reason: Some(reason),
        } => reason,
        other => panic!("the refresh ends: {other:?}"),
    };
    assert!(reason.starts_with("nothing to merge"), "{reason}");
    assert!(h.running().await.is_empty(), "no agent");
}

/// Aether stops answering `list_models` and archond drops its catalog.
pub(crate) async fn catalog_outage(h: &Harness) {
    h.catalog_server.set_default(
        "list_models",
        archon_aether::fake::Scripted::refuse("internal", "catalog unavailable"),
    );
    h.ctx
        .store
        .lock()
        .await
        .invalidate_model_catalog("catalog unavailable".into());
}

/// Aether answers again; the next pass must read a fresh catalog itself.
pub(crate) fn catalog_back(h: &Harness) {
    common::catalog::answer(&h.catalog_server, &common::catalog::default_models());
}

#[tokio::test]
async fn a_refresh_item_waits_through_a_catalog_outage_with_no_attempt() {
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "the change").await;
    advance_origin(&h, "change.txt", "upstream wording\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    let created = h.backend.created();

    catalog_outage(&h).await;
    h.dispatch().await;
    h.dispatch().await;
    assert_eq!(h.state(&fix.id).await, QueueState::Queued);
    assert_eq!(h.backend.created(), created, "no attempt during the outage");
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .runs_for_item(&fix.id)
            .unwrap()
            .is_empty()
    );

    catalog_back(&h);
    h.dispatch().await;
    assert!(h.state(&fix.id).await.is_active());
    assert_eq!(h.backend.created(), created + 1);
}

/// A refresh is a lead of its own: it is issued the effort rule in force as
/// its spawn is reserved, never the one its owner was issued.
#[tokio::test]
async fn a_refresh_is_issued_the_effort_rule_in_force_not_its_owner_s() {
    let (mut h, _gh) = delivering().await;
    let owner = enqueue(&h, "the change").await;
    h.dispatch().await;
    let lead = h.backend.requests()[0].clone();
    assert_eq!(lead.labels["archon.item"], owner.id.to_string());
    assert_eq!(
        h.issued_effort_contract(&lead).await,
        "rubric",
        "the default"
    );
    settle_reviewed(&h, None).await;
    let state = h.state(&owner.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let mut rolled_back = h.ctx.config.clone();
    rolled_back.models.effort_sizing = Some(false);
    h.restart_with(rolled_back);
    executor::recover(&h.ctx).await.unwrap();
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    h.dispatch().await;
    let requests = h.backend.requests();
    let of_fix = requests
        .iter()
        .rfind(|r| r.labels["archon.item"] == fix.id.to_string());
    let of_fix = of_fix.expect("the refresh's lead was spawned");
    assert_eq!(h.issued_effort_contract(of_fix).await, "floor", "its own");
}

/// A11 check 4: a refresh is sized as the item it is stored as. Its clean
/// merge waives the review, so the owner's strict level no longer raises it.
#[tokio::test]
async fn a_waived_refresh_is_sized_for_the_review_it_gets() {
    use archon_core::effort_sizing::RiskClass;
    let (h, _gh) = delivering().await;
    let (owner, _) = shipped(&h, "the change").await;
    let mut stored = h.item(&owner.id).await;
    stored.autonomy.review = ReviewLevel::Strict;
    h.ctx.store.lock().await.update_item(&stored).unwrap();
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    assert_eq!(fix.autonomy.review, ReviewLevel::None, "a clean merge");
    let sizing = fix.model_plan.sizing().expect("a refresh is sized");
    assert_eq!(
        sizing.risk_class,
        Some(RiskClass::Ordinary),
        "{:?}",
        sizing.risk_signals
    );
    let spec = archon_pipeline::Catalog::builtin()
        .get("direct")
        .unwrap()
        .clone();
    for (key, choices) in &fix.model_plan.0 {
        let own = spec.default_effort(key).expect("a key of direct");
        assert_eq!(choices[0].effort, own, "{key}: its own stage default");
        let origin = fix.model_plan.origin(&fix.id, key, 0).effort;
        assert_eq!(
            (origin.source, origin.by),
            (PlanSource::Sizer, Authority::Daemon)
        );
    }
    assert_eq!(
        fix,
        h.item(&fix.id).await,
        "the reply is the refresh as stored"
    );
}

/// A11 check 4: with sizing off a refresh's plan is the one routing decision
/// origin/next makes, whatever its owner was sized to.
#[tokio::test]
async fn a_refresh_with_sizing_off_is_not_sized_and_borrows_nothing_of_its_owner() {
    let (mut h, _gh) = delivering().await;
    let owner = enqueue(&h, "the change").await;
    let mut tagged = h.item(&owner.id).await;
    tagged.tags = vec!["risk:critical".into()];
    h.ctx.store.lock().await.update_item(&tagged).unwrap();
    h.dispatch().await;
    settle_reviewed(&h, None).await;
    let state = h.state(&owner.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let defaults = owner.model_plan.plan().clone();
    let mut rolled_back = h.ctx.config.clone();
    rolled_back.models.effort_sizing = Some(false);
    h.restart_with(rolled_back);
    executor::recover(&h.ctx).await.unwrap();
    advance_origin(&h, "upstream.txt", "elsewhere\n");
    let fix = refresh(&h, &owner).await.expect("queued");
    assert_eq!(
        fix.tags,
        ["risk:critical"],
        "the sizer would make it critical"
    );
    assert!(
        fix.model_plan.sizing().is_none(),
        "nothing is sized with sizing off"
    );
    assert_eq!(
        *fix.model_plan.plan(),
        defaults,
        "the stage defaults, as 1.6.3 fills them"
    );
    for key in fix.model_plan.0.keys() {
        let origin = fix.model_plan.origin(&fix.id, key, 0).effort;
        assert_eq!(origin.source, PlanSource::Fallback, "{key}");
    }
    let stored = serde_json::to_value(&fix).unwrap();
    assert!(stored.get("effort_sizing").is_none(), "{stored}");
}

/// Record `count` finished `direct` runs whose `implement` ran `model`, so the
/// model is a learned route for the repository.
async fn learn_implement_route(h: &Harness, model: &str, cost: f64, count: usize) {
    let low = archon_core::model::Effort::Low;
    learn_implement_route_at(h, (model, low), cost, count).await;
}

/// [`learn_implement_route`] of `model` run at `effort`.
async fn learn_implement_route_at(
    h: &Harness,
    (model, effort): (&str, archon_core::model::Effort),
    cost: f64,
    count: usize,
) {
    use archon_core::outcome::{Outcome, OutcomeResult, OutcomeStage};
    use archon_core::run::RunState;
    for n in 0..count {
        let item = enqueue(h, &format!("learn {model} {n}")).await;
        let now = archon_core::now();
        let mut store = h.ctx.store.lock().await;
        let dispatching = QueueState::Dispatching;
        store.transition_item(&item.id, dispatching, now).unwrap();
        let mut run = PipelineRun {
            id: archon_core::id::PipelineRunId::new(),
            item: item.id.clone(),
            pipeline: "direct".into(),
            shipped: false,
            aether_run: None,
            workspace: h.repo.clone(),
            team_root: None,
            branch: "archon/seeded".into(),
            state: RunState::Running {
                stage_id: "implement".into(),
                attempt: 1,
            },
            cost_usd: cost,
            started_at: now,
            finished_at: None,
        };
        store.insert_run(&run).unwrap();
        let running = QueueState::Running {
            run: run.id.clone(),
        };
        store.transition_item(&item.id, running, now).unwrap();
        run.finish(
            RunState::Succeeded {
                summary: "done".into(),
            },
            now,
        )
        .unwrap();
        let done = QueueState::Succeeded {
            run: run.id.clone(),
            summary: "done".into(),
        };
        store.finish_run(&run, done, now).unwrap();
        let stage = OutcomeStage {
            stage: "implement".into(),
            choice: common::choice(model, effort),
            cost_usd: cost,
            wall_secs: 30,
            attempts: 1,
            passed: Some(true),
        };
        let outcome = Outcome {
            run: run.id.clone(),
            item: item.id.clone(),
            repo: item.repo.clone(),
            pipeline: "direct".into(),
            diff: None,
            stages: vec![stage],
            review_rounds: 0,
            result: OutcomeResult::Succeeded,
            failure: None,
            failure_source: None,
            review_pr: None,
            corrections: Vec::new(),
            feedback: Vec::new(),
            context: None,
            merged: None,
            cost_usd: cost,
            cost_provisional: true,
            count_estimates: true,
            wall_secs: 30,
            finished_at: now,
        };
        store.record_outcome(&outcome).unwrap();
    }
}

/// A11: with sizing on, a learned route's effort is advice: a model learned
/// at x_high is still taken under a policy cap of high, run within the cap.
/// With sizing off the cap rules the route out, as in 1.6.3.
#[tokio::test]
async fn a_learned_model_is_taken_under_a_cap_below_its_advised_effort_only_with_sizing_on() {
    use archon_core::model::Effort::{High, XHigh};
    for sizing in [true, false] {
        let (mut h, _gh) = delivering().await;
        let mut capped = h.ctx.config.clone();
        capped.models.max_effort = Some(High);
        capped.models.effort_sizing = Some(sizing);
        capped.learning.explore_rate = 0.0;
        h.restart_with(capped);
        learn_implement_route_at(&h, ("codex/cheap", XHigh), 0.2, 5).await;
        let fresh = enqueue(&h, "learned").await;
        let chosen = &fresh.model_plan.0["implement"][0];
        let learned = chosen.model.to_string() == "codex/cheap";
        assert_eq!(learned, sizing, "sizing {sizing}: {chosen:?}");
        assert!(chosen.effort <= High, "within the cap: {chosen:?}");
    }
}

/// A11 check 4: with sizing off a refresh makes origin/next's one routing
/// decision. A route learned since the owner was planned is not applied to it
/// by a second pass, though a fresh enqueue picks it up.
#[tokio::test]
async fn a_refresh_with_sizing_off_makes_one_routing_decision_and_applies_no_learned_route() {
    let (mut h, _gh) = delivering().await;
    let owner = enqueue(&h, "the change").await;
    h.dispatch().await;
    settle_reviewed(&h, None).await;
    let mut rolled_back = h.ctx.config.clone();
    rolled_back.models.effort_sizing = Some(false);
    // No exploration, so the fresh control takes the learned route every time.
    rolled_back.learning.explore_rate = 0.0;
    h.restart_with(rolled_back);
    executor::recover(&h.ctx).await.unwrap();
    let own = owner.model_plan.0["implement"][0].clone();
    learn_implement_route(&h, &own.model.to_string(), 2.0, 5).await;
    learn_implement_route(&h, "codex/cheap", 0.2, 5).await;
    let fresh = enqueue(&h, "learned").await;
    assert_eq!(
        fresh.model_plan.0["implement"][0].model.to_string(),
        "codex/cheap",
        "the learned route is eligible, so a second pass would take it"
    );

    advance_origin(&h, "upstream.txt", "elsewhere\n");
    // As if the owner was enqueued with learning off: a routing pass under
    // either id would now leave what it chose.
    forget_routing(&h, &owner.id).await;
    let fix = refresh(&h, &owner).await.expect("queued");
    assert_ne!(fix.id, owner.id, "a refresh is an item of its own");
    assert_eq!(
        routing_kept(&h, &owner.id).await,
        [None, None],
        "not routed"
    );
    assert_eq!(routing_kept(&h, &fix.id).await, [None, None], "not routed");
    assert_eq!(fix.model_plan.0["implement"][0].model, own.model);
    assert!(fix.model_plan.sizing().is_none(), "not sized");
    for key in fix.model_plan.0.keys() {
        let origin = fix.model_plan.origin(&fix.id, key, 0);
        assert_ne!(origin.model.source, PlanSource::Learned, "{key}");
    }
    let [choices, evidence] = routing_kept(&h, &fresh.id).await;
    assert!(
        choices.is_some() && evidence.is_some(),
        "routing keeps its choice"
    );
}

/// A11 check 2: a retry keeps its frozen plan whole. A route learned since
/// the item was planned, which a fresh enqueue takes, is not applied to the
/// slot the retried item's plan filled by default, nor does it move the sizing.
#[tokio::test]
async fn a_retry_applies_no_route_learned_since_its_plan_was_frozen() {
    use crate::effort_sizing::{cancel, retry};
    let (mut h, _gh) = delivering().await;
    let mut steady = h.ctx.config.clone();
    steady.learning.explore_rate = 0.0;
    h.restart_with(steady);
    let owner = enqueue(&h, "the change").await;
    let own = owner.model_plan.0["implement"][0].clone();
    let origin = owner.model_plan.origin(&owner.id, "implement", 0);
    assert_ne!(
        origin.model.source,
        PlanSource::Explicit,
        "a defaulted slot"
    );
    assert!(owner.model_plan.sizing().is_some(), "sized");
    cancel(&h, &owner.id).await;
    learn_implement_route(&h, &own.model.to_string(), 2.0, 5).await;
    learn_implement_route(&h, "codex/cheap", 0.2, 5).await;
    let fresh = enqueue(&h, "learned").await;
    let learned = fresh.model_plan.0["implement"][0].model.to_string();
    assert_eq!(learned, "codex/cheap", "eligible: a fresh plan takes it");
    // As if planned with learning off, so routing chooses for it afresh.
    forget_routing(&h, &owner.id).await;
    let retried = retry(&h, &owner.id).await.expect("retried");
    let [offered, _] = routing_kept(&h, &owner.id).await;
    let offered = offered.expect("a retry routes its unnamed slots, as 1.6.3 does");
    assert!(
        offered.contains("cheap"),
        "the route was offered: {offered}"
    );
    assert_eq!(
        retried.model_plan, owner.model_plan,
        "models, origins and sizing"
    );
    assert_eq!(
        retried.model_plan.0["implement"][0], own,
        "the frozen choice"
    );
}

async fn forget_routing(h: &Harness, id: &archon_core::id::QueueItemId) {
    let mut store = h.ctx.store.lock().await;
    for what in ["choices", "routing"] {
        store.kv_delete(&format!("learning/{what}/{id}")).unwrap();
    }
    drop(store);
    assert_eq!(routing_kept(h, id).await, [None, None]);
}

/// What learned routing kept for item `id`: its choices and their evidence,
/// written whenever it routes the item.
async fn routing_kept(h: &Harness, id: &archon_core::id::QueueItemId) -> [Option<String>; 2] {
    let store = h.ctx.store.lock().await;
    let kept = |what: &str| store.kv_get(&format!("learning/{what}/{id}")).unwrap();
    [kept("choices"), kept("routing")]
}
