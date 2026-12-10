//! A note's answer told from a replay by its record, an end naming no task
//! after a note, and a wake Aether never answers or answers unreadably.

use super::{
    RECORD_PLEASE, agent, ended_in_text, fail_stage, kv, resume, resumed, stage_now, task, text,
    unavailable,
};

use archon_core::error::ArchonError;
use archon_core::ports::AgentTurn;
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::executor;
use archon_daemon::triggers::{self, TriggerEvent};
use common::Harness;
use common::delivery::shipped_by;

use crate::common;

const HELD_WORDS: &str = "I committed the greeting.";

/// The agent answers a note with the record it owed under the very words of
/// its held end: the record makes it a new end, and the stage settles on it.
#[tokio::test]
async fn a_record_under_the_held_end_s_words_answers_the_note() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    let (lead, held) = (agent(&stage), task(&stage));
    h.backend.set_turn(&lead, AgentTurn::Idle);
    resumed(&h, &stage, RECORD_PLEASE).await;
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);

    let record = shipped_by(&h, &stage, HELD_WORDS, serde_json::json!({})).await;
    h.backend.settle_task(&held, record.clone());
    executor::stage_task_settled(&h.ctx, &lead, &held, record)
        .await
        .expect("the note's answer");
    assert_eq!(
        stage_now(&h, &stage).await.state,
        StageState::Completed,
        "the same words with a record are a new end"
    );

    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    let (lead, held) = (agent(&stage), task(&stage));
    h.backend.set_turn(&lead, AgentTurn::Idle);
    resumed(&h, &stage, RECORD_PLEASE).await;
    executor::stage_task_settled(&h.ctx, &lead, &held, text(HELD_WORDS))
        .await
        .expect("a replay is no error");
    assert_eq!(
        stage_now(&h, &stage).await.state,
        StageState::Running,
        "the held end read again settles nothing"
    );
}

/// A noted agent is cancelled, and Aether names no task for its end while
/// the task still shows the held end: the sweep settles the stage by the
/// agent's state, not by the replayed end.
#[tokio::test]
async fn a_taskless_end_after_a_note_settles_by_the_agent_state() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    let lead = agent(&stage);
    h.backend.set_turn(&lead, AgentTurn::Idle);
    resumed(&h, &stage, RECORD_PLEASE).await;

    h.backend.set_turn(&lead, AgentTurn::Gone);
    let cancelled = StageOutcome::Cancelled {
        reason: Some("cancelled in Aether".into()),
    };
    executor::stage_agent_ended(&h.ctx, &lead, None, cancelled)
        .await
        .expect("an end naming no task");
    let unread = kv(&h, &format!("reopened:{}", stage.id))
        .await
        .expect("the note's record");
    assert!(
        unread.contains("\"ended\":true") && unread.contains("\"checked\":false"),
        "the replayed end is no outcome: the sweep reads the agent's state: {unread}"
    );
    h.dispatch().await;
    let state = stage_now(&h, &stage).await.state;
    assert_eq!(
        state,
        StageState::Cancelled,
        "a cancelled agent's stage does not stay live"
    );
}

/// How many escalations the orchestrator was sent about `stage`.
async fn escalations(h: &Harness, stage: &StageRun) -> Vec<String> {
    let held = triggers::held(&h.ctx).await.expect("held triggers");
    held.iter()
        .filter_map(|event| match event {
            TriggerEvent::AgentMessage { message }
                if message.stage_run.as_ref() == Some(&stage.id) =>
            {
                Some(message.text.clone())
            }
            _ => None,
        })
        .collect()
}

/// Dates a stored wake `minutes` back, as if it had been pending that long.
async fn age_wake(h: &Harness, stage: &StageRun, minutes: i64) {
    let key = format!("wake:{}", stage.id);
    let mut store = h.ctx.store.lock().await;
    let raw = store.kv_get(&key).unwrap().expect("the wake is stored");
    let mut intent: serde_json::Value = serde_json::from_str(&raw).unwrap();
    intent["at"] = serde_json::json!(archon_core::now() - chrono::Duration::minutes(minutes));
    store.kv_set(&key, &intent.to_string()).unwrap();
}

/// An answer Archon cannot read is the answer a keyed replay repeats: the
/// wake fails at once, and the hold takes a decision again.
#[tokio::test]
async fn a_wake_answered_unreadably_fails_and_leaves_the_decision_open() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    h.backend
        .fail_next_reopen(ArchonError::Protocol("`agent` reply did not decode".into()));
    let failed = h
        .orchestrator(resume(&stage, RECORD_PLEASE))
        .await
        .expect_err("an unreadable answer");
    assert!(matches!(failed, ArchonError::Protocol(_)), "{failed:?}");
    assert_eq!(
        kv(&h, &format!("wake:{}", stage.id)).await,
        None,
        "nothing stays pending"
    );
    let told = escalations(&h, &stage).await;
    assert!(told.is_empty(), "it asked and got the answer: {told:?}");
    fail_stage(&h, &stage, "its resume cannot be read")
        .await
        .expect("fail_stage is open again");
    let state = stage_now(&h, &stage).await.state;
    assert!(matches!(state, StageState::Failed { .. }), "{state:?}");
}

/// The same failure of a wake the operator asked for from the CLI reaches
/// only that CLI: the orchestrator, which decides the hold, is told once.
#[tokio::test]
async fn a_cli_wake_that_fails_for_good_is_reported_to_the_orchestrator() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    h.backend
        .fail_next_reopen(ArchonError::Protocol("`agent` reply did not decode".into()));
    let failed = h
        .cli(resume(&stage, RECORD_PLEASE))
        .await
        .expect_err("an unreadable answer");
    assert!(matches!(failed, ArchonError::Protocol(_)), "{failed:?}");
    assert_eq!(kv(&h, &format!("wake:{}", stage.id)).await, None);

    let told = escalations(&h, &stage).await;
    assert_eq!(told.len(), 1, "told once: {told:?}");
    assert!(told[0].contains("resume_agent"), "{}", told[0]);
    h.dispatch().await;
    assert_eq!(escalations(&h, &stage).await.len(), 1, "and not again");
    let state = stage_now(&h, &stage).await.state;
    assert_eq!(state, StageState::Running, "the hold decides again");
}

/// A wake Aether never answers is asked again a bounded number of times,
/// then given up: the orchestrator is told and the hold decides again.
#[tokio::test]
async fn a_wake_never_answered_is_given_up_and_the_orchestrator_told() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    h.backend.fail_next_reopen(unavailable());
    h.orchestrator(resume(&stage, RECORD_PLEASE))
        .await
        .expect_err("no answer");
    let wake_key = format!("wake:{}", stage.id);
    assert!(kv(&h, &wake_key).await.is_some(), "kept for the sweep");
    age_wake(&h, &stage, 31).await;

    let mut sweeps = 0;
    while kv(&h, &wake_key).await.is_some() {
        sweeps += 1;
        assert!(sweeps <= 10, "the retries are bounded");
        h.backend.fail_next_reopen(unavailable());
        h.dispatch().await;
    }
    assert!(sweeps >= 2, "asked again before it is given up: {sweeps}");
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);
    let told = escalations(&h, &stage).await;
    assert_eq!(told.len(), 1, "told once: {told:?}");
    assert!(told[0].contains("resume_agent"), "{}", told[0]);
    assert!(
        kv(&h, &format!("text_end:{}", stage.id)).await.is_some(),
        "the hold waits for a decision again"
    );
    fail_stage(&h, &stage, "its resume never answered")
        .await
        .expect("fail_stage is open again");
}
