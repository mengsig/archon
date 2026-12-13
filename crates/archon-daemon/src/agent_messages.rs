//! Stage messages and passive run-node inboxes share durable news delivery.

mod allowance;

use archon_aether::events::InboxMessage;
use archon_core::aether_ids::AetherAgentId;
use archon_core::agent_message::{AgentMessage, MessageKind, MessageSender, check_text};
use archon_core::error::ArchonError;
use archon_core::notify::FeedItem;
use archon_core::protocol::Reply;
use archon_core::run::StageRun;
use archon_queue::Store;
use serde::{Deserialize, Serialize};

use self::allowance::{Charge, Refusal};
pub(crate) use self::allowance::{caps, grant_reply};
use crate::context::DaemonContext;
use crate::pump::FleetRole;
use crate::{executor, feed, triggers};

#[derive(Serialize, Deserialize)]
struct OperatorMessage {
    seq: u64,
    text: String,
}

fn operator_key(agent: &AetherAgentId) -> String {
    format!("message_operator:{agent}")
}

fn external_key(target: &AetherAgentId) -> String {
    format!("message_count:{target}:external")
}

fn read<T: serde::de::DeserializeOwned>(
    store: &Store,
    key: &str,
) -> Result<Option<T>, ArchonError> {
    store
        .kv_get(key)?
        .map(|raw| {
            serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("kv {key}: {e}")))
        })
        .transpose()
}

/// The count of run node `target`'s external inbox with one more message,
/// within `most`.
fn next_external(store: &Store, target: &AetherAgentId, most: u32) -> Result<u32, ArchonError> {
    assert!(most >= 1, "validated with the config");
    let count: u32 = read(store, &external_key(target))?.unwrap_or(0);
    if count >= most {
        return Err(ArchonError::Invalid(format!(
            "message_orchestrator limit reached ({most} messages per run-node external inbox, `[limits] max_agent_messages`): the external inbox of run node {target} is used up; this message was refused"
        )));
    }
    Ok(count + 1)
}

fn stage_fields(message: &mut AgentMessage, stage: &StageRun) {
    message.stage = Some(stage.stage_id.clone());
    message.stage_run = Some(stage.id.clone());
    message.attempt = Some(stage.attempt);
}

pub(crate) async fn send(
    ctx: &DaemonContext,
    caller: Option<&AetherAgentId>,
    kind: MessageKind,
    text: String,
    options: Option<archon_core::agent_message::ClarificationOptions>,
) -> Result<Reply, ArchonError> {
    if kind == MessageKind::Question {
        archon_core::agent_message::check_question(&text)?;
    } else {
        check_text(&text)?;
    }
    let agent = caller.ok_or_else(|| {
        ArchonError::Forbidden(
            "message_orchestrator requires Aether caller metadata (send_caller_meta = true)".into(),
        )
    })?;
    let unanswerable = match kind {
        MessageKind::Question => crate::supervisor::orchestrator_absence(ctx).await?,
        _ => None,
    };
    let mut clarification = None;
    let receipt = {
        let mut store = ctx.store.lock().await;
        let Some(stage) = store.stage_run_by_agent(agent)? else {
            drop(store);
            return Err(not_a_stage_agent(ctx, agent).await?);
        };
        if stage.state.is_terminal() {
            return Err(ArchonError::Forbidden(
                "this stage has already settled".into(),
            ));
        }
        if kind == MessageKind::Question {
            let (receipt, record) = record_question(
                &mut store,
                agent,
                &stage,
                &text,
                options,
                ctx.config.limits.clarification_timeout_minutes,
                unanswerable.as_deref(),
            )?;
            clarification = Some(Box::new(record));
            receipt
        } else {
            match record_counted(
                &mut store,
                agent,
                &stage,
                kind,
                text,
                ctx.config.limits.max_agent_messages,
                ctx.config.orchestrator.quiet_info,
            ) {
                Ok(receipt) => receipt,
                Err(refusal) => {
                    drop(store);
                    return Err(refused(ctx, refusal));
                }
            }
        }
    };
    publish(ctx, &receipt);
    Ok(Reply::MessageReceipt {
        receipt: receipt.id,
        clarification,
    })
}

fn record_question(
    store: &mut Store,
    agent: &AetherAgentId,
    stage: &StageRun,
    text: &str,
    options: Option<archon_core::agent_message::ClarificationOptions>,
    minutes: u32,
    unanswerable: Option<&str>,
) -> Result<(FeedItem, archon_core::agent_message::Clarification), ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(agent));
    assert!(!stage.state.is_terminal());
    let record =
        crate::clarifications::prepare(store, stage, text, options, minutes, unanswerable)?;
    let key = crate::clarifications::key(&record.id);
    let raw = serde_json::to_string(&record)?;
    // A question resolved at once is told in this reply, so no note repeats it.
    let delivered = crate::clarifications::delivered_key(&record.id);
    let mut updates = vec![(key.as_str(), raw.as_str())];
    if record.resolution.is_some() {
        updates.push((delivered.as_str(), "true"));
    }
    let message = stage_message(
        store,
        agent,
        stage,
        MessageKind::Question,
        record.describe(),
    )?;
    // A question always wakes the orchestrator, so the switch is moot.
    let receipt = triggers::record_message(store, message, &updates, false)?;
    Ok((receipt, record))
}

fn record_counted(
    store: &mut Store,
    agent: &AetherAgentId,
    stage: &StageRun,
    kind: MessageKind,
    text: String,
    most: u32,
    quiet_info: bool,
) -> Result<FeedItem, Refusal> {
    assert_ne!(
        kind,
        MessageKind::Question,
        "questions never spend the allowance"
    );
    assert_eq!(stage.aether_agent.as_ref(), Some(agent));
    let (key, paid) = match allowance::charge(store, agent, kind, most)? {
        Charge::Paid { key, value } => (key, value),
        Charge::Refused { reserve_left } => {
            return Err(allowance::refuse(
                store,
                agent,
                Some(stage),
                most,
                reserve_left,
            )?);
        }
    };
    let message = stage_message(store, agent, stage, kind, text)?;
    Ok(triggers::record_message(
        store,
        message,
        &[(&key, &paid)],
        quiet_info,
    )?)
}

/// `agent`'s message from `stage`, a relay credited to the operator only
/// when it quotes the operator's last message to `agent`.
fn stage_message(
    store: &Store,
    agent: &AetherAgentId,
    stage: &StageRun,
    kind: MessageKind,
    text: String,
) -> Result<AgentMessage, ArchonError> {
    let run = store.run(&stage.run)?;
    let operator: Option<OperatorMessage> = read(store, &operator_key(agent))?;
    let original_sender = if kind == MessageKind::Relay && operator.is_some_and(|m| m.text == text)
    {
        MessageSender::Operator
    } else {
        MessageSender::Agent { id: agent.clone() }
    };
    let mut message = AgentMessage {
        item: run.item,
        run: run.id,
        stage: None,
        stage_run: None,
        attempt: None,
        agent: Some(agent.clone()),
        kind,
        text,
        original_sender,
        addressed_to_run_node: None,
    };
    stage_fields(&mut message, stage);
    Ok(message)
}

/// Why `agent` may not message the orchestrator, said so that only an agent
/// whose stage is still being recorded tries again.
async fn not_a_stage_agent(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
) -> Result<ArchonError, ArchonError> {
    let why = match crate::pump::fleet_role(ctx, agent).await? {
        Some(FleetRole::Stage(_)) => format!(
            "the stage of {agent} is still being recorded. Try once more in a few seconds, and keep working meanwhile"
        ),
        Some(FleetRole::StageChild(item)) => format!(
            "{agent} was delegated part of item {item} by one. Do not retry: report to the agent that delegated to you, which can send the message"
        ),
        Some(FleetRole::OrchestratorChild) => format!(
            "{agent} was delegated to by the orchestrator. Do not retry: put what it should know in your result"
        ),
        None => format!(
            "Archon has no stage on record for {agent}. If your stage started moments ago, try once more in a few seconds; otherwise do not retry"
        ),
    };
    Ok(ArchonError::Forbidden(format!(
        "message_orchestrator is for stage agents, and {why}. Nothing was sent."
    )))
}

fn publish(ctx: &DaemonContext, receipt: &FeedItem) {
    feed::publish(ctx, vec![receipt.clone()]);
    triggers::wake(ctx);
}

/// Publish the orchestrator's notice of a refusal, if any; the refusal is
/// left for the sender.
fn refused(ctx: &DaemonContext, refusal: Refusal) -> ArchonError {
    if let Some(notice) = &refusal.notice {
        publish(ctx, notice);
    }
    refusal.error
}

pub(crate) async fn inbox(
    ctx: &DaemonContext,
    target: &AetherAgentId,
    seq: u64,
    incoming: &InboxMessage,
) -> Result<(), ArchonError> {
    let cursor = cursor_key(target);
    let known = {
        let store = ctx.store.lock().await;
        let seen: u64 = read(&store, &cursor)?.unwrap_or(0);
        if seq <= seen {
            return Ok(());
        }
        is_known(&store, target)?
    };
    if !known {
        match executor::recover_message_node(ctx, target).await {
            Ok(()) => {}
            Err(error) if error.is_store() || matches!(error, ArchonError::Unavailable(_)) => {
                return Err(error);
            }
            Err(refusal) => return refuse_past(ctx, target, seq, incoming, &refusal).await,
        }
    }
    let result = {
        let mut store = ctx.store.lock().await;
        let seen: u64 = read(&store, &cursor)?.unwrap_or(0);
        if seq <= seen {
            return Ok(());
        }
        let Some(run) = executor::node_run(&store, target)? else {
            remember_operator(&mut store, target, seq, incoming)?;
            return grant_orchestrator_reply(&mut store, target, seq, incoming);
        };
        let most = ctx.config.limits.max_agent_messages;
        let quiet_info = ctx.config.orchestrator.quiet_info;
        admit(&mut store, target, run, seq, incoming, most, quiet_info)
    };
    match result {
        Ok(receipt) => publish(ctx, &receipt),
        Err(refusal) if refusal.error.is_store() => return Err(refusal.error),
        Err(refusal) => {
            let error = refused(ctx, refusal);
            refuse_past(ctx, target, seq, incoming, &error).await?;
        }
    }
    Ok(())
}

/// The orchestrator's message to a live stage agent grants it one reply.
fn grant_orchestrator_reply(
    store: &mut Store,
    target: &AetherAgentId,
    seq: u64,
    incoming: &InboxMessage,
) -> Result<(), ArchonError> {
    let MessageSender::Agent { id } = &incoming.sender else {
        return Ok(());
    };
    let orchestrator = store.kv_get(archon_queue::store::keys::ORCHESTRATOR_AGENT)?;
    if orchestrator.as_deref() != Some(id.as_str()) || !allowance::runs_live_stage(store, target)? {
        return Ok(());
    }
    crate::clarifications::answer(store, target, &incoming.text)?;
    grant_reply(store, target, Some(seq))
}

fn cursor_key(target: &AetherAgentId) -> String {
    format!("message_inbox:{target}")
}

/// Whether `target` is a run node's, a stage's or the orchestrator's agent.
fn is_known(store: &Store, target: &AetherAgentId) -> Result<bool, ArchonError> {
    let orchestrator = store.kv_get(archon_queue::store::keys::ORCHESTRATOR_AGENT)?;
    Ok(executor::node_run(store, target)?.is_some()
        || store.stage_run_by_agent(target)?.is_some()
        || orchestrator.as_deref() == Some(target.as_str()))
}

/// Record `incoming` to `run`'s node within the sender's `most` messages,
/// moving the inbox cursor past `seq` in the same write.
fn admit(
    store: &mut Store,
    target: &AetherAgentId,
    run: archon_core::id::PipelineRunId,
    seq: u64,
    incoming: &InboxMessage,
    most: u32,
    quiet_info: bool,
) -> Result<FeedItem, Refusal> {
    check_text(&incoming.text)?;
    let (key, paid) = match &incoming.sender {
        MessageSender::Agent { id } => match allowance::charge(store, id, MessageKind::Info, most)?
        {
            Charge::Paid { key, value } => (key, value),
            Charge::Refused { reserve_left } => {
                let stage = store.stage_run_by_agent(id)?;
                return Err(allowance::refuse(
                    store,
                    id,
                    stage.as_ref(),
                    most,
                    reserve_left,
                )?);
            }
        },
        MessageSender::Operator | MessageSender::System => {
            let count = next_external(store, target, most)?;
            assert!(
                (1..=most).contains(&count),
                "a counted message is within the limit"
            );
            (external_key(target), count.to_string())
        }
    };
    let message = node_message(store, target, run, incoming)?;
    assert_eq!(message.addressed_to_run_node.as_ref(), Some(target));
    let (cursor, seq) = (cursor_key(target), seq.to_string());
    Ok(triggers::record_message(
        store,
        message,
        &[(&key, &paid), (&cursor, &seq)],
        quiet_info,
    )?)
}

/// Refuse `incoming` to its sender and move the inbox cursor past `seq`.
async fn refuse_past(
    ctx: &DaemonContext,
    target: &AetherAgentId,
    seq: u64,
    incoming: &InboxMessage,
    refusal: &ArchonError,
) -> Result<(), ArchonError> {
    refuse_inbox(ctx, target, seq, incoming, refusal).await?;
    ctx.store
        .lock()
        .await
        .kv_set(&cursor_key(target), &seq.to_string())
}

fn remember_operator(
    store: &mut Store,
    target: &AetherAgentId,
    seq: u64,
    incoming: &InboxMessage,
) -> Result<(), ArchonError> {
    if incoming.sender != MessageSender::Operator || store.stage_run_by_agent(target)?.is_none() {
        return Ok(());
    }
    crate::clarifications::answer(store, target, &incoming.text)?;
    let key = operator_key(target);
    let old: Option<OperatorMessage> = read(store, &key)?;
    if old.is_some_and(|m| seq <= m.seq) {
        return Ok(());
    }
    let text = if check_text(&incoming.text).is_ok() {
        incoming.text.clone()
    } else {
        String::new()
    };
    store.kv_set(
        &key,
        &serde_json::to_string(&OperatorMessage { seq, text })?,
    )
}

fn node_message(
    store: &Store,
    target: &AetherAgentId,
    run: archon_core::id::PipelineRunId,
    incoming: &InboxMessage,
) -> Result<AgentMessage, ArchonError> {
    let mut message = AgentMessage {
        item: store.run(&run)?.item,
        run,
        stage: None,
        stage_run: None,
        attempt: None,
        agent: None,
        kind: if incoming.sender == MessageSender::Operator {
            MessageKind::Relay
        } else {
            MessageKind::Info
        },
        text: incoming.text.clone(),
        original_sender: incoming.sender.clone(),
        addressed_to_run_node: Some(target.clone()),
    };
    if let MessageSender::Agent { id } = &incoming.sender {
        message.agent = Some(id.clone());
        if let Some(stage) = store.stage_run_by_agent(id)?
            && stage.run == message.run
        {
            stage_fields(&mut message, &stage);
        }
    }
    Ok(message)
}

async fn refuse_inbox(
    ctx: &DaemonContext,
    target: &AetherAgentId,
    seq: u64,
    incoming: &InboxMessage,
    refusal: &ArchonError,
) -> Result<(), ArchonError> {
    let text = format!(
        "Message to passive Archon run node {target} was refused: {refusal}. Use message_orchestrator for bounded stage messages and continue your stage."
    );
    if let MessageSender::Agent { id } = &incoming.sender {
        // Local-socket send_message is an Aether user message. Never echo
        // agent-controlled refusals to the orchestrator with that authority.
        if crate::supervisor::current_orchestrator(ctx).await?.as_ref() == Some(id) {
            return triggers::push(
                ctx,
                triggers::TriggerEvent::ChatCommand {
                    command: "send_message".into(),
                    applied: false,
                    text,
                },
            )
            .await;
        }
        match ctx
            .backend
            .send_note(id, &text, &format!("message_refusal:{target}:{seq}"))
            .await
        {
            Ok(()) => {}
            Err(error) if error.is_store() || matches!(error, ArchonError::Unavailable(_)) => {
                return Err(error);
            }
            Err(error) => {
                feed::system(
                    ctx,
                    format!("{text} Could not deliver the refusal to {id}: {error}"),
                )
                .await?;
            }
        }
    } else {
        feed::system(ctx, text).await?;
    }
    Ok(())
}
