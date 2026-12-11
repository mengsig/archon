//! A note to an idle held agent whose answer was lost, and decisions that
//! come too late or name a task the stage left.

use super::pause::{HARD, item_of, lift, pause, running_item};

use super::{
    RECORD_PLEASE, agent, ended_in_text, fail_stage, kv, resume, resumed, shift_hold, stage_now,
    task, text, unavailable,
};
use archon_core::aether_ids::AetherAgentId;

use archon_core::error::ArchonError;
use archon_core::ports::AgentTurn;
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::executor;
use archon_daemon::triggers::{self, TriggerEvent};
use common::Harness;
use common::delivery::shipped_by;

use crate::common;

/// A held stage whose idle agent was sent a note Aether gave no answer to.
async fn noted_unanswered(h: &Harness) -> StageRun {
    let (_, stage) = ended_in_text(h).await;
    h.backend.set_turn(&agent(&stage), AgentTurn::Idle);
    h.backend.fail_next_message(unavailable());
    let lost = h
        .orchestrator(resume(&stage, RECORD_PLEASE))
        .await
        .expect_err("no answer");
    assert!(matches!(lost, ArchonError::Unavailable(_)), "{lost:?}");
    assert!(kv(h, &format!("wake:{}", stage.id)).await.is_some());
    stage
}

#[tokio::test]
async fn a_pending_wake_gets_a_full_retry_window_after_a_long_pause() {
    let h = Harness::new().await;
    let stage = noted_unanswered(&h).await;
    h.backend.set_turn(&agent(&stage), AgentTurn::Running);
    pause(&h, HARD).await.expect("hard pause");
    let key = format!("wake:{}", stage.id);
    let mut intent: serde_json::Value = serde_json::from_str(&kv(&h, &key).await.unwrap()).unwrap();
    intent["unanswered"] = serde_json::json!(2);
    intent["at"] = serde_json::json!(archon_core::now() - chrono::Duration::hours(2));
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &intent.to_string())
        .unwrap();

    lift(&h, HARD).await.expect("hard pause lifted");
    h.backend.set_turn(&agent(&stage), AgentTurn::Idle);
    h.backend.fail_next_message(unavailable());
    h.dispatch().await;
    let pending = kv(&h, &key).await.expect("the retry window is open");
    let retried: serde_json::Value = serde_json::from_str(&pending).unwrap();
    assert_eq!(retried["unanswered"], 3, "the first retry after lift ran");
    assert_eq!(retried["key"], intent["key"], "the wake keeps its key");
    assert_eq!(
        retried["at"], intent["at"],
        "the original decision time is kept"
    );
    h.dispatch().await;
    assert_eq!(kv(&h, &key).await, None, "the note was delivered");
}

#[tokio::test]
async fn a_corrupt_pause_scope_does_not_stop_an_unrelated_wake() {
    let unrelated = archon_core::id::QueueItemId::new();
    let raw = serde_json::json!({"scope": "global", "since": archon_core::now()});
    let cases = [
        (format!("pause_scope:item:{unrelated}"), raw.to_string()),
        ("pause_scope:global".to_owned(), "{".to_owned()),
    ];
    for (key, raw) in cases {
        let h = Harness::new().await;
        let stage = noted_unanswered(&h).await;
        h.ctx.store.lock().await.kv_set(&key, &raw).unwrap();

        h.dispatch().await;
        assert_eq!(kv(&h, &format!("wake:{}", stage.id)).await, None, "{key}");
        assert_eq!(kv(&h, &format!("text_end:{}", stage.id)).await, None);
        assert!(
            kv(&h, &key).await.is_some(),
            "the bad record remains visible"
        );
    }
}

#[tokio::test]
async fn a_corrupt_agent_hold_does_not_stop_an_unrelated_text_timeout() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    let (item, _, lead) = running_item(&h, "another item with an agent hold").await;
    pause(&h, item_of(&item.id)).await.expect("item pause");
    let key = format!("agent_hold:{lead}");
    let mut entry: serde_json::Value = serde_json::from_str(&kv(&h, &key).await.unwrap()).unwrap();
    let other = AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    entry["agent"] = serde_json::json!(other);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &entry.to_string())
        .unwrap();
    shift_hold(&h, &stage, chrono::Duration::minutes(-1)).await;

    h.dispatch().await;
    assert!(matches!(
        stage_now(&h, &stage).await.state,
        StageState::Failed { .. }
    ));
    assert_eq!(
        h.backend.paused(),
        vec![lead],
        "the affected agent stays held"
    );
}

/// The held task ends again while its note waits: the end is the note's answer.
async fn ends_again(h: &Harness, stage: &StageRun, outcome: StageOutcome) {
    let old = task(stage);
    h.backend.settle_task(&old, outcome.clone());
    executor::stage_task_settled(&h.ctx, &agent(stage), &old, outcome)
        .await
        .expect("an end while a note is pending");
    let now = stage_now(h, stage).await;
    assert_eq!(now.state, StageState::Running, "the note decides");
}

/// The agent answered a note whose own answer was lost with the record: the
/// sweep's retry of the note settles the stage on it.
#[tokio::test]
async fn a_record_answering_a_lost_note_settles_the_stage() {
    let h = Harness::new().await;
    let stage = noted_unanswered(&h).await;
    let record = shipped_by(&h, &stage, "Recorded.", serde_json::json!({})).await;
    ends_again(&h, &stage, record).await;
    h.dispatch().await;
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Completed);
    assert_eq!(kv(&h, &format!("wake:{}", stage.id)).await, None);
    assert_eq!(kv(&h, &format!("text_end:{}", stage.id)).await, None);
}

/// A record answering a lost note whose task read comes back malformed once
/// is read again on the next sweep, never taken for an empty outcome.
#[tokio::test]
async fn a_malformed_task_read_after_a_lost_note_keeps_the_record() {
    let h = Harness::new().await;
    let stage = noted_unanswered(&h).await;
    let record = shipped_by(&h, &stage, "Recorded.", serde_json::json!({})).await;
    ends_again(&h, &stage, record).await;
    h.backend
        .fail_next_outcome(ArchonError::Protocol("get_task: malformed reply".into()));
    h.dispatch().await;
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);
    assert!(
        kv(&h, &format!("wake:{}", stage.id)).await.is_some(),
        "the wake stays pending"
    );
    h.dispatch().await;
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Completed);
    assert_eq!(kv(&h, &format!("wake:{}", stage.id)).await, None);
}

/// As above, with the wake's unanswered tries all spent and its time gone:
/// a read that fails after the note reached the agent spends no try, so the
/// wake is never given up with the record unread.
#[tokio::test]
async fn a_malformed_task_read_with_the_tries_spent_keeps_the_record() {
    let h = Harness::new().await;
    let stage = noted_unanswered(&h).await;
    let key = format!("wake:{}", stage.id);
    let mut intent: serde_json::Value = serde_json::from_str(&kv(&h, &key).await.unwrap()).unwrap();
    intent["unanswered"] = serde_json::json!(2);
    intent["at"] = serde_json::json!(archon_core::now() - chrono::Duration::hours(2));
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &intent.to_string())
        .unwrap();
    let record = shipped_by(&h, &stage, "Recorded.", serde_json::json!({})).await;
    ends_again(&h, &stage, record).await;
    h.backend
        .fail_next_outcome(ArchonError::Protocol("get_task: malformed reply".into()));
    h.dispatch().await;
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);
    assert!(kv(&h, &key).await.is_some(), "the wake stays pending");
    h.dispatch().await;
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Completed);
    assert_eq!(kv(&h, &key).await, None);
}

/// A failed end while the note waits, whose outcome cannot be read at once,
/// keeps the note pending, then fails the stage once read.
#[tokio::test]
async fn an_unread_end_after_a_lost_note_is_read_again() {
    let h = Harness::new().await;
    let stage = noted_unanswered(&h).await;
    let failed = StageOutcome::Failed {
        error: "the agent's own failure".into(),
        infra: false,
    };
    ends_again(&h, &stage, failed).await;
    h.backend.fail_next_outcome(unavailable());
    h.dispatch().await;
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);
    assert!(
        kv(&h, &format!("wake:{}", stage.id)).await.is_some(),
        "still pending"
    );
    h.dispatch().await;
    let state = stage_now(&h, &stage).await.state;
    assert!(
        matches!(&state, StageState::Failed { error } if error.contains("agent's own failure")),
        "{state:?}"
    );
}

/// fail_stage past the decision window fails the stage as the timeout would.
#[tokio::test]
async fn a_late_fail_decision_fails_as_a_timeout() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    shift_hold(&h, &stage, chrono::Duration::minutes(-1)).await;
    fail_stage(&h, &stage, "give up").await.expect("fail_stage");
    let StageState::Failed { error } = stage_now(&h, &stage).await.state else {
        panic!("fail_stage fails the stage");
    };
    assert!(
        archon_pipeline::opens_with_record_refusal(&error),
        "{error}"
    );
    assert!(
        error.contains("no resume or fail decision came within 30 minutes"),
        "{error}"
    );
}

/// An end naming no task, while Aether shows the agent ended and its new
/// task has no outcome yet, is the old task's: the new one goes on.
#[tokio::test]
async fn a_taskless_end_before_the_new_task_settles_fails_nothing() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    let woken = resumed(&h, &stage, RECORD_PLEASE).await;
    let lead = agent(&stage);
    h.backend.set_turn(&lead, AgentTurn::Ended);
    let late = StageOutcome::Failed {
        error: "the old turn's late event".into(),
        infra: false,
    };
    executor::stage_agent_ended(&h.ctx, &lead, None, late)
        .await
        .expect("a stale end is no error");
    let now = stage_now(&h, &stage).await;
    assert_eq!(now.state, StageState::Running, "the new task goes on");
    assert_eq!(now.aether_task, woken.task);
}

/// How many `stage_ended_in_text` triggers the orchestrator got for `stage`.
async fn told_held(h: &Harness, stage: &StageRun) -> usize {
    let held = triggers::held(&h.ctx).await.unwrap();
    let of_stage = |event: &&TriggerEvent| {
        matches!(event, TriggerEvent::StageEndedInText { stage: id, run, .. }
            if *id == stage.stage_id && *run == stage.run)
    };
    held.iter().filter(of_stage).count()
}

/// The held end read again, as a reconnect re-reads every task, is not the
/// note's answer, before the note lands or after: no second hold or trigger.
#[tokio::test]
async fn a_replay_of_the_held_end_is_no_answer_to_a_note() {
    let h = Harness::new().await;
    let stage = noted_unanswered(&h).await;
    let held = text("I committed the greeting.");
    ends_again(&h, &stage, held.clone()).await;
    h.dispatch().await;
    let hold_key = format!("text_end:{}", stage.id);
    assert_eq!(
        kv(&h, &format!("wake:{}", stage.id)).await,
        None,
        "the note landed"
    );
    assert_eq!(kv(&h, &hold_key).await, None, "no second hold");
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);

    let (lead, old) = (agent(&stage), task(&stage));
    executor::stage_task_settled(&h.ctx, &lead, &old, held)
        .await
        .expect("a replay is no error");
    assert_eq!(
        kv(&h, &hold_key).await,
        None,
        "a replay after the note holds nothing"
    );
    assert_eq!(told_held(&h, &stage).await, 1, "told once");

    let record = shipped_by(&h, &stage, "Recorded.", serde_json::json!({})).await;
    h.backend.settle_task(&old, record.clone());
    executor::stage_task_settled(&h.ctx, &lead, &old, record)
        .await
        .expect("the answer");
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Completed);
}

/// A note's answer whose settlement Aether broke off is read again by the
/// sweep until it settles: a second text-only end is held again.
#[tokio::test]
async fn a_note_s_answer_left_unsettled_is_settled_by_the_sweep() {
    let h = Harness::new().await;
    let stage = noted_unanswered(&h).await;
    ends_again(&h, &stage, text("Still no record, sorry.")).await;
    h.backend.fail_next_text_end_read(unavailable());
    h.dispatch().await;
    let hold_key = format!("text_end:{}", stage.id);
    assert_eq!(kv(&h, &hold_key).await, None, "the settlement broke off");
    let unread = kv(&h, &format!("reopened:{}", stage.id)).await;
    assert!(unread.is_some_and(|raw| raw.contains("\"checked\":false")));

    h.dispatch().await;
    assert!(kv(&h, &hold_key).await.is_some(), "held on the answer");
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);
    assert_eq!(told_held(&h, &stage).await, 2, "told of the second end");
}

/// A resumed stage whose agent ended with no task named while its new task
/// showed no outcome, as [`executor::stage_agent_ended`] then hears.
async fn ended_taskless(h: &Harness) -> (StageRun, archon_core::aether_ids::AetherTaskId) {
    let (_, stage) = ended_in_text(h).await;
    let woken = resumed(h, &stage, RECORD_PLEASE).await;
    let (lead, new) = (agent(&stage), woken.task.clone().expect("a new task"));
    h.backend.set_turn(&lead, AgentTurn::Ended);
    let late = StageOutcome::Failed {
        error: "the old turn's late event".into(),
        infra: false,
    };
    executor::stage_agent_ended(&h.ctx, &lead, None, late)
        .await
        .expect("a stale end is no error");
    assert_eq!(stage_now(h, &stage).await.state, StageState::Running);
    (stage, new)
}

/// The reopened task settling with no event of its own after an end naming
/// no task is read by the sweep, and settles the stage with its outcome.
#[tokio::test]
async fn a_reopened_task_after_a_taskless_end_is_read_by_the_sweep() {
    let h = Harness::new().await;
    let (stage, new) = ended_taskless(&h).await;
    let own = StageOutcome::Failed {
        error: "the reopened turn's own failure".into(),
        infra: false,
    };
    h.backend.settle_task(&new, own);
    h.dispatch().await;
    let state = stage_now(&h, &stage).await.state;
    assert!(
        matches!(&state, StageState::Failed { error } if error.contains("reopened turn's own")),
        "{state:?}"
    );
}

/// A reopened task that never settles is judged by Aether's agent state: an
/// agent going on had ended the old task; one that ended fails the stage.
#[tokio::test]
async fn a_reopened_task_that_never_settles_is_judged_by_the_agent_state() {
    let h = Harness::new().await;
    let (stage, _) = ended_taskless(&h).await;
    h.backend.set_turn(&agent(&stage), AgentTurn::Running);
    h.dispatch().await;
    assert_eq!(
        stage_now(&h, &stage).await.state,
        StageState::Running,
        "it goes on"
    );
    let read = kv(&h, &format!("reopened:{}", stage.id))
        .await
        .expect("the move");
    assert!(read.contains("\"checked\":true"), "{read}");

    let h = Harness::new().await;
    let (stage, new) = ended_taskless(&h).await;
    h.dispatch().await;
    let state = stage_now(&h, &stage).await.state;
    let why = format!("ended without settling its resumed task {new}");
    assert!(
        matches!(&state, StageState::Failed { error } if error.contains(&why)),
        "{state:?}"
    );
}
