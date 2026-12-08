//! A reviewer that could not run, by its `unable` verdict or a failed task, is
//! replaced on a reviewer model the contract names; a replacement that fails
//! too ends the review as reviewer infrastructure, never as a review failure:
//! an adaptive lead completes and ships a draft, others fail the stage.

use archon_aether::events::{AetherEvent, EventKind};
use archon_core::aether_ids::AetherAgentId;
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::executor;
use serde_json::json;

use crate::common::{Harness, MODEL, REVIEW_MODEL};
use crate::executor::{adaptive_item, structured_review_item};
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
/// replacement that fails too tells the lead to ship without failing the stage.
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
    assert!(stop.contains("REVIEWER INFRASTRUCTURE:"), "{stop}");
    assert!(stop.contains("do not call `fail_task`"), "{stop}");
    assert!(stop.contains("draft pull request"), "{stop}");
    assert!(stop.contains("Delegate no other reviewer"), "{stop}");

    failed_reviewer(&h, &lead, &named).await;
    let read = h.backend.delegate(&lead, &named);
    let workspace = h.ctx.store.lock().await.run(&stage.run).unwrap().workspace;
    let head = crate::common::git(&workspace, &["rev-parse", "HEAD"]);
    let verdict = json!({"verdict": "pass", "head": head, "findings": []});
    h.backend.complete_delegated(&read, verdict);
    executor::reviewer_settled(&h.ctx, &lead, &read)
        .await
        .expect("a readable reviewer after the stop is read");
    assert_eq!(
        h.backend.messages().len(),
        2,
        "a later one is left to the gate"
    );
    assert!(h.backend.interrupts().is_empty(), "no note interrupts");
}

#[tokio::test]
async fn failed_tasks_and_malformed_results_share_one_replacement() {
    for task_failed_first in [true, false] {
        let h = Harness::new().await;
        let (stage, parent) = lead(&h).await;
        let workspace = h.ctx.store.lock().await.run(&stage.run).unwrap().workspace;
        let head = crate::common::git(&workspace, &["rev-parse", "HEAD"]);
        for fail_task in [task_failed_first, !task_failed_first] {
            if fail_task {
                failed_reviewer(&h, &parent, REVIEW_MODEL).await;
            } else {
                let malformed = crate::review_rounds::reporter(
                    &h,
                    &stage,
                    json!({"head":head, "verdict":"pass", "findings":"none"}),
                );
                handle(&h, &malformed).await;
            }
        }
        let notes = h.backend.notes();
        let notes: Vec<_> = notes.iter().filter(|(to, _)| to == &parent).collect();
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].1.contains("one fresh reviewer"));
        assert!(notes[1].1.contains("REVIEWER INFRASTRUCTURE"));
        let tally = crate::review_rounds::read_tally(&h, &stage).await;
        assert!(tally["reports"].as_array().is_none_or(Vec::is_empty));
    }
}

/// A record an earlier archond kept, of agents alone, still reads: the next
/// reviewer that cannot run is that one's replacement, so the review stops.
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
    structured_review_item(&h).await;
    let lead = h.running().await.remove(0).aether_agent.unwrap();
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
/// replacement that cannot run either ends the review, whatever else is owed.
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
    assert!(stop.contains("REVIEWER INFRASTRUCTURE:"), "{stop}");
    assert!(stop.contains("do not call `fail_task`"), "{stop}");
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
    assert!(stop.contains("REVIEWER INFRASTRUCTURE:"), "{stop}");
    assert!(stop.contains("do not call `fail_task`"), "{stop}");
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
