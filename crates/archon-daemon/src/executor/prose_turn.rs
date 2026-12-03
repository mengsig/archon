//! A lead whose turn ends with its task still open, nothing it delegated still
//! running and no question out waits on an inbox nobody writes to. Archon
//! reminds it once; parked like that again, its stage is stopped with a reason.

use std::sync::Arc;

use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::DescendantState;
use archon_core::run::{StageRun, StageState};
use archon_queue::Store;
use tokio::sync::OwnedMutexGuard;

use super::{FollowUp, stall, sweep};
use crate::context::DaemonContext;

/// The kv prefix of a reminded stage's mark: the event sequence it was reminded at.
pub(super) const KEY_PREFIX: &str = "prose_turn:";

/// How a stopped stage's error starts, so a later reader can tell it apart.
const STOPPED: &str = "The lead ended its turn without its stage result, even after a reminder";

/// What the lead is told the first time it parks with its task open.
const REMINDER: &str = "Archon: your turn ended, but your task is still open and nothing \
     you delegated is running, so nobody will write to you. Finish the work, then complete \
     your task with the stage result your contract asks for (`submit_verdict` checks it \
     first). If you cannot, fail the task and say why. Ending another turn without the \
     result stops this stage.";

/// Whether `reason` is the stop of a lead that parked twice.
pub(super) fn is_stop(reason: &str) -> bool {
    reason.starts_with(STOPPED)
}

fn key(stage: &StageRunId) -> String {
    format!("{KEY_PREFIX}{stage}")
}

/// The event `stage`'s lead was reminded at, when it was.
fn mark(store: &Store, stage: &StageRunId) -> Result<Option<u64>, ArchonError> {
    let key = key(stage);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(None);
    };
    let at = raw
        .parse::<u64>()
        .map_err(|error| ArchonError::Corrupt(format!("kv {key} = {raw:?}: {error}")))?;
    Ok(Some(at))
}

/// Wait to look at `stage`'s lead alone. Its park event and a late bind both look,
/// and one that reminds holds this from its checks until its event is recorded.
async fn look_alone(ctx: &DaemonContext, stage: &StageRunId) -> OwnedMutexGuard<()> {
    let lock = {
        let mut table = ctx.runs.lock().await;
        let held = table
            .park_looks
            .get(stage)
            .and_then(std::sync::Weak::upgrade);
        held.unwrap_or_else(|| {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            table
                .park_looks
                .insert(stage.clone(), Arc::downgrade(&lock));
            lock
        })
    };
    lock.lock_owned().await
}

/// `agent`'s turn left it waiting on its inbox alone, as event `seq` says: a lead
/// parked with its task open is reminded once and stopped the next time.
pub(super) async fn idle(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    seq: u64,
) -> Result<FollowUp, ArchonError> {
    // Most waits are of agents that lead no running stage: those end here.
    let Some((seen, _)) = led(ctx, agent).await? else {
        return Ok(FollowUp::default());
    };
    let (stage, reminded_at) = {
        let alone = look_alone(ctx, &seen.id).await;
        // A lead that passed to another stage meanwhile is that stage's bind to check.
        let Some(stage) = parked(ctx, agent).await?.filter(|s| s.id == seen.id) else {
            return Ok(FollowUp::default());
        };
        assert_eq!(stage.aether_agent.as_ref(), Some(agent), "the stage's lead");
        let reminded = mark(&*ctx.store.lock().await, &stage.id)?;
        let Some(at) = reminded else {
            return remind(ctx, &stage, agent, seq, &alone).await;
        };
        (stage, at)
    };
    // The reminder's own event, read again, is no second park.
    if seq <= reminded_at || !still_parked(ctx, agent).await? {
        return Ok(FollowUp::default());
    }
    let reason = format!(
        "{STOPPED}: it was reminded once that its task is open, and parked again with \
         nothing it delegated running. Its committed work stands for the next attempt."
    );
    tracing::warn!(stage = %stage.id, %agent, seq, reminded_at, "lead parked twice with its task open; stopping it");
    sweep::stop_marked(ctx, &stage.id, &reason).await
}

/// `stage`'s new lead, just bound to it, may have parked before its spawn was:
/// that event found no stage, so a lead parked now is reminded once.
pub(super) async fn bound(
    ctx: &DaemonContext,
    stage: &StageRunId,
) -> Result<FollowUp, ArchonError> {
    let alone = look_alone(ctx, stage).await;
    let Some(agent) = ctx.store.lock().await.stage_run(stage)?.aether_agent else {
        return Ok(FollowUp::default());
    };
    let Some(parked) = parked(ctx, &agent).await? else {
        return Ok(FollowUp::default());
    };
    assert_eq!(parked.id, *stage, "one running stage per lead");
    assert!(
        parked.aether_task.is_some(),
        "a parked lead has its own task"
    );
    let reminded = mark(&*ctx.store.lock().await, stage)?;
    if reminded.is_some() {
        // Its event was read after all: that reminder, or the stop after it, stands.
        return Ok(FollowUp::default());
    }
    let Some(seq) = ctx.backend.event_watermark().await? else {
        // A backend with no event log sent no event to lose.
        return Ok(FollowUp::default());
    };
    // Any event of this park is at or before the log's head, so none counts twice.
    remind(ctx, &parked, &agent, seq, &alone).await
}

/// Remind the lead, then record `seq` as the event that did so. The caller looks
/// `alone` and found no mark, so this is the stage's one reminder.
async fn remind(
    ctx: &DaemonContext,
    stage: &StageRun,
    agent: &AetherAgentId,
    seq: u64,
    _alone: &OwnedMutexGuard<()>,
) -> Result<FollowUp, ArchonError> {
    assert_eq!(
        stage.state,
        StageState::Running,
        "only a running lead is reminded"
    );
    let note_key = format!("archon:prose-turn:{}", stage.id);
    ctx.backend.send_note(agent, REMINDER, &note_key).await?;
    tracing::info!(stage = %stage.id, %agent, seq, "lead parked with its task open; reminded it once");
    let mut store = ctx.store.lock().await;
    let earlier = mark(&store, &stage.id)?;
    assert_eq!(earlier, None, "a stage's one reminder is recorded once");
    store.kv_set(&key(&stage.id), &seq.to_string())?;
    Ok(FollowUp::default())
}

/// Whether Aether still shows `agent` parked. A result that reached its inbox since its
/// turn ended has its tree running or the lead ready: only a lead seen waiting is stopped.
async fn still_parked(ctx: &DaemonContext, agent: &AetherAgentId) -> Result<bool, ArchonError> {
    let Some(pulse) = ctx.backend.pulse(agent).await? else {
        // Aether no longer knows it: the stall watchdog settles that stage.
        return Ok(false);
    };
    if pulse.running || pulse.held {
        tracing::debug!(%agent, running = pulse.running, held = pulse.held, "lead's tree is not at rest; no stop");
        return Ok(false);
    }
    // A tree at rest also holds a lead a message just made ready: its wait is read last.
    let waits = ctx.backend.waits_on_inbox(agent).await?;
    tracing::debug!(%agent, ?waits, "lead's tree is at rest; its own wait decides the stop");
    Ok(waits == Some(true))
}

/// The running stage `agent` leads, when it is parked: its task is open, nothing
/// it delegated runs, and no question or gate holds it.
async fn parked(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
) -> Result<Option<StageRun>, ArchonError> {
    let Some((stage, task)) = led(ctx, agent).await? else {
        return Ok(None);
    };
    // The event may be old: only what Aether shows now says the lead still waits.
    if ctx.backend.waits_on_inbox(agent).await? != Some(true) {
        return Ok(None);
    }
    if ctx.backend.task_outcome(&task).await?.is_some() {
        return Ok(None);
    }
    let beneath = ctx.backend.descendants(agent).await?;
    if beneath.iter().any(|d| d.state == DescendantState::Live) {
        return Ok(None);
    }
    if stall::waits_on_answer(ctx, &stage).await? {
        return Ok(None);
    }
    assert!(!stage.state.is_terminal(), "a parked lead still runs");
    Ok(Some(stage))
}

/// The running stage `agent` leads and the task it leads it with. A resumed lead
/// has no task of its own: its turn end settles it instead.
async fn led(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
) -> Result<Option<(StageRun, AetherTaskId)>, ArchonError> {
    let stage = ctx.store.lock().await.stage_run_by_agent(agent)?;
    Ok(stage
        .filter(|s| s.state == StageState::Running)
        .and_then(|s| s.aether_task.clone().map(|task| (s, task))))
}
