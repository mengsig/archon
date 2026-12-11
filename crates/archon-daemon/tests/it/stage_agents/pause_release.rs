//! How a pause is lifted from a tree that is no longer all paused by Archon:
//! a pause asked anew is settled first, a member not paused keeps its
//! provider suspension, a lead that ended under the pause wakes unpaused, and
//! a member that ended under another's subtree pause keeps that pause.

use super::pause::{GLOBAL, entry, held, item_of, lift, pause, running_item};
use super::{
    RECORD_PLEASE, REVIEWED, REVIEWED_TOML, agent, plan, resumed, task, text, unavailable,
};

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::{AgentBackend, AgentTurn};
use archon_core::protocol::AgentHoldState;
use common::Harness;
use serde_json::json;

use crate::common;

/// `helper` runs beneath `lead`.
fn helper(h: &Harness, lead: &AetherAgentId, name: &str) -> AetherAgentId {
    let helper = AetherAgentId::parse(&format!("{lead}_{name}")).expect("an agent id");
    h.backend.add_helper(lead, &helper);
    helper
}

/// A tree whose pause spares `theirs`, which another paused alone, with the
/// minute before the pause is asked anew already over.
async fn held_beside_another(h: &Harness, title: &str) -> (PausedTree, AetherAgentId) {
    let (item, _, lead) = running_item(h, title).await;
    let theirs = helper(h, &lead, "theirs");
    h.backend.pause_outside_via(&theirs, None);
    pause(h, item_of(&item.id)).await.expect("item pause");
    let key = format!("agent_hold:{lead}");
    let mut store = h.ctx.store.lock().await;
    let raw = store.kv_get(&key).unwrap().expect("the entry is stored");
    let mut stored: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(stored["spared"], json!([theirs]), "{stored}");
    stored["foreign"] = json!(archon_core::now() - chrono::Duration::seconds(61));
    store.kv_set(&key, &stored.to_string()).unwrap();
    let target = item_of(&item.id);
    (PausedTree { lead, target }, theirs)
}

struct PausedTree {
    lead: AetherAgentId,
    target: archon_core::protocol::PauseTarget,
}

/// The pause asked anew beside another's pause is applied with its answer
/// lost, then the last scope lifts: the release asks that pause again under
/// its key, takes its answer, and resumes the lead alone. Nothing panics.
#[tokio::test]
async fn a_lift_settles_a_pause_asked_anew_and_unanswered_before_it_resumes() {
    let h = Harness::new().await;
    let (tree, theirs) = held_beside_another(&h, "asked anew, unheard").await;
    let lead = &tree.lead;
    h.backend.lose_next_pause_reply();
    h.dispatch().await;
    let stored = entry(&h, lead).await.expect("on record");
    assert_eq!(
        stored["pending"]["op"], "pause",
        "still unanswered: {stored}"
    );
    assert_eq!(stored["paused"], true, "over a pause acknowledged before");

    lift(&h, tree.target).await.expect("item resume");
    let asked = h.backend.pause_keys(lead);
    assert_eq!(asked.len(), 3, "{asked:?}");
    assert_eq!(asked[1], asked[2], "asked again under its own key");
    let alone = format!("archon:release:{lead}:3:{lead}");
    assert_eq!(h.backend.resume_keys(lead), vec![alone], "the lead alone");
    assert!(h.backend.resume_keys(&theirs).is_empty(), "spared");
    assert_eq!(h.backend.paused(), vec![theirs], "the other's pause holds");
    assert_eq!(entry(&h, lead).await, None);
}

/// The same lift when the pause asked anew never reached Aether, and the
/// other let go of its member meanwhile: asked under its stored key it takes
/// that member, and the release resumes the tree, now all Archon's.
#[tokio::test]
async fn a_lift_asks_a_pause_that_never_reached_aether_and_resumes_what_it_took() {
    let h = Harness::new().await;
    let (tree, theirs) = held_beside_another(&h, "asked anew, never sent").await;
    let lead = &tree.lead;
    h.backend.pause_outside(&theirs, false);
    h.backend.fail_next_pause(unavailable());
    h.dispatch().await;
    assert_eq!(h.backend.paused(), vec![lead.clone()], "nothing applied");
    let stored = entry(&h, lead).await.expect("on record");
    assert_eq!(stored["pending"]["op"], "pause", "{stored}");

    lift(&h, tree.target).await.expect("item resume");
    let whole = format!("archon:release:{lead}:3");
    assert_eq!(h.backend.resume_keys(lead), vec![whole], "the whole tree");
    assert!(h.backend.paused().is_empty(), "what it took is resumed too");
    assert_eq!(entry(&h, lead).await, None);
}

/// Someone resumed one member alone inside the tree Archon paused, and its
/// provider is spent. Aether's subtree resume would lift that suspension, so
/// the lift resumes each member Archon holds paused alone.
#[tokio::test]
async fn a_member_that_is_not_paused_keeps_its_provider_suspension() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "one member was resumed alone").await;
    let (paused, spent) = (helper(&h, &lead, "paused"), helper(&h, &lead, "spent"));
    pause(&h, item_of(&item.id)).await.expect("item pause");
    assert_eq!(h.backend.paused().len(), 3, "the whole tree is held");
    assert_eq!(
        entry(&h, &lead).await.expect("on record")["spared"],
        json!([])
    );
    h.backend.pause_outside(&spent, false);
    h.backend.suspend(&spent);

    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert!(h.backend.suspensions_lifted().is_empty(), "left suspended");
    for own in [&lead, &paused] {
        let key = format!("archon:release:{lead}:2:{own}");
        assert_eq!(h.backend.resume_keys(own), vec![key], "resumed alone");
    }
    assert!(h.backend.resume_keys(&spent).is_empty());
    assert!(h.backend.paused().is_empty());
    assert_eq!(entry(&h, &lead).await, None);
}

/// The older archond's pause over a tree with one member resumed alone and
/// its provider spent, whose lead ended since: the paused helper is resumed
/// alone. Only a subtree resume clears the ended lead's stamp, so the release
/// stays open, and visible, until no member is left that can act unpaused.
#[tokio::test]
async fn an_ended_lead_s_stamp_waits_for_a_member_that_is_not_paused() {
    let h = Harness::new().await;
    let (_, _, lead) = running_item(&h, "a mixed tree crosses the upgrade").await;
    let (paused, spent) = (helper(&h, &lead, "paused"), helper(&h, &lead, "spent"));
    h.backend.pause_outside(&lead, true);
    h.backend.pause_outside(&paused, true);
    h.backend.suspend(&spent);
    {
        let mut store = h.ctx.store.lock().await;
        let mut state = store.pause_state().unwrap();
        state.global = true;
        store.set_pause_state(&state).unwrap();
        store.kv_set("global_pause_hard", "1").unwrap();
    }
    h.backend.set_turn(&lead, AgentTurn::Ended);

    let waits = lift(&h, GLOBAL)
        .await
        .expect_err("the lead's stamp is left");
    assert!(
        matches!(&waits, ArchonError::Unavailable(why) if why.contains("its lead ended under")),
        "{waits:?}"
    );
    assert!(h.backend.suspensions_lifted().is_empty(), "left suspended");
    assert_eq!(h.backend.resume_keys(&paused).len(), 1, "resumed alone");
    assert_eq!(h.backend.paused(), vec![lead.clone()], "the stamp is kept");
    let (state, _) = held(&h, &lead).await.expect("still on record");
    assert_eq!(state, AgentHoldState::Resuming);

    // Both helpers ran to their end: no member is left for the resume to reach.
    h.backend.set_turn(&paused, AgentTurn::Ended);
    h.dispatch().await;
    assert!(h.backend.resume_keys(&lead).is_empty(), "one can still act");
    h.backend.set_turn(&spent, AgentTurn::Ended);
    h.dispatch().await;
    let stamp = h.backend.resume_keys(&lead);
    assert_eq!(stamp.len(), 1, "one subtree resume: {stamp:?}");
    assert!(
        !stamp[0].ends_with(&lead.to_string()),
        "of the tree: {stamp:?}"
    );
    assert!(h.backend.paused().is_empty(), "the stamp is cleared");
    assert!(h.backend.suspensions_lifted().is_empty());
    assert_eq!(entry(&h, &lead).await, None);
}

/// The lead's turn ends between Archon's read of a tree with one member not
/// paused and the resume of the lead alone, which Aether refuses: the lead
/// keeps the stamp. The release reads the tree again instead of settling.
#[tokio::test]
async fn a_lead_that_ends_as_it_is_resumed_alone_keeps_the_release_open() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "the lead ends mid-release").await;
    let spent = helper(&h, &lead, "spent");
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.pause_outside(&spent, false);
    h.backend.suspend(&spent);
    h.backend.end_at_resume(&lead);

    let waits = lift(&h, item_of(&item.id))
        .await
        .expect_err("the lead's stamp is left");
    assert!(
        matches!(&waits, ArchonError::Unavailable(why) if why.contains("its lead ended under")),
        "{waits:?}"
    );
    assert_eq!(h.backend.paused(), vec![lead.clone()], "the stamp is kept");
    assert!(h.backend.suspensions_lifted().is_empty(), "left suspended");
    let (state, _) = held(&h, &lead).await.expect("still Archon's to lift");
    assert_eq!(state, AgentHoldState::Resuming);

    h.backend.set_turn(&spent, AgentTurn::Ended);
    h.dispatch().await;
    let whole = format!("archon:release:{lead}:2");
    let asked = vec![format!("{whole}:{lead}"), whole];
    assert_eq!(
        h.backend.resume_keys(&lead),
        asked,
        "refused alone, then whole"
    );
    assert!(h.backend.paused().is_empty(), "the stamp is cleared");
    assert_eq!(entry(&h, &lead).await, None);
}

/// A helper ended under a subtree pause someone else made at it, before
/// Archon paused the tree: Aether keeps that stamp, and Archon's pause writes
/// over it. It is spared like a live one, so when the lead ends too, no
/// resume of the tree clears it; the release waits for whoever paused it.
#[tokio::test]
async fn a_helper_that_ended_under_another_s_pause_keeps_its_stamp() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "an ended helper is another's").await;
    let theirs = helper(&h, &lead, "theirs");
    h.backend.pause_outside_via(&theirs, Some(&theirs));
    h.backend.set_turn(&theirs, AgentTurn::Ended);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    let stored = entry(&h, &lead).await.expect("on record");
    assert_eq!(stored["spared"], json!([theirs]), "{stored}");
    assert_eq!(
        stored["rooted"],
        json!([theirs]),
        "a subtree pause: {stored}"
    );
    h.backend.set_turn(&lead, AgentTurn::Ended);

    let waits = lift(&h, item_of(&item.id))
        .await
        .expect_err("another's stamp is in the way");
    assert!(
        matches!(&waits, ArchonError::Unavailable(why) if why.contains("its lead ended under")),
        "{waits:?}"
    );
    assert!(
        h.backend.resume_keys(&lead).is_empty(),
        "no resume of the tree"
    );
    let kept = vec![lead.clone(), theirs.clone()];
    assert_eq!(h.backend.paused(), kept, "both stamps are kept");

    // Whoever paused the helper resumes it: the tree is all Archon's now.
    h.backend.pause_outside(&theirs, false);
    h.dispatch().await;
    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "the tree's resume");
    assert!(h.backend.paused().is_empty(), "the lead's stamp is cleared");
    assert_eq!(entry(&h, &lead).await, None);
}

/// A helper another paused alone is spared, and Archon's pause stamps it.
/// Aether drops a pause of one agent alone when the agent ends, so once the
/// helper and the lead have both ended, with no read in between, that stamp
/// is Archon's to clear: the release resumes the tree instead of waiting on
/// a pause no one holds.
#[tokio::test]
async fn a_spared_helper_whose_own_pause_ended_with_it_does_not_hold_the_release() {
    let h = Harness::new().await;
    let (tree, theirs) = held_beside_another(&h, "a spared helper ends").await;
    let lead = &tree.lead;
    h.backend.set_turn(lead, AgentTurn::Ended);
    h.backend.set_turn(&theirs, AgentTurn::Ended);
    let ended = h.backend.tree_pause(lead).await.expect("the tree is read");
    assert_eq!(ended.stamped.len(), 2, "both keep the stamp: {ended:?}");

    lift(&h, tree.target).await.expect("item resume");
    assert_eq!(h.backend.resume_keys(lead).len(), 1, "the tree's resume");
    assert!(h.backend.paused().is_empty(), "no stamp is left");
    assert_eq!(entry(&h, lead).await, None);
}

/// A helper another paused alone ends under Archon's pause: the other's
/// pause ended with it, and the next read stops sparing it. Reopened, it comes
/// back under the stamp Archon's pause wrote, so the lift resumes it too.
#[tokio::test]
async fn a_spared_helper_that_ended_and_reopened_is_resumed_with_the_tree() {
    let h = Harness::new().await;
    let (tree, theirs) = held_beside_another(&h, "a spared helper reopens").await;
    let lead = &tree.lead;
    h.backend.set_turn(&theirs, AgentTurn::Ended);
    h.dispatch().await;
    let stored = entry(&h, lead).await.expect("on record");
    assert_eq!(stored["spared"], json!([]), "its pause is over: {stored}");
    assert_eq!(stored["pending"], json!(null), "{stored}");
    h.backend.set_turn(&theirs, AgentTurn::Running);
    let reopened = h.backend.tree_pause(lead).await.expect("the tree is read");
    assert_eq!(
        reopened.paused.len(),
        2,
        "under Archon's stamp: {reopened:?}"
    );

    lift(&h, tree.target).await.expect("item resume");
    assert_eq!(h.backend.resume_keys(lead).len(), 1, "the tree's resume");
    assert!(h.backend.paused().is_empty(), "the helper runs again");
    assert_eq!(entry(&h, lead).await, None);
}

/// Archon's own release, sent member by member, left its stamp on a helper
/// that had ended. The next pause of the tree does not take that stamp for
/// another's: when the lead ends under it, the tree is resumed whole.
#[tokio::test]
async fn a_stamp_archon_s_earlier_release_left_is_not_spared() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "paused twice").await;
    let (ended, resumed) = (helper(&h, &lead, "ended"), helper(&h, &lead, "resumed"));
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.set_turn(&ended, AgentTurn::Ended);
    h.backend.pause_outside(&resumed, false);
    lift(&h, item_of(&item.id)).await.expect("the lead alone");
    assert_eq!(h.backend.paused(), vec![ended.clone()], "its stamp is left");
    h.backend.set_turn(&resumed, AgentTurn::Ended);

    pause(&h, item_of(&item.id))
        .await
        .expect("item pause again");
    let stored = entry(&h, &lead).await.expect("on record");
    assert_eq!(stored["spared"], json!([]), "a leftover: {stored}");
    h.backend.set_turn(&lead, AgentTurn::Ended);

    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert!(h.backend.paused().is_empty(), "no stamp is left");
    assert_eq!(entry(&h, &lead).await, None);
}

/// Someone else's subtree pause of the lead holds the lead; Archon's pause
/// took only a helper that started since. When both have ended, the lead's
/// stamp is still the other's: no resume of the tree is sent, and the
/// release is done with nothing of Archon's left to lift.
#[tokio::test]
async fn another_s_pause_of_the_lead_keeps_its_stamp_when_all_ended() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "the lead is another's").await;
    let mine = helper(&h, &lead, "mine");
    h.backend.pause_outside(&lead, true);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    let stored = entry(&h, &lead).await.expect("on record");
    assert_eq!(stored["rooted"], json!([lead]), "{stored}");
    h.backend.set_turn(&lead, AgentTurn::Ended);
    h.backend.set_turn(&mine, AgentTurn::Ended);

    lift(&h, item_of(&item.id))
        .await
        .expect("nothing of Archon's");
    assert!(h.backend.resume_keys(&lead).is_empty(), "not their tree");
    let kept = vec![lead.clone(), mine];
    assert_eq!(h.backend.paused(), kept, "the other's stamp holds");
    assert_eq!(entry(&h, &lead).await, None);
}

/// The turn in flight when the pause came ends under it, so no member is
/// left that can act, and Aether keeps the pause on the ended lead for its
/// next wake. The lift still sends the subtree resume: the wake finds none.
#[tokio::test]
async fn a_lead_that_ended_under_the_pause_is_resumed_and_wakes_unpaused() {
    let h = Harness::new().await;
    h.add_pipeline(REVIEWED, REVIEWED_TOML);
    let item = (h.enqueue_in(REVIEWED, "ends under a pause", plan()).await).expect("enqueue");
    h.dispatch().await;
    let stage = h.running().await.pop().expect("its first stage");
    let lead = agent(&stage);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.backend.end_in_text(&task(&stage));
    h.settle_running(|_| text("I committed the greeting."))
        .await;
    let ended = h.backend.tree_pause(&lead).await.expect("the tree is read");
    assert!(
        ended.paused.is_empty() && ended.unpaused.is_empty(),
        "{ended:?}"
    );
    assert_eq!(ended.stamped.len(), 1, "the stamp is kept: {ended:?}");

    lift(&h, item_of(&item.id)).await.expect("item resume");
    let whole = format!("archon:release:{lead}:2");
    assert_eq!(
        h.backend.resume_keys(&lead),
        vec![whole],
        "the tree's resume"
    );
    assert_eq!(entry(&h, &lead).await, None);
    h.dispatch().await;
    resumed(&h, &stage, RECORD_PLEASE).await;
    let woken = h.backend.tree_pause(&lead).await.expect("the tree is read");
    assert_eq!(
        woken.unpaused,
        vec![lead],
        "woken, and not paused: {woken:?}"
    );
    assert!(h.backend.paused().is_empty());
}
