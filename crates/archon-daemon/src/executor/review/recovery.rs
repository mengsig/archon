use archon_core::catalog::StageKind;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::run::{PipelineRun, RecordRepair, StageOutcome, StageRun, Verdict};
use archon_pipeline::Refusal;
use serde_json::{Value, json};

use super::{Capped, Selection, capped_at_completion, reviewers, verified_review};
use crate::context::DaemonContext;
use crate::worktree::{self, daemon_git::DaemonGit};

/// A lead's report can request a repair turn. Only verified review evidence
/// can authorize it, and its repair must still pass every normal gate.
pub(in crate::executor) fn reported(outcome: &StageOutcome) -> Option<&str> {
    let (error, structured) = match outcome {
        StageOutcome::Failed {
            error,
            infra: false,
        } => (error, None),
        StageOutcome::Completed {
            summary,
            structured,
        } => (summary, structured.as_ref()),
        _ => return None,
    };
    if Verdict::states_fail(error, structured)
        || archon_pipeline::review::Claim::of(structured)
            == Some(archon_pipeline::review::Claim::Fail)
    {
        return None;
    }
    let error = error.trim();
    let (prefix, reason) = error.split_once(':')?;
    let mut lines = reason.lines();
    let lead_reason = lines.next()?.trim();
    if lead_reason.is_empty() || !matches!(prefix, "BLOCKED" | "ESCALATE") {
        return None;
    }
    assert!(StageOutcome::ends_run(error));
    if lines.any(|line| StageOutcome::ends_run(line) || line.trim_start().starts_with("FAILED:")) {
        return None;
    }
    let line = lead_reason.to_ascii_lowercase();
    (mentions_record_refusal(&line) || (prefix == "ESCALATE" && mentions_cap_handoff(&line)))
        .then_some(error)
}

fn mentions_record_refusal(line: &str) -> bool {
    assert!(!line.is_empty());
    assert!(!line.contains('\n'));
    let record = [
        "review record",
        "ship record",
        "structured verdict",
        "structured result",
        archon_core::run::REVIEW_NOT_ON_RECORD,
    ]
    .iter()
    .any(|field| line.contains(field));
    let refused = [
        "refus",
        "reject",
        "invalid",
        "malformed",
        "unverified",
        "not accept",
        "not be accept",
        "get the review record accept",
        "not on record",
        "could not submit",
        "couldn't submit",
        "cannot submit",
        "can't submit",
        "unable to submit",
    ]
    .iter()
    .any(|action| line.contains(action));
    record && refused
}

fn mentions_cap_handoff(line: &str) -> bool {
    assert!(!line.is_empty());
    assert!(!line.contains('\n'));
    let capped = [
        "round cap",
        "review cap",
        "review rounds",
        "final confirmation",
    ];
    let handoff = [
        "handoff",
        "record",
        "submit",
        "cannot finish",
        "unable to finish",
    ];
    line.contains("review")
        && capped.iter().any(|word| line.contains(word))
        && handoff.iter().any(|action| line.contains(action))
}

pub(in crate::executor) enum Disposition {
    AsReported,
    Capped(Capped),
    Repair(Box<Repair>),
}

pub(in crate::executor) struct Repair {
    pub stage: StageRun,
    pub run: PipelineRun,
    pub record: Value,
}

pub(in crate::executor) async fn decide(
    ctx: &DaemonContext,
    id: &StageRunId,
) -> Result<Disposition, ArchonError> {
    let Some((stage, run, owed)) = eligible(ctx, id).await? else {
        return Ok(Disposition::AsReported);
    };
    if let Some(capped) = capped_at_completion(ctx, &stage).await? {
        return Ok(Disposition::Capped(capped));
    }
    let Ok(found) = reviewers(ctx, &run, &stage, Selection::Settled, owed, None).await? else {
        return Ok(Disposition::AsReported);
    };
    let Some(review) = found.submission() else {
        return Ok(Disposition::AsReported);
    };
    if !still_committed(&run, &found.head).await? {
        return Ok(Disposition::AsReported);
    }
    let verified = verified_review(&run, &found).await?;
    let record = json!({"commit": verified.head, "tree": verified.tree, "review": review});
    Ok(Disposition::Repair(Box::new(Repair { stage, run, record })))
}

async fn eligible(
    ctx: &DaemonContext,
    id: &StageRunId,
) -> Result<Option<(StageRun, PipelineRun, u32)>, ArchonError> {
    let table = ctx.runs.lock().await;
    let store = ctx.store.lock().await;
    let stage = store.stage_run(id)?;
    if stage.state.is_terminal()
        || stage.aether_agent.is_none()
        || stage.only_reviews == Some(true)
        || stage.record_repair != Some(RecordRepair::Open)
        || super::admission::exhausted(&store, id)?
        || super::super::stall::escalation_marked(&store, &stage.id)?
    {
        return Ok(None);
    }
    let run = store.run(&stage.run)?;
    let Some(spec) = table.drivers.get(&run.id).map(|driver| driver.spec()) else {
        return Ok(None);
    };
    let Some(work) = spec
        .stage(&stage.stage_id)
        .filter(|work| work.kind == StageKind::Work)
    else {
        return Ok(None);
    };
    let owed = spec.owed(work);
    let Some(duty) = owed.review.filter(|duty| duty.reviewers > 0) else {
        return Ok(None);
    };
    assert_eq!(stage.run, run.id);
    Ok(run
        .workspace
        .join(".git")
        .exists()
        .then_some((stage, run, duty.reviewers)))
}

pub(super) async fn still_committed(
    run: &PipelineRun,
    reviewed: &str,
) -> Result<bool, ArchonError> {
    assert!(run.workspace.is_absolute());
    assert!(worktree::stack::is_commit_id(reviewed));
    let (workspace, branch, reviewed) = (
        run.workspace.clone(),
        run.branch.clone(),
        reviewed.to_owned(),
    );
    tokio::task::spawn_blocking(move || {
        Ok(only_evidence_uncommitted(&workspace)?
            && worktree::head(&workspace)?.is_branch(&branch)
            && worktree::commit_id(&workspace, "HEAD")?.as_deref() == Some(reviewed.as_str()))
    })
    .await
    .map_err(|error| ArchonError::io("verify stopped handoff head", std::io::Error::other(error)))?
}

async fn holds_handoff_tree(run: &PipelineRun, record: &Value) -> Result<bool, ArchonError> {
    let reviewed = record
        .get("commit")
        .and_then(Value::as_str)
        .filter(|id| worktree::stack::is_commit_id(id))
        .ok_or_else(|| ArchonError::Corrupt("saved review handoff has no full commit ID".into()))?;
    still_committed(run, reviewed).await
}

fn only_evidence_uncommitted(workspace: &std::path::Path) -> Result<bool, ArchonError> {
    assert!(workspace.is_absolute());
    let status = DaemonGit::sealed_in(workspace)
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])
        .output()?;
    if !status.status.success() {
        return Err(status.failure());
    }
    assert!(status.stdout.is_empty() || status.stdout.ends_with(&[0]));
    let mut entries = status.stdout.split_inclusive(|byte| *byte == 0);
    Ok(entries.all(|entry| {
        entry.starts_with(b"?? .archon/evidence/") || entry.starts_with(b"?? .archon/reports/")
    }))
}

/// The repair can reuse only the daemon's recorded IDs from the immediately
/// preceding handoff, and only before this lead has delegated any new work.
pub(super) async fn source(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    named: &[String],
) -> Result<Result<Option<StageRun>, Refusal>, ArchonError> {
    if stage.record_repair != Some(RecordRepair::Spent) {
        return Ok(Ok(None));
    }
    let stages = ctx.store.lock().await.stage_runs(&stage.run)?;
    let previous = stages.into_iter().find(|previous| {
        previous.stage_id == stage.stage_id
            && previous.fan_index == stage.fan_index
            && previous.attempt.checked_add(1) == Some(stage.attempt)
            && previous.stopped_review_handoff().is_some()
    });
    let Some(previous) = previous else {
        return Ok(Ok(None));
    };
    assert_eq!(previous.stage_id, stage.stage_id);
    assert_eq!(stage.run, previous.run);
    let record = previous
        .stopped_review_handoff()
        .expect("the preceding handoff kept its verified record");
    if !holds_handoff_tree(run, record).await? {
        return Ok(Err(Refusal::work(
            "the worktree no longer holds the clean reviewed commit of the handoff",
        )));
    }
    let saved = archon_pipeline::review::claimed_reviewers(record);
    let matches = saved
        .is_some_and(|ids| ids.len() == named.len() && ids.iter().all(|id| named.contains(id)));
    if !matches
        || !super::rounds::attempt_children(ctx, &stage.id)
            .await?
            .children
            .is_empty()
        || !ctx
            .backend
            .descendants(super::lead_of(stage)?)
            .await?
            .is_empty()
    {
        return Ok(Ok(None));
    }
    Ok(Ok(Some(previous)))
}
