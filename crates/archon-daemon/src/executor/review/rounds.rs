//! Review round tracking for persistent reviewers: at most 3 rounds and 2
//! reviewers per stage attempt, optional escalation from reviewer 1 to one
//! second reviewer, one restate request per unreadable verdict, and incomplete
//! delivery instead of failing committed work on review caps.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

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
    count(ctx, &stage, lead, Trigger::Child(reviewer), None).await
}

/// Replay only the predecessor before reserving the candidate's admission.
pub(super) async fn recount_owner(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    children: &[Descendant],
) -> Result<(), ArchonError> {
    let _round = ctx.coordination.review_rounds.hold(&stage.id).await;
    let mut tally = load(ctx, &stage.id).await?;
    if !tally.has_read(&child.agent) || tally.was_unreadable(&child.agent) {
        if let Some(verdict) = read_child(ctx, stage, (child, children), &mut tally).await? {
            queue_round_notes(ctx, stage, &child.agent, &verdict, &mut tally).await?;
        }
        save(ctx, &stage.id, &tally).await?;
    }
    flush_notes(ctx, stage, &child.parent, &mut tally).await
}

/// Sync settled reviewer verdicts from a sweep pass.
pub(in crate::executor) async fn recount(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<(), ArchonError> {
    let Some(lead) = &stage.aether_agent else {
        return Ok(());
    };
    count(ctx, stage, lead, Trigger::Sweep, None).await
}

/// Sync settled reviewer verdicts just before stage completion verifies the review.
pub(super) async fn sync_at_completion(
    ctx: &DaemonContext,
    stage: &StageRun,
    children: Option<&[Descendant]>,
) -> Result<(), ArchonError> {
    let Some(lead) = &stage.aether_agent else {
        return Ok(());
    };
    count(ctx, stage, lead, Trigger::Finished, children).await
}

/// Record a live round submission from a persistent reviewer (via `submit_verdict`
/// or a verdict message to its lead). Enforces the 1-restate rule and 2-reviewer cap.
pub(super) async fn record_live_submission(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, child, beneath): (&AetherAgentId, &Descendant, &[Descendant]),
    outcome: StageOutcome,
    inbox: Option<(u64, Option<u64>)>,
) -> Result<Result<(), String>, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    assert_ne!(lead, &child.agent);
    let _hold = ctx.coordination.review_rounds.hold(&stage.id).await;
    let mut tally = load(ctx, &stage.id).await?;
    flush_notes(ctx, stage, lead, &mut tally).await?;
    if let Some(reply) = tally.submission_reply(&child.agent, inbox) {
        return Ok(reply);
    }
    let parsed = parse_submission(ctx, stage, child, beneath, &tally, outcome).await?;
    let verdict = match parsed {
        Ok(verdict) => verdict,
        Err(why) if why.starts_with(archon_pipeline::review::UNABLE_REFUSAL) => {
            drop(_hold);
            super::restate::tell_unable(ctx, stage, (lead, beneath), child, &why).await?;
            return Ok(Err(format!(
                "{why}. Infrastructure failure recorded. Complete your task with the same unable verdict."
            )));
        }
        Err(why) if record::disposition_refusal(&why) => {
            return Ok(Err(why));
        }
        Err(why) => {
            let reply = handle_unreadable(
                ctx,
                stage,
                lead,
                &child.agent,
                &why,
                &mut tally,
                inbox.map(|(seq, _)| seq),
            )
            .await?;
            return Ok(Err(reply));
        }
    };
    accept_live_verdict(ctx, stage, child, beneath, &mut tally, verdict, inbox).await
}

async fn accept_live_verdict(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    beneath: &[Descendant],
    tally: &mut Tally,
    verdict: Verdict,
    inbox: Option<(u64, Option<u64>)>,
) -> Result<Result<(), String>, ArchonError> {
    if tally.beyond_round_limit(&verdict.head) {
        return Ok(Err(format!(
            "Round cap ({REVIEW_ROUND_CAP} rounds) reached; finish with the ship record."
        )));
    }
    if tally.distinct_reviewer_count(child.agent.as_str()) > MAX_REVIEWERS_PER_ATTEMPT {
        tally.reviewer_cap_hit = true;
        save(ctx, &stage.id, tally).await?;
        return Ok(Err("reviewer cap reached: third reviewer refused".into()));
    }
    if inbox.is_some()
        && verdict.pass
        && child.state != DescendantState::Live
        && tally.terminal_objection(&child.agent)
    {
        return Ok(Err(
            "The terminal review superseded this earlier inbox approval.".into(),
        ));
    }
    if let Some(id) = unresolved_by(ctx, stage, tally, child.agent.as_str(), &verdict).await? {
        return Ok(Err(format!(
            "Verify your open finding {id} and include its disposition before passing."
        )));
    }
    let refused = check_escalation(ctx, stage, tally, child, &verdict).await?;
    journal_live_round(ctx, stage, child, beneath, tally, &verdict, inbox.is_some()).await?;
    if let Some(req) = &verdict.escalate
        && refused.is_none()
    {
        let existing = escalation_witnesses(ctx, &child.parent, beneath, tally, inbox).await?;
        tally.remember_escalation(
            child,
            existing,
            &verdict.head,
            req.clone(),
            inbox.and_then(|(_, at)| at),
            inbox.is_none(),
        );
    }
    if let Some((seq, _)) = inbox {
        tally.last_inbox = Some((seq, refused.clone()));
    }
    queue_round_notes(ctx, stage, &child.agent, &verdict, tally).await?;
    save(ctx, &stage.id, tally).await?;
    flush_notes(ctx, stage, &child.parent, tally).await?;
    Ok(refused.map_or(Ok(()), Err))
}

async fn journal_live_round(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    beneath: &[Descendant],
    tally: &mut Tally,
    verdict: &Verdict,
    from_inbox: bool,
) -> Result<(), ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(&child.parent));
    assert_ne!(child.agent, child.parent);
    tally.restate_requested.remove(child.agent.as_str());
    tally.admit(&child.agent);
    if tally.reports.is_empty() {
        tally.prior_findings = record::prior_findings(&*ctx.store.lock().await, stage)?;
    }
    let seen = super::own_children(&child.parent, beneath).len().max(1);
    let report = Report::new(child, verdict, seen);
    let terminal = if from_inbox
        && child.state != DescendantState::Live
        && tally.has_read(&child.agent)
        && !tally.was_unreadable(&child.agent)
    {
        tally
            .reports
            .iter()
            .rposition(|saved| saved.agent == report.agent)
    } else {
        None
    };
    tally.insert_report(stage, report, terminal);
    if terminal.is_some() {
        // A received inbox verdict predates the saved terminal read, even if the task disappeared.
        if !verdict.pass {
            tally.record_fail(child.agent.to_string(), verdict.clone());
        }
        return Ok(());
    }
    tally.record_round(&child.agent, verdict);
    if from_inbox
        && !verdict.pass
        && child.state == DescendantState::Completed
        && child.task.is_some()
    {
        // Re-read the later terminal result against this earlier, now-journaled objection.
        tally.read.retain(|agent| agent != child.agent.as_str());
    }
    Ok(())
}

async fn escalation_witnesses(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    beneath: &[Descendant],
    tally: &Tally,
    inbox: Option<(u64, Option<u64>)>,
) -> Result<Vec<String>, ArchonError> {
    Ok(match inbox {
        Some((_, Some(at))) => ctx.store.lock().await.children_created_before(lead, at)?,
        Some(_) => tally.admitted_reviewers.clone(),
        None => super::own_children(lead, beneath)
            .into_iter()
            .map(ToString::to_string)
            .collect(),
    })
}

async fn parse_submission(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    beneath: &[Descendant],
    tally: &Tally,
    outcome: StageOutcome,
) -> Result<Result<Verdict, String>, ArchonError> {
    let recorded = recorded_in(ctx, stage, tally, beneath).await?;
    if let StageOutcome::Completed {
        summary,
        structured: Some(data),
    } = &outcome
    {
        use archon_pipeline::review;
        let earlier = recorded.for_reviewer(child.agent.as_str());
        let rounds = recorded.rounds_before(child.agent.as_str());
        if review::pass_with_open_blockers(summary, data, (&earlier, &rounds)) {
            return Ok(Err(
                "Your verdict is pass and lists open blocking findings".into()
            ));
        }
        if let Some(why) = review::unread_resolutions(data) {
            return Ok(Err(why));
        }
    }
    let reports = Some(tally.reports.as_slice());
    let open = super::open_before_reviewer(ctx, (stage, beneath), &child.agent, reports);
    super::read_settling(outcome, (&child.agent, &recorded), open).await
}

/// A terminal reviewer cannot restate. Spend the remaining admission on recovery.
pub(super) async fn terminal_unreadable(
    ctx: &DaemonContext,
    stage: &StageRun,
    (lead, reviewer): (&AetherAgentId, &AetherAgentId),
    why: &str,
    tally: &mut Tally,
) -> Result<(), ArchonError> {
    assert_ne!(lead, reviewer);
    assert!(!why.is_empty());
    if matches!(tally.uncounted.get(reviewer.as_str()), Some(UncountedRead::Unreadable(old)) if old == why)
    {
        return flush_notes(ctx, stage, lead, tally).await;
    }
    tally.admit(reviewer);
    tally.record(reviewer, Err(why.to_owned()));
    let replaced = tally
        .replacement
        .as_ref()
        .is_some_and(|r| r.owner == reviewer.as_str());
    if !replaced && tally.unreadable_final.is_none() {
        let action = if tally.distinct_reviewer_count(reviewer.as_str()) < MAX_REVIEWERS_PER_ATTEMPT
        {
            "Delegate a replacement with the original findings and fix delta, and obtain its pass on the final head."
        } else {
            tally.reviewer_cap_hit = true;
            "The reviewer cap is reached. Submit committed work with an incomplete review and its open findings."
        };
        let note =
            format!("Reviewer {reviewer} ended with an unreadable verdict ({why}). {action}");
        tally
            .pending_notes
            .push((format!("terminal-review:{reviewer}"), note));
    }
    save(ctx, &stage.id, tally).await?;
    flush_notes(ctx, stage, lead, tally).await
}

async fn handle_unreadable(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    why: &str,
    tally: &mut Tally,
    inbox: Option<u64>,
) -> Result<String, ArchonError> {
    let count = tally
        .restate_requested
        .entry(reviewer.to_string())
        .or_insert(0);
    if *count == 0 {
        *count = 1;
        let reply = super::restate::restate_same_reviewer(reviewer, why);
        if let Some(seq) = inbox {
            tally.last_inbox = Some((seq, Some(reply.clone())));
        }
        save(ctx, &stage.id, tally).await?;
        return Ok(reply);
    }
    let reply = format!(
        "Unreadable verdict after one restate request ({why}); restate limit reached, \
         committed work will be delivered as `REVIEW: incomplete`."
    );
    if let Some(seq) = inbox {
        tally.last_inbox = Some((seq, Some(reply.clone())));
    }
    tally.unreadable_final = Some(why.to_owned());
    let note = format!(
        "Archon cannot count reviewer {reviewer}: unreadable verdict after one restate request ({why}). \
         Commit your work and complete the task; Archon will deliver with `REVIEW: incomplete`."
    );
    tally
        .pending_notes
        .push((format!("review-unreadable:{reviewer}"), note));
    save(ctx, &stage.id, tally).await?;
    flush_notes(ctx, stage, lead, tally).await?;
    Ok(reply)
}

/// Refuse an escalation request that would exceed the hard cap of 2 reviewers.
async fn check_escalation(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &mut Tally,
    child: &Descendant,
    verdict: &Verdict,
) -> Result<Option<String>, ArchonError> {
    let Some(request) = &verdict.escalate else {
        return Ok(None);
    };
    if tally.escalations.iter().any(|e| {
        e.by == child.agent.as_str()
            && &e.request == request
            && e.head
                .as_ref()
                .is_none_or(|head| same_commit(head, &verdict.head))
    }) {
        return Ok(None);
    }
    if tally.distinct_reviewer_count(child.agent.as_str()) >= MAX_REVIEWERS_PER_ATTEMPT
        || !tally.escalations.is_empty()
    {
        tally.reviewer_cap_hit = true;
        return Ok(Some("reviewer cap reached (max 2 reviewers per stage attempt): third reviewer request refused".into()));
    }
    let Ok(model) = request.model.parse::<archon_core::model::ModelRef>() else {
        return Ok(Some(
            "Escalation must name a model from the allowed list.".into(),
        ));
    };
    let store = ctx.store.lock().await;
    let policy = crate::executor::issuing_spawn(&store, &stage.id)?
        .and_then(|s| s.request.delegation_policy);
    let catalog = store.model_catalog();
    let model = catalog.canonical_alias(&model);
    let forbidden = policy.is_some_and(|p| {
        !p.exempt_models.is_empty()
            && !p
                .exempt_models
                .iter()
                .any(|m| catalog.canonical_alias(m) == model)
    });
    let weaker = catalog
        .tier_of(model)
        .zip(catalog.tier_of(&child.model))
        .is_some_and(|(requested, first)| requested < first);
    Ok((forbidden || weaker).then(|| format!("Escalation to {model} is unavailable. Request the same or a stronger model from the allowed list.")))
}

async fn queue_round_notes(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &AetherAgentId,
    verdict: &Verdict,
    tally: &mut Tally,
) -> Result<(), ArchonError> {
    if let Some(req) = &verdict.escalate
        && tally.escalations.iter().any(|e| {
            e.by == reviewer.as_str()
                && &e.request == req
                && e.head
                    .as_ref()
                    .is_none_or(|head| same_commit(head, &verdict.head))
        })
    {
        let note = format!(
            "Reviewer {reviewer} requested ONE additional reviewer (model `{}`, focus: {}, \
             reason: {}). Start that second reviewer with {reviewer}'s findings, address both \
             lists, and let each reviewer verify its own findings (hard cap: \
             {MAX_REVIEWERS_PER_ATTEMPT} reviewers total).",
            req.model, req.focus, req.reason
        );
        tally
            .pending_notes
            .push((format!("review-escalate:{reviewer}"), note));
    }
    if blocks(verdict)
        && stage.only_reviews != Some(true)
        && let Some(note) = findings_note(ctx, stage, tally).await?
    {
        tally
            .pending_notes
            .push((format!("review-findings:{reviewer}"), note));
    }
    if !verdict.pass && tally.round_count() >= REVIEW_ROUND_CAP && !tally.round_cap_notified {
        tally.round_cap_notified = true;
        let workspace = ctx.store.lock().await.run(&stage.run)?.workspace;
        let open = open_blockers(stage, tally, &workspace).await?;
        let note = format!(
            "Review round cap ({REVIEW_ROUND_CAP} rounds) reached with {} open blocking \
             finding(s). Commit your work and complete the task with your ship record; Archon \
             will deliver with `REVIEW: incomplete`.",
            open.len()
        );
        tally.pending_notes.push(("review-round-cap".into(), note));
    }
    Ok(())
}

/// Whether `stage` should deliver committed work with `REVIEW: incomplete`,
/// returning `(reason, open_blocking_findings)` when a cap or restate limit was hit.
pub(super) async fn incomplete_delivery(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<Option<(String, Vec<String>)>, ArchonError> {
    let strict = super::admission::reviewers_owed(ctx, stage).await == Some(2);
    let store = ctx.store.lock().await;
    let mut tally = load_from(&store, &stage.id)?;
    let legacy = record::issued_successor_contract(&store, stage)?;
    let legacy_full = legacy
        && tally
            .reports
            .iter()
            .map(|r| &r.agent)
            .collect::<BTreeSet<_>>()
            .len()
            >= MAX_REVIEWERS_PER_ATTEMPT;
    let reason = if tally.round_count() >= REVIEW_ROUND_CAP {
        format!("round cap ({REVIEW_ROUND_CAP} rounds)")
    } else if tally.unreadable_final.is_some() {
        "unreadable verdict after restate".to_owned()
    } else if tally.reviewer_cap_hit || legacy_full || (strict && tally.reviewer_slots_spent()) {
        format!("reviewer cap (max {MAX_REVIEWERS_PER_ATTEMPT} reviewers)")
    } else {
        return Ok(None);
    };
    // A lead issued an earlier contract still settles by the delivery rules it received.
    if record::reviewer_order(&store, stage)?
        != archon_pipeline::child_brief::ReviewerOrder::Persistent
        && !legacy
    {
        return Ok(None);
    }
    if tally.reports.is_empty() {
        tally.prior_findings = record::prior_findings(&store, stage)?;
    }
    let workspace = store.run(&stage.run)?.workspace;
    drop(store);
    let open = open_blockers(stage, &tally, &workspace)
        .await?
        .into_iter()
        .map(|f| format!("{}: {}", f.id, f.description))
        .collect();
    Ok(Some((reason, open)))
}

/// Whether Reviewer 1 requested escalation to a second reviewer in this attempt.
pub(super) fn escalation_owed(
    store: &archon_queue::Store,
    stage: &StageRunId,
) -> Result<bool, ArchonError> {
    Ok(!load_from(store, stage)?.escalations.is_empty())
}

/// How many distinct reviewers have been admitted in `stage`'s attempt (excluding waiting ones).
pub(super) fn additional_reviewer_exceeds_cap(
    store: &archon_queue::Store,
    stage: &StageRunId,
    agent: &AetherAgentId,
) -> Result<bool, ArchonError> {
    let tally = load_from(store, stage)?;
    Ok(tally.distinct_reviewer_count(agent.as_str()) > MAX_REVIEWERS_PER_ATTEMPT)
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

pub(super) fn record_ended(
    store: &mut archon_queue::Store,
    stage: &StageRunId,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    let mut tally = load_from(store, stage)?;
    if tally.admitted_reviewers.contains(&agent.to_string())
        && tally.ended_reviewers.insert(agent.to_string())
    {
        store.kv_set(&review_tally_key(stage), &serde_json::to_string(&tally)?)?;
    }
    Ok(())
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

/// A delta inherits the base of contiguous reads by this reviewer, once it
/// confirms its own open findings. Other reviewers cannot close them for it.
pub(super) async fn promote_persistent_base(
    ctx: &DaemonContext,
    stage: &StageRun,
    agent: &str,
    verdict: &mut Verdict,
) -> Result<(), ArchonError> {
    if !verdict.pass || verdict.base.is_none() {
        return Ok(());
    }
    let tally = load(ctx, &stage.id).await?;
    if unresolved_by(ctx, stage, &tally, agent, verdict)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let owner = tally
        .replacement
        .as_ref()
        .filter(|r| r.successor == agent && tally.escalations.is_empty())
        .map(|r| r.owner.as_str());
    let chain: Vec<_> = tally
        .reports
        .into_iter()
        .rev()
        .filter(|r| (r.agent == agent || Some(r.agent.as_str()) == owner) && r.scope_known())
        .filter_map(|r| Some((r.head?, r.base?)))
        .collect();
    if chain.is_empty() {
        return Ok(());
    }
    let workspace = ctx.store.lock().await.run(&stage.run)?.workspace;
    let head = verdict.head.clone();
    let base = verdict.base.clone();
    verdict.base =
        tokio::task::spawn_blocking(move || extend_scope(&workspace, (base, head), chain))
            .await
            .map_err(|error| ArchonError::io("review ancestry", std::io::Error::other(error)))??;
    Ok(())
}

fn extend_scope(
    workspace: &Path,
    (mut base, mut head): (Option<String>, String),
    chain: Vec<(String, Option<String>)>,
) -> Result<Option<String>, ArchonError> {
    assert!(!head.is_empty());
    assert!(!chain.is_empty());
    for (reviewed, prior_base) in chain {
        let Some(from) = &base else { break };
        if !same_commit(&reviewed, from) {
            continue;
        }
        if !strict_ancestor(workspace, from, &head)? {
            break;
        }
        if let Some(prior) = &prior_base
            && !strict_ancestor(workspace, prior, from)?
        {
            break;
        }
        head = reviewed;
        base = prior_base;
    }
    Ok(base)
}

fn strict_ancestor(workspace: &Path, before: &str, after: &str) -> Result<bool, ArchonError> {
    assert!(!before.is_empty());
    assert!(!after.is_empty());
    let Some(before) = crate::worktree::commit_id(workspace, before)? else {
        return Ok(false);
    };
    let Some(after) = crate::worktree::commit_id(workspace, after)? else {
        return Ok(false);
    };
    Ok(before != after && crate::worktree::is_ancestor(workspace, &before, &after)?)
}

/// The first blocker this reviewer still needs to verify on the proposed head.
pub(super) async fn unresolved_by(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &Tally,
    agent: &str,
    verdict: &Verdict,
) -> Result<Option<String>, ArchonError> {
    if !verdict.pass || tally.reports.is_empty() {
        return Ok(None);
    }
    let workspace = ctx.store.lock().await.run(&stage.run)?.workspace;
    let rounds = record::Rounds::new(stage, &tally.reports, tally.prior_findings.clone(), 1);
    let prefix = format!("{agent}:");
    Ok(rounds
        .open_at(&stage.id, &workspace, &verdict.head)
        .await?
        .into_iter()
        .find(|f| {
            (f.id.starts_with(&prefix)
                || tally
                    .replacement
                    .as_ref()
                    .is_some_and(|r| r.authorizes(agent, &f.id)))
                && !verdict.resolved_findings.contains(&f.id)
        })
        .map(|f| f.id))
}

/// Use the same finding IDs and dispositions in fix instructions and delivery.
async fn open_blockers(
    stage: &StageRun,
    tally: &Tally,
    workspace: &Path,
) -> Result<Vec<Finding>, ArchonError> {
    record::Rounds::new(stage, &tally.reports, tally.prior_findings.clone(), 1)
        .open_at(&stage.id, workspace, "HEAD")
        .await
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
    children: Option<&[Descendant]>,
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
    let fetched;
    let beneath = match children {
        Some(children) => children,
        None => {
            fetched = ctx.backend.descendants(lead).await?;
            &fetched
        }
    };
    let mut tally = load(ctx, &stage.id).await?;
    remember_named(ctx, stage, (fresh, trigger), &mut tally).await?;
    let mut changed = false;
    let mut verdicts = Vec::new();
    for child in unread_children(&tally, beneath, lead, (fresh, trigger)) {
        changed = true;
        if let Some(verdict) = read_child(ctx, stage, (child, beneath), &mut tally).await?
            && child.role.eq_ignore_ascii_case(REVIEWER_ROLE)
        {
            verdicts.push((child.agent.clone(), verdict));
        }
    }
    if !matches!(trigger, Trigger::Finished)
        && !tally.reports.is_empty()
        && !tally.migration_notified
        && record::issued_successor_contract(&*ctx.store.lock().await, stage)?
    {
        let note = "Your issued review order is being migrated. A successor may verify its predecessor’s findings. Use at most two reviewer sessions and three reviewed heads. Once those sessions are spent, submit committed shippable work with an incomplete review if no pass holds, including if the old order asked for final confirmation.";
        let sent = tell_note(ctx, stage, lead, "review-migration", note).await?;
        tally.migration_notified = sent.is_none();
        changed |= tally.migration_notified;
    }
    if !matches!(trigger, Trigger::Finished) {
        for (reviewer, verdict) in verdicts {
            queue_round_notes(ctx, stage, &reviewer, &verdict, &mut tally).await?;
        }
    }
    if changed {
        save(ctx, &stage.id, &tally).await?;
    }
    if !matches!(trigger, Trigger::Finished) {
        flush_notes(ctx, stage, lead, &mut tally).await?;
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
    if child.role.eq_ignore_ascii_case(REVIEWER_ROLE)
        && tally.awaiting_admission(&child.agent)
        && ctx
            .store
            .lock()
            .await
            .delegated_parent(&child.agent)?
            .as_ref()
            == Some(&child.parent)
    {
        // The creation event is durable. Its admission binds a successor before its final read.
        return Ok(None);
    }
    let outcome = match result_of(ctx, child).await? {
        Ok(outcome) => outcome,
        Err(why) => {
            tally.record(&child.agent, Err(why));
            return Ok(None);
        }
    };
    let recorded = recorded_in(ctx, stage, tally, beneath).await?;
    let Some(verdict) =
        read_completed(ctx, stage, (child, beneath), tally, &recorded, outcome).await?
    else {
        return Ok(None);
    };
    if !child.role.eq_ignore_ascii_case(REVIEWER_ROLE) {
        tally.record(&child.agent, Ok(Some(verdict)));
        return Ok(None);
    }
    if recorded.persistent && tally.beyond_round_limit(&verdict.head) {
        tally.record(&child.agent, Ok(None));
        return Ok(None);
    }
    let seen = super::seen_when_settled(ctx, child, beneath).await?;
    if tally.reports.is_empty() {
        tally.prior_findings = record::prior_findings(&*ctx.store.lock().await, stage)?;
    }
    tally.admit(&child.agent);
    tally.insert_report(stage, Report::new(child, &verdict, seen), None);
    if let Some(req) = &verdict.escalate
        && check_escalation(ctx, stage, tally, child, &verdict)
            .await?
            .is_none()
    {
        tally.record_escalation(child, (beneath, seen), &verdict.head, req.clone());
    }
    tally.record(&child.agent, Ok(Some(verdict.clone())));
    Ok(Some(verdict))
}

async fn read_completed(
    ctx: &DaemonContext,
    stage: &StageRun,
    (child, beneath): (&Descendant, &[Descendant]),
    tally: &mut Tally,
    recorded: &RecordedIds,
    outcome: StageOutcome,
) -> Result<Option<Verdict>, ArchonError> {
    assert!(child.task.is_some());
    assert_ne!(child.agent, child.parent);
    let open =
        super::open_before_reviewer(ctx, (stage, beneath), &child.agent, Some(&tally.reports));
    let why = match super::read_settling(outcome.clone(), (&child.agent, recorded), open).await? {
        Ok(verdict) => return Ok(Some(verdict)),
        Err(why) => why,
    };
    if record::disposition_refusal(&why) {
        if let Some(failure) = independent_failure(&outcome, &child.agent, recorded) {
            return Ok(Some(failure));
        }
        tally.record(&child.agent, Err(why));
        return Ok(None);
    }
    let saved = tally
        .reports
        .iter()
        .any(|report| report.agent == child.agent.as_str());
    if recorded.persistent
        && child.role.eq_ignore_ascii_case(REVIEWER_ROLE)
        && (!why.starts_with(archon_pipeline::review::UNABLE_REFUSAL) || saved)
        && !(saved && super::restate::empty_completion(&outcome))
    {
        terminal_unreadable(ctx, stage, (&child.parent, &child.agent), &why, tally).await?;
    } else {
        tally.record(&child.agent, Ok(None));
    }
    Ok(None)
}

fn independent_failure(
    outcome: &StageOutcome,
    agent: &AetherAgentId,
    recorded: &RecordedIds,
) -> Option<Verdict> {
    let mut verdict = super::parsed_verdict(outcome, agent, recorded, &BTreeSet::new()).ok()?;
    if verdict.pass {
        return None;
    }
    let own =
        |id: &String| record::check_owner(agent.as_str(), id, |_| recorded.persistent).is_ok();
    verdict.resolved_findings.retain(own);
    if let Some(open) = &mut verdict.open_findings {
        open.retain(own);
    }
    verdict
        .listed_findings
        .retain(|finding| finding.id.as_ref().is_none_or(own));
    verdict.findings = Some(verdict.listed_findings.len());
    verdict.blocking_findings = verdict
        .listed_findings
        .iter()
        .filter(|finding| finding.blocking)
        .map(|finding| finding.description.clone())
        .collect();
    verdict.blocking = Some(verdict.blocking_findings.len());
    (!verdict.blocking_findings.is_empty()).then_some(verdict)
}

async fn flush_notes(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    tally: &mut Tally,
) -> Result<(), ArchonError> {
    if tally.pending_notes.is_empty() {
        return Ok(());
    }
    for (purpose, note) in &tally.pending_notes {
        if let Some(reason) = tell_note(ctx, stage, lead, purpose, note).await? {
            tracing::warn!(%lead, %purpose, %reason, "review note refused by recipient");
        }
    }
    tally.pending_notes.clear();
    save(ctx, &stage.id, tally).await
}

async fn findings_note(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &Tally,
) -> Result<Option<String>, ArchonError> {
    let store = ctx.store.lock().await;
    let legacy = record::issued_successor_contract(&store, stage)?;
    let workspace = store.run(&stage.run)?.workspace;
    drop(store);
    let findings = open_blockers(stage, tally, &workspace).await?;
    if findings.is_empty() {
        return Ok(None);
    }
    let refs: Vec<(&str, &str)> = findings
        .iter()
        .map(|f| (f.id.as_str(), f.description.as_str()))
        .collect();
    let list = handoff::findings(&workspace, &refs)?;
    if legacy {
        return Ok(Some(format!(
            "Fix the following findings and send the fix commits to the successor reviewer allowed by your issued contract.\n\n{list}"
        )));
    }
    Ok(Some(format!(
        "These blocking findings are open across your reviewer(s). Fix the whole list in one \
         batch, commit, and send the fix commits (`base` and new `head`) to the same persistent \
         reviewer(s) via `send_message` to verify their own findings. If the owner has ended, delegate a replacement within the issued effort limit with the failed base, new head and these IDs.\n\n{list}"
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

/// The settled children a stage attempt read, and whether its tally kept each fail's head.
pub(super) struct Tallied {
    pub children: Vec<(String, Option<String>)>,
    pub uncounted: BTreeMap<String, UncountedRead>,
    pub reports: BTreeMap<String, Vec<Report>>,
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
    let mut reports: BTreeMap<String, Vec<Report>> = BTreeMap::new();
    for r in tally.reports {
        if !children.iter().any(|(agent, _)| *agent == r.agent) {
            children.push((r.agent.clone(), None));
        }
        reports.entry(r.agent.clone()).or_default().push(r);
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
    #[serde(default)]
    head: Option<String>,
    pub by: String,
    pub request: EscalationRequest,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    existing_children: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivered_at: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    complete_snapshot: bool,
}

impl EscalationRecord {
    pub(super) fn accepts_reader(
        &self,
        store: &archon_queue::Store,
        agent: &str,
        later_attempt: bool,
        tally: &Tally,
    ) -> Result<bool, ArchonError> {
        assert!(!self.by.is_empty());
        assert!(!agent.is_empty());
        if self.by == agent || self.existing_children.iter().any(|id| id == agent) {
            return Ok(false);
        }
        if let Some(at) = self.delivered_at {
            return store.delegated_after(&AetherAgentId::parse(agent)?, at);
        }
        if later_attempt || self.complete_snapshot {
            return Ok(true);
        }
        // An old inbox record may list only children with known creation sequences.
        if tally.last_inbox.is_some() {
            return Ok(false);
        }
        Ok(!self.existing_children.is_empty()
            || tally
                .reports
                .iter()
                .find(|report| {
                    report.agent == self.by
                        && self.head.as_deref().is_none_or(|head| {
                            report
                                .head
                                .as_deref()
                                .is_some_and(|reviewed| same_commit(head, reviewed))
                        })
                })
                .is_some_and(|report| report.seen == Some(1)))
    }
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
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    ended_reviewers: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) replacement: Option<super::admission::replacement::Replacement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub escalations: Vec<EscalationRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub restate_requested: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_inbox: Option<(u64, Option<String>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_notes: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable_final: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reviewer_cap_hit: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub round_cap_notified: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    migration_notified: bool,
}

impl Tally {
    pub(super) fn terminal_unreadable_owner(&self) -> bool {
        self.admitted_reviewers
            .first()
            .is_some_and(|owner| self.ended_without_verdict(owner))
    }

    fn ended_without_verdict(&self, agent: &str) -> bool {
        matches!(
            self.uncounted.get(agent),
            Some(UncountedRead::Unreadable(_))
        ) || (self.ended_reviewers.contains(agent)
            && !self.reports.iter().any(|report| report.agent == agent))
    }

    fn reviewer_slots_spent(&self) -> bool {
        self.admitted_reviewers.len() == MAX_REVIEWERS_PER_ATTEMPT
            && self
                .admitted_reviewers
                .iter()
                .all(|agent| self.read.contains(agent) || self.ended_reviewers.contains(agent))
            && self
                .admitted_reviewers
                .iter()
                .any(|agent| self.ended_without_verdict(agent))
    }

    fn terminal_objection(&self, agent: &AetherAgentId) -> bool {
        self.has_read(agent)
            && (self.was_unreadable(agent)
                || self
                    .reports
                    .iter()
                    .rev()
                    .find(|report| report.agent == agent.as_str())
                    .is_some_and(|report| report.pass == Some(false)))
    }

    fn awaiting_admission(&self, reviewer: &AetherAgentId) -> bool {
        self.admitted_reviewers.len() == 1 && self.admitted_reviewers[0] != reviewer.as_str()
    }

    fn submission_reply(
        &self,
        reviewer: &AetherAgentId,
        inbox: Option<(u64, Option<u64>)>,
    ) -> Option<Result<(), String>> {
        if let Some((seq, _)) = inbox
            && let Some((last, reply)) = &self.last_inbox
            && seq <= *last
        {
            return Some(if seq == *last {
                reply.clone().map_or(Ok(()), Err)
            } else {
                Ok(())
            });
        }
        if let Some(why) = &self.unreadable_final {
            return Some(Err(format!(
                "Review closed after one restate request ({why})."
            )));
        }
        if self.awaiting_admission(reviewer) {
            return Some(Err(
                "Reviewer admission pending. Wait for your review order, then resubmit.".into(),
            ));
        }
        None
    }

    fn round_count(&self) -> usize {
        let heads = self.reports.iter().filter_map(|r| r.head.as_deref());
        let mut distinct: Vec<&str> = Vec::new();
        for head in heads {
            if !distinct.iter().any(|prior| same_commit(prior, head)) {
                distinct.push(head);
            }
        }
        distinct.len()
    }

    pub(super) fn beyond_round_limit(&self, head: &str) -> bool {
        self.round_count() >= REVIEW_ROUND_CAP
            && !self
                .reports
                .iter()
                .filter_map(|r| r.head.as_deref())
                .any(|prior| same_commit(prior, head))
    }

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

    fn insert_report(&mut self, stage: &StageRun, mut report: Report, before: Option<usize>) {
        let at = before.unwrap_or(self.reports.len());
        assert!(at <= self.reports.len());
        assert!(
            self.reports
                .get(at)
                .is_none_or(|later| later.agent == report.agent)
        );
        let matches = |old: &Report| {
            old.head == report.head
                && old.base == report.base
                && old.pass == report.pass
                && old.findings == report.findings
                && old.finding_count == report.finding_count
                && old.resolved_findings == report.resolved_findings
                && old.open_findings == report.open_findings
        };
        let duplicate = self.reports[..at]
            .iter()
            .rfind(|old| old.agent == report.agent)
            .is_some_and(matches)
            || self.reports.get(at).is_some_and(matches);
        if !duplicate {
            let mut rounds =
                record::Rounds::new(stage, &self.reports, self.prior_findings.clone(), 1);
            report.finding_ids = rounds.assign_ids(stage, &report, self.replacement.as_ref());
            self.reports.insert(at, report);
        }
    }

    fn record_escalation(
        &mut self,
        child: &Descendant,
        (beneath, seen): (&[Descendant], usize),
        head: &str,
        request: EscalationRequest,
    ) {
        let children = super::own_children(&child.parent, beneath);
        assert!(seen <= children.len());
        self.remember_escalation(
            child,
            children[..seen].iter().map(ToString::to_string).collect(),
            head,
            request,
            None,
            true,
        );
    }

    fn remember_escalation(
        &mut self,
        child: &Descendant,
        mut existing_children: Vec<String>,
        head: &str,
        request: EscalationRequest,
        delivered_at: Option<u64>,
        complete_snapshot: bool,
    ) {
        let by = child.agent.to_string();
        if self.escalations.iter().any(|e| e.by == by) {
            return;
        }
        if !existing_children.contains(&by) {
            existing_children.push(by.clone());
        }
        self.escalations.push(EscalationRecord {
            by,
            head: Some(head.into()),
            request,
            existing_children,
            delivered_at,
            complete_snapshot,
        });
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
            ended_reviewers: self.ended_reviewers,
            replacement: self.replacement,
            escalations: self.escalations,
            restate_requested: self.restate_requested,
            last_inbox: self.last_inbox,
            pending_notes: self.pending_notes,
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
    let mut tally: Tally = serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("review journal {key}: {e}")))?;
    for report in tally.reports.iter().filter(|r| !r.finding_ids.is_empty()) {
        let mut seen = BTreeSet::new();
        if report.finding_ids.len() != report.findings.len()
            || report
                .finding_ids
                .iter()
                .any(|id| id.is_empty() || !seen.insert(id))
        {
            return Err(ArchonError::Corrupt(format!(
                "review journal {key}: each finding in the report by {} needs a distinct nonempty ID",
                report.agent
            )));
        }
    }
    record::restore_resolution_heads(store, stage, &mut tally.prior_findings)?;
    record::fill_legacy_ids(stage, &mut tally.reports, &tally.prior_findings);
    Ok(tally)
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
                    recorded_id: None,
                    path: None,
                    category: None,
                    cited: false,
                }],
                resolved_findings: Vec::new(),
                open_findings: Some(Vec::new()),
                escalate: None,
            };
            tally.reports.push(Report {
                version: None,
                agent: r1.to_string(),
                model: "a/b".into(),
                pass: Some(false),
                head: Some(head.into()),
                base: Some(None),
                finding_count: Some(1),
                findings: verdict.listed_findings.clone(),
                finding_ids: vec![],
                resolved_findings: vec![],
                open_findings: None,
                seen: Some(1),
            });
            tally.record_round(&r1, &verdict);
        }
        assert_eq!(tally.round_count(), 3);
        assert!(tally.beyond_round_limit("4444444"));
    }
}
