//! Bind an adaptive review's explicit decision to the commit it read.

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::{PipelineRun, StageOutcome};
use archon_pipeline::review::explicit_verdict;

use super::{RecordedIds, ReviewResult, Verdict, reask};
use crate::context::DaemonContext;
use crate::executor::restatement::Submitted;
use archon_core::protocol::Reply;
use archon_core::run::StageRun;

fn head_key(agent: &AetherAgentId) -> String {
    format!("review_delegation_head:{agent}")
}

pub(crate) async fn capture_review_head(
    ctx: &DaemonContext,
    run: &PipelineRun,
    agent: &AetherAgentId,
) -> Result<String, ArchonError> {
    let key = head_key(agent);
    if let Some(head) = ctx.store.lock().await.kv_get(&key)? {
        return Ok(head);
    }
    let head = crate::executor::restatement::corrections::head_of(&run.workspace).await?;
    let mut store = ctx.store.lock().await;
    if let Some(existing) = store.kv_get(&key)? {
        return Ok(existing);
    }
    store.kv_set(&key, &head)?;
    Ok(head)
}

pub(super) async fn result(
    ctx: &DaemonContext,
    reviewer: &Descendant,
    run: &PipelineRun,
) -> Result<Option<ReviewResult>, ArchonError> {
    let task = reviewer
        .task
        .as_ref()
        .expect("selected reviewer has a task");
    let raw = match ctx.backend.review_outcome(&reviewer.agent, task).await {
        Ok(Some(raw)) => raw,
        Ok(None) => return Ok(None),
        Err(error)
            if error.is_store()
                || matches!(error, ArchonError::Unavailable(_) | ArchonError::Io { .. })
                || reviewer.state != archon_core::ports::DescendantState::Completed =>
        {
            return Err(error);
        }
        Err(error) => {
            tracing::warn!(agent = %reviewer.agent, %error, "review result unreadable; asking reviewer once");
            StageOutcome::Completed {
                summary: String::new(),
                structured: None,
            }
        }
    };
    let StageOutcome::Completed { ref summary, .. } = raw else {
        return Ok(Some(ReviewResult::Task(raw)));
    };
    let raw = if explicit_verdict(summary).is_err() {
        reask::once(ctx, reviewer, raw).await?
    } else {
        raw
    };
    let mut head = ctx.store.lock().await.kv_get(&head_key(&reviewer.agent))?;
    if head.is_none()
        && matches!(&raw, StageOutcome::Completed { summary, .. } if explicit_verdict(summary) == Ok(false))
    {
        // Recovery can see completion before delegation. A fail still blocks that round.
        head = Some(capture_review_head(ctx, run, &reviewer.agent).await?);
    }
    Ok(Some(ReviewResult::Adaptive(raw, head)))
}

pub(super) async fn precheck(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    agent: &AetherAgentId,
    beneath: &[Descendant],
    sent: Submitted<'_>,
) -> Result<Reply, ArchonError> {
    let head = capture_review_head(ctx, run, agent).await?;
    let Ok(stated) = explicit_verdict(sent.summary) else {
        return reask::ask_at_precheck(ctx, agent).await;
    };
    let ids = RecordedIds::of(&*ctx.store.lock().await, stage, beneath)?;
    let earlier = ids.for_reviewer(agent.as_str());
    let rounds = ids.rounds_before(agent.as_str());
    let decision = Verdict::explicit(
        sent.summary,
        sent.structured,
        Some(&head),
        (&earlier, &rounds),
    )
    .map_err(ArchonError::Invalid)?;
    if stated && !decision.pass {
        return Err(ArchonError::Invalid("This pass lists a blocking finding and will count as FAIL. Call `submit_verdict` again with the corrected verdict.".into()));
    }
    Ok(Reply::Ok)
}
