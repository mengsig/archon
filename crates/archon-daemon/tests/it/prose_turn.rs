//! A lead whose turn leaves it waiting on its inbox alone, its task still open
//! and nothing it delegated running, is reminded once; parked like that again,
//! its stage is stopped with a reason, never left parked.

use crate::capped_retry::{lead_agent, strict_item};
use crate::common;

use archon_aether::AetherEvent;
use archon_aether::events::EventKind;
use archon_core::ports::{DescendantState, TreePulse};
use archon_core::run::{StageRun, StageState};
use archon_daemon::pump;
use common::{Harness, REVIEW_MODEL};

/// How the error of a stage stopped for parking twice starts.
const STOPPED: &str = "The lead ended its turn without its stage result, even after a reminder";

/// Aether's `agent.waiting` on the inbox alone for `stage`'s lead, as event `seq`.
async fn parks(h: &Harness, stage: &StageRun, seq: u64) {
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
