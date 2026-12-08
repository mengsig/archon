use archon_core::error::ArchonError;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{PipelineRun, StageOutcome, StageRun};
use archon_pipeline::review::{self, Verdict};
use archon_pipeline::spec::Owed;
use archon_pipeline::{ShipRecord, ship};
use serde_json::{Value, json};

use super::{Read, ReviewResult, confirm, record::RecordedIds, rounds};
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
    let line = first.to_ascii_lowercase();
    let line = line
        .strip_prefix("blocked: ")
        .or_else(|| line.strip_prefix("escalate: "))
        .unwrap_or(&line);
    let names_review = line.contains("review record")
        || line.contains("structured verdict")
        || line.contains(archon_core::run::REVIEW_NOT_ON_RECORD);
    (line.starts_with("reviewer infrastructure:")
        || line.starts_with("reviewer infrastructure failure")
        || line.starts_with("archon could not count the review of stage")
        || line.starts_with("required review could not be counted")
        || line.starts_with("required final review could not run")
        || names_review && super::recovery::reported(outcome).is_some()
        || line.starts_with("required review record")
            && ["could not", "cannot", "unreadable"]
                .iter()
                .any(|word| line.contains(word)))
    .then_some(first)
}

pub(in crate::executor) async fn recover(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    outcome: &StageOutcome,
    reason: Option<&str>,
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
    let (reason, blockers) = match outage(ctx, run, stage, reason).await? {
        Outage::Clear(reason) => (reason, None),
        // Under roles known open blockers take precedence: a draft lists them.
        Outage::Blocked(reason, open) if super::role_gate::issued(ctx, stage).await? => {
            (reason, Some(open))
        }
        Outage::Blocked(..) | Outage::None => return Ok(None),
    };
    let (summary, record) = match outcome {
        StageOutcome::Completed {
            summary,
            structured: Some(record),
        } if ShipRecord::read(Some(record)).is_ok() => {
            if record["tree"] != committed["tree"] {
                return Ok(None);
            }
            (summary.as_str(), record.clone())
        }
        _ => ("", committed),
    };
    Ok(Some(match blockers {
        Some(open) => draft(summary, record, &reason, open),
        None => completion(summary, record, &reason, false),
    }))
}

/// What Archon's review records say of a review that could not complete.
enum Outage {
    /// No outage on record, or nothing Archon could decide from.
    None,
    /// An outage and no open blocker from a readable review.
    Clear(String),
    /// An outage beside these open blocking findings.
    Blocked(String, Vec<String>),
}

/// Whether the stage's lead was issued the roles review contract.
pub(in crate::executor) async fn roles_issued(
    ctx: &DaemonContext,
    id: &archon_core::id::StageRunId,
) -> Result<bool, ArchonError> {
    let stage = ctx.store.lock().await.stage_run(id)?;
    assert_eq!(&stage.id, id, "the stage asked about");
    super::role_gate::issued(ctx, &stage).await
}

/// Under roles, the outage a lead's failure stands on whatever it said: its work
/// is committed past the base on a clean tree, and Archon's review records hold
/// infrastructure outcomes with no open blocker from a readable review.
pub(in crate::executor) async fn infra_only(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
) -> Result<Option<String>, ArchonError> {
    assert_eq!(stage.run, run.id, "a stage of the run");
    assert!(stage.aether_agent.is_some(), "a lead delegated the review");
    if !super::role_gate::issued(ctx, stage).await? || committed_record(ctx, run).await?.is_none() {
        return Ok(None);
    }
    Ok(match outage(ctx, run, stage, None).await? {
        Outage::Clear(reason) | Outage::Blocked(reason, _) => Some(reason),
        Outage::None => None,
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
                .args(["status", "--porcelain", "--untracked-files=no"])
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
) -> Result<Outage, ArchonError> {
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
    let (reads, broken) = read_reviewers(ctx, stage, &beneath, &tally, explicit).await?;
    let Some(reason) = reason.or(broken) else {
        return Ok(Outage::None);
    };
    let carried = super::carried_reads(ctx, run, stage, lead).await;
    let carried = match carried {
        Ok(carried) if !carried.lost => carried.reads,
        Ok(_) => return Ok(Outage::None),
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
    let head = crate::executor::restatement::corrections::head_of(&run.workspace).await?;
    let unresolved = unresolved(&prior_blockers, &reads, &head);
    if !unresolved.is_empty() {
        return Ok(Outage::Blocked(reason, unresolved));
    }
    if has_blockers(ctx, run, &reads, &carried, explicit).await? {
        let open = open_blockers(&run.workspace, &head, &reads)?;
        return Ok(Outage::Blocked(reason, open));
    }
    Ok(Outage::Clear(reason))
}

/// The earlier attempts' blockers no passing read of `head` resolved, one line each.
fn unresolved(
    prior: &std::collections::BTreeSet<String>,
    reads: &[Read],
    head: &str,
) -> Vec<String> {
    assert!(!head.is_empty(), "a head is checked");
    let resolved = |id: &String| {
        reads.iter().any(|(_, verdict)| {
            verdict.pass
                && rounds::same_commit(head, &verdict.head)
                && verdict.resolved_findings.contains(id)
        })
    };
    let open: Vec<String> = prior
        .iter()
        .filter(|id| !resolved(id))
        .map(|id| format!("{id}: open from an earlier attempt"))
        .collect();
    assert!(open.len() <= prior.len(), "only earlier blockers stay open");
    open
}

/// The blocking findings readable reviews left open at `head`, one line each.
fn open_blockers(
    workspace: &std::path::Path,
    head: &str,
    reads: &[Read],
) -> Result<Vec<String>, ArchonError> {
    let limit = archon_pipeline::contract::REVIEW_ROUND_CAP;
    let decision = super::adaptive_state::decide(workspace, head, reads, limit)?;
    let mut open: Vec<String> = decision
        .open
        .iter()
        .filter(|(_, finding)| finding.blocking)
        .map(|(id, finding)| format!("{id}: {}", finding.description))
        .collect();
    if open.is_empty() {
        open.push("open-blockers: a readable review's blocking finding is unresolved".into());
    }
    assert!(!open.is_empty(), "a blocked outage names its blockers");
    Ok(open)
}

async fn read_reviewers(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
    tally: &rounds::Tally,
    explicit: bool,
) -> Result<(Vec<Read>, Option<String>), ArchonError> {
    let lead = super::lead_of(stage)?;
    let ids = RecordedIds::in_tally(
        &*ctx.store.lock().await,
        stage,
        (&tally.reports, &tally.prior_findings),
        beneath,
    )?;
    let mut reads = tally.reads_for_delivery();
    let mut prior_reads = Vec::new();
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
            Err(error) => {
                broken.get_or_insert_with(|| format!("reviewer {}: {error}", child.agent));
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
    Ok((reads, broken))
}

async fn read_reviewer(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    (ids, beneath, prior): (&RecordedIds, &[Descendant], &[Read]),
    explicit: bool,
) -> Result<Result<Verdict, String>, ArchonError> {
    assert_ne!(child.agent, child.parent);
    assert_eq!(stage.aether_agent.as_ref(), Some(&child.parent));
    let Some(task) = &child.task else {
        return Ok(Err("has no review task".into()));
    };
    let read = if explicit {
        ctx.backend.review_outcome(&child.agent, task).await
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
        let mut result = ReviewResult::VerifiedRound(read, Box::new(verdict), evidenced);
        if let Err(why) = result.after_reads(prior) {
            return Ok(Err(why));
        }
        result
    } else {
        ReviewResult::Task(read)
    };
    let open = super::open_before_reviewer(ctx, (stage, beneath), &child.agent, None);
    super::read_settling(result, (&child.agent, ids), open).await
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

/// The committed `record` delivered as a draft listing the `open` blockers a
/// readable review left, beside the outage `reason`; no fix round follows.
fn draft(summary: &str, mut record: Value, reason: &str, open: Vec<String>) -> StageOutcome {
    assert!(!open.is_empty(), "a draft lists its open blockers");
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let excerpt: String = reason.chars().take(235).collect();
    let note = format!("Review could not be completed: {excerpt}; draft with open blockers");
    let findings = review::CapFindings {
        before_cap: false,
        blockers: open,
        follow_ups: Vec::new(),
        fix_round: false,
    };
    review::record_cap(&mut record, note.clone(), findings);
    assert!(
        review::CapFindings::read(Some(&record)).is_some(),
        "the draft is on record"
    );
    let summary = match summary.trim() {
        "" => note,
        text => format!("{note}\n\n{text}"),
    };
    StageOutcome::Completed {
        summary,
        structured: Some(record),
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
                roles: false,
                reviewers: 1,
                may_skip: false,
                records_verdict: false,
            }),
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
}
