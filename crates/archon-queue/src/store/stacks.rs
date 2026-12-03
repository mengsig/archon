//! Durable ancestry and merge progress for stacked item branches.

use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId, RepoId};
use archon_core::pull_request::{OntoPullRequest, OntoTarget, PullRequestRef};
use archon_core::queue::QueueItem;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::codec::{SqlContext, from_json, to_json, ts, write_tx};
use super::{Asked, Store};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackParent {
    pub item: QueueItemId,
    pub parent_item: QueueItemId,
    pub parent_branch: String,
    pub parent_sha: String,
    pub position: usize,
    #[serde(default)]
    pub repository_base: Option<String>,
    #[serde(default)]
    pub merged: bool,
    /// The parent's pull request closed unmerged: the child no longer stacks
    /// on it, and a reopened pull request does not make it a parent again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closed: bool,
    #[serde(default)]
    pub conflict: Option<String>,
    /// The child pull request head whose push `origin` rejected: nothing is
    /// retried until that head changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_attention: Option<String>,
    /// For a merged parent: the base commit the child was restacked over once
    /// it merged, whatever came of it, so a squash or rebase is handled once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed: Option<String>,
    /// The parent's run whose delivery the child forked from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run: Option<PipelineRunId>,
    /// The pull request that run had delivered to when the child forked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<PullRequestRef>,
}

impl StackParent {
    /// Whether the child still stacks on this parent: neither merged nor closed.
    pub fn is_open(&self) -> bool {
        !self.merged && !self.closed
    }
}

impl Store {
    /// The first open parent's branch and last incorporated SHA.
    #[cfg(feature = "testing")]
    pub fn stack_base(&self, item: &QueueItemId) -> Result<Option<(String, String)>, ArchonError> {
        Ok(self
            .stack_parents(item)?
            .into_iter()
            .find(StackParent::is_open)
            .map(|p| (p.parent_branch, p.parent_sha)))
    }

    pub fn stack_parents(&self, item: &QueueItemId) -> Result<Vec<StackParent>, ArchonError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT data FROM stacks WHERE item=?1 ORDER BY position")
            .ctx("read stack")?;
        let rows = stmt
            .query_map([item.as_str()], |row| row.get::<_, String>(0))
            .ctx("read stack")?;
        let parents: Vec<StackParent> = rows
            .map(|row| from_json(&row.ctx("read stack parent")?, "stack parent"))
            .collect::<Result<_, _>>()?;
        assert!(parents.iter().all(|p| &p.item == item));
        assert!(
            parents
                .windows(2)
                .all(|pair| pair[0].position < pair[1].position)
        );
        Ok(parents)
    }

    pub fn stacked_items(&self) -> Result<Vec<QueueItemId>, ArchonError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT DISTINCT item FROM stacks ORDER BY item")
            .ctx("list stacks")?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .ctx("list stacks")?;
        rows.map(|row| QueueItemId::parse(&row.ctx("read stacked item")?))
            .collect()
    }

    pub fn save_stack_parent(&mut self, parent: &StackParent) -> Result<(), ArchonError> {
        let tx = write_tx(&mut self.conn)?;
        validate_parent(&tx, parent)?;
        write_parent(&tx, parent)?;
        tx.commit().ctx("commit stack parent")
    }

    /// Save `parent`, read for its child's `branch`, only while that branch is
    /// still the child's newest fork and its row still pins the same parent run
    /// and branch: `false`, writing nothing, once a fresh fork replaced them.
    pub fn update_stack_parent(
        &mut self,
        branch: &str,
        parent: &StackParent,
    ) -> Result<bool, ArchonError> {
        assert!(!branch.is_empty(), "a child branch has a name");
        assert_ne!(branch, parent.parent_branch, "no branch stacks on itself");
        let tx = write_tx(&mut self.conn)?;
        let fork = match super::settings::kv_get(&tx, &stack_fork_key(&parent.item))? {
            Some(raw) => Some(from_json::<StackFork>(&raw, "stack fork")?),
            None => None,
        };
        // A branch forked before forks were recorded has none until a fresh fork.
        let same_fork = fork.is_none_or(|fork| fork.branch == branch);
        let stored = read_parent(&tx, &parent.item, &parent.parent_item)?;
        let same_row = stored.is_some_and(|row| {
            row.parent_run == parent.parent_run
                && row.parent_branch == parent.parent_branch
                && row.position == parent.position
        });
        if !(same_fork && same_row) {
            return Ok(false);
        }
        validate_parent(&tx, parent)?;
        write_parent(&tx, parent)?;
        tx.commit().ctx("commit stack parent")?;
        Ok(true)
    }

    /// The fork of `item`'s newest branch, once a run started on it.
    pub fn stack_fork(&self, item: &QueueItemId) -> Result<Option<StackFork>, ArchonError> {
        let Some(raw) = self.kv_get(&stack_fork_key(item))? else {
            return Ok(None);
        };
        let fork: StackFork = from_json(&raw, "stack fork")?;
        assert!(!fork.branch.is_empty(), "a fork names its branch");
        Ok(Some(fork))
    }

    /// The fork recorded when a run first started on `item`'s `branch`, kept
    /// after a fresh retry's new branch records its own; `None` before.
    pub fn branch_stack_fork(
        &self,
        item: &QueueItemId,
        branch: &str,
    ) -> Result<Option<StackFork>, ArchonError> {
        assert!(!branch.is_empty(), "a branch has a name");
        let fork = match self.kv_get(&branch_fork_key(item, branch))? {
            Some(raw) => Some(from_json::<StackFork>(&raw, "stack fork")?),
            None => self.stack_fork(item)?.filter(|fork| fork.branch == branch),
        };
        if fork.as_ref().is_some_and(|fork| fork.branch != branch) {
            return Err(ArchonError::Corrupt(format!(
                "kv {}: another branch's fork",
                branch_fork_key(item, branch)
            )));
        }
        Ok(fork)
    }

    /// Record `fork` with the parents `item`'s branch stacks on, none included:
    /// both replace an earlier branch's. A starting run records its own with
    /// [`Store::insert_run_forked`].
    pub fn record_stack_fork(
        &mut self,
        item: &QueueItemId,
        fork: &StackFork,
        parents: &[StackParent],
    ) -> Result<(), ArchonError> {
        let tx = write_tx(&mut self.conn)?;
        write_fork(&tx, item, fork, parents)?;
        tx.commit().ctx("commit stack ancestry")
    }
}

/// Replace `item`'s stack rows and fork with `parents` and `fork` in the open transaction `tx`.
pub(super) fn write_fork(
    tx: &rusqlite::Connection,
    item: &QueueItemId,
    fork: &StackFork,
    parents: &[StackParent],
) -> Result<(), ArchonError> {
    assert!(!tx.is_autocommit(), "written with what it records");
    assert!(!fork.branch.is_empty(), "a fork names its branch");
    assert!(
        parents.iter().all(|p| p.parent_branch != fork.branch),
        "no branch stacks on itself"
    );
    for (position, parent) in parents.iter().enumerate() {
        assert_eq!(&parent.item, item);
        assert_eq!(parent.position, position);
        validate_parent(tx, parent)?;
    }
    if let Some(review) = &fork.review {
        validate_review(tx, item, review)?;
    }
    tx.execute("DELETE FROM stacks WHERE item=?1", [item.as_str()])
        .ctx("replace stack")?;
    for parent in parents {
        write_parent(tx, parent)?;
    }
    keep_older_fork(tx, item, &fork.branch)?;
    let json = to_json(fork, "stack fork")?;
    super::settings::kv_set(tx, &branch_fork_key(item, &fork.branch), &json)?;
    super::settings::kv_set(tx, &stack_fork_key(item), &json)
}

/// Keep, under its own branch's key, the fork a record from before branch
/// keys holds for another branch than `branch`, which replaces it.
fn keep_older_fork(
    tx: &rusqlite::Connection,
    item: &QueueItemId,
    branch: &str,
) -> Result<(), ArchonError> {
    assert!(!tx.is_autocommit(), "written with the new fork");
    let Some(raw) = super::settings::kv_get(tx, &stack_fork_key(item))? else {
        return Ok(());
    };
    let older: StackFork = from_json(&raw, "stack fork")?;
    assert!(!older.branch.is_empty(), "a fork names its branch");
    let key = branch_fork_key(item, &older.branch);
    if older.branch == branch || super::settings::kv_get(tx, &key)?.is_some() {
        return Ok(());
    }
    super::settings::kv_set(tx, &key, &raw)
}

/// Where an item's branch started, recorded with its stack parents when a run
/// first started on it: each fresh retry's new branch records its own, and a
/// retry on the same branch keeps it, as that branch keeps its commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackFork {
    /// The branch the fork made.
    pub branch: String,
    /// The passed review whose commits the branch carries beneath its own,
    /// at any depth of its stack, as found when it forked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<CarriedReview>,
}

/// A pull request a review item passed whole, whose commits a branch carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedReview {
    /// The review item that passed it.
    pub item: QueueItemId,
    pub pr: OntoPullRequest,
    /// Where the change its reviewers read started.
    pub fork: String,
    /// The branch starts at the reviewed head itself, the review being one
    /// of the item's own dependencies, rather than through a stack parent.
    pub direct: bool,
}

fn stack_fork_key(item: &QueueItemId) -> String {
    format!("stack_fork:{item}")
}

/// The key of `item`'s `branch`'s own fork; an item id holds no `@`.
fn branch_fork_key(item: &QueueItemId, branch: &str) -> String {
    format!("stack_fork:{item}@{branch}")
}

/// A review a fork of `item` carries: a review item's frozen pull request,
/// one of the item's own dependencies when it starts on its head.
fn validate_review(
    conn: &rusqlite::Connection,
    item: &QueueItemId,
    review: &CarriedReview,
) -> Result<(), ArchonError> {
    assert_ne!(&review.item, item, "no item reviews itself");
    let child = super::items::load(conn, item)?;
    let reviewed = super::items::load(conn, &review.item)?;
    let frozen = reviewed.onto.as_deref();
    if frozen.is_none_or(|onto| !onto.review_only || onto.pr != review.pr.pr) {
        return Err(ArchonError::Invalid(format!(
            "{} is no review item of {}",
            review.item,
            review.pr.pr.url()
        )));
    }
    if review.direct && !child.dependencies.contains(&review.item) {
        return Err(ArchonError::Invalid(
            "an item starts only on a review it depends on".into(),
        ));
    }
    if !matches!(review.fork.len(), 40 | 64) || !review.fork.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(ArchonError::Invalid("invalid reviewed fork commit".into()));
    }
    Ok(())
}

/// An item that works on another item's branch: a restack fix, or a refresh.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StackFix {
    pub owner: QueueItemId,
    pub branch: String,
    pub team: bool,
    /// Set for a refresh: the base commit it must merge before it ships.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<Refresh>,
}

/// The fetched head of the base branch a refresh merges into the owner's branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refresh {
    pub base: String,
    pub sha: String,
    /// The branch's head when the refresh was queued: where its merge starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

impl Store {
    pub fn has_pending_stack_fix(&self, owner: &QueueItemId) -> Result<bool, ArchonError> {
        for id in self.stack_fixes_of(owner)? {
            if !self.item(&id)?.state.is_terminal() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The restack fixes and refreshes queued for `owner`, which work on its
    /// branch in its worktree, including a refresh that a later one for the
    /// same base commit replaced.
    pub fn stack_fixes_of(&self, owner: &QueueItemId) -> Result<Vec<QueueItemId>, ArchonError> {
        self.kv_prefix(&format!("restack_fix:{owner}:"))?
            .into_iter()
            .map(|(_, id)| QueueItemId::parse(&id))
            .collect()
    }

    pub fn stack_fix(&self, item: &QueueItemId) -> Result<Option<StackFix>, ArchonError> {
        self.kv_get(&format!("restack_target:{item}"))?
            .map(|raw| from_json(&raw, "restack target"))
            .transpose()
    }

    pub fn enqueue_stack_fix(
        &mut self,
        child: &archon_core::queue::QueueItem,
        run: &archon_core::run::PipelineRun,
        parent: &StackParent,
        sha: &str,
        conflict: &str,
    ) -> Result<QueueItemId, ArchonError> {
        use super::{items, settings};
        use archon_core::queue::QueueState;
        assert_eq!(run.item, child.id);
        assert_eq!(parent.item, child.id);
        let key = format!("restack_fix:{}:{}:{sha}", child.id, parent.parent_item);
        if let Some(id) = self.kv_get(&key)? {
            return QueueItemId::parse(&id);
        }
        let mut fix = child.clone();
        fix.id = QueueItemId::new();
        let note = format!("copied from {}", child.id);
        fix.model_plan = child.model_plan.copy_for(&child.id, &fix.id, Some(&note));
        fix.title = format!("Restack {}", child.id);
        fix.brief = format!(
            "Merge {sha}, the head of `{}`, into `{}` with `git merge {sha}`: Archon's own \
             merge of it conflicted, so nothing of it is on the branch yet. Conflicting \
             paths:\n{conflict}\nResolve them, commit the merge on the existing branch and \
             validate the resolution. It ships as this run's pipeline ships, into the pull \
             request the branch already has: never open a second one, and never rebase or \
             force-push.",
            parent.parent_branch, run.branch
        );
        fix.scope = Box::new(archon_core::brief::BriefScope::submitted(None));
        fix.dependencies.clear();
        fix.initiative = None;
        fix.origin = None;
        fix.supersedes = None;
        fix.state = QueueState::Queued;
        fix.created_at = archon_core::now();
        fix.updated_at = fix.created_at;
        let target = StackFix {
            owner: child.id.clone(),
            branch: run.branch.clone(),
            team: run.team_root.is_some(),
            refresh: None,
        };
        let tx = write_tx(&mut self.conn)?;
        items::insert_in(&tx, &fix, None, &Default::default())?;
        settings::kv_set(&tx, &key, fix.id.as_str())?;
        settings::kv_set(
            &tx,
            &format!("restack_target:{}", fix.id),
            &to_json(&target, "stack fix")?,
        )?;
        tx.commit().ctx("enqueue restack fix")?;
        Ok(fix.id)
    }
}

impl Store {
    /// Queue a refresh of `owner`, whose last run is `run`: an item on its branch
    /// that merges `refresh.sha` and ships into the same pull request. The one
    /// still to finish for that commit is returned again; another unfinished
    /// restack fix or refresh of `owner` refuses it. The refresh of an `onto`
    /// owner merges its pull request's head: that becomes the refresh's frozen head.
    pub fn enqueue_refresh(
        &mut self,
        owner: &archon_core::queue::QueueItem,
        run: &archon_core::run::PipelineRun,
        refresh: &Refresh,
    ) -> Result<archon_core::queue::QueueItem, ArchonError> {
        use super::{items, settings};
        use archon_core::queue::QueueState;
        assert_eq!(run.item, owner.id, "the owner's own run");
        assert!(!run.branch.is_empty(), "a refresh works on a branch");
        let key = format!("restack_fix:{}:refresh:{}", owner.id, refresh.sha);
        let mut replaced = None;
        if let Some(id) = self.kv_get(&key)? {
            let earlier = self.item(&QueueItemId::parse(&id)?)?;
            if !earlier.state.is_terminal() {
                return Ok(earlier);
            }
            replaced = Some(earlier.id);
        }
        if self.has_pending_stack_fix(&owner.id)? {
            return Err(ArchonError::InvalidTransition(format!(
                "{} has a restack fix or refresh still to finish, which works on its branch",
                owner.id
            )));
        }
        let mut fix = owner.clone();
        fix.id = QueueItemId::new();
        // The caller built the plan for this refresh; it moves to the refresh's own id.
        let note = format!("for the refresh of {}", owner.id);
        fix.model_plan = owner.model_plan.copy_for(&owner.id, &fix.id, Some(&note));
        fix.title = format!("Refresh {} onto {}", owner.id, refresh.base);
        fix.brief = refresh_brief(owner, &run.branch, refresh);
        fix.scope = Box::new(archon_core::brief::BriefScope::submitted(None));
        if let Some(onto) = fix.onto.as_mut() {
            assert_eq!(
                onto.head_ref, refresh.base,
                "an onto refresh merges its head"
            );
            onto.head_sha.clone_from(&refresh.sha);
        }
        fix.dependencies.clear();
        fix.initiative = None;
        fix.origin = None;
        fix.supersedes = None;
        fix.fresh_retries = 0;
        fix.state = QueueState::Queued;
        fix.created_at = archon_core::now();
        fix.updated_at = fix.created_at;
        let target = StackFix {
            owner: owner.id.clone(),
            branch: run.branch.clone(),
            team: run.team_root.is_some(),
            refresh: Some(refresh.clone()),
        };
        let tx = write_tx(&mut self.conn)?;
        let queued = items::insert_in(&tx, &fix, None, &Default::default())?;
        settings::kv_set(&tx, &key, fix.id.as_str())?;
        settings::kv_set(
            &tx,
            &format!("restack_target:{}", fix.id),
            &to_json(&target, "stack fix")?,
        )?;
        // A retry of the replaced one still works in the owner's worktree.
        if let Some(earlier) = &replaced {
            assert_ne!(earlier, &fix.id, "a new refresh replaces an earlier one");
            settings::kv_set(&tx, &format!("{key}:{earlier}"), earlier.as_str())?;
        }
        tx.commit().ctx("enqueue refresh")?;
        assert_eq!(queued.id, fix.id, "a new item, no replay");
        Ok(queued)
    }
}

impl Store {
    /// Queue `item`, asked `onto` the branch of `fix.owner` in a `ship = local`
    /// repository, as a fix that works on that branch, together with the owner's
    /// index entry. A replay of idempotency `key` returns its item, needing no `fix`.
    pub fn enqueue_onto_branch(
        &mut self,
        item: &QueueItem,
        (key, asked): (Option<&str>, &Asked),
        target: &OntoTarget,
        fix: Option<&StackFix>,
    ) -> Result<QueueItem, ArchonError> {
        use super::{items, settings};
        let tx = write_tx(&mut self.conn)?;
        let stored = items::insert_onto_in(&tx, item, key, asked, target)?;
        if stored.id != item.id {
            assert!(key.is_some(), "only a key returns an older item");
            return Ok(stored);
        }
        let Some(fix) = fix else {
            return Err(ArchonError::InvalidTransition(format!(
                "no item was stored for idempotency key {key:?}; enqueue again"
            )));
        };
        assert_ne!(fix.owner, item.id, "a fix works on another item's branch");
        assert!(fix.refresh.is_none(), "no base to merge");
        settings::kv_set(&tx, &onto_key(&fix.owner, &item.id), item.id.as_str())?;
        settings::kv_set(
            &tx,
            &format!("restack_target:{}", item.id),
            &to_json(fix, "stack fix")?,
        )?;
        tx.commit().ctx("enqueue onto a branch")?;
        Ok(stored)
    }

    /// `item`'s target when it was queued `onto` another item's branch.
    pub fn onto_branch(&self, item: &QueueItemId) -> Result<Option<StackFix>, ArchonError> {
        let Some(fix) = self.stack_fix(item)? else {
            return Ok(None);
        };
        let indexed = self.kv_get(&onto_key(&fix.owner, item))?;
        Ok(indexed.is_some().then_some(fix))
    }

    /// The items of `repo` with a run on `branch`, by id.
    pub fn items_with_run_branch(
        &self,
        repo: &RepoId,
        branch: &str,
    ) -> Result<Vec<QueueItemId>, ArchonError> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT DISTINCT r.item FROM runs r JOIN items i ON i.id = r.item
                 WHERE i.repo = ?1 AND json_extract(r.data, '$.branch') = ?2 ORDER BY r.item",
            )
            .ctx("list items by run branch")?;
        let rows = stmt
            .query_map(params![repo.as_str(), branch], |row| {
                row.get::<_, String>(0)
            })
            .ctx("list items by run branch")?;
        rows.map(|row| QueueItemId::parse(&row.ctx("read item by run branch")?))
            .collect()
    }
}

/// The owner's index entry of an item queued `onto` its branch.
fn onto_key(owner: &QueueItemId, item: &QueueItemId) -> String {
    format!("restack_fix:{owner}:onto:{item}")
}

/// What a refresh's agent is asked: merge the base in, resolve, keep the
/// checks green, and nothing more. The owner's brief is context only.
fn refresh_brief(owner: &archon_core::queue::QueueItem, branch: &str, refresh: &Refresh) -> String {
    let (base, sha) = (&refresh.base, &refresh.sha);
    assert!(
        !branch.is_empty() && !sha.is_empty(),
        "a branch and a commit"
    );
    let brief = format!(
        "Refresh `{branch}` onto `{base}`: merge {sha}, the head of `{base}` Archon just \
         fetched, into the branch with `git merge {sha}`, resolve any conflicts, commit the \
         merge on the existing branch and run the checks until they pass. That is the whole \
         job: change nothing beyond what the merge needs, and report any other finding as a \
         follow-up instead of fixing it. It ships as this run's pipeline ships, into the pull \
         request the branch already has: never open a second one, and never rebase or \
         force-push. Archon delivers it only once the branch holds {sha}.\n\n\
         {review}\n\n\
         The item refreshed, {}: {}. Its brief follows as read-only context, not as work \
         to do:\n\n",
        owner.id,
        owner.title,
        review = refresh_review_rules(refresh),
    );
    let context: String = owner
        .brief
        .lines()
        .map(|line| format!("> {line}\n"))
        .collect();
    format!("{brief}{context}")
}

/// How a refresh is reviewed: its merge resolution only when Archon recorded
/// the reviewed head it merges into, else the whole change from the new base.
fn refresh_review_rules(refresh: &Refresh) -> String {
    let sha = &refresh.sha;
    let Some(from) = &refresh.from else {
        return format!(
            "The branch head is not one a passing review read, so this refresh keeps its \
             owner's review level: the review reads the whole change from its new merge base \
             (`git merge-base {sha} HEAD`) to the head, conflict resolutions included."
        );
    };
    assert!(
        !from.is_empty() && from != sha,
        "a reviewed head the base is not"
    );
    format!(
        "Review covers the merge resolution only, never the whole change again: \
         `git show --remerge-diff <merge>` and any commit after the merge. Archon set this \
         refresh's review level from what the merge conflicts on: none for a clean merge or \
         one conflicting only in changelogs, top-level `*.md` or `docs/` files, where the \
         review that passed the branch at {from} stands and Archon refuses any code changed \
         beyond the merge; one reviewer for a code conflict, reading the resolution with \
         `base` set to the merge's first parent, {from}."
    )
}

fn validate_parent(conn: &rusqlite::Connection, parent: &StackParent) -> Result<(), ArchonError> {
    let child = super::items::load(conn, &parent.item)?;
    let ancestor = super::items::load(conn, &parent.parent_item)?;
    if child.repo.is_none()
        || child.repo != ancestor.repo
        || !child.dependencies.contains(&ancestor.id)
    {
        return Err(ArchonError::Invalid(
            "a stack parent must be a same-repository dependency".into(),
        ));
    }
    if parent.parent_branch.is_empty()
        || parent.parent_branch.starts_with('-')
        || parent.parent_branch.chars().any(char::is_control)
        || !matches!(parent.parent_sha.len(), 40 | 64)
        || !parent.parent_sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(ArchonError::Invalid(
            "invalid stack parent branch or commit".into(),
        ));
    }
    assert_ne!(parent.item, parent.parent_item);
    assert_eq!(child.repo, ancestor.repo);
    if parent.position >= child.dependencies.len() {
        return Err(ArchonError::Invalid(
            "stack position exceeds dependency count".into(),
        ));
    }
    Ok(())
}

fn read_parent(
    conn: &rusqlite::Connection,
    item: &QueueItemId,
    parent_item: &QueueItemId,
) -> Result<Option<StackParent>, ArchonError> {
    assert!(!conn.is_autocommit(), "read in the write it guards");
    let raw = conn
        .query_row(
            "SELECT data FROM stacks WHERE item=?1 AND parent_item=?2",
            [item.as_str(), parent_item.as_str()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ctx("read stack parent")?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let row: StackParent = from_json(&raw, "stack parent")?;
    assert!(
        &row.item == item && &row.parent_item == parent_item,
        "the row asked for"
    );
    Ok(Some(row))
}

fn write_parent(conn: &rusqlite::Connection, parent: &StackParent) -> Result<(), ArchonError> {
    assert!(!conn.is_autocommit());
    assert!(matches!(parent.parent_sha.len(), 40 | 64));
    assert!(
        !(parent.merged && parent.closed),
        "a pull request merged or closed"
    );
    let state = if parent.merged {
        "merged"
    } else if parent.closed {
        "closed"
    } else if parent.conflict.is_some() {
        "conflict"
    } else {
        "open"
    };
    conn.execute("INSERT INTO stacks (item,parent_item,position,parent_branch,parent_sha,state,updated_at,data)
            VALUES (?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(item,parent_item) DO UPDATE SET
            position=excluded.position,parent_branch=excluded.parent_branch,parent_sha=excluded.parent_sha,
            state=excluded.state,updated_at=excluded.updated_at,data=excluded.data",
            params![parent.item.as_str(), parent.parent_item.as_str(), parent.position as i64,
                parent.parent_branch, parent.parent_sha, state, ts(&archon_core::now()), to_json(parent,"stack parent")?])
            .ctx("save stack parent")?;
    Ok(())
}
