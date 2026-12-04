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
/// How long the sweep waits to check again whether a just-bound lead parked.
const PARK_CHECK_RETRY: Duration = Duration::from_secs(30);

/// One pass over every live stage run (ARCHITECTURE §6.3, §16).
pub(crate) async fn sweep_live_stages(ctx: &DaemonContext) -> Result<(), ArchonError> {
    super::acceptance::resume_decisions(ctx).await?;
    let now = archon_core::now();
    let (in_flight, merge, ship, retry) = {
        let table = ctx.runs.lock().await;
        let due = ship::stalled(&table, Instant::now());
        let at = Instant::now();
        let park_checks = table.park_checks.iter().filter(|(_, due)| **due <= at);
        let retry: Vec<StageRunId> = (table.settle_retries.iter())
            .filter(|(_, r)| r.not_before <= at)
            .map(|(id, _)| id.clone())
            .chain(park_checks.map(|(id, _)| id.clone()))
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
    // A legacy lift shares the deadline read and must run before a hold.
    held::lift(ctx, &stages.unbound, now).await?;
    follow.time_out = held::sweep(ctx, stages.expired, &stages.nearing, now).await?;
    forewarn::sweep(ctx, &stages.running, now).await?;
    let stalled = settle_stalled(ctx, &stages.running, now, &mut follow).await;
    run_follow_up(ctx, follow).await?;
    let due = reviews_due(
        &mut *ctx.runs.lock().await,
        &stages.running,
        &stages.waiting_on_review,
        Instant::now(),
    );
    let reviews = sweep_reviews(ctx, &due).await;
    stalled.and(reviews)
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
    expired: Vec<StageRun>,
    nearing: Vec<StageRun>,
    /// Running stages whose Aether deadline needs lifting or migration.
    unbound: Vec<StageRun>,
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
        if super::acceptance::pending(store, &stage.id)? {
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
        track_deadline(ctx, store, &mut stages, stage, now)?;
    }
    Ok(stages)
}

fn track_deadline(
    ctx: &DaemonContext,
    store: &mut Store,
    stages: &mut LiveStages,
    stage: StageRun,
    now: Timestamp,
) -> Result<(), ArchonError> {
    assert!(
        !stage.state.is_terminal(),
        "only live stages have a deadline to enforce"
    );
    assert_ne!(
        stage.state,
        StageState::Spawning,
        "spawns are issued separately"
    );
    let spawn = stored_spawn(store, &stage)?;
    let (deadline, lift) = spawn
        .as_ref()
        .map_or((None, None), |spawn| held::deadline_of(spawn, now));
    let running = stage.state == StageState::Running;
    if running && lift.is_some() {
        stages.unbound.push(stage.clone());
    }
    if running
        && let Some(spawn) = spawn
        && let Err(error) = super::stage_timing::report_overrun(ctx, store, &stage, spawn, now)
    {
        tracing::warn!(%error, stage = %stage.id, "stage overrun news not recorded");
    }
    if expired(deadline, now) {
        stages.expired.push(stage);
        return Ok(());
    }
    if running {
        if deadline.is_some_and(|d| held::near(d, now)) {
            stages.nearing.push(stage.clone());
        }
        if review::review_fix_waiting(store, &stage.id)? {
            stages.waiting_on_review.insert(stage.id.clone());
        }
        stages.running.push(stage);
    }
    Ok(())
}

fn expired(deadline: Option<Timestamp>, now: Timestamp) -> bool {
    deadline.is_some_and(|at| now - at > chrono::Duration::seconds(DEADLINE_GRACE_SECS))
}

async fn clear_settled_blockers(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let mut table = ctx.runs.lock().await;
    let store = ctx.store.lock().await;
    table
        .settle_claims
        .retain(|_, claim| claim.strong_count() > 0);
    table.park_looks.retain(|_, look| look.strong_count() > 0);
    let live: BTreeSet<_> = store
        .live_stage_runs()?
        .into_iter()
        .map(|stage| stage.id)
        .collect();
    table.park_checks.retain(|id, _| live.contains(id));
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

/// Settle the stages of `running` the watchdog finds stalled, adding what
/// each owes to `follow`. One that fails leaves the others to settle; the
/// first error is kept, as a follow-up round keeps it.
async fn settle_stalled(
    ctx: &DaemonContext,
    running: &[StageRun],
    now: Timestamp,
    follow: &mut FollowUp,
) -> Result<(), ArchonError> {
    let mut first_error = None;
    let owed = stall::owed_stops(&*ctx.store.lock().await, running)?;
    let watched: Vec<StageRun> = running
        .iter()
        .filter(|s| !owed.iter().any(|(id, _)| *id == s.id))
        .cloned()
        .collect();
    for (stage, reason) in owed {
        match stop_marked(ctx, &stage, &reason).await {
            Ok(more) => follow.merge(more),
            Err(error) => {
                tracing::error!(stage = %stage, %error, "retrying a marked stop failed");
                first_error.get_or_insert(error);
            }
        }
    }
    for (stage, stop) in stall::scan(ctx, &watched, now).await? {
        match stall(ctx, &stage, stop, now).await {
            Ok(more) => follow.merge(more),
            Err(error) => {
                tracing::error!(stage = %stage.id, %error, "settling a stalled stage failed");
                first_error.get_or_insert(error);
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// A spawn whose task already settled (its event may predate the stage
/// run knowing its agent), or whose lead parked before it was bound.
pub(super) async fn check_outcome(
    ctx: &DaemonContext,
    stage: &StageRunId,
    task: &AetherTaskId,
) -> Result<FollowUp, ArchonError> {
    match ctx.backend.task_outcome(task).await {
        Ok(Some(outcome)) => {
            let settled = settle::settle_or_leave(ctx, stage, outcome).await;
            // Left to a settlement in flight, or failed on Aether: nothing says the stage ended.
            let unanswered = match &settled {
                Ok(left) => left.is_none(),
                Err(error) => park_check_retries(error),
            };
            leave_check_to_settlement(ctx, stage, unanswered).await;
            settled.map(Option::unwrap_or_default)
        }
        Ok(None) => check_parked(ctx, stage, task).await,
        Err(error) => {
            // The event pump's reconciliation covers this task on reconnect.
            tracing::warn!(%stage, %task, %error, "could not check a new stage task");
            check_parked_later(ctx, stage).await;
            Ok(FollowUp::default())
        }
    }
}

/// Remind the lead of a task with no result if it parked before its spawn was
/// bound. A check Aether did not answer is made again after a wait.
async fn check_parked(
    ctx: &DaemonContext,
    stage: &StageRunId,
    task: &AetherTaskId,
) -> Result<FollowUp, ArchonError> {
    match super::prose_turn::bound(ctx, stage).await {
        Err(error) if park_check_retries(&error) => {
            tracing::warn!(%stage, %task, %error, "could not check whether a new lead parked");
            check_parked_later(ctx, stage).await;
            Ok(FollowUp::default())
        }
        checked => {
            ctx.runs.lock().await.park_checks.remove(stage);
            checked
        }
    }
}

/// Whether a failed park check is made again: Aether may answer the next one, while
/// a failing store or a corrupt mark stops its caller as it does anywhere else.
fn park_check_retries(error: &ArchonError) -> bool {
    !error.is_store() && !matches!(error, ArchonError::Corrupt(_))
}

/// A task with its result is no parked lead: its check goes, as its settlement keeps its
/// own retry. One left `unanswered` with no retry recorded is read again instead.
async fn leave_check_to_settlement(ctx: &DaemonContext, stage: &StageRunId, unanswered: bool) {
    let mut table = ctx.runs.lock().await;
    if unanswered && !table.settle_retries.contains_key(stage) {
        let due = Instant::now() + PARK_CHECK_RETRY;
        table.park_checks.insert(stage.clone(), due);
        return;
    }
    table.park_checks.remove(stage);
}

/// Have the sweep check `stage`'s task and parked lead again after [`PARK_CHECK_RETRY`].
async fn check_parked_later(ctx: &DaemonContext, stage: &StageRunId) {
    let due = Instant::now() + PARK_CHECK_RETRY;
    ctx.runs.lock().await.park_checks.insert(stage.clone(), due);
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
/// `timed_out`.
pub(super) async fn time_out(
    ctx: &DaemonContext,
    id: &StageRunId,
) -> Result<FollowUp, ArchonError> {
    if expired_stage(ctx, id, archon_core::now()).await?.is_none() {
        return Ok(FollowUp::default());
    }
    if let Some(capped) = review::capped_on_failure(ctx, id).await? {
        return stop_review_loop(ctx, id, &capped.reason).await;
    }
    let Some(stage) = expired_stage(ctx, id, archon_core::now()).await? else {
        return Ok(FollowUp::default());
    };
    let reason = "stage deadline passed";
    match (&stage.aether_agent, &stage.aether_task) {
        (Some(agent), Some(task)) => {
            cancel_and_settle(ctx, id, agent, task, reason, StageOutcome::TimedOut).await
        }
        (Some(agent), None) => resume::stop(ctx, id, agent, reason, StageOutcome::TimedOut).await,
        (None, _) => Ok(FollowUp::default()),
    }
}

async fn expired_stage(
    ctx: &DaemonContext,
    id: &StageRunId,
    now: Timestamp,
) -> Result<Option<StageRun>, ArchonError> {
    let store = ctx.store.lock().await;
    let stage = store.stage_run(id)?;
    assert_eq!(&stage.id, id);
    if stage.state != StageState::Running {
        return Ok(None);
    }
    let deadline = stored_spawn(&store, &stage)?.and_then(|spawn| held::deadline_of(&spawn, now).0);
    Ok(expired(deadline, now).then_some(stage))
}

/// Fail a `running` stage whose agents the watchdog found stalled: an
/// infrastructure failure, which the stage's retry budget may re-spawn.
async fn stall(
    ctx: &DaemonContext,
    stage: &StageRun,
    stop: stall::Stop,
    scanned_at: Timestamp,
) -> Result<FollowUp, ArchonError> {
    let Some(confirmed) = stop.confirm(ctx, stage, scanned_at).await? else {
        return Ok(FollowUp::default());
    };
    stop_if(ctx, &stage.id, &stop.reason, Some(confirmed)).await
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
    stop_marked(ctx, id, reason).await
}

/// Cancel a `running` stage's agent and settle it failed with `reason`, or
/// with the escalation it is already marked with, which outlasts a stall.
/// Marked first so the cancel's own events cannot settle it as cancelled,
/// and under the run table, so a settle in flight sees the mark or the
/// stage is already settled.
pub(super) async fn stop_marked(
    ctx: &DaemonContext,
    id: &StageRunId,
    reason: &str,
) -> Result<FollowUp, ArchonError> {
    stop_if(ctx, id, reason, None).await
}

async fn stop_if(
    ctx: &DaemonContext,
    id: &StageRunId,
    reason: &str,
    confirmed: Option<stall::Confirmation>,
) -> Result<FollowUp, ArchonError> {
    assert!(!reason.trim().is_empty(), "a stop names its reason");
    let (stage, reason) = {
        let _table = ctx.runs.lock().await;
        let mut store = ctx.store.lock().await;
        let stage = store.stage_run(id)?;
        if stage.state != StageState::Running {
            return Ok(FollowUp::default());
        }
        let reason = stall::prevailing(&store, id, reason)?;
        if let Some(confirmed) = confirmed
            && stall::is_stall(&reason)
        {
            if stall::waits_on_answer_in(&store, &stage)? || !confirmed.still_quiet(ctx, &stage) {
                return Ok(FollowUp::default());
            }
            tracing::warn!(stage = %id, reason, "stage watchdog fired");
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_park_check_is_made_again_only_when_aether_did_not_answer() {
        let unanswered = [
            ArchonError::Aether("no answer".into()),
            ArchonError::Unavailable("aether away".into()),
            ArchonError::Protocol("garbled".into()),
        ];
        for error in unanswered {
            assert!(park_check_retries(&error), "asked again: {error}");
        }
        let ours = [
            ArchonError::Store("database is locked".into()),
            ArchonError::DiskFull("set kv".into()),
            ArchonError::Corrupt("kv prose_turn:x = \"y\"".into()),
        ];
        for error in ours {
            assert!(!park_check_retries(&error), "the caller's: {error}");
        }
    }
}
