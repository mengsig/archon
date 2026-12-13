//! Pause and resume races a gate review reproduced: lost and garbled answers,
//! a scope put back over an unanswered release, helpers born or left under
//! the pause, a retried resume and a decision taken under a pause.

use super::pause::{entry, held, item_of, lift, pause, pipeline, running_item, status};
use super::pause_owned::age_foreign;
use super::{ended_in_text, fail_stage, shift_hold, stage_now, unavailable};

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::AgentTurn;
use archon_core::protocol::AgentHoldState;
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

/// The subtree resume never reached Aether; the operator then paused the lead
/// alone while its helper stays under Archon's pause. The retry resumes the
/// helper alone: the whole-tree resume would lift the operator's pause.
#[tokio::test]
async fn an_undelivered_release_never_lifts_a_later_operator_pause() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its release never arrives").await;
    let helper = helper(&h, &lead, "busy");
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.fail_next_tree_resume(unavailable());
    lift(&h, item_of(&item.id)).await.expect_err("no answer");
    assert_eq!(h.backend.paused().len(), 2, "nothing was applied");

    h.backend.pause_outside_via(&lead, None);
    h.dispatch().await;
    assert_eq!(
        h.backend.paused(),
        vec![lead.clone()],
        "the operator's pause"
    );
    let whole = format!("archon:release:{lead}:2");
    assert_eq!(
        h.backend.resume_keys(&lead),
        vec![whole.clone()],
        "never sent again"
    );
    assert_eq!(
        h.backend.resume_keys(&helper),
        vec![format!("{whole}:{helper}")]
    );
    assert_eq!(entry(&h, &lead).await, None);
}

/// Another paused a helper; Archon paused the tree; the operator then paused
/// the lead alone. Archon's pause asked again a minute later spares the lead
/// too, so the lift leaves both pauses that are not Archon's.
#[tokio::test]
async fn a_pause_asked_again_keeps_a_later_operator_pause() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "paused by three hands").await;
    let theirs = helper(&h, &lead, "theirs");
    h.backend.pause_outside_via(&theirs, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.pause_outside_via(&lead, None);
    age_foreign(&h, &lead).await;
    h.dispatch().await;
    assert_eq!(h.backend.pause_keys(&lead).len(), 2, "asked again");

    lift(&h, item_of(&item.id)).await.expect("item resume");
    h.dispatch().await;
    let mut paused = h.backend.paused();
    paused.sort();
    assert_eq!(paused, vec![lead.clone(), theirs], "neither is Archon's");
    assert!(h.backend.resume_keys(&lead).is_empty(), "never resumed");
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
    // Both the release's read and the stopped lead's reread of its tree fail.
    let refuse = |h: &Harness| {
        h.backend.fail_next_tree_read(refused());
        h.backend.fail_next_tree_read(refused());
    };
    let (lead, helper) = stopped_lead_with_a_paused_helper(&h, refuse).await;
    assert!(h.backend.paused().contains(&helper), "still paused");
    let stored = entry(&h, &lead).await.expect("the release is kept");
    assert_eq!(stored["pending"]["op"], "release", "{stored}");
}

/// Aether applied the pause and always replays the same unreadable answer.
/// After a bounded replay, the tree shows what the lift must resume.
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
    h.dispatch().await;
    assert_eq!(h.backend.pause_keys(&lead), keys);
    assert!(h.backend.paused().is_empty(), "resumed");
    assert_eq!(entry(&h, &lead).await, None);
}

#[tokio::test]
async fn a_garbled_pause_receipt_switches_to_tree_reads_even_when_a_read_fails() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its garbled pause spared a helper").await;
    let helper = helper(&h, &lead, "theirs");
    h.backend.pause_outside_via(&helper, None);
    h.backend.garble_next_pause_reply();
    pause(&h, item_of(&item.id)).await.expect_err("unreadable");

    h.backend.fail_next_tree_read(unavailable());
    let blocked = lift(&h, item_of(&item.id)).await.expect_err("tree unread");
    assert!(blocked.to_string().contains("cannot check the tree"));
    assert_eq!(h.backend.pause_keys(&lead).len(), 2);

    h.dispatch().await;
    assert_eq!(
        h.backend.pause_keys(&lead).len(),
        2,
        "only the tree is read"
    );
    assert_eq!(h.backend.paused(), vec![helper], "the other pause stays");
    assert_eq!(entry(&h, &lead).await, None);
}

#[tokio::test]
async fn an_unconfirmed_garbled_release_surfaces_without_more_replays() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its release stays unreadable").await;
    pause(&h, item_of(&item.id)).await.expect("item pause");
    for _ in 0..2 {
        h.backend
            .fail_next_tree_resume(ArchonError::Protocol("unreadable release".into()));
    }
    lift(&h, item_of(&item.id)).await.expect_err("unreadable");
    let error = lift(&h, item_of(&item.id))
        .await
        .expect_err("pause still present");
    assert!(error.to_string().contains("operator action is needed"));
    h.dispatch().await;
    assert_eq!(h.backend.resume_keys(&lead).len(), 2);
    assert_eq!(h.backend.paused(), vec![lead.clone()]);

    h.backend.pause_outside(&lead, false);
    h.dispatch().await;
    assert_eq!(
        entry(&h, &lead).await,
        None,
        "the operator lifted the pause"
    );
    assert_eq!(h.backend.resume_keys(&lead).len(), 2);
}

#[tokio::test]
async fn a_garbled_release_can_wait_for_a_safe_subtree_resume() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its garbled release must wait").await;
    let helper = helper(&h, &lead, "running");
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend
        .fail_next_tree_resume(ArchonError::Protocol("unreadable release".into()));
    lift(&h, item_of(&item.id)).await.expect_err("unreadable");

    h.backend.set_turn(&lead, AgentTurn::Ended);
    h.backend.pause_outside(&helper, false);
    let waiting = lift(&h, item_of(&item.id))
        .await
        .expect_err("helper running");
    assert!(
        waiting
            .to_string()
            .contains("its lead ended under the pause")
    );
    let keys = h.backend.resume_keys(&lead);
    assert_eq!(
        keys.len(),
        1,
        "no subtree request while it would reach the helper"
    );

    h.backend.set_turn(&helper, AgentTurn::Ended);
    lift(&h, item_of(&item.id))
        .await
        .expect("the subtree can be resumed");
    assert_eq!(h.backend.resume_keys(&lead), vec![keys[0].clone(); 2]);
    assert!(h.backend.paused().is_empty(), "the lead's stamp is cleared");
    assert_eq!(entry(&h, &lead).await, None);
}

#[tokio::test]
async fn a_garbled_release_can_replan_when_a_helper_is_born() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its garbled release sees a new helper").await;
    let running = helper(&h, &lead, "running");
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend
        .fail_next_tree_resume(ArchonError::Protocol("unreadable release".into()));
    lift(&h, item_of(&item.id)).await.expect_err("unreadable");

    h.backend.pause_outside(&running, false);
    let born = AetherAgentId::parse(&format!("{lead}_born")).expect("an agent id");
    h.backend.delegate_at_resume(&lead, &born);
    lift(&h, item_of(&item.id))
        .await
        .expect("both paused members are released");
    assert!(h.backend.paused().is_empty(), "the new helper was released");
    assert_eq!(h.backend.resume_keys(&born).len(), 1);
    assert_eq!(entry(&h, &lead).await, None);
}

#[tokio::test]
async fn a_garbled_release_keeps_its_replay_when_the_tree_cannot_be_listed() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its release tree cannot be listed").await;
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend
        .fail_next_tree_resume(ArchonError::Protocol("unreadable release".into()));
    lift(&h, item_of(&item.id)).await.expect_err("unreadable");

    h.backend.fail_next_tree_read(ArchonError::Aether(
        "the agents beneath the lead could not be listed".into(),
    ));
    h.dispatch().await;
    let pending = entry(&h, &lead).await.expect("the release is owed");
    assert_eq!(pending["pending"]["receipt_recovery"], "replay");
    assert_eq!(pending["pending"]["refused"], json!(null), "{pending}");
    let keys = h.backend.resume_keys(&lead);
    assert_eq!(keys.len(), 1, "the failed read sent no resume");

    h.dispatch().await;
    assert_eq!(h.backend.resume_keys(&lead), vec![keys[0].clone(); 2]);
    assert!(h.backend.paused().is_empty(), "the tree read recovered");
    assert_eq!(entry(&h, &lead).await, None);
}

#[tokio::test]
async fn a_garbled_pause_refresh_keeps_its_replay_when_the_tree_is_unread() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its pause refresh tree cannot be found").await;
    let theirs = helper(&h, &lead, "theirs");
    h.backend.pause_outside_via(&theirs, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    age_foreign(&h, &lead).await;
    h.backend.garble_next_pause_reply();
    h.dispatch().await;

    h.backend
        .fail_next_tree_read(ArchonError::NotFound("the lead".into()));
    h.dispatch().await;
    let pending = entry(&h, &lead).await.expect("the refresh is owed");
    assert_eq!(pending["pending"]["receipt_recovery"], "replay");
    assert_eq!(pending["pending"]["refused"], json!(null), "{pending}");
    assert_eq!(
        h.backend.pause_keys(&lead).len(),
        2,
        "the failed read sent no pause"
    );

    lift(&h, item_of(&item.id)).await.expect("item resume");
    let keys = h.backend.pause_keys(&lead);
    assert_eq!(keys.len(), 3, "the lift replays the refresh only once");
    assert_eq!(keys[1], keys[2], "the refresh keeps its key");
    assert_eq!(h.backend.paused(), vec![theirs], "the helper stays spared");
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

/// A pipeline removed while paused, whose resume Aether left unanswered: the
/// retry still names it and asks the owed release again.
#[tokio::test]
async fn a_removed_pipeline_s_owed_release_is_retried() {
    let h = Harness::new().await;
    let (_, _, lead) = running_item(&h, "its pipeline is removed").await;
    pause(&h, pipeline()).await.expect("pipeline pause");
    std::fs::remove_dir_all(h.repo.join(".archon/pipelines").join(common::PIPELINE)).unwrap();
    h.backend.fail_next_tree_resume(unavailable());
    lift(&h, pipeline()).await.expect_err("no answer");

    lift(&h, pipeline())
        .await
        .expect("the owed release is asked again");
    assert!(h.backend.paused().is_empty(), "{:?}", h.backend.paused());
    assert_eq!(entry(&h, &lead).await, None);
}

/// A lift still owed is named beside a scope put in force since: the CLI's
/// retry of the first lift sees what it lifts.
#[tokio::test]
async fn an_owed_lift_shows_beside_a_scope_in_force() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "lifted, then paused by pipeline").await;
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.fail_next_tree_resume(unavailable());
    lift(&h, item_of(&item.id)).await.expect_err("no answer");
    h.backend.fail_next_tree_resume(unavailable());
    let paused = pause(&h, pipeline()).await;
    assert!(
        matches!(&paused, Err(ArchonError::Unavailable(why)) if why.contains("same key")),
        "the owed release is unanswered again: {paused:?}"
    );

    let (_, holds) = held(&h, &lead).await.expect("still held");
    let label = format!("item {}", item.id);
    assert_eq!(
        holds,
        vec![
            format!("a lifted pause ({label})"),
            format!("pipeline {}", common::PIPELINE)
        ]
    );
    let shown = status(&h).await.paused_agents;
    assert!(shown.iter().any(|agent| agent.held_by(&label)), "{shown:?}");
}

/// Archon's pause asked again a minute later gets no answer; the operator
/// then pauses the lead alone. The retry reads the tree again and spares the
/// lead, so the lift leaves the operator's pause.
#[tokio::test]
async fn an_unanswered_pause_asked_again_keeps_a_later_operator_pause() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its second pause is lost").await;
    let theirs = helper(&h, &lead, "theirs");
    h.backend.pause_outside_via(&theirs, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    age_foreign(&h, &lead).await;
    h.backend.fail_next_pause(unavailable());
    h.dispatch().await;
    h.backend.pause_outside_via(&lead, None);
    h.dispatch().await;
    let stored = entry(&h, &lead).await.expect("held");
    assert!(stored["pending"].is_null(), "answered: {stored}");

    lift(&h, item_of(&item.id)).await.expect("item resume");
    let mut paused = h.backend.paused();
    paused.sort();
    assert_eq!(paused, vec![lead.clone(), theirs], "neither is Archon's");
    assert!(h.backend.resume_keys(&lead).is_empty(), "never resumed");
}

/// A helper another's subtree pause took is later paused alone instead: the
/// pause asked again sees that, so once the tree ended no stale root of
/// another's keeps Archon's stamp on the lead.
#[tokio::test]
async fn a_helper_paused_alone_after_another_s_tree_pause_is_not_rooted() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its helper changes hands").await;
    let theirs = helper(&h, &lead, "theirs");
    let moved = helper(&h, &lead, "moved");
    h.backend.pause_outside_via(&theirs, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    let above = AetherAgentId::parse("agt_above").expect("an agent id");
    h.backend.pause_outside_via(&moved, Some(&above));
    age_foreign(&h, &lead).await;
    h.dispatch().await;
    let stored = entry(&h, &lead).await.expect("held");
    assert_eq!(stored["rooted"], json!([moved.to_string()]), "{stored}");

    h.backend.pause_outside_via(&moved, None);
    age_foreign(&h, &lead).await;
    h.dispatch().await;
    let stored = entry(&h, &lead).await.expect("held");
    assert_eq!(stored["rooted"], json!([]), "paused alone now: {stored}");
    h.backend.set_turn(&theirs, AgentTurn::Ended);
    h.backend.set_turn(&moved, AgentTurn::Ended);
    h.backend.kill(&lead);
    lift(&h, item_of(&item.id))
        .await
        .expect("the tree is resumed whole");
    assert_eq!(entry(&h, &lead).await, None);
}

/// An item pause left unanswered, its lift unable to confirm it, and a
/// pipeline pause that then does: the pause stands under the pipeline, and
/// status owes the item no lift.
#[tokio::test]
async fn a_pause_confirmed_under_a_new_scope_owes_no_earlier_lift() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "paused, lifted, paused by pipeline").await;
    h.backend.fail_next_pause(unavailable());
    pause(&h, item_of(&item.id)).await.expect_err("no answer");
    h.backend.fail_next_pause(unavailable());
    lift(&h, item_of(&item.id))
        .await
        .expect_err("the pause is not confirmed");
    pause(&h, pipeline()).await.expect("pipeline pause");

    lift(&h, item_of(&item.id))
        .await
        .expect("nothing owed for the item");
    let (_, holds) = held(&h, &lead).await.expect("held by the pipeline");
    assert_eq!(holds, vec![format!("pipeline {}", common::PIPELINE)]);
    assert_eq!(h.backend.paused(), vec![lead.clone()]);
}

/// A helper another's subtree pause held is paused alone instead; Archon's
/// pause asked again stamps it and its answer is lost. Once lead and helper
/// ended, the retry keeps no root of another's on the helper, so the tree is
/// resumed whole and no stamp is left on the lead.
#[tokio::test]
async fn a_lost_refresh_answer_restores_no_stale_root() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its refresh answer is lost").await;
    let moved = helper(&h, &lead, "moved");
    let above = AetherAgentId::parse("agt_above").expect("an agent id");
    h.backend.pause_outside_via(&moved, Some(&above));
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.pause_outside_via(&moved, None);
    age_foreign(&h, &lead).await;
    h.backend.lose_next_pause_reply();
    h.dispatch().await;
    let stored = entry(&h, &lead).await.expect("held");
    assert_eq!(stored["pending"]["rooted"], json!([]), "{stored}");

    h.backend.set_turn(&moved, AgentTurn::Ended);
    h.backend.set_turn(&lead, AgentTurn::Ended);
    lift(&h, item_of(&item.id))
        .await
        .expect("the tree is resumed whole");
    assert_eq!(entry(&h, &lead).await, None);
    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "the stamp is lifted");
}

/// The operator resumes a helper Archon spared; Archon's pause asked again
/// takes it and its answer is lost. The retry keeps it Archon's, so the lift
/// resumes it instead of leaving it paused.
#[tokio::test]
async fn a_lost_refresh_answer_keeps_a_helper_it_took() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its refresh takes the helper").await;
    let former = helper(&h, &lead, "former");
    h.backend.pause_outside_via(&former, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.pause_outside(&former, false);
    age_foreign(&h, &lead).await;
    h.backend.lose_next_pause_reply();
    h.dispatch().await;
    assert_eq!(h.backend.paused().len(), 2, "the refresh was applied");

    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert!(h.backend.paused().is_empty(), "nothing is left paused");
    assert_eq!(entry(&h, &lead).await, None);
}

/// The operator pauses the lead alone; Archon's pause asked again spares it,
/// is applied, and its answer is lost. The lift's retry cannot read the tree:
/// the step stays pending and the operator's pause is never lifted.
#[tokio::test]
async fn an_unread_tree_on_a_refresh_retry_keeps_the_operator_pause() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its retry cannot read the tree").await;
    let theirs = helper(&h, &lead, "theirs");
    h.backend.pause_outside_via(&theirs, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.pause_outside_via(&lead, None);
    age_foreign(&h, &lead).await;
    h.backend.lose_next_pause_reply();
    h.dispatch().await;

    h.backend.fail_next_tree_read(refused());
    lift(&h, item_of(&item.id))
        .await
        .expect_err("the retry is not settled");
    let stored = entry(&h, &lead).await.expect("still held");
    assert!(stored["pending"]["spared"].is_array(), "kept: {stored}");
    h.dispatch().await;
    let mut paused = h.backend.paused();
    paused.sort();
    assert_eq!(paused, vec![lead.clone(), theirs], "neither is Archon's");
    assert!(h.backend.resume_keys(&lead).is_empty(), "never resumed");
    assert_eq!(entry(&h, &lead).await, None);
}

/// Archon's pause asked again stamps the spared helper and its answer is
/// lost; the operator then resumes that helper. The retry replays an ask the
/// helper outlived, so the pause is asked anew at once and takes it before
/// Archon claims the whole tree.
#[tokio::test]
async fn a_lost_refresh_answer_never_claims_a_whole_hold() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its helper is resumed meanwhile").await;
    let theirs = helper(&h, &lead, "theirs");
    h.backend.pause_outside_via(&theirs, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    age_foreign(&h, &lead).await;
    h.backend.lose_next_pause_reply();
    h.dispatch().await;
    h.backend.pause_outside(&theirs, false);

    pause(&h, pipeline()).await.expect("pipeline pause");
    assert_eq!(h.backend.paused().len(), 2, "the helper is paused again");
    let stored = entry(&h, &lead).await.expect("held");
    assert!(stored["pending"].is_null(), "answered: {stored}");
    assert!(stored["foreign"].is_null(), "the whole tree: {stored}");
    lift(&h, pipeline()).await.expect("pipeline resume");
    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert!(h.backend.paused().is_empty(), "all of it was Archon's");
}

/// Archon's pause asked again never reaches Aether; the operator then resumes
/// the helper it spared. The retry is applied afresh and takes the helper, so
/// the lift resumes it instead of leaving it paused as another's.
#[tokio::test]
async fn an_undelivered_refresh_retry_owns_a_helper_resumed_meanwhile() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its refresh never arrives").await;
    let theirs = helper(&h, &lead, "theirs");
    h.backend.pause_outside_via(&theirs, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    age_foreign(&h, &lead).await;
    h.backend.fail_next_pause(unavailable());
    h.dispatch().await;
    h.backend.pause_outside(&theirs, false);
    h.dispatch().await;
    assert_eq!(h.backend.paused().len(), 2, "the retry took the helper");

    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert!(h.backend.paused().is_empty(), "nothing is left paused");
    assert_eq!(entry(&h, &lead).await, None);
}

/// Archon's first pause found the whole tree under another's, so it holds
/// nothing of its own. Once that pause is lifted, Archon's pause asked again
/// takes the tree and its answer is lost; the operator then resumes the
/// helper. The replayed answer is asked anew at once, which takes the helper.
#[tokio::test]
async fn a_lost_refresh_of_a_tree_held_by_another_never_claims_a_whole_hold() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "all of it was another's").await;
    let busy = helper(&h, &lead, "busy");
    h.backend.pause_outside(&lead, true);
    h.backend.pause_outside(&busy, true);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    let stored = entry(&h, &lead).await.expect("held");
    assert_eq!(
        stored["paused"],
        json!(false),
        "none of it Archon's: {stored}"
    );
    h.backend.pause_outside(&lead, false);
    h.backend.pause_outside(&busy, false);
    age_foreign(&h, &lead).await;
    h.backend.lose_next_pause_reply();
    h.dispatch().await;
    h.backend.pause_outside(&busy, false);

    pause(&h, pipeline()).await.expect("pipeline pause");
    assert_eq!(h.backend.paused().len(), 2, "the helper is paused again");
    let stored = entry(&h, &lead).await.expect("held");
    assert!(stored["pending"].is_null(), "answered: {stored}");
    assert!(stored["foreign"].is_null(), "the whole tree: {stored}");
}

/// Archon's pause asked again is applied and its answer lost; the retry
/// replays it with every member that can act paused. Nothing is asked anew,
/// so no fresh pause can write over one the operator makes meanwhile.
#[tokio::test]
async fn a_replayed_refresh_with_nothing_running_asks_nothing_anew() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its replay holds it all").await;
    let theirs = helper(&h, &lead, "theirs");
    h.backend.pause_outside_via(&theirs, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    age_foreign(&h, &lead).await;
    h.backend.lose_next_pause_reply();
    h.dispatch().await;
    h.dispatch().await;

    let mut keys = h.backend.pause_keys(&lead);
    keys.dedup();
    assert_eq!(keys.len(), 2, "the first pause and its refresh: {keys:?}");
    let stored = entry(&h, &lead).await.expect("held");
    assert!(stored["pending"].is_null(), "answered: {stored}");
    assert_eq!(stored["spared"], json!([theirs.to_string()]), "{stored}");
}

/// The replay of Archon's lost refresh leaves the helper the operator resumed
/// running, and the pause asked anew for it gets no answer either. The answer
/// to the replay stored that new step with it: status shows the lead being
/// paused, never paused, until a sweep takes the helper.
#[tokio::test]
async fn a_pause_asked_anew_for_a_running_helper_shows_as_being_paused() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its recheck is lost too").await;
    let theirs = helper(&h, &lead, "theirs");
    h.backend.pause_outside_via(&theirs, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    age_foreign(&h, &lead).await;
    h.backend.lose_next_pause_reply();
    h.dispatch().await;
    h.backend.pause_outside(&theirs, false);

    // A replay keeps this for the fresh ask that follows it.
    h.backend.lose_next_pause_reply();
    pause(&h, pipeline())
        .await
        .expect_err("the recheck is unanswered");
    let (state, _) = held(&h, &lead).await.expect("held");
    assert_eq!(state, AgentHoldState::Pausing);
    let mut keys = h.backend.pause_keys(&lead);
    keys.dedup();
    assert_eq!(keys.len(), 3, "first, refresh, asked anew: {keys:?}");
    let stored = entry(&h, &lead).await.expect("held");
    assert_eq!(stored["pending"]["key"], json!(keys[2]), "{stored}");
    h.dispatch().await;
    assert_eq!(h.backend.paused().len(), 2, "the helper is paused again");
}

/// Archon holds nothing of a tree another paused whole; once that pause is
/// lifted, Archon's pause asked again never reaches Aether, and the operator
/// then pauses the helper alone. The retry reads the tree again and spares
/// the helper, so the lift leaves the operator's pause.
#[tokio::test]
async fn an_undelivered_refresh_of_another_s_tree_keeps_a_later_operator_pause() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its refresh retry is fresh").await;
    let busy = helper(&h, &lead, "busy");
    h.backend.pause_outside(&lead, true);
    h.backend.pause_outside(&busy, true);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.pause_outside(&lead, false);
    h.backend.pause_outside(&busy, false);
    age_foreign(&h, &lead).await;
    h.backend.fail_next_pause(unavailable());
    h.dispatch().await;
    h.backend.pause_outside_via(&busy, None);
    h.dispatch().await;
    assert_eq!(h.backend.paused().len(), 2, "the retry was applied");

    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert_eq!(h.backend.paused(), vec![busy], "the operator's pause");
}

/// An item lift leaves Archon's lost refresh unanswered; a pipeline pause
/// then confirms it and asks anew for the helper the operator resumed, with
/// no answer. The item owes no lift any more: status drops it, and a
/// retried item resume succeeds once the pipeline's pause is answered.
#[tokio::test]
async fn a_settled_item_lift_is_not_owed_beside_a_pipeline_pause_asked_anew() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its lift is settled by a pipeline").await;
    let theirs = helper(&h, &lead, "theirs");
    h.backend.pause_outside_via(&theirs, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    age_foreign(&h, &lead).await;
    h.backend.lose_next_pause_reply();
    h.dispatch().await;
    h.backend.pause_outside(&theirs, false);
    h.backend.fail_next_pause(unavailable());
    lift(&h, item_of(&item.id)).await.expect_err("no answer");

    h.backend.lose_next_pause_reply();
    pause(&h, pipeline())
        .await
        .expect_err("the pause asked anew is unanswered");
    let (_, holds) = held(&h, &lead).await.expect("held");
    assert_eq!(holds, vec![format!("pipeline {}", common::PIPELINE)]);
    lift(&h, item_of(&item.id))
        .await
        .expect("nothing owed for the item");
    assert_eq!(h.backend.paused().len(), 2, "held by the pipeline");
}
