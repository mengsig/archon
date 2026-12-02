//! The stage hang guard: a stage has no wall-clock limit and is stopped only
//! when no agent of its tree shows progress for `limits.hang_minutes`.

use crate::common;

use archon_core::Timestamp;
use archon_core::aether_ids::AetherAgentId;
use archon_core::config::Config;
use archon_core::id::QueueItemId;
use archon_core::notify::NotificationKind;
use archon_core::ports::{OpenToolCall, TreePulse};
use archon_core::run::{StageRun, StageState};
use archon_daemon::dispatcher;
use common::{Harness, MODEL};

/// A tree whose engine lives and runs, so the stall watchdog sees nothing
/// wrong: only the hang guard can stop it.
const ALIVE: TreePulse = TreePulse {
    engine_alive: Some(true),
    last_event_at: None,
    held: false,
    held_for_cause: false,
    inspection: false,
    running: true,
    quota_blocked: false,
};

fn lead(stage: &StageRun) -> AetherAgentId {
    stage
        .aether_agent
        .clone()
        .expect("a running stage has an agent")
}

/// `agent`'s last fleet event, of type `kind`, `minutes` ago.
fn heard(h: &Harness, agent: &AetherAgentId, kind: &str, minutes: i64) {
    let then = archon_core::now() - chrono::Duration::minutes(minutes);
    h.ctx.activity.saw_event(agent, kind, then);
}

async fn sweep(h: &Harness) {
    dispatcher::dispatch_once(&h.ctx)
        .await
        .expect("dispatch pass");
}

/// The one running stage of a fresh item, its tree alive and running.
async fn started(h: &Harness, title: &str) -> (QueueItemId, StageRun) {
    let item = h.enqueue(title).await;
    h.dispatch().await;
    let mut running = h.running().await;
    assert_eq!(running.len(), 1, "{running:?}");
    let stage = running.remove(0);
    h.backend.set_pulse(&lead(&stage), ALIVE);
    (item.id, stage)
}

#[tokio::test]
async fn a_tree_still_working_past_its_old_timeout_is_never_stopped() {
    let h = Harness::new().await;
    let (_, stage) = started(&h, "a long build").await;
    let request = h.backend.requests().pop().expect("a spawn");
    assert_eq!(
        request.deadline, None,
        "the pipeline's 30 min sets no deadline"
    );
    let child = h.backend.delegate(&lead(&stage), MODEL);

    // Hours past the pipeline's old `timeout_minutes = 30`, a helper works on.
    for minutes in [600, 400, 200] {
        heard(&h, &lead(&stage), "agent.turn_completed", minutes);
        heard(&h, &child, "agent.usage_updated", 5);
        sweep(&h).await;
        let running = h.running().await;
        assert_eq!(running.len(), 1, "{running:?}");
        assert_eq!(running[0].id, stage.id, "a working tree is never stopped");
    }
}

#[tokio::test]
async fn a_silent_stage_is_stopped_with_its_last_activity_and_retried() {
    let h = Harness::new().await;
    let (item, first) = started(&h, "went quiet").await;
    heard(&h, &lead(&first), "agent.turn_completed", 31);
    sweep(&h).await;

    let retry = h.running().await.remove(0);
    assert_ne!(retry.id, first.id, "a hang is retried like a stall");
    let failed = h.stages(&item).await.remove(0);
    let StageState::Failed { error } = &failed.state else {
        panic!("the silent stage fails: {:?}", failed.state);
    };
    let said = format!(
        "agent stalled: stopped by the hang guard after no progress for 31 min \
         (limits.hang_minutes = 30); last activity: `agent.turn_completed` from {}",
        lead(&first)
    );
    assert!(error.starts_with(&said), "{error}");
    assert!(failed.infrastructure_failure);
    let progress = h.notices(NotificationKind::Progress).await;
    assert!(
        progress
            .iter()
            .any(|p| p.contains("stopped by the hang guard") && p.contains("retrying (1 of 1)")),
        "the feed says why: {progress:?}"
    );
}

/// A foreground check counts as progress up to its own limit.
#[tokio::test]
async fn a_long_check_still_running_is_progress() {
    let h = Harness::new().await;
    let (_, stage) = started(&h, "runs make ci").await;
    let agent = lead(&stage);
    let then = archon_core::now() - chrono::Duration::minutes(45);
    let call = OpenToolCall {
        id: "call_ci".into(),
        name: "Bash".into(),
        command: Some("make ci".into()),
        requested_at: then,
        last_event_at: then,
    };
    h.backend.set_open_call(&agent, call);
    heard(&h, &agent, "agent.usage_updated", 45);
    sweep(&h).await;
    assert_eq!(h.running().await[0].id, stage.id, "make ci may take 60 min");
}

/// Aether's own newest event of the tree is progress too.
#[tokio::test]
async fn an_event_aether_heard_is_progress() {
    let h = Harness::new().await;
    let (_, stage) = started(&h, "heard by Aether").await;
    let recent = archon_core::now() - chrono::Duration::minutes(3);
    let pulse = TreePulse {
        last_event_at: Some(recent),
        ..ALIVE
    };
    h.backend.set_pulse(&lead(&stage), pulse);
    heard(&h, &lead(&stage), "agent.turn_completed", 90);
    sweep(&h).await;
    assert_eq!(h.running().await[0].id, stage.id);
}

#[tokio::test]
async fn hang_minutes_zero_turns_the_guard_off() {
    let mut config = Config::default();
    config.limits.hang_minutes = 0;
    config.review.auto_repair = false;
    let h = Harness::with_config(config).await;
    let (_, stage) = started(&h, "unguarded").await;
    heard(&h, &lead(&stage), "agent.turn_completed", 600);
    sweep(&h).await;
    assert_eq!(h.running().await[0].id, stage.id, "nothing stops it");
}

/// Store `stage`'s spawn as an archond before the hang guard reserved it:
/// a stage deadline `at`, with `item` its item's.
async fn reserved_before_the_guard(
    h: &Harness,
    stage: &StageRun,
    at: Timestamp,
    item: Option<Timestamp>,
) {
    let key = format!("spawn_request:{}", stage.id);
    let raw = h.kv(&key).await.expect("a stored spawn");
    let mut spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
    assert_eq!(spawn["hang_guarded"], true, "this archond marks its own");
    spawn["hang_guarded"] = false.into();
    spawn["request"]["deadline"] = serde_json::to_value(at).expect("timestamp");
    spawn["item_deadline"] = serde_json::to_value(item).expect("timestamp");
    let mut store = h.ctx.store.lock().await;
    store.kv_set(&key, &spawn.to_string()).expect("kv");
}

/// A stage an older archond spawned keeps its stage deadline in store and in
/// Aether: it is lifted, to its item's deadline or past any, never enforced.
#[tokio::test]
async fn an_old_stage_deadline_is_lifted_not_enforced() {
    let day = archon_core::now() + chrono::Duration::days(1);
    // An item deadline minutes off also nears: the lift comes before its hold.
    let soon = archon_core::now() + chrono::Duration::minutes(5);
    for item in [None, Some(day), Some(soon)] {
        let h = Harness::new().await;
        let (_, stage) = started(&h, "spawned before the upgrade").await;
        let passed = archon_core::now() - chrono::Duration::minutes(15);
        reserved_before_the_guard(&h, &stage, passed, item).await;
        heard(&h, &lead(&stage), "agent.usage_updated", 1);
        sweep(&h).await;

        assert_eq!(
            h.running().await[0].id,
            stage.id,
            "still working, not timed out"
        );
        let lifted = common::stored_deadline(&h, &stage).await.expect("lifted");
        match item {
            Some(item) => assert_eq!(lifted, item, "to the item's deadline"),
            None => assert!(
                lifted > archon_core::now() + chrono::Duration::days(6),
                "{lifted}"
            ),
        }
        let raised = h.backend.updates();
        assert!(
            raised
                .iter()
                .any(|(to, u)| *to == lead(&stage) && u.deadline == Some(lifted)),
            "Aether's deadline is lifted too: {raised:?}"
        );
    }
}

/// With no engine report, the stall watchdog's fallback spares a tree whose
/// foreground check still runs within its own limit.
#[tokio::test]
async fn the_watchdog_spares_a_check_still_running_on_an_unreported_engine() {
    let h = Harness::new().await;
    let (_, stage) = started(&h, "make ci on an older Aether").await;
    let agent = lead(&stage);
    let unreported = TreePulse {
        engine_alive: None,
        ..ALIVE
    };
    h.backend.set_pulse(&agent, unreported);
    let then = archon_core::now() - chrono::Duration::minutes(50);
    let call = OpenToolCall {
        id: "call_ci".into(),
        name: "Bash".into(),
        command: Some("make ci".into()),
        requested_at: then,
        last_event_at: then,
    };
    h.backend.set_open_call(&agent, call);
    heard(&h, &agent, "agent.usage_updated", 50);
    sweep(&h).await;
    assert_eq!(
        h.running().await[0].id,
        stage.id,
        "past the 45 min fallback, spared"
    );
}

/// Aether stops an older archond's stage at its stage deadline before the
/// lift: the agent is woken to go on, with no deadline and no wrap-up asked.
#[tokio::test]
async fn an_agent_stopped_at_an_old_stage_deadline_is_woken_to_go_on() {
    let h = Harness::new().await;
    let (_, stage) = started(&h, "stopped before the lift").await;
    let earlier = archon_core::now() - chrono::Duration::minutes(1);
    reserved_before_the_guard(&h, &stage, earlier, None).await;
    crate::deadline::stop_at_deadline(&h, &stage, true).await;

    let woken = h.running().await.remove(0);
    assert_eq!(
        woken.aether_agent, stage.aether_agent,
        "the same agent goes on"
    );
    let told = h.backend.resumed_with(&woken);
    assert!(told.contains("no longer exists"), "{told}");
    assert!(!told.contains("commit what works now"), "{told}");
    assert_eq!(common::stored_deadline(&h, &woken).await, None, "no limit");
}

/// The same stop on an item with a deadline: the woken stage, marked as this
/// archond's, holds the item's deadline, never a ten-minute one.
#[tokio::test]
async fn a_stage_stopped_at_an_old_deadline_keeps_its_items_deadline() {
    let h = Harness::new().await;
    let mut request = common::enqueue_request(
        common::REPO_NAME,
        common::PIPELINE,
        "stopped before the lift, with an item deadline",
        common::plan(),
    );
    request.deadline = Some(archon_core::now() + chrono::Duration::days(1));
    h.cli(archon_core::protocol::Request::Enqueue(request))
        .await
        .expect("enqueued");
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let item = common::stored_deadline(&h, &stage).await.expect("item's");
    let earlier = archon_core::now() - chrono::Duration::minutes(1);
    reserved_before_the_guard(&h, &stage, earlier, Some(item)).await;
    crate::deadline::stop_at_deadline(&h, &stage, true).await;

    let woken = h.running().await.remove(0);
    assert_eq!(woken.aether_agent, stage.aether_agent, "the same agent");
    let held = common::stored_deadline(&h, &woken).await;
    assert_eq!(held, Some(item), "the item's deadline, not a short wake");
    h.backend.set_pulse(&lead(&woken), ALIVE);
    heard(&h, &lead(&woken), "agent.usage_updated", 1);
    sweep(&h).await;
    assert_eq!(h.running().await[0].id, woken.id, "it goes on");
}
