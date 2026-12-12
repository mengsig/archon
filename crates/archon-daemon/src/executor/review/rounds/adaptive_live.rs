use super::super::adaptive_gate::{ObservedRound, Round};
use super::super::{adaptive_reads, adaptive_state, budget, seen_when_settled};
use super::record::{Report, prior_findings};
use super::{
    Tally, Trigger, handoff, lead_finished, lead_is_fresh, load, remember_named, save, tell_note,
};
use crate::context::DaemonContext;
use crate::executor::restatement::corrections::head_of;
use archon_core::aether_ids::AetherAgentId;
use archon_core::config::ReviewStrategy;
use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::StageRun;
use archon_pipeline::contract::REVIEW_ROUND_CAP;
use archon_pipeline::review::roles::RoleEvaluation;

pub(super) async fn count(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    trigger: Trigger<'_>,
) -> Result<(), ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    assert!(!stage.state.is_terminal());
    let strategy = budget::stage_strategy(&*ctx.store.lock().await, stage)?;
    if strategy == ReviewStrategy::Roles {
        return count_roles(ctx, stage, lead, trigger).await;
    }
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
    let reviewed_heads = tally.reports.iter().filter_map(Report::reviewed_head);
    let state = adaptive_state::decide_with_heads(
        &workspace,
        &head,
        &reads,
        reviewed_heads,
        REVIEW_ROUND_CAP,
    )?;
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

async fn count_roles(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    trigger: Trigger<'_>,
) -> Result<(), ArchonError> {
    let run = ctx.store.lock().await.run(&stage.run)?;
    let beneath = ctx.backend.descendants(lead).await?;
    let ledger = budget::sync_role_ledger(ctx, &run, stage, &beneath).await?;
    if !trigger.live()
        || stage.only_reviews == Some(true)
        || super::super::confirm::reviewers(lead, &beneath)
            .any(|c| c.state == archon_core::ports::DescendantState::Live)
    {
        return Ok(());
    }
    if trigger.reviewer().is_none() {
        return Ok(());
    }
    let head = head_of(&run.workspace).await?;
    let eval = budget::evaluate_at_head(ctx, &run, stage, &ledger, &head).await?;
    notify_role_round(ctx, stage, lead, &head, &run.workspace, &eval).await
}

async fn notify_role_round(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    head: &str,
    workspace: &std::path::Path,
    eval: &RoleEvaluation,
) -> Result<(), ArchonError> {
    // Recommendations alone NEVER trigger a fix cycle or notification.
    if eval.passed || (eval.open_blockers.is_empty() && eval.roles_needing_recheck.is_empty()) {
        return Ok(());
    }
    let blocker_owned: Vec<(String, String)> = eval
        .open_blockers
        .values()
        .map(|f| (f.id.clone(), f.display_line()))
        .collect();
    let blockers: Vec<(&str, &str)> = blocker_owned
        .iter()
        .map(|(id, desc)| (id.as_str(), desc.as_str()))
        .collect();
    let list = if blockers.is_empty() {
        String::new()
    } else {
        handoff::findings(workspace, &blockers)?
    };
    let (purpose, instruction) = role_instruction(head, eval);
    let note = if list.is_empty() {
        instruction
    } else {
        format!("{instruction}\n\n{list}")
    };
    if let Some(why) = tell_note(ctx, stage, lead, &purpose, &note).await?
        && !lead_finished(ctx, stage, lead).await?
    {
        return Err(ArchonError::Unavailable(format!(
            "could not notify {lead}: {why}"
        )));
    }
    Ok(())
}

fn role_instruction(head: &str, eval: &RoleEvaluation) -> (String, String) {
    assert!(!head.is_empty(), "a role round targets a committed head");
    let roles: Vec<_> = eval
        .roles_needing_recheck
        .iter()
        .map(|r| r.as_str())
        .collect();
    let missing = eval
        .selection_error
        .as_deref()
        .map(|err| format!(" Selection still requires: {err}."))
        .unwrap_or_default();
    let (purpose, text) = if eval.open_blockers.is_empty() {
        (
            format!("review-scope:{head}"),
            format!(
                "Re-check the changed scope on this committed head with the affected role(s): {}. Delegate a fresh reviewer for each affected role with the fix diff.{missing}",
                roles.join(", ")
            ),
        )
    } else if eval.exhausted {
        (
            "review-cap".to_owned(),
            "Persistent review budget is exhausted. Stop the review loop and submit the ship record to deliver a draft PR listing the remaining open finding IDs.".to_owned(),
        )
    } else {
        (
            format!("review-findings:{head}"),
            format!(
                "Fix all open blocking findings in one batch and commit. Re-check ONLY the blocking/invalidated role(s): {}. Delegate a fresh reviewer for each role with its finding list and the fix diff (you may swap in a stronger permitted model if a role is not converging).{missing}",
                roles.join(", ")
            ),
        )
    };
    assert!(!text.is_empty(), "a role notification explains the action");
    (purpose, text)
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
                "These blocking findings are open. Give each finding with its original evidence and proposed fix to one fresh reviewer of the delta. Return a head-bound disposition for each ID, then glance over the whole change for new major defects.",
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
    reads: &[ObservedRound],
    tally: &mut Tally,
) -> Result<bool, ArchonError> {
    assert!(!stage.state.is_terminal());
    let mut changed = remember_order(tally, stage, beneath);
    changed |= discard_unreadable(tally, beneath, reads);
    for (agent, round) in reads {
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
        if saved.is_some_and(|report| same_round(report, round)) {
            continue;
        }
        let seen = match saved.and_then(|report| report.seen) {
            Some(seen) => seen,
            None => seen_when_settled(ctx, child, beneath).await?,
        };
        if tally.reports.is_empty() {
            tally.prior_findings = prior_findings(&*ctx.store.lock().await, stage)?;
        }
        let report = match round {
            Round::Verified(verdict) => Report::new(child, verdict, seen),
            Round::PolicyRefused(head) => Report::refused(child, head, seen),
        };
        match index {
            Some(index) => tally.reports[index] = report,
            None => tally.reports.push(report),
        }
        forget_verdict(tally, agent);
        match round {
            Round::Verified(verdict) => {
                tally.record(&child.agent, Some(verdict.clone()));
                tally.untold.insert(agent.clone());
            }
            Round::PolicyRefused(_) => {
                tally.untold.remove(agent);
            }
        }
        changed = true;
    }
    if changed {
        reports_in_read_order(&mut tally.reports, reads);
    }
    Ok(changed)
}

fn same_round(saved: &Report, round: &Round) -> bool {
    match round {
        Round::Verified(verdict) => saved.verdict().as_ref() == Some(verdict),
        Round::PolicyRefused(head) => saved.pass.is_none() && saved.reviewed_head() == Some(head),
    }
}

/// Sorts `reports` as `reads` lists their reviewers; a report no read names,
/// such as one recovered from a legacy fail, keeps the order it was saved in.
fn reports_in_read_order(reports: &mut [Report], reads: &[ObservedRound]) {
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

fn discard_unreadable(tally: &mut Tally, beneath: &[Descendant], reads: &[ObservedRound]) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::autonomy::ReviewLevel;
    use archon_pipeline::review::roles::{
        ReviewBudgetLedger, RoleFinding, RoleOutcome, RoleRecordKind, RoleReviewRecord,
        SelectionCheck, VerificationRole, evaluate_role_rounds,
    };

    #[test]
    fn role_instruction_directs_fresh_reviewers_and_names_missing_code_reviewer_under_strict() {
        const FORK: &str = "0000000000000000000000000000000000000000";
        const H1: &str = "1111111111111111111111111111111111111111";
        let mut ledger = ReviewBudgetLedger::default();
        ledger.record_outcome(RoleReviewRecord {
            agent: "agt_cr".into(),
            stage_run: "stg_1".into(),
            role: Some(VerificationRole::CodeReviewer),
            model: "claude-code/model".into(),
            vendor: "claude-code".into(),
            head: None,
            base: None,
            kind: RoleRecordKind::Infra {
                reason: "include a findings array".into(),
            },
        });
        ledger.record_outcome(RoleReviewRecord {
            agent: "agt_tester".into(),
            stage_run: "stg_1".into(),
            role: Some(VerificationRole::Tester),
            model: "codex/model".into(),
            vendor: "codex".into(),
            head: Some(H1.into()),
            base: Some(FORK.into()),
            kind: RoleRecordKind::Verdict {
                outcome: RoleOutcome::Blocked,
                findings: vec![RoleFinding {
                    id: "T1".into(),
                    role: VerificationRole::Tester,
                    blocking: true,
                    summary: "fails".into(),
                    location: None,
                    evidence: None,
                    category: None,
                }],
                resolved_findings: Vec::new(),
                unresolved_findings: Vec::new(),
                scope_paths: vec!["src/lib.rs".into()],
            },
        });
        let check = SelectionCheck {
            level: ReviewLevel::Strict,
            touches_code: true,
            multiple_vendors_available: true,
        };
        let eval = evaluate_role_rounds(
            &ledger,
            H1,
            check,
            &[FORK.into()],
            |a, b| Ok(a == b || (a == FORK && b == H1)),
            |_, _| Ok(vec!["src/lib.rs".into()]),
        )
        .unwrap();
        let (_, text) = role_instruction(H1, &eval);
        assert!(text.contains("Delegate a fresh reviewer"), "{text}");
        assert!(!text.contains("via messaging"), "{text}");
        assert!(text.contains("code_reviewer"), "{text}");
        assert!(text.contains("tester"), "{text}");
    }
}
