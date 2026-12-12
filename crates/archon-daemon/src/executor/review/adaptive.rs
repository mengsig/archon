//! Bind an adaptive review's explicit decision to the commit it read.

use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::review::roles::RoleVerdict;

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
    if let Some(reason) = crate::pump::review_policy_refusal(ctx, reviewer).await? {
        return Ok(Some(reask::unreadable(&reason)));
    }
    let roles = super::role_read::WorkspaceRoles::of(ctx, stage).await?;
    let is_roles = roles.is_some();
    let reader = roles.as_ref().map(|r| r as _);
    let read = ctx.backend.review_outcome(&reviewer.agent, task, reader);
    let (summary, structured) = match read.await {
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
    if let Some(summary) = summary {
        if is_roles {
            return Ok(Some(role_round(reviewer, summary, structured)));
        }
        if let Ok((verdict, evidenced)) =
            reask::checked(ctx, stage, &summary, structured.as_ref()).await?
        {
            if !super::fresh::readable(ctx, stage, reviewer, &verdict.head, verdict.base.as_deref())
                .await?
            {
                return Ok(Some(reask::unreadable(
                    "The replacement must cover the original assigned diff.",
                )));
            }
            let outcome = StageOutcome::Completed {
                summary,
                structured,
            };
            return Ok(Some(ReviewResult::VerifiedRound(
                outcome, verdict, evidenced,
            )));
        }
        // A reviewer owed its one ask for a record is asked before it is replaced.
        let read = (summary.as_str(), structured.as_ref());
        if super::restate::record_owed(ctx, stage, reviewer, read).await? {
            return Ok(Some(reask::unreadable(
                "its result holds no review record; it is asked once more for one",
            )));
        }
    }
    let range = assigned_range(structured.as_ref());
    super::fresh::unreachable(ctx, stage, reviewer, range)
        .await
        .map(Some)
}

/// A role reviewer's result as a verified round, or the ask for a readable one.
fn role_round(
    reviewer: &Descendant,
    summary: String,
    structured: Option<serde_json::Value>,
) -> ReviewResult {
    match RoleVerdict::parse(reviewer.agent.as_str(), &summary, structured.as_ref()) {
        Ok(parsed) if parsed.coverage_error.is_none() => {
            let verdict = parsed.to_verdict();
            let outcome = StageOutcome::Completed {
                summary,
                structured,
            };
            ReviewResult::VerifiedRound(outcome, verdict, false)
        }
        Ok(parsed) => reask::unreadable(&parsed.coverage_error.unwrap_or_default()),
        Err(why) => reask::unreadable(&why),
    }
}

/// The range a reviewer stated, with its assignment's head and base taking precedence.
fn assigned_range(structured: Option<&serde_json::Value>) -> serde_json::Value {
    let mut range = archon_pipeline::review::stated_range(structured);
    let Some(data) = structured else {
        return range;
    };
    for key in ["head", "base"] {
        if let Some(assigned) = data["assigned_range"][key].as_str() {
            range[key] = assigned.into();
        }
    }
    range
}
