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
    let policy_refused = crate::pump::review_policy_refusal(ctx, reviewer)
        .await?
        .is_some();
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
    match summary {
        Some(summary) if is_roles => {
            role_round(ctx, stage, reviewer, (summary, structured), policy_refused)
                .await
                .map(Some)
        }
        summary => plain_round(ctx, stage, reviewer, (summary, structured), policy_refused)
            .await
            .map(Some),
    }
}

async fn plain_round(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
    (summary, structured): (Option<String>, Option<serde_json::Value>),
    policy_refused: bool,
) -> Result<ReviewResult, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(&reviewer.parent));
    assert!(summary.is_some() || structured.is_none());
    if let Some(summary) = summary {
        if let Ok((mut verdict, evidenced)) =
            reask::checked(ctx, stage, &summary, structured.as_ref()).await?
        {
            if !super::fresh::readable(ctx, stage, reviewer, &verdict.head, verdict.base.as_deref())
                .await?
            {
                return Ok(reask::unreadable(
                    "The replacement must cover the original assigned diff.",
                ));
            }
            verdict.policy_refused = policy_refused;
            let outcome = StageOutcome::Completed {
                summary,
                structured,
            };
            return Ok(ReviewResult::VerifiedRound(outcome, verdict, evidenced));
        }
        // A reviewer owed its one ask for a record is asked before it is replaced.
        let read = (summary.as_str(), structured.as_ref());
        if super::restate::record_owed(ctx, stage, reviewer, read).await? {
            return Ok(reask::unreadable(
                "its result holds no review record; it is asked once more for one",
            ));
        }
    }
    let range = assigned_range(structured.as_ref());
    super::fresh::unreachable(ctx, stage, reviewer, range).await
}

/// A role reviewer's result as a verified round, its findings outside the run's
/// carried review scope made follow-ups, or the ask for a readable one.
async fn role_round(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
    (summary, structured): (String, Option<serde_json::Value>),
    policy_refused: bool,
) -> Result<ReviewResult, ArchonError> {
    let mut parsed =
        match RoleVerdict::parse(reviewer.agent.as_str(), &summary, structured.as_ref()) {
            Ok(parsed) if parsed.coverage_error.is_none() => parsed,
            Ok(parsed) => {
                return Ok(reask::unreadable(
                    &parsed.coverage_error.unwrap_or_default(),
                ));
            }
            Err(why) => return Ok(reask::unreadable(&why)),
        };
    assert!(!parsed.head.is_empty(), "a readable verdict names its head");
    let run = ctx.store.lock().await.run(&stage.run)?;
    let head = parsed.head.clone();
    super::carried::freeze(ctx, &run, &mut parsed, &head).await?;
    let mut verdict = parsed.to_verdict();
    assert_eq!(verdict.head, head, "freezing keeps the head read");
    // Marked after freezing: a refused reviewer's blockers left after freezing count,
    // its pass does not.
    verdict.policy_refused = policy_refused;
    let outcome = StageOutcome::Completed {
        summary,
        structured,
    };
    Ok(ReviewResult::VerifiedRound(outcome, verdict, false))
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
