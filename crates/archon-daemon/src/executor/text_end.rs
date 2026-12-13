//! A stage agent that ends its turn in plain text, without `complete_task`
//! (Aether 1.5.4 marks such a result `ended_without_completion`), while its
//! stage still owes a record is neither passed nor failed on that text. The
//! stage is held and the orchestrator is told what is owed; it resumes the
//! agent (`resume_agent`, [`super::wake`]) or fails the stage (`fail_stage`).
//! With no decision within [`DECISION_WINDOW_MINUTES`] the sweep fails it.
//! The state machine and its keys are described in [`super::wake`].

use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId, StageRunId};
use archon_core::notify::NotificationKind;
use archon_core::run::{PipelineRun, StageOutcome, StageRun, StageState, Verdict, VerdictNote};
use archon_pipeline::spec::Owed;
use archon_queue::Store;
use serde::{Deserialize, Serialize};

use super::{FollowUp, settle, wake};
use crate::context::DaemonContext;
use crate::triggers::{self, TriggerEvent};

/// How long a held stage waits for a decision before it fails.
pub(crate) const DECISION_WINDOW_MINUTES: i64 = 30;
const KEY_PREFIX: &str = "text_end:";
/// Most characters of the agent's last message the event carries.
const LAST_MESSAGE_CHARS: usize = 2_000;
/// Starts the failure of a stage whose hold ran out or that was failed.
pub(crate) const TEXT_END_FAILURE: &str = "TEXT-ONLY END:";
const DECIDE: &str = "Resume the agent with resume_agent and a message saying what to hand in, \
                      or fail the stage with fail_stage.";

/// A stage held on the text-only end of `task`, as stored under [`key`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Hold {
    pub task: AetherTaskId,
    pub agent: AetherAgentId,
    pub item: QueueItemId,
    pub run: PipelineRunId,
    pub stage: String,
    pub owed: Vec<String>,
    pub at: Timestamp,
    pub decide_by: Timestamp,
    /// The failure the stage settles with, once it is being failed: from
    /// then on no resume is accepted, and a crash settles it again.
    #[serde(default)]
    pub failing: Option<String>,
    /// The held task ended again while a note to its agent was pending:
    /// applying the note settles that end, which no event repeats.
    #[serde(default)]
    pub ended_again: bool,
    /// [`end_print`] of the held end: read again, it is that end replayed
    /// (a reconnect re-reads every task), never an answer to a note.
    #[serde(default)]
    pub held_end: Option<String>,
}

/// A fingerprint of a completion, its final message and its record, by which
/// a replay of a held end is told from a new end; `None` for any other
/// outcome. The same words with a record are a new end: a note's answer.
pub(crate) fn end_print(outcome: &StageOutcome) -> Option<String> {
    use sha2::{Digest, Sha256};
    let StageOutcome::Completed {
        summary,
        structured,
    } = outcome
    else {
        return None;
    };
    let mut hash = Sha256::new();
    hash.update(summary.trim().as_bytes());
    if let Some(record) = structured {
        // A byte no text holds parts the words from the record.
        hash.update([0xff]);
        hash.update(record.to_string().as_bytes());
    }
    let print: String = (hash.finalize().iter())
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(print.len(), 64, "a sha256 is 32 bytes");
    Some(print)
}

impl Hold {
    /// Whether `outcome` is the end this hold was made on, read again.
    pub(crate) fn replays(&self, outcome: &StageOutcome) -> bool {
        self.held_end.is_some() && self.held_end == end_print(outcome)
    }
}

pub(crate) fn key(stage: &StageRunId) -> String {
    format!("{KEY_PREFIX}{stage}")
}

/// The hold of `stage`, if any.
pub(crate) fn held(store: &Store, stage: &StageRunId) -> Result<Option<Hold>, ArchonError> {
    let Some(raw) = store.kv_get(&key(stage))? else {
        return Ok(None);
    };
    let hold: Hold = serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("text-only end hold of {stage}: {e}")))?;
    assert!(!hold.owed.is_empty(), "a hold names what is owed");
    assert!(hold.decide_by > hold.at, "a hold has a decision window");
    Ok(Some(hold))
}

/// The ids of every held stage.
fn all(store: &Store) -> Result<Vec<StageRunId>, ArchonError> {
    let mut ids = Vec::new();
    for (raw_key, _) in store.kv_prefix(KEY_PREFIX)? {
        let raw_id = raw_key
            .strip_prefix(KEY_PREFIX)
            .expect("kv_prefix keeps the prefix");
        let id = StageRunId::parse(raw_id)
            .map_err(|e| ArchonError::Corrupt(format!("text-only end key {raw_key}: {e}")))?;
        ids.push(id);
    }
    Ok(ids)
}

fn save(store: &mut Store, stage: &StageRunId, hold: &Hold) -> Result<(), ArchonError> {
    assert!(hold.decide_by > hold.at, "a hold has a decision window");
    assert!(!hold.owed.is_empty(), "a hold names what is owed");
    store.kv_set(&key(stage), &serde_json::to_string(hold)?)
}

/// What a result still owes: every record the gate would refuse, and a
/// `gated` stage's verdict when its text states none it can read.
pub(super) fn owed_by(owed: Owed, gated: bool, outcome: &StageOutcome) -> Vec<String> {
    let StageOutcome::Completed {
        summary,
        structured,
    } = outcome
    else {
        return Vec::new();
    };
    let mut missing = Vec::new();
    // The gate stops at its first refusal; the agent is told every record owed.
    let alone = Owed {
        ship_record: false,
        ..owed
    };
    let checks = [
        Some(owed),
        (owed.ship_record && owed.review.is_some()).then_some(alone),
    ];
    for check in checks.into_iter().flatten() {
        if let Err(refusal) = archon_pipeline::check_records(check, structured.as_ref()) {
            assert!(!refusal.why.is_empty(), "a refusal says why");
            if !missing.contains(&refusal.why) {
                missing.push(refusal.why);
            }
        }
    }
    let (verdict, note) = Verdict::read(summary, structured.as_ref());
    if gated && verdict == Verdict::Unknown {
        let why = match note {
            Some(VerdictNote::HedgedVerdict) => "a verdict stated plainly (its text hedges)",
            _ => "a verdict (a final VERDICT: line)",
        };
        missing.push(why.to_owned());
    }
    missing
}

/// Hold `stage` when its agent ended its current task in text and `outcome`
/// still owes something; `true` while it is held, so the caller settles
/// nothing. The caller holds the stage's turn lock. A held task that settles
/// again is judged anew: a revived turn may have handed in what was owed.
pub(super) async fn hold(
    ctx: &DaemonContext,
    (run, stage): (&PipelineRun, &StageRun),
    owed: Owed,
    gated: bool,
    outcome: &StageOutcome,
) -> Result<bool, ArchonError> {
    assert_eq!(stage.run, run.id, "the stage belongs to the run");
    let (Some(agent), Some(task)) = (&stage.aether_agent, &stage.aether_task) else {
        return Ok(false);
    };
    let (earlier, waking) = {
        let store = ctx.store.lock().await;
        let earlier = held(&store, &stage.id)?.filter(|hold| hold.task == *task);
        (earlier, wake::pending_on(&store, stage)?.is_some())
    };
    if earlier.as_ref().is_some_and(|hold| hold.failing.is_some()) || (earlier.is_some() && waking)
    {
        // Being failed, or a resume is being applied: that decides, not this event.
        return Ok(true);
    }
    let missing = owed_by(owed, gated, outcome);
    if missing.is_empty() || !ctx.backend.ended_in_text(task).await? {
        if earlier.is_some() {
            release_if(ctx, &stage.id, task).await?;
        }
        return Ok(false);
    }
    if earlier.is_some() {
        return Ok(true);
    }
    let StageOutcome::Completed { summary, .. } = outcome else {
        unreachable!("only a completion owes a record");
    };
    let at = archon_core::now();
    let hold = Hold {
        task: task.clone(),
        agent: agent.clone(),
        item: run.item.clone(),
        run: run.id.clone(),
        stage: stage.stage_id.clone(),
        owed: missing,
        at,
        decide_by: at + chrono::Duration::minutes(DECISION_WINDOW_MINUTES),
        failing: None,
        ended_again: false,
        held_end: end_print(outcome),
    };
    assert!(hold.held_end.is_some(), "a held end is a completion");
    announce(ctx, &stage.id, &hold, summary).await
}

/// Record that `stage`'s held `task` ended again while a note was pending.
pub(super) fn mark_ended_again(
    store: &mut Store,
    stage: &StageRunId,
    (task, outcome): (&AetherTaskId, &StageOutcome),
) -> Result<(), ArchonError> {
    let Some(mut hold) = held(store, stage)? else {
        return Ok(());
    };
    if hold.task != *task || hold.failing.is_some() || hold.ended_again {
        return Ok(());
    }
    if hold.replays(outcome) {
        tracing::info!(%stage, %task, "the held end read again; not a note's answer");
        return Ok(());
    }
    hold.ended_again = true;
    save(store, stage, &hold)
}

/// Drop `stage`'s hold if it is still the hold of `task`.
async fn release_if(
    ctx: &DaemonContext,
    stage: &StageRunId,
    task: &AetherTaskId,
) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    if held(&store, stage)?.is_some_and(|hold| hold.task == *task && hold.failing.is_none()) {
        store.kv_delete(&key(stage))?;
    }
    Ok(())
}

/// Record `hold` and tell the orchestrator, in one write, unless the stage
/// moved on from the task meanwhile; `true` when it is held.
async fn announce(
    ctx: &DaemonContext,
    id: &StageRunId,
    hold: &Hold,
    last_message: &str,
) -> Result<bool, ArchonError> {
    let event = TriggerEvent::StageEndedInText {
        item: hold.item.clone(),
        stage: hold.stage.clone(),
        stage_run: id.clone(),
        run: hold.run.clone(),
        agent: hold.agent.clone(),
        last_message: clip(last_message, LAST_MESSAGE_CHARS),
        owed: hold.owed.clone(),
        decide_by: hold.decide_by,
        note: DECIDE.to_owned(),
    };
    let raw = serde_json::to_string(hold)?;
    {
        let mut store = ctx.store.lock().await;
        let current = store.stage_run(id)?;
        if current.state != StageState::Running || current.aether_task.as_ref() != Some(&hold.task)
        {
            tracing::info!(stage = %id, task = %hold.task, "a superseded task ended in text; nothing held");
            return Ok(false);
        }
        triggers::hold_text_end(&mut store, event, (&key(id), &raw))?;
    }
    triggers::wake(ctx);
    let text = format!(
        "Stage {} of {} ended in text and still owes {}; it waits for resume_agent {} or fail_stage until {}.",
        hold.stage,
        hold.item,
        hold.owed.join("; "),
        hold.agent,
        hold.decide_by.format("%H:%M UTC"),
    );
    let (item, run) = (Some(&hold.item), Some(&hold.run));
    super::finish::notify(ctx, NotificationKind::Decision, &text, item, run).await?;
    Ok(true)
}

/// `text` cut to at most `chars` characters, marked when cut.
fn clip(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        None => text.to_owned(),
        Some((at, _)) => format!("{}…", &text[..at]),
    }
}

/// The error a held stage fails with. With no decision (`unattended`) a
/// refused record leads it, so the one automatic record repair still runs.
pub(crate) fn failure_error(hold: &Hold, why: &str, unattended: bool) -> String {
    assert!(!why.trim().is_empty(), "a failed hold says why");
    assert!(!hold.owed.is_empty(), "a hold names what is owed");
    let headline = format!(
        "{TEXT_END_FAILURE} the stage agent {} ended its turn in text and still owes {}; {why}",
        hold.agent,
        hold.owed.join("; ")
    );
    let refusal = hold
        .owed
        .iter()
        .find(|owed| archon_pipeline::opens_with_record_refusal(owed));
    match refusal {
        Some(refusal) if unattended => format!("{refusal} ({headline})"),
        _ => headline,
    }
}

/// Why a held stage fails when no decision came within its window.
fn timeout_why() -> String {
    format!("no resume or fail decision came within {DECISION_WINDOW_MINUTES} minutes")
}

/// Who fails a held stage: a decision (the orchestrator's or the operator's)
/// taken on the stage's task it saw, or the sweep, at `now`, once the window
/// ran out.
#[derive(Debug, Clone)]
pub(crate) enum FailedBy {
    Decision(Option<AetherTaskId>),
    Timeout(Timestamp),
}

/// Fail held `stage` with `why`. The failure is stored first, so a resume is
/// refused from then on and a crash settles it again; the hold goes once the
/// stage settled. Refused, for a decision, while a resume is being applied:
/// Aether may have woken the agent already. A timeout never fails a stage
/// whose resume is pending, nor a hold whose window was restarted.
pub(crate) async fn fail(
    ctx: &DaemonContext,
    stage: &StageRunId,
    why: &str,
    by: FailedBy,
) -> Result<FollowUp, ArchonError> {
    let _turn = super::turn_lock(ctx, stage).await;
    let error = {
        let mut store = ctx.store.lock().await;
        let refuse = |why: String| match by {
            FailedBy::Decision(_) => Err(ArchonError::Invalid(why)),
            FailedBy::Timeout(_) => Ok(None),
        };
        match failing_error(&mut store, stage, why, &by)? {
            Ok(error) => Some(error),
            Err(refusal) => refuse(refusal)?,
        }
    };
    let Some(error) = error else {
        return Ok(FollowUp::default());
    };
    Box::pin(settle_failure(ctx, stage, error)).await
}

/// Why a timeout may not fail held `current` at `now`: its window is open, or
/// a pause holds it. Read in the stage's turn, so no pause lands unseen.
fn timeout_waits(
    store: &Store,
    current: &StageRun,
    hold: &Hold,
    now: Timestamp,
) -> Result<Option<String>, ArchonError> {
    assert!(!current.state.is_terminal(), "only a live stage waits");
    assert_eq!(current.aether_task.as_ref(), Some(&hold.task), "its hold");
    let stage = &current.id;
    if now < hold.decide_by {
        return Ok(Some(format!(
            "stage {stage}'s decision window is still open"
        )));
    }
    let paused = super::agent_hold::held_by(store, current)?;
    Ok(paused.map(|by| format!("stage {stage} is paused ({by}); its decision waits")))
}

/// The failure to settle held `stage` with, stored before it is returned;
/// `Err` with why when it may not be failed now. Called under the store lock.
fn failing_error(
    store: &mut Store,
    stage: &StageRunId,
    why: &str,
    by: &FailedBy,
) -> Result<Result<String, String>, ArchonError> {
    let Some(mut hold) = held(store, stage)? else {
        return Ok(Err(format!(
            "stage {stage} is not waiting on a text-only end"
        )));
    };
    if let Some(error) = hold.failing {
        return Ok(Ok(error));
    }
    let current = store.stage_run(stage)?;
    if current.aether_task.as_ref() != Some(&hold.task) || current.state.is_terminal() {
        return Ok(Err(format!(
            "stage {stage} moved on from task {}, the one that ended in text",
            hold.task
        )));
    }
    if let FailedBy::Decision(observed) = by
        && observed.as_ref() != Some(&hold.task)
    {
        return Ok(Err(format!(
            "stage {stage} moved on from the task this decision saw; ask again"
        )));
    }
    if let Some(waking) = wake::pending_on(store, &current)? {
        return Ok(Err(format!(
            "stage {stage} is being resumed (since {}); its new turn decides",
            waking.at.format("%H:%M:%S UTC")
        )));
    }
    if let FailedBy::Timeout(now) = by
        && let Some(waits) = timeout_waits(store, &current, &hold, *now)?
    {
        return Ok(Err(waits));
    }
    // A decision after the window closed is too late: the stage fails as unattended.
    // A pause stops the window's clock, so a decision taken under it is in time.
    let timed_out = match by {
        FailedBy::Timeout(_) => true,
        FailedBy::Decision(_) => {
            archon_core::now() >= hold.decide_by
                && super::agent_hold::held_by(store, &current)?.is_none()
        }
    };
    let why = if timed_out {
        timeout_why()
    } else {
        why.to_owned()
    };
    let error = failure_error(&hold, &why, timed_out);
    hold.failing = Some(error.clone());
    save(store, stage, &hold)?;
    Ok(Ok(error))
}

/// Settle `stage` with its stored failure `error`, then drop its hold.
async fn settle_failure(
    ctx: &DaemonContext,
    stage: &StageRunId,
    error: String,
) -> Result<FollowUp, ArchonError> {
    assert!(
        error.contains(TEXT_END_FAILURE),
        "a held stage's own failure"
    );
    let failed = StageOutcome::Failed {
        error,
        infra: false,
    };
    let follow = settle::settle_decided(ctx, stage, failed).await?;
    let mut store = ctx.store.lock().await;
    if store.stage_run(stage)?.state.is_terminal() {
        store.kv_delete(&key(stage))?;
    }
    Ok(follow)
}

/// Give held `stage` a full decision window from now, unless it is being
/// failed, deleting `delete` in the same write: a resume Aether refused
/// leaves the decision open again.
pub(super) fn reopen_window(
    store: &mut Store,
    stage: &StageRunId,
    delete: &[&str],
) -> Result<Option<Hold>, ArchonError> {
    let reopened = held(store, stage)?
        .filter(|hold| hold.failing.is_none())
        .map(|mut hold| {
            let now = archon_core::now();
            hold.at = now;
            hold.decide_by = now + chrono::Duration::minutes(DECISION_WINDOW_MINUTES);
            // A refused note revived nothing: an end seen meanwhile was the held one.
            hold.ended_again = false;
            hold
        });
    let raw = reopened.as_ref().map(serde_json::to_string).transpose()?;
    let hold_at = key(stage);
    let set: Vec<(&str, &str)> = raw
        .iter()
        .map(|raw| (hold_at.as_str(), raw.as_str()))
        .collect();
    assert!(
        !delete.contains(&hold_at.as_str()),
        "the hold is kept, with a new window"
    );
    store.kv_update(&set, delete)?;
    Ok(reopened)
}

/// Give `stage`'s hold, if it has one and is not being failed, a full
/// decision window from now: a pause held the decision with the stage.
pub(super) fn extend_window(store: &mut Store, stage: &StageRunId) -> Result<(), ArchonError> {
    let Some(mut hold) = held(store, stage)?.filter(|hold| hold.failing.is_none()) else {
        return Ok(());
    };
    let until = archon_core::now() + chrono::Duration::minutes(DECISION_WINDOW_MINUTES);
    assert!(until > hold.at, "a window ends after its hold began");
    if until > hold.decide_by {
        hold.decide_by = until;
        save(store, stage, &hold)?;
    }
    Ok(())
}

/// Settle every held stage being failed, fail each whose decision window
/// passed with no decision, and forget the holds of stages that ended or
/// moved on. A stage whose resume is pending is left to [`wake::sweep`].
pub(super) async fn sweep(ctx: &DaemonContext, now: Timestamp) -> Result<FollowUp, ArchonError> {
    let mut follow = FollowUp::default();
    let ids = all(&*ctx.store.lock().await)?;
    for id in ids {
        let due = {
            let mut store = ctx.store.lock().await;
            let Some(hold) = held(&store, &id)? else {
                continue;
            };
            let stage = match store.stage_run(&id) {
                Err(ArchonError::NotFound(_)) => {
                    tracing::warn!(stage = %id, "a hold of a stage the store no longer holds; dropped");
                    store.kv_delete(&key(&id))?;
                    continue;
                }
                stage => stage?,
            };
            if stage.state.is_terminal() || stage.aether_task.as_ref() != Some(&hold.task) {
                store.kv_delete(&key(&id))?;
                continue;
            }
            hold.failing.is_some() || now >= hold.decide_by
        };
        if !due {
            continue;
        }
        follow.merge(fail(ctx, &id, &timeout_why(), FailedBy::Timeout(now)).await?);
    }
    Ok(follow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_pipeline::spec::ReviewDuty;

    fn text(summary: &str) -> StageOutcome {
        StageOutcome::Completed {
            summary: summary.into(),
            structured: None,
        }
    }

    #[test]
    fn a_text_end_owes_the_record_and_the_verdict_it_left_out() {
        let ship = Owed {
            ship_record: true,
            ..Owed::default()
        };
        let owed = owed_by(ship, false, &text("I committed the change."));
        assert_eq!(owed.len(), 1, "{owed:?}");
        assert!(owed[0].contains("ship record"), "{owed:?}");
        let gated = owed_by(Owed::default(), true, &text("Looks fine to me."));
        assert_eq!(gated, vec!["a verdict (a final VERDICT: line)".to_owned()]);
        assert!(owed_by(Owed::default(), true, &text("All good.\nVERDICT: PASS")).is_empty());
        assert!(owed_by(Owed::default(), false, &text("Done.")).is_empty());
    }

    /// The gate stops at its first refusal; a text end names every record
    /// owed, and a hedged verdict is owed as plainly as a missing one.
    #[test]
    fn a_text_end_owes_every_record_and_a_hedged_verdict() {
        let duty = ReviewDuty {
            explicit_verdict: true,
            role_based: false,
            reviewers: 1,
            may_skip: false,
            records_verdict: false,
        };
        let both = Owed {
            review: Some(duty),
            ship_record: true,
            ..Owed::default()
        };
        let owed = owed_by(both, false, &text("I committed it and it was reviewed."));
        assert_eq!(owed.len(), 2, "{owed:?}");
        assert!(
            owed.iter().any(|why| why.contains("ship record")),
            "{owed:?}"
        );
        assert!(owed.iter().any(|why| why.contains("review")), "{owed:?}");
        let hedged = owed_by(Owed::default(), true, &text("VERDICT: PASS or FAIL"));
        assert_eq!(hedged.len(), 1, "{hedged:?}");
        assert!(hedged[0].contains("hedges"), "{hedged:?}");
    }

    #[test]
    fn an_unattended_failure_keeps_the_record_repair_and_a_decided_one_leads_with_the_end() {
        let duty = ReviewDuty {
            explicit_verdict: true,
            role_based: false,
            reviewers: 1,
            may_skip: false,
            records_verdict: false,
        };
        let owed = Owed {
            review: Some(duty),
            ..Owed::default()
        };
        let missing = owed_by(owed, false, &text("Reviewed and committed."));
        assert_eq!(missing.len(), 1);
        let failed = StageOutcome::Failed {
            error: "x".into(),
            infra: false,
        };
        assert!(
            owed_by(owed, true, &failed).is_empty(),
            "only a completion owes"
        );
        let hold = Hold {
            task: AetherTaskId::parse("tsk_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap(),
            agent: AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap(),
            item: QueueItemId::new(),
            run: PipelineRunId::new(),
            stage: "implement".into(),
            owed: missing,
            at: archon_core::now(),
            decide_by: archon_core::now() + chrono::Duration::minutes(1),
            failing: None,
            ended_again: false,
            held_end: None,
        };
        let decided = failure_error(&hold, "the orchestrator failed it", false);
        assert!(decided.starts_with(TEXT_END_FAILURE), "{decided}");
        let unattended = failure_error(&hold, "no decision came", true);
        let as_run = format!("stage `implement` failed: {unattended}");
        assert!(
            archon_pipeline::record_refusal(&as_run).is_some(),
            "an unattended end keeps the record repair: {unattended}"
        );
        assert!(unattended.contains(TEXT_END_FAILURE), "{unattended}");
    }

    /// The record is part of an end's identity: the held words handed in
    /// again with a record are no replay of the held end.
    #[test]
    fn an_end_is_told_apart_by_its_record_as_by_its_words() {
        let held = text("I committed the greeting.");
        let recorded = |record: serde_json::Value| StageOutcome::Completed {
            summary: "I committed the greeting.".into(),
            structured: Some(record),
        };
        let with_record = recorded(serde_json::json!({"commit": "abc123"}));
        assert_eq!(
            end_print(&held),
            end_print(&text(" I committed the greeting.\n"))
        );
        assert_ne!(end_print(&held), end_print(&with_record));
        assert_ne!(
            end_print(&with_record),
            end_print(&recorded(serde_json::json!({"commit": "def456"})))
        );
        assert_eq!(end_print(&with_record), end_print(&with_record.clone()));
    }

    #[test]
    fn a_long_last_message_is_clipped_on_a_character_boundary() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("ééééé", 3), "ééé…");
    }
}
