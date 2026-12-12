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
    let reason = match outage(ctx, run, stage, reported_reason).await? {
        None => return Ok(None),
        Some(Delivery::Fail(reason)) => return Ok(Some(unreadable_failure(&reason))),
        Some(Delivery::Note(reason)) => reason,
        Some(Delivery::Draft) => unreachable!("the legacy gate delivers no draft"),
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
        (None, Some(reason)) if ledger.records.is_empty() => Delivery::Note(reason.to_owned()),
        (None, _) => return Ok(None),
    };
    if let Delivery::Fail(reason) = &decision {
        return Ok(Some(unreadable_failure(reason)));
    }
    let Some((summary, record)) = ship_payload(outcome, committed) else {
        return Ok(None);
    };
    match decision {
        Delivery::Note(reason) => Ok(Some(completion(summary, record, &reason, false))),
        Delivery::Draft => Ok(Some(draft(&eval, &ledger, summary, record))),
        Delivery::Fail(_) => unreachable!("an unreadable record failed above"),
    }
}

fn draft(
    eval: &RoleEvaluation,
    ledger: &ReviewBudgetLedger,
    summary: &str,
    mut record: Value,
) -> StageOutcome {
    assert!(
        !eval.open_blockers.is_empty(),
        "a draft lists open blockers"
    );
    assert!(record.is_object(), "a ship record is an object");
    let cap = CapFindings {
        before_cap: !eval.exhausted,
        blockers: budget::blocker_lines(eval),
        follow_ups: budget::recommendation_lines(eval),
        fix_round: false,
    };
    adaptive_gate::record_role_draft(&mut record, ledger.reviewed_heads.len(), cap);
    let text = if summary.trim().is_empty() {
        "Delivered with open blocking findings.".to_owned()
    } else {
        summary.to_owned()
    };
    StageOutcome::Completed {
        summary: text,
        structured: Some(record),
    }
}

/// The stage's end when a reviewer's result is unreadable and no readable verdict
/// replaced it: a record fault fails the stage, and the change never ships unreviewed.
pub(in crate::executor) fn unreadable_failure(reason: &str) -> StageOutcome {
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        !reason.is_empty(),
        "the failure names the unreadable record"
    );
    let error = format!(
        "Review record unreadable: {reason}. No readable verdict replaced it, so the change \
         is not delivered unreviewed."
    );
    assert!(
        error.contains("reviewer "),
        "the failure names the reviewer"
    );
    StageOutcome::Failed {
        error,
        infra: false,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Delivery {
    Draft,
    Note(String),
    /// A reviewer's result stayed unreadable: the stage fails, naming it.
    Fail(String),
}

/// How committed work without a passing review is delivered, if at all: a draft or
/// an outage note, or a failed stage while a reviewer's unreadable result stands.
fn roles_delivery(
    ledger: &ReviewBudgetLedger,
    eval: &RoleEvaluation,
    head: &str,
    reported_failure: bool,
) -> Option<Delivery> {
    if let Some(unread) = unreplaced_unreadable(&ledger.records) {
        return Some(Delivery::Fail(unread));
    }
    let delivery = outage_delivery(ledger, eval, head, reported_failure);
    assert!(
        !matches!(delivery, Some(Delivery::Fail(_))),
        "an outage alone never fails the stage"
    );
    delivery
}

/// Known open blockers give a draft; otherwise an infra-only history, or accepts whose
/// needed re-check at `head` met only infrastructure outcomes, deliver with a note.
fn outage_delivery(
    ledger: &ReviewBudgetLedger,
    eval: &RoleEvaluation,
    head: &str,
    reported_failure: bool,
) -> Option<Delivery> {
    assert!(!head.is_empty(), "the committed head is known");
    if !eval.open_blockers.is_empty() {
        let draft = reported_failure || ledger.has_any_infra() || eval.exhausted;
        return draft.then_some(Delivery::Draft);
    }
    if ledger
        .records
        .iter()
        .any(|record| record.kind.policy_refused())
    {
        return None;
    }
    if ledger.has_only_infra() {
        let reason = first_infra_reason(&ledger.records).expect("infra-only history");
        return Some(Delivery::Note(reason));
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
    Some(Delivery::Note(format!(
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
        RoleRecordKind::Infra { reason, .. } => Some(format!("reviewer {}: {reason}", rec.agent)),
        _ => None,
    })
}

/// The first unreadable result no later readable verdict replaced, naming its reviewer
/// and why. A verdict of its role replaces it, or of its reviewer when it named no role.
pub(super) fn unreplaced_unreadable(records: &[RoleReviewRecord]) -> Option<String> {
    records.iter().enumerate().find_map(|(at, unread)| {
        let RoleRecordKind::Infra {
            reason,
            unreadable: true,
        } = &unread.kind
        else {
            return None;
        };
        let replaced = records[at + 1..].iter().any(|later| {
            matches!(later.kind, RoleRecordKind::Verdict { .. })
                && (later.agent == unread.agent
                    || unread.role.is_some() && later.role == unread.role)
        });
        (!replaced).then(|| format!("reviewer {}: {reason}", unread.agent))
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
) -> Result<Option<Delivery>, ArchonError> {
    let lead = super::lead_of(stage)?;
    assert_eq!(stage.run, run.id);
    let (explicit, tally) = {
        let store = ctx.store.lock().await;
        let explicit = crate::executor::issuing_spawn(&store, &stage.id)?
            .is_some_and(|spawn| spawn.explicit_reviews);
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
    let (reads, broken, unread) = match read_reviewers(ctx, stage, &beneath, &tally, explicit).await
    {
        // An unavailable rescan cannot reopen a bounded stop with recorded blockers.
        Err(ArchonError::Unavailable(_)) if tally.stopped_with_blocking_failures() => {
            return Ok(None);
        }
        result => result?,
    };
    if let Some(unread) = unread {
        return Ok(Some(Delivery::Fail(unread)));
    }
    reason = reason.or(broken);
    if reason.is_none() || blocks_outage_delivery(ctx, run, stage, &reads, explicit).await? {
        return Ok(None);
    }
    if let Some(unresolved) = unresolved_head(&run.workspace, &reads)? {
        return Ok(Some(Delivery::Fail(unresolved)));
    }
    Ok(reason.map(Delivery::Note))
}

/// The first read whose head or base names no commit in `workspace`, or whose
/// diff could not be established: it cannot vouch for an outage delivery.
fn unresolved_head(
    workspace: &std::path::Path,
    reads: &[Read],
) -> Result<Option<String>, ArchonError> {
    assert!(
        workspace.is_absolute(),
        "a run workspace is an absolute path"
    );
    for (agent, verdict) in reads {
        assert!(!verdict.head.is_empty(), "a read verdict names its head");
        if let Some(error) = &verdict.coverage_error {
            return Ok(Some(format!("reviewer {agent}: {error}")));
        }
        let commits = std::iter::once(("head", &verdict.head))
            .chain(verdict.base.iter().map(|base| ("base", base)));
        for (what, commit) in commits {
            let spec = format!("{commit}^{{commit}}");
            let ran = DaemonGit::sealed_in(workspace)
                .args(["rev-parse", "--verify", "--quiet", spec.as_str()])
                .output()?;
            if !ran.status.success() {
                return Ok(Some(format!(
                    "reviewer {agent}: {what} {commit} does not resolve to a commit"
                )));
            }
        }
    }
    Ok(None)
}

async fn blocks_outage_delivery(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    reads: &[Read],
    explicit: bool,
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
    if reads
        .iter()
        .chain(&carried)
        .any(|(_, verdict)| verdict.refused_pass())
    {
        return Ok(true);
    }
    has_blockers(ctx, run, reads, &carried, explicit).await
}

async fn read_reviewers(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
    tally: &rounds::Tally,
    explicit: bool,
) -> Result<(Vec<Read>, Option<String>, Option<String>), ArchonError> {
    let lead = super::lead_of(stage)?;
    let ids = RecordedIds::in_tally(
        &*ctx.store.lock().await,
        stage,
        (&tally.reports, &tally.prior_findings),
        beneath,
    )?;
    let mut reads = tally.reads_for_delivery();
    let mut prior_reads = Vec::new();
    let (mut broken, mut unread) = (None, None);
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
        match read_reviewer(ctx, stage, child, (&ids, beneath, &prior_reads), explicit).await? {
            Ok(verdict) => {
                if let Some(saved) = reads
                    .iter_mut()
                    .find(|(agent, _)| agent == child.agent.as_str())
                {
                    saved.1 = verdict;
                } else {
                    reads.push((child.agent.to_string(), verdict));
                }
            }
            Err(Unread::Outage(error)) => {
                broken.get_or_insert_with(|| format!("reviewer {}: {error}", child.agent));
            }
            Err(Unread::Record(why)) => {
                unread.get_or_insert_with(|| format!("reviewer {}: {why}", child.agent));
            }
        }
        if let Some(read) = reads
            .iter()
            .find(|(agent, _)| agent == child.agent.as_str())
        {
            prior_reads.push(read.clone());
        }
    }
    assert!(
        reads
            .iter()
            .all(|(agent, verdict)| !agent.is_empty() && !verdict.head.is_empty())
    );
    Ok((reads, broken, unread))
}

/// Why a reviewer gives no verdict: an outage, or a result it gave that Archon
/// cannot read as one, a record fault that fails the stage.
enum Unread {
    Outage(String),
    Record(String),
}

async fn read_reviewer(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    (ids, beneath, prior): (&RecordedIds, &[Descendant], &[Read]),
    explicit: bool,
) -> Result<Result<Verdict, Unread>, ArchonError> {
    assert_ne!(child.agent, child.parent);
    assert_eq!(stage.aether_agent.as_ref(), Some(&child.parent));
    // Archon asks again only after receiving a result it could not read.
    let asked = super::restate::asked_for_record(ctx, stage, child).await?;
    let unread_restate = |why| {
        Unread::Record(format!(
            "its result was unreadable and its restate gave none ({why})"
        ))
    };
    let read = match reviewer_result(ctx, stage, child, explicit).await? {
        Ok(read) => read,
        Err(why) if asked => return Ok(Err(unread_restate(why))),
        Err(why) => return Ok(Err(Unread::Outage(why))),
    };
    // A reviewer that answered, other than to say it could not run, gave a record.
    let answered = matches!(&read, StageOutcome::Completed { summary, structured }
        if review::unable_to_run(summary, structured.as_ref()).is_none());
    let fault = |why| match (answered, asked) {
        (true, _) => Unread::Record(why),
        (false, true) => unread_restate(why),
        (false, false) => Unread::Outage(why),
    };
    let policy_refused = crate::pump::review_policy_refusal(ctx, child)
        .await?
        .is_some();
    let result = if explicit
        && let StageOutcome::Completed {
            summary,
            structured,
        } = &read
    {
        let (verdict, evidenced) =
            match super::reask::checked(ctx, stage, summary, structured.as_ref()).await? {
                Ok(verdict) => verdict,
                Err(why) => return Ok(Err(fault(why))),
            };
        let mut verdict = verdict;
        verdict.policy_refused = policy_refused;
        let mut result = ReviewResult::VerifiedRound(read, verdict, evidenced);
        if let Err(why) = result.after_reads(prior) {
            return Ok(Err(fault(why)));
        }
        result
    } else if policy_refused {
        ReviewResult::Refused(read)
    } else {
        ReviewResult::Task(read)
    };
    let open = super::open_before_reviewer(ctx, (stage, beneath), &child.agent, None);
    let read = super::read_settling(result, (&child.agent, ids), open).await?;
    Ok(read.map_err(fault))
}

/// The settled `child`'s result as its review reads it; why there is none otherwise.
async fn reviewer_result(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    explicit: bool,
) -> Result<Result<StageOutcome, String>, ArchonError> {
    let Some(task) = &child.task else {
        return Ok(Err("has no review task".into()));
    };
    let read = if explicit {
        let roles = super::role_read::WorkspaceRoles::of(ctx, stage).await?;
        let reader = roles.as_ref().map(|r| r as _);
        ctx.backend.review_outcome(&child.agent, task, reader).await
    } else {
        ctx.backend.task_outcome(task).await
    };
    match read {
        Ok(Some(result)) => Ok(Ok(result)),
        Ok(None) if child.state == DescendantState::Completed => Err(ArchonError::Unavailable(
            format!("reviewer {} is still settling", child.agent),
        )),
        Ok(None) => Ok(Err("stopped before giving a result".into())),
        Err(error) if !error.is_store() => Ok(Err(error.to_string())),
        Err(error) => Err(error),
    }
}

async fn has_blockers(
    ctx: &DaemonContext,
    run: &PipelineRun,
    reads: &[Read],
    carried: &[Read],
    explicit: bool,
) -> Result<bool, ArchonError> {
    let blocking = |(_, verdict): &Read| !verdict.pass && verdict.blocking != Some(0);
    if !reads.iter().chain(carried).any(blocking) {
        return Ok(false);
    }
    assert!(run.workspace.is_absolute());
    if explicit {
        let head = crate::executor::restatement::corrections::head_of(&run.workspace).await?;
        let limit = archon_pipeline::contract::REVIEW_ROUND_CAP;
        let decision = super::adaptive_state::decide(&run.workspace, &head, reads, limit)?;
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
            no_verdict(agent, reason, false)
        }

        /// A reviewer that answered with a result Archon could not read as a verdict.
        fn unread(agent: &str, reason: &str) -> RoleReviewRecord {
            no_verdict(agent, reason, true)
        }

        fn no_verdict(agent: &str, reason: &str, unreadable: bool) -> RoleReviewRecord {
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
                    unreadable,
                },
            }
        }

        fn decide(records: Vec<RoleReviewRecord>, failed: bool) -> Option<Delivery> {
            decide_at(records, B, failed)
        }

        fn decide_at(records: Vec<RoleReviewRecord>, head: &str, failed: bool) -> Option<Delivery> {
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
            let Some(Delivery::Note(reason)) = decide(records, false) else {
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
            assert_eq!(decide(records.clone(), true), Some(Delivery::Draft));
            assert_eq!(decide(records, false), None);
        }

        #[test]
        fn accept_then_infra_then_a_readable_blocker_never_delivers_a_note() {
            let records = vec![
                verdict("agt_1", A, RoleOutcome::Accepted),
                infra("agt_2", "verdict unreadable"),
                verdict("agt_3", B, RoleOutcome::Blocked),
            ];
            assert_eq!(decide(records, false), Some(Delivery::Draft));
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

        /// The 2026-12-11 incident: one malformed resolution shipped risk-high work unreviewed.
        #[test]
        fn a_malformed_resolution_fails_the_stage_instead_of_shipping_unreviewed() {
            let why = archon_pipeline::review::roles::RoleVerdict::parse(
                "agt_cr",
                "VERDICT: ACCEPTED",
                Some(&json!({
                    "role": "code_reviewer", "outcome": "ACCEPTED", "head": B, "base": A,
                    "findings": [],
                    "resolved_findings": [
                        "New restack and refresh constructors clear the acceptance flag and citation."
                    ]
                })),
            )
            .unwrap_err();
            for failed in [false, true] {
                let Some(Delivery::Fail(reason)) = decide(vec![unread("agt_cr", &why)], failed)
                else {
                    panic!("an unreadable resolution must fail the stage")
                };
                assert_eq!(
                    reason,
                    "reviewer agt_cr: resolution \"New restack and refresh constructors clear \
                     the acceptance flag and citation.\" must be a finding ID, `<ID>: \
                     <evidence>`, or an object with `id`"
                );
                let StageOutcome::Failed { error, infra } = unreadable_failure(&reason) else {
                    panic!("an unreadable record is a failure")
                };
                assert!(!infra, "a record fault is no outage");
                assert!(error.starts_with("Review record unreadable: reviewer agt_cr: resolution"));
                assert!(!error.contains("delivered unreviewed;"), "{error}");
            }
        }

        /// The second incident: an unreadable verdict line never ships unreviewed either.
        #[test]
        fn an_unreadable_verdict_line_fails_even_beside_an_outage() {
            let records = vec![
                infra("agt_1", "reviewer timed out"),
                unread("agt_2", "unreadable verdict line"),
            ];
            assert_eq!(
                decide(records, false),
                Some(Delivery::Fail(
                    "reviewer agt_2: unreadable verdict line".into()
                ))
            );
            let records = vec![
                verdict("agt_1", A, RoleOutcome::Accepted),
                unread("agt_2", "unreadable verdict line"),
            ];
            assert_eq!(
                decide(records, false),
                Some(Delivery::Fail(
                    "reviewer agt_2: unreadable verdict line".into()
                )),
                "an accepted head's unreadable re-check never ships the fix unreviewed"
            );
        }

        #[test]
        fn a_malformed_fix_recheck_after_a_blocker_fails_instead_of_a_draft() {
            let records = vec![
                verdict("agt_1", A, RoleOutcome::Blocked),
                unread("agt_2", "unreadable verdict line"),
            ];
            assert_eq!(
                decide(records, false),
                Some(Delivery::Fail(
                    "reviewer agt_2: unreadable verdict line".into()
                ))
            );
        }

        #[test]
        fn only_a_verdict_of_its_role_or_reviewer_replaces_an_unreadable_result() {
            let mut code = unread("agt_cr", "unreadable verdict line");
            code.role = Some(ROLE);
            let mut tester = verdict("agt_t", B, RoleOutcome::Accepted);
            tester.role = Some(VerificationRole::Tester);
            let timeout = infra("agt_cr2", "reviewer timed out");
            let records = [code.clone(), tester, timeout];
            assert_eq!(
                unreplaced_unreadable(&records).as_deref(),
                Some("reviewer agt_cr: unreadable verdict line"),
                "a tester's accept never stands in for the code review"
            );
            let replacement = verdict("agt_cr3", B, RoleOutcome::Accepted);
            assert_eq!(unreplaced_unreadable(&[code.clone(), replacement]), None);
            let earlier = verdict("agt_cr3", A, RoleOutcome::Accepted);
            assert!(
                unreplaced_unreadable(&[earlier, code]).is_some(),
                "only a later verdict replaces it"
            );
            let unnamed = unread("agt_x", "unreadable verdict line");
            let other = verdict("agt_y", B, RoleOutcome::Accepted);
            assert!(unreplaced_unreadable(&[unnamed.clone(), other]).is_some());
            let restated = verdict("agt_x", B, RoleOutcome::Accepted);
            assert_eq!(unreplaced_unreadable(&[unnamed, restated]), None);
        }

        #[test]
        fn an_unreadable_role_result_fails_even_with_no_draft_or_note_owed() {
            let mut qa = unread("agt_qa", "resolution \"prose\" must be a finding ID");
            qa.role = Some(VerificationRole::Qa);
            let records = vec![verdict("agt_cr", B, RoleOutcome::Accepted), qa];
            assert_eq!(
                decide(records, true),
                Some(Delivery::Fail(
                    "reviewer agt_qa: resolution \"prose\" must be a finding ID".into()
                ))
            );
        }

        #[test]
        fn a_restated_readable_verdict_supersedes_its_unreadable_first_answer() {
            let records = vec![
                unread("agt_1", "unreadable verdict line"),
                verdict("agt_1", B, RoleOutcome::Accepted),
            ];
            assert_eq!(decide(records, false), None, "a readable accept is a pass");
        }

        #[test]
        fn infra_only_history_still_delivers_with_its_first_reason() {
            let records = vec![
                infra("agt_1", "stopped before returning a verdict"),
                infra("agt_2", "verdict unreadable"),
            ];
            assert_eq!(
                decide(records, false),
                Some(Delivery::Note(
                    "reviewer agt_1: stopped before returning a verdict".into()
                ))
            );
        }
    }
}
