use archon_core::config::ReviewStrategy;
use archon_core::error::ArchonError;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{PipelineRun, StageOutcome, StageRun};
use archon_pipeline::review::roles::{
    ReviewBudgetLedger, RoleEvaluation, RoleRecordKind, RoleReviewRecord, RoleStatus,
};
use archon_pipeline::review::{self, CapFindings, Verdict};
use archon_pipeline::spec::Owed;
use archon_pipeline::{ShipRecord, ship};
use serde_json::{Value, json};

use super::{Read, ReviewResult, adaptive_gate, budget, confirm, record::RecordedIds, rounds};
use crate::context::DaemonContext;
use crate::executor::recover::load_run_vars;
use crate::worktree::{self, daemon_git::DaemonGit, stack};

pub(in crate::executor) fn eligible(stage: &StageRun, owed: Owed) -> bool {
    owed.ship_record
        && owed
            .review
            .is_some_and(|duty| duty.reviewers > 0 && !duty.records_verdict)
        && stage
            .kind
            .is_none_or(|kind| kind == archon_core::catalog::StageKind::Work)
        && stage.only_reviews != Some(true)
        && stage.aether_agent.is_some()
}

pub(in crate::executor) fn reported(outcome: &StageOutcome) -> Option<&str> {
    let reason = match outcome {
        StageOutcome::Failed { error, .. } => error,
        StageOutcome::Completed {
            summary,
            structured,
        } if StageOutcome::ends_run(summary)
            && review::Claim::of(structured.as_ref()) != Some(review::Claim::Fail)
            && !archon_core::run::Verdict::states_fail(summary, structured.as_ref()) =>
        {
            summary
        }
        _ => return None,
    };
    let mut lines = reason.trim().lines();
    let first = lines.next()?.trim();
    if lines.any(|line| StageOutcome::ends_run(line) || line.trim_start().starts_with("FAILED:")) {
        return None;
    }
    let line = normalized_reason(first);
    let names_review = line.contains("review record")
        || line.contains("structured verdict")
        || line.contains(archon_core::run::REVIEW_NOT_ON_RECORD);
    (reports_outage(&line) || names_review && super::recovery::reported(outcome).is_some())
        .then_some(first)
}

fn normalized_reason(reason: &str) -> String {
    let line = reason.to_ascii_lowercase();
    let line = line
        .strip_prefix("blocked: ")
        .or_else(|| line.strip_prefix("escalate: "))
        .unwrap_or(&line);
    line.to_owned()
}

fn reports_outage(line: &str) -> bool {
    line.starts_with("reviewer infrastructure:")
        || line.starts_with("reviewer infrastructure failure")
        || line.starts_with("archon could not count the review of stage")
        || line.starts_with("required review could not be counted")
        || line.starts_with("required final review could not run")
        || line.starts_with("required review record")
            && ["could not", "cannot", "unreadable"]
                .iter()
                .any(|word| line.contains(word))
}

/// Decide recovery from Archon's own review records (with `reported_reason`
/// only as a fallback). Committed work beyond base with a clean tree is
/// required; known open blockers always take precedence over infra-only delivery.
pub(in crate::executor) async fn recover(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    outcome: &StageOutcome,
    reported_reason: Option<&str>,
) -> Result<Option<StageOutcome>, ArchonError> {
    assert_eq!(stage.run, run.id);
    assert!(stage.aether_agent.is_some());
    if matches!(outcome, StageOutcome::Completed { structured, .. }
        if ship::no_change_reason(structured.as_ref()).is_some()
            || review::Claim::of(structured.as_ref()) == Some(review::Claim::Fail))
    {
        return Ok(None);
    }
    let Some(committed) = committed_record(ctx, run).await? else {
        return Ok(None);
    };
    let strategy = budget::stage_strategy(&*ctx.store.lock().await, stage)?;
    if strategy == ReviewStrategy::Roles {
        return recover_roles(ctx, run, stage, outcome, committed, reported_reason).await;
    }
    // A refused handoff needs its own review evidence before it can ship.
    let reported_reason = reported_reason.filter(|reason| {
        super::recovery::reported(outcome).is_none() || reports_outage(&normalized_reason(reason))
    });
    let Some(reason) = outage(ctx, run, stage, reported_reason).await? else {
        return Ok(None);
    };
    let Some((summary, record)) = ship_payload(outcome, committed) else {
        return Ok(None);
    };
    Ok(Some(completion(summary, record, &reason, false)))
}

fn ship_payload(outcome: &StageOutcome, committed: Value) -> Option<(&str, Value)> {
    match outcome {
        StageOutcome::Completed {
            summary,
            structured: Some(record),
        } if ShipRecord::read(Some(record)).is_ok() => {
            if record["tree"] != committed["tree"] {
                return None;
            }
            Some((summary.as_str(), record.clone()))
        }
        _ => Some(("", committed)),
    }
}

async fn recover_roles(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    outcome: &StageOutcome,
    committed: Value,
    reported_reason: Option<&str>,
) -> Result<Option<StageOutcome>, ArchonError> {
    let lead = super::lead_of(stage)?;
    let beneath = ctx.backend.descendants(lead).await?;
    if confirm::reviewers(lead, &beneath).any(|c| c.state == DescendantState::Live) {
        return Ok(None);
    }
    let ledger = budget::sync_role_ledger(ctx, run, stage, &beneath).await?;
    let head = committed["commit"]
        .as_str()
        .expect("committed record has commit");
    let eval = budget::evaluate_at_head(ctx, run, stage, &ledger, head).await?;
    let fallback = reported_reason.and_then(|_| reported(outcome));
    let failed = matches!(outcome, StageOutcome::Failed { .. });
    let decision = match (
        roles_delivery(&ledger, &eval, head, failed || fallback.is_some()),
        fallback,
    ) {
        (Some(decision), _) => decision,
        (None, Some(reason)) if ledger.records.is_empty() => RolesDelivery::Note(reason.to_owned()),
        (None, _) => return Ok(None),
    };
    let Some((summary, mut record)) = ship_payload(outcome, committed) else {
        return Ok(None);
    };
    let RolesDelivery::Note(reason) = decision else {
        let cap = CapFindings {
            before_cap: !eval.exhausted,
            blockers: budget::blocker_lines(&eval),
            follow_ups: budget::recommendation_lines(&eval),
            fix_round: false,
        };
        adaptive_gate::record_role_draft(&mut record, ledger.reviewed_heads.len(), cap);
        let text = if summary.trim().is_empty() {
            "Delivered with open blocking findings.".to_owned()
        } else {
            summary.to_owned()
        };
        return Ok(Some(StageOutcome::Completed {
            summary: text,
            structured: Some(record),
        }));
    };
    Ok(Some(completion(summary, record, &reason, false)))
}

#[derive(Debug, PartialEq, Eq)]
enum RolesDelivery {
    Draft,
    Note(String),
}

/// Known open blockers give a draft; otherwise an infra-only history, or accepts whose
/// needed re-check at `head` met only infrastructure outcomes, deliver with a note.
fn roles_delivery(
    ledger: &ReviewBudgetLedger,
    eval: &RoleEvaluation,
    head: &str,
    reported_failure: bool,
) -> Option<RolesDelivery> {
    assert!(!head.is_empty(), "the committed head is known");
    if !eval.open_blockers.is_empty() {
        let draft = reported_failure || ledger.has_any_infra() || eval.exhausted;
        return draft.then_some(RolesDelivery::Draft);
    }
    if !eval.replacement_roles.is_empty() {
        return None;
    }
    if ledger.has_only_infra() {
        let reason = first_infra_reason(&ledger.records).expect("infra-only history");
        return Some(RolesDelivery::Note(reason));
    }
    // Only a missing re-check is excused: the selected roles all reviewed and none blocks.
    let blocked = eval
        .role_states
        .values()
        .any(|status| matches!(status, RoleStatus::Blocked { .. }));
    if blocked || eval.selection_error.is_some() || eval.roles_needing_recheck.is_empty() {
        return None;
    }
    let accepted = ledger.accepted_then_infra()?;
    let roles: Vec<_> = accepted.roles.iter().map(|role| role.as_str()).collect();
    let infra = first_infra_reason(std::slice::from_ref(accepted.infra))
        .expect("an infrastructure outcome follows the accept");
    Some(RolesDelivery::Note(format!(
        "{} accepted {}; re-check at {} got no readable verdict: {infra}",
        roles.join(", "),
        short(accepted.head),
        short(head),
    )))
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

fn first_infra_reason(records: &[RoleReviewRecord]) -> Option<String> {
    records.iter().find_map(|rec| match &rec.kind {
        RoleRecordKind::Infra { reason } => Some(format!("reviewer {}: {reason}", rec.agent)),
        _ => None,
    })
}

async fn committed_record(
    ctx: &DaemonContext,
    run: &PipelineRun,
) -> Result<Option<Value>, ArchonError> {
    assert!(run.workspace.is_absolute());
    assert!(!run.branch.is_empty());
    if !run.workspace.join(".git").exists() {
        return Ok(None);
    }
    let (title, vars) = {
        let store = ctx.store.lock().await;
        (
            store.item(&run.item)?.title,
            load_run_vars(&store, &run.id)?,
        )
    };
    let Some(base) = vars.get("base_commit").cloned() else {
        return Ok(None);
    };
    let (workspace, branch) = (run.workspace.clone(), run.branch.clone());
    tokio::task::spawn_blocking(move || {
        let git = || DaemonGit::sealed_in(&workspace);
        if !worktree::head(&workspace)?.is_branch(&branch)
            || !git()
                .args(["status", "--porcelain", "--untracked-files=normal"])
                .text()?
                .trim()
                .is_empty()
        {
            return Ok(None);
        }
        let Some(commit) = worktree::commit_id(&workspace, "HEAD")? else {
            return Ok(None);
        };
        let Some(base) = worktree::commit_id(&workspace, &base)? else {
            return Ok(None);
        };
        if git()
            .args(["rev-list", "--count", &format!("{base}..{commit}")])
            .text()?
            .trim()
            == "0"
        {
            return Ok(None);
        }
        let tree = stack::tree_of(&workspace, &commit)?;
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        let title = if title.is_empty() {
            "Deliver committed work".into()
        } else {
            title
        };
        Ok(Some(json!({
            "commit": commit, "tree": tree,
            "pr": {"title": title.chars().take(ship::MAX_TITLE_CHARS).collect::<String>(),
                   "body": "The build committed the change before review stopped."}
        })))
    })
    .await
    .map_err(|e| ArchonError::io("recover committed review work", std::io::Error::other(e)))?
}

async fn outage(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    reported: Option<&str>,
) -> Result<Option<String>, ArchonError> {
    let lead = super::lead_of(stage)?;
    assert_eq!(stage.run, run.id);
    let (explicit, tally) = {
        let store = ctx.store.lock().await;
        let explicit = crate::executor::issuing_spawn(&store, &stage.id)?
            .is_some_and(|spawn| spawn.explicit_reviews);
        if explicit && super::fresh::policy_pending(&store, stage)? {
            return Ok(None);
        }
        (explicit, rounds::load_from(&store, &stage.id))
    };
    let (mut reason, tally) = match tally {
        Ok(tally) => (reported.map(str::to_owned), tally),
        Err(error @ ArchonError::Corrupt(_)) => (Some(error.to_string()), rounds::Tally::default()),
        Err(error) => return Err(error),
    };
    let beneath = match ctx.backend.descendants(lead).await {
        Ok(beneath) => beneath,
        Err(error) if !error.is_store() => {
            reason.get_or_insert_with(|| error.to_string());
            Vec::new()
        }
        Err(error) => return Err(error),
    };
    let scanned = match read_reviewers(ctx, stage, &beneath, &tally, explicit).await {
        // An unavailable rescan cannot reopen a bounded stop with recorded blockers.
        Err(ArchonError::Unavailable(_)) if tally.stopped_with_blocking_failures() => {
            return Ok(None);
        }
        result => result?,
    };
    let Some((reads, broken)) = scanned else {
        return Ok(None);
    };
    reason = reason.or(broken);
    if reason.is_none()
        || blocks_outage_delivery(ctx, run, stage, &reads, explicit.then_some(&tally)).await?
    {
        return Ok(None);
    }
    Ok(reason)
}

async fn blocks_outage_delivery(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    reads: &[Read],
    tally: Option<&rounds::Tally>,
) -> Result<bool, ArchonError> {
    let lead = super::lead_of(stage)?;
    assert_eq!(stage.run, run.id);
    assert!(run.workspace.is_absolute());
    let carried = super::carried_reads(ctx, run, stage, lead).await;
    let carried = match carried {
        Ok(carried) if !carried.lost => carried.reads,
        Ok(_) => return Ok(true),
        Err(error) if !error.is_store() => {
            tracing::warn!(stage = %stage.id, %error, "prior reviewer results unavailable");
            let store = ctx.store.lock().await;
            let earlier = super::earlier_stages(&store, run, stage, lead)?;
            let mut saved = Vec::new();
            for previous in earlier {
                saved.extend(rounds::load_from(&store, &previous.id)?.reads_for_delivery());
            }
            saved
        }
        Err(error) => return Err(error),
    };
    let prior_blockers = super::same_run_blockers(&*ctx.store.lock().await, stage)?;
    if !prior_blockers.is_empty() {
        let head = crate::executor::restatement::corrections::head_of(&run.workspace).await?;
        if !prior_blockers.iter().all(|id| {
            reads.iter().any(|(_, verdict)| {
                verdict.pass
                    && rounds::same_commit(&head, &verdict.head)
                    && verdict.resolved_findings.contains(id)
            })
        }) {
            return Ok(true);
        }
    }
    has_blockers(ctx, run, reads, &carried, tally).await
}

type OutageReads = (Vec<Read>, Option<String>);

async fn read_reviewers(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
    tally: &rounds::Tally,
    explicit: bool,
) -> Result<Option<OutageReads>, ArchonError> {
    let lead = super::lead_of(stage)?;
    let ids = RecordedIds::in_tally(
        &*ctx.store.lock().await,
        stage,
        (&tally.reports, &tally.prior_findings),
        beneath,
    )?;
    let mut reads = tally.reads_for_delivery();
    let Some(retained) = retained_outage_heads(tally, &reads, beneath, explicit) else {
        return Ok(None);
    };
    let mut retained = retained.into_iter().peekable();
    let mut prior_heads = Vec::new();
    let mut broken = None;
    let earlier = tally.earlier.as_deref().unwrap_or_default();
    for child in confirm::reviewers(lead, beneath)
        .filter(|child| !earlier.iter().any(|id| id == child.agent.as_str()))
    {
        if child.state == DescendantState::Live {
            return Err(ArchonError::Unavailable(format!(
                "reviewer {} is still running",
                child.agent
            )));
        }
        let position = tally
            .review_order
            .iter()
            .position(|agent| agent == child.agent.as_str())
            .unwrap_or(tally.review_order.len());
        while retained.peek().is_some_and(|(at, _)| *at < position) {
            prior_heads.push(retained.next().expect("peeked retained head").1);
        }
        match read_reviewer(ctx, stage, child, (&ids, beneath, &prior_heads), explicit).await? {
            Ok(Some(verdict)) => {
                if let Some(saved) = reads
                    .iter_mut()
                    .find(|(agent, _)| agent == child.agent.as_str())
                {
                    saved.1 = verdict;
                } else {
                    reads.push((child.agent.to_string(), verdict));
                }
            }
            Ok(None) => return Ok(None),
            Err(error) => {
                broken.get_or_insert_with(|| format!("reviewer {}: {error}", child.agent));
            }
        }
        if let Some(read) = reads.iter().find(|(agent, verdict)| {
            agent == child.agent.as_str() && verdict.coverage_error.is_none()
        }) {
            prior_heads.push(read.1.head.clone());
        }
    }
    assert!(
        reads
            .iter()
            .all(|(agent, verdict)| !agent.is_empty() && !verdict.head.is_empty())
    );
    Ok(Some((reads, broken)))
}

/// Return saved heads missing from the roster in their original reviewer order.
fn retained_outage_heads(
    tally: &rounds::Tally,
    reads: &[Read],
    beneath: &[Descendant],
    explicit: bool,
) -> Option<Vec<(usize, String)>> {
    if !explicit {
        return Some(Vec::new());
    }
    let mut retained = outage_reviewed_heads(tally, reads)
        .into_iter()
        .filter(|(agent, _)| !beneath.iter().any(|child| child.agent.as_str() == *agent))
        .map(|(agent, head)| {
            let position = tally.review_order.iter().position(|id| id == agent)?;
            Some((position, head.to_owned()))
        })
        .collect::<Option<Vec<_>>>()?;
    retained.sort_by_key(|(at, _)| *at);
    assert!(
        retained
            .iter()
            .all(|(at, head)| *at < tally.review_order.len() && !head.is_empty())
    );
    Some(retained)
}

async fn read_reviewer(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    (ids, beneath, prior): (&RecordedIds, &[Descendant], &[String]),
    explicit: bool,
) -> Result<Result<Option<Verdict>, String>, ArchonError> {
    assert_ne!(child.agent, child.parent);
    assert_eq!(stage.aether_agent.as_ref(), Some(&child.parent));
    let Some(task) = &child.task else {
        return Ok(Err("has no review task".into()));
    };
    let refusal = crate::pump::review_policy_refusal(ctx, child).await?;
    let read = if explicit {
        let roles = super::role_read::WorkspaceRoles::of(ctx, stage).await?;
        let reader = roles.as_ref().map(|r| r as _);
        ctx.backend.review_outcome(&child.agent, task, reader).await
    } else {
        ctx.backend.task_outcome(task).await
    };
    let read = match read {
        Ok(Some(result)) => result,
        Ok(None) if child.state == DescendantState::Completed => {
            return Err(ArchonError::Unavailable(format!(
                "reviewer {} is still settling",
                child.agent
            )));
        }
        Ok(None) => return Ok(Err("stopped before giving a result".into())),
        Err(error) if !error.is_store() => return Ok(Err(error.to_string())),
        Err(error) => return Err(error),
    };
    let result = if explicit
        && let StageOutcome::Completed {
            summary,
            structured,
        } = &read
    {
        let (verdict, evidenced) =
            match super::reask::checked(ctx, stage, summary, structured.as_ref()).await? {
                Ok(verdict) => verdict,
                Err(why) => return Ok(Err(why)),
            };
        let mut result = ReviewResult::VerifiedRound {
            outcome: read,
            verdict,
            evidenced,
            policy_refused: refusal.is_some(),
        };
        if let Err(why) = result.after_heads(prior.iter().map(String::as_str)) {
            return Ok(Err(why));
        }
        if matches!(&result, ReviewResult::VerifiedRound { verdict, policy_refused: true, .. } if verdict.pass)
        {
            return Ok(Ok(None));
        }
        result
    } else {
        ReviewResult::Task(read)
    };
    let open = super::open_before_reviewer(ctx, (stage, beneath), &child.agent, None);
    let mut read = super::read_settling(result, (&child.agent, ids), open).await?;
    // As in the gate, a refused reviewer's blockers count but its pass does not:
    // no resolution it lists, and no fix inferred from it, can clear one.
    if let (Ok(verdict), Some(_)) = (&mut read, &refusal)
        && verdict.pass
    {
        verdict.pass = false;
        verdict.resolved_findings.clear();
    }
    assert!(
        refusal.is_none() || !read.as_ref().is_ok_and(|v| v.pass),
        "a refused reviewer never passes"
    );
    Ok(read.map(Some))
}

async fn has_blockers(
    ctx: &DaemonContext,
    run: &PipelineRun,
    reads: &[Read],
    carried: &[Read],
    tally: Option<&rounds::Tally>,
) -> Result<bool, ArchonError> {
    let blocking = |(_, verdict): &Read| !verdict.pass && verdict.blocking != Some(0);
    if !reads.iter().chain(carried).any(blocking) {
        return Ok(false);
    }
    assert!(run.workspace.is_absolute());
    if let Some(tally) = tally {
        let head = crate::executor::restatement::corrections::head_of(&run.workspace).await?;
        let limit = archon_pipeline::contract::REVIEW_ROUND_CAP;
        let reviewed = outage_reviewed_heads(tally, reads);
        let decision = super::adaptive_state::decide_with_heads(
            &run.workspace,
            &head,
            reads,
            reviewed.into_iter().map(|(_, head)| head),
            limit,
        )?;
        if decision.outside_limit || decision.open.values().any(|finding| finding.blocking) {
            return Ok(true);
        }
        if carried.is_empty()
            && reads
                .iter()
                .filter(|read| blocking(read))
                .all(|(_, verdict)| {
                    verdict.coverage_error.is_none() && !verdict.blocking_findings.is_empty()
                })
        {
            return Ok(false);
        }
    }
    match super::open_list(ctx, run, reads.to_vec(), carried.to_vec()).await? {
        Ok(open) => Ok(!open.is_empty()),
        Err(reason) => {
            tracing::warn!(run = %run.id, %reason, "could not establish that blocking reviews were resolved");
            Ok(true)
        }
    }
}

fn outage_reviewed_heads<'a>(
    tally: &'a rounds::Tally,
    reads: &'a [Read],
) -> Vec<(&'a str, &'a str)> {
    let mut reviewed: Vec<_> = reads
        .iter()
        .filter(|(_, verdict)| verdict.coverage_error.is_none())
        .map(|(agent, verdict)| (agent.as_str(), verdict.head.as_str()))
        .collect();
    let before = reviewed.len();
    reviewed.extend(tally.reports.iter().filter_map(|report| {
        let missing = !reads.iter().any(|(agent, _)| *agent == report.agent);
        if report.pass.is_none() && missing {
            Some((report.agent.as_str(), report.reviewed_head()?))
        } else {
            None
        }
    }));
    if reviewed.len() > before {
        reviewed.sort_by_key(|(agent, _)| {
            tally
                .review_order
                .iter()
                .position(|id| *id == *agent)
                .unwrap_or(usize::MAX)
        });
    }
    reviewed
}

pub(in crate::executor) fn completion(
    summary: &str,
    mut record: Value,
    reason: &str,
    verified_pass: bool,
) -> StageOutcome {
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(!reason.is_empty());
    let mut excerpt: String = reason.chars().take(235).collect();
    if excerpt.len() < reason.len() {
        excerpt.push('…');
    }
    let note = format!("Review could not be completed: {excerpt}; delivered unreviewed");
    review::record_unreviewed(&mut record, &note, verified_pass);
    let summary = if summary.trim().is_empty() {
        note
    } else {
        format!("{note}\n\n{summary}")
    };
    StageOutcome::Completed {
        summary,
        structured: Some(record),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_pipeline::{Refusal, check_records, spec::ReviewDuty};

    const HEAD: &str = "0123456789012345678901234567890123456789";
    const TREE: &str = "1234567890123456789012345678901234567890";

    fn duty() -> Owed {
        Owed {
            ship_record: true,
            review: Some(ReviewDuty {
                explicit_verdict: false,
                reviewers: 1,
                may_skip: false,
                records_verdict: false,
                role_based: false,
            }),
            refuses_review: false,
        }
    }

    fn record() -> Value {
        json!({
            "commit": HEAD, "tree": TREE, "checks": ["cargo test"],
            "pr": {"title": "fix: handle empty input", "body": "Return an empty result."},
            "review": {"verdict": "pass", "reviewers": ["agt_reader"]}
        })
    }

    #[test]
    fn unreadable_review_record_delivers_the_committed_work_with_a_note() {
        let mut record = record();
        review::record_check(
            &mut record,
            Some(Err(Refusal::work(
                "reviewer agt_reader has a result Aether could not show: task missing",
            ))),
        );
        let before = check_records(duty(), Some(&record)).unwrap_err().why;
        assert!(
            before.contains("has a result Aether could not show"),
            "{before}"
        );
        let StageOutcome::Completed {
            summary,
            structured: Some(record),
        } = completion("Implemented and committed.", record, &before, false)
        else {
            panic!("committed work must complete")
        };
        check_records(duty(), Some(&record)).expect("delivery gate accepts the recorded outage");
        let ship = ShipRecord::read(Some(&record)).unwrap();
        let note = review::unreviewed(Some(&record)).unwrap();
        assert!(note.starts_with("Review could not be completed:"));
        assert!(note.contains("task missing") && note.ends_with("delivered unreviewed"));
        assert!(summary.starts_with(note));
        assert_eq!(ship.body, "Return an empty result.");
        assert_eq!((ship.commit.as_str(), ship.tree.as_str()), (HEAD, TREE));
        assert_eq!(ship.checks, ["cargo test"]);
    }

    #[test]
    fn reviewer_fail_with_a_blocking_finding_still_blocks() {
        let failed = json!({
            "verdict": "fail", "head": HEAD,
            "findings": [{"blocking": true, "description": "Empty input panics"}]
        });
        assert!(
            Verdict::read_result(
                "VERDICT: FAIL",
                Some(&failed),
                &std::collections::BTreeSet::new()
            )
            .is_ok_and(|verdict| !verdict.pass && verdict.blocking == Some(1))
        );
        let mut record = record();
        review::record_check(&mut record, Some(Err(Refusal::work("Empty input panics"))));
        assert!(check_records(duty(), Some(&record)).is_err());
    }

    #[test]
    fn passing_review_delivers_without_the_note() {
        let mut record = record();
        review::record_check(
            &mut record,
            Some(Ok(vec![review::Reviewer {
                agent: "agt_reader".into(),
                model: "codex/gpt-6.2-astra".into(),
            }])),
        );
        check_records(duty(), Some(&record)).expect("verified pass can ship");
        assert!(
            review::on_record(Some(&record))
                .unwrap()
                .starts_with("REVIEW: pass")
        );
        assert!(review::unreviewed(Some(&record)).is_none());
        assert!(
            reported(&StageOutcome::Completed {
                summary: "Reviewer infrastructure tests now pass.".into(),
                structured: Some(record),
            })
            .is_none()
        );
    }

    mod roles {
        use super::super::*;
        use archon_core::autonomy::ReviewLevel;
        use archon_pipeline::review::roles::{
            RoleFinding, RoleOutcome, SelectionCheck, VerificationRole, evaluate_role_rounds,
        };

        const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        const ROLE: VerificationRole = VerificationRole::CodeReviewer;

        fn verdict(agent: &str, head: &str, outcome: RoleOutcome) -> RoleReviewRecord {
            let blocking = outcome == RoleOutcome::Blocked;
            RoleReviewRecord {
                agent: agent.into(),
                stage_run: "stg_1".into(),
                role: Some(ROLE),
                model: "codex/model".into(),
                vendor: "codex".into(),
                head: Some(head.into()),
                base: (head == B).then(|| A.into()),
                kind: RoleRecordKind::Verdict {
                    outcome,
                    findings: blocking
                        .then(|| RoleFinding {
                            id: "CR-1".into(),
                            role: ROLE,
                            blocking: true,
                            summary: "empty input panics".into(),
                            location: Some("src/lib.rs:3".into()),
                            evidence: Some("repro".into()),
                            category: None,
                        })
                        .into_iter()
                        .collect(),
                    resolved_findings: Vec::new(),
                    unresolved_findings: Vec::new(),
                    scope_paths: vec!["src/lib.rs".into()],
                },
            }
        }

        fn infra(agent: &str, reason: &str) -> RoleReviewRecord {
            RoleReviewRecord {
                agent: agent.into(),
                stage_run: "stg_1".into(),
                role: None,
                model: "codex/model".into(),
                vendor: "codex".into(),
                head: None,
                base: None,
                kind: RoleRecordKind::Infra {
                    reason: reason.into(),
                },
            }
        }

        fn decide(records: Vec<RoleReviewRecord>, failed: bool) -> Option<RolesDelivery> {
            decide_at(records, B, failed)
        }

        fn decide_at(
            records: Vec<RoleReviewRecord>,
            head: &str,
            failed: bool,
        ) -> Option<RolesDelivery> {
            let mut ledger = ReviewBudgetLedger::default();
            for record in records {
                ledger.record_outcome(record);
            }
            let check = SelectionCheck {
                level: ReviewLevel::Standard,
                touches_code: true,
                multiple_vendors_available: false,
            };
            let ancestor = |a: &str, b: &str| Ok(a == b || (a == A && b == B));
            let eval = evaluate_role_rounds(&ledger, head, check, &[], ancestor, |_, _| {
                Ok(vec!["src/lib.rs".into()])
            })
            .unwrap();
            roles_delivery(&ledger, &eval, head, failed)
        }

        #[test]
        fn accept_then_only_infra_at_the_fix_delivers_with_a_note() {
            let records = vec![
                verdict("agt_1", A, RoleOutcome::Accepted),
                infra("agt_2", "verdict unreadable"),
                infra("agt_3", "cancelled: reviewer infrastructure"),
            ];
            let Some(RolesDelivery::Note(reason)) = decide(records, false) else {
                panic!("accepted work with an infra-only re-check must deliver with a note")
            };
            assert_eq!(
                reason,
                "code_reviewer accepted aaaaaaaaaaaa; re-check at bbbbbbbbbbbb got no \
                 readable verdict: reviewer agt_2: verdict unreadable"
            );
            let StageOutcome::Completed {
                structured: Some(record),
                ..
            } = completion("", super::record(), &reason, false)
            else {
                panic!("a note delivery completes")
            };
            let note = review::unreviewed(Some(&record)).expect("marked not fully reviewed");
            assert!(
                note.contains("accepted aaaaaaaaaaaa") && note.ends_with("delivered unreviewed")
            );
        }

        #[test]
        fn infra_after_an_accept_needing_no_recheck_excuses_nothing() {
            let records = vec![
                verdict("agt_1", A, RoleOutcome::Accepted),
                infra("agt_2", "verdict unreadable"),
            ];
            assert_eq!(decide_at(records, A, true), None);
        }

        #[test]
        fn accept_then_a_readable_blocker_at_the_fix_gives_a_draft() {
            let records = vec![
                verdict("agt_1", A, RoleOutcome::Accepted),
                verdict("agt_2", B, RoleOutcome::Blocked),
            ];
            assert_eq!(decide(records.clone(), true), Some(RolesDelivery::Draft));
            assert_eq!(decide(records, false), None);
        }

        #[test]
        fn accept_then_infra_then_a_readable_blocker_never_delivers_a_note() {
            let records = vec![
                verdict("agt_1", A, RoleOutcome::Accepted),
                infra("agt_2", "verdict unreadable"),
                verdict("agt_3", B, RoleOutcome::Blocked),
            ];
            assert_eq!(decide(records, false), Some(RolesDelivery::Draft));
        }

        #[test]
        fn accept_then_a_readable_accept_at_the_fix_is_a_normal_pass() {
            let records = vec![
                verdict("agt_1", A, RoleOutcome::Accepted),
                verdict("agt_2", B, RoleOutcome::Accepted),
            ];
            assert_eq!(decide(records.clone(), false), None);
            assert_eq!(decide(records, true), None);
        }

        #[test]
        fn infra_only_history_still_delivers_with_its_first_reason() {
            let records = vec![
                infra("agt_1", "stopped before returning a verdict"),
                infra("agt_2", "verdict unreadable"),
            ];
            assert_eq!(
                decide(records, false),
                Some(RolesDelivery::Note(
                    "reviewer agt_1: stopped before returning a verdict".into()
                ))
            );
        }
    }
}
