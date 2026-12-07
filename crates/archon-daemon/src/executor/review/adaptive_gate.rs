//! Adaptive delivery uses the reviewers' current results and the commits they actually read.

use super::*;
use archon_pipeline::contract::REVIEW_ROUND_CAP;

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
    let reads = adaptive_reads(ctx, stage, beneath).await?;
    let head = super::super::restatement::corrections::head_of(&run.workspace).await?;
    let repair = fresh::pending(&*ctx.store.lock().await, stage)?;
    let previous = confirm::reviewers(lead, beneath).take_while(|c| &c.agent != agent);
    let live = previous
        .filter(|c| c.state == DescendantState::Live)
        .count();
    if let Some(note) = repair {
        return Ok((note == fresh::EXHAUSTED || live > 0).then_some(note));
    }
    if review::previous_cap_draft(&stages, stage).is_some() {
        return Ok((!reads.is_empty() || live > 0)
            .then(|| "The draft follow-up gets one reviewer. Submit the ship record.".into()));
    }
    let state = adaptive_state::decide(&run.workspace, &head, &reads)?;
    if state.heads >= REVIEW_ROUND_CAP {
        return Ok(Some("Three reviewed heads have used all review rounds. Complete the ship record with remaining findings.".into()));
    }
    let reviewed_here = reads
        .iter()
        .filter(|(_, r)| rounds::same_commit(&head, &r.head))
        .count();
    let limit = if state.heads == 0 || state.heads == 1 && reviewed_here > 0 {
        owed
    } else {
        1
    };
    if reviewed_here + live < limit {
        return Ok(None);
    }
    Ok(Some(format!(
        "This head already has its {limit} reviewer(s). Wait for the current round or submit the ship record."
    )))
}

pub(super) async fn is_fix_delta(
    ctx: &DaemonContext,
    stage: &StageRun,
    range: &serde_json::Value,
) -> Result<bool, ArchonError> {
    let (Some(base), Some(head)) = (range["base"].as_str(), range["head"].as_str()) else {
        return Ok(false);
    };
    if ![base, head]
        .into_iter()
        .all(|sha| (7..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Ok(false);
    }
    let run = ctx.store.lock().await.run(&stage.run)?;
    let Some(head) = worktree::commit_id(&run.workspace, head)? else {
        return Ok(false);
    };
    let Some(base) = worktree::commit_id(&run.workspace, base)? else {
        return Ok(false);
    };
    let resolved = base_of(ctx, &run).await?;
    let starts = Base {
        branch: &resolved.branch,
        onto_head: resolved.onto_head.as_deref(),
        merged_from: resolved.merged_from.as_deref(),
    };
    let mut history = History::new(&run.workspace);
    for fork in coverage::fork_points(&run.workspace, starts, &head)? {
        if history.holds(&base, &fork)? {
            return Ok(false);
        }
    }
    Ok(base != head && history.holds(&base, &head)?)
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
        let mut result = adaptive::result(ctx, stage, child).await?;
        if let Some(result) = &mut result {
            result.after_reads(&reads).map_err(ArchonError::Protocol)?;
        }
        match result {
            Some(ReviewResult::VerifiedRound(_, verdict)) => {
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

pub(super) async fn record_delivery(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    beneath: &[Descendant],
    shipped: Option<&str>,
    found: &mut Finding,
    record: &mut serde_json::Value,
) -> Result<bool, ArchonError> {
    let reads = match found {
        Ok(verified) => verified.reads.clone(),
        Err(_) => adaptive_reads(ctx, stage, beneath).await?,
    };
    let head = super::super::restatement::corrections::head_of(&run.workspace).await?;
    let decision = adaptive_state::decide(&run.workspace, &head, &reads)?;
    let stages = ctx.store.lock().await.stage_runs(&stage.run)?;
    let prior = review::previous_cap_draft(&stages, stage);
    let capped = prior.is_some() || decision.heads >= REVIEW_ROUND_CAP;
    let heads = decision.heads;
    let mut cap = delivery_findings(&run.workspace, &head, &reads, prior, decision)?;
    let pending = trivial::pending(&run.workspace, &head, &reads)?;
    if !pending.is_empty() {
        let why = format!(
            "A subsequent reviewer must verify these trivial commits: {}",
            pending.join(", ")
        );
        if capped {
            for sha in pending {
                let blocker = format!("trivial-{sha}: independently verify trivial commit {sha}");
                if !cap.blockers.contains(&blocker) {
                    cap.blockers.push(blocker);
                }
            }
        } else {
            *found = Err(Refusal::new(why, Remedy::FinalReview));
        }
    }
    if fresh::pending(&*ctx.store.lock().await, stage)?.is_some() {
        return Ok(false);
    }
    if !capped {
        if found.is_ok() && !append_follow_ups(record, &cap.follow_ups) {
            record_findings(record, heads, cap);
            return Ok(true);
        }
        return Ok(false);
    }
    if let Some(tree) = shipped
        && coverage::holds_tree(&run.workspace, &head, tree)?.is_err()
    {
        return Ok(false);
    }
    if found.is_ok() && !cap.fix_round && cap.blockers.is_empty() && cap.follow_ups.is_empty() {
        return Ok(false);
    }
    record_findings(record, heads, cap);
    Ok(true)
}

fn delivery_findings(
    workspace: &std::path::Path,
    head: &str,
    reads: &[Read],
    prior: Option<(&str, &serde_json::Value, review::CapFindings)>,
    decision: adaptive_state::Decision,
) -> Result<review::CapFindings, ArchonError> {
    let mut cap = prior
        .as_ref()
        .map(|(_, _, cap)| cap.clone())
        .unwrap_or_default();
    if let Some((_, prior, _)) = prior {
        let base = prior["commit"].as_str().expect("checked draft commit");
        cap.fix_round = true;
        if let Some(resolved) = confirmed_fixes(workspace, head, base, reads)? {
            cap.blockers.retain(|entry| {
                !entry
                    .split_once(": ")
                    .is_some_and(|(id, _)| resolved.iter().any(|r| r == id))
            });
        }
    }
    for (id, finding) in decision.open {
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
    Ok(cap)
}

fn record_findings(record: &mut serde_json::Value, heads: usize, cap: review::CapFindings) {
    assert!(heads >= REVIEW_ROUND_CAP || cap.fix_round || !cap.follow_ups.is_empty());
    let prefix = if cap.fix_round {
        "Draft follow-up".into()
    } else {
        format!("{heads} reviewed heads")
    };
    let listed = cap
        .blockers
        .iter()
        .chain(&cap.follow_ups)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    review::record_cap(
        record,
        format!(
            "{prefix}. Open findings: {}",
            listed.chars().take(2000).collect::<String>()
        ),
        cap,
    );
}

fn append_follow_ups(record: &mut serde_json::Value, findings: &[String]) -> bool {
    let Some(body) = record["pr"]["body"].as_str() else {
        return true;
    };
    if body.trim().is_empty() || findings.is_empty() {
        return true;
    }
    let new: Vec<_> = findings
        .iter()
        .filter(|entry| !body.contains(entry.as_str()))
        .collect();
    if !new.is_empty() {
        let lines = new
            .into_iter()
            .map(|entry| format!("- {entry}"))
            .collect::<Vec<_>>();
        let body = format!("{body}\n\n## Review follow-ups\n\n{}", lines.join("\n"));
        if body.chars().count() > archon_pipeline::ship::MAX_BODY_CHARS / 2 {
            return false;
        }
        record["pr"]["body"] = body.into();
    }
    true
}

fn confirmed_fixes<'a>(
    workspace: &std::path::Path,
    head: &str,
    base: &str,
    reads: &'a [Read],
) -> Result<Option<&'a [String]>, ArchonError> {
    assert!(is_commit_id(head) && is_commit_id(base));
    assert!(workspace.is_absolute());
    let [(_, verdict)] = reads else {
        return Ok(None);
    };
    let same_range = verdict.coverage_error.is_none()
        && rounds::same_commit(&verdict.head, head)
        && verdict
            .base
            .as_deref()
            .is_some_and(|read| rounds::same_commit(read, base));
    Ok(
        (same_range && head != base && History::new(workspace).holds(base, head)?)
            .then_some(&verdict.resolved_findings),
    )
}
