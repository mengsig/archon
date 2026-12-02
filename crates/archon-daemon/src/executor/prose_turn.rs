//! A lead whose turn ends with its task still open, nothing it delegated still
//! running and no question out waits on an inbox nobody writes to. Archon
//! reminds it once; parked like that again, its stage is stopped with a reason.

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::DescendantState;
use archon_core::run::{StageRun, StageState};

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

/// `agent`'s turn left it waiting on its inbox alone, as event `seq` says: a lead
/// parked with its task open is reminded once and stopped the next time.
pub(super) async fn idle(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    seq: u64,
) -> Result<FollowUp, ArchonError> {
    let Some(stage) = parked(ctx, agent).await? else {
        return Ok(FollowUp::default());
    };
    assert_eq!(stage.aether_agent.as_ref(), Some(agent), "the stage's lead");
    let key = key(&stage.id);
    let reminded = ctx.store.lock().await.kv_get(&key)?;
    let reminded_at = match reminded.as_deref().map(str::parse::<u64>) {
        None => return remind(ctx, &stage, agent, seq).await,
        Some(Ok(at)) => at,
        Some(Err(error)) => {
            return Err(ArchonError::Corrupt(format!(
                "kv {key} = {reminded:?}: {error}"
            )));
        }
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
    if ctx.store.lock().await.kv_get(&key(stage))?.is_some() {
        // Its event was read after all: that reminder, or the stop after it, stands.
        return Ok(FollowUp::default());
    }
    let Some(seq) = ctx.backend.event_watermark().await? else {
        // A backend with no event log sent no event to lose.
        return Ok(FollowUp::default());
    };
    // Any event of this park is at or before the log's head, so none counts twice.
    remind(ctx, &parked, &agent, seq).await
}

/// Remind the lead once, then record the event that did so.
async fn remind(
    ctx: &DaemonContext,
    stage: &StageRun,
    agent: &AetherAgentId,
    seq: u64,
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
    // A reminder recorded meanwhile keeps its own event, so a later park still stops the lead.
    if store.kv_get(&key(&stage.id))?.is_none() {
        store.kv_set(&key(&stage.id), &seq.to_string())?;
    }
    assert!(
        store.kv_get(&key(&stage.id))?.is_some(),
        "the reminder is recorded"
    );
    Ok(FollowUp::default())
}

/// Whether Aether still shows `agent`'s tree at rest: a result that reached its inbox
/// since its turn ended has it running again, so only then is the stop sure.
async fn still_parked(ctx: &DaemonContext, agent: &AetherAgentId) -> Result<bool, ArchonError> {
    let Some(pulse) = ctx.backend.pulse(agent).await? else {
        // Aether no longer knows it: the stall watchdog settles that stage.
        return Ok(false);
    };
    if pulse.running || pulse.held {
        tracing::debug!(%agent, running = pulse.running, held = pulse.held, "lead's tree is not at rest; no stop");
        return Ok(false);
    }
    Ok(true)
}

/// The running stage `agent` leads, when it is parked: its task is open, nothing
/// it delegated runs, and no question or gate holds it.
async fn parked(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
) -> Result<Option<StageRun>, ArchonError> {
    let stage = ctx.store.lock().await.stage_run_by_agent(agent)?;
    // A resumed lead has no task of its own: its turn end settles it instead.
    let Some((stage, task)) = stage
        .filter(|s| s.state == StageState::Running)
        .and_then(|s| s.aether_task.clone().map(|task| (s, task)))
    else {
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
