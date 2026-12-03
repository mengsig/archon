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
use archon_core::run::{PipelineRun, StageRun, StageState};
use archon_pipeline::ship::{ShipOutcome, ShipRecord, no_change_reason};
use archon_queue::Store;
use archon_queue::store::stacks::StackParent;

use super::dependencies::is_plain_branch;
use super::provenance::{self, Provenance};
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

/// What the newest run proves it delivered, from what archond itself kept of
/// its delivery: never from a field an agent's result may carry. A run that
/// finished before archond kept it is read from its results only where they
/// agree; a pruned one without such results or a retained mode, or with
/// results that disagree, leaves the answer unknown.
pub(crate) fn delivered(
    store: &Store,
    parent: &QueueItem,
) -> Result<Option<Delivered>, ArchonError> {
    let Some(run) = store.runs_for_item(&parent.id)?.pop() else {
        return Ok(Some(Delivered::Nothing));
    };
    assert_eq!(run.item, parent.id, "the parent's own run");
    if !run.shipped || !is_plain_branch(&run.branch) {
        return Ok(Some(Delivered::Nothing));
    }
    if let Some(recorded) = store.run_pull_request(&run.id)? {
        assert!(recorded.pr.number > 0, "a pull request GitHub numbered");
        return Ok(Some(match parent.onto {
            Some(_) => Delivered::Nothing,
            None => Delivered::PullRequest {
                run: Box::new(run),
                pr: recorded.pr,
            },
        }));
    }
    match super::ship::retained_delivery(store, &run.id)? {
        Some(true) => return Ok(Some(Delivered::Local(Box::new(run)))),
        Some(false) => return Ok(Some(Delivered::Nothing)),
        None => {}
    }
    if let Some(ShipOutcome::Shipped {
        pr_url: None,
        commit,
        ..
    }) = super::ship::recorded_outcome(store, &run.id)?
    {
        assert!(!commit.is_empty(), "a shipped outcome names its commit");
        return Ok(Some(Delivered::Local(Box::new(run))));
    }
    let stages = match store.stage_runs_strict(&run.id) {
        Ok(stages) => stages,
        Err(error @ ArchonError::Corrupt(_)) => {
            tracing::warn!(run = %run.id, %error, "legacy delivery cannot be determined");
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    assert!(stages.iter().all(|s| s.run == run.id), "the run's stages");
    match legacy_record(&stages) {
        Some(Record::NoChange) => return Ok(Some(Delivered::Nothing)),
        Some(Record::ShippedLocally) => return Ok(Some(Delivered::Local(Box::new(run)))),
        Some(Record::Ambiguous) => return Ok(None),
        Some(Record::Unproven) | None => {}
    }
    let mode = super::recover::recorded_ship_mode(store, &run.id)?;
    Ok(mode.map(|mode| match mode {
        ShipMode::Local => Delivered::Local(Box::new(run)),
        ShipMode::Pr => Delivered::Nothing,
    }))
}

/// What the results of a run archond delivered prove of that delivery, for a
/// run that finished before archond kept how it delivered.
#[derive(Debug, PartialEq, Eq)]
enum Record {
    /// Only "no change needed" claims, which archond verified: nothing shipped.
    NoChange,
    /// Only ship records, one holding the commit archond's local delivery wrote.
    ShippedLocally,
    /// Both a claim and a record: which stage's the engine read is not kept.
    Ambiguous,
    /// Ship records without that commit: the mode the run kept decides.
    Unproven,
}

/// What `stages`' results say of a delivery archond made before it kept how
/// it delivered; `None` when a ship stage of the pipeline delivered instead,
/// a stage's kind is unknown, or no result is a record or a claim. Which
/// stage wrote the run's record is not kept, so one stage's claim and
/// another's record refuse to decide. An agent's `local_commit` in a claim
/// never counts: archond writes it only into a record it shipped.
fn legacy_record(stages: &[StageRun]) -> Option<Record> {
    let completed = || stages.iter().filter(|s| s.state == StageState::Completed);
    let daemon_shipped = completed().all(|s| s.kind.is_some_and(|k| k != StageKind::Ship));
    if !daemon_shipped {
        return None;
    }
    let results = || completed().filter_map(|s| s.structured.as_ref());
    let claimed = results().any(|data| no_change_reason(Some(data)).is_some());
    let records: Vec<&serde_json::Value> = results()
        .filter(|data| ShipRecord::read(Some(data)).is_ok())
        .collect();
    assert!(
        records
            .iter()
            .all(|data| no_change_reason(Some(data)).is_none()),
        "a record is no claim"
    );
    let committed = records.iter().any(|data| {
        let local = data
            .get(LOCAL_COMMIT_KEY)
            .and_then(serde_json::Value::as_str);
        local.is_some_and(crate::worktree::stack::is_commit_id)
    });
    match (claimed, records.is_empty()) {
        (true, true) => Some(Record::NoChange),
        (true, false) => Some(Record::Ambiguous),
        (false, true) => None,
        (false, false) if committed => Some(Record::ShippedLocally),
        (false, false) => Some(Record::Unproven),
    }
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
/// recorded, and only waits after a branchless run or before one its
/// pipeline `workspace` starts with no branch; before, as far as each
/// dependency's delivery and the item's pipeline `workspace` (`None` when
/// unknown) decide it now. A branch forked before forks were recorded shows
/// its stack rows and claims nothing more.
pub(crate) fn links(
    store: &Store,
    item: &QueueItem,
    (branch, workspace): (&str, Option<WorkspaceMode>),
) -> Result<Vec<DependencyLink>, ArchonError> {
    assert!(!branch.is_empty(), "an item's branch has a name");
    if ran_branchless(store, item)? || starts_branchless(store, item, workspace)? {
        let waits = item.dependencies.iter().cloned();
        return Ok(waits.map(|id| DependencyLink::Waits { item: id }).collect());
    }
    let links = match provenance::of(store, &item.id, branch)? {
        Provenance::Recorded(fork) => {
            let review = fork.review.filter(|r| r.direct).map(|r| r.item);
            forked(store, item, review.as_ref())?
        }
        Provenance::Unforked => unforked(store, item, workspace)?,
        Provenance::Unrecorded => unrecorded(store, item)?,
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

/// Whether `item` waits for a run its pipeline's `workspace` starts with no
/// branch checked out: the branch an earlier run forked is not built on.
fn starts_branchless(
    store: &Store,
    item: &QueueItem,
    workspace: Option<WorkspaceMode>,
) -> Result<bool, ArchonError> {
    let branchless = workspace.is_some_and(|mode| mode != WorkspaceMode::Worktree);
    if !branchless || item.state.is_terminal() {
        return Ok(false);
    }
    let runs = store.runs_for_item(&item.id)?;
    assert!(runs.iter().all(|r| r.item == item.id), "the item's runs");
    Ok(runs.last().is_none_or(|newest| newest.state.is_terminal()))
}

/// The links of an item whose branch forked before forks were recorded: the
/// stack rows Archon keeps restacking, with no pull request claimed for
/// them, and for any other dependency in its repository, nothing known.
fn unrecorded(store: &Store, item: &QueueItem) -> Result<Vec<DependencyLink>, ArchonError> {
    let stacked = store.stack_parents(&item.id)?;
    assert!(stacked.iter().all(|p| p.item == item.id), "the item's own");
    let mut links = Vec::with_capacity(item.dependencies.len());
    for id in &item.dependencies {
        assert_ne!(id, &item.id, "no item depends on itself");
        let link = match stacked.iter().find(|p| &p.parent_item == id) {
            Some(parent) => stacks(parent),
            None if store.item(id)?.repo == item.repo => {
                DependencyLink::Unrecorded { item: id.clone() }
            }
            None => DependencyLink::Waits { item: id.clone() },
        };
        links.push(link);
    }
    Ok(links)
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
            Some(parent) => stacks(parent),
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
    let (registered, reviewed) = match (&item.repo, worktree) {
        (Some(repo), true) => (
            repo_registered(store, repo)?,
            super::onto::reviewed_dependency_item(store, item)?,
        ),
        _ => (false, None),
    };
    let mut links = Vec::with_capacity(item.dependencies.len());
    for id in &item.dependencies {
        let parent = store.item(id)?;
        assert_ne!(parent.id, item.id, "no item depends on itself");
        let link = if reviewed.as_ref() == Some(id) {
            reviewed_link(&parent)
        } else if registered && parent.repo == item.repo {
            unstarted(store, &parent)?
        } else {
            DependencyLink::Waits { item: id.clone() }
        };
        links.push(link);
    }
    Ok(links)
}

fn repo_registered(store: &Store, repo: &RepoId) -> Result<bool, ArchonError> {
    match store.repo(&crate::resolve::repo_ref(repo)) {
        Ok(found) => {
            assert_eq!(&found.id, repo, "the repository asked for");
            Ok(true)
        }
        Err(ArchonError::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// A stack `parent` row, with the pull request pinned to it when the item
/// forked: a later run of the parent changes nothing here. A row kept from
/// before forks pinned them names none.
fn stacks(parent: &StackParent) -> DependencyLink {
    assert!(!parent.parent_branch.is_empty(), "recorded at the fork");
    assert_ne!(parent.item, parent.parent_item, "no item stacks on itself");
    // A pull request counts only as pinned with the run that delivered it.
    let pinned = parent.parent_run.as_ref().and(parent.pull_request.as_ref());
    DependencyLink::Stacks {
        item: parent.parent_item.clone(),
        branch: parent.parent_branch.clone(),
        pull_request: pinned.cloned(),
        merged: parent.merged,
        closed: parent.closed,
    }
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
fn unstarted(store: &Store, parent: &QueueItem) -> Result<DependencyLink, ArchonError> {
    let item = parent.id.clone();
    let succeeded = matches!(parent.state, QueueState::Succeeded { .. });
    let review = parent.onto.as_deref().is_some_and(|onto| onto.review_only);
    if !succeeded || review {
        return Ok(DependencyLink::Undecided { item });
    }
    Ok(match delivered(store, parent)? {
        Some(Delivered::Nothing) => DependencyLink::Waits { item },
        _ => DependencyLink::Undecided { item },
    })
}
