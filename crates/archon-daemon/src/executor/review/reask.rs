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

fn precheck_key(reviewer: &AetherAgentId) -> String {
    format!("review_verdict_asked:{reviewer}")
}

pub(super) async fn ask_at_precheck(
    ctx: &DaemonContext,
    reviewer: &AetherAgentId,
) -> Result<Reply, ArchonError> {
    let key = precheck_key(reviewer);
    let mut store = ctx.store.lock().await;
    if store.kv_get(&key)?.is_some() {
        return Ok(Reply::VerdictCheck(VerdictCheck {
            decision: CheckDecision::Accepted,
            reading: VerdictReading::new((Verdict::Fail, None)),
        }));
    }
    store.kv_set(&key, "asked")?;
    Err(ArchonError::Invalid(ASK.to_owned()))
}

pub(super) async fn once(
    ctx: &DaemonContext,
    reviewer: &Descendant,
    original: StageOutcome,
) -> Result<StageOutcome, ArchonError> {
    let StageOutcome::Completed { structured, .. } = original else {
        unreachable!("only a completed review can be restated");
    };
    if ctx
        .store
        .lock()
        .await
        .kv_get(&precheck_key(&reviewer.agent))?
        .is_some()
    {
        return Ok(failed(structured.as_ref()));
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
            return Ok(failed(structured.as_ref()));
        }
    };
    if let StageOutcome::Completed {
        summary,
        structured: restated,
    } = reply
        && explicit_verdict(&summary).is_ok()
    {
        let coordinates = attribution(structured.as_ref());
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
    Ok(failed(structured.as_ref()))
}

fn attribution(original: Option<&Value>) -> Value {
    let field = |label| original.and_then(|s| s.get(label));
    json!({"head": field("head"), "base": field("base")})
}

fn failed(original: Option<&Value>) -> StageOutcome {
    let mut record = attribution(original);
    record["findings"] = json!([{"blocking": true, "title": "Reviewer did not provide a readable verdict after one request."}]);
    StageOutcome::Completed {
        summary: "VERDICT: FAIL".into(),
        structured: Some(record),
    }
}
