//! Review admission at dispatch, submission and settlement.

use std::collections::BTreeSet;

use archon_core::aether_ids::AetherAgentId;
use archon_core::catalog::StageKind;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::Descendant;
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::contract::REVIEW_ROUND_CAP;
use archon_pipeline::review;
use archon_queue::Store;
use serde_json::Value;

use crate::context::DaemonContext;

pub(crate) const EXHAUSTED: &str =
    "REVIEWER INFRASTRUCTURE: this stage exhausted its reviewer replacements";

pub(crate) fn is_reviewer(role: &str) -> bool {
    role.eq_ignore_ascii_case(REVIEWER_ROLE)
}

/// The reviewers `lead` delegated directly, in the order Aether lists them.
pub(super) fn reviewers<'a>(
    lead: &AetherAgentId,
    beneath: &'a [Descendant],
) -> impl Iterator<Item = &'a Descendant> {
    beneath
        .iter()
        .filter(move |d| &d.parent == lead && is_reviewer(&d.role))
}

/// A stage attempt's review as a new reviewer child of its lead finds it.
pub(crate) struct AttemptReview {
    /// `kv`: the reviewers admitted, by agent, under the attempt so a warm resume keeps them.
    key: String,
    /// The reviewers the round tally read, which an attempt begun before the record admitted.
    read: BTreeSet<String>,
    rounds: usize,
    owed: u32,
}

impl AttemptReview {
    /// `stage`'s attempt, whose review owes `owed` reviewers.
    pub(crate) fn of(store: &Store, stage: &StageRun, owed: u32) -> Result<Self, ArchonError> {
        assert!(owed > 0, "only a stage owing a review admits reviewers");
        assert!(stage.attempt > 0, "attempts count from 1");
        let (read, rounds) = super::rounds::read_so_far(store, &stage.id)?;
        Ok(Self {
            key: format!(
                "review_admitted:{}:{}:{}:{}",
                stage.run, stage.stage_id, stage.attempt, stage.fan_index
            ),
            read,
            rounds,
            owed,
        })
    }

    /// The mode's reviewers and one verifier.
    fn cap(&self) -> usize {
        self.owed as usize + 1
    }

    /// The recorded admissions and every reviewer the tally read, which an
    /// attempt begun before the record admitted without recording.
    fn admitted(&self, store: &Store) -> Result<BTreeSet<String>, ArchonError> {
        let Some(raw) = store.kv_get(&self.key)? else {
            return Ok(self.read.clone());
        };
        let mut admitted: BTreeSet<String> = serde_json::from_str(&raw)
            .map_err(|e| ArchonError::Corrupt(format!("kv {} = {raw:?}: {e}", self.key)))?;
        admitted.extend(self.read.iter().cloned());
        Ok(admitted)
    }

    /// Whether the attempt already admitted `agent`, so its creation is a replay.
    pub(crate) fn was_admitted(
        &self,
        store: &Store,
        agent: &AetherAgentId,
    ) -> Result<bool, ArchonError> {
        Ok(self.admitted(store)?.contains(agent.as_str()))
    }

    /// Why the attempt admits no further reviewer: its rounds or its reviewers are spent.
    pub(crate) fn refusal(&self, store: &Store) -> Result<Option<String>, ArchonError> {
        let cap = self.cap();
        if self.rounds >= REVIEW_ROUND_CAP {
            return Ok(Some(format!(
                "this stage attempt's review already failed {REVIEW_ROUND_CAP} rounds, its cap. \
                 Commit fixes for the open blockers and finish: Archon escalates, with no third round"
            )));
        }
        if self.admitted(store)?.len() < cap {
            return Ok(None);
        }
        Ok(Some(format!(
            "this stage attempt already delegated its {cap} reviewers (the {} its review asks \
             for and one verifier). Finish with the reviews you have, or fail with `ESCALATE:`. \
             Never delegate a reviewer to fix a record's format: correct the record",
            self.owed
        )))
    }

    /// Admit reviewer `agent` unless [`Self::refusal`] holds; a replay is admitted again.
    pub(crate) fn admit(
        &self,
        store: &mut Store,
        agent: &AetherAgentId,
    ) -> Result<Option<String>, ArchonError> {
        let mut admitted = self.admitted(store)?;
        if admitted.contains(agent.as_str()) {
            return Ok(None);
        }
        if let Some(why) = self.refusal(store)? {
            return Ok(Some(why));
        }
        admitted.insert(agent.to_string());
        assert!(admitted.len() <= self.cap(), "admitted within the cap");
        store.kv_set(&self.key, &serde_json::to_string(&admitted)?)?;
        Ok(None)
    }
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
    summary: &mut String,
    structured: &mut Option<Value>,
) -> Option<String> {
    if stage.kind != Some(StageKind::Review) {
        return None;
    }
    if let Err(why) = review::normalize_submission(summary, structured) {
        return Some(why);
    }
    review::standalone_refusal(summary, structured.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(raw: &str) -> AetherAgentId {
        AetherAgentId::parse(raw).unwrap()
    }

    fn review(owed: u32) -> AttemptReview {
        AttemptReview {
            key: "review_admitted:run:build:1:0".into(),
            read: BTreeSet::new(),
            rounds: 0,
            owed,
        }
    }

    #[test]
    fn an_attempt_admits_its_reviewers_and_one_verifier_then_refuses() {
        let mut store = Store::open_in_memory().unwrap();
        let review = review(1);
        for reviewer in ["agt_first", "agt_second"] {
            let refused = review.admit(&mut store, &agent(reviewer)).unwrap();
            assert_eq!(refused, None, "{reviewer} is within the cap");
        }
        let why = review
            .admit(&mut store, &agent("agt_third"))
            .unwrap()
            .expect("a third reviewer of a standard review is refused");
        assert!(
            why.contains("2 reviewers") && why.contains("`ESCALATE:`"),
            "{why}"
        );
        assert!(why.contains("correct the record"), "{why}");
        assert_eq!(review.refusal(&store).unwrap(), Some(why));
        assert!(!review.was_admitted(&store, &agent("agt_third")).unwrap());
    }

    #[test]
    fn a_replayed_admission_is_admitted_again_and_counts_once() {
        let mut store = Store::open_in_memory().unwrap();
        let review = review(1);
        let first = agent("agt_first");
        for _ in 0..3 {
            assert_eq!(review.admit(&mut store, &first).unwrap(), None);
        }
        assert!(review.was_admitted(&store, &first).unwrap());
        let second = agent("agt_second");
        assert_eq!(
            review.admit(&mut store, &second).unwrap(),
            None,
            "the replays took no slot"
        );
        assert_eq!(review.admit(&mut store, &second).unwrap(), None);
    }

    #[test]
    fn a_new_attempt_counts_from_nothing_and_strict_admits_four() {
        let mut store = Store::open_in_memory().unwrap();
        let earlier = review(3);
        for n in 0..4 {
            let reviewer = agent(&format!("agt_strict{n}"));
            assert_eq!(earlier.admit(&mut store, &reviewer).unwrap(), None);
        }
        let fifth = agent("agt_strict4");
        assert!(earlier.admit(&mut store, &fifth).unwrap().is_some());
        let later = AttemptReview {
            key: "review_admitted:run:build:2:0".into(),
            ..review(3)
        };
        assert_eq!(
            later.admit(&mut store, &fifth).unwrap(),
            None,
            "a new attempt starts a new count"
        );
    }

    #[test]
    fn a_warm_resume_keeps_its_attempts_count() {
        let run = archon_core::id::PipelineRunId::new();
        let store = Store::open_in_memory().unwrap();
        let first = super::super::tests::attempt(&run, 1, "agt_lead");
        let resumed = super::super::tests::attempt(&run, 1, "agt_lead");
        let retry = super::super::tests::attempt(&run, 2, "agt_lead");
        assert_ne!(first.id, resumed.id, "a warm resume runs anew");
        let key = |stage| AttemptReview::of(&store, stage, 1).unwrap().key;
        assert_eq!(key(&first), key(&resumed));
        assert_ne!(key(&first), key(&retry));
    }

    #[test]
    fn spare_slots_admit_nothing_past_the_round_cap_or_the_reviewers_read() {
        let mut store = Store::open_in_memory().unwrap();
        let capped = AttemptReview {
            rounds: REVIEW_ROUND_CAP,
            ..review(3)
        };
        let why = capped
            .admit(&mut store, &agent("agt_confirm"))
            .unwrap()
            .expect("no third round, whatever slots are spare");
        assert!(why.contains("no third round"), "{why}");
        let upgraded = AttemptReview {
            read: ["agt_first", "agt_second"].map(String::from).into(),
            ..review(1)
        };
        assert!(upgraded.was_admitted(&store, &agent("agt_first")).unwrap());
        let refused = upgraded.admit(&mut store, &agent("agt_third")).unwrap();
        assert!(
            refused.is_some(),
            "the reviewers read before the record count"
        );
        let mut later = review(1);
        assert_eq!(later.admit(&mut store, &agent("agt_new")).unwrap(), None);
        later.read.insert("agt_running_at_upgrade".into());
        let refused = later.admit(&mut store, &agent("agt_next")).unwrap();
        assert!(
            refused.is_some(),
            "one read after the record began counts too"
        );
    }
}
