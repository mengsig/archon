use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::protocol::Reply;
use archon_core::run::StageOutcome;
use archon_pipeline::Refusal;
use archon_pipeline::review::Claim;

use super::corrections::{self, Corrections};
use super::{RecordCheck, Submitted, check, contract, held_stage};
use crate::context::DaemonContext;
use crate::executor::{refresh, review, review_post, ship};

impl RecordCheck {
    pub(super) async fn check(
        &self,
        ctx: &DaemonContext,
        agent: &AetherAgentId,
        sent: &Submitted<'_>,
    ) -> Result<Reply, ArchonError> {
        let head = corrections::head_of(&self.run.workspace).await?;
        let (refusal, checked) = self.verify(ctx, sent).await?;
        // Read after verification, the last wait before the lead posts.
        let held = (&self.run, &self.stage);
        let moved = review_post::moved_before_post(ctx, held, sent.structured).await?;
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
        if let Some(moved) = moved {
            // The stage still holds the run, so its pass is the one the moved head voids.
            review_post::forget(&mut store, &self.run.item)?;
            return Err(ArchonError::Invalid(moved));
        }
        let kept = corrections::load(&store, &stage)?;
        let claims = corrections::claimed(sent.structured);
        if let Some(why) = kept.as_ref().and_then(|kept| kept.bars(&head, claims)) {
            return Err(ArchonError::Invalid(why));
        }
        if let Some(refusal) = refusal {
            let claim = Claim::of(sent.structured);
            let (next, told) = Corrections::refuse(kept.as_ref(), &head, claim, refusal);
            corrections::save(&mut store, &stage, &next)?;
            tracing::info!(stage = %stage.id, %told, "record refused before completion");
            return Err(ArchonError::Invalid(told));
        }
        // Kept before the lead posts its comment, so a refused post keeps the review.
        review_post::record(&mut store, (&self.run, &stage), checked.as_ref())?;
        if self.contract.verdict {
            return check(&mut store, &stage, sent).map(Reply::VerdictCheck);
        }
        Ok(Reply::Ok)
    }

    /// Why settlement would refuse the records of `sent`, `None` when they hold,
    /// beside the record as settlement would store it once its review was checked.
    async fn verify(
        &self,
        ctx: &DaemonContext,
        sent: &Submitted<'_>,
    ) -> Result<(Option<Refusal>, Option<serde_json::Value>), ArchonError> {
        let owed = self.contract.owed;
        assert!(owed.requires_records(), "only owed records are verified");
        assert_eq!(self.stage.run, self.run.id, "verify in the stage's own run");
        if sent.structured.is_none() {
            return Ok((archon_pipeline::check_records(owed, None).err(), None));
        }
        let mut outcome = StageOutcome::Completed {
            summary: sent.summary.to_owned(),
            structured: sent.structured.cloned(),
        };
        if owed.ship_record {
            let (resolved, refusal) = ship::check_record(ctx, &self.run, outcome).await?;
            if refusal.is_some() {
                return Ok((refusal, None));
            }
            outcome = resolved;
        }
        let refusal = refresh::refused_unreviewed(ctx, &self.run, owed, &outcome).await?;
        if refusal.is_some() {
            return Ok((refusal, None));
        }
        if let Some(duty) = owed
            .review
            .filter(|duty| duty.reviewers > 0 && !duty.may_skip)
            && Claim::of(sent.structured).is_none()
            && archon_pipeline::ship::no_change_reason(sent.structured).is_none()
            && let Some(refusal) =
                review::missing_review_precheck(ctx, &self.run, &self.stage, duty.reviewers).await?
        {
            return Ok((Some(refusal), None));
        }
        let (outcome, verified) =
            review::verify(ctx, &self.run, &self.stage, owed, outcome).await?;
        let StageOutcome::Completed { structured, .. } = outcome else {
            unreachable!("review verification keeps a completion completed, not {outcome:?}")
        };
        let mut refusal = archon_pipeline::check_records(owed, structured.as_ref()).err();
        if let Some(refusal) = &mut refusal {
            refusal.review_decisions = verified.decisions;
        }
        Ok((refusal, structured))
    }
}
