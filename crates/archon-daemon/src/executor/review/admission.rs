//! Reviewer admission under the hard 2-reviewer cap and the daemon's
//! `max_parallel_agents` cap. A reviewer blocked by the parallel-agent cap is
//! paused to wait for a slot (never cancelled, and never consumes the
//! 2-reviewer cap while waiting) and resumed in FIFO order as slots free.

pub(super) mod replacement;

use replacement::Replacement;
use std::collections::BTreeSet;

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::model::ModelRef;
use archon_core::ports::DescendantState;
use archon_core::run::StageRun;
use archon_pipeline::spec::MAX_REVIEWERS_PER_ATTEMPT;
use archon_queue::Store;
use serde::{Deserialize, Serialize};

use super::rounds;
use crate::context::DaemonContext;
use crate::resolve;

const WAITING_KEY: &str = "review_waiting";
const IDLE_LEADS_KEY: &str = "review_idle_stages";
const ACTIVE_KEY: &str = "review_active";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct WaitingReviewer {
    pub stage: StageRunId,
    pub lead: AetherAgentId,
    pub agent: AetherAgentId,
    #[serde(default)]
    paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ActiveReviewer {
    #[serde(default)]
    idle: bool,
    stage: StageRunId,
    agent: AetherAgentId,
}

/// Admit a newly created direct `reviewer` child of `lead` for `stage`.
/// Returns a refusal for the watchdog. When blocked by the parallel-agent cap,
/// pauses the reviewer in the waiting queue and returns `None`.
pub async fn on_reviewer_created(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    agent: &AetherAgentId,
    model: Option<&ModelRef>,
) -> Result<Option<String>, ArchonError> {
    assert_ne!(lead, agent, "a reviewer is a child of its lead");
    assert!(
        !stage.state.is_terminal(),
        "only live stages admit reviewers"
    );
    let owed = reviewers_owed(ctx, stage).await;
    let queue = ctx.coordination.reviewer_admission.lock().await;
    if discard_terminal_admission(ctx, stage, agent).await? {
        drop(queue);
        admit_waiting(ctx).await?;
        return Ok(None);
    }
    let ended = if owed == Some(1) {
        replacement::recount_terminal_owner(ctx, stage, lead, agent).await?
    } else {
        None
    };
    let rounds = ctx.coordination.review_rounds.hold(&stage.id).await;
    let cap = resolve::caps(ctx).await.max_parallel_agents as usize;
    let binding = Replacement::for_admission(ctx, stage, agent, ended.as_ref()).await?;
    let decision = decide_admission(
        &mut *ctx.store.lock().await,
        stage,
        lead,
        (agent, model),
        cap,
        (owed, binding.as_ref()),
    )?;
    if let Decision::Refuse(reason) = decision {
        return Ok(Some(reason));
    }
    let waiting = matches!(decision, Decision::Wait);
    let terminal = binding.is_some() && reviewer_ended(ctx, stage, agent).await?;
    let handoff = if terminal {
        settle_terminal_admission(&mut *ctx.store.lock().await, stage, agent)
    } else {
        finish_admission(ctx, stage, agent, waiting, binding.as_ref()).await
    };
    drop(rounds);
    drop(queue);
    if let Err(error) = handoff {
        if !ended_after_refusal(ctx, stage, agent, &error).await? {
            return Err(error);
        }
        on_reviewer_ended(ctx, agent).await?;
    } else if waiting || terminal {
        admit_waiting(ctx).await?;
    }
    Ok(None)
}

fn settle_terminal_admission(
    store: &mut Store,
    stage: &StageRun,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    rounds::record_admitted(store, &stage.id, agent)?;
    remove_reviewer(store, &stage.id, agent)
}

async fn discard_terminal_admission(
    ctx: &DaemonContext,
    stage: &StageRun,
    candidate: &AetherAgentId,
) -> Result<bool, ArchonError> {
    let _rounds = ctx.coordination.review_rounds.hold(&stage.id).await;
    let (tally, queued) = {
        let store = ctx.store.lock().await;
        let queued = load_waiting(&store)?
            .iter()
            .any(|entry| entry.agent == *candidate);
        (rounds::load_from(&store, &stage.id)?, queued)
    };
    let admitted = &tally.admitted_reviewers;
    let waiter = tally
        .replacement
        .filter(|binding| !admitted.contains(&binding.successor));
    let terminal = if queued
        || admitted.iter().any(|agent| agent == candidate.as_str())
        || waiter
            .as_ref()
            .is_some_and(|binding| binding.successor == candidate.as_str())
    {
        candidate.clone()
    } else if let Some(binding) = waiter {
        assert_ne!(binding.owner, binding.successor);
        assert!(admitted.contains(&binding.owner));
        AetherAgentId::parse(&binding.successor)?
    } else {
        return Ok(false);
    };
    if !reviewer_ended(ctx, stage, &terminal).await? {
        return Ok(false);
    }
    remove_reviewer(&mut *ctx.store.lock().await, &stage.id, &terminal)?;
    Ok(terminal == *candidate)
}

async fn finish_admission(
    ctx: &DaemonContext,
    stage: &StageRun,
    agent: &AetherAgentId,
    waiting: bool,
    replacement: Option<&Replacement>,
) -> Result<(), ArchonError> {
    assert!(
        stage
            .aether_agent
            .as_ref()
            .is_some_and(|lead| lead != agent)
    );
    assert!(!stage.state.is_terminal());
    if waiting {
        tracing::info!(stage = %stage.id, %agent, "reviewer waiting for parallel-agent slot");
        pause_waiter(ctx, &stage.id, agent).await?;
    }
    match replacement {
        Some(binding) => binding.handoff(ctx, stage, agent).await,
        None => send_review_context(ctx, stage, agent).await,
    }
}

pub(super) async fn reviewers_owed(ctx: &DaemonContext, stage: &StageRun) -> Option<u32> {
    let runs = ctx.runs.lock().await;
    let spec = runs.drivers.get(&stage.run)?.spec();
    let spec_stage = spec.stage(&stage.stage_id)?;
    spec.review_duty(spec_stage).map(|duty| duty.reviewers)
}

enum Decision {
    Admitted,
    Wait,
    Refuse(String),
}

fn decide_admission(
    store: &mut Store,
    stage: &StageRun,
    lead: &AetherAgentId,
    (agent, model): (&AetherAgentId, Option<&ModelRef>),
    cap: usize,
    (owed, replacement): (Option<u32>, Option<&Replacement>),
) -> Result<Decision, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    assert_ne!(lead, agent);
    let live = live_stage_ids(store)?;
    let mut active = prune_active(load_active(store)?, &live);
    let mut waiting = prune_waiting(load_waiting(store)?, &live);
    if active.iter().any(|a| a.agent == *agent && !a.idle) {
        return Ok(Decision::Admitted);
    }
    if waiting.iter().any(|w| w.agent == *agent) {
        return Ok(Decision::Wait);
    }
    active.retain(|entry| entry.agent != *agent);
    if rounds::additional_reviewer_exceeds_cap(store, &stage.id, agent)? {
        rounds::mark_reviewer_cap_hit(store, &stage.id)?;
        let why = format!(
            "reviewer cap reached (max {MAX_REVIEWERS_PER_ATTEMPT} reviewers per stage attempt): third reviewer request refused"
        );
        return Ok(Decision::Refuse(why));
    }
    if let Some(binding) = replacement {
        if let Some(why) = binding.reserve(store, stage, model)? {
            return Ok(Decision::Refuse(why));
        }
        active.retain(|entry| entry.stage != stage.id || entry.agent.as_str() != binding.owner);
    } else if let Some(reason) = level_refusal(store, stage, agent, model, owed, &waiting)? {
        return Ok(Decision::Refuse(reason));
    }
    if waiting.is_empty() && reviewer_slot_available(store, &live, &active, &stage.id, cap)? {
        rounds::record_admitted(store, &stage.id, agent)?;
        active.push(ActiveReviewer {
            idle: false,
            stage: stage.id.clone(),
            agent: agent.clone(),
        });
        save_admission(store, &active, &waiting)?;
        return Ok(Decision::Admitted);
    }
    waiting.push(WaitingReviewer {
        stage: stage.id.clone(),
        lead: lead.clone(),
        agent: agent.clone(),
        paused: false,
    });
    save_admission(store, &active, &waiting)?;
    Ok(Decision::Wait)
}

fn level_refusal(
    store: &Store,
    stage: &StageRun,
    agent: &AetherAgentId,
    model: Option<&ModelRef>,
    owed: Option<u32>,
    waiting: &[WaitingReviewer],
) -> Result<Option<String>, ArchonError> {
    if owed == Some(0) {
        return Ok(Some("Review level none permits no reviewer.".into()));
    }
    let tally = rounds::load_from(store, &stage.id)?;
    let admitted = &tally.admitted_reviewers;
    if admitted.iter().any(|id| id == agent.as_str()) {
        return Ok(None);
    }
    if admitted.is_empty() && !waiting.iter().any(|e| e.stage == stage.id) {
        return Ok(None);
    }
    if tally
        .replacement
        .as_ref()
        .is_some_and(|binding| binding.successor != agent.as_str())
    {
        return Ok(Some(
            "A replacement reviewer is already waiting for a slot.".into(),
        ));
    }
    if super::record::issued_successor_contract(store, stage)?
        || store
            .kv_get(&super::restate::unable_key(&stage.id))?
            .is_some()
    {
        return Ok(None);
    }
    if let Some(escalation) = tally.escalations.first() {
        return escalation_model_refusal(store, model, &escalation.request.model);
    }
    if owed == Some(1) {
        return Ok(Some(
            "A second standard reviewer requires the first reviewer's escalation.".into(),
        ));
    }
    if owed == Some(2) && tally.reports.is_empty() && !tally.terminal_unreadable_owner() {
        return Ok(Some(
            "Start the second strict reviewer after the first reviewer's initial findings arrive."
                .into(),
        ));
    }
    Ok(None)
}

fn escalation_model_refusal(
    store: &Store,
    model: Option<&ModelRef>,
    requested: &str,
) -> Result<Option<String>, ArchonError> {
    let requested: ModelRef = requested
        .parse()
        .map_err(|e| ArchonError::Corrupt(format!("stored escalation model: {e}")))?;
    let catalog = store.model_catalog();
    let requested_model = model.is_some_and(|actual| {
        catalog.canonical_alias(actual) == catalog.canonical_alias(&requested)
    });
    Ok((!requested_model)
        .then(|| format!("Start the second reviewer on the requested model {requested}.")))
}

async fn send_review_context(
    ctx: &DaemonContext,
    stage: &StageRun,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    let store = ctx.store.lock().await;
    let tally = rounds::load_from(&store, &stage.id)?;
    let Some(first) = tally.reports.first().filter(|r| r.agent != agent.as_str()) else {
        return Ok(());
    };
    let workspace = store.run(&stage.run)?.workspace;
    drop(store);
    let findings: Vec<_> = first
        .findings
        .iter()
        .enumerate()
        .map(|(i, f)| (format!("{}:{}", first.agent, i + 1), f.description.as_str()))
        .collect();
    let refs: Vec<_> = findings
        .iter()
        .map(|(id, text)| (id.as_str(), *text))
        .collect();
    let list = if refs.is_empty() {
        "No findings.".into()
    } else {
        super::handoff::findings(&workspace, &refs)?
    };
    let note = format!(
        "Initial findings from {}. Review your assigned focus and give your own findings.\n\n{list}",
        first.agent
    );
    super::rounds::tell(
        ctx,
        agent,
        &note,
        &format!("review-handoff:{}:{agent}", stage.id),
    )
    .await?;
    Ok(())
}

/// Release a terminal agent's slot and resume waiting reviewers as slots open.
pub async fn on_reviewer_ended(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    {
        let _queue = ctx.coordination.reviewer_admission.lock().await;
        let stage = {
            let store = ctx.store.lock().await;
            let active = load_active(&store)?;
            let waiting = load_waiting(&store)?;
            let stage = active
                .iter()
                .find(|entry| entry.agent == *agent)
                .map(|entry| &entry.stage)
                .or_else(|| {
                    waiting
                        .iter()
                        .find(|entry| entry.agent == *agent)
                        .map(|entry| &entry.stage)
                });
            let Some(stage) = stage else {
                return Ok(());
            };
            store.stage_run(stage)?
        };
        if !reviewer_ended(ctx, &stage, agent).await? {
            return Ok(());
        }
        let _rounds = ctx.coordination.review_rounds.hold(&stage.id).await;
        remove_reviewer(&mut *ctx.store.lock().await, &stage.id, agent)?;
    }
    admit_waiting(ctx).await
}

async fn reviewer_ended(
    ctx: &DaemonContext,
    stage: &StageRun,
    agent: &AetherAgentId,
) -> Result<bool, ArchonError> {
    if let Some(lead) = &stage.aether_agent {
        assert_ne!(lead, agent, "a stage lead has no reviewer slot");
        let children = ctx.backend.descendants(lead).await?;
        if let Some(child) =
            super::direct_reviewers(lead, &children).find(|child| child.agent == *agent)
        {
            return Ok(child.state != DescendantState::Live);
        }
    }
    ctx.backend.is_stopped(agent).await
}

async fn ended_after_refusal(
    ctx: &DaemonContext,
    stage: &StageRun,
    agent: &AetherAgentId,
    error: &ArchonError,
) -> Result<bool, ArchonError> {
    if !matches!(
        error,
        ArchonError::Aether(_)
            | ArchonError::Invalid(_)
            | ArchonError::InvalidTransition(_)
            | ArchonError::NotFound(_)
    ) || !reviewer_ended(ctx, stage, agent).await?
    {
        return Ok(false);
    }
    tracing::info!(stage = %stage.id, %agent, %error, "reviewer ended during admission");
    Ok(true)
}

fn remove_reviewer(
    store: &mut Store,
    stage: &StageRunId,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    let mut active = load_active(store)?;
    let mut waiting = load_waiting(store)?;
    assert!(
        active
            .iter()
            .all(|entry| entry.agent != *agent || entry.stage == *stage)
    );
    assert!(
        waiting
            .iter()
            .all(|entry| entry.agent != *agent || entry.stage == *stage)
    );
    active.retain(|entry| entry.agent != *agent);
    waiting.retain(|entry| entry.agent != *agent);
    rounds::record_ended(store, stage, agent)?;
    Replacement::retire(store, stage, agent)?;
    save_admission(store, &active, &waiting)
}

/// Resume waiting reviewers in FIFO order while parallel-agent slots are free.
pub async fn admit_waiting(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let _queue = ctx.coordination.reviewer_admission.lock().await;
    let cap = resolve::caps(ctx).await.max_parallel_agents as usize;
    loop {
        let next = {
            let mut store = ctx.store.lock().await;
            let waiting = load_waiting(&store)?;
            if waiting.is_empty() {
                return Ok(());
            }
            let live = live_stage_ids(&store)?;
            let waiting = prune_waiting(waiting, &live);
            save_waiting(&mut store, &waiting)?;
            let active = prune_active(load_active(&store)?, &live);
            if waiting.is_empty() {
                return Ok(());
            }
            if !reviewer_slot_available(&store, &live, &active, &waiting[0].stage, cap)? {
                return Ok(());
            }
            waiting.into_iter().next()
        };
        let Some(entry) = next else {
            return Ok(());
        };
        resume_waiter(ctx, &entry).await?;
    }
}

async fn resume_waiter(ctx: &DaemonContext, entry: &WaitingReviewer) -> Result<(), ArchonError> {
    let _rounds = ctx.coordination.review_rounds.hold(&entry.stage).await;
    let stage = ctx.store.lock().await.stage_run(&entry.stage)?;
    if stage.state.is_terminal() || reviewer_ended(ctx, &stage, &entry.agent).await? {
        return remove_reviewer(&mut *ctx.store.lock().await, &entry.stage, &entry.agent);
    }
    let full = rounds::additional_reviewer_exceeds_cap(
        &*ctx.store.lock().await,
        &entry.stage,
        &entry.agent,
    )?;
    let resumed = if full {
        let reason = format!(
            "reviewer cap reached (max {MAX_REVIEWERS_PER_ATTEMPT} reviewers per stage attempt)"
        );
        ctx.backend.cancel(&entry.agent, &reason).await
    } else {
        prepare_waiter(ctx, &stage, entry).await
    };
    if let Err(error) = resumed {
        if !ended_after_refusal(ctx, &stage, &entry.agent, &error).await? {
            return Err(error);
        }
        return remove_reviewer(&mut *ctx.store.lock().await, &entry.stage, &entry.agent);
    }
    let mut store = ctx.store.lock().await;
    let mut active = prune_active(load_active(&store)?, &live_stage_ids(&store)?);
    if full {
        rounds::mark_reviewer_cap_hit(&mut store, &entry.stage)?;
        Replacement::retire(&mut store, &entry.stage, &entry.agent)?;
    } else {
        rounds::record_admitted(&mut store, &entry.stage, &entry.agent)?;
        assert!(active.iter().all(|active| active.agent != entry.agent));
        active.push(ActiveReviewer {
            idle: false,
            stage: entry.stage.clone(),
            agent: entry.agent.clone(),
        });
    }
    let mut waiting = load_waiting(&store)?;
    assert_eq!(
        waiting.first().map(|head| &head.agent),
        Some(&entry.agent),
        "only the head is resumed"
    );
    waiting.remove(0);
    save_admission(&mut store, &active, &waiting)
}

async fn prepare_waiter(
    ctx: &DaemonContext,
    stage: &StageRun,
    entry: &WaitingReviewer,
) -> Result<(), ArchonError> {
    assert_eq!(stage.id, entry.stage);
    assert_eq!(stage.aether_agent.as_ref(), Some(&entry.lead));
    pause_waiter(ctx, &entry.stage, &entry.agent).await?;
    let binding = Replacement::load(&*ctx.store.lock().await, stage)?;
    if let Some(binding) = binding.filter(|binding| binding.successor == entry.agent.as_str()) {
        binding.handoff(ctx, stage, &entry.agent).await?;
    }
    ctx.backend.resume_agent(&entry.agent).await
}

async fn pause_waiter(
    ctx: &DaemonContext,
    stage: &StageRunId,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    let mut waiting = load_waiting(&*ctx.store.lock().await)?;
    let entry = waiting
        .iter_mut()
        .find(|entry| entry.agent == *agent)
        .expect("queue holds the waiter");
    assert_eq!(&entry.stage, stage);
    assert_ne!(entry.lead, entry.agent);
    if !entry.paused {
        ctx.backend.pause_agent(agent).await?;
        entry.paused = true;
        save_waiting(&mut *ctx.store.lock().await, &waiting)?;
    }
    Ok(())
}

fn idle_leads(store: &Store, live: &BTreeSet<StageRunId>) -> Result<Vec<StageRunId>, ArchonError> {
    let mut idle: Vec<StageRunId> = load_json(store, IDLE_LEADS_KEY)?;
    idle.retain(|id| live.contains(id));
    Ok(idle)
}

fn mark_waiting_lead(
    store: &mut Store,
    agent: &AetherAgentId,
    idle: bool,
) -> Result<bool, ArchonError> {
    let Some(stage) = store
        .stage_run_by_agent(agent)?
        .filter(|stage| !stage.state.is_terminal())
    else {
        return Ok(false);
    };
    let mut stages = idle_leads(store, &live_stage_ids(store)?)?;
    if stages.contains(&stage.id) == idle {
        return Ok(false);
    }
    if idle {
        stages.push(stage.id);
    } else {
        stages.retain(|id| *id != stage.id);
    }
    save_json(store, IDLE_LEADS_KEY, &stages)?;
    Ok(true)
}

/// Between rounds, an admitted reviewer keeps its identity and releases its execution slot.
pub(crate) async fn reviewer_waits(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    {
        let _queue = ctx.coordination.reviewer_admission.lock().await;
        let mut store = ctx.store.lock().await;
        let mut active = load_active(&store)?;
        if let Some(entry) = active
            .iter_mut()
            .find(|entry| entry.agent == *agent && !entry.idle)
        {
            entry.idle = true;
            save_active(&mut store, &active)?;
        } else if !mark_waiting_lead(&mut store, agent, true)? {
            return Ok(());
        }
    }
    admit_waiting(ctx).await
}

pub(crate) async fn reviewer_wakes(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    let stage = {
        let _queue = ctx.coordination.reviewer_admission.lock().await;
        let mut store = ctx.store.lock().await;
        mark_waiting_lead(&mut store, agent, false)?;
        let Some(entry) = load_active(&store)?
            .into_iter()
            .find(|entry| entry.agent == *agent && entry.idle)
        else {
            return Ok(());
        };
        store.stage_run(&entry.stage)?
    };
    if !stage.state.is_terminal()
        && let Some(lead) = &stage.aether_agent
    {
        on_reviewer_created(ctx, &stage, lead, agent, None).await?;
    }
    Ok(())
}

pub(crate) fn active_slots(store: &Store, running: u32) -> Result<u32, ArchonError> {
    let active = load_active(store)?;
    if active.is_empty() {
        return Ok(running);
    }
    let live = live_stage_ids(store)?;
    let active = prune_active(active, &live);
    let occupied = occupied_lead_slots(store, &live, &active, None)?;
    let parked = (live.len() - occupied) as u32;
    let reviewers = active.iter().filter(|entry| !entry.idle).count() as u32;
    Ok(running.saturating_sub(parked) + reviewers)
}

fn occupied_lead_slots(
    store: &Store,
    live: &BTreeSet<StageRunId>,
    active: &[ActiveReviewer],
    candidate: Option<&StageRunId>,
) -> Result<usize, ArchonError> {
    let parked = idle_leads(store, live)?
        .into_iter()
        .filter(|stage| {
            candidate == Some(stage)
                || active
                    .iter()
                    .any(|reviewer| !reviewer.idle && reviewer.stage == *stage)
        })
        .count();
    Ok(live.len() - parked)
}

fn reviewer_slot_available(
    store: &Store,
    live: &BTreeSet<StageRunId>,
    active: &[ActiveReviewer],
    stage: &StageRunId,
    cap: usize,
) -> Result<bool, ArchonError> {
    let leads = occupied_lead_slots(store, live, active, Some(stage))?;
    let reviewers = active.iter().filter(|reviewer| !reviewer.idle).count();
    Ok(slot_available(cap, leads, reviewers))
}

/// Whether a reviewer can start immediately without exceeding `cap`.
fn slot_available(cap: usize, live_stages: usize, active_reviewers: usize) -> bool {
    cap == 0 || live_stages.saturating_add(active_reviewers) < cap
}

fn live_stage_ids(store: &Store) -> Result<BTreeSet<StageRunId>, ArchonError> {
    Ok(store.live_stage_runs()?.into_iter().map(|s| s.id).collect())
}

fn prune_active(mut list: Vec<ActiveReviewer>, live: &BTreeSet<StageRunId>) -> Vec<ActiveReviewer> {
    list.retain(|entry| live.contains(&entry.stage));
    list
}

fn prune_waiting(
    mut list: Vec<WaitingReviewer>,
    live: &BTreeSet<StageRunId>,
) -> Vec<WaitingReviewer> {
    list.retain(|entry| live.contains(&entry.stage));
    list
}

fn load_active(store: &Store) -> Result<Vec<ActiveReviewer>, ArchonError> {
    load_json(store, ACTIVE_KEY)
}

fn save_active(store: &mut Store, list: &[ActiveReviewer]) -> Result<(), ArchonError> {
    save_json(store, ACTIVE_KEY, list)
}

fn load_waiting(store: &Store) -> Result<Vec<WaitingReviewer>, ArchonError> {
    load_json(store, WAITING_KEY)
}

fn save_waiting(store: &mut Store, list: &[WaitingReviewer]) -> Result<(), ArchonError> {
    save_json(store, WAITING_KEY, list)
}

fn save_admission(
    store: &mut Store,
    active: &[ActiveReviewer],
    waiting: &[WaitingReviewer],
) -> Result<(), ArchonError> {
    debug_assert!(waiting.iter().all(|entry| entry.lead != entry.agent));
    let active = (!active.is_empty())
        .then(|| serde_json::to_string(active))
        .transpose()?;
    let waiting = (!waiting.is_empty())
        .then(|| serde_json::to_string(waiting))
        .transpose()?;
    let mut set = Vec::new();
    let mut delete = Vec::new();
    for (key, value) in [
        (ACTIVE_KEY, active.as_deref()),
        (WAITING_KEY, waiting.as_deref()),
    ] {
        if let Some(raw) = value {
            set.push((key, raw));
        } else {
            delete.push(key);
        }
    }
    store.kv_update(&set, &delete)
}

fn load_json<T: for<'de> Deserialize<'de>>(
    store: &Store,
    key: &str,
) -> Result<Vec<T>, ArchonError> {
    let Some(raw) = store.kv_get(key)? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("kv {key} = {raw:?}: {e}")))
}

fn save_json<T: Serialize>(store: &mut Store, key: &str, list: &[T]) -> Result<(), ArchonError> {
    if list.is_empty() {
        store.kv_delete(key)
    } else {
        store.kv_set(key, &serde_json::to_string(list)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_math_includes_stage_leads_and_active_reviewers() {
        assert!(slot_available(0, 10, 5), "cap 0 is unlimited");
        assert!(!slot_available(1, 1, 0), "the lead occupies the only slot");
        assert!(
            !slot_available(1, 1, 1),
            "second reviewer waits when cap is 1"
        );
        assert!(
            !slot_available(2, 2, 0),
            "two live stages fill cap 2 so reviewer waits"
        );
        assert!(
            slot_available(2, 1, 0),
            "once second stage finishes, slot is free"
        );
        assert!(
            !slot_available(2, 1, 1),
            "stage + active reviewer fill cap 2 so 2nd reviewer waits"
        );
    }
}
