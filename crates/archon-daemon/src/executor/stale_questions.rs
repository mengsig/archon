//! Closing questions whose asker or item can no longer use an answer. Gates,
//! merge and authority confirmations and reopen questions close elsewhere.

use std::collections::HashSet;

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::QuestionId;
use archon_core::notify::Question;
use archon_core::protocol::QueueStateKind;

use super::acceptance;
use crate::context::DaemonContext;

/// How far back an item's transitions are searched for a cancellation.
const TRANSITIONS: usize = 1000;

pub(super) async fn close(ctx: &DaemonContext) -> Result<(), ArchonError> {
    // An answer is routed and recorded under `answering`, so none is in flight.
    let _answering = ctx.answering.lock().await;
    let open = ctx.store.lock().await.questions(true)?;
    if open.is_empty() {
        return Ok(());
    }
    let orchestrator = crate::supervisor::current_orchestrator(ctx).await?;
    let stranded = acceptance::stranded_questions(&*ctx.store.lock().await)?;
    debug_assert!(open.iter().all(Question::is_open), "asked for open ones");
    let mut closed = Vec::new();
    for question in open {
        if answered_elsewhere(ctx, &question).await? {
            continue;
        }
        let why = match &question.aether {
            Some(aether) => match asker_ended(ctx, &aether.agent, orchestrator.as_ref()).await {
                Ok(why) => why,
                Err(error) if error.is_store() => return Err(error),
                // Aether is asked again next pass.
                Err(error) => {
                    tracing::warn!(%error, question = question.number, "an asker was not checked");
                    None
                }
            },
            None => subject_ended(ctx, &question, &stranded).await?,
        };
        if let Some(why) = why {
            let now = archon_core::now();
            let item = ctx
                .store
                .lock()
                .await
                .withdraw_question(&question.id, why, now)?;
            closed.extend(item);
        }
    }
    crate::feed::publish(ctx, closed);
    Ok(())
}

/// Whether another rule owns when `question` closes.
async fn answered_elsewhere(ctx: &DaemonContext, question: &Question) -> Result<bool, ArchonError> {
    assert!(question.is_open(), "only open questions are checked");
    if crate::authority::is_confirmation(ctx, &question.id).await? {
        return Ok(true);
    }
    let mut store = ctx.store.lock().await;
    Ok(store.gate_by_question(&question.id)?.is_some()
        || store.merge_by_question(&question.id)?.is_some()
        || crate::reports::asks_to_reopen(&mut store, question)?)
}

/// An `ask_user` question can be replied to only while its agent lives. The
/// current orchestrator is revived when it fails, so its questions stay.
async fn asker_ended(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    orchestrator: Option<&AetherAgentId>,
) -> Result<Option<&'static str>, ArchonError> {
    if orchestrator == Some(agent) {
        return Ok(None);
    }
    let stopped = ctx.backend.is_stopped(agent).await?;
    Ok(stopped.then_some("the agent that asked has ended"))
}

/// Why nobody can use the answer to a question about an item. A finished item
/// alone does not say so: the orchestrator may still act on the answer.
async fn subject_ended(
    ctx: &DaemonContext,
    question: &Question,
    stranded: &HashSet<QuestionId>,
) -> Result<Option<&'static str>, ArchonError> {
    assert!(question.aether.is_none(), "Aether's follow their agent");
    if stranded.contains(&question.id) {
        return Ok(Some("the stage that waited for it has ended"));
    }
    let Some(item) = &question.item else {
        return Ok(None);
    };
    let store = ctx.store.lock().await;
    match store.item(item) {
        Ok(_) => {}
        Err(ArchonError::NotFound(_)) => return Ok(Some("its item no longer exists")),
        Err(error) => return Err(error),
    }
    // Asked before the cancellation: a later requeue does not revive it.
    let cancelled = store
        .item_history(item, TRANSITIONS)?
        .iter()
        .any(|t| t.to == QueueStateKind::Cancelled && t.at > question.asked_at);
    Ok(cancelled.then_some("the item was cancelled after it was asked"))
}
