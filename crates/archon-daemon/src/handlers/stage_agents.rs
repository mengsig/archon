//! `resume_agent` and `fail_stage`: the orchestrator's decisions on a stage
//! agent, most often one that ended its turn in text while owing a record.

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::protocol::Reply;

use crate::context::DaemonContext;
use crate::executor::{self, text_end, wake};

pub(super) async fn resume_agent(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    message: &str,
    by_orchestrator: bool,
) -> Result<Reply, ArchonError> {
    let resumed = Box::pin(wake::resume_agent(ctx, agent, message, by_orchestrator)).await?;
    assert_eq!(&resumed.agent, agent, "the reply names the woken agent");
    Ok(Reply::AgentResumed(resumed))
}

/// Fail the stage `agent` leads, which waits on a text-only end.
pub(super) async fn fail_stage(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    reason: &str,
) -> Result<Reply, ArchonError> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(ArchonError::Invalid("say why the stage fails".into()));
    }
    let Some(stage) = ctx.store.lock().await.stage_run_by_agent(agent)? else {
        return Err(ArchonError::Invalid(format!(
            "agent {agent} leads no stage"
        )));
    };
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(agent),
        "the agent's stage"
    );
    let why = format!("the orchestrator failed it: {reason}");
    let decided = text_end::fail(
        ctx,
        &stage.id,
        &why,
        text_end::FailedBy::Decision(stage.aether_task.clone()),
    );
    let follow = Box::pin(decided).await?;
    Box::pin(executor::run_follow_up(ctx, follow)).await?;
    Ok(Reply::Ok)
}
