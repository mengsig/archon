//! Driving live stage runs from the store: re-issuing `spawning` ones,
//! stopping agents of finished runs, the deadline timer and warning, and the
//! stage watchdog. Everything
//! here is derived from persisted state, so it also repairs a crash.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, StageRunId};
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_queue::Store;

use super::{
    FollowUp, descendants, forewarn, held, load_spawn, resume, review, run_follow_up, run_node,
    settle, ship, siblings, stall, team,
};
use crate::context::DaemonContext;

/// Aether settles a timed-out agent itself; the daemon steps in after this.
const DEADLINE_GRACE_SECS: i64 = 60;
/// How often the review of a stage that waits on nothing is counted again.
const REVIEW_RECOUNT_EVERY: Duration = Duration::from_secs(60);

/// Bring Aether in line with the pause ledger.
async fn settle_pauses(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let holds = match super::agent_hold::reconcile(ctx).await {
        Ok(holds) => holds,
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            tracing::warn!(%error, "pause ledger reconciliation failed");
            return Ok(());
        }
    };
    assert!(holds.asked <= holds.failures.len(), "each asked is named");
    assert!(
        holds.failures.len() <= holds.agents,
        "only reconciled agents fail"
    );
    if holds.asked > 0 {
        tracing::warn!(
            failures = %holds.failures.join("; "),
            "Aether has not followed every pause or resume yet"
        );
    }
    Ok(())
}

/// One pass over every live stage run (ARCHITECTURE §6.3, §16).
pub(crate) async fn sweep_live_stages(ctx: &DaemonContext) -> Result<(), ArchonError> {
    super::acceptance::resume_decisions(ctx).await?;
    // The pause ledger first: what it holds, the timers below leave alone.
    settle_pauses(ctx).await?;
    let now = archon_core::now();
    let (in_flight, merge, ship, retry) = {
        let table = ctx.runs.lock().await;
        let due = ship::stalled(&table, Instant::now());
        let at = Instant::now();
        let retry: Vec<StageRunId> = (table.settle_retries.iter())
            .filter(|(_, r)| r.not_before <= at)
            .map(|(id, _)| id.clone())
            .collect();
        (table.in_flight.clone(), team::stalled(&table), due, retry)
    };
    let mut follow = FollowUp {
        merge,
        ship,
        ..FollowUp::default()
    };
    let stages = {
        let mut store = ctx.store.lock().await;
        let stages = scan_stages(ctx, &mut store, now, &in_flight, &retry, &mut follow)?;
        follow.retire = run_node::runs_to_retire(&store)?;
        follow.sibling_stops = siblings::owed(&store)?;
        follow.steers = super::steer::owed(&store)?;
        follow.descendant_stops = descendants::owed(&store)?;
        follow.release_builds = crate::build_cache::owed_releases(&store)?
            .into_iter()
            .map(|(item, repo_name)| super::ItemBuild { item, repo_name })
            .collect();
        stages
    };
    clear_settled_blockers(ctx).await?;
    follow.time_out = held::sweep(ctx, stages.expired, &stages.nearing, now).await?;
    // Pending wakes first: a hold whose wake Aether applied never times out.
    follow.merge(Box::pin(super::wake::sweep(ctx)).await?);
    follow.merge(Box::pin(super::text_end::sweep(ctx, now)).await?);
    forewarn::sweep(ctx, &stages.running, now).await?;
    let watched = (stages.running.as_slice(), &stages.decisions);
    let stalled = settle_stalled(ctx, watched, now, &mut follow).await;
    run_follow_up(ctx, follow).await?;
    let due = reviews_due(
        &mut *ctx.runs.lock().await,
        &stages.running,
        &stages.waiting_on_review,
        Instant::now(),
    );
    let reviews = sweep_reviews(ctx, &due).await;
    let restatements = Box::pin(review::retry_deferred(ctx)).await;
    let readiness = ship::reconcile_finished_ready(ctx).await;
    if readiness.as_ref().is_err_and(ArchonError::is_store) {
        return readiness;
    }
    stalled.and(reviews).and(restatements).and(readiness)
}

/// The running stages whose review this pass counts: each `waiting` on its
/// lead, and every other one not counted for [`REVIEW_RECOUNT_EVERY`].
fn reviews_due(
    table: &mut super::RunTable,
    running: &[StageRun],
    waiting: &BTreeSet<StageRunId>,
    now: Instant,
) -> Vec<StageRun> {
    assert!(
        waiting.len() <= running.len(),
        "only a running stage waits on its review"
    );
    table
        .review_counts
        .retain(|id, _| running.iter().any(|s| s.id == *id));
    let mut due = Vec::new();
    for stage in running.iter().filter(|s| s.aether_agent.is_some()) {
        let counted = table.review_counts.get(&stage.id);
        let recent = counted.is_some_and(|at| now.duration_since(*at) < REVIEW_RECOUNT_EVERY);
        if recent && !waiting.contains(&stage.id) {
            continue;
        }
        table.review_counts.insert(stage.id.clone(), now);
        due.push(stage.clone());
    }
    due
}

/// Read any settled reviewer no event counted, and move each capped wait on.
async fn sweep_reviews(ctx: &DaemonContext, stages: &[StageRun]) -> Result<(), ArchonError> {
    let mut first_error = None;
    for stage in stages {
        assert_eq!(stage.state, StageState::Running);
        assert!(stage.aether_agent.is_some(), "a review has a running lead");
        let result = match review::recount(ctx, stage).await {
            Ok(Some(capped)) => super::stop_capped_review(ctx, capped).await,
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            tracing::warn!(stage = %stage.id, %error, "checking a stage's review failed");
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[derive(Default)]
struct LiveStages {
    running: Vec<StageRun>,
    /// How many wakes each running stage had when it was read: a stop
    /// judged on that reading is of a turn a later wake ended.
    decisions: BTreeMap<StageRunId, u32>,
    expired: Vec<StageRun>,
    nearing: Vec<StageRun>,
    waiting_on_review: BTreeSet<StageRunId>,
}

fn scan_stages(
    ctx: &DaemonContext,
    store: &mut Store,
    now: Timestamp,
    in_flight: &BTreeSet<StageRunId>,
    retry: &[StageRunId],
    follow: &mut FollowUp,
) -> Result<LiveStages, ArchonError> {
    let grace = chrono::Duration::seconds(DEADLINE_GRACE_SECS);
    let mut finished: BTreeMap<PipelineRunId, bool> = BTreeMap::new();
    let mut stages = LiveStages::default();
    for stage in store.live_stage_runs()? {
        if in_flight.contains(&stage.id) {
            continue;
        }
        if stage.state == StageState::Spawning {
            follow.issue.push(stage.id);
            continue;
        }
        let run_done = match finished.get(&stage.run) {
            Some(done) => *done,
            None => {
                let done = store.run(&stage.run)?.state.is_terminal();
                *finished.entry(stage.run.clone()).or_insert(done)
            }
        };
        if run_done {
            follow.stop.push(stage.run.clone());
            continue;
        }
        // Waiting on a decision or a wake, a held stage neither times out nor stalls.
        let decision = super::text_end::held(store, &stage.id)?.is_some()
            || super::wake::pending_on(store, &stage)?.is_some();
        if decision || super::acceptance::pending(store, &stage.id)? {
            continue;
        }
        follow.roster.push(stage.run.clone());
        if let Some(task) = stage
            .aether_task
            .as_ref()
            .filter(|_| retry.contains(&stage.id))
        {
            follow.check.push((stage.id.clone(), task.clone()));
        }
        if stage.aether_agent.is_some() && stage.aether_task.is_none() {
            follow.resumed.push(stage.id.clone());
        }
        let spawn = stored_spawn(store, &stage)?;
        let deadline = spawn.as_ref().and_then(|spawn| spawn.request.deadline);
        if stage.state == StageState::Running
            && let Some(spawn) = spawn
            && let Err(error) = super::stage_timing::report_overrun(ctx, store, &stage, spawn, now)
        {
            tracing::warn!(%error, stage = %stage.id, "stage overrun news not recorded");
        }
        if deadline.is_some_and(|d| d + grace < now) {
            stages.expired.push(stage);
            continue;
        }
        if stage.state == StageState::Running {
            if deadline.is_some_and(|d| held::near(d, now)) {
                stages.nearing.push(stage.clone());
            }
            if review::review_fix_waiting(store, &stage.id)? {
                stages.waiting_on_review.insert(stage.id.clone());
            }
            let decided = super::wake::decisions(store, &stage.id)?;
            stages.decisions.insert(stage.id.clone(), decided);
            stages.running.push(stage);
        }
    }
    Ok(stages)
}

async fn clear_settled_blockers(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let mut table = ctx.runs.lock().await;
    let store = ctx.store.lock().await;
    table
        .settle_claims
        .retain(|_, claim| claim.strong_count() > 0);
    let live: BTreeSet<_> = store
        .live_stage_runs()?
        .into_iter()
        .map(|stage| stage.id)
        .collect();
    let mut finished: BTreeSet<_> = table
        .settle_retries
        .keys()
        .filter(|id| !live.contains(*id) && !table.settle_claims.contains_key(*id))
        .cloned()
        .collect();
    for (key, _) in store.kv_prefix(super::coordination::STAGE_BLOCKER_PREFIX)? {
        let raw = key
            .strip_prefix(super::coordination::STAGE_BLOCKER_PREFIX)
            .expect("the store returns the requested prefix");
        let id =
            StageRunId::parse(raw).map_err(|e| ArchonError::Corrupt(format!("kv {key}: {e}")))?;
        if !live.contains(&id) && !table.settle_claims.contains_key(&id) {
            finished.insert(id);
        }
    }
    drop(store);
    for id in finished {
        if table
            .settle_retries
            .get(&id)
            .is_some_and(|r| r.not_before > Instant::now())
        {
            continue;
        }
        if super::coordination::clear_stage(ctx, &id.to_string()).await? {
            table.settle_retries.remove(&id);
        } else {
            settle::schedule_retry(&mut table, &id);
        }
    }
    Ok(())
}

/// The stage's stored request, including its frozen deadline and timing sample.
fn stored_spawn(
    store: &Store,
    stage: &StageRun,
) -> Result<Option<super::spawn::StoredSpawn>, ArchonError> {
    match load_spawn(store, &stage.id) {
        Ok(spawn) => Ok(Some(spawn)),
        Err(ArchonError::NotFound(what)) => {
            tracing::warn!(stage = %stage.id, "no {what}; no deadline timer");
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// A running stage as a sweep read it, with the wakes decided for it then.
#[derive(Clone, Copy)]
struct Seen<'a> {
    stage: &'a StageRun,
    decided: u32,
}

/// Settle the stages of `running` the watchdog finds stalled, adding what
/// each owes to `follow`. One that fails leaves the others to settle; the
/// first error is kept, as a follow-up round keeps it.
async fn settle_stalled(
    ctx: &DaemonContext,
    (running, decisions): (&[StageRun], &BTreeMap<StageRunId, u32>),
    now: Timestamp,
    follow: &mut FollowUp,
) -> Result<(), ArchonError> {
    let seen_as = |id: &StageRunId| {
        let stage = running.iter().find(|s| s.id == *id)?;
        let decided = decisions.get(id).copied();
        Some(Seen {
            stage,
            decided: decided.expect("a running stage's wakes were counted"),
        })
    };
    let mut first_error = None;
    let (escalations, paused) = {
        let store = ctx.store.lock().await;
        let escalations = stall::owed_escalations(&store, running)?;
        (
            escalations,
            super::agent_hold::held_stages(&store, running)?,
        )
    };
    // A paused tree is silent by design: neither a stall nor a long hold.
    let watched: Vec<StageRun> = running
        .iter()
        .filter(|s| !escalations.iter().any(|(id, _)| *id == s.id))
        .filter(|s| !paused.contains(&s.id))
        .cloned()
        .collect();
    for (stage, reason) in escalations {
        let seen = seen_as(&stage);
        match stop_marked(ctx, &stage, &reason, seen).await {
            Ok(more) => follow.merge(more),
            Err(error) => {
                tracing::error!(stage = %stage, %error, "stopping an escalated stage failed");
                first_error.get_or_insert(error);
            }
        }
    }
    for (stage, reason) in stall::scan(ctx, &watched, now).await? {
        assert!(
            watched.iter().any(|s| s.id == stage),
            "a stall is of a watched stage"
        );
        let seen = seen_as(&stage);
        match stall(ctx, &stage, &reason, seen).await {
            Ok(more) => follow.merge(more),
            Err(error) => {
                tracing::error!(stage = %stage, %error, "settling a stalled stage failed");
                first_error.get_or_insert(error);
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// A spawn whose task already settled (its event may predate the stage
/// run knowing its agent).
pub(super) async fn check_outcome(
    ctx: &DaemonContext,
    stage: &StageRunId,
    task: &AetherTaskId,
) -> Result<FollowUp, ArchonError> {
    let _turn = super::turn_lock(ctx, stage).await;
    check_outcome_in_turn(ctx, stage, task).await
}

/// [`check_outcome`] for a caller holding `stage`'s turn lock. The outcome
/// settles the stage only while it still waits on `task`.
pub(super) async fn check_outcome_in_turn(
    ctx: &DaemonContext,
    stage: &StageRunId,
    task: &AetherTaskId,
) -> Result<FollowUp, ArchonError> {
    let outcome = match ctx.backend.task_outcome(task).await {
        Ok(Some(outcome)) => outcome,
        Ok(None) => return Ok(FollowUp::default()),
        Err(error) => {
            // The event pump's reconciliation covers this task on reconnect.
            tracing::warn!(%stage, %task, %error, "could not check a new stage task");
            return Ok(FollowUp::default());
        }
    };
    {
        let store = ctx.store.lock().await;
        let current = store.stage_run(stage)?;
        if current.aether_task.as_ref() != Some(task) || current.state.is_terminal() {
            tracing::debug!(%stage, %task, "checked task is no longer the stage's own");
            return Ok(FollowUp::default());
        }
        let completion = matches!(outcome, StageOutcome::Completed { .. });
        if super::wake::settled_by_decision(&store, &current, completion)?.is_some() {
            return Ok(FollowUp::default());
        }
        assert_eq!(&current.id, stage, "the stage asked about");
    }
    settle::settle(ctx, stage, outcome).await
}

/// Stop every live stage agent of a finished run, then retire its run node
/// once no stage agent is left (each stage settles with its own outcome
/// first). The sweep repeats the retirement until it is done.
pub(super) async fn stop_run(
    ctx: &DaemonContext,
    run: &PipelineRunId,
) -> Result<FollowUp, ArchonError> {
    let live = live_stages_of_finished(ctx, run).await?;
    let reason = format!("pipeline run {run} finished");
    let mut follow = FollowUp::default();
    for stage in live {
        match (&stage.aether_agent, &stage.aether_task) {
            (Some(agent), Some(task)) => {
                let cancelled = StageOutcome::Cancelled {
                    reason: Some(reason.clone()),
                };
                follow.merge(
                    cancel_and_settle(ctx, &stage.id, agent, task, &reason, cancelled).await?,
                );
            }
            // Resumed on a kept agent: it has no task to ask about (§6.7).
            (Some(agent), None) if stage.state == StageState::Running => {
                let cancelled = StageOutcome::Cancelled {
                    reason: Some(reason.clone()),
                };
                follow.merge(resume::stop(ctx, &stage.id, agent, &reason, cancelled).await?);
            }
            // Its create_agent may have reached Aether: issue it under the same
            // key, and the finished run then cancels the agent it gets back.
            _ => follow.issue.push(stage.id),
        }
    }
    let still_live = live_stages_of_finished(ctx, run).await?;
    if still_live.is_empty() {
        follow.retire.push(run.clone());
    }
    Ok(follow)
}

async fn live_stages_of_finished(
    ctx: &DaemonContext,
    run: &PipelineRunId,
) -> Result<Vec<StageRun>, ArchonError> {
    let store = ctx.store.lock().await;
    let state = store.run(run)?.state;
    assert!(state.is_terminal(), "only finished runs are stopped");
    Ok(store
        .stage_runs(run)?
        .into_iter()
        .filter(|s| !s.state.is_terminal())
        .collect())
}

/// Cancel a `running` stage agent that outlived its deadline and settle it
/// `timed_out`, unless a decision settles it or a resume moved its deadline.
pub(super) async fn time_out(
    ctx: &DaemonContext,
    id: &StageRunId,
) -> Result<FollowUp, ArchonError> {
    let _turn = super::turn_lock(ctx, id).await;
    let stage = {
        let store = ctx.store.lock().await;
        let stage = store.stage_run(id)?;
        if stage.state != StageState::Running || waits_on_decision(&store, &stage)? {
            return Ok(FollowUp::default());
        }
        if !held::deadline_passed(&store, id, archon_core::now())? {
            tracing::info!(stage = %id, "deadline moved since the sweep read it; not timed out");
            return Ok(FollowUp::default());
        }
        stage
    };
    if let Some(capped) = review::capped_on_failure(ctx, id).await? {
        assert!(
            StageOutcome::ends_run(&capped.reason),
            "a capped review escalates"
        );
        return stop_marked_in_turn(ctx, id, &capped.reason, None).await;
    }
    let reason = "stage deadline passed";
    match (&stage.aether_agent, &stage.aether_task) {
        (Some(agent), Some(task)) => {
            cancel_and_settle(ctx, id, agent, task, reason, StageOutcome::TimedOut).await
        }
        (Some(agent), None) => resume::stop(ctx, id, agent, reason, StageOutcome::TimedOut).await,
        (None, _) => Ok(FollowUp::default()),
    }
}

/// Whether only a resume or fail decision may settle `stage` now; told to
/// the log when so.
fn waits_on_decision(store: &Store, stage: &StageRun) -> Result<bool, ArchonError> {
    let Some(why) = super::wake::settled_by_decision(store, stage, false)? else {
        return Ok(false);
    };
    assert!(!why.is_empty(), "a wait says why");
    tracing::info!(stage = %stage.id, why, "left to a decision");
    Ok(true)
}

/// Fail a `running` stage whose agents the watchdog found stalled, as it
/// `seen` them: an infrastructure failure, which the stage's retry budget may re-spawn.
async fn stall(
    ctx: &DaemonContext,
    id: &StageRunId,
    reason: &str,
    seen: Option<Seen<'_>>,
) -> Result<FollowUp, ArchonError> {
    let _turn = super::turn_lock(ctx, id).await;
    // The verdict is of a pulse read before this turn: a pause since silences the tree.
    let paused = {
        let store = ctx.store.lock().await;
        super::agent_hold::held_by(&store, &store.stage_run(id)?)?
    };
    if let Some(pause) = paused {
        tracing::info!(stage = %id, reason, %pause, "paused since it was seen; not stopped");
        return Ok(FollowUp::default());
    }
    tracing::warn!(stage = %id, reason, "stage watchdog fired");
    stop_marked_in_turn(ctx, id, reason, seen).await
}

/// Fail a `running` stage whose review failed too many rounds with the
/// `ESCALATE:` `reason`, which ends its run; a second call is a retry.
pub(super) async fn stop_review_loop(
    ctx: &DaemonContext,
    id: &StageRunId,
    reason: &str,
) -> Result<FollowUp, ArchonError> {
    assert!(
        StageOutcome::ends_run(reason),
        "a stopped review loop escalates"
    );
    tracing::warn!(stage = %id, reason, "review round cap reached; stopping the stage");
    stop_marked(ctx, id, reason, None).await
}

/// [`stop_marked_in_turn`] under `id`'s turn lock.
async fn stop_marked(
    ctx: &DaemonContext,
    id: &StageRunId,
    reason: &str,
    seen: Option<Seen<'_>>,
) -> Result<FollowUp, ArchonError> {
    let _turn = super::turn_lock(ctx, id).await;
    stop_marked_in_turn(ctx, id, reason, seen).await
}

/// Cancel a `running` stage's agent and settle it failed with `reason`, or
/// with the escalation it is already marked with, which outlasts a stall.
/// Marked first so the cancel's own events cannot settle it as cancelled,
/// and under the run table, so a settle in flight sees the mark or the
/// stage is already settled. A stage only a decision settles is left to it,
/// and one resumed since it was `seen` (a new task or a later wake) is judged anew.
/// The caller holds `id`'s turn lock.
async fn stop_marked_in_turn(
    ctx: &DaemonContext,
    id: &StageRunId,
    reason: &str,
    seen: Option<Seen<'_>>,
) -> Result<FollowUp, ArchonError> {
    assert!(!reason.trim().is_empty(), "a stop names its reason");
    assert!(
        seen.is_none_or(|seen| seen.stage.id == *id),
        "seen is this stage"
    );
    let (stage, reason) = {
        let _table = ctx.runs.lock().await;
        let mut store = ctx.store.lock().await;
        let stage = store.stage_run(id)?;
        if stage.state != StageState::Running || waits_on_decision(&store, &stage)? {
            return Ok(FollowUp::default());
        }
        if let Some(seen) = seen
            && (seen.stage.aether_task != stage.aether_task
                || seen.decided != super::wake::decisions(&store, id)?)
        {
            tracing::info!(stage = %id, reason, "the stage was resumed since it was seen; not stopped");
            return Ok(FollowUp::default());
        }
        let reason = stall::prevailing(&store, id, reason)?;
        stall::mark_intent(&mut store, id, &reason)?;
        (stage, reason)
    };
    assert_eq!(stage.id, *id, "the stage asked for");
    let failed = || StageOutcome::Failed {
        error: reason.clone(),
        infra: stall::is_stall(&reason),
    };
    match (&stage.aether_agent, &stage.aether_task) {
        (Some(agent), Some(task)) => {
            cancel_and_settle(ctx, id, agent, task, &reason, failed()).await
        }
        (Some(agent), None) => resume::stop(ctx, id, agent, &reason, failed()).await,
        (None, _) => Ok(FollowUp::default()),
    }
}

/// Settle with `outcome` once Aether confirms the cancel, unless the agent
/// had already produced its own result: a task that completed or failed
/// before the cancel (its earlier settle failed, or its event was missed)
/// keeps that result rather than becoming the synthetic `outcome`. A task
/// that reads cancelled is our own cancel, so `outcome` stands.
/// A refused cancel usually means the task already settled; its own outcome
/// is used then. An agent or task Aether no longer knows has nothing left
/// to stop, so it settles with `outcome` instead of holding its slot forever.
async fn cancel_and_settle(
    ctx: &DaemonContext,
    stage: &StageRunId,
    agent: &AetherAgentId,
    task: &AetherTaskId,
    reason: &str,
    outcome: StageOutcome,
) -> Result<FollowUp, ArchonError> {
    let refusal = match ctx.backend.cancel(agent, reason).await {
        Ok(()) => return settle_after_cancel(ctx, stage, agent, task, outcome).await,
        Err(ArchonError::Unavailable(why)) => {
            tracing::info!(%agent, %why, "cancel unanswered; the next sweep retries");
            return Ok(FollowUp::default());
        }
        Err(ArchonError::NotFound(why)) => {
            tracing::warn!(%agent, %why, "Aether no longer knows the agent; settling its stage");
            return settle_after_cancel(ctx, stage, agent, task, outcome).await;
        }
        Err(refusal) => refusal,
    };
    match ctx.backend.task_outcome(task).await {
        Ok(Some(settled)) => settle::settle(ctx, stage, settled).await,
        Ok(None) => {
            tracing::warn!(%agent, %refusal, "cancel refused for an open task; the next sweep retries");
            Ok(FollowUp::default())
        }
        Err(ArchonError::Unavailable(why)) => {
            tracing::info!(%agent, %why, "task lookup unanswered; the next sweep retries");
            Ok(FollowUp::default())
        }
        Err(ArchonError::NotFound(why)) => {
            tracing::warn!(%task, %why, "Aether no longer knows the task; settling its stage");
            settle::settle(ctx, stage, outcome).await
        }
        Err(error) => Err(error),
    }
}

/// Settle a stage whose agent is stopped or gone: with the result its task
/// holds if the agent produced one, else with the synthetic `outcome`.
/// A lookup that failed for a passing reason leaves the stage `running` for
/// the next sweep, which cancels again (harmless) and reads the task:
/// settling now could discard a verdict the agent did produce. A task Aether
/// no longer knows, or refuses to read, settles with `outcome`.
async fn settle_after_cancel(
    ctx: &DaemonContext,
    stage: &StageRunId,
    agent: &AetherAgentId,
    task: &AetherTaskId,
    outcome: StageOutcome,
) -> Result<FollowUp, ArchonError> {
    assert!(
        !matches!(outcome, StageOutcome::Completed { .. }),
        "a synthetic outcome is never the agent's own result"
    );
    let settled = match ctx.backend.task_outcome(task).await {
        Ok(found) => found,
        Err(error) if is_passing(&error) => {
            tracing::warn!(%agent, %error, "task lookup failed after cancel; the next sweep retries");
            return Ok(FollowUp::default());
        }
        Err(ArchonError::NotFound(why)) => {
            tracing::warn!(%task, %why, "Aether no longer knows the task; settling its stage");
            None
        }
        Err(error) => {
            tracing::warn!(%task, %error, "Aether refused to read the task after its cancel; settling its stage");
            None
        }
    };
    let own_result = matches!(
        settled,
        Some(StageOutcome::Completed { .. } | StageOutcome::Failed { .. })
    );
    let chosen = match settled {
        Some(own) if own_result => {
            tracing::info!(%stage, %agent, "agent finished before its cancel; keeping its result");
            own
        }
        _ => outcome,
    };
    assert!(
        own_result || !matches!(chosen, StageOutcome::Completed { .. }),
        "only the agent's own result can complete a stage here"
    );
    settle::settle(ctx, stage, chosen).await
}

/// A lookup failure a later sweep may not repeat: no answer, local I/O, a
/// garbled reply or a failure inside Aether.
pub(super) fn is_passing(error: &ArchonError) -> bool {
    matches!(
        error,
        ArchonError::Unavailable(_) | ArchonError::Io { .. } | ArchonError::Protocol(_)
    ) || archon_aether::wire::is_internal(error)
}

/// An agent that no stage run owns any more; one already gone is done.
pub(super) async fn cancel_stray(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    reason: &str,
) -> Result<FollowUp, ArchonError> {
    match ctx.backend.cancel(agent, reason).await {
        Ok(()) => Ok(FollowUp::default()),
        Err(ArchonError::NotFound(why)) => {
            tracing::info!(%agent, %why, "stray agent already gone");
            Ok(FollowUp::default())
        }
        Err(error) => Err(error),
    }
}
