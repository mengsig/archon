//! What the store proves about where one of an item's branches forked
//! (ARCHITECTURE §8.8). A branch whose first run started since forks were
//! recorded has its [`StackFork`]. One forked before has none, and nothing
//! recorded since says what it carries: Archon refuses rather than rebuild it.

use std::collections::HashSet;

use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::queue::QueueItem;
use archon_queue::Store;
use archon_queue::store::stacks::StackFork;

/// What the store holds of the fork of one of an item's branches.
#[derive(Debug)]
pub(crate) enum Provenance {
    /// Recorded with the first run that started on the branch.
    Recorded(Box<StackFork>),
    /// A run started on it before forks were recorded: what it carries is unknown.
    Unrecorded,
    /// No run started on it yet: its fork is still to be decided.
    Unforked,
}

/// What is recorded of the fork of `owner`'s `branch`.
pub(crate) fn of(
    store: &Store,
    owner: &QueueItemId,
    branch: &str,
) -> Result<Provenance, ArchonError> {
    assert!(!branch.is_empty(), "a branch has a name");
    if let Some(fork) = store.branch_stack_fork(owner, branch)? {
        assert_eq!(fork.branch, branch, "the fork of the branch asked about");
        return Ok(Provenance::Recorded(Box::new(fork)));
    }
    let runs = store.runs_for_item(owner)?;
    assert!(runs.iter().all(|r| &r.item == owner), "the item's own runs");
    Ok(match runs.iter().any(|r| r.branch == branch) {
        true => Provenance::Unrecorded,
        false => Provenance::Unforked,
    })
}

/// Whether `item` can have stacked on nothing: it has no stack row and no
/// dependency in its own repository, and an item's dependencies are only
/// ever added to. Its unrecorded branch then provably carries no other item's.
pub(crate) fn builds_on_nothing(store: &Store, item: &QueueItem) -> Result<bool, ArchonError> {
    let rows = store.stack_parents(&item.id)?;
    assert!(
        rows.iter().all(|p| p.item == item.id),
        "the item's own rows"
    );
    if !rows.is_empty() {
        return Ok(false);
    }
    for id in &item.dependencies {
        assert_ne!(id, &item.id, "no item depends on itself");
        if store.item(id)?.repo == item.repo {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `Ok` once the records prove `owner`'s unrecorded `branch` carries no
/// reviewed pull request: no review item is among its same-repository
/// dependencies and stack parents, at any depth, nor among those of the item
/// whose branch a refresh or restack fix among them delivered on. Refused otherwise.
pub(crate) fn prove_no_review(
    store: &Store,
    owner: &QueueItem,
    branch: &str,
) -> Result<(), ArchonError> {
    assert!(!branch.is_empty(), "a branch has a name");
    let mut pending = vec![owner.clone()];
    let mut seen = HashSet::new();
    while let Some(next) = pending.pop() {
        if !seen.insert(next.id.clone()) {
            continue;
        }
        let rows = store.stack_parents(&next.id)?;
        assert!(rows.iter().all(|p| p.item == next.id), "the walked item's");
        let stacked = rows.into_iter().map(|p| p.parent_item);
        // A refresh or restack fix delivered on its owner's branch, with all that carries.
        let fixed = store.stack_fix(&next.id)?.map(|fix| fix.owner);
        assert_ne!(
            fixed.as_ref(),
            Some(&next.id),
            "a fix works for another item"
        );
        for id in next
            .dependencies
            .iter()
            .cloned()
            .chain(stacked)
            .chain(fixed)
        {
            let below = store.item(&id)?;
            if below.repo != owner.repo {
                continue;
            }
            if below.onto.as_deref().is_some_and(|onto| onto.review_only) {
                return Err(unproven_review(&owner.id, branch, &below.id));
            }
            pending.push(below);
        }
    }
    Ok(())
}

/// `Ok` once the records prove what `item`'s delivered `branch` carries, so it
/// may be restacked or refreshed in place: each stack row pins the run it
/// forked from, and a branch forked before forks were recorded built on nothing.
pub(crate) fn require_proven(
    store: &Store,
    item: &QueueItem,
    branch: &str,
) -> Result<(), ArchonError> {
    assert!(!branch.is_empty(), "a branch has a name");
    let rows = store.stack_parents(&item.id)?;
    assert!(
        rows.iter().all(|p| p.item == item.id),
        "the item's own rows"
    );
    if rows.iter().any(|p| p.parent_run.is_none()) {
        return Err(unproven_stack(&item.id, branch));
    }
    match of(store, &item.id, branch)? {
        Provenance::Unrecorded if !builds_on_nothing(store, item)? => {
            Err(unproven_stack(&item.id, branch))
        }
        _ => Ok(()),
    }
}

/// Why nothing is started, restacked or refreshed on `item`'s unrecorded
/// `branch`, or over a stack row of it that names no delivery.
pub(crate) fn unproven_stack(item: &QueueItemId, branch: &str) -> ArchonError {
    assert!(!branch.is_empty(), "a branch has a name");
    ArchonError::Invalid(format!(
        "{item}'s branch `{branch}` was forked before Archon recorded what a branch builds on, \
         so nothing proves which of its dependencies' changes it carries. Retry it fresh \
         (`archon queue retry {item} --fresh`): its new branch forks from them as they are now"
    ))
}

pub(crate) fn unproven_delivery(parent: &QueueItemId, child: &QueueItemId) -> ArchonError {
    assert_ne!(parent, child, "a dependency is another item");
    ArchonError::Invalid(format!(
        "Archon cannot determine what {parent}'s run delivered. Retry the owner fresh \
         (`archon queue retry {parent} --fresh`), then retry {child}"
    ))
}

/// Refuse work targeting a different branch from the owner's.
pub(crate) fn left_branch(item: &QueueItemId, branch: &str, now: &str) -> ArchonError {
    assert!(!branch.is_empty() && !now.is_empty(), "branches have names");
    assert_ne!(branch, now, "only a branch the item left");
    ArchonError::Invalid(format!(
        "{item} works on `{now}` now. Cannot start, restack or refresh `{branch}`. \
         Retry {item} (`archon queue retry {item}`, \
         or with `--fresh` for a new branch) to go on from `{now}`, and refresh it (`archon \
         queue refresh {item}`) once it has delivered"
    ))
}

/// Why nothing says whether `owner`'s unrecorded `branch` carries the pull
/// request `review` reviewed.
fn unproven_review(owner: &QueueItemId, branch: &str, review: &QueueItemId) -> ArchonError {
    assert_ne!(owner, review, "no item reviews itself");
    ArchonError::Invalid(format!(
        "{owner}'s branch `{branch}` was forked before Archon recorded what a branch builds on, \
         and review item {review} is among what it may build on, so nothing proves whether the \
         branch carries the pull request that review passed. Retry {owner} fresh (`archon queue \
         retry {owner} --fresh`): its new branch records what it carries"
    ))
}
