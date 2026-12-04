//! A contributor's pull request from a fork: a `review` item onto it pushes
//! nothing, records the head its reviewers passed, and lets the operator merge
//! the pull request at exactly that head; an item stacked on it ships those
//! commits unchanged beneath its own and nothing else foreign. A bare
//! `origin` holding the fork's head as `refs/pull/200/head`, and a fake `gh`.

use crate::common;
use std::os::unix::fs::PermissionsExt;

use archon_core::autonomy::{AutonomyPatch, ReviewLevel};
use archon_core::dependency::DependencyLink;
use archon_core::error::ArchonError;
use archon_core::merge::{MergeAuthority, MergeRequest, MergeState};
use archon_core::notify::NotificationKind;
use archon_core::protocol::{EnqueueRequest, ItemPatch, Reply, RepoPatch, RepoRef, Request};
use archon_core::pull_request::OntoTarget;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::StageOutcome;
use archon_daemon::executor::{self, coordination};
use common::delivery::{FakeGh, add_origin, origin_of, pushed, record, shipped_by};
use common::{Harness, REPO_NAME, REVIEW_MODEL, git};
use serde_json::{Value, json};

pub(crate) const FORK_PR: &str = "https://github.com/o/r/pull/200";
const CONTRIBUTOR: &str = "contributor@example.com";

fn green() -> Value {
    json!([{"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "SUCCESS"}])
}

/// A harness with an `origin`, a scripted `gh`, and pull request #200 from
/// `contributor/r`'s `patch`: one commit by [`CONTRIBUTOR`] past `main`,
/// which `origin` holds only as `refs/pull/200/head`. Returns that head.
pub(crate) async fn fork_pull_request() -> (Harness, FakeGh, String) {
    let h = Harness::new().await;
    add_origin(&h);
    let gh = FakeGh::install(&h);
    let head = contributor_commit(&h, "patch.txt", "the contributor's patch\n");
    let base = git(&origin_of(&h), &["rev-parse", "main"]);
    gh.headed(200, &shown_pr(&head, &base));
    gh.show(&head, "MERGEABLE", green());
    (h, gh, head)
}

/// #200 as GitHub shows it, at `head` over the base commit `base`.
pub(crate) fn shown_pr(head: &str, base: &str) -> Value {
    json!({
        "id": "PR_node200",
        "number": 200,
        "url": FORK_PR,
        "state": "OPEN",
        "headRefName": "patch",
        "headRefOid": head,
        "baseRefName": "main",
        "baseRefOid": base,
        "isCrossRepository": true,
        "headRepository": {"name": "r"},
        "headRepositoryOwner": {"login": "contributor"},
    })
}

/// `origin`'s `main` rewritten after the review to a commit that does not
/// hold the review's fork, as GitHub then shows #200's base: the pull
/// request's change now starts before the commits its reviewers read.
pub(crate) fn rewrite_base(h: &Harness, gh: &FakeGh, head: &str) -> String {
    let origin = origin_of(h);
    let tree = git(&origin, &["rev-parse", "main^{tree}"]);
    let rewritten = git(&origin, &["commit-tree", &tree, "-m", "Rewritten base"]);
    git(&origin, &["update-ref", "refs/heads/main", &rewritten]);
    gh.headed(200, &shown_pr(head, &rewritten));
    rewritten
}

/// One commit by [`CONTRIBUTOR`] on top of what the fork's clone holds,
/// made in a clone the harness repository never sees, and published as
/// GitHub publishes a fork's head: `origin`'s `refs/pull/200/head`.
pub(crate) fn contributor_commit(h: &Harness, file: &str, text: &str) -> String {
    let fork = h.dir.path().join("fork");
    if !fork.exists() {
        let origin = origin_of(h);
        let (from, to) = (origin.to_str().unwrap(), fork.to_str().unwrap());
        git(h.dir.path(), &["clone", "--quiet", from, to]);
    }
    std::fs::write(fork.join(file), text).unwrap();
    git(&fork, &["add", file]);
    let identity = ["-c", "user.name=Contributor", "-c"];
    let email = format!("user.email={CONTRIBUTOR}");
    let commit = [
        &identity[..],
        &[email.as_str(), "commit", "--quiet", "-m", file],
    ]
    .concat();
    git(&fork, &commit);
    git(
        &fork,
        &[
            "push",
            "--quiet",
            "--force",
            "origin",
            "HEAD:refs/pull/200/head",
        ],
    );
    git(&fork, &["rev-parse", "HEAD"])
}

pub(crate) fn enqueue_request(title: &str, pipeline: &str, review: ReviewLevel) -> EnqueueRequest {
    EnqueueRequest {
        request_excerpt: None,
        intent: None,
        onto: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some(pipeline.into()),
        title: title.into(),
        brief: format!("brief for {title}"),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: Default::default(),
        stage_timeouts: Default::default(),
        deadline: None,
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: AutonomyPatch {
            review: Some(review),
            ..AutonomyPatch::default()
        },
        origin: None,
    }
}

pub(crate) async fn enqueue(
    h: &Harness,
    request: EnqueueRequest,
) -> Result<QueueItem, ArchonError> {
    match h.cli(Request::Enqueue(request)).await? {
        Reply::Item(item) => Ok(item),
        other => panic!("enqueue replied {other:?}"),
    }
}

/// A `review` item onto #200 at `review`, dispatched: its lead runs on a
/// branch at the fork's head, told what it reviews.
pub(crate) async fn review_item(h: &Harness, head: &str, review: ReviewLevel) -> QueueItem {
    let mut asked = enqueue_request("review #200", "review", review);
    asked.onto = Some(OntoTarget::Pr(200));
    let item = enqueue(h, asked).await.expect("a fork's pull request");
    let onto = item.onto.as_deref().expect("frozen");
    assert!(onto.review_only && onto.is_fork(), "{onto:?}");
    assert_eq!(onto.head_sha, head);
    h.dispatch().await;
    let workspace = h.run(&item.id).await.workspace;
    assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), head);
    let told = &h.backend.requests().remove(0).instructions;
    assert!(told.contains("\n## Pull request under review\n"), "{told}");
    assert!(told.contains(FORK_PR), "{told}");
    item
}

/// The review lead completes, its one reviewer passing `head` from the
/// pull request's fork point.
async fn pass_review(h: &Harness, item: &QueueItem, head: &str) {
    let lead = h.running().await.remove(0);
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let workspace = h.run(&item.id).await.workspace;
    let base = git(&workspace, &["merge-base", "HEAD", "origin/main"]);
    let verdict = json!({"verdict": "pass", "head": head, "base": base, "findings": []});
    h.backend.complete_delegated(&reviewer, verdict);
    let passed = StageOutcome::Completed {
        summary: format!("Reviewed {FORK_PR} at {head}; checks green"),
        structured: Some(json!({"review": {"verdict": "pass", "reviewers": [reviewer.as_str()]}})),
    };
    h.settle_running(|_| passed.clone()).await;
    h.dispatch().await;
}

/// A succeeded review of #200 that passed `head`, with merges granted.
async fn reviewed_fork() -> (Harness, FakeGh, String, QueueItem) {
    let (h, gh, head) = fork_pull_request().await;
    grant_merge(&h).await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    pass_review(&h, &item, &head).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    (h, gh, head, item)
}

async fn grant_merge(h: &Harness) {
    let patch = RepoPatch {
        grant_merge: Some(true),
        ..RepoPatch::default()
    };
    let request = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch,
    };
    h.cli(request).await.expect("repo update");
}

fn request_merge(item: &QueueItem) -> Request {
    Request::RequestMerge {
        item: item.id.clone(),
        reason: Some("the operator said: merge #200".into()),
    }
}

fn merge_item(item: &QueueItem, ignore_checks: bool) -> Request {
    Request::MergeItem {
        item: item.id.clone(),
        ignore_checks,
        chat: false,
    }
}

async fn merges(h: &Harness, item: &QueueItem) -> Vec<MergeRequest> {
    h.ctx.store.lock().await.merges_for_item(&item.id).unwrap()
}

fn merge_of(reply: Result<Reply, ArchonError>) -> MergeRequest {
    match reply {
        Ok(Reply::Merge(merge)) => *merge,
        other => panic!("a merge request: {other:?}"),
    }
}

/// Every ref `origin` holds, as `<commit> <name>` lines.
fn refs_of(h: &Harness) -> String {
    git(
        &origin_of(h),
        &["for-each-ref", "--format=%(objectname) %(refname)"],
    )
}

/// Nothing went to the fork: `origin` holds the fork's head where it was,
/// and no `gh` call wrote to #200 other than the merge.
fn nothing_pushed_to_the_fork(h: &Harness, gh: &FakeGh, head: &str) {
    let refs = refs_of(h);
    assert!(
        refs.contains(&format!("{head} refs/pull/200/head")),
        "{refs}"
    );
    assert_eq!(pushed(&origin_of(h), "patch"), None, "{refs}");
    for call in gh.calls() {
        let writes = call.starts_with("pr edit") || call.starts_with("pr create");
        assert!(!(writes && call.contains("/pull/200")), "{call}");
    }
}

#[tokio::test]
async fn a_passed_review_of_a_fork_pull_request_lets_request_merge_merge_it_at_that_head() {
    let (h, gh, head, item) = reviewed_fork().await;
    let before = refs_of(&h);

    let merge = merge_of(h.orchestrator(request_merge(&item)).await);

    assert!(
        matches!(merge.state, MergeState::Merged { .. }),
        "{merge:?}"
    );
    assert_eq!(
        (merge.pr_url.as_str(), merge.head.as_str()),
        (FORK_PR, head.as_str())
    );
    let merges: Vec<String> = gh
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("pr merge"))
        .collect();
    let pinned = format!("pr merge {FORK_PR} --match-head-commit {head} --squash");
    assert_eq!(merges, [pinned]);
    assert!(gh.merged());
    assert_eq!(refs_of(&h), before, "the review pushed nothing");
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

#[tokio::test]
async fn a_head_that_moved_after_the_review_is_never_merged() {
    let (h, gh, head, item) = reviewed_fork().await;
    let moved = contributor_commit(&h, "later.txt", "pushed after the review\n");
    gh.show(&moved, "MERGEABLE", green());

    let refused = h.orchestrator(request_merge(&item)).await.unwrap_err();
    let why = refused.to_string();
    assert!(
        why.contains("moved to") && why.contains(&head[..7]),
        "{why}"
    );
    assert!(why.contains(&moved[..7]), "{why}");

    let merge = merge_of(h.cli(merge_item(&item, false)).await);
    let MergeState::Refused { reason } = &merge.state else {
        panic!("the operator's merge is refused too: {merge:?}");
    };
    assert!(reason.contains("moved to"), "{reason}");
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr merge")));
}

/// A base rewritten after the review adds commits no reviewer read to the
/// pull request, though its head is unchanged: the merge is refused.
#[tokio::test]
async fn a_base_rewritten_after_the_review_is_never_merged() {
    let (h, gh, head, item) = reviewed_fork().await;
    rewrite_base(&h, &gh, &head);

    let merge = merge_of(h.cli(merge_item(&item, false)).await);

    let MergeState::Refused { reason } = &merge.state else {
        panic!("the merge is refused: {merge:?}");
    };
    assert!(reason.contains("no longer holds"), "{reason}");
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr merge")));
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// A refresh would refreeze or merge the moved head under the old review:
/// it is refused, the frozen head stays, and the merge stays refused.
#[tokio::test]
async fn a_review_item_is_never_refreshed_onto_a_moved_head() {
    let (h, gh, head, item) = reviewed_fork().await;
    let moved = contributor_commit(&h, "later.txt", "pushed after the review\n");
    gh.show(&moved, "MERGEABLE", green());

    let refresh = Request::RefreshItem {
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        stage_timeouts: Default::default(),
    };
    let refused = h.orchestrator(refresh).await.unwrap_err().to_string();
    assert!(refused.contains("queue a new `review` item"), "{refused}");
    assert!(refused.contains(&head), "{refused}");

    let now = h.item(&item.id).await;
    assert_eq!(now.onto.as_deref().unwrap().head_sha, head, "still frozen");
    assert!(h.orchestrator(request_merge(&item)).await.is_err());
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr merge")));
    nothing_pushed_to_the_fork(&h, &gh, &moved);
}

#[tokio::test]
async fn another_s_pull_request_merges_only_with_its_checks_green() {
    let (h, gh, head, item) = reviewed_fork().await;
    let red = json!([{"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "FAILURE"}]);
    gh.show(&head, "MERGEABLE", red);

    let merge = merge_of(h.cli(merge_item(&item, true)).await);

    let MergeState::Refused { reason } = &merge.state else {
        panic!("refused: {merge:?}");
    };
    assert!(
        reason.contains("merges only with every check green"),
        "{reason}"
    );
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr merge")));
}

#[tokio::test]
async fn the_question_for_another_s_red_pull_request_offers_no_check_override() {
    let (h, gh, head, item) = reviewed_fork().await;
    let red = json!([{"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "FAILURE"}]);
    gh.show(&head, "MERGEABLE", red);

    let asked = merge_of(h.orchestrator(request_merge(&item)).await);

    assert_eq!(asked.state, MergeState::AwaitingOperator);
    let MergeAuthority::Confirmed { question, .. } = &asked.authority else {
        panic!("asked: {asked:?}");
    };
    let question = h.ctx.store.lock().await.question(question).unwrap();
    assert_eq!(question.options, ["yes", "no"]);
    assert!(
        !question.text.contains("ignore-checks"),
        "{}",
        question.text
    );
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr merge")));
}

/// A check that fails while the merge method is read stops the merge: the
/// checks are read last, just before `gh pr merge`.
#[tokio::test]
async fn a_check_that_fails_just_before_the_merge_stops_it() {
    let (h, gh, _head, item) = reviewed_fork().await;
    let red = json!([{"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "FAILURE"}]);
    gh.checks_after_repo_view(&red);

    let merge = merge_of(h.cli(merge_item(&item, false)).await);

    let MergeState::Refused { reason } = &merge.state else {
        panic!("refused: {merge:?}");
    };
    assert!(reason.contains("1 failed (ci)"), "{reason}");
    assert!(gh.calls().iter().any(|c| c.starts_with("repo view")));
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr merge")));
}

/// Under `grant_merge`, a request made while checks run waits for them, as
/// for Archon's own pull requests, and merges once they are green.
#[tokio::test]
async fn a_granted_merge_of_a_reviewed_pull_request_waits_for_pending_checks() {
    let (h, gh, head, item) = reviewed_fork().await;
    let running = json!([{"__typename": "CheckRun", "name": "ci", "status": "IN_PROGRESS", "conclusion": null}]);
    gh.show(&head, "MERGEABLE", running);
    let waiting = merge_of(h.orchestrator(request_merge(&item)).await);
    assert_eq!(waiting.state, MergeState::AwaitingChecks);

    coordination::reconcile(&h.ctx).await.unwrap();
    let [still] = merges(&h, &item).await.try_into().expect("one request");
    assert_eq!(still.state, MergeState::AwaitingChecks, "still pending");
    assert!(!gh.merged());

    gh.show(&head, "MERGEABLE", green());
    coordination::reconcile(&h.ctx).await.unwrap();
    let [done] = merges(&h, &item)
        .await
        .try_into()
        .expect("the same request");
    assert_eq!(
        (&done.id, done.state.kind()),
        (&waiting.id, "merged"),
        "{done:?}"
    );
    assert!(gh.merged());
}

#[tokio::test]
async fn a_review_item_without_a_review_on_record_merges_nothing() {
    let (h, gh, head) = fork_pull_request().await;
    grant_merge(&h).await;
    let item = review_item(&h, &head, ReviewLevel::None).await;
    let read = StageOutcome::Completed {
        summary: "Read it; checks green".into(),
        structured: None,
    };
    h.settle_running(|_| read.clone()).await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");

    let refused = h.orchestrator(request_merge(&item)).await.unwrap_err();

    assert!(
        refused
            .to_string()
            .contains("holds no review that passed it"),
        "{refused}"
    );
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr merge")));
}

#[tokio::test]
async fn a_review_whose_branch_moved_off_the_frozen_head_is_refused() {
    let (h, gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    let lead = h.running().await.remove(0);
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let named = json!({"review": {"verdict": "pass", "reviewers": [reviewer.as_str()]}});
    let changed = shipped_by(&h, &lead, "Fixed it while reviewing", named).await;
    let StageOutcome::Completed {
        structured: Some(made),
        ..
    } = &changed
    else {
        panic!("a change: {changed:?}");
    };
    let fork = git(&origin_of(&h), &["rev-parse", "main"]);
    let verdict = json!({"verdict": "pass", "head": made["commit"], "base": fork, "findings": []});
    h.backend.complete_delegated(&reviewer, verdict);
    h.settle_running(|_| changed.clone()).await;
    h.dispatch().await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("refused: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains("a review item commits nothing"), "{error}");
    assert!(error.contains(&head), "{error}");
    let moved = made["commit"].as_str().unwrap();
    assert!(
        error.contains(&format!("queue a new review item at {moved}")),
        "{error}"
    );
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// Local base refs are the worktree's to move: a review counts as whole only
/// from the fork `origin`'s base gives, so a reviewer of the tail alone,
/// after both base refs were moved to the first commit, passes nothing.
#[tokio::test]
async fn a_review_of_the_tail_after_the_base_refs_moved_passes_nothing() {
    let (h, gh, first) = fork_pull_request().await;
    let second = contributor_commit(&h, "second.txt", "the contributor's second commit\n");
    gh.show(&second, "MERGEABLE", green());
    grant_merge(&h).await;
    let item = review_item(&h, &second, ReviewLevel::Standard).await;
    let workspace = h.run(&item.id).await.workspace;
    for base in ["refs/heads/main", "refs/remotes/origin/main"] {
        git(&workspace, &["update-ref", base, &first]);
    }

    let lead = h.running().await.remove(0);
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let tail = json!({"verdict": "pass", "head": second, "base": first, "findings": []});
    h.backend.complete_delegated(&reviewer, tail);
    let passed = StageOutcome::Completed {
        summary: format!("Reviewed {FORK_PR} at {second}; checks green"),
        structured: Some(json!({"review": {"verdict": "pass", "reviewers": [reviewer.as_str()]}})),
    };
    h.settle_running(|_| passed.clone()).await;
    h.dispatch().await;

    let owed = crate::review_final_read::owed_final_read(&h, &item.id).await;
    assert!(owed.contains("read only from"), "{owed}");
    assert!(h.orchestrator(request_merge(&item)).await.is_err());
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr merge")));
    nothing_pushed_to_the_fork(&h, &gh, &second);
}

/// The fork comes from the base GitHub shows for the pull request, so
/// `origin`'s push URL naming a mirror whose base holds the first commit
/// does not let a reviewer of the tail alone pass the whole.
#[tokio::test]
async fn a_review_of_the_tail_against_a_mirror_s_base_passes_nothing() {
    let (h, gh, first) = fork_pull_request().await;
    let second = contributor_commit(&h, "second.txt", "the contributor's second commit\n");
    gh.show(&second, "MERGEABLE", green());
    grant_merge(&h).await;
    let item = review_item(&h, &second, ReviewLevel::Standard).await;
    let mirror = h.dir.path().join("mirror.git");
    let (origin, mirrored) = (origin_of(&h), mirror.to_str().unwrap().to_owned());
    git(
        h.dir.path(),
        &[
            "clone",
            "--quiet",
            "--mirror",
            origin.to_str().unwrap(),
            &mirrored,
        ],
    );
    git(&mirror, &["update-ref", "refs/heads/main", &first]);
    git(&h.repo, &["config", "remote.origin.pushurl", &mirrored]);

    let lead = h.running().await.remove(0);
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let tail = json!({"verdict": "pass", "head": second, "base": first, "findings": []});
    h.backend.complete_delegated(&reviewer, tail);
    let passed = StageOutcome::Completed {
        summary: format!("Reviewed {FORK_PR} at {second}; checks green"),
        structured: Some(json!({"review": {"verdict": "pass", "reviewers": [reviewer.as_str()]}})),
    };
    h.settle_running(|_| passed.clone()).await;
    h.dispatch().await;

    let owed = crate::review_final_read::owed_final_read(&h, &item.id).await;
    assert!(owed.contains("read only from"), "{owed}");
    assert!(h.orchestrator(request_merge(&item)).await.is_err());
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr merge")));
}

/// A reviewer that names no base may have read only a tail a local base ref
/// pointed it to: its pass of a whole pull request counts for nothing.
#[tokio::test]
async fn a_pass_of_a_whole_pull_request_naming_no_base_passes_nothing() {
    let (h, gh, head) = fork_pull_request().await;
    grant_merge(&h).await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;

    let lead = h.running().await.remove(0);
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let unbased = json!({"verdict": "pass", "head": head, "findings": []});
    h.backend.complete_delegated(&reviewer, unbased);
    let passed = StageOutcome::Completed {
        summary: format!("Reviewed {FORK_PR} at {head}; checks green"),
        structured: Some(json!({"review": {"verdict": "pass", "reviewers": [reviewer.as_str()]}})),
    };
    h.settle_running(|_| passed.clone()).await;
    h.dispatch().await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("refused: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains("without naming the base"), "{error}");
    assert!(h.orchestrator(request_merge(&item)).await.is_err());
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr merge")));
}

/// A pull request retargeted, while its review runs, to a branch whose head
/// sits inside the change: a review of the tail from there passes nothing.
#[tokio::test]
async fn a_review_of_the_tail_against_a_retargeted_base_passes_nothing() {
    let (h, gh, first) = fork_pull_request().await;
    let second = contributor_commit(&h, "second.txt", "the contributor's second commit\n");
    gh.show(&second, "MERGEABLE", green());
    grant_merge(&h).await;
    let item = review_item(&h, &second, ReviewLevel::Standard).await;
    gh.headed(
        200,
        &json!({
            "id": "PR_node200",
            "number": 200,
            "url": FORK_PR,
            "state": "OPEN",
            "headRefName": "patch",
            "headRefOid": second,
            "baseRefName": "staged",
            "baseRefOid": first,
            "isCrossRepository": true,
            "headRepository": {"name": "r"},
            "headRepositoryOwner": {"login": "contributor"},
        }),
    );

    let lead = h.running().await.remove(0);
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let tail = json!({"verdict": "pass", "head": second, "base": first, "findings": []});
    h.backend.complete_delegated(&reviewer, tail);
    let passed = StageOutcome::Completed {
        summary: format!("Reviewed {FORK_PR} at {second}; checks green"),
        structured: Some(json!({"review": {"verdict": "pass", "reviewers": [reviewer.as_str()]}})),
    };
    h.settle_running(|_| passed.clone()).await;
    h.dispatch().await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Failed { .. }), "{state:?}");
    assert!(h.orchestrator(request_merge(&item)).await.is_err());
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr merge")));
}

/// An item that `depends_on` the passed review, dispatched: its branch
/// starts at the reviewed head, beneath which it is told to change nothing.
pub(crate) async fn stacked_on(h: &Harness, review: &QueueItem, head: &str) -> QueueItem {
    let mut asked = enqueue_request("build on #200", "direct", ReviewLevel::None);
    asked.depends_on = vec![review.id.clone()];
    let item = enqueue(h, asked).await.expect("stacked");
    h.dispatch().await;
    let workspace = h.run(&item.id).await.workspace;
    assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), head);
    let requests = h.backend.requests();
    let told = &requests.last().unwrap().instructions;
    assert!(
        told.contains("## Stacked on a reviewed pull request"),
        "{told}"
    );
    item
}

/// The stacked item's stage completes with `commit` having shaped its worktree.
pub(crate) async fn settle_stacked(
    h: &Harness,
    item: &QueueItem,
    commit: impl FnOnce(&std::path::Path),
) {
    let workspace = h.run(&item.id).await.workspace;
    commit(&workspace);
    let made = StageOutcome::Completed {
        summary: "Built on #200; cargo test passes".into(),
        structured: Some(record(&workspace)),
    };
    h.settle_running(|_| made.clone()).await;
    h.dispatch().await;
}

/// One more commit in `workspace` under the repository's git identity.
pub(crate) fn own_commit(workspace: &std::path::Path) {
    own_commit_named(workspace, "own.txt");
}

/// [`own_commit`], writing `file`.
fn own_commit_named(workspace: &std::path::Path, file: &str) {
    std::fs::write(workspace.join(file), "built on the patch\n").unwrap();
    git(workspace, &["add", file]);
    git(
        workspace,
        &["commit", "--quiet", "-m", "Build on the patch"],
    );
}

#[tokio::test]
async fn a_stack_on_reviewed_fork_commits_ships_them_unchanged_in_a_pull_request_of_its_own() {
    let (h, gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;

    settle_stacked(&h, &item, own_commit).await;

    let state = h.state(&item.id).await;
    let QueueState::Succeeded { summary, .. } = &state else {
        panic!("the stack ships: {state:?}");
    };
    assert!(
        summary.contains("https://github.com/o/r/pull/1"),
        "{summary}"
    );
    let run = h.run(&item.id).await;
    let shipped = pushed(&origin_of(&h), &run.branch).expect("its own branch");
    git(
        &origin_of(&h),
        &["merge-base", "--is-ancestor", &head, &shipped],
    );
    assert!(
        gh.calls()
            .iter()
            .any(|c| c.starts_with("pr create --base main"))
    );
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// `get_item` shows an item started at a passed review's head as stacked
/// on that pull request, as it builds on its commits.
#[tokio::test]
async fn a_stack_on_a_passed_review_is_shown_stacked_on_its_pull_request() {
    let (h, _gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;

    let asked = Request::GetItem {
        item: item.id.clone(),
    };
    let Reply::ItemDetail(detail) = h.cli(asked).await.expect("get_item") else {
        panic!("get_item replied no detail");
    };
    let [
        DependencyLink::Stacks {
            item: on,
            branch,
            pull_request: Some(pr),
            merged: false,
            closed: false,
        },
    ] = detail.dependencies.as_slice()
    else {
        panic!("stacked on #200: {:?}", detail.dependencies);
    };
    assert_eq!((on, branch.as_str()), (&review.id, "patch"));
    assert_eq!(pr.url(), FORK_PR);
}

/// An item after one that built on a passed review but shipped nothing only
/// waited for it: it starts from the base, carries none of the review's
/// commits, and its delivery is not held to that review.
#[tokio::test]
async fn an_item_after_a_review_stack_that_shipped_nothing_is_not_held_to_the_review() {
    let (h, gh, head, review) = reviewed_fork().await;
    let first = stacked_on(&h, &review, &head).await;
    let unchanged = StageOutcome::Completed {
        summary: "Measured on #200; nothing to change".into(),
        structured: Some(json!({"no_change": {"reason": "measured only"}})),
    };
    h.settle_running(|_| unchanged.clone()).await;
    h.dispatch().await;
    let state = h.state(&first.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");

    let mut asked = enqueue_request("after the measurement", "direct", ReviewLevel::None);
    asked.depends_on = vec![first.id.clone()];
    let after = enqueue(&h, asked).await.expect("waits for it");
    h.dispatch().await;
    let workspace = h.run(&after.id).await.workspace;
    let base = git(&origin_of(&h), &["rev-parse", "main"]);
    assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), base);
    settle_stacked(&h, &after, own_commit).await;

    let state = h.state(&after.id).await;
    let QueueState::Succeeded { summary, .. } = &state else {
        panic!("it ships on its own: {state:?}");
    };
    assert!(
        summary.contains("https://github.com/o/r/pull/1"),
        "{summary}"
    );
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

#[tokio::test]
async fn a_review_a_running_stack_depends_on_is_never_retried() {
    let (h, gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;

    let retry = Request::RetryItem {
        item: review.id.clone(),
        model_plan: None,
        model_reasons: None,
        fresh: false,
        brief_append: None,
        stage_timeouts: Default::default(),
    };
    let refused = h.cli(retry).await.expect_err("the pass stays on record");

    assert!(
        refused.to_string().contains(&item.id.to_string()),
        "{refused}"
    );
    assert!(matches!(
        h.state(&review.id).await,
        QueueState::Succeeded { .. }
    ));
    settle_stacked(&h, &item, own_commit).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

#[tokio::test]
async fn a_stack_that_rewrites_the_contributor_s_commit_is_refused() {
    let (h, gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;

    settle_stacked(&h, &item, |workspace| {
        std::fs::write(workspace.join("patch.txt"), "reworded by Archon\n").unwrap();
        git(
            workspace,
            &["commit", "--quiet", "--amend", "-am", "patch.txt, reworded"],
        );
        own_commit(workspace);
    })
    .await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("refused: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains(&format!("does not hold {head}")), "{error}");
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr create")));
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// One commit in `workspace` by `other@example.com`, whom no review passed.
fn other_commit(workspace: &std::path::Path) {
    std::fs::write(workspace.join("other.txt"), "someone else\n").unwrap();
    git(workspace, &["add", "other.txt"]);
    let identity = [
        "-c",
        "user.name=Other",
        "-c",
        "user.email=other@example.com",
    ];
    let commit = [&identity[..], &["commit", "--quiet", "-m", "Other"]].concat();
    git(workspace, &commit);
}

#[tokio::test]
async fn a_stack_carrying_another_foreign_commit_is_refused() {
    let (h, gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;

    settle_stacked(&h, &item, |workspace| {
        own_commit(workspace);
        other_commit(workspace);
    })
    .await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("refused: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains("other@example.com"), "{error}");
    assert!(
        !error.contains(CONTRIBUTOR),
        "the reviewed commit is not foreign: {error}"
    );
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr create")));
}

#[tokio::test]
async fn a_stack_carrying_a_foreign_commit_a_remote_branch_holds_is_refused() {
    let (h, gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;

    settle_stacked(&h, &item, |workspace| {
        other_commit(workspace);
        git(
            workspace,
            &["update-ref", "refs/remotes/origin/unrelated", "HEAD"],
        );
        own_commit(workspace);
    })
    .await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("refused: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains("other@example.com"), "{error}");
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr create")));
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// An item queued on a shipped stack on #200, started from that stack's head.
async fn second_level(h: &Harness, gh: &FakeGh, head: &str, review: &QueueItem) -> QueueItem {
    let first = stacked_on(h, review, head).await;
    settle_stacked(h, &first, own_commit).await;
    assert!(matches!(
        h.state(&first.id).await,
        QueueState::Succeeded { .. }
    ));
    let mut asked = enqueue_request("build on the stack", "direct", ReviewLevel::None);
    asked.depends_on = vec![first.id.clone()];
    let second = enqueue(h, asked).await.expect("stacked again");
    h.dispatch().await;
    let workspace = h.run(&second.id).await.workspace;
    let shipped = pushed(&origin_of(h), &h.run(&first.id).await.branch).expect("shipped");
    assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), shipped);
    assert_eq!(
        gh.calls()
            .iter()
            .filter(|c| c.starts_with("pr create"))
            .count(),
        1
    );
    second
}

/// A stack on a stack stays held to the review it carries when its parent is
/// retried while it runs: the fork it made still holds the reviewed commits,
/// so a foreign commit on the parent's branch is still refused.
#[tokio::test]
async fn a_stack_on_a_stack_stays_held_to_its_review_when_the_parent_is_retried() {
    let (h, gh, head, review) = reviewed_fork().await;
    let second = second_level(&h, &gh, &head, &review).await;
    let first = h.item(&second.dependencies[0]).await;
    let parent_branch = h.run(&first.id).await.branch;
    let retry = Request::RetryItem {
        item: first.id.clone(),
        model_plan: None,
        model_reasons: None,
        fresh: false,
        brief_append: None,
        stage_timeouts: Default::default(),
    };
    h.cli(retry)
        .await
        .expect("a shipped stack parent is retried");
    h.dispatch().await;
    let runs = h.ctx.store.lock().await.runs_for_item(&first.id).unwrap();
    let rerun = runs.last().expect("a second run");
    assert!(!rerun.shipped, "its newest run has shipped nothing yet");

    let workspace = h.run(&second.id).await.workspace;
    other_commit(&workspace);
    let to = format!("HEAD:refs/heads/{parent_branch}");
    git(&workspace, &["push", "--quiet", "origin", &to]);
    own_commit_named(&workspace, "next.txt");
    let run = h.run(&second.id).await.id;
    let stage = h.running().await.into_iter().find(|s| s.run == run);
    let agent = stage.and_then(|s| s.aether_agent).expect("the stack runs");
    let made = StageOutcome::Completed {
        summary: "Built on the stack; cargo test passes".into(),
        structured: Some(record(&workspace)),
    };
    executor::stage_settled(&h.ctx, &agent, made).await.unwrap();
    h.dispatch().await;

    let QueueState::Failed { error, .. } = h.state(&second.id).await else {
        panic!("refused: {:?}", h.state(&second.id).await);
    };
    assert!(error.contains("other@example.com"), "{error}");
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// The running stage of `item`'s newest run completes with `commit` having
/// shaped its worktree; other running items are left as they are.
async fn settle_one(h: &Harness, item: &QueueItem, commit: impl FnOnce(&std::path::Path)) {
    let run = newest_run(h, item).await;
    commit(&run.workspace);
    let made = StageOutcome::Completed {
        summary: "Built it; cargo test passes".into(),
        structured: Some(record(&run.workspace)),
    };
    settle_one_with(h, item, made).await;
}

/// The running stage of `item`'s newest run completes with `outcome`.
async fn settle_one_with(h: &Harness, item: &QueueItem, outcome: StageOutcome) {
    let run = newest_run(h, item).await;
    let stage = h.running().await.into_iter().find(|s| s.run == run.id);
    let agent = stage.and_then(|s| s.aether_agent).expect("the item runs");
    executor::stage_settled(&h.ctx, &agent, outcome)
        .await
        .unwrap();
    h.dispatch().await;
}

async fn newest_run(h: &Harness, item: &QueueItem) -> archon_core::run::PipelineRun {
    let runs = h.ctx.store.lock().await.runs_for_item(&item.id).unwrap();
    runs.into_iter().last().expect("the item ran")
}

fn no_change() -> StageOutcome {
    StageOutcome::Completed {
        summary: "Nothing to change".into(),
        structured: Some(json!({"no_change": {"reason": "already done"}})),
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

/// A stack three deep on a review stays held to it when the stack it forked
/// from was retried fresh after its own parent needed no change, and so
/// recorded no parent since: the fork the item made
/// still carries the reviewed commits, so a foreign commit is still refused.
#[tokio::test]
async fn a_deep_stack_stays_held_to_its_review_when_its_ancestors_are_retried() {
    let (h, gh, head, review) = reviewed_fork().await;
    let second = second_level(&h, &gh, &head, &review).await;
    let first = h.item(&second.dependencies[0]).await;
    settle_one(&h, &second, |w| own_commit_named(w, "second.txt")).await;
    let mut asked = enqueue_request("build on both", "direct", ReviewLevel::None);
    asked.depends_on = vec![second.id.clone()];
    let third = enqueue(&h, asked).await.expect("stacked a third time");
    h.dispatch().await;
    let second_branch = h.run(&second.id).await.branch;

    h.cli(retry(&first, true))
        .await
        .expect("first retried fresh");
    h.dispatch().await;
    settle_one_with(&h, &first, no_change()).await;
    h.cli(retry(&second, true))
        .await
        .expect("second retried fresh");
    h.dispatch().await;
    let recorded = h.ctx.store.lock().await.stack_parents(&second.id).unwrap();
    assert!(recorded.is_empty(), "second forked anew: {recorded:?}");

    let workspace = h.run(&third.id).await.workspace;
    other_commit(&workspace);
    let to = format!("HEAD:refs/heads/{second_branch}");
    git(&workspace, &["push", "--quiet", "origin", &to]);
    settle_one(&h, &third, |w| own_commit_named(w, "third.txt")).await;

    let QueueState::Failed { error, .. } = h.state(&third.id).await else {
        panic!("refused: {:?}", h.state(&third.id).await);
    };
    assert!(error.contains("other@example.com"), "{error}");
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// An item that only waited for a stack on a review, which needed no change,
/// is not held to that review when the stack is retried and delivers a
/// branch while the item runs: it forked from the base and carries none of it.
#[tokio::test]
async fn an_item_that_only_waited_is_not_held_to_a_review_its_parent_built_on_later() {
    let (h, _gh, head, review) = reviewed_fork().await;
    let first = stacked_on(&h, &review, &head).await;
    settle_one_with(&h, &first, no_change()).await;
    let state = h.state(&first.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let mut asked = enqueue_request("after the stack", "direct", ReviewLevel::None);
    asked.depends_on = vec![first.id.clone()];
    let after = enqueue(&h, asked).await.expect("queued after it");
    h.dispatch().await;
    let workspace = h.run(&after.id).await.workspace;
    let base = git(&origin_of(&h), &["rev-parse", "main"]);
    assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), base);

    h.cli(retry(&first, false))
        .await
        .expect("the parent is retried");
    h.dispatch().await;
    settle_one(&h, &first, own_commit).await;
    let state = h.state(&first.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    settle_one(&h, &after, |w| own_commit_named(w, "after.txt")).await;

    let state = h.state(&after.id).await;
    assert!(
        matches!(state, QueueState::Succeeded { .. }),
        "not held to #200's review: {state:?}"
    );
}

/// An item stacked on one that only waited for a stack on a review carries
/// none of the reviewed commits, so its delivery is not held to that review:
/// the ancestry is followed through recorded forks, never ordering edges.
#[tokio::test]
async fn a_stack_on_an_item_that_only_waited_for_a_review_stack_is_not_held_to_it() {
    let (h, gh, head, review) = reviewed_fork().await;
    let first = stacked_on(&h, &review, &head).await;
    settle_one_with(&h, &first, no_change()).await;
    let mut asked = enqueue_request("after the measurement", "direct", ReviewLevel::None);
    asked.depends_on = vec![first.id.clone()];
    let after = enqueue(&h, asked).await.expect("waits for it");
    h.dispatch().await;
    let base = git(&origin_of(&h), &["rev-parse", "main"]);
    let workspace = h.run(&after.id).await.workspace;
    assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), base);
    settle_stacked(&h, &after, own_commit).await;
    let state = h.state(&after.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");

    let mut asked = enqueue_request("on top of it", "direct", ReviewLevel::None);
    asked.depends_on = vec![after.id.clone()];
    let top = enqueue(&h, asked).await.expect("stacked on it");
    h.dispatch().await;
    let shipped = pushed(&origin_of(&h), &h.run(&after.id).await.branch).expect("shipped");
    let workspace = h.run(&top.id).await.workspace;
    assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), shipped);
    settle_stacked(&h, &top, |w| own_commit_named(w, "top.txt")).await;

    let state = h.state(&top.id).await;
    let QueueState::Succeeded { summary, .. } = &state else {
        panic!("not held to #200's review: {state:?}");
    };
    assert!(
        summary.contains("https://github.com/o/r/pull/2"),
        "{summary}"
    );
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// An item that checks no branch out only waits for a passed review: it
/// never starts on the reviewed head, so it is not shown stacked on it.
#[tokio::test]
async fn a_read_only_item_after_a_passed_review_only_waits_for_it() {
    let (h, _gh, _head, review) = reviewed_fork().await;
    let mut asked = enqueue_request("ask about #200", "ask", ReviewLevel::None);
    asked.depends_on = vec![review.id.clone()];
    let item = enqueue(&h, asked).await.expect("queued after the review");

    let shown = Request::GetItem {
        item: item.id.clone(),
    };
    let Reply::ItemDetail(detail) = h.cli(shown).await.expect("get_item") else {
        panic!("get_item replied no detail");
    };
    let waits = DependencyLink::Waits {
        item: review.id.clone(),
    };
    assert_eq!(detail.dependencies, vec![waits]);
}

/// A passed review added after an item's branch stacked on a parent's pull
/// request never supplied that fork: an ordinary retry keeps to the branch.
#[tokio::test]
async fn a_review_added_after_a_branch_stacked_leaves_its_fork() {
    let (h, _gh, _head, review) = reviewed_fork().await;
    let asked = enqueue_request("parent", "direct", ReviewLevel::None);
    let parent = enqueue(&h, asked).await.expect("queued");
    h.dispatch().await;
    settle_stacked(&h, &parent, own_commit).await;
    let state = h.state(&parent.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let mut asked = enqueue_request("child", "direct", ReviewLevel::None);
    asked.depends_on = vec![parent.id.clone()];
    let child = enqueue(&h, asked).await.expect("stacked");
    h.dispatch().await;
    let started = h.run(&child.id).await;
    let cancel = Request::CancelItem {
        item: child.id.clone(),
        reason: None,
    };
    h.cli(cancel).await.expect("cancelled");
    let patch = ItemPatch {
        add_depends_on: vec![review.id.clone()],
        ..ItemPatch::default()
    };
    let update = Request::UpdateItem {
        item: child.id.clone(),
        patch,
    };
    h.cli(update).await.expect("a passed review added");

    h.cli(retry(&child, false)).await.expect("retried");
    h.dispatch().await;
    let state = h.state(&child.id).await;
    assert_eq!(state.kind(), "running", "{state:?}");
    let again = newest_run(&h, &child).await;
    assert_ne!(again.id, started.id, "a new run");
    assert_eq!(again.branch, started.branch, "on the branch it forked");
    // Its agent and `get_item` go by that fork too, not by the review added since.
    let requests = h.backend.requests();
    let told = &requests.last().expect("its stage was spawned").instructions;
    let stacked = told.contains("## Stacked on a reviewed pull request");
    assert!(!stacked, "its branch began on no review: {told}");
    let shown = Request::GetItem {
        item: child.id.clone(),
    };
    let Reply::ItemDetail(detail) = h.cli(shown).await.expect("get_item") else {
        panic!("get_item replied no detail");
    };
    let [
        DependencyLink::Stacks { item: on, .. },
        DependencyLink::Waits { item: waited },
    ] = detail.dependencies.as_slice()
    else {
        panic!("stacked on its parent only: {:?}", detail.dependencies);
    };
    assert_eq!((on, waited), (&parent.id, &review.id));
}

/// Forget what `item`'s branches recorded of their forks, as a branch forked
/// before forks were recorded has it.
async fn as_unrecorded(h: &Harness, item: &QueueItem) {
    let mut store = h.ctx.store.lock().await;
    let runs = store.runs_for_item(&item.id).unwrap();
    assert!(!runs.is_empty(), "a run started on the branch");
    let key = format!("stack_fork:{}", item.id);
    store.kv_delete(&key).unwrap();
    for run in &runs {
        let key = format!("stack_fork:{}@{}", item.id, run.branch);
        store.kv_delete(&key).unwrap();
        let left = store.branch_stack_fork(&item.id, &run.branch).unwrap();
        assert_eq!(left, None, "no record of `{}` is left", run.branch);
    }
}

/// The blocker `item` failed with.
async fn blocker(h: &Harness, item: &QueueItem) -> String {
    match h.state(&item.id).await {
        QueueState::Failed { error, .. } => error,
        other => panic!("refused: {other:?}"),
    }
}

/// A branch forked before forks were recorded, whose item depends on a passed
/// review, is given no review Archon picks for it now: nothing proves whether
/// it carries the reviewed commits. Its delivery and an ordinary retry are
/// refused, saying so; a fresh retry starts on the reviewed head, recorded.
#[tokio::test]
async fn an_unrecorded_branch_after_a_review_is_refused_until_retried_fresh() {
    let (h, gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;
    let first = h.run(&item.id).await;
    as_unrecorded(&h, &item).await;

    settle_stacked(&h, &item, own_commit).await;
    let error = blocker(&h, &item).await;
    assert!(error.contains("forked before Archon recorded"), "{error}");
    assert!(error.contains("--fresh"), "{error}");
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr create")));
    nothing_pushed_to_the_fork(&h, &gh, &head);

    h.cli(retry(&item, false)).await.expect("retried");
    h.dispatch().await;
    let error = blocker(&h, &item).await;
    assert!(error.contains("forked before Archon recorded"), "{error}");
    assert_eq!(newest_run(&h, &item).await.id, first.id, "no run started");

    h.cli(retry(&item, true)).await.expect("retried fresh");
    h.dispatch().await;
    let fresh = newest_run(&h, &item).await;
    assert_ne!(fresh.branch, first.branch, "a new branch");
    assert_eq!(git(&fresh.workspace, &["rev-parse", "HEAD"]), head);
    let store = h.ctx.store.lock().await;
    let fork = store.branch_stack_fork(&item.id, &fresh.branch).unwrap();
    let carried = fork.and_then(|fork| fork.review).expect("recorded");
    assert_eq!((&carried.item, carried.direct), (&review.id, true));
}

/// A refresh or restack fix delivers on its owner's branch, so what an
/// unrecorded branch may build on is searched through a fix to that owner: a
/// branch after a fix of a stack on a passed review is refused, where the
/// fix's own dependencies and rows alone name no review.
#[tokio::test]
async fn an_unrecorded_branch_after_a_fix_of_a_reviewed_stack_is_refused() {
    let (h, gh, head, review) = reviewed_fork().await;
    let owner = stacked_on(&h, &review, &head).await;
    settle_stacked(&h, &owner, own_commit).await;
    let shipped = h.state(&owner.id).await;
    assert!(
        matches!(shipped, QueueState::Succeeded { .. }),
        "{shipped:?}"
    );
    let asked = enqueue_request("refresh the stack", "direct", ReviewLevel::None);
    let fix = enqueue(&h, asked).await.expect("queued");
    h.dispatch().await;
    settle_one_with(&h, &fix, no_change()).await;
    let mut asked = enqueue_request("build after the refresh", "direct", ReviewLevel::None);
    asked.depends_on = vec![fix.id.clone()];
    let item = enqueue(&h, asked).await.expect("queued after the fix");
    h.dispatch().await;
    as_unrecorded(&h, &item).await;
    // What a refresh of the owner records: it worked on the owner's branch.
    let branch = h.run(&owner.id).await.branch;
    let target = json!({"owner": owner.id.to_string(), "branch": branch, "team": false});
    let key = format!("restack_target:{}", fix.id);
    let mut store = h.ctx.store.lock().await;
    store.kv_set(&key, &target.to_string()).unwrap();
    let recorded = store.stack_fix(&fix.id).unwrap().expect("a fix");
    assert_eq!(recorded.owner, owner.id, "the fix answers for the stack");
    drop(store);

    settle_one(&h, &item, own_commit).await;
    let error = blocker(&h, &item).await;
    assert!(error.contains("forked before Archon recorded"), "{error}");
    let named = format!("review item {}", review.id);
    assert!(error.contains(&named), "found through the fix: {error}");
    let calls = gh.calls();
    let created = calls.iter().filter(|c| c.starts_with("pr create"));
    assert_eq!(created.count(), 1, "only the stack's own pull request");
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// Of two review items of one pull request, only the one that passed and
/// whose head the item starts from is shown stacked on.
#[tokio::test]
async fn only_the_passed_review_of_a_pull_request_is_shown_stacked_on() {
    let (h, _gh, _head, review) = reviewed_fork().await;
    let mut again = enqueue_request("review #200 again", "review", ReviewLevel::Standard);
    again.onto = Some(OntoTarget::Pr(200));
    let again = enqueue(&h, again).await.expect("a second review");
    let mut asked = enqueue_request("on both reviews", "direct", ReviewLevel::None);
    asked.depends_on = vec![review.id.clone(), again.id.clone()];
    let item = enqueue(&h, asked).await.expect("queued after both");

    let shown = Request::GetItem {
        item: item.id.clone(),
    };
    let Reply::ItemDetail(detail) = h.cli(shown).await.expect("get_item") else {
        panic!("get_item replied no detail");
    };
    let [DependencyLink::Stacks { item: on, .. }, other] = detail.dependencies.as_slice() else {
        panic!("stacked on the passed review: {:?}", detail.dependencies);
    };
    assert_eq!(on, &review.id);
    assert!(
        !matches!(other, DependencyLink::Stacks { .. }),
        "the second review passed nothing: {other:?}"
    );
    assert_eq!(other.item(), &again.id);
}

#[tokio::test]
async fn a_stack_on_a_stack_on_a_reviewed_pull_request_ships() {
    let (h, gh, head, review) = reviewed_fork().await;
    let second = second_level(&h, &gh, &head, &review).await;

    settle_stacked(&h, &second, |workspace| {
        own_commit_named(workspace, "next.txt")
    })
    .await;

    let state = h.state(&second.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let shipped = pushed(&origin_of(&h), &h.run(&second.id).await.branch).expect("its branch");
    git(
        &origin_of(&h),
        &["merge-base", "--is-ancestor", &head, &shipped],
    );
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// A stack on a stack keeps the reviewed floor: a tracking ref exempts no
/// foreign commit there either.
#[tokio::test]
async fn a_stack_on_a_stack_carrying_a_foreign_commit_a_remote_ref_holds_is_refused() {
    let (h, gh, head, review) = reviewed_fork().await;
    let second = second_level(&h, &gh, &head, &review).await;

    settle_stacked(&h, &second, |workspace| {
        other_commit(workspace);
        git(
            workspace,
            &["update-ref", "refs/remotes/origin/unrelated", "HEAD"],
        );
        own_commit_named(workspace, "next.txt");
    })
    .await;

    let QueueState::Failed { error, .. } = h.state(&second.id).await else {
        panic!("refused: {:?}", h.state(&second.id).await);
    };
    assert!(error.contains("other@example.com"), "{error}");
    assert_eq!(
        gh.calls()
            .iter()
            .filter(|c| c.starts_with("pr create"))
            .count(),
        1
    );
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// A stack parent's branch on `origin` is no base: a foreign commit pushed
/// there is no more exempt than one in the worktree.
#[tokio::test]
async fn a_stack_on_a_stack_carrying_a_foreign_commit_its_parent_branch_holds_is_refused() {
    let (h, gh, head, review) = reviewed_fork().await;
    let second = second_level(&h, &gh, &head, &review).await;
    let parent_branch = h.run(&second.dependencies[0]).await.branch;

    settle_stacked(&h, &second, |workspace| {
        other_commit(workspace);
        let to = format!("HEAD:refs/heads/{parent_branch}");
        git(workspace, &["push", "--quiet", "origin", &to]);
        own_commit_named(workspace, "next.txt");
    })
    .await;

    let QueueState::Failed { error, .. } = h.state(&second.id).await else {
        panic!("refused: {:?}", h.state(&second.id).await);
    };
    assert!(error.contains("other@example.com"), "{error}");
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// A shipped stack on a stack is never restacked in place: a foreign commit
/// on its parent's branch is left for a refresh, told once, and not pushed.
#[tokio::test]
async fn a_moved_parent_of_a_shipped_stack_on_a_stack_is_not_merged_in_place() {
    let (h, gh, head, review) = reviewed_fork().await;
    let second = second_level(&h, &gh, &head, &review).await;
    settle_stacked(&h, &second, |workspace| {
        own_commit_named(workspace, "next.txt")
    })
    .await;
    let branch = h.run(&second.id).await.branch;
    let shipped = pushed(&origin_of(&h), &branch).expect("its branch");

    let parent = h.run(&second.dependencies[0]).await.branch;
    let outsider = h.dir.path().join("outsider");
    let (from, to) = (origin_of(&h), outsider.to_str().unwrap().to_owned());
    let clone = [
        "clone",
        "--quiet",
        "--branch",
        &parent,
        from.to_str().unwrap(),
        &to,
    ];
    git(h.dir.path(), &clone);
    other_commit(&outsider);
    git(&outsider, &["push", "--quiet", "origin", &parent]);
    let moved = format!("{parent}:refs/heads/{parent}");
    git(&h.repo, &["fetch", "--quiet", &to, &moved]);
    for _ in 0..2 {
        coordination::reconcile(&h.ctx).await.unwrap();
    }

    assert_eq!(pushed(&origin_of(&h), &branch).as_deref(), Some(&*shipped));
    let held = h.notices(NotificationKind::Blocker).await;
    let told = held.iter().filter(|n| n.contains("queue refresh")).count();
    assert_eq!(told, 1, "{held:?}");
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// A shipped stack on a stack whose parent GitHub squash-merged into `main`,
/// its local branch since holding an unreviewed commit no delivery checked.
/// Returns that stack and the head it shipped.
async fn landed_under_a_foreign_commit() -> (Harness, FakeGh, String, QueueItem, String) {
    let (h, gh, head, review) = reviewed_fork().await;
    let second = second_level(&h, &gh, &head, &review).await;
    settle_stacked(&h, &second, |workspace| {
        own_commit_named(workspace, "next.txt")
    })
    .await;
    let branch = h.run(&second.id).await.branch;
    let shipped = pushed(&origin_of(&h), &branch).expect("its branch");

    let parent = h.run(&second.dependencies[0]).await;
    let outsider = h.dir.path().join("outsider");
    let (from, to) = (origin_of(&h), outsider.to_str().unwrap().to_owned());
    git(
        h.dir.path(),
        &["clone", "--quiet", from.to_str().unwrap(), &to],
    );
    let squashed = format!("origin/{}", parent.branch);
    git(&outsider, &["merge", "--quiet", "--squash", &squashed]);
    let identity = [
        "-c",
        "user.name=Maintainer",
        "-c",
        "user.email=m@example.com",
    ];
    git(
        &outsider,
        &[&identity[..], &["commit", "--quiet", "-m", "Squash"]].concat(),
    );
    git(&outsider, &["push", "--quiet", "origin", "main"]);
    let mut store = h.ctx.store.lock().await;
    let pr = store
        .run_pull_request(&parent.id)
        .unwrap()
        .expect("its pull request")
        .pr;
    store.kv_set(&format!("pr_settled:{pr}"), "MERGED").unwrap();
    drop(store);

    git(&outsider, &["checkout", "--quiet", &branch]);
    other_commit(&outsider);
    git(&h.repo, &["fetch", "--quiet", &to, &branch]);
    let reference = format!("refs/heads/{branch}");
    git(&h.repo, &["update-ref", &reference, "FETCH_HEAD"]);
    (h, gh, head, second, shipped)
}

/// The landing sweep merges a merged parent into no reviewed stack in place,
/// so an unreviewed commit on its local branch is never pushed by it.
#[tokio::test]
async fn a_landed_parent_of_a_reviewed_stack_is_not_merged_in_place() {
    let (h, gh, head, second, shipped) = landed_under_a_foreign_commit().await;
    for _ in 0..2 {
        coordination::reconcile(&h.ctx).await.unwrap();
    }

    let branch = h.run(&second.id).await.branch;
    assert_eq!(pushed(&origin_of(&h), &branch).as_deref(), Some(&*shipped));
    let held = h.notices(NotificationKind::Blocker).await;
    let told = held.iter().filter(|n| n.contains("queue refresh")).count();
    assert_eq!(told, 1, "{held:?}");
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// A refresh pushes no reviewed stack in place over its landed parent: the
/// refresh item's delivery is held to the review.
#[tokio::test]
async fn a_refresh_of_a_reviewed_stack_pushes_nothing_in_place() {
    let (h, gh, head, second, shipped) = landed_under_a_foreign_commit().await;
    coordination::reconcile(&h.ctx).await.unwrap();
    let refresh = Request::RefreshItem {
        item: second.id.clone(),
        model_plan: None,
        model_reasons: None,
        stage_timeouts: Default::default(),
    };
    let Reply::Item(refreshed) = h.orchestrator(refresh).await.expect("refreshed") else {
        panic!("refresh replied no item");
    };

    assert_ne!(refreshed.id, second.id, "a refresh item is queued");
    let branch = h.run(&second.id).await.branch;
    assert_eq!(pushed(&origin_of(&h), &branch).as_deref(), Some(&*shipped));
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// Local base refs are the worktree's to move: only `origin`'s base head,
/// read at delivery, exempts a commit from the identity check.
#[tokio::test]
async fn a_stack_whose_base_refs_were_moved_over_a_foreign_commit_is_refused() {
    let (h, gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;

    settle_stacked(&h, &item, |workspace| {
        other_commit(workspace);
        for base in ["refs/heads/main", "refs/remotes/origin/main"] {
            git(workspace, &["update-ref", base, "HEAD"]);
        }
        own_commit(workspace);
    })
    .await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("refused: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains("other@example.com"), "{error}");
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr create")));
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// One commit on `origin`'s `main` from a clone of its own; the harness
/// repository's `main` stays where it was.
fn advance_origin(h: &Harness) -> String {
    let clone = h.dir.path().join("upstream");
    let origin = origin_of(h);
    let (from, into) = (origin.to_str().unwrap(), clone.to_str().unwrap());
    git(h.dir.path(), &["clone", "--quiet", from, into]);
    std::fs::write(clone.join("upstream.txt"), "upstream\n").unwrap();
    git(&clone, &["add", "upstream.txt"]);
    git(&clone, &["commit", "--quiet", "-m", "Upstream change"]);
    git(&clone, &["push", "--quiet", "origin", "HEAD:main"]);
    git(&clone, &["rev-parse", "HEAD"])
}

/// A refresh works on the stack's branch and keeps its provenance: a foreign
/// commit a remote ref holds is refused there as in the stack's own run.
#[tokio::test]
async fn a_refresh_of_a_reviewed_stack_refuses_a_foreign_commit_a_remote_ref_holds() {
    let (h, gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;
    settle_stacked(&h, &item, own_commit).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    let upstream = advance_origin(&h);
    let refresh = Request::RefreshItem {
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        stage_timeouts: Default::default(),
    };
    let Reply::Item(fix) = h.orchestrator(refresh).await.expect("queued") else {
        panic!("a refresh item");
    };
    h.dispatch().await;

    settle_stacked(&h, &fix, |workspace| {
        git(workspace, &["merge", "--quiet", "--no-edit", &upstream]);
        other_commit(workspace);
        git(
            workspace,
            &["update-ref", "refs/remotes/origin/unrelated", "HEAD"],
        );
        own_commit_named(workspace, "again.txt");
    })
    .await;

    let QueueState::Failed { error, .. } = h.state(&fix.id).await else {
        panic!("refused: {:?}", h.state(&fix.id).await);
    };
    assert!(error.contains("other@example.com"), "{error}");
    assert_eq!(gh.count("pr create"), 1, "only the stack's own");
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

#[tokio::test]
async fn a_stack_on_a_review_whose_pull_request_moved_since_is_refused_at_ship() {
    let (h, gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;
    let moved = contributor_commit(&h, "later.txt", "pushed after the review\n");
    gh.show(&moved, "MERGEABLE", green());

    settle_stacked(&h, &item, own_commit).await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("refused: {:?}", h.state(&item.id).await);
    };
    assert!(
        error.contains(&format!("its head moved to {moved}")),
        "{error}"
    );
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr create")));
}

/// A stack on a review whose pull request's base was rewritten since would
/// carry commits no reviewer read under the reviewed head: refused at ship.
#[tokio::test]
async fn a_stack_on_a_review_whose_base_was_rewritten_since_is_refused_at_ship() {
    let (h, gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;
    rewrite_base(&h, &gh, &head);

    settle_stacked(&h, &item, own_commit).await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("refused: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains("no longer holds"), "{error}");
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr create")));
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

/// `origin`'s push URL naming a mirror whose `main` holds a foreign commit:
/// only the base commit GitHub shows exempts a commit, so it is refused.
#[tokio::test]
async fn a_foreign_commit_on_a_mirror_s_base_is_refused_in_a_stack() {
    let (h, gh, head, review) = reviewed_fork().await;
    let item = stacked_on(&h, &review, &head).await;
    let mirror = h.dir.path().join("mirror.git");
    let (origin, mirrored) = (origin_of(&h), mirror.to_str().unwrap().to_owned());
    let from = origin.to_str().unwrap();
    git(
        h.dir.path(),
        &["clone", "--quiet", "--mirror", from, &mirrored],
    );
    git(&h.repo, &["config", "remote.origin.pushurl", &mirrored]);

    settle_stacked(&h, &item, |workspace| {
        other_commit(workspace);
        git(
            workspace,
            &["push", "--quiet", &mirrored, "HEAD:refs/heads/main"],
        );
        own_commit(workspace);
    })
    .await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("refused: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains("other@example.com"), "{error}");
    assert!(!gh.calls().iter().any(|c| c.starts_with("pr create")));
    nothing_pushed_to_the_fork(&h, &gh, &head);
}

#[tokio::test]
async fn a_stack_on_a_review_and_another_unmerged_parent_is_refused() {
    let (h, _gh, _head, review) = reviewed_fork().await;
    let parent = enqueue(&h, enqueue_request("a parent", "direct", ReviewLevel::None))
        .await
        .unwrap();
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let built = shipped_by(&h, &stage, "Changed it", json!({})).await;
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;
    let state = h.state(&parent.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");

    let mut asked = enqueue_request("on both", "direct", ReviewLevel::None);
    asked.depends_on = vec![review.id.clone(), parent.id.clone()];
    let item = enqueue(&h, asked).await.unwrap();
    h.dispatch().await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("refused: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains("cannot also stack"), "{error}");
    assert!(
        error.contains(parent.id.as_str()) && error.contains(FORK_PR),
        "{error}"
    );
}

/// One item's `gh` failing for good while its review is verified holds back
/// that item alone: another item's completion is registered and ships, and
/// the failing one's blocker names the command and what `gh` said.
#[tokio::test]
async fn a_gh_failure_verifying_one_item_leaves_the_others_completing_and_shipping() {
    gh_failure_recovers(false).await;
}

#[tokio::test]
async fn a_gh_failure_recovers_after_losing_retry_state() {
    gh_failure_recovers(true).await;
}

async fn gh_failure_recovers(restarted: bool) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let (h, gh, head) = fork_pull_request().await;
        let review = review_item(&h, &head, ReviewLevel::Standard).await;
        let plain = enqueue(&h, enqueue_request("plain", "direct", ReviewLevel::None))
            .await
            .unwrap();
        h.dispatch().await;
        let stages = h.running().await;
        assert_eq!(stages.len(), 2, "both items run");

        let review_run = h.run(&review.id).await.id;
        let lead = stages.iter().find(|s| s.run == review_run).unwrap();
        let reviewer = h
            .backend
            .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
        let workspace = h.run(&review.id).await.workspace;
        let base = git(&workspace, &["merge-base", "HEAD", "origin/main"]);
        let verdict = json!({"verdict": "pass", "head": head, "base": base, "findings": []});
        h.backend.complete_delegated(&reviewer, verdict);
        let passed = StageOutcome::Completed {
            summary: format!("Reviewed {FORK_PR} at {head}; checks green"),
            structured: Some(
                json!({"review": {"verdict": "pass", "reviewers": [reviewer.as_str()]}}),
            ),
        };
        let agent = lead.aether_agent.clone().unwrap();
        let binary = &h.ctx.config.github.binary;
        std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (first, duplicate) = tokio::join!(
            executor::stage_settled(&h.ctx, &agent, passed.clone()),
            executor::stage_settled(&h.ctx, &agent, passed.clone())
        );
        first.unwrap();
        duplicate.unwrap();
        assert_eq!(h.ctx.runs.lock().await.settle_retries[&lead.id].failures, 1);
        std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        gh.fail_next("pr view", "HTTP 403: access denied");
        h.ctx
            .runs
            .lock()
            .await
            .settle_retries
            .get_mut(&lead.id)
            .unwrap()
            .not_before = std::time::Instant::now();
        executor::stage_settled(&h.ctx, &agent, passed.clone())
            .await
            .unwrap();
        assert_eq!(h.ctx.runs.lock().await.settle_retries[&lead.id].failures, 2);
        gh.lack_base_ref_oid();
        {
            let mut table = h.ctx.runs.lock().await;
            let retry = table.settle_retries.get_mut(&lead.id).unwrap();
            retry.not_before = std::time::Instant::now();
            retry.failures = u32::MAX;
        }
        executor::stage_settled(&h.ctx, &agent, passed.clone())
            .await
            .unwrap();
        let retry = h.ctx.runs.lock().await.settle_retries[&lead.id];
        assert_eq!(retry.failures, u32::MAX);
        assert!(
            retry.not_before <= std::time::Instant::now() + std::time::Duration::from_secs(900)
        );
        let before = gh.calls().len();
        executor::stage_settled(&h.ctx, &agent, passed.clone())
            .await
            .unwrap();
        assert_eq!(
            gh.calls().len(),
            before,
            "duplicate completion respects backoff"
        );

        let other = stages.iter().find(|s| s.run != review_run).unwrap();
        let built = shipped_by(&h, other, "Built it; cargo test passes", json!({})).await;
        let agent = other.aether_agent.clone().unwrap();
        executor::stage_settled(&h.ctx, &agent, built)
            .await
            .unwrap();
        h.dispatch().await;

        let state = h.state(&plain.id).await;
        assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
        assert!(gh.calls().iter().any(|c| c.starts_with("pr create")));
        let state = h.state(&review.id).await;
        assert!(!state.is_terminal(), "the review waits: {state:?}");
        let told = h.notices(NotificationKind::Blocker).await;
        let told: Vec<&String> = told
            .iter()
            .filter(|n| n.contains("Unknown JSON field"))
            .collect();
        assert_eq!(told.len(), 1, "told once: {told:?}");
        assert!(told[0].contains("gh pr view"), "{told:?}");
        assert!(told[0].contains(&review.id.to_string()), "{told:?}");

        h.backend
            .settle_task(lead.aether_task.as_ref().unwrap(), passed.clone());
        gh.restore_base_ref_oid();
        h.dispatch().await;
        assert!(
            !h.state(&review.id).await.is_terminal(),
            "retry waits for its deadline"
        );
        let key = format!("coordination_blocker:stage:{}", lead.id);
        assert!(h.ctx.store.lock().await.kv_get(&key).unwrap().is_some());
        let quarantine = h
            .ctx
            .paths
            .data_dir
            .join("quarantine")
            .join(format!("stage-{}.json", lead.id));
        let record = std::fs::read(&quarantine).unwrap();
        std::fs::remove_file(&quarantine).unwrap();
        std::fs::create_dir(&quarantine).unwrap();
        if restarted {
            h.ctx.runs.lock().await.settle_retries.clear();
            executor::stage_settled(&h.ctx, lead.aether_agent.as_ref().unwrap(), passed)
                .await
                .unwrap();
        } else {
            h.ctx
                .runs
                .lock()
                .await
                .settle_retries
                .get_mut(&lead.id)
                .unwrap()
                .not_before = std::time::Instant::now();
        }
        h.dispatch().await;
        let state = h.state(&review.id).await;
        assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
        assert!(h.ctx.store.lock().await.kv_get(&key).unwrap().is_some());
        assert!(
            h.ctx
                .runs
                .lock()
                .await
                .settle_retries
                .contains_key(&lead.id)
        );
        std::fs::remove_dir(&quarantine).unwrap();
        std::fs::write(&quarantine, record).unwrap();
        h.ctx
            .runs
            .lock()
            .await
            .settle_retries
            .get_mut(&lead.id)
            .unwrap()
            .not_before = std::time::Instant::now();
        h.dispatch().await;
        assert!(!quarantine.exists());
        assert!(
            !h.ctx
                .runs
                .lock()
                .await
                .settle_retries
                .contains_key(&lead.id)
        );
        assert!(h.ctx.store.lock().await.kv_get(&key).unwrap().is_none());
        h.ctx.store.lock().await.kv_set(&key, "pending").unwrap();
        let claim = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let guard = claim.lock().await;
        {
            let mut table = h.ctx.runs.lock().await;
            table
                .settle_claims
                .insert(lead.id.clone(), std::sync::Arc::downgrade(&claim));
            table.settle_retries.insert(
                lead.id.clone(),
                executor::SettleRetry {
                    failures: 1,
                    not_before: std::time::Instant::now(),
                },
            );
        }
        h.dispatch().await;
        assert!(
            h.ctx
                .runs
                .lock()
                .await
                .settle_retries
                .contains_key(&lead.id)
        );
        assert!(h.ctx.store.lock().await.kv_get(&key).unwrap().is_some());
        drop(guard);
        drop(claim);
        h.ctx.runs.lock().await.settle_retries.clear();
        h.dispatch().await;
        assert!(
            !h.ctx
                .runs
                .lock()
                .await
                .settle_retries
                .contains_key(&lead.id)
        );
        assert!(h.ctx.store.lock().await.kv_get(&key).unwrap().is_none());
    })
    .await
    .expect("settlement and sweep must not deadlock");
}

fn amend(item: &QueueItem, text: &str) -> Request {
    Request::UpdateItem {
        item: item.id.clone(),
        patch: archon_core::protocol::ItemPatch {
            brief_append: Some(text.into()),
            ..Default::default()
        },
    }
}

pub(crate) fn retry_with(item: &QueueItem, text: Option<&str>) -> Request {
    Request::RetryItem {
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        fresh: false,
        brief_append: text.map(str::to_owned),
        stage_timeouts: Default::default(),
    }
}

/// A review item of #200 that has not run, so it takes an amendment.
async fn queued_review(h: &Harness) -> QueueItem {
    let mut asked = enqueue_request("review #200", "review", ReviewLevel::Standard);
    asked.onto = Some(OntoTarget::Pr(200));
    enqueue(h, asked).await.expect("a fork's pull request")
}

async fn frozen_head(h: &Harness, item: &QueueItem) -> String {
    h.item(&item.id).await.onto.expect("onto").head_sha
}

#[tokio::test]
async fn no_amendment_retry_or_steer_moves_the_frozen_head_of_a_review_item() {
    let (h, _gh, head) = fork_pull_request().await;
    let item = queued_review(&h).await;
    assert_eq!(frozen_head(&h, &item).await, head);
    let other = "0123456789abcdef0123456789abcdef01234567";

    h.cli(amend(&item, &format!("review {other} instead")))
        .await
        .expect("free text is only text");
    h.cli(Request::SteerItem {
        item: item.id.clone(),
        steer: archon_core::steer::Steer {
            note: Some(format!("review {other} instead")),
            ..Default::default()
        },
    })
    .await
    .expect("a steer note is only text");
    assert_eq!(frozen_head(&h, &item).await, head, "amended and steered");

    h.cli(Request::CancelItem {
        item: item.id.clone(),
        reason: None,
    })
    .await
    .expect("a queued item cancels");
    h.cli(retry_with(&item, Some(&format!("try {other}"))))
        .await
        .expect("a retry");
    assert_eq!(frozen_head(&h, &item).await, head, "retried");
}

#[tokio::test]
async fn steering_a_running_review_item_leaves_its_frozen_head() {
    let (h, _gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    let other = "0123456789abcdef0123456789abcdef01234567";
    h.cli(Request::SteerItem {
        item: item.id.clone(),
        steer: archon_core::steer::Steer {
            note: Some(format!("review {other} instead")),
            ..Default::default()
        },
    })
    .await
    .expect("a steer note is only text");
    h.cli(amend(&item, &format!("review {other} instead")))
        .await
        .expect("free text is only text");
    assert_eq!(frozen_head(&h, &item).await, head);
}
