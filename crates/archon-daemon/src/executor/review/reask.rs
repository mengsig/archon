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

const ASK: &str = "Restate your decision for the same review. End your final message with VERDICT: PASS or VERDICT: FAIL on its own line. Include any blocking findings.";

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
    if ctx
        .store
        .lock()
        .await
        .kv_get(&precheck_key(&child.agent))?
        .is_some()
    {
        return Ok(());
    }
    if let Some(StageOutcome::Completed { summary, .. }) =
        ctx.backend.review_outcome(&child.agent, task).await?
        && explicit_verdict(&summary).is_err()
    {
        let key = format!("archon:review-verdict:{}:{task}", child.agent);
        match ctx.backend.send_note(&child.agent, ASK, &key).await {
            Err(ArchonError::InvalidTransition(_) | ArchonError::NotFound(_)) => (),
            result => result?,
        }
    }
    Ok(())
}

pub(super) async fn once(
    ctx: &DaemonContext,
    reviewer: &Descendant,
    original: StageOutcome,
) -> Result<StageOutcome, ArchonError> {
    let StageOutcome::Completed {
        summary,
        structured,
    } = original
    else {
        unreachable!("only a completed review can be restated");
    };
    let original_range = archon_pipeline::review::stated_range(&summary, structured.as_ref())
        .map_err(ArchonError::Invalid)?;
    if ctx
        .store
        .lock()
        .await
        .kv_get(&precheck_key(&reviewer.agent))?
        .is_some()
    {
        return Ok(failed(&original_range));
    }
    let task = reviewer
        .task
        .as_ref()
        .expect("a completed reviewer has a task");
    let key = format!("archon:review-verdict:{}:{task}", reviewer.agent);
    let reply = match ctx.backend.send_note(&reviewer.agent, ASK, &key).await {
        Ok(()) => ctx.backend.resumed_outcome(&reviewer.agent, ASK).await,
        Err(error) => Err(error),
    };
    let reply = match reply {
        Ok(Some(reply)) => reply,
        Ok(None) => {
            return Err(ArchonError::Unavailable(format!(
                "waiting for reviewer {} to restate its verdict",
                reviewer.agent
            )));
        }
        Err(error @ (ArchonError::Unavailable(_) | ArchonError::Io { .. })) => return Err(error),
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            tracing::warn!(agent = %reviewer.agent, %error, "reviewer could not restate its decision");
            return Ok(failed(&original_range));
        }
    };
    if let StageOutcome::Completed {
        summary,
        structured: restated,
    } = reply
        && explicit_verdict(&summary).is_ok()
    {
        let coordinates = &original_range;
        let mut record = restated
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        for label in ["head", "base"] {
            if let Some(value) = coordinates.get(label) {
                record.entry(label).or_insert_with(|| value.clone());
            }
        }
        return Ok(StageOutcome::Completed {
            summary,
            structured: Some(Value::Object(record)),
        });
    }
    Ok(failed(&original_range))
}

fn failed(range: &Value) -> StageOutcome {
    let mut record = range.clone();
    record["findings"] = json!([{"blocking": true, "title": "Reviewer did not provide a readable verdict after one request.", "failure_scenario":"No decision after restatement."}]);
    StageOutcome::Completed {
        summary: "VERDICT: FAIL".into(),
        structured: Some(record),
    }
}
