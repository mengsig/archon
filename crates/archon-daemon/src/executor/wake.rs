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
//! Waking --no answer for the retry window, or one unreadable--> as refused
//! Waking --stage or run ended--> dropped; a reopened agent is stopped
//! ```
//!
//! The wake's intent is written before Aether is asked, with its Aether key
//! `archon:resume:{S}:{T}:{n}`, `n` the stage's decision count. Every retry,
//! after a lost answer or a restart, reads that stored intent and never
//! rebuilds it from the stage's current task, so Aether applies one wake at
//! most once and never to a later task: a replay returns the first task.
//! Applying it moves the stage from `T` to `T2`, drops the hold and the
//! intent and records `reopened:{S}` in one transaction; the sweep reads
//! `T2`'s outcome until one read succeeds. A decision is bound to the task
//! its caller saw: one that waited out another resume applies to nothing.
//! While an intent is pending, or the stage is held, no event, timeout or
//! watchdog settles the stage and `fail_stage` waits: only the decision does,
//! as Aether may have woken the agent already. An end naming the old task
//! never settles the reopened one; an end naming no task does only once
//! Aether shows the agent ended.
//!
//! The store lock is never held across an Aether call or another lock. The
//! stage's turn lock ([`super::turn_lock`]) orders a wake against the
//! settlement of the stage's tasks; it is taken before the store lock.
//! Aether's agent state decides: `running` is refused, an ended agent held
//! on a text-only end is reopened on a new task, and a kept agent between
//! turns (`ready`, `waiting`) is sent the message as a keyed note on its own
//! task, the task Aether holds it on when a kept agent's attempt recorded
//! none. A reopened agent with no engine session after the wake (past
//! Aether's resume window) restarts from its checkpoint, and says so.

use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::id::{QueueItemId, StageRunId};
use archon_core::notify::NotificationKind;
use archon_core::ports::{AgentTurn, AgentTurnState};
use archon_core::protocol::{AgentResumed, ResumedHow};
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_queue::Store;
use serde::{Deserialize, Serialize};

use super::resume::Kept;
use super::{FollowUp, held, settle, text_end};
use crate::context::DaemonContext;

/// Most characters a resume message may carry.
pub(crate) const MAX_MESSAGE_CHARS: usize = 8_000;
/// A wake Aether gives no answer to is asked again at least this often,
/// and for [`UNANSWERED_MINUTES`]; then it is given up as refused.
const MIN_UNANSWERED_TRIES: u32 = 3;
const UNANSWERED_MINUTES: i64 = text_end::DECISION_WINDOW_MINUTES;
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
    /// The task the agent was on when the wake was decided; `None` for a
    /// kept agent Aether holds on no task.
    pub from: Option<AetherTaskId>,
    /// The stage recorded no task: a kept agent handed over, on `from`.
    #[serde(default)]
    pub taskless: bool,
    /// The stage's decision count, part of `key`.
    pub decision: u32,
    /// Aether's idempotency key: every retry sends exactly this.
    pub key: String,
    pub message: String,
    pub mode: Mode,
    pub at: Timestamp,
    /// When a pause last let this wake go, restarting its retry window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_since: Option<Timestamp>,
    /// How often Aether gave this wake no answer.
    #[serde(default)]
    pub unanswered: u32,
}

/// The key segment of a wake decided on no task.
const NO_TASK: &str = "kept";

impl Intent {
    /// The task the stage recorded when the wake was decided.
    fn stage_task(&self) -> Option<&AetherTaskId> {
        assert!(
            self.taskless || self.from.is_some(),
            "a stage's task is the wake's"
        );
        if self.taskless {
            None
        } else {
            self.from.as_ref()
        }
    }

    /// The key segment naming the task the wake was decided on.
    fn task_segment(&self) -> &str {
        self.from.as_ref().map_or(NO_TASK, AetherTaskId::as_str)
    }
}

/// The task a wake moved a stage to, under [`reopened_key`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Reopened {
    pub task: AetherTaskId,
    /// Whether its outcome was read once since: until then the sweep reads it.
    #[serde(default)]
    pub checked: bool,
    /// [`text_end::end_print`] of the held end a note on this same task
    /// answered: read again, it is a replay, never a new end.
    #[serde(default)]
    pub replayed: Option<String>,
    /// An end naming no task came while this task showed no outcome: the
    /// sweep reads it until it settles or Aether shows the agent going on.
    #[serde(default)]
    pub ended: bool,
}

impl Reopened {
    /// Whether `outcome`, read from this task, is the held end a note answered.
    fn replays(&self, outcome: &StageOutcome) -> bool {
        self.replayed.is_some() && self.replayed == text_end::end_print(outcome)
    }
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
        intent.key.contains(intent.task_segment()),
        "a wake's key names the task it was decided on"
    );
    Ok(Some(intent))
}

/// How many wakes were ever decided for `stage`: a stop judged before a
/// later one was decided is of a turn that is over.
pub(crate) fn decisions(store: &Store, stage: &StageRunId) -> Result<u32, ArchonError> {
    let Some(raw) = store.kv_get(&decisions_key(stage))? else {
        return Ok(0);
    };
    raw.parse()
        .map_err(|e| ArchonError::Corrupt(format!("wake count of {stage}: {raw:?}: {e}")))
}

/// The wake of `stage` still bound to the task it is on, if any: one decided
/// on a task the stage left applies to nothing and gates nothing.
pub(crate) fn pending_on(store: &Store, stage: &StageRun) -> Result<Option<Intent>, ArchonError> {
    let intent = pending(store, &stage.id)?;
    Ok(intent.filter(|intent| intent.stage_task() == stage.aether_task.as_ref()))
}

/// The task a wake last moved `stage` to, if ever.
pub(crate) fn reopened(store: &Store, stage: &StageRunId) -> Result<Option<Reopened>, ArchonError> {
    let Some(raw) = store.kv_get(&reopened_key(stage))? else {
        return Ok(None);
    };
    serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("reopened record of {stage}: {e}")))
        .map(Some)
}

/// Whether an end of `stage`'s agent naming `task` is of a task a wake
/// moved the stage away from.
pub(crate) fn left_task(
    store: &Store,
    stage: &StageRun,
    task: Option<&AetherTaskId>,
) -> Result<bool, ArchonError> {
    if reopened(store, &stage.id)?.is_none() {
        return Ok(false);
    }
    Ok(task.is_some_and(|task| Some(task) != stage.aether_task.as_ref()))
}

/// Whether an end of `stage`'s agent naming no task may be the old task's:
/// a wake moved the stage to the task it is on, so Aether must say.
pub(crate) fn unscoped_after_wake(
    store: &Store,
    stage: &StageRun,
    task: Option<&AetherTaskId>,
) -> Result<bool, ArchonError> {
    if task.is_some() {
        return Ok(false);
    }
    let moved = reopened(store, &stage.id)?;
    Ok(moved.is_some_and(|moved| Some(&moved.task) == stage.aether_task.as_ref()))
}

/// Why no event settles `stage` now, if so: a pending wake or a hold on its
/// current task, which only a decision ends. A `completion` of a held task
/// is judged by [`text_end::hold`]; with a note pending and no hold it settles.
/// A finished run's stages settle as it stops them: a wake then applies to nothing.
pub(crate) fn settled_by_decision(
    store: &Store,
    stage: &StageRun,
    completion: bool,
) -> Result<Option<String>, ArchonError> {
    if stage.state.is_terminal() || store.run(&stage.run)?.state.is_terminal() {
        return Ok(None);
    }
    let hold = text_end::held(store, &stage.id)?
        .filter(|hold| Some(&hold.task) == stage.aether_task.as_ref());
    if let Some(intent) = pending_on(store, stage)? {
        let decides = intent.mode == Mode::Reopen || hold.is_some() || !completion;
        return Ok(decides.then(|| format!("its resume {} is pending", intent.key)));
    }
    let Some(hold) = hold else {
        return Ok(None);
    };
    if hold.failing.is_some() {
        return Ok(Some(format!("it is being failed on task {}", hold.task)));
    }
    Ok((!completion).then(|| format!("it is held on the text-only end of task {}", hold.task)))
}

/// Note on `stage`'s hold that its task ended again, when a completion is
/// left unsettled while a note to its agent is pending: the end may be the
/// note's answer, which applying the note then settles.
pub(crate) fn completion_left(
    store: &mut Store,
    stage: &StageRun,
    outcome: &StageOutcome,
) -> Result<(), ArchonError> {
    let Some(task) = stage.aether_task.as_ref() else {
        return Ok(());
    };
    let intent = pending(store, &stage.id)?;
    let noting = intent.is_some_and(|i| i.mode == Mode::Message && i.stage_task() == Some(task));
    if !noting {
        return Ok(());
    }
    text_end::mark_ended_again(store, &stage.id, (task, outcome))
}

/// Whether `outcome` of `stage`'s current task is the held end a note on
/// that task answered, read again: it settles nothing.
pub(crate) fn replays_noted_end(
    store: &Store,
    stage: &StageRun,
    outcome: &StageOutcome,
) -> Result<bool, ArchonError> {
    let Some(moved) = reopened(store, &stage.id)? else {
        return Ok(false);
    };
    Ok(stage.aether_task.as_ref() == Some(&moved.task) && moved.replays(outcome))
}

/// Have the sweep read `stage`'s current task, a wake's, until it settles:
/// an end naming no task came while that task showed no outcome.
pub(crate) fn end_unread(store: &mut Store, stage: &StageRun) -> Result<(), ArchonError> {
    let Some(mut moved) = reopened(store, &stage.id)? else {
        return Ok(());
    };
    if stage.aether_task.as_ref() != Some(&moved.task) {
        return Ok(());
    }
    (moved.checked, moved.ended) = (false, true);
    store.kv_set(&reopened_key(&stage.id), &serde_json::to_string(&moved)?)?;
    assert!(!moved.checked, "the sweep reads it again");
    Ok(())
}

/// What one attempt to apply a stored wake came to.
enum Driven {
    /// Aether woke the agent and the stage follows it.
    Applied(Box<(AgentResumed, FollowUp)>),
    /// Aether gave no answer: the intent stays for the sweep.
    Pending(ArchonError),
    /// A pause holds the stage: the intent stays, unsent, until it is lifted.
    Paused(ArchonError),
    /// Aether refused: the intent is gone and the decision open again.
    Refused(ArchonError),
    /// The stage or its run ended or moved on meanwhile: an agent the wake
    /// may have revived is stopped, and then the intent is gone.
    Superseded(ArchonError),
}

/// Wake `agent`, the lead of a running stage, with `message`. A wake Aether
/// refuses is reported to the orchestrator unless it asked (`by_orchestrator`).
pub(crate) async fn resume_agent(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    message: &str,
    by_orchestrator: bool,
) -> Result<AgentResumed, ArchonError> {
    let message = checked_message(message)?;
    let Some(led) = ctx.store.lock().await.stage_run_by_agent(agent)? else {
        return Err(ArchonError::Invalid(format!(
            "agent {agent} leads no stage; resume_agent wakes a stage agent"
        )));
    };
    // Bound to the task seen now: a decision that waited out another applies to nothing.
    let observed = led.aether_task.clone();
    let turn = super::turn_lock(ctx, &led.id).await;
    let intent = decide(ctx, &led.id, agent, (message, observed.as_ref())).await?;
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
        Driven::Paused(error) | Driven::Superseded(error) => Err(error),
        Driven::Refused(error) => {
            // The orchestrator decides again: it must learn of a refusal it did not see.
            if !by_orchestrator {
                escalate_refusal(ctx, &led, &intent, &error).await?;
            }
            Err(error)
        }
    }
}

/// The wake to apply for `stage`: the stored one when the same message is
/// asked again, else a new one, stored before it is returned.
async fn decide(
    ctx: &DaemonContext,
    stage: &StageRunId,
    agent: &AetherAgentId,
    (message, observed): (&str, Option<&AetherTaskId>),
) -> Result<Intent, ArchonError> {
    let (led, hold) = {
        let store = ctx.store.lock().await;
        if let Some(intent) = pending(&store, stage)? {
            return replayed(intent, agent, (message, observed));
        }
        let (led, hold) = resumable(&store, stage, agent, observed)?;
        if let Some(paused) = paused(&store, &led)? {
            return Err(ArchonError::Invalid(format!(
                "{paused}; lift the pause with resume first, then resume_agent"
            )));
        }
        (led, hold)
    };
    let state = ctx.backend.agent_turn(agent).await?;
    let from = led.aether_task.clone().or_else(|| state.task.clone());
    let mode = mode_for(agent, from.as_ref(), hold.as_ref(), &state)?;
    let mut store = ctx.store.lock().await;
    let (_, again) = resumable(&store, stage, agent, observed)?;
    if again.map(|hold| hold.task) != hold.map(|hold| hold.task) {
        return Err(ArchonError::Invalid(format!(
            "stage {} of agent {agent} moved on while its resume was decided; ask again",
            led.stage_id
        )));
    }
    let taskless = led.aether_task.is_none();
    store_intent(&mut store, stage, agent, (from, taskless, mode), message)
}

/// `intent`, pending, when a caller that saw the stage on `observed` asks
/// again with the same message; refused otherwise.
fn replayed(
    intent: Intent,
    agent: &AetherAgentId,
    (message, observed): (&str, Option<&AetherTaskId>),
) -> Result<Intent, ArchonError> {
    assert_eq!(intent.agent, *agent, "a stage's wake is of its agent");
    if intent.stage_task() != observed {
        return Err(ArchonError::Invalid(format!(
            "agent {agent}'s stage moved on from the task this resume saw; ask again"
        )));
    }
    if intent.message != message {
        return Err(ArchonError::Invalid(format!(
            "agent {agent} is being resumed with another message since {}; archond applies \
             that one first",
            intent.at.format("%H:%M:%S UTC")
        )));
    }
    Ok(intent)
}

/// Write the intent of a new wake, numbered after the stage's earlier ones.
fn store_intent(
    store: &mut Store,
    stage: &StageRunId,
    agent: &AetherAgentId,
    (from, taskless, mode): (Option<AetherTaskId>, bool, Mode),
    message: &str,
) -> Result<Intent, ArchonError> {
    assert!(pending(store, stage)?.is_none(), "one wake at a time");
    assert!(
        !taskless || mode == Mode::Message,
        "only a kept agent's note needs no recorded task"
    );
    assert!(from.is_some() || taskless, "a stage's task is the wake's");
    let decision = decisions(store, stage)? + 1;
    let segment = from.as_ref().map_or(NO_TASK, AetherTaskId::as_str);
    let intent = Intent {
        agent: agent.clone(),
        key: format!("archon:resume:{stage}:{segment}:{decision}"),
        from,
        taskless,
        decision,
        message: message.to_owned(),
        mode,
        at: archon_core::now(),
        retry_since: None,
        unanswered: 0,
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

/// How a wake reaches `agent` in `state` on `task`, held on `hold` or not.
/// Only a kept agent between turns may be on no task.
fn mode_for(
    agent: &AetherAgentId,
    task: Option<&AetherTaskId>,
    hold: Option<&text_end::Hold>,
    state: &AgentTurnState,
) -> Result<Mode, ArchonError> {
    assert!(
        hold.is_none_or(|hold| Some(&hold.task) == task),
        "a stage's hold is of its current task"
    );
    let task = task.map_or_else(|| "no task".to_owned(), |task| format!("task {task}"));
    match state.turn {
        AgentTurn::Running => Err(ArchonError::Invalid(format!(
            "agent {agent} is still in its turn on {task}; resume_agent wakes an agent \
             that ended it"
        ))),
        AgentTurn::Gone => Err(ArchonError::Invalid(format!(
            "agent {agent} was cancelled in Aether and cannot go on; retry_item starts its \
             item again"
        ))),
        AgentTurn::Ended if hold.is_some() => Ok(Mode::Reopen),
        AgentTurn::Ended => Err(ArchonError::Invalid(format!(
            "agent {agent} ended {task} and its stage settles on that end; resume_agent \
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
    // A wake that applies to nothing is never sent: a replay could revive the agent.
    if let Some(superseded) = supersede(ctx, stage, intent).await? {
        return Ok(superseded);
    }
    let (led, held) = {
        let store = ctx.store.lock().await;
        let led = store.stage_run(stage)?;
        let held = paused(&store, &led)?;
        (led, held)
    };
    assert_eq!(
        led.aether_agent.as_ref(),
        Some(&intent.agent),
        "a wake is of its stage's agent"
    );
    // The pause and this wake took the turn lock in turn: the pause was first.
    if let Some(held) = held {
        return Ok(Driven::Paused(ArchonError::Unavailable(format!(
            "{held}; archond applies the resume once the pause is lifted"
        ))));
    }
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
            reopened.map(|woken| (Some(woken.task), Some(woken.session)))
        }
        Mode::Message => (ctx.backend)
            .send_note(&intent.agent, &intent.message, &intent.key)
            .await
            .map(|()| (intent.from.clone(), None)),
    };
    match answer {
        Err(error) if error.is_store() => Err(error),
        Err(error) if unanswered(&error) => unanswered_again(ctx, stage, intent, error).await,
        // An answer Archon cannot read is the one a keyed replay repeats.
        Err(error) => {
            forget(ctx, stage, intent).await?;
            Ok(Driven::Refused(error))
        }
        Ok((task, session)) => apply(ctx, &led, intent, task, session).await,
    }
}

/// Whether Aether gave a wake no answer, so asking again under its key may
/// get one: it was not reached, or failed inside. An answer that cannot be
/// read (`Protocol`) is an answer, and a replay repeats it.
pub(super) fn unanswered(error: &ArchonError) -> bool {
    assert!(
        !error.is_store(),
        "a store failure is no answer of Aether's"
    );
    matches!(error, ArchonError::Unavailable(_) | ArchonError::Io { .. })
        || archon_aether::wire::is_internal(error)
}

/// Restart the retry clock for the wake waiting on this pause's release.
pub(super) fn restart_retry_window(
    store: &mut Store,
    stage: &StageRunId,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    let Some(mut intent) = pending(store, stage)?.filter(|intent| intent.agent == *agent) else {
        return Ok(());
    };
    assert!(intent.decision > 0, "a stored wake has a decision number");
    let since = intent.retry_since.unwrap_or(intent.at);
    assert!(
        since >= intent.at,
        "a clock restart cannot precede the wake"
    );
    intent.retry_since = Some(since.max(archon_core::now()));
    store.kv_set(&intent_key(stage), &serde_json::to_string(&intent)?)
}

/// Count one more try of `intent` that Aether gave no answer to. Within the
/// retry bound the wake stays pending for the sweep; past it the wake is
/// given up as refused, so the stage's timeout and `fail_stage` decide again.
async fn unanswered_again(
    ctx: &DaemonContext,
    stage: &StageRunId,
    intent: &Intent,
    error: ArchonError,
) -> Result<Driven, ArchonError> {
    let mut store = ctx.store.lock().await;
    let stored = pending(&store, stage)?;
    assert_eq!(stored.as_ref(), Some(intent), "the intent driven is stored");
    let tries = intent.unanswered + 1;
    let waited = archon_core::now() - intent.retry_since.unwrap_or(intent.at);
    let spent =
        tries >= MIN_UNANSWERED_TRIES && waited >= chrono::Duration::minutes(UNANSWERED_MINUTES);
    if !spent {
        let counted = Intent {
            unanswered: tries,
            ..intent.clone()
        };
        store.kv_set(&intent_key(stage), &serde_json::to_string(&counted)?)?;
        return Ok(Driven::Pending(error));
    }
    text_end::reopen_window(&mut store, stage, &[&intent_key(stage)])?;
    assert!(pending(&store, stage)?.is_none(), "a wake given up is gone");
    Ok(Driven::Refused(ArchonError::Unavailable(format!(
        "Aether gave no answer in {tries} tries over {} minutes ({error}); the resume is given \
         up, and Aether may still have woken the agent",
        waited.num_minutes()
    ))))
}

/// Drop `intent`, refused by Aether, and open the hold's decision again, in
/// one write.
async fn forget(
    ctx: &DaemonContext,
    stage: &StageRunId,
    intent: &Intent,
) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    let stored = pending(&store, stage)?;
    assert_eq!(stored.as_ref(), Some(intent), "the intent driven is stored");
    text_end::reopen_window(&mut store, stage, &[&intent_key(stage)])?;
    assert!(pending(&store, stage)?.is_none(), "a refused wake is gone");
    Ok(())
}

/// Why `intent` applies to nothing now, if so, and whether the agent it may
/// have revived is to be stopped: the stage or its run ended, or the stage
/// moved on from the task it was decided on.
fn superseded(
    store: &Store,
    stage: &StageRunId,
    intent: &Intent,
) -> Result<Option<(String, bool)>, ArchonError> {
    let led = store.stage_run(stage)?;
    let run_ended = store.run(&led.run)?.state.is_terminal();
    let moved = led.aether_task.as_ref() != intent.stage_task();
    if !run_ended && !moved && !led.state.is_terminal() {
        return Ok(None);
    }
    let why = format!(
        "stage {} of agent {} ended or moved on while it was being resumed",
        led.stage_id, intent.agent
    );
    // A note to a kept agent of a live run leaves it parked for a later attempt.
    Ok(Some((why, run_ended || intent.mode == Mode::Reopen)))
}

/// Drop `intent` when it applies to nothing now, once the agent it may have
/// revived is stopped: a stop that fails leaves the intent for the sweep to
/// stop again. `None` while it still applies. The caller holds the turn lock.
async fn supersede(
    ctx: &DaemonContext,
    stage: &StageRunId,
    intent: &Intent,
) -> Result<Option<Driven>, ArchonError> {
    let found = superseded(&*ctx.store.lock().await, stage, intent)?;
    let Some((why, stop)) = found else {
        return Ok(None);
    };
    if stop {
        // Ending a kept agent owes no follow-up.
        let _: FollowUp = super::resume::settle_kept(ctx, Kept::End(intent.agent.clone())).await?;
    }
    let mut store = ctx.store.lock().await;
    let stored = pending(&store, stage)?;
    assert_eq!(
        stored.as_ref(),
        Some(intent),
        "the intent dropped is stored"
    );
    store.kv_delete(&intent_key(stage))?;
    tracing::info!(%stage, key = %intent.key, why, "a pending wake was superseded; dropped");
    Ok(Some(Driven::Superseded(ArchonError::Invalid(why))))
}

/// Move the stage to `task`, the agent's task after the wake, dropping the
/// intent and the hold in the same write; then settle the new task if it
/// already ended. A note's task is read before its intent goes, so a lost
/// read leaves the wake pending and the sweep asks again under its key.
async fn apply(
    ctx: &DaemonContext,
    led: &StageRun,
    intent: &Intent,
    task: Option<AetherTaskId>,
    session: Option<bool>,
) -> Result<Driven, ArchonError> {
    let how = match (intent.mode, session) {
        (Mode::Message, _) => ResumedHow::Messaged,
        (Mode::Reopen, Some(true)) => ResumedHow::InSession,
        (Mode::Reopen, _) => ResumedHow::FromCheckpoint,
    };
    let noted = match (intent.mode, &task) {
        (Mode::Message, Some(task)) if led.aether_task.as_ref() == Some(task) => {
            match read_after_note(ctx, &led.id, task).await? {
                Ok(outcome) => outcome,
                // The note reached the agent: what the task holds is kept until it is
                // read, so no unanswered try is counted against the wake.
                Err(unread) => return Ok(Driven::Pending(unread)),
            }
        }
        _ => None,
    };
    let answer = (task.as_ref(), noted.as_ref());
    let applied = {
        let mut store = ctx.store.lock().await;
        // No pause lands while this wake holds the turn lock; were one to,
        // the stage would not move to a task its pause record does not name.
        if let Some(held) = super::agent_hold::paused_tree(&store, &intent.agent)? {
            return Ok(Driven::Paused(ArchonError::Unavailable(held)));
        }
        commit(&mut store, led, intent, answer)?
    };
    let Some((item, answered)) = applied else {
        let superseded = supersede(ctx, &led.id, intent).await?;
        return Ok(superseded.expect("a superseded wake stays superseded under the turn lock"));
    };
    assert!(
        intent.mode == Mode::Message || task != intent.from,
        "a reopen moves the stage to a new task"
    );
    let follow = match (intent.mode, &task) {
        (Mode::Reopen, Some(task)) => Box::pin(check_new_task(ctx, &led.id, task)).await?,
        (Mode::Message, Some(task)) => {
            Box::pin(settle_after_note(ctx, &led.id, task, (noted, answered))).await?
        }
        _ => FollowUp::default(),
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

/// Apply `intent`'s answer, `task`, in one write: the stage's item, and
/// whether `noted`, the task's end read as a note reached its agent, is the
/// note's answer; `None` when the wake applies to nothing now.
fn commit(
    store: &mut Store,
    led: &StageRun,
    intent: &Intent,
    (task, noted): (Option<&AetherTaskId>, Option<&StageOutcome>),
) -> Result<Option<(QueueItemId, bool)>, ArchonError> {
    if superseded(store, &led.id, intent)?.is_some() {
        return Ok(None);
    }
    let hold = text_end::held(store, &led.id)?;
    let answered = hold.as_ref().is_some_and(|hold| {
        let fresh = noted.is_some_and(|end| !hold.replays(end));
        hold.ended_again && Some(&hold.task) == task && fresh
    });
    let (intent_at, hold_at) = (intent_key(&led.id), text_end::key(&led.id));
    let delete = [intent_at.as_str(), hold_at.as_str()];
    match intent.mode {
        Mode::Reopen => {
            let task = task.expect("Aether names the task it woke an agent on");
            move_stage(store, led, intent, task, &delete)?;
        }
        // A resumed attempt settles on the answer to this note, not an earlier reply.
        Mode::Message => {
            if super::resume::resumed_on(store, &led.id)?.is_some() {
                super::resume::told(store, &led.id, &intent.message)?;
            }
            let own = task.filter(|task| led.aether_task.as_ref() == Some(*task));
            let noted = own.and_then(|task| noted_on(task, hold.as_ref(), (noted, answered)));
            let raw = noted
                .map(|noted| serde_json::to_string(&noted))
                .transpose()?;
            let key = reopened_key(&led.id);
            let set: Vec<_> = raw.iter().map(|raw| (key.as_str(), raw.as_str())).collect();
            store.kv_update(&set, &delete)?;
        }
    }
    assert!(
        pending(store, &led.id)?.is_none(),
        "an applied wake is gone"
    );
    Ok(Some((store.run(&led.run)?.item, answered)))
}

/// The record a note on the stage's own `task` leaves, if any: unread while
/// `noted` is to be settled on it, so the sweep reads it until it is; and,
/// where the task was held, so that a replay of the held end settles nothing.
fn noted_on(
    task: &AetherTaskId,
    hold: Option<&text_end::Hold>,
    (noted, answered): (Option<&StageOutcome>, bool),
) -> Option<Reopened> {
    let completion = matches!(noted, Some(StageOutcome::Completed { .. }));
    let settles = noted.is_some() && (answered || !completion);
    let held = hold.filter(|hold| hold.task == *task);
    if held.is_none() && !settles {
        return None;
    }
    Some(Reopened {
        task: task.clone(),
        checked: !settles,
        replayed: held.and_then(|hold| hold.held_end.clone()),
        ended: false,
    })
}

/// Move `led` from the intent's task to `task` in one transaction, deleting
/// `delete` and recording the task the stage was moved to, unread.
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
    let from = intent.from.as_ref();
    let from = from.expect("only a held stage with a task is reopened");
    assert!(
        !intent.taskless,
        "only a held stage with a task is reopened"
    );
    if task == from {
        store.kv_delete(&intent_at)?;
        return Err(ArchonError::Protocol(format!(
            "Aether reopened {} on its ended task {task}",
            intent.agent
        )));
    }
    let moved = Reopened {
        task: task.clone(),
        checked: false,
        replayed: None,
        ended: false,
    };
    let raw = serde_json::to_string(&moved)?;
    let key = reopened_key(&led.id);
    let set = [(key.as_str(), raw.as_str())];
    store
        .reopen_stage_task(&led.id, (from, task.clone()), &set, delete)
        .map(drop)
}

/// Settle `stage` with the outcome of `task`, the task a wake moved it to,
/// once Aether shows one, then record it read. An unread outcome is read
/// again by the sweep. The caller holds the stage's turn lock.
async fn check_new_task(
    ctx: &DaemonContext,
    stage: &StageRunId,
    task: &AetherTaskId,
) -> Result<FollowUp, ArchonError> {
    let outcome = match ctx.backend.task_outcome(task).await {
        Ok(outcome) => outcome,
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            tracing::warn!(%stage, %task, %error, "a resumed stage's new task unread; the sweep reads it again");
            return Ok(FollowUp::default());
        }
    };
    let (current, moved) = {
        let store = ctx.store.lock().await;
        let moved = reopened(&store, stage)?.filter(|moved| moved.task == *task);
        (store.stage_run(stage)?, moved)
    };
    assert_eq!(&current.id, stage, "the stage asked about");
    let on_task = current.aether_task.as_ref() == Some(task) && !current.state.is_terminal();
    // A replay of the held end a note answered is no outcome of the task's.
    let fresh = outcome.filter(|end| !moved.as_ref().is_some_and(|moved| moved.replays(end)));
    let ended = moved.is_some_and(|moved| moved.ended);
    let follow = match fresh {
        Some(outcome) if on_task => Box::pin(settle::settle(ctx, stage, outcome)).await?,
        None if on_task && ended => return Box::pin(ended_unsettled(ctx, &current, task)).await,
        _ => FollowUp::default(),
    };
    mark_read(ctx, stage, task).await?;
    Ok(follow)
}

/// Settle `stage`, whose agent ended with no task named while `task`
/// showed no outcome, by Aether's agent state: one still going on had ended
/// the old task; one that ended or is gone left `task` unsettled for good.
async fn ended_unsettled(
    ctx: &DaemonContext,
    stage: &StageRun,
    task: &AetherTaskId,
) -> Result<FollowUp, ArchonError> {
    assert_eq!(
        stage.aether_task.as_ref(),
        Some(task),
        "the stage's own task"
    );
    let agent = stage
        .aether_agent
        .as_ref()
        .expect("a running stage has an agent");
    let turn = match ctx.backend.agent_turn(agent).await {
        Ok(state) => state.turn,
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            tracing::warn!(stage = %stage.id, %task, %error, "agent state unread; the sweep reads it again");
            return Ok(FollowUp::default());
        }
    };
    let outcome = match turn {
        AgentTurn::Running | AgentTurn::Idle => None,
        AgentTurn::Ended => Some(StageOutcome::Failed {
            error: format!("its agent {agent} ended without settling its resumed task {task}"),
            infra: true,
        }),
        AgentTurn::Gone => Some(StageOutcome::Cancelled {
            reason: Some(format!(
                "its agent {agent} is gone from its resumed task {task}"
            )),
        }),
    };
    let follow = match outcome {
        Some(outcome) => Box::pin(settle::settle(ctx, &stage.id, outcome)).await?,
        None => FollowUp::default(),
    };
    mark_read(ctx, &stage.id, task).await?;
    Ok(follow)
}

/// Record `stage`'s wake-moved `task` read: the sweep reads it no more.
async fn mark_read(
    ctx: &DaemonContext,
    stage: &StageRunId,
    task: &AetherTaskId,
) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    let Some(mut moved) = reopened(&store, stage)?.filter(|moved| moved.task == *task) else {
        return Ok(());
    };
    (moved.checked, moved.ended) = (true, false);
    store.kv_set(&reopened_key(stage), &serde_json::to_string(&moved)?)
}

/// The outcome Aether shows for `task`, whose agent a note just reached;
/// `Err` with why when the task could not be read, so the wake stays pending,
/// however often: a failed read is no refusal, and the task may hold its answer.
async fn read_after_note(
    ctx: &DaemonContext,
    stage: &StageRunId,
    task: &AetherTaskId,
) -> Result<Result<Option<StageOutcome>, ArchonError>, ArchonError> {
    match ctx.backend.task_outcome(task).await {
        Ok(outcome) => Ok(Ok(outcome)),
        Err(error) if error.is_store() => Err(error),
        Err(error) => {
            tracing::warn!(%stage, %task, %error, "a messaged stage's task unread; the wake stays pending");
            Ok(Err(error))
        }
    }
}

/// Settle `stage` on `noted`, read from its `task` as a note reached its
/// agent, when the task failed or was stopped while the note was pending:
/// that end was held for the decision. A completion settles only when one
/// was left while the note was pending (`answered`): the note's answer, which
/// no event repeats; otherwise it is an earlier reply. The caller holds the
/// stage's turn lock.
async fn settle_after_note(
    ctx: &DaemonContext,
    stage: &StageRunId,
    task: &AetherTaskId,
    (noted, answered): (Option<StageOutcome>, bool),
) -> Result<FollowUp, ArchonError> {
    let Some(outcome) = noted.filter(|o| answered || !matches!(o, StageOutcome::Completed { .. }))
    else {
        return Ok(FollowUp::default());
    };
    let current = ctx.store.lock().await.stage_run(stage)?;
    assert_eq!(&current.id, stage, "the stage asked about");
    if current.aether_task.as_ref() != Some(task) || current.state.is_terminal() {
        return Ok(FollowUp::default());
    }
    // Until this settles, the unread record has the sweep read the task again.
    let follow = Box::pin(settle::settle(ctx, stage, outcome)).await?;
    mark_read(ctx, stage, task).await?;
    Ok(follow)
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

/// Why no wake reaches `led` now, when a pause holds it.
fn paused(store: &Store, led: &StageRun) -> Result<Option<String>, ArchonError> {
    let held = super::agent_hold::held_by(store, led)?;
    let lead = led.aether_agent.as_ref().map(ToString::to_string);
    Ok(held.map(|by| {
        format!(
            "stage {} of agent {} is paused ({by})",
            led.stage_id,
            lead.unwrap_or_default()
        )
    }))
}

/// Running stage `id` of `agent`, if a resume decided on `observed` may wake
/// it now, with its hold.
fn resumable(
    store: &Store,
    id: &StageRunId,
    agent: &AetherAgentId,
    observed: Option<&AetherTaskId>,
) -> Result<(StageRun, Option<text_end::Hold>), ArchonError> {
    let stage = store.stage_run(id)?;
    let refuse = |why: &str| {
        Err(ArchonError::Invalid(format!(
            "stage {} of agent {agent} {why}",
            stage.stage_id
        )))
    };
    if stage.aether_agent.as_ref() != Some(agent) {
        return refuse("is no longer led by it");
    }
    if stage.state != StageState::Running || store.run(&stage.run)?.state.is_terminal() {
        return refuse("is not running; retry_item starts an ended item again");
    }
    if stage.aether_task.as_ref() != observed {
        return refuse("moved on from the task this resume saw; ask again");
    }
    let Some(task) = &stage.aether_task else {
        return Ok((stage, None));
    };
    let hold = text_end::held(store, id)?.filter(|hold| hold.task == *task);
    match &hold {
        Some(hold) if hold.failing.is_some() => refuse("is being failed"),
        Some(hold) if archon_core::now() >= hold.decide_by => {
            refuse("is past its decision window and fails now")
        }
        _ => Ok((stage, hold)),
    }
}

/// Ask Aether again for every stored wake whose answer was lost or never
/// asked for (a restart), read the outcome of every new task not yet read,
/// and forget the records of stages that ended.
pub(super) async fn sweep(ctx: &DaemonContext) -> Result<FollowUp, ArchonError> {
    let (waking, unread) = stale_or_pending(ctx).await?;
    let mut follow = FollowUp::default();
    for id in waking {
        follow.merge(retry(ctx, &id).await?);
    }
    for (id, task) in unread {
        let _turn = super::turn_lock(ctx, &id).await;
        follow.merge(Box::pin(check_new_task(ctx, &id, &task)).await?);
    }
    Ok(follow)
}

/// Ask Aether again for `id`'s stored wake, or drop it when it applies to
/// nothing any more.
async fn retry(ctx: &DaemonContext, id: &StageRunId) -> Result<FollowUp, ArchonError> {
    let turn = super::turn_lock(ctx, id).await;
    let Some(intent) = pending(&*ctx.store.lock().await, id)? else {
        return Ok(FollowUp::default());
    };
    let driven = drive(ctx, id, &intent).await;
    drop(turn);
    report(ctx, id, &intent, driven).await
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
        Ok(Driven::Superseded(error)) => {
            tracing::info!(stage = %id, key = %intent.key, %error, "a pending wake was superseded");
            Ok(FollowUp::default())
        }
        Ok(Driven::Paused(error)) => {
            tracing::debug!(stage = %id, key = %intent.key, %error, "a pending wake waits for a pause");
            Ok(FollowUp::default())
        }
        Ok(Driven::Refused(error)) => {
            escalate_refusal(ctx, &stage, intent, &error).await?;
            Ok(FollowUp::default())
        }
        Err(error) if error.is_store() => Err(error),
        Err(error) => {
            tracing::warn!(stage = %id, key = %intent.key, %error, "a pending resume could not be applied");
            Ok(FollowUp::default())
        }
    }
}

/// Tell the orchestrator that a resume of `stage` it did not see fail did
/// not go through: it decides again, by `resume_agent` or `fail_stage`.
async fn escalate_refusal(
    ctx: &DaemonContext,
    stage: &StageRun,
    intent: &Intent,
    error: &ArchonError,
) -> Result<(), ArchonError> {
    use archon_core::agent_message::{AgentMessage, MessageKind, MessageSender};
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(&intent.agent),
        "a wake is of its stage's agent"
    );
    let mut store = ctx.store.lock().await;
    let text = format!(
        "The resume of agent {} did not go through ({error}). Stage {} ({}) waits for a new \
         resume_agent or fail_stage decision.",
        intent.agent, stage.stage_id, stage.id
    );
    let message = AgentMessage {
        item: store.run(&stage.run)?.item,
        run: stage.run.clone(),
        stage: Some(stage.stage_id.clone()),
        stage_run: Some(stage.id.clone()),
        attempt: Some(stage.attempt),
        agent: Some(intent.agent.clone()),
        kind: MessageKind::Escalation,
        text,
        original_sender: MessageSender::System,
        addressed_to_run_node: None,
    };
    let quiet = ctx.config.orchestrator.quiet_info;
    let saved = crate::triggers::record_message(&mut store, message, &[], quiet)?;
    drop(store);
    crate::feed::publish(ctx, vec![saved]);
    crate::triggers::wake(ctx);
    Ok(())
}

/// The stages with a stored wake, and those on a new task whose outcome was
/// not read yet. The records of ended stages, and of stages gone from the
/// store, are pruned.
async fn stale_or_pending(
    ctx: &DaemonContext,
) -> Result<(Vec<StageRunId>, Vec<(StageRunId, AetherTaskId)>), ArchonError> {
    let mut store = ctx.store.lock().await;
    let (mut waking, mut unread) = (Vec::new(), Vec::new());
    for prefix in [INTENT_PREFIX, DECISIONS_PREFIX, REOPENED_PREFIX] {
        for (raw_key, _) in store.kv_prefix(prefix)? {
            let Some(stage) = stage_of_key(&mut store, prefix, &raw_key)? else {
                continue;
            };
            if prefix == INTENT_PREFIX {
                waking.push(stage.id);
                continue;
            }
            if stage.state.is_terminal() {
                if pending(&store, &stage.id)?.is_none() {
                    store.kv_delete(&raw_key)?;
                }
                continue;
            }
            let moved = (prefix == REOPENED_PREFIX)
                .then(|| reopened(&store, &stage.id))
                .transpose()?
                .flatten();
            if let Some(moved) = moved.filter(|moved| !moved.checked)
                && stage.aether_task.as_ref() == Some(&moved.task)
            {
                unread.push((stage.id, moved.task));
            }
        }
    }
    Ok((waking, unread))
}

/// The stage `raw_key` of `prefix` belongs to; `None`, the key deleted,
/// when the store no longer holds that stage.
fn stage_of_key(
    store: &mut Store,
    prefix: &str,
    raw_key: &str,
) -> Result<Option<StageRun>, ArchonError> {
    let raw_id = raw_key
        .strip_prefix(prefix)
        .expect("kv_prefix keeps the prefix");
    let id = StageRunId::parse(raw_id)
        .map_err(|e| ArchonError::Corrupt(format!("wake key {raw_key}: {e}")))?;
    match store.stage_run(&id) {
        Ok(stage) => {
            assert_eq!(stage.id, id, "the stage the key names");
            Ok(Some(stage))
        }
        Err(ArchonError::NotFound(_)) => {
            tracing::warn!(
                key = raw_key,
                "a wake record of a stage the store no longer holds; dropped"
            );
            store.kv_delete(raw_key)?;
            Ok(None)
        }
        Err(error) => Err(error),
    }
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
            task: Some(task()),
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
            ended_again: false,
            held_end: None,
        };
        let (a, t) = (agent(), task());
        let running = mode_for(&a, Some(&t), Some(&hold), &at(AgentTurn::Running));
        assert!(
            running
                .unwrap_err()
                .to_string()
                .contains("still in its turn")
        );
        assert!(mode_for(&a, Some(&t), None, &at(AgentTurn::Gone)).is_err());
        assert_eq!(
            mode_for(&a, Some(&t), Some(&hold), &at(AgentTurn::Ended)).unwrap(),
            Mode::Reopen
        );
        let unheld = mode_for(&a, Some(&t), None, &at(AgentTurn::Ended)).unwrap_err();
        assert!(
            unheld.to_string().contains("settles on that end"),
            "{unheld}"
        );
        assert_eq!(
            mode_for(&a, Some(&t), None, &at(AgentTurn::Idle)).unwrap(),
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
