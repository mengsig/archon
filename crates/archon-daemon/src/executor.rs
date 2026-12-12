//! Executes pipeline engine actions (ARCHITECTURE §5.1, §6).
//! Holds one `RunDriver` per active run; persists before every Aether call
//! (`StageRun{Spawning}` first) so a crash is always retryable under the
//! stage run's idempotency key.
//!
//! Locking: `ctx.runs` is taken before `ctx.store`, and neither is held
//! across an Aether call. Work that needs Aether or git after a state change
//! is returned as a `FollowUp` and run once the run table is released.

pub(crate) mod acceptance;
pub(crate) mod agent_hold;
pub mod archive;
pub mod coordination;
mod dependencies;
mod descendants;
pub(crate) mod design_ledger;
pub(crate) mod design_page;
mod discard;
pub(crate) mod engine_wait;
mod failure_class;
pub(crate) mod fast_check;
mod finish;
mod forewarn;
pub(crate) mod frozen;
mod gate_news;
mod gates;
pub(crate) mod gh;
mod held;
mod hung;
pub(crate) mod initiative_ship;
mod inspection;
pub(crate) mod intent;
mod intent_html;
mod intent_images;
mod landed;
mod lanes;
mod late_child;
pub(crate) mod local_base;
mod local_merge;
pub(crate) mod model_catalog;
mod naming;
mod notional;
pub(crate) mod onto;
pub(crate) mod operator_merge;
mod pages;
pub(crate) mod plan_view;
mod proposal;
pub mod pull_requests;
pub mod quota_wait;
mod reap;
mod recover;
pub(crate) mod refresh;
mod repair;
pub(crate) mod repo_identity;
pub(crate) mod restack;
pub(crate) mod restatement;
mod resume;
mod review;
mod revive;
mod roster;
mod run_node;
mod settle;
pub(crate) mod ship;
mod siblings;
mod spawn;
pub(crate) mod stage_note;
mod stage_timing;
mod stale_questions;
mod stall;
mod start;
pub(crate) mod steer;
pub(crate) mod swarm;
mod sweep;
mod team;
pub(crate) mod text_end;
pub(crate) mod wake;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId, StageRunId};
use archon_core::queue::QueueItem;
use archon_core::run::{GateDecision, OperatorGate, StageOutcome};
use archon_pipeline::team::MergePlan;
use archon_pipeline::{RunDriver, ShipPlan, SpawnPlan};

use crate::context::DaemonContext;
use crate::worktree::users::LiveWorkspaces;

pub(crate) use discard::item_stopped;
pub(crate) use finish::{notification, notify};
pub(crate) use late_child::lift_new_child;
pub(crate) use recover::{prune_finished_run_vars, set_run_auto_merge};
pub(crate) use review::standard_review_already_read;
pub use review::{WorkspaceRoles, adaptive_reviewer_slot};
pub(crate) use revive::revived;
pub(crate) use roster::prune_settled_rosters;
pub(crate) use run_node::recover_message_node;
pub(crate) use run_node::{is_node_agent, node_run, prune_retired_node_agents};
pub(crate) use ship::follow_up_issue_error;
pub(crate) use ship::{prune_finished_ships, shipped_commit, withdraw_owed_merge};
pub(crate) use spawn::reserved_models;
pub(crate) use spawn::{
    StoredSpawn, issuing_spawn, load_spawn, prune_settled_requests, runs_awaiting_spawn,
};
pub use stall::Activity;
pub(crate) use start::held_by_stack;
pub(crate) use sweep::sweep_live_stages;
pub(crate) use team::prune_finished_merges;

/// In-memory drivers and the spawns they are still owed.
#[derive(Debug, Default)]
pub struct RunTable {
    pub drivers: BTreeMap<PipelineRunId, RunDriver>,
    /// Emitted by drivers, not yet admitted by the dispatcher.
    pub pending: BTreeMap<PipelineRunId, Vec<SpawnPlan>>,
    /// Stage runs whose `create_agent` is being issued right now; nobody
    /// else issues them meanwhile.
    pub in_flight: BTreeSet<StageRunId>,
    /// `create_agent` failures per spawning stage run, for a bounded retry
    /// before the stage fails.
    pub spawn_errors: BTreeMap<StageRunId, SpawnErrors>,
    /// Team merges drivers asked for, not yet recorded.
    pub merges: BTreeMap<PipelineRunId, MergePlan>,
    /// Runs whose team merge is running git right now.
    pub merging: BTreeSet<PipelineRunId>,
    /// Deliveries drivers asked archond for, not yet recorded.
    pub ships: BTreeMap<PipelineRunId, ShipPlan>,
    /// Runs whose delivery is running git or `gh` right now.
    pub shipping: BTreeSet<PipelineRunId>,
    /// Deliveries that failed in a way another try may pass, and their wait.
    pub ship_retries: BTreeMap<PipelineRunId, ShipRetry>,
    /// The fast checks deliveries wait for, and their verdicts.
    pub gates: ship::Gates,
    /// Completed stages whose verification failed on a `gh` call, to be
    /// settled again once their wait has passed.
    pub settle_retries: BTreeMap<StageRunId, SettleRetry>,
    /// When the sweep last counted each running stage's review.
    pub review_counts: BTreeMap<StageRunId, std::time::Instant>,
    /// Per-stage verification claims, weak so cancelled attempts release them.
    pub settle_claims: BTreeMap<StageRunId, std::sync::Weak<tokio::sync::Mutex<()>>>,
    /// Per-stage turn locks: a task's settlement and a resume to a new task
    /// never interleave. Weak, so an idle stage keeps none.
    pub turn_locks: BTreeMap<StageRunId, std::sync::Weak<tokio::sync::Mutex<()>>>,
    /// Held by one pass of the pause ledger at a time.
    pub hold_pass: std::sync::Arc<tokio::sync::Mutex<()>>,
}

/// Wait for stage `id`'s turn lock, held by whoever settles one of its tasks
/// or moves it to another. Taken before, never under, the store lock.
pub(crate) async fn turn_lock(
    ctx: &DaemonContext,
    id: &StageRunId,
) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut table = ctx.runs.lock().await;
        table.turn_locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = match table.turn_locks.get(id).and_then(std::sync::Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
                table
                    .turn_locks
                    .insert(id.clone(), std::sync::Arc::downgrade(&lock));
                lock
            }
        };
        let kept = table.turn_locks.get(id).and_then(std::sync::Weak::upgrade);
        assert!(
            kept.is_some_and(|kept| std::sync::Arc::ptr_eq(&kept, &lock)),
            "one turn lock per stage"
        );
        lock
    };
    lock.lock_owned().await
}

/// The failed verifications of one completed stage run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettleRetry {
    pub failures: u32,
    /// The next try waits for this.
    pub not_before: std::time::Instant,
}

/// The failed tries of one run's delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShipRetry {
    pub failures: u32,
    /// The next try waits for this.
    pub not_before: std::time::Instant,
}

/// The failed `create_agent` calls of one spawning stage run, by kind.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SpawnErrors {
    /// Transport failures (`Protocol`, `Io`) and Aether `internal` errors.
    pub transport: u32,
    /// Failures on a full disk, each re-issued once a disk hold ends.
    pub disk_full: u32,
}

/// A worktree to remove: its run succeeded, or its start was abandoned; or
/// a snapshot, whose run ended however it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cleanup {
    pub item: QueueItemId,
    pub repo_path: PathBuf,
    pub worktree: PathBuf,
    /// A `repo-readonly` run's snapshot, removed with `--force`.
    pub snapshot: bool,
}

/// The Compose stacks an ended run may have left in its worktree, `tree`.
/// `mark` holds dispatch off the worktree's owner, so no retry starts a
/// stack there that this teardown would stop, until it is dropped.
#[derive(Debug)]
pub(crate) struct Teardown {
    pub item: QueueItemId,
    pub tree: PathBuf,
    pub team: bool,
    pub mark: crate::gc::Mark,
}

/// An item's cargo target directory, owed deletion when the item ends.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ItemBuild {
    pub item: QueueItemId,
    pub repo_name: String,
}

/// Aether and git work owed after a state change, run without the run
/// table lock by [`run_follow_up`].
#[derive(Debug, Default)]
#[must_use]
pub(crate) struct FollowUp {
    /// `spawning` stage runs to issue `create_agent` for.
    pub issue: Vec<StageRunId>,
    /// Freshly spawned stage runs whose task may have settled before the
    /// stage run recorded its agent (a settle event would have been missed).
    pub check: Vec<(StageRunId, AetherTaskId)>,
    /// Finished runs whose live stage agents must be stopped.
    pub stop: Vec<PipelineRunId>,
    /// `running` stage runs past their deadline.
    pub time_out: Vec<StageRunId>,
    /// Finished runs, with no live stage left, whose run node must be
    /// cancelled and forgotten.
    pub retire: Vec<PipelineRunId>,
    /// Agents that belong to no live stage run.
    pub cancel_agents: Vec<(AetherAgentId, String)>,
    /// Team roles cancelled for a failed sibling whose agent stop is owed.
    pub sibling_stops: Vec<StageRunId>,
    /// Settled stage runs of delegating agents whose descendants to stop.
    pub descendant_stops: Vec<StageRunId>,
    /// Settled stage runs whose worktree processes to end.
    pub reap: Vec<StageRunId>,
    /// Runs whose team roster may be owed to their running roles.
    pub roster: Vec<PipelineRunId>,
    pub cleanup: Vec<Cleanup>,
    /// Ended runs' worktrees whose Compose stacks to tear down.
    pub stacks: Vec<Teardown>,
    /// Items that ended, whose own cargo target directory to delete once
    /// their agents are stopped.
    pub release_builds: Vec<ItemBuild>,
    /// Finished runs whose item's experiments directory may be discarded now.
    pub discard: Vec<PipelineRunId>,
    /// Freshly opened operator gates to show and ask about.
    pub gates: Vec<gates::GateKey>,
    /// Completed stage runs whose listed reports to publish.
    pub publish: Vec<StageRunId>,
    /// Runs whose queued team merge to run.
    pub merge: Vec<PipelineRunId>,
    /// Runs whose queued delivery to make.
    pub ship: Vec<PipelineRunId>,
    /// Attempts resumed on a kept agent, which may have answered (§6.7).
    pub resumed: Vec<StageRunId>,
    /// Kept agents to park or end now that an attempt of theirs settled.
    pub kept: Vec<resume::Kept>,
    /// Live stage runs a steer still owes a patch or a message (§6.6).
    pub steers: Vec<StageRunId>,
    /// Capacity or pending spawns changed: wake the dispatcher.
    pub poke: bool,
}

impl FollowUp {
    pub fn poke() -> Self {
        Self {
            poke: true,
            ..Self::default()
        }
    }

    pub fn merge(&mut self, other: FollowUp) {
        self.issue.extend(other.issue);
        self.check.extend(other.check);
        self.stop.extend(other.stop);
        self.time_out.extend(other.time_out);
        self.retire.extend(other.retire);
        self.cancel_agents.extend(other.cancel_agents);
        self.sibling_stops.extend(other.sibling_stops);
        self.descendant_stops.extend(other.descendant_stops);
        self.reap.extend(other.reap);
        self.roster.extend(other.roster);
        self.cleanup.extend(other.cleanup);
        self.stacks.extend(other.stacks);
        self.release_builds.extend(other.release_builds);
        self.discard.extend(other.discard);
        self.gates.extend(other.gates);
        self.publish.extend(other.publish);
        self.merge.extend(other.merge);
        self.ship.extend(other.ship);
        self.resumed.extend(other.resumed);
        self.kept.extend(other.kept);
        self.steers.extend(other.steers);
        self.poke |= other.poke;
    }

    fn is_empty(&self) -> bool {
        self.issue.is_empty()
            && self.check.is_empty()
            && self.stop.is_empty()
            && self.time_out.is_empty()
            && self.retire.is_empty()
            && self.cancel_agents.is_empty()
            && self.sibling_stops.is_empty()
            && self.descendant_stops.is_empty()
            && self.reap.is_empty()
            && self.roster.is_empty()
            && self.cleanup.is_empty()
            && self.stacks.is_empty()
            && self.release_builds.is_empty()
            && self.discard.is_empty()
            && self.gates.is_empty()
            && self.publish.is_empty()
            && self.merge.is_empty()
            && self.ship.is_empty()
            && self.resumed.is_empty()
            && self.kept.is_empty()
            && self.steers.is_empty()
    }
}

/// `queued → dispatching`: resolve the pipeline and repo, create the
/// worktree, insert the run, build its driver, queue its first spawns,
/// `dispatching → running`. Any failure moves the item to `failed` with a
/// `Blocker` feed entry.
pub async fn start_item(ctx: &DaemonContext, item: &QueueItemId) -> Result<(), ArchonError> {
    let follow = start::start_item(ctx, item).await?;
    run_follow_up(ctx, follow).await
}

/// Start `items` as [`start_item`] does, each repository's git work in order and
/// `lanes::MAX_LANES` repositories at once; a failure stops no other, the first is returned.
pub async fn start_items(ctx: &DaemonContext, items: &[QueueItemId]) -> Result<(), ArchonError> {
    let by_repo = items_by_repository(ctx, items).await?;
    let started = lanes::run(by_repo, |id| async move {
        (id, start::start_item(ctx, id).await)
    })
    .await;
    assert_eq!(started.len(), items.len(), "every item is started once");
    let mut follow = FollowUp::default();
    let mut first_error = None;
    for (id, result) in started {
        match result {
            Ok(more) => follow.merge(more),
            Err(error) => {
                tracing::error!(item = %id, %error, "starting item failed");
                first_error.get_or_insert(error);
            }
        }
    }
    let followed = run_follow_up(ctx, follow).await;
    match (first_error, followed) {
        (Some(error), Err(later)) => {
            tracing::error!(error = %later, "following up started items failed");
            Err(error)
        }
        (Some(error), Ok(())) => Err(error),
        (None, followed) => followed,
    }
}

/// `items` in lanes by repository; one without a repository runs no git
/// and has a lane of its own.
async fn items_by_repository<'a>(
    ctx: &DaemonContext,
    items: &'a [QueueItemId],
) -> Result<BTreeMap<String, Vec<&'a QueueItemId>>, ArchonError> {
    let store = ctx.store.lock().await;
    let mut keyed = Vec::with_capacity(items.len());
    for id in items {
        let lane = match store.item(id)?.repo {
            Some(repo) => repo.as_str().to_owned(),
            None => id.as_str().to_owned(),
        };
        keyed.push((lane, id));
    }
    let lanes = lanes::group(keyed);
    assert_eq!(lanes.values().map(Vec::len).sum::<usize>(), items.len());
    Ok(lanes)
}

/// Start up to `slots` pending spawns of `run` (dispatcher-admitted).
pub async fn spawn_admitted(
    ctx: &DaemonContext,
    run: &PipelineRunId,
    slots: u32,
) -> Result<(), ArchonError> {
    let catalog = crate::learned::catalog(ctx).await?;
    let follow = {
        let mut table = ctx.runs.lock().await;
        spawn::reserve(ctx, &mut table, run, slots, &catalog).await?
    };
    run_follow_up(ctx, follow).await
}

/// Reserve admitted spawns while the caller holds the run table, so the
/// dispatcher's snapshot and its reservations are one atomic step.
pub(crate) async fn reserve(
    ctx: &DaemonContext,
    table: &mut RunTable,
    run: &PipelineRunId,
    slots: u32,
    catalog: &archon_core::model_tier::ModelCatalog,
) -> Result<FollowUp, ArchonError> {
    spawn::reserve(ctx, table, run, slots, catalog).await
}

/// Called by the event pump when a stage agent's task settles. Idempotent:
/// a stage run already terminal is ignored. Applies infra retries, persists
/// the outcome and verdict, feeds the driver, executes its actions, and on
/// `Finish` settles the item, posts the outcome and triggers the
/// orchestrator.
pub async fn stage_settled(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    outcome: StageOutcome,
) -> Result<(), ArchonError> {
    let stage = ctx.store.lock().await.stage_run_by_agent(agent)?;
    let Some(stage) = stage else {
        tracing::debug!(%agent, "settled agent is not a stage agent");
        return Ok(());
    };
    let follow = settle::settle(ctx, &stage.id, outcome).await?;
    run_follow_up(ctx, follow).await
}

/// [`stage_settled`] for the event of `task`, which settles the stage only
/// while it still waits on that task: a resume may have moved it on since.
pub async fn stage_task_settled(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    task: &AetherTaskId,
    outcome: StageOutcome,
) -> Result<(), ArchonError> {
    let Some(stage) = ctx.store.lock().await.stage_run_by_agent(agent)? else {
        return Ok(());
    };
    // Checked under the turn lock: a resume cannot move the stage meanwhile.
    let turn = turn_lock(ctx, &stage.id).await;
    let current = ctx.store.lock().await.stage_run(&stage.id)?;
    if current.aether_task.as_ref() != Some(task) || current.state.is_terminal() {
        tracing::debug!(%agent, %task, "settled task is no stage's current task");
        return Ok(());
    }
    // A held or resuming stage settles on its decision; settle checks that.
    assert_eq!(
        current.aether_agent.as_ref(),
        Some(agent),
        "the agent's own stage"
    );
    let follow = Box::pin(settle::settle(ctx, &stage.id, outcome)).await?;
    drop(turn);
    run_follow_up(ctx, follow).await
}

/// [`stage_settled`] for `agent`'s end, naming `task` when Aether did: an
/// end of a task a resume moved the stage away from never settles it.
pub async fn stage_agent_ended(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    task: Option<&AetherTaskId>,
    outcome: StageOutcome,
) -> Result<(), ArchonError> {
    let Some(stage) = ctx.store.lock().await.stage_run_by_agent(agent)? else {
        return Ok(());
    };
    assert!(
        !matches!(outcome, StageOutcome::Completed { .. }),
        "an agent's end is no completion"
    );
    let turn = turn_lock(ctx, &stage.id).await;
    let outcome = match read_end(ctx, &stage.id, agent, task).await? {
        EndReading::Stale => {
            tracing::info!(%agent, ?task, "an end the stage does not settle on; ignored");
            return Ok(());
        }
        EndReading::Event => outcome,
        EndReading::Outcome(current) => current,
    };
    let follow = Box::pin(settle::settle(ctx, &stage.id, outcome)).await?;
    drop(turn);
    run_follow_up(ctx, follow).await
}

/// What an end of a stage's agent settles the stage with.
enum EndReading {
    /// Nothing: see [`read_end`].
    Stale,
    /// The event's own outcome.
    Event,
    /// The outcome of the task a wake moved the stage to, which ended too.
    Outcome(StageOutcome),
}

/// How an end of `agent`, naming `task` when Aether did, settles stage `id`:
/// not at all when it ended, a resume moved it from that task, or only a
/// decision settles it. An end naming no task after a resume may be the old
/// task's: it settles the stage only with the new task's own outcome, once
/// Aether shows the agent out of its turn. The caller holds the turn lock.
async fn read_end(
    ctx: &DaemonContext,
    id: &StageRunId,
    agent: &AetherAgentId,
    task: Option<&AetherTaskId>,
) -> Result<EndReading, ArchonError> {
    let (unscoped, current) = {
        let store = ctx.store.lock().await;
        let current = store.stage_run(id)?;
        assert_eq!(
            current.aether_agent.as_ref(),
            Some(agent),
            "the agent's own stage"
        );
        if current.state.is_terminal()
            || wake::left_task(&store, &current, task)?
            || wake::settled_by_decision(&store, &current, false)?.is_some()
        {
            return Ok(EndReading::Stale);
        }
        (wake::unscoped_after_wake(&store, &current, task)?, current)
    };
    if !unscoped {
        return Ok(EndReading::Event);
    }
    let state = ctx.backend.agent_turn(agent).await?;
    if matches!(
        state.turn,
        archon_core::ports::AgentTurn::Running | archon_core::ports::AgentTurn::Idle
    ) {
        return Ok(EndReading::Stale);
    }
    let moved_to = current.aether_task.as_ref();
    let moved_to = moved_to.expect("a stage a wake moved is on the new task");
    // An end naming no task is never taken for the new task's: until Aether
    // shows that task's outcome, its own event or the sweep's read settles it.
    let outcome = ctx.backend.task_outcome(moved_to).await?;
    let mut store = ctx.store.lock().await;
    // The held end a note answered, read again, is no outcome of this end:
    // the sweep settles the stage by Aether's agent state instead.
    let replayed = match &outcome {
        Some(outcome) => wake::replays_noted_end(&store, &current, outcome)?,
        None => false,
    };
    if let Some(outcome) = outcome.filter(|_| !replayed) {
        return Ok(EndReading::Outcome(outcome));
    }
    wake::end_unread(&mut store, &current)?;
    Ok(EndReading::Stale)
}

/// Called by the event pump when Aether stopped `agent`, a stage agent, on
/// `task` when it named one, at its stage deadline: it is woken once to
/// commit and report, or its stage times out.
pub async fn stage_deadline_stopped(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    task: Option<&AetherTaskId>,
) -> Result<(), ArchonError> {
    let stage = ctx.store.lock().await.stage_run_by_agent(agent)?;
    let Some(stage) = stage else {
        tracing::debug!(%agent, "stopped agent is not a stage agent");
        return Ok(());
    };
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(agent),
        "the stage the agent holds"
    );
    let turn = turn_lock(ctx, &stage.id).await;
    let follow = match read_end(ctx, &stage.id, agent, task).await? {
        EndReading::Stale => {
            tracing::info!(%agent, ?task, "a deadline stop the stage does not settle on; ignored");
            return Ok(());
        }
        EndReading::Event => settle::deadline_stopped(ctx, &stage.id).await?,
        EndReading::Outcome(outcome) => Box::pin(settle::settle(ctx, &stage.id, outcome)).await?,
    };
    drop(turn);
    run_follow_up(ctx, follow).await
}

/// The IDs of the role blockers the review gate holds open for `run`'s newest
/// stage at `head`; for tests of the gate.
#[doc(hidden)]
pub async fn open_role_blockers(
    ctx: &DaemonContext,
    run: &archon_core::run::PipelineRun,
    head: &str,
) -> Result<Vec<String>, ArchonError> {
    review::open_role_blockers(ctx, run, head).await
}

/// Called by the event pump when `reviewer`, an agent `lead` delegated to, settled
/// its task and again when Aether lists it completed: stops the lead's stage, escalating, once its review-fix loop
/// failed [`archon_pipeline::contract::REVIEW_ROUND_CAP`] rounds, and
/// otherwise tells the lead at once when the result is no verdict the gate reads.
pub async fn reviewer_settled(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
) -> Result<(), ArchonError> {
    let Some(capped) = review::reviewer_settled(ctx, lead, reviewer).await? else {
        return review::reviewer_unreadable(ctx, lead, reviewer).await;
    };
    stop_capped_review(ctx, capped).await
}

/// Called by the event pump when `reviewer`, an agent `lead` delegated to, failed
/// or was cancelled: stops a capped confirmation, else tells the lead when it could not run.
pub(crate) async fn reviewer_stopped(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
) -> Result<(), ArchonError> {
    let Some(capped) = review::confirmation_reviewer_stopped(ctx, lead, reviewer).await? else {
        return review::reviewer_unreadable(ctx, lead, reviewer).await;
    };
    stop_capped_review(ctx, capped).await
}

async fn stop_capped_review(
    ctx: &DaemonContext,
    capped: review::Capped,
) -> Result<(), ArchonError> {
    if stall::escalation_marked(&*ctx.store.lock().await, &capped.stage)? {
        return Ok(());
    }
    let follow = sweep::stop_review_loop(ctx, &capped.stage, &capped.reason).await?;
    run_follow_up(ctx, follow).await
}

/// Called by the event pump when an agent's turn ended: an attempt resumed
/// on a kept agent settles on what it said (§6.7); any other is left alone.
pub async fn turn_ended(ctx: &DaemonContext, agent: &AetherAgentId) -> Result<(), ArchonError> {
    let stage = ctx.store.lock().await.stage_run_by_agent(agent)?;
    let Some(stage) = stage.filter(|s| !s.state.is_terminal() && s.aether_task.is_none()) else {
        return Ok(());
    };
    let follow = resume::check(ctx, &stage.id).await?;
    run_follow_up(ctx, follow).await
}

/// Reuse the item grant and ledger checks on usage events, including usage
/// by delegated children. The run stops visibly if no dollar accounting is
/// available, rather than treating unknown subscription spend as zero.
pub(crate) async fn check_item_budget(
    ctx: &DaemonContext,
    item: &QueueItemId,
    unaccounted_usage: bool,
    stage: Option<&StageRunId>,
) -> Result<(), ArchonError> {
    let follow = {
        let mut table = ctx.runs.lock().await;
        let (run, budget, unaccounted_usage) = {
            let store = ctx.store.lock().await;
            let item = store.item(item)?;
            let budget =
                spawn::item_budget(ctx, &store, &item, ctx.config.limits.count_estimated_cost)?;
            let run = store
                .runs_for_item(&item.id)?
                .into_iter()
                .find(|run| !run.state.is_terminal());
            // A hard cap can account at the end of a turn. Do not reject its
            // interim, incomplete usage while Aether still enforces that cap,
            // nor a subscription's, whose engine reports cost the same way.
            let unaccounted_usage = if unaccounted_usage && budget.is_some() && run.is_some() {
                match stage {
                    Some(stage) => {
                        match spawn::load_spawn(&store, stage) {
                            Ok(spawn) => {
                                let request = &spawn.request;
                                let subscription = request.cost_billing
                                    == Some(archon_core::ports::CostBilling::Subscription);
                                request.cost_budget_usd.is_none()
                                    || (request.aether_cost_budget == Some(false) && !subscription)
                            }
                            // Settled requests may already have been pruned.
                            Err(ArchonError::NotFound(_)) => true,
                            Err(error) => return Err(error),
                        }
                    }
                    None => true,
                }
            } else {
                false
            };
            (run, budget, unaccounted_usage)
        };
        let (Some(run), Some(budget)) = (run, budget) else {
            return Ok(());
        };
        let error = if unaccounted_usage {
            let error = "BLOCKED: cannot enforce the item's dollar budget: Aether reported usage \
             without complete dollar cost or a usable subscription estimate; configure \
             model pricing in Aether or choose a cost-reporting model";
            assert!(error.starts_with(archon_core::cost::BUDGET_UNENFORCEABLE));
            error.to_owned()
        } else if budget.left() <= 0.0 {
            budget.used_up(&run.item)
        } else {
            return Ok(());
        };
        let stage = archon_core::run::BUDGET_STAGE.to_owned();
        finish::fail_run(ctx, &mut table, run, stage, error, true).await?
    };
    run_follow_up(ctx, follow).await
}

/// Cancel an item's live run (operator or orchestrator request). Returns
/// the item as cancelled, read before a racing retry can queue it again.
pub async fn cancel_item(
    ctx: &DaemonContext,
    id: &QueueItemId,
    reason: &str,
) -> Result<QueueItem, ArchonError> {
    let (follow, item) = {
        let mut table = ctx.runs.lock().await;
        let follow = finish::cancel_item(ctx, &mut table, id, reason).await?;
        (follow, ctx.store.lock().await.item(id)?)
    };
    assert_eq!(&item.id, id, "the store returns the item asked for");
    assert!(item.state.is_terminal(), "a cancelled item is settled");
    // Boxed: inline, the round's future overflows a 2 MB stack in debug.
    Box::pin(run_follow_up(ctx, follow)).await?;
    Ok(item)
}

/// The operator decided `gate`, through its chat question or its Lavish
/// page: persist the decision, then go on, loop back, or cancel the item.
pub async fn decide_gate(
    ctx: &DaemonContext,
    gate: &OperatorGate,
    decision: GateDecision,
) -> Result<(), ArchonError> {
    let follow = {
        let mut table = ctx.runs.lock().await;
        gates::decide(ctx, &mut table, &gates::key_of(gate), decision).await?
    };
    run_follow_up(ctx, follow).await
}

/// On daemon start: rebuild drivers for active runs with `RunDriver::resume`
/// and requeue `dispatching` items that never got a run. `ctx.recovery`
/// counts the runs as they recover and is finished once all did; a failure
/// is left to the caller, which decides between standby and an exit. First,
/// every accepted risk stored without its Authority entry gets it.
pub async fn recover(ctx: &DaemonContext) -> Result<(), ArchonError> {
    crate::handlers::risk_accept::restore_audits(ctx).await?;
    let follow = recover::recover(ctx).await?;
    run_follow_up(ctx, follow).await?;
    ctx.recovery.finish();
    Ok(())
}

/// Run follow-ups until none are left. Every step is attempted even when
/// an earlier one fails; the first error is returned, the others logged.
pub(crate) async fn run_follow_up(
    ctx: &DaemonContext,
    mut follow: FollowUp,
) -> Result<(), ArchonError> {
    let mut first_error: Option<ArchonError> = None;
    let mut poke = follow.poke;
    // Each round settles or spawns something, so chains end (a spawn's check
    // can settle it, whose driver only queues pending spawns).
    while !follow.is_empty() {
        let (next, error) = follow_up_round(ctx, follow).await;
        poke |= next.poke;
        if let Some(error) = error {
            match first_error {
                None => first_error = Some(error),
                Some(_) => tracing::error!(%error, "follow-up failed"),
            }
        }
        follow = next;
    }
    if poke {
        ctx.dispatch.notify_one();
    }
    first_error.map_or(Ok(()), Err)
}

/// What one round of follow-ups leaves: the work it found and its first
/// error. Later errors are logged, so every step is still attempted.
#[derive(Default)]
struct Round {
    next: FollowUp,
    first_error: Option<ArchonError>,
}

impl Round {
    fn record(&mut self, result: Result<FollowUp, ArchonError>) {
        match result {
            Ok(more) => self.next.merge(more),
            Err(error) if self.first_error.is_none() => self.first_error = Some(error),
            Err(error) => tracing::error!(%error, "follow-up failed"),
        }
    }
}

async fn follow_up_round(
    ctx: &DaemonContext,
    mut follow: FollowUp,
) -> (FollowUp, Option<ArchonError>) {
    let mut round = Round::default();
    stop_and_spawn(ctx, &mut round, &mut follow).await;
    deliver_and_tidy(ctx, &mut round, follow).await;
    (round.next, round.first_error)
}

/// The agents a round ends, starts and asks about, taken out of `follow`.
async fn stop_and_spawn(ctx: &DaemonContext, round: &mut Round, follow: &mut FollowUp) {
    use std::mem::take;
    // First: a spawn of the same run waits for these.
    for stage in dedup(take(&mut follow.descendant_stops)) {
        round.record(descendants::stop(ctx, &stage).await);
    }
    // Before any spawn of the same run, whose processes it must not end.
    for stage in dedup(take(&mut follow.reap)) {
        round.record(reap::stage_end(ctx, &stage).await);
    }
    match issuable(ctx, take(&mut follow.issue)).await {
        Ok(issue) => issue_by_run(ctx, round, issue).await,
        Err(error) => round.record(Err(error)),
    }
    for (stage, task) in take(&mut follow.check) {
        round.record(sweep::check_outcome(ctx, &stage, &task).await);
    }
    for run in dedup(take(&mut follow.stop)) {
        round.record(sweep::stop_run(ctx, &run).await);
    }
    for stage in dedup(take(&mut follow.time_out)) {
        round.record(sweep::time_out(ctx, &stage).await);
    }
    for run in dedup(take(&mut follow.retire)) {
        let retired = run_node::retire(ctx, &run).await;
        let discard = vec![run];
        round.record(retired.map(|()| FollowUp {
            discard,
            ..FollowUp::default()
        }));
    }
    for (agent, reason) in take(&mut follow.cancel_agents) {
        round.record(sweep::cancel_stray(ctx, &agent, &reason).await);
    }
    for stage in dedup(take(&mut follow.sibling_stops)) {
        round.record(siblings::stop(ctx, &stage).await);
    }
}

/// What a round owes once its stops and spawns are made: steers, rosters,
/// gates, pages, merges, kept agents and the worktrees of ended runs.
async fn deliver_and_tidy(ctx: &DaemonContext, round: &mut Round, follow: FollowUp) {
    assert!(
        follow.descendant_stops.is_empty() && follow.issue.is_empty() && follow.reap.is_empty(),
        "stops and spawns are made first"
    );
    assert!(
        follow.stop.is_empty() && follow.sibling_stops.is_empty(),
        "stops and spawns are made first"
    );
    for stage in dedup(follow.steers) {
        round.record(steer::deliver(ctx, &stage).await);
    }
    for run in dedup(follow.roster) {
        round.record(roster::deliver(ctx, &run).await);
    }
    for key in dedup(follow.gates) {
        round.record(gates::announce(ctx, &key).await);
    }
    for stage in dedup(follow.publish) {
        round.record(pages::publish_stage(ctx, &stage).await);
    }
    for run in dedup(follow.merge) {
        round.record(team::merge(ctx, &run).await);
    }
    for kept in dedup(follow.kept) {
        round.record(resume::settle_kept(ctx, kept).await);
    }
    for stage in dedup(follow.resumed) {
        round.record(resume::check(ctx, &stage).await);
    }
    let ships = runs_by_repository(ctx, round, dedup(follow.ship)).await;
    // Delivery can re-enter review verification. Keep its future out of each lane's stack frame.
    for shipped in lanes::run(ships, |run| {
        Box::pin(async move { ship::deliver(ctx, &run).await })
    })
    .await
    {
        round.record(shipped);
    }
    tear_down_runs(ctx, round, follow.stacks).await;
    for build in dedup(follow.release_builds) {
        round.record(release_item_build(ctx, build).await);
    }
    let cleanups = lanes::group(follow.cleanup.into_iter().map(|c| (c.repo_path.clone(), c)));
    for removed in lanes::run(cleanups, |cleanup| remove_ended_worktree(ctx, cleanup)).await {
        round.record(removed);
    }
    for run in dedup(follow.discard) {
        round.record(discard::discard(ctx, &run).await);
    }
}

/// Each teardown holds the owner's mark, which worktree cleanup takes next.
async fn tear_down_runs(ctx: &DaemonContext, round: &mut Round, stacks: Vec<Teardown>) {
    for Teardown {
        item,
        tree,
        team,
        mark,
    } in stacks
    {
        assert!(
            tree.starts_with(&ctx.paths.worktrees),
            "teardowns use managed trees"
        );
        assert_ne!(
            tree, ctx.paths.worktrees,
            "the worktree root belongs to no run"
        );
        let torn = crate::compose::tear_down(ctx, &item, &tree, "after its run ended").await;
        let reaped = reap::run_end(ctx, &tree, team).await;
        drop(mark);
        round.record(torn.map(|()| FollowUp::default()));
        round.record(reaped);
    }
}

/// Issue `spawns`: one run's in order, as its first may create the run's
/// node, and up to `lanes::MAX_LANES` runs at once.
async fn issue_by_run(ctx: &DaemonContext, round: &mut Round, spawns: BTreeSet<StageRunId>) {
    let by_run = {
        let store = ctx.store.lock().await;
        let mut keyed = Vec::with_capacity(spawns.len());
        for id in spawns {
            match store.stage_run(&id) {
                Ok(stage) => keyed.push((stage.run, id)),
                Err(error) => round.record(Err(error)),
            }
        }
        lanes::group(keyed)
    };
    for issued in lanes::run(by_run, |id| async move { spawn::issue(ctx, &id).await }).await {
        round.record(issued);
    }
}

/// `runs` in lanes by repository: one repository's deliveries go one at a
/// time, so its remote and GitHub see one push or pull request at once.
async fn runs_by_repository(
    ctx: &DaemonContext,
    round: &mut Round,
    runs: BTreeSet<PipelineRunId>,
) -> BTreeMap<String, Vec<PipelineRunId>> {
    let store = ctx.store.lock().await;
    let mut keyed = Vec::with_capacity(runs.len());
    for run in runs {
        let repo = store.run(&run).and_then(|r| store.item(&r.item));
        match repo.map(|item| item.repo) {
            Ok(Some(repo)) => keyed.push((repo.as_str().to_owned(), run)),
            Ok(None) => keyed.push((run.as_str().to_owned(), run)),
            Err(error) => round.record(Err(error)),
        }
    }
    lanes::group(keyed)
}

/// Whether `stage`'s agent, or what it delegated, still owes a stop: until
/// Aether confirms it, agents of the stage may still build.
pub(crate) fn stop_owed(
    store: &archon_queue::Store,
    stage: &StageRunId,
) -> Result<bool, ArchonError> {
    Ok(descendants::owes(store, stage)? || siblings::owes(store, stage)?)
}

/// Whether `run`'s node is retired: Aether confirmed its agents' turns
/// ended (an accepted cancel included) and took the node's subtree down.
pub(crate) fn node_retired(
    store: &archon_queue::Store,
    run: &PipelineRunId,
) -> Result<bool, ArchonError> {
    Ok(!run_node::has_node(store, run)?)
}

/// Delete the cargo target directory of an item that ended, once nothing of
/// it can still build ([`crate::build_cache::is_idle`]). Until then the
/// release stays owed and each sweep tries again; a retry queueing the item
/// meanwhile keeps the directory, and its end owes the release anew.
async fn release_item_build(
    ctx: &DaemonContext,
    build: ItemBuild,
) -> Result<FollowUp, ArchonError> {
    // Claimed under the run table: a retry starting meanwhile builds into a
    // fresh directory.
    let claimed = {
        let _table = ctx.runs.lock().await;
        let mut store = ctx.store.lock().await;
        if !store.item(&build.item)?.state.is_terminal() {
            crate::build_cache::forget_release(&mut store, &build.item)?;
            return Ok(FollowUp::default());
        }
        if !crate::build_cache::is_idle(&store, &build.item, &ctx.paths.worktrees)? {
            return Ok(FollowUp::default());
        }
        let claimed = crate::build_cache::claim_item(&ctx.paths, &build.repo_name, &build.item)?;
        crate::build_cache::forget_release(&mut store, &build.item)?;
        claimed
    };
    let Some(claimed) = claimed else {
        return Ok(FollowUp::default());
    };
    let freed = tokio::task::spawn_blocking(move || crate::build_cache::delete_claimed(claimed))
        .await
        .map_err(|e| {
            ArchonError::io("build directory deletion task", std::io::Error::other(e))
        })??;
    crate::gc::announce_item_release(ctx, &build.item, &freed).await?;
    Ok(FollowUp::default())
}

/// Remove the worktree a run left behind; nothing follows from it.
async fn remove_ended_worktree(
    ctx: &DaemonContext,
    cleanup: Cleanup,
) -> Result<FollowUp, ArchonError> {
    let mark = {
        let _table = ctx.runs.lock().await;
        let store = ctx.store.lock().await;
        if !store.item(&cleanup.item)?.state.is_terminal()
            || store.has_pending_stack_fix(&cleanup.item)?
        {
            return Ok(FollowUp::default());
        }
        let live = LiveWorkspaces::read(&store, &ctx.paths.worktrees)?;
        if let Some(user) = live.user_of(&cleanup.worktree) {
            tracing::info!(worktree = %cleanup.worktree.display(), %user, "worktree kept: a live item uses it");
            return Ok(FollowUp::default());
        }
        let Some(mark) = ctx.collecting.mark(cleanup.item.clone()) else {
            return Ok(FollowUp::default());
        };
        mark
    };
    assert!(ctx.collecting.contains(&cleanup.item));
    assert!(cleanup.worktree.starts_with(&ctx.paths.worktrees));
    let when = match cleanup.snapshot {
        true => "after its run ended",
        false => "after its run succeeded",
    };
    // While the worktree exists, its symlinks show where its stacks run from.
    crate::compose::tear_down(ctx, &cleanup.item, &cleanup.worktree, when).await?;
    finish::remove_worktree(ctx, cleanup, when, Some(mark)).await?;
    Ok(FollowUp::default())
}

/// The spawns to issue now: not one an infrastructure retry holds back for
/// a while, nor a never-sent one on an engine held for its login. While dispatch is held for disk space only those
/// of finished runs are, so a run cancelled meanwhile retires at once. On a
/// full disk only their never-sent ones are, which settle without Aether: a
/// spawn that may have reached Aether would hit the full disk again, so it
/// waits for the hold to end. Low space alone sends it, to stop its agent.
async fn issuable(
    ctx: &DaemonContext,
    issue: Vec<StageRunId>,
) -> Result<BTreeSet<StageRunId>, ArchonError> {
    let issue = due(ctx, dedup(issue)).await?;
    let issue = engine_wait::ready(ctx, issue).await?;
    if issue.is_empty() || !ctx.disk.holding() {
        return Ok(issue);
    }
    let full = ctx.disk.disk_full().is_some();
    let store = ctx.store.lock().await;
    let mut finished = BTreeSet::new();
    for id in &issue {
        let stage = store.stage_run(id)?;
        assert_eq!(&stage.id, id, "the store returns the stage run asked for");
        if !store.run(&stage.run)?.state.is_terminal() {
            continue;
        }
        if !full || spawn::never_sent(&store, id)? {
            finished.insert(id.clone());
        }
    }
    let waiting = issue.len() - finished.len();
    tracing::debug!(
        spawns = waiting,
        disk_full = full,
        "spawns wait for disk space"
    );
    debug_assert!(finished.is_subset(&issue));
    Ok(finished)
}

/// The spawns of `issue` no retry holds back; the sweep issues the rest
/// once their wait is over. A finished run's are due, so they settle.
async fn due(
    ctx: &DaemonContext,
    issue: BTreeSet<StageRunId>,
) -> Result<BTreeSet<StageRunId>, ArchonError> {
    let now = archon_core::now();
    let store = ctx.store.lock().await;
    let mut due = BTreeSet::new();
    for id in issue {
        let run = store.stage_run(&id)?.run;
        if spawn::due(&store, &id, now)? || store.run(&run)?.state.is_terminal() {
            due.insert(id);
        }
    }
    Ok(due)
}

fn dedup<T: Ord>(items: Vec<T>) -> BTreeSet<T> {
    items.into_iter().collect()
}

/// At most `max_chars` characters, marked when cut.
pub(crate) fn clip(text: &str, max_chars: usize) -> String {
    assert!(max_chars > 1, "a clip keeps at least one character");
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    debug_assert_eq!(out.chars().count(), max_chars);
    out
}
