//! A steer or `update_item` that changes a running item's model plan says,
//! per changed key, whether the running attempt adopts it now or the stage's
//! next attempt does; a client that did not ask for that gets the item alone.

use crate::reviewer_plan::{BALANCED, FAST, draft, enqueue, harness};

use archon_core::config::Config;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::model::Effort;
use archon_core::protocol::{
    Adoption, ClientFeatures, ItemPatch, PlanAdoption, Reply, Request, client_feature,
};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::steer::{Steer, Then};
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

fn lower_effort() -> Steer {
    Steer {
        effort: Some(Effort::Low),
        ..Steer::default()
    }
}

async fn steer(h: &Harness, item: &QueueItem, asked: Steer) -> (QueueItem, Vec<PlanAdoption>) {
    let request = Request::SteerItem {
        item: item.id.clone(),
        steer: asked,
    };
    steered(h.cli(request).await.expect("steered"))
}

#[tokio::test]
async fn a_retune_aether_refuses_applies_from_the_next_attempt() {
    let h = harness(Config::default()).await;
    let item = implementing(&h).await;
    h.backend.fail_next_update(ArchonError::Invalid(
        "aether: model not allowed here".into(),
    ));
    let (_, adoption) = steer(&h, &item, lower_effort()).await;
    assert_eq!(adoption, [adopted("implement", Adoption::NextAttempt)]);
    let detail = match h
        .cli(Request::GetItem {
            item: item.id.clone(),
        })
        .await
    {
        Ok(Reply::ItemDetail(detail)) => detail,
        other => panic!("get_item replied {other:?}"),
    };
    let last = detail.steers.last().expect("the refusal is recorded");
    assert!(
        last.what.contains("Aether refused the live retune"),
        "{}",
        last.what
    );
    assert!(
        last.what.contains("applies from the next attempt"),
        "{}",
        last.what
    );
}

#[tokio::test]
async fn a_retune_of_an_attempt_the_steer_stops_applies_from_the_next_attempt() {
    let h = harness(Config::default()).await;
    let item = implementing(&h).await;
    let asked = Steer {
        abort: Some(Then::Retry),
        ..lower_effort()
    };
    let (_, adoption) = steer(&h, &item, asked).await;
    assert_eq!(adoption, [adopted("implement", Adoption::NextAttempt)]);
    assert!(
        h.backend.updates().is_empty(),
        "the stopped agent is not retuned"
    );
}

#[tokio::test]
async fn a_stage_a_steer_inserts_is_planned_for_its_first_attempt() {
    use crate::effort_sizing;
    let h = effort_sizing::harness(effort_sizing::raising()).await;
    let live = effort_sizing::enqueue(&h, "Add a button", &[]).await;
    h.dispatch().await;
    let request = Request::SteerItem {
        item: live.id.clone(),
        steer: effort_sizing::insert_verify(),
    };
    let (stored, adoption) = steered(h.orchestrator(request).await.expect("steered"));
    assert!(
        stored.model_plan.0.contains_key("verify"),
        "the stage is planned"
    );
    assert!(
        adoption.contains(&adopted("verify", Adoption::NextAttempt)),
        "{adoption:?}"
    );
}

#[tokio::test]
async fn a_refused_retune_whose_note_waits_still_applies_from_the_next_attempt() {
    let h = harness(Config::default()).await;
    let item = implementing(&h).await;
    h.backend.fail_next_update(ArchonError::Invalid(
        "aether: model not allowed here".into(),
    ));
    h.backend
        .fail_next_message(ArchonError::Unavailable("aether: link down".into()));
    let asked = Steer {
        note: Some("Keep the change small.".into()),
        ..lower_effort()
    };
    let (_, adoption) = steer(&h, &item, asked).await;
    assert_eq!(
        adoption,
        [adopted("implement", Adoption::NextAttempt)],
        "the owed note does not keep the refused model"
    );
    let updates = h.backend.updates().len();
    let request = Request::SteerItem {
        item: item.id.clone(),
        steer: Steer {
            note: Some("And keep the tests.".into()),
            ..Steer::default()
        },
    };
    h.cli(request).await.expect("a later note is delivered");
    assert_eq!(
        h.backend.updates().len(),
        updates,
        "the refused model is never asked for again"
    );
}

#[tokio::test]
async fn a_tags_update_that_resizes_a_running_item_says_its_keys_wait() {
    use crate::effort_sizing;
    let h = effort_sizing::harness(effort_sizing::raising()).await;
    let live = effort_sizing::enqueue(&h, "Add a button", &[]).await;
    h.dispatch().await;
    let patch = ItemPatch {
        tags: Some(vec!["risk:critical".into()]),
        ..ItemPatch::default()
    };
    let request = Request::UpdateItem {
        item: live.id.clone(),
        patch,
    };
    let (_, adoption) = steered(h.orchestrator(request).await.expect("updated"));
    assert_eq!(
        adoption,
        [
            adopted("review", Adoption::NextAttempt),
            adopted("ship", Adoption::NextAttempt),
        ],
        "the running implement keeps its sizing"
    );
    let detail = match h.cli(Request::GetItem { item: live.id }).await {
        Ok(Reply::ItemDetail(detail)) => detail,
        other => panic!("get_item replied {other:?}"),
    };
    let last = detail.steers.last().expect("the resize is recorded");
    assert!(
        last.what.contains(&adoption[0].text()) && last.what.contains(&adoption[1].text()),
        "the history says what the reply does: {}",
        last.what
    );
}

#[tokio::test]
async fn an_update_after_a_steer_is_measured_from_the_plan_it_found() {
    let h = harness(Config::default()).await;
    let item = implementing(&h).await;
    let asked = Steer {
        model: Some(FAST.parse().unwrap()),
        ..Steer::default()
    };
    steer(&h, &item, asked).await;
    let back = draft(json!({
        "implement": [{"model": BALANCED, "effort": "medium"}],
        "implement.review": [{"model": FAST, "effort": "low"}],
    }));
    let patch = ItemPatch {
        model_plan: Some(back),
        ..ItemPatch::default()
    };
    let request = Request::UpdateItem {
        item: item.id.clone(),
        patch,
    };
    let (_, adoption) = steered(h.cli(request).await.expect("updated"));
    assert_eq!(
        adoption,
        [
            adopted("implement", Adoption::Now),
            adopted("implement.review", Adoption::NextAttempt),
        ],
        "measured from the plan before this update"
    );
}

/// [`implementing`] with a $10 budget whose cap Aether enforces.
async fn implementing_capped(h: &Harness) -> QueueItem {
    let plan = draft(json!({
        "implement": [{"model": BALANCED, "effort": "medium"}],
        "implement.review": [{"model": BALANCED, "effort": "low"}],
    }));
    let item = enqueue(h, plan, "review=standard").await.expect("enqueued");
    let patch = ItemPatch {
        budget_usd: Some(10.0),
        ..ItemPatch::default()
    };
    let request = Request::UpdateItem {
        item: item.id.clone(),
        patch,
    };
    h.cli(request).await.expect("a budget");
    h.dispatch().await;
    let stage = h.running().await.pop().expect("implement runs");
    let key = format!("spawn_request:{}", stage.id);
    let mut spawn: serde_json::Value =
        serde_json::from_str(&h.kv(&key).await.expect("stored")).unwrap();
    assert_eq!(spawn["request"]["cost_budget_usd"], 10.0);
    spawn["request"]["aether_cost_budget"] = true.into();
    let raw = spawn.to_string();
    h.ctx.store.lock().await.kv_set(&key, &raw).unwrap();
    item
}

#[tokio::test]
async fn a_refused_retune_whose_budget_waits_still_applies_from_the_next_attempt() {
    let h = harness(Config::default()).await;
    let item = implementing_capped(&h).await;
    h.backend.fail_next_update(ArchonError::Invalid(
        "aether: model not allowed here".into(),
    ));
    h.backend
        .fail_next_update(ArchonError::Unavailable("aether: link down".into()));
    let asked = Steer {
        budget_usd: Some(20.0),
        ..lower_effort()
    };
    let (_, adoption) = steer(&h, &item, asked).await;
    assert_eq!(
        adoption,
        [adopted("implement", Adoption::NextAttempt)],
        "the owed budget does not keep the refused model"
    );
    let request = Request::SteerItem {
        item: item.id.clone(),
        steer: Steer {
            note: Some("Keep going.".into()),
            ..Steer::default()
        },
    };
    h.cli(request).await.expect("a later note is delivered");
    let models = h.backend.updates();
    assert!(
        models.iter().all(|(_, update)| update.choice.is_none()),
        "the refused model is never asked for again: {models:?}"
    );
    assert!(
        models
            .iter()
            .any(|(_, update)| update.cost_budget_usd.is_some()),
        "the budget is retried and arrives: {models:?}"
    );
}

#[tokio::test]
async fn an_update_does_not_claim_a_plan_change_made_while_it_waited() {
    let h = harness(Config::default()).await;
    let item = implementing(&h).await;
    let patch = ItemPatch {
        priority: Some(archon_core::queue::Priority::High),
        ..ItemPatch::default()
    };
    let request = Request::UpdateItem {
        item: item.id.clone(),
        patch,
    };
    let table = h.ctx.runs.lock().await;
    // As a catalog repair would, under the run table the update waits for.
    let repair = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let mut stored = h.item(&item.id).await;
        let reviewers = vec![common::choice(FAST, Effort::Low)];
        let plan = stored.model_plan.legacy_mut();
        plan.0.insert("implement.review".into(), reviewers);
        h.ctx
            .store
            .lock()
            .await
            .update_item(&stored)
            .expect("stored");
        drop(table);
    };
    let (reply, ()) = tokio::join!(h.cli(request), repair);
    let (updated, adoption) = steered(reply.expect("updated"));
    assert_eq!(
        updated.model_plan.0["implement.review"][0]
            .model
            .to_string(),
        FAST,
        "the repair is kept"
    );
    assert!(adoption.is_empty(), "not the update's change: {adoption:?}");
}

/// As a reroute would: once the steer's note is held at `gate`, store
/// `implement` of item `id` on another choice, then let the note through.
async fn reroute_while_held(h: &Harness, id: &QueueItemId, gate: &tokio::sync::Semaphore) {
    let held = async {
        while h.backend.messages_held() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    let waited = tokio::time::timeout(std::time::Duration::from_secs(10), held).await;
    waited.expect("the steer's note is held");
    let mut stored = h.item(id).await;
    assert!(
        matches!(stored.state, QueueState::Running { .. }),
        "{:?}",
        stored.state
    );
    let rerouted = vec![common::choice(BALANCED, Effort::High)];
    let plan = &mut stored.model_plan.legacy_mut().0;
    assert!(
        plan.insert("implement".into(), rerouted).is_some(),
        "implement is planned"
    );
    h.ctx
        .store
        .lock()
        .await
        .update_item(&stored)
        .expect("stored");
    gate.add_permits(1);
}

#[tokio::test]
async fn a_live_retune_a_later_writer_replaced_is_not_claimed_now() {
    let mut config = Config::default();
    config.models.effort_sizing = Some(false);
    let h = harness(config).await;
    let item = implementing(&h).await;
    let stage = h.running().await.pop().expect("implement runs");
    let agent = stage.aether_agent.expect("a running stage's agent");
    // The steer's note is the last thing it delivers before the update after it.
    let gate = h.backend.hold_next_message(&agent);
    let plan = draft(json!({
        "implement": [{"model": FAST, "effort": "low"}],
        "implement.review": [{"model": BALANCED, "effort": "low"}],
    }));
    let patch = ItemPatch {
        model_plan: Some(plan),
        brief_append: Some("Switch to the faster model.".into()),
        priority: Some(archon_core::queue::Priority::High),
        ..ItemPatch::default()
    };
    let request = Request::UpdateItem {
        item: item.id.clone(),
        patch,
    };
    let reroute = reroute_while_held(&h, &item.id, &gate);
    let (reply, ()) = tokio::join!(h.cli(request), reroute);
    let (updated, adoption) = steered(reply.expect("updated"));
    assert_eq!(
        h.running().await[0].current_choice().model.to_string(),
        FAST,
        "the running attempt took the steer's model"
    );
    assert_eq!(
        updated.model_plan.0["implement"][0].effort,
        Effort::High,
        "the later write is kept"
    );
    assert_eq!(
        adoption,
        [adopted("implement", Adoption::NextAttempt)],
        "the attempt runs the steer's choice, not the plan's"
    );
}
