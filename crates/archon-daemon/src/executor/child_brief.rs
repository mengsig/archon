//! Every child delegated beneath a running stage's lead is sent the item's
//! request verbatim as an Archon note the moment Archon sees it created, so
//! no requirement depends on the lead's summary of it. Aether builds the child
//! itself, so the note follows its start rather than prefixing its objective;
//! Aether folds it into the turn the child is in. A child whose objective or
//! instructions already carry the request is sent nothing.

use archon_aether::wire::Command;
use archon_core::aether_ids::AetherAgentId;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::PipelineRunId;
use archon_core::notify::NotificationKind;
use archon_core::queue::QueueItem;
use archon_pipeline::child_brief;
use serde_json::Value;

use super::{late_child, resume};
use crate::context::DaemonContext;
use crate::feed;

/// Send `child`, just delegated by `parent`, its item's request, once. `Err`
/// only while Aether does not answer or the store fails, so the event is
/// handled again; the note's key keeps a repeat from sending it twice.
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
    let item = {
        let store = ctx.store.lock().await;
        let run = store.run(&stage.run)?;
        store.item(&run.item)?
    };
    if item.brief.trim().is_empty() {
        return Ok(());
    }
    let Some(held) = held_child(ctx, child).await? else {
        tracing::info!(%child, "child ended before its request could be sent");
        return Ok(());
    };
    let Some(note) = note_for(&held, &item) else {
        tracing::info!(%child, item = %item.id, "child already holds its item's request");
        return Ok(());
    };
    let key = format!("child-brief:{child}");
    match ctx.backend.send_note(child, &note, &key).await {
        Ok(()) => {
            tracing::info!(%child, item = %item.id, "child sent its item's request");
            Ok(())
        }
        Err(error) if resume::unanswered(&error) || error.is_store() => Err(error),
        Err(refusal) => refused(ctx, child, (&item, stage.run), &refusal).await,
    }
}

/// The note `held` lacks: the request, or for a reviewer that holds it only
/// the order to check it; `None` when it holds all it would be sent.
fn note_for(held: &HeldChild, item: &QueueItem) -> Option<String> {
    assert!(
        !item.brief.trim().is_empty(),
        "an empty request is not sent"
    );
    let reviewer = held.role.eq_ignore_ascii_case(REVIEWER_ROLE);
    let holds = |test: &dyn Fn(&str) -> bool| held.texts.iter().any(|text| test(text));
    if !holds(&|text| child_brief::holds_brief(text, &item.brief)) {
        let note = child_brief::child_brief_note(item.id.as_str(), &item.brief, reviewer);
        return Some(note);
    }
    if reviewer && !holds(&child_brief::holds_reviewer_order) {
        return Some(child_brief::reviewer_order_note(item.id.as_str()));
    }
    None
}

/// A refused note: nothing more for a child that has ended, else the operator
/// is told the live child works from its lead's brief alone.
async fn refused(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    (item, run): (&QueueItem, PipelineRunId),
    refusal: &ArchonError,
) -> Result<(), ArchonError> {
    assert!(
        !resume::unanswered(refusal),
        "an unanswered call is retried"
    );
    if !ctx.backend.is_live(child).await? {
        tracing::info!(%child, %refusal, "child ended before its request was sent");
        return Ok(());
    }
    let text = format!(
        "Archon could not send {child} item {}'s original request ({refusal}); it works \
         from its lead's brief alone",
        item.id
    );
    tracing::warn!(%child, %refusal, "a live child's request was refused");
    feed::notify(
        ctx,
        NotificationKind::Decision,
        text,
        Some(item.id.clone()),
        Some(run),
    )
    .await?;
    Ok(())
}

/// What Aether holds of a child: its role, and its instructions and its
/// task's objective, either of which may already carry the request.
struct HeldChild {
    role: String,
    texts: Vec<String>,
}

/// `None` once Aether no longer knows the child.
async fn held_child(
    ctx: &DaemonContext,
    child: &AetherAgentId,
) -> Result<Option<HeldChild>, ArchonError> {
    let client = ctx.aether.client()?;
    let agent = match client
        .request(Command::GetAgent { id: child.clone() }, "agent")
        .await
    {
        Ok(agent) => agent,
        Err(ArchonError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let text = |value: &Value, pointer: &str| {
        value
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let role = text(&agent, "/role").unwrap_or_default();
    let mut texts: Vec<String> = text(&agent, "/config/instructions").into_iter().collect();
    let task = agent
        .get("current_task")
        .and_then(Value::as_str)
        .and_then(|id| archon_core::aether_ids::AetherTaskId::parse(id).ok());
    if let Some(task) = task {
        match client.request(Command::GetTask { id: task }, "task").await {
            Ok(task) => texts.extend(text(&task, "/objective")),
            // The task ended at once: its instructions are all there is to read.
            Err(ArchonError::NotFound(why)) => tracing::debug!(%child, %why, "child's task gone"),
            Err(error) => return Err(error),
        }
    }
    assert!(texts.len() <= 2, "instructions and an objective at most");
    Ok(Some(HeldChild { role, texts }))
}
