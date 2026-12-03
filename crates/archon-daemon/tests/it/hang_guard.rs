//! The stage hang guard: a stage has no wall-clock limit and is stopped only
//! when no agent of its tree shows progress for `limits.hang_minutes`.

use crate::common;

use archon_aether::events::parse_event;
use archon_core::Timestamp;
use archon_core::aether_ids::AetherAgentId;
use archon_core::config::Config;
use archon_core::error::ArchonError;
use archon_core::id::{QuestionId, QueueItemId};
use archon_core::notify::{NotificationKind, Question};
use archon_core::ports::{OpenToolCall, TreePulse};
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::{dispatcher, pump};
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

#[tokio::test]
async fn lease_renewal_does_not_keep_a_silent_tree_alive() {
    let h = Harness::new().await;
    let (item, stage) = started(&h, "lease is still renewed").await;
    let agent = lead(&stage);
    let pulse = TreePulse {
        last_event_at: Some(archon_core::now()),
        ..ALIVE
    };
    h.backend.set_pulse(&agent, pulse);
    heard(&h, &agent, "agent.turn_completed", 600);
    sweep(&h).await;
    assert_ne!(h.running().await[0].id, stage.id);
    assert!(h.backend.cancelled().contains(&agent));
    assert!(h.stages(&item).await[0].infrastructure_failure);
}

#[tokio::test]
async fn a_grandchilds_tool_result_on_the_fleet_stream_is_progress() {
    let h = Harness::new().await;
    let (_, stage) = started(&h, "a grandchild finishes a tool call").await;
    let agent = lead(&stage);
    let child = h.backend.delegate(&agent, MODEL);
    let grandchild = h.backend.delegate(&child, MODEL);
    heard(&h, &agent, "agent.turn_completed", 40);
    h.backend.complete_delegated_with(
        &grandchild,
        StageOutcome::Completed {
            summary: "finished".into(),
            structured: None,
        },
    );
    let event = parse_event(serde_json::json!({
        "id": "evt_1", "seq": 1, "at": archon_core::now(),
        "actor": {"type": "system"}, "agent_id": grandchild,
        "kind": {"type": "tool.succeeded", "call": "call_1"}
    }))
    .expect("a tool event");
    assert!(pump::FLEET_EVENT_TYPES.contains(&event.kind.label()));
    pump::handle_fleet_event(&h.ctx, &event)
        .await
        .expect("fleet event");
    sweep(&h).await;
    assert_eq!(h.running().await[0].id, stage.id);
    assert!(!h.backend.cancelled().contains(&agent));
}

#[tokio::test]
async fn only_assistant_transcript_entries_keep_a_quiet_tree_running() {
    for (role, text, working) in [
        ("assistant", "new output", true),
        ("assistant", "  ", false),
        ("assistant", " \t\n ", false),
        ("user", "a message", false),
        ("system", "a message", false),
    ] {
        let h = Harness::new().await;
        let (item, stage) = started(&h, "a child gets or generates a message").await;
        let agent = lead(&stage);
        let child = h.backend.delegate(&agent, MODEL);
        heard(&h, &agent, "agent.turn_completed", 40);
        let event = parse_event(serde_json::json!({
            "id": "evt_1", "seq": 1, "at": archon_core::now(),
            "actor": {"type": "system"}, "agent_id": child,
            "kind": {"type": "agent.message", "role": role,
                     "content": [{"type": "text", "text": text}]}
        }))
        .expect("a transcript event");
        assert!(pump::FLEET_EVENT_TYPES.contains(&event.kind.label()));
        pump::handle_fleet_event(&h.ctx, &event)
            .await
            .expect("fleet event");
        sweep(&h).await;
        let still_running = h.running().await.iter().any(|run| run.id == stage.id);
        assert_eq!(still_running, working, "{role} {text:?}");
        assert_eq!(h.backend.cancelled().contains(&agent), !working, "{role}");
        if !working {
            let original = h
                .stages(&item)
                .await
                .into_iter()
                .find(|run| run.id == stage.id);
            assert!(
                original.is_some_and(|run| matches!(run.state, StageState::Failed { .. })),
                "the original stage failed after {role} {text:?}"
            );
        }
    }
}

#[tokio::test]
async fn progress_after_a_quiet_snapshot_prevents_the_cancel() {
    let mut config = Config::default();
    config.review.auto_repair = false;
    config.limits.stall_minutes = 0;
    let h = Harness::with_config(config).await;
    let (_, stage) = started(&h, "a child progresses during the scan").await;
    let agent = lead(&stage);
    let child = h.backend.delegate(&agent, MODEL);
    heard(&h, &agent, "agent.turn_completed", 40);
    let ctx = h.ctx.clone();
    h.backend.after_next_open_call(move || {
        ctx.activity
            .saw_event(&child, "tool.succeeded", archon_core::now());
    });
    sweep(&h).await;
    assert_eq!(h.running().await[0].id, stage.id);
    assert!(!h.backend.cancelled().contains(&agent));
    assert!(h.kv(&format!("stall_intent:{}", stage.id)).await.is_none());
}

#[tokio::test]
async fn an_item_question_opened_during_confirmation_prevents_the_cancel() {
    let mut config = Config::default();
    config.review.auto_repair = false;
    config.limits.stall_minutes = 0;
    let h = Harness::with_config(config).await;
    let (item, stage) = started(&h, "a question opens during confirmation").await;
    let agent = lead(&stage);
    heard(&h, &agent, "agent.turn_completed", 40);
    let ctx = h.ctx.clone();
    let backend = h.backend.clone();
    let question = QuestionId::new();
    let id = question.clone();
    h.backend.after_next_open_call(move || {
        backend.after_next_open_call(move || {
            ctx.store
                .try_lock()
                .expect("no lock during backend reads")
                .insert_question(&Question {
                    id,
                    number: 0,
                    text: "Continue with this item?".into(),
                    options: vec![],
                    item: Some(item),
                    aether: None,
                    asked_by: None,
                    asked_at: archon_core::now(),
                    answer: None,
                    answered_at: None,
                })
                .expect("item question opened during confirmation");
        });
    });
    sweep(&h).await;
    let open = h.ctx.store.lock().await.questions(true).unwrap();
    assert!(open.iter().any(|q| q.id == question));
    assert_eq!(h.running().await[0].id, stage.id);
    assert!(!h.backend.cancelled().contains(&agent));
    assert!(h.kv(&format!("stall_intent:{}", stage.id)).await.is_none());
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
    spawn
        .as_object_mut()
        .expect("an object")
        .remove("hang_guarded");
    // An older archond wrote no timeout_wake: its wrap-up wake says only deadline_wake.
    spawn
        .as_object_mut()
        .expect("an object")
        .remove("timeout_wake");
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
        assert_eq!(stored_spawn(&h, &stage).await["hang_guarded"], true);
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

async fn stored_spawn(h: &Harness, stage: &StageRun) -> serde_json::Value {
    let raw = h
        .kv(&format!("spawn_request:{}", stage.id))
        .await
        .expect("stored spawn");
    serde_json::from_str(&raw).expect("spawn JSON")
}

#[tokio::test]
async fn legacy_migration_waits_for_a_live_helper_to_accept_its_deadline_raise() {
    let mut h = Harness::new().await;
    let (_, stage) = started(&h, "helper refuses an old deadline lift once").await;
    let agent = lead(&stage);
    let old = archon_core::now() + chrono::Duration::minutes(5);
    let item = archon_core::now() + chrono::Duration::days(1);
    let helper = h.backend.delegate(&agent, MODEL);
    h.backend.keep_live(&helper);
    h.backend.limit_delegated(&helper, old);
    reserved_before_the_guard(&h, &stage, old, Some(item)).await;
    let backend = h.backend.clone();
    h.backend.on_next_update(move || {
        backend.fail_next_update(ArchonError::Invalid("helper refused its raise once".into()));
    });
    sweep(&h).await;

    assert_eq!(common::stored_deadline(&h, &stage).await, Some(old));
    assert_ne!(stored_spawn(&h, &stage).await["hang_guarded"], true);
    assert!(
        h.backend
            .updates()
            .iter()
            .any(|(to, u)| *to == agent && u.deadline == Some(item))
    );
    assert!(!h.backend.updates().iter().any(|(to, _)| *to == helper));

    h.restart();
    archon_daemon::executor::recover(&h.ctx)
        .await
        .expect("recover legacy row");
    sweep(&h).await;
    assert_eq!(h.running().await[0].id, stage.id);
    assert!(
        h.backend
            .updates()
            .iter()
            .any(|(to, u)| *to == helper && u.deadline == Some(item))
    );
    assert_eq!(common::stored_deadline(&h, &stage).await, Some(item));
    assert_eq!(stored_spawn(&h, &stage).await["hang_guarded"], true);
}

#[tokio::test]
async fn a_legacy_deadline_past_its_item_is_migrated_to_the_item() {
    let h = Harness::new().await;
    let (_, stage) = started(&h, "a legacy deadline beyond its item").await;
    let item = archon_core::now() + chrono::Duration::hours(1);
    let old = item + chrono::Duration::minutes(5);
    let helper = h.backend.delegate(&lead(&stage), MODEL);
    h.backend.limit_delegated(&helper, old);
    reserved_before_the_guard(&h, &stage, old, Some(item)).await;
    sweep(&h).await;
    assert_eq!(stored_spawn(&h, &stage).await["hang_guarded"], true);
    assert_eq!(common::stored_deadline(&h, &stage).await, Some(item));
    let updates = h.backend.updates();
    for expected in [lead(&stage), helper] {
        assert!(
            updates
                .iter()
                .any(|(agent, update)| *agent == expected && update.deadline == Some(item)),
            "{expected}: {updates:?}"
        );
    }
}

#[tokio::test]
async fn a_grandchild_delegated_during_migration_keeps_the_deadline_repair_pending() {
    let h = Harness::new().await;
    let _aether = common::connect_aether_for_delegations(&h).await;
    let (_, stage) = started(&h, "delegates while its old deadline is capped").await;
    let item = archon_core::now() + chrono::Duration::hours(1);
    let old = item + chrono::Duration::minutes(5);
    let agent = lead(&stage);
    let child = h.backend.delegate(&agent, common::REVIEW_MODEL);
    reserved_before_the_guard(&h, &stage, item, Some(item)).await;
    pump::handle_fleet_event(&h.ctx, &crate::deadline::delegated_by(&agent, &child))
        .await
        .expect("recorded the parent");
    h.backend.limit_delegated(&child, old);
    let (created, received) = std::sync::mpsc::channel();
    let backend = h.backend.clone();
    let parent = child.clone();
    h.backend.on_next_update(move || {
        let grandchild = backend.delegate(&parent, common::REVIEW_MODEL);
        backend.limit_delegated(&grandchild, old);
        created.send(grandchild).expect("recorded the grandchild");
    });
    sweep(&h).await;
    let grandchild = received
        .try_recv()
        .expect("a helper delegated while capping");
    assert_ne!(stored_spawn(&h, &stage).await["hang_guarded"], true);
    pump::handle_fleet_event(&h.ctx, &crate::deadline::delegated_by(&child, &grandchild))
        .await
        .expect("reconciled the new child");
    assert!(
        h.backend
            .updates()
            .iter()
            .any(|(agent, update)| { *agent == grandchild && update.deadline == Some(item) })
    );
}

#[tokio::test]
async fn a_held_legacy_stage_stops_when_its_item_deadline_has_passed() {
    let h = Harness::new().await;
    let (id, stage) = started(&h, "approval outlasts the item").await;
    let now = archon_core::now();
    let item = now - chrono::Duration::minutes(2);
    let agent = lead(&stage);
    reserved_before_the_guard(&h, &stage, now + chrono::Duration::hours(1), Some(item)).await;
    h.backend.set_pulse(
        &agent,
        TreePulse {
            held: true,
            held_for_cause: true,
            ..ALIVE
        },
    );
    sweep(&h).await;
    assert!(h.backend.cancelled().contains(&agent));
    assert_eq!(h.stages(&id).await[0].state, StageState::TimedOut);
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
    let stage = crate::deadline::steered_alone(&h, common::REVIEW_MODEL).await;
    assert_ne!(
        &stage.choice,
        stage.current_choice(),
        "the stored plan uses another model"
    );
    let earlier = archon_core::now() - chrono::Duration::minutes(1);
    reserved_before_the_guard(&h, &stage, earlier, None).await;
    let resumed_after = archon_core::now();
    crate::deadline::stop_at_deadline(&h, &stage, true).await;

    let woken = h.running().await.remove(0);
    assert_eq!(
        woken.aether_agent, stage.aether_agent,
        "the same agent goes on"
    );
    let told = h.backend.resumed_with(&woken);
    assert!(told.contains("no longer exists"), "{told}");
    assert!(!told.contains("commit what works now"), "{told}");
    assert_eq!(&woken.choice, stage.current_choice());
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent");
    assert_renewed_park(&h, &woken, resumed_after).await;
}

async fn assert_renewed_park(h: &Harness, stage: &StageRun, resumed_after: Timestamp) {
    let seven_days = chrono::Duration::days(7);
    let until = common::stored_deadline(h, stage)
        .await
        .expect("renewed park");
    assert!(until >= resumed_after + seven_days && until <= archon_core::now() + seven_days);
    assert!(stored_spawn(h, stage).await["item_deadline"].is_null());
    assert!(h.backend.updates().iter().any(|(agent, update)| {
        *agent == lead(stage) && update.deadline == Some(until) && update.choice.is_none()
    }));
}

#[tokio::test]
async fn a_pre_upgrade_resume_without_a_stored_park_gets_its_timer_back() {
    let h = Harness::new().await;
    let (_, stage) = started(&h, "already resumed when upgrading").await;
    let old = archon_core::now() - chrono::Duration::minutes(1);
    reserved_before_the_guard(&h, &stage, old, None).await;
    crate::deadline::stop_at_deadline(&h, &stage, true).await;
    let resumed = h.running().await.remove(0);
    assert_eq!(resumed.aether_agent, stage.aether_agent);
    let mut stored = stored_spawn(&h, &resumed).await;
    assert!(stored["resume"].is_object(), "a resumed row");
    stored["request"]["deadline"] = serde_json::Value::Null;
    h.ctx
        .store
        .lock()
        .await
        .kv_set(
            &format!("spawn_request:{}", resumed.id),
            &stored.to_string(),
        )
        .expect("stored pre-upgrade row");
    let before = archon_core::now();
    sweep(&h).await;
    assert_eq!(h.running().await[0].id, resumed.id);
    assert_renewed_park(&h, &resumed, before).await;
}

/// An item with a deadline a day off, its first stage reserved by an older
/// archond and stopped at that one's stage deadline before the lift; returns
/// the stage, its wake and the item's deadline.
async fn woken_past_an_old_deadline(h: &Harness) -> (StageRun, StageRun, Timestamp) {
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
    let item = common::stored_deadline(h, &stage).await.expect("item's");
    let earlier = archon_core::now() - chrono::Duration::minutes(1);
    reserved_before_the_guard(h, &stage, earlier, Some(item)).await;
    crate::deadline::stop_at_deadline(h, &stage, true).await;
    let woken = h.running().await.remove(0);
    assert_eq!(woken.aether_agent, stage.aether_agent, "the same agent");
    (stage, woken, item)
}

/// The same stop on an item with a deadline: the woken stage, marked as this
/// archond's, holds the item's deadline, never a ten-minute one.
#[tokio::test]
async fn a_stage_stopped_at_an_old_deadline_keeps_its_items_deadline() {
    let h = Harness::new().await;
    let (_, woken, item) = woken_past_an_old_deadline(&h).await;
    let held = common::stored_deadline(&h, &woken).await;
    assert_eq!(held, Some(item), "the item's deadline, not a short wake");
    h.backend.set_pulse(&lead(&woken), ALIVE);
    heard(&h, &lead(&woken), "agent.usage_updated", 1);
    sweep(&h).await;
    assert_eq!(h.running().await[0].id, woken.id, "it goes on");
}

/// The ten-minute wrap-up wake an older archond granted, as it stored it, or
/// as the sweep stores it once `lifted` to its item's deadline.
async fn an_old_wrap_up_wake(h: &Harness, lifted: bool) -> (StageRun, Timestamp) {
    let (_, woken) = crate::deadline::woken_at_deadline(h).await;
    let key = format!("spawn_request:{}", woken.id);
    let raw = h.kv(&key).await.expect("a stored spawn");
    let spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
    assert_eq!(spawn["deadline_wake"], true, "a wrap-up wake");
    assert_eq!(
        spawn["timeout_wake"], true,
        "this archond marks a timeout's wake"
    );
    let item: Timestamp = serde_json::from_value(spawn["item_deadline"].clone()).expect("item's");
    let ends = match lifted {
        true => item,
        false => archon_core::now() + chrono::Duration::minutes(9),
    };
    reserved_before_the_guard(h, &woken, ends, Some(item)).await;
    (woken, item)
}

/// Aether stops it at that obsolete deadline before the lift: it is woken
/// again to go on, the earlier timeout spending no wake of this archond's.
#[tokio::test]
async fn an_old_wrap_up_wake_stopped_before_the_lift_goes_on() {
    let h = Harness::new().await;
    let (wake, item) = an_old_wrap_up_wake(&h, false).await;
    crate::deadline::stop_at_deadline(&h, &wake, true).await;

    let settled = h.ctx.store.lock().await.stage_run(&wake.id).unwrap();
    assert_eq!(settled.state, StageState::TimedOut, "replaced, not final");
    let again = h.running().await.remove(0);
    assert_eq!(again.aether_agent, wake.aether_agent, "the same agent");
    assert_eq!(h.backend.woken().len(), 2, "woken again");
    let told = h.backend.resumed_with(&again);
    assert!(told.contains("no longer exists"), "{told}");
    let held = common::stored_deadline(&h, &again).await;
    assert_eq!(held, Some(item), "the item's deadline, not a short wake");
}

/// A legacy wrap-up at the item deadline becomes an ordinary attempt.
#[tokio::test]
async fn an_old_wrap_up_wake_keeps_its_infrastructure_retries() {
    let mut h = Harness::new().await;
    let (wake, _) = an_old_wrap_up_wake(&h, true).await;
    h.restart();
    archon_daemon::executor::recover(&h.ctx)
        .await
        .expect("recover the pre-upgrade stage");
    sweep(&h).await;
    let migrated = stored_spawn(&h, &wake).await;
    assert_eq!(migrated["hang_guarded"], true, "the row was migrated");
    assert!(migrated["deadline_wake"].is_null(), "no wrap-up remains");
    assert_eq!(
        migrated["timeout_wake"], true,
        "the old wake is still accounted for"
    );

    h.settle_running(|_| archon_core::run::StageOutcome::Failed {
        error: "engine died".into(),
        infra: true,
    })
    .await;
    h.dispatch().await;
    let settled = h.ctx.store.lock().await.stage_run(&wake.id).unwrap();
    assert!(
        matches!(settled.state, StageState::Failed { .. }),
        "{settled:?}"
    );
    assert_eq!(h.running().await.len(), 1, "retried");
}

/// A Bash call `command` opened `minutes` ago, with nothing since.
fn bash_call(command: &str, minutes: i64) -> OpenToolCall {
    let then = archon_core::now() - chrono::Duration::minutes(minutes);
    OpenToolCall {
        id: format!("call_{minutes}"),
        name: "Bash".into(),
        command: Some(command.into()),
        requested_at: then,
        last_event_at: then,
    }
}

/// A running stage whose lead sits `minutes` in one call while its engine
/// lives and Aether renews its lease, which is no output.
async fn hung_lead(h: &Harness, minutes: i64) -> (QueueItemId, StageRun) {
    let (item, stage) = started(h, "hung in a call").await;
    let agent = lead(&stage);
    let renewed = TreePulse {
        last_event_at: Some(archon_core::now()),
        ..ALIVE
    };
    h.backend.set_pulse(&agent, renewed);
    h.backend
        .set_open_call(&agent, bash_call("sleep 99999", minutes));
    heard(h, &agent, "tool.call_started", minutes);
    (item, stage)
}

/// Mark `stage`'s lead as interrupted for a hung call `minutes` ago.
async fn interrupted_before(h: &Harness, stage: &StageRun, minutes: i64) {
    let at = (archon_core::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
    let mark = format!("hung_tool:{}", stage.id);
    h.ctx.store.lock().await.kv_set(&mark, &at).expect("kv");
}

/// The watchdog's 20 min stops no tree whose engines are dead: the hang guard
/// does, after its window, with its own reason.
#[tokio::test]
async fn a_dead_engine_tree_waits_the_window_then_stops_as_a_hang() {
    for (minutes, stopped) in [(25, false), (31, true)] {
        let h = Harness::new().await;
        let (item, stage) = started(&h, "its engine died").await;
        let dead = TreePulse {
            engine_alive: Some(false),
            ..ALIVE
        };
        h.backend.set_pulse(&lead(&stage), dead);
        heard(&h, &lead(&stage), "agent.turn_completed", minutes);
        sweep(&h).await;
        let first = h.stages(&item).await.remove(0);
        if !stopped {
            assert_eq!(
                first.state,
                StageState::Running,
                "{minutes} min: inside the window"
            );
            continue;
        }
        let StageState::Failed { error } = &first.state else {
            panic!("past the window it stops: {:?}", first.state);
        };
        let said = "agent stalled: stopped by the hang guard after no progress for 31 min";
        assert!(error.starts_with(said), "{error}");
    }
}

/// A call quiet past the watchdog's 20 min but within the window is progress:
/// never interrupted, nor stopped after an earlier interrupt.
#[tokio::test]
async fn a_call_quiet_within_the_window_is_neither_interrupted_nor_stopped() {
    for marked in [false, true] {
        let h = Harness::new().await;
        let (_, stage) = hung_lead(&h, 25).await;
        if marked {
            interrupted_before(&h, &stage, 25).await;
        }
        sweep(&h).await;
        assert!(h.backend.interrupts().is_empty(), "marked {marked}");
        assert_eq!(h.running().await[0].id, stage.id, "marked {marked}");
    }
}

/// A helper's call open within its limit is progress of the tree.
#[tokio::test]
async fn a_helpers_open_call_spares_a_lead_hung_past_the_window() {
    let h = Harness::new().await;
    let (_, stage) = hung_lead(&h, 35).await;
    let child = h.backend.delegate(&lead(&stage), MODEL);
    h.backend.set_open_call(&child, bash_call("cargo build", 5));
    sweep(&h).await;
    assert!(h.backend.interrupts().is_empty(), "the helper works");
    assert_eq!(h.running().await[0].id, stage.id);
}

/// Past the window the lead is interrupted once to recover; hung again, the
/// stage stops as a hang naming the window and the last activity.
#[tokio::test]
async fn a_lead_hung_past_the_window_is_interrupted_then_stopped_as_a_hang() {
    let h = Harness::new().await;
    let (item, stage) = hung_lead(&h, 31).await;
    let agent = lead(&stage);
    sweep(&h).await;
    assert_eq!(h.backend.interrupts(), vec![agent.clone()], "woken once");
    assert_eq!(h.running().await[0].id, stage.id, "the same agent goes on");

    interrupted_before(&h, &stage, 31).await;
    h.backend
        .set_open_call(&agent, bash_call("sleep 99999", 31));
    heard(&h, &agent, "tool.call_started", 31);
    sweep(&h).await;
    assert_eq!(h.backend.interrupts().len(), 1, "a stop, not another wake");
    let failed = h.stages(&item).await.remove(0);
    let StageState::Failed { error } = &failed.state else {
        panic!("hung again, it stops: {:?}", failed.state);
    };
    let said = format!(
        "agent stalled: stopped by the hang guard after no progress for 31 min \
         (limits.hang_minutes = 30); last activity: `tool.call_started` from {agent}"
    );
    assert!(error.starts_with(&said), "{error}");
    assert!(
        error.contains("; tool call Bash"),
        "the hang it saw: {error}"
    );
    assert!(error.contains("hung again for 31 min"), "{error}");
}

/// A lead interrupted past the window that cannot be woken stops as a hang,
/// its error keeping the failed wake and its cause.
#[tokio::test]
async fn a_hung_lead_that_cannot_be_woken_keeps_the_cause_in_its_error() {
    let h = Harness::new().await;
    let (item, stage) = hung_lead(&h, 31).await;
    h.backend
        .fail_next_message(ArchonError::Invalid("agent is archived".into()));
    sweep(&h).await;
    assert_eq!(h.backend.interrupts(), vec![lead(&stage)], "interrupted");
    let failed = h.stages(&item).await.remove(0);
    let StageState::Failed { error } = &failed.state else {
        panic!("an unwoken lead stops: {:?}", failed.state);
    };
    let said = "agent stalled: stopped by the hang guard after no progress for 31 min";
    assert!(error.starts_with(said), "{error}");
    assert!(error.contains("its agent was not woken"), "{error}");
    assert!(error.contains("agent is archived"), "the cause: {error}");
}

#[tokio::test]
async fn delayed_child_progress_vetoes_a_stop_after_failed_tool_recovery() {
    let h = Harness::new().await;
    let (_, stage) = hung_lead(&h, 31).await;
    let agent = lead(&stage);
    let child = h.backend.delegate(&agent, MODEL);
    let occurred = archon_core::now() - chrono::Duration::minutes(1);
    let ctx = h.ctx.clone();
    h.backend.on_next_interrupt(move || {
        ctx.activity.saw_event(&child, "tool.succeeded", occurred);
    });
    h.backend
        .fail_next_message(ArchonError::Invalid("wake refused".into()));
    sweep(&h).await;
    assert_eq!(h.backend.interrupts(), vec![agent.clone()]);
    assert_eq!(h.running().await[0].id, stage.id);
    assert!(!h.backend.cancelled().contains(&agent));
}

#[tokio::test]
async fn a_new_hold_or_helper_call_vetoes_a_stop_after_failed_tool_recovery() {
    for held in [false, true] {
        let h = Harness::new().await;
        let (_, stage) = hung_lead(&h, 31).await;
        let agent = lead(&stage);
        let child = h.backend.delegate(&agent, MODEL);
        let backend = h.backend.clone();
        let lead = agent.clone();
        h.backend.on_next_interrupt(move || {
            if held {
                backend.set_pulse(
                    &lead,
                    TreePulse {
                        held: true,
                        held_for_cause: true,
                        ..ALIVE
                    },
                );
            } else {
                backend.set_open_call(&child, bash_call("cargo build", 1));
            }
        });
        h.backend
            .fail_next_message(ArchonError::Invalid("wake refused".into()));
        sweep(&h).await;
        assert_eq!(h.backend.interrupts(), vec![agent.clone()]);
        assert_eq!(h.running().await[0].id, stage.id, "held={held}");
        assert!(!h.backend.cancelled().contains(&agent), "held={held}");
    }
}
/// Woken past an old stage deadline, then stopped at a deadline this archond
/// set: the old timeout spends no timeout retry, so it gets its wrap-up wake.
#[tokio::test]
async fn a_timeout_after_the_migration_wake_still_gets_its_wrap_up_wake() {
    let h = Harness::new().await;
    let (stage, woken, _) = woken_past_an_old_deadline(&h).await;
    crate::deadline::stop_at_deadline(&h, &woken, true).await;

    let settled = h.ctx.store.lock().await.stage_run(&woken.id).unwrap();
    assert_eq!(settled.state, StageState::TimedOut, "{settled:?}");
    let mut running = h.running().await;
    assert_eq!(running.len(), 1, "woken to wrap up: {running:?}");
    let wrap_up = running.remove(0);
    assert_eq!(wrap_up.aether_agent, stage.aether_agent, "the same agent");
    assert_eq!(h.backend.woken().len(), 2, "woken twice");
    let raw = h.kv(&format!("spawn_request:{}", wrap_up.id)).await;
    let spawn: serde_json::Value = serde_json::from_str(&raw.expect("stored")).expect("json");
    assert_eq!(spawn["deadline_wake"], true, "a wrap-up wake: {spawn}");
}

/// An older archond's wrap-up wake stopped before the lift and woken to go on
/// keeps the slot's infrastructure wake: neither timeout wake took it.
#[tokio::test]
async fn an_infrastructure_failure_after_the_migration_wake_wakes_the_agent() {
    let h = Harness::new().await;
    let (wake, _) = an_old_wrap_up_wake(&h, false).await;
    crate::deadline::stop_at_deadline(&h, &wake, true).await;
    let again = h.running().await.remove(0);
    assert_eq!(h.backend.woken().len(), 2, "woken past the old deadline");

    h.backend.fail_agent(&lead(&again));
    h.settle_running(|_| archon_core::run::StageOutcome::Failed {
        error: "engine died".into(),
        infra: true,
    })
    .await;
    h.dispatch().await;
    let settled = h.ctx.store.lock().await.stage_run(&again.id).unwrap();
    assert!(
        matches!(settled.state, StageState::Failed { .. }),
        "{settled:?}"
    );
    let running = h.running().await;
    assert_eq!(running.len(), 1, "retried: {running:?}");
    assert_eq!(
        running[0].aether_agent, again.aether_agent,
        "woken in place"
    );
    assert_eq!(h.backend.woken().len(), 3, "the infrastructure wake");
}
