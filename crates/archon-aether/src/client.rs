//! One multiplexed connection to `aetherd` (ARCHITECTURE §4.1–4.3).
//!
//! Contract: one reader task routes replies to waiting requests by id and
//! events to their subscription's channel; a dropped connection fails every
//! waiter and closes every channel with the disconnect reason (the id-0
//! notice when the daemon sent one).

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::attachment::ImageAttachment;
use archon_core::conversation::ConversationPage;
use archon_core::error::ArchonError;
use archon_core::protocol::McpHealth;
use serde::de::DeserializeOwned;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use crate::connection::{BoxRead, BoxWrite, EventSink, Router, Shared, WRITE_QUEUE, run_writer};
use crate::events::AetherEvent;
use crate::github::{WatcherConfig, WatcherStatus};
use crate::wire::{
    Agent, AgentPatch, AgentQuery, ArchiveTarget, CLIENT_NAME, COMPACTION_TOKENS_FEATURE,
    CONVERSATION_FEATURE, Command, CreateAgent, DaemonDefaults, EventQuery, ExpiredSpan,
    HISTORY_EXPIRED_FEATURE, Hello, IMAGES_PROTOCOL_VERSION, InboxItem, MIN_PROTOCOL_VERSION,
    ModelInfo, NOTE_LEVEL_PROTOCOL_VERSION, NOTES_FEATURE, NOTES_PROTOCOL_VERSION, NoteLevel,
    PROTOCOL_VERSION, ProviderInfo, RawReply, Subscribed, Task, Welcome,
};

/// Events Aether replays to a subscription per page, each page checked
/// whole against expired history.
const REPLAY_PAGE: usize = 500;
/// Default per-request timeout; nothing waits forever on a silent daemon.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Default events buffered per subscription before it is closed as overflowed.
pub const EVENT_CAPACITY: usize = 4096;

/// Aether's floor for a TCP token (`aether_protocol::auth::MIN_TOKEN_CHARS`).
const MIN_TOKEN_CHARS: usize = 32;

#[derive(Clone, PartialEq, Eq)]
pub enum Endpoint {
    Unix(PathBuf),
    /// `host:port` and the token (at least 32 characters).
    Tcp {
        address: String,
        token: String,
    },
}

/// Manual so a `?endpoint` in a log line can never print the TCP token.
impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unix(path) => f.debug_tuple("Unix").field(path).finish(),
            Self::Tcp { address, .. } => f
                .debug_struct("Tcp")
                .field("address", address)
                .field("token", &"<redacted>")
                .finish(),
        }
    }
}

impl Endpoint {
    /// `[aether] address` + token env when set, else the configured socket,
    /// else Aether's own resolution (`AETHER_SOCKET`, runtime dir, data dir).
    pub fn from_config(config: &archon_core::config::AetherConfig) -> Result<Self, ArchonError> {
        if let Some(address) = &config.address {
            let token = std::env::var(&config.token_env).map_err(|_| {
                ArchonError::Config(format!(
                    "[aether] address is set but ${} holds no token",
                    config.token_env
                ))
            })?;
            if token.chars().count() < MIN_TOKEN_CHARS {
                return Err(ArchonError::Config(format!(
                    "${} must hold at least {MIN_TOKEN_CHARS} characters",
                    config.token_env
                )));
            }
            return Ok(Self::Tcp {
                address: address.clone(),
                token,
            });
        }
        Ok(Self::Unix(
            config.socket.clone().unwrap_or_else(default_socket_path),
        ))
    }
}

/// Where `aetherd` listens, resolved exactly as Aether resolves it.
pub fn default_socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("AETHER_SOCKET") {
        return PathBuf::from(path);
    }
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime).join("aether").join("aetherd.sock");
    }
    let home_data = || std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"));
    let data = std::env::var_os("AETHER_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            let base = std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .or_else(home_data);
            base.map(|b| b.join("aether"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    data.join("aetherd.sock")
}

/// Tuning for one connection. The defaults are what `archond` runs with;
/// tests shrink them to exercise timeouts and overflow quickly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientOptions {
    pub request_timeout: Duration,
    /// Events buffered per subscription; overflow closes the subscription.
    pub event_capacity: usize,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            request_timeout: REQUEST_TIMEOUT,
            event_capacity: EVENT_CAPACITY,
        }
    }
}

/// A live subscription; events arrive in `seq` order. When the stream ends
/// (disconnect, overflow) [`Subscription::next`] says why, so the pump resubscribes.
/// Dropping it unsubscribes.
#[derive(Debug)]
pub struct Subscription {
    pub id: u64,
    /// The seq the stream starts after: `after` when given, else the log's
    /// head. With `after: None`, persist it as the cursor before any event.
    pub last_seq: u64,
    pub events: mpsc::Receiver<AetherEvent>,
    closed: Arc<OnceLock<String>>,
    released: Arc<Notify>,
}

/// Hands the release to the connection's reader task, which unsubscribes;
/// closing first lets the reader see which stream was dropped. Never blocks.
impl Drop for Subscription {
    fn drop(&mut self) {
        self.events.close();
        self.released.notify_one();
    }
}

impl Subscription {
    /// The next event, or `Err` with the close reason once every event
    /// accepted before the close has been handed out.
    pub async fn next(&mut self) -> Result<AetherEvent, ArchonError> {
        match self.events.recv().await {
            Some(event) => Ok(event),
            None => Err(ArchonError::Unavailable(self.close_reason())),
        }
    }

    /// Why the stream ended; a generic reason while it is still open.
    pub fn close_reason(&self) -> String {
        self.closed
            .get()
            .cloned()
            .unwrap_or_else(|| "aether connection closed".to_owned())
    }
}

/// Background tasks of one connection, aborted together when it is dropped.
#[derive(Debug, Default)]
struct Tasks(Vec<JoinHandle<()>>);

impl Drop for Tasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

#[derive(Debug)]
pub struct AetherClient {
    shared: Arc<Shared>,
    welcome: Welcome,
    options: ClientOptions,
    _tasks: Tasks,
}

/// How a hello went: welcomed, or refused as `incompatible` with Aether's
/// message, which names the window it serves.
enum Handshake {
    Welcomed(AetherClient),
    Incompatible(String),
}

impl AetherClient {
    /// Handshake at the preferred protocol, falling back to the newest served version down to 17.
    /// Incompatible refusals report both protocol windows.
    pub async fn connect(endpoint: &Endpoint) -> Result<Self, ArchonError> {
        Self::connect_with(endpoint, ClientOptions::default()).await
    }

    pub async fn connect_with(
        endpoint: &Endpoint,
        options: ClientOptions,
    ) -> Result<Self, ArchonError> {
        assert!(
            options.event_capacity > 0,
            "event_capacity must be positive"
        );
        let refusal = match Self::connect_at(endpoint, options, PROTOCOL_VERSION).await? {
            Handshake::Welcomed(client) => return Ok(client),
            Handshake::Incompatible(message) => message,
        };
        // Aether hangs up after refusing a hello, so the fallback reconnects.
        let Some(older) = fallback_version(&refusal) else {
            return Err(ArchonError::Aether(incompatible_message(&refusal)));
        };
        tracing::warn!(
            protocol = older,
            "aetherd serves an older Aether protocol; images need {IMAGES_PROTOCOL_VERSION} \
             and command notes {NOTES_PROTOCOL_VERSION}"
        );
        match Self::connect_at(endpoint, options, older).await? {
            Handshake::Welcomed(client) => Ok(client),
            Handshake::Incompatible(message) => {
                Err(ArchonError::Aether(incompatible_message(&message)))
            }
        }
    }

    /// One connection whose hello asks for protocol `version`.
    async fn connect_at(
        endpoint: &Endpoint,
        options: ClientOptions,
        version: u32,
    ) -> Result<Handshake, ArchonError> {
        let (read, write) = open(endpoint, options.request_timeout).await?;
        let (lines_tx, lines_rx) = mpsc::channel(WRITE_QUEUE);
        let shared = Arc::new(Shared::new(lines_tx, options.request_timeout));
        let mut tasks = Tasks::default();
        tasks
            .0
            .push(tokio::spawn(run_writer(write, lines_rx, shared.clone())));
        let router = Router::new(shared.clone(), options.event_capacity);
        tasks.0.push(tokio::spawn(router.run(read)));
        let token = match endpoint {
            Endpoint::Tcp { token, .. } => Some(token.clone()),
            Endpoint::Unix(_) => None,
        };
        let welcome = match handshake(&shared, token, version).await? {
            Ok(welcome) => welcome,
            Err(message) => return Ok(Handshake::Incompatible(message)),
        };
        if let Some(idle) = welcome.idle_timeout_secs {
            tasks.0.push(tokio::spawn(keepalive(
                shared.clone(),
                keepalive_period(idle),
            )));
        }
        tracing::info!(
            daemon = %welcome.daemon_version,
            instance = %welcome.instance_id,
            protocol = welcome.protocol_version,
            "connected to aetherd"
        );
        Ok(Handshake::Welcomed(Self {
            shared,
            welcome,
            options,
            _tasks: tasks,
        }))
    }

    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// `false` once the reader or writer saw the connection end.
    pub fn is_connected(&self) -> bool {
        self.shared.disconnect_reason().is_none()
    }

    /// Why the connection ended (the id-0 notice when Aether sent one).
    pub fn disconnect_reason(&self) -> Option<String> {
        self.shared.disconnect_reason()
    }

    /// Send one command and return the reply payload after checking its
    /// kind equals `expected` (e.g. `"agent"`, `"task"`, `"ok"`).
    pub async fn request(
        &self,
        command: Command,
        expected: &str,
    ) -> Result<serde_json::Value, ArchonError> {
        assert!(!expected.is_empty(), "every Aether reply has a kind");
        let raw = self.shared.call(&command, None).await??;
        check_kind(&raw, expected)?;
        Ok(raw.data)
    }

    pub(crate) async fn typed<T: DeserializeOwned>(
        &self,
        command: Command,
        expected: &str,
    ) -> Result<T, ArchonError> {
        let data = self.request(command, expected).await?;
        serde_json::from_value(data).map_err(|error| {
            ArchonError::Protocol(format!("`{expected}` reply did not decode: {error}"))
        })
    }

    /// Stream events with `seq > after` (`None`: live only). Deltas are
    /// never requested.
    pub async fn subscribe(
        &self,
        after: Option<u64>,
        query: EventQuery,
    ) -> Result<Subscription, ArchonError> {
        let (events_tx, events) = mpsc::channel(self.options.event_capacity);
        let closed = Arc::new(OnceLock::new());
        let sink = EventSink::new(events_tx, closed.clone());
        // Built before the request, so a caller cancelled as the reply
        // arrives still releases the stream the reader installs.
        let mut subscription = Subscription {
            id: 0,
            last_seq: 0,
            events,
            closed,
            released: self.shared.released(),
        };
        let command = Command::Subscribe {
            after,
            query,
            deltas: false,
        };
        let raw = self.shared.call(&command, Some(sink)).await??;
        check_kind(&raw, "subscribed")?;
        let subscribed: Subscribed = serde_json::from_value(raw.data)?;
        assert!(subscribed.id > 0, "the router refuses subscription id 0");
        subscription.id = subscribed.id;
        subscription.last_seq = subscribed.last_seq;
        Ok(subscription)
    }

    pub async fn ping(&self) -> Result<(), ArchonError> {
        self.request(Command::Ping, "ok").await.map(drop)
    }

    pub async fn create_agent(&self, request: CreateAgent) -> Result<Agent, ArchonError> {
        assert!(!request.role.is_empty(), "Aether requires a role");
        if let Some(config) = &request.config
            && config.host_context != self.welcome.effective_host_context(config.host_context)
        {
            return Err(ArchonError::Invalid(
                "Aether lacks host_context; negotiate full before creating an agent".into(),
            ));
        }
        if request.repository_root.is_some()
            && request
                .scope
                .as_ref()
                .is_some_and(|scope| scope.repository.is_some())
        {
            return Err(ArchonError::Invalid(
                "repository_root and scope.repository are exclusive".into(),
            ));
        }
        if request
            .repository_root
            .as_ref()
            .is_some_and(|root| !root.is_absolute())
        {
            return Err(ArchonError::Invalid(
                "repository_root must be a registered absolute checkout".into(),
            ));
        }
        if request.repository_root.is_some() && !self.welcome.supports_repository_root() {
            return Err(ArchonError::Unavailable(
                "Aether lacks repository_root required by the frozen creation request".into(),
            ));
        }
        let agent: Agent = self
            .typed(Command::CreateAgent(Box::new(request)), "agent")
            .await?;
        Ok(agent)
    }

    pub async fn get_agent(&self, id: &AetherAgentId) -> Result<Agent, ArchonError> {
        let agent: Agent = self
            .typed(Command::GetAgent { id: id.clone() }, "agent")
            .await?;
        ensure_same(id.as_str(), agent.id.as_str(), "get_agent")?;
        Ok(agent)
    }

    /// The agent's inbox after a per-agent sequence, oldest first.
    pub async fn inbox_after(
        &self,
        agent: &AetherAgentId,
        after: u64,
    ) -> Result<Vec<InboxItem>, ArchonError> {
        let items: Vec<InboxItem> = self
            .typed(
                Command::GetInbox {
                    agent: agent.clone(),
                    after,
                },
                "inbox",
            )
            .await?;
        if items
            .iter()
            .any(|item| &item.agent_id != agent || item.seq <= after)
            || items.windows(2).any(|pair| pair[0].seq >= pair[1].seq)
        {
            return Err(ArchonError::Protocol(format!(
                "get_inbox for {agent} returned items outside the requested inbox sequence"
            )));
        }
        Ok(items)
    }

    /// The agents `query` selects, as Aether holds them now.
    pub async fn list_agents(&self, query: AgentQuery) -> Result<Vec<Agent>, ArchonError> {
        self.typed(Command::ListAgents { query }, "agents").await
    }

    pub async fn get_task(&self, id: &AetherTaskId) -> Result<Task, ArchonError> {
        let task: Task = self
            .typed(Command::GetTask { id: id.clone() }, "task")
            .await?;
        ensure_same(id.as_str(), task.id.as_str(), "get_task")?;
        Ok(task)
    }

    pub async fn update_agent(
        &self,
        id: &AetherAgentId,
        patch: AgentPatch,
    ) -> Result<Agent, ArchonError> {
        self.patch_agent(id, patch, false, None).await
    }

    /// [`Self::update_agent`] with an idempotency key, so a repeat applies once.
    pub async fn update_agent_keyed(
        &self,
        id: &AetherAgentId,
        patch: AgentPatch,
        idempotency_key: &str,
    ) -> Result<Agent, ArchonError> {
        assert!(!idempotency_key.is_empty(), "a keyed update has a key");
        self.patch_agent(id, patch, false, Some(idempotency_key))
            .await
    }

    /// [`Self::update_agent`] whose deadline or cost budget also raises every
    /// live descendant's where lower. Refused here unless aetherd lists
    /// `subtree_update`: an older one would raise `id` alone.
    pub async fn update_subtree(
        &self,
        id: &AetherAgentId,
        patch: AgentPatch,
    ) -> Result<Agent, ArchonError> {
        assert!(
            patch.deadline.is_some() || patch.cost_budget.is_some(),
            "a subtree update raises a deadline or a budget"
        );
        let welcome = self.welcome();
        if !welcome.supports_subtree_update() {
            return Err(ArchonError::Unavailable(format!(
                "aetherd {} does not serve a subtree update",
                welcome.daemon_version
            )));
        }
        self.patch_agent(id, patch, true, None).await
    }

    async fn patch_agent(
        &self,
        id: &AetherAgentId,
        patch: AgentPatch,
        subtree: bool,
        idempotency_key: Option<&str>,
    ) -> Result<Agent, ArchonError> {
        let command = Command::UpdateAgent {
            id: id.clone(),
            patch,
            subtree,
            idempotency_key: idempotency_key.map(str::to_owned),
        };
        let agent: Agent = self.typed(command, "agent").await?;
        ensure_same(id.as_str(), agent.id.as_str(), "update_agent")?;
        Ok(agent)
    }

    /// Add a display-only note to `agent`'s transcript; it starts no turn. A
    /// `level` is sent only to an aetherd that speaks protocol 24.
    pub async fn append_note(
        &self,
        agent: &AetherAgentId,
        text: &str,
        level: Option<NoteLevel>,
    ) -> Result<(), ArchonError> {
        assert!(!text.trim().is_empty(), "a note says something");
        let welcome = self.welcome();
        if !welcome.features.iter().any(|f| f == NOTES_FEATURE) {
            return Err(ArchonError::Unavailable(format!(
                "aetherd {} does not serve append_note (protocol {})",
                welcome.daemon_version, welcome.protocol_version
            )));
        }
        let level = level.filter(|_| welcome.protocol_version >= NOTE_LEVEL_PROTOCOL_VERSION);
        let command = Command::AppendNote {
            agent: agent.clone(),
            text: text.to_owned(),
            level,
            links: Vec::new(),
            important: false,
        };
        self.request(command, "note_appended").await.map(drop)
    }

    /// Whether aetherd applies a per-agent `compaction_tokens` at creation.
    pub fn serves_compaction_tokens(&self) -> bool {
        let features = &self.welcome().features;
        features.iter().any(|f| f == COMPACTION_TOKENS_FEATURE)
    }

    /// Whether aetherd keeps important posts and serves `get_conversation`.
    pub fn serves_conversation(&self) -> bool {
        let features = &self.welcome().features;
        features.iter().any(|f| f == CONVERSATION_FEATURE)
    }

    fn require_conversation(&self, what: &str) -> Result<(), ArchonError> {
        if self.serves_conversation() {
            return Ok(());
        }
        let welcome = self.welcome();
        Err(ArchonError::Unavailable(format!(
            "aetherd {} does not serve {what} (protocol {}, no `{CONVERSATION_FEATURE}` feature)",
            welcome.daemon_version, welcome.protocol_version
        )))
    }

    /// Append an important note: a post the operator reads in every view of
    /// `agent`'s transcript and in its conversation. Starts no turn.
    pub async fn post(
        &self,
        agent: &AetherAgentId,
        text: &str,
        links: &[String],
    ) -> Result<(), ArchonError> {
        assert!(!text.trim().is_empty(), "a post says something");
        assert!(
            links.iter().all(|link| !link.trim().is_empty()),
            "a post's links are not blank"
        );
        self.require_conversation("important posts")?;
        let command = Command::AppendNote {
            agent: agent.clone(),
            text: text.to_owned(),
            level: None,
            links: links.to_vec(),
            important: true,
        };
        self.request(command, "note_appended").await.map(drop)
    }

    /// The important entries of `agent`'s conversation after `after` (the
    /// newest page when `None`), at most `limit` events read.
    pub async fn conversation(
        &self,
        agent: &AetherAgentId,
        after: Option<u64>,
        before: Option<u64>,
        limit: Option<u32>,
    ) -> Result<ConversationPage, ArchonError> {
        assert!(limit != Some(0), "a page reads at least one event");
        self.require_conversation("get_conversation")?;
        let command = Command::GetConversation {
            agent: agent.clone(),
            after,
            before,
            limit,
            important_only: true,
        };
        let page: ConversationPage = self.typed(command, "conversation").await?;
        if !page.is_ordered() || page.entries.iter().any(|e| !e.important) {
            return Err(ArchonError::Protocol(format!(
                "aetherd's conversation page {}..={} is out of order or holds unimportant entries",
                page.from_seq, page.to_seq
            )));
        }
        Ok(page)
    }

    /// Deliver a keyed message to `to`'s inbox. Images need an aetherd that
    /// speaks protocol 19; an older one would deliver the text alone, so a
    /// message with images is refused here instead.
    pub async fn send_message(
        &self,
        to: &AetherAgentId,
        content: &str,
        images: &[ImageAttachment],
        idempotency_key: &str,
    ) -> Result<(), ArchonError> {
        assert!(
            !idempotency_key.is_empty(),
            "operator messages are always keyed"
        );
        assert!(
            !content.trim().is_empty() || !images.is_empty(),
            "a message says something or shows something"
        );
        let welcome = self.welcome();
        if !images.is_empty() && welcome.protocol_version < IMAGES_PROTOCOL_VERSION {
            return Err(ArchonError::Unavailable(format!(
                "aetherd {} speaks protocol {}, and images need {IMAGES_PROTOCOL_VERSION}; \
                 upgrade Aether, or send the message without images",
                welcome.daemon_version, welcome.protocol_version
            )));
        }
        let command = Command::SendMessage {
            to: to.clone(),
            content: content.to_owned(),
            subtree: false,
            attachments: images.to_vec(),
            idempotency_key: Some(idempotency_key.to_owned()),
        };
        self.request(command, "message_sent").await.map(drop)
    }

    /// One page of the events matching `query` with `seq > after`, oldest
    /// first; Aether caps a page at 5000.
    pub async fn events_after(
        &self,
        after: u64,
        query: EventQuery,
        limit: usize,
    ) -> Result<Vec<AetherEvent>, ArchonError> {
        let raw = self.events_after_raw(after, query, limit).await?;
        let events = raw
            .into_iter()
            .map(crate::events::parse_event)
            .collect::<Result<Vec<AetherEvent>, _>>()
            .map_err(|e| ArchonError::Protocol(format!("`events` reply did not decode: {e}")))?;
        if events.iter().any(|e| e.seq <= after) {
            return Err(ArchonError::Protocol(format!(
                "`events` reply is not a page of events after {after}"
            )));
        }
        Ok(events)
    }

    /// [`Self::events_after`] undecoded, for what the decoded kinds leave out.
    pub async fn events_after_raw(
        &self,
        after: u64,
        query: EventQuery,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, ArchonError> {
        assert!(limit > 0, "a page holds at least one event");
        let command = Command::GetEvents {
            after,
            limit,
            query,
        };
        let raw: Vec<serde_json::Value> = self.typed(command, "events").await?;
        if raw.len() > limit {
            return Err(ArchonError::Protocol(format!(
                "`events` reply holds {} events, more than the {limit} asked for",
                raw.len()
            )));
        }
        Ok(raw)
    }

    /// The newest `limit` events matching `query`, newest first and
    /// undecoded, for readers of event types Archon does not decode.
    pub async fn latest_events_raw(
        &self,
        query: EventQuery,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, ArchonError> {
        self.events_before_raw(u64::MAX, query, limit).await
    }

    /// The newest `limit` events matching `query` with `seq < before`,
    /// newest first and undecoded: one page of a walk back through history.
    pub async fn events_before_raw(
        &self,
        before: u64,
        query: EventQuery,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, ArchonError> {
        assert!(limit > 0, "a page holds at least one event");
        assert!(query.before.is_none(), "`before` names where the page ends");
        let command = Command::GetEvents {
            after: 0,
            limit,
            query: EventQuery {
                before: Some(before),
                ..query
            },
        };
        let raw: Vec<serde_json::Value> = self.typed(command, "events").await?;
        if raw.len() > limit {
            return Err(ArchonError::Protocol(format!(
                "`events` reply holds {} events, more than the {limit} asked for",
                raw.len()
            )));
        }
        Ok(raw)
    }

    /// The span of deleted history that a replay of `query` after `after`
    /// would reach within its first page, read from Aether's refusal: by the
    /// `history_expired` code when the daemon lists that feature, else by
    /// the text of its `not_found`. Unlike a subscription's replay, a refused
    /// `get_events` leaves the connection open.
    pub async fn expired_history(
        &self,
        after: u64,
        query: EventQuery,
    ) -> Result<Option<ExpiredSpan>, ArchonError> {
        let command = Command::GetEvents {
            after,
            limit: REPLAY_PAGE,
            query,
        };
        let refusal = match self.shared.call(&command, None).await? {
            Ok(raw) => return check_kind(&raw, "events").map(|()| None),
            Err(refusal) => refusal,
        };
        let span = match self.welcome.supports_history_expired() {
            true => refusal.expired_span(),
            false => refusal.expired_span_in_text(),
        };
        match span {
            Some(span) if span.last > after => Ok(Some(span)),
            Some(span) => Err(ArchonError::Protocol(format!(
                "aetherd reported expired history {span} that a read after {after} cannot reach"
            ))),
            None => Err(refusal.into()),
        }
    }

    pub async fn trigger(
        &self,
        agent: &AetherAgentId,
        payload: serde_json::Value,
        idempotency_key: &str,
    ) -> Result<(), ArchonError> {
        assert!(
            !idempotency_key.is_empty(),
            "archon triggers are always keyed"
        );
        let command = Command::Trigger {
            agent: agent.clone(),
            source: CLIENT_NAME.to_owned(),
            payload,
            idempotency_key: Some(idempotency_key.to_owned()),
        };
        self.request(command, "ok").await.map(drop)
    }

    /// Keyed by the question, so a retry after a lost acknowledgement gets
    /// the first delivery back instead of a refusal of an answered question.
    pub async fn reply_to_question(
        &self,
        to: &AetherAgentId,
        question_seq: u64,
        content: &str,
    ) -> Result<(), ArchonError> {
        assert!(question_seq > 0, "event seqs start at 1");
        let command = Command::ReplyToQuestion {
            to: to.clone(),
            question_seq,
            content: content.to_owned(),
            idempotency_key: Some(format!("archon-answer-{to}-{question_seq}")),
        };
        self.request(command, "message_sent").await.map(drop)
    }

    pub async fn cancel(&self, agent: &AetherAgentId, reason: &str) -> Result<(), ArchonError> {
        let command = Command::Cancel {
            agent: agent.clone(),
            reason: Some(reason.to_owned()),
        };
        self.request(command, "ok").await.map(drop)
    }

    /// Have Aether compact `agent`'s context before its next turn.
    pub async fn compact(&self, agent: &AetherAgentId) -> Result<(), ArchonError> {
        let command = Command::Compact {
            agent: agent.clone(),
        };
        self.request(command, "ok").await.map(drop)
    }

    /// Stop the turn `agent` is in. `false` when it was in none.
    pub async fn interrupt(&self, agent: &AetherAgentId) -> Result<bool, ArchonError> {
        #[derive(serde::Deserialize)]
        struct Interrupted {
            was_running: bool,
        }
        let command = Command::Interrupt {
            agent: agent.clone(),
        };
        let reply: Interrupted = self.typed(command, "interrupted").await?;
        Ok(reply.was_running)
    }

    /// Revive a failed agent in place; `Err` when Aether refuses.
    pub async fn wake(&self, agent: &AetherAgentId) -> Result<Agent, ArchonError> {
        let woken: Agent = self
            .typed(
                Command::Wake {
                    agent: agent.clone(),
                    message: None,
                    idempotency_key: None,
                },
                "agent",
            )
            .await?;
        ensure_same(agent.as_str(), woken.id.as_str(), "wake")?;
        Ok(woken)
    }

    /// Wake `agent` with `message`: a finished agent reopens on a new task in
    /// its own conversation. A retry under the same `key` opens no second task.
    pub async fn reopen(
        &self,
        agent: &AetherAgentId,
        message: &str,
        key: &str,
    ) -> Result<Agent, ArchonError> {
        assert!(
            !message.trim().is_empty(),
            "a reopening wake carries a message"
        );
        assert!(!key.is_empty(), "a reopening wake is keyed");
        let welcome = self.welcome();
        if !welcome.supports_wake_message() {
            // A refusal, not an outage: retrying cannot help until Aether is updated.
            return Err(ArchonError::Aether(format!(
                "resuming an agent needs Aether 1.5.4 or later; aetherd {} does not serve a wake with a message",
                welcome.daemon_version
            )));
        }
        let command = Command::Wake {
            agent: agent.clone(),
            message: Some(message.to_owned()),
            idempotency_key: Some(key.to_owned()),
        };
        let woken: Agent = self.typed(command, "agent").await?;
        ensure_same(agent.as_str(), woken.id.as_str(), "wake")?;
        Ok(woken)
    }

    /// Clear the finished `agent` out of Aether's live view. Aether refuses a
    /// live agent and one it does not know; an archived one is a no-op.
    pub async fn archive(&self, agent: &AetherAgentId) -> Result<(), ArchonError> {
        let command = Command::Archive {
            target: ArchiveTarget::Agent(agent.clone()),
            archived: true,
        };
        let moved: Vec<Agent> = self.typed(command, "agents").await?;
        if moved.iter().any(|a| a.id.as_str() != agent.as_str()) {
            return Err(ArchonError::Protocol(format!(
                "archive of {agent} moved another agent"
            )));
        }
        Ok(())
    }

    /// Recreate a failed or cancelled agent from its checkpoint as a new id.
    pub async fn restart(&self, agent: &AetherAgentId) -> Result<Agent, ArchonError> {
        let command = Command::Restart {
            agent: agent.clone(),
        };
        let successor: Agent = self.typed(command, "agent").await?;
        if successor.id == *agent {
            return Err(ArchonError::Protocol(format!(
                "restart of {agent} returned the same id, not a successor"
            )));
        }
        Ok(successor)
    }

    /// Pause `agent` and every live agent beneath it under `key`; one created
    /// beneath it later is born paused. `Ok` names the agents this pause moved.
    pub async fn pause_tree(
        &self,
        agent: &AetherAgentId,
        key: &str,
    ) -> Result<Vec<AetherAgentId>, ArchonError> {
        check_key(key)?;
        let command = Command::Pause {
            agent: agent.clone(),
            subtree: true,
            idempotency_key: Some(key.to_owned()),
        };
        let paused: crate::wire::Paused = self.typed(command, "paused").await?;
        Ok(paused.agents.into_iter().map(|moved| moved.id).collect())
    }

    /// Unpause `agent`'s subtree under `key`. Only for a tree Archon paused:
    /// a member that is not paused has a provider suspension lifted instead.
    pub async fn resume_tree(&self, agent: &AetherAgentId, key: &str) -> Result<(), ArchonError> {
        check_key(key)?;
        let command = Command::Resume {
            agent: agent.clone(),
            subtree: true,
            idempotency_key: Some(key.to_owned()),
        };
        self.request(command, "agents").await.map(drop)
    }

    /// Resume `agent` alone under `key`: lift its pause, else its wait or the
    /// inspection it is blocked for. `Err` when Aether refuses, as for a running agent.
    pub async fn resume(&self, agent: &AetherAgentId, key: &str) -> Result<(), ArchonError> {
        check_key(key)?;
        let command = Command::Resume {
            agent: agent.clone(),
            subtree: false,
            idempotency_key: Some(key.to_owned()),
        };
        self.request(command, "agents").await.map(drop)
    }

    /// Aether's defaults for new roots, read from `status`.
    pub async fn daemon_defaults(&self) -> Result<DaemonDefaults, ArchonError> {
        self.typed(Command::Status, "status").await
    }

    /// Have Aether delete the workspaces of its finished agents, the reply a
    /// `storage_report`. Bounded by the request timeout. Refused locally when
    /// the daemon does not list the `storage` feature.
    pub async fn storage_gc(&self) -> Result<serde_json::Value, ArchonError> {
        if !self.welcome.supports_storage() {
            return Err(ArchonError::Unavailable(
                "this aetherd does not serve storage_gc".into(),
            ));
        }
        let report = self
            .request(Command::StorageGc { dry_run: false }, "storage_report")
            .await?;
        match report.is_object() {
            true => Ok(report),
            false => Err(ArchonError::Protocol(
                "`storage_report` reply was not an object".into(),
            )),
        }
    }

    pub async fn list_models(&self) -> Result<Vec<ModelInfo>, ArchonError> {
        self.typed(Command::ListModels, "models").await
    }

    pub async fn list_retired_models(&self) -> Result<Vec<crate::wire::RetiredModel>, ArchonError> {
        self.typed(Command::ListRetiredModels, "retired_models")
            .await
    }

    /// Each enabled provider's login state, as `aether auth --json` prints it.
    pub async fn auth_status(&self) -> Result<Vec<crate::auth::AuthInfo>, ArchonError> {
        self.typed(Command::AuthStatus, "auth").await
    }

    pub async fn providers(&self) -> Result<Vec<ProviderInfo>, ArchonError> {
        self.typed(Command::Providers, "providers").await
    }

    /// Aether's view of the MCP server `server`, without contacting it.
    pub async fn mcp_health(&self, server: &str) -> Result<McpHealth, ArchonError> {
        self.mcp_servers(server, false).await
    }

    /// Ask Aether to reconnect the MCP server `server`; its health after.
    pub async fn refresh_mcp(&self, server: &str) -> Result<McpHealth, ArchonError> {
        self.mcp_servers(server, true).await
    }

    /// The GitHub watcher's config, revision and per-repository health.
    pub async fn github_watcher(&self) -> Result<WatcherStatus, ArchonError> {
        self.watcher(Command::GetGithubWatcher).await
    }

    /// One watcher command.
    async fn watcher(&self, command: Command) -> Result<WatcherStatus, ArchonError> {
        let raw = self.shared.call(&command, None).await??;
        check_kind(&raw, "github_watcher")?;
        serde_json::from_value(raw.data).map_err(|error| {
            ArchonError::Protocol(format!("`github_watcher` reply did not decode: {error}"))
        })
    }

    /// Replace the watcher config if it is still at `expected_revision`;
    /// the new status. Aether allows this for local operators only.
    pub async fn configure_github_watcher(
        &self,
        config: WatcherConfig,
        expected_revision: u64,
    ) -> Result<WatcherStatus, ArchonError> {
        let command = Command::ConfigureGithubWatcher {
            config,
            expected_revision,
        };
        let status = self.watcher(command).await?;
        if status.revision <= expected_revision {
            return Err(ArchonError::Protocol(format!(
                "configure_github_watcher left revision {} (edited {expected_revision})",
                status.revision
            )));
        }
        Ok(status)
    }

    async fn mcp_servers(&self, server: &str, refresh: bool) -> Result<McpHealth, ArchonError> {
        assert!(!server.is_empty(), "ask about one named server, not all");
        let command = Command::McpServers {
            refresh,
            server: Some(server.to_owned()),
        };
        match self.request(command, "mcp_servers").await {
            Ok(servers) => crate::mcp::server_health(&servers, server),
            // Aether refuses to name a server it never loaded.
            Err(ArchonError::NotFound(_)) => Ok(McpHealth::NotLoaded),
            Err(error) => Err(error),
        }
    }
}

async fn open(endpoint: &Endpoint, limit: Duration) -> Result<(BoxRead, BoxWrite), ArchonError> {
    let connecting = async {
        match endpoint {
            Endpoint::Unix(path) => open_unix(path).await,
            Endpoint::Tcp { address, .. } => open_tcp(address).await,
        }
    };
    tokio::time::timeout(limit, connecting).await.map_err(|_| {
        ArchonError::Unavailable(format!("connecting to aetherd timed out after {limit:?}"))
    })?
}

async fn open_unix(path: &std::path::Path) -> Result<(BoxRead, BoxWrite), ArchonError> {
    let stream = tokio::net::UnixStream::connect(path)
        .await
        .map_err(|e| ArchonError::io(format!("connecting to aetherd at {}", path.display()), e))?;
    let (read, write) = stream.into_split();
    Ok((Box::new(read), Box::new(write)))
}

async fn open_tcp(address: &str) -> Result<(BoxRead, BoxWrite), ArchonError> {
    let stream = tokio::net::TcpStream::connect(address)
        .await
        .map_err(|e| ArchonError::io(format!("connecting to aetherd at {address}"), e))?;
    stream
        .set_nodelay(true)
        .map_err(|e| ArchonError::io("setting TCP_NODELAY", e))?;
    let (read, write) = stream.into_split();
    Ok((Box::new(read), Box::new(write)))
}

/// Say hello at `version`; `Ok(Err(message))` is an `incompatible` refusal.
async fn handshake(
    shared: &Shared,
    token: Option<String>,
    version: u32,
) -> Result<Result<Welcome, String>, ArchonError> {
    assert!(
        (MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&version),
        "Archon only asks for a protocol it speaks, not {version}"
    );
    let hello = Command::Hello(Hello {
        protocol_version: version,
        client_name: CLIENT_NAME.to_owned(),
        client_version: env!("CARGO_PKG_VERSION").to_owned(),
        features: vec![HISTORY_EXPIRED_FEATURE.to_owned()],
        token,
    });
    let raw = match shared.call(&hello, None).await? {
        Ok(raw) => raw,
        Err(refusal) if refusal.code == "incompatible" => return Ok(Err(refusal.message)),
        Err(refusal) => return Err(refusal.into()),
    };
    check_kind(&raw, "welcome")?;
    let welcome: Welcome = serde_json::from_value(raw.data)?;
    if welcome.protocol_version != version {
        return Err(ArchonError::Aether(format!(
            "Archon asked for Aether protocol {version}; the daemon answered at {}",
            welcome.protocol_version
        )));
    }
    if welcome.instance_id.is_empty() {
        return Err(ArchonError::Protocol(
            "welcome carries no instance_id".into(),
        ));
    }
    Ok(Ok(welcome))
}

/// The window in Aether's refusal "... this daemon speaks {min} to {max}".
fn served_window(message: &str) -> Option<(u32, u32)> {
    let (_, tail) = message.rsplit_once("speaks ")?;
    let mut numbers = tail
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(str::parse::<u32>);
    match (numbers.next(), numbers.next()) {
        (Some(Ok(min)), Some(Ok(max))) if min <= max => Some((min, max)),
        _ => None,
    }
}

/// The older protocol to retry at: the newest the daemon serves, when that
/// is one Archon still speaks. `None` for any other refusal.
pub(crate) fn fallback_version(message: &str) -> Option<u32> {
    let (_, max) = served_window(message)?;
    (MIN_PROTOCOL_VERSION..PROTOCOL_VERSION)
        .contains(&max)
        .then_some(max)
}

/// Aether's refusal restated as both windows. Unparseable text is passed
/// through whole.
pub(crate) fn incompatible_message(message: &str) -> String {
    let ours = format!("Archon speaks Aether protocol {MIN_PROTOCOL_VERSION}..{PROTOCOL_VERSION}");
    match served_window(message) {
        Some((min, max)) => format!("{ours}; the daemon serves {min}..{max}"),
        None => format!("{ours}; the daemon refused it: {message}"),
    }
}

fn check_kind(raw: &RawReply, expected: &str) -> Result<(), ArchonError> {
    if raw.reply == expected {
        return Ok(());
    }
    Err(ArchonError::Protocol(format!(
        "expected a `{expected}` reply, got `{}`",
        raw.reply
    )))
}

fn ensure_same(asked: &str, got: &str, command: &str) -> Result<(), ArchonError> {
    if asked == got {
        return Ok(());
    }
    Err(ArchonError::Protocol(format!(
        "{command} for {asked} answered about {got}"
    )))
}

/// Ping at a third of the idle timeout, so two lost pings still leave
/// margin before the daemon hangs up.
fn keepalive_period(idle_secs: u64) -> Duration {
    let period = Duration::from_millis(idle_secs.saturating_mul(1000) / 3);
    period.max(Duration::from_millis(100))
}

async fn keepalive(shared: Arc<Shared>, period: Duration) {
    assert!(!period.is_zero(), "a zero keepalive period would spin");
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        let outcome = shared.call(&Command::Ping, None).await;
        if matches!(&outcome, Ok(Ok(raw)) if raw.reply == "ok") {
            continue;
        }
        // The reader owns the disconnect; a dead connection only stops the
        // pinging. A slow or odd answer does not: an unpinged TCP link idles out.
        if let Some(reason) = shared.disconnect_reason() {
            tracing::debug!(%reason, "aether connection closed; stopping keepalive");
            return;
        }
        tracing::warn!(?outcome, "aether keepalive ping failed; still pinging");
    }
}

/// Aether takes a printable idempotency key of at most 200 bytes.
fn check_key(key: &str) -> Result<(), ArchonError> {
    assert!(!key.is_empty(), "a pause or resume is keyed");
    if key.len() > 200 || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(ArchonError::Invalid(format!(
            "Aether refuses the idempotency key {key:?}: it takes at most 200 printable bytes"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_endpoint_requires_a_long_token() {
        let config = archon_core::config::AetherConfig {
            address: Some("127.0.0.1:7777".into()),
            token_env: "ARCHON_TEST_SURELY_UNSET_TOKEN".into(),
            ..Default::default()
        };
        assert!(matches!(
            Endpoint::from_config(&config),
            Err(ArchonError::Config(_))
        ));
        let unix = Endpoint::from_config(&archon_core::config::AetherConfig {
            socket: Some("/run/a.sock".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(unix, Endpoint::Unix("/run/a.sock".into()));
    }

    #[test]
    fn debug_output_never_shows_the_token() {
        let endpoint = Endpoint::Tcp {
            address: "10.0.0.1:7777".into(),
            token: "s3cret-s3cret-s3cret-s3cret-s3cret".into(),
        };
        let shown = format!("{endpoint:?}");
        assert!(shown.contains("10.0.0.1:7777"));
        assert!(!shown.contains("s3cret"));
    }

    #[test]
    fn incompatible_refusals_are_restated_as_the_served_window() {
        let text = "client protocol 17 is not served: this daemon speaks 25 to 26";
        assert_eq!(
            incompatible_message(text),
            "Archon speaks Aether protocol 17..26; the daemon serves 25..26"
        );
        let odd = incompatible_message("go away");
        assert!(odd.starts_with("Archon speaks Aether protocol 17..26"));
        assert!(odd.ends_with("go away"));
    }

    #[test]
    fn an_older_daemon_is_retried_at_the_newest_protocol_it_serves() {
        let serving = |min: u32, max: u32| {
            fallback_version(&format!(
                "client protocol 17 is not served: this daemon speaks {min} to {max}"
            ))
        };
        assert_eq!(serving(22, 23), Some(23), "the aetherd before note levels");
        assert_eq!(serving(17, 18), Some(18));
        assert_eq!(serving(16, 17), Some(17), "Aether's floor is still spoken");
        assert_eq!(serving(15, 16), None, "older than Aether's own floor");
        assert_eq!(serving(14, 15), None);
        assert_eq!(serving(24, 25), Some(25));
        assert_eq!(serving(27, 28), None, "newer: retrying older cannot help");
        assert_eq!(fallback_version("unauthorized"), None);
    }

    #[test]
    fn a_key_aether_would_refuse_is_refused_before_it_is_sent() {
        assert!(check_key("archon:pause:agt_1:7").is_ok());
        assert!(check_key(&"k".repeat(200)).is_ok());
        for bad in [
            "k".repeat(201),
            "two words".to_owned(),
            "caf\u{e9}".to_owned(),
        ] {
            let refused = check_key(&bad).unwrap_err();
            assert!(matches!(refused, ArchonError::Invalid(_)), "{refused:?}");
        }
    }

    #[test]
    fn keepalive_runs_at_a_third_of_the_idle_timeout() {
        assert_eq!(keepalive_period(300), Duration::from_secs(100));
        assert_eq!(keepalive_period(0), Duration::from_millis(100));
    }
}
