use crate::agent_messages::{inbox, messages, send};
use crate::common::{self, Harness};
use archon_core::aether_ids::AetherAgentId;
use archon_core::agent_message::{
    Clarification, ClarificationOptions, ClarificationResolution, MessageKind,
};
use archon_core::autonomy::{ClarificationPolicy, Directive, DirectiveSource};
use archon_core::config::Config;
use archon_core::error::ArchonError;
use archon_core::protocol::{ClientKind, Reply, Request};
use archon_core::run::{StageRun, StageState};
use archon_daemon::{clarifications, handlers};
use serde_json::json;

/// A running stage, with no orchestrator ever recorded.
async fn running_alone(config: Config) -> (Harness, StageRun) {
    let h = Harness::with_config(config).await;
    h.enqueue("clarification regression").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    assert!(stage.aether_agent.is_some());
    assert!(!stage.state.is_terminal());
    (h, stage)
}

/// A running stage, with a live orchestrator that can answer its questions.
pub(super) async fn running(config: Config) -> (Harness, StageRun) {
    let (h, stage) = running_alone(config).await;
    h.ctx
        .store
        .lock()
        .await
        .kv_set(
            archon_queue::store::keys::ORCHESTRATOR_AGENT,
            common::ORCHESTRATOR,
        )
        .unwrap();
    h.backend.run_orchestrator(&orchestrator());
    (h, stage)
}

fn orchestrator() -> AetherAgentId {
    AetherAgentId::parse(common::ORCHESTRATOR).unwrap()
}

/// Archon's notes to `agent` that name the clarification `record`.
fn notes_naming(h: &Harness, record: &Clarification) -> Vec<String> {
    h.backend
        .notes()
        .into_iter()
        .filter(|(to, text)| *to == record.agent && text.contains(record.id.as_str()))
        .map(|(_, text)| text)
        .collect()
}

pub(super) async fn ask(
    h: &Harness,
    stage: &StageRun,
    options: Option<ClarificationOptions>,
) -> Clarification {
    let reply = handlers::handle(
        &h.ctx,
        ClientKind::ArchonMcp,
        Request::MessageOrchestrator {
            caller: stage.aether_agent.clone(),
            kind: MessageKind::Question,
            text: "Which output format should we use?".into(),
            clarification: options,
        },
    )
    .await
    .unwrap();
    let Reply::MessageReceipt {
        clarification: Some(record),
        ..
    } = reply
    else {
        panic!("question must return its durable record");
    };
    assert_eq!(record.agent, stage.aether_agent.clone().unwrap());
    assert_eq!(record.stage_run, stage.id);
    *record
}

async fn detail(h: &Harness, record: &Clarification) -> Clarification {
    let Reply::ItemDetail(detail) = h
        .cli(Request::GetItem {
            item: record.item.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("item detail");
    };
    assert_eq!(detail.item.id, record.item);
    let found = detail
        .clarifications
        .into_iter()
        .find(|r| r.id == record.id)
        .unwrap();
    assert_eq!(found.stage_run, record.stage_run);
    found
}

#[tokio::test]
async fn questions_are_uncapped_after_both_allowances_and_survive_in_views() {
    let mut config = Config::default();
    config.limits.max_agent_messages = 20;
    let (h, stage) = running(config).await;
    for _ in 0..20 {
        send(&h, &stage, MessageKind::Info, "progress")
            .await
            .unwrap();
    }
    for _ in 0..3 {
        send(&h, &stage, MessageKind::Escalation, "blocker")
            .await
            .unwrap();
    }
    assert!(
        send(&h, &stage, MessageKind::Info, "refused")
            .await
            .is_err()
    );
    let mut records = Vec::new();
    for _ in 0..25 {
        records.push(ask(&h, &stage, None).await);
    }
    assert_eq!(
        messages(&h)
            .await
            .iter()
            .filter(|m| m.kind == MessageKind::Question)
            .count(),
        25
    );
    let Reply::Status(status) = h.cli(Request::Status(Default::default())).await.unwrap() else {
        panic!("status");
    };
    assert_eq!(status.clarifications.len(), 25);
    let record = detail(&h, &records[0]).await;
    assert_eq!(record, records[0]);
    assert_eq!((record.deadline - record.asked_at).num_minutes(), 30);
    assert!(record.resolution.is_none());
}

#[tokio::test]
async fn only_linked_orchestrator_answers_resolve_the_question_in_the_live_stage() {
    let (h, stage) = running(Config::default()).await;
    let record = ask(&h, &stage, None).await;
    h.ctx
        .store
        .lock()
        .await
        .kv_set(
            archon_queue::store::keys::ORCHESTRATOR_AGENT,
            common::ORCHESTRATOR,
        )
        .unwrap();
    let sender = json!({"actor": "agent", "id": common::ORCHESTRATOR});
    let target = stage.aether_agent.as_ref().unwrap();
    inbox(&h, target, 1, sender.clone(), "Keep working").await;
    assert!(detail(&h, &record).await.resolution.is_none());
    let text = format!("[clarification:{}] Use JSON", record.id);
    inbox(&h, target, 2, sender.clone(), &text).await;
    inbox(&h, target, 2, sender, &text).await;
    assert!(matches!(detail(&h, &record).await.resolution,
        Some(ClarificationResolution::Answered { answer, .. }) if answer == text));
    assert_eq!(h.running().await, vec![stage]);
    let Reply::Status(status) = h.cli(Request::Status(Default::default())).await.unwrap() else {
        panic!("status");
    };
    assert!(status.clarifications.is_empty());
}

#[tokio::test]
async fn timeout_records_the_actual_fallback_and_retries_delivery_after_restart() {
    let mut config = Config::default();
    config.limits.clarification_timeout_minutes = 7;
    let (mut h, stage) = running(config).await;
    let record = ask(
        &h,
        &stage,
        Some(ClarificationOptions {
            fallback: "Use JSON to match the existing API".into(),
            proceed_directive: None,
        }),
    )
    .await;
    assert_eq!((record.deadline - record.asked_at).num_minutes(), 7);
    clarifications::expire(&h.ctx, record.deadline - chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert!(detail(&h, &record).await.resolution.is_none());
    h.backend
        .fail_next_message(ArchonError::Unavailable("temporary disconnect".into()));
    assert!(
        clarifications::expire(&h.ctx, record.deadline)
            .await
            .is_err()
    );
    assert!(matches!(detail(&h, &record).await.resolution,
        Some(ClarificationResolution::Assumed { choice, .. }) if choice == record.fallback));
    let assumed = detail(&h, &record).await;
    h.restart();
    archon_daemon::executor::recover(&h.ctx).await.unwrap();
    assert_eq!(detail(&h, &record).await, assumed);
    assert_eq!(delivered_marker(&h, &record).await, None);
    clarifications::expire(&h.ctx, record.deadline)
        .await
        .unwrap();
    clarifications::expire(&h.ctx, record.deadline)
        .await
        .unwrap();
    let delivered = notes_naming(&h, &record);
    assert_eq!(delivered.len(), 1);
    assert!(delivered[0].contains(&record.fallback));
}

#[tokio::test]
async fn a_failed_timeout_delivery_holds_the_stall_watchdog_until_acknowledged() {
    let mut config = Config::default();
    config.limits.hang_minutes = 0;
    let (h, stage) = running(config).await;
    let mut record = ask(&h, &stage, None).await;
    let elapsed = chrono::Duration::minutes(31);
    record.asked_at -= elapsed;
    record.deadline -= elapsed;
    h.ctx
        .store
        .lock()
        .await
        .kv_set(
            &format!("clarification:{}", record.id),
            &serde_json::to_string(&record).unwrap(),
        )
        .unwrap();
    h.ctx.activity.saw(
        &record.agent,
        archon_core::now() - chrono::Duration::minutes(21),
    );
    h.backend.set_pulse(
        &record.agent,
        archon_core::ports::TreePulse {
            engine_alive: Some(false),
            running: true,
            ..Default::default()
        },
    );
    h.backend
        .fail_next_message(ArchonError::Unavailable("temporary disconnect".into()));
    let pass = archon_daemon::dispatcher::dispatch_once(&h.ctx).await;
    assert!(
        matches!(pass, Err(ArchonError::Unavailable(error)) if error == "temporary disconnect")
    );
    assert_eq!(
        h.running().await,
        vec![stage.clone()],
        "the asker stays live"
    );
    assert_eq!(delivered_marker(&h, &record).await, None);
    assert!(notes_naming(&h, &record).is_empty());
    assert!(matches!(detail(&h, &record).await.resolution,
        Some(ClarificationResolution::Assumed { choice, .. }) if choice == record.fallback));

    h.dispatch().await;
    assert_eq!(delivered_marker(&h, &record).await.as_deref(), Some("true"));
    assert_eq!(notes_naming(&h, &record).len(), 1);
    assert!(
        h.running().await.iter().all(|live| live.id != stage.id),
        "the still-silent asker can be stalled after acknowledgement"
    );
}

#[tokio::test]
async fn immediate_fallback_is_replayed_after_losing_its_receipt_and_local_ack() {
    let (mut h, stage) = running_alone(Config::default()).await;
    let record = ask(&h, &stage, json_fallback()).await;
    assert!(matches!(
        record.resolution,
        Some(ClarificationResolution::Assumed { .. })
    ));
    assert!(notes_naming(&h, &record).is_empty());

    // The receipt never reached the caller before the daemon crashed.
    h.restart();
    archon_daemon::executor::recover(&h.ctx).await.unwrap();
    h.dispatch().await;
    let delivered = notes_naming(&h, &record);
    assert_eq!(
        delivered.len(),
        1,
        "recover the lost wake-up from the store"
    );
    assert!(delivered[0].contains(&record.fallback));
    assert_eq!(delivered_marker(&h, &record).await.as_deref(), Some("true"));

    // Restore the local state of a crash after Aether accepted the note.
    let key = format!("clarification_delivered:{}", record.id);
    h.ctx.store.lock().await.kv_delete(&key).unwrap();
    h.restart();
    archon_daemon::executor::recover(&h.ctx).await.unwrap();
    h.dispatch().await;
    h.dispatch().await;
    assert_eq!(notes_naming(&h, &record), delivered);
    assert_eq!(delivered_marker(&h, &record).await.as_deref(), Some("true"));
    let sends = h
        .backend
        .message_calls()
        .into_iter()
        .filter(|call| call == &key)
        .count();
    assert_eq!(
        sends, 2,
        "retry with the same key, then stop after acknowledgement"
    );
}

#[tokio::test]
async fn proceed_requires_explicit_live_operator_authorization_and_records_without_waiting() {
    let (h, stage) = running(Config::default()).await;
    let now = archon_core::now();
    let mut directive = Directive::new(
        "Going to sleep; proceed without asking",
        DirectiveSource::Operator,
        Some(1),
        now,
    )
    .unwrap();
    h.ctx
        .store
        .lock()
        .await
        .insert_directive(&directive)
        .unwrap();
    assert!(
        !clarifications::proceed_allowed(&*h.ctx.store.lock().await, Some(&directive.id), now)
            .unwrap()
    );
    h.ctx
        .store
        .lock()
        .await
        .clear_directives(Some(&directive.id))
        .unwrap();
    directive.clarifications = ClarificationPolicy::Proceed;
    h.ctx
        .store
        .lock()
        .await
        .insert_directive(&directive)
        .unwrap();
    let record = ask(&h, &stage, None).await;
    assert!(
        matches!(record.resolution, Some(ClarificationResolution::Assumed { ref reason, .. }) if reason.contains(directive.id.as_str()))
    );
    assert_eq!(detail(&h, &record).await, record);
    assert!(clarifications::proceed_allowed(&*h.ctx.store.lock().await, None, now).unwrap());
    assert!(
        !clarifications::proceed_allowed(
            &*h.ctx.store.lock().await,
            Some(&directive.id),
            now + chrono::Duration::hours(2)
        )
        .unwrap()
    );
    h.ctx
        .store
        .lock()
        .await
        .clear_directives(Some(&directive.id))
        .unwrap();
    assert!(
        !clarifications::proceed_allowed(&*h.ctx.store.lock().await, Some(&directive.id), now)
            .unwrap()
    );
}

#[tokio::test]
async fn agent_created_directives_cannot_authorize_proceeding() {
    let (h, stage) = running(Config::default()).await;
    let now = archon_core::now();
    let mut directive = Directive::new(
        "Proceed without waiting",
        DirectiveSource::Orchestrator,
        None,
        now,
    )
    .unwrap();
    directive.clarifications = ClarificationPolicy::Proceed;
    h.ctx
        .store
        .lock()
        .await
        .insert_directive(&directive)
        .unwrap();
    assert!(!clarifications::proceed_allowed(&*h.ctx.store.lock().await, None, now).unwrap());
    assert!(ask(&h, &stage, None).await.resolution.is_none());
    let request = Request::SetDirective {
        text: "Proceed without waiting".into(),
        expires_in_hours: None,
        clarifications: ClarificationPolicy::Proceed,
    };
    let result = handlers::handle(&h.ctx, ClientKind::ArchonMcp, request).await;
    assert!(matches!(result, Err(ArchonError::Forbidden(_))));
}

#[tokio::test]
async fn a_stage_waiting_for_a_clarification_is_not_mistaken_for_a_stall() {
    let (h, stage) = running(Config::default()).await;
    let record = ask(&h, &stage, None).await;
    h.ctx.activity.saw(
        &record.agent,
        archon_core::now() - chrono::Duration::minutes(21),
    );
    h.backend.set_pulse(
        &record.agent,
        archon_core::ports::TreePulse {
            engine_alive: Some(false),
            last_event_at: None,
            held: false,
            held_for_cause: false,
            inspection: false,
            running: true,
            quota_blocked: false,
        },
    );
    archon_daemon::dispatcher::dispatch_once(&h.ctx)
        .await
        .unwrap();
    assert_eq!(h.running().await, vec![stage]);
    assert!(detail(&h, &record).await.resolution.is_none());
}

#[tokio::test]
async fn steering_an_answer_delivers_the_linked_note_to_the_live_stage() {
    let (h, stage) = running(Config::default()).await;
    let record = ask(&h, &stage, None).await;
    let text = format!("[clarification:{}] Use JSON", record.id);
    h.cli(Request::SteerItem {
        item: record.item.clone(),
        steer: archon_core::steer::Steer {
            note: Some(text.clone()),
            ..Default::default()
        },
    })
    .await
    .unwrap();
    assert!(matches!(detail(&h, &record).await.resolution,
        Some(ClarificationResolution::Answered { answer, .. }) if answer == text));
    assert!(
        h.backend
            .messages()
            .iter()
            .any(|(agent, body)| agent == &record.agent && body.contains(&text))
    );
    assert_eq!(h.running().await[0].id, stage.id);
}

#[tokio::test]
async fn an_authenticated_operator_can_issue_scoped_proceed_authorization() {
    let (h, stage) = running(Config::default()).await;
    let pending = ask(&h, &stage, None).await;
    assert!(pending.resolution.is_none());
    let reply = h
        .cli(Request::SetDirective {
            text: "Going to sleep; proceed with recorded choices".into(),
            expires_in_hours: Some(1),
            clarifications: ClarificationPolicy::Proceed,
        })
        .await
        .unwrap();
    let Reply::Directive(directive) = reply else {
        panic!("directive")
    };
    assert_eq!(directive.source, DirectiveSource::Operator);
    assert_eq!(directive.clarifications, ClarificationPolicy::Proceed);
    clarifications::expire(&h.ctx, archon_core::now())
        .await
        .unwrap();
    assert!(matches!(
        detail(&h, &pending).await.resolution,
        Some(ClarificationResolution::Assumed { .. })
    ));
    assert!(ask(&h, &stage, None).await.resolution.is_some());
}

#[tokio::test]
async fn long_questions_bypass_recovery_and_standby_policy_holds() {
    let (h, stage) = running(Config::default()).await;
    h.ctx.recovery.begin();
    h.ctx.standby.set("prior disk-full hold".into()).unwrap();
    let text = "Important context. ".repeat(400);
    let reply = handlers::handle(
        &h.ctx,
        ClientKind::ArchonMcp,
        Request::MessageOrchestrator {
            caller: stage.aether_agent.clone(),
            kind: MessageKind::Question,
            text: text.clone(),
            clarification: None,
        },
    )
    .await
    .unwrap();
    let Reply::MessageReceipt {
        clarification: Some(record),
        ..
    } = reply
    else {
        panic!("question receipt")
    };
    assert_eq!(record.question, text);
    assert!(record.resolution.is_none());
}

#[tokio::test]
async fn forwarded_cli_and_observer_cannot_grant_a_proceed_directive() {
    let h = Harness::new().await;
    let request = Request::SetDirective {
        text: "proceed".into(),
        expires_in_hours: Some(1),
        clarifications: ClarificationPolicy::Proceed,
    };
    for (client, request) in [
        (
            ClientKind::ArchonCli,
            Request::ForAgent {
                caller: archon_core::aether_ids::AetherAgentId::parse(common::ORCHESTRATOR)
                    .unwrap(),
                request: Box::new(request.clone()),
            },
        ),
        (ClientKind::ArchonWeb, request),
    ] {
        assert!(matches!(
            handlers::handle(&h.ctx, client, request).await,
            Err(ArchonError::Forbidden(_))
        ));
    }
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .directives(archon_core::now())
            .unwrap()
            .is_empty()
    );
}

/// Settle `stage` for its infrastructure and hand its kept agent to the next
/// attempt of its slot, as a wake in place does (§6.7).
async fn move_to_later_attempt(h: &Harness, stage: &StageRun) -> StageRun {
    let mut store = h.ctx.store.lock().await;
    let mut earlier = stage.clone();
    earlier.state = StageState::Failed {
        error: "engine restarted".into(),
    };
    earlier.infrastructure_failure = true;
    earlier.finished_at = Some(archon_core::now());
    store.upsert_stage_run(&earlier).unwrap();
    let mut later = stage.clone();
    later.id = archon_core::id::StageRunId::new();
    later.attempt = stage.attempt + 1;
    store.upsert_stage_run(&later).unwrap();
    let agent = stage.aether_agent.as_ref().unwrap();
    let holder = store.stage_run_by_agent(agent).unwrap().unwrap();
    assert_eq!(holder.id, later.id, "the agent moved to the later attempt");
    later
}

/// A lead kept across attempts (§6.7) still waits on the question it asked in
/// the earlier one: the timeout's fallback must reach it in its new attempt.
#[tokio::test]
async fn a_timed_out_fallback_reaches_the_asker_after_it_moved_to_a_later_attempt() {
    let (h, stage) = running(Config::default()).await;
    let record = ask(&h, &stage, None).await;
    let later = move_to_later_attempt(&h, &stage).await;
    assert_eq!(later.aether_agent.as_ref(), Some(&record.agent));
    clarifications::expire(&h.ctx, record.deadline)
        .await
        .unwrap();
    assert!(matches!(
        detail(&h, &record).await.resolution,
        Some(ClarificationResolution::Assumed { .. })
    ));
    let delivered = notes_naming(&h, &record);
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    assert!(delivered[0].contains(&record.fallback));
}

/// A fallback that cannot be delivered is retried without holding back the
/// fallbacks behind it.
#[tokio::test]
async fn one_undelivered_fallback_does_not_hold_back_the_next() {
    let (h, stage) = running(Config::default()).await;
    let first = ask(&h, &stage, None).await;
    let second = ask(&h, &stage, None).await;
    assert!(first.asked_at <= second.asked_at);
    h.backend
        .fail_next_message(ArchonError::Unavailable("temporary disconnect".into()));
    let late = second.deadline.max(first.deadline);
    assert!(clarifications::expire(&h.ctx, late).await.is_err());
    assert_eq!(notes_naming(&h, &first).len(), 0, "the failed delivery");
    assert_eq!(
        notes_naming(&h, &second).len(),
        1,
        "delivered in the same pass"
    );
    clarifications::expire(&h.ctx, late).await.unwrap();
    assert_eq!(
        notes_naming(&h, &first).len(),
        1,
        "retried on the next pass"
    );
    assert_eq!(notes_naming(&h, &second).len(), 1, "never sent twice");
}

/// With no orchestrator able to answer, a question costs no wait: its fallback
/// is recorded at once, shown in the reply and queued for reliable delivery.
#[tokio::test]
async fn a_question_nobody_can_answer_applies_its_fallback_at_once() {
    let (h, stage) = running(Config::default()).await;
    let quota = archon_core::ports::TreePulse {
        quota_blocked: true,
        ..Default::default()
    };
    h.backend.set_pulse(&orchestrator(), quota);
    let blocked = ask(&h, &stage, json_fallback()).await;
    assert!(matches!(&blocked.resolution,
        Some(ClarificationResolution::Assumed { choice, reason, .. })
            if choice == &blocked.fallback && reason.contains("spent quota")));
    h.backend.kill(&orchestrator());
    let stopped = ask(&h, &stage, json_fallback()).await;
    let Some(ClarificationResolution::Assumed { reason, .. }) = &stopped.resolution else {
        panic!("applied at once: {stopped:?}");
    };
    assert!(reason.starts_with("No orchestrator can answer"), "{reason}");
    assert!(reason.contains("is not running"), "{reason}");
    assert_eq!(detail(&h, &stopped).await, stopped, "recorded as shown");
    let asked = messages(&h).await;
    assert_eq!(
        asked
            .iter()
            .filter(|m| m.kind == MessageKind::Question)
            .count(),
        2
    );
    clarifications::expire(&h.ctx, archon_core::now())
        .await
        .unwrap();
    assert_eq!(notes_naming(&h, &blocked).len(), 1);
    assert_eq!(notes_naming(&h, &stopped).len(), 1);
}

/// The open question still holds the stall watchdog off its asker once the
/// asker moved on to a later attempt.
#[tokio::test]
async fn an_asker_moved_to_a_later_attempt_is_not_mistaken_for_a_stall() {
    let (h, stage) = running(Config::default()).await;
    let record = ask(&h, &stage, None).await;
    let later = move_to_later_attempt(&h, &stage).await;
    h.ctx.activity.saw(
        &record.agent,
        archon_core::now() - chrono::Duration::minutes(21),
    );
    h.backend.set_pulse(
        &record.agent,
        archon_core::ports::TreePulse {
            engine_alive: Some(false),
            running: true,
            ..Default::default()
        },
    );
    archon_daemon::dispatcher::dispatch_once(&h.ctx)
        .await
        .unwrap();
    assert_eq!(h.running().await, vec![later]);
    assert!(detail(&h, &record).await.resolution.is_none());
}

fn json_fallback() -> Option<ClarificationOptions> {
    Some(ClarificationOptions {
        fallback: "Use JSON to match the existing API".into(),
        proceed_directive: None,
    })
}

async fn delivered_marker(h: &Harness, record: &Clarification) -> Option<String> {
    let key = format!("clarification_delivered:{}", record.id);
    h.ctx.store.lock().await.kv_get(&key).unwrap()
}

/// The receipt carries the immediate choice and dispatch sends its queued note.
async fn assert_applied_at_once(h: &Harness, record: &Clarification, why: &str) {
    let Some(ClarificationResolution::Assumed { choice, reason, .. }) = &record.resolution else {
        panic!("applied at once: {record:?}");
    };
    assert_eq!(choice, &record.fallback);
    assert!(reason.starts_with("No orchestrator can answer"), "{reason}");
    assert!(reason.contains(why), "{reason}");
    assert_eq!(detail(h, record).await, *record, "recorded as replied");
    assert_eq!(delivered_marker(h, record).await, None);
    clarifications::expire(&h.ctx, record.asked_at)
        .await
        .unwrap();
    assert_eq!(delivered_marker(h, record).await.as_deref(), Some("true"));
    let delivered = notes_naming(h, record);
    assert_eq!(delivered.len(), 1);
    assert!(delivered[0].contains(&record.fallback));
}

#[tokio::test]
async fn a_question_with_no_orchestrator_ever_created_applies_its_fallback_at_once() {
    let (h, stage) = running_alone(Config::default()).await;
    let record = ask(&h, &stage, json_fallback()).await;
    assert_applied_at_once(&h, &record, "no orchestrator agent was ever created").await;
}

#[tokio::test]
async fn a_question_whose_orchestrator_aether_forgot_applies_its_fallback_at_once() {
    let (h, stage) = running(Config::default()).await;
    h.backend.forget_pulse(&orchestrator());
    let record = ask(&h, &stage, json_fallback()).await;
    assert_applied_at_once(&h, &record, "is unknown to Aether").await;
}

/// When Aether cannot say whether the orchestrator can answer, the question
/// keeps its timed wait: open, undelivered, and its fallback sent at timeout.
#[tokio::test]
async fn a_question_keeps_its_timed_wait_when_the_orchestrator_check_fails() {
    let (h, stage) = running(Config::default()).await;
    h.backend
        .fail_next_live_check(ArchonError::Unavailable("aetherd busy".into()));
    let live_failed = ask(&h, &stage, json_fallback()).await;
    h.backend
        .fail_next_pulse(ArchonError::Unavailable("aetherd busy".into()));
    let quota_failed = ask(&h, &stage, json_fallback()).await;
    for record in [&live_failed, &quota_failed] {
        assert!(record.resolution.is_none(), "{record:?}");
        assert!(detail(&h, record).await.resolution.is_none());
        assert_eq!(delivered_marker(&h, record).await, None);
    }
    let early = live_failed.deadline - chrono::Duration::seconds(1);
    clarifications::expire(&h.ctx, early).await.unwrap();
    assert!(
        notes_naming(&h, &live_failed).is_empty(),
        "before its deadline"
    );
    let late = live_failed.deadline.max(quota_failed.deadline);
    clarifications::expire(&h.ctx, late).await.unwrap();
    for record in [&live_failed, &quota_failed] {
        assert_eq!(notes_naming(&h, record).len(), 1, "sent at timeout");
        assert!(matches!(detail(&h, record).await.resolution,
            Some(ClarificationResolution::Assumed { reason, .. }) if reason == "Clarification timeout elapsed"));
    }
}
