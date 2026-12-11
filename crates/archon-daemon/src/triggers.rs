//! Archon news for the orchestrator, delivered as Aether `trigger`s with
//! `source = "archon"` and coalesced (ARCHITECTURE §5.4).
//! Other components enqueue events through [`push`], or [`push_quiet`] for
//! routine news that waits for the orchestrator's next turn; a long or stale
//! backlog is compacted as it is keyed (see `compact`).

pub(crate) mod briefing;
mod compact;
mod directives;
mod flush;
mod routine;
mod summary;

use std::collections::BTreeMap;
use std::time::Duration;

use archon_core::Timestamp;
use archon_core::aether_ids::AetherAgentId;
use archon_core::autonomy::Directive;
use archon_core::error::ArchonError;
use archon_core::github::GithubThread;
use archon_core::id::{QuestionId, QueueItemId, ReportId, StageRunId, StoreId};
use archon_core::run::GateSubject;
use archon_queue::Store;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

pub use self::compact::MAX_PENDING;
use self::compact::{Facts, Held};
pub use self::directives::DirectiveChanges;
use self::directives::DirectiveNews;
pub use self::flush::flush_quiet;
pub use self::routine::{FinishedItem, MAX_LISTED};
use crate::context::DaemonContext;
use crate::{feed, supervisor};

pub const TRIGGER_SOURCE: &str = "archon";
pub const PAYLOAD_VERSION: u32 = 1;

const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// Consecutive failures of one batch before the operator hears about it.
const QUIET_FAILURES: u32 = 5;
/// `kv`: how many trigger events have been given a key so far.
const TRIGGER_SEQ_KEY: &str = "trigger_seq";
/// `kv`: the [`Outbox`], so an `archond` restart neither loses held news
/// nor re-keys a batch Aether may already have.
const OUTBOX_KEY: &str = "trigger_outbox";
/// Most encoded bytes of the events one trigger carries; the rest wait for
/// the next. Aether refuses a payload past 2 MiB, directives included.
const BATCH_MAX_BYTES: usize = 1024 * 1024;
/// Most bytes of `lavish-axi poll` output a `lavish_feedback` event carries
/// once its DOM snapshot is dropped. The prompts table precedes `next_step`,
/// so a cut takes lavish-axi's instructions before any prompt row.
pub const FEEDBACK_EXCERPT_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TriggerEvent {
    /// Store-built continuity, delivered before ordinary news to a fresh generation.
    OrchestratorBriefing {
        text: String,
    },
    AgentMessage {
        #[serde(flatten)]
        message: Box<archon_core::agent_message::AgentMessage>,
    },
    /// A stage agent's first message past `[limits] max_agent_messages` was
    /// refused; told once per agent.
    MessageCapReached {
        #[serde(flatten)]
        cap: archon_core::agent_message::MessageCap,
    },
    /// An advisory once per stage run, whether or not learned limits are enabled.
    StageOverrun {
        item: QueueItemId,
        stage: String,
        stage_run: StageRunId,
        elapsed_seconds: u64,
        p90_seconds: u64,
    },
    /// A stage agent ended its turn in plain text while its stage still owes
    /// a record; the stage waits for `resume_agent` or `fail_stage` until
    /// `decide_by`, then fails with that reason.
    StageEndedInText {
        item: QueueItemId,
        stage: String,
        stage_run: StageRunId,
        run: archon_core::id::PipelineRunId,
        agent: AetherAgentId,
        /// The agent's last message, clipped.
        last_message: String,
        /// What the stage still owes, e.g. `ship record`.
        owed: Vec<String>,
        decide_by: Timestamp,
        /// How to decide.
        note: String,
    },
    ItemFinished {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        acceptance: Option<Box<archon_core::acceptance::AcceptanceReadiness>>,
        item: QueueItemId,
        title: String,
        /// `QueueState::kind()`.
        state: String,
        summary: String,
        pr_url: Option<String>,
        cost_usd: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lesson_hint: Option<String>,
        /// The GitHub thread that asked for the item; the orchestrator
        /// reports the outcome there.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<GithubThread>,
    },
    InitiativeFinished {
        initiative: archon_core::id::InitiativeId,
        title: String,
        state: String,
        members: Vec<QueueItemId>,
        /// The finished members' outcomes, as `item_finished` words them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        results: Vec<MemberResult>,
    },
    ItemBlocked {
        item: QueueItemId,
        reason: String,
    },
    OperatorAnswer {
        question: QuestionId,
        text: String,
        /// Absent only in answers queued before question context was recorded.
        #[serde(default)]
        number: Option<u64>,
        #[serde(default)]
        question_text: String,
        #[serde(default)]
        options: Vec<String>,
        #[serde(default)]
        item: Option<QueueItemId>,
        #[serde(default)]
        asked_at: Option<Timestamp>,
    },
    /// A proposal or report gate opened and waits for the operator.
    GateOpened {
        question: QuestionId,
        /// The operator's `Q<n>` for the gate's question.
        number: u64,
        item: QueueItemId,
        title: String,
        subject: GateSubject,
        /// What the operator is asked to decide.
        asks: String,
        /// The gate stage's summary, clipped.
        summary: String,
        /// Where the page is: a Lavish URL on archond's machine, or a path.
        page: String,
        /// How the operator answers in words, on a surface that takes it.
        reply: String,
    },
    /// What the daemon did with an operator `/answer` chat command.
    ChatAnswer {
        /// The question's `Q<n>`, when the command named a recorded one.
        number: Option<u64>,
        applied: bool,
        /// The answer as recorded, or why nothing was; clipped.
        text: String,
    },
    /// What the daemon did with an operator's `/upgrade` or `/watch` chat command.
    ChatCommand {
        /// The command's name, e.g. `/upgrade`.
        command: String,
        applied: bool,
        /// What was started, or why nothing was; clipped.
        text: String,
    },
    /// An operator `/merge` chat command refused before any merge began.
    ChatMergeRefused {
        /// Why; clipped.
        text: String,
    },
    /// How a merge the operator asked for ended (§18.6).
    MergeFinished {
        item: QueueItemId,
        pr_url: String,
        merged: bool,
        /// What happened, or why nothing was merged.
        text: String,
    },
    LavishFeedback {
        report: ReportId,
        item: Option<QueueItemId>,
        /// The `lavish-axi poll` output without its DOM snapshot, bounded by
        /// [`FEEDBACK_EXCERPT_BYTES`], with a note of what was left out.
        text: String,
        /// Best-effort parse of the operator's prompts out of the whole output.
        #[serde(default)]
        prompts: Vec<String>,
    },
    Budget {
        scope: String,
        spent_usd: f64,
        limit_usd: f64,
    },
    PolicyViolation {
        agent: String,
        model: String,
        action: String,
    },
    /// Held news left out of this trigger when it was compacted.
    NewsDigest {
        /// How many events were left out, by `type`.
        dropped: BTreeMap<String, u32>,
        /// Where the orchestrator finds the detail.
        note: String,
    },
    /// Items that finished without needing the orchestrator since its last
    /// turn, newest outcome of each; made when news is keyed, never pushed.
    ItemsFinished {
        items: Vec<FinishedItem>,
        /// Older ones left out of `items`.
        #[serde(default, skip_serializing_if = "is_zero")]
        more: u32,
    },
    /// A mirror changed state: `stale` (a refresh failed), `withheld` (its
    /// model policy refuses the orchestrator) or `current` again; or a write
    /// into it was found and undone (`reverted`), which wakes the orchestrator.
    Mirror {
        repo: String,
        state: String,
        detail: String,
    },
    /// A delivered pull request's checks `failed` (they ran), are `not_started`
    /// (billing, no runner: the operator's to fix), or are `absent` altogether.
    PrChecks {
        item: QueueItemId,
        url: String,
        state: String,
        detail: String,
    },
    /// The orchestrator may have lost the directives (a new generation, a
    /// compacted context): this trigger's `directives` state all in force.
    DirectivesRestated {
        reason: String,
    },
    /// A provider's quota window is projected to run out before it resets;
    /// told once per window. The orchestrator chooses what runs.
    QuotaPace {
        provider: String,
        #[serde(flatten)]
        pace: archon_core::quota::pace::WindowPace,
        /// What the orchestrator may do about it.
        note: String,
        /// Every provider's window pace at the time, to choose by.
        #[serde(default)]
        providers: BTreeMap<String, Vec<archon_core::quota::pace::WindowPace>>,
    },
    /// A watched repository's open pull requests changed (A18). News only:
    /// `operator` is always false, and `trust` says why.
    GithubWatch {
        /// The registered repository.
        repo: String,
        /// Its GitHub `owner/name`.
        repository: String,
        changes: Vec<crate::github_sync::watch::WatchedChange>,
        /// The changes past those told in `changes`: each kind's pull request numbers.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        rest: BTreeMap<String, Vec<u64>>,
        /// Whether `rest` was cut at its cap: more pull requests changed than it names.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
        /// What to do about a cut `rest`, when `truncated`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        operator: bool,
        trust: String,
    },
}

/// One finished member of an `initiative_finished` event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemberResult {
    pub item: QueueItemId,
    /// `QueueState::kind()`.
    pub state: String,
    pub summary: String,
    pub cost_usd: f64,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

impl TriggerEvent {
    /// Feedback on `report`, carrying the poll output `raw` without the
    /// page's DOM snapshot (the page itself is the report's file).
    pub fn lavish_feedback(
        report: ReportId,
        item: Option<QueueItemId>,
        raw: &str,
        prompts: Vec<String>,
    ) -> Self {
        Self::LavishFeedback {
            report,
            item,
            text: excerpt(&without_dom_snapshot(raw), FEEDBACK_EXCERPT_BYTES),
            prompts,
        }
    }

    /// Its `type` in the payload.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::OrchestratorBriefing { .. } => "orchestrator_briefing",
            Self::AgentMessage { .. } => "agent_message",
            Self::MessageCapReached { .. } => "message_cap_reached",
            Self::StageOverrun { .. } => "stage_overrun",
            Self::StageEndedInText { .. } => "stage_ended_in_text",
            Self::ItemFinished { .. } => "item_finished",
            Self::InitiativeFinished { .. } => "initiative_finished",
            Self::ItemBlocked { .. } => "item_blocked",
            Self::OperatorAnswer { .. } => "operator_answer",
            Self::GateOpened { .. } => "gate_opened",
            Self::ChatAnswer { .. } => "chat_answer",
            Self::ChatCommand { .. } => "chat_command",
            Self::ChatMergeRefused { .. } => "chat_merge_refused",
            Self::MergeFinished { .. } => "merge_finished",
            Self::LavishFeedback { .. } => "lavish_feedback",
            Self::Budget { .. } => "budget",
            Self::PolicyViolation { .. } => "policy_violation",
            Self::NewsDigest { .. } => "news_digest",
            Self::ItemsFinished { .. } => "items_finished",
            Self::Mirror { .. } => "mirror",
            Self::DirectivesRestated { .. } => "directives_restated",
            Self::PrChecks { .. } => "pr_checks",
            Self::GithubWatch { .. } => "github_watch",
            Self::QuotaPace { .. } => "quota_pace",
        }
    }

    /// Whether the operator waits on the turn it starts, or must act on it:
    /// such news skips the coalescing window.
    fn is_urgent(&self) -> bool {
        use archon_core::agent_message::MessageKind;
        match self {
            Self::OrchestratorBriefing { .. }
            | Self::OperatorAnswer { .. }
            | Self::ChatAnswer { .. }
            | Self::ChatCommand { .. }
            | Self::ChatMergeRefused { .. }
            | Self::MergeFinished { .. }
            | Self::GateOpened { .. }
            | Self::ItemBlocked { .. }
            | Self::LavishFeedback { .. }
            | Self::MessageCapReached { .. }
            | Self::StageEndedInText { .. }
            | Self::Budget { .. } => true,
            Self::AgentMessage { message } => matches!(
                message.kind,
                MessageKind::Escalation | MessageKind::Question
            ),
            Self::ItemFinished { .. }
            | Self::StageOverrun { .. }
            | Self::InitiativeFinished { .. }
            | Self::PolicyViolation { .. }
            | Self::NewsDigest { .. }
            | Self::ItemsFinished { .. }
            | Self::Mirror { .. }
            | Self::PrChecks { .. }
            | Self::GithubWatch { .. }
            | Self::QuotaPace { .. }
            | Self::DirectivesRestated { .. } => false,
        }
    }
}

/// `raw` without its top-level `dom_snapshot` field and the lines nested
/// under it, followed by a note of its size when there was one.
fn without_dom_snapshot(raw: &str) -> String {
    let mut kept = String::with_capacity(raw.len());
    let (mut snapshot, mut in_snapshot) = (0, false);
    for line in raw.split_inclusive('\n') {
        if !line.starts_with([' ', '\t']) {
            in_snapshot = is_dom_snapshot_field(line);
        }
        if in_snapshot {
            snapshot += line.len();
        } else {
            kept.push_str(line);
        }
    }
    assert_eq!(
        kept.len() + snapshot,
        raw.len(),
        "every byte is kept or cut"
    );
    if snapshot == 0 {
        return kept;
    }
    if !kept.is_empty() && !kept.ends_with('\n') {
        kept.push('\n');
    }
    kept.push_str(&format!(
        "[dom_snapshot left out: {snapshot} bytes; the page is the report file]"
    ));
    assert!(kept.len() < raw.len() + 80, "only a short note is added");
    kept
}

/// Whether `line` opens the top-level `dom_snapshot` field, in any TOON form.
fn is_dom_snapshot_field(line: &str) -> bool {
    line.strip_prefix("dom_snapshot")
        .is_some_and(|rest| rest.starts_with([':', '[', '{']))
}

/// `text` cut to at most `limit` bytes on a character boundary, followed by
/// a note of how many bytes were left out.
fn excerpt(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(limit);
    assert!(
        end <= limit && end < text.len(),
        "the cut shortens the text"
    );
    let cut = text.len() - end;
    format!(
        "{}\n[… {cut} more bytes of poll output left out]",
        &text[..end]
    )
}

/// One trigger; a generation's first states every directive, later ones what
/// changed (§18.5). Serializing adds a `summary` line derived from `events`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TriggerPayload {
    pub archon: u32,
    pub events: Vec<TriggerEvent>,
    /// Every directive in force, when this trigger restates them.
    #[serde(default)]
    pub directives: Option<Vec<Directive>>,
    /// What was set and cleared since the trigger before; absent when
    /// nothing was, or when `directives` states them all.
    #[serde(default)]
    pub directive_changes: Option<DirectiveChanges>,
    /// How many directives are in force, in every trigger: an orchestrator
    /// that holds fewer lost some and reads them with `autonomy_policy`.
    #[serde(default)]
    pub directives_in_force: u32,
}

/// Every event pushed and not yet delivered. Each change is a single
/// read-modify-write under the store lock, so none is lost or re-keyed.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Outbox {
    #[serde(default)]
    last_batch_at: Option<Timestamp>,
    in_flight: Option<Batch>,
    /// Pushed since `in_flight` was keyed, oldest first.
    pending: Vec<Held>,
    /// A fresh orchestrator generation was created while `pending` news
    /// waited, so the next batch is compacted whatever its size.
    #[serde(default)]
    collapse: bool,
    /// The orchestrator is starting a turn anyway: quiet news goes out now.
    #[serde(default)]
    flush: bool,
    /// The last [`Held::seq`] a flush gave out.
    #[serde(default)]
    last_seq: u64,
}

impl Outbox {
    /// Whether `pending` makes a trigger at `now`: some of it wakes the
    /// orchestrator, or a turn is starting that quiet news can join.
    fn is_due(&self, now: Timestamp) -> bool {
        !self.pending.is_empty() && (self.flush || self.pending.iter().any(|news| news.wakes(now)))
    }

    /// Whether `pending` should go out without waiting for more news.
    fn is_now(&self, now: Timestamp) -> bool {
        let skips_window = |news: &Held| news.at_once || news.event.is_urgent();
        self.is_due(now) && (self.flush || self.pending.iter().any(skips_window))
    }

    /// When the first deferred news comes due, if nothing wakes the
    /// orchestrator before.
    fn next_due(&self) -> Option<Timestamp> {
        let deferred = self.pending.iter().filter(|news| !news.quiet);
        deferred.filter_map(|news| news.defer_until).min()
    }
}

/// One trigger under the idempotency key it keeps across retries, with the
/// directive news decided when it was keyed, so a retry sends the same payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Batch {
    #[serde(default)]
    keyed_at: Option<Timestamp>,
    key: String,
    events: Vec<TriggerEvent>,
    #[serde(flatten)]
    directives: DirectiveNews,
    /// The lowest [`Held::seq`] it carries; 0 when none had one.
    #[serde(default)]
    first_seq: u64,
}

/// Wakes the delivery task; the news itself waits in the outbox.
#[derive(Debug, Default)]
pub struct TriggerQueue {
    news: Notify,
    /// Cuts the coalescing window short: a turn is starting right now.
    urgent: Notify,
    /// Batches delivered, or keyed with nothing left to tell, since start;
    /// changed under the store lock, so [`flush_quiet`] can wait on it.
    settled: watch::Sender<u64>,
}

impl TriggerQueue {
    /// Count one more batch settled; the caller holds the store lock.
    fn settle_one(&self) {
        let before = *self.settled.borrow();
        self.settled.send_modify(|count| *count += 1);
        assert_eq!(*self.settled.borrow(), before + 1, "one batch at a time");
    }
}

/// Save `event` for the orchestrator, then wake delivery. Once this returns
/// the event survives a daemon stop or crash and is delivered after it. News
/// held past [`MAX_PENDING`] is compacted here, not only when keyed.
pub async fn push(ctx: &DaemonContext, event: TriggerEvent) -> Result<(), ArchonError> {
    hold(&mut *ctx.store.lock().await, event)?;
    // Stores a permit when delivery is busy, so no wake-up is lost.
    ctx.triggers.news.notify_one();
    Ok(())
}

/// Save a text-only stage end under the caller's store lock, in one write
/// with the stage's hold record; the caller then calls [`wake`].
pub(crate) fn hold_text_end(
    store: &mut Store,
    event: TriggerEvent,
    receipt: (&str, &str),
) -> Result<(), ArchonError> {
    assert!(matches!(event, TriggerEvent::StageEndedInText { .. }));
    assert!(receipt.0 != OUTBOX_KEY && !receipt.0.is_empty());
    let outbox = with_held(store, Held::new(event, archon_core::now(), false))?;
    let raw = serde_json::to_string(&outbox)?;
    store.kv_update(&[(OUTBOX_KEY, &raw), receipt], &[])
}

/// Save routine `event`, durably, without waking the orchestrator: it joins the
/// next trigger or operator turn ([`flush_quiet`]).
pub async fn push_quiet(ctx: &DaemonContext, event: TriggerEvent) -> Result<(), ArchonError> {
    let news = Held::new(event, archon_core::now(), true);
    hold_as(&mut *ctx.store.lock().await, news)
}

/// Enqueue a durable event and its receipt in one store transaction.
pub(crate) async fn push_once(
    ctx: &DaemonContext,
    event: TriggerEvent,
    key: &str,
) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    if store.kv_get(key)?.is_some() {
        return Ok(());
    }
    assert!(!key.is_empty());
    assert!(matches!(event, TriggerEvent::InitiativeFinished { .. }));
    let mut outbox = read_outbox(&store)?;
    outbox
        .pending
        .push(Held::new(event, archon_core::now(), false));
    if outbox.pending.len() > MAX_PENDING {
        compact_pending(&mut store, &mut outbox)?;
    }
    let raw = serde_json::to_string(&outbox)?;
    let entry = archon_core::notify::FeedEntry::System {
        command_id: None,
        command_result: None,
        text: "Initiative finished; coordinated result queued.".into(),
    };
    let saved = store.append_feed_with_kv(
        entry,
        archon_core::now(),
        &[(OUTBOX_KEY, &raw), (key, "queued")],
    )?;
    drop(store);
    crate::feed::publish(ctx, vec![saved]);
    wake(ctx);
    Ok(())
}

/// Save `event` under the caller's store lock, beside the change it reports;
/// the caller then calls [`wake`].
pub(crate) fn hold(store: &mut Store, event: TriggerEvent) -> Result<(), ArchonError> {
    hold_as(store, Held::new(event, archon_core::now(), false))
}

/// Save a repository watch's news under the caller's store lock, folded into
/// that repository's watch news still held; the caller then calls [`wake`].
pub(crate) fn hold_watch(store: &mut Store, event: TriggerEvent) -> Result<(), ArchonError> {
    assert!(
        matches!(event, TriggerEvent::GithubWatch { .. }),
        "only watch news folds"
    );
    let mut outbox = read_outbox(store)?;
    let before = outbox.pending.len();
    let held = outbox
        .pending
        .iter_mut()
        .find(|news| crate::github_sync::watch_fold::same_watch(&news.event, &event));
    let Some(held) = held else {
        return hold(store, event);
    };
    crate::github_sync::watch_fold::fold(&mut held.event, event);
    assert_eq!(outbox.pending.len(), before, "folding adds no event");
    write_outbox(store, &outbox)
}

/// Save an item's success under the caller's store lock, to wake the
/// orchestrator at `until` unless news wakes it before; the caller then calls [`wake`].
pub(crate) fn hold_deferred(
    store: &mut Store,
    event: TriggerEvent,
    until: Timestamp,
) -> Result<(), ArchonError> {
    let now = archon_core::now();
    assert!(until > now, "deferred news comes due later");
    assert!(
        matches!(&event, TriggerEvent::ItemFinished { state, .. } if state == "succeeded"),
        "only a routine success waits for company"
    );
    let news = Held {
        defer_until: Some(until),
        ..Held::new(event, now, false)
    };
    hold_as(store, news)
}

/// Save the outcome of the last unfinished item under the caller's store
/// lock, to go out without the coalescing window; the caller then calls [`wake`].
pub(crate) fn hold_at_once(store: &mut Store, event: TriggerEvent) -> Result<(), ArchonError> {
    assert!(
        matches!(event, TriggerEvent::ItemFinished { .. }),
        "only an item's outcome knows no news is coming after it"
    );
    let news = Held {
        at_once: true,
        ..Held::new(event, archon_core::now(), false)
    };
    hold_as(store, news)
}

fn hold_as(store: &mut Store, news: Held) -> Result<(), ArchonError> {
    let outbox = with_held(store, news)?;
    write_outbox(store, &outbox)
}

pub(crate) fn hold_stage_overrun(
    store: &mut Store,
    event: TriggerEvent,
    receipt: (&str, &str),
) -> Result<(), ArchonError> {
    assert!(matches!(event, TriggerEvent::StageOverrun { .. }));
    assert!(receipt.0 != OUTBOX_KEY && !receipt.0.is_empty());
    let outbox = with_held(store, Held::new(event, archon_core::now(), false))?;
    let raw = serde_json::to_string(&outbox)?;
    store.kv_update(&[(OUTBOX_KEY, &raw), receipt], &[])
}

fn with_held(store: &mut Store, news: Held) -> Result<Outbox, ArchonError> {
    assert!(
        !matches!(
            news.event,
            TriggerEvent::NewsDigest { .. } | TriggerEvent::ItemsFinished { .. }
        ),
        "a digest is made when news is keyed, never pushed"
    );
    let mut outbox = read_outbox(store)?;
    let before = outbox.pending.len();
    outbox.pending.push(news);
    if outbox.pending.len() > MAX_PENDING {
        compact_pending(store, &mut outbox)?;
    }
    assert!(
        outbox.pending.len() <= before + 1,
        "holding one event adds at most one"
    );
    Ok(outbox)
}

/// Record a stage's or run node's message as one feed entry and the
/// orchestrator's news together; only an escalation shows in the conversation.
/// With `quiet_info`, an `info` waits for the next wake, at most
/// [`QUIET_INFO_MAX_WAIT_MINUTES`](archon_core::config::QUIET_INFO_MAX_WAIT_MINUTES).
pub(crate) fn record_message(
    store: &mut Store,
    message: archon_core::agent_message::AgentMessage,
    updates: &[(&str, &str)],
    quiet_info: bool,
) -> Result<archon_core::notify::FeedItem, ArchonError> {
    use archon_core::agent_message::MessageKind;
    use archon_core::notify::{FeedEntry, Notification, NotificationKind};
    let at = archon_core::now();
    let kind = match message.kind {
        MessageKind::Escalation | MessageKind::Question => NotificationKind::Blocker,
        MessageKind::Relay | MessageKind::Info => NotificationKind::Progress,
    };
    let entry = FeedEntry::Notification(Notification {
        id: archon_core::id::NotificationId::new(),
        kind,
        text: summary::feed_line(&message),
        item: Some(message.item.clone()),
        run: Some(message.run.clone()),
        at,
    });
    let mut outbox = read_outbox(store)?;
    let held = message_news(message, at, quiet_info);
    outbox.pending.push(held);
    if outbox.pending.len() > MAX_PENDING {
        compact_pending(store, &mut outbox)?;
    }
    let raw = serde_json::to_string(&outbox)?;
    let mut updates = updates.to_vec();
    updates.push((OUTBOX_KEY, &raw));
    store.append_feed_with_kv(entry, at, &updates)
}

/// `message` as held news: an `info` under `quiet_info` wakes the
/// orchestrator only once it has waited the longest a quiet `info` may.
fn message_news(
    message: archon_core::agent_message::AgentMessage,
    at: Timestamp,
    quiet_info: bool,
) -> Held {
    use archon_core::agent_message::MessageKind;
    let quiet = quiet_info && message.kind == MessageKind::Info;
    let event = TriggerEvent::AgentMessage {
        message: Box::new(message),
    };
    assert!(!event.is_urgent() || !quiet, "urgent news never waits");
    let wait = chrono::TimeDelta::minutes(archon_core::config::QUIET_INFO_MAX_WAIT_MINUTES);
    Held {
        defer_until: quiet.then_some(at + wait),
        ..Held::new(event, at, false)
    }
}

/// Record a stage agent reaching its message cap as one feed entry and the
/// orchestrator's news together, `key` holding the cap from then on.
pub(crate) fn record_cap(
    store: &mut Store,
    run: &archon_core::id::PipelineRunId,
    cap: archon_core::agent_message::MessageCap,
    key: &str,
) -> Result<archon_core::notify::FeedItem, ArchonError> {
    use archon_core::notify::{FeedEntry, Notification, NotificationKind};
    assert!(store.kv_get(key)?.is_none(), "a cap is told once per agent");
    let at = cap.at;
    let entry = FeedEntry::Notification(Notification {
        id: archon_core::id::NotificationId::new(),
        kind: NotificationKind::Blocker,
        text: cap.describe(),
        item: Some(cap.item.clone()),
        run: Some(run.clone()),
        at,
    });
    let raw_cap = serde_json::to_string(&cap)?;
    let mut outbox = read_outbox(store)?;
    outbox.pending.push(Held::new(
        TriggerEvent::MessageCapReached { cap },
        at,
        false,
    ));
    if outbox.pending.len() > MAX_PENDING {
        compact_pending(store, &mut outbox)?;
    }
    let raw = serde_json::to_string(&outbox)?;
    store.append_feed_with_kv(entry, at, &[(key, &raw_cap), (OUTBOX_KEY, &raw)])
}

/// Hold a `quota_pace` warning for the orchestrator with the operator's
/// `notice` and the `receipt` that it was told, in one store write.
pub(crate) fn record_quota_pace(
    store: &mut Store,
    event: TriggerEvent,
    notice: archon_core::notify::Notification,
    receipt: (&str, &str),
) -> Result<archon_core::notify::FeedItem, ArchonError> {
    assert!(
        matches!(event, TriggerEvent::QuotaPace { .. }),
        "only a pace warning"
    );
    assert!(
        !receipt.0.is_empty() && receipt.0 != OUTBOX_KEY,
        "a receipt has its own key"
    );
    let at = notice.at;
    let mut outbox = read_outbox(store)?;
    outbox.pending.push(Held::new(event, at, false));
    if outbox.pending.len() > MAX_PENDING {
        compact_pending(store, &mut outbox)?;
    }
    let raw = serde_json::to_string(&outbox)?;
    let entry = archon_core::notify::FeedEntry::Notification(notice);
    store.append_feed_with_kv(entry, at, &[receipt, (OUTBOX_KEY, &raw)])
}

pub(crate) fn wake(ctx: &DaemonContext) {
    ctx.triggers.news.notify_one();
}

/// Compact the news held behind a stuck batch, or quiet news piling up for
/// the next trigger, as keying it would; what is dropped is counted in a
/// digest that a later compaction folds in.
fn compact_pending(store: &mut Store, outbox: &mut Outbox) -> Result<(), ArchonError> {
    let held = std::mem::take(&mut outbox.pending);
    let before = held.len();
    assert!(before > 0, "only held news is compacted");
    let facts = Facts::gather(store, &held)?;
    outbox.pending = compact::compact(held, &facts, archon_core::now());
    let after = outbox.pending.len();
    assert!(
        after > 0 && after <= before,
        "compaction keeps at least a digest and never grows the news"
    );
    match outbox.in_flight.is_some() {
        true => tracing::info!(
            before,
            after,
            "compacted news held behind a batch in flight"
        ),
        false => tracing::info!(
            before,
            after,
            "compacted quiet news waiting for the next trigger"
        ),
    }
    Ok(())
}

/// Deliver held news as triggers until the daemon stops; only a store
/// failure ends it. News pushed within `coalesce` of the first event after a
/// quiet spell shares one trigger. News pushed while a batch is delivered
/// has waited already and goes out right after it. A batch is keyed once and
/// retried under that key, across `archond` restarts too.
pub async fn deliver_loop(ctx: std::sync::Arc<DaemonContext>) -> Result<(), ArchonError> {
    let coalesce = Duration::from_millis(ctx.config.orchestrator.trigger_coalesce_ms);
    loop {
        let in_flight = read_outbox(&*ctx.store.lock().await)?.in_flight;
        match in_flight {
            Some(batch) => {
                deliver(&ctx, &batch).await?;
                forget_delivered(&ctx, &batch.key).await?;
            }
            None => wait_for_news(&ctx, coalesce).await?,
        }
        key_pending(&ctx).await?;
    }
}

/// Wait for news that makes a trigger, then let more gather for `coalesce`.
/// The window is not extended by later events, so a steady stream still
/// yields a trigger per window. Quiet news alone is not waited on; a flush
/// or urgent news ends the window, as the operator waits on that turn.
async fn wait_for_news(ctx: &DaemonContext, coalesce: Duration) -> Result<(), ArchonError> {
    wait_until_due(ctx).await?;
    let deadline = tokio::time::Instant::now() + coalesce;
    loop {
        // Enabled before the outbox is read, so a flush in between still ends the window.
        let flushed = ctx.triggers.urgent.notified();
        tokio::pin!(flushed);
        flushed.as_mut().enable();
        let held = read_outbox(&*ctx.store.lock().await)?;
        assert!(held.in_flight.is_none(), "only this task keys a batch");
        let now = archon_core::now();
        // Compaction may have left nothing waking; keying then finds nothing due.
        if !held.is_due(now) || held.is_now(now) {
            return Ok(());
        }
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => return Ok(()),
            () = flushed => return Ok(()),
            () = ctx.triggers.news.notified() => {}
        }
    }
}

/// Wait until held news makes a trigger: news arrives, or deferred news
/// comes due.
async fn wait_until_due(ctx: &DaemonContext) -> Result<(), ArchonError> {
    loop {
        let held = read_outbox(&*ctx.store.lock().await)?;
        assert!(
            held.in_flight.is_none(),
            "news waits only when nothing is in flight"
        );
        let now = archon_core::now();
        if held.is_due(now) {
            return Ok(());
        }
        let Some(due) = held.next_due() else {
            ctx.triggers.news.notified().await;
            continue;
        };
        let wait = (due - now).to_std();
        assert!(wait.is_ok(), "news not due yet comes due later");
        tokio::select! {
            () = tokio::time::sleep(wait.unwrap_or_default()) => {}
            () = ctx.triggers.news.notified() => {}
        }
    }
}

/// Move the pending events into one keyed batch, compacted when it is due; a
/// no-op while only quiet news waits. A batch already keyed is never touched.
/// News past one batch's [`BATCH_MAX_BYTES`] stays pending, in order, and is
/// keyed next on the same terms.
async fn key_pending(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let store_id = supervisor::store_id(ctx).await?;
    let generation = supervisor::generation(ctx).await?;
    let mut store = ctx.store.lock().await;
    let mut outbox = read_outbox(&store)?;
    assert!(
        outbox.in_flight.is_none(),
        "one batch is in flight at a time"
    );
    if !outbox.is_due(archon_core::now()) {
        return Ok(());
    }
    let mut held = std::mem::take(&mut outbox.pending);
    let rest = split_past_bytes(&mut held, BATCH_MAX_BYTES)?;
    let first_seq = compact::first_seq(&held);
    let collapse = std::mem::take(&mut outbox.collapse);
    // What did not fit goes out next, to the generation this batch reaches.
    outbox.flush = !rest.is_empty();
    outbox.collapse = collapse && !rest.is_empty();
    outbox.pending = rest;
    let events = batch_events(&mut store, held, collapse)?;
    if events.is_empty() {
        // Every outcome held was superseded since: nothing is left to tell.
        write_outbox(&mut store, &outbox)?;
        ctx.triggers.settle_one();
        return Ok(());
    }
    let key = batch_key(&mut store, &store_id, events.len())?;
    let directives = directives::for_batch(&mut store, generation, archon_core::now())?;
    outbox.in_flight = Some(Batch {
        keyed_at: Some(archon_core::now()),
        key,
        events,
        directives,
        first_seq,
    });
    write_outbox(&mut store, &outbox)
}

/// Split off the news past the first `budget` bytes of `held` encoded as a
/// list, keeping at least one event: one too large alone is refused and noted.
fn split_past_bytes(held: &mut Vec<Held>, budget: usize) -> Result<Vec<Held>, ArchonError> {
    assert!(!held.is_empty(), "only held news is split");
    assert!(budget > 0, "a batch has room");
    // The opening bracket, then each event with the comma or bracket after it.
    let mut bytes = 1;
    for (at, news) in held.iter().enumerate() {
        bytes += serde_json::to_string(&news.event)?.len() + 1;
        if at > 0 && bytes > budget {
            return Ok(held.split_off(at));
        }
    }
    Ok(Vec::new())
}

/// `held` as a batch: its quiet item outcomes as one short list behind the
/// rest, which is compacted when a fresh orchestrator inherits it
/// (`collapse`) or it is too long or too old to replay in full.
fn batch_events(
    store: &mut Store,
    held: Vec<Held>,
    collapse: bool,
) -> Result<Vec<TriggerEvent>, ArchonError> {
    assert!(!held.is_empty(), "only held news makes a batch");
    let now = archon_core::now();
    let facts = Facts::gather(store, &held)?;
    let (finished, held) = routine::fold(held, &facts);
    let before = held.len();
    let compacting = before > 0 && (collapse || compact::needs_compaction(&held, now));
    let kept = match compacting {
        true => compact::compact(held, &facts, now),
        false => held,
    };
    assert!(
        !compacting || !kept.is_empty(),
        "compaction keeps at least a digest"
    );
    if compacting {
        tracing::info!(before, after = kept.len(), collapse, "compacted held news");
    }
    let mut events: Vec<TriggerEvent> = kept
        .into_iter()
        .map(|news| facts.with_settled_cost(news.event))
        .collect();
    events.extend(finished);
    // A pace warning whose window reset while it waited advises nothing.
    events.retain(|event| !is_reset_pace(event, now));
    Ok(events)
}

fn is_reset_pace(event: &TriggerEvent, now: Timestamp) -> bool {
    matches!(event, TriggerEvent::QuotaPace { pace, .. } if pace.resets_at <= now)
}

/// A new generation lacks its predecessor's context: compact the pending news
/// it inherits when next keyed, and state every directive to it.
pub async fn collapse_for_new_orchestrator(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let generation = supervisor::generation(ctx).await?;
    {
        let mut store = ctx.store.lock().await;
        // It runs this Archon's prompt, which reads `directive_changes`.
        directives::teach_changes(&mut store, generation)?;
        let mut outbox = read_outbox(&store)?;
        if !outbox.pending.is_empty() {
            outbox.collapse = true;
            write_outbox(&mut store, &outbox)?;
        }
        // The batch in flight reaches the new generation: what it states is told.
        let stated = outbox
            .in_flight
            .and_then(|batch| batch.directives.directives);
        if let Some(stated) = stated {
            return directives::record_told(&mut store, generation, stated);
        }
    }
    restate_directives(ctx, "a new orchestrator generation started").await
}

/// The orchestrator lost the directives (new, or compacted): the next trigger
/// states all in force, and is sent now when any is.
pub async fn restate_directives(ctx: &DaemonContext, reason: &str) -> Result<(), ArchonError> {
    restate(ctx, reason, false).await
}

/// [`restate_directives`] with the next wake, not one of its own: after a
/// fold the orchestrator needs them before it acts, not at once.
pub async fn restate_directives_later(
    ctx: &DaemonContext,
    reason: &str,
) -> Result<(), ArchonError> {
    restate(ctx, reason, true).await
}

async fn restate(ctx: &DaemonContext, reason: &str, quiet: bool) -> Result<(), ArchonError> {
    assert!(!reason.is_empty(), "the orchestrator is told why");
    {
        let mut store = ctx.store.lock().await;
        if !directives::forget_told(&mut store, archon_core::now())? {
            return Ok(());
        }
        let restated =
            |news: &&mut Held| matches!(news.event, TriggerEvent::DirectivesRestated { .. });
        let mut outbox = read_outbox(&store)?;
        // One already waits: the trigger it leaves in states them all.
        match outbox.pending.iter_mut().find(restated) {
            None => {
                let reason = reason.to_owned();
                let event = TriggerEvent::DirectivesRestated { reason };
                hold_as(&mut store, Held::new(event, archon_core::now(), quiet))?;
            }
            Some(held) if held.quiet && !quiet => {
                // A flush that waits for it still does.
                let seq = held.seq;
                *held = Held::new(held.event.clone(), archon_core::now(), false);
                held.seq = seq;
                write_outbox(&mut store, &outbox)?;
            }
            Some(_) => {}
        }
    }
    ctx.triggers.news.notify_one();
    Ok(())
}

/// Whether a trigger is being delivered or held news is due to make one:
/// the orchestrator is about to start a turn.
pub(crate) fn delivering(store: &Store, now: Timestamp) -> Result<bool, ArchonError> {
    let outbox = read_outbox(store)?;
    Ok(outbox.in_flight.is_some() || outbox.is_due(now))
}

/// Drop the batch the orchestrator now has; news pushed meanwhile stays.
async fn forget_delivered(ctx: &DaemonContext, key: &str) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    let mut outbox = read_outbox(&store)?;
    let delivered = outbox.in_flight.take();
    assert!(
        delivered.as_ref().is_some_and(|batch| batch.key == key),
        "only the batch in flight is delivered"
    );
    outbox.last_batch_at = delivered.and_then(|batch| batch.keyed_at);
    write_outbox(&mut store, &outbox)?;
    ctx.triggers.settle_one();
    Ok(())
}

fn read_outbox(store: &Store) -> Result<Outbox, ArchonError> {
    let Some(raw) = store.kv_get(OUTBOX_KEY)? else {
        return Ok(Outbox::default());
    };
    let outbox: Outbox = serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("kv {OUTBOX_KEY} = {raw:?}: {e}")))?;
    let keyed = outbox.in_flight.as_ref();
    assert!(
        keyed.is_none_or(|batch| !batch.events.is_empty() && !batch.key.is_empty()),
        "only a keyed, non-empty batch is ever in flight"
    );
    if outbox.pending.iter().any(|news| news.seq > outbox.last_seq) {
        return Err(ArchonError::Corrupt(format!(
            "kv {OUTBOX_KEY}: held news is numbered past the last number given"
        )));
    }
    Ok(outbox)
}

fn write_outbox(store: &mut Store, outbox: &Outbox) -> Result<(), ArchonError> {
    let raw = serde_json::to_string(outbox)?;
    store.kv_set(OUTBOX_KEY, &raw)
}

/// News not yet delivered to the orchestrator, oldest first: the batch in
/// flight, then the events pushed since it was keyed.
pub async fn held(ctx: &DaemonContext) -> Result<Vec<TriggerEvent>, ArchonError> {
    let outbox = read_outbox(&*ctx.store.lock().await)?;
    let mut events = outbox.in_flight.map_or_else(Vec::new, |batch| batch.events);
    events.extend(outbox.pending.into_iter().map(|news| news.event));
    Ok(events)
}

/// Whether held news is sent without waiting for more: a batch is in flight,
/// or some of it wakes the orchestrator. Quiet news alone is not due.
pub async fn due(ctx: &DaemonContext) -> Result<bool, ArchonError> {
    let outbox = read_outbox(&*ctx.store.lock().await)?;
    Ok(outbox.in_flight.is_some() || outbox.is_due(archon_core::now()))
}

/// How many news events wait for the orchestrator (see [`held`]), read
/// beside the writer for `status`.
pub async fn held_news(ctx: &DaemonContext) -> Result<usize, ArchonError> {
    Ok(held_news_status(ctx).await?.0)
}

/// The held news count and whether it is [`due`], from one read beside the
/// writer, so `status` tells delivery apart from quiet news riding along.
pub async fn held_news_status(ctx: &DaemonContext) -> Result<(usize, bool), ArchonError> {
    let outbox = read_outbox(&*ctx.read_store().await?)?;
    let due = outbox.in_flight.is_some() || outbox.is_due(archon_core::now());
    let in_flight = outbox
        .in_flight
        .as_ref()
        .map_or(0, |batch| batch.events.len());
    let held = in_flight + outbox.pending.len();
    assert!(!due || held > 0, "only held news can be due");
    Ok((held, due))
}

/// `trg_<store>_<first>_<last>` over a persisted count of trigger events:
/// unique across daemon restarts and across stores. Trigger events are not
/// feed items, hence not the feed seq ARCHITECTURE §5.4 names. The count is
/// saved before the batch, so a crash between them only skips numbers.
fn batch_key(store: &mut Store, store_id: &StoreId, len: usize) -> Result<String, ArchonError> {
    assert!(len > 0, "an empty batch is never delivered");
    let delivered: u64 = match store.kv_get(TRIGGER_SEQ_KEY)? {
        None => 0,
        Some(raw) => raw
            .parse()
            .map_err(|e| ArchonError::Corrupt(format!("kv {TRIGGER_SEQ_KEY} = {raw:?}: {e}")))?,
    };
    let last = delivered + len as u64;
    store.kv_set(TRIGGER_SEQ_KEY, &last.to_string())?;
    Ok(format!("trg_{store_id}_{}_{last}", delivered + 1))
}

/// Retry `batch` under its fixed key until the orchestrator has it, at once
/// when the supervisor names a new or revived orchestrator. Only a store
/// failure (fatal) or a refusal of the payload itself ends retries. The key
/// Aether sees is the batch key per orchestrator (see [`sent_key`]).
async fn deliver(ctx: &DaemonContext, batch: &Batch) -> Result<(), ArchonError> {
    assert!(
        !batch.events.is_empty(),
        "an empty batch is never delivered"
    );
    let key = batch.key.as_str();
    let payload = serde_json::to_value(TriggerPayload {
        archon: PAYLOAD_VERSION,
        events: batch.events.clone(),
        directives: batch.directives.directives.clone(),
        directive_changes: batch.directives.directive_changes.clone(),
        directives_in_force: batch.directives.in_force(),
    })?;
    let payload = &payload;
    let mut orchestrator = ctx.supervisor.watch();
    let mut backoff = RETRY_MIN;
    for failures in 1u32.. {
        let error = match attempt(ctx, key, payload).await {
            Ok(()) => return Ok(()),
            Err(error) if error.is_store() => return Err(error),
            Err(ArchonError::Invalid(refusal)) => {
                tracing::error!("Aether refused trigger {key} ({refusal}): {payload}");
                let text = format!(
                    "Aether refused to take Archon's news ({refusal}); it was not delivered."
                );
                feed::system(ctx, text).await?;
                return Ok(());
            }
            Err(error) => error,
        };
        tracing::warn!(key, failures, %error, "trigger delivery failed; retrying");
        if failures == QUIET_FAILURES {
            let text = format!(
                "Archon cannot reach the orchestrator ({error}); its news is held and retried."
            );
            feed::system(ctx, text).await?;
        }
        // Only a change after this attempt is news.
        orchestrator.borrow_and_update();
        wait_to_retry(&mut orchestrator, Instant::now() + backoff).await;
        backoff = (backoff * 2).min(RETRY_MAX);
    }
    unreachable!("the retry loop only ends by returning")
}

/// Sleep out a retry backoff, cut short when the orchestrator changes.
/// News pushed meanwhile is already saved as pending.
async fn wait_to_retry(orchestrator: &mut watch::Receiver<Option<AetherAgentId>>, wake: Instant) {
    tokio::select! {
        () = tokio::time::sleep_until(wake) => {}
        // The sender lives in `ctx`, so `changed` cannot fail here.
        _ = orchestrator.changed() => {}
    }
}

/// The idempotency key `batch_key` goes out under for `orchestrator`. Aether
/// answers a reused key aimed at another agent with an idempotency conflict,
/// so a retry after the orchestrator was replaced needs a key of its own,
/// while retries to the same agent still share one.
fn sent_key(batch_key: &str, orchestrator: &AetherAgentId) -> String {
    assert!(!batch_key.is_empty(), "a batch is keyed before it is sent");
    let key = format!("{batch_key}_{orchestrator}");
    assert!(
        key.len() > batch_key.len(),
        "the orchestrator names the key"
    );
    key
}

/// One delivery. Aether also refuses a trigger to an agent that stopped
/// since `ensure_orchestrator`; that is retried, not a refused payload.
async fn attempt(
    ctx: &DaemonContext,
    key: &str,
    payload: &serde_json::Value,
) -> Result<(), ArchonError> {
    let orchestrator = supervisor::ensure_orchestrator(ctx)
        .await
        .map_err(not_started)?;
    // Held while the trigger is submitted, so a refresh never replaces the
    // agent between this check and Aether accepting the trigger.
    let _steady = supervisor::steady(ctx).await;
    if supervisor::current_orchestrator(ctx).await?.as_ref() != Some(&orchestrator) {
        return Err(ArchonError::Unavailable(format!(
            "orchestrator {orchestrator} was replaced before trigger {key} reached it"
        )));
    }
    let client = ctx.aether.client()?;
    let keyed = sent_key(key, &orchestrator);
    let refusal = match client.trigger(&orchestrator, payload.clone(), &keyed).await {
        Err(ArchonError::Invalid(refusal)) => refusal,
        sent => return sent,
    };
    if supervisor::is_live(&client, &orchestrator).await? {
        return Err(ArchonError::Invalid(refusal));
    }
    Err(ArchonError::Unavailable(format!(
        "orchestrator {orchestrator} stopped before trigger {key} reached it ({refusal})"
    )))
}

/// No orchestrator to deliver to: a refused creation says nothing about the
/// batch, which stays held and is retried, never dropped as a refused payload.
fn not_started(error: ArchonError) -> ArchonError {
    match error {
        ArchonError::Invalid(refusal) => {
            ArchonError::Unavailable(format!("the orchestrator could not be started: {refusal}"))
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn success() -> TriggerEvent {
        TriggerEvent::ItemFinished {
            acceptance: None,
            item: QueueItemId::new(),
            title: "a routine change".into(),
            state: "succeeded".into(),
            summary: "done".into(),
            pr_url: None,
            cost_usd: 0.0,
            origin: None,
            lesson_hint: None,
        }
    }

    #[test]
    fn deferred_news_comes_due_at_its_time_or_with_news_that_wakes_now() {
        let now = archon_core::now();
        let until = now + chrono::TimeDelta::minutes(5);
        let deferred = Held {
            defer_until: Some(until),
            ..Held::new(success(), now, false)
        };
        let mut outbox = Outbox {
            pending: vec![deferred, Held::new(success(), now, true)],
            ..Outbox::default()
        };
        assert!(!outbox.is_due(now), "deferred and quiet news wait");
        assert_eq!(outbox.next_due(), Some(until), "quiet news never comes due");
        assert!(outbox.is_due(until), "deferred news wakes at its time");
        outbox.pending.push(Held::new(success(), now, false));
        assert!(outbox.is_due(now), "news waking now carries the rest along");
        outbox.pending.truncate(2);
        outbox.flush = true;
        assert!(outbox.is_now(now), "a turn starting takes it at once");
    }

    fn stage_message(
        kind: archon_core::agent_message::MessageKind,
    ) -> archon_core::agent_message::AgentMessage {
        archon_core::agent_message::AgentMessage {
            item: QueueItemId::new(),
            run: archon_core::id::PipelineRunId::new(),
            stage: Some("build".into()),
            stage_run: None,
            attempt: Some(1),
            agent: None,
            kind,
            text: "progress".into(),
            original_sender: archon_core::agent_message::MessageSender::System,
            addressed_to_run_node: None,
        }
    }

    /// What `record_message` holds for one message of `kind` in a fresh store.
    fn recorded(kind: archon_core::agent_message::MessageKind, quiet_info: bool) -> Outbox {
        let mut store = Store::open_in_memory().unwrap();
        record_message(&mut store, stage_message(kind), &[], quiet_info).unwrap();
        let outbox = read_outbox(&store).unwrap();
        assert_eq!(outbox.pending.len(), 1, "one message, one piece of news");
        outbox
    }

    #[test]
    fn a_quiet_info_waits_for_the_next_wake_at_most_thirty_minutes() {
        use archon_core::agent_message::MessageKind;
        let now = archon_core::now();
        let info = recorded(MessageKind::Info, true);
        assert!(!info.is_due(now), "an info alone does not wake it");
        let cap = info.next_due().expect("a lone info still goes out");
        let wait = cap - info.pending[0].pushed_at.unwrap();
        assert_eq!(wait, chrono::TimeDelta::minutes(30));
        assert!(info.is_due(cap), "it wakes the orchestrator at the cap");
        let mut joined = info;
        joined.pending.push(Held::new(success(), now, false));
        assert!(joined.is_due(now), "it rides with the next wake");

        let question = recorded(MessageKind::Question, true);
        assert!(
            question.is_due(now) && question.is_now(now),
            "a question wakes at once"
        );
        for kind in [MessageKind::Relay, MessageKind::Escalation] {
            assert!(recorded(kind, true).is_due(now), "{kind:?} wakes at once");
        }
        let loud = recorded(MessageKind::Info, false);
        assert!(loud.is_due(now), "quiet_info = false: an info wakes it");
    }

    #[test]
    fn quiet_infos_past_max_pending_are_all_kept_and_due_at_the_first_cap() {
        use archon_core::agent_message::MessageKind;
        let mut store = Store::open_in_memory().unwrap();
        for _ in 0..=MAX_PENDING {
            let message = stage_message(MessageKind::Info);
            record_message(&mut store, message, &[], true).unwrap();
        }
        let outbox = read_outbox(&store).unwrap();
        assert_eq!(
            outbox.pending.len(),
            MAX_PENDING + 1,
            "messages are never dropped"
        );
        let now = archon_core::now();
        assert!(!outbox.is_due(now), "a backlog of info wakes nothing early");
        let first = outbox.pending[0].defer_until.expect("each info is capped");
        assert_eq!(
            outbox.next_due(),
            Some(first),
            "the oldest cap wakes them all"
        );
    }

    #[test]
    fn a_batch_past_its_byte_budget_leaves_the_rest_for_the_next() {
        use archon_core::agent_message::MessageKind;
        let mut message = stage_message(MessageKind::Info);
        message.text = "\u{1}".repeat(4096);
        let now = archon_core::now();
        let news = |message: &archon_core::agent_message::AgentMessage| {
            message_news(message.clone(), now, true)
        };
        let mut held: Vec<Held> = (0..100).map(|_| news(&message)).collect();
        let rest = split_past_bytes(&mut held, BATCH_MAX_BYTES).unwrap();
        assert!(
            !held.is_empty() && !rest.is_empty(),
            "escaped text fills it early"
        );
        assert_eq!(held.len() + rest.len(), 100, "nothing is lost");
        let sent: usize = held
            .iter()
            .map(|news| serde_json::to_string(&news.event).unwrap().len())
            .sum();
        assert!(sent <= BATCH_MAX_BYTES, "{sent} bytes in one batch");
        message.text = "x".repeat(10);
        let mut small = vec![news(&message), news(&message)];
        assert!(
            split_past_bytes(&mut small, BATCH_MAX_BYTES)
                .unwrap()
                .is_empty()
        );
        let mut huge = vec![news(&message), news(&message)];
        let rest = split_past_bytes(&mut huge, 1).unwrap();
        assert_eq!((huge.len(), rest.len()), (1, 1), "one event always goes");
    }

    /// A lone pace warning is keyed without compaction; once its window reset
    /// while it coalesced, it is dropped rather than told as current.
    #[test]
    fn a_lone_pace_warning_whose_window_reset_is_not_told() {
        let mut store = Store::open_in_memory().unwrap();
        let now = archon_core::now();
        let warning = |resets_at| TriggerEvent::QuotaPace {
            provider: "codex".into(),
            pace: archon_core::quota::pace::WindowPace {
                window: "5h".into(),
                window_minutes: 300,
                used_percent: 100,
                elapsed_percent: 99,
                resets_at,
                empty_at: None,
                short: true,
            },
            note: "choose".into(),
            providers: BTreeMap::new(),
        };
        let reset = vec![Held::new(
            warning(now - chrono::TimeDelta::seconds(1)),
            now,
            false,
        )];
        assert!(batch_events(&mut store, reset, false).unwrap().is_empty());
        let ahead = warning(now + chrono::TimeDelta::hours(1));
        let running = vec![Held::new(ahead.clone(), now, false)];
        assert_eq!(batch_events(&mut store, running, false).unwrap(), [ahead]);
    }

    /// Watch news is news, not an `info`: it wakes the orchestrator past the
    /// quiet-info hold, and the quiet info rides along with it.
    #[test]
    fn watch_news_wakes_the_orchestrator_past_a_quiet_info() {
        use archon_core::agent_message::MessageKind;
        let mut store = Store::open_in_memory().unwrap();
        record_message(&mut store, stage_message(MessageKind::Info), &[], true).unwrap();
        let now = archon_core::now();
        assert!(!read_outbox(&store).unwrap().is_due(now), "the info waits");
        let watch = TriggerEvent::GithubWatch {
            repo: "ccso".into(),
            repository: "owner/ccso".into(),
            changes: vec![],
            rest: [("new_pull_request".to_owned(), vec![7])].into(),
            truncated: false,
            note: None,
            operator: false,
            trust: crate::github_sync::watch::WATCH_TRUST.to_owned(),
        };
        hold_watch(&mut store, watch.clone()).unwrap();
        let outbox = read_outbox(&store).unwrap();
        assert_eq!(outbox.pending.len(), 2, "both are held");
        assert!(outbox.is_due(now), "the watch wakes it");
        let events = batch_events(&mut store, outbox.pending, false).unwrap();
        assert_eq!(events.len(), 2, "the info rides along");
        assert!(events.contains(&watch), "the watch is delivered in full");
    }

    /// A repository's held watch news is bounded: `MAX_HELD_NUMBERS` names, each
    /// at most a read bounds it to, so even at its cap two such events share a batch.
    #[test]
    fn a_repositorys_watch_news_at_its_cap_fits_a_batch() {
        use crate::github_sync::watch::{
            MAX_CHANGES, MAX_NAME_BYTES, MAX_URL_BYTES, WATCH_TRUST, WatchedChange,
        };
        use crate::github_sync::watch_fold::{MAX_HELD_NUMBERS, TRUNCATED_NOTE};
        let longest_reviewer = format!("team:{}", "s".repeat(MAX_NAME_BYTES));
        let change = |number: u64| WatchedChange {
            number,
            change: "review_requested".into(),
            also: vec!["new_head".into(), "new_comment".into(), "new_review".into()],
            title: "\u{1F600}".repeat(200) + "…",
            author: Some("a".repeat(MAX_NAME_BYTES)),
            url: "u".repeat(MAX_URL_BYTES),
            reviewers: vec![longest_reviewer.clone(); MAX_HELD_NUMBERS / MAX_CHANGES],
        };
        let all_reviewers = TriggerEvent::GithubWatch {
            repo: "r".repeat(100),
            repository: "o".repeat(140),
            changes: (1..=MAX_CHANGES as u64).map(change).collect(),
            rest: BTreeMap::new(),
            truncated: true,
            note: Some(TRUNCATED_NOTE.to_owned()),
            operator: false,
            trust: WATCH_TRUST.to_owned(),
        };
        let all_numbers = TriggerEvent::GithubWatch {
            repo: "r".repeat(100),
            repository: "o".repeat(140),
            changes: vec![],
            rest: [(
                "seen_pull_request".to_owned(),
                vec![u64::MAX; MAX_HELD_NUMBERS],
            )]
            .into(),
            truncated: true,
            note: Some(TRUNCATED_NOTE.to_owned()),
            operator: false,
            trust: WATCH_TRUST.to_owned(),
        };
        for event in [all_reviewers, all_numbers] {
            let mut held = vec![Held::new(event, archon_core::now(), false)];
            let encoded = serde_json::to_string(&held[0].event).unwrap().len();
            assert!(encoded > 200_000, "a watch at its cap: {encoded} bytes");
            assert!(encoded * 2 < BATCH_MAX_BYTES, "{encoded} bytes of news");
            held.push(held[0].clone());
            let rest = split_past_bytes(&mut held, BATCH_MAX_BYTES).unwrap();
            assert!(rest.is_empty(), "two capped watches share one batch");
        }
    }

    #[test]
    fn a_batch_budget_counts_the_encoded_list_to_the_byte() {
        let now = archon_core::now();
        let watch = TriggerEvent::GithubWatch {
            repo: "ccso".into(),
            repository: "owner/ccso".into(),
            changes: vec![],
            rest: [("new_pull_request".to_owned(), vec![7])].into(),
            truncated: false,
            note: None,
            operator: false,
            trust: crate::github_sync::watch::WATCH_TRUST.to_owned(),
        };
        let two = vec![
            Held::new(watch, now, false),
            Held::new(
                TriggerEvent::Budget {
                    scope: "daily".into(),
                    spent_usd: 51.0,
                    limit_usd: 50.0,
                },
                now,
                false,
            ),
        ];
        let events: Vec<&TriggerEvent> = two.iter().map(|news| &news.event).collect();
        let list = serde_json::to_string(&events).unwrap().len();
        let mut fits = two.clone();
        assert!(
            split_past_bytes(&mut fits, list).unwrap().is_empty(),
            "exactly fits"
        );
        let mut over = two.clone();
        let rest = split_past_bytes(&mut over, list - 1).unwrap();
        assert_eq!((over.len(), rest.len()), (1, 1), "a byte short splits it");
        assert_eq!(rest[0], two[1], "the rest stays pending, in order");
    }

    #[test]
    fn the_last_items_outcome_skips_the_window_and_carries_the_rest() {
        let now = archon_core::now();
        let deferred = Held {
            defer_until: Some(now + chrono::TimeDelta::minutes(5)),
            ..Held::new(success(), now, false)
        };
        let mut outbox = Outbox {
            pending: vec![deferred, Held::new(success(), now, false)],
            ..Outbox::default()
        };
        assert!(outbox.is_due(now), "waking news is due");
        assert!(!outbox.is_now(now), "it waits the window for company");
        outbox.pending.push(Held {
            at_once: true,
            ..Held::new(success(), now, false)
        });
        assert!(outbox.is_now(now), "no other outcome is coming");
    }

    #[test]
    fn a_message_cap_notice_skips_the_window() {
        let now = archon_core::now();
        let cap = TriggerEvent::MessageCapReached {
            cap: archon_core::agent_message::MessageCap {
                item: QueueItemId::new(),
                stage_run: archon_core::id::StageRunId::new(),
                stage: "build".into(),
                agent: AetherAgentId::parse("agt_1").unwrap(),
                cap: 20,
                at: now,
            },
        };
        let mut outbox = Outbox {
            pending: vec![Held::new(success(), now, false)],
            ..Outbox::default()
        };
        assert!(!outbox.is_now(now), "routine news waits the window");
        outbox.pending.push(Held::new(cap, now, false));
        assert!(
            outbox.is_now(now),
            "a silenced stage wakes the orchestrator at once"
        );
    }

    #[test]
    fn payload_matches_the_documented_shape() {
        let directive = archon_core::autonomy::Directive::new(
            "merge docs fixes yourself",
            archon_core::autonomy::DirectiveSource::Operator,
            None,
            archon_core::now(),
        )
        .unwrap();
        let payload = TriggerPayload {
            archon: PAYLOAD_VERSION,
            events: vec![TriggerEvent::ItemBlocked {
                item: QueueItemId::new(),
                reason: "dependency failed".into(),
            }],
            directives: Some(vec![directive.clone()]),
            directive_changes: None,
            directives_in_force: 1,
        };
        let value = serde_json::to_value(&payload).unwrap();
        assert_eq!(value["archon"], 1);
        assert_eq!(value["directives_in_force"], 1);
        assert_eq!(value["events"][0]["type"], "item_blocked");
        assert_eq!(value["directives"][0]["text"], "merge docs fixes yourself");
        assert_eq!(value["directives"][0]["source"], "operator");
        assert!(value.get("directive_changes").is_none(), "{value}");

        let later = TriggerPayload {
            directives: None,
            directive_changes: Some(DirectiveChanges {
                set: Vec::new(),
                cleared: vec![directive],
            }),
            directives_in_force: 0,
            ..payload.clone()
        };
        let value = serde_json::to_value(&later).unwrap();
        assert!(
            value.get("directives").is_none(),
            "only the change: {value}"
        );
        let cleared = &value["directive_changes"]["cleared"];
        assert_eq!(cleared[0]["text"], "merge docs fixes yourself");
        assert!(value["directive_changes"].get("set").is_none(), "{value}");

        let unchanged = TriggerPayload {
            directives: None,
            directive_changes: None,
            ..payload
        };
        let value = serde_json::to_value(&unchanged).unwrap();
        assert!(value.get("directives").is_none() && value.get("directive_changes").is_none());
        assert_eq!(value["directives_in_force"], 1, "said in every trigger");
    }

    #[test]
    fn every_kind_names_its_payload_type() {
        let events = [
            TriggerEvent::ItemBlocked {
                item: QueueItemId::new(),
                reason: "r".into(),
            },
            TriggerEvent::OperatorAnswer {
                question: QuestionId::new(),
                number: None,
                question_text: String::new(),
                options: vec![],
                item: None,
                asked_at: None,
                text: "t".into(),
            },
            TriggerEvent::GateOpened {
                question: QuestionId::new(),
                number: 4,
                item: QueueItemId::new(),
                title: "t".into(),
                subject: GateSubject::Proposal,
                asks: "a".into(),
                summary: "s".into(),
                page: "p".into(),
                reply: "r".into(),
            },
            TriggerEvent::ChatAnswer {
                number: Some(4),
                applied: true,
                text: "yes".into(),
            },
            TriggerEvent::ChatCommand {
                command: "/upgrade".into(),
                applied: false,
                text: "no".into(),
            },
            TriggerEvent::ChatMergeRefused { text: "no".into() },
            TriggerEvent::MessageCapReached {
                cap: archon_core::agent_message::MessageCap {
                    item: QueueItemId::new(),
                    stage_run: archon_core::id::StageRunId::new(),
                    stage: "build".into(),
                    agent: AetherAgentId::parse("agt_1").unwrap(),
                    cap: 20,
                    at: archon_core::now(),
                },
            },
            TriggerEvent::MergeFinished {
                item: QueueItemId::new(),
                pr_url: "https://github.com/o/r/pull/1".into(),
                merged: true,
                text: "merged".into(),
            },
            TriggerEvent::lavish_feedback(ReportId::new(), None, "raw", vec![]),
            TriggerEvent::NewsDigest {
                dropped: BTreeMap::from([("budget".to_owned(), 2)]),
                note: "n".into(),
            },
            TriggerEvent::ItemsFinished {
                items: Vec::new(),
                more: 2,
            },
            TriggerEvent::Mirror {
                repo: "alpha".into(),
                state: "stale".into(),
                detail: "d".into(),
            },
            TriggerEvent::DirectivesRestated { reason: "r".into() },
            TriggerEvent::PrChecks {
                item: QueueItemId::new(),
                url: "https://github.com/o/r/pull/1".into(),
                state: "not_started".into(),
                detail: "d".into(),
            },
        ];
        for event in events {
            let value = serde_json::to_value(&event).unwrap();
            assert_eq!(value["type"], event.kind());
        }
    }

    fn feedback_text(raw: &str, prompts: &[&str]) -> String {
        let prompts = prompts.iter().map(|p| (*p).to_owned()).collect();
        match TriggerEvent::lavish_feedback(ReportId::new(), None, raw, prompts) {
            TriggerEvent::LavishFeedback { text, .. } => text,
            _ => unreachable!("lavish_feedback builds feedback"),
        }
    }

    #[test]
    fn feedback_text_is_cut_on_a_character_boundary() {
        let short = "session:\n  status: feedback\n";
        assert_eq!(excerpt(short, FEEDBACK_EXCERPT_BYTES), short);
        // `é` is two bytes: a cut at 3 would split the second one.
        let text = excerpt("éééé", 3);
        assert!(text.starts_with("é\n"), "{text}");
        assert!(text.contains("6 more bytes"), "{text}");
    }

    #[test]
    fn even_a_short_dom_snapshot_is_left_out() {
        let raw = concat!(
            "session:\n  status: feedback\n",
            "prompts[1]{uid,prompt}:\n  u1,Blue\n",
            "next_step: Apply\n",
            "dom_snapshot: \"<p>page</p>\"\n",
        );
        let text = feedback_text(raw, &["Blue"]);
        assert!(!text.contains("<p>page</p>"), "{text}");
        assert!(
            text.starts_with("session:\n  status: feedback\nprompts[1]"),
            "{text}"
        );
        assert!(text.contains("next_step: Apply\n"), "{text}");
        assert!(
            text.ends_with("[dom_snapshot left out: 28 bytes; the page is the report file]"),
            "{text}"
        );
    }

    #[test]
    fn only_the_snapshot_field_and_its_nested_lines_are_cut() {
        let raw = "session:\n  status: feedback\ndom_snapshot[2]:\n  - a\n  - b\nnext_step: Apply";
        let text = feedback_text(raw, &["x"]);
        assert!(text.starts_with("session:\n  status: feedback\nnext_step: Apply\n"));
        assert!(!text.contains("- a"), "{text}");
        let unchanged = "session:\n  status: feedback\nnext_step: \"dom_snapshot: kept\"\n";
        assert_eq!(feedback_text(unchanged, &["x"]), unchanged);
    }

    #[test]
    fn unparsed_feedback_keeps_its_detail_whole() {
        let detail = "d".repeat(3000);
        let raw = format!(
            "session:\n  status: feedback\nartifact_failures[1]:\n  - {detail}\ndom_snapshot: \"{}\"\n",
            "ü".repeat(8192)
        );
        let text = feedback_text(&raw, &[]);
        assert!(text.contains(&detail), "the failure detail is whole");
        assert!(!text.contains('ü'), "the snapshot is not sent");
        assert!(!text.contains("more bytes of poll output"), "{text}");
    }

    #[test]
    fn feedback_without_a_snapshot_is_still_bounded() {
        let raw = format!("session:\n  status: feedback\nnote: {}", "é".repeat(8192));
        for prompts in [&[][..], &["Blue"][..]] {
            let text = feedback_text(&raw, prompts);
            assert!(
                text.len() < FEEDBACK_EXCERPT_BYTES + 64,
                "{} bytes",
                text.len()
            );
            assert!(text.starts_with("session:\n"), "{text}");
            assert!(text.contains("more bytes of poll output left out"));
        }
    }
}
