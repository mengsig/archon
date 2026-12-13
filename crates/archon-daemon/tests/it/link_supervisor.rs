//! The orchestrator supervisor against the fake aetherd: creation keys,
//! reuse, wake, restart, adopting successors, revival backoff, and
//! operator messages.

use crate::link_common;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archon_aether::fake::{self, Scripted};
use archon_core::aether_ids::AetherQuestionRef;
use archon_core::autonomy::{Directive, DirectiveSource};
use archon_core::config::Config;
use archon_core::error::ArchonError;
use archon_core::id::{FeedItemId, QuestionId};
use archon_core::lesson::{LessonDraft, LessonKind, LessonPatch};
use archon_core::notify::{AnswerVia, FeedEntry, NotificationKind, Question};
use archon_core::protocol::{ClientKind, Reply, Request};
use archon_daemon::engine_login::LoginCause;
use archon_daemon::triggers::{self, TriggerEvent};
use archon_daemon::{handlers, mirror, supervisor};
use archon_queue::store::keys;
use link_common::{Harness, WAIT, agent_id};
use serde_json::{Value, json};

const ORCH: &str = "agt_0001";
const ORCH_2: &str = "agt_0002";
const ORCH_3: &str = "agt_0003";
/// `kv`: the orchestrators Archon replaced, and whether their sweep is owed.
const RETIRED_KEY: &str = "orchestrator_retired";

/// The replaced orchestrators on record, each with whether what it left
/// running is still to be cancelled.
async fn retired(harness: &Harness) -> Vec<(String, bool)> {
    let raw = harness.kv(RETIRED_KEY).await.unwrap_or_else(|| "[]".into());
    let record: Vec<Value> = serde_json::from_str(&raw).expect("the record is a list");
    let entry = |retired: &Value| {
        let agent = retired["agent"].as_str().expect("an agent id").to_owned();
        (agent, retired["owed"].as_bool().expect("owed or not"))
    };
    record.iter().map(entry).collect()
}

fn owed(agent: &str) -> (String, bool) {
    (agent.to_owned(), true)
}

fn swept_already(agent: &str) -> (String, bool) {
    (agent.to_owned(), false)
}

fn agent_in(id: &str, state: &str) -> Value {
    let mut agent = fake::agent(id, None);
    agent["role"] = json!(supervisor::ORCHESTRATOR_ROLE);
    agent["status"] = json!({ "state": state });
    agent
}

/// How far ahead the deferred revival is scheduled.
fn next_revival_in(harness: &Harness) -> Duration {
    let at = harness
        .ctx
        .supervisor
        .next_revival()
        .expect("a revival is scheduled");
    (at - archon_core::now()).to_std().unwrap_or_default()
}

/// `get_agent` answers from a table the test edits as agents change state.
fn agent_table(harness: &Harness, initial: &[(&str, &str)]) -> Arc<Mutex<HashMap<String, String>>> {
    let states: HashMap<String, String> = initial
        .iter()
        .map(|(id, state)| ((*id).to_owned(), (*state).to_owned()))
        .collect();
    let states = Arc::new(Mutex::new(states));
    let table = states.clone();
    harness.fake.set_responder(
        "get_agent",
        Arc::new(move |cmd| {
            let id = cmd["id"].as_str().unwrap_or_default();
            match table.lock().unwrap().get(id) {
                Some(state) => Scripted::reply("agent", agent_in(id, state)),
                None => Scripted::refuse("not_found", "no such agent"),
            }
        }),
    );
    states
}

async fn create_key(harness: &Harness) -> String {
    harness.fake.script(
        "create_agent",
        Scripted::reply("agent", agent_in(ORCH, "ready")),
    );
    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    let creates = harness.fake.received_named("create_agent");
    creates.last().unwrap()["idempotency_key"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn the_first_ensure_creates_the_orchestrator_under_a_store_scoped_key() {
    let harness = Harness::new().await;
    harness.connect().await;
    let mut watch = harness.ctx.supervisor.watch();
    let key = create_key(&harness).await;
    let store = supervisor::store_id(&harness.ctx).await.unwrap();
    assert_eq!(key, format!("archon-orchestrator-{store}-1"));
    assert_eq!(*watch.borrow_and_update(), Some(agent_id(ORCH)));
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH)
    );
    assert!(
        harness.system_notes().await.is_empty(),
        "a first start is not news"
    );
}

#[tokio::test]
async fn fresh_stores_never_reuse_an_orchestrator_key() {
    let first = Harness::new().await;
    first.connect().await;
    let second = Harness::new().await;
    second.connect().await;
    let (a, b) = (create_key(&first).await, create_key(&second).await);
    assert!(a.ends_with("-1") && b.ends_with("-1"), "{a} {b}");
    assert_ne!(a, b, "a fresh store must not get the old orchestrator back");
}

#[tokio::test]
async fn a_live_stored_orchestrator_is_reused_and_announced_to_the_pump() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "waiting")]);
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH));
    assert!(harness.fake.received_named("create_agent").is_empty());
    assert_eq!(
        *harness.ctx.supervisor.watch().borrow(),
        Some(agent_id(ORCH))
    );
}

#[tokio::test]
async fn a_failed_orchestrator_is_woken_and_a_cancelled_one_restarted() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let states = agent_table(&harness, &[(ORCH, "failed")]);
    harness
        .fake
        .script("wake", Scripted::reply("agent", agent_in(ORCH, "ready")));
    assert_eq!(
        supervisor::ensure_orchestrator(&harness.ctx).await.unwrap(),
        agent_id(ORCH)
    );
    assert_eq!(harness.fake.received_named("wake")[0]["agent"], ORCH);
    // It ends a turn well, so the next stop is revived at once.
    supervisor::turn_ended(&harness.ctx, Some("ready"))
        .await
        .unwrap();

    states
        .lock()
        .unwrap()
        .insert(ORCH.into(), "cancelled".into());
    harness.fake.script(
        "restart",
        Scripted::reply("agent", agent_in(ORCH_2, "ready")),
    );
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_2));
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH_2)
    );
    let notes = harness.system_notes().await;
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(
        notes[0].contains("woken") && notes[0].contains("failed"),
        "{notes:?}"
    );
    assert!(
        notes[1].contains("restarted") && notes[1].contains(ORCH_2),
        "{notes:?}"
    );
}

/// Aether restarts from a checkpoint and the tail of the transcript, which
/// may not hold what an earlier trigger stated.
#[tokio::test]
async fn a_restarted_orchestrator_is_told_its_directives_again() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let directive = Directive::new(
        "no yolo today",
        DirectiveSource::Operator,
        None,
        archon_core::now(),
    )
    .unwrap();
    {
        let mut store = harness.ctx.store.lock().await;
        store.insert_directive(&directive).unwrap();
    }
    agent_table(&harness, &[(ORCH, "cancelled")]);
    harness.fake.script(
        "restart",
        Scripted::reply("agent", agent_in(ORCH_2, "ready")),
    );
    assert!(triggers::held(&harness.ctx).await.unwrap().is_empty());
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_2));

    let held = triggers::held(&harness.ctx).await.unwrap();
    let [TriggerEvent::DirectivesRestated { reason }] = held.as_slice() else {
        panic!("held {held:?}");
    };
    assert!(reason.contains("restarted"), "{reason}");
    assert!(triggers::due(&harness.ctx).await.unwrap());
}

#[tokio::test]
async fn a_refused_wake_falls_back_to_restart() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "failed")]);
    harness.fake.script(
        "wake",
        Scripted::refuse("invalid_transition", "not wakeable"),
    );
    harness.fake.script("cancel", Scripted::ok());
    harness.fake.script(
        "restart",
        Scripted::reply("agent", agent_in(ORCH_2, "ready")),
    );
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_2));
    assert_eq!(harness.fake.received_named("restart").len(), 1);
    // A failed agent's children outlive it, and would report to nobody.
    let received = harness.fake.received();
    let sent = |cmd: &str| received.iter().position(|c| c["cmd"] == cmd).unwrap();
    assert_eq!(received[sent("cancel")]["agent"], ORCH);
    assert!(
        sent("cancel") < sent("restart"),
        "swept before it is replaced"
    );
    // On record all the same: its children's last events are still Archon's.
    assert_eq!(retired(&harness).await, [swept_already(ORCH)]);
}

/// The replacement is not made while the old agent's children may still
/// run: the revival fails, and is tried again at the streak's pace.
#[tokio::test]
async fn a_failed_sweep_of_the_old_orchestrators_children_defers_the_revival() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "failed")]);
    harness.fake.script(
        "wake",
        Scripted::refuse("invalid_transition", "not wakeable"),
    );
    harness
        .fake
        .script("cancel", Scripted::refuse("internal", "store busy"));
    let refused = supervisor::ensure_orchestrator(&harness.ctx).await;
    assert!(
        matches!(&refused, Err(ArchonError::Aether(why)) if why.contains("store busy")),
        "{refused:?}"
    );
    assert!(harness.fake.received_named("restart").is_empty());
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH)
    );
    assert!(next_revival_in(&harness) <= supervisor::REVIVAL_BACKOFF[0]);
    let paced = deferred(&harness).await;
    assert!(paced.contains("failed"), "the next try waits: {paced}");
    assert_eq!(harness.fake.received_named("wake").len(), 1);
}

/// A restart Aether fails without refusing says nothing about whether the
/// agent can be restarted: a fresh generation would lose its conversation.
#[tokio::test]
async fn a_restart_that_merely_fails_is_retried_and_never_replaced_by_a_new_generation() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "cancelled")]);
    harness
        .fake
        .script("restart", Scripted::refuse("internal", "store busy"));
    let failed = supervisor::ensure_orchestrator(&harness.ctx).await;
    assert!(
        matches!(&failed, Err(ArchonError::Aether(why)) if why.contains("store busy")),
        "{failed:?}"
    );
    assert!(harness.fake.received_named("create_agent").is_empty());
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH)
    );

    let pause = supervisor::REVIVAL_BACKOFF[0].as_secs_f64();
    harness.rewind_backoff(pause).await;
    harness.fake.script(
        "restart",
        Scripted::reply("agent", agent_in(ORCH_2, "ready")),
    );
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_2), "the same conversation, restarted");
    assert!(harness.fake.received_named("create_agent").is_empty());
}

/// `get_agent` answers a restart chain: each agent's state and successor.
fn restart_chain(harness: &Harness, chain: &[(&str, &str, &str, Option<&str>)]) {
    let agents: HashMap<String, Value> = chain
        .iter()
        .map(|(id, role, state, successor)| {
            let mut agent = agent_in(id, state);
            agent["role"] = json!(role);
            agent["restarted_as"] = json!(successor);
            ((*id).to_owned(), agent)
        })
        .collect();
    harness.fake.set_responder(
        "get_agent",
        Arc::new(move |cmd| {
            let id = cmd["id"].as_str().unwrap_or_default();
            match agents.get(id) {
                Some(agent) => Scripted::reply("agent", agent.clone()),
                None => Scripted::refuse("not_found", "no such agent"),
            }
        }),
    );
}

fn swept(harness: &Harness) -> Vec<Value> {
    let cancels = harness.fake.received_named("cancel");
    cancels.iter().map(|cmd| cmd["agent"].clone()).collect()
}

/// A sweep Aether refuses is owed and retried, said once, and neither holds
/// the successor up nor undoes its adoption.
#[tokio::test]
async fn a_refused_sweep_is_owed_and_said_once_while_the_successor_serves() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let role = supervisor::ORCHESTRATOR_ROLE;
    restart_chain(
        &harness,
        &[
            (ORCH, role, "failed", Some(ORCH_2)),
            (ORCH_2, role, "running", None),
        ],
    );
    let mut watch = harness.ctx.supervisor.watch();
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_2));
    assert_eq!(*watch.borrow_and_update(), Some(agent_id(ORCH_2)));
    assert!(swept(&harness).is_empty(), "adoption waits for no sweep");
    assert_eq!(retired(&harness).await, [owed(ORCH)]);

    for _ in 0..2 {
        harness
            .fake
            .script("cancel", Scripted::refuse("internal", "store busy"));
        let done = supervisor::sweep_retired(&harness.ctx).await.unwrap();
        assert!(!done, "Aether has not acknowledged the sweep");
        assert_eq!(retired(&harness).await, [owed(ORCH)], "kept in the store");
        let serving = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
        assert_eq!(serving, agent_id(ORCH_2), "an owed sweep stops nothing");
    }
    let notes = harness.system_notes().await;
    let said: Vec<&String> = notes.iter().filter(|n| n.contains("store busy")).collect();
    assert_eq!(said.len(), 1, "a failing sweep is said once: {notes:?}");
    assert!(
        said[0].contains(ORCH) && said[0].contains("keeps retrying"),
        "{said:?}"
    );

    harness.fake.script("cancel", Scripted::ok());
    assert!(supervisor::sweep_retired(&harness.ctx).await.unwrap());
    assert_eq!(swept(&harness), [ORCH, ORCH, ORCH], "retried, then done");
    assert_eq!(retired(&harness).await, [swept_already(ORCH)]);
    let notes = harness.system_notes().await;
    assert!(
        notes.last().unwrap().contains("Cancelled what"),
        "{notes:?}"
    );

    // Nothing is owed any more: an unscripted `cancel` would be refused.
    assert!(supervisor::sweep_retired(&harness.ctx).await.unwrap());
    assert_eq!(swept(&harness).len(), 3);
    let adopted = notes
        .iter()
        .filter(|n| n.contains("was restarted in Aether"));
    assert_eq!(adopted.count(), 1, "adopted once: {notes:?}");
}

/// Aether restarted the orchestrator more than once while Archon was away:
/// each generation left behind has children that would report to nobody.
#[tokio::test]
async fn every_retired_generation_of_a_restart_chain_is_swept() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let role = supervisor::ORCHESTRATOR_ROLE;
    restart_chain(
        &harness,
        &[
            (ORCH, role, "failed", Some(ORCH_2)),
            (ORCH_2, role, "failed", Some(ORCH_3)),
            (ORCH_3, role, "running", None),
        ],
    );
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_3));
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH_3)
    );
    assert_eq!(retired(&harness).await, [owed(ORCH), owed(ORCH_2)]);

    // The first sweep fails; the second generation's is made all the same.
    harness
        .fake
        .script("cancel", Scripted::refuse("internal", "store busy"));
    harness.fake.script("cancel", Scripted::ok());
    assert!(!supervisor::sweep_retired(&harness.ctx).await.unwrap());
    assert_eq!(swept(&harness), [ORCH, ORCH_2]);
    assert_eq!(retired(&harness).await, [owed(ORCH), swept_already(ORCH_2)]);

    harness.fake.script("cancel", Scripted::ok());
    assert!(supervisor::sweep_retired(&harness.ctx).await.unwrap());
    assert_eq!(swept(&harness), [ORCH, ORCH_2, ORCH], "never the successor");
    assert_eq!(
        retired(&harness).await,
        [swept_already(ORCH), swept_already(ORCH_2)]
    );
}

/// A successor that is no orchestrator ends the chain before it, and the
/// agent that stays in charge keeps its children.
#[tokio::test]
async fn the_orchestrator_left_in_charge_of_a_restart_chain_is_never_swept() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let role = supervisor::ORCHESTRATOR_ROLE;
    restart_chain(
        &harness,
        &[
            (ORCH, role, "cancelled", Some(ORCH_2)),
            (ORCH_2, role, "running", Some(ORCH_3)),
            (ORCH_3, "worker", "running", None),
        ],
    );
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_2));
    harness.fake.script("cancel", Scripted::ok());
    assert!(supervisor::sweep_retired(&harness.ctx).await.unwrap());
    assert_eq!(swept(&harness), [ORCH]);
    assert_eq!(retired(&harness).await, [swept_already(ORCH)]);
}

/// An adoption that stopped before the stored id changed leaves the old
/// agent both in charge and on record: its sweep waits for the switch.
#[tokio::test]
async fn an_owed_sweep_never_cancels_the_orchestrator_still_in_charge() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let record = json!([{"agent": ORCH, "at": archon_core::now(), "owed": true}]);
    harness.set_kv(RETIRED_KEY, &record.to_string()).await;

    let done = supervisor::sweep_retired(&harness.ctx).await.unwrap();
    assert!(!done, "still owed once the switch is made");
    assert!(swept(&harness).is_empty());
    assert_eq!(retired(&harness).await, [owed(ORCH)]);
}

/// Aether restarts an agent as often as it is asked to: no length of chain
/// leaves Archon without its orchestrator.
#[tokio::test]
async fn a_long_restart_chain_is_followed_to_its_end() {
    const RESTARTS: usize = 40;
    let harness = Harness::new().await;
    harness.connect().await;
    let ids: Vec<String> = (1..=RESTARTS + 1).map(|n| format!("agt_{n:04}")).collect();
    harness.set_kv(keys::ORCHESTRATOR_AGENT, &ids[0]).await;
    let role = supervisor::ORCHESTRATOR_ROLE;
    let chain: Vec<(&str, &str, &str, Option<&str>)> = ids
        .iter()
        .enumerate()
        .map(|(at, id)| match ids.get(at + 1) {
            Some(next) => (id.as_str(), role, "cancelled", Some(next.as_str())),
            None => (id.as_str(), role, "running", None),
        })
        .collect();
    restart_chain(&harness, &chain);

    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(&ids[RESTARTS]));
    let record = retired(&harness).await;
    assert_eq!(record.len(), RESTARTS, "every generation left behind");
    assert!(record.iter().all(|(_, owed)| *owed), "{record:?}");
    assert_eq!(record[0].0, ids[0]);
}

/// Aether forgot the end of the chain only: the orchestrator is the last
/// agent it still knows, and what the earlier ones left running is owed.
#[tokio::test]
async fn a_successor_aether_forgot_ends_the_chain_without_losing_its_sweeps() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    harness.set_kv(keys::ORCHESTRATOR_GENERATION, "1").await;
    let role = supervisor::ORCHESTRATOR_ROLE;
    restart_chain(
        &harness,
        &[
            (ORCH, role, "cancelled", Some(ORCH_2)),
            (ORCH_2, role, "running", Some(ORCH_3)),
        ],
    );
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_2));
    assert_eq!(retired(&harness).await, [owed(ORCH)]);
    assert!(harness.fake.received_named("create_agent").is_empty());
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_GENERATION).await.as_deref(),
        Some("1"),
        "no fresh generation"
    );
}

/// A restart never leads back to an agent, so a chain that does is Aether
/// answering wrongly: nothing is adopted and nothing is cancelled.
#[tokio::test]
async fn a_restart_chain_that_loops_is_refused_and_changes_nothing() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let role = supervisor::ORCHESTRATOR_ROLE;
    restart_chain(
        &harness,
        &[
            (ORCH, role, "cancelled", Some(ORCH_2)),
            (ORCH_2, role, "cancelled", Some(ORCH)),
        ],
    );
    let refused = supervisor::ensure_orchestrator(&harness.ctx).await;
    assert!(
        matches!(&refused, Err(ArchonError::Protocol(why)) if why.contains("lead back")),
        "{refused:?}"
    );
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH)
    );
    assert_eq!(harness.kv(RETIRED_KEY).await, None);
    assert!(swept(&harness).is_empty());
}

#[tokio::test]
async fn a_successor_left_by_restart_is_followed_not_restarted_again() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let mut old = agent_in(ORCH, "cancelled");
    old["restarted_as"] = json!(ORCH_2);
    harness
        .fake
        .script("get_agent", Scripted::reply("agent", old));
    harness.fake.script(
        "get_agent",
        Scripted::reply("agent", agent_in(ORCH_2, "running")),
    );
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_2));
    assert!(harness.fake.received_named("restart").is_empty());
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH_2)
    );
    harness.fake.script("cancel", Scripted::ok());
    assert!(supervisor::sweep_retired(&harness.ctx).await.unwrap());
    assert_eq!(swept(&harness), [ORCH], "the old agent's children only");
}

/// A record no version of Archon can read must not cost the orchestrator:
/// it is reset, and the operator is told what the reset loses.
#[tokio::test]
async fn an_unreadable_record_of_replaced_orchestrators_is_reset_and_reported() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    harness.set_kv(RETIRED_KEY, "{not a list").await;
    let role = supervisor::ORCHESTRATOR_ROLE;
    restart_chain(
        &harness,
        &[
            (ORCH, role, "failed", Some(ORCH_2)),
            (ORCH_2, role, "running", None),
        ],
    );
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_2));
    assert_eq!(retired(&harness).await, [owed(ORCH)], "readable again");
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "{blockers:?}");
    assert!(
        blockers[0].contains("was reset") && blockers[0].contains("{not a list"),
        "{blockers:?}"
    );

    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "said once: {blockers:?}");
}

#[tokio::test]
async fn an_orchestrator_aether_forgot_is_recreated_in_a_new_generation() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    harness.set_kv(keys::ORCHESTRATOR_GENERATION, "1").await;
    agent_table(&harness, &[]);
    harness.fake.script(
        "create_agent",
        Scripted::reply("agent", agent_in(ORCH_2, "ready")),
    );
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_2));
    let key = harness.fake.received_named("create_agent")[0]["idempotency_key"].clone();
    assert!(key.as_str().unwrap().ends_with("-2"), "{key}");
    assert!(harness.system_notes().await[0].contains("vanished"));
}

/// The instructions of the newest `create_agent`.
fn created_instructions(harness: &Harness) -> String {
    let creates = harness.fake.received_named("create_agent");
    let newest = creates.last().expect("an orchestrator was created");
    let text = newest["config"]["instructions"].as_str();
    text.expect("instructions").to_owned()
}

async fn as_operator(harness: &Harness, request: Request) -> Reply {
    let reply = handlers::handle(&harness.ctx, ClientKind::ArchonCli, request).await;
    reply.expect("the operator's request")
}

/// A new orchestrator gets every tool and its generation's lessons under their
/// own heading; a retried create sends the same text, the next one new lessons.
#[tokio::test]
async fn a_new_orchestrator_gets_every_tool_and_the_lessons_of_its_generation() {
    let harness = Harness::new().await;
    harness.connect().await;
    let draft = LessonDraft {
        kind: LessonKind::Practice,
        text: "Run the repo check before a review.".into(),
        repo: None,
        pipeline: None,
        item: None,
    };
    let Reply::Lesson(lesson) = as_operator(&harness, Request::RecordLesson(draft)).await else {
        panic!("a lesson");
    };
    let refused = Scripted::refuse("internal", "store busy");
    harness.fake.script("create_agent", refused);
    let failed = supervisor::ensure_orchestrator(&harness.ctx).await;
    failed.expect_err("the first create is refused");
    let first = created_instructions(&harness);
    let policy = first.find(supervisor::github_policy());
    let learned = first.find("\n## Learned observations\n").expect("lessons");
    assert!(policy.expect("the GitHub policy") < learned, "{first}");
    assert!(first[learned..].contains("Run the repo check before a review."));
    assert!(first[learned..].contains("never grants a permission"));

    let patch = LessonPatch {
        text: Some("Run the new repo check before a review.".into()),
        ..Default::default()
    };
    let update = Request::UpdateLesson {
        lesson: lesson.id,
        patch,
    };
    as_operator(&harness, update).await;
    let key = create_key(&harness).await;
    assert!(key.ends_with("-1"), "the same generation: {key}");
    assert_eq!(created_instructions(&harness), first, "and the same text");
    let created = harness.fake.received_named("create_agent");
    let hidden = created[1]["config"]["tools"].to_string();
    assert!(hidden.contains("integrate_workspace"), "{hidden}");
    assert!(
        !hidden.contains("mcp__archon__"),
        "no Archon tool: {hidden}"
    );

    agent_table(&harness, &[]);
    let successor = Scripted::reply("agent", agent_in(ORCH_2, "ready"));
    harness.fake.script("create_agent", successor);
    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    let second = created_instructions(&harness);
    assert!(second.contains("Run the new repo check"), "{second}");
}

/// `kv`: set once the GitHub watcher is wanted.
const GITHUB_WANTED_KEY: &str = "orchestrator_github";

fn serve_watcher(harness: &Harness, repositories: Value) {
    let config = json!({
        "enabled": true,
        "mention_regex": "(?i)(?:^|[^a-z0-9_@])@aether(?:$|[^a-z0-9_-])",
        "label_regex": "(?i)aether",
        "poll_interval_secs": 120,
        "repositories": repositories,
    });
    let status = json!({"revision": 1, "config": config, "repositories": []});
    harness.fake.set_responder(
        "get_github_watcher",
        Arc::new(move |_| Scripted::reply("github_watcher", status.clone())),
    );
}

/// Each create attempt is refused, so every attempt shows its own text.
async fn refused_create(harness: &Harness) -> String {
    let refused = Scripted::refuse("internal", "store busy");
    harness.fake.script("create_agent", refused);
    let failed = supervisor::ensure_orchestrator(&harness.ctx).await;
    failed.expect_err("the create is refused");
    created_instructions(harness)
}

/// No GitHub request reaches an orchestrator while nothing is watched, so
/// none pays for the policy until the watcher is wanted.
#[tokio::test]
async fn an_orchestrator_gets_the_github_policy_only_once_the_watcher_is_wanted() {
    let harness = Harness::new().await;
    harness.connect().await;
    serve_watcher(&harness, json!([]));
    let unwatched = refused_create(&harness).await;
    assert!(!unwatched.contains("## GitHub requests"), "{unwatched}");
    assert_eq!(harness.kv(GITHUB_WANTED_KEY).await, None);

    supervisor::want_github_policy(&harness.ctx).await.unwrap();
    let wanted = refused_create(&harness).await;
    assert!(wanted.contains(supervisor::github_policy()), "{wanted}");
    assert!(wanted.len() >= unwatched.len() + 3 * 1024);
}

/// An installation that watched before this was recorded keeps the policy,
/// as does one whose watcher cannot be read; both are then recorded.
#[tokio::test]
async fn a_watcher_with_repositories_or_unread_keeps_the_github_policy() {
    let watching = Harness::new().await;
    watching.connect().await;
    let repository = json!({"repository": "o/r", "enabled": false, "agent": ORCH,
                            "dispatch": {"mode": "fixed"}});
    serve_watcher(&watching, json!([repository]));
    let text = refused_create(&watching).await;
    assert!(text.contains(supervisor::github_policy()), "{text}");
    assert_eq!(watching.kv(GITHUB_WANTED_KEY).await.as_deref(), Some("1"));

    let unread = Harness::new().await;
    unread.connect().await;
    let text = refused_create(&unread).await;
    assert!(text.contains(supervisor::github_policy()), "{text}");
    assert_eq!(unread.kv(GITHUB_WANTED_KEY).await.as_deref(), Some("1"));
}

/// An orchestrator stuck `failed` by a transient engine error.
fn failing_orchestrator(harness: &Harness) -> Arc<Mutex<HashMap<String, String>>> {
    failing_orchestrator_on(harness, "claude-code")
}

/// As [`failing_orchestrator`], running a model of `provider`.
fn failing_orchestrator_on(
    harness: &Harness,
    provider: &'static str,
) -> Arc<Mutex<HashMap<String, String>>> {
    failing_orchestrator_with(harness, provider, "Failed to refresh OAuth token")
}

/// As [`failing_orchestrator_on`], each failure saying `error`.
fn failing_orchestrator_with(
    harness: &Harness,
    provider: &'static str,
    error: &'static str,
) -> Arc<Mutex<HashMap<String, String>>> {
    let states = agent_table(harness, &[]);
    let table = states.clone();
    harness.fake.set_responder(
        "get_agent",
        Arc::new(move |cmd| {
            let id = cmd["id"].as_str().unwrap_or_default();
            let Some(state) = table.lock().unwrap().get(id).cloned() else {
                return Scripted::refuse("not_found", "no such agent");
            };
            let mut agent = agent_in(id, &state);
            agent["model"]["provider"] = json!(provider);
            if state == "failed" {
                agent["status"]["error"] = json!(error);
            }
            Scripted::reply("agent", agent)
        }),
    );
    states.lock().unwrap().insert(ORCH.into(), "failed".into());
    harness.fake.set_responder(
        "wake",
        Arc::new(move |cmd| {
            let id = cmd["agent"].as_str().unwrap_or_default();
            let mut agent = agent_in(id, "ready");
            agent["model"]["provider"] = json!(provider);
            Scripted::reply("agent", agent)
        }),
    );
    states
}

async fn deferred(harness: &Harness) -> String {
    let err = supervisor::ensure_orchestrator(&harness.ctx)
        .await
        .unwrap_err();
    let ArchonError::Unavailable(reason) = err else {
        panic!("a deferred revival is unavailable, got {err}");
    };
    reason
}

#[tokio::test]
async fn a_failing_orchestrator_is_revived_with_growing_pauses_and_never_given_up() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let states = failing_orchestrator(&harness);
    let wakes = || harness.fake.received_named("wake").len();

    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(wakes(), 1, "the first revival of a streak is immediate");
    for (revival, pause) in supervisor::REVIVAL_BACKOFF.iter().take(4).enumerate() {
        let reason = deferred(&harness).await;
        assert!(reason.contains("archon orchestrator restart"), "{reason}");
        assert!(reason.contains("Archon revives it again in "), "{reason}");
        assert_eq!(wakes(), revival + 1, "nothing is woken before it is due");
        let ahead = next_revival_in(&harness);
        assert!(
            ahead <= *pause && ahead + Duration::from_secs(2) > *pause,
            "{ahead:?}"
        );
        harness.rewind_backoff(pause.as_secs_f64()).await;
        supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
        assert_eq!(wakes(), revival + 2);
    }
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "told once per streak: {blockers:?}");
    // The engine's words are never echoed; only their class is.
    assert!(blockers[0].contains("(unclassified)"), "{blockers:?}");
    assert!(!blockers[0].contains("OAuth token"), "{blockers:?}");
    assert!(
        blockers[0].contains("Run `archon orchestrator restart`"),
        "Aether could not say the engine is logged out: {blockers:?}"
    );
    let woken = harness.system_notes().await;
    assert_eq!(woken.len(), 2, "quiet once the Blocker is up: {woken:?}");

    // The transient error clears: a good turn ends the streak.
    states.lock().unwrap().insert(ORCH.into(), "ready".into());
    supervisor::turn_ended(&harness.ctx, Some("ready"))
        .await
        .unwrap();
    assert!(
        harness
            .system_notes()
            .await
            .last()
            .unwrap()
            .contains("working again")
    );
    assert_eq!(harness.ctx.supervisor.next_revival(), None);
    states.lock().unwrap().insert(ORCH.into(), "failed".into());
    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(wakes(), 6, "a new streak starts without a pause");
}

/// An orchestrator whose engine is logged out gets the login step, since a
/// restart would fail the same way. The failed agent's engine counts, not
/// the configured model's (claude-code here, and logged in).
#[tokio::test]
async fn a_streak_caused_by_a_logged_out_engine_names_the_login_step() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    assert_eq!(
        harness.ctx.config.orchestrator.model.provider,
        "claude-code"
    );
    failing_orchestrator_on(&harness, "codex");
    let logins = json!([
        {"provider": "codex", "configured": false, "program": "codex"},
        {"provider": "claude-code", "configured": true, "program": "claude"},
    ]);
    harness
        .fake
        .set_default("auth_status", Scripted::reply("auth", logins));

    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    for pause in supervisor::REVIVAL_BACKOFF.iter().take(2) {
        harness.rewind_backoff(pause.as_secs_f64()).await;
        supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    }
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "told once per streak: {blockers:?}");
    assert!(
        blockers[0]
            .contains("codex is not logged in: run `codex` once (or choose a `claude-code` model)"),
        "{blockers:?}"
    );
    assert!(
        !blockers[0].contains("orchestrator restart"),
        "{blockers:?}"
    );
    assert_eq!(harness.fake.received_named("auth_status").len(), 1);
}

/// An orchestrator whose engine refuses its login holds that engine, as a
/// stage's would: one alert for the outage, not one per wake, and no
/// separate "keeps failing" blocker.
#[tokio::test]
async fn an_orchestrator_failing_to_authenticate_alerts_once_and_holds_its_engine() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    failing_orchestrator_with(
        &harness,
        "claude-code",
        "claude-code failed: Failed to authenticate. API Error: 401",
    );

    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    for pause in supervisor::REVIVAL_BACKOFF.iter().take(3) {
        harness.rewind_backoff(pause.as_secs_f64()).await;
        supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    }
    assert_eq!(
        harness.fake.received_named("wake").len(),
        4,
        "revival goes on"
    );
    assert!(
        harness.ctx.engines.is_held("claude-code"),
        "stage dispatch pauses too"
    );
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "one alert per outage: {blockers:?}");
    assert!(
        blockers[0].contains("Engine `claude-code` cannot log in"),
        "{blockers:?}"
    );
    assert!(blockers[0].contains("claude /login"), "{blockers:?}");
}

/// A revival Aether refuses for the engine's refused login holds the engine
/// with one alert, though the dead agent's own error named no login.
#[tokio::test]
async fn an_orchestrator_revival_refused_on_its_login_holds_its_engine() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "failed")]);
    let refused = "claude-code failed: Failed to authenticate: OAuth session expired and could \
                   not be refreshed";
    harness.fake.script(
        "wake",
        Scripted::refuse("invalid_transition", "not wakeable"),
    );
    harness.fake.script("cancel", Scripted::ok());
    harness
        .fake
        .script("restart", Scripted::refuse("internal", refused));

    let revived = supervisor::ensure_orchestrator(&harness.ctx).await;
    assert!(revived.is_err(), "the revival fails: {revived:?}");
    assert!(harness.ctx.engines.is_held("claude-code"));
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "one alert per outage: {blockers:?}");
    assert!(blockers[0].contains("claude /login"), "{blockers:?}");
}

/// A wake Aether refuses on the engine's login holds the engine and is not
/// followed by a restart, which the same login would refuse.
#[tokio::test]
async fn an_orchestrator_wake_refused_on_its_login_holds_its_engine_and_restarts_nothing() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "failed")]);
    let refused =
        "model error from claude-code/opus: Failed to authenticate. token=sk-ant-oat01-secret";
    harness
        .fake
        .script("wake", Scripted::refuse("internal", refused));

    let revived = supervisor::ensure_orchestrator(&harness.ctx).await;
    let error = revived.expect_err("the revival fails").to_string();
    assert!(
        !error.contains("sk-ant"),
        "the returned error is redacted: {error}"
    );
    assert!(harness.ctx.engines.is_held("claude-code"));
    assert!(harness.fake.received_named("restart").is_empty());
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "one alert per outage: {blockers:?}");
    assert!(!blockers[0].contains("sk-ant"), "{blockers:?}");
}

/// Every orchestrator wake, restart and new generation Aether refuses on the
/// engine's login, under each code its client maps to its own error variant,
/// holds the engine: one redacted alert, no replacement, no failed item.
#[tokio::test]
async fn every_revival_step_refused_on_its_login_holds_its_engine_under_any_code() {
    const AUTH: &str = "claude-code failed: Failed to authenticate. token=sk-ant-oat01-secret";
    const LEGACY: &str = "model error from claude-code/opus: Failed to authenticate. 401";
    let not_wakeable = || Scripted::refuse("invalid_transition", "not wakeable");
    let gone = || Scripted::refuse("not_found", "no checkpoint");
    let codes = [
        "invalid_argument",
        "invalid_transition",
        "not_found",
        "internal",
        "unavailable",
    ];
    // (the step refused on the login, the dead agent's state, its code, text)
    let mut cases: Vec<(&str, &str, &str, &str)> = Vec::new();
    for code in codes {
        cases.push(("wake", "failed", code, AUTH));
        cases.push(("restart", "failed", code, AUTH));
        cases.push(("restart", "cancelled", code, LEGACY));
        cases.push(("create_agent", "failed", code, AUTH));
    }
    for (step, state, code, text) in cases {
        let harness = Harness::new().await;
        harness.connect().await;
        harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
        agent_table(&harness, &[(ORCH, state)]);
        harness.fake.script("cancel", Scripted::ok());
        let refused = || Scripted::refuse(code, text);
        let wake = if step == "wake" {
            refused()
        } else {
            not_wakeable()
        };
        harness.fake.script("wake", wake);
        let restart = if step == "restart" { refused() } else { gone() };
        harness.fake.script("restart", restart);
        harness.fake.script("create_agent", refused());
        let case = format!("{step} refused {code} on a {state} orchestrator");

        let revived = supervisor::ensure_orchestrator(&harness.ctx).await;
        let error = revived.expect_err(&case).to_string();
        assert!(!error.contains("sk-ant"), "{case}: redacted: {error}");
        assert!(harness.ctx.engines.is_held("claude-code"), "{case}: held");
        let after = |cmd: &str| harness.fake.received_named(cmd).len();
        match step {
            "wake" => assert_eq!((after("restart"), after("create_agent")), (0, 0), "{case}"),
            "restart" => assert_eq!(after("create_agent"), 0, "{case}: not replaced"),
            _ => assert_eq!(after("create_agent"), 1, "{case}: tried once"),
        }
        let blockers = harness.notifications(NotificationKind::Blocker).await;
        assert_eq!(blockers.len(), 1, "{case}: one alert: {blockers:?}");
        assert!(
            blockers[0].contains("claude /login"),
            "{case}: {blockers:?}"
        );
        assert!(!blockers[0].contains("sk-ant"), "{case}: {blockers:?}");
    }
}

/// A new generation is made on the configured model, not the dead agent's:
/// its refused login holds that engine alone, and ends the revival streak
/// with no streak blocker. Its next try, with no stored agent left, creates
/// afresh and is read the same way: no second alert.
#[tokio::test]
async fn a_new_generation_refused_on_its_login_holds_its_own_engine_on_every_try() {
    const AUTH: &str = "claude-code failed: Failed to authenticate. token=sk-ant-oat01-secret";
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    assert_eq!(
        harness.ctx.config.orchestrator.model.provider,
        "claude-code"
    );
    failing_orchestrator_with(&harness, "codex", "engine died");
    // This refusal ends a streak long enough for its own "keeps failing"
    // blocker, which the outage's alert replaces.
    let streak = supervisor::Backoff {
        revivals: supervisor::REVIVALS_BEFORE_BLOCKER - 1,
        last: Some(archon_core::now() - chrono::TimeDelta::hours(1)),
        told: false,
        held: 0,
    };
    let streak = serde_json::to_string(&streak).unwrap();
    harness.set_kv("orchestrator_backoff", &streak).await;
    harness
        .fake
        .script("wake", Scripted::refuse("invalid_transition", "no"));
    harness.fake.script("cancel", Scripted::ok());
    harness
        .fake
        .script("restart", Scripted::refuse("not_found", "no checkpoint"));
    for _ in 0..2 {
        harness
            .fake
            .script("create_agent", Scripted::refuse("internal", AUTH));
    }

    let first = supervisor::ensure_orchestrator(&harness.ctx).await;
    let first = first.expect_err("the replacement is refused").to_string();
    assert!(!first.contains("sk-ant"), "redacted: {first}");
    assert!(
        harness.ctx.engines.is_held("claude-code"),
        "the creation's engine"
    );
    assert!(
        !harness.ctx.engines.is_held("codex"),
        "not the dead agent's"
    );
    assert_eq!(harness.kv(keys::ORCHESTRATOR_AGENT).await, None);
    let again = supervisor::ensure_orchestrator(&harness.ctx).await;
    let again = again.expect_err("refused again").to_string();
    assert!(!again.contains("sk-ant"), "redacted: {again}");
    assert_eq!(harness.fake.received_named("create_agent").len(), 2);
    assert!(!harness.ctx.engines.is_held("codex"));
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "one alert per outage: {blockers:?}");
    assert!(blockers[0].contains("`claude-code`"), "{blockers:?}");
    assert!(!blockers[0].contains("sk-ant"), "{blockers:?}");
}

/// Every path to a new generation (none stored yet, one Aether forgot, an
/// unfinished refresh, the operator's restart) carries a refused creation's
/// hold back: the creation's engine is held, the error comes back redacted,
/// and the outage has one alert however often it is tried.
#[tokio::test]
async fn every_new_generation_path_refused_on_its_login_holds_its_engine_once() {
    const AUTH: &str =
        "model error from claude-code/opus: Failed to authenticate. token=sk-ant-oat01-secret";
    let paths = [
        "none stored",
        "vanished",
        "unfinished refresh",
        "operator restart",
    ];
    for path in paths {
        let harness = Harness::new().await;
        harness.connect().await;
        let states = agent_table(&harness, &[]);
        if path != "none stored" {
            harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
        }
        if path == "unfinished refresh" {
            harness.set_kv(keys::ORCHESTRATOR_GENERATION, "1").await;
            harness.set_kv("orchestrator_refresh_unfinished", "1").await;
            states
                .lock()
                .unwrap()
                .insert(ORCH.into(), "cancelled".into());
        }
        if path == "operator restart" {
            states.lock().unwrap().insert(ORCH.into(), "running".into());
            harness.fake.set_default("cancel", Scripted::ok());
        }
        harness
            .fake
            .set_default("create_agent", Scripted::refuse("internal", AUTH));
        for attempt in 0..2 {
            let refused = match path {
                "operator restart" => supervisor::restart_orchestrator(&harness.ctx).await,
                _ => supervisor::ensure_orchestrator(&harness.ctx).await,
            };
            let error = refused.expect_err(path).to_string();
            assert!(!error.contains("sk-ant"), "{path} #{attempt}: {error}");
            let fixed = archon_core::engine_login::LOGIN_REFUSED;
            assert!(error.contains(fixed), "{path}: {error}");
        }
        assert_eq!(
            harness.fake.received_named("create_agent").len(),
            2,
            "{path}"
        );
        assert!(harness.ctx.engines.is_held("claude-code"), "{path}: held");
        let blockers = harness.notifications(NotificationKind::Blocker).await;
        assert_eq!(blockers.len(), 1, "{path}: one alert: {blockers:?}");
        assert!(
            blockers[0].contains("claude /login"),
            "{path}: {blockers:?}"
        );
        assert!(!blockers[0].contains("sk-ant"), "{path}: {blockers:?}");
    }
}

/// A revival that fails on what no engine answered for, though the engine
/// is held already, carries no hold: the streak's own blocker still comes.
#[tokio::test]
async fn a_revival_failing_on_no_login_carries_no_hold_though_its_engine_is_held() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "failed")]);
    let streak = supervisor::Backoff {
        revivals: supervisor::REVIVALS_BEFORE_BLOCKER - 1,
        last: Some(archon_core::now() - chrono::TimeDelta::hours(1)),
        told: false,
        held: 0,
    };
    let streak = serde_json::to_string(&streak).unwrap();
    harness.set_kv("orchestrator_backoff", &streak).await;
    let now = std::time::Instant::now();
    harness
        .ctx
        .engines
        .report("claude-code", LoginCause::WakeRefused, now);
    let locked = Scripted::refuse("internal", "the store is locked");
    harness.fake.script("wake", locked.clone());
    harness.fake.set_default("cancel", locked);

    let revived = supervisor::ensure_orchestrator(&harness.ctx).await;
    revived.expect_err("the wake is refused");
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "the streak's own: {blockers:?}");
    assert!(blockers[0].contains("stopped"), "{blockers:?}");
    assert!(blockers[0].contains("the store is locked"), "{blockers:?}");
}

/// A revival held on its engine's login at the streak's threshold posts only
/// the outage's alert, and leaves the streak's own blocker owed: the next
/// failure that is no login, past the threshold, still posts it.
#[tokio::test]
async fn a_held_revival_at_the_threshold_leaves_the_streak_blocker_owed() {
    const AUTH: &str = "claude-code failed: Failed to authenticate. token=sk-ant-oat01-secret";
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "failed")]);
    let an_hour_ago = Some(archon_core::now() - chrono::TimeDelta::hours(1));
    let streak = supervisor::Backoff {
        revivals: supervisor::REVIVALS_BEFORE_BLOCKER - 1,
        last: an_hour_ago,
        told: false,
        held: 0,
    };
    let streak = serde_json::to_string(&streak).unwrap();
    harness.set_kv("orchestrator_backoff", &streak).await;
    harness
        .fake
        .script("wake", Scripted::refuse("internal", AUTH));
    let held = supervisor::ensure_orchestrator(&harness.ctx).await;
    held.expect_err("the wake is refused on its login");
    assert!(harness.ctx.engines.is_held("claude-code"));
    let raw = harness.kv("orchestrator_backoff").await.expect("kept");
    let streak: supervisor::Backoff = serde_json::from_str(&raw).unwrap();
    assert_eq!(streak.revivals, supervisor::REVIVALS_BEFORE_BLOCKER);
    assert_eq!(streak.held, 1, "the held revival counts toward no blocker");
    assert!(!streak.told, "the outage's alert is not the streak's");
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "only the outage's: {blockers:?}");

    let due = supervisor::Backoff {
        last: an_hour_ago,
        ..streak
    };
    let due = serde_json::to_string(&due).unwrap();
    harness.set_kv("orchestrator_backoff", &due).await;
    let locked = Scripted::refuse("internal", "the store is locked");
    harness.fake.script("wake", locked.clone());
    harness.fake.set_default("cancel", locked);
    let failed = supervisor::ensure_orchestrator(&harness.ctx).await;
    failed.expect_err("the wake is refused");
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 2, "the streak's comes now: {blockers:?}");
    let streak_blocker = &blockers[1];
    assert!(streak_blocker.contains("stopped 4 times"), "{blockers:?}");
    assert!(!streak_blocker.contains("sk-ant"), "{blockers:?}");
    let raw = harness.kv("orchestrator_backoff").await.expect("kept");
    let streak: supervisor::Backoff = serde_json::from_str(&raw).unwrap();
    assert!(streak.told, "told once per streak");
}

/// An error no engine answered, though it reads like a refused login (here
/// the status read before the create), holds no engine and posts no outage
/// alert: only Aether's answer to a create names an engine.
#[tokio::test]
async fn a_new_generation_failing_before_its_create_holds_no_engine() {
    const AUTH: &str = "claude-code failed: Failed to authenticate. token=sk-ant-oat01-secret";
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "failed")]);
    harness
        .fake
        .script("wake", Scripted::refuse("invalid_transition", "no"));
    harness.fake.script("cancel", Scripted::ok());
    harness
        .fake
        .script("restart", Scripted::refuse("not_found", "no checkpoint"));
    harness
        .fake
        .script("status", Scripted::refuse("internal", AUTH));

    let revived = supervisor::ensure_orchestrator(&harness.ctx).await;
    let error = revived.expect_err("the replacement fails").to_string();
    assert!(!error.contains("sk-ant"), "redacted: {error}");
    assert!(harness.fake.received_named("create_agent").is_empty());
    assert!(!harness.ctx.engines.any_held(), "no engine answered");
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert!(blockers.is_empty(), "{blockers:?}");
}

/// An orchestrator Aether suspends on a refused login holds its engine
/// with one alert; a suspension on a spent quota holds nothing.
#[tokio::test]
async fn an_orchestrator_suspended_on_its_login_alerts_once() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let states = failing_orchestrator_with(&harness, "claude-code", "unused");
    states.lock().unwrap().insert(ORCH.into(), "blocked".into());
    let blocked = |seq: u64, reason: &str| {
        archon_aether::events::parse_event(json!({"seq": seq, "at": archon_core::now(),
            "agent_id": ORCH, "kind": {"type": "agent.blocked", "reason": reason}}))
        .unwrap()
    };
    let quota = blocked(1, "exhausted: claude-code usage_limit; next probe 10:05");
    archon_daemon::pump::handle_orchestrator_event(&harness.ctx, &quota)
        .await
        .unwrap();
    assert!(!harness.ctx.engines.any_held(), "a spent quota is no login");
    for seq in [2, 3] {
        let auth = blocked(seq, "exhausted: claude-code credentials; next probe 10:05");
        archon_daemon::pump::handle_orchestrator_event(&harness.ctx, &auth)
            .await
            .unwrap();
    }
    assert!(harness.ctx.engines.is_held("claude-code"));
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "{blockers:?}");
}

#[tokio::test]
async fn a_failed_turn_does_not_end_the_streak() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    failing_orchestrator(&harness);
    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    supervisor::turn_ended(&harness.ctx, Some("failed"))
        .await
        .unwrap();
    supervisor::turn_ended(&harness.ctx, None).await.unwrap();
    deferred(&harness).await;
    assert_eq!(harness.fake.received_named("wake").len(), 1);
}

#[tokio::test]
async fn a_deferred_revival_runs_by_itself_when_due() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let states = failing_orchestrator(&harness);
    let revivals = tokio::spawn(supervisor::revive_when_due(harness.ctx.clone()));
    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    // Due in about 300ms rather than 10s.
    harness.rewind_backoff(9.7).await;
    deferred(&harness).await;
    let woken = states.clone();
    harness.fake.set_responder(
        "wake",
        Arc::new(move |_| {
            woken.lock().unwrap().insert(ORCH.into(), "ready".into());
            Scripted::reply("agent", agent_in(ORCH, "ready"))
        }),
    );
    harness.fake.wait_for("wake", 2, WAIT).await;
    harness
        .eventually("the revival is no longer pending", || async {
            harness.ctx.supervisor.next_revival().is_none()
        })
        .await;
    revivals.abort();
    assert_eq!(
        supervisor::ensure_orchestrator(&harness.ctx).await.unwrap(),
        agent_id(ORCH)
    );
}

#[tokio::test]
async fn an_operator_restart_overrides_the_backoff() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    // A store left behind by the old give-up rule.
    harness.set_kv("orchestrator_gave_up", "1").await;
    let states = failing_orchestrator(&harness);
    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    deferred(&harness).await;

    harness.fake.script("cancel", Scripted::ok());
    harness.fake.script(
        "create_agent",
        Scripted::reply("agent", agent_in(ORCH_2, "ready")),
    );
    states.lock().unwrap().insert(ORCH_2.into(), "ready".into());
    // Through the operator's request, as `archon orchestrator restart` sends it.
    let reply = handlers::handle(
        &harness.ctx,
        ClientKind::ArchonCli,
        Request::OrchestratorRestart,
    )
    .await
    .unwrap();
    let Reply::Orchestrator(info) = reply else {
        panic!("expected the orchestrator, got {reply:?}");
    };
    assert_eq!(info.agent, agent_id(ORCH_2));
    assert_eq!(harness.fake.received_named("cancel")[0]["agent"], ORCH);
    assert_eq!(harness.ctx.supervisor.next_revival(), None);
    assert_eq!(
        supervisor::ensure_orchestrator(&harness.ctx).await.unwrap(),
        info.agent
    );
    states
        .lock()
        .unwrap()
        .insert(ORCH_2.into(), "failed".into());
    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(
        harness.fake.received_named("wake").last().unwrap()["agent"],
        ORCH_2,
        "the fresh generation starts a fresh streak"
    );
}

/// The stored id may be generations behind what Aether runs: the restart
/// cancels the agent that is running, and owes the ones in between.
#[tokio::test]
async fn an_operator_restart_cancels_the_newest_incarnation_and_owes_the_chain() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let role = supervisor::ORCHESTRATOR_ROLE;
    restart_chain(
        &harness,
        &[
            (ORCH, role, "failed", Some(ORCH_2)),
            (ORCH_2, role, "running", None),
            (ORCH_3, role, "ready", None),
        ],
    );
    harness.fake.script("cancel", Scripted::ok());
    harness.fake.script(
        "create_agent",
        Scripted::reply("agent", agent_in(ORCH_3, "ready")),
    );
    let fresh = supervisor::restart_orchestrator(&harness.ctx)
        .await
        .unwrap();
    assert_eq!(fresh, agent_id(ORCH_3));
    assert_eq!(swept(&harness), [ORCH_2], "the one still running");
    assert_eq!(retired(&harness).await, [owed(ORCH), swept_already(ORCH_2)]);
}

/// The operator's restart is the way out of a record that cannot be read.
#[tokio::test]
async fn an_operator_restart_works_over_an_unreadable_record() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    harness.set_kv(RETIRED_KEY, "[{\"agent\": 7}]").await;
    agent_table(&harness, &[(ORCH, "running"), (ORCH_2, "ready")]);
    harness.fake.script("cancel", Scripted::ok());
    harness.fake.script(
        "create_agent",
        Scripted::reply("agent", agent_in(ORCH_2, "ready")),
    );
    let fresh = supervisor::restart_orchestrator(&harness.ctx)
        .await
        .unwrap();
    assert_eq!(fresh, agent_id(ORCH_2));
    assert_eq!(retired(&harness).await, [swept_already(ORCH)]);
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "{blockers:?}");
    assert!(blockers[0].contains("was reset"), "{blockers:?}");
}

#[tokio::test]
async fn a_restart_made_in_aether_while_archond_was_down_is_adopted() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    harness.set_kv(keys::ORCHESTRATOR_GENERATION, "1").await;
    harness.set_kv("orchestrator_gave_up", "1").await;
    harness
        .set_kv("orchestrator_blocker", "The orchestrator stopped.")
        .await;
    let mut old = agent_in(ORCH, "failed");
    old["restarted_as"] = json!(ORCH_2);
    let successor = agent_in(ORCH_2, "ready");
    harness.fake.set_responder(
        "get_agent",
        Arc::new(move |cmd| match cmd["id"].as_str() {
            Some(ORCH) => Scripted::reply("agent", old.clone()),
            _ => Scripted::reply("agent", successor.clone()),
        }),
    );
    let mut watch = harness.ctx.supervisor.watch();
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id(ORCH_2));
    assert_eq!(*watch.borrow_and_update(), Some(agent_id(ORCH_2)));
    assert_eq!(retired(&harness).await, [owed(ORCH)]);
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH_2)
    );
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_GENERATION).await.as_deref(),
        Some("1"),
        "a restart continues the generation's conversation"
    );
    for cmd in ["wake", "restart", "create_agent"] {
        assert!(harness.fake.received_named(cmd).is_empty(), "{cmd}");
    }
    let notes = harness.system_notes().await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains(ORCH) && notes[0].contains(ORCH_2),
        "{notes:?}"
    );
    assert_eq!(
        harness.kv("orchestrator_blocker").await,
        None,
        "adoption deletes the blocker rather than blanking it"
    );
    assert_eq!(
        supervisor::ensure_orchestrator(&harness.ctx).await.unwrap(),
        id
    );
    assert_eq!(harness.system_notes().await.len(), 1, "adopted once");
}

#[tokio::test]
async fn a_successor_that_is_not_an_orchestrator_is_never_adopted() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let mut old = agent_in(ORCH, "cancelled");
    old["restarted_as"] = json!(ORCH_2);
    let stranger = fake::agent(ORCH_2, None);
    harness.fake.set_responder(
        "get_agent",
        Arc::new(move |cmd| match cmd["id"].as_str() {
            Some(ORCH) => Scripted::reply("agent", old.clone()),
            _ => Scripted::reply("agent", stranger.clone()),
        }),
    );
    supervisor::adopt_restart(&harness.ctx, &agent_id(ORCH), &agent_id(ORCH_2))
        .await
        .unwrap();
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH)
    );
    assert!(harness.system_notes().await[0].contains("did not adopt"));

    harness.fake.script(
        "restart",
        Scripted::refuse("invalid_argument", "already restarted"),
    );
    harness.fake.script(
        "create_agent",
        Scripted::reply("agent", agent_in("agt_0003", "ready")),
    );
    let id = supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    assert_eq!(id, agent_id("agt_0003"), "a fresh generation instead");
}

#[tokio::test]
async fn a_restart_of_an_agent_that_is_no_longer_the_orchestrator_is_ignored() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH_2).await;
    supervisor::adopt_restart(&harness.ctx, &agent_id(ORCH), &agent_id("agt_0003"))
        .await
        .unwrap();
    assert!(harness.fake.received_named("get_agent").is_empty());
    assert_eq!(
        harness.kv(keys::ORCHESTRATOR_AGENT).await.as_deref(),
        Some(ORCH_2)
    );
}

#[tokio::test]
async fn an_operator_message_is_keyed_by_its_feed_item() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "running")]);
    harness
        .fake
        .script("send_message", Scripted::reply("message_sent", json!({})));
    let item = FeedItemId::new();
    supervisor::deliver_operator_message(&harness.ctx, &item, "status?", &[])
        .await
        .unwrap();
    let sent = &harness.fake.received_named("send_message")[0];
    assert_eq!(sent["idempotency_key"], item.as_str());
    assert_eq!(sent["to"], ORCH);
}

/// An orchestrator switch and an operator line never cross: the line waits
/// out the switch and goes to the generation in charge after it.
#[tokio::test]
async fn an_operator_message_waits_out_a_switch_and_reaches_the_new_orchestrator() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "running"), (ORCH_2, "running")]);
    harness
        .fake
        .set_default("send_message", Scripted::reply("message_sent", json!({})));
    let switch = supervisor::hold_switch(&harness.ctx).await;
    let ctx = harness.ctx.clone();
    let say = tokio::spawn(async move {
        supervisor::deliver_operator_message(&ctx, &FeedItemId::new(), "status?", &[]).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        harness.fake.received_named("send_message").is_empty(),
        "held by the switch"
    );
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH_2).await;
    drop(switch);
    say.await.unwrap().unwrap();
    let sent = harness.fake.received_named("send_message");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["to"], ORCH_2, "the generation in charge now");
}

#[tokio::test]
async fn a_refused_operator_message_does_not_leave_the_chat_waiting() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "running")]);
    harness.fake.script(
        "send_message",
        Scripted::refuse("invalid_argument", "too long"),
    );
    let err = supervisor::deliver_operator_message(&harness.ctx, &FeedItemId::new(), "hi", &[])
        .await
        .unwrap_err();
    assert!(matches!(err, ArchonError::Invalid(_)), "{err}");
}

#[tokio::test]
async fn answers_go_to_aether_or_to_the_orchestrator_by_question_origin() {
    let mut harness = Harness::new().await;
    harness.connect().await;
    let aether = AetherQuestionRef {
        agent: agent_id(ORCH_2),
        seq: 17,
    };
    let from_aether = archon_daemon::feed::aether_question(&harness.ctx, aether, "Which?", None)
        .await
        .unwrap()
        .unwrap();
    let from_archon: Question =
        archon_daemon::feed::question(&harness.ctx, "Merge?".into(), vec!["yes".into()], None)
            .await
            .unwrap();
    harness.fake.script(
        "reply_to_question",
        Scripted::reply("message_sent", json!({})),
    );
    supervisor::route_answer(&harness.ctx, &from_aether, "the first", AnswerVia::Archon)
        .await
        .unwrap();
    supervisor::route_answer(&harness.ctx, &from_archon, "yes", AnswerVia::Archon)
        .await
        .unwrap();
    let replied = &harness.fake.received_named("reply_to_question")[0];
    assert_eq!(
        (replied["to"].as_str(), replied["question_seq"].as_u64()),
        (Some(ORCH_2), Some(17))
    );
    let answer = TriggerEvent::OperatorAnswer {
        question: from_archon.id.clone(),
        number: Some(from_archon.number),
        question_text: from_archon.text.clone(),
        options: from_archon.options.clone(),
        item: from_archon.item.clone(),
        asked_at: Some(from_archon.asked_at),
        text: "yes".into(),
    };
    assert_eq!(harness.drain_triggers().await, vec![answer]);
}

async fn answer(
    harness: &Harness,
    question: &QuestionId,
    text: &str,
) -> Result<Reply, ArchonError> {
    let request = Request::Answer {
        chat: false,
        question: question.clone(),
        text: text.into(),
    };
    handlers::handle(&harness.ctx, ClientKind::ArchonCli, request).await
}

async fn answers_in_feed(harness: &Harness) -> Vec<String> {
    let feed = harness.feed().await;
    feed.into_iter()
        .filter_map(|entry| match entry {
            FeedEntry::Answer { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

/// An answer given while Aether is unreachable is not recorded,
/// so answering again once the link is back delivers it.
#[tokio::test]
async fn an_undelivered_answer_leaves_the_question_open_for_another_try() {
    let harness = Harness::new().await;
    let aether = AetherQuestionRef {
        agent: agent_id(ORCH),
        seq: 9,
    };
    let asked = archon_daemon::feed::aether_question(&harness.ctx, aether, "Which?", None)
        .await
        .unwrap()
        .expect("a new question");

    let refused = answer(&harness, &asked.id, "the first").await.unwrap_err();
    assert!(matches!(refused, ArchonError::Unavailable(_)), "{refused}");
    let still = harness.ctx.store.lock().await.question(&asked.id).unwrap();
    assert!(still.is_open(), "an undelivered answer is not recorded");
    assert!(answers_in_feed(&harness).await.is_empty());

    harness.connect().await;
    harness.fake.script(
        "reply_to_question",
        Scripted::reply("message_sent", json!({})),
    );
    let Reply::Question(answered) = answer(&harness, &asked.id, "the second").await.unwrap() else {
        panic!("expected the answered question");
    };
    assert_eq!(answered.answer.as_deref(), Some("the second"));
    let replies = harness.fake.received_named("reply_to_question");
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["content"], "the second");
    assert_eq!(answers_in_feed(&harness).await, ["the second"]);
}

#[tokio::test]
async fn an_answered_or_unknown_question_is_refused_without_delivery() {
    let mut harness = Harness::new().await;
    let asked: Question =
        archon_daemon::feed::question(&harness.ctx, "Merge?".into(), vec!["yes".into()], None)
            .await
            .unwrap();
    answer(&harness, &asked.id, "yes").await.unwrap();
    let again = answer(&harness, &asked.id, "no").await.unwrap_err();
    assert!(
        matches!(again, ArchonError::InvalidTransition(_)),
        "{again}"
    );
    let unknown = answer(&harness, &QuestionId::new(), "x").await.unwrap_err();
    assert!(matches!(unknown, ArchonError::NotFound(_)), "{unknown}");

    let delivered = TriggerEvent::OperatorAnswer {
        question: asked.id.clone(),
        number: Some(asked.number),
        question_text: asked.text.clone(),
        options: asked.options.clone(),
        item: asked.item.clone(),
        asked_at: Some(asked.asked_at),
        text: "yes".into(),
    };
    assert_eq!(harness.drain_triggers().await, vec![delivered]);
    assert_eq!(answers_in_feed(&harness).await, ["yes"]);
}

async fn attach(harness: &Harness) -> Result<Reply, ArchonError> {
    handlers::handle(
        &harness.ctx,
        ClientKind::ArchonCli,
        Request::OrchestratorAttach,
    )
    .await
}

#[tokio::test]
async fn tui_attachment_creates_once_then_reuses_without_messages_or_workers() {
    let harness = Harness::new().await;
    harness.connect().await;
    agent_table(&harness, &[(ORCH, "ready")]);
    harness.fake.script(
        "create_agent",
        Scripted::reply("agent", agent_in(ORCH, "ready")),
    );
    for _ in 0..2 {
        let Reply::Orchestrator(info) = attach(&harness).await.unwrap() else {
            panic!("expected an orchestrator snapshot");
        };
        assert_eq!(info.agent, agent_id(ORCH));
        assert_eq!(info.status, "ready");
    }
    let creates = harness.fake.received_named("create_agent");
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0]["name"], "Archon");
    assert_eq!(creates[0]["role"], supervisor::ORCHESTRATOR_ROLE);
    assert!(creates[0]["parent"].is_null());
    for cmd in ["send_message", "restart", "wake"] {
        assert!(harness.fake.received_named(cmd).is_empty(), "{cmd}");
    }
    assert!(harness.feed().await.is_empty());
}

#[tokio::test]
async fn tui_attachment_selects_the_successor_without_restarting_it() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let mut old = agent_in(ORCH, "cancelled");
    old["restarted_as"] = json!(ORCH_2);
    harness.fake.set_responder(
        "get_agent",
        Arc::new(move |cmd| {
            Scripted::reply(
                "agent",
                if cmd["id"] == ORCH {
                    old.clone()
                } else {
                    agent_in(ORCH_2, "running")
                },
            )
        }),
    );
    let Reply::Orchestrator(info) = attach(&harness).await.unwrap() else {
        panic!("expected the successor");
    };
    assert_eq!(info.agent, agent_id(ORCH_2));
    assert_eq!(info.status, "running");
    // Attaching waits for nothing: the old agent's sweep is owed, not made.
    for cmd in ["restart", "create_agent", "send_message", "cancel"] {
        assert!(harness.fake.received_named(cmd).is_empty(), "{cmd}");
    }
    assert_eq!(retired(&harness).await, [owed(ORCH)]);
}

#[tokio::test]
async fn tui_attachment_refuses_mcp_standby_and_disconnection_before_creation() {
    let harness = Harness::new().await;
    let denied = handlers::handle(
        &harness.ctx,
        ClientKind::ArchonMcp,
        Request::OrchestratorAttach,
    )
    .await
    .unwrap_err();
    assert!(matches!(denied, ArchonError::Forbidden(_)), "{denied}");
    let unavailable = attach(&harness).await.unwrap_err();
    assert!(
        matches!(unavailable, ArchonError::Unavailable(_)),
        "{unavailable}"
    );
    harness.ctx.standby.set("disk full".into()).unwrap();
    let standby = attach(&harness).await.unwrap_err();
    assert!(matches!(standby, ArchonError::DiskFull(_)), "{standby}");
    assert!(harness.fake.received_named("create_agent").is_empty());
}

#[tokio::test]
async fn tui_attachment_preserves_revival_backoff() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    failing_orchestrator(&harness);
    supervisor::ensure_orchestrator(&harness.ctx).await.unwrap();
    let error = attach(&harness).await.unwrap_err();
    assert!(matches!(error, ArchonError::Unavailable(_)), "{error}");
    assert!(error.to_string().contains("archon orchestrator restart"));
    assert_eq!(harness.fake.received_named("wake").len(), 1);
    assert!(harness.fake.received_named("restart").is_empty());
}

#[tokio::test]
async fn tui_attachment_does_not_return_an_unknown_or_stopped_snapshot() {
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    for snapshot in [
        Scripted::refuse("not_found", "vanished during attachment"),
        Scripted::reply("agent", agent_in(ORCH, "cancelled")),
    ] {
        harness.fake.script(
            "get_agent",
            Scripted::reply("agent", agent_in(ORCH, "ready")),
        );
        harness.fake.script("get_agent", snapshot);
        let error = attach(&harness).await.unwrap_err();
        assert!(
            matches!(
                error,
                ArchonError::NotFound(_) | ArchonError::Unavailable(_)
            ),
            "{error}"
        );
    }
    assert!(harness.fake.received_named("create_agent").is_empty());
}

/// `git` in `dir` with a throwaway identity; returns its trimmed stdout.
fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Archon Test"])
        .args(["-c", "user.email=test@archon.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn commit(repo: &Path, text: &str) -> String {
    std::fs::write(repo.join("README.md"), text).unwrap();
    git(repo, &["add", "README.md"]);
    git(repo, &["commit", "--quiet", "-m", text]);
    git(repo, &["rev-parse", "HEAD"])
}

/// The commit a mirror has checked out: its `.git` is a file naming the
/// daemon's git directory of it, whose detached `HEAD` holds the commit.
fn mirror_head(mirror: &Path) -> String {
    let gitfile = std::fs::read_to_string(mirror.join(".git")).unwrap_or_default();
    let gitdir = gitfile.trim().strip_prefix("gitdir: ").unwrap_or_default();
    let head = std::fs::read_to_string(Path::new(gitdir).join("HEAD"));
    head.unwrap_or_default().trim().to_owned()
}

/// An operator's turn reads the held routine news, in mirrors refreshed for
/// the question, without waiting for the next waking trigger.
#[tokio::test]
async fn an_operator_message_brings_the_quiet_news_and_a_current_mirror() {
    let mut config = Config::default();
    config.orchestrator.trigger_coalesce_ms = 60_000;
    let harness = Harness::with(config, None).await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    agent_table(&harness, &[(ORCH, "running")]);
    let sent = Scripted::reply("message_sent", json!({}));
    harness.fake.set_default("send_message", sent);
    harness.fake.set_default("trigger", Scripted::ok());
    let repo = tempfile::tempdir().unwrap();
    let repo = repo.path().canonicalize().unwrap();
    git(&repo, &["init", "--quiet", "--initial-branch=main"]);
    let first = commit(&repo, "first");
    let item = link_common::cancelled_item(&harness.ctx, &repo).await;
    let mirror = mirror::mirrors_root(&harness.ctx.paths.orchestrator_workspace).join("alpha");
    let delivery = tokio::spawn(triggers::deliver_loop(harness.ctx.clone()));
    let mirrors = tokio::spawn(mirror::run(harness.ctx.clone()));
    let at = |commit: String| {
        let mirror = mirror.clone();
        move || std::future::ready(mirror_head(&mirror) == commit)
    };
    harness
        .eventually("the mirror is made at start", at(first))
        .await;

    let second = commit(&repo, "second");
    let routine = TriggerEvent::ItemFinished {
        acceptance: None,
        item,
        title: "bump a dependency".into(),
        state: "cancelled".into(),
        summary: "cancelled".into(),
        pr_url: None,
        cost_usd: 0.0,
        origin: None,
        lesson_hint: None,
    };
    triggers::push_quiet(&harness.ctx, routine).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(harness.fake.received_named("trigger").is_empty());

    supervisor::deliver_operator_message(&harness.ctx, &FeedItemId::new(), "what changed?", &[])
        .await
        .unwrap();
    let triggers = harness.fake.wait_for("trigger", 1, WAIT).await;
    let events = &triggers[0]["payload"]["events"];
    assert_eq!(events.as_array().map(Vec::len), Some(1), "{events}");
    assert_eq!(events[0]["type"], "items_finished");
    assert_eq!(harness.fake.received_named("send_message").len(), 1);
    harness
        .eventually("the mirror follows the base", at(second))
        .await;
    delivery.abort();
    mirrors.abort();
}

#[tokio::test]
async fn operator_answer_carries_clipped_question_context() {
    let mut harness = Harness::new().await;
    let item = archon_core::id::QueueItemId::new();
    let text = "界".repeat(513);
    let asked = archon_daemon::feed::question(
        &harness.ctx,
        text.clone(),
        vec!["yes".into(), "later".into()],
        Some(item.clone()),
    )
    .await
    .unwrap();
    answer(&harness, &asked.id, "yes").await.unwrap();
    let events = harness.drain_triggers().await;
    assert_eq!(events.len(), 1);
    let event = serde_json::to_value(&events[0]).unwrap();
    assert_eq!(event["question"], json!(asked.id));
    assert_eq!(event["number"], asked.number);
    assert_eq!(event["text"], "yes");
    assert_eq!(event["question_text"], format!("{}…", "界".repeat(511)));
    assert_eq!(event["options"], json!(["yes", "later"]));
    assert_eq!(event["item"], json!(item));
    assert_eq!(event["asked_at"], json!(asked.asked_at));
    assert_eq!(
        harness
            .ctx
            .store
            .lock()
            .await
            .question(&asked.id)
            .unwrap()
            .text,
        text
    );
}

/// 2026-11-15: a trivial Bash call never came back, and three operator
/// messages sat queued behind it for 11 minutes.
#[tokio::test]
async fn mail_behind_a_hung_call_is_read_by_a_fresh_turn_within_minutes() {
    use link_common::turn::{FakeTurn, after};
    let harness = Harness::new().await;
    harness.connect().await;
    harness.set_kv(keys::ORCHESTRATOR_AGENT, ORCH).await;
    let start = archon_core::now();
    let turn = FakeTurn::serve(&harness, ORCH, start);
    turn.started(start);
    turn.bash(start, "call_hung", "ls && head -40 fetch.sh", Some(120_000));
    turn.say(&harness, after(start, 0, 10), "Go ahead with the release")
        .await;
    let sent = harness.fake.received_named("send_message");
    assert_eq!(sent.len(), 1, "archond sent the operator's line to Aether");
    let mail = &turn.events("inbox.delivered")[0]["kind"]["item"]["kind"];
    assert_eq!(mail["content"][0]["text"], sent[0]["content"]);

    assert!(
        !turn.check(&harness, after(start, 3, 9)).await,
        "the call's two minutes and one more are over; the mail's three are not"
    );
    assert!(turn.check(&harness, after(start, 3, 10)).await);
    let notes = turn.notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].starts_with("Continue:"), "{notes:?}");
    assert!(harness.fake.received_named("interrupt").is_empty());

    assert!(!turn.check(&harness, after(start, 5, 9)).await);
    assert!(
        turn.check(&harness, after(start, 5, 10)).await,
        "five minutes after the operator wrote"
    );
    let notes = turn.notes();
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(
        notes[1].starts_with("Archon is interrupting your turn")
            && notes[1].contains("`Bash` running `ls && head -40 fetch.sh`"),
        "{notes:?}"
    );
    let commands = harness.fake.received();
    let told = commands
        .iter()
        .rposition(|c| c["cmd"] == "trigger")
        .unwrap();
    let stopped = commands
        .iter()
        .position(|c| c["cmd"] == "interrupt")
        .unwrap();
    assert!(
        told < stopped,
        "the note is in the inbox before the interrupt"
    );
    assert_eq!(harness.fake.received_named("interrupt").len(), 1);

    // Aether's fresh turn read the whole inbox: the mail, the nudge, the note.
    assert_eq!(turn.events("agent.started").len(), 2);
    assert_eq!(
        turn.read_up_to(),
        Some(3),
        "the operator's mail was consumed"
    );
    let decisions = harness.notifications(NotificationKind::Decision).await;
    assert!(
        decisions.iter().any(|d| d.contains("Operator mail waited")
            && d.contains("past its bound of 3 min")
            && d.contains("Archon interrupted it")),
        "{decisions:?}"
    );
    assert!(
        !turn.check(&harness, after(start, 20, 0)).await,
        "nothing waits on the fresh turn"
    );
    assert_eq!(harness.fake.received_named("interrupt").len(), 1);
}

#[tokio::test]
async fn orchestrator_creation_checks_the_configured_alias_against_the_live_catalog() {
    let mut config = Config::default();
    config.orchestrator.model = "claude-code/opus".parse().unwrap();
    let h = Harness::with(config, None).await;
    h.connect().await;
    let error = supervisor::ensure_orchestrator(&h.ctx).await.unwrap_err();
    assert!(error.to_string().contains("nearest"), "{error}");
    assert!(h.fake.received_named("create_agent").is_empty());
    h.fake.set_default(
        "list_models",
        Scripted::reply(
            "models",
            json!([
                {"model":"claude-code/canonical", "configured": true, "aliases": ["opus"]}
            ]),
        ),
    );
    create_key(&h).await;
    let creates = h.fake.received_named("create_agent");
    assert_eq!(creates.len(), 1);
    assert_eq!(
        creates[0]["model"],
        json!({"provider":"claude-code","model":"canonical"})
    );
}

#[tokio::test]
async fn orchestrator_host_context_follows_the_canonical_model_of_a_cross_provider_alias() {
    let mut config = Config::default();
    config.aether.host_context = archon_core::config::HostContext::Lean;
    config.orchestrator.model = "codex/opus".parse().unwrap();
    let h = Harness::with(config, None).await;
    h.fake.set_features(vec!["host_context".into()]);
    h.fake.set_default(
        "list_models",
        Scripted::reply(
            "models",
            json!([
                {"model":"claude-code/canonical", "configured": true, "aliases": ["codex/opus"]}
            ]),
        ),
    );
    h.connect().await;
    create_key(&h).await;
    let creates = h.fake.received_named("create_agent");
    assert_eq!(creates.len(), 1);
    assert_eq!(
        creates[0]["model"],
        json!({"provider":"claude-code","model":"canonical"})
    );
    assert_eq!(creates[0]["config"]["host_context"], "lean");
}

/// A generation an earlier build may have sent with nothing frozen sent full:
/// its replay keeps full, though the canonical model now asks for lean.
#[tokio::test]
async fn a_possibly_sent_generation_with_nothing_frozen_replays_full() {
    let mut config = Config::default();
    config.aether.host_context = archon_core::config::HostContext::Lean;
    config.orchestrator.model = "codex/opus".parse().unwrap();
    let h = Harness::with(config, None).await;
    h.set_kv("orchestrator_generation", "3").await;
    assert!(h.kv("orchestrator_unsent_generation").await.is_none());
    assert!(h.kv("orchestrator_host_context").await.is_none());
    h.fake.set_features(vec!["host_context".into()]);
    h.fake.set_default(
        "list_models",
        Scripted::reply(
            "models",
            json!([
                {"model":"claude-code/canonical", "configured": true, "aliases": ["codex/opus"]}
            ]),
        ),
    );
    h.connect().await;
    let key = create_key(&h).await;
    assert!(key.ends_with("-3"), "{key}");
    let creates = h.fake.received_named("create_agent");
    assert_eq!(creates.len(), 1);
    assert!(
        creates[0]["config"].get("host_context").is_none(),
        "{}",
        creates[0]
    );
}

fn catalog_of(canonical: &str, alias: &str) -> Scripted {
    Scripted::reply(
        "models",
        json!([{"model": canonical, "configured": true, "aliases": [alias]}]),
    )
}

async fn aliased_harness(alias: &str, canonical: &str) -> Harness {
    let mut config = Config::default();
    config.orchestrator.model = alias.parse().unwrap();
    let h = Harness::with(config, None).await;
    h.fake.set_default(
        "list_models",
        catalog_of(canonical, alias.split('/').next_back().unwrap()),
    );
    h.connect().await;
    h
}

/// A lost reply replays the key with the model it froze, though the alias
/// now names another model: Aether refuses a frame that differs per key.
#[tokio::test]
async fn a_replayed_creation_sends_the_model_frozen_for_its_key() {
    let h = aliased_harness("claude-code/opus", "claude-code/first").await;
    h.fake
        .script("create_agent", Scripted::refuse("internal", "reply lost"));
    supervisor::ensure_orchestrator(&h.ctx).await.unwrap_err();
    let frozen = h.kv("orchestrator_model").await.expect("a frozen model");
    assert!(frozen.contains("first"), "{frozen}");
    h.fake
        .set_default("list_models", catalog_of("claude-code/second", "opus"));
    create_key(&h).await;
    let creates = h.fake.received_named("create_agent");
    assert_eq!(creates.len(), 2);
    let first = json!({"provider":"claude-code","model":"first"});
    assert_eq!(creates[0]["model"], first);
    assert_eq!(creates[1]["model"], first);
    assert_eq!(creates[0]["idempotency_key"], creates[1]["idempotency_key"]);
}

/// A key an older build may have sent carried the configured model raw.
#[tokio::test]
async fn a_possibly_sent_generation_with_no_frozen_model_replays_the_raw_model() {
    let h = aliased_harness("claude-code/opus", "claude-code/canonical").await;
    h.set_kv("orchestrator_generation", "3").await;
    assert!(h.kv("orchestrator_unsent_generation").await.is_none());
    create_key(&h).await;
    let creates = h.fake.received_named("create_agent");
    assert_eq!(creates.len(), 1);
    assert_eq!(
        creates[0]["model"],
        json!({"provider":"claude-code","model":"opus"})
    );
    let frozen = h.kv("orchestrator_model").await.expect("frozen now");
    assert!(frozen.contains("opus"), "{frozen}");
}

/// The configured alias may have been retired since the key was sent: the
/// replay must still reach Aether so an agent it created is returned.
#[tokio::test]
async fn a_possibly_sent_generation_replays_though_its_alias_is_retired() {
    let h = aliased_harness("claude-code/opus", "claude-code/canonical").await;
    h.fake
        .set_default("list_models", Scripted::reply("models", json!([])));
    h.set_kv("orchestrator_generation", "3").await;
    create_key(&h).await;
    let creates = h.fake.received_named("create_agent");
    assert_eq!(creates.len(), 1);
    assert_eq!(
        creates[0]["model"],
        json!({"provider":"claude-code","model":"opus"})
    );
}

/// A key an older build may have sent froze no model, and `[orchestrator]`
/// now names one `[models]` does not allow: nothing is replayed on it.
#[tokio::test]
async fn a_possibly_sent_generation_is_not_replayed_on_a_disallowed_model() {
    let mut config = Config::default();
    config.models.allow = vec!["codex/allowed".parse().unwrap()];
    config.orchestrator.model = "codex/denied".parse().unwrap();
    config.validate().expect("its provider is allowed");
    let h = Harness::with(config, None).await;
    let listed = json!([
        {"model": "codex/allowed", "configured": true},
        {"model": "codex/denied", "configured": true},
    ]);
    h.fake
        .set_default("list_models", Scripted::reply("models", listed));
    h.connect().await;
    h.set_kv("orchestrator_generation", "3").await;
    assert!(h.kv("orchestrator_unsent_generation").await.is_none());
    let refused = supervisor::ensure_orchestrator(&h.ctx).await.unwrap_err();
    assert!(matches!(refused, ArchonError::Policy(_)), "{refused:?}");
    assert!(
        h.fake.received_named("create_agent").is_empty(),
        "no create on a model outside [models]"
    );
    assert!(h.kv("orchestrator_model").await.is_none(), "nothing frozen");
}

/// A possibly sent key that froze `model`, as after a restart on a changed
/// config: `[models]` allows `codex/allowed`, configured, and `codex/gone`;
/// the catalog lists `codex/allowed` and `codex/denied`.
async fn frozen_on(model: &str, labelled: bool) -> (Harness, String) {
    let mut config = Config::default();
    let allowed = ["codex/allowed", "codex/gone"];
    config.models.allow = allowed.iter().map(|m| m.parse().unwrap()).collect();
    config.orchestrator.model = "codex/allowed".parse().unwrap();
    let h = Harness::with(config, None).await;
    let listed = json!([
        {"model": "codex/allowed", "configured": true},
        {"model": "codex/denied", "configured": true},
    ]);
    h.fake
        .set_default("list_models", Scripted::reply("models", listed));
    h.connect().await;
    h.fake
        .script("create_agent", Scripted::refuse("internal", "reply lost"));
    supervisor::ensure_orchestrator(&h.ctx).await.unwrap_err();
    let sent = h.fake.received_named("create_agent");
    let key = sent[0]["idempotency_key"].as_str().unwrap().to_owned();
    let label = &sent[0]["scope"]["labels"]["archon.creation"];
    assert_eq!(label, &json!(key), "a first send names its key");
    let (provider, name) = model.split_once('/').unwrap();
    let model = json!({"provider": provider, "model": name});
    let frozen = json!({"key": key, "model": model, "labelled": labelled});
    h.set_kv("orchestrator_model", &frozen.to_string()).await;
    (h, key)
}

/// An orchestrator the creation `key` left, on `codex/denied`, in `state`.
fn left_by(id: &str, key: &str, state: &str) -> Value {
    let mut agent = agent_in(id, state);
    agent["model"] = json!({"provider": "codex", "model": "denied"});
    let labels = json!({"archon": "orchestrator", "archon.creation": key});
    agent["scope"] = json!({ "labels": labels });
    agent
}

/// A creation that never landed froze a model the policy allows no longer:
/// nothing is sent on it again, and a fresh generation is created on the
/// configured model under its own key.
#[tokio::test]
async fn a_frozen_model_outside_the_policy_is_not_sent_again() {
    let (h, key) = frozen_on("codex/denied", true).await;
    h.fake
        .set_default("list_agents", Scripted::reply("agents", json!([])));
    let fresh = create_key(&h).await;
    assert_ne!(fresh, key, "the unsendable key is left behind");
    let creates = h.fake.received_named("create_agent");
    assert_eq!(creates.len(), 2, "{creates:?}");
    let allowed = json!({"provider": "codex", "model": "allowed"});
    assert_eq!(creates[1]["model"], allowed, "the configured model");
    let frozen = h.kv("orchestrator_model").await.expect("frozen again");
    assert!(
        frozen.contains("allowed") && frozen.contains(&fresh),
        "{frozen}"
    );
}

/// A labelled creation froze a model the catalog lists no longer: it is not
/// replayed into a refusal, and a fresh generation follows on the configured one.
#[tokio::test]
async fn a_frozen_model_the_catalog_lists_no_longer_is_not_sent_again() {
    let (h, key) = frozen_on("codex/gone", true).await;
    h.fake
        .set_default("list_agents", Scripted::reply("agents", json!([])));
    let fresh = create_key(&h).await;
    assert_ne!(fresh, key, "the unsendable key is left behind");
    let creates = h.fake.received_named("create_agent");
    assert_eq!(creates.len(), 2, "{creates:?}");
    let allowed = json!({"provider": "codex", "model": "allowed"});
    assert_eq!(creates[1]["model"], allowed, "the configured model");
}

/// The same key had landed before its reply was lost: the orchestrator it
/// left is taken as it is, and no create is sent on the denied model.
#[tokio::test]
async fn an_orchestrator_a_frozen_creation_left_is_taken_without_a_create() {
    let (h, key) = frozen_on("codex/denied", true).await;
    let landed = left_by(ORCH_2, &key, "ready");
    let other = left_by(ORCH_3, &key, "cancelled");
    let agents = json!([landed, other]);
    h.fake
        .set_default("list_agents", Scripted::reply("agents", agents));
    let taken = supervisor::ensure_orchestrator(&h.ctx).await.unwrap();
    assert_eq!(taken.as_str(), ORCH_2, "the live agent the key left");
    let creates = h.fake.received_named("create_agent");
    assert_eq!(creates.len(), 1, "nothing sent again: {creates:?}");
    let frozen = h.kv("orchestrator_model").await.expect("still frozen");
    assert!(frozen.contains(&key), "its key is kept: {frozen}");
    let stored = h.kv(keys::ORCHESTRATOR_AGENT).await;
    assert_eq!(stored.as_deref(), Some(ORCH_2));
}

/// A live orchestrator on the same model that another creation left, as
/// another store's, is never taken for the one this key left.
#[tokio::test]
async fn an_orchestrator_another_creation_left_is_never_taken() {
    let (h, key) = frozen_on("codex/denied", true).await;
    let foreign = left_by(ORCH_2, "archon-orchestrator-another-store-1", "ready");
    h.fake
        .set_default("list_agents", Scripted::reply("agents", json!([foreign])));
    let fresh = create_key(&h).await;
    assert_ne!(fresh, key, "a fresh generation, not the foreign agent");
    let stored = h.kv(keys::ORCHESTRATOR_AGENT).await;
    assert_eq!(stored.as_deref(), Some(ORCH), "the created agent");
}

/// Without a catalog an alias the policy denies would pass unread: a replay
/// waits for the catalog, sending and advancing nothing.
#[tokio::test]
async fn a_frozen_replay_waits_for_the_model_catalog() {
    let (h, key) = frozen_on("codex/denied", true).await;
    let down = Scripted::refuse("internal", "catalog down");
    h.fake.set_default("list_models", down);
    let reason = "catalog changed".to_owned();
    h.ctx.store.lock().await.invalidate_model_catalog(reason);
    let held = supervisor::ensure_orchestrator(&h.ctx).await.unwrap_err();
    assert!(matches!(held, ArchonError::Unavailable(_)), "{held:?}");
    assert_eq!(h.fake.received_named("create_agent").len(), 1, "no send");
    let frozen = h.kv("orchestrator_model").await.expect("still frozen");
    assert!(frozen.contains(&key), "its key is kept: {frozen}");
}

/// A key an older build may have sent carries no label to find its agent by:
/// a model the policy denies is refused with a blocker, never resent.
#[tokio::test]
async fn an_unlabelled_creation_on_a_denied_model_is_refused() {
    let (h, key) = frozen_on("codex/denied", false).await;
    let refused = supervisor::ensure_orchestrator(&h.ctx).await.unwrap_err();
    assert!(matches!(refused, ArchonError::Policy(_)), "{refused:?}");
    assert_eq!(h.fake.received_named("create_agent").len(), 1, "no send");
    let frozen = h.kv("orchestrator_model").await.expect("still frozen");
    assert!(frozen.contains(&key), "its key is kept: {frozen}");
}

/// A request that fails before the freeze leaves the key unsent: the retry
/// checks the model again rather than replaying one Aether never received.
#[tokio::test]
async fn a_creation_failing_before_its_freeze_checks_the_model_again() {
    let h = aliased_harness("claude-code/opus", "claude-code/first").await;
    h.fake
        .script("status", Scripted::refuse("internal", "status unavailable"));
    supervisor::ensure_orchestrator(&h.ctx).await.unwrap_err();
    assert!(
        h.fake.received_named("create_agent").is_empty(),
        "no create sent"
    );
    assert!(h.kv("orchestrator_model").await.is_none(), "nothing frozen");
    h.fake
        .set_default("list_models", catalog_of("claude-code/second", "opus"));
    create_key(&h).await;
    let creates = h.fake.received_named("create_agent");
    assert_eq!(creates.len(), 1);
    let second = json!({"provider":"claude-code","model":"second"});
    assert_eq!(creates[0]["model"], second, "the first send is checked");
}

/// Streak records kept by an older build say nothing of their alert, so
/// archond posts each once at start, even with the orchestrator live again.
#[tokio::test]
async fn legacy_streak_records_are_announced_once_at_start() {
    let harness = Harness::new().await;
    let at = r#""2026-11-28T00:00:00Z""#;
    let backoff = format!(r#"{{"revivals":3,"last":{at}}}"#);
    harness.set_kv("orchestrator_backoff", &backoff).await;
    let error =
        "aether: model error from claude-code/opus: Failed to authenticate. password account";
    let refresh =
        json!({"generation": 1, "tries": 3, "at": "2026-11-28T00:00:00Z", "error": error});
    harness
        .set_kv("orchestrator_refresh_tried", &refresh.to_string())
        .await;

    for _ in 0..2 {
        supervisor::announce_owed(&harness.ctx).await.unwrap();
    }
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "the streak's, once: {blockers:?}");
    assert!(blockers[0].contains("stopped 3 times"), "{blockers:?}");
    let notes = harness.system_notes().await;
    let refreshes = notes.iter().filter(|n| n.contains("failed 3 times"));
    assert_eq!(refreshes.count(), 1, "the refresh's, once: {notes:?}");
    let shown = blockers.iter().chain(&notes);
    assert!(
        shown.into_iter().all(|n| !n.contains("account")),
        "{notes:?}"
    );
}

/// A streak that resets while its owed alert asks Aether about the login
/// (a healthy turn ended meanwhile) is not told, nor brought back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_streak_reset_while_its_owed_alert_is_written_is_not_brought_back() {
    let harness = Harness::new().await;
    harness.connect().await;
    let backoff = r#"{"revivals":3,"last":"2026-11-28T00:00:00Z"}"#;
    harness.set_kv("orchestrator_backoff", backoff).await;
    let ctx = harness.ctx.clone();
    let logins = json!([{"provider": "claude-code", "configured": true, "program": "claude"}]);
    let responder: fake::Responder = Arc::new(move |_| {
        // The ask holds no store lock, so the reset lands before its answer.
        let mut store = ctx
            .store
            .try_lock()
            .expect("the store is free during the ask");
        store.kv_set("orchestrator_backoff", "").unwrap();
        Scripted::reply("auth", logins.clone())
    });
    harness.fake.set_responder("auth_status", responder);

    supervisor::announce_owed(&harness.ctx).await.unwrap();
    assert_eq!(harness.fake.received_named("auth_status").len(), 1);
    let blockers = harness.notifications(NotificationKind::Blocker).await;
    assert!(blockers.is_empty(), "{blockers:?}");
    assert_eq!(harness.kv("orchestrator_backoff").await, None, "kept reset");
}

/// A refresh whose latest refusal was held on its engine's login owes no
/// alert at a restart: its hold announced it.
#[tokio::test]
async fn a_held_refresh_failure_is_not_announced_at_start() {
    let harness = Harness::new().await;
    let refresh = json!({
        "generation": 1, "tries": 3, "at": "2026-11-28T00:00:00Z",
        "error": "provider_auth: the engine refused its login", "held": true,
    });
    let raw = refresh.to_string();
    harness.set_kv("orchestrator_refresh_tried", &raw).await;

    supervisor::announce_owed(&harness.ctx).await.unwrap();
    let notes = harness.system_notes().await;
    assert!(
        notes.iter().all(|n| !n.contains("failed 3 times")),
        "{notes:?}"
    );
    let kept = harness.kv("orchestrator_refresh_tried").await;
    assert_eq!(
        kept,
        Some(raw),
        "kept untold: a later unheld failure still owes it"
    );
}
