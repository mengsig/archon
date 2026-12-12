//! Adaptive delivery uses the reviewers' current results and the commits they actually read.

use super::*;
use archon_pipeline::contract::REVIEW_ROUND_CAP;

pub(super) enum Round {
    Verified(Verdict),
    PolicyRefused(String),
}

impl Round {
    pub(super) fn head(&self) -> Option<&str> {
        match self {
            Self::Verified(verdict) => verdict.coverage_error.is_none().then_some(&verdict.head),
            Self::PolicyRefused(head) => Some(head),
        }
    }

    fn from_report(report: &Report) -> Option<Self> {
        if let Some(verdict) = report.verdict() {
            return Some(Self::Verified(verdict));
        }
        report
            .reviewed_head()
            .map(|head| Self::PolicyRefused(head.to_owned()))
    }
}

pub(super) type ObservedRound = (String, Round);

/// Check whether `lead` may run reviewer `agent` on the current branch head
/// under its review strategy and persistent budget.
pub async fn adaptive_reviewer_slot(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    agent: &AetherAgentId,
    beneath: &[Descendant],
    owed: usize,
) -> Result<Option<String>, ArchonError> {
    if let Some(reviewer) = confirm::reviewers(lead, beneath).find(|child| &child.agent == agent) {
        crate::pump::review_policy_refusal(ctx, reviewer).await?;
    }
    let (run, strategy) = {
        let store = ctx.store.lock().await;
        (
            store.run(&stage.run)?,
            budget::stage_strategy(&store, stage)?,
        )
    };
    if strategy == archon_core::config::ReviewStrategy::Roles {
        return budget::role_reviewer_slot(ctx, &run, stage, lead, agent, beneath).await;
    }
    let stages = ctx.store.lock().await.stage_runs(&stage.run)?;
    let rounds = adaptive_reads(ctx, stage, beneath).await?;
    let head = super::super::restatement::corrections::head_of(&run.workspace).await?;
    let repair = fresh::pending(&*ctx.store.lock().await, stage)?;
    let previous = confirm::reviewers(lead, beneath).take_while(|c| &c.agent != agent);
    let live = previous
        .filter(|c| c.state == DescendantState::Live)
        .count();
    let follow_up = review::previous_cap_draft(&stages, stage).is_some();
    let limit = if follow_up { 1 } else { REVIEW_ROUND_CAP };
    let heads = || rounds.iter().filter_map(|(_, round)| round.head());
    let state = adaptive_state::decide_with_heads(&run.workspace, &head, &[], heads(), limit)?;
    if follow_up && (state.outside_limit || repair.is_none() && (!rounds.is_empty() || live > 0)) {
        return Ok(Some(
            "The draft follow-up gets one reviewer. Submit the ship record.".into(),
        ));
    }
    if state.outside_limit || state.heads >= REVIEW_ROUND_CAP && repair.is_none() {
        return Ok(Some("Three reviewed heads have used all review rounds. Complete the ship record with remaining findings.".into()));
    }
    if let Some(note) = repair {
        return Ok((note == fresh::EXHAUSTED || live > 0).then_some(note));
    }
    let reviewed_here = heads()
        .filter(|reviewed| rounds::same_commit(&head, reviewed))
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
) -> Result<Result<bool, String>, ArchonError> {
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
        return Ok(Ok(false));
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
            return Ok(Ok(false));
        }
    }
    Ok(Ok(true))
}

pub(super) async fn adaptive_reads(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
) -> Result<Vec<ObservedRound>, ArchonError> {
    Ok(ordered_reads(ctx, stage, beneath).await?.0)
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
) -> Result<(Vec<ObservedRound>, bool), ArchonError> {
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
        .filter_map(|r| Some((r.agent.as_str(), Round::from_report(r)?)))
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
    let mut rounds = Vec::with_capacity(ordered.len());
    for (agent, child) in ordered {
        let verdict = if let Some(stored) = saved.remove(agent) {
            stored
        } else {
            let child = child.expect("a listed or saved reviewer");
            let Some(verdict) = current_round(ctx, stage, child, &rounds).await? else {
                continue;
            };
            verdict
        };
        rounds.push((agent.to_owned(), verdict));
    }
    assert!(saved.is_empty(), "each retained report was placed");
    Ok((rounds, unknown_order))
}

async fn current_round(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    prior: &[ObservedRound],
) -> Result<Option<Round>, ArchonError> {
    let Some(result) = adaptive::result(ctx, stage, child, Some(prior)).await? else {
        return Err(ArchonError::Unavailable(format!(
            "reviewer {} has not settled",
            child.agent
        )));
    };
    Ok(match result {
        ReviewResult::VerifiedRound {
            verdict,
            policy_refused: true,
            ..
        } if verdict.pass => verdict
            .coverage_error
            .is_none()
            .then_some(Round::PolicyRefused(verdict.head)),
        ReviewResult::VerifiedRound { verdict, .. } => Some(Round::Verified(verdict)),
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
    let (rounds, unknown_order) = ordered_reads(ctx, stage, beneath).await?;
    let (reads, reviewed_heads) = delivery_reads(rounds);
    let head = super::super::restatement::corrections::head_of(&run.workspace).await?;
    let stages = ctx.store.lock().await.stage_runs(&stage.run)?;
    let prior = review::previous_cap_draft(&stages, stage);
    let limit = if prior.is_some() { 1 } else { REVIEW_ROUND_CAP };
    let mut decision = adaptive_state::decide_with_heads(
        &run.workspace,
        &head,
        &reads,
        reviewed_heads.iter().map(String::as_str),
        limit,
    )?;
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
    if let Some(refusal) =
        record_pending_trivial(trivial::pending(&run.workspace, &head, &reads)?, &mut cap)
    {
        *found = Err(refusal);
    }
    if let Some(note) = fresh::pending(&*ctx.store.lock().await, stage)? {
        if found.is_ok() {
            *found = Err(Refusal::work(note));
        }
        return Ok(Delivery::Ordinary(None));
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

fn delivery_reads(rounds: Vec<ObservedRound>) -> (Vec<Read>, Vec<String>) {
    let mut reads = Vec::new();
    let mut heads = Vec::with_capacity(rounds.len());
    for (agent, round) in rounds {
        if let Some(head) = round.head() {
            heads.push(head.to_owned());
        }
        if let Round::Verified(verdict) = round {
            reads.push((agent, verdict));
        }
    }
    (reads, heads)
}

fn record_pending_trivial(pending: Vec<String>, cap: &mut review::CapFindings) -> Option<Refusal> {
    if pending.is_empty() {
        return None;
    }
    if cap.before_cap {
        return Some(Refusal::new(
            format!(
                "A subsequent reviewer must verify these trivial commits: {}",
                pending.join(", ")
            ),
            Remedy::FinalReview,
        ));
    }
    for sha in pending {
        let blocker = format!("trivial-{sha}: independently verify trivial commit {sha}");
        if !cap.blockers.contains(&blocker) {
            cap.blockers.push(blocker);
        }
    }
    None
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

/// Record draft delivery findings for role-based verification: at budget
/// exhaustion, or before it when infrastructure failed with known open blockers.
pub(super) fn record_role_draft(
    record: &mut serde_json::Value,
    heads: usize,
    cap: review::CapFindings,
) {
    assert!(!cap.blockers.is_empty(), "a role draft lists open blockers");
    assert!(!cap.fix_round, "role reviews have no fix round");
    let ended = if cap.before_cap {
        "Review ended early"
    } else {
        "Review cap reached"
    };
    let prefix = format!("{ended} after {heads} reviewed head(s); delivered with open findings");
    let note = findings_note(&prefix, &cap);
    review::record_cap(record, note, cap);
}

fn record_findings(record: &mut serde_json::Value, heads: usize, cap: review::CapFindings) {
    assert!(heads >= REVIEW_ROUND_CAP || cap.fix_round || !cap.follow_ups.is_empty());
    let prefix = if cap.fix_round {
        "Draft follow-up".into()
    } else if heads >= REVIEW_ROUND_CAP {
        format!("Review cap reached after {heads} reviewed heads")
    } else {
        format!("{heads} reviewed heads")
    };
    let note = findings_note(&prefix, &cap);
    review::record_cap(record, note, cap);
}

/// The cap note: `prefix`, the ID of every open blocker, then the findings
/// themselves, cut to a bounded length that says when it was cut.
fn findings_note(prefix: &str, cap: &review::CapFindings) -> String {
    const SHOWN_CHARS: usize = 2000;
    assert!(!prefix.is_empty(), "a cap note says why review stopped");
    let ids: Vec<&str> = cap
        .blockers
        .iter()
        .map(|line| line.split_once(": ").map_or(line.as_str(), |(id, _)| id))
        .collect();
    let listed = cap
        .blockers
        .iter()
        .chain(&cap.follow_ups)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    let shown: String = listed.chars().take(SHOWN_CHARS).collect();
    let cut = if shown.len() < listed.len() {
        " [cut: the stage's review record lists every finding in full]"
    } else {
        ""
    };
    let blocking = match ids.is_empty() {
        true => String::new(),
        false => format!(" Open blocking findings: {}.", ids.join(", ")),
    };
    format!("{prefix}.{blocking} Open findings: {shown}{cut}")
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

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(blockers: &[String], before_cap: bool) -> review::CapFindings {
        review::CapFindings {
            before_cap,
            blockers: blockers.to_vec(),
            follow_ups: vec!["F-1: a follow-up".into()],
            fix_round: false,
        }
    }

    #[test]
    fn a_cut_note_still_names_every_open_blocker_and_says_it_was_cut() {
        let blockers = [
            format!("agt_a:1: {}", "x".repeat(2100)),
            "agt_b:2: the last".into(),
        ];
        let note = findings_note("Review cap reached", &cap(&blockers, false));
        assert!(note.starts_with("Review cap reached. Open blocking findings: agt_a:1, agt_b:2."));
        assert!(!note.contains("the last"), "the details are cut");
        assert!(note.ends_with("[cut: the stage's review record lists every finding in full]"));
        let short = findings_note("Review cap reached", &cap(&blockers[1..], false));
        assert!(
            short.ends_with("agt_b:2: the last; F-1: a follow-up"),
            "{short}"
        );
    }

    #[test]
    fn a_role_draft_note_says_whether_the_review_cap_was_reached() {
        let blockers = ["CR-1: still broken".to_owned()];
        for (before_cap, reason) in [(false, "Review cap reached"), (true, "Review ended early")] {
            let mut record = serde_json::json!({});
            record_role_draft(&mut record, 3, cap(&blockers, before_cap));
            let note = record["review"]["archon_cap_note"].as_str().unwrap();
            assert!(
                note.starts_with(&format!("{reason} after 3 reviewed head(s)")),
                "{note}"
            );
            assert!(note.contains("Open blocking findings: CR-1."), "{note}");
        }
    }
}
