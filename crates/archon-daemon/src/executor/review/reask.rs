//! A single keyed request lets the same reviewer clarify an unreadable decision.

use archon_core::aether_ids::AetherAgentId;
use archon_core::config::ReviewStrategy;
use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::protocol::Reply;
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::review::roles::{RoleOutcome, RoleVerdict};
use archon_pipeline::review::{Verdict, explicit_verdict, stated_range};
use base64::prelude::{BASE64_STANDARD_NO_PAD, Engine};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::ReviewResult;
use crate::context::DaemonContext;
use crate::executor::restatement::Submitted;

const ASK: &str = "Restate your decision for the same review. The final non-empty line must be exactly VERDICT: PASS or VERDICT: FAIL. List blockers in structured findings with blocking: true and write FAIL if any exist.";
const ROLE_ASK: &str = "Restate your role verdict for the same review. The final non-empty line must be exactly VERDICT: ACCEPTED, VERDICT: ACCEPTED_WITH_RECOMMENDATIONS, or VERDICT: BLOCKED, with role, outcome, full head and base, and a findings array in the top-level structured argument. For a re-check, list each verified fixed ID in resolved_findings. If replying by message, send exactly two lines: Review result: <that JSON> then VERDICT: <outcome>.";

async fn is_roles_stage(ctx: &DaemonContext, stage: &StageRun) -> Result<bool, ArchonError> {
    let store = ctx.store.lock().await;
    Ok(super::budget::stage_strategy(&store, stage)? == ReviewStrategy::Roles)
}

pub(super) fn precheck_key(reviewer: &AetherAgentId) -> String {
    format!("review_verdict_asked:{reviewer}")
}

/// Whether `reviewer` was already asked to restate its decision while it ran.
pub(super) async fn clarified(
    ctx: &DaemonContext,
    reviewer: &AetherAgentId,
) -> Result<bool, ArchonError> {
    let state = ctx.store.lock().await.kv_get(&precheck_key(reviewer))?;
    assert!(
        state.as_deref().is_none_or(|s| !s.is_empty()),
        "a clarification state says something"
    );
    Ok(state.is_some_and(|s| s == "asked" || s.starts_with("sent:")))
}

async fn evidenced_contract(ctx: &DaemonContext, stage: &StageRun) -> Result<bool, ArchonError> {
    Ok(
        crate::executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?
            .is_some_and(|spawn| spawn.evidenced_reviews),
    )
}

pub(super) async fn checked(
    ctx: &DaemonContext,
    stage: &StageRun,
    summary: &str,
    data: Option<&Value>,
) -> Result<Result<(Verdict, bool), String>, ArchonError> {
    let range = stated_range(data);
    if !evidenced_contract(ctx, stage).await? {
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
    if is_roles_stage(ctx, stage).await? {
        let parsed = RoleVerdict::parse("precheck", sent.summary, sent.structured)
            .map_err(|why| ArchonError::Invalid(format!("{ROLE_ASK} {why}")))?;
        if let Some(why) = parsed.coverage_error {
            return Err(ArchonError::Invalid(format!("{ROLE_ASK} {why}")));
        }
        // It would count as BLOCKED; let the reviewer say so itself.
        let stated = RoleOutcome::from_final_line(sent.summary)
            .or_else(|| RoleOutcome::from_structured(sent.structured));
        if parsed.outcome == RoleOutcome::Blocked && stated.is_some_and(RoleOutcome::is_accepted) {
            return Err(ArchonError::Invalid(format!(
                "{ROLE_ASK} An accepted outcome cannot list blocking findings; return BLOCKED."
            )));
        }
        return Ok(Reply::Ok);
    }
    let (verdict, _) = checked(ctx, stage, sent.summary, sent.structured)
        .await?
        .map_err(|why| ArchonError::Invalid(format!("{ASK} {why}")))?;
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
    assert_eq!(child.state, archon_core::ports::DescendantState::Live);
    if crate::pump::review_policy_refusal(ctx, child)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let task = child.task.as_ref().expect("a reviewer has a task");
    let reader = super::role_read::WorkspaceRoles::of(ctx, stage).await?;
    let roles = reader.is_some();
    let reader = reader.as_ref().map(|r| r as _);
    let read = ctx.backend.review_outcome(&child.agent, task, reader);
    let Some(StageOutcome::Completed {
        summary,
        structured,
    }) = read.await?
    else {
        return Ok(());
    };
    let readable = if roles {
        RoleVerdict::parse(child.agent.as_str(), &summary, structured.as_ref())
            .is_ok_and(|v| v.coverage_error.is_none())
    } else {
        checked(ctx, stage, &summary, structured.as_ref())
            .await?
            .is_ok()
    };
    if readable {
        return Ok(());
    }
    let ask_text = if roles { ROLE_ASK } else { ASK };
    let key = precheck_key(&child.agent);
    let Some(pending) = pending_note(ctx, &key, &summary).await? else {
        return Ok(());
    };
    let delivery = format!("archon:review-verdict:{}:{task}", child.agent);
    match ctx
        .backend
        .send_note(&child.agent, ask_text, &delivery)
        .await
    {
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

/// The clarification note owed to a reviewer under `key`, claimed for `summary`;
/// `None` once it was asked, sent or failed.
async fn pending_note(
    ctx: &DaemonContext,
    key: &str,
    summary: &str,
) -> Result<Option<String>, ArchonError> {
    let mut store = ctx.store.lock().await;
    match store.kv_get(key)? {
        None => {
            let pending = format!("note:{}", fingerprint(summary));
            store.kv_set(key, &pending)?;
            Ok(Some(pending))
        }
        Some(state) if state == "note" || state.starts_with("note:") => Ok(Some(state)),
        Some(state) if state == "asked" || state == "failed" || state.starts_with("sent:") => {
            Ok(None)
        }
        Some(other) => Err(ArchonError::Corrupt(format!(
            "unknown reviewer clarification state {other}"
        ))),
    }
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
