//! A lead's create carrying its preamble, retried against an Aether that lost
//! `child_preamble`: the lead it left is recovered, a create Aether never saw
//! goes out without it, and one that may still land holds the stage, warned,
//! until it does. A child is trusted to carry its lead's preamble only while
//! Archon holds the connection its lead's create went out and was answered
//! on, to an Aether with the feature; any other child is sent the note.

use archon_aether::client::AetherClient;
use archon_core::config::HostContext;
use archon_core::id::StageRunId;
use archon_core::ports::SpawnRequest;
use archon_core::run::StageState;

use super::*;

/// Link to `aether` anew, with or without `child_preamble`; the backend
/// creates as an Aether so linked does.
async fn reconnect(h: &Harness, aether: &FakeAether, preamble: bool) {
    let features = match preamble {
        true => vec![CHILD_PREAMBLE_FEATURE.to_owned()],
        false => Vec::new(),
    };
    aether.set_features(features);
    h.backend.set_child_preamble_supported(preamble);
    let client = AetherClient::connect(&aether.endpoint())
        .await
        .expect("reconnects");
    h.ctx
        .aether
        .replace(Some(Arc::new(client)))
        .expect("linked");
}

/// A worker and a reviewer `lead` delegates: the worker is sent nothing, as
/// the lead's preamble carries `item`'s request, and the reviewer its order.
async fn assert_briefed_by_preamble(
    h: &Harness,
    aether: &FakeAether,
    item: &QueueItem,
    lead: &AetherAgentId,
) {
    let worker = h.backend.delegate_as(lead, common::REVIEW_MODEL, "worker");
    let reviewer = h
        .backend
        .delegate_as(lead, common::REVIEW_MODEL, "reviewer");
    let children = [held(&worker, "worker"), held(&reviewer, "reviewer")];
    hold_children(aether, Held::from(children));
    handle(h, &created(lead, &worker, 100)).await;
    handle(h, &created(lead, &reviewer, 101)).await;
    assert!(notes_to(h, &worker).is_empty(), "the preamble carries it");
    let [order] = notes_to(h, &reviewer).try_into().expect("the order alone");
    assert_eq!(
        order,
        reviewer_order_note(item.id.as_str(), ReviewerOrder::Probes)
    );
}

/// A worker `lead` delegates while Aether lacks `child_preamble`: that Aether
/// prepends no preamble, so the worker is sent `item`'s request as a note.
async fn assert_briefed_by_note(
    h: &Harness,
    aether: &FakeAether,
    item: &QueueItem,
    lead: &AetherAgentId,
) {
    let worker = h.backend.delegate_as(lead, common::REVIEW_MODEL, "worker");
    hold_children(aether, Held::from([held(&worker, "worker")]));
    handle(h, &created(lead, &worker, 90)).await;
    let [note] = notes_to(h, &worker).try_into().expect("the request");
    let block = format!("{BRIEF_BEGIN}\n{}\n{BRIEF_END}\n", item.brief);
    assert!(note.contains(&block), "{note}");
}

#[tokio::test]
async fn a_lead_whose_create_landed_is_recovered_after_aether_lost_the_feature() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    h.backend.lose_next_reply();
    let item = item_in(&h, DELEGATING, "Fix the parser.").await;
    let [sent] = h.backend.requests().try_into().expect("one create");
    assert!(sent.child_preamble.is_some(), "sent with its preamble");
    assert!(h.running().await.is_empty(), "its reply was lost");
    reconnect(&h, &aether, false).await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.expect("a lead");
    assert_eq!(
        h.backend.created_for(&sent.idempotency_key),
        Some(lead.clone())
    );
    assert_eq!(h.backend.requests(), vec![sent], "no other create was sent");
    assert_briefed_by_note(&h, &aether, &item, &lead).await;
    // Marked on an Aether without the feature, so no child of it is known to
    // carry the preamble, even once Aether has the feature again.
    reconnect(&h, &aether, true).await;
    assert_briefed_by_note(&h, &aether, &item, &lead).await;
    assert!(
        stage_warnings(&h, &item).await.is_empty(),
        "nothing went wrong"
    );
}

#[tokio::test]
async fn a_create_that_may_still_land_holds_its_stage_until_it_does() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    // The call fails while Aether may yet commit the create.
    h.backend
        .fail_next(ArchonError::Unavailable("aether: connection reset".into()));
    let item = item_in(&h, DELEGATING, "Fix the parser.").await;
    let [sent] = h.backend.requests().try_into().expect("one create");
    assert!(sent.child_preamble.is_some(), "sent with its preamble");
    assert_eq!(h.backend.created(), 0, "not committed yet");
    reconnect(&h, &aether, false).await;
    for _ in 0..2 {
        h.dispatch().await;
        let requests = h.backend.requests();
        assert_eq!(
            requests,
            vec![sent.clone()],
            "no create beside one that may land"
        );
        assert_eq!(h.stages(&item.id).await[0].state, StageState::Spawning);
    }
    let [warning] = stage_warnings(&h, &item)
        .await
        .try_into()
        .expect("held, once");
    assert!(warning.contains("held this stage's create"), "{warning}");
    assert!(warning.contains("child_preamble"), "{warning}");
    // The create lands at last, as Aether committed it.
    let landed = h.backend.land(&sent);
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.expect("a lead");
    assert_eq!(lead, landed.agent, "the lead it left");
    assert_eq!(h.backend.requests(), vec![sent], "still no other create");
    assert_briefed_by_note(&h, &aether, &item, &lead).await;
    reconnect(&h, &aether, true).await;
    assert_briefed_by_note(&h, &aether, &item, &lead).await;
}

/// A delegating lead created with its preamble on an Aether with the feature.
async fn preamble_lead(h: &Harness) -> (FakeAether, QueueItem, AetherAgentId) {
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(h, &[CHILD_PREAMBLE_FEATURE]).await;
    let item = item_in(h, DELEGATING, "Fix the parser.").await;
    let [sent] = h.backend.requests().try_into().expect("one create");
    assert!(sent.child_preamble.is_some(), "sent with its preamble");
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    (aether, item, lead)
}

#[tokio::test]
async fn a_child_whose_note_failed_on_aether_without_the_feature_gets_it_after_an_upgrade() {
    let h = Harness::new().await;
    let (aether, item, lead) = preamble_lead(&h).await;
    assert_briefed_by_preamble(&h, &aether, &item, &lead).await;
    // Aether restarts on an older build; a worker's note fails there.
    aether.set_instance_id("fake-instance-older");
    reconnect(&h, &aether, false).await;
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    h.backend.fail_messages_to(&worker, 1);
    handle(&h, &created(&lead, &worker, 130)).await;
    assert!(notes_to(&h, &worker).is_empty(), "its try failed");
    // Upgraded again: the worker still lacks the preamble, and the retry
    // sends the note it was owed.
    aether.set_instance_id("fake-instance-newer");
    reconnect(&h, &aether, true).await;
    h.dispatch().await;
    let [note] = notes_to(&h, &worker).try_into().expect("the request");
    assert!(note.contains(&format!("{BRIEF_BEGIN}\n{}\n{BRIEF_END}\n", item.brief)));
}

#[tokio::test]
async fn a_child_first_seen_after_a_reconnect_alike_in_every_welcome_field_gets_the_note() {
    let h = Harness::new().await;
    let (aether, item, lead) = preamble_lead(&h).await;
    // Aether restarted, as the same build, store and pid, after an older
    // build in between created the child: its welcome names nothing new.
    let welcome = h.ctx.aether.client().unwrap().welcome().clone();
    reconnect(&h, &aether, true).await;
    let again = h.ctx.aether.client().unwrap().welcome().clone();
    assert_eq!(
        (&again.instance_id, again.pid, &again.daemon_version),
        (&welcome.instance_id, welcome.pid, &welcome.daemon_version)
    );
    assert_briefed_by_note(&h, &aether, &item, &lead).await;
}

#[tokio::test]
async fn a_create_an_earlier_build_sent_leaves_its_lead_children_the_note() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    h.backend.lose_next_reply();
    let item = item_in(&h, DELEGATING, "Fix the parser.").await;
    let [sent] = h.backend.requests().try_into().expect("one create");
    assert!(sent.child_preamble.is_some(), "sent with its preamble");
    // As an earlier build left it: its unsent mark cleared, no connection recorded.
    let (run, stage) = (
        h.run(&item.id).await.id,
        h.stages(&item.id).await.remove(0).id,
    );
    let sent_on = format!("child_brief/{run}/sent_on/{stage}");
    assert!(h.kv(&sent_on).await.is_some(), "this build records it");
    h.ctx.store.lock().await.kv_delete(&sent_on).unwrap();
    reconnect(&h, &aether, true).await;
    h.dispatch().await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    assert_eq!(
        h.backend.created_for(&sent.idempotency_key),
        Some(lead.clone())
    );
    assert_eq!(h.kv(&sent_on).await, None, "never recorded after the fact");
    assert_briefed_by_note(&h, &aether, &item, &lead).await;
}

#[tokio::test]
async fn a_lead_recovered_on_a_later_aether_with_the_feature_leaves_its_children_the_note() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    h.backend.lose_next_reply();
    let item = item_in(&h, DELEGATING, "Fix the parser.").await;
    let [sent] = h.backend.requests().try_into().expect("one create");
    assert!(sent.child_preamble.is_some(), "sent with its preamble");
    assert!(h.running().await.is_empty(), "its reply was lost");
    // The lead may have delegated on an Aether without the feature since;
    // its create is answered on one that has it.
    reconnect(&h, &aether, true).await;
    h.dispatch().await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    assert_eq!(
        h.backend.created_for(&sent.idempotency_key),
        Some(lead.clone())
    );
    assert_briefed_by_note(&h, &aether, &item, &lead).await;
}

#[tokio::test]
async fn a_create_aether_never_saw_goes_out_under_its_key_without_the_preamble() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    aether.set_features(Vec::new());
    let featureless = AetherClient::connect(&aether.endpoint())
        .await
        .expect("connects");
    aether.set_features(vec![CHILD_PREAMBLE_FEATURE.to_owned()]);
    // Aether restarts without the feature once the stage is bound, before its
    // create goes out: the last host-context lookup comes after the binding.
    let (ctx, backend) = (h.ctx.clone(), h.backend.clone());
    h.backend.on_host_context(3, move || {
        backend.set_child_preamble_supported(false);
        ctx.aether
            .replace(Some(Arc::new(featureless)))
            .expect("reconnected");
        let connection = ctx.aether.generation().expect("a generation");
        let store = ctx.store.try_lock().expect("no store lock is held");
        store.record_model_catalog(store.model_catalog(), archon_core::now(), Some(connection));
    });
    let item = item_in(&h, DELEGATING, "Fix the parser.").await;
    let stage = h.running().await.remove(0);
    let [sent] = h.backend.requests().try_into().expect("one create");
    assert_eq!(sent.child_preamble, None, "sent without the lost preamble");
    let raw = h.kv(&format!("spawn_request:{}", stage.id)).await.unwrap();
    let stored: Value = serde_json::from_str(&raw).expect("the stored create");
    assert_eq!(
        stored["request"]["idempotency_key"],
        json!(sent.idempotency_key)
    );
    assert!(stored["request"]["child_preamble"].is_null(), "{stored}");
    let [warning] = stage_warnings(&h, &item).await.try_into().expect("warned");
    assert!(warning.contains("created without"), "{warning}");
    // Each child gets the request as a note instead.
    let lead = stage.aether_agent.expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    handle(&h, &created(&lead, &worker, 110)).await;
    let [note] = notes_to(&h, &worker).try_into().expect("the request");
    assert!(note.contains(&format!("{BRIEF_BEGIN}\n{}\n{BRIEF_END}\n", item.brief)));
}

#[tokio::test]
async fn a_retried_create_keeps_the_preamble_it_froze_across_an_amendment() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    h.backend
        .fail_next(ArchonError::Unavailable("aether: connection reset".into()));
    let item = item_in(&h, DELEGATING, "Fix the parser.").await;
    let amended = amend(&h, &item, "Also keep the old flag.").await;
    h.dispatch().await;
    let [first, retry] = h.backend.requests().try_into().expect("a retry");
    assert_eq!(retry, first, "the frozen create, repeated as it was sent");
    let preamble = first.child_preamble.expect("a preamble");
    assert!(preamble.contains("Fix the parser."), "{preamble}");
    assert!(
        !preamble.contains("old flag"),
        "frozen before the amendment"
    );
    // Its children get the request as amended, which the preamble lacks.
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let reviewer = h
        .backend
        .delegate_as(&lead, common::REVIEW_MODEL, "reviewer");
    let children = [held(&worker, "worker"), held(&reviewer, "reviewer")];
    hold_children(&aether, Held::from(children));
    handle(&h, &created(&lead, &worker, 120)).await;
    handle(&h, &created(&lead, &reviewer, 121)).await;
    let block = format!("{BRIEF_BEGIN}\n{}\n{BRIEF_END}\n", amended.brief);
    let order = ReviewerOrder::Probes.text();
    for child in [&worker, &reviewer] {
        let [note] = notes_to(&h, child).try_into().expect("the current request");
        assert!(note.contains(&block), "{note}");
        assert_eq!(note.contains(&order), child == &reviewer, "{note}");
    }
}

/// A lean lead's create, carrying its preamble, that may have reached Aether
/// before Aether restarted as a build with neither `child_preamble` nor lean.
async fn lean_create_held(h: &Harness) -> (FakeAether, QueueItem, SpawnRequest) {
    h.backend.set_host_context_supported(true);
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(h, &[CHILD_PREAMBLE_FEATURE]).await;
    h.backend
        .fail_next(ArchonError::Unavailable("aether: connection reset".into()));
    let item = item_in(h, DELEGATING, "Fix the parser.").await;
    let [sent] = h.backend.requests().try_into().expect("one create");
    assert!(sent.child_preamble.is_some(), "sent with its preamble");
    assert_eq!(sent.host_context, HostContext::Lean, "sent lean");
    h.backend.set_host_context_supported(false);
    reconnect(h, &aether, false).await;
    h.dispatch().await;
    assert_eq!(h.backend.requests(), vec![sent.clone()], "held");
    let stage = h.stages(&item.id).await.remove(0);
    assert_eq!(stage.state, StageState::Spawning);
    let raw = h.kv(&format!("spawn_request:{}", stage.id)).await.unwrap();
    let stored: Value = serde_json::from_str(&raw).expect("the stored create");
    assert_eq!(stored["request"]["host_context"], "lean", "kept as frozen");
    assert!(!stored["request"]["child_preamble"].is_null(), "{stored}");
    (aether, item, sent)
}

fn lean_harness_config() -> archon_core::config::Config {
    let mut config = archon_core::config::Config::default();
    config.review.auto_repair = false;
    config.learning.explore_rate = 0.0;
    config.aether.host_context = HostContext::Lean;
    config
}

#[tokio::test]
async fn a_held_lean_create_is_recovered_with_the_context_it_was_created_with() {
    let h = Harness::with_config(lean_harness_config()).await;
    let (_aether, item, sent) = lean_create_held(&h).await;
    let landed = h.backend.land(&sent);
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    assert_eq!(stage.aether_agent, Some(landed.agent), "the lead it left");
    assert_eq!(stage.host_context, HostContext::Lean, "as it was created");
    assert_eq!(h.backend.requests(), vec![sent], "no other create");
    assert_eq!(h.stages(&item.id).await.len(), 1);
}

#[tokio::test]
async fn a_held_lean_create_goes_out_unchanged_once_aether_has_both_again() {
    let h = Harness::with_config(lean_harness_config()).await;
    let (aether, _item, sent) = lean_create_held(&h).await;
    h.backend.set_host_context_supported(true);
    reconnect(&h, &aether, true).await;
    h.dispatch().await;
    let [first, retry] = h.backend.requests().try_into().expect("one retry");
    assert_eq!(first, sent);
    assert_eq!(retry, sent, "the frozen create, unchanged under its key");
    let stage = h.running().await.remove(0);
    assert_eq!(stage.host_context, HostContext::Lean);
}

/// Aether gets `child_preamble` back but not lean: the create that may have
/// gone out lean is not sent full under its key, but held until it lands.
#[tokio::test]
async fn a_held_lean_create_stays_held_when_only_child_preamble_returns() {
    let h = Harness::with_config(lean_harness_config()).await;
    let (aether, item, sent) = lean_create_held(&h).await;
    reconnect(&h, &aether, true).await;
    h.dispatch().await;
    assert_eq!(h.backend.requests(), vec![sent.clone()], "still held");
    let stage = h.stages(&item.id).await.remove(0);
    assert_eq!(stage.state, StageState::Spawning);
    let raw = h.kv(&format!("spawn_request:{}", stage.id)).await.unwrap();
    let stored: Value = serde_json::from_str(&raw).expect("the stored create");
    assert_eq!(stored["request"]["host_context"], "lean", "never rewritten");

    let landed = h.backend.land(&sent);
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    assert_eq!(stage.aether_agent, Some(landed.agent), "the lead it left");
    assert_eq!(stage.host_context, HostContext::Lean, "as it was created");
    assert_eq!(h.backend.requests(), vec![sent], "no other create");
}

/// Copy each stage's stored create as its unsent mark is deleted, in that same
/// write: what archond stopping right after the deletion leaves durable.
fn snapshot_at_unsent_delete(h: &Harness) {
    let db = rusqlite::Connection::open(&h.ctx.paths.store).unwrap();
    db.execute_batch(
        "CREATE TRIGGER unsent_snapshot BEFORE DELETE ON kv
         WHEN old.key LIKE 'child_brief/%/unsent/%'
         BEGIN
             INSERT OR REPLACE INTO kv (key, value)
             SELECT 'test_snapshot/' || key, value FROM kv
             WHERE key = 'spawn_request:' || substr(old.key, instr(old.key, '/unsent/') + 8);
         END;",
    )
    .unwrap();
}

/// The create stage `stage` had stored as its unsent mark was deleted.
fn snapshot_at_unsent(h: &Harness, stage: &StageRunId) -> Value {
    let db = rusqlite::Connection::open(&h.ctx.paths.store).unwrap();
    let key = format!("test_snapshot/spawn_request:{stage}");
    let raw: String = (db.query_row("SELECT value FROM kv WHERE key = ?1", [key], |row| {
        row.get(0)
    }))
    .expect("snapshotted as its unsent mark was deleted");
    serde_json::from_str(&raw).expect("a stored create")
}

/// Whether the stored create is lean and its unsent mark still set, read
/// from a host-context hook as the create is about to go out.
fn frozen_lean_and_unsent(ctx: &archon_daemon::context::DaemonContext) -> (bool, bool) {
    let store = ctx.store.try_lock().expect("no store lock is held");
    let stored = store.kv_prefix("spawn_request:").expect("spawns");
    assert_eq!(stored.len(), 1, "one stage's create");
    let spawn: Value = serde_json::from_str(&stored[0].1).expect("a stored create");
    let unsent = store.kv_prefix("child_brief/").expect("marks");
    let unsent = (unsent.iter()).any(|(key, _)| key.contains("/unsent/"));
    (spawn["request"]["host_context"] == "lean", unsent)
}

/// A lean create Aether never saw goes out full once Aether loses lean after
/// it was frozen. The full request is saved before the unsent mark is cleared,
/// so archond stopping as it goes out leaves a retry repeating it under its key.
#[tokio::test]
async fn a_never_sent_lean_create_is_saved_full_before_it_goes_out() {
    let h = Harness::with_config(lean_harness_config()).await;
    h.backend.set_host_context_supported(true);
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let _aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    snapshot_at_unsent_delete(&h);
    // Aether loses lean after the create was frozen lean, before it goes out.
    let hooked = Arc::new(std::sync::Mutex::new(None));
    let (ctx, backend, seen) = (h.ctx.clone(), h.backend.clone(), hooked.clone());
    h.backend.on_host_context(3, move || {
        backend.set_host_context_supported(false);
        *seen.lock().unwrap() = Some(frozen_lean_and_unsent(&ctx));
    });
    h.backend
        .fail_next(ArchonError::Unavailable("aether: connection reset".into()));
    let item = item_in(&h, DELEGATING, "Fix the parser.").await;
    let stage = h.stages(&item.id).await.remove(0);
    assert_eq!(*hooked.lock().unwrap(), Some((true, true)), "frozen lean");
    let [sent] = h.backend.requests().try_into().expect("one create");
    assert_eq!(sent.host_context, HostContext::Full, "Aether lacks lean");
    assert!(sent.child_preamble.is_some(), "sent with its preamble");
    assert_eq!(stage.state, StageState::Spawning, "its create failed");
    let unsent = format!("child_brief/{}/unsent/{}", stage.run, stage.id);
    assert!(h.kv(&unsent).await.is_none(), "cleared as it went out");
    let durable = snapshot_at_unsent(&h, &stage.id);
    assert_eq!(durable["request"]["host_context"], "full", "{durable}");
    assert!(!durable["request"]["child_preamble"].is_null(), "{durable}");
    let key = &durable["request"]["idempotency_key"];
    assert_eq!(key, &json!(sent.idempotency_key));
    h.dispatch().await;
    let [first, retry] = h.backend.requests().try_into().expect("one retry");
    assert_eq!(retry, first, "the saved create, repeated under its key");
    let stage = h.running().await.remove(0);
    assert_eq!(stage.host_context, HostContext::Full);
}

/// Aether loses both lean and `child_preamble` after a create was frozen with
/// them: the create without its preamble is saved full before its unsent mark
/// is deleted, so a restart can never replay it lean.
#[tokio::test]
async fn a_never_sent_create_losing_both_features_is_saved_full_without_its_preamble() {
    let h = Harness::with_config(lean_harness_config()).await;
    h.backend.set_host_context_supported(true);
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    aether.set_features(Vec::new());
    let featureless = AetherClient::connect(&aether.endpoint())
        .await
        .expect("connects");
    aether.set_features(vec![CHILD_PREAMBLE_FEATURE.to_owned()]);
    snapshot_at_unsent_delete(&h);
    let hooked = Arc::new(std::sync::Mutex::new(None));
    let (ctx, backend, seen) = (h.ctx.clone(), h.backend.clone(), hooked.clone());
    h.backend.on_host_context(3, move || {
        *seen.lock().unwrap() = Some(frozen_lean_and_unsent(&ctx));
        backend.set_host_context_supported(false);
        backend.set_child_preamble_supported(false);
        ctx.aether
            .replace(Some(Arc::new(featureless)))
            .expect("reconnected");
        let connection = ctx.aether.generation().expect("a generation");
        let store = ctx.store.try_lock().expect("no store lock is held");
        store.record_model_catalog(store.model_catalog(), archon_core::now(), Some(connection));
    });
    let item = item_in(&h, DELEGATING, "Fix the parser.").await;
    assert_eq!(*hooked.lock().unwrap(), Some((true, true)), "frozen lean");
    let stage = h.running().await.remove(0);
    let [sent] = h.backend.requests().try_into().expect("one create");
    assert_eq!(sent.child_preamble, None, "sent without the lost preamble");
    assert_eq!(sent.host_context, HostContext::Full, "Aether lacks lean");
    let durable = snapshot_at_unsent(&h, &stage.id);
    assert_eq!(durable["request"]["host_context"], "full", "{durable}");
    assert!(durable["request"]["child_preamble"].is_null(), "{durable}");
    let [warning] = stage_warnings(&h, &item).await.try_into().expect("warned");
    assert!(warning.contains("created without"), "{warning}");
    assert_eq!(stage.host_context, HostContext::Full);
}

/// A lean create Aether lost `child_preamble` for after it was bound, so it
/// went out lean without its preamble; `fail` is how that first call ended.
async fn stripped_lean_create(
    h: &Harness,
    fail: impl FnOnce(&common::FakeBackend),
) -> (FakeAether, QueueItem, SpawnRequest) {
    h.backend.set_host_context_supported(true);
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(h, &[CHILD_PREAMBLE_FEATURE]).await;
    aether.set_features(Vec::new());
    let featureless = AetherClient::connect(&aether.endpoint())
        .await
        .expect("connects");
    let (ctx, backend) = (h.ctx.clone(), h.backend.clone());
    h.backend.on_host_context(3, move || {
        backend.set_child_preamble_supported(false);
        ctx.aether
            .replace(Some(Arc::new(featureless)))
            .expect("reconnected");
        let connection = ctx.aether.generation().expect("a generation");
        let store = ctx.store.try_lock().expect("no store lock is held");
        store.record_model_catalog(store.model_catalog(), archon_core::now(), Some(connection));
    });
    fail(&h.backend);
    let item = item_in(h, DELEGATING, "Fix the parser.").await;
    let [sent] = h.backend.requests().try_into().expect("one create");
    assert_eq!(sent.child_preamble, None, "sent without the lost preamble");
    assert_eq!(sent.host_context, HostContext::Lean, "sent lean");
    assert!(h.running().await.is_empty(), "no reply bound it");
    (aether, item, sent)
}

/// The create sent lean without its preamble landed, but its reply was lost,
/// and Aether lost lean: the lead it left is bound, never a full create sent
/// under its key.
#[tokio::test]
async fn a_landed_create_sent_without_its_preamble_is_recovered_after_aether_lost_lean() {
    let h = Harness::with_config(lean_harness_config()).await;
    let (aether, item, sent) = stripped_lean_create(&h, |b| b.lose_next_reply()).await;
    let landed = h
        .backend
        .created_for(&sent.idempotency_key)
        .expect("landed");
    h.backend.set_host_context_supported(false);
    reconnect(&h, &aether, false).await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    assert_eq!(stage.aether_agent, Some(landed), "the lead it left");
    assert_eq!(stage.host_context, HostContext::Lean, "as it was created");
    assert_eq!(h.backend.requests(), vec![sent], "no changed create");
    let [warning] = stage_warnings(&h, &item).await.try_into().expect("one");
    assert!(warning.contains("created without"), "{warning}");
}

/// The same create may still land: it is held while Aether lacks lean, then
/// sent again unchanged once Aether has lean back.
#[tokio::test]
async fn a_create_sent_without_its_preamble_is_held_until_it_can_go_out_unchanged() {
    let h = Harness::with_config(lean_harness_config()).await;
    let reset = ArchonError::Unavailable("aether: connection reset".into());
    let (aether, item, sent) = stripped_lean_create(&h, |b| b.fail_next(reset)).await;
    h.backend.set_host_context_supported(false);
    reconnect(&h, &aether, false).await;
    h.dispatch().await;
    assert_eq!(h.backend.requests(), vec![sent.clone()], "held");
    let stage = h.stages(&item.id).await.remove(0);
    assert_eq!(stage.state, StageState::Spawning);
    let raw = h.kv(&format!("spawn_request:{}", stage.id)).await.unwrap();
    let stored: Value = serde_json::from_str(&raw).expect("the stored create");
    assert_eq!(stored["request"]["host_context"], "lean", "never rewritten");
    let warnings = stage_warnings(&h, &item).await;
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("held this stage's create")),
        "{warnings:?}"
    );
    h.backend.set_host_context_supported(true);
    reconnect(&h, &aether, false).await;
    h.dispatch().await;
    let [first, retry] = h.backend.requests().try_into().expect("one retry");
    assert_eq!(
        (first, &retry),
        (sent.clone(), &sent),
        "unchanged under its key"
    );
    let stage = h.running().await.remove(0);
    assert_eq!(stage.host_context, HostContext::Lean);
}
