//! The engine-login hold (ARCHITECTURE §7.3): a stage agent that fails on its
//! engine's login holds that engine with one `Blocker`, its stage waits
//! without spending an infra retry, and once a probe finds the engine logged
//! in the same agents are woken, each once. Other engines go on.

use crate::common;

use std::time::Instant;

use archon_aether::AetherEvent;
use archon_aether::events::EventKind;
use archon_core::model_evidence::ModelEvidenceQuery;
use archon_core::notify::NotificationKind;
use archon_core::protocol::{Reply, Request};
use archon_core::queue::QueueState;
use archon_core::run::{StageOutcome, StageState};
use archon_daemon::engine_login::LoginCause;
use archon_daemon::pump;
use common::Harness;
use serde_json::json;

const ENGINE: &str = "claude-code";
const LOGIN: &str = "model error from claude-code/claude-sonnet-5: Auth: OAuth token has expired \
                     token=sk-ant-oat01-secret password account";
/// What [`LOGIN`] carries that may be a secret: no alert, log or status shows it.
const SECRETS: [&str; 2] = ["sk-ant", "account"];
const CAUSE: LoginCause = LoginCause::StageFailed;

fn login_failed(_: &archon_core::run::StageRun) -> StageOutcome {
    StageOutcome::Failed {
        error: LOGIN.into(),
        infra: true,
    }
}

/// Two running items whose agents then fail on their engine's login, which
/// stays logged out; returns their agents.
async fn two_failed_on_login(h: &Harness) -> Vec<archon_core::aether_ids::AetherAgentId> {
    h.enqueue("first item").await;
    h.enqueue("second item").await;
    h.dispatch().await;
    let running = h.running().await;
    assert_eq!(running.len(), 2, "both items run");
    let agents: Vec<_> = running
        .iter()
        .map(|s| s.aether_agent.clone().expect("an agent"))
        .collect();
    for agent in &agents {
        h.backend.fail_agent(agent);
    }
    h.backend.log_out(ENGINE, "claude-code is not logged in");
    h.settle_running(login_failed).await;
    agents
}

#[tokio::test]
async fn a_login_failure_holds_its_engine_and_wakes_the_same_agents_once_it_works() {
    let h = Harness::new().await;
    let agents = two_failed_on_login(&h).await;
    h.dispatch().await;
    h.dispatch().await;

    assert!(h.backend.woken().is_empty(), "no wake while logged out");
    assert_eq!(h.backend.requests().len(), 2, "no fresh agent either");
    assert!(h.backend.login_probes().iter().all(|p| p == ENGINE));
    assert!(!h.backend.login_probes().is_empty(), "the engine is probed");
    let blockers = h.notices(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "one for the engine: {blockers:?}");
    assert!(blockers[0].contains("Engine `claude-code` cannot log in"));
    assert!(blockers[0].contains(CAUSE.text()), "{blockers:?}");
    let progress = h.notices(NotificationKind::Progress).await;
    let shown = blockers.iter().chain(&progress);
    assert!(
        shown
            .into_iter()
            .all(|t| SECRETS.iter().all(|s| !t.contains(s)))
    );
    let waiting = h.live_stages().await;
    assert_eq!(waiting.len(), 2, "each stage waits: {waiting:?}");
    assert!(waiting.iter().all(|s| s.state == StageState::Spawning));
    let progress = h.notices(NotificationKind::Progress).await;
    assert!(
        progress.iter().any(|p| p.contains("no retry spent")),
        "{progress:?}"
    );

    h.backend.log_in(ENGINE);
    h.dispatch().await;
    let mut woken = h.backend.woken();
    woken.sort();
    let mut expected = agents.clone();
    expected.sort();
    assert_eq!(woken, expected, "the same agents, each once");
    assert_eq!(h.backend.requests().len(), 2, "woken, not replaced");
    assert!(!h.ctx.engines.is_held(ENGINE));
    let running = h.running().await;
    assert_eq!(running.len(), 2);
    for stage in &running {
        let told = h.backend.resumed_with(stage);
        assert!(told.contains("Auth: OAuth token has expired"), "{told}");
        assert_eq!(told.matches("Archon now stops you").count(), 1, "{told}");
    }
    let lifted = h.notices(NotificationKind::Outcome).await;
    let lines = lifted.iter().filter(|l| l.contains("logs in again after"));
    assert_eq!(lines.count(), 1, "{lifted:?}");

    h.dispatch().await;
    assert_eq!(h.backend.woken().len(), 2, "no duplicate wake");
    assert_eq!(h.notices(NotificationKind::Blocker).await.len(), 1);
}

#[tokio::test]
async fn a_login_failure_spends_no_infra_retry_and_is_no_model_evidence() {
    let h = Harness::new().await;
    let item = h.enqueue("fails on its login twice").await;
    h.dispatch().await;
    for _ in 0..2 {
        let agent = h.running().await[0].aether_agent.clone().unwrap();
        h.backend.fail_agent(&agent);
        h.settle_running(login_failed).await;
        h.dispatch().await;
    }
    // `infra_retries = 1`: an infrastructure failure would have ended it.
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    assert_eq!(h.backend.woken().len(), 2, "woken after each failure");
    assert_eq!(h.backend.requests().len(), 1, "one agent throughout");
    let blockers = h.notices(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "a relapse is not news: {blockers:?}");

    let reply = h
        .cli(Request::ModelEvidence(ModelEvidenceQuery::default()))
        .await
        .unwrap();
    let Reply::ModelEvidence(report) = reply else {
        panic!("evidence reply");
    };
    let row = report.rows.iter().find(|r| r.stage == "implement").unwrap();
    assert_eq!(row.attempts, 1, "only the running attempt counts");
}

#[tokio::test]
async fn a_failure_that_is_not_a_login_holds_no_engine() {
    let h = Harness::new().await;
    h.enqueue("engine died").await;
    h.dispatch().await;
    let agent = h.running().await[0].aether_agent.clone().unwrap();
    h.backend.fail_agent(&agent);
    h.settle_running(|_| StageOutcome::Failed {
        error: "engine died".into(),
        infra: true,
    })
    .await;
    h.dispatch().await;
    assert!(!h.ctx.engines.any_held());
    assert!(h.backend.login_probes().is_empty());
    assert!(h.notices(NotificationKind::Blocker).await.is_empty());
    assert_eq!(h.backend.woken(), [agent], "the usual infra wake");
}

#[tokio::test]
async fn a_held_engine_takes_no_new_agent_while_another_engine_goes_on() {
    let h = Harness::new().await;
    h.ctx.engines.report("codex", CAUSE, Instant::now());
    h.backend.log_out("codex", "codex is not logged in");
    h.enqueue("runs on claude-code").await;
    h.dispatch().await;
    assert_eq!(h.running().await.len(), 1, "another engine is held");

    h.ctx.engines.report(ENGINE, CAUSE, Instant::now());
    h.backend.log_out(ENGINE, "claude-code is not logged in");
    h.enqueue("waits for claude-code").await;
    h.dispatch().await;
    assert_eq!(h.backend.requests().len(), 1, "no agent on a held engine");
    let spawning = h.live_stages().await;
    assert!(spawning.iter().any(|s| s.state == StageState::Spawning));

    h.backend.log_in(ENGINE);
    h.dispatch().await;
    assert_eq!(h.backend.requests().len(), 2, "it starts once logged in");
    assert!(h.ctx.engines.is_held("codex"), "still out");
}

#[tokio::test]
async fn a_restart_keeps_holding_the_engine_without_a_second_blocker() {
    let mut h = Harness::new().await;
    let agents = two_failed_on_login(&h).await;
    h.dispatch().await;
    assert!(h.backend.woken().is_empty());

    h.restart();
    assert!(h.ctx.engines.is_held(ENGINE), "restored from the store");
    h.dispatch().await;
    assert!(h.backend.woken().is_empty(), "still held after the restart");
    assert_eq!(h.notices(NotificationKind::Blocker).await.len(), 1);

    h.backend.log_in(ENGINE);
    h.dispatch().await;
    assert_eq!(h.backend.woken().len(), agents.len(), "each woken once");
    assert_eq!(h.kv(archon_daemon::engine_login::HOLDS_KEY).await, None);
}

/// The stored deadline of the stage run `id`'s spawn.
async fn stored_deadline(h: &Harness, id: &archon_core::id::StageRunId) -> archon_core::Timestamp {
    let raw = h.kv(&format!("spawn_request:{id}")).await.expect("stored");
    let spawn: serde_json::Value = serde_json::from_str(&raw).unwrap();
    serde_json::from_value(spawn["request"]["deadline"].clone()).expect("a deadline")
}

#[tokio::test]
async fn a_waiting_wake_gets_back_the_time_it_waited() {
    let h = Harness::new().await;
    h.enqueue("waits on its login").await;
    h.dispatch().await;
    let agent = h.running().await[0].aether_agent.clone().unwrap();
    h.backend.fail_agent(&agent);
    h.backend.log_out(ENGINE, "claude-code is not logged in");
    h.settle_running(login_failed).await;
    h.dispatch().await;
    let waiting = h.live_stages().await.remove(0);
    let reserved = stored_deadline(&h, &waiting.id).await;

    let wait = std::time::Duration::from_millis(1100);
    tokio::time::sleep(wait).await;
    h.backend.log_in(ENGINE);
    h.dispatch().await;
    assert_eq!(h.backend.woken(), [agent]);
    let moved = stored_deadline(&h, &waiting.id).await;
    let waited = chrono::Duration::from_std(wait).unwrap();
    assert!(
        moved - reserved >= waited,
        "moved by the wait: {reserved} -> {moved}"
    );
    let woken = h.ctx.store.lock().await.stage_run(&waiting.id).unwrap();
    let told = h.backend.resumed_with(&woken);
    let at = moved.format("%Y-%m-%d %H:%M UTC").to_string();
    assert!(told.contains(&at), "told the moved deadline {at}: {told}");
    assert_eq!(told.matches("Archon now stops you").count(), 1, "{told}");
    assert_eq!(
        told.matches("Keep the last").count(),
        1,
        "the reserve: {told}"
    );
    assert!(told.contains("never makes unverified work pass"), "{told}");
}

/// Aether's `kind` for `stage`'s agent, as its event stream carries it.
fn event_of(stage: &archon_core::run::StageRun, kind: EventKind) -> AetherEvent {
    AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: stage.aether_agent.clone(),
        task: stage.aether_task.clone(),
        parent: None,
        run: None,
        kind,
    }
}

/// Aether fails each running stage's task with `error` and `structured`, as
/// its `task.failed` event says, and holds the agent failed so a wake revives it.
async fn tasks_fail(h: &Harness, error: &str, structured: Option<serde_json::Value>) {
    let running = h.running().await;
    assert!(!running.is_empty(), "a running stage fails");
    for stage in &running {
        h.backend.fail_agent(stage.aether_agent.as_ref().unwrap());
        let failed = EventKind::TaskFailed {
            error: error.into(),
            structured: structured.clone(),
        };
        pump::handle_fleet_event(&h.ctx, &event_of(stage, failed))
            .await
            .expect("handled");
    }
}

#[tokio::test]
async fn a_provider_auth_task_failure_fails_no_item_alerts_once_and_resumes_after_recovery() {
    let h = Harness::new().await;
    let first = h.enqueue("first item").await;
    let second = h.enqueue("second item").await;
    h.dispatch().await;
    assert_eq!(h.running().await.len(), 2, "both items run");
    h.backend
        .log_out(ENGINE, "claude-code: Failed to authenticate");
    let kind = serde_json::json!({"kind": "provider_auth", "provider": ENGINE});

    // The engine refuses N calls: each wake after a wrong recovery fails again.
    tasks_fail(&h, "the turn ended", Some(kind.clone())).await;
    h.dispatch().await;
    assert!(
        h.ctx.engines.is_held(ENGINE),
        "dispatch pauses on the engine"
    );
    assert!(!h.ctx.engines.is_held("codex"), "other engines go on");
    let reply = h.cli(Request::Status(Default::default())).await.unwrap();
    let Reply::Status(status) = reply else {
        panic!("a status reply");
    };
    assert_eq!(status.engine_holds.len(), 1, "status shows the pause");
    assert!(
        status.engine_holds[0]
            .describe()
            .contains("paused for auth")
    );
    h.backend.log_in(ENGINE);
    h.dispatch().await;
    assert_eq!(h.backend.woken().len(), 2, "woken once the probe passes");
    // A woken agent's end settles through its resumed turn, not a task event.
    for stage in h.running().await {
        h.backend.fail_agent(stage.aether_agent.as_ref().unwrap());
    }
    h.settle_running(|_| archon_core::engine_login::task_failed("ended again", Some(&kind)))
        .await;
    h.backend
        .log_out(ENGINE, "claude-code: Failed to authenticate");
    h.dispatch().await;

    for item in [&first, &second] {
        let state = h.state(&item.id).await;
        assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    }
    let blockers = h.notices(NotificationKind::Blocker).await;
    assert_eq!(blockers.len(), 1, "one alert per outage: {blockers:?}");
    assert!(blockers[0].contains("claude /login"), "{blockers:?}");
    assert!(blockers[0].contains("claude setup-token"), "{blockers:?}");

    h.backend.log_in(ENGINE);
    h.dispatch().await;
    assert_eq!(h.backend.woken().len(), 4, "the same agents resume again");
    assert_eq!(h.backend.requests().len(), 2, "woken, never replaced");
    assert!(!h.ctx.engines.any_held());
    let outcomes = h.notices(NotificationKind::Outcome).await;
    let recovered: Vec<_> = outcomes
        .iter()
        .filter(|o| o.contains("logs in again after"))
        .collect();
    // The relapse's lift tells the outage's end again, counted from its start.
    assert_eq!(recovered.len(), 2, "one per lift: {outcomes:?}");
}

#[tokio::test]
async fn an_older_aethers_failed_to_authenticate_text_holds_the_engine_too() {
    let h = Harness::new().await;
    let item = h.enqueue("an older aether").await;
    h.dispatch().await;
    h.backend.log_out(ENGINE, "claude-code is not logged in");
    tasks_fail(
        &h,
        "claude-code failed: Failed to authenticate. API Error: 401",
        None,
    )
    .await;
    h.dispatch().await;
    assert!(h.ctx.engines.is_held(ENGINE));
    assert_eq!(h.notices(NotificationKind::Blocker).await.len(), 1);
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
}

#[tokio::test]
async fn a_stages_own_failure_naming_authentication_holds_no_engine() {
    let h = Harness::new().await;
    h.enqueue("its own failure").await;
    h.dispatch().await;
    tasks_fail(
        &h,
        "BLOCKED: gh Failed to authenticate; run gh auth login",
        None,
    )
    .await;
    assert!(
        !h.ctx.engines.any_held(),
        "a stage's own report is not the engine's"
    );
    assert!(h.backend.login_probes().is_empty());
}

/// Script Aether's next `get_agent` of `stage`'s agent as blocked for `reason`.
fn blocked_as(h: &Harness, stage: &archon_core::run::StageRun, reason: serde_json::Value) {
    let id = stage.aether_agent.as_ref().expect("an agent").to_string();
    let mut agent = archon_aether::fake::agent(&id, None);
    agent["status"] = json!({"state": "blocked", "reason": reason});
    h.catalog_server.script(
        "get_agent",
        archon_aether::fake::Scripted::reply("agent", agent),
    );
}

#[tokio::test]
async fn a_stage_agent_suspended_on_its_login_keeps_its_stage_and_alerts_once() {
    let h = Harness::new().await;
    h.enqueue("first item").await;
    h.enqueue("second item").await;
    h.dispatch().await;
    let running = h.running().await;
    assert_eq!(running.len(), 2, "both items run");
    h.backend
        .log_out(ENGINE, "claude-code: Failed to authenticate");
    let quota = EventKind::AgentBlocked {
        reason: "exhausted: codex usage_limit; next probe 10:05".into(),
    };
    blocked_as(
        &h,
        &running[0],
        json!({"block": "exhausted", "class": "usage_limit"}),
    );
    pump::handle_fleet_event(&h.ctx, &event_of(&running[0], quota))
        .await
        .unwrap();
    assert!(!h.ctx.engines.any_held(), "a quota block holds no engine");
    // Aether's reason line, then a bare event whose agent's status names it.
    let reason = "provider_auth: claude-code refused the sign-in; next probe 10:05";
    let blocked = EventKind::AgentBlocked {
        reason: reason.into(),
    };
    pump::handle_fleet_event(&h.ctx, &event_of(&running[1], blocked))
        .await
        .expect("handled");
    blocked_as(
        &h,
        &running[0],
        json!({"block": "exhausted", "class": "credentials"}),
    );
    let bare = EventKind::AgentBlocked {
        reason: String::new(),
    };
    pump::handle_fleet_event(&h.ctx, &event_of(&running[0], bare))
        .await
        .expect("handled");
    h.dispatch().await;

    assert!(h.ctx.engines.is_held(ENGINE) && !h.ctx.engines.is_held("codex"));
    assert_eq!(h.running().await.len(), 2, "suspended stages keep running");
    assert_eq!(h.notices(NotificationKind::Blocker).await.len(), 1);
    h.enqueue("third item").await;
    h.dispatch().await;
    assert_eq!(
        h.backend.requests().len(),
        2,
        "no new stage on a held engine"
    );

    h.backend.log_in(ENGINE);
    h.dispatch().await;
    assert!(!h.ctx.engines.any_held(), "the pause lifts");
    assert_eq!(h.backend.requests().len(), 3, "new stages start again");
    assert!(
        h.backend.woken().is_empty(),
        "Aether resumes a suspended agent itself"
    );
}
