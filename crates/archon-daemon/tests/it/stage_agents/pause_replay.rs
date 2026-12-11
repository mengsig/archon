//! A scope put in force or lifted while a sweep replays Archon's lost pause:
//! the write that stores the replay's answer holds the scopes in force by then.

use super::pause::{entry, held, item_of, lift, pause, pipeline, running_item};
use super::pause_owned::age_foreign;
use super::{kv, unavailable, until_held};

use archon_core::aether_ids::AetherAgentId;
use archon_core::id::QueueItemId;
use archon_core::protocol::AgentHoldState;
use common::Harness;
use serde_json::{Value, json};

use crate::common;

/// How many polls of 2 ms a test waits for the daemon before it fails.
const POLLS: usize = 2_500;

/// `name` runs beneath `lead`, paused alone by someone other than Archon.
fn paused_helper(h: &Harness, lead: &AetherAgentId, name: &str) -> AetherAgentId {
    let helper = AetherAgentId::parse(&format!("{lead}_{name}")).expect("an agent id");
    h.backend.add_helper(lead, &helper);
    h.backend.pause_outside_via(&helper, None);
    helper
}

/// Archon's pause of `item`'s lead, asked again beside the helper another
/// paused, is applied and its answer lost; the operator then resumes that
/// helper. The entry keeps the refresh pending, to be replayed.
async fn lost_refresh(h: &Harness, title: &str) -> (QueueItemId, AetherAgentId) {
    let (item, _, lead) = running_item(h, title).await;
    let theirs = paused_helper(h, &lead, "theirs");
    pause(h, item_of(&item.id)).await.expect("item pause");
    age_foreign(h, &lead).await;
    h.backend.lose_next_pause_reply();
    h.dispatch().await;
    h.backend.pause_outside(&theirs, false);
    let stored = entry(h, &lead).await.expect("held");
    assert_eq!(stored["pending"]["op"], "pause", "{stored}");
    assert_eq!(stored["paused"], true, "{stored}");
    (item.id, lead)
}

/// Wait until the store holds `key` (`present`) or no longer does.
async fn until_kv(h: &Harness, key: &str, present: bool) {
    for _ in 0..POLLS {
        if kv(h, key).await.is_some() == present {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    panic!("{key} never became present={present}");
}

/// An item lift leaves Archon's lost refresh unanswered; a pipeline pause is
/// recorded while a sweep replays it. The replay's answer folds the pipeline
/// in: the pause asked anew stands under it, and the item owes no lift, so
/// its resume asks Aether nothing while that new pause is unanswered.
#[tokio::test]
async fn a_pipeline_pause_recorded_during_a_replay_settles_the_item_lift() {
    let h = Harness::new().await;
    let (item, lead) = lost_refresh(&h, "a pipeline pause lands mid-replay").await;
    h.backend.fail_next_pause(unavailable());
    lift(&h, item_of(&item)).await.expect_err("no answer");
    let stored = entry(&h, &lead).await.expect("owed");
    assert_eq!(stored["scopes"], json!([]), "{stored}");
    assert_eq!(
        stored["lifted"],
        json!([format!("item {item}")]),
        "{stored}"
    );

    let replay = h.backend.hold_next_pause();
    let scope = format!("pause_scope:pipeline:{}", common::PIPELINE);
    let driving = async {
        until_held(&h, 1).await;
        let asked_anew = h.backend.hold_next_pause();
        let recorded = async {
            until_kv(&h, &scope, true).await;
            replay.add_permits(1);
            until_held(&h, 2).await;
            let shown = held(&h, &lead).await.expect("held");
            // The pause asked anew, its retry by the pipeline pause, and one more.
            for _ in 0..3 {
                h.backend.fail_next_pause(unavailable());
            }
            asked_anew.add_permits(1);
            shown
        };
        tokio::join!(pause(&h, pipeline()), recorded)
    };
    let (_, (paused, (_, holds))) = tokio::join!(h.dispatch(), driving);
    paused.expect_err("the pause asked anew is unanswered");
    let label = format!("pipeline {}", common::PIPELINE);
    assert_eq!(holds, vec![label.clone()], "no item lift is owed");

    lift(&h, item_of(&item))
        .await
        .expect("nothing owed for the item");
    let (_, holds) = held(&h, &lead).await.expect("held by the pipeline");
    assert_eq!(holds, vec![label]);
    h.dispatch().await;
    h.dispatch().await;
    assert_eq!(h.backend.paused().len(), 2, "the pipeline holds the tree");
}

/// Hold the store from a sweep until it has stored the answer to the step
/// keyed `key`: what status shows then, before the sweep plans its next step.
async fn after_the_answer(h: &Harness, lead: &AetherAgentId, key: &Value) -> (Value, Value) {
    let entry_key = format!("agent_hold:{lead}");
    let mut store = h.ctx.store.lock().await;
    for _ in 0..50 {
        // Held across the yield: the sweep queues for the store behind it.
        tokio::task::yield_now().await;
        let raw = store.kv_get(&entry_key).expect("kv read");
        let stored: Value = serde_json::from_str(&raw.expect("held")).expect("JSON");
        if stored["pending"]["key"] != *key {
            let shown = tokio::time::timeout(std::time::Duration::from_secs(5), held(h, lead));
            let shown = shown.await.expect("status reads beside the writer");
            let shown = serde_json::to_value(shown).expect("JSON");
            return (stored, shown);
        }
        // Queued again before the sweep's next turn: it takes one step at most.
        drop(store);
        store = h.ctx.store.lock().await;
    }
    panic!("the sweep never stored its answer");
}

/// A sweep replays Archon's lost refresh while the operator lifts the item,
/// its last scope, with the lead running. The answer to the replay stores the
/// release it is owed in the same write: status read before the sweep plans
/// again shows the lead being resumed under the lifted pause, never paused.
#[tokio::test]
async fn a_last_scope_lifted_during_a_replay_shows_the_lead_being_resumed() {
    let h = Harness::new().await;
    let (item, lead) = lost_refresh(&h, "its last scope goes mid-replay").await;
    let stored = entry(&h, &lead).await.expect("held");
    assert_eq!(
        stored["scopes"],
        json!([format!("item {item}")]),
        "{stored}"
    );
    let key = stored["pending"]["key"].clone();

    let replay = h.backend.hold_next_pause();
    let scope = format!("pause_scope:item:{item}");
    let driving = async {
        until_held(&h, 1).await;
        let watching = async {
            until_kv(&h, &scope, false).await;
            replay.add_permits(1);
            after_the_answer(&h, &lead, &key).await
        };
        tokio::join!(lift(&h, item_of(&item)), watching)
    };
    let (_, (lifted, (answered, shown))) = tokio::join!(h.dispatch(), driving);
    let resuming = serde_json::to_value(AgentHoldState::Resuming).expect("JSON");
    let label = format!("a lifted pause (item {item})");
    assert_eq!(shown, json!([resuming, [label]]), "{answered}");
    assert_eq!(answered["pending"]["op"], "release", "{answered}");

    lifted.expect("item resume");
    assert!(h.backend.paused().is_empty(), "{:?}", h.backend.paused());
    assert_eq!(entry(&h, &lead).await, None);
}
