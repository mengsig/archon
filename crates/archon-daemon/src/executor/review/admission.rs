//! Review admission at dispatch, submission and settlement.

use archon_core::catalog::StageKind;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::{contract, review};
use archon_queue::Store;
use serde_json::Value;

pub(crate) const EXHAUSTED: &str =
    "REVIEWER INFRASTRUCTURE: this stage exhausted its reviewer replacements";

pub(crate) fn is_reviewer(role: &str) -> bool {
    role.eq_ignore_ascii_case(REVIEWER_ROLE)
}

pub(crate) use super::restate::exhausted;

pub(in crate::executor) fn enforce_exhaustion(
    store: &Store,
    id: &StageRunId,
    outcome: StageOutcome,
) -> Result<StageOutcome, ArchonError> {
    if !exhausted(store, id)? {
        return Ok(outcome);
    }
    if matches!(&outcome, StageOutcome::Failed { error, .. } if StageOutcome::ends_run(error)) {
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

pub(in crate::executor) fn standalone(
    store: &Store,
    stage: &StageRun,
    summary: &str,
    structured: Option<&Value>,
) -> Result<Option<String>, ArchonError> {
    if stage.kind != Some(StageKind::Review) {
        return Ok(None);
    }
    let issued = super::record::issued_contract(store, stage)?;
    let probes = issued
        .as_deref()
        .is_none_or(contract::standalone_review_requires_proof);
    Ok(review::standalone_refusal(summary, structured, probes))
}
