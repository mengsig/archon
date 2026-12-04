//! A passing final round settles the gate: when only whole-change coverage or a
//! pass of the final head is missing, the lead gets a repair turn for that one
//! read instead of a failed run, and a blocker that read finds still fails it.

use archon_core::aether_ids::AetherAgentId;
use archon_core::id::QueueItemId;
use archon_core::queue::QueueState;
use archon_core::run::{RunState, StageOutcome, StageRun, StageState};
use serde_json::{Value, json};

use crate::common::Harness;
use crate::common::delivery::{change, record};
use crate::executor::adaptive_item;
use crate::review_rounds::{fail, finish, handle, reporter};

/// The marker the gate reads to give an owed final read its repair turn.
const OWED: &str = "unverified_final_review";

async fn build_attempts(h: &Harness, item: &QueueItemId) -> Vec<StageRun> {
    let stages = h.stages(item).await;
    stages
        .into_iter()
        .filter(|s| s.stage_id == "build")
        .collect()
}

/// Why the gate owed one final read of the item's settled stage, which it gave its
/// repair turn rather than failing the item: the refused attempt's `unverified`.
pub(crate) async fn owed_final_read(h: &Harness, item: &QueueItemId) -> String {
    let state = h.state(item).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    let repair = h.running().await.remove(0);
    assert!(repair.attempt >= 2, "a repair turn runs: {repair:#?}");
    let stages = h.stages(item).await;
    let refused = stages
        .iter()
        .find(|s| s.stage_id == repair.stage_id && s.attempt == repair.attempt - 1)
        .expect("the refused attempt is stored");
    let review = &refused.structured.as_ref().expect("a settled record")["review"];
    assert_eq!(review[OWED], json!(true), "{review}");
    let why = review["unverified"]
        .as_str()
        .expect("the refusal")
        .to_owned();
    assert!(why.contains("exactly one reviewer"), "{why}");
    assert!(why.contains("fail stands like any other"), "{why}");
    why
}

/// The first attempt's refused review, and the live repair attempt it opened.
async fn refused_then_repaired(h: &Harness, item: &QueueItemId) -> StageRun {
    let why = owed_final_read(h, item).await;
    assert!(why.contains("from the merge base"), "{why}");
    assert_eq!(build_attempts(h, item).await.len(), 2, "one repair turn");
    let repair = h.running().await.remove(0);
    assert_eq!(repair.stage_id, "build");
    repair
}

fn agent(event: &archon_aether::events::AetherEvent) -> AetherAgentId {
    event.agent.clone().unwrap()
}

fn pass(head: &Value, base: Option<&Value>) -> Value {
    json!({"verdict": "pass", "head": head, "base": base, "findings": []})
}

/// Every fix round was read as a delta, so no reviewer read the whole change:
/// one whole-change read at the final head settles it and the change ships.
#[tokio::test]
async fn a_passing_final_delta_without_whole_coverage_settles_with_one_final_read() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let first = change(&workspace);
    let fixed = change(&workspace);
    let delta = reporter(&h, &lead, pass(&fixed["commit"], Some(&first["commit"])));
    handle(&h, &delta).await;
    finish(&h, &fixed, &[agent(&delta)]).await;
    h.dispatch().await;

    let repair = refused_then_repaired(&h, &item.id).await;
    let whole = reporter(&h, &repair, pass(&fixed["commit"], None));
    handle(&h, &whole).await;
    finish(&h, &record(&workspace), &[agent(&whole)]).await;
    h.dispatch().await;
    let state = h.run(&item.id).await.state;
    assert!(matches!(state, RunState::Succeeded { .. }), "{state:?}");
}

/// The lead committed after the last passing review: the final head has no
/// pass of its own. One read of it settles the gate the same way.
#[tokio::test]
async fn a_commit_after_the_last_pass_tells_the_repair_exactly_which_delta_is_owed() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let reviewed = change(&workspace);
    let whole = reporter(&h, &lead, pass(&reviewed["commit"], None));
    handle(&h, &whole).await;
    let after = change(&workspace);
    finish(&h, &after, &[agent(&whole)]).await;
    h.dispatch().await;

    let repair = refused_then_repaired(&h, &item.id).await;
    let requests = h.backend.requests();
    let prompt = &requests.last().unwrap().objective;
    let range = format!(
        "git diff {} {}",
        reviewed["commit"].as_str().unwrap(),
        after["commit"].as_str().unwrap()
    );
    assert!(
        prompt.contains("owes 0 whole-change reads and one delta"),
        "{prompt}"
    );
    assert!(prompt.contains(&range), "{prompt}");
    let last = reporter(
        &h,
        &repair,
        pass(&after["commit"], Some(&reviewed["commit"])),
    );
    handle(&h, &last).await;
    finish(&h, &after, &[agent(&whole), agent(&last)]).await;
    h.dispatch().await;
    let state = h.run(&item.id).await.state;
    assert!(matches!(state, RunState::Succeeded { .. }), "{state:?}");
}

#[tokio::test]
async fn a_record_repair_names_the_blocker_its_delta_must_check() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let first = change(&workspace);
    let failed = fail(
        &h,
        &lead,
        &first["commit"],
        None,
        json!([{
            "title": "empty input causes an error",
            "path": "change.txt",
            "blocking": true,
            "citation": "the request",
            "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}
        }]),
    );
    let id = format!("{}:1", agent(&failed));
    handle(&h, &failed).await;
    let fixed = change(&workspace);
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Finished the fix.".into(),
        structured: Some(fixed.clone()),
    })
    .await;
    h.dispatch().await;
    let repair = h.running().await.remove(0);
    assert_eq!((repair.stage_id.as_str(), repair.attempt), ("build", 2));
    let requests = h.backend.requests();
    let prompt = &requests.last().unwrap().objective;
    assert!(
        prompt.contains("owes 0 whole-change reads and one delta"),
        "{prompt}"
    );
    assert!(
        prompt.contains(&id) && prompt.contains("resolved_findings"),
        "{prompt}"
    );
    let delta = reporter(
        &h,
        &repair,
        json!({"verdict": "pass", "head": fixed["commit"], "base": first["commit"],
            "findings": [], "resolved_findings": [id]}),
    );
    handle(&h, &delta).await;
    finish(&h, &fixed, &[agent(&delta)]).await;
    h.dispatch().await;
    let state = h.run(&item.id).await.state;
    assert!(matches!(state, RunState::Succeeded { .. }), "{state:?}");
}

/// The final whole-change read finds a real blocker: the run still fails, and
/// the failure names that reviewer's fail.
#[tokio::test]
async fn a_final_whole_change_read_that_finds_a_blocker_still_fails() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let first = change(&workspace);
    let fixed = change(&workspace);
    let delta = reporter(&h, &lead, pass(&fixed["commit"], Some(&first["commit"])));
    handle(&h, &delta).await;
    finish(&h, &fixed, &[agent(&delta)]).await;
    h.dispatch().await;

    let repair = refused_then_repaired(&h, &item.id).await;
    let blocker = json!([{"title": "data loss on retry", "path": "change.txt", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let whole = fail(&h, &repair, &fixed["commit"], None, blocker);
    handle(&h, &whole).await;
    finish(&h, &fixed, &[agent(&delta), agent(&whole)]).await;
    h.dispatch().await;
    let attempts = build_attempts(&h, &item.id).await;
    assert_eq!(attempts.len(), 2, "no second repair turn: {attempts:#?}");
    assert_eq!(attempts[1].state, StageState::Completed);
    let RunState::Failed { stage_id, error } = h.run(&item.id).await.state else {
        panic!("a real blocker fails the run");
    };
    assert_eq!(stage_id, "build");
    assert!(
        error.contains(&format!("{} failed", agent(&whole))),
        "{error}"
    );
}
