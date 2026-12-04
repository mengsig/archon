//! A reviewer that could not run, by its `unable` verdict or a failed task, is
//! replaced on a reviewer model the contract names; a replacement that fails
//! too ends the stage as reviewer infrastructure, never as a review failure.

use archon_aether::events::{AetherEvent, EventKind};
use archon_core::aether_ids::AetherAgentId;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::executor;
use serde_json::json;

use crate::common::{Harness, MODEL, REVIEW_MODEL};
use crate::executor::adaptive_item;
use crate::review_rounds::handle;

const BWRAP: &str = "bwrap: Can't mount proc on /newroot/proc: Operation not permitted";

/// The running lead of a fresh adaptive item, and its agent.
async fn lead(h: &Harness) -> (StageRun, AetherAgentId) {
    adaptive_item(h).await;
    let lead = h.running().await.remove(0);
    let agent = lead.aether_agent.clone().expect("a lead agent");
    (lead, agent)
}

/// The one reviewer model the lead's contract names, as its policy carries it.
fn named_model(h: &Harness) -> String {
    let policy = h.backend.requests()[0].delegation_policy.clone();
    let named = policy.expect("a lead is bounded").exempt_models;
    assert_eq!(
        named.len(),
        1,
        "the contract names one reviewer model: {named:?}"
    );
    named[0].to_string()
}

/// A reviewer of `lead`'s on `model` whose task failed on the sandbox, as the pump reads it.
async fn failed_reviewer(h: &Harness, lead: &AetherAgentId, model: &str) -> AetherAgentId {
    let reviewer = h.backend.delegate(lead, model);
    fails(h, lead, &reviewer).await;
    reviewer
}

/// `reviewer`, delegated already, failed its task on the sandbox, as the pump reads it.
async fn fails(h: &Harness, lead: &AetherAgentId, reviewer: &AetherAgentId) {
    let failed = StageOutcome::Failed {
        error: BWRAP.into(),
        infra: false,
    };
    h.backend.stop_delegated(reviewer, failed);
    let kind = EventKind::TaskFailed {
        error: BWRAP.into(),
        structured: None,
    };
    handle(h, &stopped(lead, reviewer, kind)).await;
}

/// The event of `reviewer`, a child of `lead`, whose task ended as `kind`.
fn stopped(lead: &AetherAgentId, reviewer: &AetherAgentId, kind: EventKind) -> AetherEvent {
    AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: Some(lead.clone()),
        run: None,
        kind,
    }
}

/// The last note `lead` was sent, which names `reviewer`.
fn note_on(h: &Harness, lead: &AetherAgentId, reviewer: &AetherAgentId) -> String {
    let messages = h.backend.messages();
    let (to, note) = messages.last().expect("the lead was told").clone();
    assert_eq!(&to, lead);
    assert!(
        note.contains(&format!("cannot count reviewer {reviewer}")),
        "{note}"
    );
    note
}

async fn still_running(h: &Harness, lead: &StageRun) -> bool {
    let stage = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    matches!(stage.state, StageState::Running)
}

/// A failed reviewer task is replaced on a model the contract names, and a
/// replacement that fails too asks the lead to stop as reviewer infrastructure.
#[tokio::test]
async fn a_reviewer_whose_task_failed_is_replaced_then_stops_the_stage() {
    let h = Harness::new().await;
    let (stage, lead) = lead(&h).await;
    let named = named_model(&h);

    let first = failed_reviewer(&h, &lead, &named).await;
    let retry = note_on(&h, &lead, &first);
    assert!(
        retry.contains(&format!(
            "its task failed before it gave a verdict: {BWRAP}"
        )),
        "{retry}"
    );
    let again = format!("on `{named}` again, the only reviewer model your contract names");
    assert!(
        retry.contains(&again),
        "never a model the watchdog cancels: {retry}"
    );
    assert!(still_running(&h, &stage).await, "the lead replaces it");

    let second = failed_reviewer(&h, &lead, &named).await;
    let stop = note_on(&h, &lead, &second);
    assert!(
        stop.contains("an error that opens `REVIEWER INFRASTRUCTURE:`"),
        "{stop}"
    );
    assert!(stop.contains("Delegate no other reviewer"), "{stop}");

    assert_reviewer_dispatch_refused(&h, &lead, &named).await;
    assert!(h.backend.interrupts().is_empty(), "no note interrupts");
}

async fn assert_reviewer_dispatch_refused(h: &Harness, parent: &AetherAgentId, model: &str) {
    let aether = crate::common::connect_aether_for_delegations(h).await;
    let third = h.backend.delegate(parent, model);
    let mut held = archon_aether::fake::agent(third.as_str(), None);
    held["role"] = json!("reviewer");
    held["config"] = json!({"effort": "high"});
    aether.set_responder(
        "get_agent",
        std::sync::Arc::new(move |_| archon_aether::fake::Scripted::reply("agent", held.clone())),
    );
    aether.set_default("cancel", archon_aether::fake::Scripted::ok());
    let kind = EventKind::AgentCreated {
        model: model.parse().unwrap(),
        name: "reviewer".into(),
    };
    handle(h, &stopped(parent, &third, kind)).await;
    let cancelled = aether.received_named("cancel");
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled[0]["agent"], third.as_str());
    assert!(
        cancelled[0]
            .to_string()
            .contains("exhausted its reviewer replacements"),
        "{cancelled:?}"
    );
    assert!(
        h.backend.notes().iter().all(|(to, _)| to != &third),
        "an exhausted reviewer assignment must be refused before briefing"
    );
}

#[tokio::test]
async fn a_pass_cannot_settle_past_exhaustion_even_when_events_were_missed() {
    for recorded in [None, Some(false), Some(true)] {
        let mut h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let stage = h.running().await.remove(0);
        let parent = stage.aether_agent.as_ref().unwrap();
        let first = unavailable_child(&h, parent);
        let replacement = unavailable_child(&h, parent);
        match recorded {
            Some(true) => {
                executor::reviewer_settled(&h.ctx, parent, &first)
                    .await
                    .unwrap();
                executor::reviewer_settled(&h.ctx, parent, &replacement)
                    .await
                    .unwrap();
            }
            Some(false) => {
                let key = format!("review_unable:{}", stage.id);
                let partial =
                    json!([{"agent": replacement, "seen": 2, "ends": false, "replaced_by": null}]);
                h.ctx
                    .store
                    .lock()
                    .await
                    .kv_set(&key, &partial.to_string())
                    .unwrap();
            }
            None => {}
        }
        reopen(&mut h, &stage).await;
        finish_with_third_pass(&h, &item, &stage).await;
    }
}

#[tokio::test]
async fn dispatch_replays_missed_exhaustion_after_restart() {
    let mut h = Harness::new().await;
    let (stage, parent) = lead(&h).await;
    let model = named_model(&h);
    unavailable_child(&h, &parent);
    unavailable_child(&h, &parent);
    reopen(&mut h, &stage).await;
    assert_reviewer_dispatch_refused(&h, &parent, &model).await;
}

#[tokio::test]
async fn dispatch_reads_a_single_failed_replacement_of_a_legacy_predecessor() {
    let mut h = Harness::new().await;
    let (stage, parent) = lead(&h).await;
    let model = named_model(&h);
    let key = format!("review_unable:{}", stage.id);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, r#"["agt_original"]"#)
        .unwrap();
    unavailable_child(&h, &parent);
    reopen(&mut h, &stage).await;
    assert_reviewer_dispatch_refused(&h, &parent, &model).await;
}

#[tokio::test]
async fn a_recorded_boundary_survives_pruning_its_settlement_event() {
    for prune_worker in [false, true] {
        check_pruned_boundary(prune_worker).await;
    }
}

async fn check_pruned_boundary(prune_worker: bool) {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let worker = prune_worker.then(|| h.backend.delegate_as(parent, MODEL, "worker"));
    let first = unavailable_child(&h, parent);
    executor::reviewer_settled(&h.ctx, parent, &first)
        .await
        .unwrap();
    assert!(note_on(&h, parent, &first).contains("delegate one new reviewer"));
    h.backend.forget_settlement_order(&first);
    if let Some(worker) = worker {
        h.backend.forget_delegated(&worker);
    }
    unavailable_child(&h, parent);
    reopen(&mut h, &stage).await;
    finish_with_third_pass(&h, &item, &stage).await;
}

#[tokio::test]
async fn measured_history_can_reopen_a_legacy_closure_by_a_parallel_reader() {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let unavailable = h.backend.delegate(parent, REVIEW_MODEL);
    let parallel = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend
        .complete_delegated(&unavailable, json!({"verdict": "unable", "reason": BWRAP}));
    let key = format!("review_unable:{}", stage.id);
    let legacy = json!([unavailable]);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &legacy.to_string())
        .unwrap();
    crate::common::delivery::reviewed_by(
        &h,
        &stage,
        "Parallel review",
        std::slice::from_ref(&parallel),
    )
    .await;
    executor::reviewer_settled(&h.ctx, parent, &parallel)
        .await
        .unwrap();
    let stored = h.ctx.store.lock().await.kv_get(&key).unwrap().unwrap();
    let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored[0]["replaced_by"], parallel.as_str());
    unavailable_child(&h, parent);
    reopen(&mut h, &stage).await;
    finish_with_third_pass(&h, &item, &stage).await;
}

#[tokio::test]
async fn a_legacy_replacement_stays_closed_after_an_earlier_child_is_pruned() {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let worker = h.backend.delegate_as(parent, MODEL, "worker");
    let first = unavailable_child(&h, parent);
    let replacement = h.backend.delegate(parent, REVIEW_MODEL);
    let passed = crate::common::delivery::reviewed_by(
        &h,
        &stage,
        "Reviewed",
        std::slice::from_ref(&replacement),
    )
    .await;
    let key = format!("review_unable:{}", stage.id);
    let legacy = json!([{
        "agent": first, "seen": 2, "ends": false, "replaced_by": replacement
    }]);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &legacy.to_string())
        .unwrap();
    reopen(&mut h, &stage).await;

    h.backend.forget_settlement_order(&first);
    h.backend.forget_delegated(&worker);
    let later = unavailable_child(&h, parent);
    executor::reviewer_settled(&h.ctx, parent, &later)
        .await
        .unwrap();
    let note = note_on(&h, parent, &later);
    assert!(note.contains("delegate one new reviewer"), "{note}");

    reopen(&mut h, &stage).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        h.settle_running(|_| passed.clone()),
    )
    .await
    .expect("the reviewed result settles without waiting for another child");
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

#[tokio::test]
async fn a_recorded_replacement_stays_closed_after_the_reader_is_pruned() {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let first = unavailable_child(&h, parent);
    executor::reviewer_settled(&h.ctx, parent, &first)
        .await
        .unwrap();
    let replacement = h.backend.delegate(parent, REVIEW_MODEL);
    let built = crate::common::delivery::reviewed_by(
        &h,
        &stage,
        "Reviewed",
        std::slice::from_ref(&replacement),
    )
    .await;
    executor::reviewer_settled(&h.ctx, parent, &replacement)
        .await
        .unwrap();
    h.backend.forget_delegated(&replacement);
    let later = unavailable_child(&h, parent);
    reopen(&mut h, &stage).await;
    executor::reviewer_settled(&h.ctx, parent, &later)
        .await
        .unwrap();
    assert!(note_on(&h, parent, &later).contains("delegate one new reviewer"));

    let final_read = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend.complete_delegated(
        &final_read,
        crate::common::delivery::verdict_on(&built, "pass"),
    );
    let StageOutcome::Completed {
        summary,
        structured: Some(mut record),
    } = built
    else {
        panic!("the lead holds a built ship record");
    };
    record["review"]["reviewers"] = json!([final_read]);
    h.settle_running(|_| StageOutcome::Completed {
        summary: summary.clone(),
        structured: Some(record.clone()),
    })
    .await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
}

#[tokio::test]
async fn a_reconciled_stop_supersedes_a_delivered_retry_note() {
    let mut h = Harness::new().await;
    let (stage, parent) = lead(&h).await;
    let first = unavailable_child(&h, &parent);
    let replacement = unavailable_child(&h, &parent);
    let key = format!("review_unable:{}", stage.id);
    let partial = json!([{"agent": replacement, "seen": 2, "ends": false, "replaced_by": null}]);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &partial.to_string())
        .unwrap();
    let old = format!("archon:restate:{}:{replacement}", stage.id);
    h.ctx
        .backend
        .send_note(&parent, "Delegate one replacement", &old)
        .await
        .unwrap();
    reopen(&mut h, &stage).await;
    h.backend
        .fail_next_message(archon_core::error::ArchonError::Unavailable(
            "waiting for Aether".into(),
        ));
    let attempt = executor::reviewer_settled(&h.ctx, &parent, &first).await;
    assert!(attempt.is_err(), "an unanswered stop remains owed");
    h.dispatch().await;
    let note = note_on(&h, &parent, &replacement);
    assert!(
        note.contains("`fail_task`") && note.contains("Delegate no other reviewer"),
        "{note}"
    );
    executor::reviewer_settled(&h.ctx, &parent, &replacement)
        .await
        .unwrap();
    assert_eq!(h.backend.messages().len(), 2, "one retry and one stop");
}

#[tokio::test]
async fn a_missed_readable_replacement_preserves_the_next_replacement_opportunity() {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let first = unavailable_child(&h, parent);
    executor::reviewer_settled(&h.ctx, parent, &first)
        .await
        .unwrap();
    let reader = h.backend.delegate(parent, REVIEW_MODEL);
    let passed = crate::common::delivery::reviewed_by(&h, &stage, "Reviewed", &[reader]).await;
    let later = unavailable_child(&h, parent);
    reopen(&mut h, &stage).await;
    executor::reviewer_settled(&h.ctx, parent, &later)
        .await
        .unwrap();
    assert!(note_on(&h, parent, &later).contains("delegate one new reviewer"));
    h.settle_running(|_| passed.clone()).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
}

#[tokio::test]
async fn exhaustion_prevents_retry_on_lead_failure_and_deadline_wake() {
    for deadline in [false, true] {
        let mut h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let stage = h.running().await.remove(0);
        let parent = stage.aether_agent.as_ref().unwrap();
        let first = unavailable_child(&h, parent);
        let replacement = unavailable_child(&h, parent);
        if deadline {
            executor::reviewer_settled(&h.ctx, parent, &first)
                .await
                .unwrap();
            executor::reviewer_settled(&h.ctx, parent, &replacement)
                .await
                .unwrap();
        }
        reopen(&mut h, &stage).await;
        if deadline {
            executor::stage_deadline_stopped(&h.ctx, parent)
                .await
                .unwrap();
        } else {
            let failed = StageOutcome::Failed {
                error: "engine process exited".into(),
                infra: true,
            };
            executor::stage_settled(&h.ctx, parent, failed)
                .await
                .unwrap();
        }
        h.dispatch().await;
        let QueueState::Failed { error, .. } = h.state(&item.id).await else {
            panic!("no retry after exhaustion");
        };
        assert!(error.contains("REVIEWER INFRASTRUCTURE:"), "{error}");
        assert_eq!(h.stages(&item.id).await.len(), 1);
    }
}

#[tokio::test]
async fn exhaustion_preserves_an_explicit_run_stop() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    failed_reviewer(&h, parent, REVIEW_MODEL).await;
    failed_reviewer(&h, parent, REVIEW_MODEL).await;
    let error = "BLOCKED: restore repository access";
    let outcome = StageOutcome::Failed {
        error: error.into(),
        infra: false,
    };
    executor::stage_settled(&h.ctx, parent, outcome)
        .await
        .unwrap();
    let QueueState::Failed { error: stored, .. } = h.state(&item.id).await else {
        panic!("the explicit stop must end the run");
    };
    assert!(stored.contains(error), "{stored}");
    assert_eq!(h.stages(&item.id).await.len(), 1);
}

fn unavailable_child(h: &Harness, parent: &AetherAgentId) -> AetherAgentId {
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend
        .complete_delegated(&reviewer, json!({"verdict": "unable", "reason": BWRAP}));
    reviewer
}

async fn reopen(h: &mut Harness, stage: &StageRun) {
    h.restart();
    executor::recover(&h.ctx).await.unwrap();
    assert!(still_running(h, stage).await);
}

async fn finish_with_third_pass(h: &Harness, item: &QueueItem, stage: &StageRun) {
    let parent = stage.aether_agent.as_ref().unwrap();
    let third = h.backend.delegate(parent, REVIEW_MODEL);
    let passed = crate::common::delivery::reviewed_by(h, stage, "Reviewed", &[third]).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        h.settle_running(|_| passed.clone()),
    )
    .await
    .expect("exhaustion settles without waiting for a child");
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the third reviewer must not deliver after exhaustion");
    };
    assert!(error.contains("REVIEWER INFRASTRUCTURE:"), "{error}");
    assert!(!still_running(h, stage).await);
}

/// A record an earlier archond kept, of agents alone, still reads: the next
/// reviewer that cannot run is that one's replacement, so the stage stops.
#[tokio::test]
async fn an_earlier_archonds_record_still_stops_a_failed_replacement() {
    let h = Harness::new().await;
    let (stage, lead) = lead(&h).await;
    let named = named_model(&h);
    let key = format!("review_unable:{}", stage.id);
    let earlier = r#"["agt_01M8Q8N2MHSMY9EMGYGA4T90XA"]"#;
    h.ctx.store.lock().await.kv_set(&key, earlier).unwrap();

    let replacement = failed_reviewer(&h, &lead, &named).await;
    let stop = note_on(&h, &lead, &replacement);
    assert!(stop.contains("Delegate no other reviewer"), "{stop}");
    let kept = h.ctx.store.lock().await.kv_get(&key).unwrap();
    assert!(
        kept.is_some_and(|raw| raw.contains("\"ends\":true")),
        "kept in the new form"
    );
}

/// A readable verdict shows reviews run, so a later reviewer that cannot run
/// gets its own replacement instead of stopping the stage at once.
#[tokio::test]
async fn a_readable_verdict_between_failures_keeps_the_replacement() {
    let h = Harness::new().await;
    let (_, lead) = lead(&h).await;
    let unable = h.backend.delegate(&lead, REVIEW_MODEL);
    let said = json!({"verdict": "unable", "reason": BWRAP});
    h.backend.complete_delegated(&unable, said);
    executor::reviewer_settled(&h.ctx, &lead, &unable)
        .await
        .unwrap();
    assert!(note_on(&h, &lead, &unable).contains("delegate one new reviewer"));

    let read = h.backend.delegate(&lead, REVIEW_MODEL);
    let verdict = json!({"verdict": "pass", "head": "0000003abcdef", "findings": []});
    h.backend.complete_delegated(&read, verdict);
    executor::reviewer_settled(&h.ctx, &lead, &read)
        .await
        .unwrap();
    assert_eq!(
        h.backend.messages().len(),
        1,
        "a readable verdict needs no note"
    );

    let named = named_model(&h);
    assert_ne!(
        named, REVIEW_MODEL,
        "it ran on another model than the contract's"
    );
    let later = failed_reviewer(&h, &lead, REVIEW_MODEL).await;
    let note = note_on(&h, &lead, &later);
    let other = format!("same read on one of `{named}`, the other reviewer models");
    assert!(note.contains(&other), "{note}");
    assert!(note.contains("delegate one new reviewer"), "{note}");
    assert!(!note.contains("Delegate no other reviewer"), "{note}");
    let replacement = failed_reviewer(&h, &lead, &named).await;
    let stop = note_on(&h, &lead, &replacement);
    assert!(
        stop.contains("Delegate no other reviewer"),
        "its replacement failed: {stop}"
    );
}

/// Parallel reads that cannot run each get one replacement; the first
/// replacement that cannot run either ends the stage, whatever else is owed.
#[tokio::test]
async fn parallel_reads_each_get_one_replacement_and_a_failed_one_stops() {
    let h = Harness::new().await;
    let (_, lead) = lead(&h).await;
    let named = named_model(&h);
    let peers = [0, 1].map(|_| h.backend.delegate(&lead, &named));
    for peer in &peers {
        fails(&h, &lead, peer).await;
        let note = note_on(&h, &lead, peer);
        assert!(note.contains("delegate one new reviewer"), "{note}");
    }
    let replacement = failed_reviewer(&h, &lead, &named).await;
    let stop = note_on(&h, &lead, &replacement);
    assert!(stop.contains("opens `REVIEWER INFRASTRUCTURE:`"), "{stop}");
    assert!(stop.contains("Delegate no other reviewer"), "{stop}");
    assert_eq!(h.backend.messages().len(), 3, "one note each");
}

/// A worker's own child, which Aether lists after every child of the lead,
/// moves no replacement's place: one that cannot run either still stops.
#[tokio::test]
async fn a_grandchild_moves_no_replacement_before_the_failure_it_replaces() {
    let h = Harness::new().await;
    let (_, lead) = lead(&h).await;
    let named = named_model(&h);
    let first = h.backend.delegate(&lead, &named);
    let worker = h.backend.delegate_as(&lead, MODEL, "worker");
    h.backend.delegate_as(&worker, MODEL, "worker");
    fails(&h, &lead, &first).await;
    let retry = note_on(&h, &lead, &first);
    assert!(retry.contains("delegate one new reviewer"), "{retry}");

    let replacement = failed_reviewer(&h, &lead, &named).await;
    let stop = note_on(&h, &lead, &replacement);
    assert!(stop.contains("opens `REVIEWER INFRASTRUCTURE:`"), "{stop}");
    assert!(stop.contains("Delegate no other reviewer"), "{stop}");
}

/// A reviewer the lead cancelled was stopped on purpose: it gets no note.
#[tokio::test]
async fn a_cancelled_reviewer_is_no_infrastructure_failure() {
    let h = Harness::new().await;
    let (_, lead) = lead(&h).await;
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    let cancelled = StageOutcome::Cancelled {
        reason: Some("the lead cancelled it".into()),
    };
    h.backend.stop_delegated(&reviewer, cancelled);
    let kind = EventKind::TaskCancelled {
        reason: Some("the lead cancelled it".into()),
    };
    handle(&h, &stopped(&lead, &reviewer, kind)).await;
    assert!(
        h.backend.messages().is_empty(),
        "{:?}",
        h.backend.messages()
    );
}
