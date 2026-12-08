//! A single keyed request lets the same reviewer clarify an unreadable decision.

use std::collections::BTreeSet;

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::protocol::Reply;
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::review::{Verdict, explicit_decision, explicit_record, stated_range};
use base64::prelude::{BASE64_STANDARD_NO_PAD, Engine};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::ReviewResult;
use crate::context::DaemonContext;
use crate::executor::restatement::Submitted;

const ASK: &str = "Restate your decision for the same review: end your final message with exactly VERDICT: PASS or VERDICT: FAIL, nothing after it, and put your findings in the record. List blockers in structured findings with blocking: true and write FAIL if any exist.";

pub(super) fn precheck_key(reviewer: &AetherAgentId) -> String {
    format!("review_verdict_asked:{reviewer}")
}

async fn evidenced_contract(ctx: &DaemonContext, stage: &StageRun) -> Result<bool, ArchonError> {
    Ok(
        crate::executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?
            .is_some_and(|spawn| spawn.evidenced_reviews),
    )
}

/// The verdict a reviewer's `summary` and `data` give, and for a check round (a read of a
/// head past one an earlier reviewer read, held to that fix's changed lines) the earlier IDs.
pub(super) async fn checked(
    ctx: &DaemonContext,
    stage: &StageRun,
    summary: &str,
    data: Option<&Value>,
) -> Result<Result<(Verdict, Option<BTreeSet<String>>), String>, ArchonError> {
    let range = stated_range(summary, data);
    if !evidenced_contract(ctx, stage).await? {
        return Ok(Verdict::legacy_explicit(summary, data).map(|v| (v, None)));
    }
    let delta = match super::adaptive_gate::fix_delta(ctx, stage, &range).await? {
        Ok(delta) => delta,
        Err(reason) => return Ok(Err(reason)),
    };
    let record = explicit_record(summary, data);
    let parsed = Verdict::explicit_round(summary, data, delta.is_some()).and_then(|verdict| {
        if let Some(why) = &verdict.coverage_error {
            return Err(why.clone());
        }
        let findings = record.as_ref().map_or(&Value::Null, |s| &s["findings"]);
        // A pass whose record omits `findings` reports none.
        let listed = match findings {
            Value::Array(list) => list.len(),
            Value::Null if verdict.pass => 0,
            _ => return Err("include a findings array (empty for zero findings)".into()),
        };
        if verdict.listed_findings.len() != listed || (!verdict.pass && listed == 0) {
            return Err(
                "a failed review must identify its finding; repair unreadable entries".into(),
            );
        }
        Ok(verdict)
    });
    let Ok(mut verdict) = parsed else {
        return Ok(parsed.map(|v| (v, None)));
    };
    let earlier = match &delta {
        Some(range) => super::fix_delta::hold_to_fix(ctx, stage, range, &mut verdict).await?,
        None => None,
    };
    Ok(Ok((verdict, earlier)))
}

pub(super) async fn precheck(
    ctx: &DaemonContext,
    stage: &StageRun,
    sent: Submitted<'_>,
) -> Result<Reply, ArchonError> {
    let (verdict, _) = checked(ctx, stage, sent.summary, sent.structured)
        .await?
        .map_err(|why| ArchonError::Invalid(format!("{ASK} {why}")))?;
    if !verdict.pass && explicit_decision(sent.summary, sent.structured) == Ok(true) {
        return Err(ArchonError::Invalid("This pass lists a blocking finding. Call `submit_verdict` again with the corrected verdict.".into()));
    }
    Ok(Reply::Ok)
}

fn fingerprint(summary: &str) -> String {
    BASE64_STANDARD_NO_PAD.encode(Sha256::digest(summary.as_bytes()))
}

pub(super) async fn ask_while_live(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
) -> Result<(), ArchonError> {
    let task = child.task.as_ref().expect("a reviewer has a task");
    let Some(StageOutcome::Completed {
        summary,
        structured,
    }) = ctx.backend.review_outcome(&child.agent, task).await?
    else {
        return Ok(());
    };
    if checked(ctx, stage, &summary, structured.as_ref())
        .await?
        .is_ok()
    {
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

pub(super) fn unreadable(reason: &str) -> ReviewResult {
    ReviewResult::Fresh(
        StageOutcome::Failed {
            error: reason.into(),
            infra: true,
        },
        reason.into(),
    )
}
