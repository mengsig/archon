use std::collections::BTreeSet;

use archon_core::error::ArchonError;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{PipelineRun, StageOutcome, StageRun};
use archon_pipeline::review::{self, Verdict};
use archon_pipeline::spec::Owed;
use archon_pipeline::{ShipRecord, ship};
use serde_json::{Value, json};

use super::{confirm, rounds};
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
        } if review::Claim::of(structured.as_ref()) != Some(review::Claim::Fail)
            && !archon_core::run::Verdict::states_fail(summary, structured.as_ref()) =>
        {
            summary
        }
        _ => return None,
    };
    let first = reason.lines().next()?.trim();
    let line = first.to_ascii_lowercase();
    let line = line
        .strip_prefix("blocked: ")
        .or_else(|| line.strip_prefix("escalate: "))
        .unwrap_or(&line);
    let failed = ["could not", "cannot", "unreadable", "unable to"]
        .iter()
        .any(|word| line.contains(word));
    (line.starts_with("reviewer infrastructure")
        || line.starts_with("archon could not count the review of stage")
        || failed
            && [
                "required review record",
                "required review could not be counted",
                "required final review could not run",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix)))
    .then_some(first)
}

pub(in crate::executor) fn refusal_reason(
    owed: Owed,
    checked: &Result<(StageOutcome, Option<super::Verified>), ArchonError>,
) -> Option<String> {
    match checked {
        Err(error) if !error.is_store() => Some(error.to_string()),
        Ok((StageOutcome::Completed { structured, .. }, None)) => {
            let refusal = archon_pipeline::check_records(owed, structured.as_ref()).err()?;
            unreadable_refusal(&refusal.why).then_some(refusal.why)
        }
        _ => None,
    }
}

fn unreadable_refusal(why: &str) -> bool {
    [
        "Aether could not list the agents the lead delegated to:",
        "has a result Aether could not show:",
        "completed reviewer(s) returned a readable verdict",
        "has no readable verdict",
        "carries no readable verdict",
        "carries no structured verdict",
        "carries no `verdict`",
        "its finding is unreadable",
        "REVIEWER INFRASTRUCTURE:",
        "did not complete its task",
        review::UNABLE_REFUSAL,
    ]
    .iter()
    .any(|message| why.contains(message))
}

pub(in crate::executor) async fn recover(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    outcome: &StageOutcome,
    reason: &str,
) -> Result<Option<StageOutcome>, ArchonError> {
    assert_eq!(stage.run, run.id);
    assert!(!reason.trim().is_empty());
    if matches!(outcome, StageOutcome::Completed { structured, .. }
        if ship::no_change_reason(structured.as_ref()).is_some()
            || review::Claim::of(structured.as_ref()) == Some(review::Claim::Fail))
    {
        return Ok(None);
    }
    let Some(committed) = committed_record(ctx, run).await? else {
        return Ok(None);
    };
    if blocking_review(ctx, run, stage).await? {
        return Ok(None);
    }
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
    Ok(Some(completion(summary, record, reason, false)))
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

async fn blocking_review(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
) -> Result<bool, ArchonError> {
    let lead = super::lead_of(stage)?;
    assert_eq!(stage.run, run.id);
    let tally = match rounds::attempt_children(ctx, &stage.id).await {
        Ok(tally) => Some(tally),
        Err(error @ ArchonError::Corrupt(_)) => {
            tracing::warn!(stage = %stage.id, %error, "checking reviewer tasks without the unreadable tally");
            None
        }
        Err(error) => return Err(error),
    };
    if tally.is_some_and(|tally| tally.children.iter().any(|(_, failed)| failed.is_some()))
        || !super::same_run_blockers(&*ctx.store.lock().await, stage)?.is_empty()
    {
        return Ok(true);
    }
    match super::carried_reads(ctx, run, stage, lead).await {
        Ok(carried) if carried.lost || carried.reads.iter().any(|(_, verdict)| !verdict.pass) => {
            return Ok(true);
        }
        Ok(_) => {}
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            tracing::warn!(stage = %stage.id, %error, "prior reviewer results unavailable")
        }
    }
    let beneath = match ctx.backend.descendants(lead).await {
        Ok(beneath) => beneath,
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            tracing::warn!(stage = %stage.id, %error, "could not inspect reviewer tasks");
            return Ok(false);
        }
    };
    for child in confirm::reviewers(lead, &beneath) {
        if reviewer_blocks(ctx, child).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn reviewer_blocks(ctx: &DaemonContext, child: &Descendant) -> Result<bool, ArchonError> {
    assert!(
        child
            .role
            .eq_ignore_ascii_case(archon_core::delegation::REVIEWER_ROLE)
    );
    assert_ne!(child.agent, child.parent);
    if child.state == DescendantState::Live {
        return Ok(true);
    }
    let Some(task) = &child.task else {
        return Ok(false);
    };
    let read = match ctx.backend.review_outcome(&child.agent, task).await {
        Err(error) if !error.is_store() => {
            tracing::warn!(reviewer = %child.agent, %error, "final review text unavailable");
            ctx.backend.task_outcome(task).await
        }
        read => read,
    };
    match read {
        Ok(Some(StageOutcome::Completed {
            summary,
            structured,
        })) => Ok(blocks(&summary, structured.as_ref())),
        Ok(None) => Ok(true),
        Ok(Some(_)) => Ok(false),
        Err(error) if error.is_store() => Err(error),
        Err(error) => {
            tracing::warn!(reviewer = %child.agent, %error, "review task unavailable");
            Ok(false)
        }
    }
}

fn blocks(summary: &str, structured: Option<&Value>) -> bool {
    Verdict::read_result(summary, structured, &BTreeSet::new()).is_ok_and(|verdict| !verdict.pass)
        || review::explicit_verdict(summary) == Ok(false)
        || structured.is_some_and(review::explicit_blocker)
}

pub(in crate::executor) fn completion(
    summary: &str,
    mut record: Value,
    reason: &str,
    verified_pass: bool,
) -> StageOutcome {
    let ship = ShipRecord::read(Some(&record)).expect("a committed build has a ship record");
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(!reason.is_empty());
    let mut excerpt: String = reason.chars().take(235).collect();
    if excerpt.len() < reason.len() {
        excerpt.push('…');
    }
    let note = format!("Review could not be completed: {excerpt}; delivered unreviewed");
    review::record_unreviewed(&mut record, &note, verified_pass);
    record["pr"]["body"] = format!("{note}\n\n{}", ship.body).into();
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
        let checked = Ok((
            StageOutcome::Completed {
                summary: "Implemented and committed.".into(),
                structured: Some(record.clone()),
            },
            None,
        ));
        let reason = refusal_reason(duty(), &checked).expect("review read failed");
        let StageOutcome::Completed {
            summary,
            structured: Some(record),
        } = completion("Implemented and committed.", record, &reason, false)
        else {
            panic!("committed work must complete")
        };
        check_records(duty(), Some(&record)).expect("delivery gate accepts the recorded outage");
        let ship = ShipRecord::read(Some(&record)).unwrap();
        let note = review::unreviewed(Some(&record)).unwrap();
        assert!(note.starts_with("Review could not be completed:"));
        assert!(note.contains("task missing") && note.ends_with("delivered unreviewed"));
        assert!(summary.starts_with(note) && ship.body.starts_with(note));
        assert_eq!((ship.commit.as_str(), ship.tree.as_str()), (HEAD, TREE));
        assert_eq!(ship.checks, ["cargo test"]);
    }

    #[test]
    fn reviewer_fail_with_a_blocking_finding_still_blocks() {
        let failed = json!({
            "verdict": "fail", "head": HEAD,
            "findings": [{"blocking": true, "description": "Empty input panics"}]
        });
        assert!(blocks("VERDICT: FAIL", Some(&failed)));
        assert!(
            Verdict::read_result("VERDICT: FAIL", Some(&failed), &BTreeSet::new())
                .is_ok_and(|verdict| !verdict.pass && verdict.blocking == Some(1))
        );
        let mut record = record();
        review::record_check(&mut record, Some(Err(Refusal::work("Empty input panics"))));
        assert!(check_records(duty(), Some(&record)).is_err());
        let checked = Ok((
            StageOutcome::Completed {
                summary: "Implemented and committed.".into(),
                structured: Some(record),
            },
            None,
        ));
        assert!(refusal_reason(duty(), &checked).is_none());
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
        let checked = Ok((
            StageOutcome::Completed {
                summary: "Implemented and committed.".into(),
                structured: Some(record),
            },
            None,
        ));
        assert!(refusal_reason(duty(), &checked).is_none());
    }
}
