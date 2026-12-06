//! A single keyed request lets the same reviewer clarify an unreadable decision.

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::protocol::Reply;
use archon_core::run::StageOutcome;
use archon_core::run::{CheckDecision, Verdict, VerdictCheck, VerdictReading};
use archon_pipeline::review::explicit_verdict;
use base64::prelude::{BASE64_STANDARD_NO_PAD, Engine};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::context::DaemonContext;
use crate::executor::restatement::Submitted;

const ASK: &str = "Restate your decision for the same review. End your final message with VERDICT: PASS or VERDICT: FAIL on its own line. List blockers in structured findings with blocking: true and write FAIL if any exist.";

pub(super) fn precheck_key(reviewer: &AetherAgentId) -> String {
    format!("review_verdict_asked:{reviewer}")
}

pub(super) async fn precheck(
    ctx: &DaemonContext,
    reviewer: &AetherAgentId,
    sent: Submitted<'_>,
) -> Result<Reply, ArchonError> {
    let key = precheck_key(reviewer);
    let mut store = ctx.store.lock().await;
    let previous = store.kv_get(&key)?;
    if previous.as_deref() != Some("failed") {
        if let Ok(pass) = explicit_verdict(sent.summary) {
            if pass
                && sent
                    .structured
                    .is_some_and(archon_pipeline::review::explicit_blocker)
            {
                return Err(ArchonError::Invalid("This pass lists a blocking finding and will count as FAIL. Call `submit_verdict` again with the corrected verdict.".into()));
            }
            return Ok(Reply::Ok);
        }
        let answered = answered_note(previous.as_deref(), sent.summary)
            || previous.is_some() && sent.restating;
        if !answered {
            store.kv_set(&key, "asked")?;
            return Err(ArchonError::Invalid(ASK.to_owned()));
        }
        store.kv_set(&key, "failed")?;
    }
    Ok(Reply::VerdictCheck(VerdictCheck {
        decision: CheckDecision::Final,
        reading: VerdictReading::new((Verdict::Fail, None)),
    }))
}

fn fingerprint(summary: &str) -> String {
    BASE64_STANDARD_NO_PAD.encode(Sha256::digest(summary.as_bytes()))
}

pub(super) fn answered_note(state: Option<&str>, summary: &str) -> bool {
    state
        .and_then(|s| s.strip_prefix("sent:"))
        .is_some_and(|original| original != fingerprint(summary))
}

pub(super) async fn ask_while_live(
    ctx: &DaemonContext,
    child: &Descendant,
) -> Result<(), ArchonError> {
    let task = child.task.as_ref().expect("a reviewer has a task");
    let Some(StageOutcome::Completed { summary, .. }) =
        ctx.backend.review_outcome(&child.agent, task).await?
    else {
        return Ok(());
    };
    if explicit_verdict(&summary).is_ok() {
        return Ok(());
    }
    let key = precheck_key(&child.agent);
    let pending = {
        let mut store = ctx.store.lock().await;
        match store.kv_get(&key)? {
            None => {
                let pending = format!("note:{}", fingerprint(&summary));
                store.kv_set(&key, &pending)?;
                pending
            }
            Some(state) if state == "note" || state.starts_with("note:") => state,
            Some(state) if state == "asked" || state == "failed" || state.starts_with("sent:") => {
                return Ok(());
            }
            Some(other) => {
                return Err(ArchonError::Corrupt(format!(
                    "unknown reviewer clarification state {other}"
                )));
            }
        }
    };
    let delivery = format!("archon:review-verdict:{}:{task}", child.agent);
    match ctx.backend.send_note(&child.agent, ASK, &delivery).await {
        Err(ArchonError::InvalidTransition(_) | ArchonError::NotFound(_)) => return Ok(()),
        result => result?,
    }
    let mut store = ctx.store.lock().await;
    if store.kv_get(&key)?.as_ref() == Some(&pending) {
        let original = pending
            .strip_prefix("note:")
            .map_or_else(|| fingerprint(&summary), str::to_owned);
        store.kv_set(&key, &format!("sent:{original}"))?;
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
