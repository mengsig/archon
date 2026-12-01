//! A lead that ends its task without its stage result is resumed once, warm,
//! in the same agent; a second early end falls to the cold retry. A passing
//! review a lead left on record still counts for the attempt after it.

use crate::capped_retry::{lead_agent, strict_item};
use crate::common;

use archon_core::aether_ids::AetherAgentId;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::executor;
use common::delivery::{pass_by, record, shipped_by, verdict_on};
use common::{Harness, REVIEW_MODEL};
use serde_json::{Value, json};

/// How the error of an early end starts, as Archon records it.
const ENDED: &str = "The lead ended its task without its stage result";

/// A completion in prose alone: no stage result.
fn prose_only() -> StageOutcome {
    StageOutcome::Completed {
        summary: "I reviewed the change and it is ready.".into(),
        structured: None,
    }
}

/// The first lead commits a change its three whole-change reviewers pass,
/// then ends its task in prose; returns the lead, its reviewers and the head.
async fn reviewed_then_ended(h: &Harness) -> (StageRun, Vec<AetherAgentId>, Value) {
    let lead = h.running().await.remove(0);
    let agent = lead_agent(&lead);
    let reviewers: Vec<AetherAgentId> = (0..3)
        .map(|_| h.backend.delegate(&agent, REVIEW_MODEL))
        .collect();
    let built = shipped_by(h, &lead, "the reviewed head", json!({})).await;
    for reviewer in &reviewers {
        h.backend
            .complete_delegated(reviewer, verdict_on(&built, "pass"));
    }
    let head = verdict_on(&built, "pass")["head"].clone();
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    (lead, reviewers, head)
}

/// The resumed lead's agent ends its turn with `outcome`.
async fn resumed_ends(h: &Harness, agent: &AetherAgentId, outcome: StageOutcome) {
    h.backend.answer(agent, outcome);
    executor::turn_ended(&h.ctx, agent).await.expect("turn end");
    h.dispatch().await;
}

/// Both early ends of the first attempt, then the cold lead of attempt 2.
async fn cold_after_two_early_ends(h: &Harness) -> (StageRun, Vec<AetherAgentId>, Value) {
    let (first, reviewers, head) = reviewed_then_ended(h).await;
    resumed_ends(h, &lead_agent(&first), prose_only()).await;
    let cold = h.running().await.remove(0);
    assert_eq!(cold.attempt, 2, "the cold retry is the next attempt");
    assert_ne!(lead_agent(&cold), lead_agent(&first), "a fresh lead");
    (cold, reviewers, head)
}

fn recorded_reviewers(structured: &Value) -> Vec<String> {
    let review = &structured["review"];
    let mut found: Vec<String> = serde_json::from_value(review["reviewer_agents"].clone())
        .unwrap_or_else(|e| panic!("{e}: {review}"));
    found.sort();
    found
}

fn sorted(agents: &[AetherAgentId]) -> Vec<String> {
    let mut agents: Vec<String> = agents.iter().map(ToString::to_string).collect();
    agents.sort();
    agents
}

async fn succeeded(h: &Harness, item: &QueueItem) {
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

#[tokio::test]
async fn an_early_end_resumes_the_same_lead_once_not_a_cold_retry() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (first, reviewers, _) = reviewed_then_ended(&h).await;
    let agent = lead_agent(&first);
    assert!(
        h.backend.requests()[0].keep,
        "a ship-record lead outlives its task"
    );

    let resumed = h.running().await.remove(0);
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent");
    assert!(
        h.backend.woken().is_empty(),
        "a parked lead is told, not woken"
    );
    assert_ne!(resumed.id, first.id);
    assert_eq!(
        (resumed.attempt, resumed.aether_agent.as_ref()),
        (first.attempt, Some(&agent))
    );
    let told = h.backend.resumed_with(&resumed);
    assert!(told.contains("resumed you once"), "{told}");
    let ended = h.ctx.store.lock().await.stage_run(&first.id).unwrap();
    let StageState::Failed { error } = &ended.state else {
        panic!("the early end is recorded: {:?}", ended.state)
    };
    assert!(error.starts_with(ENDED), "{error}");
    assert!(error.contains("it is ready"), "keeps what it said: {error}");

    // Its reviews stand: the same head ships on them, with no new reviewer.
    let workspace = h.ctx.store.lock().await.run(&first.run).unwrap().workspace;
    let mut finished = record(&workspace);
    finished["review"] = pass_by(&reviewers)["review"].clone();
    let done = StageOutcome::Completed {
        summary: "finished".into(),
        structured: Some(finished),
    };
    resumed_ends(&h, &agent, done).await;
    succeeded(&h, &item).await;
    let stored = h.ctx.store.lock().await.stage_run(&resumed.id).unwrap();
    let found = recorded_reviewers(stored.structured.as_ref().unwrap());
    assert_eq!(found, sorted(&reviewers), "the attempt's own reviews");
}

#[tokio::test]
async fn a_second_early_end_falls_back_to_the_cold_retry() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, _, _) = cold_after_two_early_ends(&h).await;

    assert_eq!(h.backend.requests().len(), 2, "one fresh agent");
    assert!(h.state(&item.id).await.is_active(), "the item goes on");
    let stages = h.stages(&item.id).await;
    let ended = stages
        .iter()
        .filter(|s| matches!(&s.state, StageState::Failed { error } if error.starts_with(ENDED)))
        .count();
    assert_eq!(ended, 1, "only the first early end is resumed: {stages:?}");
    assert!(
        stages.iter().filter(|s| s.attempt == 1).count() == 2,
        "the first attempt and its one warm resume: {stages:?}"
    );
    assert_eq!(cold.state, StageState::Running);
}

/// The cold lead ships the head the first lead's reviewers passed, naming them:
/// nothing is reviewed again.
#[tokio::test]
async fn an_unchanged_head_with_a_passing_review_on_record_is_not_reviewed_again() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, reviewers, head) = cold_after_two_early_ends(&h).await;
    let workspace = h.ctx.store.lock().await.run(&cold.run).unwrap().workspace;
    let mut same = record(&workspace);
    assert_eq!(same["commit"], head, "the head is unchanged");
    same["review"] = pass_by(&reviewers)["review"].clone();
    let done = StageOutcome::Completed {
        summary: "shipped the reviewed head".into(),
        structured: Some(same),
    };
    h.settle_running(|_| done.clone()).await;
    h.dispatch().await;

    succeeded(&h, &item).await;
    let stored = h.ctx.store.lock().await.stage_run(&cold.id).unwrap();
    let found = recorded_reviewers(stored.structured.as_ref().unwrap());
    assert_eq!(found, sorted(&reviewers), "the reviews on record stand");
    assert_eq!(h.backend.requests().len(), 2, "no reviewer was asked again");
}

/// The cold lead commits past the reviewed head: one delta read of its new
/// commits ships it, beside the three whole reads on record.
#[tokio::test]
async fn a_changed_head_ships_on_a_delta_review_of_the_new_commits() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, reviewers, head) = cold_after_two_early_ends(&h).await;
    let delta = h.backend.delegate(&lead_agent(&cold), REVIEW_MODEL);
    let built = shipped_by(
        &h,
        &cold,
        "one more fix",
        pass_by(std::slice::from_ref(&delta)),
    )
    .await;
    let mut verdict = verdict_on(&built, "pass");
    verdict["base"] = head;
    h.backend.complete_delegated(&delta, verdict);
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;

    succeeded(&h, &item).await;
    let stored = h.ctx.store.lock().await.stage_run(&cold.id).unwrap();
    let found = recorded_reviewers(stored.structured.as_ref().unwrap());
    let all: Vec<AetherAgentId> = reviewers.iter().cloned().chain([delta]).collect();
    assert_eq!(
        found,
        sorted(&all),
        "the whole reads on record and the delta"
    );
}

/// The cold lead commits past the reviewed head and names no new reviewer:
/// the reads on record do not cover its commits, so nothing ships.
#[tokio::test]
async fn a_changed_head_without_a_review_of_the_new_commits_is_refused() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, reviewers, _) = cold_after_two_early_ends(&h).await;
    let built = shipped_by(&h, &cold, "unreviewed fix", pass_by(&reviewers)).await;
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;

    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Succeeded { .. }),
        "an unreviewed commit never ships: {state:?}"
    );
    let stored = h.ctx.store.lock().await.stage_run(&cold.id).unwrap();
    let check = stored.structured.as_ref().map(|s| s["review"].clone());
    assert!(
        check.is_some_and(|review| review.get("reviewer_agents").is_none()),
        "no review is on record: {stored:?}"
    );
}

/// The lead that ended early is gone when its resume comes: its early end
/// settles as sent, and the record repair follows with a fresh agent.
#[tokio::test]
async fn an_early_end_its_lead_cannot_be_told_of_takes_the_record_repair() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let first = h.running().await.remove(0);
    // Aether loses the lead as its task ends, before Archon can tell it.
    h.backend.kill(&lead_agent(&first));
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;

    let repair = h.running().await.remove(0);
    assert_eq!(repair.attempt, 2, "the record repair is the next attempt");
    assert_ne!(lead_agent(&repair), lead_agent(&first), "a fresh lead");
    let requests = h.backend.requests();
    assert_eq!(requests.len(), 2, "one fresh agent");
    let objective = &requests[1].objective;
    assert!(
        objective.contains("Archon record repair: attempt 1"),
        "{objective}"
    );
    let unresumed: Vec<StageRun> = h
        .stages(&item.id)
        .await
        .into_iter()
        .filter(|s| s.attempt == 1 && s.id != first.id)
        .collect();
    let [unresumed] = unresumed.as_slice() else {
        panic!("one warm resume was reserved: {unresumed:?}")
    };
    assert_eq!(unresumed.state, StageState::Completed, "settled as sent");
    assert!(unresumed.aether_agent.is_none(), "no agent took it");
}
