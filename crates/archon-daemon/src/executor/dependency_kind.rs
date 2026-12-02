//! Whether a dependent builds on a same-repository dependency's code or only
//! waits for its result (ARCHITECTURE §8.8): decided when a run first starts
//! on the dependent's branch, from what each dependency's newest run recorded
//! delivering, and kept with that branch's fork, never from a failed lookup.

use archon_core::catalog::{StageKind, WorkspaceMode};
use archon_core::dependency::DependencyLink;
use archon_core::error::ArchonError;
use archon_core::id::{QueueItemId, RepoId};
use archon_core::pull_request::PullRequestRef;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::repo::ShipMode;
use archon_core::run::{PipelineRun, StageState};
use archon_queue::Store;
use archon_queue::store::stacks::StackParent;

use super::dependencies::is_plain_branch;
use super::ship::LOCAL_COMMIT_KEY;

/// What a dependency's newest run delivered, as its own record says: never
/// as the repository ships now, which may have changed since.
#[derive(Debug)]
pub(crate) enum Delivered {
    /// Nothing of its own to build on: it shipped nothing (no ship step, or
    /// no change was needed), or its commits went into the existing pull
    /// request its `onto` names. A dependent only waits for it.
    Nothing,
    /// A pull request of its own, `pr`, holding the run's branch.
    PullRequest {
        run: Box<PipelineRun>,
        pr: PullRequestRef,
    },
    /// Its branch, delivered locally: the commits stay on that branch.
    Local(Box<PipelineRun>),
}

/// What `parent`'s newest run delivered: the pull request recorded for it,
/// else its branch when it delivered locally. A run that recorded no ship
/// mode, finished before Archon kept one, is taken to have shipped by
/// `unrecorded`, the repository's mode now.
pub(crate) fn delivered(
    store: &Store,
    parent: &QueueItem,
    unrecorded: ShipMode,
) -> Result<Delivered, ArchonError> {
    let Some(run) = store.runs_for_item(&parent.id)?.pop() else {
        return Ok(Delivered::Nothing);
    };
    assert_eq!(run.item, parent.id, "the parent's own run");
    if !run.shipped || !is_plain_branch(&run.branch) {
        return Ok(Delivered::Nothing);
    }
    if let Some(recorded) = store.run_pull_request(&run.id)? {
        assert!(recorded.pr.number > 0, "a pull request GitHub numbered");
        return Ok(match parent.onto {
            Some(_) => Delivered::Nothing,
            None => Delivered::PullRequest {
                run: Box::new(run),
                pr: recorded.pr,
            },
        });
    }
    Ok(match delivered_locally(store, &run, unrecorded)? {
        true => Delivered::Local(Box::new(run)),
        false => Delivered::Nothing,
    })
}

/// Whether shipped `run`, which recorded no pull request, delivered its
/// branch locally: archond recorded a `local_commit`, or no stage said no
/// change was needed in a run archond shipped. A run that started to ship by
/// pull request and recorded none delivered nothing.
fn delivered_locally(
    store: &Store,
    run: &PipelineRun,
    unrecorded: ShipMode,
) -> Result<bool, ArchonError> {
    assert!(run.shipped, "only a shipped run is asked about");
    let stages = store.stage_runs(&run.id)?;
    assert!(stages.iter().all(|s| s.run == run.id), "the run's stages");
    let completed = || stages.iter().filter(|s| s.state == StageState::Completed);
    let committed = completed().any(|s| {
        let data = s.structured.as_ref();
        data.is_some_and(|d| d.get(LOCAL_COMMIT_KEY).is_some())
    });
    if committed {
        return Ok(true);
    }
    let shipped_by_daemon = completed().all(|s| s.kind.is_some_and(|k| k != StageKind::Ship));
    let unchanged = completed()
        .any(|s| archon_pipeline::ship::no_change_reason(s.structured.as_ref()).is_some());
    if shipped_by_daemon && unchanged {
        return Ok(false);
    }
    let mode = super::recover::recorded_ship_mode(store, &run.id)?;
    Ok(mode.unwrap_or(unrecorded) == ShipMode::Local)
}

/// Why `item`, shipping by `ship`, cannot build on what `parent` delivered:
/// its commits would reach `item`'s delivery unmerged, or not at all. A
/// `recorded` branch carries that delivery already: only a fresh one forks anew.
pub(crate) fn incompatible(
    (parent, delivered): (&QueueItemId, &Delivered),
    (item, recorded): (&QueueItemId, bool),
    ship: ShipMode,
) -> ArchonError {
    assert_ne!(parent, item, "no item depends on itself");
    let text = match (delivered, ship) {
        (Delivered::Local(run), ShipMode::Pr) if recorded => format!(
            "{parent} delivered its change locally on `{}`, which no pull request holds, and \
             {item}'s branch carries it but now ships by pull request. Ship locally again and \
             retry {item}, or retry {item} with `--fresh` once {parent} ships by pull request",
            run.branch
        ),
        (Delivered::PullRequest { pr, .. }, ShipMode::Local) => format!(
            "{parent} delivered {}, which has not merged, and {item} now ships locally: its \
             branch would carry that pull request's unmerged commits. Merge or close {} first, \
             or ship by pull request again, then retry {item}",
            pr.url(),
            pr.url()
        ),
        (Delivered::Local(run), ShipMode::Pr) => format!(
            "{parent} delivered its change locally on `{}`, which no pull request holds, and \
             {item} now ships by pull request: it would start from the base without that \
             change. Retry {parent} so it ships by pull request, or ship locally again, then \
             retry {item}",
            run.branch
        ),
        _ => unreachable!("only a delivery the dependent's mode cannot carry is refused"),
    };
    ArchonError::Invalid(text)
}

/// How `item` relates to each of its dependencies, in order. Once a run
/// started on `branch`, the item's current one, as that branch's fork
/// recorded, and only waits after a branchless run; before, as far as each
/// dependency's delivery and the item's pipeline `workspace` (`None` when
/// unknown) decide it now.
pub(crate) fn links(
    store: &Store,
    item: &QueueItem,
    (branch, workspace): (&str, Option<WorkspaceMode>),
) -> Result<Vec<DependencyLink>, ArchonError> {
    assert!(!branch.is_empty(), "an item's branch has a name");
    if ran_branchless(store, item)? {
        let waits = item.dependencies.iter().cloned();
        return Ok(waits.map(|id| DependencyLink::Waits { item: id }).collect());
    }
    let started_on = match store.stack_fork(&item.id)? {
        Some(fork) if fork.branch == branch => {
            Some(fork.review.filter(|r| r.direct).map(|r| r.item))
        }
        Some(_) => None,
        // Forked before Archon recorded forks: a run on the branch tells.
        None if ran_on(store, item, branch)? => Some(legacy_review(store, item, workspace)?),
        None => None,
    };
    let links = match started_on {
        Some(review) => forked(store, item, review.as_ref())?,
        None => unforked(store, item, workspace)?,
    };
    assert_eq!(
        links.len(),
        item.dependencies.len(),
        "one link a dependency"
    );
    assert!(
        links
            .iter()
            .zip(&item.dependencies)
            .all(|(l, id)| l.item() == id)
    );
    Ok(links)
}

/// Whether `item`'s current run, its live one or a finished item's last,
/// checked out no branch: a read-only or scratch run built on no dependency.
fn ran_branchless(store: &Store, item: &QueueItem) -> Result<bool, ArchonError> {
    let runs = store.runs_for_item(&item.id)?;
    assert!(runs.iter().all(|r| r.item == item.id), "the item's runs");
    let Some(newest) = runs.last() else {
        return Ok(false);
    };
    let current = !newest.state.is_terminal() || item.state.is_terminal();
    Ok(current && newest.branch.is_empty())
}

fn ran_on(store: &Store, item: &QueueItem, branch: &str) -> Result<bool, ArchonError> {
    let runs = store.runs_for_item(&item.id)?;
    assert!(runs.iter().all(|r| r.item == item.id), "the item's runs");
    Ok(runs.iter().any(|r| r.branch == branch))
}

/// The review an item forked before Archon recorded forks started on: its
/// passed review dependency, for a pipeline that checks a branch out.
fn legacy_review(
    store: &Store,
    item: &QueueItem,
    workspace: Option<WorkspaceMode>,
) -> Result<Option<QueueItemId>, ArchonError> {
    if workspace.is_some_and(|mode| mode != WorkspaceMode::Worktree) {
        return Ok(None);
    }
    super::onto::reviewed_dependency_item(store, item)
}

/// The links of an item whose branch forked: its stack parents, the review
/// it started on, and every other dependency only waited for.
fn forked(
    store: &Store,
    item: &QueueItem,
    review: Option<&QueueItemId>,
) -> Result<Vec<DependencyLink>, ArchonError> {
    let stacked = store.stack_parents(&item.id)?;
    assert!(stacked.iter().all(|p| p.item == item.id), "the item's own");
    assert!(
        stacked.iter().all(|p| Some(&p.parent_item) != review),
        "a branch on a review's head stacks on no parent"
    );
    let mut links = Vec::with_capacity(item.dependencies.len());
    for id in &item.dependencies {
        let link = match stacked.iter().find(|p| &p.parent_item == id) {
            Some(parent) => stacks(store, parent)?,
            None if review == Some(id) => reviewed_link(&store.item(id)?),
            None => DependencyLink::Waits { item: id.clone() },
        };
        links.push(link);
    }
    Ok(links)
}

/// The links of an item no run started on its current branch yet. Only a
/// worktree's branch builds on another item's code: a passed review's head
/// it will start from, or what the rest delivered by then.
fn unforked(
    store: &Store,
    item: &QueueItem,
    workspace: Option<WorkspaceMode>,
) -> Result<Vec<DependencyLink>, ArchonError> {
    let worktree = workspace.is_none_or(|mode| mode == WorkspaceMode::Worktree);
    let (ship, reviewed) = match (&item.repo, worktree) {
        (Some(repo), true) => (
            repo_ship(store, repo)?,
            super::onto::reviewed_dependency_item(store, item)?,
        ),
        _ => (None, None),
    };
    let mut links = Vec::with_capacity(item.dependencies.len());
    for id in &item.dependencies {
        let parent = store.item(id)?;
        assert_ne!(parent.id, item.id, "no item depends on itself");
        let link = match ship.filter(|_| parent.repo == item.repo) {
            _ if reviewed.as_ref() == Some(id) => reviewed_link(&parent),
            Some(ship) => unstarted(store, &parent, ship)?,
            None => DependencyLink::Waits { item: id.clone() },
        };
        links.push(link);
    }
    Ok(links)
}

/// How the repository `repo` ships now; `None` once it is unregistered.
fn repo_ship(store: &Store, repo: &RepoId) -> Result<Option<ShipMode>, ArchonError> {
    match store.repo(&crate::resolve::repo_ref(repo)) {
        Ok(found) => {
            assert_eq!(&found.id, repo, "the repository asked for");
            Ok(Some(found.ship))
        }
        Err(ArchonError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// A recorded stack parent, with the pull request its run had delivered to
/// when the item forked: a later run of the parent changes nothing here.
fn stacks(store: &Store, parent: &StackParent) -> Result<DependencyLink, ArchonError> {
    assert!(!parent.parent_branch.is_empty(), "recorded at the fork");
    let pull_request = pinned_pull_request(store, parent)?;
    Ok(DependencyLink::Stacks {
        item: parent.parent_item.clone(),
        branch: parent.parent_branch.clone(),
        pull_request,
        merged: parent.merged,
        closed: parent.closed,
    })
}

/// The pull request a stack `parent` row forked from: as recorded with it,
/// none after a local delivery, else as [`unrecorded_carried`] finds it.
pub(crate) fn pinned_pull_request(
    store: &Store,
    parent: &StackParent,
) -> Result<Option<PullRequestRef>, ArchonError> {
    assert!(!parent.parent_branch.is_empty(), "recorded at the fork");
    match (&parent.pull_request, &parent.parent_run) {
        (Some(pr), _) => Ok(Some(pr.clone())),
        (None, Some(_)) => Ok(None),
        (None, None) => match unrecorded_carried(store, parent, ShipMode::Pr)? {
            Some(Delivered::PullRequest { pr, .. }) => Ok(Some(pr)),
            _ => Ok(None),
        },
    }
}

/// What a stack `parent` recorded before forks kept their delivery carried:
/// the newest delivery its branch made before the child's branch forked, a
/// pull request or a shipped run's local one, a run with no recorded mode read
/// by `unrecorded`; `None` if none.
pub(crate) fn unrecorded_carried(
    store: &Store,
    parent: &StackParent,
    unrecorded: ShipMode,
) -> Result<Option<Delivered>, ArchonError> {
    assert!(parent.parent_run.is_none(), "a row with no recorded run");
    let forked = child_forked_at(store, &parent.item)?;
    let runs = store.runs_for_item(&parent.parent_item)?;
    for run in runs.into_iter().rev() {
        assert_eq!(run.item, parent.parent_item, "the parent's own run");
        let after_fork = forked.is_some_and(|forked| run.started_at >= forked);
        if run.branch != parent.parent_branch || after_fork {
            continue;
        }
        if let Some(recorded) = store.run_pull_request(&run.id)? {
            let run = Box::new(run);
            return Ok(Some(Delivered::PullRequest {
                run,
                pr: recorded.pr,
            }));
        }
        if run.shipped && delivered_locally(store, &run, unrecorded)? {
            return Ok(Some(Delivered::Local(Box::new(run))));
        }
    }
    Ok(None)
}

/// When `child`'s first run on the branch of its newest run started: when its
/// stack rows were recorded; `None` before it ran on a branch.
fn child_forked_at(
    store: &Store,
    child: &QueueItemId,
) -> Result<Option<archon_core::Timestamp>, ArchonError> {
    let runs = store.runs_for_item(child)?;
    assert!(
        runs.iter().all(|r| &r.item == child),
        "the child's own runs"
    );
    let Some(newest) = runs.iter().rev().find(|r| !r.branch.is_empty()) else {
        return Ok(None);
    };
    let first = runs.iter().find(|r| r.branch == newest.branch);
    assert!(first.is_some(), "the newest run is on its own branch");
    Ok(first.map(|run| run.started_at))
}

/// The passed review `parent` whose reviewed head the item started from:
/// the item builds on that pull request's commits.
fn reviewed_link(parent: &QueueItem) -> DependencyLink {
    let onto = parent.onto.as_deref().expect("a review item has `onto`");
    assert!(onto.review_only, "only a review item is started on");
    assert!(!onto.head_ref.is_empty(), "frozen with its head branch");
    DependencyLink::Stacks {
        item: parent.id.clone(),
        branch: onto.head_ref.clone(),
        pull_request: Some(onto.pr.clone()),
        merged: false,
        closed: false,
    }
}

/// A same-repository `parent` of a worktree item not forked yet: waited for
/// when it succeeded with nothing to build on, else decided at the start.
fn unstarted(
    store: &Store,
    parent: &QueueItem,
    ship: ShipMode,
) -> Result<DependencyLink, ArchonError> {
    let item = parent.id.clone();
    let succeeded = matches!(parent.state, QueueState::Succeeded { .. });
    let review = parent.onto.as_deref().is_some_and(|onto| onto.review_only);
    if !succeeded || review {
        return Ok(DependencyLink::Undecided { item });
    }
    Ok(match delivered(store, parent, ship)? {
        Delivered::Nothing => DependencyLink::Waits { item },
        Delivered::PullRequest { .. } | Delivered::Local(_) => DependencyLink::Undecided { item },
    })
}
