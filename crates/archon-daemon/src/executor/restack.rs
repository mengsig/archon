//! Fork from shipped dependencies and merge moved parents without rewriting
//! history. Every merge is made through the shadow (ARCHITECTURE §13.4): no
//! program a worktree or repository config names runs, and a merge that
//! conflicts writes nothing; a fix item makes it instead.

use std::path::Path;

use super::dependencies::is_plain_branch;
use super::dependency_kind::Delivered;
use super::gh::{self, Pass, PullRequest};
use super::repo_identity::{self, RepoIdentity};
use crate::context::DaemonContext;
use crate::gh_account::{self, Token};
use crate::worktree::landed::{self, Landing};
use crate::worktree::shadow::Shadow;
use crate::worktree::stack::{self, Identity, Merge};
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::notify::NotificationKind;
use archon_core::pull_request::PullRequestRef;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::repo::{Repo, ShipMode};
use archon_core::run::PipelineRun;
use archon_queue::store::stacks::StackParent;

/// A branch's pull request as one pass sees it.
enum Pr {
    Open(Box<PullRequest>),
    /// Merged or closed: recorded, and never asked about again.
    Settled {
        merged: bool,
    },
}

/// The base a stacked `item` (or the item a restack fix repairs) is for now:
/// its first open parent's branch, else the repository's (§8.8). A parent
/// whose pull request merged or closed unmerged is open no more, for good.
pub(super) fn target_base(
    store: &archon_queue::Store,
    item: &QueueItemId,
) -> Result<Option<String>, ArchonError> {
    let owner = store
        .stack_fix(item)?
        .map_or_else(|| item.clone(), |fix| fix.owner);
    let parents = store.stack_parents(&owner)?;
    let Some(first) = parents.first() else {
        return Ok(None);
    };
    assert_eq!(first.item, owner, "the parents are the stacked item's");
    if let Some(open) = parents.iter().find(|p| p.is_open()) {
        assert!(is_plain_branch(&open.parent_branch), "recorded at the fork");
        return Ok(Some(open.parent_branch.clone()));
    }
    let Some(repo) = store.item(&owner)?.repo else {
        return Err(ArchonError::Corrupt(format!(
            "stacked item {owner} has no repository"
        )));
    };
    let configured = store.repo(&crate::resolve::repo_ref(&repo))?.base_branch;
    let base = configured.or_else(|| first.repository_base.clone());
    base.map(Some).ok_or_else(|| {
        ArchonError::Invalid(format!("stacked item {owner} records no repository base"))
    })
}

/// The parents a start of `item` forks its branch from.
pub(super) enum Forked {
    /// Recorded when a run first started on the branch, kept as they are: the
    /// branch carries their commits whatever they delivered since.
    Recorded(Vec<StackParent>),
    /// Found now for a branch no run started on yet, recorded once one does.
    New(Vec<StackParent>),
}

/// The parents `item`'s `branch` forks from: as recorded for it, none
/// included, else its same-repository dependencies whose newest run
/// delivered a branch of its own that the item's delivery can carry (in
/// `pr` mode a pull request not settled). One that delivered nothing of its
/// own is only waited for; one delivered in a mode `repo` no longer ships
/// by is refused, so the item never starts from a base without it.
pub(super) async fn parents(
    ctx: &DaemonContext,
    item: &QueueItem,
    repo: &Repo,
    (base, release, branch): (Option<&str>, Option<&str>, &str),
) -> Result<Forked, ArchonError> {
    assert!(!branch.is_empty(), "a worktree branch");
    let recorded = {
        let store = ctx.store.lock().await;
        let existing = store.stack_parents(&item.id)?;
        let kept = match store.stack_fork(&item.id)? {
            Some(fork) => fork.branch == branch,
            // Forked before forks were recorded: the rows, none included, that a
            // run on this branch started with.
            None => {
                let runs = store.runs_for_item(&item.id)?;
                runs.iter().any(|r| r.branch == branch)
            }
        };
        kept.then_some(existing)
    };
    if let Some(mut existing) = recorded {
        refuse_incompatible(ctx, (item, repo), &mut existing).await?;
        return Ok(Forked::Recorded(existing));
    }
    let mut pass = Pass::default();
    let (mut parents, mut merged) = (Vec::new(), Vec::new());
    for id in &item.dependencies {
        let forking = (item, repo, &mut merged);
        if let Some(parent) = new_parent(ctx, &mut pass, forking, id).await? {
            parents.push(StackParent {
                position: parents.len(),
                ..parent
            });
        }
    }
    refuse_unlanded(ctx, (repo, (base, release)), (&parents, &merged), &item.id).await?;
    assert!(parents.len() <= item.dependencies.len());
    assert!(
        parents.iter().all(|p| p.parent_item != item.id),
        "no item stacks on itself"
    );
    Ok(Forked::New(parents))
}

/// Refuse a start on `item`'s recorded branch when an open parent it carries
/// was delivered in a mode `repo` no longer ships by, as a new fork's would be.
/// A carried pull request seen settled now settles its row.
async fn refuse_incompatible(
    ctx: &DaemonContext,
    (item, repo): (&QueueItem, &Repo),
    parents: &mut [StackParent],
) -> Result<(), ArchonError> {
    assert!(parents.iter().all(|p| p.item == item.id), "the item's rows");
    for parent in parents.iter_mut().filter(|p| p.is_open()) {
        let carried = carried_delivery(&*ctx.store.lock().await, parent, repo.ship)?;
        let refused = match (&carried, repo.ship) {
            (Some(Delivered::PullRequest { pr, .. }), ShipMode::Local) => {
                match pr_settled(ctx, repo, pr).await? {
                    Some(merged) => settle_row(ctx, parent, merged).await?,
                    None => true,
                }
            }
            (Some(Delivered::Local(_)), ShipMode::Pr) => true,
            _ => false,
        };
        if let (true, Some(delivered)) = (refused, carried) {
            let refusal = (&parent.parent_item, &delivered);
            let error = super::dependency_kind::incompatible(refusal, (&item.id, true), repo.ship);
            return Err(error);
        }
    }
    Ok(())
}

/// Record that stack `parent`'s pull request `merged` or closed unmerged, as
/// reconciliation would: open no more. Always `false`, nothing to refuse.
async fn settle_row(
    ctx: &DaemonContext,
    parent: &mut StackParent,
    merged: bool,
) -> Result<bool, ArchonError> {
    assert!(parent.is_open(), "only an open row settles");
    parent.merged = merged;
    parent.closed = !merged;
    ctx.store.lock().await.save_stack_parent(parent)?;
    assert!(!parent.is_open(), "settled for good");
    Ok(false)
}

/// What open stack `parent` delivered when its child forked: its pinned run
/// and pull request, else, for a row recorded before forks kept them, what
/// [`unrecorded_carried`](super::dependency_kind::unrecorded_carried) finds.
fn carried_delivery(
    store: &archon_queue::Store,
    parent: &StackParent,
    ship: ShipMode,
) -> Result<Option<Delivered>, ArchonError> {
    assert!(parent.is_open(), "only an open parent is carried");
    let Some(id) = &parent.parent_run else {
        return super::dependency_kind::unrecorded_carried(store, parent, ship);
    };
    let run = Box::new(store.run(id)?);
    if run.item != parent.parent_item {
        return Err(ArchonError::Corrupt(format!(
            "{}'s stack parent {} names run {id}, which is {}'s",
            parent.item, parent.parent_item, run.item
        )));
    }
    Ok(Some(match &parent.pull_request {
        Some(pr) => Delivered::PullRequest {
            run,
            pr: pr.clone(),
        },
        None => Delivered::Local(run),
    }))
}

/// `Some(merged)` once `pr` merged or closed unmerged: as recorded, else as
/// GitHub shows that very pull request now, recorded once it settled.
async fn pr_settled(
    ctx: &DaemonContext,
    repo: &Repo,
    pr: &PullRequestRef,
) -> Result<Option<bool>, ArchonError> {
    assert!(pr.number > 0, "a pull request GitHub numbered");
    if let Some(state) = gh::settled(&*ctx.store.lock().await, pr)? {
        return Ok(Some(state == "MERGED"));
    }
    let shown = gh::view_number(&ctx.config.github.binary, repo, pr).await?;
    assert_eq!(shown.identity(), *pr, "the pull request asked about");
    if shown.is_open() {
        return Ok(None);
    }
    gh::settle(&mut *ctx.store.lock().await, &shown)?;
    Ok(Some(shown.state == "MERGED"))
}

/// The head `pr`, which merged, had as GitHub shows it.
async fn merged_head(
    ctx: &DaemonContext,
    repo: &Repo,
    pr: &PullRequestRef,
) -> Result<String, ArchonError> {
    let shown = gh::view_number(&ctx.config.github.binary, repo, pr).await?;
    assert_eq!(shown.identity(), *pr, "the pull request asked about");
    let head = shown.head_ref_oid.ok_or_else(|| {
        ArchonError::Protocol(format!("GitHub shows no head commit of {}", pr.url()))
    })?;
    assert!(stack::is_commit_id(&head), "checked when shown");
    Ok(head)
}

/// The first of the refs [`start_refs`] names when none holds `head` as a
/// commit or squash- or rebase-merged; `None` once one does.
async fn unlanded_in(
    ctx: &DaemonContext,
    repo: &Repo,
    ((base, release), parents): ((Option<&str>, Option<&str>), &[(String, String)]),
    head: &str,
) -> Result<Option<String>, ArchonError> {
    assert_eq!(repo.ship, ShipMode::Local, "only a local fork");
    assert!(stack::is_commit_id(head), "a pull request's head commit");
    let (data_dir, path) = (ctx.paths.data_dir.clone(), repo.path.clone());
    let base = (base.map(str::to_owned), release.map(str::to_owned));
    let (parents, head) = (parents.to_vec(), head.to_owned());
    tokio::task::spawn_blocking(move || {
        let refs = start_refs(&path, base, parents)?;
        let shadow = Shadow::of(&data_dir, &path)?;
        for (_, tip) in &refs {
            let held = stack::contains(&path, &head, tip)?
                || landed::find(&shadow, &path, &head, tip)?.is_some();
            if held {
                return Ok(None);
            }
        }
        Ok(refs.into_iter().next().map(|(name, _)| name))
    })
    .await
    .map_err(|e| ArchonError::io("local base task", std::io::Error::other(e)))?
}

/// The refs, by name and commit, a new local fork at `path` starts from or
/// merges: its open `parents`' forks, else `base` (made from `release` when
/// missing), else `HEAD`.
fn start_refs(
    path: &Path,
    (base, release): (Option<String>, Option<String>),
    parents: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, ArchonError> {
    assert!(path.is_absolute(), "repository paths are canonical");
    assert!(
        parents.iter().all(|(_, sha)| stack::is_commit_id(sha)),
        "forks are commits"
    );
    if !parents.is_empty() {
        return Ok(parents);
    }
    let base = match (base, release) {
        (Some(base), Some(release)) if !crate::worktree::branch_exists(path, &base)? => {
            Some(release)
        }
        (base, _) => base,
    };
    if let Some(name) = base {
        let tip = stack::sha(path, &name)?;
        return Ok(vec![(name, tip)]);
    }
    let tip = crate::worktree::git(path, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    if !stack::is_commit_id(&tip) {
        return Err(ArchonError::Invalid(
            "git returned an invalid commit id".into(),
        ));
    }
    Ok(vec![("HEAD".to_owned(), tip)])
}

/// Refuse `item`'s new local fork while no ref it starts from or merges
/// holds the head of a parent's pull request that `merged`: it would lack it.
async fn refuse_unlanded(
    ctx: &DaemonContext,
    (repo, base): (&Repo, (Option<&str>, Option<&str>)),
    (parents, merged): (&[StackParent], &[(QueueItemId, PullRequestRef)]),
    item: &QueueItemId,
) -> Result<(), ArchonError> {
    assert!(
        parents.iter().all(StackParent::is_open),
        "a new fork's parents"
    );
    assert!(
        merged.iter().all(|(id, _)| id != item),
        "no item depends on itself"
    );
    let forks: Vec<(String, String)> = parents
        .iter()
        .map(|p| (p.parent_branch.clone(), p.parent_sha.clone()))
        .collect();
    for (id, pr) in merged {
        let head = merged_head(ctx, repo, pr).await?;
        let Some(start) = unlanded_in(ctx, repo, (base, &forks), &head).await? else {
            continue;
        };
        return Err(ArchonError::Invalid(format!(
            "{id}'s pull request {} merged, but the local `{start}` {item} would start from \
             does not hold it yet: update `{start}` so it does, then retry {item}",
            pr.url()
        )));
    }
    Ok(())
}

/// Dependency `id` of `item` as a stack parent, by what its newest run
/// delivered; `None` when there is nothing open to build on.
async fn new_parent(
    ctx: &DaemonContext,
    pass: &mut Pass,
    (item, repo, merged): (&QueueItem, &Repo, &mut Vec<(QueueItemId, PullRequestRef)>),
    id: &QueueItemId,
) -> Result<Option<StackParent>, ArchonError> {
    let delivered = {
        let store = ctx.store.lock().await;
        let parent = store.item(id)?;
        if parent.repo != item.repo {
            return Ok(None);
        }
        super::dependency_kind::delivered(&store, &parent, repo.ship)?
    };
    if let (Delivered::PullRequest { pr, .. }, ShipMode::Local) = (&delivered, repo.ship)
        && let Some(landed) = pr_settled(ctx, repo, pr).await?
    {
        // A merged parent is no stack parent, but the fork must hold its change.
        if landed {
            merged.push((id.clone(), pr.clone()));
        }
        return Ok(None);
    }
    let (run, pr) = match (delivered, repo.ship) {
        (Delivered::Nothing, _) => return Ok(None),
        (Delivered::Local(run), ShipMode::Local) => (run, None),
        (Delivered::PullRequest { run, pr }, ShipMode::Pr) => (run, Some(pr)),
        (delivered, ship) => {
            let refusal = (id, &delivered);
            return Err(super::dependency_kind::incompatible(
                refusal,
                (&item.id, false),
                ship,
            ));
        }
    };
    let head = match &pr {
        None => None,
        Some(own) => match pull_request(ctx, pass, repo, &run.branch, Some(own.clone())).await? {
            Pr::Settled { .. } => return Ok(None),
            Pr::Open(open) => open.head_ref_oid,
        },
    };
    let sha = parent_sha(ctx, repo, &run.branch, head).await?;
    assert_eq!(run.item, *id, "the dependency's own run");
    Ok(Some(StackParent {
        item: item.id.clone(),
        parent_item: id.clone(),
        parent_branch: run.branch.clone(),
        parent_sha: sha,
        position: 0,
        repository_base: None,
        merged: false,
        closed: false,
        conflict: None,
        needs_attention: None,
        landed: None,
        parent_run: Some(run.id.clone()),
        pull_request: pr,
    }))
}

/// The pull request of `parent`'s branch: the one the child forked from as
/// its row carries it, else the one GitHub lists for that branch now; `None`
/// when the child carries a local delivery of it, which no pull request settles.
async fn parent_pr(
    ctx: &DaemonContext,
    pass: &mut Pass,
    repo: &Repo,
    parent: &StackParent,
) -> Result<Option<Pr>, ArchonError> {
    assert!(!parent.parent_branch.is_empty(), "a parent's branch");
    assert!(parent.is_open(), "only an open row is reconciled");
    let carried = carried_delivery(&*ctx.store.lock().await, parent, repo.ship)?;
    let pinned = match carried {
        // No pull request settles a local delivery: a start refuses it in pr mode.
        Some(Delivered::Local(_)) => return Ok(None),
        Some(Delivered::PullRequest { pr, .. }) => Some(pr),
        Some(Delivered::Nothing) | None => None,
    };
    let pr = pull_request(ctx, pass, repo, &parent.parent_branch, pinned).await?;
    Ok(Some(pr))
}

/// The pull request of `branch` in `repo`, `own` when a run recorded
/// delivering to one: settled when known to be, else as GitHub shows it now.
async fn pull_request(
    ctx: &DaemonContext,
    pass: &mut Pass,
    repo: &Repo,
    branch: &str,
    own: Option<PullRequestRef>,
) -> Result<Pr, ArchonError> {
    assert_eq!(
        repo.ship,
        ShipMode::Pr,
        "only a pr repository has pull requests"
    );
    assert!(!branch.is_empty(), "a delivered branch");
    let settled = match &own {
        Some(pr) => gh::settled(&*ctx.store.lock().await, pr)?,
        None => None,
    };
    if let Some(state) = settled {
        return Ok(Pr::Settled {
            merged: state == "MERGED",
        });
    }
    let binary = &ctx.config.github.binary;
    let mut pr = pass.pull_request(binary, repo, branch).await?;
    assert_eq!(pr.head_ref_name, branch, "checked by the gh module");
    if let Some(own) = own.filter(|own| *own != pr.identity()) {
        // The branch carries a newer pull request, so the run's own ended.
        pr = pass.by_number(binary, repo, &own).await?;
        if pr.is_open() {
            return Err(ArchonError::Protocol(format!(
                "{own} is open, but GitHub lists {} for `{branch}`",
                pr.url
            )));
        }
    }
    if pr.is_open() {
        return Ok(Pr::Open(Box::new(pr)));
    }
    gh::settle(&mut *ctx.store.lock().await, &pr)?;
    Ok(Pr::Settled {
        merged: pr.state == "MERGED",
    })
}

/// Name on each new stack parent the branch `item`'s change is for once
/// they all settle: `base`, else the branch the repository has checked out.
pub(super) async fn with_repository_base(
    repo: &Repo,
    item: &QueueItem,
    base: Option<&str>,
    parents: &mut [StackParent],
) -> Result<(), ArchonError> {
    assert!(parents.iter().all(|p| p.item == item.id));
    assert!(parents.len() <= item.dependencies.len());
    if parents.is_empty() {
        return Ok(());
    }
    let path = repo.path.clone();
    let base = base.map(str::to_owned);
    let base = tokio::task::spawn_blocking(move || match base {
        Some(base) => Ok(base),
        None => match crate::worktree::head(&path)? {
            crate::worktree::Head::Branch(branch) => Ok(branch),
            _ => Err(ArchonError::Invalid(
                "stacking from a detached repository requires a base branch".into(),
            )),
        },
    })
    .await
    .map_err(|e| ArchonError::io("resolve stack repository base", std::io::Error::other(e)))??;
    if !is_plain_branch(&base) {
        return Err(ArchonError::Invalid(
            "stack repository base must be a branch name".into(),
        ));
    }
    for parent in parents.iter_mut() {
        parent.repository_base = Some(base.clone());
    }
    Ok(())
}

/// The commit a parent is merged at: `origin`'s head of its pull request,
/// fetched as objects only, else the local branch's.
async fn parent_sha(
    ctx: &DaemonContext,
    repo: &Repo,
    branch: &str,
    remote: Option<String>,
) -> Result<String, ArchonError> {
    let (data_dir, path) = (ctx.paths.data_dir.clone(), repo.path.clone());
    let branch = branch.to_owned();
    tokio::task::spawn_blocking(move || match remote {
        Some(sha) => {
            let shadow = Shadow::of(&data_dir, &path)?;
            stack::fetch(&shadow, &path, &branch, &sha)?;
            Ok(sha)
        }
        None => stack::sha(&path, &branch),
    })
    .await
    .map_err(|e| ArchonError::io("read stack parent", std::io::Error::other(e)))?
}

/// Merge `sha` into `branch` and move the branch forward, with the worktree
/// under `worktrees` it is checked out in: the conflicting files, if any.
fn merge_branch(
    shadow: &Shadow,
    repo: &Path,
    worktrees: &Path,
    branch: &str,
    sha: &str,
    identity: &Identity,
) -> Result<Option<String>, ArchonError> {
    assert!(is_plain_branch(branch), "a run branch");
    assert!(stack::is_commit_id(sha), "a parent commit");
    let incoming = Incoming::Commit(sha.to_owned());
    match merge_and_advance(shadow, repo, worktrees, branch, &incoming, identity)? {
        Merge::Conflict(files) => Ok(Some(files)),
        Merge::Contained | Merge::Merged { .. } => Ok(None),
    }
}

/// What a restack merges into a run branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Incoming {
    /// A commit, merged as `git merge` would.
    Commit(String),
    /// Where the base holds a merged parent's head `dep`, which the branch
    /// holds, merged as [`landed::merge`] does with the heads of every
    /// `merged` parent of the branch.
    Landed {
        dep: String,
        merged: Vec<String>,
        landing: Landing,
    },
}

impl Incoming {
    /// The commit the branch holds once merged.
    pub(super) fn commit(&self) -> &str {
        match self {
            Self::Commit(sha) => sha,
            Self::Landed { landing, .. } => landing.commit(),
        }
    }
}

/// `incoming` merged into `branch`, with the branch and its worktree moved
/// onto the merge commit.
fn merge_and_advance(
    shadow: &Shadow,
    repo: &Path,
    worktrees: &Path,
    branch: &str,
    incoming: &Incoming,
    identity: &Identity,
) -> Result<Merge, ArchonError> {
    let merge = match incoming {
        Incoming::Commit(sha) => stack::merge(shadow, repo, branch, sha, identity)?,
        Incoming::Landed {
            dep,
            merged,
            landing,
        } => landed::merge(shadow, repo, branch, (dep, merged, landing), identity)?,
    };
    if let Merge::Merged { from, to } = &merge {
        stack::advance(shadow, repo, worktrees, branch, from, to)?;
    }
    Ok(merge)
}

/// Fast-forward the local `branch` to `head`, the commit its pull request has
/// on GitHub, when it is behind it: commits made outside Archon are kept.
fn fast_forward_to_head(
    shadow: &Shadow,
    repo: &Path,
    worktrees: &Path,
    branch: &str,
    head: &str,
) -> Result<(), ArchonError> {
    assert!(is_plain_branch(branch), "a run branch");
    assert!(stack::is_commit_id(head), "a pull request head");
    stack::fetch(shadow, repo, branch, head)?;
    let local = stack::sha(repo, branch)?;
    if local == head || !stack::contains(repo, &local, head)? {
        return Ok(());
    }
    stack::advance(shadow, repo, worktrees, branch, &local, head)
}

/// Merge the parents a fresh worktree did not fork from into its branch;
/// the first that conflicts is marked, and its index returned, for the run's agent to merge.
pub(super) async fn merge_others(
    ctx: &DaemonContext,
    repo: &Repo,
    tree: &Path,
    branch: &str,
    parents: &mut [StackParent],
) -> Result<Option<usize>, ArchonError> {
    assert!(
        tree.starts_with(&ctx.paths.worktrees),
        "a worktree of archond's"
    );
    assert!(is_plain_branch(branch));
    let identity = RepoIdentity::merger(repo_identity::of(ctx, repo).await?.as_ref());
    for (index, parent) in parents.iter_mut().enumerate() {
        if !parent.is_open() {
            continue;
        }
        let (data_dir, worktrees) = (ctx.paths.data_dir.clone(), ctx.paths.worktrees.clone());
        let (path, branch) = (repo.path.clone(), branch.to_owned());
        let (sha, identity) = (parent.parent_sha.clone(), identity.clone());
        let conflicts = tokio::task::spawn_blocking(move || {
            let shadow = Shadow::of(&data_dir, &path)?;
            merge_branch(&shadow, &path, &worktrees, &branch, &sha, &identity)
        })
        .await
        .map_err(|e| {
            ArchonError::io("merge additional stack parent", std::io::Error::other(e))
        })??;
        if let Some(conflicts) = conflicts {
            parent.conflict = Some(conflicts);
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// Maintain every stacked item once; one that fails is its own blocker and
/// the others go on.
pub(crate) async fn reconcile(ctx: &DaemonContext, pass: &mut Pass) -> Result<(), ArchonError> {
    let items = ctx.store.lock().await.stacked_items()?;
    for id in items {
        let result =
            super::coordination::guarded(&format!("stack {id}"), reconcile_item(ctx, &id, pass))
                .await;
        let what = format!("Restacking item {id}");
        super::coordination::isolate(ctx, &format!("stack:{id}"), Some(&id), &what, result).await?;
    }
    Ok(())
}

async fn reconcile_item(
    ctx: &DaemonContext,
    id: &QueueItemId,
    pass: &mut Pass,
) -> Result<(), ArchonError> {
    let (item, run, repo, parents, own) = {
        let _table = ctx.runs.lock().await;
        let store = ctx.store.lock().await;
        let item = store.item(id)?;
        if ctx.collecting.contains(id) {
            return Ok(());
        }
        let Some(run) = store.runs_for_item(id)?.last().cloned() else {
            return Ok(());
        };
        if run.branch.is_empty() {
            return Ok(());
        }
        let Some(repo) = &item.repo else {
            return Err(ArchonError::Protocol(format!(
                "stacked item {id} has no repository"
            )));
        };
        let repo = store.repo(&crate::resolve::repo_ref(repo))?;
        let own = store.run_pull_request(&run.id)?.map(|recorded| recorded.pr);
        (item, run, repo, store.stack_parents(id)?, own)
    };
    assert_eq!(item.id, run.item);
    assert!(!run.branch.is_empty());
    let pr = match run.shipped && repo.ship == ShipMode::Pr {
        true => match pull_request(ctx, pass, &repo, &run.branch, own).await? {
            Pr::Open(pr) => Some(*pr),
            Pr::Settled { .. } => return Ok(()),
        },
        false => None,
    };
    let child_head = pr.as_ref().and_then(|pr| pr.head_ref_oid.clone());
    update_parents(ctx, (&repo, &item, &run), child_head, parents, pass).await?;
    if let Some(pr) = pr {
        retarget(ctx, &repo, &run, pr).await?;
    }
    Ok(())
}

async fn update_parents(
    ctx: &DaemonContext,
    (repo, item, run): (&Repo, &QueueItem, &PipelineRun),
    child_head: Option<String>,
    parents: Vec<StackParent>,
    pass: &mut Pass,
) -> Result<(), ArchonError> {
    assert_eq!(run.item, item.id);
    assert!(parents.iter().all(|p| p.item == item.id));
    let can_merge = run.shipped && matches!(item.state, QueueState::Succeeded { .. });
    for mut parent in parents.into_iter().filter(StackParent::is_open) {
        let head = match repo.ship {
            ShipMode::Local => None,
            ShipMode::Pr => match parent_pr(ctx, pass, repo, &parent).await? {
                None => continue,
                Some(Pr::Settled { merged }) => {
                    parent.merged = merged;
                    parent.closed = !merged;
                    ctx.store.lock().await.save_stack_parent(&parent)?;
                    continue;
                }
                Some(Pr::Open(pr)) => pr.head_ref_oid,
            },
        };
        if !can_merge {
            continue;
        }
        let sha = parent_sha(ctx, repo, &parent.parent_branch, head).await?;
        let rejected_at_this_head = parent
            .needs_attention
            .as_deref()
            .is_some_and(|seen| seen == child_head.as_deref().unwrap_or_default());
        if rejected_at_this_head {
            continue;
        }
        if sha != parent.parent_sha || parent.conflict.is_some() {
            merge_parent(
                ctx,
                (repo, item, run),
                child_head.as_deref(),
                &mut parent,
                &sha,
            )
            .await?;
        }
    }
    if can_merge {
        super::landed::reconcile(ctx, (repo, item, run), child_head.as_deref()).await?;
    }
    Ok(())
}

async fn merge_parent(
    ctx: &DaemonContext,
    (repo, item, run): (&Repo, &QueueItem, &PipelineRun),
    child_head: Option<&str>,
    parent: &mut StackParent,
    sha: &str,
) -> Result<(), ArchonError> {
    if fix_pending(ctx, item, parent, sha).await? {
        return Ok(());
    }
    if held_for_review(ctx, item, parent, child_head).await? {
        return Ok(());
    }
    let Some(mark) = mark_current(ctx, item, run).await? else {
        return Ok(());
    };
    let incoming = Incoming::Commit(sha.to_owned());
    let restacked = merge_into_branch(ctx, repo, run, (&incoming, child_head), mark).await?;
    assert_eq!(parent.item, item.id);
    assert_ne!(parent.parent_item, item.id);
    parent.conflict = None;
    parent.needs_attention = None;
    match &restacked {
        Restacked::Conflict(conflict) => {
            parent.conflict = Some(conflict.clone());
            let mut store = ctx.store.lock().await;
            store.enqueue_stack_fix(item, run, parent, sha, conflict)?;
        }
        Restacked::Rejected(said) => {
            parent.needs_attention = Some(child_head.unwrap_or_default().to_owned());
            tell_rejected(ctx, item, run, said).await?;
        }
        Restacked::Done => parent.parent_sha = sha.to_owned(),
    }
    ctx.store.lock().await.save_stack_parent(parent)?;
    Ok(())
}

/// Keep worktree gc and fix dispatch off `item`'s worktree while its branch
/// is restacked, unless `run` is no longer its last, the item changed since it
/// was read, or a restack fix or refresh, checked under the same locks, works there.
pub(super) async fn mark_current(
    ctx: &DaemonContext,
    item: &QueueItem,
    run: &PipelineRun,
) -> Result<Option<crate::gc::Mark>, ArchonError> {
    assert_eq!(run.item, item.id, "the item's own run");
    let _table = ctx.runs.lock().await;
    let store = ctx.store.lock().await;
    if store.item(&item.id)?.state != item.state
        || store.runs_for_item(&item.id)?.last().map(|r| &r.id) != Some(&run.id)
        || store.has_pending_stack_fix(&item.id)?
    {
        return Ok(None);
    }
    Ok(ctx.collecting.mark(item.id.clone()))
}

/// Whether `item` carries a reviewed pull request through its stack, so no
/// parent is merged into its branch in place: only a delivery proves such a
/// merge brings no unreviewed commit. Told once per pull request head.
pub(super) async fn held_for_review(
    ctx: &DaemonContext,
    item: &QueueItem,
    parent: &mut StackParent,
    child_head: Option<&str>,
) -> Result<bool, ArchonError> {
    assert_eq!(parent.item, item.id, "one of the item's own parents");
    let reviewed = super::onto::reviewed_ancestry(&*ctx.store.lock().await, item)?;
    let Some(reviewed) = reviewed else {
        return Ok(false);
    };
    assert!(
        reviewed.review_only,
        "only a review item passes a pull request"
    );
    let at = child_head.unwrap_or_default();
    if parent.needs_attention.as_deref() == Some(at) {
        return Ok(true);
    }
    parent.needs_attention = Some(at.to_owned());
    let text = format!(
        "Item {id}'s parent {} moved or merged, but {id} is stacked on the reviewed pull \
         request {}, so Archon merges nothing into its branch in place and leaves it as \
         delivered. Once none of its parents is open, `archon queue refresh {id}` restacks \
         it through a delivery that proves it carries the reviewed commits unchanged",
        parent.parent_item,
        reviewed.pr.url(),
        id = item.id
    );
    super::finish::notify(ctx, NotificationKind::Blocker, &text, Some(&item.id), None).await?;
    ctx.store.lock().await.save_stack_parent(parent)?;
    Ok(true)
}

/// Tell the operator `origin` refused the restacked branch; this is said once
/// per pull request head, as the parent is left alone until it changes.
async fn tell_rejected(
    ctx: &DaemonContext,
    item: &QueueItem,
    run: &PipelineRun,
    said: &str,
) -> Result<(), ArchonError> {
    let text = format!(
        "Restacking item {} merged the moved parent into `{b}`, but `origin` rejected the push \
         as not a fast-forward ({said}): the pull request has commits Archon does not have. \
         Archon never force-pushes and leaves `{b}` alone until its head on GitHub changes: \
         merge `origin/{b}` into the branch by hand, or push it yourself",
        item.id,
        b = run.branch
    );
    super::finish::notify(ctx, NotificationKind::Blocker, &text, Some(&item.id), None).await
}

/// How restacking a branch onto a moved parent ended.
#[derive(Debug)]
pub(super) enum Restacked {
    /// The branch holds the parent, pushed where it needed to be.
    Done,
    Conflict(String),
    /// `origin` refused the push as not a fast-forward.
    Rejected(String),
}

/// Fast-forward the run branch to the pull request's head `child_head`, merge
/// `incoming` into it, and push a delivered `pr` branch unless GitHub
/// already has that commit.
pub(super) async fn merge_into_branch(
    ctx: &DaemonContext,
    repo: &Repo,
    run: &PipelineRun,
    (incoming, child_head): (&Incoming, Option<&str>),
    mark: crate::gc::Mark,
) -> Result<Restacked, ArchonError> {
    assert!(run.workspace.starts_with(&ctx.paths.worktrees));
    assert!(is_plain_branch(&run.branch), "a run branch");
    let identity = RepoIdentity::merger(repo_identity::of(ctx, repo).await?.as_ref());
    let (data_dir, worktrees) = (ctx.paths.data_dir.clone(), ctx.paths.worktrees.clone());
    let (path, branch) = (repo.path.clone(), run.branch.clone());
    let (incoming, sha) = (incoming.clone(), incoming.commit().to_owned());
    let child_head = child_head.map(str::to_owned);
    let push = repo.ship == ShipMode::Pr && run.shipped;
    let token = match push {
        true => gh::token(&ctx.config.github.binary, repo).await?,
        false => None,
    };
    tokio::task::spawn_blocking(move || {
        let _mark = mark;
        let shadow = Shadow::of(&data_dir, &path)?;
        if let Some(head) = &child_head {
            fast_forward_to_head(&shadow, &path, &worktrees, &branch, head)?;
        }
        let merge = merge_and_advance(&shadow, &path, &worktrees, &branch, &incoming, &identity)?;
        let remote_has_parent = match &child_head {
            Some(head) => stack::contains(&path, &sha, head)?,
            None => merge == Merge::Contained,
        };
        match merge {
            Merge::Conflict(files) => Ok(Restacked::Conflict(files)),
            _ if !push || remote_has_parent => Ok(Restacked::Done),
            _ => match push_branch(&shadow, &path, &branch, token.as_ref())? {
                Pushed::Accepted => Ok(Restacked::Done),
                Pushed::Rejected(said) => Ok(Restacked::Rejected(said)),
            },
        }
    })
    .await
    .map_err(|e| ArchonError::io("restack merge task", std::io::Error::other(e)))?
}

/// What `origin` made of a push.
enum Pushed {
    Accepted,
    Rejected(String),
}

/// Push `branch` of `repo` to `origin` as it stands, never forced, as
/// `token`'s login when given. A non-fast-forward refusal is an outcome; any
/// other failure is an error.
fn push_branch(
    shadow: &Shadow,
    repo: &Path,
    branch: &str,
    token: Option<&Token>,
) -> Result<Pushed, ArchonError> {
    let url = match token {
        Some(token) => gh_account::push_url(repo, token.user())?
            .map_err(|why| ArchonError::Invalid(format!("BLOCKED: {why}")))?,
        None => stack::origin_url(repo)?.ok_or_else(|| {
            ArchonError::Invalid(
                "the repository has no `origin` to push the restacked branch to".into(),
            )
        })?,
    };
    let commit = stack::sha(repo, branch)?;
    let pushed = stack::push(shadow, &url, branch, &commit, token)?;
    if !pushed.status.success() {
        let refused = pushed.stdout_text()?.contains("[rejected]");
        if refused {
            let said = pushed.stderr_text();
            let said = token.map_or(said.clone(), |t| t.redact(&said));
            return Ok(Pushed::Rejected(said.trim().to_owned()));
        }
        return Err(match token {
            None => pushed.failure(),
            Some(token) => {
                let said = token.redact(&pushed.stderr_text());
                let what = format!("git push of the restacked `{branch}` as {}", token.user());
                ArchonError::io(what, std::io::Error::other(said))
            }
        });
    }
    assert!(stack::is_commit_id(&commit), "the pushed commit");
    Ok(Pushed::Accepted)
}

async fn fix_pending(
    ctx: &DaemonContext,
    item: &QueueItem,
    parent: &StackParent,
    sha: &str,
) -> Result<bool, ArchonError> {
    let store = ctx.store.lock().await;
    assert_eq!(parent.item, item.id);
    assert_ne!(parent.parent_item, item.id);
    if store.has_pending_stack_fix(&item.id)? {
        return Ok(true);
    }
    let key = format!("restack_fix:{}:{}:{sha}", item.id, parent.parent_item);
    let Some(fix) = store.kv_get(&key)? else {
        return Ok(false);
    };
    Ok(!matches!(
        store.item(&QueueItemId::parse(&fix)?)?.state,
        QueueState::Succeeded { .. }
    ))
}

async fn retarget(
    ctx: &DaemonContext,
    repo: &Repo,
    run: &PipelineRun,
    pr: PullRequest,
) -> Result<(), ArchonError> {
    if repo.ship != ShipMode::Pr {
        return Ok(());
    }
    let stacked = target_base(&*ctx.store.lock().await, &run.item)?;
    let Some(base) = stacked else {
        return Ok(());
    };
    assert!(is_plain_branch(&base));
    assert_eq!(pr.head_ref_name, run.branch);
    if pr.is_open() && pr.base_ref_name != base {
        let args = ["pr", "edit", &pr.url, "--base", &base];
        gh::text(&ctx.config.github.binary, repo, &args).await?;
    }
    Ok(())
}
