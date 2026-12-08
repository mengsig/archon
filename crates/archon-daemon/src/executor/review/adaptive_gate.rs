//! Adaptive delivery uses the reviewers' current results and the commits they actually read.

use super::*;
use archon_pipeline::contract::REVIEW_ROUND_CAP;

/// Why `agent`, a reviewer the lead just delegated, falls outside the review's allowance,
/// or `None` to let it run. Round one takes as many reviewers as the lead chooses (the level
/// is its minimum), and a check or replacement reviewer always runs: only a reviewer after the
/// last check round, or a second one of a draft's fix round, is refused.
pub(crate) async fn adaptive_reviewer_slot(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    agent: &AetherAgentId,
    beneath: &[Descendant],
    owed: usize,
) -> Result<Option<String>, ArchonError> {
    assert!(owed > 0, "only a stage owing review has reviewer slots");
    assert_ne!(lead, agent, "a lead is not its own reviewer");
    let run = ctx.store.lock().await.run(&stage.run)?;
    let stages = ctx.store.lock().await.stage_runs(&stage.run)?;
    let reads = adaptive_reads(ctx, stage, beneath).await?;
    let head = super::super::restatement::corrections::head_of(&run.workspace).await?;
    if review::previous_cap_draft(&stages, stage).is_some() {
        let previous = confirm::reviewers(lead, beneath).take_while(|c| &c.agent != agent);
        let live = previous
            .filter(|c| c.state == DescendantState::Live)
            .count();
        return Ok((!reads.is_empty() || live > 0)
            .then(|| "The draft follow-up gets one reviewer. Submit the ship record.".into()));
    }
    let children = own_children(lead, beneath);
    let at = children.iter().position(|id| *id == agent);
    if let Some(at) = at
        && fresh::replaces_open(&*ctx.store.lock().await, stage, at)?
    {
        return Ok(None);
    }
    let state = adaptive_state::decide(&run.workspace, &head, &reads, REVIEW_ROUND_CAP)?;
    if state.outside_limit {
        return Ok(Some(format!(
            "{REVIEW_ROUND_CAP} reviewed heads (round one and {} check rounds) have used all review rounds. Complete the ship record with remaining findings.",
            REVIEW_ROUND_CAP - 1
        )));
    }
    Ok(None)
}

/// The resolved `(base, head)` of `range` when it reads only fix commits (a base past every
/// fork point), `None` for a whole-change read, or why the range does not resolve.
pub(super) async fn fix_delta(
    ctx: &DaemonContext,
    stage: &StageRun,
    range: &serde_json::Value,
) -> Result<Result<Option<(String, String)>, String>, ArchonError> {
    let run = ctx.store.lock().await.run(&stage.run)?;
    let resolve = |key: &str| -> Result<Option<String>, ArchonError> {
        let Some(sha) = range[key]
            .as_str()
            .filter(|s| (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            return Ok(None);
        };
        worktree::commit_id(&run.workspace, sha)
    };
    let Some(head) = resolve("head")? else {
        return Ok(Err("the reviewed head does not resolve".into()));
    };
    if range["base"].is_null() {
        return Ok(Ok(None));
    }
    let Some(base) = resolve("base")? else {
        return Ok(Err("the review base does not resolve".into()));
    };
    let mut history = History::new(&run.workspace);
    if base == head || !history.holds(&base, &head)? {
        return Ok(Err(
            "the review base must be a strict ancestor of the head".into()
        ));
    }
    let resolved = base_of(ctx, &run).await?;
    let starts = Base {
        branch: &resolved.branch,
        onto_head: resolved.onto_head.as_deref(),
        merged_from: resolved.merged_from.as_deref(),
    };
    for fork in coverage::fork_points(&run.workspace, starts, &head)? {
        if history.holds(&base, &fork)? {
            return Ok(Ok(None));
        }
    }
    assert!(base != head, "a fix delta reads at least one commit");
    Ok(Ok(Some((base, head))))
}

pub(super) async fn adaptive_reads(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
) -> Result<Vec<Read>, ArchonError> {
    Ok(ordered_reads(ctx, stage, beneath, &[]).await?.0)
}

pub(super) enum Delivery {
    Ordinary(Option<review::CapFindings>),
    Draft,
}

// Coverage can drop a pass when the target advances. Enumerate the attempt before
// reusing any verified verdicts so the coverage selection cannot change the cap.
async fn ordered_reads(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
    verified: &[Read],
) -> Result<(Vec<Read>, bool), ArchonError> {
    let tally = rounds::load_from(&*ctx.store.lock().await, &stage.id)?;
    let earlier = tally.earlier.unwrap_or_default();
    let children = confirm::reviewers(lead_of(stage)?, beneath)
        .filter(|c| c.state == DescendantState::Completed && c.task.is_some())
        .filter(|c| !earlier.iter().any(|id| id == c.agent.as_str()));
    let mut ordered: Vec<_> = children.map(|c| (c.agent.as_str(), Some(c))).collect();
    let mut saved: BTreeMap<_, _> = tally
        .reports
        .iter()
        .filter(|r| !beneath.iter().any(|c| c.agent.as_str() == r.agent))
        .filter_map(|r| Some((r.agent.as_str(), r.verdict()?)))
        .collect();
    let has_missing = !saved.is_empty();
    let mut unknown_order = false;
    if has_missing {
        let positions: BTreeMap<_, _> = tally
            .review_order
            .iter()
            .enumerate()
            .map(|(i, agent)| (agent.as_str(), i))
            .collect();
        let reports = tally.reports.iter().map(|r| r.agent.as_str());
        ordered.splice(
            ..0,
            reports
                .filter(|id| saved.contains_key(id))
                .map(|id| (id, None)),
        );
        unknown_order = saved.keys().any(|id| !positions.contains_key(id));
        if !unknown_order {
            ordered.sort_by_key(|(agent, _)| positions.get(agent).copied().unwrap_or(usize::MAX));
        }
    }
    let mut reads = Vec::with_capacity(ordered.len());
    for (agent, child) in ordered {
        let verdict = if let Some(stored) = saved.remove(agent) {
            stored
        } else if !has_missing
            && let Some((_, verdict)) = verified.iter().find(|(id, _)| id == agent)
        {
            verdict.clone()
        } else {
            let child = child.expect("a listed or saved reviewer");
            let Some(verdict) = current_verdict(ctx, stage, child).await? else {
                continue;
            };
            verdict
        };
        reads.push((agent.to_owned(), verdict));
    }
    assert!(saved.is_empty(), "each retained report was placed");
    Ok((reads, unknown_order))
}

async fn current_verdict(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
) -> Result<Option<Verdict>, ArchonError> {
    let Some(result) = adaptive::result(ctx, stage, child).await? else {
        return Err(ArchonError::Unavailable(format!(
            "reviewer {} has not settled",
            child.agent
        )));
    };
    Ok(match result {
        ReviewResult::VerifiedRound(_, verdict) => Some(verdict),
        _ => None,
    })
}

pub(super) async fn record_delivery(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    beneath: &[Descendant],
    shipped: Option<&str>,
    found: &mut Finding,
    record: &mut serde_json::Value,
) -> Result<Delivery, ArchonError> {
    let verified = found.as_ref().map_or(&[][..], |pass| pass.reads.as_slice());
    let (reads, unknown_order) = ordered_reads(ctx, stage, beneath, verified).await?;
    let head = super::super::restatement::corrections::head_of(&run.workspace).await?;
    let stages = ctx.store.lock().await.stage_runs(&stage.run)?;
    let prior = review::previous_cap_draft(&stages, stage);
    let limit = if prior.is_some() { 1 } else { REVIEW_ROUND_CAP };
    let mut decision = adaptive_state::decide(&run.workspace, &head, &reads, limit)?;
    decision.outside_limit |= unknown_order && decision.exceeded;
    if decision.outside_limit {
        *found = Err(Refusal::work(
            "The branch head is outside the permitted review rounds.",
        ));
    }
    let capped = prior.is_some() || decision.heads >= REVIEW_ROUND_CAP;
    let heads = decision.heads;
    let mut cap = delivery_findings(&run.workspace, &head, &reads, prior, decision)?;
    cap.before_cap = !capped;
    let pending = trivial::pending(&run.workspace, &head, &reads)?;
    if capped {
        for sha in pending {
            let blocker = format!("trivial-{sha}: independently verify trivial commit {sha}");
            if !cap.blockers.contains(&blocker) {
                cap.blockers.push(blocker);
            }
        }
    } else if !pending.is_empty() {
        let why = format!(
            "A subsequent reviewer must verify these trivial commits: {}",
            pending.join(", ")
        );
        *found = Err(Refusal::new(why, Remedy::FinalReview));
    }
    if !capped {
        let spent = incomplete(ctx, stage, beneath, (&run.workspace, &head), shipped).await?;
        if let Some(why) = spent {
            record_incomplete(record, cap, why);
            return Ok(Delivery::Draft);
        }
        let open = fresh::open_request(&*ctx.store.lock().await, stage)?;
        if found.is_ok()
            && let Some(note) = open
        {
            *found = Err(Refusal::work(note));
        }
    }
    if found.is_ok() && cap.blockers.is_empty() {
        let publish = cap.fix_round || !cap.follow_ups.is_empty();
        return Ok(Delivery::Ordinary(publish.then_some(cap)));
    }
    if !capped || cap.blockers.is_empty() {
        return Ok(Delivery::Ordinary(None));
    }
    if let Some(tree) = shipped
        && coverage::holds_tree(&run.workspace, &head, tree)?.is_err()
    {
        return Ok(Delivery::Ordinary(None));
    }
    record_findings(record, heads, cap);
    Ok(Delivery::Draft)
}

/// Why the review cannot complete, when a reviewer's verdict stayed unreadable and its
/// replacement was spent with none still reading: the `shipped` tree at `head` goes out as a draft.
async fn incomplete(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
    (workspace, head): (&std::path::Path, &str),
    shipped: Option<&str>,
) -> Result<Option<String>, ArchonError> {
    assert!(is_commit_id(head), "the branch head is a commit");
    let Some(why) = fresh::spent(&*ctx.store.lock().await, stage)? else {
        return Ok(None);
    };
    let reading = confirm::reviewers(lead_of(stage)?, beneath);
    if reading
        .into_iter()
        .any(|c| c.state == DescendantState::Live)
    {
        return Ok(None);
    }
    let Some(tree) = shipped else {
        return Ok(None);
    };
    if coverage::holds_tree(workspace, head, tree)?.is_err() {
        return Ok(None);
    }
    assert!(!why.is_empty(), "a spent request says why");
    Ok(Some(why))
}

/// Record a review that could not complete: every open finding becomes a listed item of the
/// draft, so no fix round follows, and the reason leads the list.
fn record_incomplete(record: &mut serde_json::Value, mut cap: review::CapFindings, why: String) {
    cap.unreviewed = true;
    let open = std::mem::take(&mut cap.blockers);
    cap.follow_ups.splice(0..0, open);
    cap.follow_ups
        .insert(0, format!("review-incomplete: {why}"));
    let note = format!(
        "Review incomplete: {why}. Open items: {}",
        cap.follow_ups[1..].join("; ")
    );
    assert!(cap.blockers.is_empty() && cap.unreviewed);
    review::record_cap(record, note.chars().take(2000).collect(), cap);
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
        if !decision.outside_limit
            && let Some(resolved) = confirmed_fixes(workspace, head, base, reads)?
        {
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

fn confirmed_fixes<'a>(
    workspace: &std::path::Path,
    head: &str,
    base: &str,
    reads: &'a [Read],
) -> Result<Option<&'a [String]>, ArchonError> {
    assert!(is_commit_id(head) && is_commit_id(base));
    assert!(workspace.is_absolute());
    let mut current = reads
        .iter()
        .filter(|(_, read)| rounds::same_commit(&read.head, head));
    let Some((_, verdict)) = current.next() else {
        return Ok(None);
    };
    if current.next().is_some() {
        return Ok(None);
    }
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
