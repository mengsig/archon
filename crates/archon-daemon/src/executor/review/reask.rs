//! A single keyed request lets the same reviewer clarify an unreadable decision.

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::protocol::Reply;
use archon_core::run::StageOutcome;
use archon_core::run::{CheckDecision, Verdict, VerdictCheck, VerdictReading};
use archon_pipeline::review::explicit_verdict;
use serde_json::{Value, json};

use crate::context::DaemonContext;

const ASK: &str = "Restate your decision for the same review. End your final message with VERDICT: PASS or VERDICT: FAIL on its own line. List blockers in structured findings with blocking: true and write FAIL if any exist.";

pub(super) fn precheck_key(reviewer: &AetherAgentId) -> String {
    format!("review_verdict_asked:{reviewer}")
}

pub(super) async fn ask_at_precheck(
    ctx: &DaemonContext,
    reviewer: &AetherAgentId,
    restating: bool,
) -> Result<Reply, ArchonError> {
    let key = precheck_key(reviewer);
    let mut store = ctx.store.lock().await;
    let previous = store.kv_get(&key)?;
    if previous.as_deref() == Some("failed") || previous.is_some() && restating {
        store.kv_set(&key, "failed")?;
        return Ok(Reply::VerdictCheck(VerdictCheck {
            decision: CheckDecision::Final,
            reading: VerdictReading::new((Verdict::Fail, None)),
        }));
    }
    store.kv_set(&key, "asked")?;
    Err(ArchonError::Invalid(ASK.to_owned()))
}

pub(super) async fn ask_while_live(
    ctx: &DaemonContext,
    child: &Descendant,
) -> Result<(), ArchonError> {
    let task = child.task.as_ref().expect("a reviewer has a task");
    let key = precheck_key(&child.agent);
    if let Some(StageOutcome::Completed { summary, .. }) =
        ctx.backend.review_outcome(&child.agent, task).await?
        && explicit_verdict(&summary).is_err()
    {
        {
            let mut store = ctx.store.lock().await;
            match store.kv_get(&key)?.as_deref() {
                Some("asked" | "failed") => return Ok(()),
                Some("note") => {}
                None => store.kv_set(&key, "note")?,
                Some(other) => {
                    return Err(ArchonError::Corrupt(format!(
                        "unknown reviewer clarification state {other}"
                    )));
                }
            }
        }
        let key = format!("archon:review-verdict:{}:{task}", child.agent);
        match ctx.backend.send_note(&child.agent, ASK, &key).await {
            Err(ArchonError::InvalidTransition(_) | ArchonError::NotFound(_)) => (),
            result => result?,
        }
    }
    Ok(())
}

pub(super) fn failed(range: &Value) -> StageOutcome {
    let mut record = range.clone();
    record["findings"] = json!([{"blocking": true, "title": "Reviewer did not provide a readable verdict after one request.", "failure_scenario":"No decision after restatement."}]);
    StageOutcome::Completed {
        summary: "VERDICT: FAIL".into(),
        structured: Some(record),
    }
}
