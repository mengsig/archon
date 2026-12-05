//! Reviewer admission under the hard 2-reviewer cap and the daemon's
//! `max_parallel_agents` cap. A reviewer blocked by the parallel-agent cap is
//! paused to wait for a slot (never cancelled, and never consumes the
//! 2-reviewer cap while waiting) and resumed in FIFO order as slots free.

use std::collections::BTreeSet;

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::run::StageRun;
use archon_pipeline::spec::MAX_REVIEWERS_PER_ATTEMPT;
use archon_queue::Store;
use serde::{Deserialize, Serialize};

use super::rounds;
use crate::context::DaemonContext;
use crate::resolve;

const WAITING_KEY: &str = "review_waiting";
const ACTIVE_KEY: &str = "review_active";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct WaitingReviewer {
    #[serde(default)]
    lead_waiting: bool,
    pub stage: StageRunId,
    pub lead: AetherAgentId,
    pub agent: AetherAgentId,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ActiveReviewer {
    #[serde(default)]
    idle: bool,
    stage: StageRunId,
    agent: AetherAgentId,
}

/// Admit a newly created direct `reviewer` child of `lead` for `stage`.
/// Returns `Some(reason)` only when the hard 2-reviewer cap is exceeded
/// (so the watchdog cancels that 3rd reviewer). When blocked by
/// `max_parallel_agents`, pauses `agent` in the waiting queue and returns `None`.
pub async fn on_reviewer_created(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    agent: &AetherAgentId,
) -> Result<Option<String>, ArchonError> {
    assert_ne!(lead, agent, "a reviewer is a child of its lead");
    assert!(
        !stage.state.is_terminal(),
        "only live stages admit reviewers"
    );
    let owed = ctx
        .runs
        .lock()
        .await
        .drivers
        .get(&stage.run)
        .and_then(|driver| {
            let spec = driver.spec();
            spec.stage(&stage.stage_id)
                .and_then(|stage| spec.review_duty(stage))
        })
        .map(|duty| duty.reviewers);
    let _queue = ctx.coordination.reviewer_admission.lock().await;
    let _rounds = ctx.coordination.review_rounds.hold(&stage.id).await;
    let cap = resolve::caps(ctx).await.max_parallel_agents as usize;
    let decision = {
        let mut store = ctx.store.lock().await;
        decide_admission(&mut store, stage, lead, agent, cap, owed)?
    };
    match decision {
        Decision::Admitted => Ok(None),
        Decision::Wait => {
            tracing::info!(stage = %stage.id, %agent, cap, "reviewer waiting for parallel-agent slot");
            ctx.backend.pause_agent(agent).await?;
            Ok(None)
        }
        Decision::Refuse(reason) => Ok(Some(reason)),
    }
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
    agent: &AetherAgentId,
    cap: usize,
    owed: Option<u32>,
) -> Result<Decision, ArchonError> {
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
        return Ok(Decision::Refuse(format!(
            "reviewer cap reached (max {MAX_REVIEWERS_PER_ATTEMPT} reviewers per stage attempt): \
             third reviewer request refused"
        )));
    }
    if let Some(reason) = level_refusal(store, &stage.id, agent, owed, &waiting)? {
        return Ok(Decision::Refuse(reason));
    }
    if waiting.is_empty()
        && slot_available(cap, live.len(), active.iter().filter(|a| !a.idle).count())
    {
        rounds::record_admitted(store, &stage.id, agent)?;
        active.push(ActiveReviewer {
            idle: false,
            stage: stage.id.clone(),
            agent: agent.clone(),
        });
        save_active(store, &active)?;
        save_waiting(store, &waiting)?;
        return Ok(Decision::Admitted);
    }
    waiting.push(WaitingReviewer {
        lead_waiting: false,
        stage: stage.id.clone(),
        lead: lead.clone(),
        agent: agent.clone(),
    });
    save_active(store, &active)?;
    save_waiting(store, &waiting)?;
    Ok(Decision::Wait)
}

fn level_refusal(
    store: &Store,
    stage: &StageRunId,
    agent: &AetherAgentId,
    owed: Option<u32>,
    waiting: &[WaitingReviewer],
) -> Result<Option<String>, ArchonError> {
    if owed == Some(0) {
        return Ok(Some("Review level none permits no reviewer.".into()));
    }
    if owed == Some(1) {
        let tally = rounds::load_from(store, stage)?;
        let another = tally
            .admitted_reviewers
            .iter()
            .any(|id| id != agent.as_str())
            || waiting.iter().any(|entry| &entry.stage == stage);
        if another
            && !tally
                .admitted_reviewers
                .iter()
                .any(|id| id == agent.as_str())
            && tally.escalations.is_empty()
            && store.kv_get(&super::restate::unable_key(stage))?.is_none()
        {
            return Ok(Some(
                "A second standard reviewer requires the first reviewer's escalation.".into(),
            ));
        }
    }
    Ok(None)
}

/// Release any slot held by `agent` (or remove it from the wait queue if it
/// ended while waiting) and resume waiting reviewers as slots open.
pub async fn on_reviewer_ended(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    let changed = {
        let _queue = ctx.coordination.reviewer_admission.lock().await;
        let mut store = ctx.store.lock().await;
        let mut active = load_active(&store)?;
        let mut waiting = load_waiting(&store)?;
        let before = (active.len(), waiting.len());
        active.retain(|a| a.agent != *agent);
        waiting.retain(|w| w.agent != *agent);
        let changed = (active.len(), waiting.len()) != before;
        if changed {
            save_active(&mut store, &active)?;
            save_waiting(&mut store, &waiting)?;
        }
        changed
    };
    if changed {
        admit_waiting(ctx).await?;
    }
    Ok(())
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
            let Some(first) = waiting.first() else {
                return Ok(());
            };
            let running_leads = live.len() - usize::from(first.lead_waiting);
            if !slot_available(
                cap,
                running_leads,
                active.iter().filter(|a| !a.idle).count(),
            ) {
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
    let full = rounds::additional_reviewer_exceeds_cap(
        &*ctx.store.lock().await,
        &entry.stage,
        &entry.agent,
    )?;
    if full {
        let reason = format!(
            "reviewer cap reached (max {MAX_REVIEWERS_PER_ATTEMPT} reviewers per stage attempt)"
        );
        ctx.backend.cancel(&entry.agent, &reason).await?;
    } else {
        ctx.backend.resume_agent(&entry.agent).await?;
    }
    let mut store = ctx.store.lock().await;
    if full {
        rounds::mark_reviewer_cap_hit(&mut store, &entry.stage)?;
    } else {
        rounds::record_admitted(&mut store, &entry.stage, &entry.agent)?;
        let mut active = prune_active(load_active(&store)?, &live_stage_ids(&store)?);
        active.push(ActiveReviewer {
            idle: false,
            stage: entry.stage.clone(),
            agent: entry.agent.clone(),
        });
        save_active(&mut store, &active)?;
    }
    let mut waiting = load_waiting(&store)?;
    assert_eq!(waiting.first(), Some(entry), "only the head is resumed");
    waiting.remove(0);
    save_waiting(&mut store, &waiting)
}

// A lead waiting for a queued child can lend it its execution slot, including at cap one.
fn mark_waiting_lead(
    store: &mut Store,
    agent: &AetherAgentId,
    idle: bool,
) -> Result<bool, ArchonError> {
    let mut queue = load_waiting(store)?;
    let mut changed = false;
    for entry in queue
        .iter_mut()
        .filter(|entry| entry.lead == *agent && entry.lead_waiting != idle)
    {
        entry.lead_waiting = idle;
        changed = true;
    }
    if changed {
        save_waiting(store, &queue)?;
    }
    Ok(changed)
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
        on_reviewer_created(ctx, &stage, lead, agent).await?;
    }
    Ok(())
}

pub(crate) fn active_slots(store: &Store) -> Result<u32, ArchonError> {
    let active = load_active(store)?;
    if active.is_empty() {
        return Ok(0);
    }
    Ok(prune_active(active, &live_stage_ids(store)?)
        .iter()
        .filter(|entry| !entry.idle)
        .count() as u32)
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
