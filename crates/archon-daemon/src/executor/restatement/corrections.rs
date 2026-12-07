//! The bounded correction of a refused record: [`RECORD_CORRECTIONS`] resubmissions at each
//! branch head before the stage fails. A correction never claims more than the refused record.

use std::collections::BTreeMap;
use std::path::Path;

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::run::{PipelineRun, REVIEW_NOT_ON_RECORD, RecordRepair, StageOutcome, StageRun};
use archon_pipeline::contract::RECORD_CORRECTIONS;
use archon_pipeline::review::Claim;
use archon_pipeline::{Refusal, Remedy};
use archon_queue::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Attempt;
use crate::context::DaemonContext;
use crate::worktree::daemon_git::DaemonGit;

/// The store key prefix of a live stage attempt's record corrections.
pub(super) const KEY_PREFIX: &str = "record_corrections:";

/// What a stage attempt's refused records stand at, by branch head: a head left
/// and returned to keeps its count and its claim.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Corrections {
    heads: BTreeMap<String, AtHead>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AtHead {
    /// Records refused at this head that a rewrite alone could answer.
    malformed: u32,
    /// The strictest review verdict a refused record of this head claimed.
    claim: Option<Claim>,
    /// Why the stage fails, once the cap is reached.
    spent: Option<String>,
    #[serde(default)]
    last_work: Option<String>,
    #[serde(default)]
    review_requested: bool,
    #[serde(default)]
    admitted_reviewer: Option<AetherAgentId>,
}

impl Corrections {
    /// Why a record of `head` claiming `claim` ([`claimed`]) is refused whatever else it holds.
    pub(super) fn bars(&self, head: &str, claim: Option<Claim>) -> Option<String> {
        let spent = self.spent_at(head).map(str::to_owned);
        spent.or_else(|| self.changes_verdict(head, claim))
    }

    /// Why `head`'s corrections are spent, once [`RECORD_CORRECTIONS`] are used.
    pub(super) fn spent_at(&self, head: &str) -> Option<&str> {
        assert!(!head.is_empty(), "a record is of a head");
        self.heads.get(head)?.spent.as_deref()
    }

    /// Why a record of `head` claiming `claim` claims more than a refused one of it did.
    fn changes_verdict(&self, head: &str, claim: Option<Claim>) -> Option<String> {
        assert!(!head.is_empty(), "a record is of a head");
        let at = self.heads.get(head)?;
        let was = at.claim?;
        // A record claiming nothing drops a refused fail, though not a pass.
        let lenient = claim.map_or(was == Claim::Fail, |now| now > was);
        lenient.then(|| {
            let now = claim.map_or_else(|| "nothing".to_owned(), |now| format!("{now:?}"));
            format!(
                "{REVIEW_NOT_ON_RECORD}: `review.verdict` claims {now}, but a refused record \
                 of head {} claimed {was:?}, and a correction never changes the verdict. \
                 Expected: the same verdict, or a new commit with the fix and its review",
                short(head)
            )
        })
    }

    /// The state after refusing a record of `head`, and what its agent is told.
    /// `prior` must not [bar](Self::bars) the record.
    pub(super) fn refuse(
        prior: Option<&Self>,
        head: &str,
        claim: Option<Claim>,
        refusal: Refusal,
    ) -> (Self, String) {
        let mut next = prior.cloned().unwrap_or_default();
        let at = next.heads.entry(head.to_owned()).or_default();
        assert!(at.spent.is_none(), "a spent head is never counted again");
        let counted = refusal.remedy == Remedy::Rewrite;
        at.review_requested = matches!(refusal.remedy, Remedy::ReviewWork | Remedy::FinalReview);
        at.malformed += u32::from(counted);
        at.claim = at.claim.into_iter().chain(claim).min();
        let why = refusal.why;
        let repeated = !counted && at.last_work.as_deref() == Some(why.as_str());
        at.last_work = (!counted).then(|| why.clone());
        at.spent = (at.malformed > RECORD_CORRECTIONS).then(|| {
            format!(
                "{why}. Record correction cap reached: {} malformed records at head {}",
                at.malformed,
                short(head)
            )
        });
        let told = match &at.spent {
            Some(spent) => format!(
                "{spent}. Stop resubmitting, and do not call `fail_task` for a record: your \
                 committed work stands. Complete the task with the record as you hold it; \
                 Archon's gate reads it again and gives a stage one repair turn to correct it"
            ),
            None if counted => format!(
                "{why}. Correct the record and call `submit_verdict` again before you finish: \
                 {} correction(s) left at head {}",
                RECORD_CORRECTIONS + 1 - at.malformed,
                short(head)
            ),
            None if repeated => format!(
                "The required work is unchanged. Perform the missing step below before calling \
                `submit_verdict` again. {why}"
            ),
            None => why,
        };
        (next, told)
    }

    /// Why a head whose cap is spent was refused, of any head.
    fn any_spent(&self) -> Option<&str> {
        self.heads.values().find_map(|at| at.spent.as_deref())
    }
}

/// What a submitted record claims of the review; a `no_change` one claims nothing,
/// as the gate reads no review of it.
pub(super) fn claimed(structured: Option<&Value>) -> Option<Claim> {
    if archon_pipeline::ship::no_change_reason(structured).is_some() {
        return None;
    }
    Claim::of(structured)
}

fn short(head: &str) -> &str {
    head.get(..12).unwrap_or(head)
}

/// The corrections of the attempt `stage` is a run of.
pub(super) fn load(store: &Store, stage: &StageRun) -> Result<Option<Corrections>, ArchonError> {
    let kept = store.kv_get(&Attempt::of(stage).key(KEY_PREFIX))?;
    Ok(kept.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

pub(super) fn save(
    store: &mut Store,
    stage: &StageRun,
    state: &Corrections,
) -> Result<(), ArchonError> {
    assert!(!stage.state.is_terminal(), "only a running stage submits");
    store.kv_set(
        &Attempt::of(stage).key(KEY_PREFIX),
        &serde_json::to_string(state)?,
    )
}

/// Consume a review request from precheck. A retried creation event keeps its admission.
pub(in crate::executor) fn take_review_request(
    store: &mut Store,
    stage: &StageRun,
    head: &str,
    reviewer: Option<&AetherAgentId>,
) -> Result<bool, ArchonError> {
    assert!(!stage.state.is_terminal());
    assert!(crate::worktree::stack::is_commit_id(head));
    let Some(mut state) = load(store, stage)? else {
        return Ok(false);
    };
    let Some(at) = state.heads.get_mut(head) else {
        return Ok(false);
    };
    if reviewer.is_some() && at.admitted_reviewer.as_ref() == reviewer {
        return Ok(true);
    }
    let requested = std::mem::take(&mut at.review_requested);
    if requested {
        if let Some(reviewer) = reviewer {
            at.admitted_reviewer = Some(reviewer.clone());
        }
        save(store, stage, &state)?;
    }
    Ok(requested)
}

/// The branch head of the run worktree `workspace`.
pub(in crate::executor) async fn head_of(workspace: &Path) -> Result<String, ArchonError> {
    let workspace = workspace.to_owned();
    let head = tokio::task::spawn_blocking(move || {
        DaemonGit::sealed_in(&workspace)
            .args(["rev-parse", "--verify", "HEAD"])
            .text()
    })
    .await
    .map_err(|e| ArchonError::io("record head task", std::io::Error::other(e)))??;
    let head = head.trim().to_owned();
    assert!(!head.is_empty(), "git prints the head it verified");
    Ok(head)
}

/// `outcome`, failed when the completed record is one the precheck of `stage`'s
/// attempt already refused for good: it changes the verdict, or its cap is spent
/// on an attempt with no repair turn left. With one left, the gate reads the
/// record in full and a refusal a rewrite answers gets that turn.
pub(in crate::executor) async fn bound(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    outcome: StageOutcome,
) -> Result<StageOutcome, ArchonError> {
    assert_eq!(stage.run, run.id, "a stage is bound by its own run");
    let StageOutcome::Completed { structured, .. } = &outcome else {
        return Ok(outcome);
    };
    let Some(state) = load(&*ctx.store.lock().await, stage)? else {
        return Ok(outcome);
    };
    let explicit_review = crate::executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?
        .is_some_and(|spawn| spawn.explicit_reviews);
    let repairable = stage.record_repair == Some(RecordRepair::Open);
    let barred = match head_of(&run.workspace).await {
        Ok(head) => {
            let spent = state.spent_at(&head).filter(|_| !repairable);
            let spent = spent.map(str::to_owned);
            if explicit_review {
                spent
            } else {
                spent.or_else(|| state.changes_verdict(&head, claimed(structured.as_ref())))
            }
        }
        // Nothing to compare with: what the cap already refused stays refused.
        Err(error) => state.any_spent().map(|why| format!("{why} ({error})")),
    };
    Ok(match barred {
        Some(error) => StageOutcome::Failed {
            error,
            infra: false,
        },
        None => outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const NEXT: &str = "89abcdef0123456789abcdef0123456789abcdef";

    fn malformed() -> Refusal {
        Refusal::new("`pr.body` is empty", Remedy::Rewrite)
    }

    fn refused(prior: Option<&Corrections>, claim: Claim) -> (Corrections, String) {
        Corrections::refuse(prior, HEAD, Some(claim), malformed())
    }

    #[test]
    fn a_head_takes_two_corrections_and_the_next_refusal_is_final() {
        let (first, told) = refused(None, Claim::Pass);
        assert!(told.contains("2 correction(s) left"), "{told}");
        let (second, told) = refused(Some(&first), Claim::Pass);
        assert!(told.contains("1 correction(s) left"), "{told}");
        assert_eq!(second.bars(HEAD, Some(Claim::Pass)), None);
        let (third, told) = refused(Some(&second), Claim::Pass);
        assert!(told.contains("do not call `fail_task`"), "{told}");
        assert!(told.contains("Complete the task"), "{told}");
        let why = third.bars(HEAD, Some(Claim::Pass)).expect("spent");
        assert!(why.starts_with("`pr.body` is empty. "), "{why}");
        assert!(why.contains("cap reached: 3 malformed"), "{why}");
        assert_eq!(third.bars(NEXT, Some(Claim::Pass)), None, "a new head");
        let (fresh, told) = Corrections::refuse(Some(&third), NEXT, None, malformed());
        assert!(told.contains("2 correction(s) left"), "{told}");
        assert!(
            fresh.bars(HEAD, Some(Claim::Pass)).is_some(),
            "a head returned to stays spent"
        );
    }

    #[test]
    fn a_refusal_that_needs_more_than_a_rewrite_is_not_counted() {
        let mut state = None;
        for attempt in 0..4 {
            let unread = Refusal::work("no reviewer passed the head");
            let (next, told) = Corrections::refuse(state.as_ref(), HEAD, None, unread);
            assert!(told.ends_with("no reviewer passed the head"), "{told}");
            assert_eq!(told.contains("Perform the missing step"), attempt > 0);
            assert_eq!((next.heads[HEAD].malformed, next.any_spent()), (0, None));
            state = Some(next);
        }
    }

    #[test]
    fn a_correction_never_claims_more_than_the_refused_record() {
        let (failed, _) = refused(None, Claim::Fail);
        for lenient in [Claim::Pass, Claim::Skipped] {
            let why = failed.bars(HEAD, Some(lenient)).expect("barred");
            assert!(why.contains("never changes the verdict"), "{why}");
        }
        assert_eq!(failed.bars(HEAD, Some(Claim::Fail)), None);
        assert_eq!(failed.bars(NEXT, Some(Claim::Pass)), None);
        let why = failed.bars(HEAD, None).expect("a dropped fail");
        assert!(why.contains("claims nothing"), "{why}");
        // Neither a later submission nor one claiming nothing forgets the fail.
        let (later, _) = Corrections::refuse(Some(&failed), HEAD, None, malformed());
        assert!(later.bars(HEAD, Some(Claim::Pass)).is_some());
        // A refusal at another head forgets neither.
        let (moved, _) = Corrections::refuse(Some(&later), NEXT, None, malformed());
        assert!(moved.bars(HEAD, Some(Claim::Pass)).is_some());
        let (passed, _) = refused(None, Claim::Pass);
        assert!(passed.bars(HEAD, Some(Claim::Skipped)).is_some());
        assert_eq!(passed.bars(HEAD, Some(Claim::Fail)), None);
        assert_eq!(passed.bars(HEAD, None), None, "nothing left to ship");
    }

    #[test]
    fn a_no_change_record_claims_nothing_of_the_review() {
        let review = serde_json::json!({"verdict": "fail"});
        let reviewed = serde_json::json!({"review": review});
        assert_eq!(claimed(Some(&reviewed)), Some(Claim::Fail));
        let unchanged = serde_json::json!({"no_change": {"reason": "done"}, "review": review});
        assert_eq!(claimed(Some(&unchanged)), None);
        assert_eq!(claimed(None), None);
    }
}
