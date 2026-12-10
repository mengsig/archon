//! What another's pause holds is spared: Aether's subtree pause takes it over
//! and names it in its answer, so Archon reads the tree before it asks. The
//! hard pause an older archond left is taken up by its shape alone.

use super::pause::{GLOBAL, entry, held, item_of, lift, pause, running_item};

use archon_core::aether_ids::AetherAgentId;
use archon_core::ports::{AgentTurn, TreePulse};
use archon_core::protocol::AgentHoldState;
use archon_daemon::executor::quota_wait;
use common::Harness;
use serde_json::json;

use crate::common;

const NOT_ARCHONS: &str = "a pause in Aether that is not Archon's";
const OLDER_ARCHOND: &str = "the hard pause of an archond before 1.7.2";

fn beneath(lead: &AetherAgentId, name: &str) -> AetherAgentId {
    AetherAgentId::parse(&format!("{lead}_{name}")).expect("an agent id")
}

/// `helper` runs beneath `lead`.
fn helper(h: &Harness, lead: &AetherAgentId, name: &str) -> AetherAgentId {
    let helper = beneath(lead, name);
    h.backend.add_helper(lead, &helper);
    helper
}

/// What `pause --hard` of an archond before 1.7.2 left in the store.
async fn older_hard_pause(h: &Harness) {
    let mut store = h.ctx.store.lock().await;
    let mut state = store.pause_state().unwrap();
    state.global = true;
    store.set_pause_state(&state).unwrap();
    store.kv_set("global_pause_hard", "1").unwrap();
}

fn sorted(mut agents: Vec<AetherAgentId>) -> Vec<AetherAgentId> {
    agents.sort();
    agents
}

/// A root someone paused alone is stamped by Archon's pause and named in
/// Aether's answer like one it paused: read first, it is never resumed.
#[tokio::test]
async fn a_root_another_paused_alone_is_never_resumed_by_archon() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "paused alone from the Aether CLI").await;
    h.backend.pause_outside_via(&lead, None);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    let stored = entry(&h, &lead).await.expect("on record");
    assert_eq!(stored["spared"], json!([lead]));
    let label = format!("item {}", item.id);
    assert_eq!(
        held(&h, &lead).await,
        Some((AgentHoldState::Paused, vec![label, NOT_ARCHONS.to_owned()]))
    );

    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert!(h.backend.resume_keys(&lead).is_empty(), "never resumed");
    assert_eq!(h.backend.paused(), vec![lead.clone()], "the other's holds");
    assert_eq!(entry(&h, &lead).await, None);
}

/// A helper someone paused alone and one a pause rooted above the tree holds
/// are spared: the lift resumes the rest one by one, never the whole tree.
#[tokio::test]
async fn helpers_another_paused_are_spared_and_the_rest_resumed_one_by_one() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "two helpers are held by others").await;
    let (alone, above) = (helper(&h, &lead, "alone"), helper(&h, &lead, "above"));
    let free = helper(&h, &lead, "free");
    h.backend.pause_outside_via(&alone, None);
    h.backend
        .pause_outside_via(&above, Some(&beneath(&lead, "node")));
    pause(&h, item_of(&item.id)).await.expect("item pause");
    assert_eq!(h.backend.paused().len(), 4, "the whole tree is held");
    let stored = entry(&h, &lead).await.expect("on record");
    assert_eq!(stored["spared"], json!([alone, above]));

    lift(&h, item_of(&item.id)).await.expect("item resume");
    for own in [&lead, &free] {
        let key = format!("archon:release:{lead}:2:{own}");
        assert_eq!(h.backend.resume_keys(own), vec![key], "resumed alone");
    }
    assert!(h.backend.resume_keys(&alone).is_empty());
    assert!(h.backend.resume_keys(&above).is_empty());
    assert_eq!(sorted(h.backend.paused()), sorted(vec![alone, above]));
    assert_eq!(entry(&h, &lead).await, None);
}

/// The older archond's pause is the lead's own subtree pause: what that holds
/// is taken up and resumed by the hard lift; any other pause is left alone.
#[tokio::test]
async fn an_older_hard_pause_takes_up_only_what_the_lead_s_own_pause_holds() {
    let h = Harness::new().await;
    let (_, _, lead) = running_item(&h, "paused by an older archond").await;
    let (own, alone) = (helper(&h, &lead, "own"), helper(&h, &lead, "alone"));
    let above = helper(&h, &lead, "above");
    h.backend.pause_outside(&lead, true);
    h.backend.pause_outside(&own, true);
    h.backend.pause_outside_via(&alone, None);
    h.backend
        .pause_outside_via(&above, Some(&beneath(&lead, "node")));
    older_hard_pause(&h).await;

    h.dispatch().await;
    let holds = ["hard global", NOT_ARCHONS, OLDER_ARCHOND].map(str::to_owned);
    assert_eq!(
        held(&h, &lead).await,
        Some((AgentHoldState::Paused, holds.to_vec()))
    );
    lift(&h, GLOBAL).await.expect("the operator lifts it");
    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "the lead alone");
    assert_eq!(h.backend.resume_keys(&own).len(), 1, "its helper alone");
    assert!(h.backend.resume_keys(&alone).is_empty());
    assert!(h.backend.resume_keys(&above).is_empty());
    assert_eq!(sorted(h.backend.paused()), sorted(vec![alone, above]));
    assert_eq!(entry(&h, &lead).await, None);
}

/// A quota hold recorded for the lead before the older pause was taken up
/// does not stand in for it: the lift still resumes the tree.
#[tokio::test]
async fn a_quota_hold_recorded_first_does_not_hide_the_older_hard_pause() {
    let h = Harness::new().await;
    let (_, stage, lead) = running_item(&h, "a spent reviewer crosses the upgrade").await;
    let reviewer = h.backend.delegate(&lead, common::REVIEW_MODEL);
    let spent = TreePulse {
        quota_blocked: true,
        ..Default::default()
    };
    h.backend.set_pulse(&reviewer, spent);
    h.backend.pause_outside(&lead, true);
    older_hard_pause(&h).await;
    {
        let mut store = h.ctx.store.lock().await;
        let due = archon_core::now() - chrono::Duration::minutes(4);
        let key = format!("quota_wait:{}:{reviewer}", stage.id);
        store.kv_set(&key, &due.to_rfc3339()).unwrap();
    }
    quota_wait::sweep_running(&h.ctx, archon_core::now())
        .await
        .expect("the quota sweep");
    let stored = entry(&h, &lead).await.expect("the hold is noted");
    assert_eq!(stored["quota"], true);
    assert!(stored["pending"].is_null(), "not taken up yet: {stored}");

    lift(&h, GLOBAL).await.expect("the operator lifts it");
    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "the tree is resumed");
    assert!(h.backend.paused().is_empty(), "no agent is left paused");
}

/// The older archond's pause outlives its lead: Aether refuses to pause an
/// ended root, and the lift still resumes the helpers it holds.
#[tokio::test]
async fn an_older_hard_pause_of_a_lead_that_ended_is_lifted_from_its_helpers() {
    let h = Harness::new().await;
    let (_, _, lead) = running_item(&h, "its lead ended under the older pause").await;
    let held_helper = helper(&h, &lead, "helper");
    h.backend.pause_outside(&lead, true);
    h.backend.pause_outside(&held_helper, true);
    older_hard_pause(&h).await;
    h.backend.set_turn(&lead, AgentTurn::Ended);

    lift(&h, GLOBAL).await.expect("the operator lifts it");
    assert_eq!(h.backend.pause_keys(&lead).len(), 1, "asked, and refused");
    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "the tree is resumed");
    assert!(!h.backend.paused().contains(&held_helper), "left paused");
    assert_eq!(entry(&h, &lead).await, None);
}

/// The older archond wrote its marker and never reached Aether: nothing is
/// paused, so the lift sends no resume and lifts no provider suspension.
#[tokio::test]
async fn an_older_marker_over_a_tree_nothing_paused_resumes_no_one() {
    let h = Harness::new().await;
    let (_, _, lead) = running_item(&h, "the older archond stopped early").await;
    let spent = helper(&h, &lead, "spent");
    h.backend.suspend(&spent);
    older_hard_pause(&h).await;
    h.backend.set_turn(&lead, AgentTurn::Ended);

    lift(&h, GLOBAL).await.expect("the operator lifts it");
    assert!(h.backend.resume_keys(&lead).is_empty(), "no resume is sent");
    assert!(h.backend.suspensions_lifted().is_empty());
    assert_eq!(entry(&h, &lead).await, None);
}

/// A pause Aether refused is asked again after its wait with the refusal
/// dropped first: applied with its answer lost, it is still released.
#[tokio::test]
async fn a_pause_applied_on_its_retry_with_the_answer_lost_is_still_released() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "refused, then paused unheard").await;
    h.backend.set_turn(&lead, AgentTurn::Ended);
    pause(&h, item_of(&item.id)).await.expect_err("refused");
    let key = format!("agent_hold:{lead}");
    {
        let mut store = h.ctx.store.lock().await;
        let mut stored = entry_of(&store.kv_get(&key).unwrap().expect("on record"));
        assert!(stored["pending"]["refused"].is_string(), "{stored}");
        stored["pending"]["asked"] = json!(archon_core::now() - chrono::Duration::seconds(62));
        store.kv_set(&key, &stored.to_string()).unwrap();
    }
    h.backend.set_turn(&lead, AgentTurn::Running);
    h.backend.lose_next_pause_reply();
    h.dispatch().await;
    assert_eq!(h.backend.paused(), vec![lead.clone()], "applied unheard");
    let stored = entry(&h, &lead).await.expect("still pending");
    assert!(stored["pending"]["refused"].is_null(), "{stored}");

    lift(&h, item_of(&item.id)).await.expect("item resume");
    let asked = h.backend.pause_keys(&lead);
    assert_eq!(asked.len(), 3, "{asked:?}");
    assert!(
        asked.iter().all(|key| *key == asked[0]),
        "one key: {asked:?}"
    );
    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "then released");
    assert!(h.backend.paused().is_empty());
}

fn entry_of(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).expect("an entry is JSON")
}
