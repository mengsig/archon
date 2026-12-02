//! Whether a dependent builds on a same-repository dependency's code or only
//! waits for its result, decided from what the dependency's newest run
//! recorded delivering (ARCHITECTURE §8.8), never from a failed lookup.

use archon_core::dependency::DependencyLink;
use archon_core::error::ArchonError;
use archon_core::pull_request::OntoPullRequest;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::repo::ShipMode;
use archon_core::run::{PipelineRun, StageState};
use archon_queue::Store;
use archon_queue::store::stacks::StackParent;

use super::dependencies::is_plain_branch;
use super::ship::LOCAL_COMMIT_KEY;

/// What a dependency's newest run delivered, as recorded.
#[derive(Debug)]
pub(crate) enum Delivered {
    /// Nothing of its own to build on: it shipped nothing (no ship step, or
    /// no change was needed), or its commits went into the existing pull
    /// request its `onto` names. A dependent only waits for it.
    Nothing,
    /// A branch of its own, delivered by this run: in `pr` mode, with a pull
    /// request recorded for it.
    Branch(Box<PipelineRun>),
}

/// What `parent`'s newest run delivered in a repository shipping by `ship`:
/// in `pr` mode a pull request recorded for the run; with `local`, its branch
/// unless its record said no change was needed.
pub(crate) fn delivered(
    store: &Store,
    parent: &QueueItem,
    ship: ShipMode,
) -> Result<Delivered, ArchonError> {
    let Some(run) = store.runs_for_item(&parent.id)?.pop() else {
        return Ok(Delivered::Nothing);
    };
    assert_eq!(run.item, parent.id, "the parent's own run");
    if !run.shipped || !is_plain_branch(&run.branch) {
        return Ok(Delivered::Nothing);
    }
    match ship {
        ShipMode::Pr if parent.onto.is_some() => Ok(Delivered::Nothing),
        ShipMode::Pr => Ok(match store.run_pull_request(&run.id)? {
            Some(_) => Delivered::Branch(Box::new(run)),
            None => Delivered::Nothing,
        }),
        ShipMode::Local => Ok(match shipped_no_change(store, &run)? {
            true => Delivered::Nothing,
            false => Delivered::Branch(Box::new(run)),
        }),
    }
}

/// Whether a `local` run's record said no change was needed and nothing was
/// delivered: a ship agent's commit or a delivery without a record still is.
fn shipped_no_change(store: &Store, run: &PipelineRun) -> Result<bool, ArchonError> {
    assert!(run.shipped, "only a shipped run is asked about");
    let stages = store.stage_runs(&run.id)?;
    assert!(stages.iter().all(|s| s.run == run.id), "the run's stages");
    let completed = || stages.iter().filter(|s| s.state == StageState::Completed);
    let committed = completed().any(|s| {
        let data = s.structured.as_ref();
        data.is_some_and(|d| d.get(LOCAL_COMMIT_KEY).is_some())
    });
    let unchanged = completed()
        .any(|s| archon_pipeline::ship::no_change_reason(s.structured.as_ref()).is_some());
    Ok(unchanged && !committed)
}

/// Whether a dependent of `parent` builds on its code: its newest run
/// delivered a branch of its own in its repository.
pub(crate) fn builds_on(store: &Store, parent: &QueueItem) -> Result<bool, ArchonError> {
    let Some(repo) = &parent.repo else {
        return Ok(false);
    };
    let ship = store.repo(&crate::resolve::repo_ref(repo))?.ship;
    let delivered = delivered(store, parent, ship)?;
    assert!(
        matches!(delivered, Delivered::Nothing) || parent.onto.is_none() || ship == ShipMode::Local,
        "a pull request `onto` delivered no branch of its own"
    );
    Ok(matches!(delivered, Delivered::Branch(_)))
}

/// How `item` relates to each of its dependencies, in order: the stack
/// parents its start recorded, else what each delivered so far.
pub(crate) fn links(store: &Store, item: &QueueItem) -> Result<Vec<DependencyLink>, ArchonError> {
    let stacked = store.stack_parents(&item.id)?;
    let started = !store.runs_for_item(&item.id)?.is_empty();
    let ship = match &item.repo {
        Some(repo) => match store.repo(&crate::resolve::repo_ref(repo)) {
            Ok(repo) => Some(repo.ship),
            Err(ArchonError::NotFound(_)) => None,
            Err(error) => return Err(error),
        },
        None => None,
    };
    let reviewed = super::onto::reviewed_dependency(store, item)?;
    let mut links = Vec::with_capacity(item.dependencies.len());
    for id in &item.dependencies {
        if let Some(parent) = stacked.iter().find(|p| &p.parent_item == id) {
            links.push(stacks(store, parent)?);
            continue;
        }
        let parent = store.item(id)?;
        if let Some(link) = reviewed_link(&parent, reviewed.as_ref()) {
            links.push(link);
            continue;
        }
        let link = match ship.filter(|_| !started && parent.repo == item.repo) {
            None => DependencyLink::Waits { item: id.clone() },
            Some(ship) => unstarted(store, &parent, ship)?,
        };
        links.push(link);
    }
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

/// A recorded stack parent, with the pull request its run delivered to.
fn stacks(store: &Store, parent: &StackParent) -> Result<DependencyLink, ArchonError> {
    assert!(!parent.parent_branch.is_empty(), "recorded at the fork");
    let runs = store.runs_for_item(&parent.parent_item)?;
    let delivered = runs.iter().rev().find(|r| r.branch == parent.parent_branch);
    let recorded = match delivered {
        Some(run) => store.run_pull_request(&run.id)?,
        None => None,
    };
    Ok(DependencyLink::Stacks {
        item: parent.parent_item.clone(),
        branch: parent.parent_branch.clone(),
        pull_request: recorded.map(|recorded| recorded.pr),
        merged: parent.merged,
        closed: parent.closed,
    })
}

/// The passed review `parent` whose reviewed head the item starts from, if
/// it is the one: the item builds on that pull request's commits.
fn reviewed_link(parent: &QueueItem, reviewed: Option<&OntoPullRequest>) -> Option<DependencyLink> {
    let reviewed = reviewed?;
    let onto = parent
        .onto
        .as_deref()
        .filter(|onto| onto.pr == reviewed.pr)?;
    assert!(onto.review_only, "only a review item is started on");
    assert!(!onto.head_ref.is_empty(), "frozen with its head branch");
    Some(DependencyLink::Stacks {
        item: parent.id.clone(),
        branch: onto.head_ref.clone(),
        pull_request: Some(onto.pr.clone()),
        merged: false,
        closed: false,
    })
}

/// A same-repository `parent` of an item not started yet: waited for when
/// it succeeded with nothing to build on, else decided at the start.
fn unstarted(
    store: &Store,
    parent: &QueueItem,
    ship: ShipMode,
) -> Result<DependencyLink, ArchonError> {
    let item = parent.id.clone();
    if !matches!(parent.state, QueueState::Succeeded { .. }) {
        return Ok(DependencyLink::Undecided { item });
    }
    Ok(match delivered(store, parent, ship)? {
        Delivered::Nothing => DependencyLink::Waits { item },
        Delivered::Branch(_) => DependencyLink::Undecided { item },
    })
}
