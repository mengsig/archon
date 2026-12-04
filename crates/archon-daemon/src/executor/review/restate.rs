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
use archon_queue::Store;

use self::unable::{
    Observation, Told, Unable, reconcile, record_readable, record_unable, reviewers_before,
};
use super::admission::is_reviewer;
use super::record::{RecordedIds, Report};
use super::{
    open_before_reviewer, own_children, read_settling, result_of, seen_when_settled,
    settlement_boundary,
};
use crate::context::DaemonContext;
use crate::executor::resume;

/// Unreadable reviewers one stage attempt's lead is told about; later ones are left to the gate.
pub(in crate::executor) const MAX_NOTES: usize = 2;

/// What a blocking finding must give under a probe-only contract.
const PROVEN: &str = "\"citation\" (a verbatim quote of the request, or a spec or doc line with its path) and \"probe\" \
({\"command\", \"expected\", \"observed\"}, all filled, one your parent can rerun; a new finding \
lacking either is a follow-up)";

/// [`PROVEN`] as a contract issued before blockers needed a probe states it.
const CITED: &str = "\"citation\" (a verbatim quote of the request, or a spec or doc line with its path) or \"evidence\" \
(a test name, command output or code line)";

const INSPECTED: &str = "\"citation\" (a verbatim quote of the request, or a spec or doc line with its path) and either \
\"probe\" (a rerunnable command with \"command\", \"expected\", and \"observed\", all filled) or \
\"evidence\" (a code citation with \"path\", positive \"line\", and verbatim \"quote\"). A new finding without that support is a follow-up";

/// What the replacement reviewer returns, with the evidence rule for its scope.
fn shape(grounded: &str) -> String {
    let shape = format!(
        "End by calling `complete_task` with `structured` set to \
{{\"verdict\": \"pass\" or \"fail\", \"head\": \"<full commit you read>\", \"base\": \"<commit the diff starts at>\", \
\"findings\": [...]}}, each finding marked \"blocking\": true or false, and each blocking one with \
{grounded}. If your tools cannot run, the verdict \
is \"unable\" with a \"reason\", never a fail. If you cannot call it, \
your final message is that JSON object alone: no `complete_task` word, no YAML, nothing before or after it."
    );
    assert!(!grounded.is_empty(), "a replacement has an evidence rule");
    assert!(!shape.contains('\n'), "the lead pastes one line");
    shape
}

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
    if notify_exhausted(ctx, &stage).await? {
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
    let why = match read_settling(outcome, (&child.agent, &recorded), open).await? {
        Ok(_) => return replaced_unable(ctx, &stage.id, &beneath, child).await,
        Err(why) => why,
    };
    assert!(!why.is_empty(), "a refusal says why");
    if why.starts_with(UNABLE_REFUSAL) {
        return tell_unable(ctx, &stage, (lead, &beneath), child, &why).await;
    }
    let grounds = match (
        recorded.prior_delta.is_some(),
        recorded.issued_before_probes,
        recorded.admits_inspection,
    ) {
        (true, _, _) => "the evidence the contract's order for this scope asks for",
        (false, true, _) => CITED,
        (false, false, true) => INSPECTED,
        (false, false, false) => PROVEN,
    };
    let text = note(reviewer, &why, &shape(grounds));
    tell(ctx, &stage, lead, reviewer, &text).await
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
    (settled && is_reviewer(&child.role)).then_some(child)
}

/// Send `lead` the note `text` on `reviewer`, unless it was told about it already
/// or about [`MAX_NOTES`] others. The reviewer is recorded first, so a
/// repeated event resends the keyed note, which Aether delivers once.
async fn tell(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    text: &str,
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
    send(ctx, stage, lead, reviewer, text).await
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
    if super::rounds::reconcile_availability(ctx, stage, beneath).await? {
        return notify_exhausted(ctx, stage).await.map(drop);
    }
    match keep_unable(ctx, &stage.id, beneath, reviewer).await? {
        Told::Gate => return Ok(()),
        Told::Stop => return notify_exhausted(ctx, stage).await.map(drop),
        Told::Retry => {}
    }
    let retry = retry_models(ctx, stage, &reviewer.model).await?;
    let model = reviewer.model.to_string();
    let text = unable_note(&reviewer.agent, (&model, &retry), why);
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
    let mut store = ctx.store.lock().await;
    let mut list = unavailable(&store, stage)?;
    let at = created_at(beneath, reviewer);
    if record_readable(&mut list, reviewer.agent.as_str(), at) {
        keep_availability(&mut store, stage, &list)?;
    }
    Ok(())
}

async fn keep_unable(
    ctx: &DaemonContext,
    stage: &StageRunId,
    beneath: &[Descendant],
    reviewer: &Descendant,
) -> Result<Told, ArchonError> {
    assert!(is_reviewer(&reviewer.role));
    let at = created_at(beneath, reviewer);
    let seen = seen_when_settled(ctx, reviewer, beneath).await?;
    let mut store = ctx.store.lock().await;
    if store.stage_run(stage)?.state.is_terminal() {
        return Ok(Told::Gate);
    }
    let mut list = unavailable(&store, stage)?;
    let recorded = list.len();
    let order = reviewer_order(&reviewer.parent, beneath);
    let before = reviewers_before(&order, seen);
    let told = record_unable(&mut list, reviewer.agent.as_str(), (at, seen), Some(before));
    if list.len() != recorded {
        keep_availability(&mut store, stage, &list)?;
    }
    Ok(told)
}

/// Replay missed availability events before a finished lead can use a review.
pub(super) async fn replay_availability(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
    settled: Vec<&Descendant>,
    reports: &[Report],
) -> Result<bool, ArchonError> {
    let id = &stage.id;
    let prior = unavailable(&*ctx.store.lock().await, id)?;
    if unable::exhausted(&prior) {
        return Ok(true);
    }
    if settled.is_empty() || (settled.len() == 1 && prior.is_empty()) {
        return Ok(false);
    }
    let recorded = RecordedIds::of(&*ctx.store.lock().await, stage, beneath)?;
    let mut observed = Vec::with_capacity(settled.len());
    for child in settled {
        if let Some(observation) =
            Box::pin(observe(ctx, (stage, beneath, &recorded), child, reports)).await?
        {
            observed.push(observation);
        }
    }
    let mut store = ctx.store.lock().await;
    let mut list = unavailable(&store, id)?;
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("availability is checked for a lead");
    let order = reviewer_order(lead, beneath);
    if !store.stage_run(id)?.state.is_terminal() && reconcile(&mut list, &observed, &order) {
        keep_availability(&mut store, id, &list)?;
    }
    Ok(unable::exhausted(&list))
}

fn reviewer_order<'a>(lead: &AetherAgentId, beneath: &'a [Descendant]) -> Vec<(usize, &'a str)> {
    beneath
        .iter()
        .filter(|child| child.parent == *lead)
        .enumerate()
        .filter(|(_, child)| is_reviewer(&child.role))
        .map(|(at, child)| (at, child.agent.as_str()))
        .collect()
}

async fn observe<'a>(
    ctx: &DaemonContext,
    (stage, beneath, recorded): (&StageRun, &[Descendant], &RecordedIds),
    child: &'a Descendant,
    reports: &[Report],
) -> Result<Option<Observation<'a>>, ArchonError> {
    assert_ne!(child.state, DescendantState::Live);
    assert!(is_reviewer(&child.role));
    let fact = |unavailable_at| {
        Some(Observation {
            agent: child.agent.as_str(),
            at: created_at(beneath, child),
            unavailable_at,
        })
    };
    if reports
        .iter()
        .any(|report| report.agent == child.agent.as_str() && report.pass.is_some())
    {
        return Ok(fact(None));
    }
    let outcome = match result_of(ctx, child).await? {
        Ok(outcome) => outcome,
        Err(why) => {
            tracing::info!(reviewer = %child.agent, %why, "availability could not be replayed");
            return Ok(None);
        }
    };
    if was_unavailable(&outcome) {
        return Ok(fact(Some(settlement_boundary(ctx, child, beneath).await?)));
    }
    if child.state != DescendantState::Completed {
        return Ok(None);
    }
    let open = open_before_reviewer(ctx, (stage, beneath), &child.agent, Some(reports));
    Ok(read_settling(outcome, (&child.agent, recorded), open)
        .await?
        .ok()
        .and_then(|_| fact(None)))
}

fn was_unavailable(outcome: &StageOutcome) -> bool {
    match outcome {
        StageOutcome::Completed {
            summary,
            structured,
        } => archon_pipeline::review::unable_to_run(summary, structured.as_ref()).is_some(),
        _ => task_failed(outcome).is_some(),
    }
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

/// The note on `reviewer`: why its result does not count, and what to do instead,
/// with the `shape` its replacement must return.
fn note(reviewer: &AetherAgentId, why: &str, shape: &str) -> String {
    assert!(!shape.is_empty(), "the note states the shape required");
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = format!(
        "Archon cannot count reviewer {reviewer}: {why}. A finished agent cannot be asked \
         again, so before you complete, delegate one new reviewer (role `reviewer`) for the \
         same read, and name it instead of {reviewer} in `review.reviewers`. Paste this into \
         its instructions: \"{shape}\""
    );
    assert!(text.contains(shape), "the note states the shape required");
    text
}

/// The note on an unavailable reviewer that can still be replaced.
fn unable_note(reviewer: &AetherAgentId, (model, retry): (&str, &str), why: &str) -> String {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let stop = StageOutcome::REVIEWER_INFRASTRUCTURE_PREFIX;
    let text = format!(
        "Archon cannot count reviewer {reviewer} on `{model}`: {why}. Its tools failed, so it \
         counts for no round. Before you complete, delegate one new reviewer (role `reviewer`) \
         for the same read on {retry}, and name it instead of {reviewer} in `review.reviewers`. \
         If it cannot run either, call `fail_task` with an error that opens `{stop}` and names \
         both failures."
    );
    assert!(
        text.contains(stop),
        "the note names the infrastructure stop"
    );
    assert!(!text.contains('\n'), "the note is one line");
    text
}

pub(super) fn stop_note_pending(store: &Store, stage: &StageRunId) -> Result<bool, ArchonError> {
    Ok(exhausted(store, stage)? && store.kv_get(&stop_note_key(stage))?.is_none())
}

/// Send one stage-level stop even when the same reviewer already got a retry note.
pub(super) async fn notify_exhausted(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<bool, ArchonError> {
    let Some(lead) = &stage.aether_agent else {
        return Ok(false);
    };
    let key = stop_note_key(&stage.id);
    let reviewer = {
        let store = ctx.store.lock().await;
        let list = unavailable(&store, &stage.id)?;
        let Some(reviewer) = unable::exhausted_by(&list) else {
            return Ok(false);
        };
        if store.kv_get(&key)?.is_some() || store.stage_run(&stage.id)?.state.is_terminal() {
            return Ok(true);
        }
        reviewer.to_owned()
    };
    let note = exhaustion_note(&reviewer);
    match ctx.backend.send_note(lead, &note, &key).await {
        Ok(()) => ctx.store.lock().await.kv_set(&key, "1")?,
        Err(error @ (ArchonError::NotFound(_) | ArchonError::InvalidTransition(_))) => {
            tracing::info!(stage = %stage.id, %lead, %error, "lead ended before the exhaustion note reached it");
        }
        Err(error) => return Err(error),
    }
    Ok(true)
}

fn stop_note_key(id: &StageRunId) -> String {
    format!("archon:review-exhausted:{id}")
}

fn exhaustion_note(reviewer: &str) -> String {
    assert!(!reviewer.is_empty());
    let stop = StageOutcome::REVIEWER_INFRASTRUCTURE_PREFIX;
    assert!(StageOutcome::ends_run(stop));
    format!(
        "Archon cannot count reviewer {reviewer}: this stage exhausted its reviewer replacements. \
         Call `fail_task` with an error that opens `{stop}` and names the unavailable reviewers. \
         Delegate no other reviewer, and record no review verdict."
    )
}

fn key(stage: &StageRunId) -> String {
    format!("review_restate:{stage}")
}

fn unable_key(stage: &StageRunId) -> String {
    format!("review_unable:{stage}")
}

pub(crate) fn exhausted(store: &Store, stage: &StageRunId) -> Result<bool, ArchonError> {
    Ok(unable::exhausted(&unavailable(store, stage)?))
}

fn unavailable(store: &Store, stage: &StageRunId) -> Result<Vec<Unable>, ArchonError> {
    let key = unable_key(stage);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("kv {key} = {raw:?}: {e}")))
}

fn keep_availability(
    store: &mut Store,
    stage: &StageRunId,
    list: &[Unable],
) -> Result<(), ArchonError> {
    assert!(
        !list.is_empty(),
        "availability is recorded after an unavailable review"
    );
    assert!(
        list.len() <= unable::MAX_UNABLE + 1,
        "the record is bounded"
    );
    store.kv_set(&unable_key(stage), &serde_json::to_string(list)?)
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
        let text = note(
            &reviewer,
            "its result carries\nno readable verdict",
            &shape(PROVEN),
        );
        assert!(!text.contains('\n'), "{text}");
        assert!(text.contains(
            "reviewer agt_01M6E466SN1MYBYNPT02P7CBAA: its result carries no readable verdict."
        ));
        assert!(text.contains("instead of agt_01M6E466SN1MYBYNPT02P7CBAA in `review.reviewers`"));
        assert!(text.contains("\"verdict\": \"pass\" or \"fail\"") && text.contains("no YAML"));
    }

    /// A lead issued its contract before blockers needed a probe pastes the rule it holds.
    #[test]
    fn the_shape_grounds_a_blocker_as_the_leads_contract_was_issued() {
        let (now, before) = (shape(PROVEN), shape(CITED));
        assert!(
            now.contains("and \"probe\"") && now.contains("lacking either is a follow-up"),
            "{now}"
        );
        assert!(
            before.contains("or \"evidence\" (a test name, command output or code line). If"),
            "{before}"
        );
        assert!(
            !before.contains("probe") && !before.contains("follow-up"),
            "{before}"
        );
        let reviewer = AetherAgentId::parse("agt_01M6E466SN1MYBYNPT02P7CBAA").unwrap();
        for shape in [now, before] {
            let pasted = format!("Paste this into its instructions: \"{shape}\"");
            assert!(note(&reviewer, "why", &shape).ends_with(&pasted));
        }
    }

    #[test]
    fn a_reviewer_that_could_not_run_is_replaced_once_then_ends_the_stage() {
        let reviewer = AetherAgentId::parse("agt_01M6E466SN1MYBYNPT02P7CBAA").unwrap();
        let why = format!("{UNABLE_REFUSAL}: bwrap: Can't mount proc on /newroot/proc");
        let models = ("codex/gpt-6.1-terra", "one of `claude-code/opus`");
        let retry = unable_note(&reviewer, models, &why);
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
        let stop = exhaustion_note(reviewer.as_str());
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
