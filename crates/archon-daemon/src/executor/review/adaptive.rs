//! Bind an adaptive review's explicit decision to the commit it read.

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::StageOutcome;
use archon_pipeline::review::explicit_verdict;

use super::{RecordedIds, ReviewResult, Verdict, reask};
use crate::context::DaemonContext;
use crate::executor::restatement::Submitted;
use archon_core::protocol::Reply;
use archon_core::run::StageRun;

pub(super) async fn result(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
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
    let StageOutcome::Completed {
        ref summary,
        ref structured,
    } = raw
    else {
        return Ok(Some(ReviewResult::Task(raw)));
    };
    let request = ctx
        .store
        .lock()
        .await
        .kv_get(&reask::precheck_key(&reviewer.agent))?;
    let missing = explicit_verdict(summary).is_err();
    let result =
        if request.as_deref() == Some("failed") || missing && request.as_deref() == Some("asked") {
            let range = archon_pipeline::review::stated_range(summary, structured.as_ref());
            ReviewResult::Adaptive(reask::failed(&range))
        } else if missing {
            let range = archon_pipeline::review::stated_range(summary, structured.as_ref());
            super::fresh::unreachable(ctx, stage, reviewer, range).await?
        } else {
            ReviewResult::Adaptive(raw)
        };
    if let ReviewResult::Adaptive(StageOutcome::Completed {
        summary,
        structured,
    }) = &result
    {
        super::fresh::readable(ctx, stage, reviewer, summary, structured.as_ref()).await?;
    }
    Ok(Some(result))
}

pub(super) async fn precheck(
    ctx: &DaemonContext,
    stage: &StageRun,
    agent: &AetherAgentId,
    beneath: &[Descendant],
    sent: Submitted<'_>,
) -> Result<Reply, ArchonError> {
    if ctx
        .store
        .lock()
        .await
        .kv_get(&reask::precheck_key(agent))?
        .as_deref()
        == Some("failed")
    {
        return reask::ask_at_precheck(ctx, agent, true).await;
    }
    let Ok(stated) = explicit_verdict(sent.summary) else {
        return reask::ask_at_precheck(ctx, agent, sent.restating).await;
    };
    let ids = RecordedIds::of(&*ctx.store.lock().await, stage, beneath)?;
    let earlier = ids.for_reviewer(agent.as_str());
    let rounds = ids.rounds_before(agent.as_str());
    let decision = Verdict::explicit(sent.summary, sent.structured, (&earlier, &rounds))
        .map_err(ArchonError::Invalid)?;
    if stated && !decision.pass {
        return Err(ArchonError::Invalid("This pass lists a blocking finding and will count as FAIL. Call `submit_verdict` again with the corrected verdict.".into()));
    }
    Ok(Reply::Ok)
}
