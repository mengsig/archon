use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::protocol::Reply;
use archon_core::run::StageOutcome;
use archon_pipeline::review::{self as review_record, Claim};

use super::corrections::{self, Corrections, Refusal};
use super::{RecordCheck, Submitted, check, contract, held_stage};
use crate::context::DaemonContext;
use crate::executor::{refresh, review, ship};

impl RecordCheck {
    pub(super) async fn check(
        &self,
        ctx: &DaemonContext,
        agent: &AetherAgentId,
        sent: &Submitted<'_>,
    ) -> Result<Reply, ArchonError> {
        let head = corrections::head_of(&self.run.workspace).await?;
        let refusal = self.verify(ctx, sent).await?;
        let table = ctx.runs.lock().await;
        let mut store = ctx.store.lock().await;
        let Some(stage) = held_stage(&store, agent)?.filter(|stage| stage.id == self.stage.id)
        else {
            return Err(ArchonError::Forbidden(
                "the stage ended or was replaced during precheck".into(),
            ));
        };
        if contract(&table, &stage)? != self.contract {
            return Err(ArchonError::Unavailable(
                "the stage contract changed during precheck; submit again".into(),
            ));
        }
        let claim = Claim::of(sent.structured);
        let kept = corrections::load(&store, &stage)?;
        if let Some(why) = kept.as_ref().and_then(|kept| kept.bars(&head, claim)) {
            return Err(ArchonError::Invalid(why));
        }
        if let Some(refusal) = refusal {
            let (next, told) = Corrections::refuse(kept.as_ref(), &head, claim, refusal);
            corrections::save(&mut store, &stage, &next)?;
            tracing::info!(stage = %stage.id, %told, "record refused before completion");
            return Err(ArchonError::Invalid(told));
        }
        if self.contract.verdict {
            return check(&mut store, &stage, sent).map(Reply::VerdictCheck);
        }
        Ok(Reply::Ok)
    }

    /// Why settlement would refuse the records of `sent`; `None` when they hold.
    async fn verify(
        &self,
        ctx: &DaemonContext,
        sent: &Submitted<'_>,
    ) -> Result<Option<Refusal>, ArchonError> {
        let owed = self.contract.owed;
        assert!(owed.requires_records(), "only owed records are verified");
        assert_eq!(self.stage.run, self.run.id, "verify in the stage's own run");
        let malformed = |why| Refusal {
            why,
            malformed: true,
        };
        if sent.structured.is_none() {
            return Ok(archon_pipeline::record_defect(owed, None).map(malformed));
        }
        let mut outcome = StageOutcome::Completed {
            summary: sent.summary.to_owned(),
            structured: sent.structured.cloned(),
        };
        if owed.ship_record {
            outcome = ship::verify_record(ctx, &self.run, outcome).await?;
        }
        // Read once abbreviated ids are resolved, as settlement reads the record.
        if let StageOutcome::Completed { structured, .. } = &outcome
            && let Some(why) = archon_pipeline::record_defect(owed, structured.as_ref())
        {
            return Ok(Some(malformed(why)));
        }
        let outcome = refresh::verify_unreviewed(ctx, &self.run, owed, outcome).await?;
        let (outcome, _) = review::verify(ctx, &self.run, &self.stage, owed, outcome).await?;
        let why = match outcome {
            StageOutcome::Completed { structured, .. } => {
                archon_pipeline::check_records(owed, structured.as_ref()).err()
            }
            StageOutcome::Failed { error, .. } => Some(error),
            other => unreachable!("record verification cannot produce {other:?}"),
        };
        match why {
            Some(why) => self.unheld(ctx, sent, why).await.map(Some),
            None => Ok(None),
        }
    }

    /// The refusal of a record that did not hold: malformed when its reviewer
    /// list is at fault itself, so only rewriting it answers.
    async fn unheld(
        &self,
        ctx: &DaemonContext,
        sent: &Submitted<'_>,
        why: String,
    ) -> Result<Refusal, ArchonError> {
        assert!(!why.is_empty(), "a refusal says why");
        let needed = self.contract.owed.review.map_or(0, |duty| duty.reviewers);
        let named = sent.structured.and_then(review_record::claimed_reviewers);
        let malformed = match named {
            Some(named) if needed > 0 => {
                review::list_at_fault(ctx, &self.run, &self.stage, &named, needed).await?
            }
            _ => false,
        };
        Ok(Refusal { why, malformed })
    }
}
