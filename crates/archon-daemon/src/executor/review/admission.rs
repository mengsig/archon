//! Review admission at dispatch, submission and settlement.

use std::collections::BTreeSet;

use archon_core::aether_ids::AetherAgentId;
use archon_core::catalog::StageKind;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::Descendant;
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::{contract, review};
use archon_queue::Store;
use serde_json::Value;

use crate::context::DaemonContext;

pub(crate) const EXHAUSTED: &str =
    "REVIEWER INFRASTRUCTURE: this stage exhausted its reviewer replacements";

pub(crate) fn is_reviewer(role: &str) -> bool {
    role.eq_ignore_ascii_case(REVIEWER_ROLE)
}

/// `kv`: the reviewer children Archon admitted for one stage attempt, by agent.
fn admitted_key(stage: &StageRunId) -> String {
    format!("review_admitted:{stage}")
}

fn admitted(store: &Store, stage: &StageRunId) -> Result<BTreeSet<String>, ArchonError> {
    let key = admitted_key(stage);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(BTreeSet::new());
    };
    serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("kv {key} = {raw:?}: {e}")))
}

/// Whether `agent` is a reviewer `stage`'s attempt already admitted.
pub(crate) fn was_admitted(
    store: &Store,
    stage: &StageRunId,
    agent: &AetherAgentId,
) -> Result<bool, ArchonError> {
    Ok(admitted(store, stage)?.contains(agent.as_str()))
}

/// Admit reviewer `agent` to `stage`'s attempt, which owes `owed` reviewers:
/// at most those and one verifier; a replay of an admitted one is admitted again.
pub(crate) fn admit_reviewer(
    store: &mut Store,
    stage: &StageRunId,
    agent: &AetherAgentId,
    owed: u32,
) -> Result<Option<String>, ArchonError> {
    assert!(owed > 0, "only a stage owing a review admits reviewers");
    let cap = owed as usize + 1;
    let mut admitted = admitted(store, stage)?;
    if admitted.contains(agent.as_str()) {
        return Ok(None);
    }
    if admitted.len() >= cap {
        return Ok(Some(format!(
            "this stage attempt already delegated its {cap} reviewers (the {owed} its review asks \
             for and one verifier). Finish with the reviews you have, or fail with `ESCALATE:`. \
             Never delegate a reviewer to fix a record's format: correct the record"
        )));
    }
    admitted.insert(agent.to_string());
    assert!(admitted.len() <= cap, "admitted within the cap");
    store.kv_set(&admitted_key(stage), &serde_json::to_string(&admitted)?)?;
    Ok(None)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(raw: &str) -> AetherAgentId {
        AetherAgentId::parse(raw).unwrap()
    }

    #[test]
    fn an_attempt_admits_its_reviewers_and_one_verifier_then_refuses() {
        let mut store = Store::open_in_memory().unwrap();
        let stage = StageRunId::new();
        for reviewer in ["agt_first", "agt_second"] {
            let refused = admit_reviewer(&mut store, &stage, &agent(reviewer), 1).unwrap();
            assert_eq!(refused, None, "{reviewer} is within the cap");
        }
        let why = admit_reviewer(&mut store, &stage, &agent("agt_third"), 1)
            .unwrap()
            .expect("a third reviewer of a standard review is refused");
        assert!(
            why.contains("2 reviewers") && why.contains("`ESCALATE:`"),
            "{why}"
        );
        assert!(why.contains("correct the record"), "{why}");
        assert!(!was_admitted(&store, &stage, &agent("agt_third")).unwrap());
    }

    #[test]
    fn a_replayed_admission_is_admitted_again_and_counts_once() {
        let mut store = Store::open_in_memory().unwrap();
        let stage = StageRunId::new();
        let first = agent("agt_first");
        for _ in 0..3 {
            assert_eq!(admit_reviewer(&mut store, &stage, &first, 1).unwrap(), None);
        }
        assert!(was_admitted(&store, &stage, &first).unwrap());
        let second = agent("agt_second");
        assert_eq!(
            admit_reviewer(&mut store, &stage, &second, 1).unwrap(),
            None,
            "the replays took no slot"
        );
        assert_eq!(
            admit_reviewer(&mut store, &stage, &second, 1).unwrap(),
            None
        );
    }

    #[test]
    fn a_new_attempt_counts_from_nothing_and_strict_admits_four() {
        let mut store = Store::open_in_memory().unwrap();
        let (earlier, later) = (StageRunId::new(), StageRunId::new());
        for n in 0..4 {
            let reviewer = agent(&format!("agt_strict{n}"));
            assert_eq!(
                admit_reviewer(&mut store, &earlier, &reviewer, 3).unwrap(),
                None
            );
        }
        let fifth = agent("agt_strict4");
        assert!(
            admit_reviewer(&mut store, &earlier, &fifth, 3)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            admit_reviewer(&mut store, &later, &fifth, 3).unwrap(),
            None,
            "a new attempt starts a new count"
        );
    }
}
