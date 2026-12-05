//! A live reviewer can restate once. A terminal reviewer cannot start another turn,
//! so an unanswered restate request leaves committed work eligible for incomplete delivery.

mod unable;

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::model::ModelRef;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::child_brief::{REVIEW_VERDICT_FORMAT, REVIEW_VERDICT_JSON};
use archon_pipeline::review::UNABLE_REFUSAL;

use self::unable::{Told, Unable, record_readable, record_unable};
use super::admission::replacement::Replacement;
use super::record::RecordedIds;
use super::rounds;
use super::{open_before_reviewer, own_children, read_settling, result_of, seen_when_settled};
use crate::context::DaemonContext;
use crate::executor::resume;

/// The role a lead delegates its reviewers with, as its contract asks.
const REVIEWER_ROLE: &str = "reviewer";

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
    let replacement = Replacement::load(&*ctx.store.lock().await, &stage)?;
    if replacement.is_some_and(|binding| binding.owner == reviewer.as_str()) {
        return Ok(());
    }
    let beneath = ctx.backend.descendants(lead).await?;
    let Some(child) = settled_reviewer(&beneath, lead, reviewer) else {
        return Ok(());
    };
    // Aether could not show the result: that is no shape a reviewer can fix.
    let Ok(outcome) = result_of(ctx, child).await? else {
        return Ok(());
    };
    if let Some(why) = task_failed(&outcome) {
        return tell_unable(ctx, &stage, (lead, &beneath), child, &why).await;
    }
    // A reviewer stopped otherwise (cancelled, out of budget) was stopped on purpose.
    if child.state != DescendantState::Completed {
        return Ok(());
    }
    let recorded = RecordedIds::of(&*ctx.store.lock().await, &stage, &beneath)?;
    let open = open_before_reviewer(ctx, (&stage, &beneath), &child.agent, None);
    let empty_report = empty_completion(&outcome);
    let why = match read_settling(outcome, (&child.agent, &recorded), open).await? {
        Ok(_) => return replaced_unable(ctx, &stage.id, &beneath, child).await,
        Err(why) => why,
    };
    assert!(!why.is_empty(), "a refusal says why");
    if why.starts_with(UNABLE_REFUSAL) {
        return tell_unable(ctx, &stage, (lead, &beneath), child, &why).await;
    }
    if super::record::disposition_refusal(&why) {
        return send(ctx, &stage, lead, reviewer, &why).await;
    }
    if !recorded.persistent {
        return send(ctx, &stage, lead, reviewer, &format!("Archon cannot count reviewer {reviewer}: {why}. Follow your issued contract for the replacement read.")).await;
    }
    let _round = ctx.coordination.review_rounds.hold(&stage.id).await;
    let mut tally = rounds::load_from(&*ctx.store.lock().await, &stage.id)?;
    if empty_report && known_empty_completion(ctx, &stage, (lead, reviewer), &tally).await? {
        return Ok(());
    }
    rounds::terminal_unreadable(ctx, &stage, (lead, reviewer), &why, &mut tally).await
}

pub(super) fn empty_completion(outcome: &StageOutcome) -> bool {
    matches!(outcome, StageOutcome::Completed { summary, structured }
        if summary.trim().is_empty() && structured.as_ref().is_none_or(|data|
            data.is_null() || data.as_object().is_some_and(|fields| fields.is_empty())))
}

async fn known_empty_completion(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, reviewer): (&AetherAgentId, &AetherAgentId),
    tally: &rounds::Tally,
) -> Result<bool, ArchonError> {
    let Some(latest) = tally
        .reports
        .iter()
        .rev()
        .find(|report| report.agent == reviewer.as_str())
    else {
        return Ok(false);
    };
    if tally.replacement.is_none()
        && tally.admitted_reviewers.len() == 1
        && tally.escalations.is_empty()
        && latest.pass == Some(false)
        && let Some(base) = latest.head.as_deref()
    {
        notify_terminal_failed_owner(ctx, stage, (lead, reviewer), base, tally).await?;
    }
    Ok(true)
}

async fn notify_terminal_failed_owner(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, reviewer): (&AetherAgentId, &AetherAgentId),
    base: &str,
    tally: &rounds::Tally,
) -> Result<(), ArchonError> {
    assert_ne!(
        lead, reviewer,
        "a stage lead cannot replace itself as reviewer"
    );
    assert!(!base.is_empty(), "the recorded fail names its head");
    let findings =
        super::record::Rounds::new(stage, &tally.reports, tally.prior_findings.clone(), 1);
    let owned = findings.findings.values().filter(|finding| {
        finding.is_open()
            && finding
                .id
                .split_once(':')
                .is_some_and(|(owner, _)| owner == reviewer.as_str())
    });
    let ids: Vec<&str> = owned.map(|finding| finding.id.as_str()).collect();
    let open = if ids.is_empty() {
        "No open finding IDs were recorded.".to_owned()
    } else {
        format!("Verify the open finding IDs {}.", ids.join(", "))
    };
    let text = format!(
        "Reviewer {reviewer} completed after reporting a fail at {base}. Its recorded fail stands. \
         Delegate a replacement reviewer and give it the fix delta from base {base} to your new head. {open}"
    );
    let key = format!(
        "archon:replace-terminal-reviewer:{}:{reviewer}:{}",
        stage.id,
        super::handoff::digest(&text),
    );
    if let Some(refusal) = rounds::tell(ctx, lead, &text, &key).await? {
        tracing::warn!(stage = %stage.id, %lead, %reviewer, %refusal, "replacement note refused");
    }
    Ok(())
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
fn settled_reviewer<'a>(
    beneath: &'a [Descendant],
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
) -> Option<&'a Descendant> {
    let child = beneath
        .iter()
        .find(|d| d.agent == *reviewer && d.parent == *lead)?;
    let settled = child.state != DescendantState::Live && child.task.is_some();
    (settled && child.role.eq_ignore_ascii_case(REVIEWER_ROLE)).then_some(child)
}

/// Tell `lead`, above the children `beneath`, that `reviewer` could not run:
/// replace it on another reviewer model, or, if it was a replacement, stop.
pub(super) async fn tell_unable(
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
    if told == Told::Stop {
        let _hold = ctx.coordination.review_rounds.hold(&stage.id).await;
        super::rounds::mark_reviewer_cap_hit(&mut *ctx.store.lock().await, &stage.id)?;
    }
    let retry = retry_models(ctx, stage, &reviewer.model).await?;
    let model = reviewer.model.to_string();
    let text = unable_note(&reviewer.agent, (&model, &retry), why, told == Told::Stop);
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

/// The one-time restate request sent directly to the same reviewer agent.
pub(super) fn restate_same_reviewer(reviewer: &AetherAgentId, why: &str) -> String {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = format!(
        "Archon could not read your verdict ({why}). Restate your verdict once using \
         the JSON example `{REVIEW_VERDICT_JSON}`. {REVIEW_VERDICT_FORMAT} \
         If still unreadable, committed work will be delivered as \
         `REVIEW: incomplete`."
    );
    assert!(!reviewer.as_str().is_empty());
    assert!(!text.contains('\n'), "restate request is one line");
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
            "A replacement reviewer could not run either, so deliver committed shippable work with an incomplete review. If the work cannot ship, call \
             `fail_task` with an error that opens `{stop}` and names each reviewer's failure. \
             Delegate no other reviewer, and record no review verdict."
        )
    } else {
        format!(
            "That is its tools failing, not a verdict, and it counts for no round. Before you \
             complete, delegate one new reviewer (role `reviewer`) for the same read on {retry}, \
             and name it instead of {reviewer} in `review.reviewers`. If it cannot run either, \
             deliver committed work with an incomplete review. If the work cannot ship, call `fail_task` with an error that opens `{stop}` and names both failures."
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

pub(super) fn unable_key(stage: &StageRunId) -> String {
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
    fn the_restate_notes_name_the_reviewer_and_incomplete_delivery_on_one_line() {
        let reviewer = AetherAgentId::parse("agt_01M6E466SN1MYBYNPT02P7CBAA").unwrap();
        let direct = restate_same_reviewer(&reviewer, "its result carries\nno readable verdict");
        assert!(!direct.contains('\n'), "{direct}");
        assert!(direct.contains("Restate your verdict once"), "{direct}");
        assert!(direct.contains(REVIEW_VERDICT_JSON), "{direct}");
        assert!(direct.contains(REVIEW_VERDICT_FORMAT), "{direct}");
        assert!(direct.contains("REVIEW: incomplete"), "{direct}");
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
            child("agt_s", &lead, "reviewer", DescendantState::Stopped),
            child("agt_g", &other, "reviewer", DescendantState::Completed),
        ];
        assert!(settled_reviewer(&beneath, &lead, &id("agt_r")).is_some());
        assert!(
            settled_reviewer(&beneath, &lead, &id("agt_s")).is_some(),
            "a failed reviewer is read"
        );
        for not in ["agt_w", "agt_l", "agt_g", "agt_none"] {
            assert!(
                settled_reviewer(&beneath, &lead, &id(not)).is_none(),
                "{not}"
            );
        }
    }
}
