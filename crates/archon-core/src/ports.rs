//! The seam between the daemon and Aether. `archon-aether` implements
//! [`AgentBackend`]; the daemon and tests depend only on this trait, so the
//! dispatcher and engine executor can be built and tested against a fake.

use std::collections::BTreeMap;
use std::path::PathBuf;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::Timestamp;
use crate::aether_ids::{AetherAgentId, AetherRunId, AetherTaskId};
use crate::attachment::ImageAttachment;
use crate::error::ArchonError;
use crate::model::{Effort, ModelChoice, ModelRef};
use crate::run::StageOutcome;

/// Aether's scope network knob. An explicit scope is `denied` unless it
/// says otherwise, and a child may not widen its parent's, so Archon states
/// it on every agent and persists what it stated: a request's frame must
/// not change between retries under one idempotency key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicy {
    Denied,
    Allowed,
}

impl NetworkPolicy {
    /// The more restrictive of the two: what a child may state when it
    /// must widen neither.
    pub fn narrower(self, other: Self) -> Self {
        match (self, other) {
            (Self::Allowed, Self::Allowed) => Self::Allowed,
            _ => Self::Denied,
        }
    }
}

/// Everything needed to start one stage agent (ARCHITECTURE §4.5).
/// Whether the dollars an engine reports are what the provider bills.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CostBilling {
    /// Billed per use: an HTTP provider at its configured price.
    Billed,
    /// Notional: a subscription with no marginal cost, which Aether shows by
    /// reporting the login's usage windows (Claude Code's 5-hour and weekly).
    Subscription,
    /// Reported, but the login may be a subscription or an API key: enforced,
    /// and a stop on it is labelled notional cost.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SpawnRequest {
    /// Frozen attachment list; older daemons receive paths in the contract.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<crate::reference::Reference>,
    /// The stage run id: Aether dedupes a retried create under it.
    pub idempotency_key: String,
    /// Resolved before the first create; old requests keep full context.
    #[serde(default)]
    pub host_context: crate::config::HostContext,
    pub role: String,
    pub name: String,
    /// Rendered stage prompt; becomes the agent's task objective.
    pub objective: String,
    /// Stage contract (§8.6), passed as `config.instructions`.
    pub instructions: String,
    pub choice: ModelChoice,
    pub workspace: PathBuf,
    pub repository: Option<String>,
    /// Frozen before creation; absent on requests using the registered name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_root: Option<PathBuf>,
    pub labels: BTreeMap<String, String>,
    /// Tool names hidden from the agent: Archon's (`mcp__archon__*`) and
    /// Aether's own that no stage agent gets.
    pub hidden_tools: Vec<String>,
    /// `false` when the agent may delegate: by its stage's
    /// `allow_delegation` or the item's `tools = yolo`.
    pub leaf: bool,
    /// Archon's grant, retained even when Aether cannot enforce a hard cap.
    pub cost_budget_usd: Option<f64>,
    /// Whether to send the grant as Aether's hard cap. Resolved and persisted
    /// before create_agent so capability changes cannot alter a keyed retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aether_cost_budget: Option<bool>,
    /// Whether the engine bills the dollars it reports, resolved with
    /// `aether_cost_budget`; `None` when it reports none or was not asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_billing: Option<CostBilling>,
    pub deadline: Option<Timestamp>,
    /// Attach to this Aether run (all stages of one pipeline run share one).
    pub attach_run: Option<AetherRunId>,
    /// The pipeline run's node (§4.5), set when the spawn is issued rather
    /// than reserved, so a stored request predating the node still loads.
    #[serde(default)]
    pub parent: Option<AetherAgentId>,
    /// The network stated in the agent's scope, set with `parent`: the
    /// narrower of its node's and Aether's default at that moment. `None`
    /// on a record from before it was persisted; such a request is sent as
    /// that daemon sent it, with Aether's default.
    #[serde(default)]
    pub network: Option<NetworkPolicy>,
    /// The agent outlives its task, so a later attempt of its slot can
    /// resume it by message instead of starting cold (§6.7).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep: bool,
    /// What a delegating agent's workers may run on, sent as Aether's
    /// `config.delegation_policy`. A request stored before it existed has
    /// none, so its keyed retry sends the frame Aether first saw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_policy: Option<crate::delegation::WorkerPolicy>,
}

/// Heads the text of a delivery an archond before 1.6.8 left owed: it recorded no
/// author, so it goes as Archon's note, never as the operator's words.
pub const UNKNOWN_PROVENANCE: &str = "(queued before upgrade; provenance unknown)";

/// Whether `delivered` is the text a resumed attempt was `told`: the same, or, for a
/// marked legacy delivery, the unmarked text an earlier archond sent under its key.
pub fn is_told(delivered: &str, told: &str) -> bool {
    let (delivered, told) = (delivered.trim(), told.trim());
    assert!(!told.is_empty(), "an agent is told something");
    if delivered == told {
        return true;
    }
    let unmarked = told.strip_prefix(UNKNOWN_PROVENANCE).map(str::trim);
    unmarked.is_some_and(|unmarked| !unmarked.is_empty() && unmarked == delivered)
}

/// A resumed attempt's outcome from its final message (§6.7): failed after
/// `FAILED:`, `BLOCKED:` or `ESCALATE:`, else its summary and `structured`.
pub fn resumed_reply_outcome(reply: &str) -> StageOutcome {
    const FAILED_PREFIX: &str = "FAILED:";
    let reply = reply.trim();
    assert!(!reply.is_empty(), "a silent turn is not an answer");
    if let Some(why) = reply.strip_prefix(FAILED_PREFIX) {
        let error = match why.trim() {
            "" => "the stage agent reported that it could not fix its work".to_owned(),
            why => why.to_owned(),
        };
        return StageOutcome::Failed {
            error,
            infra: false,
        };
    }
    if StageOutcome::ends_run(reply) {
        return StageOutcome::Failed {
            error: reply.to_owned(),
            infra: false,
        };
    }
    let (summary, structured) = handed_in(reply);
    StageOutcome::Completed {
        summary,
        structured,
    }
}

/// The object of `reply`'s last fenced `json` block, and its summary: what
/// comes before the block, or the whole reply when that is all or more follows.
fn handed_in(reply: &str) -> (String, Option<serde_json::Value>) {
    const OPEN: &str = "```json";
    const CLOSE: &str = "```";
    assert_eq!(reply, reply.trim(), "the reply comes trimmed");
    for (at, _) in reply.rmatch_indices(OPEN) {
        // A stream reads one value and leaves the closing fence unread.
        let block = &reply[at + OPEN.len()..];
        let mut values = serde_json::Deserializer::from_str(block).into_iter();
        let Some(Ok(data @ serde_json::Value::Object(_))) = values.next() else {
            continue;
        };
        // Without its closing fence the block runs to the reply's end.
        let rest = &block[values.byte_offset()..];
        let after = rest.split_once(CLOSE).map_or("", |(_, after)| after);
        let said = reply[..at].trim();
        // Text after the record is read where it stands in the reply's
        // Markdown: cut out, an indented example would turn into a verdict.
        let whole = said.is_empty() || !after.trim().is_empty();
        let summary = if whole { reply } else { said };
        assert!(!summary.is_empty(), "a reply has a summary");
        return (summary.to_owned(), Some(data));
    }
    (reply.to_owned(), None)
}

/// The passive Aether agent under which one pipeline run's stage agents
/// sit (ARCHITECTURE §4.5). It is created but never started, so it takes no
/// turns and costs nothing; it exists so Aether's tree mirrors Archon's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RunNodeRequest {
    /// `<pipeline run id>:node:<generation>`; a new generation replaces a
    /// node Aether lost.
    pub idempotency_key: String,
    /// Resolved before the first create; old requests keep full context.
    #[serde(default)]
    pub host_context: crate::config::HostContext,
    pub role: String,
    pub name: String,
    /// Inherited by children that state none; the first stage's model.
    pub model: ModelRef,
    /// The run's worktree: a child's scope must sit inside its parent's.
    pub workspace: PathBuf,
    pub repository: Option<String>,
    /// Frozen before creation; absent on requests using the registered name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_root: Option<PathBuf>,
    /// Aether's default for new roots when the node was requested. A
    /// stage agent under the node may state it or narrower, never wider.
    pub network: NetworkPolicy,
    pub labels: BTreeMap<String, String>,
    /// Attach to the run's Aether run when one exists already.
    pub attach_run: Option<AetherRunId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SpawnedAgent {
    pub agent: AetherAgentId,
    pub task: AetherTaskId,
    pub run: AetherRunId,
}

/// A run node Aether created: its id, and the Aether run it and every
/// stage agent under it belong to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreatedNode {
    pub agent: AetherAgentId,
    pub run: AetherRunId,
}

/// Whether Aether still runs an agent beneath another, and how it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescendantState {
    /// Not ended, or in a state Archon does not know: it may still act.
    Live,
    Completed,
    /// Failed, cancelled or imported: it ended without completing.
    Stopped,
}

/// What a reopening wake did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reopened {
    /// The task the woken agent works on now.
    pub task: AetherTaskId,
    /// Whether the woken agent still holds its engine session. Aether drops
    /// it past its resume window: the agent restarts from its checkpoint.
    pub session: bool,
}

/// Where an agent's turn stands in Aether, as a resume decides by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTurn {
    /// `running`: mid-turn, so nothing may wake it.
    Running,
    /// `completed` or `failed`: a keyed wake reopens it on a new task.
    Ended,
    /// Between turns (`ready`, `waiting`, `blocked`, `created`): a kept
    /// agent a keyed message reaches on its own task.
    Idle,
    /// `cancelled` or imported: it cannot go on.
    Gone,
}

/// [`AgentTurn`] with whether the agent holds an engine session now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTurnState {
    pub turn: AgentTurn,
    pub session: bool,
    /// The task Aether holds the agent on, if any.
    pub task: Option<crate::aether_ids::AetherTaskId>,
}

/// An agent beneath another in Aether's tree, as Aether holds it now.
#[derive(Debug, Clone, PartialEq)]
pub struct Descendant {
    pub agent: AetherAgentId,
    /// The agent asked about for a direct child, a descendant otherwise.
    pub parent: AetherAgentId,
    pub model: ModelRef,
    /// The role it was delegated with, such as `reviewer`.
    pub role: String,
    /// `None` when its config states none Archon can read.
    pub effort: Option<Effort>,
    pub state: DescendantState,
    /// The task it was given, kept after it ends; `None` before it has one.
    pub task: Option<AetherTaskId>,
    /// When Aether stops it; `None` when it has no deadline.
    pub deadline: Option<Timestamp>,
    /// Aether's hard cap in dollars; `None` when it has none.
    pub cost_budget_usd: Option<f64>,
}

/// A paused agent of a tree, as Aether holds it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PausedMember {
    pub agent: AetherAgentId,
    /// The root of the subtree pause holding it; `None` under a pause of it alone.
    pub via: Option<AetherAgentId>,
}

/// How a pause stands in one agent's tree, the root included, from one read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TreePause {
    /// The paused members that can still act.
    pub paused: Vec<PausedMember>,
    /// The members that can still act and are not paused: Aether's subtree
    /// resume lifts a provider suspension from such a one.
    pub unpaused: Vec<AetherAgentId>,
    /// The members that completed or failed under a subtree pause: Aether
    /// keeps its stamp, a wake brings them back paused, and only a subtree
    /// resume lifts it from one that ended.
    pub stamped: Vec<PausedMember>,
}

/// What Aether reports of an agent tree's pulse, for the stage watchdog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TreePulse {
    /// The lead agent's `engine_alive`, or `Some(true)` when any agent of
    /// the tree reports a live engine; `None` from an Aether that lacks it.
    pub engine_alive: Option<bool>,
    /// The latest `last_event_at` over the tree; `None` when none reports one.
    pub last_event_at: Option<Timestamp>,
    /// An agent of the tree waits for an approval or is `blocked` for any
    /// reason but inspection: silence is expected then.
    pub held: bool,
    /// Some hold is one Aether names a lasting cause for: an approval, a
    /// usage or quota limit, or credentials.
    pub held_for_cause: bool,
    /// An agent of the tree is `blocked` for inspection: a tool call it
    /// started has no known outcome, as after an Aether restart. Not `held`.
    pub inspection: bool,
    /// Aether holds an agent of the tree `running`, so it owes events.
    pub running: bool,
    /// The agent asked about, not its tree, is `blocked` on a spent quota or
    /// usage limit; `false` from an Aether that names no exhaustion class.
    pub quota_blocked: bool,
}

/// A tool call an agent's current turn started and has no outcome for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenToolCall {
    /// Aether's id of the call.
    pub id: String,
    pub name: String,
    /// The shell command it runs, when its input names one.
    pub command: Option<String>,
    pub requested_at: Timestamp,
    /// The agent's newest tool, message or turn event, at or after
    /// `requested_at`: nothing of the agent came since.
    pub last_event_at: Timestamp,
}

/// A change to a live agent; `None` leaves that part as it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentUpdate {
    /// Model and effort together: the policy judges the pair that will run.
    pub choice: Option<ModelChoice>,
    /// Aether's hard cap in dollars, for an agent whose spawn sent one
    /// (`SpawnRequest::aether_cost_budget`).
    pub cost_budget_usd: Option<f64>,
    pub deadline: Option<Timestamp>,
}

impl AgentUpdate {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// What a stage's create was checked on, read before the check so that only
/// the create itself is awaited after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedOn {
    /// The link connection whose model catalog the create was checked against.
    pub connection: u64,
    /// Aether's default, stated by a request frozen before networks were.
    pub network_default: NetworkPolicy,
    /// That catalog's aliases: the policy re-check reads its lists in them.
    pub aliases: std::collections::BTreeMap<ModelRef, ModelRef>,
}

/// A role reviewer's result as the daemon reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleRead {
    /// The canonical verification role, such as `code_reviewer`.
    pub role: String,
    /// The reviewed commit, resolved to its full id.
    pub head: String,
    /// The start of the reviewed range, resolved to its full id, when one is stated.
    pub base: Option<String>,
}

/// A role result the daemon would record as infrastructure: why, and the canonical
/// role its labels name when they name one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleUnread {
    pub role: Option<String>,
    pub why: String,
}

/// Reads a role reviewer's result by the daemon's rules, its range resolved in the
/// repository.
#[async_trait]
pub trait RoleResultReader: Send + Sync {
    async fn read(
        &self,
        summary: &str,
        structured: Option<&serde_json::Value>,
    ) -> Result<Result<RoleRead, RoleUnread>, ArchonError>;
}

#[async_trait]
pub trait AgentBackend: Send + Sync {
    /// Create and start a stage agent. Safe to retry with the same
    /// `idempotency_key`; implementations re-check the model policy.
    async fn spawn(&self, request: SpawnRequest) -> Result<SpawnedAgent, ArchonError>;

    /// [`spawn`](Self::spawn) sent only on the connection its model catalog
    /// was checked on, awaiting nothing more than the create; another is
    /// `Unavailable`.
    async fn spawn_on(
        &self,
        request: SpawnRequest,
        _checked: CheckedOn,
    ) -> Result<SpawnedAgent, ArchonError> {
        self.spawn(request).await
    }

    /// Look up a previously issued create without creating an agent.
    async fn find_spawn(
        &self,
        _request: &SpawnRequest,
    ) -> Result<Option<SpawnedAgent>, ArchonError> {
        Err(ArchonError::Unavailable(
            "backend cannot look up a frozen stage create".into(),
        ))
    }

    /// Look up a previously issued node create without creating an agent.
    /// `earlier` are other creates' nodes its labels alone cannot tell apart.
    async fn find_run_node(
        &self,
        _request: &RunNodeRequest,
        _earlier: &[AetherAgentId],
    ) -> Result<Option<CreatedNode>, ArchonError> {
        Err(ArchonError::Unavailable(
            "backend cannot look up a frozen run node".into(),
        ))
    }

    /// Resolve a new agent's context before storing its keyed request.
    async fn host_context(
        &self,
        _requested: crate::config::HostContext,
    ) -> Result<crate::config::HostContext, ArchonError> {
        Ok(crate::config::HostContext::Full)
    }

    /// Whether new runs can derive their memory scope from the registered checkout.
    async fn supports_repository_root(&self) -> Result<bool, ArchonError> {
        Ok(false)
    }

    /// Resolve budget enforcement before the request is persisted and sent.
    async fn prepare_spawn(
        &self,
        _request: &mut SpawnRequest,
        _count_estimated_cost: bool,
    ) -> Result<(), ArchonError> {
        Ok(())
    }

    /// Create, without starting, the node a pipeline run's stage agents are
    /// parented under. Safe to retry with the same `idempotency_key`.
    async fn create_run_node(&self, request: RunNodeRequest) -> Result<CreatedNode, ArchonError>;

    /// Aether's `[network] default` for new roots, as its `status` reports
    /// it now. A new run node states it; a newly bound stage agent states
    /// no wider.
    async fn network_default(&self) -> Result<NetworkPolicy, ArchonError>;

    /// Whether Aether still holds `agent` in a non-terminal state; an agent
    /// Aether no longer knows is `false`, not an error.
    async fn is_live(&self, agent: &AetherAgentId) -> Result<bool, ArchonError>;

    /// Whether Aether holds `agent` in a state it names final (completed,
    /// failed, cancelled or imported), or no longer knows it. Stricter than
    /// `!is_live`: a state Archon does not know, or none, is `false`.
    async fn is_stopped(&self, agent: &AetherAgentId) -> Result<bool, ArchonError>;

    /// The Aether event log head before asking a kept agent to act again.
    /// A backend without an event log returns `None`.
    async fn event_watermark(&self) -> Result<Option<u64>, ArchonError> {
        Ok(None)
    }

    /// Revive the failed `agent` in place, with its transcript and session;
    /// `Err` when Aether refuses, as it does for an agent that did not fail.
    async fn wake(&self, agent: &AetherAgentId) -> Result<(), ArchonError>;

    /// Why `provider`'s engine cannot run now, as Aether's login state says
    /// it; `None` once it can. Probes an engine held for a failed login.
    async fn engine_login(&self, provider: &str) -> Result<Option<String>, ArchonError>;

    /// Ask Aether to cancel an agent and its live descendants. Aether cancels
    /// cooperatively: `Ok` means accepted, not that any of them has ended.
    async fn cancel(&self, agent: &AetherAgentId, reason: &str) -> Result<(), ArchonError>;

    /// Clear the finished `agent` out of Aether's live view; Aether keeps it
    /// in its store. `NotFound` for an agent it does not know, `Invalid` or
    /// `InvalidTransition` for a live one; archiving twice is `Ok`.
    async fn archive(&self, agent: &AetherAgentId) -> Result<(), ArchonError>;

    /// Change a live agent in place; it keeps its transcript. Implementations
    /// re-check the model policy. Aether decides when a new model takes over.
    async fn update_agent(
        &self,
        agent: &AetherAgentId,
        update: AgentUpdate,
    ) -> Result<(), ArchonError>;

    /// [`Self::update_agent`] with Aether's idempotency `key`, so a repeat
    /// applies once.
    async fn update_agent_keyed(
        &self,
        agent: &AetherAgentId,
        update: AgentUpdate,
        key: &str,
    ) -> Result<(), ArchonError>;

    /// Whether [`Self::update_subtree`] is served (Aether's `subtree_update`).
    async fn supports_subtree_update(&self) -> Result<bool, ArchonError> {
        Ok(false)
    }

    /// [`Self::update_agent`], in one call that also raises the deadline and
    /// budget of every live agent beneath `agent` whose own is lower.
    async fn update_subtree(
        &self,
        agent: &AetherAgentId,
        _update: AgentUpdate,
    ) -> Result<(), ArchonError> {
        Err(ArchonError::Unavailable(format!(
            "this backend cannot update the agents beneath {agent} in one call"
        )))
    }

    /// Stop the turn `agent` is in; it then waits for its next message.
    /// `false` when it was in no turn.
    async fn interrupt(&self, agent: &AetherAgentId) -> Result<bool, ArchonError>;

    /// Every agent beneath `agent` at any depth, ended ones included; none
    /// when Aether no longer knows `agent`.
    async fn descendants(&self, agent: &AetherAgentId) -> Result<Vec<Descendant>, ArchonError>;

    /// The effort `agent` was created with; `None` when its config states
    /// none Archon can read, or Aether no longer knows it.
    async fn agent_effort(&self, agent: &AetherAgentId) -> Result<Option<Effort>, ArchonError>;

    /// The pulse of `agent` and everything beneath it; `None` when Aether no
    /// longer knows `agent`. A backend that cannot tell reports an empty pulse.
    async fn pulse(&self, _agent: &AetherAgentId) -> Result<Option<TreePulse>, ArchonError> {
        Ok(Some(TreePulse::default()))
    }

    /// Whether Aether blocks `agent` itself on a spent quota, read with as
    /// few calls as the backend can; `None` when Aether no longer knows it.
    async fn quota_blocked(&self, agent: &AetherAgentId) -> Result<Option<bool>, ArchonError> {
        Ok(self.pulse(agent).await?.map(|pulse| pulse.quota_blocked))
    }

    /// The tool call `agent`'s current turn left open; `None` when there is
    /// none, or the backend cannot tell.
    async fn open_tool_call(
        &self,
        _agent: &AetherAgentId,
    ) -> Result<Option<OpenToolCall>, ArchonError> {
        Ok(None)
    }

    /// Resume every agent of `lead`'s tree that Aether blocked for
    /// inspection, each told `note` first; the agents resumed. `Err` when
    /// Aether refuses or does not answer.
    async fn clear_inspection(
        &self,
        _lead: &AetherAgentId,
        _note: &str,
        _idempotency_key: &str,
    ) -> Result<Vec<AetherAgentId>, ArchonError> {
        Err(ArchonError::Invalid(
            "this backend cannot resume an agent blocked for inspection".into(),
        ))
    }

    /// `None` while the task is still open; the settled outcome otherwise.
    async fn task_outcome(&self, task: &AetherTaskId) -> Result<Option<StageOutcome>, ArchonError>;

    /// How a pause stands in `root`'s tree now: every member that can still
    /// act, paused or not, and the ended ones a subtree pause still stamps.
    async fn tree_pause(&self, _root: &AetherAgentId) -> Result<TreePause, ArchonError> {
        Err(ArchonError::Unavailable(
            "this backend cannot read which agents of a tree are paused".into(),
        ))
    }

    /// Pause `agent` and every live agent beneath it, keeping their context.
    /// `Ok` names those it paused or took over from another pause of them.
    async fn pause_tree(
        &self,
        _agent: &AetherAgentId,
        _key: &str,
    ) -> Result<Vec<AetherAgentId>, ArchonError> {
        Err(ArchonError::Unavailable(
            "this backend cannot pause an agent tree".into(),
        ))
    }

    /// Unpause the tree [`Self::pause_tree`] paused, under the same `key` on a
    /// repeat, and clear the stamp of its ended members, the root's included.
    /// Aether lifts a provider suspension from a member not paused.
    async fn resume_tree(&self, _agent: &AetherAgentId, _key: &str) -> Result<(), ArchonError> {
        Err(ArchonError::Unavailable(
            "this backend cannot resume an agent tree".into(),
        ))
    }

    /// Unpause `agent` alone under `key`: one [`Self::pause_tree`] paused in
    /// a tree where someone else holds another member paused.
    async fn resume_paused(&self, _agent: &AetherAgentId, _key: &str) -> Result<(), ArchonError> {
        Err(ArchonError::Unavailable(
            "this backend cannot resume a paused agent".into(),
        ))
    }

    /// Where `agent`'s turn stands now, from Aether's agent state. `Err`
    /// when it cannot be read: a resume then refuses rather than guess.
    async fn agent_turn(&self, agent: &AetherAgentId) -> Result<AgentTurnState, ArchonError> {
        Err(ArchonError::Aether(format!(
            "this backend cannot read whether agent {agent} is in its turn"
        )))
    }

    /// Wake `agent` with `message` under `key`: a finished agent reopens on a
    /// new task in its own conversation (Aether 1.5.4), and a repeat under
    /// `key` replays the first answer. A refusal from an older runtime.
    async fn reopen(
        &self,
        _agent: &AetherAgentId,
        _message: &str,
        _key: &str,
    ) -> Result<Reopened, ArchonError> {
        Err(ArchonError::Aether(
            "resuming an agent needs Aether 1.5.4 or later".into(),
        ))
    }

    /// Whether the settled `task` ended in plain text, its agent never calling
    /// `complete_task` (Aether 1.5.4); `false` from a runtime that does not say.
    async fn ended_in_text(&self, _task: &AetherTaskId) -> Result<bool, ArchonError> {
        Ok(false)
    }

    /// The final text of a settled reviewer, using task-scoped history when available.
    /// `roles` reads role results under the role strategy; `None` keeps the latest text.
    async fn review_outcome(
        &self,
        _agent: &AetherAgentId,
        task: &AetherTaskId,
        _roles: Option<&dyn RoleResultReader>,
    ) -> Result<Option<StageOutcome>, ArchonError> {
        self.task_outcome(task).await
    }

    /// Range named by the task objective, including when the reviewer failed before reporting.
    async fn review_assignment(
        &self,
        _task: &AetherTaskId,
    ) -> Result<serde_json::Value, ArchonError> {
        Ok(serde_json::Value::Null)
    }

    /// Model that settled a review task, when the execution history is available.
    async fn review_model(
        &self,
        _agent: &AetherAgentId,
        _task: &AetherTaskId,
    ) -> Result<Option<ModelRef>, ArchonError> {
        Ok(None)
    }

    /// How many of `children`, one lead's own children in creation order and never
    /// its grandchildren, Aether created before `agent`'s `task` settled; `None` when its events cannot say.
    async fn created_before_settled(
        &self,
        _agent: &AetherAgentId,
        _task: &AetherTaskId,
        _children: &[AetherAgentId],
    ) -> Result<Option<usize>, ArchonError> {
        Ok(None)
    }

    /// Put `content` in `to`'s inbox, labelled an authenticated operator
    /// instruction: only for the operator's own words; Archon's go by
    /// [`Self::send_note`]. Retry-safe per `idempotency_key` and content.
    async fn send_message(
        &self,
        to: &AetherAgentId,
        content: &str,
        idempotency_key: &str,
    ) -> Result<(), ArchonError>;

    /// Put Archon's own `note` in `to`'s inbox as a trigger from Archon, so
    /// Aether never labels it an operator instruction. Retry-safe per key.
    async fn send_note(
        &self,
        to: &AetherAgentId,
        note: &str,
        idempotency_key: &str,
    ) -> Result<(), ArchonError>;

    /// [`Self::send_note`], saying what `to`'s inbox holds under the key: `true`
    /// for this note, `false` for a message an earlier archond sent under it.
    async fn send_note_unless_message(
        &self,
        to: &AetherAgentId,
        note: &str,
        idempotency_key: &str,
    ) -> Result<bool, ArchonError>;

    /// Tell `to` Archon's `note`, then lift the quota block Aether holds it
    /// under, which only a person's message or a resume lifts. Retry-safe per key.
    async fn release_quota_hold(
        &self,
        to: &AetherAgentId,
        note: &str,
        idempotency_key: &str,
    ) -> Result<(), ArchonError> {
        self.send_note(to, note, idempotency_key).await
    }

    /// [`Self::send_message`] with pictures. A backend that cannot carry
    /// them sends the text with a note that a picture exists, never the
    /// picture.
    async fn send_message_with_attachments(
        &self,
        to: &AetherAgentId,
        content: &str,
        idempotency_key: &str,
        attachments: &[ImageAttachment],
    ) -> Result<(), ArchonError> {
        if attachments.is_empty() {
            return self.send_message(to, content, idempotency_key).await;
        }
        let text = format!("{content}\n\n(picture available to the operator only)");
        self.send_message(to, &text, idempotency_key).await
    }

    /// How the turn ended in which a kept agent took `message` (§6.7): `None`
    /// while it works, an `infra` failure when it is gone or said nothing.
    async fn resumed_outcome(
        &self,
        agent: &AetherAgentId,
        message: &str,
    ) -> Result<Option<StageOutcome>, ArchonError>;
}

#[cfg(test)]
mod tests {
    use super::NetworkPolicy::{Allowed, Denied};

    /// A marked legacy delivery is told whether Aether holds it marked, as sent
    /// after the upgrade, or unmarked, as an earlier archond sent it; no other text.
    #[test]
    fn a_marked_legacy_delivery_is_told_by_either_text() {
        use super::{UNKNOWN_PROVENANCE, is_told};
        let marked = format!("{UNKNOWN_PROVENANCE} Use the v2 client.");
        assert!(is_told(&marked, &marked));
        assert!(
            is_told(" Use the v2 client.\n", &marked),
            "sent before the upgrade"
        );
        assert!(is_told("Use the v2 client.", "Use the v2 client."));
        assert!(!is_told("Use the v1 client.", &marked));
        assert!(!is_told(UNKNOWN_PROVENANCE, &marked));
        assert!(
            !is_told("", UNKNOWN_PROVENANCE),
            "a bare mark tells nothing else"
        );
        let unmarked = "Use the v2 client.";
        assert!(
            !is_told(&marked, unmarked),
            "only the told text is unmarked"
        );
    }

    #[test]
    fn a_resumed_reply_is_a_summary_unless_it_starts_with_a_failure_prefix() {
        use super::resumed_reply_outcome;
        use crate::run::StageOutcome;
        let done = resumed_reply_outcome("  Fixed the null check in src/a.rs; tests pass.\n");
        let summary = "Fixed the null check in src/a.rs; tests pass.".to_owned();
        let structured = None;
        assert_eq!(
            done,
            StageOutcome::Completed {
                summary,
                structured
            }
        );
        let failed = resumed_reply_outcome("FAILED: the API this needs does not exist");
        let error = "the API this needs does not exist".to_owned();
        assert_eq!(
            failed,
            StageOutcome::Failed {
                error,
                infra: false
            }
        );
        let blocked = resumed_reply_outcome("BLOCKED: needs a deploy key");
        assert!(blocked.is_operator_blocker(), "{blocked:?}");
        let escalated = resumed_reply_outcome("ESCALATE: this needs a schema migration first");
        assert!(
            matches!(&escalated, StageOutcome::Failed { error, .. } if StageOutcome::ends_run(error)),
            "{escalated:?}"
        );
        let bare = resumed_reply_outcome("FAILED:");
        assert!(matches!(bare, StageOutcome::Failed { ref error, .. } if !error.is_empty()));
    }

    /// A resumed agent of the stage whose result archond ships hands the
    /// ship record in with its message: its task took `structured` once.
    #[test]
    fn a_resumed_reply_hands_in_the_object_of_its_last_json_block() {
        use super::resumed_reply_outcome;
        use crate::run::StageOutcome;
        let body = "Shown as:\n```json\n{\"a\": 1}\n```";
        let record = serde_json::json!({"commit": "c0ffee", "pr": {"body": body}});
        let reply = format!("Fixed the null check.\n\n```json\n{record}\n```\nThat is all.");
        let StageOutcome::Completed {
            summary,
            structured,
        } = resumed_reply_outcome(&reply)
        else {
            panic!("a reply with a record completes");
        };
        assert_eq!(summary, reply, "more follows the record: kept as sent");
        assert_eq!(
            structured,
            Some(record.clone()),
            "fences in a string are text"
        );
        let reply = format!("Fixed the null check.\n\n```json\n{record}\n```");
        let outcome = resumed_reply_outcome(&reply);
        assert!(
            matches!(&outcome, StageOutcome::Completed { summary, structured }
                if summary == "Fixed the null check." && structured.as_ref() == Some(&record)),
            "{outcome:?}"
        );

        for plain in [
            "Fixed it.",
            "Fixed it.\n```json\nnot json\n```",
            "```json\n[1]\n```",
        ] {
            let StageOutcome::Completed {
                summary,
                structured,
            } = resumed_reply_outcome(plain)
            else {
                panic!("{plain} completes");
            };
            assert_eq!((summary.as_str(), structured), (plain, None));
        }
        let only = resumed_reply_outcome("```json\n{\"a\": 1}\n```");
        assert!(matches!(only, StageOutcome::Completed { ref summary, .. } if !summary.is_empty()));
    }

    /// A failure stated after the record is part of the reply as sent: the
    /// summary keeps it, so no record beside it hides the stated fail.
    #[test]
    fn a_resumed_reply_keeps_a_failure_stated_after_its_record() {
        use super::resumed_reply_outcome;
        use crate::run::StageOutcome;
        let record = serde_json::json!({"commit": "c0ffee"});
        for reply in [
            format!("Here is the record.\n```json\n{record}\n```\nVERDICT: FAIL"),
            format!("```json\n{record}\n```\nVERDICT: FAIL"),
        ] {
            let StageOutcome::Completed {
                summary,
                structured,
            } = resumed_reply_outcome(&reply)
            else {
                panic!("{reply} completes");
            };
            assert_eq!(structured.as_ref(), Some(&record));
            assert!(summary.ends_with("VERDICT: FAIL"), "{summary}");
            assert!(
                StageOutcome::states_failure(&summary, structured.as_ref()),
                "{summary}"
            );
        }
        // An indented line is code in the reply as sent, and stays an example.
        let quoted = format!("Done.\n```json\n{record}\n```\n\n    VERDICT: FAIL");
        let StageOutcome::Completed {
            summary,
            structured,
        } = resumed_reply_outcome(&quoted)
        else {
            panic!("{quoted} completes");
        };
        assert_eq!(structured.as_ref(), Some(&record));
        assert!(
            !StageOutcome::states_failure(&summary, structured.as_ref()),
            "{summary}"
        );
    }

    #[test]
    fn the_narrower_network_denies_unless_both_allow() {
        assert_eq!(Allowed.narrower(Allowed), Allowed);
        assert_eq!(Allowed.narrower(Denied), Denied);
        assert_eq!(Denied.narrower(Allowed), Denied);
        assert_eq!(Denied.narrower(Denied), Denied);
    }
}
