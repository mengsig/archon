//! A note to an idle held agent whose answer was lost, and decisions that
//! come too late or name a task the stage left.

use super::{
    RECORD_PLEASE, agent, ended_in_text, fail_stage, kv, resume, resumed, shift_hold, stage_now,
    task, unavailable,
};

use archon_core::error::ArchonError;
use archon_core::ports::AgentTurn;
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::executor;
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
