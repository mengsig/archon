//! Bind an adaptive review's explicit decision to the commit it read.

use archon_core::config::ReviewStrategy;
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
    let (summary, structured) = match ctx
        .backend
        .review_outcome(&reviewer.agent, task, RoleVerdict::readable_head)
        .await
    {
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
        let is_roles = super::budget::stage_strategy(&*ctx.store.lock().await, stage)?
            == ReviewStrategy::Roles;
        if is_roles {
            return Ok(Some(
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
                },
            ));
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
    }
    let mut range = archon_pipeline::review::stated_range(structured.as_ref());
    if let Some(data) = &structured {
        for key in ["head", "base"] {
            if let Some(assigned) = data["assigned_range"][key].as_str() {
                range[key] = assigned.into();
            }
        }
    }
    super::fresh::unreachable(ctx, stage, reviewer, range)
        .await
        .map(Some)
}
