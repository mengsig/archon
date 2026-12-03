//! A child delegated beneath a stage's lead is given its parent's deadline by
//! Aether as the parent's row stands when the child is created. A stage
//! deadline moved by a steer or a hold reaches the agents already live
//! beneath the lead; one created from a row before the move landed would keep
//! the old deadline and stop early, as would any agent it delegated before
//! the event came. So when any agent of a running stage's tree gets a new
//! child, every live agent beneath the lead is reconciled with the stage's
//! stored deadline and the item's cap.
//!
//! Every Archon deadline move of a stage stores it and sends it under the
//! stage's steering lock. Reconciliation uses the same lock so no other
//! deadline update lands between the read and the adjustments.

use archon_core::Timestamp;
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::{AgentUpdate, Descendant, DescendantState};
use archon_core::run::{StageRun, StageState};

use super::{held, resume, spawn};
use crate::context::DaemonContext;

/// Reconcile the deadlines of `child` and the stage tree it joined.
pub(crate) async fn lift_new_child(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    parent: &AetherAgentId,
) -> Result<(), ArchonError> {
    assert_ne!(child, parent, "an agent is not its own parent");
    let Some(stage) = running_stage_of(ctx, parent).await? else {
        return Ok(());
    };
    let lead = stage.aether_agent.as_ref().expect("a running stage's lead");
    assert_ne!(lead, child, "a new child is not its stage's lead");
    let _steering = ctx.coordination.steering.hold(&stage.id).await;
    let stored = {
        let store = ctx.store.lock().await;
        if store.stage_run(&stage.id)?.state != StageState::Running {
            return Ok(());
        }
        match spawn::load_spawn(&store, &stage.id) {
            Ok(spawn) => spawn,
            Err(ArchonError::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        }
    };
    let now = archon_core::now();
    let deadline = held::deadline_of(&stored, now)
        .0
        .or(stored.request.deadline);
    let Some(deadline) = deadline.filter(|at| *at > now) else {
        return Ok(());
    };
    let beneath = ctx.backend.descendants(lead).await?;
    let is_live = |d: &&Descendant| d.state == DescendantState::Live;
    if !beneath.iter().filter(is_live).any(|d| d.agent == *child) {
        return Ok(());
    }
    for agent in beneath.iter().filter(is_live) {
        assert!(agent.agent != *lead, "the lead is not beneath itself");
        let Some(own) = agent.deadline else {
            continue;
        };
        let until = archon_core::deadline::bounded(own.max(deadline), stored.item_deadline);
        if until != own {
            move_deadline(ctx, &stage.id, &agent.agent, until).await?;
        }
    }
    Ok(())
}

/// The running stage whose lead is `agent` or delegated, at some depth, to
/// it, by the delegations Archon recorded; `None` for any other agent.
async fn running_stage_of(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
) -> Result<Option<StageRun>, ArchonError> {
    let store = ctx.store.lock().await;
    let mut at = agent.clone();
    // One hop per delegation level, and one more for a corrupted cycle.
    for _ in 0..=ctx.config.limits.max_delegation_depth {
        if let Some(stage) = store.stage_run_by_agent(&at)? {
            assert_eq!(stage.aether_agent.as_ref(), Some(&at), "the stage's lead");
            return Ok(Some(stage).filter(|s| s.state == StageState::Running));
        }
        let Some(up) = store.delegated_parent(&at)? else {
            return Ok(None);
        };
        at = up;
    }
    tracing::warn!(%agent, "no stage lead found within the delegation depth");
    Ok(None)
}

async fn move_deadline(
    ctx: &DaemonContext,
    stage: &StageRunId,
    agent: &AetherAgentId,
    until: Timestamp,
) -> Result<(), ArchonError> {
    let update = AgentUpdate {
        deadline: Some(until),
        ..AgentUpdate::default()
    };
    match ctx.backend.update_agent(agent, update).await {
        Ok(()) => {
            tracing::info!(%stage, %agent, deadline = %until, "late child deadline reconciled");
            Ok(())
        }
        Err(error) if resume::unanswered(&error) || error.is_store() => Err(error),
        Err(refusal) => {
            if ctx.backend.is_stopped(agent).await? {
                tracing::info!(%agent, %refusal, "late child ended before its deadline was reconciled");
                Ok(())
            } else {
                Err(refusal)
            }
        }
    }
}
