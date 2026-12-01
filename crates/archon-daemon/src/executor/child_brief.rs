//! Every child delegated beneath a running stage's lead is sent the item's
//! request verbatim as an Archon note the moment Archon sees it created, so
//! no requirement depends on the lead's summary of it. Aether builds the child
//! itself, so the note follows its start rather than prefixing its objective;
//! Aether folds it into the turn the child is in. Archon records each child
//! the note reached, per stage run, and sends a recorded child nothing more.

use archon_aether::wire::Command;
use archon_core::aether_ids::AetherAgentId;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, StageRunId};
use archon_core::notify::NotificationKind;
use archon_core::queue::QueueItem;
use archon_core::run::StageRun;
use archon_pipeline::child_brief;
use serde_json::Value;

use super::{late_child, resume, review};
use crate::context::DaemonContext;
use crate::feed;

/// `kv` prefix of the children of run `run` the request reached.
pub(super) fn delivered_prefix(run: &PipelineRunId) -> String {
    format!("child_brief/{run}/")
}

fn delivered_key(run: &PipelineRunId, stage: &StageRunId, child: &AetherAgentId) -> String {
    format!("{}{stage}/{child}", delivered_prefix(run))
}

/// Send `child`, just delegated by `parent`, its item's request, once per
/// stage run. `Err` only while Aether does not answer or the store fails, so
/// the event is handled again.
pub(crate) async fn brief_new_child(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    parent: &AetherAgentId,
) -> Result<(), ArchonError> {
    assert_ne!(child, parent, "an agent is not its own parent");
    let Some(stage) = late_child::running_stage_of(ctx, parent).await? else {
        return Ok(());
    };
    assert_ne!(
        stage.aether_agent.as_ref(),
        Some(child),
        "a child is not its lead"
    );
    let key = delivered_key(&stage.run, &stage.id, child);
    let (item, workspace) = {
        let store = ctx.store.lock().await;
        if store.kv_get(&key)?.is_some() {
            return Ok(());
        }
        let run = store.run(&stage.run)?;
        (store.item(&run.item)?, run.workspace)
    };
    if item.brief.trim().is_empty() {
        return Ok(());
    }
    let Some(role) = child_role(ctx, child).await? else {
        tracing::info!(%child, "child ended before its request could be sent");
        return Ok(());
    };
    let reviewer = role.eq_ignore_ascii_case(REVIEWER_ROLE);
    let whole = whole_request_at(ctx, &stage, &item, &workspace).await?;
    let note = child_brief::child_brief_note(item.id.as_str(), &item.brief, reviewer, &whole);
    let note_key = format!("child-brief:{}:{child}", stage.id);
    match ctx.backend.send_note(child, &note, &note_key).await {
        Ok(()) => {
            ctx.store
                .lock()
                .await
                .kv_set(&key, &archon_core::now().to_string())?;
            tracing::info!(%child, item = %item.id, reviewer, "child sent its item's request");
            Ok(())
        }
        Err(error) if resume::unanswered(&error) || error.is_store() => Err(error),
        Err(refusal) => refused(ctx, child, (&item, &stage), &refusal).await,
    }
}

/// Where a child reads `item`'s whole request when its note is cut: a file
/// Archon writes in the run's `workspace`, or, when that write fails, the
/// command that prints it, with the lead warned.
async fn whole_request_at(
    ctx: &DaemonContext,
    stage: &StageRun,
    item: &QueueItem,
    workspace: &std::path::Path,
) -> Result<String, ArchonError> {
    let command = format!("the output of `archon queue show {}`", item.id);
    if !child_brief::is_cut(&item.brief) {
        return Ok(command);
    }
    let name = format!("request-{}.txt", item.id);
    match review::write_report(workspace, &name, &item.brief) {
        Ok(()) => {
            let path = workspace.join(".archon/reports").join(&name);
            assert!(path.is_absolute(), "a child in any workspace can read it");
            Ok(path.display().to_string())
        }
        Err(error) => {
            let text = format!(
                "Archon could not write item {}'s whole request to {} ({error}); children \
                 read it with `archon queue show {}`.",
                item.id,
                workspace.display(),
                item.id
            );
            warn_lead(
                ctx,
                stage,
                item,
                &text,
                &format!("request-file:{}", stage.id),
            )
            .await?;
            Ok(command)
        }
    }
}

/// A refused note: a safe skip only for a child Aether confirms ended or no
/// longer knows; for any other, the stage's lead is warned to pass the request on.
async fn refused(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    (item, stage): (&QueueItem, &StageRun),
    refusal: &ArchonError,
) -> Result<(), ArchonError> {
    assert!(
        !resume::unanswered(refusal),
        "an unanswered call is retried"
    );
    if ctx.backend.is_stopped(child).await? {
        tracing::info!(%child, %refusal, "child ended before its request was sent");
        return Ok(());
    }
    tracing::warn!(%child, %refusal, "a child's request was refused");
    let text = format!(
        "Archon could not send {child} item {}'s original request ({refusal}). Give it the \
         request verbatim yourself: it works from your brief alone.",
        item.id
    );
    warn_lead(
        ctx,
        stage,
        item,
        &text,
        &format!("refused:{}:{child}", stage.id),
    )
    .await
}

/// Tell `stage`'s lead `text` as an Archon note; the operator is told
/// instead when the lead cannot take it.
async fn warn_lead(
    ctx: &DaemonContext,
    stage: &StageRun,
    item: &QueueItem,
    text: &str,
    purpose: &str,
) -> Result<(), ArchonError> {
    let lead = stage.aether_agent.as_ref().expect("a running stage's lead");
    assert!(!text.trim().is_empty(), "a warning says what went wrong");
    let key = format!("child-brief-warning:{purpose}");
    let refusal = match ctx.backend.send_note(lead, text, &key).await {
        Ok(()) => return Ok(()),
        Err(error) if resume::unanswered(&error) || error.is_store() => return Err(error),
        Err(refusal) => refusal,
    };
    tracing::warn!(%lead, %refusal, "the lead's request warning was refused");
    let text = format!("{text} The stage's lead {lead} refused this warning ({refusal}).");
    let (item, run) = (Some(item.id.clone()), Some(stage.run.clone()));
    feed::notify(ctx, NotificationKind::Decision, text, item, run).await?;
    Ok(())
}

/// `child`'s role, or `None` once Aether no longer knows it.
async fn child_role(
    ctx: &DaemonContext,
    child: &AetherAgentId,
) -> Result<Option<String>, ArchonError> {
    let client = ctx.aether.client()?;
    let agent = match client
        .request(Command::GetAgent { id: child.clone() }, "agent")
        .await
    {
        Ok(agent) => agent,
        Err(ArchonError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    assert!(agent.is_object(), "Aether answers an agent");
    let role = agent
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(Some(role.to_owned()))
}
