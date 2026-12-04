//! The cap counts distinct heads with a blocking fail. Committed fixes for
//! all capped blockers admit one confirmation in the same attempt.

use std::collections::{BTreeMap, BTreeSet};

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{StageOutcome, StageRun, review_tally_key};
use archon_pipeline::child_brief::ReviewerOrder;
use archon_pipeline::contract::{REVIEW_CAP_WAIT_MINUTES, REVIEW_ROUND_CAP};
use archon_pipeline::review::{ReviewFinding, Verdict};
use serde::{Deserialize, Serialize};

use super::admission::is_reviewer;
use super::confirm::{self, Confirmation, Eligibility, Status};
use super::handoff;
use super::record::{self, Finding, RecordedIds, Report, Rounds};
use super::result_of;
use crate::context::DaemonContext;
pub(super) use archon_core::run::UncountedRead;

/// Finding lines an escalation lists before it points to the reviewers' results.
const MAX_LISTED: usize = 20;

const _: () = assert!(
    REVIEW_CAP_WAIT_MINUTES > 0,
    "a capped lead gets time to answer"
);

/// A stage whose review failed [`REVIEW_ROUND_CAP`] rounds: archond stops it,
/// or settles its completion, with `reason`, an `ESCALATE:` failure that ends its run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::executor) struct Capped {
    pub stage: StageRunId,
    pub reason: String,
}

/// Count the blocking fails of the settled children of `lead`'s stage
/// attempt, `reviewer` among them; the stage to stop once the tally reaches
/// the cap. An Aether answer that fails is returned, so the pump repeats the event.
pub(in crate::executor) async fn reviewer_settled(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
) -> Result<Option<Capped>, ArchonError> {
    let stage = ctx.store.lock().await.stage_run_by_agent(lead)?;
    let Some(stage) = stage.filter(|s| !s.state.is_terminal()) else {
        return Ok(None);
    };
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(lead),
        "the stage of the lead"
    );
    count(ctx, &stage, lead, Trigger::Child(reviewer)).await
}

/// The cap a stage completing now reached, counting every child of its
/// attempt whose event was missed. A result not readable yet is returned as
/// the error, so the settle is retried rather than completing past it.
pub(in crate::executor) async fn capped_at_completion(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<Option<Capped>, ArchonError> {
    let Some(lead) = &stage.aether_agent else {
        return Ok(None);
    };
    assert!(!stage.state.is_terminal(), "only a live stage completes");
    count(ctx, stage, lead, Trigger::Finished).await
}

/// The cap a failing or timed-out stage reached, counted as [`capped_at_completion`]
/// counts it, so a settled fail whose event was missed still escalates.
pub(in crate::executor) async fn capped_on_failure(
    ctx: &DaemonContext,
    stage: &StageRunId,
) -> Result<Option<Capped>, ArchonError> {
    let store = ctx.store.lock().await;
    let tally = load_from(&store, stage)?;
    let stage = store.stage_run(stage)?;
    drop(store);
    if stage.state.is_terminal() {
        return Ok(None);
    }
    if let Some(reason) = tally.stopped {
        return Ok(Some(Capped {
            stage: stage.id,
            reason,
        }));
    }
    if !could_cap(ctx, &stage, &tally).await? {
        return Ok(None);
    }
    capped_at_completion(ctx, &stage).await
}

/// Whether `stage` reached the cap or its unread children could reach it, so a
/// failure is recounted; an unreadable child that cannot cap it holds nothing.
async fn could_cap(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &Tally,
) -> Result<bool, ArchonError> {
    let rounds = rounds_of(&tally.fails);
    if rounds >= REVIEW_ROUND_CAP {
        return Ok(true);
    }
    let Some(lead) = &stage.aether_agent else {
        return Ok(false);
    };
    let owes_review = {
        let runs = ctx.runs.lock().await;
        let driver = runs.drivers.get(&stage.run);
        driver.is_some_and(|driver| driver.reviewers_owed(&stage.stage_id) > 0)
    };
    if !owes_review {
        return Ok(false);
    }
    match may_be_capped(ctx, stage, lead, tally).await {
        Ok(could) => Ok(could),
        // As at completion: one round short, an unlisted child may cap it.
        Err(error) => {
            tracing::warn!(stage = %stage.id, %error, "cannot tell whether a failed review is capped");
            Ok(rounds + 1 >= REVIEW_ROUND_CAP)
        }
    }
}

pub(in crate::executor) async fn confirmation_reviewer_stopped(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
) -> Result<Option<Capped>, ArchonError> {
    let store = ctx.store.lock().await;
    let Some(stage) = store
        .stage_run_by_agent(lead)?
        .filter(|s| !s.state.is_terminal())
    else {
        return Ok(None);
    };
    if rounds_of(&load_from(&store, &stage.id)?.fails) < REVIEW_ROUND_CAP {
        return Ok(None);
    }
    drop(store);
    count(ctx, &stage, lead, Trigger::Child(reviewer)).await
}

/// Whether `stage`'s capped review waits on its lead, for fixes or for the
/// confirmation reviewer: the sweep revisits it, so the wait always ends.
pub(in crate::executor) fn review_fix_waiting(
    store: &archon_queue::Store,
    stage: &StageRunId,
) -> Result<bool, ArchonError> {
    if super::restate::stop_note_pending(store, stage)? {
        return Ok(true);
    }
    let tally = load_from(store, stage)?;
    assert!(
        tally.stopped.is_none() || (tally.lead_wait.is_none() && tally.confirm_sent.is_none()),
        "a stopped review waits for nothing"
    );
    assert!(
        !tally.confirmed || tally.confirm.is_some(),
        "only a confirmation passes"
    );
    // A tally saved before `lead_wait` existed may wait on a delivered confirmation alone.
    let confirming = tally.confirm.is_some() && !tally.confirmed && tally.stopped.is_none();
    Ok(tally.fix_wait.is_some() || tally.lead_wait.is_some() || confirming)
}

/// Count `stage`'s review again from the sweep: events alone can miss a
/// settled reviewer, and a wait on the lead must end.
pub(in crate::executor) async fn recount(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<Option<Capped>, ArchonError> {
    if super::restate::notify_exhausted(ctx, stage).await? {
        return Ok(None);
    }
    let Some(lead) = &stage.aether_agent else {
        return Ok(None);
    };
    count(ctx, stage, lead, Trigger::Sweep).await
}

#[derive(Clone, Copy)]
enum Trigger<'a> {
    Child(&'a AetherAgentId),
    Sweep,
    Finished,
}

impl<'a> Trigger<'a> {
    fn reviewer(self) -> Option<&'a AetherAgentId> {
        match self {
            Self::Child(reviewer) => Some(reviewer),
            Self::Sweep | Self::Finished => None,
        }
    }

    fn live(self) -> bool {
        !matches!(self, Self::Finished)
    }
}

/// Record the children `lead` holds as `stage` resumes it: they are earlier
/// attempts', and every later one is this attempt's. Recorded once, before
/// the lead is told to go on, so a repeated hand-over keeps the first list.
/// A warm resume of the same attempt goes on with that attempt's tally instead.
pub(in crate::executor) async fn attempt_resumed(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
) -> Result<(), ArchonError> {
    let _hold = ctx.coordination.review_rounds.hold(&stage.id).await;
    let mut tally = load(ctx, &stage.id).await?;
    if tally.earlier.is_some() {
        return Ok(());
    }
    assert!(tally.fails.is_empty(), "an attempt counts after it resumes");
    let same_attempt = same_attempt_tally(&*ctx.store.lock().await, stage, lead)?;
    if let Some(going_on) = same_attempt {
        tracing::info!(stage = %stage.id, %lead, read = going_on.read.len(), "a warm resume keeps its attempt's reviews");
        return save(ctx, &stage.id, &going_on).await;
    }
    let beneath = ctx.backend.descendants(lead).await?;
    let earlier: Vec<String> = beneath
        .iter()
        .filter(|d| d.parent == *lead)
        .map(|d| d.agent.to_string())
        .collect();
    tally.earlier = Some(earlier);
    save(ctx, &stage.id, &tally).await
}

/// The tally a warm resume of `stage`'s attempt goes on with: that of the attempt's last
/// run on `lead`, whose children stay this attempt's. `None` when the attempt starts here.
fn same_attempt_tally(
    store: &archon_queue::Store,
    stage: &StageRun,
    lead: &AetherAgentId,
) -> Result<Option<Tally>, ArchonError> {
    assert!(!stage.state.is_terminal(), "a resume starts a live run");
    let runs = store.stage_runs(&stage.run)?;
    let slot = |s: &&StageRun| {
        s.stage_id == stage.stage_id && s.attempt == stage.attempt && s.fan_index == stage.fan_index
    };
    let led = |s: &&StageRun| s.id != stage.id && s.aether_agent.as_ref() == Some(lead);
    let before = runs
        .iter()
        .filter(slot)
        .filter(led)
        .filter(|s| s.state.is_terminal())
        .max_by(|a, b| (a.started_at, &a.id).cmp(&(b.started_at, &b.id)));
    // Only an early end's warm resume goes on with its run; a lead woken after
    // another end starts its own tally, held to what it delegates from here.
    let Some(before) = before.filter(|before| before.ended_early()) else {
        return Ok(None);
    };
    assert!(
        before.started_at <= stage.started_at,
        "the attempt ran before its resume"
    );
    // A lead no other attempt of the stage ran holds only this attempt's children.
    let fresh = !runs.iter().any(|s| {
        s.stage_id == stage.stage_id
            && s.attempt != stage.attempt
            && s.aether_agent.as_ref() == Some(lead)
    });
    Ok(load_from(store, &before.id)?.going_on(fresh))
}

/// The settled children a stage attempt read, and whether its tally kept each fail's head.
pub(super) struct Tallied {
    /// Each child read, with the head of the fail it returned, blocking or not, if any.
    pub children: Vec<(String, Option<String>)>,
    pub uncounted: BTreeMap<String, UncountedRead>,
    pub reports: BTreeMap<String, Report>,
}

pub(super) fn open_verdict(read: &UncountedRead) -> Option<Verdict> {
    let UncountedRead::Open { head, base, ids } = read else {
        return None;
    };
    assert!(!head.is_empty() && !ids.is_empty());
    assert!(
        ids.iter().all(|id| !id.is_empty()),
        "each objection has an ID"
    );
    Some(Verdict {
        pass: true,
        head: head.clone(),
        base: base.clone(),
        scope_known: true,
        findings: None,
        blocking: None,
        blocking_findings: Vec::new(),
        listed_findings: Vec::new(),
        resolved_findings: Vec::new(),
        withdrawn_findings: Vec::new(),
        open_findings: Some(ids.clone()),
    })
}

/// The settled children `stage`'s attempt read, each with the head of the fail it
/// read, if any. Read after [`capped_at_completion`] brought the tally up to date.
pub(super) async fn attempt_children(
    ctx: &DaemonContext,
    stage: &StageRunId,
) -> Result<Tallied, ArchonError> {
    let tally = load(ctx, stage).await?;
    let mut children: Vec<(String, Option<String>)> =
        tally.read.into_iter().map(|agent| (agent, None)).collect();
    let other_fails = tally.other_fails.into_iter();
    for (failed, head) in tally
        .fails
        .into_iter()
        .map(|f| (f.agent, f.head))
        .chain(other_fails)
    {
        match children.iter_mut().find(|(agent, _)| *agent == failed) {
            Some(child) => child.1 = Some(head),
            // A tally written before children were rescanned kept fails alone.
            None => children.push((failed, Some(head))),
        }
    }
    assert!(
        children
            .iter()
            .all(|(agent, head)| !agent.is_empty() && head.as_ref().is_none_or(|h| !h.is_empty())),
        "a read child names its agent, and a counted fail its head"
    );
    Ok(Tallied {
        children,
        uncounted: tally.uncounted,
        reports: tally
            .reports
            .into_iter()
            .map(|r| (r.agent.clone(), r))
            .collect(),
    })
}

/// [`tally_children`] under the stage's hold, its failures bounded once capped.
async fn count(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    trigger: Trigger<'_>,
) -> Result<Option<Capped>, ArchonError> {
    let _hold = ctx.coordination.review_rounds.hold(&stage.id).await;
    if matches!(trigger, Trigger::Sweep)
        && ctx
            .store
            .lock()
            .await
            .stage_run(&stage.id)?
            .state
            .is_terminal()
    {
        return Ok(None);
    }
    let counted = tally_children(ctx, stage, lead, trigger).await;
    // A completing stage's failure retries its settle, which the lead does not wait on.
    if !trigger.live() {
        return counted;
    }
    bound_failures(ctx, stage, lead, counted).await
}

/// A review that is or may be capped, and cannot be counted or handed to its
/// lead, leaves it waiting for nothing: failing for the whole bound stops it.
async fn bound_failures(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    counted: Result<Option<Capped>, ArchonError>,
) -> Result<Option<Capped>, ArchonError> {
    let error = match counted {
        Ok(capped) => {
            let mut tally = load(ctx, &stage.id).await?;
            if tally.failing_since.take().is_some() {
                save(ctx, &stage.id, &tally).await?;
            }
            return Ok(capped);
        }
        Err(error) if error.is_store() => return Err(error),
        Err(error) => error,
    };
    let mut tally = load(ctx, &stage.id).await?;
    if let Some(reason) = tally.stopped {
        tracing::warn!(stage = %stage.id, %error, "issuing a saved review stop despite a failed count");
        return Ok(Some(Capped {
            stage: stage.id.clone(),
            reason,
        }));
    }
    if tally.confirmed {
        return Err(error);
    }
    match may_be_capped(ctx, stage, lead, &tally).await {
        Ok(true) => {}
        Ok(false) => return Err(error),
        // How many children are unread is unknown: one round short, a fail may cap it.
        Err(also) => {
            tracing::warn!(stage = %stage.id, error = %also, "cannot tell whether the review is capped");
            if rounds_of(&tally.fails) + 1 < REVIEW_ROUND_CAP {
                return Err(error);
            }
        }
    }
    let now = archon_core::now();
    let Some(since) = tally.failing_since else {
        tally.failing_since = Some(now);
        save(ctx, &stage.id, &tally).await?;
        return Err(error);
    };
    if now.signed_duration_since(since) < chrono::Duration::minutes(REVIEW_CAP_WAIT_MINUTES) {
        return Err(error);
    }
    let reason = if rounds_of(&tally.fails) >= REVIEW_ROUND_CAP {
        let why = format!(
            "Archon could not hand the capped review to its lead for \
             {REVIEW_CAP_WAIT_MINUTES} minutes: {error}"
        );
        latest_capped_reason(stage, &tally, Some(&why))
    } else {
        uncounted_reason(stage, &error)
    };
    stop(ctx, stage, &mut tally, reason).await.map(Some)
}

/// Whether the cap is reached, or could be by the children not read yet.
async fn may_be_capped(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    tally: &Tally,
) -> Result<bool, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    let rounds = rounds_of(&tally.fails);
    if rounds >= REVIEW_ROUND_CAP {
        return Ok(true);
    }
    let fresh = lead_is_fresh(ctx, stage, lead).await?;
    let beneath = ctx.backend.descendants(lead).await?;
    // A child of any role is read, and a fail of its own is a round.
    let unread = unread_children(tally, &beneath, lead, (fresh, Trigger::Sweep));
    // A reviewer still listed live is a round too once a later one waits on it.
    let awaited = unread.last().map_or(0, |last| {
        uncounted_before(tally, &beneath, last, fresh)
            .filter(|d| d.state == DescendantState::Live)
            .count()
    });
    Ok(rounds + unread.len() + awaited >= REVIEW_ROUND_CAP)
}

/// Why a review that may be capped, and cannot be counted, stops `stage`.
fn uncounted_reason(stage: &StageRun, error: &ArchonError) -> String {
    let reason = format!(
        "{} Archon could not count the review of stage `{}` (attempt {}) for \
         {REVIEW_CAP_WAIT_MINUTES} minutes, and it may be at the cap of {REVIEW_ROUND_CAP} \
         rounds: {error}. Once Aether shows the children's results, continue with \
         `retry_item` (not `fresh`), or stop by leaving the item failed.",
        StageOutcome::ESCALATE_PREFIX,
        stage.stage_id,
        stage.attempt
    );
    assert!(
        StageOutcome::ends_run(&reason),
        "an uncounted cap escalates"
    );
    reason
}

/// The settled children of this attempt `tally` still owes a read, oldest first.
fn unread_children<'a>(
    tally: &Tally,
    beneath: &'a [Descendant],
    lead: &AetherAgentId,
    (fresh, trigger): (bool, Trigger<'_>),
) -> Vec<&'a Descendant> {
    settled_children(beneath, lead)
        .into_iter()
        .filter(|c| tally.attempt_holds(&c.agent, fresh, trigger.reviewer()))
        .filter(|c| {
            let retry =
                matches!(trigger, Trigger::Finished) || trigger.reviewer() == Some(&c.agent);
            !tally.has_read(&c.agent)
                || tally.owes_reread(&c.agent)
                || (retry && tally.was_unreadable(&c.agent))
        })
        .collect()
}

/// Add the blocking fails of the attempt's settled children not read before
/// to its tally, in the order Aether created them; the cap, once reached.
async fn tally_children(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    trigger: Trigger<'_>,
) -> Result<Option<Capped>, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    let fresh = lead_is_fresh(ctx, stage, lead).await?;
    let beneath = ctx.backend.descendants(lead).await?;
    let mut tally = load(ctx, &stage.id).await?;
    update_reports(ctx, stage, (lead, &beneath), (fresh, trigger), &mut tally).await?;
    if matches!(trigger, Trigger::Finished)
        && Box::pin(availability(ctx, stage, (lead, &beneath), (fresh, &tally))).await?
    {
        return Ok(None);
    }
    if let Some(reason) = tally.stopped {
        return Ok(Some(Capped {
            stage: stage.id.clone(),
            reason,
        }));
    }
    if rounds_of(&tally.fails) >= REVIEW_ROUND_CAP {
        return capped(ctx, stage, lead, (trigger, &beneath), &mut tally).await;
    }
    let Some(reviewer) = owed_note(&tally, trigger)? else {
        return Ok(None);
    };
    if let Some(refusal) = tell_findings(ctx, stage, (lead, &reviewer), &mut tally).await?
        && !lead_finished(ctx, stage, lead).await?
    {
        let reason = format!(
            "{} review finding IDs could not be delivered to {lead}: {refusal}",
            StageOutcome::ESCALATE_PREFIX
        );
        return stop(ctx, stage, &mut tally, reason).await.map(Some);
    }
    if tally.untold.remove(reviewer.as_str()) {
        save(ctx, &stage.id, &tally).await?;
    }
    Ok(None)
}

pub(super) async fn reconcile_availability(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
) -> Result<bool, ArchonError> {
    let Some(lead) = &stage.aether_agent else {
        return Ok(false);
    };
    assert!(!stage.state.is_terminal());
    let fresh = lead_is_fresh(ctx, stage, lead).await?;
    let tally = load(ctx, &stage.id).await?;
    Box::pin(availability(ctx, stage, (lead, beneath), (fresh, &tally))).await
}

async fn availability(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, beneath): (&AetherAgentId, &[Descendant]),
    (fresh, tally): (bool, &Tally),
) -> Result<bool, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    assert!(!stage.state.is_terminal());
    let settled = confirm::reviewers(lead, beneath)
        .filter(|d| d.state != DescendantState::Live && d.task.is_some())
        .filter(|d| tally.attempt_holds(&d.agent, fresh, None))
        .collect();
    super::restate::replay_availability(ctx, stage, beneath, settled, &tally.reports).await
}

/// The reviewer whose findings note is owed now: the event's, or on a sweep one
/// read without its note taken. Only a reviewer whose verdict was read is told,
/// as any other child settling would resend the open list under its own key.
fn owed_note(tally: &Tally, trigger: Trigger<'_>) -> Result<Option<AetherAgentId>, ArchonError> {
    let read = |agent: &str| tally.reports.iter().any(|r| r.agent == agent);
    match trigger {
        Trigger::Child(reviewer) => Ok(read(reviewer.as_str()).then(|| reviewer.clone())),
        Trigger::Sweep => {
            let owed = tally.reports.iter().rev();
            let owed = owed.map(|r| &r.agent).find(|a| tally.untold.contains(*a));
            owed.map(|a| AetherAgentId::parse(a)).transpose()
        }
        Trigger::Finished => Ok(None),
    }
}

async fn update_reports(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, beneath): (&AetherAgentId, &[Descendant]),
    (fresh, trigger): (bool, Trigger<'_>),
    tally: &mut Tally,
) -> Result<(), ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    assert!(!stage.state.is_terminal());
    remember_named(ctx, stage, (fresh, trigger), tally).await?;
    let purged = forget_other_roles(tally, beneath);
    let recovered = backfill_reports(ctx, stage, beneath, tally).await?;
    let mut changed = recovered || purged;
    let mut read = Ok(());
    for child in unread_children(tally, beneath, lead, (fresh, trigger)) {
        // Stop here: a later verdict must not be read without this one's finding IDs.
        read = read_child(ctx, stage, (child, beneath), fresh, tally).await;
        if read.is_err() {
            break;
        }
        changed = true;
    }
    if changed {
        in_creation_order(&mut tally.fails, beneath, lead);
        reports_in_creation_order(&mut tally.reports, beneath);
        save(ctx, &stage.id, tally).await?;
    }
    // An unread child is still owed: the event or settle is retried.
    read
}

/// Earlier tallies could store a worker's result without a reviewer report.
fn forget_other_roles(tally: &mut Tally, beneath: &[Descendant]) -> bool {
    let other: BTreeSet<&str> = beneath
        .iter()
        .filter(|child| !is_reviewer(&child.role))
        .map(|child| child.agent.as_str())
        .collect();
    let before = (tally.read.len(), tally.fails.len(), tally.other_fails.len());
    tally.read.retain(|agent| !other.contains(agent.as_str()));
    tally.reread.retain(|agent| !other.contains(agent.as_str()));
    tally
        .fails
        .retain(|fail| !other.contains(fail.agent.as_str()));
    tally
        .other_fails
        .retain(|(agent, _)| !other.contains(agent.as_str()));
    tally
        .uncounted
        .retain(|agent, _| !other.contains(agent.as_str()));
    let after = (tally.read.len(), tally.fails.len(), tally.other_fails.len());
    assert!(after.0 <= before.0 && after.1 <= before.1 && after.2 <= before.2);
    before != after
}

/// A lead resumed before its children were recorded: keep each child an event names, so a
/// sweep reads it once it settles and no later verdict is read past it.
async fn remember_named(
    ctx: &DaemonContext,
    stage: &StageRun,
    (fresh, trigger): (bool, Trigger<'_>),
    tally: &mut Tally,
) -> Result<(), ArchonError> {
    assert!(!stage.state.is_terminal());
    let Some(reviewer) = trigger.reviewer() else {
        return Ok(());
    };
    if fresh || tally.earlier.is_some() || !tally.named.insert(reviewer.to_string()) {
        return Ok(());
    }
    assert!(!tally.named.is_empty(), "the named child is kept");
    save(ctx, &stage.id, tally).await
}

/// The reviewers of this attempt Aether lists before `child`, not read yet.
fn uncounted_before<'a: 'b, 'b>(
    tally: &'b Tally,
    beneath: &'a [Descendant],
    child: &'b Descendant,
    fresh: bool,
) -> impl Iterator<Item = &'a Descendant> + 'b {
    assert!(beneath.iter().any(|d| d.agent == child.agent));
    let earlier = tally.earlier.as_deref().unwrap_or_default();
    beneath
        .iter()
        .take_while(move |d| d.agent != child.agent)
        .filter(move |d| d.parent == child.parent && d.task.is_some())
        .filter(|d| matches!(d.state, DescendantState::Live | DescendantState::Completed))
        .filter(|d| is_reviewer(&d.role) && !tally.has_read(&d.agent))
        .filter(move |d| fresh || !earlier.iter().any(|a| a == d.agent.as_str()))
}

/// Refuse to read `child` while it cites a finding ID of an earlier reviewer not read
/// yet: Aether may still list that one live, and `child` is judged by its IDs.
async fn await_cited(
    ctx: &DaemonContext,
    stage: &StageRun,
    (child, beneath): (&Descendant, &[Descendant]),
    fresh: bool,
    tally: &mut Tally,
) -> Result<(), ArchonError> {
    assert!(beneath.iter().any(|d| d.agent == child.agent));
    assert!(
        !tally.has_read(&child.agent)
            || tally.owes_reread(&child.agent)
            || tally.was_unreadable(&child.agent)
    );
    let unread: Vec<&Descendant> = uncounted_before(tally, beneath, child, fresh).collect();
    if unread.is_empty() {
        return Ok(());
    }
    let Ok(StageOutcome::Completed {
        summary,
        structured,
    }) = result_of(ctx, child).await?
    else {
        return Ok(());
    };
    let said = format!("{summary}\n{}", structured.unwrap_or_default());
    let handed_on = record::prior_findings(&*ctx.store.lock().await, stage)?;
    let cited = unread.into_iter().find(|d| {
        let id = format!("{}:", d.agent);
        said.contains(&id) && !handed_on.iter().any(|f| f.id.starts_with(&id))
    });
    let Some(cited) = cited else {
        return Ok(());
    };
    // An unrecorded resume admits it only once named.
    if !fresh && tally.earlier.is_none() && tally.named.insert(cited.agent.to_string()) {
        save(ctx, &stage.id, tally).await?;
    }
    Err(ArchonError::Unavailable(format!(
        "reviewer {} is read after {}, whose finding IDs it cites and whose result is not read yet",
        child.agent, cited.agent
    )))
}

/// Add settled child `child`'s verdict to `tally`.
async fn read_child(
    ctx: &DaemonContext,
    stage: &StageRun,
    (child, beneath): (&Descendant, &[Descendant]),
    fresh: bool,
    tally: &mut Tally,
) -> Result<(), ArchonError> {
    assert_eq!(child.state, DescendantState::Completed);
    assert!(child.task.is_some(), "a settled child has a result");
    await_cited(ctx, stage, (child, beneath), fresh, tally).await?;
    let recorded = recorded_in(ctx, stage, tally, beneath).await?;
    // The tally in hand, not the stored one: it holds the reports read just now.
    let reports = Some(tally.reports.as_slice());
    let open = super::open_before_reviewer(ctx, (stage, beneath), &child.agent, reports);
    let verdict = verdict_of(ctx, child, &recorded, open).await?;
    if let Ok(Some(verdict)) = &verdict {
        let seen = super::seen_when_settled(ctx, child, beneath).await?;
        if tally.reports.is_empty() {
            tally.prior_findings = record::prior_findings(&*ctx.store.lock().await, stage)?;
        }
        tally.reports.push(Report::new(child, verdict, seen));
        tally.untold.insert(child.agent.to_string());
    }
    tally.record(&child.agent, verdict);
    Ok(())
}

async fn lead_finished(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
) -> Result<bool, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    assert!(!stage.state.is_terminal());
    let outcome = match &stage.aether_task {
        Some(task) => ctx.backend.task_outcome(task).await?,
        None => {
            let resumed = crate::executor::resume::resumed_on(&*ctx.store.lock().await, &stage.id)?;
            let Some((_, kept)) = resumed else {
                return Ok(false);
            };
            assert_eq!(&kept.agent, lead, "the resumed lead owns the message");
            ctx.backend.resumed_outcome(lead, &kept.message).await?
        }
    };
    Ok(outcome.is_some())
}

async fn capped(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    (trigger, beneath): (Trigger<'_>, &[Descendant]),
    tally: &mut Tally,
) -> Result<Option<Capped>, ArchonError> {
    let waiting = capped_waiting(ctx, stage, lead, (trigger, beneath), tally).await?;
    if waiting.is_some() || tally.stopped.is_some() {
        return Ok(waiting);
    }
    if tally.confirm.is_some() {
        restart_on_new_commit(ctx, stage, tally).await?;
    }
    let Some(why) = lead_wait_over(tally, beneath, lead, archon_core::now()) else {
        return Ok(None);
    };
    let reason = latest_capped_reason(stage, tally, Some(&why));
    stop(ctx, stage, tally, reason).await.map(Some)
}

/// Why the cap stops waiting on the lead: it has had [`REVIEW_CAP_WAIT_MINUTES`]
/// since the cap, its last commit or the confirmation note, and no child of it
/// still runs. `None` while one runs, the bound has not passed, or nothing is awaited.
fn lead_wait_over(
    tally: &Tally,
    beneath: &[Descendant],
    lead: &AetherAgentId,
    now: archon_core::Timestamp,
) -> Option<String> {
    let since = tally.lead_wait?;
    let waited = now.signed_duration_since(since);
    if waited < chrono::Duration::minutes(REVIEW_CAP_WAIT_MINUTES) {
        return None;
    }
    let working = beneath
        .iter()
        .any(|d| &d.parent == lead && d.state == DescendantState::Live);
    if working {
        return None;
    }
    let awaited = match &tally.confirm {
        Some(_) => "no confirmation reviewer passed or failed the committed fixes",
        None => "no commit carried a `Review-Fix` trailer for every capped blocker",
    };
    Some(format!(
        "{awaited} within {REVIEW_CAP_WAIT_MINUTES} minutes, and nothing the lead \
         delegated still runs, so Archon ends the stage rather than leave it waiting"
    ))
}

/// While the confirmation is awaited, a new commit on the branch is the lead's
/// progress, as it is while fixes are: the bound starts again.
async fn restart_on_new_commit(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &mut Tally,
) -> Result<(), ArchonError> {
    assert!(tally.confirm.is_some(), "the fix wait tracks its own heads");
    assert!(
        tally.stopped.is_none(),
        "a stopped review waits for nothing"
    );
    if tally.lead_wait.is_none() {
        return Ok(());
    }
    let workspace = ctx.store.lock().await.run(&stage.run)?.workspace;
    if !workspace.join(".git").exists() {
        return Ok(());
    }
    let head = tokio::task::spawn_blocking(move || crate::worktree::commit_id(&workspace, "HEAD"))
        .await
        .map_err(|e| ArchonError::io("read the capped branch head", std::io::Error::other(e)))??;
    let Some(head) = head else {
        return Ok(());
    };
    if tally.lead_wait_head.as_deref() == Some(head.as_str()) {
        return Ok(());
    }
    tally.lead_wait = Some(archon_core::now());
    tally.lead_wait_head = Some(head);
    save(ctx, &stage.id, tally).await
}

/// [`capped`] before the wait bound: the stop the review reached, or `None`
/// while it waits for fixes, a confirmation or reviewers still reading.
async fn capped_waiting(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    (trigger, beneath): (Trigger<'_>, &[Descendant]),
    tally: &mut Tally,
) -> Result<Option<Capped>, ArchonError> {
    assert!(tally.stopped.is_none());
    let rounds = rounds_of(&tally.fails);
    if tally.confirm.is_none() && rounds == REVIEW_ROUND_CAP {
        match prepare_confirmation(ctx, stage, (lead, beneath), trigger.live(), tally).await? {
            Prepare::Waiting => return Ok(None),
            Prepare::Ready => {}
            Prepare::Refused(why) => {
                let reason = latest_capped_reason(stage, tally, why.as_deref());
                return stop(ctx, stage, tally, reason).await.map(Some);
            }
        }
    }
    let refusal = if tally.confirm.is_some() {
        let progress = confirmation_refusal(ctx, stage, (lead, beneath), trigger.live(), tally);
        let Some(why) = progress.await? else {
            return Ok(None);
        };
        Some(why)
    } else {
        None
    };
    let reason = latest_capped_reason(stage, tally, refusal.as_deref());
    stop(ctx, stage, tally, reason).await.map(Some)
}

enum Prepare {
    Waiting,
    Ready,
    Refused(Option<String>),
}

async fn prepare_confirmation(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, beneath): (&AetherAgentId, &[Descendant]),
    live: bool,
    tally: &mut Tally,
) -> Result<Prepare, ArchonError> {
    assert!(
        tally.confirm.is_none(),
        "an authorization is frozen once made"
    );
    assert_eq!(rounds_of(&tally.fails), REVIEW_ROUND_CAP);
    let head = tally.fails.last().expect("the capped failure").head.clone();
    let records = Rounds::new(stage, &tally.reports, tally.prior_findings.clone(), 1);
    let latest = records.blocking_at(&head);
    if latest.is_empty() || stage.only_reviews == Some(true) || !all_blockers_recorded(tally) {
        return Ok(Prepare::Refused(None));
    }
    let run = ctx.store.lock().await.run(&stage.run)?;
    if live && tally.fix_wait.is_none() {
        let reviewers = confirm::reviewers(lead, beneath)
            .map(|r| r.agent.to_string())
            .collect();
        tally.fix_wait = Some(FixWait::new(reviewers));
        tally.lead_wait.get_or_insert_with(archon_core::now);
        save(ctx, &stage.id, tally).await?;
    }
    let workspace = run.workspace.clone();
    match Confirmation::eligible(run, &head, &latest).await? {
        Eligibility::NoBranch => Ok(Prepare::Refused(None)),
        Eligibility::Ready(confirmation) => {
            tally.confirm = Some(confirmation);
            save(ctx, &stage.id, tally).await?;
            Ok(Prepare::Ready)
        }
        Eligibility::AwaitingFixes {
            missing,
            base,
            head,
        } => {
            if !live {
                return Ok(Prepare::Refused(None));
            }
            // A new commit is the lead's progress: its bound starts again.
            if tally.lead_wait_head.as_deref() != Some(head.as_str()) {
                tally.lead_wait = Some(archon_core::now());
                tally.lead_wait_head = Some(head);
                save(ctx, &stage.id, tally).await?;
            }
            await_fixes(ctx, stage, lead, &workspace, (&missing, &base, tally)).await
        }
    }
}

/// Tell `lead` which capped blockers still lack a trailer after `base`.
async fn await_fixes(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    workspace: &std::path::Path,
    (missing, base, tally): (&[String], &str, &mut Tally),
) -> Result<Prepare, ArchonError> {
    let last = tally.fails.last().expect("the capped failure");
    let records = Rounds::new(stage, &tally.reports, tally.prior_findings.clone(), 1);
    let mut owed = records.blocking_at(&last.head);
    owed.retain(|(id, _)| missing.iter().any(|m| m == id));
    assert_eq!(owed.len(), missing.len(), "only a capped blocker is owed");
    let wait = tally.fix_wait.as_ref().expect("joined the cap fix wait");
    match ask_for_fixes(ctx, stage, lead, workspace, (&owed, base, wait)).await? {
        FixOffer::Unchanged => {}
        FixOffer::Sent(tag) => {
            let wait = tally.fix_wait.as_mut().expect("joined the cap fix wait");
            wait.delivered = Some(tag);
            wait.sent += 1;
            save(ctx, &stage.id, tally).await?;
        }
        FixOffer::Refused(why) => return Ok(Prepare::Refused(Some(why))),
    }
    Ok(Prepare::Waiting)
}

enum FixOffer {
    Unchanged,
    Sent(String),
    Refused(String),
}

/// Tell `lead` the blockers in `owed`, which no commit after `after`, the
/// capped head, counts a trailer for, unless the last note said the same.
async fn ask_for_fixes(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    workspace: &std::path::Path,
    (owed, after, wait): (&[(&str, &str)], &str, &FixWait),
) -> Result<FixOffer, ArchonError> {
    assert!(workspace.is_absolute() && !after.is_empty());
    assert!(!owed.is_empty(), "nothing owed asks for nothing");
    let (list, file) = handoff::prepare(owed);
    let note = format!(
        "The review reached the cap. Wait for existing reviewers and commit fixes for every open blocker below with `Review-Fix: <id>` trailers. No commit after `{after}` counts a `Review-Fix` trailer yet for any finding listed below ({} in all): add one per ID; an empty commit will do once a commit after that head changes the code. Archon then sends the confirmation instructions by itself. If {REVIEW_CAP_WAIT_MINUTES} minutes pass with no new commit, no child of yours running and a trailer still missing, Archon ends the stage. If a fix cannot be committed, fail the stage.\n\n{list}",
        owed.len()
    );
    let tag = handoff::digest(&note);
    if wait.delivered.as_deref() == Some(tag.as_str()) {
        return Ok(FixOffer::Unchanged);
    }
    if let Some(file) = file
        && let Err(error) = file.install(workspace)
    {
        return Ok(FixOffer::Refused(error.to_string()));
    }
    // Numbered, so a list that returns to an earlier one is no replay of its note.
    let key = format!("archon:review-fix:{}:{}:{tag}", stage.id, wait.sent);
    if let Some(refusal) = tell(ctx, lead, &note, &key).await? {
        return Ok(FixOffer::Refused(format!(
            "the lead could not receive the capped finding list: {refusal}"
        )));
    }
    Ok(FixOffer::Sent(tag))
}

fn all_blockers_recorded(tally: &Tally) -> bool {
    tally
        .fails
        .iter()
        .all(|f| tally.reports.iter().any(|r| r.agent == f.agent))
}

async fn confirmation_refusal(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, beneath): (&AetherAgentId, &[Descendant]),
    live: bool,
    tally: &mut Tally,
) -> Result<Option<String>, ArchonError> {
    if rounds_of(&tally.fails) > REVIEW_ROUND_CAP {
        return Ok(Some("a further review reported a blocker".into()));
    }
    let records = Rounds::new(stage, &tally.reports, tally.prior_findings.clone(), 1);
    let confirm = tally
        .confirm
        .as_mut()
        .expect("the capped review is authorized");
    let findings = records.blocking_at(&confirm.base);
    if tally.confirmed {
        return Ok(confirm
            .has_new_blocker(&findings)
            .then(|| "another blocker was reported at the capped head".into()));
    }
    let at_cap = tally.fix_wait.as_ref().map(|wait| &wait.reviewers);
    match confirm.adopt_prestarted(lead, beneath, &tally.reports, at_cap) {
        Ok(true) => {
            tally.fix_wait = None;
            tally.confirm_sent = None;
            tally.lead_wait_head = Some(confirm.head.clone());
            tally.lead_wait = Some(archon_core::now());
            save(ctx, &stage.id, tally).await?;
        }
        Ok(false) => {}
        Err(why) => return Ok(Some(why.into())),
    }
    let confirm = tally
        .confirm
        .as_mut()
        .expect("the authorized scope stays frozen");
    match confirm.status(lead, beneath, &tally.reports, &findings) {
        Status::Passed => {
            let waited = tally.lead_wait.take().is_some();
            let unsent = tally.confirm_sent.take().is_some();
            let newly = !std::mem::replace(&mut tally.confirmed, true);
            if tally.fix_wait.take().is_some() || waited || unsent || newly {
                save(ctx, &stage.id, tally).await?;
            }
            return Ok(None);
        }
        Status::Refused(why) => return Ok(Some(why.into())),
        _ if !live => {
            return Ok(Some(
                "the lead finished before the confirmation passed".into(),
            ));
        }
        Status::WaitingForPeers => return Ok(None),
        Status::Ready => {
            confirm.prepare_delivery(lead, beneath, &findings);
            // The bound starts again once the instructions reach the lead.
            tally.lead_wait = None;
            tally.confirm_sent = Some(archon_core::now());
            save(ctx, &stage.id, tally).await?;
        }
        // Delivered once the fix wait closed: the sweep only checks the bound.
        Status::Waiting if tally.fix_wait.is_none() => {
            return start_legacy_bound(ctx, stage, tally).await.map(|()| None);
        }
        Status::Waiting => {}
    }
    deliver_confirmation(ctx, stage, lead, tally).await
}

/// Send the confirmation instructions, again after a restart or a lost
/// acknowledgement; the refusal, if the lead cannot receive them.
async fn deliver_confirmation(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    tally: &mut Tally,
) -> Result<Option<String>, ArchonError> {
    assert!(tally.fix_wait.is_some(), "the instructions are still owed");
    assert!(tally.stopped.is_none(), "a stopped review sends nothing");
    // Kept before any send: Aether keeps no receipt, so an earlier send may have arrived.
    let first_sent = match tally.confirm_sent {
        Some(sent) => sent,
        None => {
            let sent = archon_core::now();
            tally.confirm_sent = Some(sent);
            save(ctx, &stage.id, tally).await?;
            sent
        }
    };
    let unacknowledged = archon_core::now().signed_duration_since(first_sent);
    if unacknowledged >= chrono::Duration::minutes(REVIEW_CAP_WAIT_MINUTES) {
        return Ok(Some(format!(
            "the lead could not receive the confirmation instructions: no send was \
             acknowledged within {REVIEW_CAP_WAIT_MINUTES} minutes of the first"
        )));
    }
    let confirm = tally
        .confirm
        .as_ref()
        .expect("a confirmation owes its note");
    if let Some(why) = confirm.tell(ctx, stage, lead).await? {
        return Ok(Some(format!(
            "the lead could not receive the confirmation instructions: {why}"
        )));
    }
    tally.lead_wait_head = Some(confirm.head.clone());
    tally.fix_wait = None;
    tally.confirm_sent = None;
    tally.lead_wait = Some(archon_core::now());
    save(ctx, &stage.id, tally).await?;
    Ok(None)
}

/// Start the bound on a confirmation delivered by a tally saved before it existed.
async fn start_legacy_bound(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &mut Tally,
) -> Result<(), ArchonError> {
    assert!(tally.confirm.is_some(), "only a confirmation is awaited");
    assert!(tally.fix_wait.is_none(), "the instructions were delivered");
    if tally.lead_wait.is_some() {
        return Ok(());
    }
    tally.lead_wait = Some(archon_core::now());
    save(ctx, &stage.id, tally).await
}

async fn stop(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &mut Tally,
    reason: String,
) -> Result<Capped, ArchonError> {
    assert!(StageOutcome::ends_run(&reason));
    assert!(tally.stopped.is_none());
    tally.fix_wait = None;
    tally.lead_wait = None;
    tally.lead_wait_head = None;
    tally.confirm_sent = None;
    tally.failing_since = None;
    tally.stopped = Some(reason.clone());
    save(ctx, &stage.id, tally).await?;
    Ok(Capped {
        stage: stage.id.clone(),
        reason,
    })
}

/// [`capped_reason`] with the blockers the last round reported.
fn latest_capped_reason(stage: &StageRun, tally: &Tally, why: Option<&str>) -> String {
    let last = tally
        .fails
        .last()
        .expect("a capped review has a failed head");
    let records = Rounds::new(stage, &tally.reports, tally.prior_findings.clone(), 1);
    let reported = records.reported_blockers(&last.head);
    capped_reason(stage, &tally.fails, &reported, why)
}

fn capped_reason(
    stage: &StageRun,
    fails: &[Fail],
    findings: &[(&str, &str)],
    refusal: Option<&str>,
) -> String {
    let identified: Vec<String> = findings
        .iter()
        .map(|(id, text)| format!("{text} [{id}]"))
        .collect();
    let latest: Vec<&str> = identified.iter().map(String::as_str).collect();
    let mut open = Open::of(fails);
    if !latest.is_empty()
        && open
            .latest
            .iter()
            .all(|line| identified.iter().any(|id| id.starts_with(line)))
    {
        open.latest = latest;
    }
    let mut reason = escalation(stage, rounds_of(fails), &open);
    if let Some(why) = refusal {
        reason.push_str(&format!(" The final confirmation did not pass: {why}."));
    }
    assert!(StageOutcome::ends_run(&reason), "a capped review escalates");
    reason
}

/// Tell `lead` the blockers open once `reviewer`'s verdict was read. The note
/// is saved before it is sent, so a replay of this settle resends that note
/// under its key even when verdicts read since changed the open list.
async fn tell_findings(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, reviewer): (&AetherAgentId, &AetherAgentId),
    tally: &mut Tally,
) -> Result<Option<String>, ArchonError> {
    assert_ne!(lead, reviewer, "a lead does not review itself");
    assert!(
        tally.reports.iter().any(|r| r.agent == reviewer.as_str()),
        "only a reviewer whose verdict was read is told"
    );
    if stage.only_reviews == Some(true) {
        return Ok(None);
    }
    let owed = match tally.findings_notes.get(reviewer.as_str()) {
        Some(owed) => owed.clone(),
        None => {
            let owed = match findings_note(ctx, stage, tally).await? {
                Ok(owed) => owed,
                Err(refusal) => return Ok(Some(refusal)),
            };
            tally
                .findings_notes
                .insert(reviewer.to_string(), owed.clone());
            save(ctx, &stage.id, tally).await?;
            owed
        }
    };
    let Some(note) = owed else {
        return Ok(None);
    };
    // Keyed by the reviewer too: a later review that leaves the same blockers
    // open sends the same list, which Aether would otherwise drop as a replay.
    let purpose = format!("review-findings:{reviewer}");
    tell_note(ctx, stage, lead, &purpose, &note).await
}

/// The note on the blockers the last round left open, `None` when none are,
/// or the refusal to write their handoff. Follow-ups alone owe no further
/// review, so they are never listed: a note would read as an order to.
async fn findings_note(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &Tally,
) -> Result<Result<Option<String>, String>, ArchonError> {
    assert!(!tally.reports.is_empty(), "a note follows a read verdict");
    let mut open = match super::note_blockers(ctx, stage, &tally.reports).await? {
        Ok(open) => open,
        Err(why) => return Ok(Err(why)),
    };
    // Listed by ID, as a resumed lead's handoff lists them.
    open.sort_by(|a, b| a.id.cmp(&b.id));
    let (workspace, comparison) = {
        let store = ctx.store.lock().await;
        let workspace = store.run(&stage.run)?.workspace;
        let comparison = if matches!(
            record::reviewer_order(&store, stage)?,
            ReviewerOrder::Initial { .. }
        ) {
            record::review_history(&store, stage, &tally.reports)?
                .comparison_head()
                .map(|head| format!(" Use `{head}` as the first head for paired evidence."))
                .unwrap_or_default()
        } else {
            String::new()
        };
        (workspace, comparison)
    };
    let findings: Vec<(&str, &str)> = open
        .iter()
        .map(|b| (b.id.as_str(), b.description.as_str()))
        .collect();
    if findings.is_empty() {
        return Ok(Ok(None));
    }
    let list = match handoff::findings(&workspace, &findings) {
        Ok(list) => list,
        Err(error) => return Ok(Err(error.to_string())),
    };
    Ok(Ok(Some(format!(
        "These blocking findings are open. For the next review, give the reviewer this list or its file path. Ask the reviewer to return each ID it confirms fixed in `resolved_findings` (the ID string, or an object with that `id` and an optional `status` of `\"resolved\"`, `\"withdrawn\"` or `\"open\"`), to list each finding still open again in `findings` with its `id` and a `citation` or `evidence` (an ID in both lists stays open), and to review the new delta. Give it the request verbatim and each finding's cited text, and mark each finding you dispute with the quote that refutes it: the reviewer upholds it with a citation or withdraws it (`\"status\": \"withdrawn\"`). Non-blocking findings are follow-ups for your result and need no further review.{comparison}\n\n{list}"
    ))))
}

async fn tell_note(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    purpose: &str,
    note: &str,
) -> Result<Option<String>, ArchonError> {
    let key = format!("archon:{purpose}:{}:{}", stage.id, handoff::digest(note));
    tell(ctx, lead, note, &key).await
}

pub(super) async fn tell(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    note: &str,
    key: &str,
) -> Result<Option<String>, ArchonError> {
    assert!(!note.is_empty());
    assert!(!key.is_empty());
    match ctx.backend.send_note(lead, note, key).await {
        Ok(()) => Ok(None),
        Err(error) if crate::executor::resume::unanswered(&error) || error.is_store() => Err(error),
        Err(refusal) => Ok(Some(refusal.to_string())),
    }
}

/// Only a fail that lists a blocking finding is a round; the gate still
/// refuses any fail left unanswered.
fn blocks(verdict: &Verdict) -> bool {
    !verdict.pass && verdict.blocking.is_some_and(|n| n > 0)
}

/// Whether no earlier attempt of `stage` ran on `lead`.
async fn lead_is_fresh(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
) -> Result<bool, ArchonError> {
    let runs = ctx.store.lock().await.stage_runs(&stage.run)?;
    assert!(
        runs.iter().any(|s| s.id == stage.id),
        "the run lists its stage"
    );
    let reused = runs.iter().any(|s| {
        s.id != stage.id && s.stage_id == stage.stage_id && s.aether_agent.as_ref() == Some(lead)
    });
    Ok(!reused)
}

/// The direct children of `lead` that completed a task, in the order Aether lists them.
fn settled_children<'a>(beneath: &'a [Descendant], lead: &AetherAgentId) -> Vec<&'a Descendant> {
    confirm::reviewers(lead, beneath)
        .filter(|d| d.state == DescendantState::Completed)
        .filter(|d| d.task.is_some())
        .collect()
}

/// Sort `fails` into the order Aether lists `lead`'s children, which is the
/// order it created them, so a fail read late never passes for the latest round.
fn in_creation_order(fails: &mut [Fail], beneath: &[Descendant], lead: &AetherAgentId) {
    let listed: Vec<&str> = beneath
        .iter()
        .filter(|d| d.parent == *lead)
        .map(|d| d.agent.as_str())
        .collect();
    let place = |fail: &Fail| listed.iter().position(|a| *a == fail.agent);
    if fails.iter().any(|f| place(f).is_none()) {
        // Aether forgot a child counted before: the order read stands.
        tracing::warn!(%lead, "a counted reviewer is no longer listed; rounds keep their read order");
        return;
    }
    fails.sort_by_key(|f| place(f));
    assert!(
        fails.windows(2).all(|w| w[0].agent != w[1].agent),
        "each reviewer counts once"
    );
}

fn reports_in_creation_order(reports: &mut [Report], beneath: &[Descendant]) {
    let index: std::collections::BTreeMap<&str, usize> = beneath
        .iter()
        .enumerate()
        .map(|(i, child)| (child.agent.as_str(), i))
        .collect();
    if reports.iter().all(|r| index.contains_key(r.agent.as_str())) {
        reports.sort_by_key(|r| index[r.agent.as_str()]);
    }
}

/// The finding IDs `tally` records for `stage`, its lead's descendants `beneath`.
async fn recorded_in(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &Tally,
    beneath: &[Descendant],
) -> Result<RecordedIds, ArchonError> {
    let store = ctx.store.lock().await;
    let reports = (tally.reports.as_slice(), tally.prior_findings.as_slice());
    RecordedIds::in_tally(&store, stage, reports, beneath)
}

/// `child`'s interpreted verdict or the reason its result was unreadable.
async fn verdict_of(
    ctx: &DaemonContext,
    child: &Descendant,
    recorded: &RecordedIds,
    open: impl Future<Output = Result<BTreeSet<String>, ArchonError>>,
) -> Result<Result<Option<Verdict>, String>, ArchonError> {
    let outcome = match result_of(ctx, child).await? {
        Ok(outcome) => outcome,
        Err(why) => {
            tracing::debug!(agent = %child.agent, %why, "a reviewer's result is unreadable");
            return Ok(Err(why));
        }
    };
    let read = super::read_settling(outcome, (&child.agent, recorded), open).await?;
    Ok(Ok(read.ok()))
}

async fn backfill_reports(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
    tally: &mut Tally,
) -> Result<bool, ArchonError> {
    let original = tally.reports.len();
    let recorded = recorded_in(ctx, stage, tally, beneath).await?;
    for fail in &tally.fails {
        if tally.reports.iter().any(|r| r.agent == fail.agent) {
            continue;
        }
        let child = beneath.iter().find(|d| d.agent.as_str() == fail.agent);
        if child.is_some_and(|d| !is_reviewer(&d.role)) {
            continue;
        }
        let report = match child {
            Some(child) if child.state == DescendantState::Completed && child.task.is_some() => {
                // Read for its fail alone, which no settled blocker changes.
                let unsettled = std::future::ready(Ok(BTreeSet::new()));
                match verdict_of(ctx, child, &recorded, unsettled).await? {
                    Ok(Some(verdict))
                        if blocks(&verdict) && same_commit(&verdict.head, &fail.head) =>
                    {
                        let seen = super::seen_when_settled(ctx, child, beneath).await?;
                        Report::new(child, &verdict, seen)
                    }
                    _ => fail.report(Some(child)),
                }
            }
            _ => fail.report(child),
        };
        assert_eq!(report.agent, fail.agent);
        assert_eq!(report.pass, Some(false));
        tally.reports.push(report);
    }
    let recovered = tally.reports.len() != original;
    if recovered && original == 0 {
        tally.prior_findings = record::prior_findings(&*ctx.store.lock().await, stage)?;
    }
    Ok(recovered)
}

/// A failing verdict one reviewer returned in a stage attempt.
#[derive(Debug, Serialize, Deserialize)]
struct Fail {
    agent: String,
    head: String,
    /// Its blocking findings, one line each; tallies written before they were
    /// described kept the titles alone.
    #[serde(alias = "titles")]
    findings: Vec<String>,
}

impl Fail {
    fn report(&self, child: Option<&Descendant>) -> Report {
        assert!(!self.agent.is_empty() && !self.head.is_empty());
        assert!(!self.findings.is_empty());
        Report {
            version: None,
            agent: self.agent.clone(),
            model: child.map_or_else(|| "unknown".into(), |d| d.model.to_string()),
            pass: Some(false),
            head: Some(self.head.clone()),
            base: None,
            finding_count: Some(self.findings.len()),
            findings: self
                .findings
                .iter()
                .map(|text| ReviewFinding {
                    description: text.clone(),
                    blocking: true,
                    id: None,
                    path: None,
                    category: None,
                    cited: false,
                })
                .collect(),
            resolved_findings: Vec::new(),
            withdrawn_findings: Vec::new(),
            open_findings: None,
            seen: None,
        }
    }
}

/// The failing verdicts of one stage attempt, and every child read for one.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Tally {
    fails: Vec<Fail>,
    /// Tallies written before children were rescanned kept fails alone.
    #[serde(default)]
    read: Vec<String>,
    /// Reads without a fail head, distinguishing no fail from an unreadable result.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    uncounted: BTreeMap<String, UncountedRead>,
    /// For an attempt that resumed its lead, the children the lead held then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) earlier: Option<Vec<String>>,
    /// Each fail read that names nothing blocking, as (agent, head): it adds
    /// no round, but stands for coverage once Aether no longer lists its agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    other_fails: Vec<(String, String)>,
    /// Whether this tally kept every read fail's head from its start; one an
    /// earlier archond began lacks it and reads `false`.
    #[serde(default)]
    every_fail_kept: bool,
    /// For a tally an earlier archond began, the children read under today's
    /// verdict words; any other child it read is read again once its attempt admits it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reread: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reports: Vec<Report>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_findings: Vec<Finding>,
    /// Per reviewer whose verdict was read, the findings note its settle owed
    /// the lead, `None` for none: a replay resends exactly that note.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    findings_notes: BTreeMap<String, Option<String>>,
    /// Reviewers read whose findings note no send has been taken for yet.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    untold: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fix_wait: Option<FixWait>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirm: Option<Confirmation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stopped: Option<String>,
    /// When archond began waiting on the lead after the cap: for its fixes,
    /// then again for its confirmation reviewer. Cleared by a pass or a stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lead_wait: Option<archon_core::Timestamp>,
    /// The branch head the wait on the lead last saw; a new one restarts `lead_wait`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lead_wait_head: Option<String>,
    /// When archond first sent the confirmation instructions, kept until a send
    /// is acknowledged: none acknowledged within the bound ends the stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirm_sent: Option<archon_core::Timestamp>,
    /// The confirmation reviewer passed: the capped review waits for nothing more.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    confirmed: bool,
    /// Since when every count of the capped review has failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failing_since: Option<archon_core::Timestamp>,
    /// Children events named while `earlier` was unknown: this attempt's.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    named: BTreeSet<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FixWait {
    reviewers: BTreeSet<String>,
    delivered: Option<String>,
    /// Missing-trailer notes delivered, which numbers the next one's key.
    #[serde(default)]
    sent: u32,
}

impl FixWait {
    fn new(reviewers: BTreeSet<String>) -> Self {
        Self {
            reviewers,
            delivered: None,
            sent: 0,
        }
    }
}

impl Tally {
    fn has_read(&self, agent: &AetherAgentId) -> bool {
        let agent = agent.as_str();
        self.read.iter().any(|a| a == agent) || self.fails.iter().any(|f| f.agent == agent)
    }

    fn was_unreadable(&self, agent: &AetherAgentId) -> bool {
        matches!(
            self.uncounted.get(agent.as_str()),
            Some(UncountedRead::Unreadable(_))
        )
    }

    /// Whether an earlier archond read `agent`, which may have failed in a word
    /// it did not know, kept no fail of it, and it was not read again yet.
    fn owes_reread(&self, agent: &AetherAgentId) -> bool {
        let agent = agent.as_str();
        !self.every_fail_kept
            && self.read.iter().any(|a| a == agent)
            && !self.reread.iter().any(|a| a == agent)
            && !self.fails.iter().any(|f| f.agent == agent)
            && !self.other_fails.iter().any(|(a, _)| a == agent)
    }

    /// Record a blocking fail as a round, any other fail by its head, or why no fail was read.
    fn record(&mut self, agent: &AetherAgentId, result: Result<Option<Verdict>, String>) {
        let name = agent.to_string();
        assert!(!name.is_empty(), "a read child names its agent");
        assert!(
            !self.fails.iter().any(|f| f.agent == name),
            "a counted round is never read again"
        );
        if self.read.contains(&name) {
            assert!(
                !self.every_fail_kept || self.was_unreadable(agent),
                "an interpreted result is recorded once"
            );
        } else {
            self.read.push(name.clone());
        }
        if !self.every_fail_kept {
            self.reread.push(name.clone());
        }
        let uncounted = match result {
            Ok(Some(verdict)) if !verdict.pass => {
                self.uncounted.remove(&name);
                self.record_fail(name, verdict);
                return;
            }
            Ok(Some(verdict)) => match verdict.open_findings {
                Some(ids) if !ids.is_empty() => UncountedRead::Open {
                    head: verdict.head,
                    base: verdict.base,
                    ids,
                },
                _ => UncountedRead::NoFail,
            },
            Ok(None) => UncountedRead::NoFail,
            Err(why) => UncountedRead::Unreadable(why),
        };
        self.uncounted.insert(name, uncounted);
    }

    fn record_fail(&mut self, name: String, verdict: Verdict) {
        assert!(!verdict.pass && !name.is_empty());
        assert!(!verdict.head.is_empty(), "a read fail names its head");
        if !blocks(&verdict) {
            self.other_fails.push((name, verdict.head));
            return;
        }
        assert!(
            !verdict.blocking_findings.is_empty(),
            "a counted round names its blocking findings"
        );
        self.fails.push(Fail {
            agent: name,
            head: verdict.head,
            findings: verdict.blocking_findings,
        });
    }

    /// This attempt's tally as a warm resume of it goes on: what it read stays read and
    /// its fails stand, while its waits start over. `None` when it never knew its earlier children.
    fn going_on(self, fresh: bool) -> Option<Tally> {
        // Children a wake in place set aside stay set aside; a fresh lead holds no other.
        let earlier = match self.earlier {
            Some(earlier) => earlier,
            None if fresh => Vec::new(),
            None => return None,
        };
        assert!(
            self.fails.iter().all(|f| !earlier.contains(&f.agent)),
            "an earlier attempt's child adds no round to this one"
        );
        Some(Tally {
            fails: self.fails,
            read: self.read,
            uncounted: self.uncounted,
            earlier: Some(earlier),
            other_fails: self.other_fails,
            every_fail_kept: self.every_fail_kept,
            reread: self.reread,
            reports: self.reports,
            prior_findings: self.prior_findings,
            findings_notes: self.findings_notes,
            untold: self.untold,
            ..Tally::default()
        })
    }

    /// Whether child `agent` belongs to this attempt. A lead resumed before
    /// its children were recorded counts only the reviewers events name.
    fn attempt_holds(
        &self,
        agent: &AetherAgentId,
        fresh: bool,
        reviewer: Option<&AetherAgentId>,
    ) -> bool {
        match (fresh, &self.earlier) {
            (true, _) => true,
            (false, Some(earlier)) => !earlier.iter().any(|a| a == agent.as_str()),
            // Known limit: an earlier-read reviewer no event names again is never read again;
            // its fail adds no round here, and the ship-time coverage check still refuses it.
            (false, None) => reviewer == Some(agent) || self.named.contains(agent.as_str()),
        }
    }
}

async fn load(ctx: &DaemonContext, stage: &StageRunId) -> Result<Tally, ArchonError> {
    load_from(&*ctx.store.lock().await, stage)
}

/// What one stage attempt read that reviews.
pub(super) struct ReviewersRead {
    /// A child of the reviewer role returned a verdict.
    pub reported: bool,
    /// Agents with a fail or unreadable outcome outside a reviewer's report.
    unreported: BTreeSet<String>,
}

impl ReviewersRead {
    /// Whether a fail or unreadable result stands as a review. A listed worker's
    /// check belongs to that worker's own task.
    pub(super) fn fail_stands(&self, beneath: &[Descendant]) -> bool {
        assert!(
            self.unreported.iter().all(|agent| !agent.is_empty()),
            "an unreported child names its agent"
        );
        let worker = |agent: &String| {
            beneath
                .iter()
                .filter(|d| d.agent.as_str() == agent)
                .any(|d| !is_reviewer(&d.role))
        };
        self.unreported.iter().any(|agent| !worker(agent))
    }
}

/// What the attempt of `stage` read that reviews, as its tally in the store
/// kept it. A worker read for no fail is in neither part.
pub(super) fn reviewers_read(
    store: &archon_queue::Store,
    stage: &StageRunId,
) -> Result<ReviewersRead, ArchonError> {
    let tally = load_from(store, stage)?;
    assert!(
        tally.reports.iter().all(|report| !report.agent.is_empty()),
        "a report names its reviewer"
    );
    let reported = |agent: &String| tally.reports.iter().any(|report| &report.agent == agent);
    let failed = tally.fails.iter().map(|fail| &fail.agent);
    let unknown = tally
        .read
        .iter()
        .filter(|agent| !matches!(tally.uncounted.get(*agent), Some(UncountedRead::NoFail)));
    let unreported: BTreeSet<String> = failed
        .chain(tally.other_fails.iter().map(|(agent, _)| agent))
        .chain(unknown)
        .filter(|agent| !reported(agent))
        .cloned()
        .collect();
    assert!(
        unreported.iter().all(|agent| !agent.is_empty()),
        "an unreported child names its agent"
    );
    Ok(ReviewersRead {
        reported: !tally.reports.is_empty(),
        unreported,
    })
}

/// The reviewers `stage`'s tally read and the rounds they failed.
pub(super) fn read_so_far(
    store: &archon_queue::Store,
    stage: &StageRunId,
) -> Result<(BTreeSet<String>, usize), ArchonError> {
    let tally = load_from(store, stage)?;
    let read: BTreeSet<String> = tally.reports.iter().map(|r| r.agent.clone()).collect();
    assert!(read.len() <= tally.reports.len());
    Ok((read, rounds_of(&tally.fails)))
}

pub(super) fn load_from(
    store: &archon_queue::Store,
    stage: &StageRunId,
) -> Result<Tally, ArchonError> {
    let key = review_tally_key(stage);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(Tally {
            every_fail_kept: true,
            ..Tally::default()
        });
    };
    serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("kv {key} = {raw:?}: {e}")))
}

async fn save(ctx: &DaemonContext, stage: &StageRunId, tally: &Tally) -> Result<(), ArchonError> {
    let raw = serde_json::to_string(tally)?;
    ctx.store
        .lock()
        .await
        .kv_set(&review_tally_key(stage), &raw)
}

/// Whether two commit ids, each possibly abbreviated, can name one commit.
pub(super) fn same_commit(a: &str, b: &str) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn rounds_of(fails: &[Fail]) -> usize {
    let mut heads: Vec<&str> = Vec::new();
    for fail in fails {
        if !heads.iter().any(|head| same_commit(head, &fail.head)) {
            heads.push(&fail.head);
        }
    }
    heads.len()
}

/// The blocking findings an escalation reports: the last round's, which are
/// open, and those only earlier rounds listed, which its reviewers verified.
#[derive(Debug, PartialEq, Eq)]
struct Open<'a> {
    /// The head the last round's reviewers failed.
    head: &'a str,
    latest: Vec<&'a str>,
    earlier: Vec<&'a str>,
    /// The reviewers whose results hold every finding in full.
    reviewers: Vec<&'a str>,
}

impl<'a> Open<'a> {
    fn of(fails: &'a [Fail]) -> Self {
        let Some(last) = fails.last() else {
            return Self {
                head: "",
                latest: Vec::new(),
                earlier: Vec::new(),
                reviewers: Vec::new(),
            };
        };
        let (latest_fails, earlier_fails): (Vec<&Fail>, Vec<&Fail>) =
            fails.iter().partition(|f| same_commit(&f.head, &last.head));
        let latest = distinct(latest_fails.iter().flat_map(|f| &f.findings), &[]);
        let earlier = distinct(earlier_fails.iter().flat_map(|f| &f.findings), &latest);
        let reviewers = fails.iter().map(|f| f.agent.as_str()).collect();
        assert!(
            !latest_fails.is_empty(),
            "the last fail is in the latest round"
        );
        assert!(
            earlier.iter().all(|e| !latest.contains(e)),
            "each finding listed once"
        );
        Self {
            head: &last.head,
            latest,
            earlier,
            reviewers,
        }
    }
}

/// The lines of `findings` in order, each once and none of `skip`.
fn distinct<'a>(findings: impl Iterator<Item = &'a String>, skip: &[&str]) -> Vec<&'a str> {
    let mut seen: Vec<&str> = Vec::new();
    for line in findings {
        if !seen.contains(&line.as_str()) && !skip.contains(&line.as_str()) {
            seen.push(line);
        }
    }
    seen
}

/// The failure a capped stage settles with: its rounds and the open blocking findings.
fn escalation(stage: &StageRun, rounds: usize, open: &Open) -> String {
    assert!(rounds >= REVIEW_ROUND_CAP, "only a capped review escalates");
    assert!(
        !open.reviewers.is_empty(),
        "a capped review had failing reviewers"
    );
    let latest = match open.latest.as_slice() {
        [] => "The last round's reviewers described no blocking finding.".to_owned(),
        lines => format!(
            "Open blocking findings, from the last round: {}.",
            listed(lines, MAX_LISTED)
        ),
    };
    let room = MAX_LISTED.saturating_sub(open.latest.len());
    let earlier = match open.earlier.as_slice() {
        [] => String::new(),
        lines => format!(
            " Earlier rounds also listed, for the last round's reviewers to verify: {}.",
            listed(lines, room)
        ),
    };
    assert!(!open.head.is_empty(), "the last round failed a head");
    // The choices lead, so a clipped summary of the failure still holds them.
    format!(
        "{} the review of stage `{}` (attempt {}) failed {rounds} rounds, the last at head \
         `{}`, each a commit a reviewer failed with a blocking finding, so Archon stopped it instead of another round. You \
         decide: continue with `retry_item` (not `fresh`) and a `brief_append` that names \
         this head and the open findings, so its new lead fixes them and delta-reviews only \
         the commits after this head, since earlier reviews still count, adding only the \
         whole-change reads they lack; accept this head with `retry_item` and a `brief_append` that moves the \
         open findings to follow-ups, whose new lead has the head read whole again by as many \
         reviewers as the review level needs; or stop by leaving the item failed. {latest}{earlier} The \
         reviewers' results ({}) hold every finding in full.",
        StageOutcome::ESCALATE_PREFIX,
        stage.stage_id,
        stage.attempt,
        open.head,
        open.reviewers.join(", ")
    )
}

/// Up to `room` of `lines` joined, saying how many more there are.
fn listed(lines: &[&str], room: usize) -> String {
    assert!(!lines.is_empty(), "only findings are listed");
    let shown = lines
        .iter()
        .take(room)
        .copied()
        .collect::<Vec<_>>()
        .join("; ");
    match lines.len().saturating_sub(room) {
        0 => shown,
        more if shown.is_empty() => format!("{more} more"),
        more => format!("{shown}; and {more} more"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fail(head: &str, findings: &[&str]) -> Fail {
        Fail {
            agent: format!("agt_{head}_{}", findings.len()),
            head: head.into(),
            findings: findings.iter().map(|t| (*t).to_owned()).collect(),
        }
    }
    /// A run woken in place set an infra-failed run's reviewer aside; when it then ends
    /// early, its warm resume keeps that reviewer set aside, so it is never read twice.
    #[test]
    fn a_warm_resume_keeps_the_children_a_wake_in_place_set_aside() {
        let woken = Tally {
            fails: vec![fail("aaaaaaa1", &["a"])],
            read: vec!["agt_aaaaaaa1_1".into()],
            earlier: Some(vec!["agt_old".into()]),
            ..Tally::default()
        };
        let going_on = woken.going_on(true).expect("a woken run knew its children");
        assert_eq!(going_on.earlier, Some(vec!["agt_old".to_owned()]));
        assert_eq!(going_on.fails.len(), 1, "its fail stands");
        assert_eq!(going_on.read, vec!["agt_aaaaaaa1_1".to_owned()]);

        let spawned = Tally::default()
            .going_on(true)
            .expect("a fresh lead's tally");
        assert_eq!(
            spawned.earlier,
            Some(Vec::new()),
            "a fresh lead holds no other"
        );
        assert!(
            Tally::default().going_on(false).is_none(),
            "an unknown past stays unknown"
        );
    }

    #[test]
    fn parallel_reviewers_of_one_head_are_one_round() {
        let fails = [
            fail("aaaaaaa1", &["a"]),
            fail("aaaaaaa1", &["b"]),
            fail("bbbbbbb2", &["c"]),
        ];
        assert_eq!(rounds_of(&fails), 2);
    }

    /// A round is a fix round: a fail with a blocking finding. Advisory points a reviewer
    /// gave an advisory severity without marking them do not open one; a real blocker does.
    #[test]
    fn only_a_blocking_fail_opens_a_round() {
        let read = |findings: serde_json::Value| {
            let data =
                serde_json::json!({"verdict": "fail", "head": "aaaaaaa1", "findings": findings});
            Verdict::read(Some(&data)).unwrap()
        };
        let nits = read(serde_json::json!([
            {"title": "rename x", "severity": "minor"},
            {"title": "wording", "severity": "Nit"},
            {"title": "docs", "blocking": false, "severity": "high"},
        ]));
        assert_eq!(nits.blocking, Some(0));
        assert!(!blocks(&nits), "advisory points are follow-ups");
        for real in [
            serde_json::json!([{"title": "data loss on retry"}]),
            serde_json::json!([{"title": "race", "severity": "minor", "blocking": true}]),
            serde_json::json!([{"title": "crash", "severity": "high"}]),
        ] {
            let real = read(real);
            assert_eq!(real.blocking, Some(1), "{real:?}");
            assert!(blocks(&real), "a real blocker still opens a round");
        }
        let fails = [
            fail("aaaaaaa1", &["race"]),
            fail("aaaaaaa1", &["race"]),
            fail("bbbbbbb2", &["race"]),
        ];
        assert_eq!(
            rounds_of(&fails),
            2,
            "one round per failed revision, not per reviewer"
        );
    }

    #[test]
    fn an_abbreviated_head_is_the_same_round_as_the_full_one() {
        let fails = [fail("aaaaaaa", &[]), fail("aaaaaaa1234567", &[])];
        assert_eq!(rounds_of(&fails), 1);
    }

    #[test]
    fn the_last_round_is_open_and_earlier_rounds_are_listed_apart_once() {
        let fails = [
            fail("aaaaaaa1", &["old", "kept"]),
            fail("bbbbbbb2", &["x", "y", "kept"]),
            fail("bbbbbbb2", &["x", "z"]),
        ];
        let open = Open::of(&fails);
        assert_eq!(open.latest, ["x", "y", "kept", "z"]);
        assert_eq!(open.earlier, ["old"]);
        assert_eq!(open.reviewers.len(), 3);
    }

    #[test]
    fn every_finding_is_listed_up_to_the_limit_and_the_rest_counted() {
        let many: Vec<String> = (0..MAX_LISTED + 2).map(|n| format!("f{n}")).collect();
        let lines: Vec<&str> = many.iter().map(String::as_str).collect();
        let text = listed(&lines, MAX_LISTED);
        assert!(text.contains("f0; f1") && text.contains(&format!("f{}", MAX_LISTED - 1)));
        assert!(text.ends_with("; and 2 more"), "{text}");
        assert_eq!(
            listed(&lines[..6], MAX_LISTED).matches("; ").count(),
            5,
            "six listed"
        );
        assert_eq!(listed(&lines[..2], 0), "2 more");
    }

    #[test]
    fn a_legacy_tally_reads_each_earlier_read_child_again_once_whenever_it_is_admitted() {
        let id = |s: &str| AetherAgentId::parse(s).unwrap();
        let (old, other, new) = (id("agt_old"), id("agt_other"), id("agt_new"));
        let legacy = r#"{"fails":[],"read":["agt_old","agt_other"]}"#;
        let mut tally: Tally = serde_json::from_str(legacy).unwrap();
        assert!(tally.owes_reread(&old) && tally.owes_reread(&other));
        // A resumed lead admits only the reviewer an event names: `old` waits its turn.
        tally.record(&new, Ok(None));
        assert!(
            !tally.owes_reread(&new),
            "a child read after the upgrade is read once"
        );
        assert!(tally.owes_reread(&old) && tally.owes_reread(&other));
        let blocking = Verdict {
            pass: false,
            head: "aaaaaaa1".into(),
            base: None,
            scope_known: true,
            findings: Some(1),
            blocking: Some(1),
            blocking_findings: vec!["drops the tail".into()],
            listed_findings: Vec::new(),
            resolved_findings: Vec::new(),
            withdrawn_findings: Vec::new(),
            open_findings: Some(Vec::new()),
        };
        tally.record(&old, Ok(Some(blocking)));
        assert_eq!(rounds_of(&tally.fails), 1, "the reread fail is a round");
        assert!(!tally.owes_reread(&old), "read again once");
        assert!(tally.owes_reread(&other), "still owed until admitted");
        assert_eq!(
            tally.read,
            ["agt_old", "agt_other", "agt_new"],
            "each listed once"
        );
        let fresh = Tally {
            every_fail_kept: true,
            read: vec!["agt_old".into()],
            ..Tally::default()
        };
        assert!(
            !fresh.owes_reread(&old),
            "a tally that kept every fail owes none"
        );
    }

    #[test]
    fn a_stored_tally_lists_each_fail_where_the_outcome_store_reads_it() {
        // Aether names an agent `agt_` and a ULID; a tally holds those names.
        let agent = |n: u8| format!("agt_01JB00000000000000000000{n:02}");
        let failed = Fail {
            agent: agent(1),
            ..fail("aaaaaaa1", &["a"])
        };
        let tally = Tally {
            fails: vec![failed],
            read: vec![agent(1), agent(2), agent(3)],
            uncounted: BTreeMap::from([(agent(3), UncountedRead::NoFail)]),
            named: BTreeSet::from([agent(3)]),
            earlier: Some(vec![agent(9)]),
            other_fails: vec![(agent(2), "bbbbbbb1".into())],
            every_fail_kept: true,
            reread: vec![agent(2)],
            findings_notes: BTreeMap::from([
                (agent(1), Some("- a: open".into())),
                (agent(2), None),
            ]),
            lead_wait: Some(archon_core::now()),
            lead_wait_head: Some("c".repeat(40)),
            confirm_sent: Some(archon_core::now()),
            confirmed: true,
            failing_since: Some(archon_core::now()),
            untold: BTreeSet::from([agent(1)]),
            fix_wait: Some(FixWait {
                reviewers: BTreeSet::from([agent(1)]),
                delivered: None,
                sent: 1,
            }),
            ..Tally::default()
        };
        let stored = serde_json::to_string(&tally).unwrap();
        let fields = [
            "uncounted",
            "named",
            "findings_notes",
            "lead_wait",
            "lead_wait_head",
            "confirm_sent",
            "confirmed",
            "failing_since",
            "sent",
            "untold",
        ];
        for field in fields {
            assert!(stored.contains(field), "{field}: {stored}");
        }
        let read: archon_core::run::TalliedFails = serde_json::from_str(&stored).unwrap();
        assert_eq!(read.reviewers(), 2, "{stored}");
        let none = serde_json::to_string(&Tally::default()).unwrap();
        let read: archon_core::run::TalliedFails = serde_json::from_str(&none).unwrap();
        assert_eq!(read.reviewers(), 0, "a tally lists no pass: {none}");
    }

    #[test]
    fn a_fail_no_reviewer_reported_stands_unless_a_listed_worker_made_it() {
        let id = |s: &str| AetherAgentId::parse(s).unwrap();
        let listed = |agent: &str, role: &str| Descendant {
            agent: id(agent),
            parent: id("agt_lead"),
            model: "a/review".parse().unwrap(),
            role: role.into(),
            effort: None,
            state: DescendantState::Completed,
            task: None,
            deadline: None,
            cost_budget_usd: None,
        };
        let failed = ReviewersRead {
            reported: false,
            unreported: BTreeSet::from(["agt_w".into()]),
        };
        let as_worker = [listed("agt_w", "Worker"), listed("agt_r", "reviewer")];
        assert!(!failed.fail_stands(&as_worker), "a worker's own check");
        let as_reviewer = [listed("agt_w", "Reviewer")];
        assert!(failed.fail_stands(&as_reviewer), "a reviewer's fail");
        assert!(failed.fail_stands(&[]), "Aether forgot who made it");
        let two = ReviewersRead {
            reported: false,
            unreported: BTreeSet::from(["agt_w".into(), "agt_gone".into()]),
        };
        assert!(two.fail_stands(&as_worker), "one fail stands for itself");
        let none = ReviewersRead {
            reported: false,
            unreported: BTreeSet::new(),
        };
        assert!(!none.fail_stands(&[]), "no fail, no review");
    }

    #[test]
    fn a_tally_written_with_titles_still_reads() {
        let old = r#"{"fails":[{"agent":"agt_01JB0000000000000000000001","head":"aaaaaaa1","titles":["t"]}],"told":true}"#;
        let tally: Tally = serde_json::from_str(old).unwrap();
        assert_eq!(tally.fails[0].findings, ["t"]);
        let read: archon_core::run::TalliedFails = serde_json::from_str(old).unwrap();
        assert_eq!(read.reviewers(), 1, "the outcome store reads it too");
    }
}
