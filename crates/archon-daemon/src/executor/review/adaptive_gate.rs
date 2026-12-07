//! Adaptive delivery uses the reviewers' current results and the commits they actually read.

use super::*;
use archon_pipeline::contract::REVIEW_ROUND_CAP;
use archon_pipeline::review::CapFindings;

pub(crate) async fn adaptive_reviewer_slot(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    agent: &AetherAgentId,
    beneath: &[Descendant],
    owed: usize,
) -> Result<Option<String>, ArchonError> {
    let run = ctx.store.lock().await.run(&stage.run)?;
    let stages = ctx.store.lock().await.stage_runs(&stage.run)?;
    if review::previous_cap_draft(&stages, stage).is_some() {
        let earlier = rounds::load_from(&*ctx.store.lock().await, &stage.id)?
            .earlier
            .unwrap_or_default();
        let used = confirm::reviewers(lead, beneath)
            .take_while(|c| &c.agent != agent)
            .filter(|c| c.state == DescendantState::Completed || c.state == DescendantState::Live)
            .any(|c| !earlier.iter().any(|id| id == c.agent.as_str()));
        return Ok(
            used.then(|| "The draft follow-up gets one reviewer. Submit the ship record.".into())
        );
    }
    let reads = adaptive_reads(ctx, stage, beneath).await?;
    let head = super::super::restatement::corrections::head_of(&run.workspace).await?;
    let state = adaptive_state::decide(&run.workspace, &head, &reads)?;
    if state.heads >= REVIEW_ROUND_CAP {
        return Ok(Some("Three reviewed heads have used all review rounds. Complete the ship record with remaining findings.".into()));
    }
    let reviewed_here = reads
        .iter()
        .filter(|(_, r)| rounds::same_commit(&head, &r.head))
        .count();
    let previous = confirm::reviewers(lead, beneath).take_while(|c| &c.agent != agent);
    let live = previous
        .filter(|c| c.state == DescendantState::Live)
        .count();
    let limit = if state.heads == 0 || state.heads == 1 && reviewed_here > 0 {
        owed
    } else {
        1
    };
    if reviewed_here + live < limit
        || fresh::pending(&*ctx.store.lock().await, stage)?.is_some() && live == 0
    {
        return Ok(None);
    }
    Ok(Some(format!(
        "This head already has its {limit} reviewer(s). Wait for the current round or submit the ship record."
    )))
}

pub(super) async fn adaptive_reads(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
) -> Result<Vec<Read>, ArchonError> {
    let tally = rounds::load_from(&*ctx.store.lock().await, &stage.id)?;
    let mut reads: Vec<Read> = tally
        .reports
        .iter()
        .filter(|r| !beneath.iter().any(|c| c.agent.as_str() == r.agent))
        .filter_map(|r| Some((r.agent.clone(), r.verdict()?)))
        .collect();
    let earlier = tally.earlier.unwrap_or_default();
    for child in confirm::reviewers(lead_of(stage)?, beneath)
        .filter(|c| c.state == DescendantState::Completed && c.task.is_some())
        .filter(|c| !earlier.iter().any(|id| id == c.agent.as_str()))
    {
        match adaptive::result(ctx, stage, child).await? {
            Some(ReviewResult::Adaptive(StageOutcome::Completed {
                summary,
                structured,
            })) => {
                let verdict = Verdict::explicit(&summary, structured.as_ref())
                    .map_err(ArchonError::Protocol)?;
                reads.push((child.agent.to_string(), verdict));
            }
            None => {
                return Err(ArchonError::Unavailable(format!(
                    "reviewer {} has not settled",
                    child.agent
                )));
            }
            _ => continue,
        }
    }
    Ok(reads)
}

pub(super) async fn cap_note(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    beneath: &[Descendant],
    shipped: Option<&str>,
) -> Result<Option<(String, CapFindings)>, ArchonError> {
    let stages = ctx.store.lock().await.stage_runs(&stage.run)?;
    let prior = review::previous_cap_draft(&stages, stage);
    let saved = rounds::attempt_children(ctx, &stage.id).await?;
    if prior.is_none()
        && saved.reports.len() + confirm::reviewers(lead_of(stage)?, beneath).count()
            < REVIEW_ROUND_CAP
    {
        return Ok(None);
    }
    let reads = adaptive_reads(ctx, stage, beneath).await?;
    let head = super::super::restatement::corrections::head_of(&run.workspace).await?;
    let state = adaptive_state::decide(&run.workspace, &head, &reads)?;
    if prior.is_none() && state.heads < REVIEW_ROUND_CAP {
        return Ok(None);
    }
    if let Some(tree) = shipped
        && coverage::holds_tree(&run.workspace, &head, tree)?.is_err()
    {
        return Ok(None);
    }
    let (mut cap, prefix) = match prior {
        Some((_, record, mut cap)) => {
            let base = record["commit"]
                .as_str()
                .expect("the draft had a checked commit");
            cap.fix_round = true;
            if confirmed_fix(&run.workspace, &head, base, &reads)? {
                cap.blockers.clear();
            }
            (cap, "Draft follow-up".into())
        }
        None => (
            CapFindings::default(),
            format!("{} reviewed heads", state.heads),
        ),
    };
    for (id, finding) in state.open {
        let list = if finding.blocking {
            &mut cap.blockers
        } else {
            &mut cap.follow_ups
        };
        let description = format!("{id}: {}", finding.description);
        if !list.contains(&description) {
            list.push(description);
        }
    }
    let open = cap
        .blockers
        .iter()
        .chain(&cap.follow_ups)
        .cloned()
        .collect::<Vec<_>>();
    let listed: String = open.join("; ").chars().take(2_000).collect();
    let note = format!("{prefix}. Open findings: {listed}");
    Ok(Some((note, cap)))
}

fn confirmed_fix(
    workspace: &std::path::Path,
    head: &str,
    base: &str,
    reads: &[Read],
) -> Result<bool, ArchonError> {
    assert!(is_commit_id(head) && is_commit_id(base));
    assert!(workspace.is_absolute());
    let confirmed = matches!(reads, [(_, verdict)] if verdict.pass
        && verdict.coverage_error.is_none()
        && rounds::same_commit(&verdict.head, head)
        && verdict.base.as_deref().is_some_and(|read| rounds::same_commit(read, base)));
    Ok(confirmed && head != base && History::new(workspace).holds(base, head)?)
}
