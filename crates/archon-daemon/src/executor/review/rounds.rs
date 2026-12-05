//! Review round tracking for persistent reviewers: at most 3 rounds and 2
//! reviewers per stage attempt, optional escalation from reviewer 1 to one
//! second reviewer, one restate request per unreadable verdict, and incomplete
//! delivery instead of failing committed work on review caps.

use std::collections::{BTreeMap, BTreeSet};

use archon_core::aether_ids::AetherAgentId;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{StageOutcome, StageRun, review_tally_key};
use archon_pipeline::contract::REVIEW_ROUND_CAP;
use archon_pipeline::review::{EscalationRequest, Verdict};
use archon_pipeline::spec::MAX_REVIEWERS_PER_ATTEMPT;
use serde::{Deserialize, Serialize};

use super::handoff;
use super::record::{self, Finding, RecordedIds, Report};
use super::result_of;
use crate::context::DaemonContext;
pub(super) use archon_core::run::UncountedRead;

/// Record the children `lead` holds as `stage` resumes it: they are earlier
/// attempts', and every later one is this attempt's.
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
    let going_on = {
        let store = ctx.store.lock().await;
        same_attempt_tally(&store, stage, lead)?
    };
    if let Some(going_on) = going_on {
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

fn same_attempt_tally(
    store: &archon_queue::Store,
    stage: &StageRun,
    lead: &AetherAgentId,
) -> Result<Option<Tally>, ArchonError> {
    assert!(!stage.state.is_terminal(), "a resume starts a live run");
    let runs = store.stage_runs(&stage.run)?;
    let before = runs
        .iter()
        .filter(|s| {
            (s.stage_id.as_str(), s.attempt, s.fan_index)
                == (stage.stage_id.as_str(), stage.attempt, stage.fan_index)
                && s.id != stage.id
                && s.aether_agent.as_ref() == Some(lead)
                && s.state.is_terminal()
        })
        .max_by(|a, b| (a.started_at, &a.id).cmp(&(b.started_at, &b.id)));
    let Some(before) = before.filter(|before| before.ended_early()) else {
        return Ok(None);
    };
    let fresh = !runs.iter().any(|s| {
        s.stage_id == stage.stage_id
            && s.attempt != stage.attempt
            && s.aether_agent.as_ref() == Some(lead)
    });
    Ok(load_from(store, &before.id)?.going_on(fresh))
}

/// Count settled children of `lead`'s stage attempt, notify findings/escalation/round cap,
/// and never kill the stage on review caps.
pub(in crate::executor) async fn reviewer_settled(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
) -> Result<(), ArchonError> {
    let stage = ctx.store.lock().await.stage_run_by_agent(lead)?;
    let Some(stage) = stage.filter(|s| !s.state.is_terminal()) else {
        return Ok(());
    };
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    count(ctx, &stage, lead, Trigger::Child(reviewer)).await
}

/// Sync settled reviewer verdicts from a sweep pass.
pub(in crate::executor) async fn recount(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<(), ArchonError> {
    let Some(lead) = &stage.aether_agent else {
        return Ok(());
    };
    count(ctx, stage, lead, Trigger::Sweep).await
}

/// Sync settled reviewer verdicts just before stage completion verifies the review.
pub(super) async fn sync_at_completion(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<(), ArchonError> {
    let Some(lead) = &stage.aether_agent else {
        return Ok(());
    };
    count(ctx, stage, lead, Trigger::Finished).await
}

/// Record a live round submission from a persistent reviewer (via `submit_verdict`
/// or a verdict message to its lead). Enforces the 1-restate rule and 2-reviewer cap.
pub(super) async fn record_live_submission(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, child, beneath): (&AetherAgentId, &Descendant, &[Descendant]),
    outcome: StageOutcome,
) -> Result<Result<Verdict, String>, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    assert_ne!(lead, &child.agent);
    let _hold = ctx.coordination.review_rounds.hold(&stage.id).await;
    let mut tally = load(ctx, &stage.id).await?;
    let recorded = recorded_in(ctx, stage, &tally, beneath).await?;
    let reports = Some(tally.reports.as_slice());
    let open = super::open_before_reviewer(ctx, (stage, beneath), &child.agent, reports);
    let parsed = super::read_settling(outcome, (&child.agent, &recorded), open).await?;
    let verdict = match parsed {
        Ok(verdict) => verdict,
        Err(why) => {
            let reply = handle_unreadable(ctx, stage, lead, &child.agent, &why, &mut tally).await?;
            return Ok(Err(reply));
        }
    };
    if let Some(refusal) = check_escalation(&mut tally, &child.agent, &verdict) {
        save(ctx, &stage.id, &tally).await?;
        return Ok(Err(refusal));
    }
    tally.restate_requested.remove(child.agent.as_str());
    tally.admit(&child.agent);
    if tally.reports.is_empty() {
        tally.prior_findings = record::prior_findings(&*ctx.store.lock().await, stage)?;
    }
    let seen = super::own_children(lead, beneath).len().max(1);
    let report = Report::new(child, &verdict, seen);
    tally.push_report(report);
    tally.record_round(&child.agent, &verdict);
    if let Some(req) = &verdict.escalate {
        tally.record_escalation(&child.agent, req.clone());
    }
    save(ctx, &stage.id, &tally).await?;
    notify_after_round(ctx, stage, lead, &child.agent, &verdict, &mut tally).await?;
    Ok(Ok(verdict))
}

/// Record one restate attempt for `reviewer`; on a second unreadable verdict,
/// mark the stage ready for `REVIEW: incomplete` delivery instead of asking again.
pub(super) async fn restate_once_or_exhaust(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    why: &str,
) -> Result<RestateAction, ArchonError> {
    assert_ne!(lead, reviewer);
    let _hold = ctx.coordination.review_rounds.hold(&stage.id).await;
    let mut tally = load(ctx, &stage.id).await?;
    let count = tally.restate_requested.entry(reviewer.to_string()).or_insert(0);
    if *count == 0 {
        *count = 1;
        save(ctx, &stage.id, &tally).await?;
        return Ok(RestateAction::RequestOnce);
    }
    if tally.unreadable_final.is_none() {
        tally.unreadable_final = Some(why.to_owned());
        save(ctx, &stage.id, &tally).await?;
        let note = format!(
            "Reviewer {reviewer} returned an unreadable verdict after one restate request \
             ({why}). Do not spawn another reviewer; commit your work and complete the task so \
             Archon delivers with `REVIEW: incomplete`."
        );
        let _ = tell_note(ctx, stage, lead, &format!("review-unreadable:{reviewer}"), &note).await?;
    }
    Ok(RestateAction::Exhausted)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RestateAction {
    RequestOnce,
    Exhausted,
}

async fn handle_unreadable(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    why: &str,
    tally: &mut Tally,
) -> Result<String, ArchonError> {
    let count = tally.restate_requested.entry(reviewer.to_string()).or_insert(0);
    if *count == 0 {
        *count = 1;
        save(ctx, &stage.id, tally).await?;
        return Ok(format!(
            "Unreadable verdict ({why}). Restate your verdict once in valid JSON: \
             {{\"verdict\": \"pass\"|\"fail\", \"head\": \"<commit>\", \"base\": \"<commit>\", \
             \"findings\": [...]}}."
        ));
    }
    tally.unreadable_final = Some(why.to_owned());
    save(ctx, &stage.id, tally).await?;
    let note = format!(
        "Reviewer {reviewer} returned an unreadable verdict after one restate request ({why}). \
         Commit your work and complete the task; Archon will deliver with `REVIEW: incomplete`."
    );
    let _ = tell_note(ctx, stage, lead, &format!("review-unreadable:{reviewer}"), &note).await?;
    Ok(format!(
        "Unreadable verdict after one restate request ({why}); restate limit reached, \
         committed work will be delivered as `REVIEW: incomplete`."
    ))
}

/// Refuse an escalation request that would exceed the hard cap of 2 reviewers.
fn check_escalation(
    tally: &mut Tally,
    reviewer: &AetherAgentId,
    verdict: &Verdict,
) -> Option<String> {
    verdict.escalate.as_ref()?;
    let already_requested_by_same = tally.escalations.iter().any(|e| e.by == reviewer.as_str());
    if already_requested_by_same {
        return None;
    }
    let known = tally.distinct_reviewer_count(reviewer.as_str());
    let exceeds = known >= MAX_REVIEWERS_PER_ATTEMPT || !tally.escalations.is_empty();
    if exceeds {
        tally.reviewer_cap_hit = true;
        return Some(format!(
            "reviewer cap reached (max {MAX_REVIEWERS_PER_ATTEMPT} reviewers per stage attempt): \
             third reviewer request refused"
        ));
    }
    None
}

async fn notify_after_round(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    verdict: &Verdict,
    tally: &mut Tally,
) -> Result<(), ArchonError> {
    if stage.only_reviews == Some(true) {
        return Ok(());
    }
    if let Some(req) = &verdict.escalate {
        let note = format!(
            "Reviewer {reviewer} requested ONE additional reviewer (model `{}`, focus: {}, \
             reason: {}). Start that second reviewer with {reviewer}'s findings, address both \
             lists, and let each reviewer verify its own findings (hard cap: \
             {MAX_REVIEWERS_PER_ATTEMPT} reviewers total).",
            req.model, req.focus, req.reason
        );
        let _ = tell_note(ctx, stage, lead, &format!("review-escalate:{reviewer}"), &note).await?;
    }
    if !verdict.pass && blocks(verdict) {
        let _ = tell_findings(ctx, stage, (lead, reviewer), tally).await?;
    }
    if rounds_of(&tally.fails) >= REVIEW_ROUND_CAP && !tally.round_cap_notified {
        tally.round_cap_notified = true;
        save(ctx, &stage.id, tally).await?;
        let open = open_blocker_lines(tally);
        let note = format!(
            "Review round cap ({REVIEW_ROUND_CAP} rounds) reached with {} open blocking \
             finding(s). Commit your work and complete the task with your ship record; Archon \
             will deliver with `REVIEW: incomplete`.",
            open.len()
        );
        let _ = tell_note(ctx, stage, lead, "review-round-cap", &note).await?;
    }
    Ok(())
}

/// Whether `stage` should deliver committed work with `REVIEW: incomplete`,
/// returning `(reason, open_blocking_findings)` when a cap or restate limit was hit.
pub(super) async fn incomplete_delivery(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<Option<(String, Vec<String>)>, ArchonError> {
    let tally = load(ctx, &stage.id).await?;
    let open = open_blocker_lines(&tally);
    if rounds_of(&tally.fails) >= REVIEW_ROUND_CAP {
        return Ok(Some((format!("round cap ({REVIEW_ROUND_CAP} rounds)"), open)));
    }
    if tally.unreadable_final.is_some() {
        return Ok(Some(("unreadable verdict after restate".into(), open)));
    }
    if tally.reviewer_cap_hit {
        return Ok(Some((
            format!("reviewer cap (max {MAX_REVIEWERS_PER_ATTEMPT} reviewers)"),
            open,
        )));
    }
    Ok(None)
}

/// Whether Reviewer 1 requested escalation to a second reviewer in this attempt.
pub(super) fn escalation_owed(
    store: &archon_queue::Store,
    stage: &StageRunId,
) -> Result<bool, ArchonError> {
    Ok(!load_from(store, stage)?.escalations.is_empty())
}

/// How many distinct reviewers have been admitted in `stage`'s attempt (excluding waiting ones).
pub(super) fn admitted_count(
    store: &archon_queue::Store,
    stage: &StageRunId,
) -> Result<usize, ArchonError> {
    Ok(load_from(store, stage)?.admitted_reviewers.len())
}

/// Record `agent` as admitted for `stage` (idempotent); returns total admitted count.
pub(super) fn record_admitted(
    store: &mut archon_queue::Store,
    stage: &StageRunId,
    agent: &AetherAgentId,
) -> Result<usize, ArchonError> {
    let mut tally = load_from(store, stage)?;
    tally.admit(agent);
    let count = tally.admitted_reviewers.len();
    store.kv_set(&review_tally_key(stage), &serde_json::to_string(&tally)?)?;
    Ok(count)
}

/// Record that a 3rd reviewer request was refused by the 2-reviewer cap.
pub(super) fn mark_reviewer_cap_hit(
    store: &mut archon_queue::Store,
    stage: &StageRunId,
) -> Result<(), ArchonError> {
    let mut tally = load_from(store, stage)?;
    if !tally.reviewer_cap_hit {
        tally.reviewer_cap_hit = true;
        store.kv_set(&review_tally_key(stage), &serde_json::to_string(&tally)?)?;
    }
    Ok(())
}

/// If persistent reviewer `agent` passed a delta (`verdict.base.is_some()`) after
/// already reading the whole change in an earlier round of this attempt and
/// resolving all of its own prior blocking findings, promote `verdict.base` to
/// `None` so coverage credits the same agent's full read.
pub(super) async fn promote_persistent_base(
    ctx: &DaemonContext,
    stage: &StageRunId,
    agent: &str,
    verdict: &mut Verdict,
) -> Result<(), ArchonError> {
    if !verdict.pass || verdict.base.is_none() {
        return Ok(());
    }
    let tally = load(ctx, stage).await?;
    if let Some(base) = persistent_whole_base(&tally, agent, verdict) {
        verdict.base = base;
    }
    Ok(())
}

/// If persistent reviewer `agent` passed a delta (`verdict.base.is_some()`) after
/// already reading from an earlier base in this attempt and resolving all of its
/// own prior blocking findings, return that earlier base (`Some(None)` for whole
/// change, or `Some(Some(base))` for an explicit fork point) so coverage credits
/// the same agent's full read.
pub(super) fn persistent_whole_base(
    tally: &Tally,
    agent: &str,
    verdict: &Verdict,
) -> Option<Option<String>> {
    if !verdict.pass {
        return None;
    }
    let delta_base = verdict.base.as_deref()?;
    let earlier: Vec<&Report> = tally
        .reports
        .iter()
        .filter(|r| r.agent == agent && r.head.as_deref() != Some(verdict.head.as_str()))
        .collect();
    if earlier.is_empty() {
        return None;
    }
    // Walk backward from verdict.base through earlier rounds by this same reviewer
    // so there is no unreviewed gap and an explicit Round 1 fork-point base works.
    let mut cur = delta_base;
    let mut initial_base: Option<Option<String>> = None;
    for _ in 0..earlier.len() {
        let Some(prev) = earlier
            .iter()
            .rev()
            .find(|r| r.scope_known() && r.head.as_deref().is_some_and(|h| same_commit(h, cur)))
        else {
            break;
        };
        match prev.base.as_ref()? {
            None => {
                initial_base = Some(None);
                break;
            }
            Some(prev_base) => {
                initial_base = Some(Some(prev_base.clone()));
                cur = prev_base.as_str();
            }
        }
    }
    let initial_base = initial_base?;
    // Confirm none of this reviewer's earlier blocking findings remain unresolved.
    let mut resolved: BTreeSet<&str> = verdict
        .resolved_findings
        .iter()
        .map(String::as_str)
        .collect();
    for prev in &earlier {
        for id in &prev.resolved_findings {
            resolved.insert(id.as_str());
        }
    }
    let open_explicit: BTreeSet<&str> = verdict
        .open_findings
        .iter()
        .flatten()
        .map(String::as_str)
        .collect();
    for prev in &earlier {
        for (idx, f) in prev.findings.iter().enumerate() {
            if !f.blocking {
                continue;
            }
            let generated;
            let id = match f.id.as_deref() {
                Some(id) => id,
                None => {
                    generated = format!("{agent}:{}", idx + 1);
                    generated.as_str()
                }
            };
            if open_explicit.contains(id) {
                return None;
            }
            if !resolved.is_empty() && !resolved.contains(id) {
                return None;
            }
        }
    }
    Some(initial_base)
}

/// Current open blocking finding descriptions across all reviewers in `tally`.
pub(super) fn open_blocker_lines(tally: &Tally) -> Vec<String> {
    let mut resolved: BTreeSet<String> = BTreeSet::new();
    let mut latest_pass: BTreeMap<&str, bool> = BTreeMap::new();
    for report in &tally.reports {
        for id in &report.resolved_findings {
            resolved.insert(id.clone());
        }
        if let Some(pass) = report.pass {
            latest_pass.insert(report.agent.as_str(), pass);
        }
    }
    let passed_agents: BTreeSet<&str> = latest_pass
        .into_iter()
        .filter_map(|(agent, pass)| pass.then_some(agent))
        .collect();
    let mut open: Vec<String> = Vec::new();
    let mut seen_by_agent: BTreeMap<&str, usize> = BTreeMap::new();
    for report in &tally.reports {
        if report.pass != Some(false) || passed_agents.contains(report.agent.as_str()) {
            continue;
        }
        let next_seq = seen_by_agent.entry(report.agent.as_str()).or_insert(0);
        for f in &report.findings {
            if !f.blocking {
                continue;
            }
            let id = match &f.id {
                Some(id) => id.clone(),
                None => {
                    *next_seq += 1;
                    format!("{}:{next_seq}", report.agent)
                }
            };
            if !resolved.contains(&id) && !open.contains(&f.description) {
                open.push(f.description.clone());
            }
        }
    }
    if open.is_empty() {
        for fail in &tally.fails {
            if passed_agents.contains(fail.agent.as_str()) {
                continue;
            }
            for line in &fail.findings {
                if !open.contains(line) {
                    open.push(line.clone());
                }
            }
        }
    }
    open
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
}

async fn count(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    trigger: Trigger<'_>,
) -> Result<(), ArchonError> {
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
        return Ok(());
    }
    let fresh = lead_is_fresh(ctx, stage, lead).await?;
    let beneath = ctx.backend.descendants(lead).await?;
    let mut tally = load(ctx, &stage.id).await?;
    remember_named(ctx, stage, (fresh, trigger), &mut tally).await?;
    let mut changed = false;
    let mut latest_verdict: Option<(AetherAgentId, Verdict)> = None;
    for child in unread_children(&tally, &beneath, lead, (fresh, trigger)) {
        changed = true;
        if let Some(verdict) = read_child(ctx, stage, (child, &beneath), &mut tally).await?
            && child.role.eq_ignore_ascii_case(REVIEWER_ROLE)
        {
            latest_verdict = Some((child.agent.clone(), verdict));
        }
    }
    if changed {
        save(ctx, &stage.id, &tally).await?;
    }
    if !matches!(trigger, Trigger::Finished)
        && let Some((reviewer, verdict)) = latest_verdict
    {
        notify_after_round(ctx, stage, lead, &reviewer, &verdict, &mut tally).await?;
    }
    Ok(())
}

async fn remember_named(
    ctx: &DaemonContext,
    stage: &StageRun,
    (fresh, trigger): (bool, Trigger<'_>),
    tally: &mut Tally,
) -> Result<(), ArchonError> {
    let Some(reviewer) = trigger.reviewer() else {
        return Ok(());
    };
    if fresh || tally.earlier.is_some() || !tally.named.insert(reviewer.to_string()) {
        return Ok(());
    }
    save(ctx, &stage.id, tally).await
}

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

async fn read_child(
    ctx: &DaemonContext,
    stage: &StageRun,
    (child, beneath): (&Descendant, &[Descendant]),
    tally: &mut Tally,
) -> Result<Option<Verdict>, ArchonError> {
    assert_eq!(child.state, DescendantState::Completed);
    assert!(child.task.is_some(), "a settled child has a result");
    let recorded = recorded_in(ctx, stage, tally, beneath).await?;
    let reports = Some(tally.reports.as_slice());
    let open = super::open_before_reviewer(ctx, (stage, beneath), &child.agent, reports);
    let result = verdict_of(ctx, child, &recorded, open).await?;
    let mut parsed = None;
    if let Ok(Some(verdict)) = &result
        && child.role.eq_ignore_ascii_case(REVIEWER_ROLE)
    {
        let seen = super::seen_when_settled(ctx, child, beneath).await?;
        if tally.reports.is_empty() {
            tally.prior_findings = record::prior_findings(&*ctx.store.lock().await, stage)?;
        }
        tally.admit(&child.agent);
        tally.push_report(Report::new(child, verdict, seen));
        if let Some(req) = &verdict.escalate
            && check_escalation(tally, &child.agent, verdict).is_none()
        {
            tally.record_escalation(&child.agent, req.clone());
        }
        parsed = Some(verdict.clone());
    }
    tally.record(&child.agent, result);
    Ok(parsed)
}

async fn tell_findings(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, reviewer): (&AetherAgentId, &AetherAgentId),
    tally: &mut Tally,
) -> Result<Option<String>, ArchonError> {
    assert_ne!(lead, reviewer);
    if stage.only_reviews == Some(true) {
        return Ok(None);
    }
    let Some(note) = findings_note(ctx, stage, tally).await? else {
        return Ok(None);
    };
    let purpose = format!("review-findings:{reviewer}");
    tell_note(ctx, stage, lead, &purpose, &note).await
}

async fn findings_note(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &Tally,
) -> Result<Option<String>, ArchonError> {
    let mut findings: Vec<(String, String)> = Vec::new();
    let mut resolved: BTreeSet<String> = BTreeSet::new();
    for r in &tally.reports {
        for id in &r.resolved_findings {
            resolved.insert(id.clone());
        }
    }
    for r in &tally.reports {
        if r.pass != Some(false) {
            continue;
        }
        for (idx, f) in r.findings.iter().enumerate() {
            if !f.blocking {
                continue;
            }
            let id = format!("{}:{}", r.agent, idx + 1);
            if !resolved.contains(&id) && !findings.iter().any(|(known, _)| known == &id) {
                findings.push((id, f.description.clone()));
            }
        }
    }
    if findings.is_empty() {
        return Ok(None);
    }
    let workspace = ctx.store.lock().await.run(&stage.run)?.workspace;
    let refs: Vec<(&str, &str)> = findings
        .iter()
        .map(|(id, desc)| (id.as_str(), desc.as_str()))
        .collect();
    let list = match handoff::findings(&workspace, &refs) {
        Ok(list) => list,
        Err(error) => {
            tracing::warn!(stage = %stage.id, %error, "could not write findings handoff");
            return Ok(None);
        }
    };
    Ok(Some(format!(
        "These blocking findings are open across your reviewer(s). Fix the whole list in one \
         batch, commit, and send the fix commits (`base` and new `head`) to the same persistent \
         reviewer(s) via `send_message` to verify their own findings.\n\n{list}"
    )))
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

fn blocks(verdict: &Verdict) -> bool {
    !verdict.pass && verdict.blocking.is_some_and(|n| n > 0)
}

async fn lead_is_fresh(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
) -> Result<bool, ArchonError> {
    let runs = ctx.store.lock().await.stage_runs(&stage.run)?;
    let reused = runs.iter().any(|s| {
        s.id != stage.id && s.stage_id == stage.stage_id && s.aether_agent.as_ref() == Some(lead)
    });
    Ok(!reused)
}

fn settled_children<'a>(beneath: &'a [Descendant], lead: &AetherAgentId) -> Vec<&'a Descendant> {
    beneath
        .iter()
        .filter(|d| d.parent == *lead && d.state == DescendantState::Completed && d.task.is_some())
        .collect()
}

async fn recorded_in(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &Tally,
    beneath: &[Descendant],
) -> Result<RecordedIds, ArchonError> {
    let store = ctx.store.lock().await;
    let reports = (tally.reports.as_slice(), tally.prior_findings.as_slice());
    let mut recorded = RecordedIds::in_tally(&store, stage, reports, beneath)?;
    recorded.escalated_by = tally.escalations.iter().map(|e| e.by.clone()).collect();
    Ok(recorded)
}

async fn verdict_of(
    ctx: &DaemonContext,
    child: &Descendant,
    recorded: &RecordedIds,
    open: impl Future<Output = Result<BTreeSet<String>, ArchonError>>,
) -> Result<Result<Option<Verdict>, String>, ArchonError> {
    let outcome = match result_of(ctx, child).await? {
        Ok(outcome) => outcome,
        Err(why) => return Ok(Err(why)),
    };
    let read = super::read_settling(outcome, (&child.agent, recorded), open).await?;
    Ok(Ok(read.ok()))
}

/// The settled children a stage attempt read, and whether its tally kept each fail's head.
pub(super) struct Tallied {
    pub children: Vec<(String, Option<String>)>,
    pub uncounted: BTreeMap<String, UncountedRead>,
    pub reports: BTreeMap<String, Report>,
}

pub(super) fn open_verdict(read: &UncountedRead) -> Option<Verdict> {
    let UncountedRead::Open { head, base, ids } = read else {
        return None;
    };
    assert!(!head.is_empty() && !ids.is_empty());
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
        open_findings: Some(ids.clone()),
        escalate: None,
    })
}

pub(super) async fn attempt_children(
    ctx: &DaemonContext,
    stage: &StageRunId,
) -> Result<Tallied, ArchonError> {
    let tally = load(ctx, stage).await?;
    let mut children: Vec<(String, Option<String>)> =
        tally.read.into_iter().map(|agent| (agent, None)).collect();
    for (failed, head) in tally
        .fails
        .into_iter()
        .map(|f| (f.agent, f.head))
        .chain(tally.other_fails)
    {
        match children.iter_mut().find(|(agent, _)| *agent == failed) {
            Some(child) => child.1 = Some(head),
            None => children.push((failed, Some(head))),
        }
    }
    let mut reports = BTreeMap::new();
    for r in tally.reports {
        reports.insert(r.agent.clone(), r);
    }
    Ok(Tallied {
        children,
        uncounted: tally.uncounted,
        reports,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Fail {
    agent: String,
    head: String,
    #[serde(alias = "titles")]
    findings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct EscalationRecord {
    pub by: String,
    pub request: EscalationRequest,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Tally {
    fails: Vec<Fail>,
    #[serde(default)]
    read: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    uncounted: BTreeMap<String, UncountedRead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) earlier: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    other_fails: Vec<(String, String)>,
    #[serde(default)]
    every_fail_kept: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reread: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reports: Vec<Report>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_findings: Vec<Finding>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    named: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admitted_reviewers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub escalations: Vec<EscalationRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub restate_requested: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable_final: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reviewer_cap_hit: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub round_cap_notified: bool,
}

impl Tally {
    fn has_read(&self, agent: &AetherAgentId) -> bool {
        let agent = agent.as_str();
        self.read.iter().any(|a| a == agent)
    }

    fn was_unreadable(&self, agent: &AetherAgentId) -> bool {
        matches!(
            self.uncounted.get(agent.as_str()),
            Some(UncountedRead::Unreadable(_))
        )
    }

    fn owes_reread(&self, agent: &AetherAgentId) -> bool {
        let agent = agent.as_str();
        !self.every_fail_kept
            && self.read.iter().any(|a| a == agent)
            && !self.reread.iter().any(|a| a == agent)
            && !self.fails.iter().any(|f| f.agent == agent)
            && !self.other_fails.iter().any(|(a, _)| a == agent)
    }

    fn admit(&mut self, agent: &AetherAgentId) {
        let id = agent.to_string();
        if !self.admitted_reviewers.contains(&id) {
            self.admitted_reviewers.push(id);
        }
    }

    fn distinct_reviewer_count(&self, current: &str) -> usize {
        let mut set: BTreeSet<&str> = self.admitted_reviewers.iter().map(String::as_str).collect();
        for r in &self.reports {
            set.insert(r.agent.as_str());
        }
        set.insert(current);
        set.len()
    }

    fn push_report(&mut self, report: Report) {
        let duplicate = self.reports.iter().any(|existing| {
            existing.agent == report.agent
                && existing.head == report.head
                && existing.pass == report.pass
        });
        if !duplicate {
            self.reports.push(report);
        }
    }

    fn record_escalation(&mut self, by: &AetherAgentId, request: EscalationRequest) {
        let by = by.to_string();
        if !self.escalations.iter().any(|e| e.by == by) {
            self.escalations.push(EscalationRecord { by, request });
        }
    }

    fn record_round(&mut self, agent: &AetherAgentId, verdict: &Verdict) {
        let name = agent.to_string();
        if !verdict.pass {
            self.uncounted.remove(&name);
            self.record_fail(name, verdict.clone());
        } else {
            let uncounted = match &verdict.open_findings {
                Some(ids) if !ids.is_empty() => UncountedRead::Open {
                    head: verdict.head.clone(),
                    base: verdict.base.clone(),
                    ids: ids.clone(),
                },
                _ => UncountedRead::NoFail,
            };
            self.uncounted.insert(name, uncounted);
        }
    }

    fn record(&mut self, agent: &AetherAgentId, result: Result<Option<Verdict>, String>) {
        let name = agent.to_string();
        assert!(!name.is_empty(), "a read child names its agent");
        if !self.read.contains(&name) {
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
            if !self
                .other_fails
                .iter()
                .any(|(a, h)| a == &name && same_commit(h, &verdict.head))
            {
                self.other_fails.push((name, verdict.head));
            }
            return;
        }
        if self
            .fails
            .iter()
            .any(|f| f.agent == name && same_commit(&f.head, &verdict.head))
        {
            return;
        }
        self.fails.push(Fail {
            agent: name,
            head: verdict.head,
            findings: verdict.blocking_findings,
        });
    }

    fn going_on(self, fresh: bool) -> Option<Tally> {
        let earlier = match self.earlier {
            Some(earlier) => earlier,
            None if fresh => Vec::new(),
            None => return None,
        };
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
            admitted_reviewers: self.admitted_reviewers,
            escalations: self.escalations,
            restate_requested: self.restate_requested,
            unreadable_final: self.unreadable_final,
            reviewer_cap_hit: self.reviewer_cap_hit,
            round_cap_notified: self.round_cap_notified,
            ..Tally::default()
        })
    }

    fn attempt_holds(
        &self,
        agent: &AetherAgentId,
        fresh: bool,
        reviewer: Option<&AetherAgentId>,
    ) -> bool {
        match (fresh, &self.earlier) {
            (true, _) => true,
            (false, Some(earlier)) => !earlier.iter().any(|a| a == agent.as_str()),
            (false, None) => reviewer == Some(agent) || self.named.contains(agent.as_str()),
        }
    }
}

pub(super) struct ReviewersRead {
    pub reported: bool,
    unreported: BTreeSet<String>,
}

impl ReviewersRead {
    pub(super) fn fail_stands(&self, beneath: &[Descendant]) -> bool {
        let worker = |agent: &String| {
            beneath
                .iter()
                .filter(|d| d.agent.as_str() == agent)
                .any(|d| !d.role.eq_ignore_ascii_case(REVIEWER_ROLE))
        };
        self.unreported.iter().any(|agent| !worker(agent))
    }
}

pub(super) fn reviewers_read(
    store: &archon_queue::Store,
    stage: &StageRunId,
) -> Result<ReviewersRead, ArchonError> {
    let tally = load_from(store, stage)?;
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
    Ok(ReviewersRead {
        reported: !tally.reports.is_empty(),
        unreported,
    })
}

async fn load(ctx: &DaemonContext, stage: &StageRunId) -> Result<Tally, ArchonError> {
    load_from(&*ctx.store.lock().await, stage)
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

#[cfg(test)]
mod tests {
    use super::*;
    use archon_pipeline::review::ReviewFinding;

    #[test]
    fn persistent_reviewer_failing_three_heads_reaches_round_cap() {
        let mut tally = Tally::default();
        let r1 = AetherAgentId::parse("agt_r1").unwrap();
        for head in ["1111111", "2222222", "3333333"] {
            let verdict = Verdict {
                pass: false,
                head: head.into(),
                base: None,
                scope_known: true,
                findings: Some(1),
                blocking: Some(1),
                blocking_findings: vec![format!("bug at {head}")],
                listed_findings: vec![ReviewFinding {
                    description: format!("bug at {head}"),
                    blocking: true,
                    id: None,
                    path: None,
                    category: None,
                    cited: false,
                }],
                resolved_findings: Vec::new(),
                open_findings: Some(Vec::new()),
                escalate: None,
            };
            tally.record_round(&r1, &verdict);
        }
        assert_eq!(rounds_of(&tally.fails), 3);
        assert_eq!(open_blocker_lines(&tally).len(), 3);
    }

    #[test]
    fn third_reviewer_escalation_is_refused() {
        let mut tally = Tally::default();
        let r1 = AetherAgentId::parse("agt_r1").unwrap();
        let r2 = AetherAgentId::parse("agt_r2").unwrap();
        tally.admit(&r1);
        let req = EscalationRequest {
            model: "codex/gpt-6.2-astra".into(),
            focus: "auth".into(),
            reason: "risky".into(),
        };
        let verdict = Verdict {
            pass: false,
            head: "1111111".into(),
            base: None,
            scope_known: true,
            findings: Some(0),
            blocking: Some(0),
            blocking_findings: Vec::new(),
            listed_findings: Vec::new(),
            resolved_findings: Vec::new(),
            open_findings: Some(Vec::new()),
            escalate: Some(req.clone()),
        };
        assert!(check_escalation(&mut tally, &r1, &verdict).is_none());
        tally.record_escalation(&r1, req);
        tally.admit(&r2);
        let refused = check_escalation(&mut tally, &r2, &verdict).expect("3rd reviewer refused");
        assert!(refused.contains("reviewer cap"), "{refused}");
        assert!(tally.reviewer_cap_hit);
    }
}
