//! Bind an adaptive review's explicit decision to the commit it read.

use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::StageOutcome;
use archon_pipeline::review::explicit_verdict;

use super::{ReviewResult, reask};
use crate::context::DaemonContext;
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
    let state = request.as_deref();
    let result = if state != Some("failed") && explicit_verdict(summary).is_ok() {
        ReviewResult::Adaptive(raw)
    } else {
        let range = archon_pipeline::review::stated_range(summary, structured.as_ref());
        if matches!(state, Some("asked" | "failed")) || reask::answered_note(state, summary) {
            ReviewResult::Adaptive(reask::failed(&range))
        } else {
            super::fresh::unreachable(ctx, stage, reviewer, range).await?
        }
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
