//! Inbox items a running stage's agents leave unread are a stage health
//! warning in `get_item` and `status`.

use crate::common;

use archon_aether::fake::{FakeAether, Scripted, agent};
use archon_core::Timestamp;
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::protocol::{PauseTarget, Reply, Request, StageWarning};
use archon_core::queue::QueueState;
use archon_core::run::{StageOutcome, StageRun};
use common::{Harness, completed, verdict};
use serde_json::{Value, json};

async fn send(h: &Harness, agent: &AetherAgentId, kind: Value, at: Timestamp) {
    let mut wire = archon_aether::fake::event(Some(agent.as_str()), None, kind);
    wire["seq"] = json!(1);
    wire["at"] = json!(at);
    let event = archon_aether::events::parse_event(wire).unwrap();
    archon_daemon::pump::handle_fleet_event(&h.ctx, &event)
        .await
        .unwrap();
}

async fn deliver(h: &Harness, agent: &AetherAgentId, seq: u64, minutes_ago: i64) {
    let at = archon_core::now() - chrono::Duration::minutes(minutes_ago);
    let item = json!({
        "id": format!("inb_{seq}"), "agent_id": agent, "seq": seq, "delivered_at": at,
        "kind": {"kind": "task_result", "task_id": "tsk_1"},
    });
    send(
        h,
        agent,
        json!({"type": "inbox.delivered", "item": item}),
        at,
    )
    .await;
}

async fn delegate(h: &Harness, parent: &AetherAgentId, agent: &str) -> AetherAgentId {
    let model: archon_core::model::ModelRef = common::MODEL.parse().unwrap();
    let kind = json!({"type": "agent.created", "name": agent, "model": model});
    let mut wire = archon_aether::fake::event(Some(agent), None, kind);
    wire["parent_agent_id"] = json!(parent);
    wire["seq"] = json!(1);
    wire["at"] = json!(archon_core::now());
    let event = archon_aether::events::parse_event(wire).unwrap();
    archon_daemon::pump::handle_fleet_event(&h.ctx, &event)
        .await
        .unwrap();
    AetherAgentId::parse(agent).unwrap()
}

async fn item_warnings(h: &Harness, item: &QueueItemId) -> Vec<StageWarning> {
    match h
        .cli(Request::GetItem { item: item.clone() })
        .await
        .unwrap()
    {
        Reply::ItemDetail(detail) => detail.stage_warnings,
        other => panic!("item detail expected: {other:?}"),
    }
}

async fn status_warnings(h: &Harness) -> Vec<StageWarning> {
    match h.cli(Request::Status(Default::default())).await.unwrap() {
        Reply::Status(status) => status.stage_warnings,
        other => panic!("status expected: {other:?}"),
    }
}

fn passing(stage: &StageRun) -> StageOutcome {
    match stage.stage_id.as_str() {
        "review" => verdict(true),
        "ship" => StageOutcome::Completed {
            summary: "opened a pull request".into(),
            structured: Some(json!({"pr_url": "https://example.invalid/pr/1"})),
        },
        _ => completed("implemented"),
    }
}

async fn unread_keys(h: &Harness) -> usize {
    let store = h.ctx.store.lock().await;
    store.kv_prefix("inbox_unread_").unwrap().len()
}

fn answer_for_lead(fake: &FakeAether, lead: &AetherAgentId, status: Value) {
    let mut view = agent(lead.as_str(), Some("tsk_lead"));
    view["status"] = status;
    view["inbox_cursor"] = json!(0);
    fake.set_responder(
        "get_agent",
        std::sync::Arc::new(move |cmd| {
            if cmd["id"] == view["id"] {
                Scripted::reply("agent", view.clone())
            } else {
                Scripted::refuse("not_found", "unknown agent")
            }
        }),
    );
}

async fn lead_with_unread_reviews(
    status: Value,
    finished: u64,
) -> (Harness, FakeAether, AetherAgentId) {
    assert!(
        (1..=2).contains(&finished),
        "one or both reviewers finished"
    );
    let h = Harness::new().await;
    let fake = common::connect_aether_for_delegations(&h).await;
    h.enqueue("a build with two reviewers").await;
    h.dispatch().await;
    let lead = h.running().await.remove(0).aether_agent.unwrap();
    answer_for_lead(&fake, &lead, status);
    let mut children = Vec::new();
    let mut inbox = Vec::new();
    let at = archon_core::now() - chrono::Duration::minutes(1);
    for (seq, name) in [(1, "code"), (2, "qa")] {
        let child = delegate(&h, &lead, &format!("agt_reviewer_{name}")).await;
        let task = format!("tsk_review_{name}");
        let mut view = agent(child.as_str(), Some(&task));
        view["name"] = json!(format!("review-{name}"));
        view["parent"] = json!(lead);
        let state = if seq <= finished {
            "completed"
        } else {
            "running"
        };
        view["status"] = json!({"state": state});
        children.push(view);
        if seq > finished {
            continue;
        }
        let item = json!({
            "id": format!("inb_{seq}"), "agent_id": lead, "seq": seq, "delivered_at": at,
            "kind": {"kind": "task_completed", "agent": child, "task": task,
                     "result": {"summary": "reviewed", "artifacts": []}},
        });
        send(
            &h,
            &lead,
            json!({"type": "inbox.delivered", "item": item}),
            at,
        )
        .await;
        inbox.push(item);
    }
    fake.set_default("list_agents", Scripted::reply("agents", json!(children)));
    fake.set_default("get_inbox", Scripted::reply("inbox", json!(inbox)));
    fake.set_default("trigger", Scripted::ok());
    assert_eq!(
        inbox.len() as u64,
        finished,
        "only finished reviewers reported"
    );
    (h, fake, lead)
}

fn waiting_for_both_reviews() -> Value {
    json!({"state": "waiting", "condition": {"on": "all", "of": [
        {"on": "task", "id": "tsk_review_code"},
        {"on": "task", "id": "tsk_review_qa"}
    ]}})
}

#[tokio::test]
async fn stage_health_nudges_an_idle_lead_once_for_unread_reviews() {
    let waiting_on_inbox = json!({"state": "waiting", "condition": {"on": "inbox"}});
    for status in [waiting_on_inbox, waiting_for_both_reviews()] {
        let (h, fake, lead) = lead_with_unread_reviews(status, 2).await;
        h.dispatch().await;
        let nudges = fake.received_named("trigger");
        assert_eq!(nudges.len(), 1, "the next sweep wakes the lead");
        assert_eq!(nudges[0]["agent"], json!(lead));
        let note = nudges[0]["payload"]["note"].as_str().unwrap();
        assert!(
            note.contains("review-code") && note.contains("review-qa"),
            "{note}"
        );
        h.dispatch().await;
        assert_eq!(fake.received_named("trigger"), nudges, "no duplicate nudge");
    }
}

#[tokio::test]
async fn stage_health_retries_a_refused_nudge() {
    let (h, fake, lead) = lead_with_unread_reviews(waiting_for_both_reviews(), 2).await;
    fake.script("trigger", Scripted::refuse("busy", "try again"));
    retry_nudge(&h, &fake, &lead, false).await;
}

#[tokio::test]
async fn stage_health_retries_the_same_nudge_after_a_lost_reply() {
    let (h, fake, lead) = lead_with_unread_reviews(waiting_for_both_reviews(), 2).await;
    fake.script("trigger", Scripted::Hangup { notice: None });
    retry_nudge(&h, &fake, &lead, true).await;
}

#[tokio::test]
async fn stage_health_waits_out_an_archon_pause_before_sending_a_nudge() {
    for already_pending in [false, true] {
        let (h, fake, lead) = lead_with_unread_reviews(waiting_for_both_reviews(), 2).await;
        if already_pending {
            fake.script("trigger", Scripted::refuse("busy", "try again"));
            h.dispatch().await;
        }
        let attempts = usize::from(already_pending);
        assert_eq!(fake.received_named("trigger").len(), attempts);
        let stage = h.running().await.remove(0);
        assert_eq!(stage.aether_agent.as_ref(), Some(&lead));
        let item = h.ctx.store.lock().await.run(&stage.run).unwrap().item;
        let target = PauseTarget::Item { item };
        h.backend
            .fail_next_pause(ArchonError::Invalid("fixture refuses pause".into()));
        let refused = h.cli(Request::Pause(target.clone())).await;
        assert!(matches!(refused, Err(ArchonError::Unavailable(_))));

        h.dispatch().await;
        assert_eq!(
            fake.received_named("trigger").len(),
            attempts,
            "the pause is still in force"
        );
        h.cli(Request::Resume(target))
            .await
            .expect("lift the pause");
        h.dispatch().await;
        assert_eq!(
            fake.received_named("trigger").len(),
            attempts + 1,
            "the wake proceeds after the lift"
        );
    }
}

#[tokio::test]
async fn stage_health_nudges_for_a_partially_consumed_inbox_overflow() {
    nudge_from_overflow(None).await;
}

#[tokio::test]
async fn stage_health_nudges_for_a_legacy_inbox_overflow() {
    nudge_from_overflow(Some(67)).await;
}

#[tokio::test]
async fn stage_health_nudges_for_a_legacy_inbox_overflow_that_grew() {
    nudge_from_overflow(Some(132)).await;
}

async fn nudge_from_overflow(legacy_last: Option<u64>) {
    let status = waiting_for_both_reviews();
    let (h, fake, lead) = lead_with_unread_reviews(status.clone(), 2).await;
    for seq in 3..=65 {
        deliver(&h, &lead, seq, 1).await;
    }
    let at = archon_core::now() - chrono::Duration::minutes(1);
    let result = json!({
        "id": "inb_66", "agent_id": lead, "seq": 66, "delivered_at": at,
        "kind": {"kind": "task_completed", "agent": "agt_reviewer_qa", "task": "tsk_review_qa",
                 "result": {"summary": "reviewed", "artifacts": []}},
    });
    send(
        &h,
        &lead,
        json!({"type": "inbox.delivered", "item": result}),
        at,
    )
    .await;
    deliver(&h, &lead, 67, 1).await;
    send(
        &h,
        &lead,
        json!({"type": "inbox.consumed", "up_to": 65}),
        archon_core::now(),
    )
    .await;
    if let Some(last) = legacy_last {
        record_legacy_overflow(&h, &lead, last).await;
    }
    let mut view = agent(lead.as_str(), Some("tsk_lead"));
    view["status"] = status;
    view["inbox_cursor"] = json!(65);
    fake.script("get_agent", Scripted::reply("agent", view.clone()));
    fake.script("get_agent", Scripted::reply("agent", view));
    fake.set_default("get_inbox", Scripted::reply("inbox", json!([result])));

    h.dispatch().await;
    let nudges = fake.received_named("trigger");
    assert_eq!(nudges.len(), 1, "result 66 is still unread");
    assert_eq!(
        nudges[0]["idempotency_key"],
        format!("inbox-health:{lead}:66")
    );
    assert_eq!(
        unread_wake_record(&h, &lead).await["nudged_through"],
        json!(66)
    );
}

async fn record_legacy_overflow(h: &Harness, lead: &AetherAgentId, last: u64) {
    assert!([67, 132].contains(&last));
    for seq in 68..=last {
        deliver(h, lead, seq, 1).await;
    }
    let mut stored = unread_wake_record(h, lead).await;
    assert_eq!(stored["overflow"]["last"][0], json!(last));
    stored["overflow"]["first"][0] = json!(67);
    stored.as_object_mut().unwrap().remove("consumed_through");
    let mut store = h.ctx.store.lock().await;
    store
        .kv_set(&format!("inbox_unread_{lead}"), &stored.to_string())
        .unwrap();
}

#[tokio::test]
async fn stage_health_drops_a_refused_nudge_once_the_results_are_read() {
    let status = waiting_for_both_reviews();
    let (h, fake, lead) = lead_with_unread_reviews(status.clone(), 2).await;
    fake.script("trigger", Scripted::refuse("busy", "try again"));
    h.dispatch().await;
    assert_eq!(fake.received_named("trigger").len(), 1);

    deliver(&h, &lead, 3, 1).await;
    let mut view = agent(lead.as_str(), Some("tsk_lead"));
    view["status"] = status;
    view["inbox_cursor"] = json!(2);
    fake.script("get_agent", Scripted::reply("agent", view));
    fake.set_default("get_inbox", Scripted::reply("inbox", json!([])));

    h.dispatch().await;
    assert_eq!(fake.received_named("trigger").len(), 1);
    let unread = unread_wake_record(&h, &lead).await;
    assert_eq!(unread["pending"][0][0], json!(3));
    assert_eq!(unread["nudged_through"], json!(0));
    assert!(unread.get("pending_nudge").is_none());
}

async fn retry_nudge(h: &Harness, fake: &FakeAether, lead: &AetherAgentId, reconnect: bool) {
    h.dispatch().await;
    let first = fake.received_named("trigger");
    assert_eq!(first.len(), 1, "first trigger attempt");
    assert_eq!(first[0]["agent"], json!(lead));
    let unacknowledged = unread_wake_record(h, lead).await;

    if reconnect {
        let client = archon_aether::AetherClient::connect(&fake.endpoint())
            .await
            .unwrap();
        h.ctx
            .aether
            .replace(Some(std::sync::Arc::new(client)))
            .unwrap();
    }
    // A retry carries the saved intent, even when the original lookup changes.
    fake.set_default("get_inbox", Scripted::reply("inbox", json!([])));
    h.dispatch().await;
    let attempts = fake.received_named("trigger");
    assert_eq!(attempts.len(), 2, "the unacknowledged trigger is retried");
    for field in ["agent", "source", "idempotency_key", "payload"] {
        assert_eq!(attempts[0][field], attempts[1][field], "same {field}");
    }
    assert_eq!(unacknowledged["nudged_through"], json!(0));
    assert_eq!(
        unacknowledged["pending_nudge"]["key"],
        attempts[0]["idempotency_key"]
    );
    assert_eq!(
        unacknowledged["pending_nudge"]["payload"],
        attempts[0]["payload"]
    );
    let acknowledged = unread_wake_record(h, lead).await;
    assert_eq!(acknowledged["nudged_through"], json!(2));
    assert!(acknowledged.get("pending_nudge").is_none());
    h.dispatch().await;
    assert_eq!(fake.received_named("trigger"), attempts);
}

async fn unread_wake_record(h: &Harness, lead: &AetherAgentId) -> Value {
    let key = format!("inbox_unread_{lead}");
    let store = h.ctx.store.lock().await;
    let raw = store
        .kv_get(&key)
        .unwrap()
        .expect("unread results recorded");
    let record: Value = serde_json::from_str(&raw).unwrap();
    assert!(record["item"].is_string(), "{record}");
    assert!(record["pending"].is_array(), "{record}");
    record
}

#[tokio::test]
async fn stage_health_leaves_an_active_leads_unread_reviews_alone() {
    let (h, fake, _) = lead_with_unread_reviews(json!({"state": "running", "turn": 2}), 2).await;
    h.dispatch().await;
    assert!(fake.received_named("trigger").is_empty());
}

#[tokio::test]
async fn stage_health_leaves_a_lead_waiting_for_its_second_reviewer() {
    let (h, fake, _) = lead_with_unread_reviews(waiting_for_both_reviews(), 1).await;
    h.dispatch().await;
    assert_eq!(fake.received_named("get_inbox").len(), 1);
    assert!(
        fake.received_named("trigger").is_empty(),
        "the second review is still running"
    );
}

#[tokio::test]
async fn stage_health_rechecks_the_inbox_cursor_before_nudging() {
    let idle = json!({"state": "waiting", "condition": {"on": "inbox"}});
    let (h, fake, lead) = lead_with_unread_reviews(idle.clone(), 2).await;
    let mut view = agent(lead.as_str(), Some("tsk_lead"));
    view["status"] = idle;
    view["inbox_cursor"] = json!(0);
    fake.script("get_agent", Scripted::reply("agent", view.clone()));
    view["inbox_cursor"] = json!(2);
    fake.script("get_agent", Scripted::reply("agent", view));

    h.dispatch().await;
    assert_eq!(fake.received_named("get_inbox").len(), 1);
    assert!(
        fake.received_named("trigger").is_empty(),
        "Aether already read both results"
    );
}

/// A lead whose children finished but who never took their results warns,
/// with its stage, until it reads them; a fresh item does not.
#[tokio::test]
async fn an_inbox_item_left_unread_past_the_threshold_warns_until_it_is_taken() {
    let h = Harness::new().await;
    let _aether = common::connect_aether_for_delegations(&h).await;
    let item = h.enqueue("a lead that stopped reading").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let stage_agent = stage.aether_agent.clone().unwrap();
    let lead = delegate(&h, &stage_agent, "agt_inbox_lead").await;
    deliver(&h, &lead, 1, 20).await;
    deliver(&h, &lead, 1, 20).await;
    deliver(&h, &lead, 2, 18).await;
    deliver(&h, &stage_agent, 1, 1).await;

    let warnings = item_warnings(&h, &item.id).await;
    assert_eq!(
        warnings.len(),
        1,
        "the stage agent's item is fresh: {warnings:?}"
    );
    let warning = &warnings[0];
    assert_eq!(
        (&warning.agent, &warning.stage, warning.unread),
        (&lead, &stage.id, 2),
        "a replayed delivery counts once"
    );
    assert_eq!(warning.stage_id, stage.stage_id);
    assert!(
        warning.describe().contains("may have died"),
        "{}",
        warning.describe()
    );
    assert_eq!(status_warnings(&h).await, warnings, "status shows the same");

    send(
        &h,
        &lead,
        json!({"type": "inbox.consumed", "up_to": 1}),
        archon_core::now(),
    )
    .await;
    assert_eq!(item_warnings(&h, &item.id).await[0].unread, 1);
    send(
        &h,
        &lead,
        json!({"type": "inbox.consumed", "up_to": 2}),
        archon_core::now(),
    )
    .await;
    assert!(item_warnings(&h, &item.id).await.is_empty());
    assert!(status_warnings(&h).await.is_empty());
}

/// An agent that ended, or a stage that is no longer running, has nobody
/// left to read its inbox, so neither warns.
#[tokio::test]
async fn an_ended_agent_or_a_settled_stage_does_not_warn() {
    let h = Harness::new().await;
    let _aether = common::connect_aether_for_delegations(&h).await;
    let item = h.enqueue("ended agents").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let stage_agent = stage.aether_agent.clone().unwrap();
    let lead = delegate(&h, &stage_agent, "agt_inbox_ended").await;
    deliver(&h, &lead, 1, 30).await;
    deliver(&h, &stage_agent, 1, 30).await;
    assert_eq!(item_warnings(&h, &item.id).await.len(), 2);

    send(
        &h,
        &lead,
        json!({"type": "agent.completed"}),
        archon_core::now(),
    )
    .await;
    let left = item_warnings(&h, &item.id).await;
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].agent, stage_agent);

    h.settle_running(passing).await;
    assert!(
        h.running().await.iter().all(|s| s.id != stage.id),
        "the stage settled"
    );
    assert!(item_warnings(&h, &item.id).await.is_empty());
    assert!(status_warnings(&h).await.is_empty());
}

/// What an agent of a finished item left unread goes with the next prune.
#[tokio::test]
async fn a_finished_items_unread_inboxes_are_pruned() {
    let h = Harness::new().await;
    let item = h.enqueue("finished with mail").await;
    h.dispatch().await;
    let stage_agent = h.running().await.remove(0).aether_agent.unwrap();
    deliver(&h, &stage_agent, 1, 30).await;
    for _ in ["implement", "review", "ship"] {
        h.settle_running(passing).await;
        h.dispatch().await;
    }
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert_eq!(unread_keys(&h).await, 1, "kept until pruned");
    assert!(status_warnings(&h).await.is_empty(), "no stage runs");

    let pruned = archon_daemon::prune::prune_once(&h.ctx, archon_core::now())
        .await
        .unwrap();
    assert_eq!(pruned.unread_inboxes, 1, "{pruned:?}");
    assert_eq!(unread_keys(&h).await, 0);
}

/// Past the items kept one by one, the rest are still counted, and taking
/// only the kept ones leaves them warning.
#[tokio::test]
async fn items_past_the_kept_ones_still_warn_once_the_kept_ones_are_taken() {
    let h = Harness::new().await;
    let item = h.enqueue("a flooded inbox").await;
    h.dispatch().await;
    let stage_agent = h.running().await.remove(0).aether_agent.unwrap();
    for seq in 1..=66 {
        deliver(&h, &stage_agent, seq, 20).await;
    }
    deliver(&h, &stage_agent, 65, 20).await;
    assert_eq!(
        item_warnings(&h, &item.id).await[0].unread,
        66,
        "a replay counts once"
    );

    let consumed = |up_to: u64| json!({"type": "inbox.consumed", "up_to": up_to});
    send(&h, &stage_agent, consumed(64), archon_core::now()).await;
    let left = item_warnings(&h, &item.id).await;
    assert_eq!(left.len(), 1, "seq 65 and 66 are unread: {left:?}");
    assert_eq!(left[0].unread, 2);

    send(&h, &stage_agent, consumed(65), archon_core::now()).await;
    assert_eq!(item_warnings(&h, &item.id).await[0].unread, 1);
    send(&h, &stage_agent, consumed(66), archon_core::now()).await;
    assert!(item_warnings(&h, &item.id).await.is_empty());
    deliver(&h, &stage_agent, 65, 20).await;
    assert!(
        item_warnings(&h, &item.id).await.is_empty(),
        "a consumed delivery stays read"
    );
    assert_eq!(
        unread_keys(&h).await,
        1,
        "the cursor survives an empty inbox"
    );
    send(
        &h,
        &stage_agent,
        json!({"type": "agent.completed"}),
        archon_core::now(),
    )
    .await;
    assert_eq!(
        unread_keys(&h).await,
        0,
        "the record goes when the agent ends"
    );
}
