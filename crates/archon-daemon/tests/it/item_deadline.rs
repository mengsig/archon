//! An item's `deadline`, its caller's wall limit: a stage agent's deadline,
//! contract and warning use it when it is earlier than the stage's own
//! window, and no stage starts once it passed.

use crate::common;

use archon_core::Timestamp;
use archon_core::error::ArchonError;
use archon_core::protocol::{ItemPatch, Reply, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::steer::Steer;
use common::Harness;

const ENGINE: &str = "claude-code";
const LOGIN: archon_daemon::engine_login::LoginCause =
    archon_daemon::engine_login::LoginCause::StageFailed;

async fn enqueue_by(h: &Harness, title: &str, deadline: Timestamp) -> Result<Reply, ArchonError> {
    let mut request =
        common::enqueue_request(common::REPO_NAME, common::PIPELINE, title, common::plan());
    request.deadline = Some(deadline);
    h.cli(Request::Enqueue(request)).await
}

async fn enqueued_by(h: &Harness, title: &str, deadline: Timestamp) -> QueueItem {
    match enqueue_by(h, title, deadline).await.expect("enqueue") {
        Reply::Item(item) => item,
        other => panic!("enqueue replied {other:?}"),
    }
}

fn warnings(h: &Harness) -> Vec<String> {
    let messages = h.backend.messages().into_iter().map(|(_, text)| text);
    messages
        .filter(|text| text.contains("min from now"))
        .collect()
}

/// An item deadline 40 s off binds a stage whose own window is far longer:
/// the agent's deadline is the item's, its contract says so, and the sweep
/// warns it at once, as the whole window is the reserve.
#[tokio::test]
async fn a_stage_is_stopped_told_and_warned_by_an_earlier_item_deadline() {
    let h = Harness::new().await;
    let deadline = archon_core::now() + chrono::Duration::seconds(40);
    let item = enqueued_by(&h, "short wall", deadline).await;
    assert_eq!(item.deadline, Some(deadline), "stored as given");
    h.dispatch().await;
    let stage = h.running().await.remove(0);

    let request = h.backend.requests().pop().expect("a spawn");
    assert_eq!(
        request.deadline,
        Some(deadline),
        "never past the item's deadline"
    );
    assert_eq!(common::stored_deadline(&h, &stage).await, Some(deadline));
    assert!(
        request.instructions.contains("1 minutes after your start"),
        "{}",
        request.instructions
    );
    assert!(
        request
            .instructions
            .contains("This is the item's own deadline")
    );
    assert!(request.instructions.contains("Keep the last 1 minutes"));

    h.dispatch().await;
    let warned = warnings(&h);
    assert_eq!(warned.len(), 1, "warned once: {warned:?}");
    assert!(warned[0].contains("your item's deadline"), "{}", warned[0]);
}

/// However far off, an item's deadline is its stage's only one: a stage has
/// no window of its own to end first.
#[tokio::test]
async fn a_distant_item_deadline_is_the_stages_only_deadline() {
    let h = Harness::new().await;
    let deadline = archon_core::now() + chrono::Duration::days(2);
    enqueued_by(&h, "long wall", deadline).await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);

    let request = h.backend.requests().pop().expect("a spawn");
    let stored = common::stored_deadline(&h, &stage)
        .await
        .expect("a deadline");
    assert_eq!(stored, deadline, "the item's deadline binds");
    assert_eq!(request.deadline, Some(stored));
    assert!(request.instructions.contains("item's own deadline"));
    h.dispatch().await;
    assert!(warnings(&h).is_empty(), "far from either deadline");
}

/// A stage that would start after its item's deadline is not spawned: the
/// item fails, saying why.
#[tokio::test]
async fn no_stage_starts_after_its_item_deadline() {
    let h = Harness::new().await;
    let item = enqueued_by(
        &h,
        "too late",
        archon_core::now() + chrono::Duration::hours(1),
    )
    .await;
    {
        let mut store = h.ctx.store.lock().await;
        let mut stored = store.item(&item.id).expect("item");
        stored.deadline = Some(archon_core::now() - chrono::Duration::seconds(1));
        store.update_item(&stored).expect("update");
    }
    h.dispatch().await;
    h.dispatch().await;

    assert!(h.backend.requests().is_empty(), "no agent spawned");
    match h.item(&item.id).await.state {
        QueueState::Failed { error, .. } => {
            assert!(error.contains("item deadline passed"), "{error}")
        }
        other => panic!("expected a failed item, got {other:?}"),
    }
}

/// A deadline already passed is refused at enqueue and update alike.
#[tokio::test]
async fn a_passed_deadline_is_refused_at_enqueue_and_update() {
    let h = Harness::new().await;
    let past = archon_core::now() - chrono::Duration::minutes(1);
    let refused = enqueue_by(&h, "already late", past).await;
    assert!(
        matches!(&refused, Err(ArchonError::Invalid(why)) if why.contains("already passed")),
        "{refused:?}"
    );

    let item = h.enqueue("on time").await;
    let patch = ItemPatch {
        deadline: Some(past),
        ..ItemPatch::default()
    };
    let update = h
        .cli(Request::UpdateItem {
            item: item.id.clone(),
            patch,
        })
        .await;
    assert!(matches!(update, Err(ArchonError::Invalid(_))), "{update:?}");
    let later = archon_core::now() + chrono::Duration::hours(3);
    let patch = ItemPatch {
        deadline: Some(later),
        ..ItemPatch::default()
    };
    h.cli(Request::UpdateItem {
        item: item.id.clone(),
        patch,
    })
    .await
    .expect("a deadline ahead is taken");
    assert_eq!(h.item(&item.id).await.deadline, Some(later));
}

/// A steer's retired extension is refused: the caller's limit is never
/// lifted, so a stage the item binds keeps its deadline.
#[tokio::test]
async fn a_steer_never_extends_a_stage_past_its_item_deadline() {
    let h = Harness::new().await;
    let deadline = archon_core::now() + chrono::Duration::minutes(5);
    let item = enqueued_by(&h, "steered late", deadline).await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    assert_eq!(common::stored_deadline(&h, &stage).await, Some(deadline));

    let steer = Steer {
        extend_minutes: Some(45),
        ..Steer::default()
    };
    let request = Request::SteerItem {
        item: item.id.clone(),
        steer,
    };
    let refused = h.cli(request).await.expect_err("extension is retired");
    assert!(
        refused.to_string().contains("extend_minutes is retired"),
        "{refused}"
    );
    assert_eq!(common::stored_deadline(&h, &stage).await, Some(deadline));
    assert!(h.backend.updates().is_empty(), "nothing raised");
}

/// Pass the item's deadline of `item` and of its spawning stage's stored
/// request, which `edit` may change further, as time passing would.
async fn pass_the_deadline(h: &Harness, item: &QueueItem, edit: impl Fn(&mut serde_json::Value)) {
    let past = archon_core::now() - chrono::Duration::seconds(1);
    let mut store = h.ctx.store.lock().await;
    let mut stored = store.item(&item.id).expect("item");
    stored.deadline = Some(past);
    store.update_item(&stored).expect("update");
    let stages = store.live_stage_runs().expect("live stages");
    let spawning = stages
        .iter()
        .find(|s| s.state == archon_core::run::StageState::Spawning)
        .expect("a spawning stage");
    let key = format!("spawn_request:{}", spawning.id);
    let raw = store.kv_get(&key).expect("kv").expect("stored spawn");
    let mut spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
    // Its stage deadline was reserved no later than the item's.
    spawn["item_deadline"] = serde_json::to_value(past).expect("timestamp");
    spawn["request"]["deadline"] = serde_json::to_value(past).expect("timestamp");
    edit(&mut spawn);
    store.kv_set(&key, &spawn.to_string()).expect("kv set");
}

fn failed_past_its_deadline(item: &QueueItem) {
    match &item.state {
        QueueState::Failed { error, .. } => {
            assert!(error.contains("item deadline passed"), "{error}")
        }
        other => panic!("expected a failed item, got {other:?}"),
    }
}

/// A retry delayed past its item's deadline does not wait out its delay: it
/// is claimed at the deadline and fails, so the item ends on time.
#[tokio::test]
async fn a_delayed_retry_past_the_item_deadline_fails_at_the_deadline() {
    let h = Harness::new().await;
    let item = enqueued_by(
        &h,
        "backing off",
        archon_core::now() + chrono::Duration::hours(1),
    )
    .await;
    h.ctx
        .engines
        .report(ENGINE, LOGIN, std::time::Instant::now());
    h.backend.log_out(ENGINE, "claude-code is not logged in");
    h.dispatch().await;
    let later = archon_core::now() + chrono::Duration::hours(2);
    pass_the_deadline(&h, &item, |spawn| {
        spawn["not_before"] = serde_json::to_value(later).expect("timestamp");
    })
    .await;
    h.backend.log_in(ENGINE);
    h.dispatch().await;
    h.dispatch().await;

    assert!(h.backend.requests().is_empty(), "no agent spawned");
    failed_past_its_deadline(&h.item(&item.id).await);
}

/// A stage held back by a logged-out engine is claimed once its item's
/// deadline passed, though the engine is still held, and fails.
#[tokio::test]
async fn a_stage_held_by_its_engine_fails_once_the_item_deadline_passed() {
    let h = Harness::new().await;
    h.ctx
        .engines
        .report(ENGINE, LOGIN, std::time::Instant::now());
    h.backend.log_out(ENGINE, "claude-code is not logged in");
    let item = enqueued_by(
        &h,
        "engine out",
        archon_core::now() + chrono::Duration::hours(1),
    )
    .await;
    h.dispatch().await;
    assert!(h.backend.requests().is_empty(), "held by its engine");
    pass_the_deadline(&h, &item, |_| {}).await;
    h.dispatch().await;
    h.dispatch().await;

    assert!(h.ctx.engines.is_held(ENGINE), "the engine is still out");
    assert!(h.backend.requests().is_empty(), "no agent spawned");
    failed_past_its_deadline(&h.item(&item.id).await);
}

/// A stage held by its engine is told, when issued, the deadline the hold
/// moved it to, and the reserve from it, not those it was reserved with.
#[tokio::test]
async fn a_stage_released_by_its_engine_is_told_its_moved_deadline() {
    let h = Harness::new().await;
    h.ctx
        .engines
        .report(ENGINE, LOGIN, std::time::Instant::now());
    h.backend.log_out(ENGINE, "claude-code is not logged in");
    let item = enqueued_by(
        &h,
        "engine back",
        archon_core::now() + chrono::Duration::hours(1),
    )
    .await;
    h.dispatch().await;
    assert!(h.backend.requests().is_empty(), "held by its engine");
    {
        let mut store = h.ctx.store.lock().await;
        let stages = store.live_stage_runs().expect("live stages");
        assert_eq!(stages.len(), 1, "one stage of {}", item.id);
        let key = format!("spawn_request:{}", stages[0].id);
        let raw = store.kv_get(&key).expect("kv").expect("stored spawn");
        let mut spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
        let told = spawn["request"]["instructions"].as_str().expect("text");
        let (head, rest) = told.split_once("at 20").expect("the stage deadline");
        let stale = format!("{head}at 2000-01-01 00:00{}", &rest[14..]);
        spawn["request"]["instructions"] = serde_json::Value::String(stale);
        store.kv_set(&key, &spawn.to_string()).expect("kv set");
    }
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    h.backend.log_in(ENGINE);
    h.dispatch().await;

    let request = h.backend.requests().pop().expect("issued once logged in");
    let moved = request.deadline.expect("a deadline");
    let at = moved.format("%Y-%m-%d %H:%M UTC").to_string();
    assert!(
        request.instructions.contains(&at),
        "told {at}: {}",
        request.instructions
    );
    assert!(
        !request.instructions.contains("2000-01-01"),
        "{}",
        request.instructions
    );
    assert_eq!(request.instructions.matches("\n## Deadline\n").count(), 1);
}

/// A stage whose engine hold ate into its item-capped window is warned from
/// the window left, as its restated contract says, not the one it was reserved with.
#[tokio::test]
async fn an_item_capped_release_shrinks_the_window_its_warning_counts() {
    let h = Harness::new().await;
    h.ctx
        .engines
        .report(ENGINE, LOGIN, std::time::Instant::now());
    h.backend.log_out(ENGINE, "claude-code is not logged in");
    let deadline = archon_core::now() + chrono::Duration::minutes(30);
    enqueued_by(&h, "capped hold", deadline).await;
    h.dispatch().await;
    let key = {
        let mut store = h.ctx.store.lock().await;
        let stages = store.live_stage_runs().expect("live stages");
        let key = format!("spawn_request:{}", stages[0].id);
        let raw = store.kv_get(&key).expect("kv").expect("stored spawn");
        let mut spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
        // As if reserved 60 minutes before the item deadline, then held.
        spawn["timeout_minutes"] = serde_json::json!(60);
        store.kv_set(&key, &spawn.to_string()).expect("kv set");
        key
    };
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    h.backend.log_in(ENGINE);
    h.dispatch().await;

    let request = h.backend.requests().pop().expect("issued once logged in");
    assert!(
        request.instructions.contains("30 minutes after your start"),
        "{}",
        request.instructions
    );
    let raw = h.kv(&key).await.expect("stored spawn");
    let spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
    assert_eq!(
        spawn["timeout_minutes"], 30,
        "the warning counts the window left"
    );
}

/// A delayed retry released by its engine before it may start counts its
/// window from that start, in both its contract and its warning.
#[tokio::test]
async fn a_delayed_retry_released_early_counts_its_window_from_its_start() {
    let h = Harness::new().await;
    h.ctx
        .engines
        .report(ENGINE, LOGIN, std::time::Instant::now());
    h.backend.log_out(ENGINE, "claude-code is not logged in");
    let deadline = archon_core::now() + chrono::Duration::minutes(30);
    enqueued_by(&h, "delayed hold", deadline).await;
    h.dispatch().await;
    let not_before = archon_core::now() + chrono::Duration::minutes(5);
    let key = {
        let mut store = h.ctx.store.lock().await;
        let stages = store.live_stage_runs().expect("live stages");
        let key = format!("spawn_request:{}", stages[0].id);
        let raw = store.kv_get(&key).expect("kv").expect("stored spawn");
        let mut spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
        // As if a retry delayed five minutes, its window counted from then.
        spawn["not_before"] = serde_json::to_value(not_before).expect("timestamp");
        spawn["timeout_minutes"] = serde_json::json!(25);
        store.kv_set(&key, &spawn.to_string()).expect("kv set");
        key
    };
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    h.backend.log_in(ENGINE);
    h.dispatch().await;

    assert!(
        h.backend.requests().is_empty(),
        "not issued before its delay"
    );
    let raw = h.kv(&key).await.expect("stored spawn");
    let spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
    let told = spawn["request"]["instructions"].as_str().expect("text");
    assert!(told.contains("25 minutes after your start"), "{told}");
    assert_eq!(
        spawn["timeout_minutes"], 25,
        "the warning counts the contract's window"
    );
}

/// The minutes a contract's deadline section says the agent has from its start.
fn contract_minutes(told: &str) -> u32 {
    let (head, _) = told
        .split_once(" minutes after your start")
        .expect("the deadline section states the window");
    let digits = head.rsplit(' ').next().expect("a number before it");
    digits.parse().expect("whole minutes")
}

/// A stage-bound delayed retry released by its engine is given back the time
/// it waited, and warned from the same window its contract states.
#[tokio::test]
async fn a_stage_bound_release_warns_from_the_window_its_contract_states() {
    let h = Harness::new().await;
    h.ctx
        .engines
        .report(ENGINE, LOGIN, std::time::Instant::now());
    h.backend.log_out(ENGINE, "claude-code is not logged in");
    let item_deadline = archon_core::now() + chrono::Duration::hours(10);
    enqueued_by(&h, "stage-bound hold", item_deadline).await;
    h.dispatch().await;
    let not_before = archon_core::now() + chrono::Duration::minutes(5);
    // Exactly 60 minutes from its start, so a second's wait makes it 61, with a larger reserve.
    let reserved = not_before + chrono::Duration::minutes(60);
    let key = {
        let mut store = h.ctx.store.lock().await;
        let stages = store.live_stage_runs().expect("live stages");
        let key = format!("spawn_request:{}", stages[0].id);
        let raw = store.kv_get(&key).expect("kv").expect("stored spawn");
        let mut spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
        spawn["not_before"] = serde_json::to_value(not_before).expect("timestamp");
        spawn["request"]["deadline"] = serde_json::to_value(reserved).expect("timestamp");
        spawn["timeout_minutes"] = serde_json::json!(60);
        store.kv_set(&key, &spawn.to_string()).expect("kv set");
        key
    };
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    h.backend.log_in(ENGINE);
    h.dispatch().await;

    let raw = h.kv(&key).await.expect("stored spawn");
    let spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
    let moved: Timestamp =
        serde_json::from_value(spawn["request"]["deadline"].clone()).expect("a deadline");
    assert!(moved > reserved, "the hold's wait is given back");
    assert!(moved <= item_deadline, "never past the item's deadline");
    let told = spawn["request"]["instructions"].as_str().expect("text");
    assert_eq!(contract_minutes(told), 61, "{told}");
    assert_eq!(
        spawn["timeout_minutes"], 61,
        "the warning counts the contract's window"
    );
}
