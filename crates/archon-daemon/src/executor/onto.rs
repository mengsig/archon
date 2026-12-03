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

/// A pull request a review item passed whole: its reviewers read the commits
/// from `fork`, where it left GitHub's base, to its frozen head.
#[derive(Debug, Clone)]
pub(crate) struct ReviewedPr {
    pub(crate) pr: OntoPullRequest,
    pub(crate) fork: String,
    /// The review item, once a retry of it lost that pass: a stack on it is
    /// still held to the review, and ships nothing until it passes again.
    pub(crate) lost: Option<QueueItemId>,
}

/// The pull request a review item among `item`'s dependencies passed at its
/// frozen head, the first in order: an item queued on it with no `onto`
/// starts from that head, and those commits ship beneath its own, unchanged.
/// A refresh or restack fix answers for its owner, whose branch it works on.
/// `None` for an `onto` item or with no such dependency.
pub(crate) fn reviewed_dependency(
    store: &Store,
    item: &QueueItem,
) -> Result<Option<OntoPullRequest>, ArchonError> {
    Ok(reviewed_dependency_pass(store, item)?.map(|reviewed| reviewed.pr))
}

/// [`reviewed_dependency`] with where its review started; a pass that
/// recorded no start counts for nothing.
fn reviewed_dependency_pass(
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
        let Some(onto) = dependency.onto.as_deref().filter(|o| o.review_only) else {
            continue;
        };
        if dependency.repo != item.repo {
            continue;
        }
        if let Some(reviewed) = passed(store, &dependency, onto)? {
            return Ok(Some(reviewed));
        }
    }
    Ok(None)
}

/// Whether `review`, a `review` item, holds a pass of its frozen head now, as
/// an item stacked on it would ship on; a pass it lost is none.
pub(crate) fn holds_pass(store: &Store, review: &QueueItem) -> Result<bool, ArchonError> {
    let Some(onto) = review.onto.as_deref().filter(|onto| onto.review_only) else {
        return Ok(false);
    };
    let pass = passed(store, review, onto)?;
    assert!(
        pass.as_ref().is_none_or(|pass| pass.pr == *onto),
        "a pass of the item's own pull request"
    );
    Ok(pass.is_some_and(|pass| pass.lost.is_none()))
}

/// `dependency`'s pass of its frozen head, as an item stacked on it reads it:
/// the pass its succeeded run verified, or until it succeeds, its kept pass.
/// A pass its latest run no longer holds, however that run ended, is still
/// what the stack carries, and is marked `lost`.
fn passed(
    store: &Store,
    dependency: &QueueItem,
    onto: &OntoPullRequest,
) -> Result<Option<ReviewedPr>, ArchonError> {
    assert!(onto.review_only, "only a review item passes a pull request");
    assert!(stack::is_commit_id(&onto.head_sha), "frozen at enqueue");
    let reviewed = |fork, lost| ReviewedPr {
        pr: onto.clone(),
        fork,
        lost,
    };
    // A succeeded run stands only on the pass it verified, never on an older kept one.
    let standing = match &dependency.state {
        QueueState::Succeeded { run, .. } => standing_fork(&store.stage_runs(run)?, onto),
        _ => super::review_post::standing_pass(store, dependency)?.map(|(_, fork)| fork),
    };
    if let Some(fork) = standing {
        return Ok(Some(reviewed(fork, None)));
    }
    let runs = store.runs_for_item(&dependency.id)?;
    assert!(
        runs.iter().all(|run| run.item == dependency.id),
        "the item's own runs"
    );
    for run in runs.iter().rev() {
        if let Some(fork) = passed_fork(&store.stage_runs(&run.id)?, onto) {
            return Ok(Some(reviewed(fork, Some(dependency.id.clone()))));
        }
    }
    Ok(None)
}

/// Where the change started that the newest pass on `stages`, one run's,
/// covered, when that pass read `onto`'s frozen head.
fn passed_fork(stages: &[StageRun], onto: &OntoPullRequest) -> Option<String> {
    if reviewed_head(stages).as_deref() != Some(onto.head_sha.as_str()) {
        return None;
    }
    reviewed_fork(stages)
}

/// [`passed_fork`] for a succeeded run, which stands on a pass only while it
/// never went back on one: no stage that passed was attempted again with none.
fn standing_fork(stages: &[StageRun], onto: &OntoPullRequest) -> Option<String> {
    assert!(stack::is_commit_id(&onto.head_sha), "frozen at enqueue");
    let one_run = stages.windows(2).all(|pair| pair[0].run == pair[1].run);
    assert!(one_run, "attempts are compared within one run");
    let passes: Vec<&StageRun> = stages
        .iter()
        .filter(|s| s.state == StageState::Completed)
        .filter(|s| archon_pipeline::review::reviewed_head(s.structured.as_ref()).is_some())
        .collect();
    let went_back = stages.iter().any(|later| {
        let passed = passes.iter().filter(|pass| pass.stage_id == later.stage_id);
        let newest = passed.map(|pass| pass.attempt).max();
        newest.is_some_and(|newest| newest < later.attempt)
    });
    if went_back {
        return None;
    }
    passed_fork(stages, onto)
}

/// The reviewed pull request whose commits `item`'s branch carries beneath
/// its own: its [`reviewed_dependency`], else one an item it stacks on
/// carries, at any depth. Its delivery is held to that review as a direct
/// stack's is. `None` for an `onto` item or with none in its stack.
pub(crate) fn reviewed_ancestry(
    store: &Store,
    item: &QueueItem,
) -> Result<Option<OntoPullRequest>, ArchonError> {
    Ok(reviewed_ancestry_pass(store, item)?.map(|reviewed| reviewed.pr))
}

/// [`reviewed_ancestry`] with where its review started.
pub(crate) fn reviewed_ancestry_pass(
    store: &Store,
    item: &QueueItem,
) -> Result<Option<ReviewedPr>, ArchonError> {
    if item.onto.is_some() {
        return Ok(None);
    }
    let mut pending = vec![item.clone()];
    let mut seen = std::collections::HashSet::new();
    while let Some(next) = pending.pop() {
        assert!(next.onto.is_none(), "only items without `onto` are walked");
        if !seen.insert(next.id.clone()) {
            continue;
        }
        if let Some(reviewed) = reviewed_dependency_pass(store, &next)? {
            assert!(
                reviewed.pr.review_only,
                "a passed review item's pull request"
            );
            return Ok(Some(reviewed));
        }
        let owner = match store.stack_fix(&next.id)? {
            Some(fix) => store.item(&fix.owner)?,
            None => next,
        };
        for id in &owner.dependencies {
            let dependency = store.item(id)?;
            if dependency.onto.is_none() && dependency.repo == owner.repo {
                pending.push(dependency);
            }
        }
    }
    Ok(None)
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

/// What a lead that only posts a `review` item's kept comment is told of the
/// pull request, in place of [`section`]: nothing here briefs a review.
pub(super) fn delivery_section(onto: &OntoPullRequest) -> String {
    assert!(onto.review_only, "only a review item posts a kept review");
    assert!(stack::is_commit_id(&onto.head_sha), "frozen at enqueue");
    format!(
        "\n## Reviewed pull request\n\nThis item's review of the open pull request {} (head \
         `{}` into `{}`) passed at `{}`, the head frozen when the item was queued. Archon \
         started this branch at that commit. Commit nothing and push nothing: Archon refuses \
         the delivery once this branch, the pull request's head or its base on GitHub is no \
         longer what that review read.\n",
        onto.pr.url(),
        onto.head_ref,
        onto.base_ref,
        onto.head_sha
    )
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

#[cfg(test)]
mod tests {
    use archon_core::model::Effort;
    use archon_pipeline::review::{self, Reviewer};
    use serde_json::json;

    use super::*;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const FORK: &str = "76543210fedcba9876543210fedcba9876543210";

    /// A review pull request frozen at [`HEAD`].
    fn reviewed_pr() -> OntoPullRequest {
        let pr = "https://github.com/o/r/pull/7";
        OntoPullRequest {
            target: archon_core::pull_request::OntoTarget::Pr(7),
            pr: archon_core::pull_request::PullRequestRef::from_url(pr).expect("a pull request"),
            node_id: None,
            head_repository: "o/r".to_owned(),
            head_ref: "patch".to_owned(),
            base_ref: "main".to_owned(),
            head_sha: HEAD.to_owned(),
            review_only: true,
        }
    }

    /// `attempt` of `stage_id`: completed on a pass Archon verified from
    /// [`FORK`] to [`HEAD`], or completed or cancelled with none.
    fn attempt(stage_id: &str, attempt: u32, state: StageState, passed: bool) -> StageRun {
        let mut stage = crate::executor::failure_class::tests::stage(state, Effort::High);
        (stage.stage_id, stage.attempt) = (stage_id.to_owned(), attempt);
        if !passed {
            return stage;
        }
        assert_eq!(
            stage.state,
            StageState::Completed,
            "only a completed stage passes"
        );
        let mut structured = json!({"review": {"verdict": "pass", "reviewers": ["agt_r"]}});
        let reviewer = Reviewer {
            model: "a/1".to_owned(),
            agent: "agt_r".to_owned(),
        };
        review::record_check(&mut structured, Some(Ok(vec![reviewer])));
        review::record_reviewed_head(&mut structured, HEAD);
        review::record_reviewed_fork(&mut structured, FORK);
        stage.structured = Some(structured);
        stage
    }

    #[test]
    fn a_succeeded_run_stands_on_no_pass_it_went_back_on() {
        let onto = reviewed_pr();
        let fork = Some(FORK.to_owned());
        let run = archon_core::id::PipelineRunId::new();
        let of_run = |stage_id: &str, n: u32, state: StageState, passed: bool| {
            let mut stage = attempt(stage_id, n, state, passed);
            stage.run = run.clone();
            stage
        };
        let pass = |n| of_run("review", n, StageState::Completed, true);
        let skipped = |n| of_run("review", n, StageState::Cancelled, false);
        let check = |n| of_run("check", n, StageState::Completed, false);
        let stopped = of_run("check", 1, StageState::Cancelled, false);

        assert_eq!(standing_fork(&[pass(1), check(1)], &onto), fork);
        assert_eq!(standing_fork(&[skipped(1), pass(2), check(1)], &onto), fork);
        assert_eq!(standing_fork(&[pass(1), pass(2), check(1)], &onto), fork);

        // Sent back from its check, the run skipped past a second review.
        let went_back = [pass(1), stopped, skipped(2), check(2)];
        assert_eq!(standing_fork(&went_back, &onto), None);
        assert_eq!(
            passed_fork(&went_back, &onto),
            fork,
            "still the pass a stack carries"
        );
        let unreviewed = [pass(1), of_run("review", 2, StageState::Completed, false)];
        assert_eq!(standing_fork(&unreviewed, &onto), None);
    }
}
