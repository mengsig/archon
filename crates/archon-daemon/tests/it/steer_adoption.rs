//! A steer or `update_item` that changes a running item's model plan says,
//! per changed key, whether the running attempt adopts it now or the stage's
//! next attempt does; a client that did not ask for that gets the item alone.

use crate::reviewer_plan::{BALANCED, FAST, draft, enqueue, harness};

use archon_core::config::Config;
use archon_core::model::Effort;
use archon_core::protocol::{
    Adoption, ClientFeatures, ItemPatch, PlanAdoption, Reply, Request, client_feature,
};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::steer::Steer;
use common::Harness;
use serde_json::json;

use crate::common;

fn adopted(key: &str, adoption: Adoption) -> PlanAdoption {
    PlanAdoption {
        key: key.to_owned(),
        adoption,
    }
}

/// A `direct` item with one reviewer, its `implement` stage running.
async fn implementing(h: &Harness) -> QueueItem {
    let plan = draft(json!({
        "implement": [{"model": BALANCED, "effort": "medium"}],
        "implement.review": [{"model": BALANCED, "effort": "low"}],
    }));
    let item = enqueue(h, plan, "review=standard").await.expect("enqueued");
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    item
}

/// The reply's item and adoption; an item reply adopts nothing.
fn steered(reply: Reply) -> (QueueItem, Vec<PlanAdoption>) {
    match reply {
        Reply::ItemSteered { item, adoption, .. } => (*item, adoption),
        Reply::Item(item) => (item, Vec::new()),
        other => panic!("a steer replies with its item: {other:?}"),
    }
}

#[tokio::test]
async fn a_steer_of_the_running_stage_is_adopted_now() {
    let h = harness(Config::default()).await;
    let item = implementing(&h).await;
    let asked = Steer {
        model: Some(FAST.parse().unwrap()),
        effort: Some(Effort::Low),
        ..Steer::default()
    };
    let request = Request::SteerItem {
        item: item.id.clone(),
        steer: asked,
    };
    let (steered, adoption) = steered(h.cli(request).await.expect("steered"));
    assert_eq!(adoption, [adopted("implement", Adoption::Now)]);
    assert_eq!(steered.model_plan.0["implement"][0].model.to_string(), FAST);
    assert_eq!(
        adoption[0].text(),
        "`implement`: the running attempt adopts it now"
    );
    let detail = match h
        .cli(Request::GetItem {
            item: item.id.clone(),
        })
        .await
    {
        Ok(Reply::ItemDetail(detail)) => detail,
        other => panic!("get_item replied {other:?}"),
    };
    let last = detail.steers.last().expect("the steer is recorded");
    assert!(
        last.what.contains("the running attempt adopts it now"),
        "{}",
        last.what
    );
}

#[tokio::test]
async fn an_update_says_which_keys_the_running_attempt_takes_and_which_wait() {
    let h = harness(Config::default()).await;
    let item = implementing(&h).await;
    let plan = draft(json!({
        "implement": [{"model": FAST, "effort": "low"}],
        "implement.review": [{"model": FAST, "effort": "low"}],
    }));
    let patch = ItemPatch {
        model_plan: Some(plan),
        ..ItemPatch::default()
    };
    let request = Request::UpdateItem {
        item: item.id.clone(),
        patch,
    };
    let (updated, adoption) = steered(h.cli(request).await.expect("updated"));
    assert_eq!(
        adoption,
        [
            adopted("implement", Adoption::Now),
            adopted("implement.review", Adoption::NextAttempt),
        ]
    );
    assert_eq!(
        adoption[1].text(),
        "`implement.review`: applies from the next attempt; the running attempt keeps its own"
    );
    assert_eq!(
        updated.model_plan.0["implement.review"][0]
            .model
            .to_string(),
        FAST
    );
}

#[tokio::test]
async fn a_client_that_did_not_ask_for_adoption_gets_the_item_alone() {
    let h = harness(Config::default()).await;
    let item = implementing(&h).await;
    let reply = Reply::ItemSteered {
        item: Box::new(item.clone()),
        adoption: vec![adopted("implement", Adoption::Now)],
        budgets_off: true,
    };
    let old = ClientFeatures::declared(&[client_feature::ENQUEUE_ADVICE.to_owned()]);
    assert_eq!(old.adapt_reply(reply.clone()), Reply::ItemBudgetsOff(item));
    let current = ClientFeatures::declared(&[client_feature::STEER_ADOPTION.to_owned()]);
    assert_eq!(current.adapt_reply(reply.clone()), reply);
}
