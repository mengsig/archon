//! Bind an adaptive review's explicit decision to the commit it read, and apply the
//! lead's decision on which findings are follow-ups rather than fixes.

use std::collections::BTreeSet;

use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::review::Verdict;
use archon_queue::Store;
use serde_json::Value;

use super::{ReviewResult, reask};
use crate::context::DaemonContext;

pub(super) async fn result(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
) -> Result<Option<ReviewResult>, ArchonError> {
    let task = reviewer
        .task
        .as_ref()
        .expect("selected reviewer has a task");
    let (summary, structured) = match ctx.backend.review_outcome(&reviewer.agent, task).await {
        Ok(Some(StageOutcome::Completed {
            summary,
            structured,
        })) => (Some(summary), structured),
        Ok(other) => return Ok(other.map(ReviewResult::Task)),
        Err(error)
            if error.is_store()
                || matches!(error, ArchonError::Unavailable(_) | ArchonError::Io { .. })
                || reviewer.state != archon_core::ports::DescendantState::Completed =>
        {
            return Err(error);
        }
        Err(error) => {
            tracing::warn!(agent = %reviewer.agent, %error, "review result unreadable; asking reviewer once");
            (None, None)
        }
    };
    if let Some(text) = summary.as_deref()
        && let Ok((mut verdict, earlier)) =
            reask::checked(ctx, stage, text, structured.as_ref()).await?
    {
        super::fresh::answered(ctx, stage, reviewer).await?;
        let deferred = follow_ups(&*ctx.store.lock().await, stage)?;
        match earlier {
            None => defer(&mut verdict, reviewer.agent.as_str(), &deferred),
            Some(earlier) => defer_relisted(&mut verdict, &deferred, &earlier),
        }
        let outcome = StageOutcome::Completed {
            summary: text.to_owned(),
            structured,
        };
        return Ok(Some(ReviewResult::VerifiedRound(outcome, verdict)));
    }
    let mut range = archon_pipeline::review::stated_range(
        summary.as_deref().unwrap_or(""),
        structured.as_ref(),
    );
    if let Some(data) = &structured {
        for key in ["head", "base"] {
            if let Some(assigned) = data["assigned_range"][key].as_str() {
                range[key] = assigned.into();
            }
        }
    }
    super::fresh::unreachable(ctx, stage, reviewer, range)
        .await
        .map(Some)
}

/// The most finding IDs a lead may defer at once.
const MAX_FOLLOW_UPS: usize = 500;

fn follow_ups_key(stage: &StageRun) -> String {
    format!("review_follow_ups:{}", stage.id)
}

/// Keep the finding IDs the lead's `record` lists in `review.follow_ups`: findings it decided
/// to leave for later, which then block nothing. The first list stays: the decision is frozen.
pub(super) fn record_follow_ups(
    store: &mut Store,
    stage: &StageRun,
    record: &Value,
) -> Result<(), ArchonError> {
    assert!(record.is_object(), "a ship record is an object");
    let Some(listed) = record["review"]["follow_ups"].as_array() else {
        return Ok(());
    };
    let key = follow_ups_key(stage);
    if store.kv_get(&key)?.is_some() {
        return Ok(());
    }
    let ids: Vec<&str> = listed
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .take(MAX_FOLLOW_UPS)
        .collect();
    assert!(ids.len() <= MAX_FOLLOW_UPS);
    let raw = serde_json::to_string(&ids).map_err(|e| ArchonError::Store(e.to_string()))?;
    store.kv_set(&key, &raw)
}

fn follow_ups(store: &Store, stage: &StageRun) -> Result<Vec<String>, ArchonError> {
    let key = follow_ups_key(stage);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("{key}: {e}")))
}

/// Make follow-ups of `agent`'s findings the lead `deferred`, by their stable ID: the one a
/// finding names, else `agent:<1-based position>`.
fn defer(verdict: &mut Verdict, agent: &str, deferred: &[String]) {
    assert!(!agent.is_empty(), "a verdict has its reviewer");
    if deferred.is_empty() {
        return;
    }
    verdict.demote_blockers(|index, finding| {
        let own = format!("{agent}:{}", index + 1);
        let id = finding.id.as_deref().unwrap_or(&own);
        deferred.iter().any(|d| d == id)
    });
}

/// In a check round the lead defers nothing new: only an earlier round's finding it
/// deferred, which the check reviewer lists again under that finding's own ID, stays one.
/// `earlier` excludes the IDs a fix commit names, so a fix-now finding left open blocks.
fn defer_relisted(verdict: &mut Verdict, deferred: &[String], earlier: &BTreeSet<String>) {
    assert!(
        earlier.iter().all(|id| !id.is_empty()),
        "an ID names a finding"
    );
    verdict.demote_blockers(|_, finding| {
        finding
            .id
            .as_ref()
            .is_some_and(|id| earlier.contains(id) && deferred.contains(id))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_fail_whose_every_blocker_the_lead_deferred_passes() {
        let blocker = json!({"blocking": true, "title": "slow path", "path": "a.rs",
                             "line": 3, "failure_scenario": "large input times out"});
        let data =
            json!({"verdict": "fail", "head": "1234567", "findings": [blocker.clone(), blocker]});
        let read = || Verdict::explicit("VERDICT: FAIL", Some(&data)).unwrap();
        let mut one = read();
        defer(&mut one, "agt_r", &["agt_r:1".to_owned()]);
        assert!(
            !one.pass && one.listed_findings[1].blocking,
            "agt_r:2 stays a blocker"
        );
        let mut both = read();
        defer(
            &mut both,
            "agt_r",
            &["agt_r:1".to_owned(), "agt_r:2".to_owned()],
        );
        assert!(both.pass && both.blocking_findings.is_empty(), "{both:?}");
        let mut other = read();
        defer(&mut other, "agt_x", &["agt_r:1".to_owned()]);
        assert!(!other.pass, "another reviewer's ID defers nothing");
    }
}
