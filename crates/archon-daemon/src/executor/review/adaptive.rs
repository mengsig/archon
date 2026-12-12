//! Bind an adaptive review's explicit decision to the commit it read.

use archon_core::error::ArchonError;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::review::roles::RoleVerdict;

use super::{ReviewResult, adaptive_gate::ObservedRound, fresh, reask};
use crate::context::DaemonContext;

pub(super) async fn result(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
    prior: Option<&[ObservedRound]>,
) -> Result<Option<ReviewResult>, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(&reviewer.parent));
    let task = reviewer
        .task
        .as_ref()
        .expect("selected reviewer has a task");
    // A refused reviewer's result is read as any other; only its pass does not count.
    let refusal = crate::pump::review_policy_refusal(ctx, reviewer).await?;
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
                || reviewer.state != DescendantState::Completed =>
        {
            return Err(error);
        }
        Err(error) => {
            tracing::warn!(agent = %reviewer.agent, %error, "review result unreadable; asking reviewer once");
            (None, None)
        }
    };
    match summary {
        Some(summary) if is_roles => role_round(
            ctx,
            stage,
            reviewer,
            (summary, structured),
            refusal.as_deref(),
        )
        .await
        .map(Some),
        summary => plain_round(
            ctx,
            stage,
            reviewer,
            (summary, structured),
            refusal.is_some(),
            prior,
        )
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
    prior: Option<&[ObservedRound]>,
) -> Result<ReviewResult, ArchonError> {
    assert!(reviewer.task.is_some(), "a selected reviewer has a task");
    assert!(
        summary.is_some() || structured.is_none(),
        "only a completed review has structured data"
    );
    if let Some(summary) = summary {
        if let Ok((verdict, evidenced)) =
            reask::checked(ctx, stage, &summary, structured.as_ref()).await?
        {
            let outcome = StageOutcome::Completed {
                summary,
                structured,
            };
            let round = ReviewResult::VerifiedRound {
                outcome,
                verdict,
                evidenced,
                policy_refused,
            };
            return finish_round(ctx, stage, reviewer, round, prior).await;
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
    let note = fresh::unreachable(ctx, stage, reviewer, range, false).await?;
    Ok(reask::unreadable(&note))
}

async fn finish_round(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
    mut round: ReviewResult,
    prior: Option<&[ObservedRound]>,
) -> Result<ReviewResult, ArchonError> {
    if let Some(prior) = prior {
        round
            .after_heads(prior.iter().filter_map(|(_, review)| review.head()))
            .map_err(ArchonError::Protocol)?;
    }
    let ReviewResult::VerifiedRound {
        outcome: StageOutcome::Completed { structured, .. },
        verdict,
        policy_refused,
        ..
    } = &round
    else {
        unreachable!("only a completed review can be classified");
    };
    let refused_pass = verdict.pass && *policy_refused;
    if !fresh::readable(ctx, stage, reviewer, verdict, refused_pass, prior.is_some()).await? {
        return Ok(reask::unreadable(
            "The replacement must cover the original assigned diff.",
        ));
    }
    if refused_pass {
        let range = assigned_range(structured.as_ref());
        fresh::unreachable(ctx, stage, reviewer, range, true).await?;
    }
    Ok(round)
}

/// A role reviewer's result as a verified round, its findings outside the run's
/// carried review scope made follow-ups, or the ask for a readable one.
async fn role_round(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
    (summary, structured): (String, Option<serde_json::Value>),
    refusal: Option<&str>,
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
    let verdict = parsed.to_verdict();
    assert_eq!(verdict.head, head, "freezing keeps the head read");
    // Judged after freezing: a refused reviewer's pass never counts, its blockers do.
    if let Some(why) = refusal.filter(|_| verdict.pass) {
        return Ok(reask::unreadable(why));
    }
    let outcome = StageOutcome::Completed {
        summary,
        structured,
    };
    Ok(ReviewResult::VerifiedRound {
        outcome,
        verdict,
        evidenced: false,
        policy_refused: false,
    })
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
