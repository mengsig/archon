//! The bounded correction of a refused record. While its agent runs, a malformed
//! record may be resubmitted [`RECORD_CORRECTIONS`] times at one branch head; one
//! more and the stage fails with that refusal. A new head starts over, and owes its
//! review as ever. A correction never makes a record claim more than the refused one.

use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::run::{PipelineRun, REVIEW_NOT_ON_RECORD, StageOutcome, StageRun};
use archon_pipeline::contract::RECORD_CORRECTIONS;
use archon_pipeline::review::Claim;
use archon_queue::Store;
use serde::{Deserialize, Serialize};

use super::Attempt;
use crate::context::DaemonContext;
use crate::worktree::daemon_git::DaemonGit;

/// The store key prefix of a live stage attempt's record corrections.
pub(super) const KEY_PREFIX: &str = "record_corrections:";

/// Why the precheck refused a submitted record.
pub(super) struct Refusal {
    pub why: String,
    /// Rewriting the record alone can answer it, so it counts against the cap.
    pub malformed: bool,
}

/// What a stage attempt's refused records at one head stand at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Corrections {
    head: String,
    /// Malformed records refused at `head`.
    malformed: u32,
    /// The strictest review verdict a refused record of `head` claimed.
    claim: Option<Claim>,
    /// Why the stage fails, once the cap is reached.
    spent: Option<String>,
}

impl Corrections {
    /// Why a record of `head` claiming `claim` is refused whatever else it holds.
    pub(super) fn bars(&self, head: &str, claim: Option<Claim>) -> Option<String> {
        assert!(!head.is_empty(), "a record is of a head");
        if self.head != head {
            return None;
        }
        if self.spent.is_some() {
            return self.spent.clone();
        }
        let (was, now) = self.claim.zip(claim)?;
        (now > was).then(|| {
            format!(
                "{REVIEW_NOT_ON_RECORD}: `review.verdict` claims {now:?}, but a refused record \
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
        let prior = prior.filter(|prior| prior.head == head);
        assert!(
            prior.is_none_or(|prior| prior.spent.is_none()),
            "a spent head is never counted again"
        );
        let malformed = prior.map_or(0, |p| p.malformed) + u32::from(refusal.malformed);
        let claimed = prior.and_then(|p| p.claim).into_iter().chain(claim).min();
        let why = refusal.why;
        let spent = (malformed > RECORD_CORRECTIONS).then(|| {
            format!(
                "{why}. Record correction cap reached: {malformed} malformed records at head {}",
                short(head)
            )
        });
        let told = match &spent {
            Some(spent) => format!("{spent}. The stage fails with this: call `fail_task` with it"),
            None if refusal.malformed => format!(
                "{why}. Correct the record and call `submit_verdict` again before you finish: \
                 {} correction(s) left at head {}",
                RECORD_CORRECTIONS + 1 - malformed,
                short(head)
            ),
            None => why,
        };
        let next = Self {
            head: head.to_owned(),
            malformed,
            claim: claimed,
            spent,
        };
        (next, told)
    }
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

/// The branch head of the run worktree `workspace`.
pub(super) async fn head_of(workspace: &Path) -> Result<String, ArchonError> {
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
/// attempt already refused for good: its cap is spent, or it changes the verdict.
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
    let barred = match head_of(&run.workspace).await {
        Ok(head) => state.bars(&head, Claim::of(structured.as_ref())),
        // Nothing to compare with: what the cap already refused stays refused.
        Err(error) => state.spent.map(|why| format!("{why} ({error})")),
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
        Refusal {
            why: "`pr.body` is empty".into(),
            malformed: true,
        }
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
        assert!(told.contains("call `fail_task`"), "{told}");
        let why = third.bars(HEAD, Some(Claim::Pass)).expect("spent");
        assert!(why.starts_with("`pr.body` is empty. "), "{why}");
        assert!(why.contains("cap reached: 3 malformed"), "{why}");
        assert_eq!(third.bars(NEXT, Some(Claim::Pass)), None, "a new head");
        let (fresh, told) = Corrections::refuse(Some(&third), NEXT, None, malformed());
        assert_eq!(fresh.malformed, 1, "{told}");
    }

    #[test]
    fn a_refusal_that_needs_more_than_a_rewrite_is_not_counted() {
        let mut state = None;
        for _ in 0..4 {
            let unread = Refusal {
                why: "no reviewer passed the head".into(),
                malformed: false,
            };
            let (next, told) = Corrections::refuse(state.as_ref(), HEAD, None, unread);
            assert_eq!(told, "no reviewer passed the head");
            assert_eq!((next.malformed, &next.spent), (0, &None));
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
        // Neither a later submission nor one claiming nothing forgets the fail.
        let (later, _) = Corrections::refuse(Some(&failed), HEAD, None, malformed());
        assert!(later.bars(HEAD, Some(Claim::Pass)).is_some());
        let (passed, _) = refused(None, Claim::Pass);
        assert!(passed.bars(HEAD, Some(Claim::Skipped)).is_some());
        assert_eq!(passed.bars(HEAD, Some(Claim::Fail)), None);
    }
}
