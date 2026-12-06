//! Bind an adaptive review's explicit decision to the commit it read.

use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::review::explicit_verdict;

use super::{ReviewResult, reask};
use crate::context::DaemonContext;

pub(super) async fn result(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
) -> Result<Option<ReviewResult>, ArchonError> {
    let task = reviewer
        .task
        .as_ref()
        .expect("selected reviewer has a task");
    let (summary, structured) = match ctx.backend.review_outcome(&reviewer.agent, task).await {
        Ok(Some(StageOutcome::Completed {
            summary,
            structured,
        })) => (Some(summary), structured),
        Ok(other) => return Ok(other.map(ReviewResult::Task)),
        Err(error)
            if error.is_store()
                || matches!(error, ArchonError::Unavailable(_) | ArchonError::Io { .. })
                || reviewer.state != archon_core::ports::DescendantState::Completed =>
        {
            return Err(error);
        }
        Err(error) => {
            tracing::warn!(agent = %reviewer.agent, %error, "review result unreadable; asking reviewer once");
            (None, None)
        }
    };
    let result = classify(ctx, stage, reviewer, summary, structured).await?;
    if let ReviewResult::Adaptive(StageOutcome::Completed {
        summary,
        structured,
    }) = &result
    {
        super::fresh::readable(ctx, stage, reviewer, summary, structured.as_ref()).await?;
    }
    Ok(Some(result))
}

async fn classify(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
    summary: Option<String>,
    structured: Option<serde_json::Value>,
) -> Result<ReviewResult, ArchonError> {
    let request = ctx
        .store
        .lock()
        .await
        .kv_get(&reask::precheck_key(&reviewer.agent))?;
    let state = request.as_deref();
    let text = match summary {
        Some(summary) if state != Some("failed") && explicit_verdict(&summary).is_ok() => {
            return Ok(ReviewResult::Adaptive(StageOutcome::Completed {
                summary,
                structured,
            }));
        }
        unreadable => unreadable,
    };
    let text = text.as_deref();
    let range =
        archon_pipeline::review::stated_range(text.unwrap_or_default(), structured.as_ref());
    if matches!(state, Some("asked" | "failed"))
        || text.is_some_and(|s| reask::answered_note(state, s))
    {
        return Ok(ReviewResult::Adaptive(reask::failed(&range)));
    }
    super::fresh::unreachable(ctx, stage, reviewer, range).await
}
