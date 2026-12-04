//! Review admission at dispatch, submission and settlement.

use archon_core::catalog::StageKind;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::Descendant;
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::review;
use archon_queue::Store;
use serde_json::Value;

use crate::context::DaemonContext;

pub(crate) const EXHAUSTED: &str =
    "REVIEWER INFRASTRUCTURE: this stage exhausted its reviewer replacements";

pub(crate) fn is_reviewer(role: &str) -> bool {
    role.eq_ignore_ascii_case(REVIEWER_ROLE)
}

pub(crate) use super::restate::exhausted;

pub(crate) async fn exhausted_at_dispatch(
    ctx: &DaemonContext,
    stage: &StageRun,
    children: &[Descendant],
) -> Result<bool, ArchonError> {
    super::rounds::reconcile_availability(ctx, stage, children).await
}

/// Reconcile missed child events before a failed or timed-out lead can be retried.
pub(in crate::executor) async fn exhausted_before_retry(
    ctx: &DaemonContext,
    id: &StageRunId,
) -> Result<bool, ArchonError> {
    let stage = {
        let store = ctx.store.lock().await;
        let stage = store.stage_run(id)?;
        if stage.state.is_terminal() {
            return Ok(false);
        }
        if exhausted(&store, id)? {
            return Ok(true);
        }
        stage
    };
    let Some(lead) = &stage.aether_agent else {
        return Ok(false);
    };
    let owes_review = ctx
        .runs
        .lock()
        .await
        .drivers
        .get(&stage.run)
        .is_some_and(|driver| driver.reviewers_owed(&stage.stage_id) > 0);
    if !owes_review {
        return Ok(false);
    }
    let beneath = ctx.backend.descendants(lead).await?;
    super::rounds::reconcile_availability(ctx, &stage, &beneath).await
}

pub(in crate::executor) fn enforce_exhaustion(
    store: &Store,
    id: &StageRunId,
    outcome: StageOutcome,
) -> Result<StageOutcome, ArchonError> {
    if !exhausted(store, id)? {
        return Ok(outcome);
    }
    if matches!(outcome, StageOutcome::Cancelled { .. })
        || matches!(&outcome, StageOutcome::Failed { error, .. } if StageOutcome::ends_run(error))
    {
        return Ok(outcome);
    }
    Ok(exhausted_outcome())
}

pub(in crate::executor) fn exhausted_outcome() -> StageOutcome {
    assert!(StageOutcome::ends_run(EXHAUSTED));
    StageOutcome::Failed {
        error: EXHAUSTED.into(),
        infra: false,
    }
}

/// A standalone review stage's own record, normalized in place as every review record
/// is. `Some` says why it is refused: with no later round, a bare blocker is refused.
pub(in crate::executor) fn standalone(
    stage: &StageRun,
    summary: &str,
    structured: Option<&mut Value>,
) -> Option<String> {
    if stage.kind != Some(StageKind::Review) {
        return None;
    }
    let Some(data) = structured else {
        return review::standalone_refusal(summary, None);
    };
    if let Err(why) = review::normalize(data) {
        return Some(why);
    }
    review::standalone_refusal(summary, Some(data))
}
