use super::super::{Read, adaptive_reads, adaptive_state, seen_when_settled};
use super::record::{Report, prior_findings};
use super::{
    Tally, Trigger, handoff, lead_finished, lead_is_fresh, load, remember_named, save, tell_note,
};
use crate::context::DaemonContext;
use crate::executor::restatement::corrections::head_of;
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::StageRun;
use archon_pipeline::contract::REVIEW_ROUND_CAP;

pub(super) async fn count(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    trigger: Trigger<'_>,
) -> Result<(), ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    assert!(!stage.state.is_terminal());
    let beneath = ctx.backend.descendants(lead).await?;
    let mut tally = load(ctx, &stage.id).await?;
    let fresh = lead_is_fresh(ctx, stage, lead).await?;
    remember_named(ctx, stage, (fresh, trigger), &mut tally).await?;
    let reads = adaptive_reads(ctx, stage, &beneath).await?;
    let recovered = super::backfill_reports(ctx, stage, &beneath, &mut tally).await?;
    let changed = refresh_reports(ctx, stage, (&beneath, fresh), &reads, &mut tally).await?;
    if changed || recovered || trigger.reviewer().is_some() && tally.reports.is_empty() {
        save(ctx, &stage.id, &tally).await?;
    }
    if !trigger.live() || stage.only_reviews == Some(true) || tally.untold.is_empty() {
        return Ok(());
    }
    let workspace = ctx.store.lock().await.run(&stage.run)?.workspace;
    let head = head_of(&workspace).await?;
    let reads: Vec<_> = tally
        .reports
        .iter()
        .filter_map(|r| Some((r.agent.clone(), r.verdict()?)))
        .collect();
    let state = adaptive_state::decide(&workspace, &head, &reads, REVIEW_ROUND_CAP)?;
    let Some(reviewer) = super::owed_note(&tally, trigger)? else {
        return Ok(());
    };
    if !tally.untold.contains(reviewer.as_str()) {
        return Ok(());
    }
    let pending = super::super::trivial::pending(&workspace, &head, &reads)?;
    notify_round(ctx, stage, lead, &reviewer, &workspace, &state, &pending).await?;
    tally.untold.remove(reviewer.as_str());
    save(ctx, &stage.id, &tally).await
}

async fn notify_round(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    workspace: &std::path::Path,
    state: &adaptive_state::Decision,
    pending: &[String],
) -> Result<(), ArchonError> {
    let capped = state.heads >= REVIEW_ROUND_CAP;
    let findings: Vec<_> = state
        .open
        .iter()
        .filter(|(_, f)| capped || f.blocking)
        .map(|(id, f)| (id.as_str(), f.description.as_str()))
        .collect();
    if capped || !findings.is_empty() && !state.passed || !pending.is_empty() {
        let list = if findings.is_empty() {
            String::new()
        } else {
            handoff::findings(workspace, &findings)?
        };
        let (purpose, instruction) = if capped {
            (
                "review-cap".to_owned(),
                "Three distinct heads have been reviewed. End the review loop and submit the ship record with any remaining findings in `pr.body`.",
            )
        } else if findings.is_empty() {
            (
                format!("review-trivial:{reviewer}"),
                "Give the next reviewer the fix delta and verify the listed trivial commits.",
            )
        } else {
            (
                format!("review-findings:{reviewer}"),
                "These blocking findings are open. Give each finding with its original evidence and proposed fix to one fresh reviewer of the delta. Return a head-bound disposition for each ID, and fail only on an unfixed ID or a new defect on a line the fix commits changed.",
            )
        };
        let mut note = format!("{instruction}\n\n{list}");
        if !pending.is_empty() {
            note.push_str(&format!(
                "\nReviewer commits awaiting verification: {}",
                pending.join(", ")
            ));
        }
        if let Some(why) = tell_note(ctx, stage, lead, &purpose, &note).await?
            && !lead_finished(ctx, stage, lead).await?
        {
            return Err(ArchonError::Unavailable(format!(
                "could not notify {lead}: {why}"
            )));
        }
    }
    Ok(())
}

fn remember_order(tally: &mut Tally, stage: &StageRun, beneath: &[Descendant]) -> bool {
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("the reviewer has a lead");
    let listed: Vec<_> = super::super::confirm::reviewers(lead, beneath)
        .map(|c| c.agent.as_str())
        .collect();
    if tally.review_order.is_empty()
        && tally
            .reports
            .iter()
            .any(|r| !listed.contains(&r.agent.as_str()))
    {
        // A legacy tally lost a reader before it ever saved a complete roster.
        return false;
    }
    let before = tally.review_order.len();
    for agent in listed {
        if !tally.review_order.iter().any(|old| old == agent) {
            tally.review_order.push(agent.to_owned());
        }
    }
    before != tally.review_order.len()
}

async fn refresh_reports(
    ctx: &DaemonContext,
    stage: &StageRun,
    (beneath, fresh): (&[Descendant], bool),
    reads: &[Read],
    tally: &mut Tally,
) -> Result<bool, ArchonError> {
    assert!(!stage.state.is_terminal());
    let mut changed = remember_order(tally, stage, beneath);
    changed |= discard_unreadable(tally, beneath, reads);
    for (agent, verdict) in reads {
        let Some(child) = beneath.iter().find(|child| child.agent.as_str() == agent) else {
            continue;
        };
        if !tally.attempt_holds(&child.agent, fresh, None) {
            continue;
        }
        assert_eq!(stage.aether_agent.as_ref(), Some(&child.parent));
        let index = tally
            .reports
            .iter()
            .position(|report| report.agent == *agent);
        let saved = index.map(|index| &tally.reports[index]);
        if saved.and_then(Report::verdict).as_ref() == Some(verdict) {
            continue;
        }
        let seen = match saved.and_then(|report| report.seen) {
            Some(seen) => seen,
            None => seen_when_settled(ctx, child, beneath).await?,
        };
        if tally.reports.is_empty() {
            tally.prior_findings = prior_findings(&*ctx.store.lock().await, stage)?;
        }
        let report = Report::new(child, verdict, seen);
        match index {
            Some(index) => tally.reports[index] = report,
            None => tally.reports.push(report),
        }
        forget_verdict(tally, agent);
        tally.record(&child.agent, Some(verdict.clone()));
        tally.untold.insert(agent.clone());
        changed = true;
    }
    if changed {
        reports_in_read_order(&mut tally.reports, reads);
    }
    Ok(changed)
}

/// Sorts `reports` as `reads` lists their reviewers; a report no read names,
/// such as one recovered from a legacy fail, keeps the order it was saved in.
fn reports_in_read_order(reports: &mut [Report], reads: &[Read]) {
    let order: std::collections::BTreeMap<_, _> = reads
        .iter()
        .enumerate()
        .map(|(i, (agent, _))| (agent.as_str(), i))
        .collect();
    assert_eq!(order.len(), reads.len(), "each reviewer is read once");
    if reports.iter().all(|r| order.contains_key(r.agent.as_str())) {
        reports.sort_by_key(|r| order[r.agent.as_str()]);
    }
}

fn discard_unreadable(tally: &mut Tally, beneath: &[Descendant], reads: &[Read]) -> bool {
    let before = tally.reports.len();
    let stale: Vec<_> = tally
        .reports
        .iter()
        .filter(|report| {
            beneath
                .iter()
                .any(|child| child.agent.as_str() == report.agent)
                && !reads.iter().any(|(agent, _)| *agent == report.agent)
        })
        .map(|report| report.agent.clone())
        .collect();
    for agent in &stale {
        forget_verdict(tally, agent);
        tally.untold.remove(agent);
    }
    tally
        .reports
        .retain(|report| !stale.contains(&report.agent));
    if tally.reports.is_empty() {
        tally.prior_findings.clear();
    }
    before != tally.reports.len()
}

fn forget_verdict(tally: &mut Tally, agent: &str) {
    tally.read.retain(|read| read != agent);
    tally.reread.retain(|read| read != agent);
    tally.fails.retain(|fail| fail.agent != agent);
    tally.other_fails.retain(|(failed, _)| failed != agent);
}
