//! `AgentBackend` over a live Aether connection (ARCHITECTURE §4.5).

mod review;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::cost::STAGE_BUDGET_UNENFORCEABLE;
use archon_core::error::ArchonError;
use archon_core::model::ModelRef;
use archon_core::model::{Effort, ModelChoice};
use archon_core::policy::ModelPolicy;
use archon_core::ports::{
    AgentBackend, AgentTurn, AgentTurnState, AgentUpdate, CheckedOn, CostBilling, CreatedNode,
    Descendant, DescendantState, OpenToolCall, PausedMember, RoleResultReader, RunNodeRequest,
    SpawnRequest, SpawnedAgent, TreePause, TreePulse,
};
use archon_core::run::StageOutcome;
use async_trait::async_trait;

use crate::client::AetherClient;
use crate::link::AetherLink;
use crate::resumed;
use crate::wire::{
    Agent, AgentConfig, AgentPatch, AgentQuery, ApprovalPolicy, CreateAgent, EventQuery, ModelInfo,
    NetworkPolicy, ProviderInfo, Scope, Task, TaskStatus, ToolExposure,
};

/// Aether agent states in which an agent can still act or take children.
/// Everything else (`completed`, `failed`, `cancelled`, `imported`) is final.
pub const LIVE_STATES: &[&str] = &["created", "ready", "running", "waiting", "blocked"];

/// Aether agent states it names final: the agent can no longer act or take
/// children. A state in neither list may still act.
pub const STOPPED_STATES: &[&str] = &["completed", "failed", "cancelled", "imported"];

/// How Aether refuses a subtree resume that finds nothing paused.
const NOTHING_PAUSED: &str = "nothing is paused or suspended";

fn review_event_seq(
    event: &serde_json::Value,
    agent: &AetherAgentId,
    task: &AetherTaskId,
    kind: &str,
) -> Result<u64, ArchonError> {
    let seq = event["seq"].as_u64().filter(|seq| *seq > 0);
    match seq {
        Some(seq)
            if event["agent_id"] == agent.as_str()
                && event["task_id"] == task.as_str()
                && event["kind"]["type"] == kind =>
        {
            Ok(seq)
        }
        _ => Err(ArchonError::Protocol(format!(
            "unexpected {kind} event when reading reviewer {agent} task {task}"
        ))),
    }
}

/// The seq of the event that settled `agent`'s `task`; `None` before it settles.
async fn settled_seq(
    client: &AetherClient,
    agent: &AetherAgentId,
    task: &AetherTaskId,
) -> Result<Option<u64>, ArchonError> {
    const SETTLED: [&str; 2] = ["task.completed", "task.failed"];
    let query = EventQuery {
        agent: Some(agent.clone()),
        task: Some(task.clone()),
        types: SETTLED.map(str::to_owned).to_vec(),
        ..EventQuery::default()
    };
    let events = client.latest_events_raw(query, 1).await?;
    let Some(event) = events.first() else {
        return Ok(None);
    };
    let kind = SETTLED
        .into_iter()
        .find(|kind| event["kind"]["type"] == *kind);
    let kind = kind.ok_or_else(|| {
        ArchonError::Protocol(format!("unexpected event settling {agent} task {task}"))
    })?;
    review_event_seq(event, agent, task, kind).map(Some)
}

/// The seq of the event that created `agent`; `None` when Aether keeps none.
async fn created_seq(
    client: &AetherClient,
    agent: &AetherAgentId,
) -> Result<Option<u64>, ArchonError> {
    let query = EventQuery {
        agent: Some(agent.clone()),
        types: vec!["agent.created".into()],
        ..EventQuery::default()
    };
    let events = client.latest_events_raw(query, 1).await?;
    let Some(event) = events.first() else {
        return Ok(None);
    };
    let seq = event["seq"].as_u64().filter(|seq| *seq > 0);
    let created = event["agent_id"] == agent.as_str() && event["kind"]["type"] == "agent.created";
    match seq {
        Some(seq) if created => Ok(Some(seq)),
        _ => Err(ArchonError::Protocol(format!(
            "unexpected agent.created event when reading {agent}"
        ))),
    }
}

#[derive(Debug)]
pub struct AetherBackend {
    link: Arc<AetherLink>,
    /// Re-checked at spawn so a plan persisted under an older policy is
    /// refused (ARCHITECTURE §7.4).
    policy: ModelPolicy,
}

impl AetherBackend {
    pub fn new(link: Arc<AetherLink>, policy: ModelPolicy) -> Self {
        Self { link, policy }
    }

    /// Check a choice on canonical IDs when the link holds catalog aliases;
    /// without them the configured policy applies unchanged.
    fn check_choice(&self, choice: &ModelChoice) -> Result<(), ArchonError> {
        self.check_choice_in(choice, &self.link.aliases())
    }

    /// Check a choice with both sides of the policy read in `aliases`.
    fn check_choice_in(
        &self,
        choice: &ModelChoice,
        aliases: &std::collections::BTreeMap<ModelRef, ModelRef>,
    ) -> Result<(), ArchonError> {
        let mut resolved = choice.clone();
        if let Some(canonical) = aliases.get(&choice.model) {
            resolved.model = canonical.clone();
        }
        self.policy.canonicalized(aliases).check(&resolved)
    }

    /// The one agent a frozen create left: of `role` under `parent`, carrying
    /// every one of `labels`, and none of the `earlier` creates' agents.
    async fn find_creation(
        client: &AetherClient,
        labels: &BTreeMap<String, String>,
        (role, parent): (&str, Option<&AetherAgentId>),
        earlier: &[AetherAgentId],
    ) -> Result<Option<Agent>, ArchonError> {
        if labels.is_empty() {
            return Err(ArchonError::Unavailable(
                "cannot identify a frozen create without labels".into(),
            ));
        }
        let query = AgentQuery {
            parent: parent.cloned(),
            include_archived: true,
            ..Default::default()
        };
        let agents = client.list_agents(query).await.map_err(|error| {
            ArchonError::Unavailable(format!("could not verify frozen create: {error}"))
        })?;
        let mut matches = agents.into_iter().filter(|agent| {
            agent.role == role
                && agent.parent.as_ref() == parent
                && !earlier.contains(&agent.id)
                && agent
                    .scope
                    .as_ref()
                    .is_some_and(|scope| labels.iter().all(|(k, v)| scope.labels.get(k) == Some(v)))
        });
        let found = matches.next();
        if matches.next().is_some() {
            return Err(ArchonError::Unavailable(
                "multiple agents match the frozen creation labels".into(),
            ));
        }
        Ok(found)
    }
}

fn require_host_context(
    client: &AetherClient,
    stored: archon_core::config::HostContext,
) -> Result<(), ArchonError> {
    let welcome = client.welcome();
    assert!(welcome.protocol_version >= crate::wire::MIN_PROTOCOL_VERSION);
    assert!(
        !welcome.instance_id.is_empty(),
        "the client has an Aether store identity"
    );
    let effective = welcome.effective_host_context(stored);
    assert!(
        effective.is_full() || effective == stored,
        "negotiation only downgrades"
    );
    if stored != effective {
        return Err(ArchonError::Unavailable(
            "Aether version lacks host_context required by the frozen lean creation request".into(),
        ));
    }
    Ok(())
}

/// The agent's `status.state`; `unknown` when Aether sent something else.
pub fn agent_state(agent: &Agent) -> String {
    agent
        .status
        .get("state")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
        .to_owned()
}

/// How Aether says the ended `agent` ended: its state, then the error or
/// reason it gives, which names a cause a retry may wait out.
fn ended_why(agent: &Agent) -> String {
    let state = agent_state(agent);
    assert!(!state.is_empty(), "a state is named");
    let said = ["error", "reason"]
        .iter()
        .find_map(|key| agent.status.get(*key).and_then(serde_json::Value::as_str))
        .filter(|said| !said.trim().is_empty());
    match said {
        Some(said) => format!("Aether holds it as {state}: {said}"),
        None => format!("Aether holds it as {state}"),
    }
}

pub fn agent_is_live(agent: &Agent) -> bool {
    LIVE_STATES.contains(&agent_state(agent).as_str())
}

/// Whether `agent` is in a state Aether names final; an unknown or missing
/// state is not, so nothing that may still act counts as stopped.
pub fn agent_is_stopped(agent: &Agent) -> bool {
    STOPPED_STATES.contains(&agent_state(agent).as_str())
}

/// The pulse of `root` and the agents `beneath` it: whether any engine is
/// alive, the newest event, and whether one is held, blocked for
/// inspection or `running`.
fn tree_pulse(root: &Agent, beneath: &[Agent]) -> TreePulse {
    let tree = || std::iter::once(root).chain(beneath);
    let engine_alive = match tree().any(|a| a.engine_alive == Some(true)) {
        true => Some(true),
        false => tree().find_map(|a| a.engine_alive),
    };
    let pulse = TreePulse {
        engine_alive,
        last_event_at: tree().filter_map(|a| a.last_event_at).max(),
        held: tree().any(agent_is_held),
        held_for_cause: tree().any(is_held_for_cause),
        inspection: tree().any(is_blocked_for_inspection),
        running: tree().any(|a| agent_state(a) == "running"),
        quota_blocked: is_quota_blocked(root),
    };
    assert!(
        pulse.held || !pulse.held_for_cause,
        "a hold with a cause is a hold"
    );
    pulse
}

/// The `block` Aether names for a `blocked` agent; `None` for any other
/// state, or a reason given as text by an older Aether.
fn block_reason(agent: &Agent) -> Option<&str> {
    if agent_state(agent) != "blocked" {
        return None;
    }
    let reason = agent.status.get("reason")?;
    reason.get("block").and_then(serde_json::Value::as_str)
}

/// Send Archon's own `note` as a trigger, which Aether labels with its source,
/// never as an authenticated operator instruction. A refusal because an older
/// archond already sent this delivery as a message under the key counts as sent.
async fn trigger_note(
    client: &AetherClient,
    to: &AetherAgentId,
    note: &str,
    idempotency_key: &str,
) -> Result<(), ArchonError> {
    trigger_note_unless_message(client, to, note, idempotency_key)
        .await
        .map(drop)
}

/// [`trigger_note`]; `false` when the key already created a message, which the
/// inbox then holds in place of the note.
async fn trigger_note_unless_message(
    client: &AetherClient,
    to: &AetherAgentId,
    note: &str,
    idempotency_key: &str,
) -> Result<bool, ArchonError> {
    assert!(!note.trim().is_empty(), "a note says something");
    assert!(!idempotency_key.is_empty(), "notes are always keyed");
    let payload = serde_json::json!({ "note": note });
    match client.trigger(to, payload, idempotency_key).await {
        Err(ArchonError::Invalid(why)) if sent_as_message(&why, idempotency_key) => {
            tracing::info!(%to, key = idempotency_key, "note already delivered as a message");
            Ok(false)
        }
        result => result.map(|()| true),
    }
}

/// Whether Aether refused a submission because `key` already created a message.
fn sent_as_message(refusal: &str, key: &str) -> bool {
    refusal.contains(&format!(
        "idempotency_key `{key}` already created a message "
    ))
}

/// Whether Aether blocked `agent` for inspection: a tool call it started has
/// no known outcome. Waiting changes nothing, so it is no hold.
fn is_blocked_for_inspection(agent: &Agent) -> bool {
    block_reason(agent) == Some("inspection")
}

/// Whether `agent` waits on a person, a quota or a dependency: paused while
/// it can still act, `blocked` for anything but inspection, or `waiting` on an
/// approval. An ended agent's pause stamp holds nothing of the tree's work.
pub fn agent_is_held(agent: &Agent) -> bool {
    if agent.paused && !agent_is_stopped(agent) {
        return true;
    }
    match agent_state(agent).as_str() {
        "blocked" => !is_blocked_for_inspection(agent),
        "waiting" => agent.status.get("condition").is_some_and(names_approval),
        _ => false,
    }
}

/// Whether `agent`'s hold has a cause that lasts by design and that Aether
/// tells the operator of: an approval, a usage or quota limit, credentials.
fn is_held_for_cause(agent: &Agent) -> bool {
    match agent_state(agent).as_str() {
        "blocked" => matches!(block_reason(agent), Some("exhausted" | "credentials")),
        "waiting" => agent.status.get("condition").is_some_and(names_approval),
        _ => false,
    }
}

/// Whether Aether blocked `agent` because its provider's quota or usage
/// limit is spent, not for credentials or any other reason.
fn is_quota_blocked(agent: &Agent) -> bool {
    if block_reason(agent) != Some("exhausted") {
        return false;
    }
    let class = agent.status.get("reason").and_then(|r| r.get("class"));
    let class = class.and_then(serde_json::Value::as_str);
    matches!(class, Some("quota_exhausted" | "usage_limit"))
}

/// Whether a wait condition, or any it combines, is `{"on": "approval"}`.
fn names_approval(condition: &serde_json::Value) -> bool {
    if condition.get("on").and_then(serde_json::Value::as_str) == Some("approval") {
        return true;
    }
    condition
        .get("of")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|of| of.iter().any(names_approval))
}

/// How `agent` stands for whoever waits on it: an unknown state is `Live`, so
/// nothing that may still act is taken for ended.
fn descendant_state(agent: &Agent) -> DescendantState {
    match agent_state(agent).as_str() {
        "completed" => DescendantState::Completed,
        "failed" | "cancelled" | "imported" => DescendantState::Stopped,
        _ => DescendantState::Live,
    }
}

/// The agents of `agents` beneath `root`, at any depth, nearest first. An
/// ended agent is passed through: what it delegated may still run.
pub fn subtree(root: &AetherAgentId, agents: &[Agent]) -> Vec<Descendant> {
    let mut children: BTreeMap<&AetherAgentId, Vec<&Agent>> = BTreeMap::new();
    for agent in agents {
        if let Some(parent) = &agent.parent {
            children.entry(parent).or_default().push(agent);
        }
    }
    let mut found = Vec::new();
    let mut seen = BTreeSet::from([root]);
    let mut next = vec![root];
    while let Some(parent) = next.pop() {
        for child in children.get(parent).into_iter().flatten() {
            // Parentage is a tree in Aether; a repeat would loop forever.
            if !seen.insert(&child.id) {
                continue;
            }
            next.push(&child.id);
            found.push(Descendant {
                agent: child.id.clone(),
                parent: parent.clone(),
                model: child.model.clone(),
                role: child.role.clone(),
                effort: child.config.effort.as_deref().and_then(|e| e.parse().ok()),
                state: descendant_state(child),
                task: child.current_task.clone(),
                deadline: child.config.deadline,
                cost_budget_usd: child.config.cost_budget,
            });
        }
    }
    assert!(
        found.len() <= agents.len(),
        "an agent is found at most once"
    );
    assert!(
        found.iter().all(|d| d.agent != *root),
        "the root is no descendant"
    );
    found
}

/// How a pause stands among the agents of `tree`: those that can still act,
/// paused or not, and those a wake reopens under the subtree pause they
/// ended in. A pause of one agent alone lapses with its end.
fn pause_of<'a>(tree: impl Iterator<Item = &'a Agent>) -> TreePause {
    let mut found = TreePause::default();
    let mut read = 0;
    for agent in tree {
        read += 1;
        let member = || PausedMember {
            agent: agent.id.clone(),
            via: agent.paused_via.clone(),
        };
        let reopened_paused = agent.paused && agent.paused_via.is_some();
        match agent_state(agent).as_str() {
            "completed" | "failed" if reopened_paused => found.stamped.push(member()),
            _ if agent_is_stopped(agent) => {}
            _ if agent.paused => found.paused.push(member()),
            _ => found.unpaused.push(agent.id.clone()),
        }
    }
    let sorted = found.paused.len() + found.unpaused.len() + found.stamped.len();
    assert!(sorted <= read, "an agent is one of the three, or none");
    assert!(
        found.stamped.iter().all(|member| member.via.is_some()),
        "a stamp names the root of its subtree pause"
    );
    found
}

/// `agent` and the live view of the agents beneath it; `None` when Aether
/// has no such agent.
async fn live_tree(
    client: &AetherClient,
    agent: &AetherAgentId,
) -> Result<Option<(Agent, Vec<Agent>)>, ArchonError> {
    tree_of(client, agent, false).await
}

/// `agent` and the agents beneath it, through archived ones when
/// `include_archived`; `None` when Aether has no such agent.
async fn tree_of(
    client: &AetherClient,
    agent: &AetherAgentId,
    include_archived: bool,
) -> Result<Option<(Agent, Vec<Agent>)>, ArchonError> {
    let root = match client.get_agent(agent).await {
        Ok(root) => root,
        Err(ArchonError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(run) = root.run.clone() else {
        return Ok(Some((root, Vec::new())));
    };
    let query = AgentQuery {
        run: Some(run),
        include_archived,
        ..AgentQuery::default()
    };
    let agents = client.list_agents(query).await?;
    let beneath: BTreeSet<AetherAgentId> = subtree(agent, &agents)
        .into_iter()
        .map(|d| d.agent)
        .collect();
    let tree: Vec<Agent> = agents
        .into_iter()
        .filter(|a| beneath.contains(&a.id))
        .collect();
    Ok(Some((root, tree)))
}

/// The exact `create_agent` for a stage agent. `network` is the request's
/// persisted one (its run node's, which a child may not widen), or Aether's
/// default for a record that predates it. Stage agents are headless, so
/// nothing is gated: under `[approval] default = "ask"` a gated call would
/// wait for nobody.
pub fn stage_create_agent(request: &SpawnRequest, network: NetworkPolicy) -> CreateAgent {
    assert!(
        request.network.is_none_or(|stated| stated == network),
        "a persisted network is sent as stored"
    );
    assert!(
        !request.idempotency_key.is_empty(),
        "stage agents are always created under an idempotency key"
    );
    assert!(
        request.workspace.is_absolute(),
        "workspace must be absolute: {}",
        request.workspace.display()
    );
    let tools = match request.hidden_tools.is_empty() {
        true => ToolExposure::All,
        false => ToolExposure::Except {
            names: request.hidden_tools.iter().cloned().collect(),
        },
    };
    assert!(
        !request.leaf || request.delegation_policy.is_none(),
        "only an agent that may delegate is sent a worker policy"
    );
    CreateAgent {
        references: request.references.clone(),
        role: request.role.clone(),
        name: Some(request.name.clone()),
        objective: Some(request.objective.clone()),
        model: Some(request.choice.model.clone()),
        scope: Some(Scope {
            workspace_root: Some(request.workspace.clone()),
            repository: request.repository.clone(),
            network,
            labels: request.labels.clone(),
        }),
        repository_root: request.repository_root.clone(),
        parent: request.parent.clone(),
        config: Some(AgentConfig {
            host_context: request.host_context,
            instructions: Some(request.instructions.clone()),
            effort: Some(request.choice.effort),
            cost_budget: request
                .cost_budget_usd
                .filter(|_| request.aether_cost_budget != Some(false)),
            deadline: request.deadline,
            tools,
            long_lived: request.keep,
            leaf: request.leaf,
            delegation_policy: request.delegation_policy.clone(),
            compaction_tokens: None,
        }),
        approval: Some(ApprovalPolicy::none()),
        run: request.attach_run.clone(),
        start: true,
        idempotency_key: Some(request.idempotency_key.clone()),
    }
}

/// The exact `create_agent` for a pipeline run's node: a root with no
/// objective and `start: false`, so Aether never schedules it. Its scope is
/// the run's worktree with the network the request recorded, and its
/// approval gates nothing, so every stage agent (same worktree and network,
/// `require_for: []`) narrows it and can be its child. Archon's tools are
/// hidden: should an operator ever restart a retired node in Aether, the
/// agent that results cannot act for the orchestrator.
pub fn run_node_create_agent(request: &RunNodeRequest) -> CreateAgent {
    assert!(
        !request.idempotency_key.is_empty(),
        "run nodes are always created under an idempotency key"
    );
    assert!(
        request.workspace.is_absolute(),
        "workspace must be absolute: {}",
        request.workspace.display()
    );
    assert!(!request.name.trim().is_empty(), "a run node has a name");
    CreateAgent {
        references: Vec::new(),
        role: request.role.clone(),
        name: Some(request.name.clone()),
        objective: None,
        model: Some(request.model.clone()),
        scope: Some(Scope {
            workspace_root: Some(request.workspace.clone()),
            repository: request.repository.clone(),
            network: request.network,
            labels: request.labels.clone(),
        }),
        repository_root: request.repository_root.clone(),
        parent: None,
        config: Some(AgentConfig {
            host_context: request.host_context,
            instructions: None,
            effort: None,
            cost_budget: None,
            deadline: None,
            tools: ToolExposure::Except {
                names: archon_core::mcp_tools::qualified_names()
                    .into_iter()
                    .collect(),
            },
            long_lived: false,
            leaf: false,
            delegation_policy: None,
            compaction_tokens: None,
        }),
        approval: Some(ApprovalPolicy::none()),
        run: request.attach_run.clone(),
        start: false,
        idempotency_key: Some(request.idempotency_key.clone()),
    }
}

/// Whether Aether can hard-cap `model`'s dollars, and whether the provider
/// bills them. v14 to v17 expose no reports_cost flag, so this mirrors
/// Aether's protocol rule: engines differ even when they carry a price; HTTP
/// needs a price. Missing metadata never proves a hard cap is enforceable:
/// Archon then requires estimates and refuses unaccounted usage in the pump.
/// A subscription gets no hard cap, which would stop it on notional dollars.
pub fn cost_enforcement(
    model: &ModelRef,
    models: &[ModelInfo],
    providers: &[ProviderInfo],
) -> (bool, Option<CostBilling>) {
    assert!(!model.provider.is_empty(), "a model names its provider");
    let provider = providers
        .iter()
        .find(|info| info.provider == model.provider);
    let priced = models.iter().any(|info| {
        info.model.provider == model.provider
            && (info.model.model == model.model || info.aliases.contains(&model.model))
            && info.capabilities.cost.is_some()
    });
    let decided = match provider.map(|info| info.protocol.as_str()) {
        Some("claude-code") => match provider.is_some_and(shows_subscription) {
            true => (false, Some(CostBilling::Subscription)),
            false => (true, Some(CostBilling::Unknown)),
        },
        Some("codex") | None => (false, None),
        Some(_) => {
            let billed = provider.is_some_and(|info| info.engine == Some(false)) && priced;
            (billed, billed.then_some(CostBilling::Billed))
        }
    };
    assert!(
        !decided.0 || decided.1.is_some(),
        "a hard cap is set only on dollars Aether reports"
    );
    decided
}

/// Whether Aether shows a live subscription for `provider`: Claude Code
/// reports its 5-hour and weekly windows only for a subscription login. Aether
/// caches them by provider, so only fresh windows with headroom count; a login
/// switched to an API key, often for an exhausted one, leaves them stale.
fn shows_subscription(provider: &ProviderInfo) -> bool {
    let Some(headroom) = &provider.headroom else {
        return false;
    };
    let mut windows = headroom
        .windows
        .iter()
        .filter(|window| matches!(window.name.as_str(), "five_hour" | "seven_day"))
        .peekable();
    let shown = windows.peek().is_some();
    !headroom.stale && shown && windows.all(|window| window.remaining_percent > 0)
}

/// `None` while the task is open.
pub fn task_outcome(task: &Task) -> Option<StageOutcome> {
    match &task.status {
        TaskStatus::Queued | TaskStatus::Assigned | TaskStatus::Active => None,
        TaskStatus::Blocked { .. } => None,
        TaskStatus::Completed { result } => Some(StageOutcome::Completed {
            summary: result.summary.clone(),
            structured: result.structured.clone(),
        }),
        TaskStatus::Failed { error, structured } => Some(archon_core::engine_login::task_failed(
            error,
            structured.as_ref(),
        )),
        TaskStatus::Cancelled { reason } => Some(StageOutcome::Cancelled {
            reason: reason.clone(),
        }),
    }
}

/// Task from `agent.current_task`, run from `get_task`, which also proves
/// the task exists and belongs to this agent.
fn node_from(agent: Agent, key: &str) -> Result<CreatedNode, ArchonError> {
    if agent.current_task.is_some() {
        return Err(ArchonError::Protocol(format!(
            "run node {} (key {key}) was given a task; it must stay passive",
            agent.id
        )));
    }
    let run = agent.run.ok_or_else(|| {
        ArchonError::Protocol(format!("run node {} (key {key}) has no run", agent.id))
    })?;
    Ok(CreatedNode {
        agent: agent.id,
        run,
    })
}

async fn spawned_from(
    client: &AetherClient,
    agent: Agent,
    key: &str,
) -> Result<SpawnedAgent, ArchonError> {
    let task_id = agent.current_task.clone().ok_or_else(|| {
        ArchonError::Aether(format!(
            "create_agent (key {key}) returned agent {} without a task",
            agent.id
        ))
    })?;
    let task = client.get_task(&task_id).await?;
    if task.owner.as_ref().is_some_and(|owner| *owner != agent.id) {
        return Err(ArchonError::Protocol(format!(
            "task {task_id} of agent {} is owned by {:?}",
            agent.id, task.owner
        )));
    }
    Ok(SpawnedAgent {
        agent: agent.id,
        task: task_id,
        run: task.run,
    })
}

/// `update` as Aether's patch, which leaves alone what it does not name.
fn agent_patch(update: AgentUpdate) -> AgentPatch {
    let budget = update.cost_budget_usd;
    assert!(
        budget.is_none_or(|usd| usd.is_finite() && usd > 0.0),
        "a hard cap is a positive dollar amount, not {budget:?}"
    );
    let (model, effort) = match update.choice {
        Some(choice) => (Some(choice.model), Some(choice.effort)),
        None => (None, None),
    };
    AgentPatch {
        model,
        effort,
        cost_budget: budget,
        deadline: update.deadline.map(|at| serde_json::json!({"set": at})),
    }
}

/// Send a stage's create on `client`, the connection already chosen, stating
/// `network`: the request's own, or Aether's default for one that has none.
async fn spawn_with(
    client: &AetherClient,
    request: SpawnRequest,
    network: NetworkPolicy,
) -> Result<SpawnedAgent, ArchonError> {
    assert!(!request.idempotency_key.is_empty(), "a keyed create");
    assert!(
        request.network.is_none_or(|stated| stated == network),
        "a stated network is the one sent"
    );
    require_host_context(client, request.host_context)?;
    if !request.references.is_empty()
        && !client.welcome().features.iter().any(|f| f == "references")
    {
        return Err(ArchonError::Unavailable(
            "Aether lacks references required by the frozen creation request".into(),
        ));
    }
    let agent = client
        .create_agent(stage_create_agent(&request, network))
        .await?;
    spawned_from(client, agent, &request.idempotency_key).await
}

#[async_trait]
impl AgentBackend for AetherBackend {
    async fn spawn(&self, mut request: SpawnRequest) -> Result<SpawnedAgent, ArchonError> {
        self.check_choice(&request.choice)?;
        if request.cost_budget_usd.is_some() && request.aether_cost_budget.is_none() {
            self.prepare_spawn(&mut request, true).await?;
        }
        let client = self.link.client()?;
        let network = match request.network {
            Some(stated) => stated,
            // A record from before the network was persisted: sent as that
            // daemon sent it, with Aether's default of the moment.
            None => client.daemon_defaults().await?.network_default,
        };
        spawn_with(&client, request, network).await
    }

    async fn spawn_on(
        &self,
        request: SpawnRequest,
        checked: CheckedOn,
    ) -> Result<SpawnedAgent, ArchonError> {
        // The link's own aliases may be gone since the caller's check.
        self.check_choice_in(&request.choice, &checked.aliases)?;
        // Resolving it would await Aether after the caller's check.
        if request.cost_budget_usd.is_some() && request.aether_cost_budget.is_none() {
            return Err(ArchonError::Invalid(
                "a checked create resolves its cost budget before its check".into(),
            ));
        }
        let client = self.link.client_on(checked.connection)?;
        let network = request.network.unwrap_or(checked.network_default);
        spawn_with(&client, request, network).await
    }

    async fn find_spawn(
        &self,
        request: &SpawnRequest,
    ) -> Result<Option<SpawnedAgent>, ArchonError> {
        let client = self.link.client()?;
        let under = (request.role.as_str(), request.parent.as_ref());
        let agent = Self::find_creation(&client, &request.labels, under, &[]).await?;
        match agent {
            Some(agent) => spawned_from(&client, agent, &request.idempotency_key)
                .await
                .map(Some)
                .map_err(|error| {
                    ArchonError::Unavailable(format!(
                        "could not recover frozen stage task: {error}"
                    ))
                }),
            None => Ok(None),
        }
    }

    async fn find_run_node(
        &self,
        request: &RunNodeRequest,
        earlier: &[AetherAgentId],
    ) -> Result<Option<CreatedNode>, ArchonError> {
        let client = self.link.client()?;
        let root = (request.role.as_str(), None);
        Self::find_creation(&client, &request.labels, root, earlier)
            .await?
            .map(|agent| node_from(agent, &request.idempotency_key))
            .transpose()
    }

    async fn host_context(
        &self,
        requested: archon_core::config::HostContext,
    ) -> Result<archon_core::config::HostContext, ArchonError> {
        if requested.is_full() {
            return Ok(requested);
        }
        let client = self.link.client()?;
        assert!(client.welcome().protocol_version >= crate::wire::MIN_PROTOCOL_VERSION);
        assert!(
            !client.welcome().instance_id.is_empty(),
            "the client has an Aether store identity"
        );
        Ok(client.welcome().effective_host_context(requested))
    }

    async fn supports_repository_root(&self) -> Result<bool, ArchonError> {
        Ok(self.link.client()?.welcome().supports_repository_root())
    }

    async fn prepare_spawn(
        &self,
        request: &mut SpawnRequest,
        count_estimated_cost: bool,
    ) -> Result<(), ArchonError> {
        if request.cost_budget_usd.is_none() {
            return Ok(());
        }
        self.check_choice(&request.choice)?;
        let (hard_cap, billing) = match request.aether_cost_budget {
            Some(stored) => (stored, request.cost_billing),
            None => {
                let client = self.link.client()?;
                let models = client.list_models().await?;
                let providers = client.providers().await?;
                cost_enforcement(&request.choice.model, &models, &providers)
            }
        };
        // A subscription's notional dollars are still reported, and counted.
        let accounted = hard_cap || billing == Some(CostBilling::Subscription);
        if !accounted && !count_estimated_cost {
            return Err(ArchonError::Policy(format!(
                "{STAGE_BUDGET_UNENFORCEABLE}{}: Aether cost reporting is \
                 unavailable or unconfirmed and limits.count_estimated_cost is disabled; \
                 enable subscription estimates or choose a cost-reporting model",
                request.choice.model
            )));
        }
        request.aether_cost_budget = Some(hard_cap);
        request.cost_billing = billing;
        Ok(())
    }

    async fn create_run_node(&self, request: RunNodeRequest) -> Result<CreatedNode, ArchonError> {
        let client = self.link.client()?;
        require_host_context(&client, request.host_context)?;
        let agent = client.create_agent(run_node_create_agent(&request)).await?;
        node_from(agent, &request.idempotency_key)
    }

    async fn network_default(&self) -> Result<NetworkPolicy, ArchonError> {
        let defaults = self.link.client()?.daemon_defaults().await?;
        Ok(defaults.network_default)
    }

    async fn event_watermark(&self) -> Result<Option<u64>, ArchonError> {
        let client = self.link.client()?;
        // A live-only subscription reports the global head even after history is pruned.
        let checkpoint = client.subscribe(None, EventQuery::default()).await?;
        Ok(Some(checkpoint.last_seq))
    }

    async fn is_live(&self, agent: &AetherAgentId) -> Result<bool, ArchonError> {
        match self.link.client()?.get_agent(agent).await {
            Ok(found) => Ok(agent_is_live(&found)),
            Err(ArchonError::NotFound(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn is_stopped(&self, agent: &AetherAgentId) -> Result<bool, ArchonError> {
        match self.link.client()?.get_agent(agent).await {
            Ok(found) => Ok(agent_is_stopped(&found)),
            Err(ArchonError::NotFound(_)) => Ok(true),
            Err(error) => Err(error),
        }
    }

    async fn cancel(&self, agent: &AetherAgentId, reason: &str) -> Result<(), ArchonError> {
        self.link.client()?.cancel(agent, reason).await
    }

    async fn wake(&self, agent: &AetherAgentId) -> Result<(), ArchonError> {
        self.link.client()?.wake(agent).await.map(|_| ())
    }

    async fn archive(&self, agent: &AetherAgentId) -> Result<(), ArchonError> {
        self.link.client()?.archive(agent).await
    }

    async fn engine_login(&self, provider: &str) -> Result<Option<String>, ArchonError> {
        assert!(!provider.is_empty(), "a model names its provider");
        let auth = self.link.client()?.auth_status().await?;
        Ok(crate::auth::login_problem(provider, &auth))
    }

    async fn update_agent(
        &self,
        agent: &AetherAgentId,
        update: AgentUpdate,
    ) -> Result<(), ArchonError> {
        assert!(!update.is_empty(), "an update changes something");
        if let Some(choice) = &update.choice {
            self.check_choice(choice)?;
        }
        let patch = agent_patch(update);
        self.link.client()?.update_agent(agent, patch).await?;
        Ok(())
    }

    async fn update_agent_keyed(
        &self,
        agent: &AetherAgentId,
        update: AgentUpdate,
        key: &str,
    ) -> Result<(), ArchonError> {
        assert!(!update.is_empty(), "an update changes something");
        if let Some(choice) = &update.choice {
            self.check_choice(choice)?;
        }
        let patch = agent_patch(update);
        let client = self.link.client()?;
        client.update_agent_keyed(agent, patch, key).await?;
        Ok(())
    }

    async fn supports_subtree_update(&self) -> Result<bool, ArchonError> {
        Ok(self.link.client()?.welcome().supports_subtree_update())
    }

    async fn update_subtree(
        &self,
        agent: &AetherAgentId,
        update: AgentUpdate,
    ) -> Result<(), ArchonError> {
        assert!(
            update.deadline.is_some() || update.cost_budget_usd.is_some(),
            "a subtree update raises a deadline or a budget"
        );
        if let Some(choice) = &update.choice {
            self.check_choice(choice)?;
        }
        let patch = agent_patch(update);
        self.link.client()?.update_subtree(agent, patch).await?;
        Ok(())
    }

    async fn interrupt(&self, agent: &AetherAgentId) -> Result<bool, ArchonError> {
        self.link.client()?.interrupt(agent).await
    }

    /// Two reads however deep the tree: the agent's run, then that run's agents.
    async fn descendants(&self, agent: &AetherAgentId) -> Result<Vec<Descendant>, ArchonError> {
        let client = self.link.client()?;
        let root = match client.get_agent(agent).await {
            Ok(root) => root,
            Err(ArchonError::NotFound(_)) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let run = root.run.ok_or_else(|| {
            ArchonError::Protocol(format!(
                "agent {agent} has no run to list its descendants in"
            ))
        })?;
        let query = AgentQuery {
            run: Some(run),
            // An agent cleared from the view still links what it delegated.
            include_archived: true,
            ..AgentQuery::default()
        };
        Ok(subtree(agent, &client.list_agents(query).await?))
    }

    async fn agent_effort(&self, agent: &AetherAgentId) -> Result<Option<Effort>, ArchonError> {
        let found = match self.link.client()?.get_agent(agent).await {
            Ok(found) => found,
            Err(ArchonError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(found.config.effort.as_deref().and_then(|e| e.parse().ok()))
    }

    async fn pulse(&self, agent: &AetherAgentId) -> Result<Option<TreePulse>, ArchonError> {
        let client = self.link.client()?;
        let tree = live_tree(&client, agent).await?;
        Ok(tree.map(|(root, beneath)| tree_pulse(&root, &beneath)))
    }

    /// One `get_agent`, so the answer is as fresh as a single round trip.
    async fn quota_blocked(&self, agent: &AetherAgentId) -> Result<Option<bool>, ArchonError> {
        match self.link.client()?.get_agent(agent).await {
            Ok(found) => Ok(Some(is_quota_blocked(&found))),
            Err(ArchonError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn open_tool_call(
        &self,
        agent: &AetherAgentId,
    ) -> Result<Option<OpenToolCall>, ArchonError> {
        let client = self.link.client()?;
        crate::tool_calls::open(&client, agent).await
    }

    /// Each agent is told before it is resumed, so the note is in its inbox
    /// when its next turn starts.
    async fn clear_inspection(
        &self,
        lead: &AetherAgentId,
        note: &str,
        idempotency_key: &str,
    ) -> Result<Vec<AetherAgentId>, ArchonError> {
        assert!(!note.trim().is_empty(), "a resumed agent is told why");
        assert!(!idempotency_key.is_empty(), "the note is sent once");
        let client = self.link.client()?;
        let Some((root, beneath)) = live_tree(&client, lead).await? else {
            return Ok(Vec::new());
        };
        let blocked: Vec<AetherAgentId> = std::iter::once(&root)
            .chain(&beneath)
            // A resume only unpauses a paused agent: its block waits for that.
            .filter(|agent| is_blocked_for_inspection(agent) && !agent.paused)
            .map(|agent| agent.id.clone())
            .collect();
        let mut resumed = Vec::with_capacity(blocked.len());
        for agent in blocked {
            let key = format!("{idempotency_key}:{agent}");
            trigger_note(&client, &agent, note, &key).await?;
            match client.resume(&agent, &format!("{key}:resume")).await {
                Ok(()) => resumed.push(agent),
                // Someone else may have resumed it since the tree was read.
                Err(refusal) => match client.get_agent(&agent).await {
                    Ok(now) if !is_blocked_for_inspection(&now) => {}
                    _ => return Err(refusal),
                },
            }
        }
        assert!(
            resumed.len() <= beneath.len() + 1,
            "only agents of the tree"
        );
        Ok(resumed)
    }

    async fn task_outcome(&self, task: &AetherTaskId) -> Result<Option<StageOutcome>, ArchonError> {
        let task = self.link.client()?.get_task(task).await?;
        Ok(task_outcome(&task))
    }

    async fn tree_pause(&self, root: &AetherAgentId) -> Result<TreePause, ArchonError> {
        let client = self.link.client()?;
        // An archived helper still links what it delegated: Aether's subtree
        // pause and resume reach through it, so this read does too.
        let read = match tree_of(&client, root, true).await {
            // Only the lead's own read says it is gone; the listing of its
            // helpers failing says nothing of what is paused beneath it.
            Err(ArchonError::NotFound(what)) => Err(ArchonError::Aether(format!(
                "the agents beneath {root} could not be listed: {what} not found"
            ))),
            read => read,
        };
        let Some((lead, beneath)) = read? else {
            return Err(ArchonError::NotFound(format!("aether agent {root}")));
        };
        assert_eq!(lead.id, *root, "the tree read is of the agent asked about");
        assert!(
            beneath.iter().all(|agent| agent.id != *root),
            "the root is read once"
        );
        Ok(pause_of(std::iter::once(&lead).chain(&beneath)))
    }

    async fn pause_tree(
        &self,
        agent: &AetherAgentId,
        key: &str,
    ) -> Result<Vec<AetherAgentId>, ArchonError> {
        self.link.client()?.pause_tree(agent, key).await
    }

    async fn resume_paused(&self, agent: &AetherAgentId, key: &str) -> Result<(), ArchonError> {
        self.link.client()?.resume(agent, key).await
    }

    async fn resume_tree(&self, agent: &AetherAgentId, key: &str) -> Result<(), ArchonError> {
        match self.link.client()?.resume_tree(agent, key).await {
            // Every member ended or was resumed by someone else: nothing is left to lift.
            Err(error) if error.to_string().contains(NOTHING_PAUSED) => Ok(()),
            result => result,
        }
    }

    async fn agent_turn(&self, agent: &AetherAgentId) -> Result<AgentTurnState, ArchonError> {
        let found = self.link.client()?.get_agent(agent).await?;
        if found.id != *agent {
            return Err(ArchonError::Protocol(format!(
                "asked for agent {agent}, Aether answered {}",
                found.id
            )));
        }
        let state = agent_state(&found);
        let turn = match state.as_str() {
            "running" => AgentTurn::Running,
            "ready" | "waiting" => AgentTurn::Idle,
            "completed" | "failed" => AgentTurn::Ended,
            "cancelled" | "imported" => AgentTurn::Gone,
            // Never guessed: a turn Archon cannot read is no turn it may act on.
            _ => {
                return Err(ArchonError::Protocol(format!(
                    "Aether shows agent {agent} in state {state:?}, which says nothing of its turn"
                )));
            }
        };
        Ok(AgentTurnState {
            turn,
            session: found.engine_session.is_some(),
            task: found.current_task.clone(),
        })
    }

    async fn reopen(
        &self,
        agent: &AetherAgentId,
        message: &str,
        key: &str,
    ) -> Result<archon_core::ports::Reopened, ArchonError> {
        let woken = self.link.client()?.reopen(agent, message, key).await?;
        assert_eq!(woken.id, *agent, "Aether woke the agent asked for");
        // A keyed replay repeats this answer: a refusal, never one to ask again.
        let Some(task) = woken.current_task.clone() else {
            return Err(ArchonError::Aether(format!(
                "Aether woke {agent} on no task; a wake names the task it opened"
            )));
        };
        // Past its resume window Aether drops the session, as a keyed replay
        // shows too: the next turn starts from the checkpoint.
        Ok(archon_core::ports::Reopened {
            task,
            session: woken.engine_session.is_some(),
        })
    }

    async fn ended_in_text(&self, task: &AetherTaskId) -> Result<bool, ArchonError> {
        let record = self.link.client()?.get_task(task).await?;
        if record.id != *task {
            return Err(ArchonError::Protocol(format!(
                "asked for task {task}, Aether answered {}",
                record.id
            )));
        }
        Ok(matches!(
            &record.status,
            TaskStatus::Completed { result } if result.ended_without_completion
        ))
    }

    async fn review_outcome(
        &self,
        agent: &AetherAgentId,
        task: &AetherTaskId,
        roles: Option<&dyn RoleResultReader>,
    ) -> Result<Option<StageOutcome>, ArchonError> {
        review::outcome(&*self.link.client()?, agent, task, roles).await
    }

    async fn review_assignment(
        &self,
        task: &AetherTaskId,
    ) -> Result<serde_json::Value, ArchonError> {
        let record = self.link.client()?.get_task(task).await?;
        if record.id != *task {
            return Err(ArchonError::Protocol(format!(
                "unexpected task for review assignment {task}"
            )));
        }
        Ok(review::assignment(&record.objective))
    }

    async fn review_model(
        &self,
        agent: &AetherAgentId,
        task: &AetherTaskId,
    ) -> Result<Option<ModelRef>, ArchonError> {
        let query = |kind: &str| EventQuery {
            agent: Some(agent.clone()),
            task: Some(task.clone()),
            types: vec![kind.into()],
            ..EventQuery::default()
        };
        let client = self.link.client()?;
        let completed = client.latest_events_raw(query("task.completed"), 1).await?;
        let Some(completed) = completed.first() else {
            return Ok(None);
        };
        let completed_at = review_event_seq(completed, agent, task, "task.completed")?;
        // Native tools can finish the task before their invocation is written.
        let snapshots = client
            .events_before_raw(completed_at, query("snapshot.created"), 1)
            .await?;
        let Some(snapshot) = snapshots.first() else {
            return Ok(None);
        };
        let snapshot_at = review_event_seq(snapshot, agent, task, "snapshot.created")?;
        if snapshot_at >= completed_at {
            return Err(ArchonError::Protocol(format!(
                "execution snapshot of reviewer {agent} task {task} follows its completion"
            )));
        }
        serde_json::from_value(snapshot["kind"]["model"].clone())
            .map(Some)
            .map_err(|error| {
                ArchonError::Protocol(format!("reviewer {agent} execution model: {error}"))
            })
    }

    async fn created_before_settled(
        &self,
        agent: &AetherAgentId,
        task: &AetherTaskId,
        children: &[AetherAgentId],
    ) -> Result<Option<usize>, ArchonError> {
        let own = children.iter().position(|child| child == agent);
        let own = own.expect("the settled agent is among the children asked about");
        let client = self.link.client()?;
        let Some(settled_at) = settled_seq(&client, agent, task).await? else {
            return Ok(None);
        };
        // The children created after it settled are the newest: walk back past them.
        for (at, child) in children.iter().enumerate().skip(own + 1).rev() {
            let Some(created_at) = created_seq(&client, child).await? else {
                return Ok(None);
            };
            if created_at < settled_at {
                return Ok(Some(at + 1));
            }
        }
        assert!(own < children.len(), "it counts among the children");
        Ok(Some(own + 1))
    }

    async fn send_message(
        &self,
        to: &AetherAgentId,
        content: &str,
        idempotency_key: &str,
    ) -> Result<(), ArchonError> {
        self.link
            .client()?
            .send_message(to, content, &[], idempotency_key)
            .await
    }

    async fn send_note(
        &self,
        to: &AetherAgentId,
        note: &str,
        idempotency_key: &str,
    ) -> Result<(), ArchonError> {
        trigger_note(&*self.link.client()?, to, note, idempotency_key).await
    }

    async fn send_note_unless_message(
        &self,
        to: &AetherAgentId,
        note: &str,
        idempotency_key: &str,
    ) -> Result<bool, ArchonError> {
        trigger_note_unless_message(&*self.link.client()?, to, note, idempotency_key).await
    }

    /// Told first, so the note is in its inbox when the probe turn starts.
    async fn release_quota_hold(
        &self,
        to: &AetherAgentId,
        note: &str,
        idempotency_key: &str,
    ) -> Result<(), ArchonError> {
        assert!(!note.trim().is_empty(), "a released agent is told why");
        assert!(!idempotency_key.is_empty(), "the note is sent once");
        let client = self.link.client()?;
        let exhausted = |agent: &Agent| block_reason(agent) == Some("exhausted");
        trigger_note(&client, to, note, idempotency_key).await?;
        let told = client.get_agent(to).await?;
        if !exhausted(&told) {
            return Ok(());
        }
        // A resume only unpauses a paused agent: its hold waits for that.
        if told.paused {
            return Err(ArchonError::Unavailable(format!(
                "agent {to} is paused; its quota hold is lifted once it is resumed"
            )));
        }
        let resume_key = format!("{idempotency_key}:resume");
        match client.resume(to, &resume_key).await {
            Ok(()) => Ok(()),
            // Its probe may have run, or someone resumed it, since it was read.
            Err(refusal) => match client.get_agent(to).await {
                Ok(now) if !exhausted(&now) => Ok(()),
                _ => Err(refusal),
            },
        }
    }

    async fn send_message_with_attachments(
        &self,
        to: &AetherAgentId,
        content: &str,
        idempotency_key: &str,
        attachments: &[archon_core::attachment::ImageAttachment],
    ) -> Result<(), ArchonError> {
        let client = self.link.client()?;
        let version = client.welcome().protocol_version;
        if !attachments.is_empty() && version < crate::wire::IMAGES_PROTOCOL_VERSION {
            let text = format!("{content}\n\n(picture available to the operator only)");
            return client.send_message(to, &text, &[], idempotency_key).await;
        }
        client
            .send_message(to, content, attachments, idempotency_key)
            .await
    }

    async fn resumed_outcome(
        &self,
        agent: &AetherAgentId,
        message: &str,
    ) -> Result<Option<StageOutcome>, ArchonError> {
        let client = self.link.client()?;
        let found = match client.get_agent(agent).await {
            Ok(found) => found,
            Err(ArchonError::NotFound(why)) => return Ok(Some(resumed::lost(&why))),
            Err(error) => return Err(error),
        };
        if !agent_is_live(&found) {
            return Ok(Some(resumed::lost(&ended_why(&found))));
        }
        if !resumed::is_idle(&found) {
            return Ok(None);
        }
        resumed::read(&client, agent, message).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::Timestamp;
    use archon_core::model::{Effort, ModelChoice};

    fn node_id() -> AetherAgentId {
        AetherAgentId::parse("agt_node").unwrap()
    }

    fn request() -> SpawnRequest {
        SpawnRequest {
            references: Vec::new(),
            host_context: Default::default(),
            idempotency_key: "stg_01".into(),
            role: "archon-stage:direct/implement".into(),
            name: "implement · add a greeting".into(),
            objective: "do it".into(),
            instructions: "contract".into(),
            choice: ModelChoice {
                model: "claude-code/claude-opus-5-5".parse().unwrap(),
                effort: Effort::High,
                tier: None,
            },
            workspace: "/work/tree".into(),
            repository: Some("repo".into()),
            repository_root: None,
            labels: [("archon.item".to_owned(), "qi_1".to_owned())].into(),
            hidden_tools: vec!["mcp__archon__enqueue".into()],
            leaf: true,
            cost_budget_usd: Some(5.0),
            aether_cost_budget: None,
            cost_billing: None,
            deadline: None,
            attach_run: None,
            parent: Some(node_id()),
            network: Some(NetworkPolicy::Denied),
            keep: false,
            delegation_policy: None,
        }
    }

    fn node_request() -> RunNodeRequest {
        RunNodeRequest {
            host_context: Default::default(),
            idempotency_key: "prun_01:node:1".into(),
            role: "archon-run:direct".into(),
            name: "add a greeting".into(),
            model: "claude-code/claude-opus-5-5".parse().unwrap(),
            workspace: "/work/tree".into(),
            repository: Some("repo".into()),
            repository_root: None,
            network: NetworkPolicy::Denied,
            labels: [("archon.item".to_owned(), "qi_1".to_owned())].into(),
            attach_run: None,
        }
    }

    #[test]
    fn a_lead_s_worker_policy_rides_in_its_config_and_a_stored_request_sends_none() {
        use archon_core::delegation::{WorkerChoice, WorkerPolicy};
        use archon_core::model_tier::Tier;
        let workers = vec![WorkerChoice::of_tier(Tier::Balanced, Effort::Medium)];
        let policy = WorkerPolicy::new(workers, Some(Tier::Balanced), Some(2))
            .unwrap()
            .with_reviewers(vec!["codex/terra".parse().unwrap()]);
        let lead = SpawnRequest {
            references: Vec::new(),
            leaf: false,
            delegation_policy: Some(policy),
            ..request()
        };
        let frame = serde_json::to_value(stage_create_agent(&lead, NetworkPolicy::Denied)).unwrap();
        let sent = &frame["config"]["delegation_policy"];
        assert_eq!(
            sent["workers"][0],
            serde_json::json!({"tier": "balanced", "effort": "medium"})
        );
        assert_eq!(sent["max_parallel"], 2);
        assert_eq!(sent["exempt_roles"], serde_json::json!(["reviewer"]));
        assert_eq!(sent["exempt_models"][0]["provider"], "codex");
        // A request stored before the field existed loads without it and is resent as it was.
        let mut stored = serde_json::to_value(request()).unwrap();
        assert!(stored.get("delegation_policy").is_none());
        stored.as_object_mut().unwrap().remove("delegation_policy");
        let old: SpawnRequest = serde_json::from_value(stored).unwrap();
        let frame = serde_json::to_value(stage_create_agent(&old, NetworkPolicy::Denied)).unwrap();
        assert!(frame["config"].get("delegation_policy").is_none());
    }

    #[test]
    fn stage_agents_are_keyed_children_of_the_run_node_with_archon_tools_hidden() {
        let create = stage_create_agent(&request(), NetworkPolicy::Denied);
        assert_eq!(create.idempotency_key.as_deref(), Some("stg_01"));
        assert_eq!(create.parent, Some(node_id()));
        assert_eq!(create.name.as_deref(), Some("implement · add a greeting"));
        let config = create.config.unwrap();
        assert!(config.leaf && !config.long_lived);
        assert_eq!(config.effort, Some(Effort::High));
        assert!(
            matches!(config.tools, ToolExposure::Except { ref names } if names.contains("mcp__archon__enqueue"))
        );
    }

    #[test]
    fn a_stage_without_a_node_is_still_a_root() {
        let mut req = request();
        req.parent = None;
        req.network = None;
        let create = stage_create_agent(&req, NetworkPolicy::Allowed);
        assert!(create.parent.is_none());
        let frame = serde_json::to_value(&create).unwrap();
        assert!(frame.get("parent").is_none(), "absent, not null");
        assert_eq!(frame["scope"]["network"], "allowed");
    }

    #[test]
    fn stage_agents_state_network_and_gate_nothing() {
        for network in [NetworkPolicy::Allowed, NetworkPolicy::Denied] {
            let mut req = request();
            req.network = Some(network);
            let create = stage_create_agent(&req, network);
            assert_eq!(create.scope.as_ref().map(|s| s.network), Some(network));
            assert_eq!(create.approval, Some(ApprovalPolicy::none()));
            let frame = serde_json::to_value(&create).unwrap();
            assert_eq!(frame["approval"]["require_for"], serde_json::json!([]));
        }
        let mut req = request();
        req.network = Some(NetworkPolicy::Allowed);
        let allowed = serde_json::to_value(stage_create_agent(&req, NetworkPolicy::Allowed));
        assert_eq!(allowed.unwrap()["scope"]["network"], "allowed");
    }

    #[test]
    #[should_panic(expected = "sent as stored")]
    fn a_persisted_network_is_never_overridden() {
        stage_create_agent(&request(), NetworkPolicy::Allowed);
    }

    #[test]
    fn run_nodes_are_passive_keyed_roots_that_stages_can_narrow() {
        let node = run_node_create_agent(&node_request());
        assert_eq!(node.idempotency_key.as_deref(), Some("prun_01:node:1"));
        assert!(node.parent.is_none() && node.objective.is_none());
        assert!(!node.start, "never scheduled: no turns, no spend");
        assert_eq!(node.name.as_deref(), Some("add a greeting"));
        let config = node.config.as_ref().unwrap();
        assert!(!config.leaf, "a leaf could not take stage agents");
        assert!(!config.long_lived && config.instructions.is_none());
        let ToolExposure::Except { names } = &config.tools else {
            panic!("a node hides Archon's tools: {:?}", config.tools);
        };
        assert!(names.contains("mcp__archon__enqueue"));
        assert_eq!(names.len(), archon_core::mcp_tools::qualified_names().len());
        let frame = serde_json::to_value(&node).unwrap();
        assert_eq!(frame["start"], false);
        assert_eq!(
            frame["scope"]["network"], "denied",
            "as the request recorded"
        );
        assert!(frame.get("objective").is_none());
        let stage = stage_create_agent(&request(), NetworkPolicy::Denied);
        let (node_scope, stage_scope) = (node.scope.unwrap(), stage.scope.unwrap());
        assert_eq!(node_scope.workspace_root, stage_scope.workspace_root);
        assert_eq!(node_scope.repository, stage_scope.repository);
        assert_eq!(node_scope.network, stage_scope.network);
        assert_eq!(node.approval, stage.approval, "equal gates narrow");
    }

    #[test]
    fn liveness_follows_the_status_state() {
        let mut agent: Agent = serde_json::from_value(crate::fake::agent("agt_1", None)).unwrap();
        for state in LIVE_STATES {
            agent.status = serde_json::json!({"state": state});
            assert!(agent_is_live(&agent), "{state}");
        }
        for state in ["completed", "failed", "cancelled", "imported", "bogus"] {
            agent.status = serde_json::json!({"state": state});
            assert!(!agent_is_live(&agent), "{state}");
        }
        agent.status = serde_json::json!({});
        assert_eq!(agent_state(&agent), "unknown");
    }

    #[test]
    fn only_a_state_aether_names_final_is_stopped() {
        let mut agent: Agent = serde_json::from_value(crate::fake::agent("agt_1", None)).unwrap();
        for state in STOPPED_STATES {
            agent.status = serde_json::json!({"state": state});
            assert!(agent_is_stopped(&agent), "{state}");
            assert!(!agent_is_live(&agent), "{state}");
        }
        for state in LIVE_STATES.iter().chain(&["bogus", ""]) {
            agent.status = serde_json::json!({"state": state});
            assert!(!agent_is_stopped(&agent), "{state}");
        }
        for status in [serde_json::json!({}), serde_json::json!({"state": 3})] {
            agent.status = status;
            assert!(!agent_is_stopped(&agent), "{}", agent.status);
            assert!(!agent_is_live(&agent), "{}", agent.status);
        }
    }

    fn held(id: &str, parent: Option<&str>, state: &str) -> Agent {
        let mut value = crate::fake::agent(id, None);
        value["parent"] = serde_json::json!(parent);
        value["status"] = serde_json::json!({"state": state});
        value["config"] = serde_json::json!({"effort": "medium"});
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_tree_s_pause_sorts_who_can_act_from_who_ended_under_a_subtree_pause() {
        // As Aether serializes it: `paused_via` is left out of a pause of one agent.
        let paused = |id: &str, state: &str, via: Option<&str>| -> Agent {
            let mut value = crate::fake::agent(id, None);
            value["status"] = serde_json::json!({"state": state});
            value["paused"] = serde_json::json!(true);
            if let Some(via) = via {
                value["paused_via"] = serde_json::json!(via);
            }
            serde_json::from_value(value).unwrap()
        };
        let tree = [
            paused("agt_lead", "ready", Some("agt_lead")),
            paused("agt_alone", "waiting", None),
            paused("agt_ended", "completed", Some("agt_lead")),
            paused("agt_failed", "failed", Some("agt_node")),
            paused("agt_ended_alone", "completed", None),
            paused("agt_cancelled", "cancelled", Some("agt_lead")),
            held("agt_running", Some("agt_lead"), "running"),
            held("agt_spent", Some("agt_lead"), "blocked"),
            held("agt_done", Some("agt_lead"), "completed"),
        ];
        let found = pause_of(tree.iter());
        let named = |members: &[PausedMember]| -> Vec<(String, Option<String>)> {
            let pair =
                |m: &PausedMember| (m.agent.to_string(), m.via.as_ref().map(|v| v.to_string()));
            members.iter().map(pair).collect()
        };
        let lead = Some("agt_lead".to_owned());
        assert_eq!(
            named(&found.paused),
            [
                ("agt_lead".to_owned(), lead.clone()),
                ("agt_alone".to_owned(), None)
            ]
        );
        let unpaused: Vec<&str> = found.unpaused.iter().map(|a| a.as_str()).collect();
        assert_eq!(unpaused, ["agt_running", "agt_spent"]);
        assert_eq!(
            named(&found.stamped),
            [
                ("agt_ended".to_owned(), lead),
                ("agt_failed".to_owned(), Some("agt_node".to_owned())),
            ],
            "a pause of one agent alone lapses with its end; a cancelled one is not woken"
        );
    }

    #[test]
    fn a_subtree_reaches_through_ended_agents_and_leaves_strangers_out() {
        let id = |raw: &str| AetherAgentId::parse(raw).unwrap();
        let agents = [
            held("agt_lead", Some("agt_node"), "completed"),
            held("agt_child", Some("agt_lead"), "completed"),
            held("agt_grandchild", Some("agt_child"), "running"),
            held("agt_odd", Some("agt_lead"), "bogus"),
            held("agt_sibling", Some("agt_node"), "running"),
            held("agt_cancelled", Some("agt_lead"), "cancelled"),
        ];
        let mut found = subtree(&id("agt_lead"), &agents);
        found.sort_by(|a, b| a.agent.cmp(&b.agent));
        let states: Vec<(&str, &str, DescendantState)> = found
            .iter()
            .map(|d| (d.agent.as_str(), d.parent.as_str(), d.state))
            .collect();
        assert_eq!(
            states,
            [
                ("agt_cancelled", "agt_lead", DescendantState::Stopped),
                ("agt_child", "agt_lead", DescendantState::Completed),
                ("agt_grandchild", "agt_child", DescendantState::Live),
                ("agt_odd", "agt_lead", DescendantState::Live),
            ]
        );
        assert!(found.iter().all(|d| d.effort == Some(Effort::Medium)));
        assert!(subtree(&id("agt_grandchild"), &agents).is_empty());
    }

    #[test]
    fn a_tree_pulse_reads_the_engine_the_newest_event_and_holds() {
        let at = |m: i64| {
            "2026-10-01T00:00:00Z".parse::<Timestamp>().unwrap() + chrono::Duration::minutes(m)
        };
        let old = held("agt_lead", Some("agt_node"), "running");
        let bare = tree_pulse(&old, &[]);
        let expected = TreePulse {
            running: true,
            ..TreePulse::default()
        };
        assert_eq!(bare, expected, "an Aether without the fields");
        assert!(!tree_pulse(&held("agt_lead", None, "ready"), &[]).running);

        let mut lead = old.clone();
        lead.engine_alive = Some(false);
        lead.last_event_at = Some(at(1));
        let mut child = held("agt_child", Some("agt_lead"), "running");
        child.last_event_at = Some(at(5));
        let pulse = tree_pulse(&lead, std::slice::from_ref(&child));
        assert_eq!(pulse.engine_alive, Some(false));
        assert_eq!(pulse.last_event_at, Some(at(5)));
        assert!(!pulse.held);

        child.engine_alive = Some(true);
        assert_eq!(
            tree_pulse(&lead, std::slice::from_ref(&child)).engine_alive,
            Some(true)
        );

        child.status = serde_json::json!({"state": "waiting", "condition":
            {"on": "any", "of": [{"on": "deadline", "at": "2026-10-01T01:00:00Z"},
                                 {"on": "approval", "id": "apr_1"}]}});
        assert!(tree_pulse(&lead, std::slice::from_ref(&child)).held);
        child.status = serde_json::json!({"state": "waiting", "condition": {"on": "inbox"}});
        assert!(!tree_pulse(&lead, std::slice::from_ref(&child)).held);
        child.status = serde_json::json!({"state": "blocked", "reason": {"block": "inspection", "detail": "x"}});
        let inspected = tree_pulse(&lead, std::slice::from_ref(&child));
        assert!(
            !inspected.held && inspected.inspection,
            "an agent blocked for inspection waits for nothing: {inspected:?}"
        );

        child.status = serde_json::json!({"state": "completed"});
        child.paused = true;
        child.paused_via = Some(lead.id.clone());
        let stamped = tree_pulse(&lead, std::slice::from_ref(&child));
        assert!(
            !stamped.held,
            "an ended helper's pause stamp holds no running lead: {stamped:?}"
        );
        child.status = serde_json::json!({"state": "running"});
        assert!(tree_pulse(&lead, std::slice::from_ref(&child)).held);
    }

    #[test]
    fn a_hold_has_a_cause_only_for_an_approval_a_quota_or_credentials() {
        let lead = held("agt_lead", Some("agt_node"), "running");
        let mut child = held("agt_child", Some("agt_lead"), "blocked");
        let read = |child: &Agent| tree_pulse(&lead, std::slice::from_ref(child));
        child.status = serde_json::json!({"state": "blocked", "reason":
            {"block": "exhausted", "class": "usage_limit", "detail": "x"}});
        assert!(read(&child).held && read(&child).held_for_cause);
        assert!(
            !read(&child).quota_blocked,
            "only the agent asked about counts"
        );
        assert!(tree_pulse(&child, &[]).quota_blocked);
        child.status = serde_json::json!({"state": "blocked", "reason":
            {"block": "exhausted", "class": "credentials", "detail": "x"}});
        assert!(
            !tree_pulse(&child, &[]).quota_blocked,
            "credentials are no quota"
        );
        child.status =
            serde_json::json!({"state": "waiting", "condition": {"on": "approval", "id": "apr_1"}});
        assert!(read(&child).held && read(&child).held_for_cause);
        for reason in [
            serde_json::json!({"block": "resource", "holder": "agt_x", "key": "k"}),
            serde_json::json!("blocked by an older Aether"),
        ] {
            child.status = serde_json::json!({"state": "blocked", "reason": reason});
            let pulse = read(&child);
            assert!(
                pulse.held && !pulse.held_for_cause && !pulse.inspection,
                "{pulse:?}"
            );
        }
    }

    #[test]
    fn an_agent_patch_names_only_what_the_update_changes() {
        let budget = AgentUpdate {
            cost_budget_usd: Some(4.0),
            ..AgentUpdate::default()
        };
        let patch = serde_json::to_value(agent_patch(budget)).unwrap();
        assert_eq!(patch, serde_json::json!({"cost_budget": 4.0}));
        let choice = AgentUpdate {
            choice: Some(request().choice),
            ..AgentUpdate::default()
        };
        let patch = agent_patch(choice);
        assert_eq!(patch.model, Some(request().choice.model));
        assert_eq!(patch.effort, Some(Effort::High));
        assert!(patch.cost_budget.is_none() && patch.deadline.is_none());
    }

    #[test]
    #[should_panic(expected = "hard cap")]
    fn a_non_positive_hard_cap_is_a_bug() {
        agent_patch(AgentUpdate {
            cost_budget_usd: Some(0.0),
            ..AgentUpdate::default()
        });
    }

    #[test]
    #[should_panic(expected = "absolute")]
    fn relative_workspaces_are_a_bug() {
        let mut req = request();
        req.workspace = "relative".into();
        stage_create_agent(&req, NetworkPolicy::Denied);
    }

    #[test]
    #[should_panic(expected = "absolute")]
    fn relative_node_workspaces_are_a_bug() {
        let mut req = node_request();
        req.workspace = "relative".into();
        run_node_create_agent(&req);
    }

    fn claude_code(headroom: serde_json::Value) -> ProviderInfo {
        serde_json::from_value(serde_json::json!({"provider": "claude-code",
            "protocol": "claude-code", "engine": true, "headroom": headroom}))
        .unwrap()
    }

    #[test]
    fn only_fresh_subscription_windows_with_headroom_lift_the_hard_cap() {
        let model = ModelRef::new("claude-code", "claude-sonnet-5");
        let window =
            |name: &str, left: u64| serde_json::json!({"name": name, "remaining_percent": left});
        let decide = |windows: Vec<serde_json::Value>, stale: bool| {
            let provider = claude_code(serde_json::json!({"windows": windows, "stale": stale}));
            cost_enforcement(&model, &[], &[provider])
        };
        let subscription = (false, Some(CostBilling::Subscription));
        let unknown = (true, Some(CostBilling::Unknown));
        assert_eq!(
            decide(
                vec![window("five_hour", 58), window("seven_day", 27)],
                false
            ),
            subscription
        );
        // Cached windows a login switched to an API key left behind.
        assert_eq!(decide(vec![window("five_hour", 58)], true), unknown);
        // An exhausted subscription is the likeliest to be switched to a key.
        assert_eq!(
            decide(vec![window("five_hour", 58), window("seven_day", 0)], false),
            unknown
        );
        assert_eq!(decide(vec![window("other", 58)], false), unknown);
        assert_eq!(decide(vec![], false), unknown);
        let no_usage = claude_code(serde_json::Value::Null);
        assert_eq!(cost_enforcement(&model, &[], &[no_usage]), unknown);
    }
}
