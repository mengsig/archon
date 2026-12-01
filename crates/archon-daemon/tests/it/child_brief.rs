//! A child delegated beneath a running stage's lead is sent its item's request
//! verbatim the moment Archon sees it created, unless it already holds it.

use std::collections::HashMap;
use std::sync::Arc;

use crate::common;

use archon_aether::AetherEvent;
use archon_aether::events::EventKind;
use archon_aether::fake::{self, FakeAether, Scripted};
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::notify::{FeedEntry, NotificationKind};
use archon_daemon::pump;
use archon_pipeline::child_brief::{BRIEF_BEGIN, BRIEF_END, REVIEWER_ORDER};
use common::Harness;
use serde_json::{Value, json};

/// What the fake Aether holds of each child: role, instructions, objective.
type Held = HashMap<String, (&'static str, String, String)>;

/// Answer `get_agent` and `get_task` for the children in `held`.
fn hold_children(aether: &FakeAether, held: Held) {
    let held = Arc::new(held);
    let agents = Arc::clone(&held);
    aether.set_responder(
        "get_agent",
        Arc::new(move |frame: &Value| {
            let id = frame["id"].as_str().expect("agent id");
            let Some((role, instructions, _)) = agents.get(id) else {
                return Scripted::refuse("not_found", "no such agent");
            };
            let mut agent = fake::agent(id, Some(&format!("tsk_of_{id}")));
            agent["role"] = json!(role);
            agent["config"] = json!({"instructions": instructions, "effort": "medium"});
            Scripted::reply("agent", agent)
        }),
    );
    aether.set_responder(
        "get_task",
        Arc::new(move |frame: &Value| {
            let id = frame["id"].as_str().expect("task id");
            let owner = id.strip_prefix("tsk_of_").expect("a child's task");
            let (_, _, objective) = held.get(owner).expect("a held child");
            let mut task = fake::task(id, Some(owner), fake::FAKE_RUN, json!({"state": "active"}));
            task["objective"] = json!(objective);
            Scripted::reply("task", task)
        }),
    );
}

fn created(parent: &AetherAgentId, child: &AetherAgentId, seq: u64) -> AetherEvent {
    AetherEvent {
        seq,
        at: archon_core::now(),
        agent: Some(child.clone()),
        task: None,
        parent: Some(parent.clone()),
        run: None,
        kind: EventKind::AgentCreated {
            model: common::REVIEW_MODEL.parse().expect("model"),
            name: "child".into(),
        },
    }
}

fn notes_to(h: &Harness, agent: &AetherAgentId) -> Vec<String> {
    let notes = h.backend.notes().into_iter();
    notes
        .filter(|(to, _)| to == agent)
        .map(|(_, note)| note)
        .collect()
}

#[tokio::test]
async fn a_new_worker_and_reviewer_get_the_verbatim_request_and_a_holder_gets_none() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = h.enqueue("parser fix").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.clone().expect("a lead");
    let brief = h.item(&item.id).await.brief;
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let reviewer = h
        .backend
        .delegate_as(&lead, common::REVIEW_MODEL, "Reviewer");
    let holder = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let holding_reviewer = h
        .backend
        .delegate_as(&lead, common::REVIEW_MODEL, "reviewer");
    let summary = "Build the parser fix.".to_owned();
    let pasted = format!("Request:\n{brief}");
    hold_children(
        &aether,
        Held::from([
            (
                worker.to_string(),
                ("worker", String::new(), summary.clone()),
            ),
            (
                reviewer.to_string(),
                ("Reviewer", "read only".into(), summary.clone()),
            ),
            (
                holder.to_string(),
                ("worker", String::new(), pasted.clone()),
            ),
            (
                holding_reviewer.to_string(),
                ("reviewer", String::new(), pasted),
            ),
        ]),
    );
    let children = [&worker, &reviewer, &holder, &holding_reviewer];
    for (seq, child) in children.into_iter().enumerate() {
        let event = created(&lead, child, 10 + seq as u64);
        pump::handle_fleet_event(&h.ctx, &event)
            .await
            .expect("handled");
        // A replayed event sends nothing new.
        pump::handle_fleet_event(&h.ctx, &event)
            .await
            .expect("handled");
    }
    let block = format!("{BRIEF_BEGIN}\n{brief}\n{BRIEF_END}");
    let [to_worker] = notes_to(&h, &worker)
        .try_into()
        .expect("one note to the worker");
    assert!(to_worker.contains(&block), "{to_worker}");
    assert!(to_worker.contains(item.id.as_str()), "{to_worker}");
    assert!(!to_worker.contains(REVIEWER_ORDER), "{to_worker}");
    let [to_reviewer] = notes_to(&h, &reviewer)
        .try_into()
        .expect("one note to the reviewer");
    assert!(to_reviewer.contains(&block), "{to_reviewer}");
    assert!(to_reviewer.contains(REVIEWER_ORDER), "{to_reviewer}");
    assert!(
        notes_to(&h, &holder).is_empty(),
        "a child holding the request gets no copy"
    );
    let [order] = notes_to(&h, &holding_reviewer)
        .try_into()
        .expect("one note");
    assert!(order.contains(REVIEWER_ORDER), "{order}");
    assert!(
        !order.contains(BRIEF_BEGIN),
        "the request is not sent twice: {order}"
    );
}

#[tokio::test]
async fn a_live_child_whose_request_is_refused_is_reported() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = h.enqueue("refused note").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.clone().expect("a lead");
    let live = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let ended = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    h.backend.keep_live(&live);
    let held =
        |child: &AetherAgentId| (child.to_string(), ("worker", String::new(), String::new()));
    hold_children(&aether, Held::from([held(&live), held(&ended)]));
    for (seq, child) in [&live, &ended].into_iter().enumerate() {
        let refusal = ArchonError::Invalid("aether: payload refused".into());
        h.backend.fail_next_message(refusal);
        let event = created(&lead, child, 20 + seq as u64);
        pump::handle_fleet_event(&h.ctx, &event)
            .await
            .expect("handled");
    }
    let store = h.ctx.store.lock().await;
    let reported: Vec<String> = store
        .feed_after(0, 10_000)
        .unwrap()
        .into_iter()
        .filter_map(|entry| match entry.entry {
            FeedEntry::Notification(n) if n.kind == NotificationKind::Decision => Some(n.text),
            _ => None,
        })
        .filter(|text| text.contains("original request"))
        .collect();
    let [report] = reported
        .try_into()
        .expect("only the live child is reported");
    assert!(
        report.contains(live.as_str()) && report.contains(item.id.as_str()),
        "{report}"
    );
    assert!(report.contains("payload refused"), "{report}");
}

#[tokio::test]
async fn a_child_gone_before_it_is_read_is_sent_nothing() {
    let h = Harness::new().await;
    let _aether = common::connect_aether_for_delegations(&h).await;
    h.enqueue("short lived").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.clone().expect("a lead");
    let child = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    // The harness's Aether answers `get_agent` with not_found: the child ended.
    pump::handle_fleet_event(&h.ctx, &created(&lead, &child, 7))
        .await
        .expect("handled");
    assert!(notes_to(&h, &child).is_empty());
}
