//! A lead whose turn leaves it waiting on its inbox alone, its task still open
//! and nothing it delegated running, is reminded once; parked like that again,
//! its stage is stopped with a reason, never left parked.

use crate::capped_retry::{lead_agent, strict_item};
use crate::common;

use archon_aether::AetherEvent;
use archon_aether::events::EventKind;
use archon_core::error::ArchonError;
use archon_core::ports::{DescendantState, TreePulse};
use archon_core::run::{StageRun, StageState};
use archon_daemon::pump;
use common::{Harness, REVIEW_MODEL};

/// How the error of a stage stopped for parking twice starts.
const STOPPED: &str = "The lead ended its turn without its stage result, even after a reminder";

/// `stage`'s lead waits on its inbox alone, and Aether says so as event `seq`.
async fn parks(h: &Harness, stage: &StageRun, seq: u64) {
    h.backend.set_waits_on_inbox(&lead_agent(stage), true);
    waiting_event(h, stage, seq).await;
}

/// Aether's `agent.waiting` on the inbox alone for `stage`'s lead, as event `seq`,
/// whatever the lead does now: a replayed event can be older than its state.
async fn waiting_event(h: &Harness, stage: &StageRun, seq: u64) {
    let event = AetherEvent {
        seq,
        at: archon_core::now(),
        agent: stage.aether_agent.clone(),
        task: None,
        parent: None,
        run: None,
        kind: EventKind::AgentWaiting { idle: true },
    };
    let label = event.kind.label();
    assert!(
        pump::FLEET_EVENT_TYPES.contains(&label),
        "the fleet stream subscribes to {label}"
    );
    pump::handle_fleet_event(&h.ctx, &event)
        .await
        .expect("the event is handled");
}

fn reminders(h: &Harness, stage: &StageRun) -> Vec<String> {
    let lead = lead_agent(stage);
    let notes = h.backend.notes().into_iter();
    let to_lead = notes.filter(|(to, _)| *to == lead).map(|(_, text)| text);
    to_lead
        .filter(|text| text.contains("task is still open"))
        .collect()
}

#[tokio::test]
async fn a_parked_lead_is_reminded_once_then_stopped_with_a_reason() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    parks(&h, &lead, 10).await;
    assert_eq!(reminders(&h, &lead).len(), 1, "one reminder");
    let key = format!("prose_turn:{}", lead.id);
    assert_eq!(
        h.kv(&key).await.as_deref(),
        Some("10"),
        "the reminder is recorded"
    );

    // The same event read again is no second park.
    parks(&h, &lead, 10).await;
    assert_eq!(reminders(&h, &lead).len(), 1, "still one reminder");
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(stored.state, StageState::Running, "a reminded lead goes on");

    parks(&h, &lead, 12).await;
    h.dispatch().await;
    assert!(
        h.backend.cancelled().contains(&lead_agent(&lead)),
        "the lead is stopped"
    );
    let stopped = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    let StageState::Failed { error } = &stopped.state else {
        panic!("the stage fails with a reason: {:?}", stopped.state)
    };
    assert!(error.starts_with(STOPPED), "{error}");
    assert_eq!(reminders(&h, &lead).len(), 1, "no second reminder");
}

#[tokio::test]
async fn a_lead_waiting_on_what_it_delegated_is_not_reminded() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    let reviewer = h.backend.delegate(&lead_agent(&lead), REVIEW_MODEL);
    parks(&h, &lead, 10).await;
    parks(&h, &lead, 11).await;
    assert!(
        reminders(&h, &lead).is_empty(),
        "its reviewer will write to it"
    );
    assert!(h.kv(&format!("prose_turn:{}", lead.id)).await.is_none());

    h.backend
        .end_delegated(&reviewer, DescendantState::Completed);
    parks(&h, &lead, 12).await;
    assert_eq!(reminders(&h, &lead).len(), 1, "parked once nothing runs");
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(stored.state, StageState::Running);
}

#[tokio::test]
async fn a_lead_whose_task_has_its_result_is_not_reminded() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    let task = lead.aether_task.clone().expect("a lead's task");
    h.backend.settle_task(&task, common::completed("done"));
    parks(&h, &lead, 10).await;
    assert!(
        reminders(&h, &lead).is_empty(),
        "its result settles it instead"
    );
}

#[tokio::test]
async fn a_reminded_lead_whose_tree_runs_again_is_not_stopped() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    parks(&h, &lead, 10).await;
    // A result reached its inbox as it parked: Aether runs it again.
    let running = TreePulse {
        running: true,
        ..TreePulse::default()
    };
    h.backend.set_pulse(&lead_agent(&lead), running);
    parks(&h, &lead, 12).await;
    assert!(h.backend.cancelled().is_empty(), "nothing is stopped");
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(stored.state, StageState::Running);
}

/// The error the stored stage failed with.
fn failed_error(stored: &StageRun) -> &str {
    match &stored.state {
        StageState::Failed { error } => error,
        other => panic!("the stage fails with a reason: {other:?}"),
    }
}

/// An idle event read again after the lead took a message (`ready`) or began to
/// wait on something else stops nothing: only Aether's state now says it parked.
#[tokio::test]
async fn an_old_idle_event_for_a_lead_no_longer_parked_stops_nothing() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    parks(&h, &lead, 10).await;
    assert_eq!(reminders(&h, &lead).len(), 1, "one reminder");
    h.backend.set_waits_on_inbox(&lead_agent(&lead), false);
    waiting_event(&h, &lead, 12).await;
    h.dispatch().await;
    assert!(h.backend.cancelled().is_empty(), "nothing is stopped");
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(stored.state, StageState::Running, "the lead goes on");

    parks(&h, &lead, 13).await;
    h.dispatch().await;
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert!(failed_error(&stored).starts_with(STOPPED));
}

/// The cancel of a twice-parked lead goes unanswered: the sweep retries the stop
/// it marked, with no new idle event, until the stage is stopped.
#[tokio::test]
async fn a_stop_whose_cancel_went_unanswered_is_retried_by_the_sweep() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    parks(&h, &lead, 10).await;
    let away = archon_core::error::ArchonError::Unavailable("aether away".into());
    h.backend.fail_next_cancel(away);
    parks(&h, &lead, 12).await;
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(
        stored.state,
        StageState::Running,
        "the cancel went unanswered"
    );
    assert!(h.backend.cancelled().is_empty());

    h.dispatch().await;
    assert!(
        h.backend.cancelled().contains(&lead_agent(&lead)),
        "the sweep stops the lead"
    );
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert!(failed_error(&stored).starts_with(STOPPED));
}

/// A lead that parked before its spawn was bound to its stage had its event
/// find no stage: binding it finds it parked and reminds it once.
#[tokio::test]
async fn a_lead_parked_before_its_spawn_was_bound_is_reminded() {
    let h = Harness::new().await;
    h.backend.set_event_watermark(40);
    h.backend.every_agent_waits_on_inbox();
    strict_item(&h).await;
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    assert_eq!(reminders(&h, &lead).len(), 1, "reminded once bound");
    let key = format!("prose_turn:{}", lead.id);
    assert_eq!(h.kv(&key).await.as_deref(), Some("40"), "at the log's head");

    // The event that found no stage, read again, is no second park.
    waiting_event(&h, &lead, 39).await;
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(stored.state, StageState::Running, "a reminded lead goes on");
    assert_eq!(reminders(&h, &lead).len(), 1, "still one reminder");
}

/// Aether failed to say whether a just-bound lead parked: the sweep asks again
/// after a backoff and reminds it then, so the lead is not left parked.
#[tokio::test]
async fn a_lead_whose_wait_went_unread_once_bound_is_checked_again() {
    let h = Harness::new().await;
    h.backend.set_event_watermark(40);
    h.backend.every_agent_waits_on_inbox();
    h.backend
        .fail_next_waits_on_inbox(ArchonError::Aether("aether did not answer".into()));
    strict_item(&h).await;
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    assert!(
        reminders(&h, &lead).is_empty(),
        "nothing read, nothing reminded"
    );
    assert_eq!(h.kv(&format!("prose_turn:{}", lead.id)).await, None);

    {
        let mut table = h.ctx.runs.lock().await;
        assert!(
            !table.settle_retries.contains_key(&lead.id),
            "its settlement is never held for the check"
        );
        let due = table
            .park_checks
            .get_mut(&lead.id)
            .expect("a check owed again");
        // Due now rather than after its wait.
        *due = std::time::Instant::now();
    }
    h.dispatch().await;
    assert_eq!(reminders(&h, &lead).len(), 1, "reminded on the retry");
    let checked = h.ctx.runs.lock().await.park_checks.contains_key(&lead.id);
    assert!(!checked, "a check that read Aether is done");
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(stored.state, StageState::Running, "a reminded lead goes on");
}
