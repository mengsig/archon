//! A lead whose turn leaves it waiting on its inbox alone, its task still open
//! and nothing it delegated running, is reminded once; parked like that again,
//! its stage is stopped with a reason, never left parked.

use std::time::{Duration, Instant};

use crate::capped_retry::{lead_agent, strict_item};
use crate::common;

use archon_aether::AetherEvent;
use archon_aether::events::EventKind;
use archon_core::error::ArchonError;
use archon_core::ports::{DescendantState, TreePulse};
use archon_core::queue::QueueState;
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::executor::SettleRetry;
use archon_daemon::{dispatcher, executor, pump};
use common::{Harness, REVIEW_MODEL};

/// How the error of a stage stopped for parking twice starts.
const STOPPED: &str = "The lead ended its turn without its stage result, even after a reminder";

/// `stage`'s lead waits on its inbox alone, and Aether says so as event `seq`.
async fn parks(h: &Harness, stage: &StageRun, seq: u64) {
    h.backend.set_waits_on_inbox(&lead_agent(stage), true);
    waiting_event(h, stage, seq).await;
}

/// Aether's `agent.waiting` on the inbox alone for `stage`'s lead, as event `seq`.
fn idle_event(stage: &StageRun, seq: u64) -> AetherEvent {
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
    event
}

/// The pump reads the lead's idle event `seq`, whatever the lead does now: a
/// replayed event can be older than its state.
async fn waiting_event(h: &Harness, stage: &StageRun, seq: u64) {
    pump::handle_fleet_event(&h.ctx, &idle_event(stage, seq))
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

/// A message makes the lead ready between the check that it parked again and the last
/// look before its stop. A tree at rest shows a ready lead too, so nothing is stopped.
#[tokio::test]
async fn a_lead_made_ready_during_its_second_park_s_checks_is_not_stopped() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    parks(&h, &lead, 10).await;
    assert_eq!(reminders(&h, &lead).len(), 1, "one reminder");
    h.backend
        .stop_waiting_on_inbox_after_reads(&lead_agent(&lead), 1);
    waiting_event(&h, &lead, 12).await;
    h.dispatch().await;
    assert!(h.backend.cancelled().is_empty(), "a ready lead goes on");
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(stored.state, StageState::Running, "its stage still runs");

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

/// How many times the reminder of `stage`'s lead was sent to Aether, repeats included.
fn reminder_sends(h: &Harness, stage: &StageRun) -> usize {
    let key = format!("archon:prose-turn:{}", stage.id);
    let calls = h.backend.message_calls();
    calls.iter().filter(|call| **call == key).count()
}

/// The pump reads the lead's idle event `seq` from a task of its own.
fn idle_event_in_background(
    h: &Harness,
    stage: &StageRun,
    seq: u64,
) -> tokio::task::JoinHandle<()> {
    let (ctx, event) = (h.ctx.clone(), idle_event(stage, seq));
    tokio::spawn(async move {
        pump::handle_fleet_event(&ctx, &event)
            .await
            .expect("the event is handled");
    })
}

/// The sweep's check of whether `stage`'s lead parked before it was bound is due.
async fn park_check_due(h: &Harness, stage: &StageRun) {
    let due = Instant::now();
    let mut table = h.ctx.runs.lock().await;
    table.park_checks.insert(stage.id.clone(), due);
}

/// The sweep checks whether `stage`'s lead parked before it was bound, from a
/// task of its own, as a dispatch pass does once such a check is due.
async fn bind_check_in_background(h: &Harness, stage: &StageRun) -> tokio::task::JoinHandle<()> {
    park_check_due(h, stage).await;
    let ctx = h.ctx.clone();
    tokio::spawn(async move {
        dispatcher::dispatch_once(&ctx)
            .await
            .expect("the dispatch pass");
    })
}

/// Wait, for seconds at most, until the first look's reminder is held on its way.
async fn until_reminder_held(h: &Harness) {
    for _ in 0..3000 {
        if h.backend.messages_held() == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no reminder reached its hold");
}

/// Wait, for seconds at most, until `second` got as far as it can while the first
/// look is held: it ended, or it waits for the look at the lead the first one has.
async fn until_ended_or_waiting(
    h: &Harness,
    stage: &StageRun,
    second: &tokio::task::JoinHandle<()>,
) {
    for _ in 0..3000 {
        let table = h.ctx.runs.lock().await;
        let looks = table
            .park_looks
            .get(&stage.id)
            .map_or(0, |look| look.strong_count());
        drop(table);
        if second.is_finished() || looks >= 2 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the second look neither ended nor waited for the first");
}

/// `look`, which must end within seconds once nothing holds it.
async fn ended(look: tokio::task::JoinHandle<()>) {
    let joined = tokio::time::timeout(Duration::from_secs(30), look).await;
    joined
        .expect("the look ends in time")
        .expect("the look does not panic");
}

/// The lead's park event reminds it while its late bind's check looks too: one
/// reminder, recorded at that event, so a park before the log's head still stops it.
#[tokio::test]
async fn a_bind_check_during_a_park_events_reminder_leaves_the_events_record() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    h.backend.set_event_watermark(40);
    h.backend.set_waits_on_inbox(&lead_agent(&lead), true);
    let gate = h.backend.hold_next_message(&lead_agent(&lead));

    let event = idle_event_in_background(&h, &lead, 10);
    until_reminder_held(&h).await;
    let bind = bind_check_in_background(&h, &lead).await;
    until_ended_or_waiting(&h, &lead, &bind).await;
    gate.add_permits(1);
    ended(event).await;
    ended(bind).await;

    assert_eq!(reminder_sends(&h, &lead), 1, "sent once");
    assert_eq!(reminders(&h, &lead).len(), 1, "one reminder");
    let key = format!("prose_turn:{}", lead.id);
    assert_eq!(
        h.kv(&key).await.as_deref(),
        Some("10"),
        "recorded at the event that reminded"
    );

    parks(&h, &lead, 12).await;
    h.dispatch().await;
    let stopped = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert!(failed_error(&stopped).starts_with(STOPPED));
}

/// A late bind's check reminds the lead while its park event is read too: one
/// reminder, recorded at the log's head, so that event is no second park.
#[tokio::test]
async fn a_park_event_during_a_bind_checks_reminder_leaves_the_checks_record() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    h.backend.set_event_watermark(40);
    h.backend.set_waits_on_inbox(&lead_agent(&lead), true);
    let gate = h.backend.hold_next_message(&lead_agent(&lead));

    let bind = bind_check_in_background(&h, &lead).await;
    until_reminder_held(&h).await;
    let event = idle_event_in_background(&h, &lead, 10);
    until_ended_or_waiting(&h, &lead, &event).await;
    gate.add_permits(1);
    ended(bind).await;
    ended(event).await;

    assert_eq!(reminder_sends(&h, &lead), 1, "sent once");
    assert_eq!(reminders(&h, &lead).len(), 1, "one reminder");
    let key = format!("prose_turn:{}", lead.id);
    assert_eq!(
        h.kv(&key).await.as_deref(),
        Some("40"),
        "recorded at the head the check that reminded read"
    );
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(stored.state, StageState::Running, "a reminded lead goes on");

    parks(&h, &lead, 41).await;
    h.dispatch().await;
    let stopped = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert!(failed_error(&stopped).starts_with(STOPPED));
}

/// A due park check finds the task with its result while the stage's settlement
/// waits out a retry: the check is dropped, and the sweep asks Aether no more.
#[tokio::test]
async fn a_due_park_check_is_dropped_once_the_task_has_its_result() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    let task = lead.aether_task.clone().expect("a lead's task");
    h.backend.settle_task(&task, common::completed("done"));
    let now = Instant::now();
    {
        let mut table = h.ctx.runs.lock().await;
        table.park_checks.insert(lead.id.clone(), now);
        let waits = SettleRetry {
            failures: 1,
            not_before: now + Duration::from_secs(3600),
        };
        table.settle_retries.insert(lead.id.clone(), waits);
    }
    h.dispatch().await;
    let asked = h.backend.outcome_reads(&task);
    {
        let table = h.ctx.runs.lock().await;
        assert!(
            !table.park_checks.contains_key(&lead.id),
            "a task with its result is no parked lead"
        );
        let waits = table.settle_retries.get(&lead.id);
        assert_eq!(waits.map(|r| r.failures), Some(1), "its settlement waits");
    }

    h.dispatch().await;
    assert_eq!(
        h.backend.outcome_reads(&task),
        asked,
        "nothing asks about the task while its settlement waits"
    );
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(
        stored.state,
        StageState::Running,
        "its settlement still waits"
    );
}

/// Aether failed to read the task of a just-bound lead, so nothing said whether
/// it parked: the sweep asks again after a wait, without asking on every pass.
#[tokio::test]
async fn a_lead_whose_task_went_unread_once_bound_is_checked_again() {
    let h = Harness::new().await;
    h.backend.set_event_watermark(40);
    h.backend.every_agent_waits_on_inbox();
    h.backend
        .fail_next_outcome(ArchonError::Aether("aether did not answer".into()));
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    let task = lead.aether_task.clone().expect("a lead's task");
    assert!(reminders(&h, &lead).is_empty(), "nothing read");
    assert_eq!(h.backend.outcome_reads(&task), 1, "asked once");

    h.dispatch().await;
    assert_eq!(h.backend.outcome_reads(&task), 1, "not before its wait");
    {
        let mut table = h.ctx.runs.lock().await;
        let due = table
            .park_checks
            .get_mut(&lead.id)
            .expect("a check owed again");
        *due = Instant::now();
    }
    h.dispatch().await;
    assert_eq!(reminders(&h, &lead).len(), 1, "reminded on the retry");
    let checked = h.ctx.runs.lock().await.park_checks.contains_key(&lead.id);
    assert!(!checked, "a check that read Aether is done");
}

/// archond restarts between a failed read of a just-bound lead's task and the check
/// owed for it, which lived in memory: recovery owes it again, and the lead is reminded.
#[tokio::test]
async fn a_park_check_owed_at_a_restart_is_made_after_recovery() {
    let mut h = Harness::new().await;
    h.backend.set_event_watermark(40);
    h.backend.every_agent_waits_on_inbox();
    h.backend
        .fail_next_outcome(ArchonError::Aether("aether did not answer".into()));
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    let task = lead.aether_task.clone().expect("a lead's task");
    assert!(reminders(&h, &lead).is_empty(), "nothing read");
    assert_eq!(h.backend.outcome_reads(&task), 1, "asked once");

    h.restart();
    executor::recover(&h.ctx).await.expect("recovery");
    let owed = h.ctx.runs.lock().await.park_checks.get(&lead.id).copied();
    assert!(owed.is_some_and(|due| due <= Instant::now()), "owed again");
    h.dispatch().await;
    assert!(h.backend.outcome_reads(&task) > 1, "the task is read again");
    assert_eq!(reminders(&h, &lead).len(), 1, "reminded after the restart");
    let checked = h.ctx.runs.lock().await.park_checks.contains_key(&lead.id);
    assert!(!checked, "a check that read Aether is done");
}

/// A finished run left a stage row the store still lists as live, though its record says
/// it ended. Recovery owes checks from the rows of the runs it resumes alone: it finishes,
/// and the healthy run's bound lead is owed its check.
#[tokio::test]
async fn a_finished_run_s_stage_row_listed_as_live_does_not_stop_recovery() {
    let mut h = Harness::new().await;
    let finished = h.enqueue("finished").await;
    h.dispatch().await;
    h.settle_running(|_| StageOutcome::Failed {
        error: "ESCALATE: this needs a decision".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let ended = h.state(&finished.id).await;
    assert!(matches!(ended, QueueState::Failed { .. }), "{ended:?}");
    h.enqueue("healthy").await;
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    assert!(lead.aether_task.is_some(), "a bound lead has its task");
    let run = h.run(&finished.id).await;
    let listed_live = "SELECT COUNT(*) FROM stage_runs WHERE run = ?1 AND terminal = 0";
    let db = rusqlite::Connection::open(&h.ctx.paths.store).unwrap();
    let damaged = db
        .execute(
            "UPDATE stage_runs SET terminal = 0 WHERE run = ?1",
            [run.id.as_str()],
        )
        .unwrap();
    assert!(damaged > 0, "the finished run has a stage row");
    drop(db);

    h.restart();
    executor::recover(&h.ctx)
        .await
        .expect("recovery finishes beside the inconsistent row");
    let owed = h.ctx.runs.lock().await.park_checks.get(&lead.id).copied();
    assert!(
        owed.is_some_and(|due| due <= Instant::now()),
        "the healthy lead is owed its check"
    );
    let db = rusqlite::Connection::open(&h.ctx.paths.store).unwrap();
    let still: i64 = db
        .query_row(listed_live, [run.id.as_str()], |row| row.get(0))
        .unwrap();
    assert!(still > 0, "recovery met the row as it was damaged");
}

/// A reminder mark that is no event number is a corrupt record, not an answer
/// Aether may give later: the check fails its pass once and is not made again.
#[tokio::test]
async fn a_corrupt_reminder_mark_fails_the_park_check_instead_of_retrying_it() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = h.running().await.remove(0);
    h.backend.set_event_watermark(40);
    h.backend.set_waits_on_inbox(&lead_agent(&lead), true);
    let key = format!("prose_turn:{}", lead.id);
    {
        let mut store = h.ctx.store.lock().await;
        store.kv_set(&key, "not an event").expect("stored");
    }
    park_check_due(&h, &lead).await;

    let pass = dispatcher::dispatch_once(&h.ctx).await;
    let error = pass.expect_err("the pass fails on the corrupt mark");
    assert!(matches!(error, ArchonError::Corrupt(_)), "{error}");
    assert!(error.to_string().contains(&key), "names the mark: {error}");
    let owed = h.ctx.runs.lock().await.park_checks.contains_key(&lead.id);
    assert!(!owed, "a corrupt mark is not asked about again");
    assert!(reminders(&h, &lead).is_empty(), "nothing is sent on it");
}

/// A store failure met while the park check looks is the store's, not an answer
/// Aether may give later: the pass fails with it and the check is not made again.
#[tokio::test]
async fn a_store_failure_fails_the_park_check_instead_of_retrying_it() {
    let failures = [
        ArchonError::Store("database is locked".into()),
        ArchonError::DiskFull("read the stage run".into()),
    ];
    for failure in failures {
        let h = Harness::new().await;
        strict_item(&h).await;
        let lead = h.running().await.remove(0);
        let told = failure.to_string();
        h.backend.fail_next_waits_on_inbox(failure);
        park_check_due(&h, &lead).await;

        let pass = dispatcher::dispatch_once(&h.ctx).await;
        let error = pass.expect_err("the pass fails on the store");
        assert!(error.is_store(), "{error}");
        assert!(
            error.to_string().contains(&told),
            "the failure itself: {error}"
        );
        let owed = h.ctx.runs.lock().await.park_checks.contains_key(&lead.id);
        assert!(!owed, "a store failure is not asked about again");
    }
}
