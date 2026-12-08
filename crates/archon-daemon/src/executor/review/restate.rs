//! A reviewer whose result Archon cannot read as a verdict counts for nothing,
//! and its lead used to learn that only from the refusal of its own record,
//! after the work was done, so the whole stage was repaired. Aether cannot ask
//! a finished agent again, so archond tells the live lead the moment such a
//! reviewer settles: one note says why the result does not count and the
//! exact shape its replacement must return. The note reaches a running turn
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

mod unable;

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::model::ModelRef;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::review::UNABLE_REFUSAL;

use self::unable::{Told, Unable, record_readable, record_unable};
use super::record::RecordedIds;
use super::{open_before_reviewer, own_children, read_settling, result_of, seen_when_settled};
use crate::context::DaemonContext;
use crate::executor::resume;

/// Unreadable reviewers one stage attempt's lead is told about; later ones are left to the gate.
pub(in crate::executor) const MAX_NOTES: usize = 2;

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
/// owes a review. `stopped` when the event said it failed or was cancelled, which
/// holds even while Aether still lists it live. An Aether answer that fails is
/// returned, so the pump repeats the event.
pub(in crate::executor) async fn reviewer_unreadable(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    stopped: bool,
) -> Result<(), ArchonError> {
    let Some(stage) = owing_stage(ctx, lead).await? else {
        return Ok(());
    };
    let beneath = ctx.backend.descendants(lead).await?;
    let Some(child) = reviewer_child(&beneath, lead, reviewer) else {
        return Ok(());
    };
    if child.state == DescendantState::Live && !stopped {
        let issued = crate::executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?;
        if issued.is_some_and(|spawn| spawn.explicit_reviews) {
            super::reask::ask_while_live(ctx, &stage, child).await?;
        }
        return Ok(());
    }
    // Aether could not show the result: that is no shape a reviewer can fix.
    let Ok(outcome) = result_of(ctx, child).await? else {
        return Ok(());
    };
    if matches!(outcome, super::ReviewResult::Fresh(..)) {
        return Ok(());
    }
    if let Some(why) = task_failed(outcome.raw()) {
        return tell_unable(ctx, &stage, (lead, &beneath), child, &why).await;
    }
    // A reviewer stopped otherwise (cancelled, out of budget) answers nothing.
    if child.state != DescendantState::Completed {
        return super::fresh::cancelled(ctx, &stage, child).await;
    }
    let recorded = RecordedIds::of(&*ctx.store.lock().await, &stage, &beneath)?;
    let open = open_before_reviewer(ctx, (&stage, &beneath), &child.agent, None);
    let why = match read_settling(outcome, (&child.agent, &recorded), open).await? {
        Ok(_) => return replaced_unable(ctx, &stage.id, &beneath, child).await,
        Err(why) => why,
    };
    assert!(!why.is_empty(), "a refusal says why");
    if why.starts_with(UNABLE_REFUSAL) {
        return tell_unable(ctx, &stage, (lead, &beneath), child, &why).await;
    }
    tell(ctx, &stage, lead, reviewer, &why).await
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
    why: &str,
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
    send(ctx, stage, lead, reviewer, &note(reviewer, why)).await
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
    let explicit = crate::executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?
        .is_some_and(|spawn| spawn.explicit_reviews);
    let assignment = if explicit {
        Some(
            super::fresh::failed_assignment(ctx, stage, reviewer, (at, seen), told == Told::Stop)
                .await?,
        )
    } else {
        None
    };
    // A spare's failure replaces nothing: its sibling's failure must still be told to stop.
    if let Some(spare) = assignment
        .as_deref()
        .filter(|note| super::fresh::is_spare(note))
    {
        return send(ctx, stage, lead, &reviewer.agent, spare).await;
    }
    // A replay, or a stop past a full record, records nothing new.
    if list.len() > recorded {
        save(ctx, &key, &list, unable::MAX_UNABLE).await?;
    }
    let stop = told == Told::Stop || assignment.as_deref() == Some(super::fresh::EXHAUSTED);
    let retry = retry_models(ctx, stage, &reviewer.model).await?;
    let model = reviewer.model.to_string();
    let mut text = unable_note(&reviewer.agent, (&model, &retry), why, (stop, explicit));
    if let Some(assignment) = assignment.filter(|_| !stop) {
        text.push(' ');
        text.push_str(&assignment);
    }
    send(ctx, stage, lead, &reviewer.agent, &text).await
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

/// Deliver `text` on `reviewer` to `lead`, keyed so Aether delivers it once.
async fn send(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    text: &str,
) -> Result<(), ArchonError> {
    assert!(!text.is_empty(), "a note says something");
    let key = format!("archon:restate:{}:{reviewer}", stage.id);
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
fn note(reviewer: &AetherAgentId, why: &str) -> String {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = format!(
        "Archon cannot count reviewer {reviewer}: {why}. A finished agent cannot be asked \
         again, so before you complete, delegate one new reviewer (role `reviewer`) for the \
         same read, and name it instead of {reviewer} in `review.reviewers`. Paste this into \
         its instructions: \"{SHAPE}\""
    );
    assert!(text.contains(SHAPE), "the note states the shape required");
    text
}

/// The note on `reviewer`, on `model`, that could not run: replace it on `retry`, or, when
/// this is the `last` that may fail, end the stage: an `explicit` review ships as a draft.
fn unable_note(
    reviewer: &AetherAgentId,
    (model, retry): (&str, &str),
    why: &str,
    (last, explicit): (bool, bool),
) -> String {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let stop = StageOutcome::REVIEWER_INFRASTRUCTURE_PREFIX;
    let next = if last && explicit {
        format!(
            "{stop} a replacement reviewer could not run either, so this review cannot \
             complete. Delegate no other reviewer and do not call `fail_task` for it. Once \
             no reviewer of yours still reads, \
             complete the stage with your ship record: Archon ships the committed change as a \
             draft pull request that lists the open review state."
        )
    } else if last {
        format!(
            "A replacement reviewer could not run either, so no review can run here: call \
             `fail_task` with an error that opens `{stop}` and names each reviewer's failure. \
             Delegate no other reviewer, and record no review verdict."
        )
    } else {
        format!(
            "That is its tools failing, not a verdict, and it counts for no round. Before you \
             complete, delegate one new reviewer (role `reviewer`) for the same read on {retry}, \
             and name it instead of {reviewer} in `review.reviewers`. {}",
            match explicit {
                true => format!("If it cannot run either, Archon tells you how to ship ({stop})."),
                false => format!(
                    "If it cannot run either, call `fail_task` with an error that opens \
                     `{stop}` and names both failures."
                ),
            }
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
        let text = note(&reviewer, "its result carries\nno readable verdict");
        assert!(!text.contains('\n'), "{text}");
        assert!(text.contains(
            "reviewer agt_01M6E466SN1MYBYNPT02P7CBAA: its result carries no readable verdict."
        ));
        assert!(text.contains("instead of agt_01M6E466SN1MYBYNPT02P7CBAA in `review.reviewers`"));
        assert!(text.contains("\"verdict\": \"pass\" or \"fail\"") && text.contains("no YAML"));
    }

    #[test]
    fn a_reviewer_that_could_not_run_is_replaced_once_then_ends_the_stage() {
        let reviewer = AetherAgentId::parse("agt_01M6E466SN1MYBYNPT02P7CBAA").unwrap();
        let why = format!("{UNABLE_REFUSAL}: bwrap: Can't mount proc on /newroot/proc");
        let models = ("codex/gpt-6.1-terra", "one of `claude-code/opus`");
        let retry = unable_note(&reviewer, models, &why, (false, false));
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
        let draft = unable_note(&reviewer, models, &why, (true, true));
        assert!(
            draft.contains("do not call `fail_task`") && draft.contains("draft pull request"),
            "an explicit review ships as a draft: {draft}"
        );
        let stop = unable_note(&reviewer, models, &why, (true, false));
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
