use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::run::PipelineRun;
use archon_pipeline::review::OpenBlocker;

use super::{
    Carried, CarriedSelection, History, Verdicts, carried_alone, carried_offer, carry_stages,
    coverage, earlier_stages, handoff, moved_off, recovery, resolved_base, whole_review_step,
};
use crate::context::DaemonContext;
use crate::worktree;

/// What a fresh repair lead needs, using the same history its submission can carry.
pub(in crate::executor) async fn repair_advice(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &str,
    owed: u32,
) -> Result<String, ArchonError> {
    assert!(!stage.is_empty());
    assert!(owed > 0);
    let advice = async {
        let stages = earlier_stages(&*ctx.store.lock().await, run, stage, None)?;
        let carried = carry_stages(ctx, run, &stages).await?;
        if let Some(advice) = covered(ctx, run, &carried, owed).await? {
            return Ok(advice);
        }
        missing(ctx, run, &carried, owed).await
    };
    match advice.await {
        Ok(advice) => Ok(advice),
        Err(error) if error.is_store() => Err(error),
        Err(error) => Ok(format!(
            "Review coverage could not be checked: {error}. Use `submit_verdict` to check \
             the committed head before delegating any more review."
        )),
    }
}

async fn covered(
    ctx: &DaemonContext,
    run: &PipelineRun,
    carried: &Carried,
    owed: u32,
) -> Result<Option<String>, ArchonError> {
    assert!(owed > 0);
    assert_eq!(carried.reads.len(), carried.reviewers.len());
    if carried.reads.is_empty() {
        return Ok(None);
    }
    let all = CarriedSelection::All { shipped: None };
    let Ok(found) = carried_alone(ctx, run, carried, all, owed).await? else {
        return Ok(None);
    };
    let Some(review) = carried_offer(ctx, run, carried, &found, owed).await? else {
        return Ok(None);
    };
    let head = &found.head;
    let duty = if recovery::still_committed(run, head).await? {
        format!("Record only: the clean head `{head}` owes 0 whole-change reads and no delta.")
    } else {
        format!(
            "The commit `{head}` has verified coverage. Resolve the worktree changes \
             and precheck the resulting head before delegating any review."
        )
    };
    Ok(Some(format!(
        "{duty} At `{head}`, set `structured.review` to `{review}` and call `submit_verdict`."
    )))
}

pub(super) async fn missing(
    ctx: &DaemonContext,
    run: &PipelineRun,
    carried: &Carried,
    owed: u32,
) -> Result<String, ArchonError> {
    assert!(owed > 0);
    assert_eq!(carried.reads.len(), carried.reviewers.len());
    let resolved = match resolved_base(ctx, run).await? {
        Ok(resolved) => resolved,
        Err(none) => return Ok(none.why),
    };
    let workspace = run.workspace.clone();
    let (carried, objections) = (carried.reads.clone(), carried.objections.clone());
    tokio::task::spawn_blocking(move || {
        let mut history = History::new(&workspace);
        let base = resolved.base();
        let Some(head) = worktree::commit_id(&workspace, "HEAD")? else {
            return Ok("Commit the change and precheck its record before delegating.".into());
        };
        if coverage::fork_points(&workspace, base, &head)?.contains(&head) {
            return Ok(format!(
                "Head `{head}` is the review base. If there is work to ship, commit it \
                 and precheck the new head before delegating."
            ));
        }
        let read = Verdicts {
            named: &[],
            earlier: &[],
            left_out: &objections,
            carried: &carried,
        };
        let (head, placed) = match coverage::place_at(&mut history, base, read, head)? {
            Ok(placed) => placed,
            Err(why) => return Ok(why),
        };
        if let Some(why) = moved_off(resolved.reviewed_pr.as_ref(), &head) {
            return Ok(why);
        }
        let missing = coverage::outstanding(&mut history, &placed, &head, owed)?;
        next_read(&workspace, base, &head, missing)
    })
    .await
    .map_err(|e| ArchonError::io("repair review scope", std::io::Error::other(e)))?
}

fn next_read(
    workspace: &Path,
    base: coverage::Base<'_>,
    head: &str,
    missing: coverage::Missing,
) -> Result<String, ArchonError> {
    assert!(workspace.is_absolute());
    assert!(worktree::stack::is_commit_id(head));
    let (step, blockers) = match missing {
        coverage::Missing::Whole(count, blockers) => {
            let plural = if count == 1 { "" } else { "s" };
            let step = whole_review_step(workspace, base, head, "the outstanding review")?;
            (
                format!("Head `{head}` owes {count} whole-change read{plural}. {step}."),
                blockers,
            )
        }
        coverage::Missing::Delta(base, blockers) => (
            format!(
                "Head `{head}` owes 0 whole-change reads and one delta. Delegate one \
                 reviewer for `git diff {base} {head}`, wait for its result, and name \
                 its agent ID in `structured.review.reviewers` before calling `submit_verdict`."
            ),
            blockers,
        ),
        coverage::Missing::Blocked(refusal) => {
            let blockers = refusal.review_decisions.map_or_else(Vec::new, |d| d.open);
            let why = if blockers.is_empty() {
                refusal.why
            } else {
                finding_list(workspace, &blockers)?
            };
            return Ok(format!(
                "Additional coverage alone cannot settle `{head}`. Address the gate's refusal \
                 and precheck the resulting head before delegating.\n\n{why}"
            ));
        }
    };
    if blockers.is_empty() {
        return Ok(step);
    }
    let list = finding_list(workspace, &blockers)?;
    Ok(format!(
        "{step} Give the first reviewer these findings to verify and report in its `resolved_findings`.\n\n{list}"
    ))
}

fn finding_list(workspace: &Path, blockers: &[OpenBlocker]) -> Result<String, ArchonError> {
    let findings: Vec<_> = blockers
        .iter()
        .map(|blocker| (blocker.id.as_str(), blocker.description.as_str()))
        .collect();
    handoff::findings(workspace, &findings)
}
