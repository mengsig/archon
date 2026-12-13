use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use archon_aether::AetherClient;
use archon_aether::backend::{agent_is_held, agent_is_stopped};
use archon_aether::wire::{Agent, AgentQuery, InboxItem, InboxKind};
use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::id::{QueueItemId, StageRunId};
use serde::{Deserialize, Serialize};

use super::{Unread, consumed, read, running_stage_of, unread_inboxes, write};
use crate::context::DaemonContext;
use crate::executor::{agent_hold, turn_lock};

/// Give Aether's normal wake a few scheduler ticks before intervening.
const WAKE_GRACE: chrono::Duration = chrono::Duration::seconds(5);
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_NAMED_CHILDREN: usize = 4;

pub(crate) async fn nudge_waiting_leads(
    ctx: &DaemonContext,
    now: Timestamp,
) -> Result<(), ArchonError> {
    if !ctx.aether.is_connected() {
        return Ok(());
    }
    let cutoff = now - WAKE_GRACE;
    let candidates = {
        let store = ctx.read_store().await?;
        let mut candidates = Vec::new();
        for (agent, unread) in unread_inboxes(&store)? {
            if unread.latest_seq() <= unread.nudged_through
                || unread.since().is_none_or(|at| at > cutoff)
            {
                continue;
            }
            if let Some(stage) = running_stage_of(&store, &unread.item, &agent)?
                && agent_hold::held_by(&store, &stage)?.is_none()
            {
                candidates.push((agent, unread, stage.id));
            }
        }
        candidates
    };
    for (agent, unread, stage) in candidates {
        let check = check_lead(ctx, &agent, &unread, &stage, cutoff);
        match tokio::time::timeout(CHECK_TIMEOUT, check).await {
            Ok(Ok(())) => {}
            Ok(Err(ArchonError::NotFound(error))) => {
                tracing::debug!(%agent, %error, "inbox owner disappeared during the wake check");
            }
            Ok(Err(error)) if error.is_store() => return Err(error),
            Ok(Err(error)) => tracing::warn!(%agent, %error, "checking for an inbox wake failed"),
            Err(_) => tracing::warn!(%agent, "checking for an inbox wake timed out"),
        }
    }
    Ok(())
}

async fn check_lead(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    unread: &Unread,
    stage: &StageRunId,
    cutoff: Timestamp,
) -> Result<(), ArchonError> {
    let client = ctx.aether.client()?;
    let lead = client.get_agent(agent).await?;
    assert_eq!(&lead.id, agent, "the wake targets the tracked lead");
    let intent = match &unread.pending_nudge {
        Some(pending) => retry_intent(ctx, &client, &lead, pending).await?,
        None => new_intent(&client, &lead, unread, cutoff).await?,
    };
    let Some(intent) = intent else {
        return Ok(());
    };
    let _turn = turn_lock(ctx, stage).await;
    if claim(ctx, agent, unread, stage, &intent).await? {
        client
            .trigger(agent, intent.payload.clone(), &intent.key)
            .await?;
        acknowledge(ctx, agent, &unread.item, &intent).await?;
        tracing::info!(%agent, through = intent.through, "nudged lead with unread child results");
    }
    Ok(())
}

async fn new_intent(
    client: &AetherClient,
    lead: &Agent,
    unread: &Unread,
    cutoff: Timestamp,
) -> Result<Option<PendingNudge>, ArchonError> {
    assert!(unread.pending_nudge.is_none(), "creating a new wake intent");
    let agent = &lead.id;
    let Some(cursor) = waiting_cursor(lead) else {
        return Ok(None);
    };
    let latest = unread.latest_seq();
    let after = cursor
        .max(unread.nudged_through)
        .max(unread.consumed_through);
    if latest <= after {
        return Ok(None);
    }
    let inbox = client.inbox_after(agent, after).await?;
    let in_scope = inbox.partition_point(|entry| entry.seq <= latest);
    let inbox = &inbox[..in_scope];
    if inbox
        .iter()
        .all(|entry| matches!(entry.kind, InboxKind::Other))
    {
        return Ok(None);
    }
    let children = direct_children(client, agent).await?;
    let lead = client.get_agent(agent).await?;
    let Some(cursor) = waiting_cursor(&lead) else {
        return Ok(None);
    };
    let after = after.max(cursor);
    let Some(nudge) = nudge_for(inbox, &children, after, cutoff) else {
        return Ok(None);
    };
    if !wait_satisfied(&lead, &children)? {
        return Ok(None);
    }
    assert!(
        nudge.through <= latest,
        "only tracked results justify a wake"
    );
    Ok(Some(PendingNudge {
        through: nudge.through,
        key: format!("inbox-health:{agent}:{}", nudge.through),
        payload: serde_json::json!({"note": nudge.note}),
    }))
}

async fn retry_intent(
    ctx: &DaemonContext,
    client: &AetherClient,
    lead: &Agent,
    intent: &PendingNudge,
) -> Result<Option<PendingNudge>, ArchonError> {
    assert!(intent.through > 0, "a wake covers at least one result");
    assert!(!intent.key.is_empty(), "every wake is keyed");
    if let Some(cursor) = lead.inbox_cursor.filter(|cursor| *cursor >= intent.through) {
        consumed(ctx, &lead.id, cursor).await?;
        return Ok(None);
    }
    if waiting_cursor(lead).is_none() {
        return Ok(None);
    }
    let children = direct_children(client, &lead.id).await?;
    let current = client.get_agent(&lead.id).await?;
    if let Some(cursor) = current
        .inbox_cursor
        .filter(|cursor| *cursor >= intent.through)
    {
        consumed(ctx, &lead.id, cursor).await?;
        return Ok(None);
    }
    if waiting_cursor(&current).is_some() && wait_satisfied(&current, &children)? {
        return Ok(Some(intent.clone()));
    }
    Ok(None)
}

fn waiting_cursor(agent: &Agent) -> Option<u64> {
    if agent.status["state"] == "waiting"
        && agent.status["condition"].is_object()
        && !agent_is_held(agent)
    {
        return agent.inbox_cursor;
    }
    None
}

/// Only the inbox and completed child tasks can justify this wake.
#[derive(Deserialize)]
#[serde(tag = "on", rename_all = "snake_case")]
enum WaitCondition {
    Inbox,
    Task {
        id: AetherTaskId,
    },
    All {
        of: Vec<WaitCondition>,
    },
    Any {
        of: Vec<WaitCondition>,
    },
    AtLeast {
        n: usize,
        of: Vec<WaitCondition>,
    },
    #[serde(other)]
    Other,
}

impl WaitCondition {
    fn satisfied(&self, finished: &BTreeSet<&AetherTaskId>) -> bool {
        let satisfied = |part: &Self| part.satisfied(finished);
        match self {
            Self::Inbox => true,
            Self::Task { id } => finished.contains(id),
            Self::All { of } => !of.is_empty() && of.iter().all(satisfied),
            Self::Any { of } => of.iter().any(satisfied),
            Self::AtLeast { n, of } => {
                *n > 0 && of.iter().filter(|part| satisfied(part)).take(*n).count() == *n
            }
            Self::Other => false,
        }
    }
}

fn wait_satisfied(lead: &Agent, children: &[Agent]) -> Result<bool, ArchonError> {
    assert_eq!(
        lead.status["state"], "waiting",
        "only parked leads can be nudged"
    );
    debug_assert!(
        children
            .iter()
            .all(|child| child.parent.as_ref() == Some(&lead.id))
    );
    let condition = WaitCondition::deserialize(&lead.status["condition"]).map_err(|error| {
        ArchonError::Protocol(format!("invalid wait condition for {}: {error}", lead.id))
    })?;
    let finished = children
        .iter()
        .filter(|child| agent_is_stopped(child))
        .filter_map(|child| child.current_task.as_ref())
        .collect();
    Ok(condition.satisfied(&finished))
}

async fn direct_children(
    client: &AetherClient,
    lead: &AetherAgentId,
) -> Result<Vec<Agent>, ArchonError> {
    let query = AgentQuery {
        parent: Some(lead.clone()),
        include_archived: true,
        ..AgentQuery::default()
    };
    let children = client.list_agents(query).await?;
    if children
        .iter()
        .any(|child| child.parent.as_ref() != Some(lead) || &child.id == lead)
    {
        return Err(ArchonError::Protocol(format!(
            "list_agents for {lead} returned an agent outside its direct children"
        )));
    }
    Ok(children)
}

struct Nudge {
    through: u64,
    note: String,
}

fn nudge_for(
    inbox: &[InboxItem],
    children: &[Agent],
    after: u64,
    cutoff: Timestamp,
) -> Option<Nudge> {
    let by_agent: BTreeMap<_, _> = children.iter().map(|child| (&child.id, child)).collect();
    let by_task: BTreeMap<_, _> = children
        .iter()
        .filter_map(|child| child.current_task.as_ref().map(|task| (task, child)))
        .collect();
    let mut finished = BTreeMap::new();
    let mut through = after;
    for entry in inbox.iter().filter(|entry| entry.seq > after) {
        let child = match &entry.kind {
            InboxKind::TaskCompleted { agent, task } => agent
                .as_ref()
                .and_then(|id| by_agent.get(id))
                .or_else(|| by_task.get(task)),
            InboxKind::ChildFailed { agent } => by_agent.get(agent),
            InboxKind::TaskFailed { task } | InboxKind::TaskCancelled { task } => by_task.get(task),
            InboxKind::Other => None,
        };
        let Some(child) = child else { continue };
        if !agent_is_stopped(child) || entry.delivered_at > cutoff {
            return None;
        }
        assert!(entry.seq > through, "inbox results are in sequence order");
        through = entry.seq;
        finished.insert(&child.id, &child.name);
    }
    if finished.is_empty() {
        return None;
    }
    assert!(through > after, "the nudge covers at least one new result");
    let mut names = finished
        .iter()
        .take(MAX_NAMED_CHILDREN)
        .map(|(id, name)| format!("{name} ({id})"))
        .collect::<Vec<_>>()
        .join(", ");
    if finished.len() > MAX_NAMED_CHILDREN {
        names.push_str(&format!(
            ", and {} more",
            finished.len() - MAX_NAMED_CHILDREN
        ));
    }
    Some(Nudge {
        through,
        note: format!(
            "Your delegated agents {names} have finished. Read their results in your inbox and continue."
        ),
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct PendingNudge {
    pub(super) through: u64,
    key: String,
    payload: serde_json::Value,
}

/// Persist the exact command before sending it so a lost reply can be retried.
async fn claim(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    snapshot: &Unread,
    stage: &StageRunId,
    intent: &PendingNudge,
) -> Result<bool, ArchonError> {
    assert!(
        intent.through > snapshot.nudged_through,
        "claiming fresh results"
    );
    assert!(
        intent.through <= snapshot.latest_seq(),
        "the wake covers tracked results"
    );
    let mut store = ctx.store.lock().await;
    let Some(mut unread) = read(&store, agent)? else {
        return Ok(false);
    };
    // The live inbox proves the result exists. The bounded store may omit its sequence.
    if unread.item != snapshot.item
        || unread.nudged_through != snapshot.nudged_through
        || unread.pending_nudge != snapshot.pending_nudge
        || intent.through <= unread.consumed_through
        || intent.through > unread.latest_seq()
    {
        return Ok(false);
    }
    let Some(current) = running_stage_of(&store, &unread.item, agent)? else {
        return Ok(false);
    };
    if &current.id != stage || agent_hold::held_by(&store, &current)?.is_some() {
        return Ok(false);
    }
    if unread.pending_nudge.is_none() {
        unread.pending_nudge = Some(intent.clone());
        write(&mut store, agent, &unread)?;
    }
    Ok(true)
}

async fn acknowledge(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    item: &QueueItemId,
    intent: &PendingNudge,
) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    let Some(mut unread) = read(&store, agent)? else {
        return Ok(());
    };
    if &unread.item != item || unread.pending_nudge.as_ref() != Some(intent) {
        return Ok(());
    }
    assert!(
        intent.through > unread.nudged_through && intent.through > unread.consumed_through,
        "acknowledgements advance the watermark"
    );
    assert!(
        intent.through <= unread.latest_seq(),
        "consumption clears the pending wake"
    );
    unread.nudged_through = intent.through;
    unread.pending_nudge = None;
    write(&mut store, agent, &unread)
}
