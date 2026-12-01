//! A lead that ends its task early: it completed with no stage result, or
//! with one that says the work is unfinished. Its agent outlives the task
//! (`SpawnPlan::outlives_task`), so the slot's next run resumes it once, warm,
//! before any cold retry; a second early end settles as it stands.

use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_queue::Store;

use super::spawn::{self, KeptAgent};

/// How the error of an attempt that ended early starts; a retry finds it by this.
pub(super) const ENDED: &str = "The lead ended its task without its stage result";

/// The most of the lead's own summary the early end's error keeps.
const KEPT_SUMMARY_CHARS: usize = 1500;

/// Whether a completed result is an early end: it states no failure of its
/// own, and its structured result holds no stage record (`commit` or
/// `no_change`) or says the work is `unfinished`. Read structurally only.
pub(super) fn ended_early(summary: &str, structured: Option<&serde_json::Value>) -> bool {
    if StageOutcome::states_failure(summary, structured) {
        return false;
    }
    let Some(serde_json::Value::Object(result)) = structured else {
        return true;
    };
    let unfinished = result.get("unfinished") == Some(&serde_json::Value::Bool(true));
    let recorded = result.contains_key("commit") || result.contains_key("no_change");
    unfinished || !recorded
}

/// Whether the agent of `stage` outlives its task, so a warm resume can reach it.
pub(super) fn outlives_task(store: &Store, stage: &StageRunId) -> Result<bool, ArchonError> {
    match spawn::load_spawn(store, stage) {
        Ok(spawn) => Ok(spawn.request.keep),
        Err(ArchonError::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether `stage` is itself the warm resume of an early end.
pub(super) fn is_resume(store: &Store, stage: &StageRunId) -> Result<bool, ArchonError> {
    match spawn::load_spawn(store, stage) {
        Ok(spawn) => Ok(spawn.premature_resume),
        Err(ArchonError::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The error an early end with `summary` is recorded under.
pub(super) fn failure(summary: &str) -> String {
    let said = archon_core::run::clip(summary.trim(), KEPT_SUMMARY_CHARS);
    let error = match said.is_empty() {
        true => format!("{ENDED}."),
        false => format!("{ENDED}. It said: {said}"),
    };
    assert!(error.starts_with(ENDED), "a retry finds an early end by its error");
    error
}

/// The lead of `failed`, which ended early, told to go on; `None` without one.
pub(super) fn resume_of(failed: &StageRun) -> Option<KeptAgent> {
    let agent = failed.aether_agent.clone()?;
    assert!(
        matches!(&failed.state, StageState::Failed { error } if error.starts_with(ENDED)),
        "only an early end is resumed warm"
    );
    assert!(!failed.infrastructure_failure, "an early end is the lead's own");
    Some(KeptAgent {
        agent,
        message: continuation_note(),
        asked_record: None,
        notes: Vec::new(),
    })
}

/// What a lead resumed after an early end is told.
fn continuation_note() -> String {
    let note = "Your task ended without the stage result your instructions ask for, or with one \
                that says the work is unfinished. Archon resumed you once to finish it: your \
                worktree, history and the agents you delegated stand, and every review already \
                on record still counts, so a head a passing review read needs no new one. Finish \
                the work, then end your turn with the final message your instructions ask for, \
                its fenced `json` block included. That task has ended, so do not call \
                `complete_task`. If you cannot finish, start the message with `FAILED:` and say \
                why."
        .to_owned();
    assert!(note.contains("`json` block"), "the note asks for the record");
    note
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_result_without_a_stage_record_or_saying_unfinished_ended_early() {
        assert!(ended_early("I reviewed the change.", None));
        assert!(ended_early("done", Some(&json!({"review": {"verdict": "pass"}}))));
        assert!(ended_early("done", Some(&json!("not an object"))));
        let unfinished = json!({"commit": "a", "tree": "b", "unfinished": true});
        assert!(ended_early("partial", Some(&unfinished)));
    }

    #[test]
    fn a_stage_record_or_a_stated_failure_is_no_early_end() {
        let shipped = json!({"commit": "a", "tree": "b", "unfinished": false});
        assert!(!ended_early("shipped", Some(&shipped)));
        let none = json!({"no_change": {"reason": "already done"}});
        assert!(!ended_early("nothing to do", Some(&none)));
        assert!(!ended_early("BLOCKED: no access", None));
        assert!(!ended_early("ESCALATE: too large", None));
    }

    #[test]
    fn an_early_end_keeps_what_the_lead_said_under_its_marker() {
        let error = failure("  I stopped after the review.  ");
        assert!(error.starts_with(ENDED), "{error}");
        assert!(error.ends_with("It said: I stopped after the review."), "{error}");
        assert_eq!(failure(""), format!("{ENDED}."));
        let long = "x".repeat(KEPT_SUMMARY_CHARS * 2);
        assert!(failure(&long).chars().count() < KEPT_SUMMARY_CHARS + ENDED.len() + 40);
    }
}
