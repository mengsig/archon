//! A cold lead that delegated no reviewer ships on the earlier leads' review. The
//! reviewers its record names must make that pass themselves: the reader of the final
//! head is among them, and they are no more than a record names.

use archon_core::aether_ids::AetherAgentId;
use archon_core::protocol::Reply;
use archon_core::queue::QueueState;
use archon_core::run::StageRun;
use archon_pipeline::review::MAX_NAMED_REVIEWERS;
use serde_json::{Value, json};

use super::records::{precheck, refusal};
use super::settle;
use crate::capped_retry::strict_item;
use crate::common::Harness;
use crate::common::delivery::{pass_by, record as unshipped};
use crate::early_end::{
    cold_after_a_fix_one_reviewer_read, cold_after_an_amend_and_a_fix_many_read,
    cold_after_an_amend_and_a_standing_fail,
};

const SUMMARY: &str = "Shipped the reviewed head.";

/// The review a refusal tells the lead to record, and the reviewers it names.
fn offered(told: &str) -> (Value, Vec<String>) {
    let (_, rest) = told
        .split_once("Set `structured.review` to `")
        .unwrap_or_else(|| panic!("no review is offered: {told}"));
    let (review, _) = rest.split_once('`').expect("the offered review ends");
    let review: Value = serde_json::from_str(review).unwrap_or_else(|e| panic!("{e}: {review}"));
    assert_eq!(review["verdict"], "pass", "{told}");
    let names = serde_json::from_value(review["reviewers"].clone()).expect("reviewer names");
    (review, names)
}

/// The cold lead's record for the unchanged head, naming `reviewers`.
async fn naming(h: &Harness, cold: &StageRun, reviewers: &[AetherAgentId]) -> Value {
    let workspace = h.ctx.store.lock().await.run(&cold.run).unwrap().workspace;
    let mut named = unshipped(&workspace);
    named["review"] = pass_by(reviewers)["review"].clone();
    named
}

/// The reviewers the stored `stage` records its review by.
async fn recorded(h: &Harness, stage: &StageRun) -> Vec<String> {
    let stored = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    let review = stored.structured.expect("a settled record")["review"].clone();
    serde_json::from_value(review["reviewer_agents"].clone())
        .unwrap_or_else(|e| panic!("{e}: {review}"))
}

/// Three reviewers passed the first head and one alone passed the fix after it. A record
/// naming the three names no reader of the final head: it is refused and told all four.
#[tokio::test]
async fn a_record_leaving_out_the_only_reader_of_the_final_head_is_refused() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, earlier, last) = cold_after_a_fix_one_reviewer_read(&h, 3).await;
    let mut short = naming(&h, &cold, &earlier).await;

    let told = refusal(precheck(&h, &cold, short.clone()).await);
    assert!(
        told.contains("do not identify the verified review"),
        "{told}"
    );
    let (review, names) = offered(&told);
    assert_eq!(names.len(), 4, "every reader fits a record: {told}");
    assert!(names.iter().any(|name| name == last.as_str()), "{told}");

    short["review"] = review;
    let accepted = precheck(&h, &cold, short.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, short).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let by = recorded(&h, &cold).await;
    assert!(by.iter().any(|name| name == last.as_str()), "{by:?}");
}

/// The record that leaves out the final head's reader is refused at settlement too:
/// a lead that skips the precheck ships nothing on it.
#[tokio::test]
async fn a_settled_record_leaving_out_the_final_head_s_reader_ships_nothing() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, earlier, last) = cold_after_a_fix_one_reviewer_read(&h, 3).await;
    let short = naming(&h, &cold, &earlier).await;
    settle(&h, SUMMARY, short).await;

    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Succeeded { .. }),
        "a pass no named reviewer made of the head never ships: {state:?}"
    );
    let stored = h.ctx.store.lock().await.stage_run(&cold.id).unwrap();
    let review = stored.structured.map(|record| record["review"].clone());
    let unverified = review.is_none_or(|review| review.get("reviewer_agents").is_none());
    assert!(unverified, "no review is recorded without {last}");
}

/// Thirteen reviewers read the change, one more than a record names. A record naming
/// all of them is refused for the limit and told twelve that make the pass alone.
#[tokio::test]
async fn a_record_naming_more_carried_reviewers_than_it_holds_is_told_which_to_name() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, earlier, last) = cold_after_a_fix_one_reviewer_read(&h, MAX_NAMED_REVIEWERS).await;
    let all: Vec<AetherAgentId> = earlier.iter().cloned().chain([last.clone()]).collect();
    let mut long = naming(&h, &cold, &all).await;

    let told = refusal(precheck(&h, &cold, long.clone()).await);
    assert!(told.contains("it names 13 reviewers"), "{told}");
    assert!(told.contains("at most 12"), "{told}");
    let (review, names) = offered(&told);
    assert_eq!(names.len(), MAX_NAMED_REVIEWERS, "{told}");
    assert!(names.iter().any(|name| name == last.as_str()), "{told}");

    long["review"] = review;
    let accepted = precheck(&h, &cold, long.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, long).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

/// With thirteen readers, the one of the final head sorts last. A record claiming no
/// review is offered twelve with that reader among them, and that offer is accepted.
#[tokio::test]
async fn a_record_claiming_no_review_is_offered_a_set_that_reads_the_final_head() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, earlier, last) = cold_after_a_fix_one_reviewer_read(&h, MAX_NAMED_REVIEWERS).await;
    let mut unreviewed = naming(&h, &cold, &[]).await;
    unreviewed.as_object_mut().unwrap().remove("review");

    let told = refusal(precheck(&h, &cold, unreviewed.clone()).await);
    assert!(told.contains("the record claims no review"), "{told}");
    let (review, names) = offered(&told);
    assert_eq!(names.len(), MAX_NAMED_REVIEWERS, "{told}");
    assert_eq!(names[0], last.as_str(), "the head's reader leads: {told}");
    let left_out = earlier
        .iter()
        .filter(|one| !names.contains(&one.to_string()));
    assert_eq!(
        left_out.count(),
        1,
        "one earlier reader is left out: {told}"
    );

    unreviewed["review"] = json!(review);
    let accepted = precheck(&h, &cold, unreviewed.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, unreviewed).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let by = recorded(&h, &cold).await;
    assert!(by.iter().any(|name| name == last.as_str()), "{by:?}");
}

/// Three reviewers passed the head whole, a fourth failed it with a blocker, and a fifth
/// passed a commit since amended away. A record naming the three sets no fail aside.
#[tokio::test]
async fn a_record_leaving_out_a_standing_fail_is_refused_beside_an_amended_away_read() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, passing, failed) = cold_after_an_amend_and_a_standing_fail(&h, 3).await;
    let short = naming(&h, &cold, &passing).await;

    let told = refusal(precheck(&h, &cold, short.clone()).await);
    let stands = format!("{failed} failed the change");
    assert!(told.contains(&stands), "the fail left out stands: {told}");
    let offers = told.contains("Set `structured.review` to");
    assert!(!offers, "no names make a review of a failed head: {told}");

    settle(&h, SUMMARY, short).await;
    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Succeeded { .. }),
        "a head a reviewer failed never ships: {state:?}"
    );
    let stored = h.ctx.store.lock().await.stage_run(&cold.id).unwrap();
    let review = stored.structured.map(|record| record["review"].clone());
    let unverified = review.is_none_or(|review| review.get("reviewer_agents").is_none());
    assert!(unverified, "no review is recorded past {failed}");
}

/// Three reviewers passed a head whole, twelve passed the fix after it as a delta, and one
/// passed a commit since amended away. The offered twelve keep the whole-change readers the
/// deltas start from, so the offer makes the review alone and is accepted.
#[tokio::test]
async fn an_offer_cut_to_a_record_s_limit_keeps_the_reads_the_head_s_pass_starts_from() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let read = (3, MAX_NAMED_REVIEWERS);
    let (cold, anchors, readers) = cold_after_an_amend_and_a_fix_many_read(&h, read).await;
    let mut unreviewed = naming(&h, &cold, &[]).await;
    unreviewed.as_object_mut().unwrap().remove("review");

    let told = refusal(precheck(&h, &cold, unreviewed.clone()).await);
    let (review, names) = offered(&told);
    assert_eq!(names.len(), MAX_NAMED_REVIEWERS, "{told}");
    let named = |agent: &AetherAgentId| names.iter().any(|name| name == agent.as_str());
    assert!(readers.iter().any(named), "a reader of the head: {told}");
    assert!(
        anchors.iter().all(named),
        "every whole-change reader: {told}"
    );

    unreviewed["review"] = json!(review);
    let accepted = precheck(&h, &cold, unreviewed.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, unreviewed).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let by = recorded(&h, &cold).await;
    assert!(
        anchors.iter().all(|one| by.contains(&one.to_string())),
        "{by:?}"
    );
}
