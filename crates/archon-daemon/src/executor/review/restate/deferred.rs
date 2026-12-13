use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::run::StageRun;

use super::{RecordAction, owing_stage, read_reviewer};
use crate::context::DaemonContext;
use crate::executor::{agent_hold, turn_lock};

const DEFERRED_PREFIX: &str = "deferred_reviewer_record:";

pub(super) async fn restate_reviewer(
    ctx: &DaemonContext,
    observed: &StageRun,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
) -> Result<(), ArchonError> {
    assert_eq!(observed.aether_agent.as_ref(), Some(lead));
    assert!(
        observed.aether_task.is_some(),
        "a stage with review work names its task"
    );
    let _turn = turn_lock(ctx, &observed.id).await;
    let key = format!("{DEFERRED_PREFIX}{}:{reviewer}", observed.id);
    let (stage, held) = {
        let mut store = ctx.store.lock().await;
        let stage = store.stage_run(&observed.id)?;
        if stage.state.is_terminal()
            || stage.aether_agent.as_ref() != Some(lead)
            || stage.aether_task != observed.aether_task
        {
            return store.kv_delete(&key);
        }
        let held = agent_hold::held_by(&store, &stage)?.is_some();
        (stage, held)
    };
    let next = if held {
        RecordAction::Deferred
    } else {
        read_reviewer(ctx, &stage, lead, reviewer).await?
    };
    assert!(
        next != RecordAction::Continue,
        "the completion was read or deferred"
    );
    let mut store = ctx.store.lock().await;
    if next == RecordAction::Deferred {
        store.kv_set(&key, reviewer.as_str())?;
    } else if store.kv_get(&key)?.is_some() {
        store.kv_delete(&key)?;
    }
    Ok(())
}

/// Revisit the completion event once its lead's pause, including a release, has settled.
pub(in crate::executor) async fn retry_deferred(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let pending = ctx.read_store().await?.kv_prefix(DEFERRED_PREFIX)?;
    let mut first_error = None;
    for (key, raw) in pending {
        match retry_one(ctx, &key, &raw).await {
            Ok(()) => {}
            Err(error) if error.is_store() => return Err(error),
            Err(error) => {
                tracing::warn!(%key, %error, "could not continue a deferred reviewer re-ask");
                first_error.get_or_insert(error);
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

async fn retry_one(ctx: &DaemonContext, key: &str, raw: &str) -> Result<(), ArchonError> {
    let suffix = key.strip_prefix(DEFERRED_PREFIX).expect("read by prefix");
    let (stage, reviewer) = suffix
        .split_once(':')
        .filter(|(_, agent)| *agent == raw)
        .ok_or_else(|| ArchonError::Corrupt(format!("invalid deferred reviewer key {key:?}")))?;
    let stage = StageRunId::parse(stage)
        .map_err(|error| ArchonError::Corrupt(format!("invalid stage in {key:?}: {error}")))?;
    let reviewer = AetherAgentId::parse(reviewer)
        .map_err(|error| ArchonError::Corrupt(format!("invalid reviewer in {key:?}: {error}")))?;
    let lead = {
        let mut store = ctx.store.lock().await;
        let current = match store.stage_run(&stage) {
            Ok(current) if !current.state.is_terminal() => current,
            Ok(_) | Err(ArchonError::NotFound(_)) => return store.kv_delete(key),
            Err(error) => return Err(error),
        };
        if agent_hold::held_by(&store, &current)?.is_some() {
            return Ok(());
        }
        let Some(lead) = current.aether_agent else {
            return store.kv_delete(key);
        };
        lead
    };
    let Some(current) = owing_stage(ctx, &lead).await?.filter(|s| s.id == stage) else {
        return ctx.store.lock().await.kv_delete(key);
    };
    restate_reviewer(ctx, &current, &lead, &reviewer).await
}
