//! The event pump end to end against the fake aetherd: the quiet chat,
//! the policy watchdog, orchestrator revival and restarts, attribution of
//! stage events, settles racing a spawn, reconnects and replays.

mod tool_error;

use crate::link_common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archon_aether::fake::{self, Scripted};
use archon_core::aether_ids::AetherTaskId;
use archon_core::autonomy::{Directive, DirectiveSource};
use archon_core::config::Config;
use archon_core::cost::{CostGroup, CostQuery, CostSplit};
use archon_core::error::ArchonError;
use archon_core::id::{FeedItemId, QueueItemId, RepoId};
use archon_core::model::{Effort, ModelRef};
use archon_core::notify::{FeedEntry, NotificationKind};
use archon_core::protocol::{ClientKind, Reply, Request};
use archon_core::queue::NOTIFY_TAG;
use archon_core::repo::{Repo, ShipMode};
use archon_core::run::{StageRun, StageState};
use archon_daemon::triggers::{self, TriggerEvent};
use archon_daemon::{handlers, mirror, supervisor};
use archon_queue::store::keys;
use link_common::{Harness, WAIT, running_stage, spawn_link, spawning_stage};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

const ORCH: &str = "agt_0001";
const ORCH_2: &str = "agt_0002";
const CHILD: &str = "agt_0101";
const CHILD_2: &str = "agt_0102";
const STAGE: &str = "agt_0201";
const STAGE_TASK: &str = "tsk_0201";
const DENIED: (&str, &str) = ("claude-code", "claude-haiku-4-5");

/// Agents the fake's `get_agent` knows, editable while the pump runs.
#[derive(Clone, Default)]
struct Agents(Arc<Mutex<HashMap<String, Value>>>);

impl Agents {
    fn install(harness: &Harness) -> Self {
        let agents = Self::default();
        let table = agents.clone();
        harness.fake.set_responder(
            "get_agent",
            Arc::new(
                move |cmd| match table.get(cmd["id"].as_str().unwrap_or_default()) {
                    Some(agent) => Scripted::reply("agent", agent),
                    None => Scripted::refuse("not_found", "no such agent"),
                },
            ),
        );
        let table = agents.clone();
        harness.fake.set_responder(
            "update_agent",
            Arc::new(move |cmd| {
                let mut map = table.0.lock().unwrap();
                let mut list: Vec<Value> = map.values().cloned().collect();
                let reply = fake::update_agent(&mut list, cmd);
                for agent in list {
                    if let Some(id) = agent["id"].as_str() {
                        map.insert(id.to_owned(), agent);
                    }
                }
                reply
            }),
        );
        let table = agents.clone();
        harness.fake.set_responder(
            "interrupt",
            Arc::new(move |cmd| {
                let id = cmd["agent"].as_str().unwrap_or_default();
                let running = table
                    .get(id)
                    .is_some_and(|a| a["status"]["state"] == "running");
                Scripted::reply("interrupted", json!({"was_running": running}))
            }),
        );
        harness.fake.set_default("trigger", Scripted::ok());
        agents
    }

    fn get(&self, id: &str) -> Option<Value> {
        self.0.lock().unwrap().get(id).cloned()
    }

    fn set(&self, id: &str, state: &str) -> Value {
        let mut agent = fake::agent(id, None);
        agent["status"] = json!({ "state": state });
        self.0.lock().unwrap().insert(id.to_owned(), agent.clone());
        agent
    }

    /// Aether's `restart`: `from` points at `to`, a ready orchestrator.
    fn restart(&self, from: &str, to: &str) {
        let mut successor = self.set(to, "ready");
        successor["role"] = json!(supervisor::ORCHESTRATOR_ROLE);
        let mut table = self.0.lock().unwrap();
        table.insert(to.to_owned(), successor);
        table.get_mut(from).expect("a known agent")["restarted_as"] = json!(to);
    }

    fn set_scope(&self, id: &str, scope: Value) {
        let mut agent = self.set(id, "running");
        agent["scope"] = scope;
        self.0.lock().unwrap().insert(id.to_owned(), agent);
    }

    fn set_effort(&self, id: &str, effort: &str) {
        let mut agent = self.set(id, "running");
        agent["config"] = json!({ "effort": effort });
        self.0.lock().unwrap().insert(id.to_owned(), agent);
    }
}

/// A pump following a live orchestrator, with both streams subscribed.
async fn running_pump(harness: &Harness) -> (Agents, JoinHandle<Result<(), ArchonError>>) {
    running_pump_beside(harness, &[]).await
}

/// `running_pump` with `live` agents Aether already knows: a stage whose
/// agent it has forgotten is failed, and stopped, as the pump reconciles.
async fn running_pump_beside(
    harness: &Harness,
    live: &[&str],
) -> (Agents, JoinHandle<Result<(), ArchonError>>) {
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let agents = Agents::install(harness);
    agents.set(ORCH, "running");
    for agent in live {
        agents.set(agent, "running");
    }
    let pump = spawn_link(harness, harness.fake.endpoint(), None);
    wait_for_streams(harness, 1).await;
    (agents, pump)
}

async fn wait_for_streams(harness: &Harness, connection: u64) {
    harness
        .eventually("both streams subscribed", || async {
            harness.fake.connections_accepted() >= connection
                && harness.fake.live_subscriptions() == 2
        })
        .await;
}

/// Push an event and wait until the pump persisted the cursor past it.
async fn push(harness: &Harness, event: Value, cursor: &str) -> u64 {
    let seq = harness.fake.push_event(event);
    harness
        .eventually("the pump handled the event", || async {
            let saved = harness.kv(cursor).await;
            saved
                .and_then(|s| s.parse::<u64>().ok())
                .is_some_and(|s| s >= seq)
        })
        .await;
    seq
}

async fn orch(harness: &Harness, kind: Value) -> u64 {
    push(
        harness,
        fake::event(Some(ORCH), None, kind),
        keys::CURSOR_ORCHESTRATOR,
    )
    .await
}

/// An item lands in the orchestrator's inbox; only a user `message` is the
/// operator's.
fn delivered(seq: u64, kind: Value) -> Value {
    json!({"type": "inbox.delivered", "item": {
        "id": format!("inb_{seq}"), "agent_id": ORCH, "seq": seq,
        "delivered_at": "2026-09-26T10:00:00Z", "kind": kind}})
}

fn consumed(up_to: u64) -> Value {
    json!({"type": "inbox.consumed", "up_to": up_to, "items": []})
}

fn said(text: &str) -> Value {
    json!({"type": "agent.message", "role": "assistant", "content": [{"type": "text", "text": text}]})
}

fn tool_call() -> Value {
    json!({"type": "agent.message", "role": "assistant",
           "content": [{"type": "tool_use", "id": "t1", "name": "queue_status", "input": {}}]})
}

fn completed() -> Value {
    json!({"type": "agent.turn_completed", "turn": 1, "invocation": "inv_1", "next": "ready"})
}

fn created(agent: &str, parent: &str, model: (&str, &str)) -> Value {
    let kind = json!({"type": "agent.created", "name": agent,
                      "model": {"provider": model.0, "model": model.1}});
    let mut event = fake::event(Some(agent), None, kind);
    event["parent_agent_id"] = json!(parent);
    event
}

/// A fleet event Archon ignores; handling it proves the replay before it
/// was handled too.
fn stranger_usage() -> Value {
    let usage = json!({"type": "agent.usage_updated", "total": {"cost_usd": 9.0}});
    fake::event(Some("agt_0999"), None, usage)
}

/// The operator sends a message, which Aether delivers as inbox item `seq`.
async fn say(harness: &Harness, seq: u64, text: &str) {
    harness
        .fake
        .script("send_message", Scripted::reply("message_sent", json!({})));
    let item = FeedItemId::new();
    supervisor::deliver_operator_message(&harness.ctx, &item, text, &[])
        .await
        .unwrap();
    let message = json!({"kind": "message", "message_id": format!("msg_{seq}"),
                         "from": {"actor": "user"},
                         "content": [{"type": "text", "text": text}]});
    orch(harness, delivered(seq, message)).await;
}

async fn hangup_and_replay(harness: &Harness, cursor: &str) {
    harness.set_kv(cursor, "0").await;
    let before = harness.fake.connections_accepted();
    harness.fake.hangup(None);
    wait_for_streams(harness, before + 1).await;
}

/// The orchestrator's own text stays in its transcript, the one chat: no
/// feed line copies it, and each of its writes wakes `conversation` readers.
#[tokio::test]
async fn orchestrator_text_wakes_conversation_readers_and_adds_no_feed_line() {
    let harness = Harness::new().await;
    let (_agents, pump) = running_pump(&harness).await;
    let mut grown = harness.ctx.conversation.subscribe();
    grown.borrow_and_update();
    say(&harness, 1, "What is running?").await;
    orch(&harness, consumed(1)).await;
    orch(&harness, said("Let me check the queue.")).await;
    orch(&harness, tool_call()).await;
    orch(&harness, said("Two items are running: A and B.")).await;
    orch(&harness, completed()).await;
    pump.abort();
    assert!(grown.has_changed().unwrap(), "readers were woken");
    assert!(*grown.borrow() >= 3, "consumed and both texts wake readers");
    assert!(harness.orchestrator_replies().await.is_empty());
}

#[tokio::test]
async fn orchestrator_questions_are_asked_once_even_when_replayed() {
    let harness = Harness::new().await;
    let (_agents, pump) = running_pump(&harness).await;
    let kind = json!({"type": "question.asked", "question": "Ship it now?"});
    let seq = orch(&harness, kind).await;
    hangup_and_replay(&harness, keys::CURSOR_ORCHESTRATOR).await;
    harness
        .eventually("the replay was handled", || async {
            harness.kv(keys::CURSOR_ORCHESTRATOR).await.as_deref() == Some(&*seq.to_string())
        })
        .await;
    pump.abort();
    let questions: Vec<_> = harness
        .feed()
        .await
        .into_iter()
        .filter_map(|e| match e {
            FeedEntry::Question(q) => Some(q),
            _ => None,
        })
        .collect();
    assert_eq!(questions.len(), 1, "{questions:?}");
    assert_eq!(
        questions[0].number, 1,
        "the feed shows the question numbered"
    );
    let aether = questions[0].aether.as_ref().unwrap();
    assert_eq!((aether.agent.as_str(), aether.seq), (ORCH, seq));
}

#[tokio::test]
async fn an_orchestrator_failure_wakes_it_then_a_cancellation_restarts_it() {
    let harness = Harness::new().await;
    let (agents, pump) = running_pump(&harness).await;
    let woken = agents.clone();
    harness.fake.set_responder(
        "wake",
        Arc::new(move |_| Scripted::reply("agent", woken.set(ORCH, "ready"))),
    );
    let successor = agents.clone();
    harness.fake.set_responder(
        "restart",
        Arc::new(move |_| Scripted::reply("agent", successor.set(ORCH_2, "ready"))),
    );

    agents.set(ORCH, "failed");
    orch(
        &harness,
        json!({"type": "agent.failed", "error": "model overloaded"}),
    )
    .await;
    assert_eq!(harness.fake.received_named("wake").len(), 1);
    assert!(harness.fake.received_named("restart").is_empty());
    // Its next turn goes well, which ends the failure streak.
    orch(&harness, completed()).await;

    agents.set(ORCH, "cancelled");
    orch(
        &harness,
        json!({"type": "agent.cancelled", "reason": "operator"}),
    )
    .await;
    harness.fake.wait_for("restart", 1, WAIT).await;
    harness
        .eventually("the pump follows the successor", || async {
            let subscribes = harness.fake.received_named("subscribe");
            subscribes.iter().any(|s| s["query"]["agent"] == ORCH_2)
        })
        .await;
    pump.abort();
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH_2)
    );
    let notes = harness.system_notes().await;
    assert!(notes.iter().any(|n| n.contains("woken")), "{notes:?}");
    assert!(
        notes
            .iter()
            .any(|n| n.contains("restarted") && n.contains(ORCH_2)),
        "{notes:?}"
    );
}

/// `trigger` refused for a dead agent, as Aether does, and counted when a
/// live one takes it.
fn triggers_reach_only(harness: &Harness, live: &'static str) -> Arc<AtomicUsize> {
    let taken = Arc::new(AtomicUsize::new(0));
    let count = taken.clone();
    harness.fake.set_responder(
        "trigger",
        Arc::new(move |cmd| {
            if cmd["agent"] != live {
                return Scripted::refuse("invalid_argument", "the agent is failed");
            }
            count.fetch_add(1, Ordering::SeqCst);
            Scripted::ok()
        }),
    );
    taken
}

/// The operator's `/answer`, read off the orchestrator's stream by the
/// pump, is applied once; the same text from an agent is only text.
#[tokio::test]
async fn an_operator_chat_command_is_applied_once_through_the_pump() {
    let harness = Harness::new().await;
    let (_agents, pump) = running_pump(&harness).await;
    let ask = Request::AskOperator {
        text: "Ship to prod?".into(),
        item: None,
        options: vec![],
        caller: None,
    };
    let reply = handlers::handle(&harness.ctx, ClientKind::ArchonCli, ask).await;
    let Ok(Reply::Question(asked)) = reply else {
        panic!("asked: {reply:?}")
    };
    let command = format!("/answer {} yes", asked.number);
    let from = |actor: Value| {
        json!({"kind": "message", "message_id": "msg_1", "from": actor,
               "content": [{"type": "text", "text": command}]})
    };
    let open = || async { harness.ctx.store.lock().await.question(&asked.id).unwrap() };
    let peer = json!({"actor": "agent", "id": STAGE});
    orch(&harness, delivered(1, from(peer))).await;
    assert!(open().await.is_open(), "an agent's message answers nothing");
    assert!(triggers::held(&harness.ctx).await.unwrap().is_empty());

    let seq = orch(&harness, delivered(2, from(json!({"actor": "user"})))).await;
    assert_eq!(open().await.answer.as_deref(), Some("yes"));
    hangup_and_replay(&harness, keys::CURSOR_ORCHESTRATOR).await;
    harness
        .eventually("the replay was handled", || async {
            harness.kv(keys::CURSOR_ORCHESTRATOR).await.as_deref() == Some(&*seq.to_string())
        })
        .await;
    pump.abort();
    let expected = vec![
        TriggerEvent::OperatorAnswer {
            question: asked.id.clone(),
            number: Some(asked.number),
            question_text: asked.text.clone(),
            options: asked.options.clone(),
            item: asked.item.clone(),
            asked_at: Some(asked.asked_at),
            text: "yes".into(),
        },
        TriggerEvent::ChatAnswer {
            number: Some(asked.number),
            applied: true,
            text: "yes".into(),
        },
    ];
    assert_eq!(triggers::held(&harness.ctx).await.unwrap(), expected);
}

fn item_finished(title: &str) -> TriggerEvent {
    TriggerEvent::ItemFinished {
        acceptance: None,
        item: QueueItemId::new(),
        title: title.into(),
        state: "failed".into(),
        summary: format!("Failed: {title}."),
        pr_url: None,
        cost_usd: 0.0,
        lesson_hint: None,
        origin: None,
    }
}

async fn held_news(harness: &Harness) -> u32 {
    let reply = handlers::handle(
        &harness.ctx,
        ClientKind::ArchonCli,
        Request::Status(Default::default()),
    )
    .await
    .unwrap();
    let Reply::Status(status) = reply else {
        panic!("expected the status, got {reply:?}");
    };
    status.held_news
}

/// A transient engine error leaves the orchestrator failed, its
/// news piles up, and the operator runs `aether restart`.
#[tokio::test]
async fn an_aether_restart_of_the_orchestrator_is_adopted_and_gets_the_held_news() {
    let harness = Harness::new().await;
    let (agents, pump) = running_pump(&harness).await;
    let still_failed = agents.clone();
    harness.fake.set_responder(
        "wake",
        Arc::new(move |_| Scripted::reply("agent", still_failed.set(ORCH, "failed"))),
    );
    let taken = triggers_reach_only(&harness, ORCH_2);
    let delivery = tokio::spawn(triggers::deliver_loop(harness.ctx.clone()));
    agents.set(ORCH, "failed");
    let oauth = "claude-code failed: Failed to refresh OAuth token";
    orch(&harness, json!({"type": "agent.failed", "error": oauth})).await;
    triggers::push(&harness.ctx, item_finished("first"))
        .await
        .unwrap();
    triggers::push(&harness.ctx, item_finished("second"))
        .await
        .unwrap();
    harness
        .eventually("the news is held for a later revival", || async {
            harness.ctx.supervisor.next_revival().is_some() && held_news(&harness).await == 2
        })
        .await;

    agents.restart(ORCH, ORCH_2);
    harness.fake.set_default("cancel", Scripted::ok());
    let restarted = json!({"type": "agent.restarted", "from": ORCH, "to": ORCH_2,
                           "transcript_tail": 3});
    orch(&harness, restarted).await;
    harness
        .eventually("the held news reaches the new orchestrator", || async {
            taken.load(Ordering::SeqCst) == 1 && held_news(&harness).await == 0
        })
        .await;
    harness
        .eventually("the pump follows the new orchestrator", || async {
            let subscribes = harness.fake.received_named("subscribe");
            subscribes.iter().any(|s| s["query"]["agent"] == ORCH_2)
        })
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    delivery.abort();
    pump.abort();
    assert_eq!(taken.load(Ordering::SeqCst), 1, "delivered exactly once");
    let sent: Vec<Value> = harness.fake.received_named("trigger");
    let delivered = sent.last().unwrap();
    assert_eq!(delivered["agent"], ORCH_2);
    let titles: Vec<&str> = delivered["payload"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["first", "second"], "in order");
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH_2)
    );
    assert_eq!(harness.ctx.supervisor.next_revival(), None);
    let notes = harness.system_notes().await;
    assert!(
        notes
            .iter()
            .any(|n| n.contains("restarted in Aether") && n.contains(ORCH_2)),
        "{notes:?}"
    );
    assert!(harness.fake.received_named("restart").is_empty());
}

/// The reply to a trigger is lost, the orchestrator is restarted, and the
/// retry reaches the new agent: Aether refuses a key it saw aimed elsewhere,
/// so the retry's key must differ and the news must not be dropped.
#[tokio::test]
async fn a_retry_after_the_orchestrator_was_replaced_is_a_fresh_key_and_delivered_once() {
    let harness = Harness::new().await;
    let (agents, pump) = running_pump(&harness).await;
    let keyed: Arc<Mutex<HashMap<String, String>>> = Arc::default();
    let taken = Arc::new(AtomicUsize::new(0));
    let (seen, count) = (keyed.clone(), taken.clone());
    harness.fake.set_responder(
        "trigger",
        Arc::new(move |cmd| {
            let key = cmd["idempotency_key"].as_str().unwrap().to_owned();
            let agent = cmd["agent"].as_str().unwrap().to_owned();
            let mut seen = seen.lock().unwrap();
            let first = seen.is_empty();
            if seen.get(&key).is_some_and(|earlier| *earlier != agent) {
                return Scripted::refuse("invalid_argument", "idempotency key reused");
            }
            seen.insert(key, agent.clone());
            match (first, agent == ORCH_2) {
                (true, _) => Scripted::Hangup { notice: None },
                (false, true) => {
                    count.fetch_add(1, Ordering::SeqCst);
                    Scripted::ok()
                }
                (false, false) => Scripted::refuse("internal", "busy"),
            }
        }),
    );
    let delivery = tokio::spawn(triggers::deliver_loop(harness.ctx.clone()));
    triggers::push(&harness.ctx, item_finished("lost reply"))
        .await
        .unwrap();
    harness.fake.wait_for("trigger", 1, WAIT).await;
    agents.restart(ORCH, ORCH_2);
    harness
        .eventually("the new orchestrator has the news", || async {
            taken.load(Ordering::SeqCst) == 1 && held_news(&harness).await == 0
        })
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    delivery.abort();
    pump.abort();
    assert_eq!(taken.load(Ordering::SeqCst), 1, "delivered exactly once");
    let sent = harness.fake.received_named("trigger");
    let (first, last) = (&sent[0], sent.last().unwrap());
    assert_eq!(
        (first["agent"].as_str(), last["agent"].as_str()),
        (Some(ORCH), Some(ORCH_2))
    );
    assert_ne!(first["idempotency_key"], last["idempotency_key"]);
    assert_eq!(first["payload"], last["payload"]);
    let notes = harness.system_notes().await;
    assert!(
        !notes.iter().any(|n| n.contains("refused trigger")),
        "{notes:?}"
    );
}

/// Cancel the item that `stage` belongs to, as the operator would.
async fn cancel_item_of(harness: &Harness, stage: &StageRun) {
    let item = harness.ctx.store.lock().await.run(&stage.run).unwrap().item;
    let cancel = Request::CancelItem {
        item,
        reason: Some("no longer needed".into()),
    };
    handlers::handle(&harness.ctx, ClientKind::ArchonCli, cancel)
        .await
        .expect("cancel");
}

/// Tag the item of `stage` `notify`, so its outcome wakes the orchestrator.
async fn tag_notify(harness: &Harness, stage: &StageRun) {
    let mut store = harness.ctx.store.lock().await;
    let mut item = store.item(&store.run(&stage.run).unwrap().item).unwrap();
    item.tags.push(NOTIFY_TAG.into());
    store.update_item(&item).unwrap();
    assert!(store.item(&item.id).unwrap().wants_notice());
}

/// `trigger` refused while `ORCH` is failed, as Aether does, and counted
/// once it takes one.
fn triggers_reach_orch_when_live(agents: &Agents, harness: &Harness) -> Arc<AtomicUsize> {
    let taken = Arc::new(AtomicUsize::new(0));
    let (count, agents) = (taken.clone(), agents.clone());
    harness.fake.set_responder(
        "trigger",
        Arc::new(move |_| {
            if agents.get(ORCH).unwrap()["status"]["state"] == "failed" {
                return Scripted::refuse("invalid_argument", "the agent is failed");
            }
            count.fetch_add(1, Ordering::SeqCst);
            Scripted::ok()
        }),
    );
    taken
}

/// While the orchestrator is down an item's outcome still reaches the chat;
/// its news waits and reaches the orchestrator once revival recovers it.
#[tokio::test]
async fn outcomes_show_while_the_orchestrator_is_down_and_backoff_delivers_its_news() {
    // A cancellation is quiet news unless its item is tagged `notify`.
    let harness = Harness::new().await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    let still_failed = agents.clone();
    harness.fake.set_responder(
        "wake",
        Arc::new(move |_| Scripted::reply("agent", still_failed.set(ORCH, "failed"))),
    );
    let taken = triggers_reach_orch_when_live(&agents, &harness);
    let delivery = tokio::spawn(triggers::deliver_loop(harness.ctx.clone()));
    agents.set(ORCH, "failed");
    orch(
        &harness,
        json!({"type": "agent.failed", "error": "overloaded"}),
    )
    .await;
    let repo = tempfile::tempdir().unwrap();
    let stage = running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    tag_notify(&harness, &stage).await;
    cancel_item_of(&harness, &stage).await;
    harness
        .eventually("the outcome shows and its news is held", || async {
            let shown = !harness
                .notifications(NotificationKind::Outcome)
                .await
                .is_empty();
            let held = harness.ctx.supervisor.next_revival().is_some();
            shown && held && held_news(&harness).await == 1
        })
        .await;
    assert_eq!(taken.load(Ordering::SeqCst), 0);

    let recovering = agents.clone();
    harness.fake.set_responder(
        "wake",
        Arc::new(move |_| Scripted::reply("agent", recovering.set(ORCH, "ready"))),
    );
    harness.rewind_backoff(10.0).await;
    harness
        .eventually("the revived orchestrator gets the news", || async {
            taken.load(Ordering::SeqCst) == 1 && held_news(&harness).await == 0
        })
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    delivery.abort();
    pump.abort();
    assert_eq!(taken.load(Ordering::SeqCst), 1, "delivered exactly once");
    let delivered = harness.fake.received_named("trigger").pop().unwrap();
    assert_eq!(delivered["payload"]["events"].as_array().unwrap().len(), 1);
    assert!(harness.fake.received_named("restart").is_empty());
}

#[tokio::test]
async fn the_restart_event_alone_moves_the_pump_to_the_new_orchestrator() {
    let harness = Harness::new().await;
    let (agents, pump) = running_pump(&harness).await;
    agents.set(ORCH, "cancelled");
    agents.restart(ORCH, ORCH_2);
    harness.fake.set_default("cancel", Scripted::ok());
    let asked = harness.fake.received_named("get_agent").len();
    let restarted = json!({"type": "agent.restarted", "from": ORCH, "to": ORCH_2,
                           "transcript_tail": 0});
    orch(&harness, restarted).await;
    let asked: Vec<Value> = harness.fake.received_named("get_agent")[asked..].to_vec();
    assert_eq!(asked.len(), 1, "only the successor is looked up: {asked:?}");
    assert_eq!(asked[0]["id"], ORCH_2);
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH_2)
    );
    harness
        .eventually("the pump follows the new orchestrator", || async {
            let subscribes = harness.fake.received_named("subscribe");
            subscribes.iter().any(|s| s["query"]["agent"] == ORCH_2)
        })
        .await;
    // Owed by the adoption and made by itself, with nothing waiting for it.
    harness
        .eventually("the replaced agent's children are swept", || async {
            !harness.fake.received_named("cancel").is_empty()
        })
        .await;
    let swept = harness.fake.received_named("cancel");
    assert_eq!(swept.len(), 1, "{swept:?}");
    assert_eq!(swept[0]["agent"], ORCH);
    pump.abort();
}

/// archond starts with a live orchestrator and a sweep Aether refuses: the pump
/// attaches all the same, says once that it is owed, and makes it when asked.
#[tokio::test]
async fn a_sweep_aether_refuses_keeps_nothing_from_the_live_orchestrator() {
    let harness = Harness::new().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH_2).await;
    let owed = json!([{"agent": ORCH, "at": archon_core::now(), "owed": true}]);
    harness
        .set_kv("orchestrator_retired", &owed.to_string())
        .await;
    let agents = Agents::install(&harness);
    agents.set(ORCH, "cancelled");
    agents.restart(ORCH, ORCH_2);
    harness
        .fake
        .set_default("cancel", Scripted::refuse("internal", "store busy"));
    let pump = spawn_link(&harness, harness.fake.endpoint(), None);
    wait_for_streams(&harness, 1).await;
    harness
        .eventually("the orchestrator's stream is attached", || async {
            let subscribes = harness.fake.received_named("subscribe");
            subscribes.iter().any(|s| s["query"]["agent"] == ORCH_2)
        })
        .await;
    harness
        .eventually("the refused sweep is said", || async {
            let notes = harness.system_notes().await;
            notes.iter().any(|n| n.contains("store busy"))
        })
        .await;
    let serving = harness.ctx.supervisor.watch().borrow().clone();
    assert_eq!(serving, Some(link_common::agent_id(ORCH_2)));

    // The restart that owed the sweep is seen again: nothing to adopt, and
    // the sweep is tried at once instead of at its next pause.
    harness.fake.set_default("cancel", Scripted::ok());
    let (from, to) = (link_common::agent_id(ORCH), link_common::agent_id(ORCH_2));
    supervisor::adopt_restart(&harness.ctx, &from, &to)
        .await
        .unwrap();
    harness
        .eventually("the sweep is made", || async {
            let notes = harness.system_notes().await;
            notes.iter().any(|n| n.contains("Cancelled what"))
        })
        .await;
    pump.abort();
    let notes = harness.system_notes().await;
    let refused = notes.iter().filter(|n| n.contains("store busy")).count();
    assert_eq!(refused, 1, "said once, not at every try: {notes:?}");
    let record = harness.kv("orchestrator_retired").await.expect("kept");
    let record: Value = serde_json::from_str(&record).unwrap();
    assert_eq!(record[0]["agent"], ORCH);
    assert_eq!(record[0]["owed"], false, "{record}");
}

/// Aether's events outlive the generation they describe: what a replaced
/// orchestrator delegated to and spent is still Archon's when they arrive.
#[tokio::test]
async fn a_replaced_orchestrators_late_children_and_spend_are_still_archons() {
    let mut config = Config::default();
    deny_model(&mut config);
    let mut harness = Harness::with(config, None).await;
    let (agents, pump) = running_pump(&harness).await;
    agents.set(ORCH, "cancelled");
    agents.restart(ORCH, ORCH_2);
    harness.fake.set_default("cancel", Scripted::ok());
    let restarted = json!({"type": "agent.restarted", "from": ORCH, "to": ORCH_2,
                           "transcript_tail": 0});
    orch(&harness, restarted).await;
    harness
        .eventually(
            "the successor is adopted and the old agent swept",
            || async {
                let adopted = harness.kv(keys::ORCHESTRATOR_AGENT).await;
                adopted.as_deref() == Some(ORCH_2)
                    && !harness.fake.received_named("cancel").is_empty()
            },
        )
        .await;

    // Delegated by the generation since replaced, and only now reported.
    let fleet = keys::CURSOR_FLEET;
    push(&harness, created(CHILD, ORCH, DENIED), fleet).await;
    let allowed = ("claude-code", "claude-opus-5-5");
    push(&harness, created(CHILD_2, ORCH, allowed), fleet).await;
    push(&harness, usage_of(CHILD_2, 0.5), fleet).await;
    push(&harness, usage_of(ORCH, 0.25), fleet).await;
    push(&harness, stranger_usage(), fleet).await;
    pump.abort();

    let cancelled: Vec<Value> = harness.fake.received_named("cancel");
    let cancelled: Vec<&Value> = cancelled.iter().map(|c| &c["agent"]).collect();
    assert_eq!(cancelled, [ORCH, CHILD], "the sweep, then the policy");
    let violation = TriggerEvent::PolicyViolation {
        agent: CHILD.into(),
        model: format!("{}/{}", DENIED.0, DENIED.1),
        action: "cancelled".into(),
    };
    assert_eq!(harness.drain_triggers().await, vec![violation]);
    let owned = harness.kv(&format!("link_child_{CHILD_2}")).await;
    assert_eq!(owned.as_deref(), Some("null"), "an orchestrator's child");
    assert_eq!(
        spent_in_total(&harness).await,
        0.75,
        "the child's and its own"
    );
}

fn deny_model(config: &mut Config) {
    config.models.deny = vec![ModelRef::new(DENIED.0, DENIED.1)];
}

async fn book_orchestrator_spend(harness: &Harness) {
    let (agents, pump) = running_pump(harness).await;
    agents.set_effort(CHILD, "low");
    agents.set(GRANDCHILD, "running");
    let fleet = keys::CURSOR_FLEET;
    for (child, parent, cost) in [(CHILD, ORCH, 0.5), (GRANDCHILD, CHILD, 0.125)] {
        push(harness, created(child, parent, ALLOWED), fleet).await;
        push(harness, usage_of(child, cost), fleet).await;
    }
    orch(
        harness,
        json!({"type": "agent.usage_updated", "total": {"cost_usd": 0.25}}),
    )
    .await;
    pump.abort();
}

#[tokio::test]
async fn cost_reports_split_orchestrator_spend_from_its_helpers() {
    let harness = Harness::new().await;
    book_orchestrator_spend(&harness).await;
    assert!(
        harness
            .ctx
            .store
            .lock()
            .await
            .unlinked_spend()
            .unwrap()
            .is_empty()
    );
    let effort_rows = [
        (Some("low"), 0.5),
        (Some("(orchestrator)"), 0.25),
        (None, 0.125),
    ];
    for by in [CostGroup::Stage, CostGroup::Model, CostGroup::Effort] {
        let query = CostQuery {
            by,
            ..CostQuery::default()
        };
        let reply = handlers::handle(
            &harness.ctx,
            ClientKind::ArchonMcp,
            Request::CostReport(query),
        )
        .await
        .unwrap();
        let Reply::CostReport(report) = reply else {
            panic!("cost report: {reply:?}");
        };
        assert_eq!(report.total.counted_usd, 0.875);
        assert_eq!(
            report.split,
            Some(CostSplit {
                lead_usd: 0.25,
                delegated_usd: 0.625
            })
        );
        let rows: Vec<_> = report
            .rows
            .iter()
            .map(|row| (row.key.as_deref(), row.amounts.counted_usd))
            .collect();
        match by {
            CostGroup::Stage => {
                assert_eq!(rows, [(Some("(orchestrator)"), 0.875)]);
                assert_eq!(report.rows[0].split, report.split);
            }
            CostGroup::Model => assert_eq!(
                rows,
                [
                    (Some("claude-code/claude-opus-5-5"), 0.625),
                    (Some("(orchestrator)"), 0.25)
                ]
            ),
            CostGroup::Effort => assert_eq!(rows, effort_rows),
            _ => unreachable!("only stage, model and effort are tested"),
        }
    }
}

#[tokio::test]
async fn the_watchdog_cancels_an_off_policy_child_once_and_tracks_allowed_ones() {
    let mut config = Config::default();
    deny_model(&mut config);
    let mut harness = Harness::with(config, None).await;
    let (_agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    let fleet = keys::CURSOR_FLEET;
    push(&harness, created(CHILD, ORCH, DENIED), fleet).await;
    push(
        &harness,
        created(CHILD_2, ORCH, ("claude-code", "claude-opus-5-5")),
        fleet,
    )
    .await;
    push(&harness, created("agt_0999", "agt_0998", DENIED), fleet).await;
    hangup_and_replay(&harness, fleet).await;
    push(&harness, stranger_usage(), fleet).await;
    // What the cancelled child spent before the cancel still counts.
    let usage = json!({"type": "agent.usage_updated", "total": {"cost_usd": 0.75}});
    push(&harness, fake::event(Some(CHILD), None, usage), fleet).await;
    pump.abort();

    let cancels = harness.fake.received_named("cancel");
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0]["agent"], CHILD);
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "{blockers:?}");
    let refused = format!("Cancelled agent {CHILD}: model policy: model ");
    assert!(blockers[0].starts_with(&refused), "{blockers:?}");
    assert!(blockers[0].contains("not allowed"), "{blockers:?}");
    let violation = TriggerEvent::PolicyViolation {
        agent: CHILD.into(),
        model: format!("{}/{}", DENIED.0, DENIED.1),
        action: "cancelled".into(),
    };
    assert_eq!(harness.drain_triggers().await, vec![violation]);
    assert_eq!(
        harness
            .kv(&format!("link_child_{CHILD_2}"))
            .await
            .as_deref(),
        Some("null")
    );
    assert_eq!(
        harness.kv("link_child_agt_0999").await,
        None,
        "not Archon's agent"
    );
    let (_today, total) = harness
        .ctx
        .store
        .lock()
        .await
        .spend_totals(archon_core::now(), true)
        .unwrap();
    assert_eq!(total, 0.75, "only Archon's agents are counted");
}

#[tokio::test]
async fn the_watchdog_enforces_the_effort_cap_from_the_agent_config() {
    let mut config = Config::default();
    config.models.max_effort = Some(Effort::Medium);
    let harness = Harness::with(config, None).await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    agents.set_effort(CHILD, "high");
    agents.set_effort(CHILD_2, "low");
    let allowed = ("claude-code", "claude-opus-5-5");
    push(&harness, created(CHILD, ORCH, allowed), keys::CURSOR_FLEET).await;
    push(
        &harness,
        created(CHILD_2, ORCH, allowed),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    let cancels = harness.fake.received_named("cancel");
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0]["agent"], CHILD);
    assert!(cancels[0]["reason"].as_str().unwrap().contains("effort"));
}

#[tokio::test]
async fn a_stage_agents_children_follow_its_repositorys_narrower_policy() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let archon_dir = repo.path().join(".archon");
    std::fs::create_dir_all(&archon_dir).unwrap();
    let denied = format!("[models]\ndeny = [\"{}/{}\"]\n", DENIED.0, DENIED.1);
    std::fs::write(archon_dir.join("config.toml"), denied).unwrap();
    let stage = stage_with_task(&harness, repo.path()).await;
    let (_agents, pump) = running_pump_beside(&harness, &[STAGE]).await;
    harness.fake.set_default("cancel", Scripted::ok());
    push(&harness, created(CHILD, STAGE, DENIED), keys::CURSOR_FLEET).await;
    pump.abort();
    assert_eq!(harness.fake.received_named("cancel")[0]["agent"], CHILD);
    let feed = harness.feed().await;
    let blocker = feed.iter().find_map(|e| match e {
        FeedEntry::Notification(n) if n.kind == NotificationKind::Blocker => Some(n),
        _ => None,
    });
    let item = harness.ctx.store.lock().await.run(&stage.run).unwrap().item;
    assert_eq!(blocker.unwrap().item.as_ref(), Some(&item));
}

/// A helper whose scope names no directory may read every mirror, so a
/// model any registered repository refuses is refused to it.
#[tokio::test]
async fn the_orchestrators_helpers_follow_every_registered_repositorys_policy() {
    let mut harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let archon_dir = repo.path().join(".archon");
    std::fs::create_dir_all(&archon_dir).unwrap();
    let denied = format!("[models]\ndeny = [\"{}/{}\"]\n", DENIED.0, DENIED.1);
    std::fs::write(archon_dir.join("config.toml"), denied).unwrap();
    let global = harness.ctx.config.models.policy();
    assert!(global.permits_model(&ModelRef::new(DENIED.0, DENIED.1)));
    link_common::queued_item(&harness.ctx, repo.path()).await;
    let (_agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    push(&harness, created(CHILD, ORCH, DENIED), keys::CURSOR_FLEET).await;
    push(
        &harness,
        created(CHILD_2, ORCH, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();

    let cancels = harness.fake.received_named("cancel");
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0]["agent"], CHILD);
    let violation = TriggerEvent::PolicyViolation {
        agent: CHILD.into(),
        model: format!("{}/{}", DENIED.0, DENIED.1),
        action: "cancelled".into(),
    };
    assert_eq!(harness.drain_triggers().await, vec![violation]);
    let kept = harness.kv(&format!("link_child_{CHILD_2}")).await;
    assert_eq!(
        kept.as_deref(),
        Some("null"),
        "an allowed helper is tracked"
    );
}

/// A helper whose workspace or allowed path leads into a registered
/// repository, even through a link, is cancelled: it reads mirrors only.
#[tokio::test]
async fn a_helper_placed_in_a_repository_is_cancelled_wherever_the_path_leads_from() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("src")).unwrap();
    link_common::queued_item(&harness.ctx, repo.path()).await;
    let own = harness.ctx.paths.orchestrator_workspace.clone();
    std::fs::create_dir_all(own.join("notes")).unwrap();
    let link = own.join("alpha");
    std::os::unix::fs::symlink(repo.path(), &link).unwrap();
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    agents.set_scope(CHILD, json!({ "workspace_root": link }));
    let inside = repo.path().join("src");
    agents.set_scope(
        CHILD_2,
        json!({ "workspace_root": own, "allowed_paths": [inside] }),
    );
    agents.set_scope(GRANDCHILD, json!({ "workspace_root": own.join("notes") }));
    for helper in [CHILD, CHILD_2, GRANDCHILD] {
        push(&harness, created(helper, ORCH, ALLOWED), keys::CURSOR_FLEET).await;
    }
    pump.abort();

    let cancels = harness.fake.received_named("cancel");
    let cancelled: Vec<&str> = cancels.iter().filter_map(|c| c["agent"].as_str()).collect();
    assert_eq!(cancelled, [CHILD, CHILD_2], "{cancels:?}");
    for cancel in &cancels {
        let reason = cancel["reason"].as_str().unwrap();
        assert!(reason.contains("inside repository `alpha`"), "{reason}");
        assert!(
            reason.starts_with("archon policy: it was given "),
            "{reason}"
        );
    }
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 2, "{blockers:?}");
    let wording = format!("Cancelled agent {CHILD}: it was given ");
    assert!(blockers[0].starts_with(&wording), "{blockers:?}");
    assert!(
        blockers.iter().all(|text| !text.contains("model policy")),
        "its model was allowed: {blockers:?}"
    );
    let kept = harness.kv(&format!("link_unchecked_{GRANDCHILD}")).await;
    assert_eq!(
        kept, None,
        "a helper in the orchestrator's workspace passes"
    );
}

/// An item's agents are placed by Archon: the same paths are theirs.
#[tokio::test]
async fn a_stage_agents_child_may_work_in_its_items_repository() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    stage_with_task(&harness, repo.path()).await;
    let (agents, pump) = running_pump_beside(&harness, &[STAGE]).await;
    agents.set_scope(CHILD, json!({ "workspace_root": repo.path() }));
    push(&harness, created(CHILD, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    pump.abort();
    let cancels = harness.fake.received_named("cancel");
    assert!(cancels.is_empty(), "{cancels:?}");
    assert!(harness.kv(&format!("link_child_{CHILD}")).await.is_some());
}

/// A running stage for `STAGE`, with Aether reporting its task as active.
async fn stage_with_task(harness: &Harness, repo: &Path) -> StageRun {
    let stage = running_stage(&harness.ctx, repo, STAGE, STAGE_TASK).await;
    let task = fake::task(
        STAGE_TASK,
        Some(STAGE),
        "run_0001",
        json!({"state": "active"}),
    );
    harness
        .fake
        .set_default("get_task", Scripted::reply("task", task));
    stage
}

#[tokio::test]
async fn stage_questions_and_spend_are_attributed_to_the_item_and_survive_replay() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = stage_with_task(&harness, repo.path()).await;
    let (_agents, pump) = running_pump_beside(&harness, &[STAGE]).await;
    assert_eq!(
        harness.fake.received_named("get_task")[0]["id"],
        STAGE_TASK,
        "reconciled"
    );
    let fleet = keys::CURSOR_FLEET;
    let question = json!({"type": "question.asked", "question": "Which API version?"});
    push(
        &harness,
        fake::event(Some(STAGE), Some(STAGE_TASK), question),
        fleet,
    )
    .await;
    let usage = json!({"type": "agent.usage_updated",
                       "total": {"input_tokens": 1200, "output_tokens": 300, "cost_usd": 0.5}});
    push(&harness, fake::event(Some(STAGE), None, usage), fleet).await;
    hangup_and_replay(&harness, fleet).await;
    push(&harness, stranger_usage(), fleet).await;
    pump.abort();

    let item = harness.ctx.store.lock().await.run(&stage.run).unwrap().item;
    let questions: Vec<_> = harness
        .feed()
        .await
        .into_iter()
        .filter_map(|e| match e {
            FeedEntry::Question(q) => Some(q),
            _ => None,
        })
        .collect();
    assert_eq!(
        questions.len(),
        1,
        "a replay does not ask again: {questions:?}"
    );
    assert_eq!(questions[0].item.as_ref(), Some(&item));
    let spent = harness
        .ctx
        .store
        .lock()
        .await
        .spend_for_item(&item, true)
        .unwrap();
    assert!((spent - 0.5).abs() < 1e-9, "spent {spent}");
}

#[tokio::test]
async fn an_aether_restart_is_announced_and_the_link_comes_back() {
    let harness = Harness::new().await;
    let (_agents, pump) = running_pump(&harness).await;
    assert!(
        harness.system_notes().await.is_empty(),
        "a first connect is quiet"
    );
    harness.fake.set_instance_id("fake-instance-2");
    harness
        .fake
        .hangup(Some(("shutting_down", "aetherd restarting")));
    wait_for_streams(&harness, 2).await;
    pump.abort();
    let notes = harness.system_notes().await;
    assert!(
        notes.iter().any(|n| n.contains("Aether restarted")),
        "{notes:?}"
    );
    assert_eq!(
        harness.kv(keys::AETHER_INSTANCE).await.as_deref(),
        Some("fake-instance-2")
    );
}

#[tokio::test]
async fn an_undecodable_event_is_reported_without_spinning() {
    let harness = Harness::new().await;
    let (_agents, pump) = running_pump(&harness).await;
    let bad = json!({"type": "agent.failed", "error": 42});
    harness.fake.push_event(fake::event(Some(STAGE), None, bad));
    harness
        .eventually("the operator hears the fleet stream is stuck", || async {
            harness
                .system_notes()
                .await
                .iter()
                .any(|n| n.contains("fleet"))
        })
        .await;
    pump.abort();
    let resubscribes = harness.fake.received_named("subscribe").len();
    assert!(
        resubscribes <= 6,
        "backoff keeps retries few: {resubscribes}"
    );
}

#[tokio::test]
async fn a_settled_stage_reaches_the_executor_once_even_when_replayed() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = stage_with_task(&harness, repo.path()).await;
    let (_agents, pump) = running_pump_beside(&harness, &[STAGE]).await;
    let done = json!({"type": "task.completed",
                      "result": {"summary": "VERDICT: PASS", "artifacts": [], "structured": null}});
    push(
        &harness,
        fake::event(Some(STAGE), Some(STAGE_TASK), done),
        keys::CURSOR_FLEET,
    )
    .await;
    let settled = harness.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert!(settled.state.is_terminal(), "{:?}", settled.state);

    hangup_and_replay(&harness, keys::CURSOR_FLEET).await;
    push(&harness, stranger_usage(), keys::CURSOR_FLEET).await;
    pump.abort();
    let replayed = harness.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert_eq!(replayed, settled, "a replayed settle changes nothing");
}

#[tokio::test]
async fn reconcile_settles_a_stage_that_finished_while_disconnected() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    let status = json!({"state": "completed",
                        "result": {"summary": "done", "artifacts": [], "structured": null}});
    let task = fake::task(STAGE_TASK, Some(STAGE), "run_0001", status);
    harness
        .fake
        .set_default("get_task", Scripted::reply("task", task));
    let (_agents, pump) = running_pump(&harness).await;
    pump.abort();
    let settled = harness.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert!(settled.state.is_terminal(), "{:?}", settled.state);
}

#[tokio::test]
async fn reconcile_fails_a_stage_aether_no_longer_knows_as_infra() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    harness.fake.set_default(
        "get_task",
        Scripted::refuse("not_found", "no such task tsk_0201"),
    );
    let (_agents, pump) = running_pump(&harness).await;
    pump.abort();
    let settled = harness.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    let StageState::Failed { error } = &settled.state else {
        panic!("expected a failed stage: {:?}", settled.state);
    };
    assert!(error.contains("no longer knows"), "{error}");
    assert!(
        harness.system_notes().await.is_empty(),
        "settled, not reported as a failed check"
    );
}

#[tokio::test]
async fn a_stage_agent_that_dies_without_settling_fails_its_stage_as_infra() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = stage_with_task(&harness, repo.path()).await;
    let (agents, pump) = running_pump(&harness).await;
    agents.set(STAGE, "failed");
    let died = json!({"type": "agent.failed", "error": "engine crashed"});
    push(
        &harness,
        fake::event(Some(STAGE), None, died),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    let settled = harness.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert!(settled.state.is_terminal(), "{:?}", settled.state);
}

/// The Aether run of the pipeline run a spawning stage belongs to.
const SPAWN_RUN: &str = "run_0001";
/// How long a settle may wait for a spawning stage's reply (`SPAWN_GRACE`).
const SPAWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);
/// How often that wait looks again unasked (`SPAWN_RECHECK`).
const SPAWN_RECHECK: std::time::Duration = std::time::Duration::from_secs(1);

/// A settling event for `agent` in Aether run `run`.
fn settled_in(agent: &str, task: &str, run: &str) -> Value {
    let done = json!({"type": "task.completed",
                      "result": {"summary": "done", "artifacts": [], "structured": null}});
    let mut event = fake::event(Some(agent), Some(task), done);
    event["run"] = json!(run);
    event
}

/// Push a fleet event and return how long the pump took to handle it.
async fn handled_in(harness: &Harness, event: Value) -> std::time::Duration {
    let started = tokio::time::Instant::now();
    push(harness, event, keys::CURSOR_FLEET).await;
    started.elapsed()
}

/// While a stage is spawning, the settle of an agent in another Aether
/// run (another stage's child, the orchestrator's task, anyone's agent)
/// cannot be that stage's, so it does not hold up the fleet stream.
#[tokio::test]
async fn an_unknown_agent_in_another_run_does_not_wait_for_a_spawn() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = spawning_stage(&harness.ctx, repo.path(), SPAWN_RUN, Some("agt_0300")).await;
    let (_agents, pump) = running_pump(&harness).await;
    let elsewhere = settled_in("agt_0999", "tsk_0999", "run_0002");
    let took = handled_in(&harness, elsewhere).await;
    let died = json!({"type": "agent.failed", "error": "crashed"});
    let mut stranger_died = fake::event(Some("agt_0998"), None, died);
    stranger_died["run"] = json!("run_0003");
    let took_too = handled_in(&harness, stranger_died).await;
    pump.abort();
    assert!(took < SPAWN_GRACE / 2, "a settle waited {took:?}");
    assert!(took_too < SPAWN_GRACE / 2, "a death waited {took_too:?}");
    let still = harness.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert_eq!(still.state, StageState::Spawning);
}

/// A stage not yet bound to its node was never sent, so no event can
/// be its agent's, even one in its own Aether run.
#[tokio::test]
async fn an_unsent_spawn_holds_up_no_event() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    spawning_stage(&harness.ctx, repo.path(), SPAWN_RUN, None).await;
    let (_agents, pump) = running_pump(&harness).await;
    let took = handled_in(&harness, settled_in("agt_0999", "tsk_0999", SPAWN_RUN)).await;
    pump.abort();
    assert!(took < SPAWN_GRACE / 2, "waited {took:?}");
}

/// The stop of what a settled stage agent delegated waits for its turn to
/// end (§6.3), so the fleet stream asks Aether for that end.
#[tokio::test]
async fn the_fleet_stream_asks_for_an_agents_completed_turn() {
    let harness = Harness::new().await;
    let (_agents, pump) = running_pump(&harness).await;
    let subscribes = harness.fake.received_named("subscribe");
    pump.abort();
    let fleet: Vec<_> = subscribes
        .iter()
        .filter(|s| s["query"]["agent"].is_null())
        .collect();
    assert_eq!(fleet.len(), 1, "one fleet subscription: {subscribes:?}");
    let types = fleet[0]["query"]["types"].as_array().expect("its types");
    for ended in ["agent.completed", "agent.failed", "agent.cancelled"] {
        assert!(types.contains(&json!(ended)), "{ended} in {types:?}");
    }
}

/// A run node's own events, a retired node's `agent.cancelled` above
/// all, are recognised and skipped at once, even in the Aether run of a
/// stage that is spawning under it.
#[tokio::test]
async fn a_run_nodes_events_are_skipped_without_waiting() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let node = "agt_0300";
    let stage = spawning_stage(&harness.ctx, repo.path(), SPAWN_RUN, Some(node)).await;
    // The executor indexes every node agent it learns of, and keeps it.
    harness
        .set_kv(&format!("run_node_agent:{node}"), stage.run.as_str())
        .await;
    let (_agents, pump) = running_pump(&harness).await;
    let retired = json!({"type": "agent.cancelled", "reason": "pipeline run finished"});
    let mut cancelled = fake::event(Some(node), None, retired);
    cancelled["run"] = json!(SPAWN_RUN);
    let took = handled_in(&harness, cancelled).await;
    pump.abort();
    assert!(took < SPAWN_GRACE / 2, "a node event waited {took:?}");
    let still = harness.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert_eq!(still.state, StageState::Spawning, "a node is not its stage");
}

/// Record the spawn reply of `stage` as `spawn::issue` does, without the
/// signal that follows it.
async fn record_spawned(harness: &Harness, stage: &StageRun) {
    let mut store = harness.ctx.store.lock().await;
    let mut spawned = store.stage_run(&stage.id).unwrap();
    assert_eq!(spawned.state, StageState::Spawning, "not settled early");
    spawned.aether_agent = Some(link_common::agent_id(STAGE));
    spawned.aether_task = Some(AetherTaskId::parse(STAGE_TASK).unwrap());
    spawned.state = StageState::Running;
    store.upsert_stage_run(&spawned).unwrap();
}

async fn settled(harness: &Harness, stage: &StageRun) -> bool {
    let store = harness.ctx.store.lock().await;
    store.stage_run(&stage.id).unwrap().state.is_terminal()
}

/// The wait still covers the race it exists for: a settle in a spawning
/// stage's Aether run, arriving before its spawn reply is recorded, settles
/// the stage once the reply is. Nothing signals this record, so the wait
/// finds it at its next look.
#[tokio::test]
async fn a_settle_racing_its_spawn_reply_waits_for_it() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = spawning_stage(&harness.ctx, repo.path(), SPAWN_RUN, Some("agt_0300")).await;
    let (_agents, pump) = running_pump(&harness).await;
    harness
        .fake
        .push_event(settled_in(STAGE, STAGE_TASK, SPAWN_RUN));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    record_spawned(&harness, &stage).await;
    harness
        .eventually("the racing settle reached its stage", || {
            settled(&harness, &stage)
        })
        .await;
    pump.abort();
}

/// A recorded spawn ends the wait itself: the settle reaches its stage long
/// before the wait would have looked again.
#[tokio::test]
async fn a_recorded_spawn_ends_the_wait_for_it_at_once() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = spawning_stage(&harness.ctx, repo.path(), SPAWN_RUN, Some("agt_0300")).await;
    let (_agents, pump) = running_pump(&harness).await;
    harness
        .fake
        .push_event(settled_in(STAGE, STAGE_TASK, SPAWN_RUN));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!settled(&harness, &stage).await, "the settle is waiting");
    record_spawned(&harness, &stage).await;
    let recorded = tokio::time::Instant::now();
    harness.ctx.spawn_recorded.notify_waiters();
    harness
        .eventually("the waiting settle reached its stage", || {
            settled(&harness, &stage)
        })
        .await;
    let took = recorded.elapsed();
    pump.abort();
    assert!(took < SPAWN_RECHECK / 2, "the settle waited {took:?}");
}

const GRANDCHILD: &str = "agt_0103";
const GREAT_GRANDCHILD: &str = "agt_0104";
const ALLOWED: (&str, &str) = ("claude-code", "claude-opus-5-5");

fn usage_of(agent: &str, cost_usd: f64) -> Value {
    let usage = json!({"type": "agent.usage_updated", "total": {"cost_usd": cost_usd}});
    fake::event(Some(agent), None, usage)
}

async fn spent_in_total(harness: &Harness) -> f64 {
    let store = harness.ctx.store.lock().await;
    store.spend_totals(archon_core::now(), true).unwrap().1
}

/// Whether the dispatcher was asked for a pass since the last look.
async fn dispatcher_woken(harness: &Harness) -> bool {
    let woken = harness.ctx.dispatch.notified();
    tokio::time::timeout(Duration::ZERO, woken).await.is_ok()
}

/// A usage update costs a dispatch pass only when a total or daily budget is
/// set, and then the pass holding work at the budget follows at once.
#[tokio::test]
async fn usage_wakes_the_dispatcher_only_while_a_global_budget_is_set() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    stage_with_task(&harness, repo.path()).await;
    let (_agents, pump) = running_pump_beside(&harness, &[STAGE]).await;
    assert!(
        dispatcher_woken(&harness).await,
        "connecting asks for a pass"
    );

    push(&harness, usage_of(STAGE, 0.25), keys::CURSOR_FLEET).await;
    assert!((spent_in_total(&harness).await - 0.25).abs() < 1e-9);
    assert!(
        !dispatcher_woken(&harness).await,
        "no budget this spend could reach"
    );

    let budgeted = archon_core::settings::OperatorSettings {
        budget_usd_daily: Some(10.0),
        ..Default::default()
    };
    archon_daemon::settings::write(&harness.ctx, None, budgeted)
        .await
        .unwrap();
    push(&harness, usage_of(STAGE, 0.5), keys::CURSOR_FLEET).await;
    pump.abort();
    assert!((spent_in_total(&harness).await - 0.5).abs() < 1e-9);
    assert!(
        dispatcher_woken(&harness).await,
        "the daily budget is checked"
    );
}

/// A stage agent under `node` with three generations beneath it, the
/// grandchild on a refused model, and spend reported by each of the four.
async fn push_three_generations_with_usage(harness: &Harness, node: &str) {
    let fleet = keys::CURSOR_FLEET;
    push(harness, created(STAGE, node, ALLOWED), fleet).await;
    push(harness, created(CHILD, STAGE, ALLOWED), fleet).await;
    push(harness, created(GRANDCHILD, CHILD, DENIED), fleet).await;
    let deepest = created(GREAT_GRANDCHILD, GRANDCHILD, ALLOWED);
    push(harness, deepest, fleet).await;
    for (agent, cost) in [
        (STAGE, 0.25),
        (CHILD, 0.5),
        (GRANDCHILD, 1.0),
        (GREAT_GRANDCHILD, 2.0),
    ] {
        push(harness, usage_of(agent, cost), fleet).await;
    }
}

/// A stage agent that delegates before its spawn reply is recorded,
/// and its children's children, are all policed and billed to the item;
/// a child a third delegation down is cancelled for its depth.
#[tokio::test]
async fn children_delegated_before_their_stage_is_recorded_are_policed_at_every_depth() {
    let mut config = Config::default();
    deny_model(&mut config);
    let harness = Harness::with(config, None).await;
    let repo = tempfile::tempdir().unwrap();
    let node = "agt_0300";
    let stage = spawning_stage(&harness.ctx, repo.path(), SPAWN_RUN, Some(node)).await;
    harness
        .set_kv(&format!("run_node_agent:{node}"), stage.run.as_str())
        .await;
    let item = harness.ctx.store.lock().await.run(&stage.run).unwrap().item;
    let (_agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    push_three_generations_with_usage(&harness, node).await;
    pump.abort();

    let cancels = harness.fake.received_named("cancel");
    let cancelled: Vec<&str> = cancels.iter().filter_map(|c| c["agent"].as_str()).collect();
    assert_eq!(cancelled, [GRANDCHILD, GREAT_GRANDCHILD], "{cancels:?}");
    let model = cancels[0]["reason"].as_str().unwrap();
    assert!(model.contains("is not allowed"), "{model}");
    let depth = cancels[1]["reason"].as_str().unwrap();
    assert!(
        depth.contains(
            "3 delegations below its stage agent; `[limits] max_delegation_depth` allows 2"
        ),
        "{depth}"
    );
    let owned = Some(format!("\"{item}\""));
    assert_eq!(harness.kv(&format!("link_child_{CHILD}")).await, owned);
    assert_eq!(
        harness.kv(&format!("link_child_{GREAT_GRANDCHILD}")).await,
        owned
    );
    assert_eq!(
        harness.kv(&format!("link_child_{STAGE}")).await,
        None,
        "a stage agent is not a watched child, so its settle still waits for its spawn"
    );
    assert_pre_reply_spend(&harness, stage, &item).await;
}

async fn assert_pre_reply_spend(harness: &Harness, stage: StageRun, item: &QueueItemId) {
    let mut store = harness.ctx.store.lock().await;
    let still = store.stage_run(&stage.id).unwrap();
    assert_eq!(still.state, StageState::Spawning);
    assert_eq!(store.spend_for_item(item, true).unwrap(), 3.75);
    assert_eq!(store.spend_for_run(&stage.run, true).unwrap(), 3.75);
    assert_eq!(
        store
            .agent_run(&archon_core::aether_ids::AetherAgentId::parse(GREAT_GRANDCHILD).unwrap())
            .unwrap(),
        Some(stage.run.clone())
    );

    let mut acknowledged = stage;
    acknowledged.aether_agent = Some(archon_core::aether_ids::AetherAgentId::parse(STAGE).unwrap());
    acknowledged.state = StageState::Completed;
    let now = archon_core::now();
    acknowledged.finished_at = Some(now);
    store.upsert_stage_run(&acknowledged).unwrap();
    let day = now.with_timezone(&chrono::Local).date_naive();
    let range = archon_core::cost::DayRange {
        since: day,
        until: day,
    };
    let evidence = store
        .model_evidence(&Default::default(), &range, true, |_, _| Ok(false))
        .unwrap();
    assert_eq!(evidence.rows[0].median_cost_usd, Some(3.75));
    assert!(store.unlinked_spend().unwrap().is_empty());
}

/// A child already gone when its effort is read is still Archon's, and
/// its model is still checked.
#[tokio::test]
async fn a_child_gone_before_its_effort_is_read_is_owned_and_checked_by_model() {
    let mut config = Config::default();
    deny_model(&mut config);
    config.models.max_effort = Some(Effort::Medium);
    let harness = Harness::with(config, None).await;
    let (_agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    let fleet = keys::CURSOR_FLEET;
    push(&harness, created(CHILD, ORCH, ALLOWED), fleet).await;
    push(&harness, created(CHILD_2, ORCH, DENIED), fleet).await;
    push(&harness, usage_of(CHILD, 0.5), fleet).await;
    pump.abort();

    let cancels = harness.fake.received_named("cancel");
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0]["agent"], CHILD_2);
    assert_eq!(
        harness.kv(&format!("link_child_{CHILD}")).await.as_deref(),
        Some("null")
    );
    assert_eq!(harness.kv(&format!("link_unchecked_{CHILD}")).await, None);
    assert_eq!(spent_in_total(&harness).await, 0.5);
    let notes = harness.system_notes().await;
    assert!(notes.is_empty(), "handled, not skipped: {notes:?}");
}

/// An effort Archon cannot compare with the cap fails the cap.
#[tokio::test]
async fn an_unrecognised_effort_under_a_cap_is_refused() {
    let mut config = Config::default();
    config.models.max_effort = Some(Effort::Medium);
    let harness = Harness::with(config, None).await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    agents.set_effort(CHILD, "ludicrous");
    push(&harness, created(CHILD, ORCH, ALLOWED), keys::CURSOR_FLEET).await;
    pump.abort();
    let cancels = harness.fake.received_named("cancel");
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    let reason = cancels[0]["reason"].as_str().unwrap();
    assert!(reason.contains("ludicrous"), "{reason}");
}

/// A check cut short by a lost connection is retried from the same
/// event: owning the child first does not make the retry skip its check.
#[tokio::test]
async fn a_check_cut_short_by_a_lost_connection_is_retried() {
    let mut config = Config::default();
    config.models.max_effort = Some(Effort::Medium);
    let harness = Harness::with(config, None).await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    agents.set_effort(CHILD, "high");
    let hung_up = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let table = agents.clone();
    harness.fake.set_responder(
        "get_agent",
        Arc::new(move |cmd| {
            let id = cmd["id"].as_str().unwrap_or_default();
            if id == CHILD && !hung_up.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Scripted::Hangup { notice: None };
            }
            match table.get(id) {
                Some(agent) => Scripted::reply("agent", agent),
                None => Scripted::refuse("not_found", "no such agent"),
            }
        }),
    );
    push(&harness, created(CHILD, ORCH, ALLOWED), keys::CURSOR_FLEET).await;
    pump.abort();
    assert!(harness.fake.connections_accepted() >= 2, "the link dropped");
    let cancels = harness.fake.received_named("cancel");
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0]["agent"], CHILD);
    assert_eq!(harness.kv(&format!("link_unchecked_{CHILD}")).await, None);
}

/// An aetherd that is not running is asked for every second, not at a growing
/// interval: one that Archon restarts is found before a command shows the gap.
#[tokio::test]
async fn an_aetherd_that_starts_late_is_found_within_a_second_or_so() {
    use archon_aether::client::Endpoint;
    let harness = Harness::new().await;
    let socket = harness.dir.path().join("late.sock");
    let pump = spawn_link(&harness, Endpoint::Unix(socket.clone()), None);
    // A doubling interval would have its attempts 1, 3, 7 and 15 s in.
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert!(!pump.is_finished(), "an absent aetherd is not fatal");
    assert!(!harness.ctx.aether.is_connected());

    let late = fake::FakeAether::start(&socket).await.unwrap();
    let found = tokio::time::Instant::now() + Duration::from_secs(3);
    while late.connections_accepted() == 0 {
        assert!(tokio::time::Instant::now() < found, "not found in 3 s");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    pump.abort();
}

const HELPER_5: &str = "agt_0105";

/// Repositories `alpha` (refusing [`DENIED`]) and `beta`, mirrored in the
/// orchestrator's workspace; returns where they are and that workspace.
async fn two_mirrored_repos(harness: &Harness) -> (tempfile::TempDir, PathBuf) {
    let repos = tempfile::tempdir().unwrap();
    let (alpha, beta) = (repos.path().join("alpha"), repos.path().join("beta"));
    std::fs::create_dir_all(alpha.join(".archon")).unwrap();
    std::fs::create_dir_all(&beta).unwrap();
    let denied = format!("[models]\ndeny = [\"{}/{}\"]\n", DENIED.0, DENIED.1);
    std::fs::write(alpha.join(".archon/config.toml"), denied).unwrap();
    link_common::queued_item(&harness.ctx, &alpha).await;
    let second = Repo {
        id: RepoId::new(),
        name: "beta".into(),
        path: beta,
        ship: ShipMode::Local,
        base_branch: None,
        default_pipeline: None,
        autonomy_max: Default::default(),
        grant_merge: false,
        merge_waive_checks: Vec::new(),
        attribution: Default::default(),
        gh_user: None,
        tiers: Default::default(),
        confirmed_fast_check: None,
        confirmed_full_check: None,
        confirmed_release_check: None,
        added_at: archon_core::now(),
    };
    harness.ctx.store.lock().await.insert_repo(&second).unwrap();
    let own = harness.ctx.paths.orchestrator_workspace.clone();
    let mirrors = mirror::mirrors_root(&own);
    std::fs::create_dir_all(mirrors.join("alpha/.git/worktrees/w1")).unwrap();
    std::fs::create_dir_all(mirrors.join("alpha/src")).unwrap();
    std::fs::create_dir_all(mirrors.join("beta")).unwrap();
    std::fs::create_dir_all(own.join(mirror::SCRATCH_DIR)).unwrap();
    (repos, own)
}

/// The agents cancelled so far, each with the reason Aether was given.
fn cancelled(harness: &Harness) -> Vec<(String, String)> {
    let text = |cancel: &Value, field: &str| cancel[field].as_str().unwrap().to_owned();
    let cancels = harness.fake.received_named("cancel");
    cancels
        .iter()
        .map(|cancel| (text(cancel, "agent"), text(cancel, "reason")))
        .collect()
}

/// A helper answers only to the repositories whose mirrors it reads: `alpha`
/// refusing a model does not refuse it in `beta`'s mirror or in scratch.
#[tokio::test]
async fn a_helper_follows_the_policy_of_the_mirrors_its_scope_reads() {
    let harness = Harness::new().await;
    let (_repos, own) = two_mirrored_repos(&harness).await;
    let mirrors = mirror::mirrors_root(&own);
    let scratch = own.join(mirror::SCRATCH_DIR);
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    agents.set_scope(CHILD, json!({ "workspace_root": mirrors.join("beta") }));
    agents.set_scope(
        CHILD_2,
        json!({ "workspace_root": mirrors.join("alpha/src") }),
    );
    agents.set_scope(GRANDCHILD, json!({ "workspace_root": scratch }));
    agents.set_scope(
        GREAT_GRANDCHILD,
        json!({ "workspace_root": scratch, "allowed_paths": [mirrors.join("alpha")] }),
    );
    agents.set_scope(HELPER_5, json!({ "workspace_root": own }));
    for helper in [CHILD, CHILD_2, GRANDCHILD, GREAT_GRANDCHILD, HELPER_5] {
        push(&harness, created(helper, ORCH, DENIED), keys::CURSOR_FLEET).await;
    }
    pump.abort();

    let cancels = cancelled(&harness);
    let agents: Vec<&str> = cancels.iter().map(|(agent, _)| agent.as_str()).collect();
    assert_eq!(agents, [CHILD_2, GREAT_GRANDCHILD, HELPER_5], "{cancels:?}");
    for (_, reason) in &cancels[..2] {
        assert!(reason.contains("is not allowed"), "{reason}");
        assert!(reason.contains("here the mirror of `alpha`;"), "{reason}");
    }
    let whole = &cancels[2].1;
    assert!(whole.contains("here every repository's mirror;"), "{whole}");
    for kept in [CHILD, GRANDCHILD] {
        let tracked = harness.kv(&format!("link_child_{kept}")).await;
        assert_eq!(
            tracked.as_deref(),
            Some("null"),
            "{kept} is a tracked helper"
        );
        assert_eq!(harness.kv(&format!("link_unchecked_{kept}")).await, None);
    }
}

/// Aether gives an isolated child a git worktree of the mirror, outside the
/// orchestrator's workspace: it still answers to that mirror's repository.
#[tokio::test]
async fn an_isolated_child_of_a_mirror_answers_to_that_mirrors_repository() {
    let harness = Harness::new().await;
    let (repos, own) = two_mirrored_repos(&harness).await;
    let isolated = repos.path().join("aether/delegated/workspace");
    std::fs::create_dir_all(&isolated).unwrap();
    let git_dir = mirror::mirrors_root(&own).join("alpha/.git/worktrees/w1");
    std::fs::write(
        isolated.join(".git"),
        format!("gitdir: {}\n", git_dir.display()),
    )
    .unwrap();
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    for helper in [CHILD, CHILD_2] {
        agents.set_scope(helper, json!({ "workspace_root": isolated }));
    }
    push(&harness, created(CHILD, ORCH, DENIED), keys::CURSOR_FLEET).await;
    push(
        &harness,
        created(CHILD_2, ORCH, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();

    let cancels = cancelled(&harness);
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0].0, CHILD);
    assert!(
        cancels[0].1.contains("here the mirror of `alpha`;"),
        "{}",
        cancels[0].1
    );
    let tracked = harness.kv(&format!("link_child_{CHILD_2}")).await;
    assert_eq!(
        tracked.as_deref(),
        Some("null"),
        "an allowed model works there"
    );
}

/// A code question needs no item: a helper reads the mirror, never the checkout
/// or the items' worktrees, also through a link the repository tracks.
#[tokio::test]
async fn a_helper_reads_a_mirror_and_is_kept_out_of_the_checkout_and_worktrees() {
    let harness = Harness::new().await;
    let (repos, own) = two_mirrored_repos(&harness).await;
    let checkout = repos.path().join("alpha");
    let mirror_dir = mirror::mirrors_root(&own).join("alpha");
    std::os::unix::fs::symlink(&checkout, mirror_dir.join("vendored")).unwrap();
    let worktree = harness.ctx.paths.worktrees.join("item-1");
    std::fs::create_dir_all(&worktree).unwrap();
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    agents.set_scope(CHILD, json!({ "workspace_root": mirror_dir.join("src") }));
    agents.set_scope(CHILD_2, json!({ "workspace_root": checkout }));
    agents.set_scope(GRANDCHILD, json!({ "workspace_root": worktree }));
    agents.set_scope(
        GREAT_GRANDCHILD,
        json!({ "workspace_root": mirror_dir.join("vendored") }),
    );
    for helper in [CHILD, CHILD_2, GRANDCHILD, GREAT_GRANDCHILD] {
        push(&harness, created(helper, ORCH, ALLOWED), keys::CURSOR_FLEET).await;
    }
    pump.abort();

    let cancels = cancelled(&harness);
    let agents: Vec<&str> = cancels.iter().map(|(agent, _)| agent.as_str()).collect();
    assert_eq!(
        agents,
        [CHILD_2, GRANDCHILD, GREAT_GRANDCHILD],
        "{cancels:?}"
    );
    assert!(
        cancels[0].1.contains("inside repository `alpha`"),
        "{}",
        cancels[0].1
    );
    assert!(
        cancels[1].1.contains("inside the items' worktrees"),
        "{}",
        cancels[1].1
    );
    assert!(
        cancels[2].1.contains("inside repository `alpha`"),
        "{}",
        cancels[2].1
    );
    for (_, reason) in &cancels {
        assert!(reason.ends_with("in its mirror under `repos/`"), "{reason}");
    }
    let tracked = harness.kv(&format!("link_child_{CHILD}")).await;
    assert_eq!(
        tracked.as_deref(),
        Some("null"),
        "the mirror is the helper's to read"
    );
    assert_eq!(harness.kv(&format!("link_unchecked_{CHILD}")).await, None);
}

/// The orchestrator's helper may delegate once more; a third level is
/// cancelled, like under a stage agent.
#[tokio::test]
async fn the_orchestrators_helpers_delegate_one_level_deeper_and_no_further() {
    let harness = Harness::new().await;
    let (_agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    let fleet = keys::CURSOR_FLEET;
    push(&harness, created(CHILD, ORCH, ALLOWED), fleet).await;
    push(&harness, created(GRANDCHILD, CHILD, ALLOWED), fleet).await;
    push(
        &harness,
        created(GREAT_GRANDCHILD, GRANDCHILD, ALLOWED),
        fleet,
    )
    .await;
    pump.abort();

    let cancels = cancelled(&harness);
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0].0, GREAT_GRANDCHILD);
    let reason = &cancels[0].1;
    assert!(
        reason.contains(
            "3 delegations below the orchestrator; `[limits] max_delegation_depth` allows 2"
        ),
        "{reason}"
    );
    for kept in [CHILD, GRANDCHILD] {
        let tracked = harness.kv(&format!("link_child_{kept}")).await;
        assert_eq!(
            tracked.as_deref(),
            Some("null"),
            "{kept} is a tracked helper"
        );
    }
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "{blockers:?}");
    assert!(blockers[0].contains("3 delegations below the orchestrator"));
}

/// `[limits] max_delegation_depth` moves where a helper's descendants are
/// cancelled: at 1, already the helper's own child.
#[tokio::test]
async fn the_configured_delegation_depth_decides_how_deep_helpers_go() {
    let mut config = Config::default();
    config.limits.max_delegation_depth = 1;
    let harness = Harness::with(config, None).await;
    let (_agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    let fleet = keys::CURSOR_FLEET;
    push(&harness, created(CHILD, ORCH, ALLOWED), fleet).await;
    push(&harness, created(GRANDCHILD, CHILD, ALLOWED), fleet).await;
    pump.abort();

    let cancels = cancelled(&harness);
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0].0, GRANDCHILD);
    assert!(
        cancels[0].1.contains(
            "2 delegations below the orchestrator; `[limits] max_delegation_depth` allows 1"
        ),
        "{}",
        cancels[0].1
    );
    let tracked = harness.kv(&format!("link_child_{CHILD}")).await;
    assert_eq!(tracked.as_deref(), Some("null"), "the helper itself runs");
}

/// Aether folded the orchestrator's context: what it was told of the
/// directives may be gone, so they are stated again in a trigger of their own.
#[tokio::test]
async fn a_compacted_orchestrator_is_told_its_directives_again() {
    let mut harness = Harness::new().await;
    let (_agents, pump) = running_pump(&harness).await;
    let compacted = json!({"type": "compaction.completed", "checkpoint": "chk_1",
                           "version": 1, "from_seq": 1, "to_seq": 40});
    orch(&harness, compacted.clone()).await;
    assert!(
        harness.drain_triggers().await.is_empty(),
        "no directive is in force: nothing to restate"
    );

    let directive = Directive::new(
        "no yolo today",
        DirectiveSource::Operator,
        None,
        archon_core::now(),
    );
    let mut store = harness.ctx.store.lock().await;
    store.insert_directive(&directive.unwrap()).unwrap();
    drop(store);
    orch(&harness, compacted).await;
    pump.abort();
    let restated = TriggerEvent::DirectivesRestated {
        reason: "your context was compacted".into(),
    };
    assert_eq!(harness.drain_triggers().await, vec![restated]);
}

/// Claude Code folded the orchestrator's context itself: the directives are
/// stated again with its next wake, which the fold must not start.
#[tokio::test]
async fn a_natively_compacted_orchestrator_hears_its_directives_with_its_next_wake() {
    let mut harness = Harness::new().await;
    let (_agents, pump) = running_pump(&harness).await;
    let directive = Directive::new(
        "no yolo today",
        DirectiveSource::Operator,
        None,
        archon_core::now(),
    );
    let mut store = harness.ctx.store.lock().await;
    store.insert_directive(&directive.unwrap()).unwrap();
    drop(store);
    orch(&harness, json!({"type": "compaction.native"})).await;
    pump.abort();
    assert!(
        !triggers::due(&harness.ctx).await.unwrap(),
        "the fold wakes nobody"
    );
    triggers::restate_directives(&harness.ctx, "a new orchestrator generation started")
        .await
        .unwrap();
    assert!(
        triggers::due(&harness.ctx).await.unwrap(),
        "a successor hears them at once"
    );
    let restated = TriggerEvent::DirectivesRestated {
        reason: "your context was compacted".into(),
    };
    assert_eq!(harness.drain_triggers().await, vec![restated]);
}

/// A 1.6.3 lead's rule with its plan-named reviewers held to a floor.
const FLOORED_1_6_3: &str = "- Delegate every reviewer with role `reviewer`, each on one of \
     these models, taken in turn: claude-code/claude-opus-5-5 at effort medium up to high. \
     Each effort is a floor, never a ceiling: Archon cancels a child labelled `reviewer` on \
     any other model, or below its model's effort, as it spawns.\n";
/// A 1.6.3 lead's rule under `effort_sizing`: the effort is a default.
const SIZED_1_6_3: &str = "- Delegate every reviewer with role `reviewer`, each on one of \
     these models, taken in turn: claude-code/claude-opus-5-5 at effort medium. That effort \
     is the default, for a diff the rubric leaves open; otherwise the rubric decides: `low` \
     for a trivial diff, `medium` for a small or low-risk diff, `high` for a risky diff or \
     shared code; never above high, the model policy's cap. This replaces any effort floor \
     the stage prompt names. Off the default, lower or higher, state the reason in one line \
     in your result. Archon cancels a child labelled `reviewer` on any other model as it \
     spawns.\n";

/// The plan's named reviewers checked for a lead whose stored spawn is
/// `issued` (instructions, recorded mode), with `effort_sizing` now: the
/// reasons the watchdog gave for each reviewer it cancelled, in spawn order.
async fn reviewer_cancels(
    effort_sizing: bool,
    issued: Option<(&str, Option<&str>)>,
) -> Vec<(String, String)> {
    let (harness, stage, _repo) = reviewed_stage(effort_sizing, ALLOWED).await;
    if let Some((instructions, mode)) = issued {
        link_common::issued_spawn(&harness.ctx, &stage, instructions, mode).await;
    }
    reviewers_cancelled(&harness).await
}

/// A running lead whose item plans its reviewers on `planned` at medium,
/// under a policy capping efforts at high, with `effort_sizing` now.
async fn reviewed_stage(
    effort_sizing: bool,
    planned: (&str, &str),
) -> (Harness, StageRun, tempfile::TempDir) {
    use archon_core::model::ModelChoice;
    let mut config = Config::default();
    config.models.max_effort = Some(Effort::High);
    config.models.effort_sizing = Some(effort_sizing);
    let harness = Harness::with(config, None).await;
    let repo = tempfile::tempdir().unwrap();
    let stage = running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    {
        let mut store = harness.ctx.store.lock().await;
        let run = store.run(&stage.run).unwrap();
        let mut item = store.item(&run.item).unwrap();
        item.model_plan.legacy_mut().0.insert(
            "implement.review".into(),
            vec![ModelChoice {
                model: ModelRef::new(planned.0, planned.1),
                effort: Effort::Medium,
                tier: None,
            }],
        );
        store.update_item(&item).unwrap();
    }
    unreviewed_driver(&harness, &stage).await;
    answer_reviewer_tasks(&harness);
    (harness, stage, repo)
}

/// Aether's answer for the task `reviewing` gives a reviewer: open and that reviewer's. The
/// stage agent's own task stays unscripted.
fn answer_reviewer_tasks(harness: &Harness) {
    harness.fake.set_responder(
        "get_task",
        Arc::new(|cmd| {
            let id = cmd["id"].as_str().unwrap_or_default();
            if id == STAGE_TASK {
                return Scripted::refuse("internal", "no reply scripted for get_task");
            }
            let owner = id.replace("tsk_", "agt_");
            let task = fake::task(id, Some(&owner), fake::FAKE_RUN, json!({"state": "active"}));
            Scripted::reply("task", task)
        }),
    );
}

/// Loads a pipeline whose `stage` owes no review and refuses none: an over-cap reviewer's
/// clamp holds it to its stage, so that stage's pipeline must be known.
async fn unreviewed_driver(harness: &Harness, stage: &StageRun) {
    let mut spec = archon_pipeline::Catalog::builtin()
        .get("direct")
        .unwrap()
        .clone();
    let at = spec
        .file
        .stages
        .iter_mut()
        .find(|at| at.id == stage.stage_id)
        .expect("direct runs the test stage");
    at.reviewers = None;
    install_stage_driver(harness, stage, spec).await;
}

/// Five reviewers of the lead spawned: the reasons the watchdog gave for
/// each it cancelled, in spawn order.
async fn reviewers_cancelled(harness: &Harness) -> Vec<(String, String)> {
    let (agents, pump) = running_pump(harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    for (id, model, effort) in [
        (CHILD, ALLOWED, "medium"),
        (CHILD_2, ALLOWED, "high"),
        ("agt_0103", DENIED, "medium"),
        ("agt_0104", ALLOWED, "low"),
        ("agt_0105", ALLOWED, "xhigh"),
    ] {
        let mut agent = agents.set(id, "running");
        agent["role"] = json!("reviewer");
        reviewing(&agents, &mut agent);
        agent["config"] = json!({"effort": effort});
        agents.0.lock().unwrap().insert(id.to_owned(), agent);
        push(harness, created(id, STAGE, model), keys::CURSOR_FLEET).await;
    }
    pump.abort();
    let cancels = harness.fake.received_named("cancel");
    assert!(cancels.len() <= 5, "at most every reviewer is cancelled");
    let cancels: Vec<(String, String)> = cancels
        .iter()
        .map(|c| {
            let agent = c["agent"].as_str().unwrap().to_owned();
            (agent, c["reason"].as_str().unwrap().to_owned())
        })
        .collect();
    let updates = harness.fake.received_named("update_agent");
    // A lead whose issuing spawn is gone cannot hold a clamped reviewer: its over-cap turn is
    // stopped, then it is cancelled, as on base, never resumed.
    if let Some((_, why)) = cancels.iter().find(|(agent, _)| agent == "agt_0105") {
        assert!(why.contains("could not be checked"), "{why}");
        assert!(updates.iter().all(|u| u["id"] == "agt_0105"), "{updates:?}");
        assert!(harness.fake.received_named("trigger").is_empty());
        return cancels;
    }
    assert_eq!(
        updates.len(),
        1,
        "over-cap agt_0105 is clamped: {updates:?}"
    );
    assert_eq!(updates[0]["id"], "agt_0105");
    assert_eq!(updates[0]["patch"]["effort"], "high");
    let interrupts = harness.fake.received_named("interrupt");
    assert_eq!(interrupts.len(), 1, "{interrupts:?}");
    assert_eq!(interrupts[0]["agent"], "agt_0105");
    let triggers = harness.fake.received_named("trigger");
    assert_eq!(triggers.len(), 1, "{triggers:?}");
    assert_eq!(triggers[0]["agent"], "agt_0105");
    cancels
}

fn agents_of(cancels: Vec<(String, String)>) -> Vec<String> {
    cancels.into_iter().map(|(agent, _)| agent).collect()
}

/// A resumed lead holds the contract of the spawn that created its agent,
/// though 1.6.3 recorded no rule and the resuming spawn's words tell another.
#[tokio::test]
async fn a_resumed_1_6_3_lead_is_held_to_the_contract_it_was_created_with() {
    let floored = ["agt_0103", "agt_0104"];
    let sized = ["agt_0103"];
    for (created_with, resumed_with, expected) in [
        (FLOORED_1_6_3, SIZED_1_6_3, &floored[..]),
        (SIZED_1_6_3, FLOORED_1_6_3, &sized[..]),
    ] {
        let (harness, first, _repo) = reviewed_stage(true, ALLOWED).await;
        link_common::issued_spawn(&harness.ctx, &first, created_with, None).await;
        link_common::resumed_stage(&harness.ctx, &first, resumed_with).await;
        let cancelled = agents_of(reviewers_cancelled(&harness).await);
        assert_eq!(cancelled, expected, "created with {created_with:?}");
    }
}

/// A woken lead whose first spawn is gone tells nothing: no floor and no
/// plan holds it, only the model policy. Its over-cap reviewer is cancelled, as on
/// base: the clamp cannot hold it to a contract it cannot read.
#[tokio::test]
async fn a_resumed_lead_whose_first_spawn_is_gone_is_held_to_no_floor() {
    let (harness, first, _repo) = reviewed_stage(false, ALLOWED).await;
    let resumed = link_common::resumed_stage(&harness.ctx, &first, FLOORED_1_6_3).await;
    link_common::amend_spawn(&harness.ctx, &resumed, "effort_contract", json!("floor")).await;
    let cancelled = agents_of(reviewers_cancelled(&harness).await);
    assert_eq!(cancelled, ["agt_0105"], "only the over-cap reviewer");
}

/// The reviewers a lead's contract named are those its spawn recorded: a
/// plan edited since names others, and the watchdog still holds the lead to
/// what it was issued, by model and, under floors, by effort.
#[tokio::test]
async fn a_lead_s_reviewers_are_those_its_contract_named_not_the_plan_s_now() {
    let (harness, stage, _repo) = reviewed_stage(true, DENIED).await;
    link_common::issued_spawn(&harness.ctx, &stage, "contract", Some("floor")).await;
    let named = json!([{"model": format!("{}/{}", ALLOWED.0, ALLOWED.1), "effort": "medium"}]);
    link_common::amend_spawn(&harness.ctx, &stage, "issued_reviewers", named).await;
    let cancelled = agents_of(reviewers_cancelled(&harness).await);
    assert_eq!(
        cancelled,
        ["agt_0103", "agt_0104"],
        "the issued model at its floor"
    );
}

/// A 1.6.3 lead recorded no reviewers: those its own rule line names hold
/// it, not a plan edited since to name others.
#[tokio::test]
async fn a_1_6_3_lead_s_reviewers_are_those_its_rule_names_not_the_plan_s_now() {
    let floored = ["agt_0103", "agt_0104"];
    let sized = ["agt_0103"];
    for (rule, expected) in [(FLOORED_1_6_3, &floored[..]), (SIZED_1_6_3, &sized[..])] {
        let (harness, stage, _repo) = reviewed_stage(true, DENIED).await;
        let instructions = format!("contract\n{rule}\n## Deadline\n\n- noon\n");
        link_common::issued_spawn(&harness.ctx, &stage, &instructions, None).await;
        let cancelled = agents_of(reviewers_cancelled(&harness).await);
        assert_eq!(cancelled, expected, "issued {rule:?}");
    }
}

/// A contract that left the reviewers to the policy holds them to no
/// plan's models, though the plan names some since.
#[tokio::test]
async fn a_lead_issued_policy_bounded_reviewers_is_held_to_no_plan_named_later() {
    let (harness, stage, _repo) = reviewed_stage(true, DENIED).await;
    link_common::issued_spawn(&harness.ctx, &stage, "contract", Some("rubric")).await;
    link_common::amend_spawn(&harness.ctx, &stage, "issued_reviewers", json!([])).await;
    let cancelled = agents_of(reviewers_cancelled(&harness).await);
    assert!(
        cancelled.is_empty(),
        "over-cap reviewer is clamped, not cancelled: {cancelled:?}"
    );
}

fn script_clamp_disconnects(harness: &Harness, agents: &Agents) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (c1, c2, c3) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let table = agents.clone();
    harness.fake.set_responder(
        "interrupt",
        Arc::new(move |cmd| {
            let id = cmd["agent"].as_str().unwrap_or_default();
            if id == "agt_0111" && c1.fetch_add(1, Ordering::SeqCst) == 0 {
                return Scripted::Hangup { notice: None };
            }
            let was_running = table
                .get(id)
                .is_some_and(|a| a["status"]["state"] == "running");
            if let Some(a) = table.0.lock().unwrap().get_mut(id) {
                a["status"]["state"] = json!("ready");
            }
            if id == "agt_0113" && c3.fetch_add(1, Ordering::SeqCst) == 0 {
                return Scripted::Hangup { notice: None };
            }
            Scripted::reply("interrupted", json!({"was_running": was_running}))
        }),
    );
    harness.fake.set_responder(
        "trigger",
        Arc::new(move |cmd| {
            if cmd["agent"] == "agt_0112" && c2.fetch_add(1, Ordering::SeqCst) == 0 {
                return Scripted::Hangup { notice: None };
            }
            Scripted::ok()
        }),
    );
}

/// A disconnect after `update_agent` or after `interrupt` must still finish
/// interrupting the old turn and sending the keyed resume note on replay,
/// without re-interrupting once the resume phase is reached. A replayed interrupt that
/// finds no turn running cannot tell whether one is owed: that reviewer is cancelled (CR-31).
#[tokio::test]
async fn effort_clamp_recovers_interrupt_and_resume_across_disconnect_replays() {
    let (harness, stage, _repo) = reviewed_stage(true, DENIED).await;
    link_common::issued_spawn(&harness.ctx, &stage, "contract", Some("rubric")).await;
    link_common::amend_spawn(&harness.ctx, &stage, "issued_reviewers", json!([])).await;
    harness.set_kv(keys::CURSOR_FLEET, "0").await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    script_clamp_disconnects(&harness, &agents);
    for id in ["agt_0111", "agt_0112", "agt_0113"] {
        let mut a = agents.set(id, "running");
        a["role"] = json!("reviewer");
        reviewing(&agents, &mut a);
        a["config"] = json!({"effort": "xhigh"});
        agents.0.lock().unwrap().insert(id.to_owned(), a);
        push(&harness, created(id, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    }
    pump.abort();
    for id in ["agt_0111", "agt_0112"] {
        assert_eq!(harness.kv(&format!("link_clamp_{id}")).await, None, "{id}");
    }
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled[0].0, "agt_0113");
    assert!(
        cancelled[0].1.contains("no turn was running"),
        "{cancelled:?}"
    );
    let count = |name: &str, id: &str| {
        harness
            .fake
            .received_named(name)
            .into_iter()
            .filter(|c| c["agent"] == id || c["id"] == id)
            .count()
    };
    assert_eq!(
        (count("interrupt", "agt_0111"), count("trigger", "agt_0111")),
        (2, 1)
    );
    assert_eq!(
        (
            count("update_agent", "agt_0112"),
            count("interrupt", "agt_0112"),
            count("trigger", "agt_0112"),
        ),
        (1, 1, 2)
    );
    assert_eq!(
        (count("interrupt", "agt_0113"), count("trigger", "agt_0113")),
        (2, 0)
    );
}

/// A reviewer that ends before its effort clamp holds (gone at the patch, ended
/// between patch and interrupt, idle and stopped, or live with its task already
/// completed) is never cancelled nor resumed: its clamp ends, as base left a review
/// that settled before the watchdog's cancel.
#[tokio::test]
async fn a_reviewer_that_ends_before_its_clamp_holds_ends_the_clamp() {
    let (harness, stage, _repo) = reviewed_stage(true, DENIED).await;
    link_common::issued_spawn(&harness.ctx, &stage, "contract", Some("rubric")).await;
    link_common::amend_spawn(&harness.ctx, &stage, "issued_reviewers", json!([])).await;
    harness.set_kv(keys::CURSOR_FLEET, "0").await;
    let (agents, pump) = running_pump(&harness).await;
    let table = agents.clone();
    harness.fake.set_responder(
        "update_agent",
        Arc::new(move |cmd| {
            let mut map = table.0.lock().unwrap();
            if cmd["id"] == "agt_0121" {
                map.remove("agt_0121");
                return Scripted::refuse("not_found", "agent is gone");
            }
            let mut list: Vec<Value> = map.values().cloned().collect();
            let reply = fake::update_agent(&mut list, cmd);
            for agent in list {
                if let Some(id) = agent["id"].as_str() {
                    map.insert(id.to_owned(), agent);
                }
            }
            reply
        }),
    );
    let ended = agents.clone();
    harness.fake.set_responder(
        "interrupt",
        Arc::new(move |cmd| match cmd["agent"].as_str() {
            Some("agt_0122") => {
                ended.0.lock().unwrap().get_mut("agt_0122").unwrap()["status"]["state"] =
                    json!("completed");
                Scripted::refuse("invalid_transition", "agent completed")
            }
            Some("agt_0124") => Scripted::reply("interrupted", json!({"was_running": true})),
            _ => Scripted::reply("interrupted", json!({"was_running": false})),
        }),
    );
    // Review 4 of #622: agt_0125 completed its task ACCEPTED at xhigh and stays live.
    harness.fake.set_responder(
        "get_task",
        Arc::new(move |cmd| {
            let id = cmd["id"].as_str().unwrap_or_default();
            let owner = id.replace("tsk_", "agt_");
            let status = match id {
                "tsk_0125" => json!({"state": "completed",
                    "result": {"summary": "VERDICT: ACCEPTED", "structured": null}}),
                _ => json!({"state": "active"}),
            };
            Scripted::reply("task", fake::task(id, Some(&owner), "run_0001", status))
        }),
    );
    for (id, state) in [
        ("agt_0121", "running"),
        ("agt_0122", "running"),
        ("agt_0123", "completed"),
        ("agt_0124", "running"),
        ("agt_0125", "ready"),
    ] {
        let mut a = agents.set(id, state);
        a["role"] = json!("reviewer");
        reviewing(&agents, &mut a);
        a["config"] = json!({"effort": "xhigh"});
        agents.0.lock().unwrap().insert(id.to_owned(), a);
        push(&harness, created(id, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    }
    pump.abort();
    assert!(harness.fake.received_named("cancel").is_empty());
    for id in ["agt_0121", "agt_0122", "agt_0123", "agt_0124", "agt_0125"] {
        assert_eq!(harness.kv(&format!("link_clamp_{id}")).await, None, "{id}");
    }
    let resumed: Vec<Value> = harness
        .fake
        .received_named("trigger")
        .into_iter()
        .map(|trigger| trigger["agent"].clone())
        .collect();
    assert_eq!(
        resumed,
        [json!("agt_0124")],
        "only the running reviewer, interrupted at the cap, resumes"
    );
}

/// A clamp step Aether refuses as for an ended agent that it still shows live was no end:
/// the reviewer is cancelled, as on base, never left running with its clamp dropped.
#[tokio::test]
async fn a_clamp_refused_as_ended_for_a_live_reviewer_cancels_it() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    harness.fake.set_responder(
        "interrupt",
        Arc::new(|_| Scripted::refuse("invalid_transition", "agent is busy")),
    );
    running_reviewer(&agents, "agt_0126", "xhigh");
    push(
        &harness,
        created("agt_0126", STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled[0].0, "agt_0126");
    assert!(cancelled[0].1.contains("refused as ended"), "{cancelled:?}");
    assert!(harness.fake.received_named("trigger").is_empty());
    assert_eq!(harness.kv("link_clamp_agt_0126").await, None);
}

/// An effort clamp Aether refuses (other than by losing the connection) cancels the
/// over-cap reviewer, as base did, so it never runs on above the cap.
#[tokio::test]
async fn a_refused_effort_clamp_cancels_the_reviewer() {
    let (harness, stage, _repo) = reviewed_stage(true, DENIED).await;
    link_common::issued_spawn(&harness.ctx, &stage, "contract", Some("rubric")).await;
    link_common::amend_spawn(&harness.ctx, &stage, "issued_reviewers", json!([])).await;
    harness.set_kv(keys::CURSOR_FLEET, "0").await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    harness.fake.set_responder(
        "update_agent",
        Arc::new(|_| Scripted::refuse("internal", "database is locked")),
    );
    let mut a = agents.set("agt_0131", "running");
    a["role"] = json!("reviewer");
    reviewing(&agents, &mut a);
    a["config"] = json!({"effort": "xhigh"});
    agents.0.lock().unwrap().insert("agt_0131".to_owned(), a);
    push(
        &harness,
        created("agt_0131", STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    let cancelled: Vec<Value> = harness
        .fake
        .received_named("cancel")
        .into_iter()
        .map(|cancel| cancel["agent"].clone())
        .collect();
    assert_eq!(
        cancelled,
        [json!("agt_0131")],
        "the unclamped reviewer is cancelled"
    );
    assert_eq!(harness.kv("link_clamp_agt_0131").await, None);
    assert!(
        harness.fake.received_named("trigger").is_empty(),
        "never resumed"
    );
}

/// A running lead under a policy capping efforts at high whose issued contract names no
/// reviewer models: an over-cap reviewer of it is clamped, not cancelled.
async fn clamp_ready_stage() -> (Harness, StageRun, tempfile::TempDir) {
    let (harness, stage, repo) = reviewed_stage(true, DENIED).await;
    link_common::issued_spawn(&harness.ctx, &stage, "contract", Some("rubric")).await;
    link_common::amend_spawn(&harness.ctx, &stage, "issued_reviewers", json!([])).await;
    harness.set_kv(keys::CURSOR_FLEET, "0").await;
    (harness, stage, repo)
}

/// `agent` as Aether shows a reviewer at work: under the stage agent, which Aether shows live,
/// unless another parent is set, on a task of its own.
fn reviewing(agents: &Agents, agent: &mut Value) {
    if agents.get(STAGE).is_none() {
        agents.set(STAGE, "running");
    }
    let task = agent["id"]
        .as_str()
        .expect("an agent id")
        .replace("agt_", "tsk_");
    if agent["parent"].is_null() {
        agent["parent"] = json!(STAGE);
    }
    agent["current_task"] = json!(task);
}

fn running_reviewer(agents: &Agents, id: &str, effort: &str) {
    let mut agent = agents.set(id, "running");
    agent["parent"] = json!(STAGE);
    agent["role"] = json!("reviewer");
    reviewing(agents, &mut agent);
    agent["config"] = json!({ "effort": effort });
    agents.0.lock().unwrap().insert(id.to_owned(), agent);
}

fn cancelled_agents(harness: &Harness) -> Vec<(Value, String)> {
    let cancels = harness.fake.received_named("cancel");
    let reason = |cancel: &Value| cancel["reason"].as_str().unwrap_or_default().to_owned();
    cancels
        .iter()
        .map(|c| (c["agent"].clone(), reason(c)))
        .collect()
}

/// CR-11: a known over-cap reviewer whose reviewer-slot lookup fails is cancelled, as base
/// cancelled it, never left running above the cap.
#[tokio::test]
async fn an_over_cap_reviewer_whose_slot_lookup_fails_is_cancelled() {
    let (harness, stage, _repo) = clamp_ready_stage().await;
    standard_review_driver(&harness, &stage).await;
    let (agents, pump) = running_pump_beside(&harness, &[STAGE]).await;
    harness.fake.set_default("cancel", Scripted::ok());
    harness.fake.set_default(
        "list_agents",
        Scripted::refuse("internal", "database is locked"),
    );
    running_reviewer(&agents, CHILD, "xhigh");
    push(&harness, created(CHILD, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    pump.abort();
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled[0].0, CHILD);
    assert!(
        cancelled[0].1.contains("could not be checked"),
        "{cancelled:?}"
    );
    assert!(harness.fake.received_named("trigger").is_empty());
}

/// CR-29: a replay in the resume phase reads the live effort again. One changed since the
/// patch, or unreadable, is cancelled, as base cancelled it, never patched over and resumed.
#[tokio::test]
async fn a_resume_replay_whose_live_effort_changed_cancels_the_reviewer() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    for (id, live) in [
        ("agt_0141", "max"),
        ("agt_0142", "bogus"),
        ("agt_0143", "high"),
        ("agt_0144", "high"),
    ] {
        harness
            .set_kv(&format!("link_clamp_{id}"), "x_high:high:resume")
            .await;
        // CR-23: agt_0144's clamp saved no task, so the task it would resume is unproven.
        if id != "agt_0144" {
            let task = id.replace("agt_", "tsk_");
            harness
                .set_kv(&format!("link_clamp_task_{id}"), &task)
                .await;
        }
        running_reviewer(&agents, id, live);
        push(&harness, created(id, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    }
    pump.abort();
    let cancelled: Vec<Value> = cancelled_agents(&harness)
        .into_iter()
        .map(|c| c.0)
        .collect();
    assert_eq!(
        cancelled,
        ["agt_0141", "agt_0142", "agt_0144"],
        "the unchanged one only resumes"
    );
    // CR-40: once its cancel lands, the refusal is kept by the cancel, not the clamp.
    for id in ["agt_0141", "agt_0142", "agt_0144"] {
        assert_eq!(
            harness.kv(&format!("link_cancelled_{id}")).await.as_deref(),
            Some("1")
        );
        assert_eq!(harness.kv(&format!("link_clamp_{id}")).await, None, "{id}");
    }
    assert!(harness.fake.received_named("update_agent").is_empty());
    let keys: Vec<Value> = harness
        .fake
        .received_named("trigger")
        .into_iter()
        .map(|trigger| trigger["idempotency_key"].clone())
        .collect();
    assert_eq!(keys, ["archon:effort-clamp:agt_0143"]);
}

/// CR-40: a refused clamp whose cancel fails keeps its refusal, so a replay after its effort
/// reads the cap again still cancels it instead of resuming it.
#[tokio::test]
async fn a_refused_clamp_whose_cancel_fails_is_never_resumed() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness
        .fake
        .set_default("cancel", Scripted::refuse("internal", "store busy"));
    harness
        .set_kv("link_clamp_agt_0145", "x_high:high:resume")
        .await;
    harness.set_kv("link_clamp_task_agt_0145", "tsk_0145").await;
    running_reviewer(&agents, "agt_0145", "max");
    harness.fake.push_event(created("agt_0145", STAGE, ALLOWED));
    harness
        .eventually("the refusal is saved", || async {
            harness.kv("link_clamp_agt_0145").await.as_deref() == Some("refused")
        })
        .await;
    running_reviewer(&agents, "agt_0145", "high");
    harness.fake.set_default("cancel", Scripted::ok());
    push(
        &harness,
        created("agt_0145", STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    assert_eq!(
        harness.kv("link_cancelled_agt_0145").await.as_deref(),
        Some("1")
    );
    assert!(harness.fake.received_named("update_agent").is_empty());
    assert!(harness.fake.received_named("trigger").is_empty());
}

/// CR-13: an agent reply that is no object is read again a bounded number of times and is
/// never a panic; one that stays malformed cancels the child instead of skipping its check.
#[tokio::test]
async fn a_malformed_agent_reply_is_read_again_then_cancels_the_child() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    running_reviewer(&agents, "agt_0131", "high");
    running_reviewer(&agents, "agt_0132", "high");
    let panics = Arc::new(AtomicUsize::new(0));
    let counted = panics.clone();
    let previous = std::panic::take_hook();
    // The hook is process-wide: count only the watchdog's panics, not another test's.
    std::panic::set_hook(Box::new(move |info| {
        if info
            .location()
            .is_some_and(|at| at.file().ends_with("pump/watchdog.rs"))
        {
            counted.fetch_add(1, Ordering::SeqCst);
        }
        previous(info);
    }));
    let passing = Arc::new(AtomicUsize::new(0));
    let table = agents.clone();
    harness.fake.set_responder(
        "get_agent",
        Arc::new(move |cmd| {
            let id = cmd["id"].as_str().unwrap_or_default();
            // agt_0131 answers malformed twice; agt_0132 always, with a string to index.
            if id == "agt_0131" && passing.fetch_add(1, Ordering::SeqCst) < 2 {
                return Scripted::reply("agent", Value::Null);
            }
            if id == "agt_0132" {
                return Scripted::reply("agent", json!("agt_0132"));
            }
            match table.get(id) {
                Some(agent) => Scripted::reply("agent", agent),
                None => Scripted::refuse("not_found", "no such agent"),
            }
        }),
    );
    for id in ["agt_0131", "agt_0132"] {
        push(&harness, created(id, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    }
    drop(std::panic::take_hook());
    assert_eq!(
        panics.load(Ordering::SeqCst),
        0,
        "a malformed reply is no panic"
    );
    assert!(!pump.is_finished(), "the pump survives a malformed reply");
    pump.abort();
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled[0].0, "agt_0132");
    assert!(cancelled[0].1.contains("not an object"), "{cancelled:?}");
    assert_eq!(harness.kv("link_unchecked_agt_0131").await, None);
    assert_eq!(harness.kv("link_unchecked_agt_0132").await, None);
}

/// CR-12, CR-29: a replayed clamp whose agent shows a `config` that is no object is never a
/// panic: its effort is unreadable, so the reviewer is cancelled, never patched over.
#[tokio::test]
async fn a_replayed_clamp_with_a_config_that_is_no_object_cancels_the_reviewer() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    harness
        .set_kv("link_clamp_agt_0151", "x_high:high:resume:1")
        .await;
    running_reviewer(&agents, "agt_0151", "high");
    agents.0.lock().unwrap().get_mut("agt_0151").unwrap()["config"] = json!("max");
    push(
        &harness,
        created("agt_0151", STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    assert!(!pump.is_finished(), "the pump survives the replay");
    pump.abort();
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert!(
        cancelled[0].1.contains("came to show effort"),
        "{cancelled:?}"
    );
    assert!(harness.fake.received_named("update_agent").is_empty());
    assert!(harness.fake.received_named("trigger").is_empty());
}

/// The reasons for every cancel when an over-cap reviewer of an unbound lead (its spawn
/// reply not recorded yet) is created and Aether answers `lead` for that lead.
async fn cancels_under_an_unbound_lead(lead: Value) -> Vec<(Value, String)> {
    let mut config = Config::default();
    config.models.max_effort = Some(Effort::High);
    let harness = Harness::with(config, None).await;
    let repo = tempfile::tempdir().unwrap();
    let stage = spawning_stage(&harness.ctx, repo.path(), SPAWN_RUN, None).await;
    let item = harness.ctx.store.lock().await.run(&stage.run).unwrap().item;
    harness
        .set_kv(&format!("link_stage_agent_{STAGE}"), item.as_str())
        .await;
    harness.set_kv(keys::CURSOR_FLEET, "0").await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    running_reviewer(&agents, CHILD, "max");
    let table = agents.clone();
    harness.fake.set_responder(
        "get_agent",
        Arc::new(move |cmd| match cmd["id"].as_str().unwrap_or_default() {
            STAGE => Scripted::reply("agent", lead.clone()),
            id => match table.get(id) {
                Some(agent) => Scripted::reply("agent", agent),
                None => Scripted::refuse("not_found", "no such agent"),
            },
        }),
    );
    push(&harness, created(CHILD, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    pump.abort();
    assert!(
        harness.fake.received_named("trigger").is_empty(),
        "never resumed"
    );
    cancelled_agents(&harness)
}

/// CR-14, CR-18: an unbound lead whose Aether reply is malformed, whose stage-run label is
/// no string, or that names no stage run fails its reviewer's stage checks, so an over-cap
/// reviewer of it is cancelled, as on base, never clamped.
#[tokio::test]
async fn an_over_cap_reviewer_of_an_unresolved_unbound_lead_is_cancelled() {
    let mut array_label = fake::agent(STAGE, None);
    array_label["scope"] = json!({"labels": {"archon.stage_run": []}});
    let unlabelled = fake::agent(STAGE, None);
    for lead in [json!([STAGE]), array_label, unlabelled] {
        let cancelled = cancels_under_an_unbound_lead(lead.clone()).await;
        assert_eq!(cancelled.len(), 1, "{lead}: {cancelled:?}");
        assert_eq!(cancelled[0].0, CHILD);
        assert!(
            cancelled[0].1.contains("could not be checked"),
            "{lead}: {cancelled:?}"
        );
    }
}

/// CR-17: an effort that changes above the cap after the read that confirmed the clamp,
/// here while its task is looked up, is read again before the resume note and cancelled
/// with no resume: the reviewer never starts a turn above its cap.
#[tokio::test]
async fn a_clamped_effort_that_changes_during_the_task_lookup_cancels_the_reviewer() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    let table = agents.clone();
    harness.fake.set_responder(
        "get_task",
        Arc::new(move |cmd| {
            let id = cmd["id"].as_str().unwrap_or_default();
            if let Some(agent) = table.0.lock().unwrap().get_mut("agt_0171") {
                agent["config"]["effort"] = json!("max");
            }
            let active = json!({"state": "active"});
            Scripted::reply("task", fake::task(id, Some("agt_0171"), "run_0001", active))
        }),
    );
    running_reviewer(&agents, "agt_0171", "xhigh");
    agents.0.lock().unwrap().get_mut("agt_0171").unwrap()["current_task"] = json!("tsk_0171");
    push(
        &harness,
        created("agt_0171", STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled[0].0, "agt_0171");
    assert!(cancelled[0].1.contains("after its clamp"), "{cancelled:?}");
    assert!(
        harness.fake.received_named("trigger").is_empty(),
        "never resumed above the cap"
    );
    assert_eq!(harness.kv("link_clamp_agt_0171").await, None);
}

/// CR-20: a numbered round-0 resume was sent under `:0` by one earlier Archon and with the
/// unnumbered key by the next. Its key is unknown, so it is resumed under neither: its
/// reviewer is cancelled, as base cancelled it, and no second key is ever sent.
#[tokio::test]
async fn a_numbered_round_zero_resume_is_never_sent_a_second_key() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    harness
        .set_kv("link_clamp_agt_0191", "x_high:high:resume:0")
        .await;
    running_reviewer(&agents, "agt_0191", "high");
    push(
        &harness,
        created("agt_0191", STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled[0].0, "agt_0191");
    assert!(cancelled[0].1.contains("cannot resume"), "{cancelled:?}");
    assert!(harness.fake.received_named("update_agent").is_empty());
    assert!(harness.fake.received_named("trigger").is_empty());
}

/// A saved clamp Archon cannot read cancels its reviewer: only an over-cap reviewer has one,
/// and base cancelled every over-cap reviewer.
#[tokio::test]
async fn an_unreadable_saved_clamp_cancels_the_reviewer() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    harness
        .set_kv("link_clamp_agt_0192", "x_high:high:bogus")
        .await;
    running_reviewer(&agents, "agt_0192", "high");
    push(
        &harness,
        created("agt_0192", STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled[0].0, "agt_0192");
    assert!(cancelled[0].1.contains("cannot resume"), "{cancelled:?}");
    assert!(harness.fake.received_named("update_agent").is_empty());
    assert!(harness.fake.received_named("trigger").is_empty());
    assert_eq!(harness.kv("link_clamp_agt_0192").await, None);
}

/// CR-21, CR-25: a clamp holds every stage check to the one stage run bound to its lead. An
/// unbound build-only lead, named only by a stage-run label that later reads lose, has its
/// over-cap reviewer cancelled, never resumed without its stage's restrictions.
#[tokio::test]
async fn a_clamped_reviewer_is_held_to_the_stage_run_its_clamp_resolved() {
    let mut config = Config::default();
    config.models.max_effort = Some(Effort::High);
    let harness = Harness::with(config, None).await;
    let repo = tempfile::tempdir().unwrap();
    let stage = spawning_stage(&harness.ctx, repo.path(), SPAWN_RUN, None).await;
    let item = harness.ctx.store.lock().await.run(&stage.run).unwrap().item;
    harness
        .set_kv(&format!("link_stage_agent_{STAGE}"), item.as_str())
        .await;
    let catalog = archon_pipeline::Catalog::builtin();
    let direct = catalog.get("direct").unwrap().clone();
    install_stage_driver(&harness, &stage, direct).await;
    harness.set_kv(keys::CURSOR_FLEET, "0").await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    running_reviewer(&agents, CHILD, "max");
    let mut labelled = fake::agent(STAGE, None);
    labelled["scope"] = json!({"labels": {"archon.stage_run": stage.id.to_string()}});
    let lead_reads = Arc::new(AtomicUsize::new(0));
    let table = agents.clone();
    harness.fake.set_responder(
        "get_agent",
        Arc::new(move |cmd| match cmd["id"].as_str().unwrap_or_default() {
            // Only the first read of the lead shows its label.
            STAGE if lead_reads.fetch_add(1, Ordering::SeqCst) == 0 => {
                Scripted::reply("agent", labelled.clone())
            }
            STAGE => Scripted::reply("agent", fake::agent(STAGE, None)),
            id => match table.get(id) {
                Some(agent) => Scripted::reply("agent", agent),
                None => Scripted::refuse("not_found", "no such agent"),
            },
        }),
    );
    push(&harness, created(CHILD, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    pump.abort();
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled[0].0, CHILD);
    assert!(
        cancelled[0].1.contains("no stage run is bound"),
        "{cancelled:?}"
    );
    assert!(harness.fake.received_named("trigger").is_empty());
}

/// CR-23, CR-24: a clamp resumes only the reviewer its decision judged, on its own open task.
/// One Aether shows on another model, under another parent, on no task, or on a task that is
/// not its own is cancelled, as base cancelled it, never resumed.
#[tokio::test]
async fn a_clamped_reviewer_that_is_not_the_one_judged_is_cancelled() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    // CR-41: agt_0186's task is shown on it, yet Aether names another owner.
    harness.fake.set_responder(
        "get_task",
        Arc::new(|cmd| {
            let id = cmd["id"].as_str().unwrap_or_default();
            let owner = match id {
                "tsk_0186" => ORCH.to_owned(),
                id => id.replace("tsk_", "agt_"),
            };
            let task = fake::task(id, Some(&owner), fake::FAKE_RUN, json!({"state": "active"}));
            Scripted::reply("task", task)
        }),
    );
    let drifts: [(&str, &str, Value); 6] = [
        (
            "agt_0193",
            "model",
            json!({"provider": DENIED.0, "model": DENIED.1}),
        ),
        ("agt_0194", "parent", json!(CHILD)),
        ("agt_0195", "current_task", Value::Null),
        ("agt_0196", "current_task", json!("tsk_0199")),
        ("agt_0186", "role", json!("reviewer")),
        // CR-37: a state Archon does not know is no proof the reviewer is live.
        ("agt_0187", "status", json!({"state": "mystery"})),
    ];
    for (id, field, value) in drifts {
        running_reviewer(&agents, id, "xhigh");
        let table = agents.clone();
        let (field, value) = (field.to_owned(), value.clone());
        let drifted = id.to_owned();
        harness.fake.set_responder(
            "update_agent",
            Arc::new(move |cmd| {
                let mut map = table.0.lock().unwrap();
                let agent = map.get_mut(cmd["id"].as_str().unwrap()).unwrap();
                agent["config"] = json!({ "effort": cmd["patch"]["effort"] });
                if cmd["id"] == drifted.as_str() {
                    agent[field.as_str()] = value.clone();
                }
                Scripted::reply("agent", agent.clone())
            }),
        );
        push(&harness, created(id, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    }
    pump.abort();
    let cancelled: Vec<Value> = cancelled_agents(&harness)
        .into_iter()
        .map(|c| c.0)
        .collect();
    assert_eq!(
        cancelled,
        [
            "agt_0193", "agt_0194", "agt_0195", "agt_0196", "agt_0186", "agt_0187"
        ],
        "{:?}",
        cancelled_agents(&harness)
    );
    assert!(harness.fake.received_named("trigger").is_empty());
}

/// CR-21: a lead whose own stage-run label names another stage run than the one bound to it
/// is no consistent evidence: its over-cap reviewer is cancelled, never resumed.
#[tokio::test]
async fn a_clamped_reviewer_of_a_lead_labelled_for_another_stage_is_cancelled() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    let other = archon_core::id::StageRunId::new();
    agents.set_scope(
        STAGE,
        json!({"labels": {"archon.stage_run": other.to_string()}}),
    );
    running_reviewer(&agents, "agt_0188", "xhigh");
    push(
        &harness,
        created("agt_0188", STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert!(cancelled[0].1.contains("labelled"), "{cancelled:?}");
    assert!(harness.fake.received_named("trigger").is_empty());
}

/// CR-28: a repository whose config cannot be read leaves the policy unnarrowed, so an
/// over-cap reviewer of its item is cancelled, as base cancelled it, never clamped under it.
#[tokio::test]
async fn an_over_cap_reviewer_of_an_unreadable_repository_policy_is_cancelled() {
    let (harness, _stage, repo) = clamp_ready_stage().await;
    let archon_dir = repo.path().join(".archon");
    std::fs::create_dir_all(&archon_dir).unwrap();
    std::fs::write(archon_dir.join("config.toml"), "[[[ not toml").unwrap();
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    running_reviewer(&agents, "agt_0197", "xhigh");
    push(
        &harness,
        created("agt_0197", STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert!(
        cancelled[0].1.contains("could not be checked"),
        "{cancelled:?}"
    );
    assert!(harness.fake.received_named("update_agent").is_empty());
    assert!(harness.fake.received_named("trigger").is_empty());
}

/// CR-19: a resume saved before rounds were numbered is sent again under the key it was
/// first sent with, so Aether drops it if that note was delivered before a lost ack.
#[tokio::test]
async fn a_legacy_resume_replay_keeps_its_original_key() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness
        .set_kv("link_clamp_agt_0181", "x_high:high:resume")
        .await;
    harness.set_kv("link_clamp_task_agt_0181", "tsk_0181").await;
    running_reviewer(&agents, "agt_0181", "high");
    push(
        &harness,
        created("agt_0181", STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    assert!(harness.fake.received_named("cancel").is_empty());
    assert!(harness.fake.received_named("update_agent").is_empty());
    let triggers = harness.fake.received_named("trigger");
    assert_eq!(triggers.len(), 1, "{triggers:?}");
    assert_eq!(
        triggers[0]["idempotency_key"],
        "archon:effort-clamp:agt_0181"
    );
    assert_eq!(harness.kv("link_clamp_agt_0181").await, None);
    assert_eq!(harness.kv("link_clamp_task_agt_0181").await, None);
}

/// CR-15: an effort that changes back above the cap between the patch and the read after
/// the interrupt cancels the reviewer instead of resuming it at the recorded cap.
#[tokio::test]
async fn a_clamped_effort_that_changes_before_the_resume_cancels_the_reviewer() {
    let (harness, _stage, _repo) = clamp_ready_stage().await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    let table = agents.clone();
    harness.fake.set_responder(
        "interrupt",
        Arc::new(move |cmd| {
            let id = cmd["agent"].as_str().unwrap_or_default();
            if let Some(agent) = table.0.lock().unwrap().get_mut(id) {
                agent["config"]["effort"] = json!("max");
            }
            Scripted::reply("interrupted", json!({"was_running": true}))
        }),
    );
    running_reviewer(&agents, "agt_0161", "xhigh");
    push(
        &harness,
        created("agt_0161", STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    pump.abort();
    let updates = harness.fake.received_named("update_agent");
    assert_eq!(updates.len(), 1, "the patch was applied: {updates:?}");
    let cancelled = cancelled_agents(&harness);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled[0].0, "agt_0161");
    assert!(cancelled[0].1.contains("after its clamp"), "{cancelled:?}");
    assert!(
        harness.fake.received_named("trigger").is_empty(),
        "never resumed"
    );
    assert_eq!(harness.kv("link_clamp_agt_0161").await, None);
}

/// With no reviewer plan on the item, a lead's reviewers are held to the
/// models its contract named, as its sent policy lists them: a clone of the
/// lead passed off as a reviewer is cancelled, and a worker is Aether's.
#[tokio::test]
async fn a_reviewer_off_the_contract_s_named_models_is_cancelled() {
    use archon_core::delegation::{WorkerChoice, WorkerPolicy};
    use archon_core::model_tier::Tier;
    const CLONE: (&str, &str) = ("claude-code", "claude-fable-5-2");
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    let workers = vec![WorkerChoice::of_tier(Tier::Balanced, Effort::Medium)];
    let policy = WorkerPolicy::new(workers, Some(Tier::Balanced), Some(2))
        .unwrap()
        .with_reviewers(vec![ModelRef::new(ALLOWED.0, ALLOWED.1)]);
    link_common::sent_policy(&harness.ctx, &stage, policy).await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    for (id, model, role) in [
        (CHILD, ALLOWED, "reviewer"),
        (CHILD_2, CLONE, "reviewer"),
        (GRANDCHILD, CLONE, "worker"),
    ] {
        let mut agent = agents.set(id, "running");
        agent["role"] = json!(role);
        agent["config"] = json!({"effort": "high"});
        agents.0.lock().unwrap().insert(id.to_owned(), agent);
        push(&harness, created(id, STAGE, model), keys::CURSOR_FLEET).await;
    }
    pump.abort();

    let cancels = harness.fake.received_named("cancel");
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0]["agent"], CHILD_2);
    let reason = cancels[0]["reason"].as_str().unwrap();
    let named = format!(
        "not a model the stage contract names for its reviewers ({}/{})",
        ALLOWED.0, ALLOWED.1
    );
    assert!(reason.contains(&named), "{reason}");
}

#[tokio::test]
async fn standard_admits_one_reviewer_then_a_single_successor() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    standard_review_driver(&harness, &stage).await;
    let (agents, pump) = running_pump_beside(&harness, &[STAGE]).await;
    harness.fake.set_default("cancel", Scripted::ok());

    let first = live_reviewer(&agents, CHILD);
    harness
        .fake
        .set_default("list_agents", Scripted::reply("agents", json!([first])));
    push(&harness, created(CHILD, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    assert!(harness.fake.received_named("cancel").is_empty());
    let extra = live_reviewer(&agents, CHILD_2);
    harness.fake.set_default(
        "list_agents",
        Scripted::reply("agents", json!([first, extra])),
    );
    push(
        &harness,
        created(CHILD_2, STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    let cancels = harness.fake.received_named("cancel");
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0]["agent"], CHILD_2);
    assert!(
        cancels[0]["reason"]
            .as_str()
            .unwrap()
            .contains("one reviewer per round")
    );

    let mut first = first;
    first["status"] = json!({"state": "completed"});
    let mut extra = extra;
    extra["status"] = json!({"state": "cancelled"});
    let successor = "agt_0103";
    let next = live_reviewer(&agents, successor);
    harness.fake.set_default(
        "list_agents",
        Scripted::reply("agents", json!([first, extra, next])),
    );
    push(
        &harness,
        created(successor, STAGE, ALLOWED),
        keys::CURSOR_FLEET,
    )
    .await;
    assert_eq!(harness.fake.received_named("cancel").len(), 1);
    pump.abort();
}

fn live_reviewer(agents: &Agents, id: &str) -> Value {
    let mut agent = agents.set(id, "running");
    agent["parent"] = json!(STAGE);
    agent["role"] = json!("reviewer");
    reviewing(agents, &mut agent);
    agent["config"] = json!({"effort": "medium"});
    agents
        .0
        .lock()
        .unwrap()
        .insert(id.to_owned(), agent.clone());
    agent
}

async fn standard_review_driver(harness: &Harness, stage: &StageRun) {
    let catalog = archon_pipeline::Catalog::builtin();
    let mut spec = catalog.get("adaptive").unwrap().clone();
    spec.file.stages[0].id.clone_from(&stage.stage_id);
    spec.file
        .pipeline
        .review
        .as_mut()
        .unwrap()
        .stage
        .clone_from(&stage.stage_id);
    spec.file
        .pipeline
        .ship
        .as_mut()
        .unwrap()
        .stage
        .clone_from(&stage.stage_id);
    install_stage_driver(harness, stage, spec).await;
}

async fn install_stage_driver(
    harness: &Harness,
    stage: &StageRun,
    spec: archon_pipeline::PipelineSpec,
) {
    use archon_core::model::ModelPlan;
    use archon_pipeline::{RunDriver, template::RUN_VARIABLES};
    let plan = ModelPlan([(stage.stage_id.clone(), vec![stage.choice.clone()])].into());
    let vars = RUN_VARIABLES
        .iter()
        .map(|key| ((*key).to_owned(), "/work".to_owned()))
        .collect();
    let driver = RunDriver::new(Arc::new(spec), plan, vars).unwrap();
    harness
        .ctx
        .runs
        .lock()
        .await
        .drivers
        .insert(stage.run.clone(), driver);
}

#[tokio::test]
async fn direct_watchdog_cancels_a_reviewer_and_allows_a_build_worker() {
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    let spec = archon_pipeline::Catalog::builtin()
        .get("direct")
        .unwrap()
        .clone();
    install_stage_driver(&harness, &stage, spec).await;
    let (agents, pump) = running_pump_beside(&harness, &[STAGE]).await;
    harness.fake.set_default("cancel", Scripted::ok());
    for (child, role) in [(CHILD, "reviewer"), (CHILD_2, "worker")] {
        let mut agent = agents.set(child, "running");
        agent["role"] = json!(role);
        agent["parent"] = json!(STAGE);
        agent["config"] = json!({"effort": "medium"});
        agents.0.lock().unwrap().insert(child.to_owned(), agent);
        push(&harness, created(child, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    }
    pump.abort();
    let cancels = harness.fake.received_named("cancel");
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0]["agent"], CHILD);
    assert!(
        cancels[0]["reason"]
            .as_str()
            .unwrap()
            .contains("delegates no reviewer")
    );
}

/// The alias a contract issued before an upgrade may name for `ALLOWED`.
const ALIAS: (&str, &str) = ("claude-code", "opus");

/// The link's catalog reads `ALIAS` as `ALLOWED`, as after a catalog read,
/// and Aether's catalog lists it so.
fn alias_allowed(harness: &Harness) {
    let alias = ModelRef::new(ALIAS.0, ALIAS.1);
    let canonical = ModelRef::new(ALLOWED.0, ALLOWED.1);
    answer_alias(harness);
    let generation = harness.ctx.aether.generation().unwrap();
    let aliases = [(alias.clone(), canonical.clone())].into();
    harness
        .ctx
        .aether
        .install_aliases(generation, aliases)
        .unwrap();
    assert_eq!(harness.ctx.aether.aliases().get(&alias), Some(&canonical));
}

/// Aether's catalog: the test harness's models, `ALLOWED` with `ALIAS`.
fn answer_alias(harness: &Harness) {
    let canonical = ModelRef::new(ALLOWED.0, ALLOWED.1);
    let mut rows: Vec<Value> = crate::common::catalog::default_models()
        .models()
        .iter()
        .filter(|entry| entry.model != canonical)
        .map(|entry| json!({"model": entry.model, "configured": true}))
        .collect();
    rows.push(json!({"model": canonical, "configured": true, "aliases": [ALIAS.1]}));
    harness
        .fake
        .set_default("list_models", Scripted::reply("models", json!(rows)));
}

/// The reviewers of `STAGE` the watchdog cancelled, of one created under the
/// contract's alias, one under its canonical id and one on another model.
async fn alias_reviewers_cancelled(harness: &Harness) -> Vec<String> {
    let (agents, pump) = running_pump(harness).await;
    alias_allowed(harness);
    harness.fake.set_default("cancel", Scripted::ok());
    for (id, model) in [(CHILD, ALIAS), (CHILD_2, ALLOWED), (GRANDCHILD, DENIED)] {
        let mut agent = agents.set(id, "running");
        agent["role"] = json!("reviewer");
        reviewing(&agents, &mut agent);
        agent["config"] = json!({"effort": "medium"});
        agents.0.lock().unwrap().insert(id.to_owned(), agent);
        push(harness, created(id, STAGE, model), keys::CURSOR_FLEET).await;
    }
    pump.abort();
    let cancels = harness.fake.received_named("cancel");
    assert!(cancels.len() <= 3, "at most every reviewer is cancelled");
    let agent = |cancel: &Value| cancel["agent"].as_str().unwrap().to_owned();
    cancels.iter().map(agent).collect()
}

/// A contract issued before aliases were resolved names its reviewer by an
/// alias: a reviewer on that model runs, whichever id Aether reports it by.
#[tokio::test]
async fn a_reviewer_named_by_an_alias_in_its_lead_s_contract_runs() {
    let (harness, stage, _repo) = reviewed_stage(false, ALIAS).await;
    link_common::issued_spawn(&harness.ctx, &stage, "contract", Some("rubric")).await;
    let issued = harness.kv(&format!("spawn_request:{}", stage.id)).await;
    let issued: Value = serde_json::from_str(&issued.expect("a stored spawn")).unwrap();
    assert_eq!(issued["issued_reviewers"][0]["model"]["model"], ALIAS.1);
    let cancelled = alias_reviewers_cancelled(&harness).await;
    assert_eq!(cancelled, [GRANDCHILD], "only the model it never named");
}

/// The same for a lead with no reviewer plan, held to the reviewer models its
/// sent delegation policy lists.
#[tokio::test]
async fn a_reviewer_exempted_by_an_alias_in_its_lead_s_policy_runs() {
    use archon_core::delegation::{WorkerChoice, WorkerPolicy};
    use archon_core::model_tier::Tier;
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    let workers = vec![WorkerChoice::of_tier(Tier::Balanced, Effort::Medium)];
    let policy = WorkerPolicy::new(workers, Some(Tier::Balanced), Some(2))
        .unwrap()
        .with_reviewers(vec![ModelRef::new(ALIAS.0, ALIAS.1)]);
    assert_eq!(policy.exempt_models[0].model, ALIAS.1);
    link_common::sent_policy(&harness.ctx, &stage, policy).await;
    let cancelled = alias_reviewers_cancelled(&harness).await;
    assert_eq!(cancelled, [GRANDCHILD], "only the model it never named");
}

/// A resumed lead whose creating spawn is gone was sent no policy Archon
/// knows: the resuming spawn's named reviewers never reached it, so a
/// reviewer on another model runs.
#[tokio::test]
async fn a_resumed_lead_is_not_held_to_its_resume_spawn_s_reviewers() {
    use archon_core::delegation::{WorkerChoice, WorkerPolicy};
    use archon_core::model_tier::Tier;
    const RESUMED_WITH: (&str, &str) = ("claude-code", "claude-fable-5-2");
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let first = running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    let resumed = link_common::resumed_stage(&harness.ctx, &first, "contract").await;
    let workers = vec![WorkerChoice::of_tier(Tier::Balanced, Effort::Medium)];
    let policy = WorkerPolicy::new(workers, Some(Tier::Balanced), Some(2))
        .unwrap()
        .with_reviewers(vec![ModelRef::new(RESUMED_WITH.0, RESUMED_WITH.1)]);
    link_common::amend_spawn_request(&harness.ctx, &resumed, "delegation_policy", json!(policy))
        .await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    let mut agent = agents.set(CHILD, "running");
    agent["role"] = json!("reviewer");
    reviewing(&agents, &mut agent);
    agent["config"] = json!({"effort": "high"});
    agents.0.lock().unwrap().insert(CHILD.to_owned(), agent);
    push(&harness, created(CHILD, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    pump.abort();

    let cancels = harness.fake.received_named("cancel");
    assert_eq!(cancels, Vec::<Value>::new(), "no sent policy is permissive");
}

/// A lead the model policy left no permitted worker is sent `workers = []`,
/// which Aether reads as its tier rule: Archon cancels any child of it but a
/// reviewer, so the lead works alone and its review still runs, whether or
/// not the item plans its reviewers.
#[tokio::test]
async fn a_worker_of_a_lead_left_alone_is_cancelled_and_its_reviewer_runs() {
    for reviewer_plan in [false, true] {
        let cancels = alone_cancels(reviewer_plan).await;
        assert_eq!(
            cancels.len(),
            1,
            "only the worker ({reviewer_plan}): {cancels:?}"
        );
        assert_eq!(cancels[0]["agent"], CHILD_2);
        let reason = cancels[0]["reason"].as_str().unwrap();
        assert!(reason.contains("its lead works alone"), "{reason}");
    }
}

/// The cancels of a reviewer and a worker of a lead sent no worker, its item
/// naming its reviewer in `implement.review` when `reviewer_plan`.
async fn alone_cancels(reviewer_plan: bool) -> Vec<Value> {
    use archon_core::delegation::{WorkerChoice, WorkerPolicy};
    use archon_core::model::ModelChoice;
    use archon_core::model_tier::{ModelCatalog, Tier};
    use archon_core::policy::ModelPolicy;
    let harness = Harness::new().await;
    let repo = tempfile::tempdir().unwrap();
    let stage = running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    let reviewer = ModelRef::new(ALLOWED.0, ALLOWED.1);
    if reviewer_plan {
        let mut store = harness.ctx.store.lock().await;
        let run = store.run(&stage.run).unwrap();
        let mut item = store.item(&run.item).unwrap();
        let named = ModelChoice::pinned(reviewer.clone(), Effort::Medium);
        item.model_plan
            .legacy_mut()
            .0
            .insert("implement.review".into(), vec![named]);
        store.update_item(&item).unwrap();
    }
    let workers = vec![WorkerChoice::of_tier(Tier::Balanced, Effort::Medium)];
    let planned = WorkerPolicy::new(workers, Some(Tier::Balanced), Some(2))
        .unwrap()
        .with_reviewers(vec![reviewer]);
    let open = ModelPolicy::from_lists(&[], &[], None);
    let alone = planned.within(&open, &ModelCatalog::default(), None);
    assert!(alone.policy.workers.is_empty(), "{alone:?}");
    link_common::sent_policy(&harness.ctx, &stage, alone.policy).await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    for (id, role) in [(CHILD, "reviewer"), (CHILD_2, "worker")] {
        let mut agent = agents.set(id, "running");
        agent["role"] = json!(role);
        agent["config"] = json!({"effort": "medium"});
        agents.0.lock().unwrap().insert(id.to_owned(), agent);
        push(&harness, created(id, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    }
    pump.abort();
    harness.fake.received_named("cancel")
}

/// A lead issued 1.6.3's floor keeps it though the rubric is on now: a
/// reviewer above the plan's effort runs up to the policy's `max_effort`, and
/// one below it is cancelled as it spawns.
#[tokio::test]
async fn reviewer_spawn_is_checked_against_the_items_named_model_and_effort() {
    let cancels = reviewer_cancels(true, Some(("contract", Some("floor")))).await;
    let cancelled: Vec<&str> = cancels.iter().map(|(agent, _)| agent.as_str()).collect();
    assert_eq!(cancelled, ["agt_0103", "agt_0104"]);
    let reason = |n: usize| cancels[n].1.as_str();
    assert!(
        reason(0).contains("breaks the item's reviewer plan"),
        "{}",
        reason(0)
    );
    assert!(
        reason(1).contains("at effort low is below the item's reviewer plan"),
        "{}",
        reason(1)
    );
}

/// A lead issued the rubric keeps it though the config rolled back since:
/// the plan's reviewer effort is a default it sizes to the diff, a reviewer
/// below or above it runs (clamped at the policy's `max_effort`); one on
/// another model is cancelled.
#[tokio::test]
async fn a_sized_reviewer_spawn_is_checked_against_the_named_model_and_the_cap() {
    let cancels = reviewer_cancels(false, Some(("contract", Some("rubric")))).await;
    let cancelled: Vec<&str> = cancels.iter().map(|(agent, _)| agent.as_str()).collect();
    assert_eq!(
        cancelled,
        ["agt_0103"],
        "a low reviewer of a trivial diff runs"
    );
    assert!(
        cancels[0].1.contains("breaks the item's reviewer plan"),
        "{}",
        cancels[0].1
    );
}

/// A spawn 1.6.3 stored records no mode: its contract's words tell what it
/// was issued, and where nothing tells only the model policy holds a reviewer.
#[tokio::test]
async fn a_1_6_3_spawn_is_held_to_the_contract_its_words_state() {
    let cancelled = agents_of;
    let floored = ["agt_0103", "agt_0104"];
    let sized = ["agt_0103"];
    let floor = reviewer_cancels(true, Some((FLOORED_1_6_3, None))).await;
    assert_eq!(cancelled(floor), floored, "1.6.3 issued a floor");
    let rubric = reviewer_cancels(false, Some((SIZED_1_6_3, None))).await;
    assert_eq!(cancelled(rubric), sized, "1.6.3 issued the rubric");
    let unknown = reviewer_cancels(false, Some(("contract", None))).await;
    assert!(
        cancelled(unknown).is_empty(),
        "over-cap reviewer is clamped"
    );
    // No spawn: the over-cap reviewer cannot be held to its stage, so it is cancelled.
    let unissued = reviewer_cancels(false, None).await;
    assert_eq!(cancelled(unissued), ["agt_0105"]);
    let both = format!("{FLOORED_1_6_3}{SIZED_1_6_3}");
    let ambiguous = reviewer_cancels(false, Some((&both, None))).await;
    // CR-35: contradicting words tell nothing, so the over-cap reviewer is never clamped.
    assert_eq!(
        cancelled(ambiguous),
        ["agt_0103", "agt_0105"],
        "contradicting words tell nothing"
    );
}

/// A reviewer a lead's worker spawns is held to the contract the lead was
/// issued, found up the recorded delegations.
#[tokio::test]
async fn a_delegate_s_reviewer_is_held_to_its_lead_s_issued_contract() {
    use archon_core::model::ModelChoice;
    let mut config = Config::default();
    config.models.max_effort = Some(Effort::High);
    let harness = Harness::with(config, None).await;
    let repo = tempfile::tempdir().unwrap();
    let stage = running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    {
        let mut store = harness.ctx.store.lock().await;
        let run = store.run(&stage.run).unwrap();
        let mut item = store.item(&run.item).unwrap();
        item.model_plan.legacy_mut().0.insert(
            "implement.review".into(),
            vec![ModelChoice {
                model: ModelRef::new(ALLOWED.0, ALLOWED.1),
                effort: Effort::Medium,
                tier: None,
            }],
        );
        store.update_item(&item).unwrap();
    }
    link_common::issued_spawn(&harness.ctx, &stage, "contract", Some("floor")).await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    for (id, parent, role, effort) in [
        (CHILD, STAGE, "worker", "medium"),
        (GRANDCHILD, CHILD, "reviewer", "medium"),
        (GREAT_GRANDCHILD, CHILD, "reviewer", "low"),
    ] {
        let mut agent = agents.set(id, "running");
        agent["role"] = json!(role);
        agent["config"] = json!({"effort": effort});
        agents.0.lock().unwrap().insert(id.to_owned(), agent);
        push(&harness, created(id, parent, ALLOWED), keys::CURSOR_FLEET).await;
    }
    pump.abort();
    let cancels = harness.fake.received_named("cancel");
    let cancelled: Vec<&str> = cancels
        .iter()
        .map(|c| c["agent"].as_str().unwrap())
        .collect();
    assert_eq!(
        cancelled,
        [GREAT_GRANDCHILD],
        "the lead's floor, not the config's rubric"
    );
}

/// With one model allowed and no reviewer plan, a reviewer on the lead's own
/// model, as its contract advises, runs; one sent to another model does not.
#[tokio::test]
async fn a_reviewer_on_the_only_allowed_model_is_kept() {
    let mut config = Config::default();
    config.models.allow = vec![ModelRef::new(ALLOWED.0, ALLOWED.1)];
    config.models.max_effort = Some(Effort::Medium);
    let harness = Harness::with(config, None).await;
    let repo = tempfile::tempdir().unwrap();
    running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    let (agents, pump) = running_pump(&harness).await;
    harness.fake.set_default("cancel", Scripted::ok());
    for (id, model) in [(CHILD, ALLOWED), (CHILD_2, DENIED)] {
        let mut agent = agents.set(id, "running");
        agent["role"] = json!("reviewer");
        reviewing(&agents, &mut agent);
        agent["config"] = json!({"effort": "medium"});
        agents.0.lock().unwrap().insert(id.to_owned(), agent);
        push(&harness, created(id, STAGE, model), keys::CURSOR_FLEET).await;
    }
    pump.abort();
    let cancels = cancelled(&harness);
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0].0, CHILD_2);
    assert!(cancels[0].1.contains("is not allowed"), "{}", cancels[0].1);
    assert_eq!(harness.kv(&format!("link_unchecked_{CHILD}")).await, None);
}

/// The end of an orchestrator turn has the mirrors checked: a write made in
/// that turn is undone at once, not at the next item or operator message.
#[tokio::test]
async fn an_orchestrator_turn_end_undoes_a_write_into_a_mirror() {
    let harness = Harness::new().await;
    let (_agents, pump) = running_pump(&harness).await;
    let repo = harness.dir.path().canonicalize().unwrap().join("alpha");
    std::fs::create_dir_all(&repo).unwrap();
    crate::common::init_repo(&repo);
    link_common::cancelled_item(&harness.ctx, &repo).await;
    mirror::sync_all(&harness.ctx).await.unwrap();
    let readme =
        mirror::mirrors_root(&harness.ctx.paths.orchestrator_workspace).join("alpha/README.md");
    crate::common::writable_again(readme.parent().unwrap());
    std::fs::write(&readme, "the orchestrator's edit\n").unwrap();
    mirror::refresh_requested(&harness.ctx).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&readme).unwrap(),
        "the orchestrator's edit\n",
        "nothing asked for a pass yet"
    );

    orch(&harness, completed()).await;
    mirror::refresh_requested(&harness.ctx).await.unwrap();
    pump.abort();
    assert_eq!(std::fs::read_to_string(&readme).unwrap(), "demo\n");
    let notes = harness.system_notes().await;
    assert!(
        notes.iter().any(|note| note.contains("changed README.md")),
        "{notes:?}"
    );
}

/// A catalog read that fails while a child is checked clears the link's
/// aliases: the child's model and the policy it meets keep one read of them.
#[tokio::test]
async fn a_child_on_an_allowed_alias_runs_though_the_aliases_clear_mid_check() {
    let mut config = Config::default();
    config.models.allow = vec![ModelRef::new(ALIAS.0, ALIAS.1)];
    let harness = Harness::with(config, None).await;
    let repo = tempfile::tempdir().unwrap();
    running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    let (agents, pump) = running_pump(&harness).await;
    alias_allowed(&harness);
    harness.fake.set_default("cancel", Scripted::ok());
    let mut agent = agents.set(CHILD, "running");
    agent["role"] = json!("worker");
    agent["config"] = json!({"effort": "medium"});
    agents.0.lock().unwrap().insert(CHILD.to_owned(), agent);
    let (link, table) = (Arc::clone(&harness.ctx.aether), agents.clone());
    harness.fake.set_responder(
        "get_agent",
        Arc::new(move |cmd| {
            let generation = link.generation().unwrap();
            link.install_aliases(generation, Default::default())
                .unwrap();
            match table.get(cmd["id"].as_str().unwrap_or_default()) {
                Some(agent) => Scripted::reply("agent", agent),
                None => Scripted::refuse("not_found", "no such agent"),
            }
        }),
    );
    push(&harness, created(CHILD, STAGE, ALIAS), keys::CURSOR_FLEET).await;
    pump.abort();

    assert!(
        harness.ctx.aether.aliases().is_empty(),
        "the aliases cleared"
    );
    assert_eq!(cancelled(&harness), [], "the allowed child runs");
}

/// A started daemon holds no aliases until a catalog read: a child is
/// checked under a fresh read of them, so an allowlist naming the alias of
/// the model it reports by its canonical id lets it run.
#[tokio::test]
async fn a_child_checked_before_any_catalog_read_meets_the_policy_by_canonical_ids() {
    let mut config = Config::default();
    config.models.allow = vec![ModelRef::new(ALIAS.0, ALIAS.1)];
    let harness = Harness::with(config, None).await;
    let repo = tempfile::tempdir().unwrap();
    running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    let (agents, pump) = running_pump(&harness).await;
    assert!(
        harness.ctx.aether.aliases().is_empty(),
        "as after a reconnect"
    );
    answer_alias(&harness);
    harness.fake.set_default("cancel", Scripted::ok());
    let mut agent = agents.set(CHILD, "running");
    agent["role"] = json!("worker");
    agent["config"] = json!({"effort": "medium"});
    agents.0.lock().unwrap().insert(CHILD.to_owned(), agent);
    push(&harness, created(CHILD, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    pump.abort();

    assert_eq!(cancelled(&harness), [], "the allowed child runs");
    let alias = ModelRef::new(ALIAS.0, ALIAS.1);
    assert!(
        harness.ctx.aether.aliases().contains_key(&alias),
        "the read installed the aliases"
    );
}

/// A read that lists no configured model is an outage, not a catalog without
/// aliases: the child is checked under the last ones and they stay installed.
#[tokio::test]
async fn a_catalog_with_no_configured_model_keeps_the_last_aliases_for_a_child() {
    let mut config = Config::default();
    config.models.allow = vec![ModelRef::new(ALIAS.0, ALIAS.1)];
    let harness = Harness::with(config, None).await;
    let repo = tempfile::tempdir().unwrap();
    running_stage(&harness.ctx, repo.path(), STAGE, STAGE_TASK).await;
    let (agents, pump) = running_pump(&harness).await;
    alias_allowed(&harness);
    harness
        .fake
        .set_default("list_models", Scripted::reply("models", json!([])));
    harness.fake.set_default("cancel", Scripted::ok());
    let mut agent = agents.set(CHILD, "running");
    agent["role"] = json!("worker");
    agent["config"] = json!({"effort": "medium"});
    agents.0.lock().unwrap().insert(CHILD.to_owned(), agent);
    push(&harness, created(CHILD, STAGE, ALLOWED), keys::CURSOR_FLEET).await;
    pump.abort();

    assert!(
        !harness.fake.received_named("list_models").is_empty(),
        "the watchdog read the catalog"
    );
    assert_eq!(cancelled(&harness), [], "the allowed child runs");
    let alias = ModelRef::new(ALIAS.0, ALIAS.1);
    assert!(harness.ctx.aether.aliases().contains_key(&alias));
}
