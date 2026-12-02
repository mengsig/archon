//! An item's `onto` target: the existing pull request it delivers into,
//! resolved and frozen at enqueue, and where its worktree starts. A `ship =
//! local` repository has none: [`local`] works on the target item's branch.

pub(crate) mod local;

use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::pull_request::{OntoPullRequest, OntoTarget, PullRequestRef};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::repo::{Repo, ShipMode};
use archon_core::run::{StageRun, StageState};
use archon_queue::Store;
use archon_queue::store::stacks::{CarriedReview, StackFork, StackParent};

use super::dependencies::is_plain_branch;
use super::gh::{self, Headed};
use crate::context::DaemonContext;
use crate::worktree::shadow::Shadow;
use crate::worktree::stack;

/// The open pull request `target` names in `repo`, frozen as GitHub shows it
/// now. Refused when it is closed or merged; for an item that delivers into
/// it, also when its head is in a fork or a repository the operator cannot
/// push to. A `review_only` item pushes nothing, so any head will do.
pub(crate) async fn freeze(
    ctx: &DaemonContext,
    repo: &Repo,
    target: &OntoTarget,
    review_only: bool,
) -> Result<OntoPullRequest, ArchonError> {
    if repo.ship != ShipMode::Pr {
        return Err(ArchonError::Invalid(format!(
            "`{}` ships locally, so there is no pull request to deliver into; queue the work \
             on its own `onto` an item or branch, and it works on that item's branch",
            repo.name
        )));
    }
    let binary = &ctx.config.github.binary;
    let headed = match target {
        OntoTarget::Pr(0) => {
            return Err(ArchonError::Invalid(
                "pull request #0 does not exist".into(),
            ));
        }
        OntoTarget::Pr(number) => gh::view_headed(binary, repo, &number.to_string()).await?,
        OntoTarget::Item(id) => {
            let pr = item_pull_request(&*ctx.store.lock().await, repo, id)?;
            gh::view_headed(binary, repo, &pr.url()).await?
        }
        OntoTarget::Branch(branch) => branch_pull_request(binary, repo, branch).await?,
    };
    let frozen = frozen(target, headed, review_only)?;
    if !review_only && !gh::can_push(binary, repo, &frozen.head_repository).await? {
        let why = format!("you have no write access to `{}`", frozen.head_repository);
        return Err(refused(&frozen.pr.url(), &why));
    }
    assert!(stack::is_commit_id(&frozen.head_sha), "checked by frozen");
    assert!(is_plain_branch(&frozen.head_ref), "checked by gh");
    Ok(frozen)
}

/// The commit the newest passed review on `stages` was held to, as Archon
/// recorded it; `None` when no stage holds a pass that counts.
pub(super) fn reviewed_head(stages: &[StageRun]) -> Option<String> {
    let head = stages
        .iter()
        .rev()
        .filter(|s| s.state == StageState::Completed)
        .find_map(|s| archon_pipeline::review::reviewed_head(s.structured.as_ref()))?;
    assert!(stack::is_commit_id(&head), "recorded as a full commit id");
    Some(head)
}

/// Where the change the newest passed review on `stages` covered started,
/// as Archon recorded it; `None` when no stage records one on a counted pass.
pub(super) fn reviewed_fork(stages: &[StageRun]) -> Option<String> {
    let fork = stages
        .iter()
        .rev()
        .filter(|s| s.state == StageState::Completed)
        .find_map(|s| archon_pipeline::review::reviewed_fork(s.structured.as_ref()))?;
    assert!(stack::is_commit_id(&fork), "recorded as a full commit id");
    Some(fork)
}

/// A pull request a succeeded review item passed whole: its reviewers read
/// the commits from `fork`, where it left GitHub's base, to its frozen head.
#[derive(Debug, Clone)]
pub(crate) struct ReviewedPr {
    /// The review item that passed it.
    pub(crate) review: QueueItemId,
    pub(crate) pr: OntoPullRequest,
    pub(crate) fork: String,
}

/// The pull request a succeeded review item among `item`'s dependencies
/// passed at its frozen head, the first in order: an item queued on it with
/// no `onto` starts from that head, and those commits ship beneath its own,
/// unchanged. A refresh or restack fix answers for its owner, whose branch
/// it works on. `None` for an `onto` item or with no such dependency.
pub(crate) fn reviewed_dependency(
    store: &Store,
    item: &QueueItem,
) -> Result<Option<OntoPullRequest>, ArchonError> {
    Ok(reviewed_dependency_pass(store, item)?.map(|reviewed| reviewed.pr))
}

/// The reviewed pull request a start of `item` on `branch` begins on: the one
/// that branch's recorded fork started on, else [`reviewed_dependency_pass`]'s,
/// which a branch forked before forks were recorded keeps only if it began on
/// it. A refresh or restack fix answers for its owner's branch.
pub(crate) fn branch_start_review(
    store: &Store,
    item: &QueueItem,
    branch: &str,
) -> Result<Option<ReviewedPr>, ArchonError> {
    assert!(!branch.is_empty(), "a worktree branch has a name");
    let owner = match store.stack_fix(&item.id)? {
        Some(fix) => {
            assert_eq!(fix.branch, branch, "a fix works on its owner's branch");
            fix.owner
        }
        None => item.id.clone(),
    };
    if let Some(fork) = store.branch_stack_fork(&owner, branch)?
        && item.onto.is_none()
    {
        return Ok(fork.review.filter(|r| r.direct).map(ReviewedPr::from));
    }
    let reviewed = reviewed_dependency_pass(store, item)?;
    let ran_here = store
        .runs_for_item(&owner)?
        .iter()
        .any(|r| r.branch == branch);
    match reviewed {
        // A branch forked before forks were recorded keeps only the review it began on.
        Some(r) if item.onto.is_none() && ran_here => {
            Ok(began_on(store, &owner, Some(branch), &r)?.then_some(r))
        }
        reviewed => Ok(reviewed),
    }
}

/// Whether `item`'s `branch` (`None`: its newest), forked before forks were
/// recorded, began at `reviewed`'s head, as its first run there saved it.
/// A branch with no run or saved start is taken to have, keeping the hold.
fn began_on(
    store: &Store,
    item: &QueueItemId,
    branch: Option<&str>,
    reviewed: &ReviewedPr,
) -> Result<bool, ArchonError> {
    assert!(
        reviewed.pr.review_only,
        "a passed review item's pull request"
    );
    let runs = store.runs_for_item(item)?;
    assert!(runs.iter().all(|r| &r.item == item), "the item's own runs");
    let newest = runs
        .iter()
        .rev()
        .map(|r| r.branch.as_str())
        .find(|b| !b.is_empty());
    let first = branch
        .or(newest)
        .and_then(|b| runs.iter().find(|r| r.branch == b));
    let Some(first) = first else {
        return Ok(true);
    };
    match super::recover::load_run_vars(store, &first.id) {
        Ok(vars) => Ok(vars.get("base_commit") == Some(&reviewed.pr.head_sha)),
        Err(ArchonError::NotFound(_)) => Ok(true),
        Err(error) => Err(error),
    }
}

/// The passed review item among `item`'s dependencies whose head it starts
/// from: the one [`reviewed_dependency`] names.
pub(crate) fn reviewed_dependency_item(
    store: &Store,
    item: &QueueItem,
) -> Result<Option<QueueItemId>, ArchonError> {
    Ok(reviewed_dependency_pass(store, item)?.map(|reviewed| reviewed.review))
}

/// [`reviewed_dependency`] with where its review started; a pass that
/// recorded no start counts for nothing.
pub(crate) fn reviewed_dependency_pass(
    store: &Store,
    item: &QueueItem,
) -> Result<Option<ReviewedPr>, ArchonError> {
    if item.onto.is_some() {
        return Ok(None);
    }
    let owner = match store.stack_fix(&item.id)? {
        Some(fix) => Some(store.item(&fix.owner)?),
        None => None,
    };
    let item = owner.as_ref().unwrap_or(item);
    assert!(
        store.stack_fix(&item.id)?.is_none(),
        "a stack fix's owner is no fix itself"
    );
    for id in &item.dependencies {
        assert_ne!(id, &item.id, "no item depends on itself");
        let dependency = store.item(id)?;
        let QueueState::Succeeded { run, .. } = &dependency.state else {
            continue;
        };
        let Some(onto) = dependency.onto.filter(|o| o.review_only) else {
            continue;
        };
        if dependency.repo != item.repo {
            continue;
        }
        let stages = store.stage_runs(run)?;
        if reviewed_head(&stages).as_deref() != Some(onto.head_sha.as_str()) {
            continue;
        }
        if let Some(fork) = reviewed_fork(&stages) {
            return Ok(Some(ReviewedPr {
                review: dependency.id.clone(),
                pr: *onto,
                fork,
            }));
        }
    }
    Ok(None)
}

impl ReviewedPr {
    /// As a fork records it: `direct` when the branch starts at its head.
    pub(crate) fn carried(self, direct: bool) -> CarriedReview {
        assert!(self.pr.review_only, "a review item's pull request");
        assert!(
            stack::is_commit_id(&self.fork),
            "recorded as a full commit id"
        );
        CarriedReview {
            item: self.review,
            pr: self.pr,
            fork: self.fork,
            direct,
        }
    }
}

impl From<CarriedReview> for ReviewedPr {
    fn from(carried: CarriedReview) -> Self {
        Self {
            review: carried.item,
            pr: carried.pr,
            fork: carried.fork,
        }
    }
}

/// The reviewed pull request whose commits `item`'s branch carries beneath
/// its own, at any depth of its stack, as its fork recorded when a run
/// first started on the branch: a later retry of an item in the stack moves
/// none of the commits the branch carries. Its delivery is held to that
/// review as a direct stack's is. `None` for an `onto` item or with none in
/// its stack.
pub(crate) fn reviewed_ancestry(
    store: &Store,
    item: &QueueItem,
) -> Result<Option<OntoPullRequest>, ArchonError> {
    Ok(reviewed_ancestry_pass(store, item)?.map(|reviewed| reviewed.pr))
}

/// [`reviewed_ancestry`] with where its review started. A refresh or restack
/// fix answers for its owner, whose branch it works on.
pub(crate) fn reviewed_ancestry_pass(
    store: &Store,
    item: &QueueItem,
) -> Result<Option<ReviewedPr>, ArchonError> {
    if item.onto.is_some() {
        return Ok(None);
    }
    let fix = store.stack_fix(&item.id)?;
    let owner = branch_owner(store, item.clone())?;
    // An `onto` owner's branch starts on its pull request and has no dependency.
    if owner.onto.is_some() {
        return Ok(None);
    }
    // A fix works on the branch it was made for, whatever its owner started since.
    let branch = fix.as_ref().map(|fix| fix.branch.as_str());
    match (store.stack_fork(&owner.id)?, branch) {
        (Some(fork), Some(branch)) => recorded_carries(store, &owner, fork, branch),
        (Some(fork), None) => Ok(fork.review.map(ReviewedPr::from)),
        (None, branch) => unrecorded_ancestry(store, &owner, branch),
    }
}

/// The item whose branch `item` works on: a refresh or restack fix's owner,
/// else `item` itself.
fn branch_owner(store: &Store, item: QueueItem) -> Result<QueueItem, ArchonError> {
    let Some(fix) = store.stack_fix(&item.id)? else {
        return Ok(item);
    };
    assert_ne!(fix.owner, item.id, "a fix works for another item");
    store.item(&fix.owner)
}

/// The review a new branch carries: the one it starts on (`reviewed`), else
/// the first one its stack `parents` carry, as their own forks recorded.
pub(crate) fn carried_review(
    store: &Store,
    reviewed: Option<&ReviewedPr>,
    parents: &[StackParent],
) -> Result<Option<CarriedReview>, ArchonError> {
    if let Some(reviewed) = reviewed {
        assert!(
            parents.is_empty(),
            "refused: a start on a review stacks on nothing"
        );
        return Ok(Some(reviewed.clone().carried(true)));
    }
    for parent in parents {
        assert!(parent.is_open(), "a new fork stacks on open parents only");
        if let Some(carried) = parent_carries(store, parent)? {
            return Ok(Some(carried.carried(false)));
        }
    }
    Ok(None)
}

/// The review stack `parent`'s branch carries: as its fork recorded, else,
/// for an item that forked before forks were recorded, as its stack shows.
fn parent_carries(store: &Store, parent: &StackParent) -> Result<Option<ReviewedPr>, ArchonError> {
    assert!(!parent.parent_branch.is_empty(), "a parent's branch");
    let owner = branch_owner(store, store.item(&parent.parent_item)?)?;
    match store.stack_fork(&owner.id)? {
        Some(fork) => recorded_carries(store, &owner, fork, &parent.parent_branch),
        None => unrecorded_ancestry(store, &owner, Some(&parent.parent_branch)),
    }
}

/// The review `owner`'s `branch` carries, `fork` being its newest branch's:
/// as the fork recorded for that branch. A branch forked before forks were
/// recorded carries `owner`'s passed review dependency only if it began on it.
fn recorded_carries(
    store: &Store,
    owner: &QueueItem,
    fork: StackFork,
    branch: &str,
) -> Result<Option<ReviewedPr>, ArchonError> {
    assert!(!branch.is_empty(), "a parent's branch");
    assert!(!fork.branch.is_empty(), "a recorded fork names its branch");
    if fork.branch == branch {
        return Ok(fork.review.map(ReviewedPr::from));
    }
    if let Some(older) = store.branch_stack_fork(&owner.id, branch)? {
        return Ok(older.review.map(ReviewedPr::from));
    }
    match reviewed_dependency_pass(store, owner)? {
        Some(r) => Ok(began_on(store, &owner.id, Some(branch), &r)?.then_some(r)),
        None => Ok(None),
    }
}

/// The review `item`'s `branch` (`None`: its newest), forked before Archon
/// recorded forks, carries: its item's passed review dependency it began on, else one its
/// recorded stack parents carry, at any depth. A dependency it only waited for
/// carries no code, so no ordering edge is ever crossed.
fn unrecorded_ancestry(
    store: &Store,
    item: &QueueItem,
    branch: Option<&str>,
) -> Result<Option<ReviewedPr>, ArchonError> {
    let mut pending = vec![(item.clone(), branch.map(str::to_owned))];
    let mut seen = std::collections::HashSet::new();
    while let Some((next, branch)) = pending.pop() {
        // Each of an item's branches is its own ancestry.
        if next.onto.is_some() || !seen.insert((next.id.clone(), branch.clone())) {
            continue;
        }
        if let Some(reviewed) = reviewed_dependency_pass(store, &next)?
            && began_on(store, &next.id, branch.as_deref(), &reviewed)?
        {
            return Ok(Some(reviewed));
        }
        if !rows_are_of(store, &next, branch.as_deref())? {
            continue;
        }
        for parent in store.stack_parents(&next.id)? {
            assert_eq!(parent.item, next.id, "the walked item's parents");
            let owner = branch_owner(store, store.item(&parent.parent_item)?)?;
            let Some(fork) = store.stack_fork(&owner.id)? else {
                pending.push((owner, Some(parent.parent_branch.clone())));
                continue;
            };
            if let Some(carried) = recorded_carries(store, &owner, fork, &parent.parent_branch)? {
                return Ok(Some(carried));
            }
        }
    }
    Ok(None)
}

/// Whether the stack rows of `item`, which forked before forks were recorded,
/// are its `branch`'s (`None`: its newest): they are its newest run's.
fn rows_are_of(store: &Store, item: &QueueItem, branch: Option<&str>) -> Result<bool, ArchonError> {
    let Some(branch) = branch else {
        return Ok(true);
    };
    assert!(!branch.is_empty(), "a parent's branch");
    let newest = store.runs_for_item(&item.id)?.pop();
    assert!(
        newest.as_ref().is_none_or(|run| run.item == item.id),
        "its own run"
    );
    Ok(newest.is_some_and(|run| run.branch == branch))
}

/// GitHub's base commit of `reviewed`, fetched by id so no remote URL or
/// ref here stands in for it, once it still holds the fork its review read
/// from: a base moved back or away adds commits no reviewer read. `Err` why not.
pub(crate) async fn reviewed_base(
    ctx: &DaemonContext,
    repo: &Repo,
    reviewed: &ReviewedPr,
) -> Result<Result<String, String>, ArchonError> {
    let ReviewedPr { pr, fork, .. } = reviewed;
    assert!(
        pr.review_only,
        "only a review item passes a pull request whole"
    );
    assert!(
        stack::is_commit_id(fork),
        "a recorded fork is a full commit id"
    );
    let url = pr.pr.url();
    let shown = gh::base_commit(&ctx.config.github.binary, repo, &url).await?;
    if shown.branch != pr.base_ref {
        return Ok(Err(format!(
            "{url} now targets `{}`, not `{}` as when it was reviewed: queue a new review item",
            shown.branch, pr.base_ref
        )));
    }
    let Some(base) = shown.commit else {
        return Ok(Err(format!(
            "GitHub shows no base commit for {url}, so Archon cannot tell which commits its \
             review covers"
        )));
    };
    let (data_dir, path) = (ctx.paths.data_dir.clone(), repo.path.clone());
    let (branch, base_id, fork_id) = (pr.base_ref.clone(), base.clone(), fork.clone());
    let holds = tokio::task::spawn_blocking(move || {
        let shadow = Shadow::of(&data_dir, &path)?;
        stack::fetch(&shadow, &path, &branch, &base_id)?;
        crate::worktree::is_ancestor(&path, &fork_id, &base_id)
    })
    .await
    .map_err(|e| ArchonError::io("reviewed base task", std::io::Error::other(e)))??;
    if !holds {
        return Ok(Err(format!(
            "{url}'s base `{}` is at {base} on GitHub, which no longer holds {fork}, where the \
             change its review passed started: the pull request now carries commits no \
             reviewer read. Queue a new review item of it",
            pr.base_ref
        )));
    }
    Ok(Ok(base))
}

/// What the agents of an item stacked on a reviewed pull request are told:
/// their change starts at its reviewed head, whose commits stay as they are.
pub(super) fn stacked_section(reviewed: Option<&OntoPullRequest>) -> String {
    let Some(reviewed) = reviewed else {
        return String::new();
    };
    assert!(reviewed.review_only, "stacked on a reviewed pull request");
    format!(
        "\n## Stacked on a reviewed pull request\n\nThis branch starts at `{}`, the head of \
         the open pull request {} that a review item passed. Its commits are another \
         author's and ship as they are beneath yours: never amend, rebase, squash or drop \
         them, or Archon refuses the delivery. Your change starts at that commit: diff and \
         review it from there, and pass it to reviewers as the base. Archon opens a pull \
         request of its own into `{}` and never pushes to the reviewed one.\n",
        reviewed.head_sha,
        reviewed.pr.url(),
        reviewed.base_ref
    )
}

/// The pull request item `id` of `repo` delivered to: the one it was itself
/// queued onto, else its newest run's.
fn item_pull_request(
    store: &Store,
    repo: &Repo,
    id: &QueueItemId,
) -> Result<PullRequestRef, ArchonError> {
    let item = store.item(id)?;
    if item.repo.as_ref() != Some(&repo.id) {
        return Err(ArchonError::Invalid(format!(
            "item {id} is not in `{}`, so its pull request cannot be delivered into from there",
            repo.name
        )));
    }
    if let Some(onto) = item.onto {
        return Ok(onto.pr);
    }
    for run in store.runs_for_item(id)?.iter().rev() {
        assert_eq!(run.item, *id, "runs_for_item reads the item's runs");
        if let Some(recorded) = store.run_pull_request(&run.id)? {
            return Ok(recorded.pr);
        }
    }
    Err(ArchonError::Invalid(format!(
        "item {id} has delivered no pull request yet; queue onto it once it has one"
    )))
}

/// The one open pull request whose head is `branch`.
async fn branch_pull_request(
    binary: &Path,
    repo: &Repo,
    branch: &str,
) -> Result<Headed, ArchonError> {
    if !is_plain_branch(branch) {
        return Err(ArchonError::Invalid(format!(
            "{branch:?} is no plain branch name"
        )));
    }
    let open = gh::of_branch(binary, repo, branch, true).await?;
    let [pr] = open.as_slice() else {
        return Err(ArchonError::Invalid(format!(
            "`onto` needs one open pull request of `{branch}`, but GitHub lists {}",
            open.len()
        )));
    };
    let headed = gh::view_headed(binary, repo, &pr.url).await?;
    assert_eq!(
        headed.pr.identity(),
        pr.identity(),
        "checked by view_headed"
    );
    Ok(headed)
}

/// `headed` as `target`'s frozen record, refused unless it is open and, for an
/// item that delivers into it, Archon could push to it.
fn frozen(
    target: &OntoTarget,
    headed: Headed,
    review_only: bool,
) -> Result<OntoPullRequest, ArchonError> {
    let url = &headed.pr.url;
    match headed.pr.state.as_str() {
        "OPEN" => {}
        "MERGED" => return Err(refused(url, "it is merged")),
        _ => return Err(refused(url, "it is closed")),
    }
    let Some(head_repository) = headed.head_repository() else {
        return Err(refused(url, "its head repository is gone"));
    };
    if headed.is_cross_repository && !review_only {
        let why = format!(
            "its head `{head_repository}` is a fork, which Archon does not push to; queue it \
             with the `review` pipeline to review it without pushing"
        );
        return Err(refused(url, &why));
    }
    let Some(head_sha) = headed.pr.head_ref_oid.clone() else {
        return Err(ArchonError::Protocol(format!(
            "GitHub gave no head commit for {url}"
        )));
    };
    assert!(stack::is_commit_id(&head_sha), "checked by gh");
    let node_id = headed.pr.node_id().map(str::to_owned);
    Ok(OntoPullRequest {
        target: target.clone(),
        pr: headed.pr.identity(),
        node_id,
        head_repository,
        head_ref: headed.pr.head_ref_name,
        base_ref: headed.pr.base_ref_name,
        head_sha,
        review_only,
    })
}

fn refused(url: &str, why: &str) -> ArchonError {
    ArchonError::Invalid(format!(
        "cannot deliver into {url}: {why}; queue the work without `onto` or name an open pull \
         request"
    ))
}

/// Make the frozen head of `onto` readable in `repo`, fetching it from
/// `origin` when missing: an `onto` item's branch starts there. A fork's
/// head is fetched from `origin`'s `refs/pull/<n>/head`, never from the fork.
pub(super) fn fetch_head(
    data_dir: &Path,
    repo: &Path,
    onto: &OntoPullRequest,
) -> Result<String, ArchonError> {
    assert!(stack::is_commit_id(&onto.head_sha), "frozen at enqueue");
    assert!(is_plain_branch(&onto.head_ref), "frozen at enqueue");
    let shadow = Shadow::of(data_dir, repo)?;
    let remote_ref = match onto.is_fork() {
        true => format!("refs/pull/{}/head", onto.pr.number),
        false => format!("refs/heads/{}", onto.head_ref),
    };
    stack::fetch_ref(&shadow, repo, &remote_ref, &onto.head_sha).map_err(|error| {
        error.with_detail(&format!(
            "the frozen head of {} could not be read",
            onto.pr.url()
        ))
    })?;
    Ok(onto.head_sha.clone())
}

/// What the agents of an `onto` item are told: which pull request their
/// change goes into, and the commit their branch starts from; for a review
/// of the pull request, that it is the change and nothing is committed.
pub(super) fn section(onto: Option<&OntoPullRequest>) -> String {
    let Some(onto) = onto else {
        return String::new();
    };
    assert!(stack::is_commit_id(&onto.head_sha), "frozen at enqueue");
    if onto.review_only {
        return review_section(onto);
    }
    format!(
        "\n## Existing pull request\n\nThis change goes into the open pull request {} \
         (head `{}` into `{}`), not a new one. Archon started this branch from that pull \
         request's head `{}`, frozen when the item was queued: diff and review the change \
         against that commit, and pass it to reviewers as the base.\n",
        onto.pr.url(),
        onto.head_ref,
        onto.base_ref,
        onto.head_sha
    )
}

fn review_section(onto: &OntoPullRequest) -> String {
    assert!(
        onto.review_only,
        "only a review item reviews the pull request"
    );
    let fork = match onto.is_fork() {
        true => format!(" Its head is in the fork `{}`.", onto.head_repository),
        false => String::new(),
    };
    format!(
        "\n## Pull request under review\n\nThis item reads the open pull request {} (head \
         `{}` into `{}`) as it stands at `{}`, frozen when the item was queued.{fork} Archon \
         started this branch at that commit. The change under review is the whole pull \
         request: from where it forks from `{}` (`git merge-base HEAD origin/{}`) to that \
         head; pass that fork point to reviewers as the base. Commit nothing and push \
         nothing: Archon refuses a review once the branch moves, and only a review that \
         passed that exact head lets the pull request be merged.\n",
        onto.pr.url(),
        onto.head_ref,
        onto.base_ref,
        onto.head_sha,
        onto.base_ref,
        onto.base_ref
    )
}
