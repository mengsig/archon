//! The stage watchdog: a `running` stage whose agent tree has gone silent
//! with no engine behind it would otherwise wait for the stage timeout
//! (issue #251: agents left `running` with no engine after a database
//! lock). The sweep judges each one; a stalled stage settles as an
//! infrastructure failure, so `limits.infra_retries` re-spawns it once on the
//! same worktree and a second stall is final. The same read finds trees that
//! wait on something Archon never asks a person for (see `inspection`), and
//! a lead stuck in one tool call (see `hung`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use archon_core::Timestamp;
use archon_core::aether_ids::AetherAgentId;
use archon_core::config::LimitsConfig;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId, StageRunId};
use archon_core::ports::{Descendant, TreePulse};
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_queue::Store;

use super::{hang_guard, hung, inspection};
use crate::context::DaemonContext;

/// The key of a stage the watchdog is stopping, holding the reason.
const INTENT_KEY_PREFIX: &str = "stall_intent:";

/// How often one stage's tree may be read from Aether: the watchdog must not
/// add much load to an Aether whose store is already contended.
const PULSE_EVERY: chrono::Duration = chrono::Duration::minutes(1);

/// When archond last heard an Aether event of each agent, kept in memory:
/// a restart starts the watch over rather than guessing. Entries older than
/// any silence the watchdog waits for are pruned.
#[derive(Debug, Default)]
pub struct Activity {
    agents: std::sync::Mutex<BTreeMap<AetherAgentId, Timestamp>>,
    /// The Aether event type each agent was last heard from with, for the
    /// hang guard's report; kept and pruned with `agents`.
    last_kind: std::sync::Mutex<BTreeMap<AetherAgentId, String>>,
    /// When each lead's tree was last read from Aether.
    looked: std::sync::Mutex<BTreeMap<AetherAgentId, Timestamp>>,
    /// When each lead's tree was last read for a deadline it nears, apart
    /// from `looked` so that read never takes the watchdog's.
    deadline_looked: std::sync::Mutex<BTreeMap<AetherAgentId, Timestamp>>,
    /// When each guarded stage last checked a pending child deadline cap.
    cap_looked: std::sync::Mutex<BTreeMap<AetherAgentId, Timestamp>>,
    /// When each lead's tree was last read by the hang guard, apart again.
    hang_looked: std::sync::Mutex<BTreeMap<AetherAgentId, Timestamp>>,
}

impl Activity {
    /// Record an event of `agent` seen at `now`; its end counts too, as its
    /// parent may be about to act on it. Any event makes the last read of
    /// its tree stale.
    pub fn saw(&self, agent: &AetherAgentId, now: Timestamp) {
        self.record(agent, None, now);
    }

    /// [`Self::saw`] for an event of Aether type `kind`, which the hang
    /// guard names when the tree goes quiet after it.
    pub fn saw_event(&self, agent: &AetherAgentId, kind: &str, now: Timestamp) {
        assert!(!kind.is_empty(), "an Aether event has a type");
        self.record(agent, Some(kind), now);
    }

    /// Record an event of `agent` at `now`; a newer one replaces the type
    /// of the last, which an untyped event leaves unknown.
    fn record(&self, agent: &AetherAgentId, kind: Option<&str>, now: Timestamp) {
        self.looked.lock().expect("activity lock").remove(agent);
        self.hang_looked
            .lock()
            .expect("activity lock")
            .remove(agent);
        let mut agents = self.agents.lock().expect("activity lock");
        let at = agents.entry(agent.clone()).or_insert(now);
        let newest = *at <= now;
        *at = (*at).max(now);
        let mut kinds = self.last_kind.lock().expect("activity lock");
        match (newest, kind) {
            (true, Some(kind)) => kinds.insert(agent.clone(), kind.to_owned()),
            (true, None) => kinds.remove(agent),
            (false, _) => None,
        };
        assert!(
            agents.get(agent).is_some_and(|at| *at >= now),
            "never older"
        );
    }

    /// The newest event of `lead`'s tree: who, when and of which type
    /// (`None` when only its first look is known). Starts `lead`'s silence
    /// at `now` when it was never heard of, as [`Self::newest`] does.
    pub(super) fn last_heard(
        &self,
        lead: &AetherAgentId,
        beneath: &[AetherAgentId],
        now: Timestamp,
    ) -> Heard {
        assert!(!beneath.contains(lead), "a lead is not beneath itself");
        // One hold of the book: an event recorded meanwhile cannot split who from when.
        let mut book = self.agents.lock().expect("activity lock");
        book.entry(lead.clone()).or_insert(now);
        let (agent, at) = std::iter::once(lead)
            .chain(beneath)
            .filter_map(|agent| book.get(agent).map(|at| (agent, *at)))
            .max_by_key(|(_, at)| *at)
            .expect("the lead is in the book");
        let kinds = self.last_kind.lock().expect("activity lock");
        let kind = kinds.get(agent).cloned();
        drop((kinds, book));
        Heard {
            agent: agent.clone(),
            at,
            kind,
        }
    }

    /// Forget old progress while retaining reads that still throttle a check.
    fn prune(&self, cutoff: Timestamp, leads: &BTreeSet<&AetherAgentId>) {
        let mut agents = self.agents.lock().expect("activity lock");
        agents.retain(|agent, at| *at >= cutoff || leads.contains(agent));
        let mut kinds = self.last_kind.lock().expect("activity lock");
        kinds.retain(|agent, _| agents.contains_key(agent));
        drop(kinds);
        drop(agents);
        let read_cutoff = cutoff - PULSE_EVERY;
        for reads in [
            &self.looked,
            &self.deadline_looked,
            &self.cap_looked,
            &self.hang_looked,
        ] {
            reads
                .lock()
                .expect("activity lock")
                .retain(|_, at| *at >= read_cutoff);
        }
    }

    /// The newest event of `lead` and the agents `beneath` it. The first
    /// look at a lead starts its silence at `now`; an agent beneath it that
    /// was never heard of adds nothing.
    pub(super) fn newest(
        &self,
        lead: &AetherAgentId,
        beneath: &[AetherAgentId],
        now: Timestamp,
    ) -> Timestamp {
        assert!(!beneath.contains(lead), "a lead is not beneath itself");
        let mut book = self.agents.lock().expect("activity lock");
        let first = *book.entry(lead.clone()).or_insert(now);
        beneath
            .iter()
            .filter_map(|agent| book.get(agent).copied())
            .fold(first, Timestamp::max)
    }

    /// Whether `lead`'s tree may be read from Aether at `now`, recording the
    /// read when it may.
    fn may_read(&self, lead: &AetherAgentId, now: Timestamp) -> bool {
        may_look(&self.looked, lead, now)
    }

    /// [`Self::may_read`] for the read of a deadline `lead`'s stage nears.
    pub(super) fn may_read_deadline(&self, lead: &AetherAgentId, now: Timestamp) -> bool {
        may_look(&self.deadline_looked, lead, now)
    }

    /// A pending child cap has its own read so it cannot delay a held extension.
    pub(super) fn may_read_cap(&self, lead: &AetherAgentId, now: Timestamp) -> bool {
        may_look(&self.cap_looked, lead, now)
    }

    /// [`Self::may_read`] for the hang guard's read of `lead`'s tree.
    pub(super) fn may_read_hang(&self, lead: &AetherAgentId, now: Timestamp) -> bool {
        may_look(&self.hang_looked, lead, now)
    }
}

/// The newest event heard of an agent tree, as the hang guard reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Heard {
    pub agent: AetherAgentId,
    pub at: Timestamp,
    /// Aether's event type; `None` when nothing was heard since archond
    /// began watching the tree.
    pub kind: Option<String>,
}

/// Whether `lead` was last looked at in `book` at least `PULSE_EVERY` before
/// `now`; recorded as looked at `now` when it was.
fn may_look(
    book: &std::sync::Mutex<BTreeMap<AetherAgentId, Timestamp>>,
    lead: &AetherAgentId,
    now: Timestamp,
) -> bool {
    let mut looked = book.lock().expect("activity lock");
    if looked.get(lead).is_some_and(|at| now < *at + PULSE_EVERY) {
        return false;
    }
    looked.insert(lead.clone(), now);
    true
}

/// How long a stage may be silent, from `limits`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// With the engine reported dead.
    pub silence: Duration,
    /// With no report of the engine at all.
    pub fallback: Duration,
    /// For a lead's open tool call; `None` when that check is off.
    pub hung: Option<hung::Limits>,
}

impl Policy {
    /// `None` when the watchdog is off.
    pub fn of(limits: &LimitsConfig) -> Option<Self> {
        if limits.stall_minutes == 0 {
            return None;
        }
        let minutes = |m: u32| Duration::from_secs(u64::from(m) * 60);
        let silence = minutes(limits.stall_minutes);
        // A fallback shorter than the reported-dead wait would fire sooner
        // on less evidence.
        let fallback = minutes(limits.stall_fallback_minutes).max(silence);
        Some(Self {
            silence,
            fallback,
            hung: hung::Limits::of(limits),
        })
    }
}

/// Everything the verdict on one stage's agent tree rests on.
#[derive(Debug, Clone, Copy)]
pub struct Reading {
    pub now: Timestamp,
    /// The newest progress event of the tree on archond's fleet stream.
    pub heard: Timestamp,
    /// Whether any engine of the tree is alive; `None` when Aether does not
    /// report it.
    pub engine_alive: Option<bool>,
    /// Aether holds an agent of the tree `running`: it owes events. A tree
    /// with none waits on something that wakes it, or is done.
    pub running: bool,
    /// A gate or a question of the stage's run waits for the operator.
    pub waiting: bool,
    /// An agent of the tree waits for an approval or is `blocked` for
    /// anything but inspection.
    pub held: bool,
    /// Some hold has a cause Aether names: an approval, a usage or quota
    /// limit, credentials.
    pub held_for_cause: bool,
    /// An agent of the tree is `blocked` for inspection.
    pub inspection: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Healthy,
    Stalled {
        silent: Duration,
        engine_known: bool,
    },
    /// An agent is blocked for inspection and no gate or question waits for
    /// the operator: Archon resumes it.
    Inspection,
    /// Held past the fallback with no cause Aether names: the orchestrator
    /// is told, and the stage keeps running.
    HeldLong {
        silent: Duration,
    },
    /// The lead's open tool call went quiet past its limit while its engine
    /// stays alive: Archon interrupts it once, then stops the stage.
    Hung(hung::Hung),
}

/// Whether the tree is stalled: an agent is `running` yet nothing has been
/// heard of it for the policy's silence. A live engine (a turn in flight),
/// a waiting gate, question or approval, and a tree with no `running` agent
/// all clear it. Unreported engines are judged by the longer fallback. An
/// agent blocked for inspection is resumed; a hold with no named cause that
/// outlasts the fallback is reported.
pub fn judge(policy: &Policy, reading: &Reading) -> Verdict {
    assert!(
        reading.heard <= reading.now,
        "an event is not from the future"
    );
    assert!(
        policy.silence <= policy.fallback,
        "the fallback never fires sooner on less evidence"
    );
    assert!(
        reading.held || !reading.held_for_cause,
        "a hold with a cause is a hold"
    );
    if reading.waiting {
        return Verdict::Healthy;
    }
    let silent = (reading.now - reading.heard)
        .to_std()
        .unwrap_or(Duration::ZERO);
    if reading.inspection {
        return match silent >= policy.silence {
            true => Verdict::Inspection,
            false => Verdict::Healthy,
        };
    }
    if reading.held {
        return match !reading.held_for_cause && silent >= policy.fallback {
            true => Verdict::HeldLong { silent },
            false => Verdict::Healthy,
        };
    }
    if !reading.running || reading.engine_alive == Some(true) {
        return Verdict::Healthy;
    }
    let engine_known = reading.engine_alive.is_some();
    let limit = match engine_known {
        true => policy.silence,
        false => policy.fallback,
    };
    match silent >= limit {
        true => Verdict::Stalled {
            silent,
            engine_known,
        },
        false => Verdict::Healthy,
    }
}

/// Opens every failure a stalled stage settles with.
pub(super) const STALLED: &str = "agent stalled";

/// The failure a stalled stage settles with.
pub fn reason(silent: Duration, engine_known: bool) -> String {
    let minutes = silent.as_secs() / 60;
    match engine_known {
        true => format!("{STALLED}: no engine and no events for {minutes} min"),
        false => format!("{STALLED}: no events for {minutes} min (engine state not reported)"),
    }
}

/// The failure of a stage whose agent Aether blocked for inspection and then
/// refused to resume, saying `why`.
pub(super) fn inspection_refused(why: &str) -> String {
    assert!(!why.trim().is_empty(), "a refusal says why");
    format!(
        "{STALLED}: Aether blocked it for inspection (a command's outcome was lost, most \
         likely to an Aether restart) and refused to resume it: {why}"
    )
}

/// The failure of a stage whose lead hung in a tool call, `call`, again
/// after an interrupt, for `minutes`.
pub(super) fn hung_again(call: &str, minutes: u64) -> String {
    assert!(!call.is_empty(), "the call is named");
    format!(
        "{STALLED}: tool call {call} hung again for {minutes} min after Archon interrupted an \
         earlier hang"
    )
}

/// The failure of a stage whose lead was interrupted in a hung tool call,
/// `call`, but could not be woken, Aether saying `why`.
pub(super) fn hung_unwoken(call: &str, why: &str) -> String {
    assert!(!call.is_empty(), "the call is named");
    format!(
        "{STALLED}: tool call {call} hung and was interrupted, but its agent was not woken: {why}"
    )
}

/// Whether `error` is a stall the watchdog stopped the agent for.
pub(super) fn is_stall(error: &str) -> bool {
    error.starts_with(STALLED)
}

pub(super) struct Tree {
    pub beneath: Vec<AetherAgentId>,
    pub descendants: Vec<Descendant>,
}

impl Tree {
    pub async fn read(ctx: &DaemonContext, lead: &AetherAgentId) -> Result<Self, ArchonError> {
        let descendants = ctx.backend.descendants(lead).await?;
        let beneath: Vec<_> = descendants.iter().map(|d| d.agent.clone()).collect();
        assert!(!beneath.contains(lead), "a lead is not beneath itself");
        Ok(Self {
            beneath,
            descendants,
        })
    }
}

enum Check {
    Hang {
        guard: hang_guard::Guard,
        repeated: Option<RepeatedCall>,
    },
    Watchdog,
    Inspection(Duration),
}

struct RepeatedCall {
    id: String,
    requested_at: Timestamp,
}

impl RepeatedCall {
    async fn still_hung(
        &self,
        ctx: &DaemonContext,
        lead: &AetherAgentId,
        tree: &Tree,
        guard: &hang_guard::Guard,
        now: Timestamp,
    ) -> Result<bool, ArchonError> {
        assert!(!self.id.is_empty(), "the repeated call has an id");
        let limits = guard.tool.expect("watchdog limits for a judged call");
        let Some(pulse) = read_pulse(ctx, lead).await? else {
            return Ok(false);
        };
        let heard = ctx.activity.newest(lead, &tree.beneath, now);
        let reading = read_tree(now, heard, false, pulse);
        let Verdict::Hung(hung) = judge_hung(ctx, &limits, lead, &reading).await? else {
            return Ok(false);
        };
        Ok(hung.call.id == self.id
            && hung.call.requested_at == self.requested_at
            && hung.silent >= guard.window)
    }
}

pub(super) struct Stop {
    pub reason: String,
    check: Check,
}

impl Stop {
    fn for_call(stop: hung::Stop, hung: hung::Hung, guard: hang_guard::Guard) -> Self {
        assert!(
            hung.silent >= hung.limit,
            "only overdue calls are judged hung"
        );
        let (reason, repeated) = match stop {
            hung::Stop::Repeated(reason) => (
                reason,
                Some(RepeatedCall {
                    id: hung.call.id,
                    requested_at: hung.call.requested_at,
                }),
            ),
            hung::Stop::Unwoken(reason) => (reason, None),
        };
        assert!(is_stall(&reason), "a hung-call stop is a stall");
        Self {
            reason,
            check: Check::Hang { guard, repeated },
        }
    }

    fn inspection(reason: String, window: Duration) -> Self {
        assert!(is_stall(&reason), "failed recovery is a stall");
        assert!(!window.is_zero(), "recovery follows an enabled check");
        Self {
            reason,
            check: Check::Inspection(window),
        }
    }

    /// Refresh the tree and the evidence for a stop after the scan.
    pub async fn confirm(
        &self,
        ctx: &DaemonContext,
        stage: &StageRun,
        scanned_at: Timestamp,
    ) -> Result<Option<Confirmation>, ArchonError> {
        assert_eq!(stage.state, StageState::Running);
        assert!(is_stall(&self.reason), "only a stall needs confirmation");
        let lead = stage
            .aether_agent
            .as_ref()
            .expect("a stalled stage has a lead");
        let tree = Tree::read(ctx, lead).await?;
        let now = archon_core::now().max(scanned_at);
        let window = match &self.check {
            Check::Hang { guard, repeated } => {
                if hang_guard::vouched_for(ctx, lead).await?
                    || hang_guard::any_call_in_progress(ctx, guard, lead, &tree.descendants, now)
                        .await?
                {
                    return Ok(None);
                }
                if let Some(call) = repeated
                    && !call.still_hung(ctx, lead, &tree, guard, now).await?
                {
                    return Ok(None);
                }
                guard.window
            }
            Check::Watchdog => {
                let Some(window) = watchdog_window(ctx, lead, &tree, now).await? else {
                    return Ok(None);
                };
                window
            }
            Check::Inspection(window) => {
                let Some(pulse) = read_pulse(ctx, lead).await? else {
                    return Ok(None);
                };
                if !pulse.inspection {
                    return Ok(None);
                }
                *window
            }
        };
        Ok(Some(Confirmation {
            lead: lead.clone(),
            beneath: tree.beneath,
            cutoff: now - chrono::Duration::from_std(window).expect("minutes fit a duration"),
        }))
    }
}

async fn watchdog_window(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    tree: &Tree,
    now: Timestamp,
) -> Result<Option<Duration>, ArchonError> {
    let policy = Policy::of(&ctx.config.limits).expect("the watchdog found a stall");
    let Some(pulse) = read_pulse(ctx, lead).await? else {
        return Ok(None);
    };
    let seen = ctx.activity.newest(lead, &tree.beneath, now);
    let Verdict::Stalled {
        silent,
        engine_known,
    } = judge(&policy, &read_tree(now, seen, false, pulse))
    else {
        return Ok(None);
    };
    let window = if engine_known {
        policy.silence
    } else {
        policy.fallback
    };
    assert!(silent >= window, "a stall has passed its window");
    Ok(Some(window))
}

pub(super) struct Confirmation {
    lead: AetherAgentId,
    beneath: Vec<AetherAgentId>,
    cutoff: Timestamp,
}

impl Confirmation {
    /// Use the latest fleet progress after the asynchronous reads and locks.
    pub fn still_quiet(&self, ctx: &DaemonContext, stage: &StageRun) -> bool {
        assert_eq!(stage.state, StageState::Running);
        stage.aether_agent.as_ref() == Some(&self.lead)
            && ctx
                .activity
                .newest(&self.lead, &self.beneath, archon_core::now())
                <= self.cutoff
    }
}

/// The running stages of `stages` that are stalled at `now`, with the
/// failure each settles with.
pub(super) async fn scan(
    ctx: &DaemonContext,
    stages: &[StageRun],
    now: Timestamp,
) -> Result<Vec<(StageRun, Stop)>, ArchonError> {
    {
        let mut store = ctx.store.lock().await;
        forget_settled(&mut store, INTENT_KEY_PREFIX)?;
        forget_settled(&mut store, inspection::ESCALATED_KEY_PREFIX)?;
        forget_settled(&mut store, hung::KEY_PREFIX)?;
        forget_settled(&mut store, super::prose_turn::KEY_PREFIX)?;
        super::restatement::forget_ended(&mut store)?;
    }
    let policy = Policy::of(&ctx.config.limits);
    let guard = hang_guard::Guard::of(&ctx.config.limits);
    let Some(kept) = kept_for(policy.as_ref(), guard.as_ref()) else {
        // Off: the fleet still records events, so nothing may be kept.
        ctx.activity.prune(now, &BTreeSet::new());
        return Ok(Vec::new());
    };
    let leads = stages
        .iter()
        .filter_map(|stage| stage.aether_agent.as_ref())
        .collect();
    ctx.activity.prune(now - kept, &leads);
    let waiting = Waiting::read(&*ctx.store.lock().await)?;
    let mut stalled = Vec::new();
    for stage in stages {
        assert_eq!(stage.state, StageState::Running, "only running stages scan");
        let Some(lead) = &stage.aether_agent else {
            continue;
        };
        let waits = waiting.holds_stage(stage)
            || (!waiting.items.is_empty()
                && waiting.holds_item(&*ctx.store.lock().await, &stage.run)?);
        // A kept agent's turn end is read as its answer (§6.7): never cut one.
        let interruptible = stage.aether_task.is_some();
        let verdict = match &policy {
            Some(policy) => judge_stage(ctx, policy, lead, waits, interruptible, now).await?,
            None => Verdict::Healthy,
        };
        let stop = match &guard {
            Some(guard) => guarded(ctx, guard, stage, verdict, waits, now).await?,
            None => act_on(ctx, stage, lead, verdict, now).await?,
        };
        if let Some(stop) = stop {
            stalled.push((stage.clone(), stop));
        }
    }
    Ok(stalled)
}

/// The failure `stage` settles with for the watchdog's `verdict` under the
/// hang guard, which alone stops a tree for silence: a stalled tree is its to
/// judge, and a hung call is acted on only once the tree shows no progress for
/// its window, a stop then naming the window and the last activity.
async fn guarded(
    ctx: &DaemonContext,
    guard: &hang_guard::Guard,
    stage: &StageRun,
    verdict: Verdict,
    waits: bool,
    now: Timestamp,
) -> Result<Option<Stop>, ArchonError> {
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("a scanned stage has a lead");
    assert!(!guard.window.is_zero(), "a guard that is on has a window");
    match verdict {
        Verdict::Healthy | Verdict::Stalled { .. } if waits => Ok(None),
        Verdict::Healthy | Verdict::Stalled { .. } => {
            let reason = hang_guard::check(ctx, guard, stage, lead, now).await?;
            Ok(reason.map(|reason| Stop {
                reason,
                check: Check::Hang {
                    guard: *guard,
                    repeated: None,
                },
            }))
        }
        Verdict::Hung(hung) => {
            let Some(hang) = hang_guard::hung_past_window(ctx, guard, lead, &hung, now).await?
            else {
                return Ok(None);
            };
            // An interrupt recovers the stage; only a stop settles it, as a hang.
            let stop = hung::act(ctx, stage, lead, &hung, now).await?;
            Ok(stop.map(|stop| {
                let mut stop = Stop::for_call(stop, hung, *guard);
                stop.reason = hang_and_why(hang, &stop.reason);
                stop
            }))
        }
        verdict => act_on(ctx, stage, lead, verdict, now).await,
    }
}

/// The hang guard's `hang` reason, then what the watchdog's stop `why` adds:
/// a second hang, or a wake that failed and its cause.
fn hang_and_why(hang: String, why: &str) -> String {
    assert!(is_stall(&hang) && is_stall(why), "both are stalls");
    let detail = why
        .strip_prefix(STALLED)
        .and_then(|rest| rest.strip_prefix(": "))
        .expect("a stall opens with its prefix");
    assert!(!detail.is_empty(), "a stop says why");
    format!("{hang}; {detail}")
}

/// How long the activity book must keep an event for the watchdog and the
/// hang guard; `None` when both are off.
fn kept_for(
    policy: Option<&Policy>,
    guard: Option<&hang_guard::Guard>,
) -> Option<chrono::Duration> {
    let watchdog = policy.map(|p| p.hung.map_or(p.fallback, |h| h.check.max(p.fallback)));
    let hang = guard.map(|g| g.window);
    let longest = watchdog.into_iter().chain(hang).max()?;
    assert!(!longest.is_zero(), "a check that is on waits for something");
    Some(chrono::Duration::from_std(longest * 2).expect("minutes fit a duration"))
}

/// The failure `stage` settles with for the watchdog's `verdict`, acting on
/// an inspection, a long hold or a hung call as each asks.
async fn act_on(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    verdict: Verdict,
    now: Timestamp,
) -> Result<Option<Stop>, ArchonError> {
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(lead),
        "the stage's own lead"
    );
    match verdict {
        Verdict::Stalled {
            silent,
            engine_known,
        } => Ok(Some(Stop {
            reason: reason(silent, engine_known),
            check: Check::Watchdog,
        })),
        Verdict::Inspection => {
            let policy = Policy::of(&ctx.config.limits).expect("the watchdog read the inspection");
            let stop = inspection::clear(ctx, stage, lead, now).await?;
            Ok(stop.map(|reason| Stop::inspection(reason, policy.silence)))
        }
        Verdict::HeldLong { silent } => {
            inspection::escalate_held(ctx, stage, lead, silent).await?;
            Ok(None)
        }
        Verdict::Hung(hung) => {
            let limits = hung::Limits::of(&ctx.config.limits).expect("the watchdog read the call");
            let stop = hung::act(ctx, stage, lead, &hung, now).await?;
            let guard = hang_guard::Guard {
                window: limits.tool,
                tool: Some(limits),
            };
            Ok(stop.map(|stop| Stop::for_call(stop, hung, guard)))
        }
        Verdict::Healthy => Ok(None),
    }
}

/// Judge by the lead alone first, which costs no call; only a lead that
/// looks stalled has its tree and Aether's pulse read.
async fn judge_stage(
    ctx: &DaemonContext,
    policy: &Policy,
    lead: &AetherAgentId,
    waiting: bool,
    interruptible: bool,
    now: Timestamp,
) -> Result<Verdict, ArchonError> {
    let last_event = ctx.activity.newest(lead, &[], now);
    let hung_limits = policy.hung.filter(|_| interruptible);
    let quiet = hung_limits.map_or(policy.silence, |limits| limits.tool.min(policy.silence));
    if waiting || (now - last_event).to_std().unwrap_or(Duration::ZERO) < quiet {
        return Ok(Verdict::Healthy);
    }
    if !ctx.activity.may_read(lead, now) {
        return Ok(Verdict::Healthy);
    }
    let Some(pulse) = read_pulse(ctx, lead).await? else {
        return Ok(Verdict::Healthy);
    };
    let tree = Tree::read(ctx, lead).await?;
    let seen = ctx.activity.newest(lead, &tree.beneath, now);
    let reading = read_tree(now, seen, waiting, pulse);
    let verdict = judge(policy, &reading);
    match hung_limits {
        Some(limits) if verdict == Verdict::Healthy => {
            judge_hung(ctx, &limits, lead, &reading).await
        }
        _ => Ok(verdict),
    }
}

async fn read_pulse(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
) -> Result<Option<TreePulse>, ArchonError> {
    match ctx.backend.pulse(lead).await {
        Err(ArchonError::Unavailable(why)) => {
            tracing::info!(%lead, %why, "pulse unanswered; the next sweep looks again");
            Ok(None)
        }
        answer => answer,
    }
}

/// The hang of `lead`'s open tool call. Read only for a tree with an agent
/// `running`, nothing holding it, and nothing heard of it on archond's own
/// stream for the tool limit: Aether's lease renewals are no output.
async fn judge_hung(
    ctx: &DaemonContext,
    limits: &hung::Limits,
    lead: &AetherAgentId,
    reading: &Reading,
) -> Result<Verdict, ArchonError> {
    assert!(reading.heard <= reading.now, "heard before now");
    let quiet = (reading.now - reading.heard)
        .to_std()
        .unwrap_or(Duration::ZERO);
    let held = reading.waiting || reading.held || reading.inspection;
    if !reading.running || held || quiet < limits.tool {
        return Ok(Verdict::Healthy);
    }
    let call = match ctx.backend.open_tool_call(lead).await {
        Ok(call) => call,
        Err(error) if error.is_store() => return Err(error),
        // One refused read must not stop the sweep for every other stage.
        Err(error) => {
            tracing::warn!(%lead, %error, "open tool call unread; the next sweep looks again");
            return Ok(Verdict::Healthy);
        }
    };
    let hung = call.and_then(|call| hung::judge(limits, &call, reading.now));
    Ok(hung.map_or(Verdict::Healthy, Verdict::Hung))
}

/// The reading of a tree from archond's newest event of it, `seen`, and
/// what Aether reports.
fn read_tree(now: Timestamp, seen: Timestamp, waiting: bool, pulse: TreePulse) -> Reading {
    Reading {
        now,
        heard: seen.min(now),
        engine_alive: pulse.engine_alive,
        running: pulse.running,
        waiting,
        held: pulse.held,
        held_for_cause: pulse.held_for_cause,
        inspection: pulse.inspection,
    }
}

fn intent_key(stage: &StageRunId) -> String {
    format!("{INTENT_KEY_PREFIX}{stage}")
}

/// Record, before its cancel goes out, that archond stops `stage` for
/// `reason`, a stall or an escalation: the cancel's own events must not
/// settle it as cancelled.
pub(super) fn mark_intent(
    store: &mut Store,
    stage: &StageRunId,
    reason: &str,
) -> Result<(), ArchonError> {
    assert!(
        is_marked_stop(reason),
        "only the watchdog, the review round cap and a twice-parked lead mark: {reason}"
    );
    store.kv_set(&intent_key(stage), reason)
}

/// The escalation or twice-parked stop archond marked each of `stages` for, still
/// owed when its earlier cancel failed: no scan finds either again, unlike a stall.
pub(super) fn owed_stops(
    store: &Store,
    stages: &[StageRun],
) -> Result<Vec<(StageRunId, String)>, ArchonError> {
    let mut owed = Vec::new();
    for stage in stages {
        let Some(reason) = store.kv_get(&intent_key(&stage.id))? else {
            continue;
        };
        if is_escalation(&reason) || super::prose_turn::is_stop(&reason) {
            owed.push((stage.id.clone(), reason));
        }
    }
    assert!(owed.len() <= stages.len(), "one stop per stage");
    Ok(owed)
}

/// Whether archond already marked `stage` to stop for an escalation; a
/// stall's mark does not count, as the round cap replaces it.
pub(super) fn escalation_marked(store: &Store, stage: &StageRunId) -> Result<bool, ArchonError> {
    let marked = store.kv_get(&intent_key(stage))?;
    Ok(marked.is_some_and(|reason| is_escalation(&reason)))
}

fn is_escalation(reason: &str) -> bool {
    reason.starts_with(StageOutcome::ESCALATE_PREFIX)
}

/// Whether archond stops a stage for `reason`: a stall, an escalation, or a lead
/// that parked twice with its task open.
fn is_marked_stop(reason: &str) -> bool {
    is_stall(reason) || is_escalation(reason) || super::prose_turn::is_stop(reason)
}

/// The outcome `stage` settles with. A cancel archond caused is the stall's
/// infrastructure failure or the escalation it marked; an escalation also
/// overrides a result the agent gave before its cancel landed, since the
/// round cap had already stopped the stage. Any other outcome stands.
pub(super) fn intended(
    store: &Store,
    stage: &StageRunId,
    outcome: StageOutcome,
) -> Result<StageOutcome, ArchonError> {
    let Some(reason) = store.kv_get(&intent_key(stage))? else {
        return Ok(outcome);
    };
    assert!(!reason.is_empty(), "a marked stop names its reason");
    assert!(is_marked_stop(&reason), "a mark is a known stop: {reason}");
    let infra = is_stall(&reason);
    let cancelled = matches!(outcome, StageOutcome::Cancelled { .. });
    // Only an escalation overrides a result the agent gave before its cancel landed.
    if !is_escalation(&reason) && !cancelled {
        return Ok(outcome);
    }
    Ok(StageOutcome::Failed {
        error: reason,
        infra,
    })
}

/// The reason to stop `stage` for: an escalation already marked outlasts a
/// later stall, so the round cap's findings are never lost to the watchdog.
pub(super) fn prevailing(
    store: &Store,
    stage: &StageRunId,
    reason: &str,
) -> Result<String, ArchonError> {
    let marked = store.kv_get(&intent_key(stage))?;
    let reason = match marked {
        Some(escalation) if is_escalation(&escalation) => escalation,
        _ => reason.to_owned(),
    };
    assert!(
        is_marked_stop(&reason),
        "only a known stop stops a stage: {reason}"
    );
    Ok(reason)
}

/// Delete the `prefix` marks of stages that settled or no longer exist.
fn forget_settled(store: &mut Store, prefix: &str) -> Result<(), ArchonError> {
    assert!(prefix.ends_with(':'), "a stage mark's prefix ends its name");
    for (key, _) in store.kv_prefix(prefix)? {
        let raw = key.strip_prefix(prefix).expect("ranged by prefix");
        let id = StageRunId::parse(raw)
            .map_err(|e| ArchonError::Corrupt(format!("stage mark key {key}: {e}")))?;
        let settled = match store.stage_run(&id) {
            Ok(stage) => stage.state.is_terminal(),
            Err(ArchonError::NotFound(_)) => true,
            Err(error) => return Err(error),
        };
        if settled {
            store.kv_delete(&key)?;
        }
    }
    Ok(())
}

/// Whether an open question or gate holds `stage`, so its lead waits on an answer.
pub(super) async fn waits_on_answer(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<bool, ArchonError> {
    waits_on_answer_in(&*ctx.store.lock().await, stage)
}

pub(super) fn waits_on_answer_in(store: &Store, stage: &StageRun) -> Result<bool, ArchonError> {
    assert_eq!(
        stage.state,
        StageState::Running,
        "only a running stage waits"
    );
    let waiting = Waiting::read(store)?;
    Ok(waiting.holds_stage(stage) || waiting.holds_item(store, &stage.run)?)
}

/// The runs and items an operator gate or question holds open.
struct Waiting {
    /// Agents with an open question: one may have moved on to a later attempt.
    askers: BTreeSet<AetherAgentId>,
    runs: BTreeSet<PipelineRunId>,
    items: BTreeSet<QueueItemId>,
}

impl Waiting {
    fn read(store: &Store) -> Result<Self, ArchonError> {
        let askers = crate::clarifications::records(store, None, true)?
            .into_iter()
            .filter(|r| r.deadline > archon_core::now())
            .map(|r| r.agent)
            .collect();
        Ok(Self {
            askers,
            runs: store.open_gates()?.into_iter().map(|g| g.run).collect(),
            items: store
                .questions(true)?
                .into_iter()
                .filter_map(|q| q.item)
                .collect(),
        })
    }

    fn holds_stage(&self, stage: &StageRun) -> bool {
        assert_eq!(stage.state, StageState::Running);
        let asked = stage
            .aether_agent
            .as_ref()
            .is_some_and(|agent| self.askers.contains(agent));
        asked || self.runs.contains(&stage.run)
    }

    fn holds_item(&self, store: &Store, run: &PipelineRunId) -> Result<bool, ArchonError> {
        if self.items.is_empty() {
            return Ok(false);
        }
        let item = store.run(run)?.item;
        Ok(self.items.contains(&item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPPED: &str = "ESCALATE: the review failed 3 rounds";

    fn completed() -> StageOutcome {
        StageOutcome::Completed {
            summary: "done".into(),
            structured: None,
        }
    }

    #[test]
    fn an_escalation_overrides_any_outcome_and_a_stall_only_a_cancel() {
        let mut store = Store::open_in_memory().unwrap();
        let stage = StageRunId::new();
        let stalled = reason(Duration::from_secs(1800), true);
        mark_intent(&mut store, &stage, &stalled).unwrap();
        assert_eq!(intended(&store, &stage, completed()).unwrap(), completed());
        let cancelled = StageOutcome::Cancelled { reason: None };
        let StageOutcome::Failed { infra, .. } = intended(&store, &stage, cancelled).unwrap()
        else {
            panic!("a stall's cancel fails the stage");
        };
        assert!(infra, "a stall is an infrastructure failure");

        mark_intent(&mut store, &stage, CAPPED).unwrap();
        let own_failure = StageOutcome::Failed {
            error: "tests failed".into(),
            infra: false,
        };
        for outcome in [completed(), own_failure] {
            let settled = intended(&store, &stage, outcome).unwrap();
            let expected = StageOutcome::Failed {
                error: CAPPED.into(),
                infra: false,
            };
            assert_eq!(settled, expected, "the round cap already stopped it");
        }
    }

    #[test]
    fn a_stall_never_replaces_a_marked_escalation() {
        let mut store = Store::open_in_memory().unwrap();
        let stage = StageRunId::new();
        let stalled = reason(Duration::from_secs(1800), false);
        assert_eq!(prevailing(&store, &stage, &stalled).unwrap(), stalled);
        mark_intent(&mut store, &stage, CAPPED).unwrap();
        assert_eq!(prevailing(&store, &stage, &stalled).unwrap(), CAPPED);
        let later = "ESCALATE: a later cap";
        assert_eq!(prevailing(&store, &stage, later).unwrap(), CAPPED);
    }

    fn at(minutes: i64) -> Timestamp {
        "2026-10-01T00:00:00Z".parse::<Timestamp>().unwrap() + chrono::Duration::minutes(minutes)
    }

    fn policy() -> Policy {
        Policy::of(&LimitsConfig::default()).expect("on by default")
    }

    /// A `running` tree last heard of at minute 0, read at `silent_min`.
    fn reading(silent_min: i64, engine_alive: Option<bool>) -> Reading {
        Reading {
            now: at(silent_min),
            heard: at(0),
            engine_alive,
            running: true,
            waiting: false,
            held: false,
            held_for_cause: false,
            inspection: false,
        }
    }

    #[test]
    fn a_dead_engine_stalls_after_the_silence_and_not_before() {
        let p = policy();
        assert_eq!(judge(&p, &reading(19, Some(false))), Verdict::Healthy);
        let stalled = judge(&p, &reading(20, Some(false)));
        let silent = Duration::from_secs(20 * 60);
        assert_eq!(
            stalled,
            Verdict::Stalled {
                silent,
                engine_known: true
            }
        );
        assert_eq!(
            reason(silent, true),
            "agent stalled: no engine and no events for 20 min"
        );
    }

    #[test]
    fn a_turn_in_flight_never_stalls() {
        assert_eq!(
            judge(&policy(), &reading(600, Some(true))),
            Verdict::Healthy,
            "a live engine is a turn in flight"
        );
    }

    #[test]
    fn a_waiting_gate_question_or_approval_never_stalls() {
        let waiting = Reading {
            waiting: true,
            ..reading(600, Some(false))
        };
        assert_eq!(judge(&policy(), &waiting), Verdict::Healthy);
        assert_eq!(
            judge(
                &policy(),
                &Reading {
                    engine_alive: None,
                    ..waiting
                }
            ),
            Verdict::Healthy
        );
    }

    #[test]
    fn an_inspection_is_resumed_unless_the_operator_is_asked_something() {
        let blocked = Reading {
            inspection: true,
            running: false,
            ..reading(20, None)
        };
        assert_eq!(judge(&policy(), &blocked), Verdict::Inspection);
        let helper_at_work = Reading {
            now: at(19),
            ..blocked
        };
        assert_eq!(judge(&policy(), &helper_at_work), Verdict::Healthy);
        let deadline_moved = read_tree(
            at(20),
            at(0),
            false,
            TreePulse {
                last_event_at: Some(at(19)),
                inspection: true,
                ..TreePulse::default()
            },
        );
        assert_eq!(
            judge(&policy(), &deadline_moved),
            Verdict::Inspection,
            "Aether's clock restarts when archond moves a held deadline"
        );
        let held_too = Reading {
            held: true,
            held_for_cause: true,
            ..blocked
        };
        assert_eq!(judge(&policy(), &held_too), Verdict::Inspection);
        let asked = Reading {
            waiting: true,
            ..blocked
        };
        assert_eq!(judge(&policy(), &asked), Verdict::Healthy);
    }

    #[test]
    fn a_hold_with_no_named_cause_is_reported_after_the_fallback_and_never_stalls() {
        let p = policy();
        let held = |silent_min, held_for_cause| Reading {
            held: true,
            held_for_cause,
            ..reading(silent_min, Some(false))
        };
        assert_eq!(judge(&p, &held(44, false)), Verdict::Healthy);
        assert_eq!(
            judge(&p, &held(45, false)),
            Verdict::HeldLong {
                silent: Duration::from_secs(45 * 60)
            }
        );
        assert_eq!(
            judge(&p, &held(600, true)),
            Verdict::Healthy,
            "a usage limit or an approval lasts as long as it lasts"
        );
        let asked = Reading {
            waiting: true,
            ..held(600, false)
        };
        assert_eq!(judge(&p, &asked), Verdict::Healthy);
    }

    #[test]
    fn a_tree_with_no_running_agent_waits_on_its_wake() {
        let idle = Reading {
            running: false,
            ..reading(600, Some(false))
        };
        assert_eq!(judge(&policy(), &idle), Verdict::Healthy);
        assert_eq!(
            judge(
                &policy(),
                &Reading {
                    engine_alive: None,
                    ..idle
                }
            ),
            Verdict::Healthy
        );
    }

    #[test]
    fn without_the_engine_report_silence_alone_stalls_after_the_fallback() {
        let p = policy();
        assert_eq!(judge(&p, &reading(44, None)), Verdict::Healthy);
        let stalled = judge(&p, &reading(45, None));
        assert_eq!(
            stalled,
            Verdict::Stalled {
                silent: Duration::from_secs(45 * 60),
                engine_known: false
            }
        );
        assert!(
            reason(Duration::from_secs(45 * 60), false)
                .starts_with("agent stalled: no events for 45 min")
        );
    }

    #[test]
    fn aethers_pulse_reports_engine_state_but_its_event_time_does_not_count() {
        let pulse = TreePulse {
            engine_alive: Some(false),
            last_event_at: Some(at(15)),
            running: true,
            ..TreePulse::default()
        };
        let r = read_tree(at(30), at(0), false, pulse);
        assert_eq!(r.heard, at(0));
        assert_eq!(
            judge(&policy(), &r),
            Verdict::Stalled {
                silent: Duration::from_secs(1800),
                engine_known: true
            }
        );
        let held = read_tree(
            at(30),
            at(0),
            false,
            TreePulse {
                held: true,
                ..pulse
            },
        );
        assert!(
            held.held && !held.waiting,
            "Aether's hold is no operator wait"
        );
        assert_eq!(judge(&policy(), &held), Verdict::Healthy);
        let future = read_tree(at(30), at(31), false, pulse);
        assert_eq!(future.heard, at(30), "a skewed clock is clamped to now");
    }

    #[test]
    fn zero_minutes_turns_the_watchdog_off_and_the_fallback_never_undercuts_the_silence() {
        let mut limits = LimitsConfig {
            stall_minutes: 30,
            stall_fallback_minutes: 10,
            ..LimitsConfig::default()
        };
        let p = Policy::of(&limits).unwrap();
        assert_eq!(p.fallback, p.silence);
        limits.stall_minutes = 0;
        assert_eq!(Policy::of(&limits), None);
    }

    #[test]
    fn activity_tracks_the_newest_event_of_a_tree() {
        let book = Activity::default();
        let lead = AetherAgentId::parse("agt_01M5PSP3TDHS01R20WX39T6P5W").unwrap();
        let child = AetherAgentId::parse("agt_01M5PSP3TDHS01R20WX39T6P5X").unwrap();
        book.saw(&lead, at(0));
        book.saw(&child, at(3));
        book.saw(&lead, at(1));
        assert_eq!(
            book.newest(&lead, std::slice::from_ref(&child), at(10)),
            at(3)
        );
        assert_eq!(book.newest(&lead, &[], at(10)), at(1), "never older");
        book.saw(&child, at(4));
        assert_eq!(
            book.newest(&lead, std::slice::from_ref(&child), at(10)),
            at(4),
            "a child's end is the tree's newest event"
        );
        let stranger = AetherAgentId::parse("agt_01M5PSP3TDHS01R20WX39T6P5Y").unwrap();
        assert_eq!(
            book.newest(&stranger, &[], at(10)),
            at(10),
            "a lead never heard of starts its silence at the first look"
        );
        book.prune(at(2), &BTreeSet::from([&lead]));
        assert_eq!(
            book.newest(&lead, std::slice::from_ref(&child), at(11)),
            at(4),
            "the child's recent event is kept"
        );
        book.prune(at(5), &BTreeSet::from([&lead]));
        assert_eq!(
            book.newest(&lead, &[], at(12)),
            at(1),
            "a live lead keeps its silence"
        );
        assert_eq!(
            book.newest(&child, &[], at(12)),
            at(12),
            "the child's end was pruned"
        );
    }

    #[test]
    fn a_trees_pulse_is_read_at_most_once_a_minute_until_it_is_heard_from() {
        let book = Activity::default();
        let lead = AetherAgentId::parse("agt_01M5PSP3TDHS01R20WX39T6P5W").unwrap();
        assert!(book.may_read(&lead, at(30)));
        assert!(!book.may_read(&lead, at(30)), "read moments ago");
        assert!(book.may_read(&lead, at(31)), "a minute later");
        book.saw(&lead, at(31));
        assert!(
            book.may_read(&lead, at(31)),
            "an event makes the read stale"
        );
    }

    #[test]
    fn a_child_cap_has_its_own_read_even_when_the_watchdog_is_off() {
        let book = Activity::default();
        let lead = AetherAgentId::parse("agt_01M5PSP3TDHS01R20WX39T6P5W").unwrap();
        let before = at(30);
        let same_minute = before + chrono::Duration::seconds(30);
        assert!(book.may_read_cap(&lead, before));
        assert!(book.may_read_deadline(&lead, before));
        book.prune(same_minute, &BTreeSet::new());
        assert!(!book.may_read_cap(&lead, same_minute));
        assert!(book.may_read_cap(&lead, at(31)));
    }
}
