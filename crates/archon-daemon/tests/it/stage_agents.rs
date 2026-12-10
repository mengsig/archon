//! A stage agent that ends in text while it owes a record, `resume_agent`
//! and `fail_stage`, and the invariants of the wake the resume stores.

use crate::common;

use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::model::{Effort, ModelPlan};
use archon_core::ports::AgentTurn;
use archon_core::protocol::{AgentResumed, Reply, Request, ResumedHow};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::executor;
use archon_daemon::triggers::{self, TriggerEvent};
use common::delivery::shipped_by;
use common::{Harness, MODEL, REVIEW_MODEL, REVIEWED, REVIEWED_TOML, choice};

fn plan() -> ModelPlan {
    let mut plan = ModelPlan::default();
    for (stage, model) in [("implement", MODEL), ("review", REVIEW_MODEL)] {
        plan.0
            .insert(stage.into(), vec![choice(model, Effort::Medium)]);
    }
    plan
}

fn agent(stage: &StageRun) -> AetherAgentId {
    stage.aether_agent.clone().expect("a running stage's agent")
}

fn task(stage: &StageRun) -> AetherTaskId {
    stage.aether_task.clone().expect("a running stage's task")
}

fn text(summary: &str) -> StageOutcome {
    StageOutcome::Completed {
        summary: summary.into(),
        structured: None,
    }
}

fn late_failure() -> StageOutcome {
    StageOutcome::Failed {
        error: "the old turn's late event".into(),
        infra: false,
    }
}

const RECORD_PLEASE: &str = "Hand in the ship record for the commit you made.";

/// `implement` of a [`REVIEWED`] item, which owes a ship record, ended its
/// turn in text without one.
async fn ended_in_text(h: &Harness) -> (QueueItem, StageRun) {
    h.add_pipeline(REVIEWED, REVIEWED_TOML);
    let item = h
        .enqueue_in(REVIEWED, "text end", plan())
        .await
        .expect("enqueue");
    h.dispatch().await;
    let running = h.running().await;
    assert_eq!(running.len(), 1, "{running:?}");
    let stage = running[0].clone();
    assert_eq!(stage.stage_id, "implement");
    h.backend.end_in_text(&task(&stage));
    h.settle_running(|_| text("I committed the greeting."))
        .await;
    (item, stage)
}

async fn stage_now(h: &Harness, stage: &StageRun) -> StageRun {
    h.ctx
        .store
        .lock()
        .await
        .stage_run(&stage.id)
        .expect("stage")
}

async fn kv(h: &Harness, key: &str) -> Option<String> {
    h.ctx.store.lock().await.kv_get(key).expect("kv read")
}

fn resume(stage: &StageRun, message: &str) -> Request {
    Request::ResumeAgent {
        agent: agent(stage),
        message: message.into(),
    }
}

async fn resumed(h: &Harness, stage: &StageRun, message: &str) -> AgentResumed {
    match h.orchestrator(resume(stage, message)).await {
        Ok(Reply::AgentResumed(resumed)) => resumed,
        other => panic!("resume_agent: {other:?}"),
    }
}

async fn fail_stage(h: &Harness, stage: &StageRun, reason: &str) -> Result<Reply, ArchonError> {
    h.orchestrator(Request::FailStage {
        agent: agent(stage),
        reason: reason.into(),
    })
    .await
}

/// Moves a stored hold's decision time `by` into the past or future.
async fn shift_hold(h: &Harness, stage: &StageRun, by: chrono::Duration) {
    let key = format!("text_end:{}", stage.id);
    let mut store = h.ctx.store.lock().await;
    let raw = store.kv_get(&key).unwrap().expect("the hold is stored");
    let mut hold: serde_json::Value = serde_json::from_str(&raw).unwrap();
    hold["decide_by"] = serde_json::json!(archon_core::now() + by);
    hold["at"] = serde_json::json!(archon_core::now() + by - chrono::Duration::minutes(30));
    store.kv_set(&key, &hold.to_string()).unwrap();
}

fn unavailable() -> ArchonError {
    ArchonError::Unavailable("aetherd closed the connection".into())
}

#[tokio::test]
async fn a_text_end_owing_a_record_waits_for_the_orchestrator_and_tells_it() {
    let h = Harness::new().await;
    let (item, stage) = ended_in_text(&h).await;
    h.dispatch().await;
    assert_eq!(
        stage_now(&h, &stage).await.state,
        StageState::Running,
        "neither passed nor failed"
    );
    let held = triggers::held(&h.ctx).await.unwrap();
    let event = held.iter().find_map(|event| match event {
        TriggerEvent::StageEndedInText {
            item: of,
            stage: id,
            agent: by,
            last_message,
            owed,
            run,
            ..
        } => Some((of, id, by, last_message, owed, run)),
        _ => None,
    });
    let (of, id, by, last_message, owed, run) = event.expect("the orchestrator is told");
    assert_eq!(
        (of, id.as_str(), by, run),
        (&item.id, "implement", &agent(&stage), &stage.run)
    );
    assert!(
        last_message.contains("I committed the greeting."),
        "{last_message}"
    );
    assert!(owed.iter().any(|o| o.contains("ship record")), "{owed:?}");

    let reason = "it says it cannot write the record";
    fail_stage(&h, &stage, reason).await.expect("fail_stage");
    let StageState::Failed { error } = stage_now(&h, &stage).await.state else {
        panic!("fail_stage fails the stage");
    };
    assert!(
        error.starts_with("TEXT-ONLY END:") && error.contains(reason),
        "{error}"
    );
    let again = fail_stage(&h, &stage, reason)
        .await
        .expect_err("nothing is held any more");
    assert!(matches!(again, ArchonError::Invalid(_)), "{again:?}");
}

#[tokio::test]
async fn a_held_stage_with_no_decision_in_time_fails_saying_so() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    shift_hold(&h, &stage, chrono::Duration::minutes(-1)).await;
    h.dispatch().await;
    let StageState::Failed { error } = stage_now(&h, &stage).await.state else {
        panic!("the hold ran out");
    };
    // Unattended, the record refusal leads, so the record repair still runs.
    assert!(
        archon_pipeline::opens_with_record_refusal(&error),
        "{error}"
    );
    assert!(error.contains("(TEXT-ONLY END: "), "{error}");
    assert!(
        error.contains("no resume or fail decision came within 30 minutes"),
        "{error}"
    );
}

#[tokio::test]
async fn a_failed_text_end_delivers_nothing() {
    let h = Harness::new().await;
    let (item, stage) = ended_in_text(&h).await;
    fail_stage(&h, &stage, "no record will come")
        .await
        .expect("fail_stage");
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(
        matches!(state, QueueState::Failed { .. }),
        "the item fails, delivering nothing: {state:?}"
    );
}

/// A gated review whose agent ended in text with no verdict is held, never
/// passed, and fails when no decision comes.
#[tokio::test]
async fn a_review_that_ended_in_text_without_a_verdict_never_passes() {
    let h = Harness::new().await;
    h.add_pipeline(REVIEWED, REVIEWED_TOML);
    h.enqueue_in(REVIEWED, "held review", plan())
        .await
        .expect("enqueue");
    h.dispatch().await;
    let implement = h.running().await.remove(0);
    let record = shipped_by(&h, &implement, "Implemented.", serde_json::json!({})).await;
    h.settle_running(|_| record.clone()).await;
    h.dispatch().await;
    let review = h.running().await.remove(0);
    assert_eq!(review.stage_id, "review");
    h.backend.end_in_text(&task(&review));
    h.settle_running(|_| text("I read the change and it looks fine to me."))
        .await;
    h.dispatch().await;
    assert_eq!(stage_now(&h, &review).await.state, StageState::Running);
    let hold = kv(&h, &format!("text_end:{}", review.id)).await;
    assert!(
        hold.is_some_and(|hold| hold.contains("verdict")),
        "held for its verdict"
    );

    shift_hold(&h, &review, chrono::Duration::minutes(-1)).await;
    h.dispatch().await;
    let state = stage_now(&h, &review).await.state;
    assert!(matches!(state, StageState::Failed { .. }), "{state:?}");
}

#[tokio::test]
async fn resume_agent_continues_the_same_stage_on_a_new_task() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    let resumed = resumed(&h, &stage, RECORD_PLEASE).await;
    assert_ne!(resumed.task, task(&stage), "a new task");
    assert_eq!(resumed.how, ResumedHow::InSession);
    assert!(resumed.describe().contains("resumed in its own session"));
    let woken = h.backend.reopens();
    assert_eq!(woken.len(), 1);
    assert_eq!(
        (&woken[0].0, woken[0].1.as_str()),
        (&agent(&stage), RECORD_PLEASE)
    );
    let now = stage_now(&h, &stage).await;
    assert_eq!(
        now.aether_task.as_ref(),
        Some(&resumed.task),
        "the same stage follows"
    );
    assert_eq!(
        (&now.state, now.attempt),
        (&StageState::Running, stage.attempt)
    );
    assert_eq!(kv(&h, &format!("text_end:{}", stage.id)).await, None);
    assert_eq!(kv(&h, &format!("wake:{}", stage.id)).await, None);

    let record = shipped_by(&h, &now, "Recorded.", serde_json::json!({})).await;
    h.settle_running(|_| record.clone()).await;
    assert_eq!(
        stage_now(&h, &stage).await.state,
        StageState::Completed,
        "the same stage passes"
    );
    let ended = h
        .orchestrator(resume(&stage, RECORD_PLEASE))
        .await
        .expect_err("an ended stage is not resumed");
    assert!(ended.to_string().contains("retry_item"), "{ended}");
}

#[tokio::test]
async fn a_resume_past_the_window_says_it_restarted_and_an_old_aether_is_named() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    h.backend.reopen_as(false, true);
    let old = h
        .orchestrator(resume(&stage, RECORD_PLEASE))
        .await
        .expect_err("Aether 1.5.3");
    assert!(
        matches!(&old, ArchonError::Aether(why) if why.contains("1.5.4")),
        "{old:?}"
    );
    assert_eq!(stage_now(&h, &stage).await.aether_task, stage.aether_task);
    assert_eq!(
        kv(&h, &format!("wake:{}", stage.id)).await,
        None,
        "nothing pending"
    );

    h.backend.reopen_as(true, false);
    let resumed = resumed(&h, &stage, RECORD_PLEASE).await;
    assert_eq!(resumed.how, ResumedHow::FromCheckpoint);
    assert!(
        resumed.describe().contains("checkpoint"),
        "{}",
        resumed.describe()
    );
}

#[tokio::test]
async fn an_agent_still_in_its_turn_is_not_resumed() {
    let h = Harness::new().await;
    h.enqueue("busy").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let refused = h
        .orchestrator(resume(&stage, "Carry on."))
        .await
        .expect_err("the agent has not ended its turn");
    assert!(
        matches!(&refused, ArchonError::Invalid(why) if why.contains("still in its turn")),
        "{refused:?}"
    );
    assert!(h.backend.reopens().is_empty(), "nothing woke it");
}

/// Aether's live state decides, not the hold: `running` is refused and an
/// unread state is no answer; `waiting` and `ready` agents take a message.
#[tokio::test]
async fn aethers_agent_state_decides_whether_and_how_a_resume_wakes() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    let lead = agent(&stage);
    h.backend.set_turn(&lead, AgentTurn::Running);
    let updates = h.backend.updates().len();
    let refused = h.orchestrator(resume(&stage, RECORD_PLEASE)).await;
    assert!(
        matches!(&refused, Err(ArchonError::Invalid(why)) if why.contains("still in its turn")),
        "{refused:?}"
    );
    assert_eq!(h.backend.updates().len(), updates, "no deadline moved");
    h.backend.set_turn(&lead, AgentTurn::Ended);
    h.backend.fail_next_turn_read(unavailable());
    let unread = h.orchestrator(resume(&stage, RECORD_PLEASE)).await;
    assert!(
        matches!(unread, Err(ArchonError::Unavailable(_))),
        "{unread:?}"
    );
    assert!(h.backend.reopens().is_empty(), "nothing woke it");
    assert_eq!(kv(&h, &format!("wake:{}", stage.id)).await, None);

    h.backend.set_turn(&lead, AgentTurn::Idle);
    let messaged = resumed(&h, &stage, RECORD_PLEASE).await;
    assert_eq!(messaged.how, ResumedHow::Messaged);
    assert_eq!(
        messaged.task,
        task(&stage),
        "a kept agent stays on its task"
    );
    assert!(h.backend.reopens().is_empty(), "no new task");
    let notes = h.backend.notes();
    assert!(
        notes
            .iter()
            .any(|(to, note)| to == &lead && note == RECORD_PLEASE),
        "{notes:?}"
    );
    assert_eq!(kv(&h, &format!("text_end:{}", stage.id)).await, None);
}

/// An agent that ended its task with no hold settles on that end: nothing
/// is left to resume.
#[tokio::test]
async fn an_ended_agent_with_no_hold_is_not_resumed() {
    let h = Harness::new().await;
    h.enqueue("ended").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    h.backend.set_turn(&agent(&stage), AgentTurn::Ended);
    let refused = h.orchestrator(resume(&stage, "Carry on.")).await;
    assert!(
        matches!(&refused, Err(ArchonError::Invalid(why)) if why.contains("settles on that end")),
        "{refused:?}"
    );
    assert!(h.backend.reopens().is_empty());
}

/// A kept agent's attempt that has no Aether task yet is not woken.
#[tokio::test]
async fn a_stage_attempt_with_no_task_is_not_resumed() {
    let h = Harness::new().await;
    h.enqueue("no task yet").await;
    h.dispatch().await;
    let running = h.running().await.remove(0);
    let mut kept = running.clone();
    kept.id = archon_core::id::StageRunId::new();
    kept.state = StageState::Spawning;
    (kept.aether_agent, kept.aether_task) = (None, None);
    let lead = AetherAgentId::parse("agt_kept0001").expect("agent id");
    {
        let mut store = h.ctx.store.lock().await;
        store.upsert_stage_run(&kept).unwrap();
        kept.state = StageState::Running;
        kept.aether_agent = Some(lead.clone());
        store.upsert_stage_run(&kept).unwrap();
    }
    let refused = h
        .orchestrator(Request::ResumeAgent {
            agent: lead,
            message: "Carry on.".into(),
        })
        .await
        .expect_err("no task to resume from");
    assert!(
        matches!(&refused, ArchonError::Invalid(why) if why.contains("no Aether task")),
        "{refused:?}"
    );
    assert!(h.backend.reopens().is_empty(), "nothing woke it");
}

/// A late result and a late `agent.failed` of the task a resume left behind
/// settle nothing: the reopened task goes on.
#[tokio::test]
async fn the_task_a_resume_left_behind_settles_nothing() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    let old = task(&stage);
    let resumed = resumed(&h, &stage, RECORD_PLEASE).await;
    let lead = agent(&stage);
    executor::stage_task_settled(&h.ctx, &lead, &old, late_failure())
        .await
        .expect("a stale result is no error");
    let before = archon_core::now() - chrono::Duration::seconds(30);
    for (task, at) in [(Some(&old), archon_core::now()), (None, before)] {
        executor::stage_agent_ended(&h.ctx, &lead, (task, at), late_failure())
            .await
            .expect("a stale agent end is no error");
    }
    let now = stage_now(&h, &stage).await;
    assert_eq!(now.state, StageState::Running, "the stage goes on");
    assert_eq!(now.aether_task.as_ref(), Some(&resumed.task));
    let again = fail_stage(&h, &stage, "late")
        .await
        .expect_err("the resume released the hold");
    assert!(matches!(again, ArchonError::Invalid(_)), "{again:?}");

    let current = (Some(&resumed.task), archon_core::now());
    executor::stage_agent_ended(&h.ctx, &lead, current, late_failure())
        .await
        .expect("the reopened task's end");
    let state = stage_now(&h, &stage).await.state;
    assert!(
        matches!(state, StageState::Failed { .. }),
        "its own end settles it: {state:?}"
    );
}

/// A wake Aether applied but whose answer was lost is asked again by the
/// sweep under its own key, even once the decision window has run out, and
/// a transient error on that retry neither fails nor times out the hold.
#[tokio::test]
async fn a_wake_whose_answer_was_lost_is_asked_again_not_timed_out() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    let old = task(&stage);
    shift_hold(&h, &stage, chrono::Duration::minutes(-1)).await;
    h.backend.lose_next_reopen_reply();
    let lost = h
        .orchestrator(resume(&stage, RECORD_PLEASE))
        .await
        .expect_err("the answer was lost");
    assert!(matches!(lost, ArchonError::Unavailable(_)), "{lost:?}");
    assert_eq!(stage_now(&h, &stage).await.aether_task, Some(old.clone()));
    let refused = fail_stage(&h, &stage, "too slow").await;
    assert!(
        matches!(&refused, Err(ArchonError::Invalid(why)) if why.contains("resum")),
        "a pending wake refuses fail_stage: {refused:?}"
    );

    h.backend.fail_next_reopen(unavailable());
    h.dispatch().await;
    let now = stage_now(&h, &stage).await;
    assert_eq!(
        (&now.state, &now.aether_task),
        (&StageState::Running, &Some(old.clone()))
    );
    assert!(
        kv(&h, &format!("wake:{}", stage.id)).await.is_some(),
        "still pending"
    );

    h.dispatch().await;
    let now = stage_now(&h, &stage).await;
    assert_eq!(now.state, StageState::Running, "the wake went through");
    assert_ne!(
        now.aether_task,
        Some(old.clone()),
        "the stage follows the new task"
    );
    assert_eq!(h.backend.reopens().len(), 1, "one wake applied");
    let keys = h.backend.reopen_keys();
    assert_eq!(keys.len(), 2, "asked twice: {keys:?}");
    assert_eq!(keys[0], keys[1], "under one key");
    assert_eq!(keys[0], format!("archon:resume:{}:{old}:1", stage.id));
    assert_eq!(kv(&h, &format!("text_end:{}", stage.id)).await, None);
}

/// The orchestrator asking again while a wake is pending gets the same
/// wake, under the same key; another message is refused until it applies.
#[tokio::test]
async fn a_pending_wake_is_asked_again_by_its_message_only() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    h.backend.lose_next_reopen_reply();
    h.orchestrator(resume(&stage, RECORD_PLEASE))
        .await
        .expect_err("the answer was lost");
    let other = h.orchestrator(resume(&stage, "Something else.")).await;
    assert!(
        matches!(&other, Err(ArchonError::Invalid(why)) if why.contains("another message")),
        "{other:?}"
    );
    let resumed = resumed(&h, &stage, RECORD_PLEASE).await;
    let keys = h.backend.reopen_keys();
    assert_eq!((keys.len(), &keys[0]), (2, &keys[1]), "{keys:?}");
    assert_eq!(h.backend.reopens().len(), 1);
    assert_eq!(stage_now(&h, &stage).await.aether_task, Some(resumed.task));
}

/// archond stopped after it stored a wake and before Aether had it: the
/// restarted daemon asks Aether under the stored key, once.
#[tokio::test]
async fn a_wake_stored_before_a_restart_is_asked_under_its_key() {
    let mut h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    let old = task(&stage);
    h.backend.fail_next_reopen(unavailable());
    h.orchestrator(resume(&stage, RECORD_PLEASE))
        .await
        .expect_err("Aether never had it");
    assert!(h.backend.reopen_keys().is_empty(), "nothing reached Aether");
    let stored = kv(&h, &format!("wake:{}", stage.id)).await;
    assert!(stored.is_some_and(|intent| intent.contains(old.as_str())));

    h.restart();
    h.dispatch().await;
    let now = stage_now(&h, &stage).await;
    assert_ne!(
        now.aether_task,
        Some(old.clone()),
        "woken after the restart"
    );
    let key = format!("archon:resume:{}:{old}:1", stage.id);
    assert_eq!(h.backend.reopen_keys(), vec![key]);
    assert_eq!(kv(&h, &format!("wake:{}", stage.id)).await, None);

    h.dispatch().await;
    assert_eq!(h.backend.reopen_keys().len(), 1, "applied once");
}

/// A wake Aether refuses is dropped; the hold times out when its new
/// window runs out.
#[tokio::test]
async fn a_wake_aether_refuses_still_times_out() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    h.backend.reopen_as(false, true);
    h.orchestrator(resume(&stage, RECORD_PLEASE))
        .await
        .expect_err("Aether refused the wake");
    shift_hold(&h, &stage, chrono::Duration::minutes(-1)).await;
    h.dispatch().await;
    assert!(h.backend.reopens().is_empty(), "nothing woke it");
    let StageState::Failed { error } = stage_now(&h, &stage).await.state else {
        panic!("the hold ran out");
    };
    assert!(error.contains("no resume or fail decision"), "{error}");
}

/// Wait, at most five seconds, until `calls` Aether calls reached a gate.
async fn until_held(h: &Harness, calls: u32) {
    for _ in 0..2_500 {
        if h.backend.calls_held() >= calls {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    panic!("no call reached the gate");
}

/// The old task's timer and late result run while a resume moves the stage
/// on: both wait for it, find their task gone, and leave the new one running.
#[tokio::test]
async fn an_old_task_neither_times_out_nor_settles_a_stage_a_resume_moves_on() {
    let h = Harness::new().await;
    let (_, stage) = ended_in_text(&h).await;
    let old = task(&stage);
    shift_hold(&h, &stage, chrono::Duration::minutes(-1)).await;
    let gate = h.backend.hold_next_reopen();
    let resume = h.orchestrator(resume(&stage, RECORD_PLEASE));
    let lead = agent(&stage);
    let racing = async {
        until_held(&h, 1).await;
        let late = executor::stage_task_settled(&h.ctx, &lead, &old, late_failure());
        let opened = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            gate.add_permits(1);
        };
        let (_, settled, ()) = tokio::join!(h.dispatch(), late, opened);
        settled
    };
    let (resumed, settled) = tokio::join!(resume, racing);
    settled.expect("a stale event is no error");
    let Ok(Reply::AgentResumed(resumed)) = resumed else {
        panic!("resume_agent: {resumed:?}");
    };
    let now = stage_now(&h, &stage).await;
    assert_eq!(now.state, StageState::Running, "the stage goes on");
    assert_eq!(now.aether_task.as_ref(), Some(&resumed.task));
}
