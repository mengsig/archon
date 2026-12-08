//! A single keyed request lets the same reviewer clarify an unreadable decision.

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::protocol::Reply;
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::review::{Verdict, explicit_verdict, stated_range};
use base64::prelude::{BASE64_STANDARD_NO_PAD, Engine};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::ReviewResult;
use crate::context::DaemonContext;
use crate::executor::restatement::Submitted;

const ROLE_ASK: &str = "Restate your decision for the same review. The final non-empty line must be exactly VERDICT: ACCEPTED, VERDICT: ACCEPTED_WITH_RECOMMENDATIONS or VERDICT: BLOCKED. Name your `role` in `structured` and list findings with `id`, `title`, `blocking` and `path` with `line` or `evidence`.";

const ASK: &str = "Restate your decision for the same review. The final non-empty line must be exactly VERDICT: PASS or VERDICT: FAIL. List blockers in structured findings with blocking: true and write FAIL if any exist.";

pub(super) fn precheck_key(reviewer: &AetherAgentId) -> String {
    format!("review_verdict_asked:{reviewer}")
}

/// The review contract the stage's lead was issued: (evidenced, roles).
async fn contract(ctx: &DaemonContext, stage: &StageRun) -> Result<(bool, bool), ArchonError> {
    let spawn = crate::executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?;
    Ok(spawn.map_or((false, false), |spawn| {
        (spawn.evidenced_reviews, spawn.role_reviews)
    }))
}

/// What a reviewer asked to restate its decision is told.
async fn ask(ctx: &DaemonContext, stage: &StageRun) -> Result<&'static str, ArchonError> {
    Ok(match contract(ctx, stage).await?.1 {
        true => ROLE_ASK,
        false => ASK,
    })
}

pub(super) async fn checked(
    ctx: &DaemonContext,
    stage: &StageRun,
    summary: &str,
    data: Option<&Value>,
) -> Result<Result<(Verdict, bool), String>, ArchonError> {
    let range = stated_range(data);
    let (evidenced, roles) = contract(ctx, stage).await?;
    // A role's read is whole as stated: no later-round re-reading applies to it.
    if roles {
        return Ok(Verdict::role_read(summary, data).map(|v| (v, false)));
    }
    if !evidenced {
        return Ok(Verdict::legacy_explicit(summary, data).map(|v| (v, false)));
    }
    let later = match super::adaptive_gate::is_fix_delta(ctx, stage, &range).await? {
        Ok(later) => later,
        Err(reason) => return Ok(Err(reason)),
    };
    let parsed = Verdict::explicit_round(summary, data, later).and_then(|verdict| {
        if let Some(why) = &verdict.coverage_error {
            return Err(why.clone());
        }
        let Some(list) = data.and_then(|s| s["findings"].as_array()) else {
            return Err("include a findings array (empty for zero findings)".into());
        };
        if verdict.listed_findings.len() != list.len() || (!verdict.pass && list.is_empty()) {
            return Err(
                "a failed review must identify its finding; repair unreadable entries".into(),
            );
        }
        Ok(verdict)
    });
    Ok(parsed.map(|v| (v, true)))
}

pub(super) async fn precheck(
    ctx: &DaemonContext,
    stage: &StageRun,
    sent: Submitted<'_>,
) -> Result<Reply, ArchonError> {
    let asked = ask(ctx, stage).await?;
    let (verdict, _) = checked(ctx, stage, sent.summary, sent.structured)
        .await?
        .map_err(|why| ArchonError::Invalid(format!("{asked} {why}")))?;
    if !verdict.pass && explicit_verdict(sent.summary) == Ok(true) {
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
    let asked = ask(ctx, stage).await?;
    match ctx.backend.send_note(&child.agent, asked, &delivery).await {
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
