//! Whose pause it is: Archon resumes only what Aether said its own pause
//! moved, a hard pause is the operator's at archond's host, and a clear, a
//! stall or a stale scope never undoes or outlives a pause.

use std::time::Duration;

use super::pause::{GLOBAL, HARD, entry, held, item_of, lift, pause, repo, running_item, status};
use super::{kv, stage_now, until_held};

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::ports::TreePulse;
use archon_core::protocol::{
    AgentHoldState, ClientKind, DeviceRole, Reply, Request, WelcomeDevice,
};
use archon_core::run::StageState;
use archon_daemon::handlers;
use common::{Harness, ORCHESTRATOR};

use crate::common;

const NOT_ARCHONS: &str = "a pause in Aether that is not Archon's";

/// A tree with no engine and no event: the stall watchdog's verdict.
const DEAD: TreePulse = TreePulse {
    engine_alive: Some(false),
    last_event_at: None,
    held: false,
    held_for_cause: false,
    inspection: false,
    running: true,
    quota_blocked: false,
};

fn helper_of(lead: &AetherAgentId) -> AetherAgentId {
    AetherAgentId::parse(&format!("{lead}_helper")).expect("an agent id")
}

/// Back-date when Aether last said `lead` was paused by another: past the
/// wait before its pause is asked again.
async fn age_foreign(h: &Harness, lead: &AetherAgentId) {
    let key = format!("agent_hold:{lead}");
    let mut store = h.ctx.store.lock().await;
    let raw = store.kv_get(&key).unwrap().expect("the entry is stored");
    let mut entry: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(!entry["foreign"].is_null(), "held by another: {entry}");
    entry["foreign"] = serde_json::json!(archon_core::now() - chrono::Duration::seconds(61));
    store.kv_set(&key, &entry.to_string()).unwrap();
}

/// Refused as not the operator's: by the hard-pause rule itself (`at_host`),
/// or by any rule on the way to it.
fn forbidden(answer: Result<Reply, ArchonError>, at_host: bool) {
    let Err(ArchonError::Forbidden(why)) = &answer else {
        panic!("not refused: {answer:?}");
    };
    assert!(!at_host || why.contains("archond's host"), "{why}");
}

/// A release Aether refuses for an agent that stopped lets the entry go, and
/// the store is free again: the lift returns and the next request is served.
#[tokio::test]
async fn a_refused_release_of_a_stopped_agent_lets_go_and_frees_the_store() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its agent stops under the pause").await;
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.kill(&lead);
    h.backend
        .fail_next_tree_resume(ArchonError::Invalid("aether: agent is not live".into()));

    let lifting = tokio::time::timeout(Duration::from_secs(20), lift(&h, item_of(&item.id)));
    let lifted = lifting.await.expect("the lift returns");
    lifted.expect("nothing is left to resume");
    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "asked once");
    assert_eq!(entry(&h, &lead).await, None, "the entry let go");
    let now = tokio::time::timeout(Duration::from_secs(20), status(&h));
    let now = now.await.expect("the store lock is free");
    assert!(now.paused_agents.is_empty() && now.agent_pauses.is_empty());
}

/// A tree someone else paused is not Archon's: its pause moved nothing, so
/// Archon never resumes it, and asks for its own pause again a minute later.
#[tokio::test]
async fn a_tree_another_paused_is_never_resumed_by_archon() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "paused from the Aether CLI").await;
    h.backend.pause_outside(&lead, true);
    pause(&h, item_of(&item.id)).await.expect("item pause");

    let label = format!("item {}", item.id);
    assert_eq!(
        held(&h, &lead).await,
        Some((AgentHoldState::Paused, vec![label, NOT_ARCHONS.to_owned()]))
    );
    h.dispatch().await;
    assert_eq!(h.backend.pause_keys(&lead).len(), 1, "waited out");
    age_foreign(&h, &lead).await;
    h.dispatch().await;
    let asked = h.backend.pause_keys(&lead);
    assert_eq!(asked.len(), 2, "asked again: {asked:?}");
    assert_ne!(asked[0], asked[1], "under a new key, for a new answer");

    lift(&h, item_of(&item.id)).await.expect("item resume");
    h.dispatch().await;
    assert!(h.backend.resume_keys(&lead).is_empty(), "never resumed");
    assert_eq!(h.backend.paused(), vec![lead.clone()], "the other's holds");
    assert_eq!(entry(&h, &lead).await, None);
}

/// Beneath a root another paused, Archon's pause moves the helpers only:
/// its lift resumes each of them alone and leaves the root paused.
#[tokio::test]
async fn only_the_helpers_archon_paused_beneath_another_s_root_are_resumed() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its lead is paused by another").await;
    let helper = helper_of(&lead);
    h.backend.add_helper(&lead, &helper);
    h.backend.pause_outside(&lead, true);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    let mut both = vec![lead.clone(), helper.clone()];
    both.sort();
    let mut paused = h.backend.paused();
    paused.sort();
    assert_eq!(paused, both, "the helper is Archon's");
    let stored = entry(&h, &lead).await.expect("on record");
    assert_eq!(stored["moved"], serde_json::json!([helper]));

    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert!(h.backend.resume_keys(&lead).is_empty(), "not the root");
    assert_eq!(
        h.backend.resume_keys(&helper),
        vec![format!("archon:release:{lead}:2:{helper}")]
    );
    assert_eq!(h.backend.paused(), vec![lead.clone()]);
    assert_eq!(entry(&h, &lead).await, None);
}

/// Once the other's pause is gone, Archon's is asked again and takes the
/// whole tree: the scope holds the root too, and its lift resumes the tree.
#[tokio::test]
async fn a_root_another_let_go_is_paused_by_archon_s_next_ask() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "the other's pause is lifted").await;
    let helper = helper_of(&lead);
    h.backend.add_helper(&lead, &helper);
    h.backend.pause_outside(&lead, true);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.pause_outside(&lead, false);
    assert_eq!(h.backend.paused(), vec![helper.clone()]);

    age_foreign(&h, &lead).await;
    h.dispatch().await;
    assert_eq!(h.backend.paused().len(), 2, "the root is held again");
    let label = format!("item {}", item.id);
    assert_eq!(
        held(&h, &lead).await,
        Some((AgentHoldState::Paused, vec![label])),
        "Archon's alone now"
    );
    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "the whole tree");
    assert!(h.backend.resume_keys(&helper).is_empty());
    assert!(h.backend.paused().is_empty());
}

/// The hard pause an older archond left is lifted before any sweep took it
/// up: the lift itself takes its agents up, confirms and resumes them.
#[tokio::test]
async fn an_older_hard_pause_lifted_before_any_sweep_resumes_its_agents() {
    let h = Harness::new().await;
    let (_, stage, lead) = running_item(&h, "paused by an older archond").await;
    {
        let mut store = h.ctx.store.lock().await;
        let mut state = store.pause_state().unwrap();
        state.global = true;
        store.set_pause_state(&state).unwrap();
        store.kv_set("global_pause_hard", "1").unwrap();
    }
    h.backend.pause_outside(&lead, true);

    lift(&h, GLOBAL).await.expect("the operator lifts it");
    assert_eq!(kv(&h, "global_pause_hard").await, None);
    assert_eq!(h.backend.pause_keys(&lead).len(), 1, "confirmed first");
    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "then resumed");
    assert!(h.backend.paused().is_empty(), "no agent is left paused");
    let now = status(&h).await;
    assert!(!now.pause.global && now.agent_pauses.is_empty(), "{now:?}");
    assert!(now.paused_agents.is_empty(), "{:?}", now.paused_agents);
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);
}

/// An item scope whose item history retention removed stops nothing: the
/// sweep lifts it and goes on to the agents other scopes hold.
#[tokio::test]
async fn a_scope_of_an_item_retention_removed_is_lifted_by_the_sweep() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "held beside an orphan scope").await;
    let gone = QueueItemId::new();
    let orphan = format!("pause_scope:item:{gone}");
    let record = serde_json::json!({"scope": {"item": gone}, "since": archon_core::now()});
    {
        let mut store = h.ctx.store.lock().await;
        store.kv_set(&orphan, &record.to_string()).unwrap();
    }
    pause(&h, item_of(&item.id))
        .await
        .expect("a pass goes on past the orphan");
    assert_eq!(h.backend.paused(), vec![lead.clone()]);
    assert_eq!(kv(&h, &orphan).await, None, "the orphan is lifted");
    assert_eq!(
        status(&h).await.agent_pauses,
        vec![format!("item {}", item.id)]
    );

    {
        let mut store = h.ctx.store.lock().await;
        store.kv_set(&orphan, &record.to_string()).unwrap();
    }
    lift(&h, item_of(&gone)).await.expect("lifted by name too");
    assert_eq!(kv(&h, &orphan).await, None);
    assert_eq!(h.backend.paused(), vec![lead], "the live scope holds");
}

/// A paired device is not the operator at archond's host, whatever its role,
/// and neither is a CLI call an agent forwards: both are refused the hard
/// pause and the lift of one, a soft resume included.
#[tokio::test]
async fn a_hard_pause_is_refused_to_a_paired_device_and_a_forwarded_call() {
    let h = Harness::new().await;
    let (_, _, lead) = running_item(&h, "held from archond's host only").await;
    let phone = WelcomeDevice {
        id: "dev_01M621D9ZBJPTMDTV26KKQNBE1".into(),
        name: "phone".into(),
        role: DeviceRole::Operator,
    };
    let from_phone = |request| handlers::handle_device(&h.ctx, &phone, request);
    h.orchestrator(Request::Status(Default::default()))
        .await
        .expect("the orchestrator is known");
    let forwarded = |request| {
        let request = Request::ForAgent {
            caller: AetherAgentId::parse(ORCHESTRATOR).unwrap(),
            request: Box::new(request),
        };
        handlers::handle(&h.ctx, ClientKind::ArchonCli, request)
    };
    for hard in [HARD, repo(true)] {
        forbidden(from_phone(Request::Pause(hard.clone())).await, true);
        forbidden(forwarded(Request::Pause(hard)).await, false);
    }
    assert!(h.backend.pause_keys(&lead).is_empty(), "nothing was paused");
    assert!(status(&h).await.agent_pauses.is_empty());

    for (hard, soft) in [(HARD, GLOBAL), (repo(true), repo(false))] {
        pause(&h, hard.clone()).await.expect("the operator's pause");
        forbidden(forwarded(Request::Resume(hard.clone())).await, false);
        forbidden(forwarded(Request::Resume(soft.clone())).await, true);
        for lifting in [hard, soft.clone()] {
            forbidden(from_phone(Request::Resume(lifting)).await, true);
        }
        assert_eq!(h.backend.paused(), vec![lead.clone()], "it holds");
        lift(&h, soft).await.expect("the operator lifts it");
    }
    from_phone(Request::Pause(GLOBAL))
        .await
        .expect("a soft one");
    from_phone(Request::Resume(GLOBAL))
        .await
        .expect("a soft pause is an operator device's to lift");
}

/// An inspection clear in flight and a pause of its stage take turns: the
/// pause is asked after the clear, whose resume would have undone it.
#[tokio::test]
async fn a_pause_waits_for_an_inspection_clear_in_flight() {
    let h = Harness::new().await;
    let (item, stage, lead) = running_item(&h, "blocked for inspection").await;
    let blocked = TreePulse {
        inspection: true,
        running: false,
        ..DEAD
    };
    h.backend.set_pulse(&lead, blocked);
    h.ctx
        .activity
        .saw(&lead, archon_core::now() - chrono::Duration::minutes(21));
    let gate = h.backend.hold_next_inspection_clear();
    let pausing = async {
        until_held(&h, 1).await;
        let opened = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                h.backend.pause_keys(&lead).is_empty(),
                "no pause is asked while the clear is in flight"
            );
            gate.add_permits(1);
        };
        tokio::join!(pause(&h, item_of(&item.id)), opened).0
    };
    let ((), paused) = tokio::join!(h.dispatch(), pausing);
    paused.expect("the pause follows the clear");

    assert_eq!(h.backend.inspections_cleared().len(), 1, "cleared");
    assert_eq!(h.backend.paused(), vec![lead.clone()], "and still paused");
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);
}

/// A stall verdict read before a pause landed stops nothing: the stop is
/// decided again in the stage's turn, where the pause is on record.
#[tokio::test]
async fn a_stall_seen_before_a_pause_landed_stops_nothing() {
    let h = Harness::new().await;
    let (item, stage, lead) = running_item(&h, "paused while its pulse is read").await;
    h.backend.set_pulse(&lead, DEAD);
    h.ctx
        .activity
        .saw(&lead, archon_core::now() - chrono::Duration::minutes(90));
    h.backend.slow_answers(&lead, Duration::from_millis(400));
    let pausing = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        pause(&h, item_of(&item.id)).await
    };
    let ((), paused) = tokio::join!(h.dispatch(), pausing);
    paused.expect("the pause lands during the scan");

    assert!(h.backend.cancelled().is_empty(), "no agent was stopped");
    let after = stage_now(&h, &stage).await;
    assert_eq!(after.state, StageState::Running, "{after:?}");
    assert_eq!(h.backend.paused(), vec![lead]);
}
