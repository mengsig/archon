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
    pub stage: StageRunId,
    pub lead: AetherAgentId,
    pub agent: AetherAgentId,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ActiveReviewer {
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
    assert!(!stage.state.is_terminal(), "only live stages admit reviewers");
    let cap = resolve::caps(ctx).await.max_parallel_agents as usize;
    let decision = {
        let mut store = ctx.store.lock().await;
        decide_admission(&mut store, stage, lead, agent, cap)?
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
) -> Result<Decision, ArchonError> {
    let live = live_stage_ids(store)?;
    let mut active = prune_active(load_active(store)?, &live);
    let mut waiting = prune_waiting(load_waiting(store)?, &live);
    if active.iter().any(|a| a.agent == *agent) {
        return Ok(Decision::Admitted);
    }
    if waiting.iter().any(|w| w.agent == *agent) {
        return Ok(Decision::Wait);
    }
    let admitted = rounds::admitted_count(store, &stage.id)?;
    if admitted >= MAX_REVIEWERS_PER_ATTEMPT {
        rounds::mark_reviewer_cap_hit(store, &stage.id)?;
        return Ok(Decision::Refuse(format!(
            "reviewer cap reached (max {MAX_REVIEWERS_PER_ATTEMPT} reviewers per stage attempt): \
             third reviewer request refused"
        )));
    }
    if slot_available(cap, live.len(), active.len()) {
        rounds::record_admitted(store, &stage.id, agent)?;
        active.push(ActiveReviewer {
            stage: stage.id.clone(),
            agent: agent.clone(),
        });
        save_active(store, &active)?;
        save_waiting(store, &waiting)?;
        return Ok(Decision::Admitted);
    }
    waiting.push(WaitingReviewer {
        stage: stage.id.clone(),
        lead: lead.clone(),
        agent: agent.clone(),
    });
    save_active(store, &active)?;
    save_waiting(store, &waiting)?;
    Ok(Decision::Wait)
}

/// Release any slot held by `agent` (or remove it from the wait queue if it
/// ended while waiting) and resume waiting reviewers as slots open.
pub async fn on_reviewer_ended(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    let changed = {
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
    let cap = resolve::caps(ctx).await.max_parallel_agents as usize;
    let (to_resume, to_cancel) = {
        let mut store = ctx.store.lock().await;
        let live = live_stage_ids(&store)?;
        let mut active = prune_active(load_active(&store)?, &live);
        let mut waiting = prune_waiting(load_waiting(&store)?, &live);
        let mut to_resume = Vec::new();
        let mut to_cancel = Vec::new();
        while !waiting.is_empty() && slot_available(cap, live.len(), active.len()) {
            let entry = waiting.remove(0);
            if rounds::admitted_count(&store, &entry.stage)? >= MAX_REVIEWERS_PER_ATTEMPT {
                rounds::mark_reviewer_cap_hit(&mut store, &entry.stage)?;
                to_cancel.push(entry.agent);
                continue;
            }
            rounds::record_admitted(&mut store, &entry.stage, &entry.agent)?;
            active.push(ActiveReviewer {
                stage: entry.stage.clone(),
                agent: entry.agent.clone(),
            });
            to_resume.push(entry);
        }
        save_active(&mut store, &active)?;
        save_waiting(&mut store, &waiting)?;
        (to_resume, to_cancel)
    };
    for agent in to_cancel {
        let reason = format!(
            "reviewer cap reached (max {MAX_REVIEWERS_PER_ATTEMPT} reviewers per stage attempt)"
        );
        if let Err(error) = ctx.backend.cancel(&agent, &reason).await {
            tracing::warn!(%agent, %error, "could not cancel over-cap waiting reviewer");
        }
    }
    let mut requeue = Vec::new();
    for entry in to_resume {
        tracing::info!(agent = %entry.agent, "admitting waiting reviewer as slot freed");
        if let Err(error) = ctx.backend.resume_agent(&entry.agent).await {
            tracing::warn!(agent = %entry.agent, %error, "could not resume waiting reviewer");
            if crate::executor::resume::unanswered(&error) {
                requeue.push(entry);
            }
        }
    }
    if !requeue.is_empty() {
        let mut store = ctx.store.lock().await;
        let mut active = load_active(&store)?;
        let mut waiting = load_waiting(&store)?;
        for entry in requeue.into_iter().rev() {
            active.retain(|a| a.agent != entry.agent);
            if !waiting.iter().any(|w| w.agent == entry.agent) {
                waiting.insert(0, entry);
            }
        }
        save_active(&mut store, &active)?;
        save_waiting(&mut store, &waiting)?;
    }
    Ok(())
}

/// Whether a reviewer can start immediately without exceeding `cap`.
/// A lone running stage with no active reviewers is always allowed one reviewer
/// so `max_parallel_agents = 1` cannot deadlock.
fn slot_available(cap: usize, live_stages: usize, active_reviewers: usize) -> bool {
    if cap == 0 {
        return true;
    }
    if live_stages <= 1 && active_reviewers == 0 {
        return true;
    }
    live_stages.saturating_add(active_reviewers) < cap
}

fn live_stage_ids(store: &Store) -> Result<BTreeSet<StageRunId>, ArchonError> {
    Ok(store
        .live_stage_runs()?
        .into_iter()
        .map(|s| s.id)
        .collect())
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

fn load_json<T: for<'de> Deserialize<'de>>(store: &Store, key: &str) -> Result<Vec<T>, ArchonError> {
    let Some(raw) = store.kv_get(key)? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("kv {key} = {raw:?}: {e}")))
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
    fn slot_math_blocks_when_cap_reached_without_deadlocking_lone_stage() {
        assert!(slot_available(0, 10, 5), "cap 0 is unlimited");
        assert!(
            slot_available(1, 1, 0),
            "lone stage with no active reviewer cannot deadlock"
        );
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
