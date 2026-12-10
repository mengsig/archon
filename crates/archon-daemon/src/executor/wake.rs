//! `resume_agent`: wake a live stage's agent with a message (Aether 1.5.4).
//!
//! # Design: the hold and wake state machine
//!
//! A stage run `S` on Aether task `T` moves through these states, each kept
//! in the store so a restart resumes where it stopped:
//!
//! ```text
//! Running(T) --T ended in text, owing--> Held(T)            text_end:{S}
//! Held(T) --fail_stage / window ran out--> Failing(T)       text_end:{S}.failing
//! Failing(T) --settled--> failed                            (hold dropped)
//! Held(T) | Running(T) --resume_agent--> Waking(T, n)       wake:{S}
//! Waking --Aether woke it on T2--> Running(T2)              one transaction
//! Waking --Aether refused--> Held(T) with a new window | Running(T)
//! Waking --no answer--> Waking (the sweep asks again under the same key)
//! ```
//!
//! The wake's intent is written before Aether is asked, with its Aether key
//! `archon:resume:{S}:{T}:{n}`, `n` the stage's decision count. Every retry,
//! after a lost answer or a restart, reads that stored intent and never
//! rebuilds it from the stage's current task, so Aether applies one wake at
//! most once and never to a later task: a replay returns the first task.
//! Applying it moves the stage from `T` to `T2`, drops the hold and the
//! intent and records `reopened:{S}` in one transaction. While an intent is
//! pending the hold never times out and `fail_stage` is refused, as Aether
//! may have woken the agent already. An end Aether reports from before the
//! intent's time is the old task's and never settles the reopened one.
//!
//! The store lock is never held across an Aether call or another lock. The
//! stage's turn lock ([`super::turn_lock`]) orders a wake against the
//! settlement of the stage's tasks; it is taken before the store lock.
//! Aether's agent state decides: `running` is refused, an ended agent held
//! on a text-only end is reopened on a new task, and a kept agent between
//! turns (`ready`, `waiting`) is sent the message as a keyed note on its own
//! task. Past Aether's resume window a reopened agent has lost its engine
//! session: the resume is a restart from its checkpoint, and says so.

use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::notify::NotificationKind;
use archon_core::ports::{AgentTurn, AgentTurnState};
use archon_core::protocol::{AgentResumed, ResumedHow};
use archon_core::run::{StageRun, StageState};
use archon_queue::Store;
use serde::{Deserialize, Serialize};

use super::{FollowUp, held, sweep, text_end};
use crate::context::DaemonContext;

/// Most characters a resume message may carry.
pub(crate) const MAX_MESSAGE_CHARS: usize = 8_000;
const INTENT_PREFIX: &str = "wake:";
const DECISIONS_PREFIX: &str = "wake_decisions:";
const REOPENED_PREFIX: &str = "reopened:";

/// How a wake reaches its agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    /// Aether's keyed `wake` with the message: a new task.
    Reopen,
    /// A keyed note to a kept agent between turns, on its own task.
    Message,
}

/// A wake decided and stored before Aether is asked, under [`intent_key`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Intent {
    pub agent: AetherAgentId,
    /// The task the stage was on when the wake was decided.
    pub from: AetherTaskId,
    /// The stage's decision count, part of `key`.
    pub decision: u32,
    /// Aether's idempotency key: every retry sends exactly this.
    pub key: String,
    pub message: String,
    pub mode: Mode,
    /// Whether the agent held an engine session before the wake.
    pub session: bool,
    pub at: Timestamp,
}

/// When a stage was moved to the task a wake opened, under [`reopened_key`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Reopened {
    pub task: AetherTaskId,
    /// The intent's time: an agent end reported before it is the old task's.
    pub since: Timestamp,
}

fn intent_key(stage: &StageRunId) -> String {
    format!("{INTENT_PREFIX}{stage}")
}

fn decisions_key(stage: &StageRunId) -> String {
    format!("{DECISIONS_PREFIX}{stage}")
}

fn reopened_key(stage: &StageRunId) -> String {
    format!("{REOPENED_PREFIX}{stage}")
}

/// The wake of `stage` stored but not yet applied, if any.
pub(crate) fn pending(store: &Store, stage: &StageRunId) -> Result<Option<Intent>, ArchonError> {
    let Some(raw) = store.kv_get(&intent_key(stage))? else {
        return Ok(None);
    };
    let intent: Intent = serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("wake intent of {stage}: {e}")))?;
    assert!(!intent.message.is_empty(), "a wake says something");
    assert!(
        intent.key.contains(intent.from.as_str()),
        "a wake's key names the task it was decided on"
    );
    Ok(Some(intent))
}

/// When `stage` was last moved to a task a wake opened, if ever.
pub(crate) fn reopened(store: &Store, stage: &StageRunId) -> Result<Option<Reopened>, ArchonError> {
    let Some(raw) = store.kv_get(&reopened_key(stage))? else {
        return Ok(None);
    };
    serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("reopened record of {stage}: {e}")))
        .map(Some)
}

/// Whether an end of `stage`'s agent that Aether reports at `at`, naming
/// `task`, belongs to a task the stage left for a wake.
pub(crate) fn ended_before_reopen(
    store: &Store,
    stage: &StageRun,
    task: Option<&AetherTaskId>,
    at: Timestamp,
) -> Result<bool, ArchonError> {
    let Some(reopened) = reopened(store, &stage.id)? else {
        return Ok(false);
    };
    if stage.aether_task.as_ref() != Some(&reopened.task) {
        // Moved on again since: only the latest wake's record is kept.
        return Ok(task.is_some_and(|task| Some(task) != stage.aether_task.as_ref()));
    }
    let other_task = task.is_some_and(|task| *task != reopened.task);
    Ok(other_task || at < reopened.since)
}

/// What one attempt to apply a stored wake came to.
enum Driven {
    /// Aether woke the agent and the stage follows it.
    Applied(Box<(AgentResumed, FollowUp)>),
    /// Aether gave no answer: the intent stays for the sweep.
    Pending(ArchonError),
    /// Aether refused: the intent is gone and the decision open again.
    Refused(ArchonError),
}

/// Wake `agent`, the lead of a running stage, with `message`.
pub(crate) async fn resume_agent(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    message: &str,
) -> Result<AgentResumed, ArchonError> {
    let message = checked_message(message)?;
    let Some(led) = ctx.store.lock().await.stage_run_by_agent(agent)? else {
        return Err(ArchonError::Invalid(format!(
            "agent {agent} leads no stage; resume_agent wakes a stage agent"
        )));
    };
    let turn = super::turn_lock(ctx, &led.id).await;
    let intent = decide(ctx, &led.id, agent, message).await?;
    let driven = drive(ctx, &led.id, &intent).await?;
    drop(turn);
    match driven {
        Driven::Applied(applied) => {
            let (resumed, follow) = *applied;
            Box::pin(super::run_follow_up(ctx, follow)).await?;
            announce(ctx, &led, &resumed).await?;
            Ok(resumed)
        }
        Driven::Pending(error) => Err(ArchonError::Unavailable(format!(
            "Aether gave no answer to the resume of {agent} ({error}); archond keeps it and \
             asks again under the same key"
        ))),
        Driven::Refused(error) => Err(error),
    }
}

/// The wake to apply for `stage`: the stored one when the same message is
/// asked again, else a new one, stored before it is returned.
async fn decide(
    ctx: &DaemonContext,
    stage: &StageRunId,
    agent: &AetherAgentId,
    message: &str,
) -> Result<Intent, ArchonError> {
    let (led, hold) = {
        let store = ctx.store.lock().await;
        if let Some(intent) = pending(&store, stage)? {
            return match intent.message == message {
                true => Ok(intent),
                false => Err(ArchonError::Invalid(format!(
                    "agent {agent} is being resumed with another message since {}; archond \
                     applies that one first",
                    intent.at.format("%H:%M:%S UTC")
                ))),
            };
        }
        resumable(&store, stage, agent)?
    };
    let from = led
        .aether_task
        .clone()
        .expect("a resumable stage has a task");
    let state = ctx.backend.agent_turn(agent).await?;
    let mode = mode_for(agent, &from, hold.as_ref(), state)?;
    let mut store = ctx.store.lock().await;
    let (now, again) = resumable(&store, stage, agent)?;
    if now.aether_task.as_ref() != Some(&from) || again.map(|h| h.task) != hold.map(|h| h.task) {
        return Err(ArchonError::Invalid(format!(
            "stage {} of agent {agent} moved on while its resume was decided; ask again",
            now.stage_id
        )));
    }
    store_intent(
        &mut store,
        stage,
        agent,
        (from, mode, state.session),
        message,
    )
}

/// Write the intent of a new wake, numbered after the stage's earlier ones.
fn store_intent(
    store: &mut Store,
    stage: &StageRunId,
    agent: &AetherAgentId,
    (from, mode, session): (AetherTaskId, Mode, bool),
    message: &str,
) -> Result<Intent, ArchonError> {
    assert!(pending(store, stage)?.is_none(), "one wake at a time");
    let decided = store.kv_get(&decisions_key(stage))?;
    let earlier: u32 = match decided {
        None => 0,
        Some(raw) => raw
            .parse()
            .map_err(|e| ArchonError::Corrupt(format!("wake count of {stage}: {raw:?}: {e}")))?,
    };
    let decision = earlier + 1;
    let intent = Intent {
        agent: agent.clone(),
        key: format!("archon:resume:{stage}:{from}:{decision}"),
        from,
        decision,
        message: message.to_owned(),
        mode,
        session,
        at: archon_core::now(),
    };
    let raw = serde_json::to_string(&intent)?;
    let count = decision.to_string();
    let (intent_at, count_at) = (intent_key(stage), decisions_key(stage));
    let set = [
        (intent_at.as_str(), raw.as_str()),
        (count_at.as_str(), count.as_str()),
    ];
    store.kv_update(&set, &[])?;
    Ok(intent)
}

/// How a wake reaches `agent` in `state`, held on `hold` or not.
fn mode_for(
    agent: &AetherAgentId,
    task: &AetherTaskId,
    hold: Option<&text_end::Hold>,
    state: AgentTurnState,
) -> Result<Mode, ArchonError> {
    assert!(
        hold.is_none_or(|hold| hold.task == *task),
        "a stage's hold is of its current task"
    );
    match state.turn {
        AgentTurn::Running => Err(ArchonError::Invalid(format!(
            "agent {agent} is still in its turn on task {task}; resume_agent wakes an agent \
             that ended it"
        ))),
        AgentTurn::Gone => Err(ArchonError::Invalid(format!(
            "agent {agent} was cancelled in Aether and cannot go on; retry_item starts its \
             item again"
        ))),
        AgentTurn::Ended if hold.is_some() => Ok(Mode::Reopen),
        AgentTurn::Ended => Err(ArchonError::Invalid(format!(
            "agent {agent} ended task {task} and its stage settles on that end; resume_agent \
             wakes an agent held on a text-only end, or a kept agent between turns"
        ))),
        AgentTurn::Idle => Ok(Mode::Message),
    }
}

/// Ask Aether for `intent` under its key and apply its answer. The caller
/// holds `stage`'s turn lock, and no store lock.
async fn drive(
    ctx: &DaemonContext,
    stage: &StageRunId,
    intent: &Intent,
) -> Result<Driven, ArchonError> {
    let led = ctx.store.lock().await.stage_run(stage)?;
    assert_eq!(
        led.aether_agent.as_ref(),
        Some(&intent.agent),
        "a wake is of its stage's agent"
    );
    let answer = match intent.mode {
        Mode::Reopen => {
            // Aether refuses to wake an agent past its deadline, which a hold let pass.
            let moved = held::move_deadline(ctx, &led, &intent.agent, archon_core::now()).await;
            if let Err(error) = moved {
                tracing::warn!(%stage, %error, "resumed stage's deadline not moved");
            }
            let reopened = (ctx.backend)
                .reopen(&intent.agent, &intent.message, &intent.key)
                .await;
            reopened.map(|woken| (woken.task, Some(woken.session)))
        }
        Mode::Message => (ctx.backend)
            .send_note(&intent.agent, &intent.message, &intent.key)
            .await
            .map(|()| (intent.from.clone(), None)),
    };
    match answer {
        Err(error) if error.is_store() => Err(error),
        Err(error) if sweep::is_passing(&error) => Ok(Driven::Pending(error)),
        Err(error) => {
            forget(ctx, stage, intent).await?;
            Ok(Driven::Refused(error))
        }
        Ok((task, session)) => apply(ctx, &led, intent, task, session).await,
    }
}

/// Drop `intent`, refused by Aether, and open the hold's decision again.
async fn forget(
    ctx: &DaemonContext,
    stage: &StageRunId,
    intent: &Intent,
) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    let stored = pending(&store, stage)?;
    assert_eq!(stored.as_ref(), Some(intent), "the intent driven is stored");
    store.kv_delete(&intent_key(stage))?;
    text_end::reopen_window(&mut store, stage)?;
    Ok(())
}

/// Move the stage to `task`, the agent's task after the wake, dropping the
/// intent and the hold in the same write; then settle the new task if it
/// already ended.
async fn apply(
    ctx: &DaemonContext,
    led: &StageRun,
    intent: &Intent,
    task: AetherTaskId,
    session: Option<bool>,
) -> Result<Driven, ArchonError> {
    let how = match (intent.mode, session) {
        (Mode::Message, _) => ResumedHow::Messaged,
        (Mode::Reopen, Some(false)) if intent.session => ResumedHow::FromCheckpoint,
        (Mode::Reopen, _) => ResumedHow::InSession,
    };
    let item = {
        let mut store = ctx.store.lock().await;
        let item = store.run(&led.run)?.item;
        let (intent_at, hold_at) = (intent_key(&led.id), text_end::key(&led.id));
        let delete = [intent_at.as_str(), hold_at.as_str()];
        match intent.mode {
            Mode::Reopen => move_stage(&mut store, led, intent, &task, &delete)?,
            Mode::Message => store.kv_update(&[], &delete)?,
        }
        item
    };
    assert!(
        intent.mode == Mode::Message || task != intent.from,
        "a reopen moves the stage to a new task"
    );
    let follow = match intent.mode {
        Mode::Reopen => Box::pin(sweep::check_outcome_in_turn(ctx, &led.id, &task)).await?,
        Mode::Message => FollowUp::default(),
    };
    let resumed = AgentResumed {
        agent: intent.agent.clone(),
        item,
        stage: led.stage_id.clone(),
        task,
        how,
    };
    Ok(Driven::Applied(Box::new((resumed, follow))))
}

/// Move `led` from the intent's task to `task` in one transaction, deleting
/// `delete` and recording when the stage was reopened.
fn move_stage(
    store: &mut Store,
    led: &StageRun,
    intent: &Intent,
    task: &AetherTaskId,
    delete: &[&str],
) -> Result<(), ArchonError> {
    let intent_at = intent_key(&led.id);
    assert!(
        delete.contains(&intent_at.as_str()),
        "a move drops its intent"
    );
    if *task == intent.from {
        store.kv_delete(&intent_at)?;
        return Err(ArchonError::Protocol(format!(
            "Aether reopened {} on its ended task {task}",
            intent.agent
        )));
    }
    let since = Reopened {
        task: task.clone(),
        since: intent.at,
    };
    let raw = serde_json::to_string(&since)?;
    let key = reopened_key(&led.id);
    let set = [(key.as_str(), raw.as_str())];
    let moved = store.reopen_stage_task(&led.id, (&intent.from, task.clone()), &set, delete);
    match moved {
        Err(error) if !error.is_store() => {
            // The stage ended or moved while Aether woke its agent: its run stops the agent.
            store.kv_delete(&intent_at)?;
            Err(error)
        }
        moved => moved.map(drop),
    }
}

/// Tell the feed what a resume did.
async fn announce(
    ctx: &DaemonContext,
    stage: &StageRun,
    resumed: &AgentResumed,
) -> Result<(), ArchonError> {
    let text = resumed.describe();
    let (item, run) = (Some(&resumed.item), Some(&stage.run));
    super::notify(ctx, NotificationKind::Progress, &text, item, run).await
}

/// `message` trimmed, when it says something and fits.
fn checked_message(message: &str) -> Result<&str, ArchonError> {
    let message = message.trim();
    if message.is_empty() {
        return Err(ArchonError::Invalid(
            "say in the message what the agent should do next".into(),
        ));
    }
    if message.chars().count() > MAX_MESSAGE_CHARS {
        return Err(ArchonError::Invalid(format!(
            "a resume message has at most {MAX_MESSAGE_CHARS} characters"
        )));
    }
    Ok(message)
}

/// Running stage `id` of `agent`, if a resume may wake it, with its hold.
fn resumable(
    store: &Store,
    id: &StageRunId,
    agent: &AetherAgentId,
) -> Result<(StageRun, Option<text_end::Hold>), ArchonError> {
    let stage = store.stage_run(id)?;
    if stage.aether_agent.as_ref() != Some(agent) {
        return Err(ArchonError::Invalid(format!(
            "agent {agent} no longer leads stage {}",
            stage.stage_id
        )));
    }
    if stage.state != StageState::Running {
        return Err(ArchonError::Invalid(format!(
            "stage {} of agent {agent} is not running; retry_item starts an ended item again",
            stage.stage_id
        )));
    }
    let Some(task) = &stage.aether_task else {
        return Err(ArchonError::Invalid(format!(
            "stage {} of agent {agent} has no Aether task yet; resume_agent wakes an agent \
             that ended a turn",
            stage.stage_id
        )));
    };
    let hold = text_end::held(store, id)?.filter(|hold| hold.task == *task);
    if hold.as_ref().is_some_and(|hold| hold.failing.is_some()) {
        return Err(ArchonError::Invalid(format!(
            "stage {} of agent {agent} is being failed",
            stage.stage_id
        )));
    }
    Ok((stage, hold))
}

/// Ask Aether again for every stored wake whose answer was lost or never
/// asked for (a restart), and forget those of stages that ended.
pub(super) async fn sweep(ctx: &DaemonContext) -> Result<FollowUp, ArchonError> {
    let mut follow = FollowUp::default();
    for id in stale_or_pending(ctx).await? {
        let turn = super::turn_lock(ctx, &id).await;
        let intent = {
            let mut store = ctx.store.lock().await;
            let Some(intent) = pending(&store, &id)? else {
                continue;
            };
            let stage = store.stage_run(&id)?;
            if stage.state.is_terminal() || stage.aether_task.as_ref() != Some(&intent.from) {
                tracing::info!(stage = %id, key = %intent.key, "the stage of a pending wake moved on; dropped");
                store.kv_delete(&intent_key(&id))?;
                continue;
            }
            intent
        };
        let driven = drive(ctx, &id, &intent).await;
        drop(turn);
        follow.merge(report(ctx, &id, &intent, driven).await?);
    }
    Ok(follow)
}

/// What the sweep's retry of `intent` came to, told to the feed.
async fn report(
    ctx: &DaemonContext,
    id: &StageRunId,
    intent: &Intent,
    driven: Result<Driven, ArchonError>,
) -> Result<FollowUp, ArchonError> {
    let stage = ctx.store.lock().await.stage_run(id)?;
    match driven {
        Ok(Driven::Applied(applied)) => {
            let (resumed, follow) = *applied;
            announce(ctx, &stage, &resumed).await?;
            Ok(follow)
        }
        Ok(Driven::Pending(error)) => {
            tracing::info!(stage = %id, key = %intent.key, %error, "resume still unanswered; asked again next sweep");
            Ok(FollowUp::default())
        }
        Ok(Driven::Refused(error)) => {
            let text = format!(
                "Aether refused the resume of agent {} ({error}); stage {} waits for a new \
                 resume_agent or fail_stage decision.",
                intent.agent, stage.stage_id
            );
            let item = ctx.store.lock().await.run(&stage.run)?.item;
            let (item, run) = (Some(&item), Some(&stage.run));
            super::notify(ctx, NotificationKind::Decision, &text, item, run).await?;
            Ok(FollowUp::default())
        }
        Err(error) if error.is_store() => Err(error),
        Err(error) => {
            tracing::warn!(stage = %id, key = %intent.key, %error, "a pending resume could not be applied");
            Ok(FollowUp::default())
        }
    }
}

/// The stages with a stored wake; the records of ended stages are pruned.
async fn stale_or_pending(ctx: &DaemonContext) -> Result<Vec<StageRunId>, ArchonError> {
    let mut store = ctx.store.lock().await;
    let mut pending_ids = Vec::new();
    for prefix in [INTENT_PREFIX, DECISIONS_PREFIX, REOPENED_PREFIX] {
        for (raw_key, _) in store.kv_prefix(prefix)? {
            let raw_id = raw_key
                .strip_prefix(prefix)
                .expect("kv_prefix keeps the prefix");
            let id = StageRunId::parse(raw_id)
                .map_err(|e| ArchonError::Corrupt(format!("wake key {raw_key}: {e}")))?;
            if prefix == INTENT_PREFIX {
                pending_ids.push(id);
                continue;
            }
            let ended = match store.stage_run(&id) {
                Ok(stage) => stage.state.is_terminal(),
                Err(ArchonError::NotFound(_)) => true,
                Err(error) => return Err(error),
            };
            if ended && pending(&store, &id)?.is_none() {
                store.kv_delete(&raw_key)?;
            }
        }
    }
    Ok(pending_ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent() -> AetherAgentId {
        AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap()
    }

    fn task() -> AetherTaskId {
        AetherTaskId::parse("tsk_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap()
    }

    #[test]
    fn only_an_agent_between_turns_or_held_and_ended_is_woken() {
        let at = |turn| AgentTurnState {
            turn,
            session: true,
        };
        let hold = text_end::Hold {
            task: task(),
            agent: agent(),
            item: archon_core::id::QueueItemId::new(),
            run: archon_core::id::PipelineRunId::new(),
            stage: "implement".into(),
            owed: vec!["a ship record".into()],
            at: archon_core::now(),
            decide_by: archon_core::now() + chrono::Duration::minutes(1),
            failing: None,
        };
        let (a, t) = (agent(), task());
        let running = mode_for(&a, &t, Some(&hold), at(AgentTurn::Running));
        assert!(
            running
                .unwrap_err()
                .to_string()
                .contains("still in its turn")
        );
        assert!(mode_for(&a, &t, None, at(AgentTurn::Gone)).is_err());
        assert_eq!(
            mode_for(&a, &t, Some(&hold), at(AgentTurn::Ended)).unwrap(),
            Mode::Reopen
        );
        let unheld = mode_for(&a, &t, None, at(AgentTurn::Ended)).unwrap_err();
        assert!(
            unheld.to_string().contains("settles on that end"),
            "{unheld}"
        );
        assert_eq!(
            mode_for(&a, &t, None, at(AgentTurn::Idle)).unwrap(),
            Mode::Message
        );
    }

    #[test]
    fn a_resume_message_is_trimmed_and_bounded() {
        assert_eq!(
            checked_message("  hand in the record \n").unwrap(),
            "hand in the record"
        );
        assert!(checked_message("   ").is_err());
        let long = "x".repeat(MAX_MESSAGE_CHARS + 1);
        assert!(checked_message(&long).is_err());
    }
}
