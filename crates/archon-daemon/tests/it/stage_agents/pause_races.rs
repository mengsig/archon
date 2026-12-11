//! Pause and resume races a gate review reproduced: lost and garbled answers,
//! a scope put back over an unanswered release, helpers born or left under
//! the pause, a retried resume and a decision taken under a pause.

use super::pause::{entry, held, item_of, lift, pause, running_item};
use super::{ended_in_text, fail_stage, shift_hold, stage_now, unavailable};

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::run::StageState;
use common::Harness;
use serde_json::json;

use crate::common;

/// `helper` runs beneath `lead`.
fn helper(h: &Harness, lead: &AetherAgentId, name: &str) -> AetherAgentId {
    let helper = AetherAgentId::parse(&format!("{lead}_{name}")).expect("an agent id");
    h.backend.add_helper(lead, &helper);
    helper
}

/// Aether refuses a resume as it does one of an ended agent.
fn refused() -> ArchonError {
    ArchonError::Invalid("aether: agent is cancelled and cannot be a resume target".into())
}

/// Move the stored step of `lead`'s entry a minute back, past its refusal wait.
async fn rewind_refusal(h: &Harness, lead: &AetherAgentId) {
    let key = format!("agent_hold:{lead}");
    let mut store = h.ctx.store.lock().await;
    let raw = store.kv_get(&key).unwrap().expect("the entry is stored");
    let mut stored: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(stored["pending"]["refused"].is_string(), "{stored}");
    stored["pending"]["asked"] = json!(archon_core::now() - chrono::Duration::seconds(61));
    store.kv_set(&key, &stored.to_string()).unwrap();
}

/// The subtree resume was applied and its answer lost; the operator then
/// paused the lead alone. The next sweep never resumes the lead alone: that
/// pause is not Archon's, and the operator's pause holds.
#[tokio::test]
async fn a_lost_release_answer_never_lifts_a_later_operator_pause() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its release answer is lost").await;
    let _helper = helper(&h, &lead, "busy");
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.lose_next_tree_resume_reply();
    lift(&h, item_of(&item.id)).await.expect_err("no answer");
    assert!(h.backend.paused().is_empty(), "the resume was applied");

    h.backend.pause_outside_via(&lead, None);
    h.dispatch().await;
    assert_eq!(
        h.backend.paused(),
        vec![lead.clone()],
        "the operator's pause"
    );
    let whole = format!("archon:release:{lead}:2");
    assert_eq!(h.backend.resume_keys(&lead), vec![whole], "sent once");
    assert_eq!(entry(&h, &lead).await, None);
}

/// A release Aether left unanswered, the item paused again and its lead
/// stopped: settling the release lets go of nothing a scope holds, and the
/// new pause is planned. Nothing panics.
#[tokio::test]
async fn a_pause_put_back_over_an_unanswered_release_of_a_stopped_lead_is_planned() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "paused, released, paused").await;
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.fail_next_tree_resume(unavailable());
    lift(&h, item_of(&item.id)).await.expect_err("no answer");
    h.backend.kill(&lead);
    h.backend.fail_next_tree_resume(refused());

    let again = pause(&h, item_of(&item.id)).await;
    assert!(
        matches!(&again, Err(ArchonError::Unavailable(why)) if why.contains("did not follow")),
        "the stopped lead cannot be paused: {again:?}"
    );
    let stored = entry(&h, &lead).await.expect("the scope holds it");
    assert_eq!(stored["pending"]["op"], "pause", "{stored}");
    assert_eq!(stored["scopes"], json!([format!("item {}", item.id)]));
    assert_eq!(stored["paused"], false, "the old release was settled");
}

/// A member-by-member release: the lead delegates a helper as its own
/// resume lands, born under the pause still rooted at it. The tree is read
/// again and that helper resumed too before the release is done.
#[tokio::test]
async fn a_helper_born_under_a_member_release_is_resumed_too() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "delegates while released").await;
    let spent = helper(&h, &lead, "spent");
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.pause_outside(&spent, false);
    let born = AetherAgentId::parse(&format!("{lead}_born")).expect("an agent id");
    h.backend.delegate_at_resume(&lead, &born);

    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert!(h.backend.paused().is_empty(), "{:?}", h.backend.paused());
    let key = format!("archon:release:{lead}:2:{born}");
    assert_eq!(h.backend.resume_keys(&born), vec![key]);
    assert_eq!(entry(&h, &lead).await, None);
}

/// A tree whose lead stopped under Archon's pause while `helper` still runs.
/// `refuse` has Aether refuse a step of the lift that follows.
async fn stopped_lead_with_a_paused_helper(
    h: &Harness,
    refuse: impl FnOnce(&Harness),
) -> (AetherAgentId, AetherAgentId) {
    let (item, _, lead) = running_item(h, "its lead stops under the pause").await;
    let helper = helper(h, &lead, "live");
    pause(h, item_of(&item.id)).await.expect("item pause");
    h.backend.kill(&lead);
    refuse(h);
    assert!(h.backend.paused().contains(&helper));
    lift(h, item_of(&item.id))
        .await
        .expect_err("the release is refused");
    (lead, helper)
}

/// The subtree resume of a stopped lead is refused while a helper of it is
/// still paused: the release is kept, never dropped on the lead's state alone,
/// and asked again once the refusal's wait is over.
#[tokio::test]
async fn a_refused_release_of_a_stopped_lead_keeps_its_paused_helper_owned() {
    let h = Harness::new().await;
    let refuse = |h: &Harness| h.backend.fail_next_tree_resume(refused());
    let (lead, helper) = stopped_lead_with_a_paused_helper(&h, refuse).await;
    assert!(h.backend.paused().contains(&helper), "still paused");
    let stored = entry(&h, &lead).await.expect("the release is kept");
    assert_eq!(stored["pending"]["op"], "release", "{stored}");

    rewind_refusal(&h, &lead).await;
    h.dispatch().await;
    assert!(!h.backend.paused().contains(&helper), "resumed at last");
    assert_eq!(entry(&h, &lead).await, None);
}

/// The same with the tree read refused: an inconclusive read keeps the release.
#[tokio::test]
async fn a_refused_tree_read_of_a_stopped_lead_keeps_the_release() {
    let h = Harness::new().await;
    let refuse = |h: &Harness| h.backend.fail_next_tree_read(refused());
    let (lead, helper) = stopped_lead_with_a_paused_helper(&h, refuse).await;
    assert!(h.backend.paused().contains(&helper), "still paused");
    let stored = entry(&h, &lead).await.expect("the release is kept");
    assert_eq!(stored["pending"]["op"], "release", "{stored}");
}

/// Aether applied the pause and its answer did not decode: the pause stays
/// Archon's, asked again under its key, and the lift resumes the tree.
#[tokio::test]
async fn a_pause_with_a_garbled_answer_is_still_released() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its pause answer is garbled").await;
    h.backend.garble_next_pause_reply();
    pause(&h, item_of(&item.id)).await.expect_err("unreadable");
    assert_eq!(h.backend.paused(), vec![lead.clone()], "Aether holds it");

    lift(&h, item_of(&item.id)).await.expect("item resume");
    let keys = h.backend.pause_keys(&lead);
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert_eq!(keys[0], keys[1], "asked again under its key");
    assert!(h.backend.paused().is_empty(), "resumed");
    assert_eq!(entry(&h, &lead).await, None);
}

/// A resume whose release Aether left unanswered is retried by the next
/// resume of the same scope, which reports it until Aether answers.
#[tokio::test]
async fn a_retried_resume_asks_again_what_the_first_left_owed() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "resumed twice").await;
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.fail_next_tree_resume(unavailable());
    lift(&h, item_of(&item.id)).await.expect_err("no answer");
    let (_, holds) = held(&h, &lead).await.expect("still on record");
    assert_eq!(holds, vec![format!("a lifted pause (item {})", item.id)]);

    h.backend.fail_next_tree_resume(unavailable());
    let again = lift(&h, item_of(&item.id)).await;
    assert!(
        matches!(&again, Err(ArchonError::Unavailable(why)) if why.contains("is resumed, but")),
        "still owed: {again:?}"
    );
    assert_eq!(h.backend.paused(), vec![lead.clone()]);
    lift(&h, item_of(&item.id)).await.expect("answered at last");
    assert!(h.backend.paused().is_empty());
    assert_eq!(entry(&h, &lead).await, None);
}

/// A fail decision taken while a pause holds a stage past its old decision
/// time is in time: the paused clock has not run out, and the reason stays.
#[tokio::test]
async fn a_fail_decision_under_a_pause_keeps_its_reason() {
    let h = Harness::new().await;
    let (item, stage) = ended_in_text(&h).await;
    pause(&h, item_of(&item.id))
        .await
        .expect_err("an ended turn has nothing running to pause");
    shift_hold(&h, &stage, chrono::Duration::minutes(-1)).await;
    let reason = "the operator stops this attempt";
    fail_stage(&h, &stage, reason).await.expect("fail_stage");
    let StageState::Failed { error } = stage_now(&h, &stage).await.state else {
        panic!("fail_stage fails the stage");
    };
    assert!(
        error.contains(reason) && !error.contains("no resume or fail decision came"),
        "{error}"
    );
}
