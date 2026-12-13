//! A reviewer whose result Archon cannot read as a verdict counts for nothing,
//! and its lead used to learn that only from the refusal of its own record,
//! after the work was done, so the whole stage was repaired. Such a reviewer
//! is asked once more for its record ([`again`]); when that fails too,
//! archond tells the live lead: one note says why the result does not count
//! and the exact shape its replacement must return. The note reaches a running turn
//! at its next model call; the turn is not interrupted, because an engine can
//! end the interrupted turn with the note read and leave the lead waiting for
//! mail that never comes. Each reviewer is named once, and at most
//! [`MAX_NOTES`] per stage attempt; nothing is read as a verdict that the
//! gate would not read, which still judges the lead's record unchanged.
//!
//! A reviewer that says it could not run (`"verdict": "unable"`), or whose task
//! failed, is no review at all: its lead is told to replace it once on another
//! reviewer model its contract names. When a replacement cannot run either
//! ([`unable`] says which reviewer replaces which), the lead is told to stop
//! the stage as `REVIEWER INFRASTRUCTURE:`.

mod again;
mod deferred;
mod unable;

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::model::ModelRef;
use archon_core::ports::{Descendant, DescendantState, RoleResultReader};
use archon_core::run::{StageOutcome, StageRun, Verdict as Said};
use archon_pipeline::review::roles::VerificationRole;
use archon_pipeline::review::{NO_RECORD, UNABLE_REFUSAL, carries_record};

use self::again::Shape;
use self::unable::{Told, Unable, record_readable, record_unable};
use super::record::RecordedIds;
use super::{open_before_reviewer, own_children, read_settling, result_of, seen_when_settled};
use crate::context::DaemonContext;
use crate::executor::resume;

pub(in crate::executor) use deferred::retry_deferred;

/// Unreadable reviewers one stage attempt's lead is told about; later ones are left to the gate.
pub(in crate::executor) const MAX_NOTES: usize = 2;

/// The key segment of the notes on a reviewer that does not count.
const TOPIC: &str = "restate";

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordAction {
    Handled,
    Continue,
    Deferred,
}

/// The role a lead delegates its reviewers with, as its contract asks.
const REVIEWER_ROLE: &str = "reviewer";

/// What the replacement reviewer is told to return, pasted by the lead.
const SHAPE: &str = "End by calling `complete_task` with `structured` set to \
{\"verdict\": \"pass\" or \"fail\", \"head\": \"<full commit you read>\", \"base\": \"<commit the diff starts at>\", \
\"findings\": [...]}, each finding marked \"blocking\": true or false. If your tools cannot run, the verdict \
is \"unable\" with a \"reason\", never a fail. If you cannot call it, \
your final message is that JSON object alone: no `complete_task` word, no YAML, nothing before or after it.";

/// Tell `lead` at once when `reviewer`, its child that just settled, returned
/// no verdict the review gate reads, if `lead` holds a live stage attempt that
/// owes a review. An Aether answer that fails is returned, so the pump repeats the event.
pub(in crate::executor) async fn reviewer_unreadable(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
) -> Result<(), ArchonError> {
    let Some(stage) = owing_stage(ctx, lead).await? else {
        return Ok(());
    };
    deferred::restate_reviewer(ctx, &stage, lead, reviewer).await
}

async fn read_reviewer(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
) -> Result<RecordAction, ArchonError> {
    let beneath = ctx.backend.descendants(lead).await?;
    let Some(child) = reviewer_child(&beneath, lead, reviewer) else {
        return Ok(RecordAction::Handled);
    };
    if child.state == DescendantState::Live {
        again::told_late(ctx, stage, child).await?;
        let issued = crate::executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?;
        if issued.is_some_and(|spawn| spawn.explicit_reviews) {
            super::reask::ask_while_live(ctx, stage, child).await?;
        }
        return Ok(RecordAction::Handled);
    }
    read_settled_reviewer(ctx, stage, &beneath, child).await
}

async fn read_settled_reviewer(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
    child: &Descendant,
) -> Result<RecordAction, ArchonError> {
    assert_ne!(child.state, DescendantState::Live, "the reviewer settled");
    assert_eq!(stage.aether_agent.as_ref(), Some(&child.parent));
    let lead = &child.parent;
    // Before anything reads a recordless result as lost, its reviewer is asked once.
    let action = ask_for_record(ctx, stage, child).await?;
    if action != RecordAction::Continue {
        return Ok(action);
    }
    // Aether could not show the result: that is no shape a reviewer can fix.
    let Ok(outcome) = result_of(ctx, child).await? else {
        return Ok(RecordAction::Handled);
    };
    // An explicit review's unreadable result was dealt with as it was read.
    if matches!(outcome, super::ReviewResult::Fresh(..)) {
        return Ok(RecordAction::Handled);
    }
    if let Some(why) = task_failed(outcome.raw()) {
        tell_unable(ctx, stage, (lead, beneath), child, &why).await?;
        return Ok(RecordAction::Handled);
    }
    // A reviewer stopped otherwise (cancelled, out of budget) was stopped on purpose.
    if child.state != DescendantState::Completed {
        return Ok(RecordAction::Handled);
    }
    let recordless = holds_no_record(outcome.raw());
    let recorded = RecordedIds::of(&*ctx.store.lock().await, stage, beneath)?;
    let open = open_before_reviewer(ctx, (stage, beneath), &child.agent, None);
    let why = match read_settling(outcome, (&child.agent, &recorded), open).await? {
        Ok(_) => {
            replaced_unable(ctx, &stage.id, beneath, child).await?;
            return Ok(RecordAction::Handled);
        }
        Err(why) => why,
    };
    assert!(!why.is_empty(), "a refusal says why");
    if why.starts_with(UNABLE_REFUSAL) {
        tell_unable(ctx, stage, (lead, beneath), child, &why).await?;
        return Ok(RecordAction::Handled);
    }
    // Asked once when the result holds no record at all, whatever its refusal says.
    let missing = recordless || why.starts_with(NO_RECORD);
    if missing {
        let action = again::ask(ctx, stage, child, &why, Shape::Verdict).await?;
        if action != RecordAction::Continue {
            return Ok(action);
        }
    }
    tell(ctx, stage, lead, &child.agent, (&why, Shape::Verdict)).await?;
    Ok(RecordAction::Handled)
}

/// Whether a reviewer's completed result states no verdict in any form:
/// neither a record nor a verdict line.
fn holds_no_record(outcome: &StageOutcome) -> bool {
    let StageOutcome::Completed {
        summary,
        structured,
    } = outcome
    else {
        return false;
    };
    !carries_record(summary, structured.as_ref()) && Said::stated(summary, None).is_none()
}

/// Ask the completed `child` of an explicit review once more when its result holds
/// no record, and have its lead replace a role reviewer that cannot give one.
/// Continue the ordinary result read only when a re-ask or a replacement did nothing.
async fn ask_for_record(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
) -> Result<RecordAction, ArchonError> {
    let issued = crate::executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?;
    let explicit = issued.is_some_and(|spawn| spawn.explicit_reviews);
    if !explicit || child.state != DescendantState::Completed {
        return Ok(RecordAction::Continue);
    }
    let task = child.task.as_ref().expect("a settled reviewer has a task");
    let roles = super::role_read::WorkspaceRoles::of(ctx, stage).await?;
    let reader = roles.as_ref().map(|r| r as _);
    let read = ctx.backend.review_outcome(&child.agent, task, reader).await;
    let (summary, structured) = match read {
        Ok(Some(StageOutcome::Completed {
            summary,
            structured,
        })) => (summary, structured),
        Err(error) if super::transient(&error) => return Err(error),
        // The ordinary read reports what Aether could not show.
        Ok(_) | Err(_) => return Ok(RecordAction::Continue),
    };
    let recorded = carries_record(&summary, structured.as_ref());
    // A reviewer asked while it ran had its one ask.
    let clarified = super::reask::clarified(ctx, &child.agent).await?;
    let Some(roles) = roles else {
        // A standalone review's verdict line counts only where its gate reads it alone.
        if clarified || recorded {
            return Ok(RecordAction::Continue);
        }
        let read = super::reask::checked(ctx, stage, &summary, structured.as_ref()).await?;
        let Err(unread) = read else {
            return Ok(RecordAction::Continue);
        };
        let why = format!("{NO_RECORD}: {unread}");
        return again::ask(ctx, stage, child, &why, Shape::Explicit).await;
    };
    // Read as the gate reads it, so a head that does not resolve is unreadable too.
    let why = match roles.read(&summary, structured.as_ref()).await? {
        Ok(_) => return Ok(RecordAction::Continue),
        Err(unread) => unread.why,
    };
    assert!(!why.is_empty(), "an unreadable role result says why");
    let shape = Shape::Role(assigned_role(ctx, child).await?);
    if !recorded && !clarified {
        let action = again::ask(ctx, stage, child, &why, shape).await?;
        if action != RecordAction::Continue {
            return Ok(action);
        }
    }
    // A record wrong in its content, never asked for again, is left to the gate.
    if recorded && !clarified && !again::was_asked(ctx, stage, child).await? {
        return Ok(RecordAction::Continue);
    }
    tell(ctx, stage, &child.parent, &child.agent, (&why, shape)).await?;
    Ok(RecordAction::Handled)
}

/// Whether the completed `reviewer` of an explicit review is still owed its
/// one ask for a record: its result holds none, states no verdict, and was never asked.
pub(super) async fn record_owed(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
    (summary, structured): (&str, Option<&serde_json::Value>),
) -> Result<bool, ArchonError> {
    assert!(reviewer.task.is_some(), "a settled reviewer has a task");
    if reviewer.state != DescendantState::Completed {
        return Ok(false);
    }
    if carries_record(summary, structured) {
        return Ok(false);
    }
    // Read as the gate reads it: the verdict line with the structured record.
    if super::reask::checked(ctx, stage, summary, structured)
        .await?
        .is_ok()
    {
        return Ok(false);
    }
    if super::reask::clarified(ctx, &reviewer.agent).await? {
        return Ok(false);
    }
    Ok(!again::was_asked(ctx, stage, reviewer).await?)
}

/// The verification role `reviewer`'s task assigned it; the code review when
/// it names none, as a role record naming none is read.
async fn assigned_role(
    ctx: &DaemonContext,
    reviewer: &Descendant,
) -> Result<VerificationRole, ArchonError> {
    let task = reviewer
        .task
        .as_ref()
        .expect("a settled reviewer has a task");
    let assignment = ctx.backend.review_assignment(task).await?;
    assert!(
        assignment.is_null() || assignment.is_object(),
        "an assignment is a map of its labels"
    );
    let named = assignment["role"]
        .as_str()
        .and_then(VerificationRole::parse);
    Ok(named.unwrap_or(VerificationRole::CodeReviewer))
}

/// Why a reviewer whose task failed could not run, from its error; `None` for
/// any other outcome, and for Aether's cost-budget stop, which is no fault.
fn task_failed(outcome: &StageOutcome) -> Option<String> {
    let StageOutcome::Failed { error, .. } = outcome else {
        return None;
    };
    if StageOutcome::is_cost_budget_stop(error) {
        return None;
    }
    let error = error.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(!error.contains('\n'), "the reason is one line");
    Some(format!("its task failed before it gave a verdict: {error}"))
}

/// The live stage attempt `lead` holds, when it runs on its own task and its
/// pipeline asks it for a review; `None` otherwise.
async fn owing_stage(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
) -> Result<Option<StageRun>, ArchonError> {
    let stage = ctx.store.lock().await.stage_run_by_agent(lead)?;
    // A resumed attempt settles on its turn's last word, so it is sent no note (§6.7).
    let Some(stage) = stage.filter(|s| !s.state.is_terminal() && s.aether_task.is_some()) else {
        return Ok(None);
    };
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(lead),
        "the stage of the lead"
    );
    let table = ctx.runs.lock().await;
    let owed = table
        .drivers
        .get(&stage.run)
        .map_or(0, |driver| driver.reviewers_owed(&stage.stage_id));
    Ok((owed > 0).then_some(stage))
}

/// `reviewer` as a direct child of `lead` delegated as a reviewer that ended its task.
fn reviewer_child<'a>(
    beneath: &'a [Descendant],
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
) -> Option<&'a Descendant> {
    let child = beneath
        .iter()
        .find(|d| d.agent == *reviewer && d.parent == *lead)?;
    (child.task.is_some() && child.role.eq_ignore_ascii_case(REVIEWER_ROLE)).then_some(child)
}

/// Send `lead` the note on `reviewer`, unless it was told about it already
/// or about [`MAX_NOTES`] others. The reviewer is recorded first, so a
/// repeated event resends the keyed note, which Aether delivers once.
async fn tell(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    (why, shape): (&str, Shape),
) -> Result<(), ArchonError> {
    let mut told: Vec<String> = load(ctx, &key(&stage.id)).await?;
    let repeat = told.iter().any(|agent| agent == reviewer.as_str());
    if !repeat && told.len() >= MAX_NOTES {
        tracing::info!(stage = %stage.id, %reviewer, "unreadable reviewer left to the gate: the lead was told {MAX_NOTES} times");
        return Ok(());
    }
    if !repeat {
        told.push(reviewer.to_string());
        save(ctx, &key(&stage.id), &told, MAX_NOTES).await?;
    }
    assert!(
        told.len() <= MAX_NOTES,
        "the notes of one attempt are bounded"
    );
    send(
        ctx,
        stage,
        (lead, reviewer),
        &note(reviewer, why, shape),
        TOPIC,
    )
    .await
}

/// Tell `lead`, above the children `beneath`, that `reviewer` could not run:
/// replace it on another reviewer model, or, if it was a replacement, stop.
async fn tell_unable(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, beneath): (&AetherAgentId, &[Descendant]),
    reviewer: &Descendant,
    why: &str,
) -> Result<(), ArchonError> {
    let key = unable_key(&stage.id);
    let mut list: Vec<Unable> = load(ctx, &key).await?;
    let recorded = list.len();
    let at = created_at(beneath, reviewer);
    let seen = seen_when_settled(ctx, reviewer, beneath).await?;
    let told = record_unable(&mut list, reviewer.agent.as_str(), (at, seen));
    if told == Told::Gate {
        tracing::info!(stage = %stage.id, reviewer = %reviewer.agent, "reviewer that could not run left to the gate");
        return Ok(());
    }
    // A replay, or a stop past a full record, records nothing new.
    if list.len() > recorded {
        save(ctx, &key, &list, unable::MAX_UNABLE).await?;
    }
    let explicit = crate::executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?
        .is_some_and(|spawn| spawn.explicit_reviews);
    let assignment = if explicit {
        Some(
            super::fresh::failed_assignment(ctx, stage, reviewer, at, seen, told == Told::Stop)
                .await?,
        )
    } else {
        None
    };
    let stop = told == Told::Stop || assignment.as_deref() == Some(super::fresh::EXHAUSTED);
    let retry = retry_models(ctx, stage, &reviewer.model).await?;
    let model = reviewer.model.to_string();
    let mut text = unable_note(&reviewer.agent, (&model, &retry), why, stop);
    if let Some(assignment) = assignment.filter(|_| !stop) {
        text.push(' ');
        text.push_str(&assignment);
    }
    send(ctx, stage, (lead, &reviewer.agent), &text, TOPIC).await
}

/// Record that `reviewer`, readable, replaced a failure read before it was
/// delegated, so a later failure is replaced in turn rather than ending the stage.
async fn replaced_unable(
    ctx: &DaemonContext,
    stage: &StageRunId,
    beneath: &[Descendant],
    reviewer: &Descendant,
) -> Result<(), ArchonError> {
    let key = unable_key(stage);
    let mut list: Vec<Unable> = load(ctx, &key).await?;
    if list.is_empty() {
        return Ok(());
    }
    let at = created_at(beneath, reviewer);
    if !record_readable(&mut list, reviewer.agent.as_str(), at) {
        return Ok(());
    }
    save(ctx, &key, &list, unable::MAX_UNABLE).await
}

/// Where `reviewer` stands among its lead's own children, oldest first: the
/// places [`seen_when_settled`] counts.
fn created_at(beneath: &[Descendant], reviewer: &Descendant) -> usize {
    let children = own_children(&reviewer.parent, beneath);
    let at = children.iter().position(|agent| **agent == reviewer.agent);
    let at = at.expect("the reviewer is among its lead's children");
    assert!(at < children.len());
    at
}

/// Where a replacement for a reviewer on `failed` may run: the other reviewer
/// models the stage's contract names, `failed` alone, or any its policy allows.
async fn retry_models(
    ctx: &DaemonContext,
    stage: &StageRun,
    failed: &ModelRef,
) -> Result<String, ArchonError> {
    let spawn = crate::executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?;
    let policy = spawn.and_then(|spawn| spawn.request.delegation_policy);
    let named = policy
        .map(|policy| policy.exempt_models)
        .unwrap_or_default();
    if named.is_empty() {
        return Ok(format!(
            "another model than `{failed}` that your policy allows"
        ));
    }
    let others: Vec<String> = named
        .iter()
        .filter(|model| *model != failed)
        .map(|model| format!("`{model}`"))
        .collect();
    if others.is_empty() {
        return Ok(format!(
            "`{failed}` again, the only reviewer model your contract names"
        ));
    }
    assert!(
        others.len() <= named.len(),
        "the others are among the named"
    );
    let others = others.join(", ");
    Ok(format!(
        "one of {others}, the other reviewer models your contract names"
    ))
}

/// Deliver `text` on `reviewer` to `lead`, keyed by its `topic` so Aether
/// delivers it once.
async fn send(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, reviewer): (&AetherAgentId, &AetherAgentId),
    text: &str,
    topic: &str,
) -> Result<(), ArchonError> {
    assert!(!text.is_empty(), "a note says something");
    assert!(!topic.contains(':'), "a topic is one key segment");
    let key = format!("archon:{topic}:{}:{reviewer}", stage.id);
    match ctx.backend.send_note(lead, text, &key).await {
        Ok(()) => {
            tracing::info!(stage = %stage.id, %lead, %reviewer, "lead told its reviewer's result is unreadable");
            Ok(())
        }
        Err(error) if resume::unanswered(&error) || error.is_store() => Err(error),
        // The lead ended meanwhile: its record meets the gate as before.
        Err(refusal) => {
            tracing::warn!(stage = %stage.id, %lead, %refusal, "unreadable-reviewer note not delivered");
            Ok(())
        }
    }
}

/// The note on `reviewer`: why its result does not count, and what to do instead.
fn note(reviewer: &AetherAgentId, why: &str, shape: Shape) -> String {
    let shape = shape.text();
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = format!(
        "Archon cannot count reviewer {reviewer}: {why}. Before you complete, delegate one \
         new reviewer (role `reviewer`) for the \
         same read, and name it instead of {reviewer} in `review.reviewers`. Paste this into \
         its instructions: \"{shape}\""
    );
    assert!(text.contains(&shape), "the note states the shape required");
    text
}

/// The note on `reviewer`, on `model`, that could not run: replace it on
/// `retry`, or, when this is the `last` that may fail, end the stage.
fn unable_note(
    reviewer: &AetherAgentId,
    (model, retry): (&str, &str),
    why: &str,
    last: bool,
) -> String {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let stop = StageOutcome::REVIEWER_INFRASTRUCTURE_PREFIX;
    let next = if last {
        format!(
            "A replacement reviewer could not run either, so no review can run here: call \
             `fail_task` with an error that opens `{stop}` and names each reviewer's failure. \
             Delegate no other reviewer, and record no review verdict."
        )
    } else {
        format!(
            "That is its tools failing, not a verdict, and it counts for no round. Before you \
             complete, delegate one new reviewer (role `reviewer`) for the same read on {retry}, \
             and name it instead of {reviewer} in `review.reviewers`. If it cannot run either, \
             call `fail_task` with an error that opens `{stop}` and names both failures."
        )
    };
    let text = format!("Archon cannot count reviewer {reviewer} on `{model}`: {why}. {next}");
    assert!(
        text.contains(stop),
        "the note names the infrastructure stop"
    );
    assert!(!text.contains('\n'), "the note is one line");
    text
}

fn key(stage: &StageRunId) -> String {
    format!("review_restate:{stage}")
}

fn unable_key(stage: &StageRunId) -> String {
    format!("review_unable:{stage}")
}

async fn load<T: serde::de::DeserializeOwned>(
    ctx: &DaemonContext,
    key: &str,
) -> Result<Vec<T>, ArchonError> {
    let Some(raw) = ctx.store.lock().await.kv_get(key)? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("kv {key} = {raw:?}: {e}")))
}

async fn save<T: serde::Serialize>(
    ctx: &DaemonContext,
    key: &str,
    told: &[T],
    max: usize,
) -> Result<(), ArchonError> {
    assert!(told.len() <= max, "at most {max} notes are recorded");
    assert!(!told.is_empty(), "a note is recorded before it is sent");
    let raw = serde_json::to_string(told)?;
    ctx.store.lock().await.kv_set(key, &raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_names_the_reviewer_the_reason_and_the_shape_on_one_line() {
        let reviewer = AetherAgentId::parse("agt_01M6E466SN1MYBYNPT02P7CBAA").unwrap();
        let why = "its result carries\nno readable verdict";
        let text = note(&reviewer, why, Shape::Verdict);
        assert!(!text.contains('\n'), "{text}");
        assert!(text.contains(
            "reviewer agt_01M6E466SN1MYBYNPT02P7CBAA: its result carries no readable verdict."
        ));
        assert!(text.contains("instead of agt_01M6E466SN1MYBYNPT02P7CBAA in `review.reviewers`"));
        assert!(text.contains("\"verdict\": \"pass\" or \"fail\"") && text.contains("no YAML"));
    }

    #[test]
    fn json_without_a_verdict_holds_no_record_but_a_stated_verdict_does() {
        let done = |summary: &str| StageOutcome::Completed {
            summary: summary.into(),
            structured: None,
        };
        assert!(holds_no_record(&done(r#"{"summary": "review finished"}"#)));
        assert!(holds_no_record(&done("I read it and it looks fine.")));
        assert!(!holds_no_record(&done("Looks fine.\nVERDICT: PASS")));
        let failed = StageOutcome::Failed {
            error: "no record".into(),
            infra: false,
        };
        assert!(
            !holds_no_record(&failed),
            "a failed task is no result to re-ask"
        );
        let text = note(
            &AetherAgentId::parse("agt_r").unwrap(),
            "why",
            Shape::Explicit,
        );
        assert!(text.contains("VERDICT: PASS or VERDICT: FAIL") && !text.contains('\n'));
    }

    #[test]
    fn a_reviewer_that_could_not_run_is_replaced_once_then_ends_the_stage() {
        let reviewer = AetherAgentId::parse("agt_01M6E466SN1MYBYNPT02P7CBAA").unwrap();
        let why = format!("{UNABLE_REFUSAL}: bwrap: Can't mount proc on /newroot/proc");
        let models = ("codex/gpt-6.1-terra", "one of `claude-code/opus`");
        let retry = unable_note(&reviewer, models, &why, false);
        assert!(
            retry.contains("same read on one of `claude-code/opus`, and name it"),
            "{retry}"
        );
        assert!(
            retry.contains("counts for no round") && retry.contains("bwrap"),
            "{retry}"
        );
        assert!(
            retry.contains("instead of agt_01M6E466SN1MYBYNPT02P7CBAA"),
            "{retry}"
        );
        let stop = unable_note(&reviewer, models, &why, true);
        assert!(
            stop.contains("`fail_task` with an error that opens `REVIEWER INFRASTRUCTURE:`"),
            "{stop}"
        );
        assert!(!stop.contains("delegate one new reviewer"), "{stop}");
        assert!(StageOutcome::ends_run(
            "REVIEWER INFRASTRUCTURE: both failed"
        ));
    }

    #[test]
    fn a_failed_task_is_a_reviewer_that_could_not_run_but_a_budget_stop_is_not() {
        let failed = StageOutcome::Failed {
            error: "bwrap: Can't mount proc\non /newroot/proc".into(),
            infra: false,
        };
        let why = task_failed(&failed).expect("a failed task could not run");
        assert!(
            why.ends_with("bwrap: Can't mount proc on /newroot/proc"),
            "{why}"
        );
        let budget = StageOutcome::Failed {
            error: "cost budget of $2: $2.0100 spent".into(),
            infra: false,
        };
        assert!(StageOutcome::is_cost_budget_stop(
            "cost budget of $2: $2.0100 spent"
        ));
        assert_eq!(task_failed(&budget), None);
        assert_eq!(task_failed(&StageOutcome::Cancelled { reason: None }), None);
    }

    #[test]
    fn only_a_reviewer_child_of_the_lead_can_be_asked_or_read() {
        let id = |s: &str| AetherAgentId::parse(s).unwrap();
        let (lead, other) = (id("agt_lead"), id("agt_other"));
        let child = |agent: &str, parent: &AetherAgentId, role: &str, state| Descendant {
            agent: id(agent),
            parent: parent.clone(),
            model: "a/review".parse().unwrap(),
            role: role.into(),
            effort: None,
            state,
            task: Some(archon_core::aether_ids::AetherTaskId::parse("tsk_x").unwrap()),
            deadline: None,
            cost_budget_usd: None,
        };
        let beneath = [
            child("agt_r", &lead, "Reviewer", DescendantState::Completed),
            child("agt_w", &lead, "worker", DescendantState::Completed),
            child("agt_l", &lead, "reviewer", DescendantState::Live),
            child("agt_s", &lead, "reviewer", DescendantState::Stopped),
            child("agt_g", &other, "reviewer", DescendantState::Completed),
        ];
        assert!(reviewer_child(&beneath, &lead, &id("agt_r")).is_some());
        assert!(
            reviewer_child(&beneath, &lead, &id("agt_s")).is_some(),
            "a failed reviewer is read"
        );
        assert!(reviewer_child(&beneath, &lead, &id("agt_l")).is_some());
        for not in ["agt_w", "agt_g", "agt_none"] {
            assert!(reviewer_child(&beneath, &lead, &id(not)).is_none(), "{not}");
        }
    }
}
