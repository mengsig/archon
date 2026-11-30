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
//! A reviewer that says it could not run (`"verdict": "unable"`) is no review
//! at all: its lead is told to replace it once on another model, and to stop
//! the stage as `REVIEWER INFRASTRUCTURE:` when a second model cannot run
//! either, or [`MAX_UNABLE`] reviewers could not.

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::review::UNABLE_REFUSAL;

use super::record::RecordedIds;
use super::{open_before_reviewer, read_settling, result_of};
use crate::context::DaemonContext;
use crate::executor::resume;

/// Unreadable reviewers one stage attempt's lead is told about; later ones are left to the gate.
pub(in crate::executor) const MAX_NOTES: usize = 2;

/// Reviewers that could not run one stage attempt's lead is told about; the
/// last of them, or the second model among them, ends the stage.
pub(in crate::executor) const MAX_UNABLE: usize = 3;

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
    let beneath = ctx.backend.descendants(lead).await?;
    let Some(child) = settled_reviewer(&beneath, lead, reviewer) else {
        return Ok(());
    };
    let recorded = RecordedIds::of(&*ctx.store.lock().await, &stage, &beneath)?;
    let why = match result_of(ctx, child).await? {
        Ok(outcome) => {
            let open = open_before_reviewer(ctx, (&stage, &beneath), &child.agent, None);
            match read_settling(outcome, (&child.agent, &recorded), open).await? {
                Ok(_) => return Ok(()),
                Err(why) => why,
            }
        }
        // Aether could not show the result: that is no shape a reviewer can fix.
        Err(_) => return Ok(()),
    };
    assert!(!why.is_empty(), "a refusal says why");
    if why.starts_with(UNABLE_REFUSAL) {
        return tell_unable(ctx, &stage, lead, child, &why).await;
    }
    tell(ctx, &stage, lead, reviewer, &why).await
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

/// `reviewer` as a direct child of `lead` delegated as a reviewer that completed its task.
fn settled_reviewer<'a>(
    beneath: &'a [Descendant],
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
) -> Option<&'a Descendant> {
    let child = beneath
        .iter()
        .find(|d| d.agent == *reviewer && d.parent == *lead)?;
    let settled = child.state == DescendantState::Completed && child.task.is_some();
    (settled && child.role.eq_ignore_ascii_case(REVIEWER_ROLE)).then_some(child)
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

/// Tell `lead` that `reviewer` could not run: replace it once on another
/// model, or, past that, end the stage as reviewer infrastructure.
async fn tell_unable(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    reviewer: &Descendant,
    why: &str,
) -> Result<(), ArchonError> {
    let mut told: Vec<(String, String)> = load(ctx, &unable_key(&stage.id)).await?;
    let repeat = told
        .iter()
        .any(|(agent, _)| agent == reviewer.agent.as_str());
    if !repeat && told.len() >= MAX_UNABLE {
        tracing::info!(stage = %stage.id, reviewer = %reviewer.agent, "reviewer that could not run left to the gate: the lead was told {MAX_UNABLE} times");
        return Ok(());
    }
    if !repeat {
        told.push((reviewer.agent.to_string(), reviewer.model.to_string()));
        save(ctx, &unable_key(&stage.id), &told, MAX_UNABLE).await?;
    }
    assert!(
        told.len() <= MAX_UNABLE,
        "the notes of one attempt are bounded"
    );
    let at = told
        .iter()
        .position(|(agent, _)| agent == reviewer.agent.as_str())
        .expect("the reviewer is recorded");
    // A replayed event reads the note as first sent: only earlier reviewers count.
    let last = ends_stage(&told[..=at]);
    let text = unable_note(&reviewer.agent, &reviewer.model.to_string(), why, last);
    send(ctx, stage, lead, &reviewer.agent, &text).await
}

/// Whether the reviewers that could not run, `(agent, model)` in order, end
/// the stage: a second model failed too, or [`MAX_UNABLE`] reviewers did.
fn ends_stage(seen: &[(String, String)]) -> bool {
    assert!(!seen.is_empty(), "read once a reviewer could not run");
    assert!(seen.len() <= MAX_UNABLE, "the reviewers read are bounded");
    let first = &seen[0].1;
    seen.len() >= MAX_UNABLE || seen.iter().any(|(_, model)| model != first)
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

/// The note on `reviewer`, on `model`, that could not run: replace it on
/// another model, or, when this is the `last` that may fail, end the stage.
fn unable_note(reviewer: &AetherAgentId, model: &str, why: &str, last: bool) -> String {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let stop = StageOutcome::REVIEWER_INFRASTRUCTURE_PREFIX;
    let next = if last {
        format!(
            "Reviewers on more than one model, or too many, could not run, so no review can \
             run here: call `fail_task` with an error that opens `{stop}` and names each \
             reviewer's failure. Delegate no other reviewer, and record no review verdict."
        )
    } else {
        format!(
            "That is its tools failing, not a verdict, and it counts for no round. Before you \
             complete, delegate one new reviewer (role `reviewer`) for the same read on another \
             model than `{model}` where your policy allows one, else on `{model}` again, and \
             name it instead of {reviewer} in `review.reviewers`. If it cannot run either, call \
             `fail_task` with an error that opens `{stop}` and names both failures."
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
        let retry = unable_note(&reviewer, "codex/gpt-6.1-terra", &why, false);
        assert!(
            retry.contains("on another model than `codex/gpt-6.1-terra`"),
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
        let stop = unable_note(&reviewer, "claude-code/opus", &why, true);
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
    fn a_second_model_or_the_last_reviewer_that_could_not_run_ends_the_stage() {
        let seen = |models: &[&str]| -> Vec<(String, String)> {
            let at = models.iter().enumerate();
            at.map(|(i, m)| (format!("agt_{i}"), (*m).to_owned()))
                .collect()
        };
        assert!(!ends_stage(&seen(&["codex/a"])), "the first is replaced");
        assert!(
            !ends_stage(&seen(&["codex/a", "codex/a"])),
            "a parallel peer on one model"
        );
        assert!(
            ends_stage(&seen(&["codex/a", "claude-code/b"])),
            "a second model"
        );
        assert!(ends_stage(&seen(&["codex/a"; MAX_UNABLE])), "the bound");
    }

    #[test]
    fn only_a_settled_reviewer_child_of_the_lead_is_read() {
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
            child("agt_g", &other, "reviewer", DescendantState::Completed),
        ];
        assert!(settled_reviewer(&beneath, &lead, &id("agt_r")).is_some());
        for not in ["agt_w", "agt_l", "agt_g", "agt_none"] {
            assert!(
                settled_reviewer(&beneath, &lead, &id(not)).is_none(),
                "{not}"
            );
        }
    }
}
