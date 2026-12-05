//! The SQLite store (ARCHITECTURE §3, §16). Only `archond` opens it. WAL
//! mode, `busy_timeout = 5s`, foreign keys on, forward-only migrations
//! tracked in `schema_migrations`. Each record is kept whole as JSON in a
//! `data` column; the columns that are queried and filtered are derived
//! from it by the same write, so the two never disagree.
//!
//! Every write runs in one `BEGIN IMMEDIATE` transaction and checks its
//! preconditions (legal state edges via `QueueState::can_transition_to`,
//! finished runs staying finished, stage runs only moving forward) before
//! the first statement, so a refused change writes nothing.

mod changes;
pub use changes::{KEEP_DAYS as CHANGES_KEEP_DAYS, KEEP_ROWS as CHANGES_KEEP_ROWS, acting_as};
mod codec;
mod cost;
mod delegated;
mod design;
mod directives;
mod evidence_links;
mod feed;
mod gates;
mod github_links;
mod github_objects;
pub use github_objects::{CachedObject, MAX_ETAG_BYTES, SyncTarget};
mod github_outbox;
pub use github_outbox::{
    MAX_OUTBOX_ERROR_CHARS, OutboxIntent, OutboxPurpose, OutboxRow, OutboxState,
};
mod graph;
mod handoffs;
pub mod initiatives;
mod items;
pub use items::{Asked, EnqueueReplay, PlanFieldCount};
mod lessons;
mod merges;
mod model_evidence;
mod modes;
mod operator_feedback;
mod outcomes;
mod pull_requests;
mod queue_timing;
mod repos;
mod retention;
mod routing;
mod work_units;
pub use retention::HistoryPruned;
pub use schema::WAL_SIZE_LIMIT;
mod run_edits;
mod run_plans;
mod run_reviews;
mod stage_timing;
pub use run_reviews::RunReview;
mod runs;
pub use runs::UnreadableRun;
mod intent;
mod schema;
mod settings;
mod snapshot;
mod spend;
pub mod stacks;
mod stage_spend;
mod timing_report;
mod tracked;
pub use tracked::{Claim, TrackedRequest};

use std::collections::BTreeMap;
use std::path::Path;

use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherQuestionRef};
use archon_core::autonomy::Directive;
use archon_core::cost::{CostGroup, CostReport, DayRange};
use archon_core::error::ArchonError;
use archon_core::id::{
    DirectiveId, PipelineRunId, QuestionId, QueueItemId, RepoId, ReportId, StageRunId,
};
use archon_core::merge::MergeRequest;
use archon_core::notify::{FeedEntry, FeedItem, Question};
use archon_core::protocol::{ItemQuery, RepoRef, RunPlan};
use archon_core::pull_request::OntoTarget;
use archon_core::queue::{PauseState, QueueItem, QueueState};
use archon_core::repo::Repo;
use archon_core::run::{OperatorGate, PipelineRun, StageRun};
use archon_core::steer::RunEdit;

use crate::data_lock::DataLock;
use crate::dispatch::DispatchSnapshot;
use stacks::{StackFork, StackParent};

pub use design::{FinishRecord, NewDesignNote, NewDesignSession, NoteChange, SessionPatch};
pub use model_evidence::ModelEvidenceSnapshot;
pub use model_evidence::{CohortEvidence, RouteEvidence, RouteQuery, preferred_route};
pub use operator_feedback::CorrectionFacts;
pub use pull_requests::{PullRequestTimes, RunPullRequest};
pub use run_edits::RecordedEdit;

/// Well-known `kv` keys.
pub mod keys {
    pub use super::design::keys::{design_owed, design_seq};
    use archon_core::id::QueueItemId;

    pub const ORCHESTRATOR_AGENT: &str = "orchestrator_agent";
    pub const ORCHESTRATOR_GENERATION: &str = "orchestrator_generation";
    pub const CURSOR_ORCHESTRATOR: &str = "aether_cursor_orchestrator";
    pub const CURSOR_FLEET: &str = "aether_cursor_fleet";
    pub const AETHER_INSTANCE: &str = "aether_instance_id";
    /// A stage run's reserved spawn request.
    pub const STAGE_SPAWN_PREFIX: &str = "spawn_request:";
    /// A delayed stage run's earliest working time, kept with its history.
    pub const STAGE_DEFERRED_UNTIL_PREFIX: &str = "stage_deferred_until:";
    /// The last feed seq mirrored to Aether's notification center.
    pub const CURSOR_NOTIFICATION_CENTER: &str = "notification_center_feed_cursor";
    /// Prefix: + question id → the notification whose answer was refused.
    pub const NOTIFICATION_CENTER_REFUSED: &str = "notification_center_refused:";
    /// Prefix: + queue item id → a `review` item's passed review whose
    /// required pull request comment is still owed; pruned with the item.
    pub const REVIEW_POST_PREFIX: &str = "review_post:";
    /// Prefix: + queue item id → the JSON list of keys of the blockers posted for it.
    pub const NOTIFICATION_CENTER_BLOCKERS: &str = "notification_center_blockers:";
    /// `<item>`: the feed head when a view of the settled item last asked the
    /// notification center to resolve what it holds for it.
    pub const NOTIFICATION_CENTER_VIEWED: &str = "notification_center_viewed:";

    /// The stage list an item keeps from a shape steer.
    pub fn item_shape(item: &QueueItemId) -> String {
        format!("shape:{item}")
    }

    /// A repository's saved design preview recipe.
    pub fn design_recipe(repo: &archon_core::id::RepoId) -> String {
        format!("design_recipe:{repo}")
    }

    /// How many times a repository's design recipe was saved or cleared.
    pub fn design_recipe_revision(repo: &archon_core::id::RepoId) -> String {
        format!("design_recipe_revision:{repo}")
    }
}

/// Latest absolute usage for one Aether agent (`agent.usage_updated`).
#[derive(Debug, Clone, PartialEq)]
pub struct SpendRow {
    pub agent: AetherAgentId,
    pub item: Option<QueueItemId>,
    /// Raw Aether amounts retained for budget accounting, independent of basis.
    pub cost_usd: f64,
    pub cost_basis: archon_core::cost::CostBasis,
    /// Aether's word that no invocation is missing from `cost_usd`; `None`
    /// when it did not say.
    pub cost_complete: Option<bool>,
    pub estimated_cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub at: Timestamp,
}

/// What a kept agent and every agent beneath it had been charged when it
/// passed to `attempt` of its slot, or woke for it: where that run's cost starts.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentHandoff {
    pub attempt: u32,
    /// How many runs of `attempt` held the agent before: 0 unless woken.
    pub wake: u32,
    /// Each agent of the subtree the ledger had charged by then.
    pub spent: std::collections::BTreeMap<AetherAgentId, f64>,
}

impl AgentHandoff {
    /// What `agent` had been charged by the hand-off; 0 if nothing.
    pub fn spent_by(&self, agent: &AetherAgentId) -> f64 {
        self.spent.get(agent).copied().unwrap_or(0.0)
    }
    /// Where the hand-off falls among its agent's: (attempt, wake).
    pub fn at(&self) -> (u32, u32) {
        (self.attempt, self.wake)
    }
}

/// What [`Store::finish_run`] committed: the settled item, the feed
/// answers that closed the questions of the gates it withdrew, and the
/// notices [`FinishWrites`] added.
#[derive(Debug, Clone, PartialEq)]
pub struct FinishedRun {
    pub item: QueueItem,
    pub answers: Vec<FeedItem>,
    pub notices: Vec<FeedItem>,
}

/// What a caller writes in the transaction that finishes a run, so none of it
/// is left half done by a crash: `kv` keys set or deleted, and feed notices.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FinishWrites {
    pub set: Vec<(String, String)>,
    pub delete: Vec<String>,
    pub notices: Vec<FeedEntry>,
}

/// What a store keeps in memory beside its connection.
#[derive(Debug, Default)]
struct Learned {
    config: archon_core::config::LearningConfig,
    config_loaded: bool,
    /// Aether's connected models with their tiers, refreshed while stale.
    catalog: archon_core::model_tier::ModelCatalog,
    catalog_at: Option<archon_core::Timestamp>,
    catalog_generation: Option<u64>,
}

#[derive(Debug)]
pub struct Store {
    conn: rusqlite::Connection,
    /// Shared with the readers opened beside this store, so they read alike.
    learned: std::sync::Arc<std::sync::Mutex<Learned>>,
    /// The data directory's lock for an on-disk store opened read-write.
    /// Declared last, so it is released only after the connection closes.
    lock: Option<DataLock>,
}

impl Store {
    /// Opens (creating if needed) the on-disk store and brings its schema up to date, holding the
    /// data dir's lock shared. Refuses a store of a newer Archon, or one an archond owns.
    pub fn open(path: &Path) -> Result<Self, ArchonError> {
        let dir = store_dir(path);
        modes::create_private_dir(dir)?;
        let lock = DataLock::share(dir)?;
        Self::open_locked(path, lock)
    }

    /// Opens archond's store under its exclusive [`DataLock`] on the store's directory, held
    /// for as long as the store is open.
    pub fn open_owned(path: &Path, lock: DataLock) -> Result<Self, ArchonError> {
        assert!(lock.is_exclusive(), "archond opens its store exclusively");
        assert_eq!(
            store_dir(path),
            lock.data_dir(),
            "the lock is on the store's own directory"
        );
        Self::open_locked(path, lock)
    }

    /// The store's directory is made 0700 and its files 0600, a store made
    /// before either was kept private included. archond's open cuts the WAL
    /// back to nothing when no reader holds it.
    fn open_locked(path: &Path, lock: DataLock) -> Result<Self, ArchonError> {
        let exclusive = lock.is_exclusive();
        modes::make_private(store_dir(path), path)?;
        let conn = rusqlite::Connection::open(path)
            .map_err(|e| codec::store_error(&format!("open {}", path.display()), &e))?;
        let mut store = Self::init(conn, true)?;
        if exclusive {
            schema::defer_checkpoints(&store.conn)?;
            truncate_wal(&store.conn)?;
        }
        store.lock = Some(lock);
        Ok(store)
    }

    /// Opens the on-disk store read-only, as `archon gc --offline` reads it
    /// with archond stopped: nothing is created or migrated, and a store
    /// of another schema version is refused. Without a `-wal` file, as a
    /// writer that closed cleanly leaves it, the store is opened immutable,
    /// creating no `-wal` or `-shm` on a disk that may be full: the caller
    /// must keep writers out meanwhile (the daemon lock does).
    pub fn open_read_only(path: &Path) -> Result<Self, ArchonError> {
        use rusqlite::OpenFlags;
        let opening = |e: &rusqlite::Error| {
            codec::store_error(&format!("open {} read-only", path.display()), e)
        };
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        let conn = if Path::new(&wal).exists() {
            rusqlite::Connection::open_with_flags(path, flags)
        } else {
            let uri = schema::immutable_uri(path)
                .map_err(|e| ArchonError::io(format!("resolving {}", path.display()), e))?;
            rusqlite::Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)
        };
        let conn = conn.map_err(|e| opening(&e))?;
        schema::check_read_only(&conn)?;
        Ok(Self {
            conn,
            learned: Default::default(),
            lock: None,
        })
    }

    /// A read-only connection to the store archond writes, for the reads it
    /// serves: in WAL mode it reads the last commit and never waits on the
    /// writer. Unlike [`Self::open_read_only`] it is never immutable. It
    /// shares this store's learning config and model catalog.
    pub fn open_reader(&self, path: &Path) -> Result<Self, ArchonError> {
        let mut reader = Self::open_live_reader(path)?;
        reader.learned = std::sync::Arc::clone(&self.learned);
        Ok(reader)
    }

    /// Open a read-only connection that can share a WAL with a live writer.
    pub fn open_live_reader(path: &Path) -> Result<Self, ArchonError> {
        use rusqlite::OpenFlags;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = rusqlite::Connection::open_with_flags(path, flags)
            .map_err(|e| codec::store_error(&format!("open reader {}", path.display()), &e))?;
        schema::check_read_only(&conn)?;
        schema::check_wal(&conn)?;
        Ok(Self {
            conn,
            learned: Default::default(),
            lock: None,
        })
    }

    /// Hold one read snapshot on this reader until [`Store::end_snapshot`],
    /// so every read in between sees the same commit. A snapshot that a
    /// failed end left open is rolled back first.
    pub fn begin_snapshot(&self) -> Result<(), ArchonError> {
        use codec::SqlContext;
        let read_only = self
            .conn
            .is_readonly(rusqlite::MAIN_DB)
            .ctx("ask whether the connection only reads")?;
        assert!(read_only, "only a reader holds a snapshot");
        if !self.conn.is_autocommit() {
            self.conn
                .execute_batch("ROLLBACK")
                .ctx("roll back a reader's earlier snapshot")?;
        }
        self.conn
            .execute_batch("BEGIN DEFERRED")
            .ctx("begin a reader's snapshot")?;
        assert!(!self.conn.is_autocommit(), "the snapshot is open");
        Ok(())
    }

    /// End the snapshot [`Store::begin_snapshot`] opened, if one is open.
    pub fn end_snapshot(&self) -> Result<(), ArchonError> {
        use codec::SqlContext;
        if self.conn.is_autocommit() {
            return Ok(());
        }
        self.conn
            .execute_batch("COMMIT")
            .ctx("end a reader's snapshot")?;
        assert!(self.conn.is_autocommit(), "the snapshot is closed");
        Ok(())
    }

    /// Held only to read or set a field; no store call is made under it.
    fn learned(&self) -> std::sync::MutexGuard<'_, Learned> {
        self.learned.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn open_in_memory() -> Result<Self, ArchonError> {
        let conn = rusqlite::Connection::open_in_memory()
            .map_err(|e| ArchonError::Store(format!("open in-memory store: {e}")))?;
        Self::init(conn, false)
    }

    fn init(mut conn: rusqlite::Connection, on_disk: bool) -> Result<Self, ArchonError> {
        schema::configure(&conn, on_disk)?;
        let version = schema::migrate(&mut conn)?;
        debug_assert_eq!(version, schema::MIGRATIONS.len());
        Ok(Self {
            conn,
            learned: Default::default(),
            lock: None,
        })
    }

    // ----- repositories ----------------------------------------------------
    /// Names and paths are unique; the name must pass `Repo::valid_name`.
    pub fn insert_repo(&mut self, repo: &Repo) -> Result<(), ArchonError> {
        repos::insert(&mut self.conn, repo)
    }
    /// By `repo_…` id, then by name; `NotFound` otherwise.
    pub fn repo(&self, reference: &RepoRef) -> Result<Repo, ArchonError> {
        repos::find(&self.conn, reference)
    }
    /// Ordered by name.
    pub fn repos(&self) -> Result<Vec<Repo>, ArchonError> {
        repos::all(&self.conn)
    }
    pub fn update_repo(&mut self, repo: &Repo) -> Result<(), ArchonError> {
        repos::update(&mut self.conn, repo)
    }
    /// Refused while the repository has non-terminal items. It also leaves
    /// the pause state.
    pub fn remove_repo(&mut self, id: &RepoId) -> Result<(), ArchonError> {
        repos::remove(&mut self.conn, id)
    }

    // ----- queue items -----------------------------------------------------
    /// Returns the existing item when `idempotency_key` was used before with
    /// the same request, and refuses a key reused for a different request.
    /// A new item must be `queued`; its repository and dependencies must
    /// exist, and the dependencies must not form a cycle.
    ///
    /// Inserts as if every knob of `item` was asked for, so a key from before
    /// autonomy existed never matches; enqueues use [`Self::insert_enqueued`].
    pub fn insert_item(
        &mut self,
        item: &QueueItem,
        idempotency_key: Option<&str>,
    ) -> Result<QueueItem, ArchonError> {
        let asked = Asked::everything(item);
        items::insert(&mut self.conn, item, idempotency_key, &asked)
    }
    /// [`Self::insert_item`] for an enqueue that asked for the knobs and plan
    /// `asked`. A key used before autonomy existed matches a retry that asks
    /// for no knob.
    pub fn insert_enqueued(
        &mut self,
        item: &QueueItem,
        idempotency_key: Option<&str>,
        asked: &Asked,
    ) -> Result<QueueItem, ArchonError> {
        items::insert(&mut self.conn, item, idempotency_key, asked)
    }
    /// The stored item when `item` replays idempotency `key` (see
    /// `items::replayed`); a different request under the key is refused.
    pub fn replayed_enqueue(
        &self,
        item: &QueueItem,
        key: &str,
        asked: (&Asked, Option<&OntoTarget>),
    ) -> Result<Option<QueueItem>, ArchonError> {
        let mut stored = items::replayed(&self.conn, item, key, asked)?;
        if let Some(stored) = &mut stored {
            self.canonicalize_items(std::slice::from_mut(stored));
        }
        Ok(stored)
    }
    /// The original target and legacy plan for a keyed replay. Refuses a different target.
    pub fn enqueue_replay(
        &self,
        key: &str,
        target: Option<&OntoTarget>,
    ) -> Result<Option<EnqueueReplay>, ArchonError> {
        items::enqueue_replay(&self.conn, key, target)
    }
    /// The plan a fingerprint from before `asked_plan` filled for idempotency
    /// `key`, which a replay of it is matched by (see `items::legacy_plan`).
    pub fn legacy_replay_plan(
        &self,
        key: &str,
    ) -> Result<Option<archon_core::model::ModelPlan>, ArchonError> {
        items::legacy_plan(&self.conn, key)
    }
    pub fn item(&self, id: &QueueItemId) -> Result<QueueItem, ArchonError> {
        let mut item = items::load(&self.conn, id)?;
        self.canonicalize_items(std::slice::from_mut(&mut item));
        Ok(item)
    }
    /// How many plan fields of the unfinished items read as unattributed or
    /// legacy, and how many of their rows do not decode at all.
    pub fn plan_field_count(&self) -> Result<PlanFieldCount, ArchonError> {
        items::plan_field_count(&self.conn)
    }
    /// The item an enqueue with idempotency `key` stored, if any.
    pub fn item_by_key(&self, key: &str) -> Result<Option<QueueItem>, ArchonError> {
        let mut item = items::by_key(&self.conn, key)?;
        if let Some(item) = &mut item {
            self.canonicalize_items(std::slice::from_mut(item));
        }
        Ok(item)
    }
    /// Newest first, at most `limit` (default 50) items.
    pub fn items(&self, query: &ItemQuery) -> Result<Vec<QueueItem>, ArchonError> {
        let mut items = items::list(&self.conn, query)?;
        self.canonicalize_items(&mut items);
        Ok(items)
    }
    /// Items whose id starts with a checked `qi_…` prefix, oldest first, at
    /// most `limit`.
    pub fn items_with_id_prefix(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<QueueItem>, ArchonError> {
        let mut items = items::with_id_prefix(&self.conn, prefix, limit)?;
        self.canonicalize_items(&mut items);
        Ok(items)
    }

    fn canonicalize_items(&self, items: &mut [QueueItem]) {
        if let Some(catalog) = self.fresh_model_catalog() {
            for item in items {
                item.model_plan.canonicalize_aliases(&catalog);
            }
        }
    }
    /// Apply a checked transition; returns the updated item. Runs named by
    /// the next state must belong to the item, and an item with a live run
    /// can be neither re-queued nor settled (use [`Store::finish_run`]).
    pub fn transition_item(
        &mut self,
        id: &QueueItemId,
        next: QueueState,
        at: Timestamp,
    ) -> Result<QueueItem, ArchonError> {
        let min_uses = self.learning_config()?.retire_min_uses;
        items::transition(&mut self.conn, id, next, at, min_uses)
    }
    /// Non-state fields only; repository, pipeline and `created_at` are
    /// fixed. Changed dependencies are checked like on insert.
    pub fn update_item(&mut self, item: &QueueItem) -> Result<(), ArchonError> {
        items::update(&mut self.conn, item)
    }
    /// Update an item's non-state fields and associated metadata atomically.
    /// The same identity and dependency checks as `update_item` apply.
    pub fn update_item_with_kv(
        &mut self,
        item: &QueueItem,
        updates: &[(&str, &str)],
    ) -> Result<(), ArchonError> {
        items::update_with_kv(&mut self.conn, item, updates)
    }
    /// The repositories of items in state `kind` (a `QueueState::kind()`
    /// name), each once; `None` for items without a repository.
    pub fn item_repos(&self, kind: &str) -> Result<Vec<Option<RepoId>>, ArchonError> {
        items::repos_in_state(&self.conn, kind)
    }
    /// Items that depend on `id` (for blocking and unblocking), oldest first.
    pub fn dependents(&self, id: &QueueItemId) -> Result<Vec<QueueItemId>, ArchonError> {
        items::dependents(&self.conn, id)
    }
    /// Crash recovery: `dispatching` items without a live run go back to
    /// `queued` (ARCHITECTURE §16). Returns them oldest first.
    pub fn requeue_orphaned_dispatching(
        &mut self,
        at: Timestamp,
    ) -> Result<Vec<QueueItemId>, ArchonError> {
        items::requeue_orphaned_dispatching(&mut self.conn, at)
    }

    /// Return an admitted item without a live run to the queue after a
    /// pre-run admission condition changes.
    pub fn release_dispatching(
        &mut self,
        id: &QueueItemId,
        at: Timestamp,
    ) -> Result<bool, ArchonError> {
        items::release_dispatching(&mut self.conn, id, at)
    }

    // ----- pipeline and stage runs ------------------------------------------
    /// At most one non-terminal run per item, and only for a `dispatching`
    /// item of the same pipeline.
    pub fn insert_run(&mut self, run: &PipelineRun) -> Result<(), ArchonError> {
        runs::insert(&mut self.conn, run, None)
    }
    /// [`Store::insert_run`] for the first run on its branch, recording in the
    /// same transaction the `fork` that branch made and the `parents` it stacks on.
    pub fn insert_run_forked(
        &mut self,
        run: &PipelineRun,
        fork: &StackFork,
        parents: &[StackParent],
    ) -> Result<(), ArchonError> {
        runs::insert(&mut self.conn, run, Some((fork, parents)))
    }
    /// A finished run cannot change state again, and a live run finishes
    /// only through [`Store::finish_run`].
    pub fn update_run(&mut self, run: &PipelineRun) -> Result<(), ArchonError> {
        runs::update(&mut self.conn, run)
    }
    /// Finish a live run, withdraw its open gates, close their questions with
    /// feed answers, and settle its item to the terminal `next` in one
    /// transaction. An item with a live run cannot be settled any other way.
    pub fn finish_run(
        &mut self,
        run: &PipelineRun,
        next: QueueState,
        at: Timestamp,
    ) -> Result<FinishedRun, ArchonError> {
        self.finish_run_with_plan(run, None, next, at)
    }
    /// [`Store::finish_run`], keeping `plan` as the plan the run finished
    /// with in the same transaction; with none, any earlier one is dropped.
    pub fn finish_run_with_plan(
        &mut self,
        run: &PipelineRun,
        plan: Option<&RunPlan>,
        next: QueueState,
        at: Timestamp,
    ) -> Result<FinishedRun, ArchonError> {
        self.finish_run_with_writes(run, plan, next, at, &FinishWrites::default())
    }

    /// [`Store::finish_run_with_plan`] with `writes` in the same transaction.
    pub fn finish_run_with_writes(
        &mut self,
        run: &PipelineRun,
        plan: Option<&RunPlan>,
        next: QueueState,
        at: Timestamp,
        writes: &FinishWrites,
    ) -> Result<FinishedRun, ArchonError> {
        let keys = writes.set.iter().map(|(key, _)| key).chain(&writes.delete);
        for key in keys {
            intent::check_public_key(key)?;
        }
        let min_uses = self.learning_config()?.retire_min_uses;
        runs::finish(&mut self.conn, (run, plan), next, (at, min_uses), writes)
    }
    pub fn run(&self, id: &PipelineRunId) -> Result<PipelineRun, ArchonError> {
        runs::load(&self.conn, id)
    }
    /// Oldest first.
    pub fn runs_for_item(&self, item: &QueueItemId) -> Result<Vec<PipelineRun>, ArchonError> {
        runs::for_item(&self.conn, item)
    }
    /// Non-terminal runs, oldest first.
    pub fn active_runs(&self) -> Result<Vec<PipelineRun>, ArchonError> {
        runs::active(&self.conn)
    }
    /// New stage runs join a live run. Existing ones only move forward
    /// (`spawning` → `running` → terminal) and keep their identity and
    /// Aether ids once set.
    pub fn upsert_stage_run(&mut self, stage: &StageRun) -> Result<(), ArchonError> {
        runs::upsert_stage(&mut self.conn, stage, &[], None)
    }
    /// `upsert_stage_run` and the `kv` `updates` in one transaction: both or neither.
    pub fn upsert_stage_run_with_kv(
        &mut self,
        stage: &StageRun,
        updates: &[(&str, &str)],
    ) -> Result<(), ArchonError> {
        runs::upsert_stage(&mut self.conn, stage, updates, None)
    }
    /// Settle a review and record what its first round resolved on the preceding stage.
    pub fn upsert_stage_with_previous_review(
        &mut self,
        stage: &StageRun,
        previous: &StageRunId,
        rounds: &serde_json::Value,
    ) -> Result<(), ArchonError> {
        assert!(stage.state.is_terminal());
        assert_ne!(stage.id, *previous);
        runs::upsert_stage(&mut self.conn, stage, &[], Some((previous, rounds)))
    }
    /// Delete `run`'s stage rows that do not decode; the `(id, raw data)` of
    /// each is returned and saved under `archive` for the operator.
    pub fn drop_unreadable_stages(
        &mut self,
        run: &PipelineRunId,
        archive: &std::path::Path,
    ) -> Result<Vec<(String, String)>, ArchonError> {
        runs::drop_unreadable_stages(&mut self.conn, run, archive)
    }
    /// Active runs that decode and those that do not.
    pub fn active_runs_lenient(
        &self,
    ) -> Result<(Vec<PipelineRun>, Vec<UnreadableRun>), ArchonError> {
        runs::active_lenient(&self.conn)
    }
    /// Mark an undecodable run terminal (`retired`) so its item can be
    /// settled, or active again when that failed.
    pub fn retire_unreadable_run(&self, run: &str, retired: bool) -> Result<(), ArchonError> {
        runs::retire_unreadable(&self.conn, run, retired)
    }
    /// Whether the item of run `run` is in the `failed` state.
    pub fn run_item_failed(&self, run: &str) -> Result<bool, ArchonError> {
        runs::item_failed(&self.conn, run)
    }
    /// Like [`Store::stage_runs`], but an undecodable row is an error.
    pub fn stage_runs_strict(&self, run: &PipelineRunId) -> Result<Vec<StageRun>, ArchonError> {
        runs::stages_of_strict(&self.conn, run)
    }
    /// Ordered by started_at, attempt, fan_index; an undecodable row is
    /// logged and left out.
    pub fn stage_runs(&self, run: &PipelineRunId) -> Result<Vec<StageRun>, ArchonError> {
        runs::stages_of(&self.conn, run)
    }
    /// All of an item's stage runs in one read: its runs oldest first, and
    /// each run's stage runs ordered as [`Store::stage_runs`] orders them.
    pub fn stage_runs_for_item(&self, item: &QueueItemId) -> Result<Vec<StageRun>, ArchonError> {
        runs::stages_of_item(&self.conn, item)
    }
    /// How many earlier runs of `stage`'s slot and attempt held its agent:
    /// the wakes before it, 0 for one that got it any other way.
    pub fn wakes_before(&self, stage: &StageRun) -> Result<u32, ArchonError> {
        runs::wakes_before(&self.conn, stage)
    }
    pub fn stage_run_by_agent(
        &self,
        agent: &AetherAgentId,
    ) -> Result<Option<StageRun>, ArchonError> {
        runs::stage_by_agent(&self.conn, agent)
    }
    pub fn stage_run(&self, id: &StageRunId) -> Result<StageRun, ArchonError> {
        runs::stage(&self.conn, id)
    }
    /// Every `spawning` or `running` stage run, including those of finished
    /// runs, for crash recovery. Oldest first.
    pub fn live_stage_runs(&self) -> Result<Vec<StageRun>, ArchonError> {
        runs::live_stages(&self.conn)
    }

    // ----- run edits ---------------------------------------------------------
    /// Record a steer's change to a live run's shape; returns its 1-based
    /// place in the run's order.
    pub fn append_run_edit(
        &mut self,
        run: &PipelineRunId,
        edit: &RunEdit,
        at: Timestamp,
    ) -> Result<u32, ArchonError> {
        run_edits::append(&mut self.conn, run, edit, at)
    }
    /// A run's edits in the order they were made.
    pub fn run_edits(&self, run: &PipelineRunId) -> Result<Vec<RecordedEdit>, ArchonError> {
        run_edits::for_run(&self.conn, run)
    }

    // ----- dispatch ----------------------------------------------------------
    /// Caps, repo caps, pending spawns and first-stage fan-out are filled in
    /// by the daemon. Spend counts estimates; a daemon configured with
    /// `count_estimated_cost = false` replaces it from [`Store::spend_totals`].
    pub fn dispatch_snapshot(&self, now: Timestamp) -> Result<DispatchSnapshot, ArchonError> {
        snapshot::build(&self.conn, &now)
    }
    pub fn pause_state(&self) -> Result<PauseState, ArchonError> {
        settings::pause(&self.conn)
    }
    /// Paused repositories must exist; lists must not repeat an entry.
    pub fn set_pause_state(&mut self, pause: &PauseState) -> Result<(), ArchonError> {
        settings::set_pause(&mut self.conn, pause)
    }

    // ----- feed and questions -------------------------------------------------
    /// Appends with the next gapless `seq`.
    pub fn append_feed(
        &mut self,
        entry: FeedEntry,
        at: Timestamp,
    ) -> Result<FeedItem, ArchonError> {
        feed::append(&mut self.conn, entry, at)
    }

    /// Atomically record a feed entry and the durable state delivering it.
    pub fn append_feed_with_kv(
        &mut self,
        entry: FeedEntry,
        at: Timestamp,
        updates: &[(&str, &str)],
    ) -> Result<FeedItem, ArchonError> {
        feed::append_with_kv(&mut self.conn, entry, at, updates)
    }
    /// Every item after `after`, oldest first, hidden ones included.
    pub fn feed_after(&self, after: u64, limit: usize) -> Result<Vec<FeedItem>, ArchonError> {
        feed::after(&self.conn, after, limit)
    }
    /// The newest `limit` items before `before`: visible items only unless
    /// verbose, oldest first.
    pub fn feed_before(
        &self,
        before: Option<u64>,
        limit: usize,
        verbose: bool,
    ) -> Result<Vec<FeedItem>, ArchonError> {
        feed::before(&self.conn, before, limit, verbose)
    }
    /// The newest feed `seq`, 0 when the feed is empty.
    pub fn last_feed_seq(&self) -> Result<u64, ArchonError> {
        feed::last_seq(&self.conn)
    }
    /// Refuses a duplicate id and a second record of one Aether question.
    /// Returns the question with the permanent number it was given.
    pub fn insert_question(&mut self, question: &Question) -> Result<Question, ArchonError> {
        feed::insert_question(&mut self.conn, question)
    }
    /// Refuses an already answered question.
    pub fn answer_question(
        &mut self,
        id: &QuestionId,
        answer: &str,
        at: Timestamp,
    ) -> Result<Question, ArchonError> {
        feed::answer(&mut self.conn, id, answer, at)
    }
    /// `NotFound` for an unknown id.
    pub fn question(&self, id: &QuestionId) -> Result<Question, ArchonError> {
        feed::load_question(&self.conn, id)
    }
    /// Oldest first.
    pub fn questions(&self, open_only: bool) -> Result<Vec<Question>, ArchonError> {
        feed::list(&self.conn, open_only)
    }
    /// The question recorded for an Aether `ask_user`, for idempotent
    /// `question.asked` handling.
    pub fn question_by_aether(
        &self,
        aether: &AetherQuestionRef,
    ) -> Result<Option<Question>, ArchonError> {
        feed::by_aether(&self.conn, aether)
    }

    // ----- operator gates and directives --------------------------------------
    /// Opens a gate on its live run; a gate already recorded for the same
    /// `(run, stage_id, attempt)` is returned unchanged instead.
    pub fn open_gate(&mut self, gate: &OperatorGate) -> Result<OperatorGate, ArchonError> {
        gates::open(&mut self.conn, gate)
    }
    /// Identity and subject are fixed; a decision or withdrawal is final.
    pub fn update_gate(&mut self, gate: &OperatorGate) -> Result<(), ArchonError> {
        let min_uses = self.learning_config()?.retire_min_uses;
        gates::update(&mut self.conn, gate, min_uses)
    }
    pub fn gate(
        &self,
        run: &PipelineRunId,
        stage_id: &str,
        attempt: u32,
    ) -> Result<Option<OperatorGate>, ArchonError> {
        gates::find(&self.conn, run, stage_id, attempt)
    }
    /// Oldest first, like every gate list.
    pub fn gates_for_run(&self, run: &PipelineRunId) -> Result<Vec<OperatorGate>, ArchonError> {
        gates::for_run(&self.conn, run)
    }
    pub fn gates_for_item(&self, item: &QueueItemId) -> Result<Vec<OperatorGate>, ArchonError> {
        gates::for_item(&self.conn, item)
    }
    pub fn open_gates(&self) -> Result<Vec<OperatorGate>, ArchonError> {
        gates::open_all(&self.conn)
    }
    pub fn gate_by_question(
        &self,
        question: &QuestionId,
    ) -> Result<Option<OperatorGate>, ArchonError> {
        gates::by_question(&self.conn, question)
    }
    /// Crash recovery: close the questions still open on withdrawn gates,
    /// each with a feed answer, which is returned for broadcasting.
    pub fn close_withdrawn_questions(
        &mut self,
        at: Timestamp,
    ) -> Result<Vec<FeedItem>, ArchonError> {
        gates::close_withdrawn_questions(&mut self.conn, at)
    }

    /// Close a question nobody needs answered, recording why. `None` when it
    /// is closed already; the caller broadcasts the returned item.
    pub fn withdraw_question(
        &mut self,
        id: &QuestionId,
        reason: &str,
        at: Timestamp,
    ) -> Result<Option<FeedItem>, ArchonError> {
        use codec::SqlContext;
        assert!(!reason.trim().is_empty(), "a withdrawal gives its reason");
        let tx = codec::write_tx(&mut self.conn)?;
        let closed = feed::close_withdrawn(&tx, id, reason, at)?;
        tx.commit().ctx("commit question withdrawal")?;
        debug_assert!(!self.question(id)?.is_open());
        Ok(closed)
    }
    /// Close the questions still open about a cancelled live design item, each with a
    /// feed answer, which is returned for broadcasting: nobody acts on
    /// their answers any more. Gate questions close with their gates.
    pub fn close_cancelled_design_questions(
        &mut self,
        at: Timestamp,
    ) -> Result<Vec<FeedItem>, ArchonError> {
        let mut stale = Vec::new();
        for question in feed::list(&self.conn, true)? {
            let Some(item) = &question.item else { continue };
            let cancelled = match self.item(item) {
                Ok(found) => {
                    found.autonomy.proposal == archon_core::autonomy::ProposalMode::Live
                        && matches!(
                            found.state,
                            archon_core::queue::QueueState::Cancelled { .. }
                        )
                }
                Err(ArchonError::NotFound(_)) => false,
                Err(error) => return Err(error),
            };
            if cancelled && gates::by_question(&self.conn, &question.id)?.is_none() {
                stale.push(question.id);
            }
        }
        if stale.is_empty() {
            return Ok(Vec::new());
        }
        let tx = codec::write_tx(&mut self.conn)?;
        let mut answers = Vec::new();
        for id in &stale {
            answers.extend(feed::close_withdrawn(
                &tx,
                id,
                "the item was cancelled",
                at,
            )?);
        }
        use codec::SqlContext;
        tx.commit().ctx("commit cancelled items' questions")?;
        Ok(answers)
    }
    /// Close the questions still open on decided gates, each with a feed
    /// answer, which is returned for broadcasting.
    pub fn close_decided_questions(&mut self, at: Timestamp) -> Result<Vec<FeedItem>, ArchonError> {
        gates::close_decided_questions(&mut self.conn, at)
    }
    /// The open gate showing `report`, if any.
    pub fn open_gate_by_report(
        &self,
        report: &ReportId,
    ) -> Result<Option<OperatorGate>, ArchonError> {
        gates::open_by_report(&self.conn, report)
    }
    /// Refused once `MAX_DIRECTIVES` are in force.
    pub fn insert_directive(&mut self, directive: &Directive) -> Result<(), ArchonError> {
        directives::insert(&mut self.conn, directive)
    }
    /// In force at `now`, oldest first.
    pub fn directives(&self, now: Timestamp) -> Result<Vec<Directive>, ArchonError> {
        directives::active(&self.conn, &now)
    }
    /// One directive, or all with `None`; returns how many were cleared.
    pub fn clear_directives(&mut self, id: Option<&DirectiveId>) -> Result<u32, ArchonError> {
        directives::clear(&mut self.conn, id)
    }
    pub fn clear_directives_needed(&self, id: Option<&DirectiveId>) -> Result<bool, ArchonError> {
        directives::clear_needed(&self.conn, id)
    }

    // ----- merge requests --------------------------------------------------------
    /// Refused while another request for the item is open.
    pub fn insert_merge(&mut self, merge: &MergeRequest) -> Result<(), ArchonError> {
        merges::insert(&mut self.conn, merge)
    }
    /// Ask the confirmation question and record the request waiting on it,
    /// atomically; returns both, the question's feed item for broadcasting.
    pub fn ask_merge(
        &mut self,
        question: &Question,
        merge: MergeRequest,
    ) -> Result<(MergeRequest, FeedItem), ArchonError> {
        merges::ask(&mut self.conn, question, merge)
    }
    /// Save the decision, close its question and append the answer atomically.
    /// Returns newly appended answers for broadcasting; recorded answers are kept.
    pub fn decide_merge(
        &mut self,
        merge: &MergeRequest,
        answer: &str,
        via: archon_core::notify::AnswerVia,
    ) -> Result<Vec<FeedItem>, ArchonError> {
        merges::decide(&mut self.conn, merge, answer, via)
    }
    /// Close legacy confirmation questions whose requests no longer await an answer.
    pub fn reconcile_merge_questions(&mut self) -> Result<(), ArchonError> {
        merges::reconcile_questions(&mut self.conn)
    }
    /// Refused once the request ended. Leaving awaiting_operator also closes
    /// any still-open confirmation question and appends its settlement answer.
    pub fn update_merge(&mut self, merge: &MergeRequest) -> Result<(), ArchonError> {
        merges::update(&mut self.conn, merge)
    }
    pub fn merge_by_question(
        &self,
        question: &QuestionId,
    ) -> Result<Option<MergeRequest>, ArchonError> {
        merges::by_question(&self.conn, question)
    }
    /// Oldest first.
    pub fn merges_for_item(&self, item: &QueueItemId) -> Result<Vec<MergeRequest>, ArchonError> {
        merges::for_item(&self.conn, item)
    }
    /// Waiting for the operator, queued or merging, oldest first.
    pub fn open_merges(&self) -> Result<Vec<MergeRequest>, ArchonError> {
        merges::open(&self.conn)
    }

    // ----- spend ---------------------------------------------------------------
    /// Charge the agent's growth: usage events carry absolute totals. A replayed
    /// (older) row is ignored, and only a provider-settled total lowers a charge.
    pub fn record_spend(&mut self, row: &SpendRow) -> Result<(), ArchonError> {
        spend::record(&mut self.conn, row, false, None)
    }
    /// Charge an event of the fleet or orchestrator stream in Aether's order.
    pub fn record_spend_event(&mut self, row: &SpendRow, seq: u64) -> Result<(), ArchonError> {
        assert!(seq > 0, "Aether event sequences are one-based");
        spend::record(&mut self.conn, row, row.item.is_none(), Some(seq))
    }
    /// Spend rows without a stage or with an unassigned historical balance.
    pub fn unlinked_spend(&self) -> Result<Vec<AetherAgentId>, ArchonError> {
        stage_spend::unlinked(&self.conn)
    }
    /// Check whether a retry already has a spend boundary.
    pub fn has_stage_spend_window(
        &self,
        stage: &StageRunId,
        agent: &AetherAgentId,
    ) -> Result<bool, ArchonError> {
        stage_spend::has_window(&self.conn, stage, agent)
    }
    /// Each fully attributed agent beneath `root`, with its charge on `stage`, if any.
    pub fn delegated_stage_spend(
        &self,
        root: &AetherAgentId,
        stage: &StageRunId,
        estimates: bool,
    ) -> Result<BTreeMap<AetherAgentId, Option<f64>>, ArchonError> {
        stage_spend::delegated_on_stage(&self.conn, root, stage, estimates)
    }
    /// Set the spend boundary before a kept agent is told to resume or wake.
    pub fn bind_kept_spend(
        &mut self,
        stage: &StageRunId,
        agent: &AetherAgentId,
        at: &Timestamp,
        after_seq: Option<u64>,
    ) -> Result<(), ArchonError> {
        stage_spend::bind_kept(&mut self.conn, stage, agent, at, after_seq)
    }
    /// Bind a late create reply even if its attempt was already settled.
    pub fn bind_spawned_spend(
        &mut self,
        stage: &StageRunId,
        agent: &AetherAgentId,
    ) -> Result<(), ArchonError> {
        stage_spend::bind_spawned(&mut self.conn, stage, agent)
    }
    pub fn spend_for_item(&self, item: &QueueItemId, estimates: bool) -> Result<f64, ArchonError> {
        spend::for_item(&self.conn, item, estimates)
    }
    /// Run ownership persists with the spend ledger, beyond watcher retention.
    pub fn link_agent_run(
        &mut self,
        agent: &AetherAgentId,
        run: &PipelineRunId,
    ) -> Result<(), ArchonError> {
        spend::link_run(&self.conn, agent, run)
    }
    pub fn agent_run(&self, agent: &AetherAgentId) -> Result<Option<PipelineRunId>, ArchonError> {
        spend::agent_run(&self.conn, agent)
    }
    pub fn spend_for_run(&self, run: &PipelineRunId, estimates: bool) -> Result<f64, ArchonError> {
        spend::for_run(&self.conn, run, estimates)
    }
    /// What one agent has been charged (its stage's cost).
    pub fn spend_for_agent(
        &self,
        agent: &AetherAgentId,
        estimates: bool,
    ) -> Result<f64, ArchonError> {
        spend::for_agent(&self.conn, agent, estimates)
    }
    /// Every time the kept agent `agent` passed to a later attempt or woke, by attempt and wake.
    pub fn agent_handoffs(
        &self,
        agent: &AetherAgentId,
        estimates: bool,
    ) -> Result<Vec<AgentHandoff>, ArchonError> {
        handoffs::of_agent(&self.conn, agent, estimates)
    }
    /// `parent` delegated to `agent`, on `model`; `effort` once it is known.
    pub fn record_delegated(
        &mut self,
        agent: &AetherAgentId,
        parent: &AetherAgentId,
        model: &archon_core::model::ModelRef,
        effort: Option<archon_core::model::Effort>,
    ) -> Result<(), ArchonError> {
        delegated::record(&mut self.conn, agent, parent, model, effort, None)
    }
    /// The delegation's creation event, which fixes its stage across lead handoffs.
    pub fn record_delegation_event(
        &mut self,
        agent: &AetherAgentId,
        parent: &AetherAgentId,
        model: &archon_core::model::ModelRef,
        seq: u64,
    ) -> Result<(), ArchonError> {
        assert!(seq > 0, "Aether event sequences are one-based");
        delegated::record(&mut self.conn, agent, parent, model, None, Some(seq))
    }
    /// Whether the recorded creation of this agent follows a global Aether event.
    pub fn delegated_after(&self, agent: &AetherAgentId, at: u64) -> Result<bool, ArchonError> {
        delegated::created_after(&self.conn, agent, at)
    }

    /// Direct children created before a global Aether event.
    pub fn children_created_before(
        &self,
        parent: &AetherAgentId,
        at: u64,
    ) -> Result<Vec<String>, ArchonError> {
        delegated::created_before(&self.conn, parent, at)
    }
    /// The agent that delegated to `agent`, as [`Self::record_delegated`] stored it.
    pub fn delegated_parent(
        &self,
        agent: &AetherAgentId,
    ) -> Result<Option<AetherAgentId>, ArchonError> {
        delegated::parent_of(&self.conn, agent)
    }
    /// Every agent beneath `agent`, at any depth, with what each was charged.
    pub fn delegated_beneath(
        &self,
        agent: &AetherAgentId,
        estimates: bool,
    ) -> Result<Vec<archon_core::protocol::DelegatedAgent>, ArchonError> {
        delegated::beneath(&self.conn, agent, estimates)
    }
    /// `(today, total)`; "today" is the local calendar day of `now`.
    pub fn spend_totals(&self, now: Timestamp, estimates: bool) -> Result<(f64, f64), ArchonError> {
        spend::totals(&self.conn, &now, estimates)
    }
    /// On-demand attempt observations; the caller identifies verdict-bearing stages.
    pub fn model_evidence(
        &self,
        query: &archon_core::model_evidence::ModelEvidenceQuery,
        range: &DayRange,
        estimates: bool,
        mut is_verdict_stage: impl FnMut(&QueueItem, &str) -> Result<bool, ArchonError>,
    ) -> Result<archon_core::model_evidence::ModelEvidenceReport, ArchonError> {
        self.model_evidence_snapshot(query, range, estimates)?
            .report(&self.model_catalog(), |item, stage| {
                is_verdict_stage(item, &stage.stage_id)
            })
    }

    /// Read owned observations before releasing the store for file-based classification.
    pub fn model_evidence_snapshot(
        &self,
        query: &archon_core::model_evidence::ModelEvidenceQuery,
        range: &DayRange,
        estimates: bool,
    ) -> Result<ModelEvidenceSnapshot, ArchonError> {
        let tx = codec::read_tx(&self.conn)?;
        let snapshot = model_evidence::read(&self.conn, query, range, estimates)?;
        codec::end_read_tx(tx, "close model evidence snapshot")?;
        Ok(snapshot)
    }

    /// Nearest-rank p90 of recent completed stage runs in the same cohort.
    pub fn stage_p90_seconds(
        &self,
        pipeline: &str,
        stage: &str,
        effort: archon_core::model::Effort,
    ) -> Result<Option<u64>, ArchonError> {
        stage_timing::p90(&self.conn, pipeline, stage, effort)
    }

    /// Spend over the local days of `range` grouped `by`, counted as the
    /// budgets count it: with estimates when `estimates`. Refuses rows that
    /// do not add up to the total.
    pub fn cost_report(
        &self,
        range: &DayRange,
        by: CostGroup,
        estimates: bool,
    ) -> Result<CostReport, ArchonError> {
        cost::report(&self.conn, range, by, estimates)
    }

    pub fn approve_gate_intent(
        &mut self,
        gate: &archon_core::run::OperatorGate,
        record: &archon_core::intent::ApprovedIntent,
    ) -> Result<(), ArchonError> {
        gates::approve_intent(&mut self.conn, gate, record)
    }
    pub fn save_approved_intent(
        &mut self,
        record: &archon_core::intent::ApprovedIntent,
    ) -> Result<(), ArchonError> {
        intent::save(&self.conn, record)
    }
    pub fn approved_intent(
        &self,
        binding: &archon_core::intent::IntentBinding,
    ) -> Result<Option<archon_core::intent::ApprovedIntent>, ArchonError> {
        intent::get(&self.conn, binding)
    }

    // ----- kv ------------------------------------------------------------------
    pub fn kv_get(&self, key: &str) -> Result<Option<String>, ArchonError> {
        settings::kv_get(&self.conn, key)
    }
    pub fn kv_set(&mut self, key: &str, value: &str) -> Result<(), ArchonError> {
        intent::check_public_key(key)?;
        settings::kv_set(&self.conn, key, value)
    }
    /// Every entry whose key starts with `prefix`, in key order.
    pub fn kv_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>, ArchonError> {
        settings::kv_prefix(&self.conn, prefix)
    }
    /// Remove `key`; a missing key is fine.
    pub fn kv_delete(&mut self, key: &str) -> Result<(), ArchonError> {
        intent::check_public_key(key)?;
        settings::kv_delete(&self.conn, key)
    }
    /// Write `set` and remove `delete` in one transaction: all or none.
    pub fn kv_update(&mut self, set: &[(&str, &str)], delete: &[&str]) -> Result<(), ArchonError> {
        for key in set
            .iter()
            .map(|(key, _)| *key)
            .chain(delete.iter().copied())
        {
            intent::check_public_key(key)?;
        }
        settings::kv_update(&mut self.conn, set, delete)
    }

    // ----- tracked requests ------------------------------------------------
    /// Records a keyed request pending, or finds the request its key was
    /// used for before by the same caller and command.
    pub fn claim_tracked(&mut self, tracked: &TrackedRequest) -> Result<Claim, ArchonError> {
        tracked::claim(&mut self.conn, tracked)
    }
    /// Records how a tracked request ended. A keyed one must be claimed first.
    pub fn finish_tracked(
        &mut self,
        tracked: &TrackedRequest,
        result: Result<&archon_core::protocol::Reply, &archon_core::protocol::ErrorReply>,
        at: Timestamp,
    ) -> Result<(), ArchonError> {
        tracked::finish(&mut self.conn, tracked, result, at)
    }
    /// A recorded request's status, with the caller it was made for.
    pub fn tracked_status(
        &self,
        id: &archon_core::id::RequestId,
    ) -> Result<Option<(String, archon_core::tracked::RequestStatus)>, ArchonError> {
        tracked::status(&self.conn, id)
    }
    /// At start: the requests a stopped archond left pending become interrupted.
    pub fn interrupt_tracked(&mut self, at: Timestamp) -> Result<usize, ArchonError> {
        tracked::interrupt_pending(&mut self.conn, at)
    }
    /// Deletes the finished requests that started before `before`.
    pub fn prune_tracked(&mut self, before: Timestamp) -> Result<usize, ArchonError> {
        tracked::prune(&mut self.conn, before)
    }

    // ----- history retention ----------------------------------------------
    /// Deletes invisible feed rows and settled items, with what they own,
    /// older than `before`: at most `limit` of each, an item only with the
    /// items naming it. Outcomes, lesson uses, the items anything live or open
    /// names, and those `on_disk` says gc still finds something through, given the
    /// item id and its runs' workspaces and team roots, stay.
    pub fn prune_history(
        &mut self,
        before: Timestamp,
        limit: usize,
        on_disk: impl Fn(&str, &[std::path::PathBuf]) -> bool,
    ) -> Result<HistoryPruned, ArchonError> {
        retention::prune(self, &before, limit, &on_disk)
    }
    /// Frees the pages pruning emptied when the store allows it; whether it did.
    pub fn vacuum_freed(&mut self) -> Result<bool, ArchonError> {
        retention::vacuum(&self.conn)
    }
}

/// archond's WAL checkpoints, on a connection of their own: the writer then
/// never copies the WAL into the database and syncs it inside a commit, with
/// the store locked. A passive checkpoint waits on no reader or writer.
#[derive(Debug)]
pub struct Checkpointer {
    conn: rusqlite::Connection,
}

impl Checkpointer {
    /// Opens the store archond already opened and migrated.
    pub fn open(path: &Path) -> Result<Self, ArchonError> {
        use rusqlite::OpenFlags;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = rusqlite::Connection::open_with_flags(path, flags)
            .map_err(|e| codec::store_error(&format!("open {}", path.display()), &e))?;
        conn.busy_timeout(schema::BUSY_TIMEOUT)
            .map_err(|e| codec::store_error("set busy_timeout", &e))?;
        schema::check_wal(&conn)?;
        schema::limit_wal(&conn)?;
        Ok(Self { conn })
    }

    /// Copies the whole WAL into the database and truncates it to nothing,
    /// waiting out readers and the writer for up to the busy timeout. Returns
    /// whether it got that far; a busy store keeps its WAL until a later try.
    pub fn truncate(&self) -> Result<bool, ArchonError> {
        truncate_wal(&self.conn)
    }

    /// Copies what it can of the WAL into the database. Returns the WAL's
    /// frames and how many of them are now in the database.
    pub fn checkpoint(&self) -> Result<(u64, u64), ArchonError> {
        let (log, done): (i64, i64) = self
            .conn
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                Ok((row.get(1)?, row.get(2)?))
            })
            .map_err(|e| codec::store_error("checkpoint the WAL", &e))?;
        let log = codec::to_u64(log.max(0), "WAL frames")?;
        let done = codec::to_u64(done.max(0), "checkpointed frames")?;
        assert!(
            done <= log,
            "no more frames are checkpointed than the WAL holds"
        );
        Ok((log, done))
    }
}

/// `wal_checkpoint(TRUNCATE)` on `conn`: whether the WAL was emptied, which a
/// reader still on an older commit prevents.
fn truncate_wal(conn: &rusqlite::Connection) -> Result<bool, ArchonError> {
    let (busy, log, done): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|e| codec::store_error("truncate the WAL", &e))?;
    assert!(busy == 0 || busy == 1, "SQLite reports busy as 0 or 1");
    assert!(
        done <= log,
        "no more frames are checkpointed than the WAL holds"
    );
    Ok(busy == 0)
}

/// The directory holding the store file, whose lock guards it.
fn store_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pragma<T: rusqlite::types::FromSql>(store: &Store, name: &str) -> T {
        store
            .conn
            .pragma_query_value(None, name, |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn on_disk_stores_use_wal_fks_busy_timeout_and_full_sync() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("archon.db")).unwrap();
        assert_eq!(pragma::<String>(&store, "journal_mode"), "wal");
        assert!(pragma::<bool>(&store, "foreign_keys"));
        assert_eq!(pragma::<i64>(&store, "busy_timeout"), 5000);
        assert_eq!(pragma::<i64>(&store, "synchronous"), 2, "FULL");
    }

    #[test]
    fn a_read_only_open_refuses_a_store_of_another_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archon.db");
        let store = Store::open(&path).unwrap();
        Store::open_read_only(&path).unwrap();
        let latest = schema::MIGRATIONS.len() as i64;
        store
            .conn
            .execute("DELETE FROM schema_migrations WHERE version = ?1", [latest])
            .unwrap();
        let refused = Store::open_read_only(&path).unwrap_err().to_string();
        assert!(refused.contains("schema version"), "{refused}");
    }

    #[test]
    fn archond_and_other_writers_never_share_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().canonicalize().unwrap();
        let path = data.join("archon.db");
        let socket = Path::new("/run/a/archond.sock");
        let tool = Store::open(&path).unwrap();
        let held = DataLock::acquire(&data, socket).unwrap_err().to_string();
        assert!(held.contains("open without archond"), "{held}");
        drop(tool);

        let daemon = Store::open_owned(&path, DataLock::acquire(&data, socket).unwrap()).unwrap();
        let refused = Store::open(&path).unwrap_err().to_string();
        assert!(refused.contains("owns the data directory"), "{refused}");
        let second = DataLock::acquire(&data, Path::new("/run/b/archond.sock"));
        assert!(second.is_err(), "the store keeps archond's lock while open");
        drop(daemon);
        Store::open(&path).expect("free once archond's store is closed");
    }

    #[test]
    fn foreign_keys_back_up_the_store_checks() {
        let store = Store::open_in_memory().unwrap();
        assert!(pragma::<bool>(&store, "foreign_keys"));
        let orphan = store.conn.execute(
            "INSERT INTO item_deps (item, depends_on) VALUES ('qi_a', 'qi_b')",
            [],
        );
        assert!(orphan.is_err(), "dangling dependency rows must be refused");
    }
}
