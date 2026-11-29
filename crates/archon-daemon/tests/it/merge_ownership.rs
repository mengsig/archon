//! Which auto-merge request is Archon's (ARCHITECTURE §8.7): a delivery
//! into a pull request raises its risk and withdraws an outranked request of
//! Archon's under the pull request lock before its push; a request a person
//! turned on, or one Archon's failed ask never left, is never Archon's to
//! turn off; a ship agent's own request is judged as Archon's ask would be.

use crate::common;

use archon_core::autonomy::{AutonomyPatch, MergeMode};
use archon_core::protocol::{EnqueueRequest, Reply, RepoPatch, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::StageOutcome;
use archon_daemon::executor;
use common::delivery::{FakeGh, add_origin, origin_of, shipped_by};
use common::{Harness, PIPELINE, REPO_NAME, completed, verdict};
use serde_json::{Value, json};

const PR_SEVEN: &str = "https://github.com/o/r/pull/7";
const ARMED_SEVEN: &str = "ship_armed:https://github.com/o/r/pull/7";
const ARMED_ONE: &str = "ship_armed:https://github.com/o/r/pull/1";
/// When GitHub enabled the request Archon asked for, long before the test.
const ARCHON_ENABLED_AT: &str = "2026-11-01T10:00:00Z";
const DISABLE_SEVEN: &str = "pr merge https://github.com/o/r/pull/7 --disable-auto";

async fn delivering() -> (Harness, FakeGh) {
    let h = Harness::new().await;
    add_origin(&h);
    let gh = FakeGh::install(&h);
    (h, gh)
}

/// Enqueue into `pipeline`, its runs allowed to merge by themselves when `auto`.
async fn enqueue(h: &Harness, pipeline: &str, auto: bool) -> QueueItem {
    let merge = auto.then_some(MergeMode::Auto);
    let autonomy = AutonomyPatch {
        merge,
        ..AutonomyPatch::default()
    };
    if auto {
        let ceiling = RepoPatch {
            autonomy_max: Some(autonomy),
            ..RepoPatch::default()
        };
        let repo = RepoRef(REPO_NAME.into());
        let update = Request::RepoUpdate {
            repo,
            patch: ceiling,
        };
        h.cli(update).await.expect("repo update");
    }
    let request = EnqueueRequest {
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some(pipeline.into()),
        title: format!("a change through {pipeline}"),
        brief: "brief".into(),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: Default::default(),
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy,
        origin: None,
    };
    match h.cli(Request::Enqueue(request)).await.expect("enqueue") {
        Reply::Item(item) => item,
        other => panic!("an item: {other:?}"),
    }
}

async fn succeeded(h: &Harness, item: &QueueItem) -> String {
    match h.state(&item.id).await {
        QueueState::Succeeded { summary, .. } => summary,
        other => panic!("the item ships: {other:?}"),
    }
}

async fn keep_armed(h: &Harness, key: &str, record: Value) {
    assert!(record["level"].is_string(), "{record}");
    h.ctx
        .store
        .lock()
        .await
        .kv_set(key, &record.to_string())
        .unwrap();
}

/// A `direct` item delivers into pull request 7, already open on its branch
/// with Archon holding `armed` and GitHub's auto-merge on at `enabled_at`,
/// a change it judged `level`; what `origin` holds is noted at a withdrawal.
async fn redelivered(level: &str, armed: Value, enabled_at: &str) -> (Harness, FakeGh, String) {
    let (h, gh) = delivering().await;
    let item = enqueue(&h, "direct", false).await;
    h.dispatch().await;
    let branch = h.run(&item.id).await.branch;
    gh.open(&branch, "main");
    gh.auto_merge_on(7, enabled_at);
    keep_armed(&h, ARMED_SEVEN, armed).await;
    gh.note_head_at_disable(&origin_of(&h), &branch);
    let stage = h.running().await.remove(0);
    let risk = json!({"risk": {"level": level, "why": "A change."}});
    let outcome = shipped_by(&h, &stage, "Changed it; cargo test passes", risk).await;
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    let summary = succeeded(&h, &item).await;
    (h, gh, summary)
}

#[tokio::test]
async fn a_higher_risk_delivery_withdraws_archon_s_auto_merge_before_its_push() {
    let armed = json!({"level": "low", "enabled_at": ARCHON_ENABLED_AT, "asked_at": null});
    let (h, gh, summary) = redelivered("high", armed, ARCHON_ENABLED_AT).await;

    assert_eq!(gh.heads_at_disable(), ["none"], "withdrawn before the push");
    assert!(summary.contains("auto-merge was turned off"), "{summary}");
    assert_eq!(gh.auto_merge_enabled_at(7), None);
    assert_eq!(h.kv(ARMED_SEVEN).await, None);
    assert_eq!(gh.pr_labels(7).0, ["risk: high"]);
}

#[tokio::test]
async fn a_request_a_person_turned_on_again_is_not_withdrawn() {
    let person = "2026-11-02T08:00:00Z";
    let armed = json!({"level": "low", "enabled_at": ARCHON_ENABLED_AT, "asked_at": null});
    let (h, gh, summary) = redelivered("high", armed, person).await;

    let calls = gh.calls();
    assert!(!calls.iter().any(|c| c == DISABLE_SEVEN), "{calls:?}");
    assert_eq!(gh.auto_merge_enabled_at(7).as_deref(), Some(person));
    assert!(!summary.contains("auto-merge was turned off"), "{summary}");
    assert_eq!(h.kv(ARMED_SEVEN).await, None, "the stale record is dropped");
}

/// An ask whose answer was never read, as after a crash, owns a request
/// GitHub enabled since, and never one a person enabled before it.
#[tokio::test]
async fn an_unread_ask_owns_only_a_request_enabled_since() {
    let asked_at = "2026-11-03T12:00:00Z";
    let armed = json!({"level": "low", "enabled_at": null, "asked_at": asked_at});
    for (enabled_at, ours) in [
        ("2026-11-03T12:00:05Z", true),
        ("2026-11-02T08:00:00Z", false),
    ] {
        let (h, gh, summary) = redelivered("high", armed.clone(), enabled_at).await;
        let withdrawn = gh.calls().iter().any(|c| c == DISABLE_SEVEN);
        assert_eq!(withdrawn, ours, "{enabled_at}: {:?}", gh.calls());
        assert_eq!(gh.auto_merge_enabled_at(7).is_none(), ours, "{enabled_at}");
        assert_eq!(summary.contains("auto-merge was turned off"), ours);
        assert_eq!(h.kv(ARMED_SEVEN).await, None, "{enabled_at}");
        let before_push: &[&str] = if ours { &["none"] } else { &[] };
        assert_eq!(gh.heads_at_disable(), before_push, "{enabled_at}");
    }
}

/// The ask of an ordinary delivery that GitHub refused, or failed for the
/// moment without turning it on, leaves no record of Archon's.
#[tokio::test]
async fn a_failed_auto_merge_ask_leaves_no_record() {
    for said in [
        "Auto merge is not allowed for this repository",
        "HTTP 502: Bad Gateway",
    ] {
        let (h, gh) = delivering().await;
        let item = enqueue(&h, "direct", true).await;
        h.dispatch().await;
        gh.fail_next("pr merge", said);
        let stage = h.running().await.remove(0);
        let risk = json!({"risk": {"level": "low", "why": "One docs line."}});
        let outcome = shipped_by(&h, &stage, "Changed it", risk).await;
        h.settle_running(|_| outcome.clone()).await;
        h.dispatch().await;
        succeeded(&h, &item).await;
        executor::coordination::reconcile(&h.ctx).await.unwrap();

        assert_eq!(gh.count("pr merge"), 1, "{said}: {:?}", gh.calls());
        assert_eq!(gh.auto_merge_enabled_at(1), None, "{said}");
        assert_eq!(h.kv(ARMED_ONE).await, None, "{said}");
    }
}

/// Run a ship agent's item, its runs allowed to merge by themselves, to its
/// ship stage with pull request 7 open on its branch.
async fn ship_agent_reaches_ship(h: &Harness, gh: &FakeGh) -> QueueItem {
    let item = enqueue(h, PIPELINE, true).await;
    h.dispatch().await;
    gh.open(&h.run(&item.id).await.branch, "main");
    h.settle_running(|_| completed("implemented")).await;
    h.dispatch().await;
    h.settle_running(|_| verdict(true)).await;
    h.dispatch().await;
    let ship = h.running().await;
    assert_eq!(ship[0].stage_id, "ship", "{ship:?}");
    item
}

/// The ship agent reports pull request 7 at `level`.
async fn settle_ship_agent(h: &Harness, level: &str) {
    let outcome = StageOutcome::Completed {
        summary: "pushed and asked for auto-merge".into(),
        structured: Some(json!({
            "pr_url": PR_SEVEN,
            "risk": {"level": level, "why": "The agent's call."},
        })),
    };
    h.settle_running(|_| outcome.clone()).await;
}

/// Now, as GitHub writes an `enabledAt`.
fn github_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[tokio::test]
async fn a_low_risk_ship_agent_s_auto_merge_of_a_high_risk_pull_request_is_withdrawn() {
    let (h, gh) = delivering().await;
    let item = ship_agent_reaches_ship(&h, &gh).await;
    gh.label_pr(7, &["risk: high"], "Owner's notes.");
    gh.auto_merge_on(7, &github_now());
    settle_ship_agent(&h, "low").await;

    let summary = succeeded(&h, &item).await;
    assert!(summary.contains("auto-merge was turned off"), "{summary}");
    assert_eq!(gh.auto_merge_enabled_at(7), None);
    assert_eq!(h.kv(ARMED_SEVEN).await, None);
    assert_eq!(gh.pr_labels(7).0, ["risk: high"]);
}

/// A high follow-up by a ship agent that left Archon's earlier low request
/// standing has it withdrawn, and its own level never stands in for it.
#[tokio::test]
async fn a_high_risk_ship_agent_follow_up_withdraws_an_earlier_low_request() {
    let (h, gh) = delivering().await;
    let item = ship_agent_reaches_ship(&h, &gh).await;
    gh.auto_merge_on(7, ARCHON_ENABLED_AT);
    let armed = json!({"level": "low", "enabled_at": ARCHON_ENABLED_AT, "asked_at": null});
    keep_armed(&h, ARMED_SEVEN, armed).await;
    settle_ship_agent(&h, "high").await;

    let summary = succeeded(&h, &item).await;
    assert!(summary.contains("auto-merge was turned off"), "{summary}");
    assert_eq!(gh.auto_merge_enabled_at(7), None);
    assert_eq!(h.kv(ARMED_SEVEN).await, None);
}

/// A ship agent that asked at the pull request's own level keeps its request,
/// recorded as Archon's so a later, riskier delivery withdraws it.
#[tokio::test]
async fn a_ship_agent_s_auto_merge_at_its_own_level_stays_and_is_recorded() {
    let (h, gh) = delivering().await;
    let item = ship_agent_reaches_ship(&h, &gh).await;
    let enabled_at = github_now();
    gh.auto_merge_on(7, &enabled_at);
    settle_ship_agent(&h, "medium").await;

    let summary = succeeded(&h, &item).await;
    assert!(!summary.contains("auto-merge was turned off"), "{summary}");
    assert_eq!(gh.auto_merge_enabled_at(7), Some(enabled_at.clone()));
    let armed: Value = serde_json::from_str(&h.kv(ARMED_SEVEN).await.unwrap()).unwrap();
    assert_eq!(armed["level"], "medium", "{armed}");
    let recorded = armed["enabled_at"].as_str().unwrap();
    assert!(
        recorded.starts_with(enabled_at.trim_end_matches('Z')),
        "{armed}"
    );
}

/// A pull request someone opened on the branch while this delivery pushed is
/// labelled as an existing one: Archon's outranked auto-merge on it is
/// withdrawn under its lock and its own description is never taken for Archon's.
#[tokio::test]
async fn a_pull_request_that_appears_during_the_push_is_treated_as_existing() {
    let (h, gh) = delivering().await;
    let item = enqueue(&h, "direct", false).await;
    h.dispatch().await;
    let theirs = "Someone else's description of this branch.";
    gh.appear_on_create(theirs);
    gh.auto_merge_on(1, ARCHON_ENABLED_AT);
    let armed = json!({"level": "low", "enabled_at": ARCHON_ENABLED_AT, "asked_at": null});
    keep_armed(&h, ARMED_ONE, armed).await;
    let stage = h.running().await.remove(0);
    let risk = json!({"risk": {"level": "high", "why": "Changes delivery."}});
    let outcome = shipped_by(&h, &stage, "Changed it; cargo test passes", risk).await;
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;

    let summary = succeeded(&h, &item).await;
    assert!(summary.contains("auto-merge was turned off"), "{summary}");
    assert_eq!(gh.auto_merge_enabled_at(1), None);
    let (labels, body) = gh.pr_labels(1);
    assert_eq!(labels, ["risk: high"]);
    assert!(body.contains(theirs), "{body}");
    assert!(body.contains("Risk level: high"), "{body}");
}

/// A ship agent's auto-merge on a pull request whose risk cannot be read is
/// turned off while its stage waits to try again.
#[tokio::test]
async fn a_ship_agent_s_auto_merge_is_withdrawn_when_its_risk_cannot_be_judged() {
    let (h, gh) = delivering().await;
    let item = ship_agent_reaches_ship(&h, &gh).await;
    gh.auto_merge_on(7, &github_now());
    gh.fail_next("pr view", "HTTP 502: Bad Gateway");
    settle_ship_agent(&h, "low").await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    assert_eq!(gh.auto_merge_enabled_at(7), None);
    let calls = gh.calls();
    assert!(calls.iter().any(|c| c == DISABLE_SEVEN), "{calls:?}");
    assert_eq!(h.kv(ARMED_SEVEN).await, None);
}

/// A pull request that appeared while this delivery pushed, and whose risk then
/// cannot be read, has Archon's earlier auto-merge on it turned off.
#[tokio::test]
async fn an_appeared_pull_request_s_earlier_request_is_withdrawn_when_it_cannot_be_labelled() {
    let (h, gh) = delivering().await;
    let item = enqueue(&h, "direct", false).await;
    h.dispatch().await;
    gh.appear_on_create("Someone else's description of this branch.");
    gh.auto_merge_on(1, ARCHON_ENABLED_AT);
    let armed = json!({"level": "low", "enabled_at": ARCHON_ENABLED_AT, "asked_at": null});
    keep_armed(&h, ARMED_ONE, armed).await;
    gh.fail_next("pr view", "HTTP 502: Bad Gateway");
    let stage = h.running().await.remove(0);
    let risk = json!({"risk": {"level": "high", "why": "Changes delivery."}});
    let outcome = shipped_by(&h, &stage, "Changed it; cargo test passes", risk).await;
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    assert_eq!(gh.auto_merge_enabled_at(1), None);
    assert_eq!(h.kv(ARMED_ONE).await, None);
    let raised = h.kv("ship_raised:https://github.com/o/r/pull/1").await;
    assert_eq!(
        raised.as_deref(),
        Some("high"),
        "kept for the next delivery"
    );
}

/// A pull request that appeared while this delivery pushed has Archon's earlier
/// auto-merge on it turned off when even its kept risk cannot be written.
#[tokio::test]
async fn an_appeared_pull_request_s_earlier_request_is_withdrawn_when_its_risk_cannot_be_kept() {
    let (h, gh) = delivering().await;
    let item = enqueue(&h, "direct", false).await;
    h.dispatch().await;
    gh.appear_on_create("Someone else's description of this branch.");
    gh.auto_merge_on(1, ARCHON_ENABLED_AT);
    let armed = json!({"level": "low", "enabled_at": ARCHON_ENABLED_AT, "asked_at": null});
    keep_armed(&h, ARMED_ONE, armed).await;
    let raised = "ship_raised:https://github.com/o/r/pull/1";
    h.ctx.store.lock().await.kv_set(raised, "bogus").unwrap();
    let stage = h.running().await.remove(0);
    let risk = json!({"risk": {"level": "high", "why": "Changes delivery."}});
    let outcome = shipped_by(&h, &stage, "Changed it; cargo test passes", risk).await;
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;

    assert_eq!(gh.auto_merge_enabled_at(1), None);
    assert_eq!(h.kv(ARMED_ONE).await, None);
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    assert_eq!(
        gh.count("pr merge"),
        1,
        "only the withdrawal: {:?}",
        gh.calls()
    );
}

/// A ship agent's auto-merge, kept at its level, is turned off when its pull
/// request's risk then cannot be written.
#[tokio::test]
async fn a_ship_agent_s_auto_merge_is_withdrawn_when_its_pull_request_cannot_be_labelled() {
    let (h, gh) = delivering().await;
    let item = ship_agent_reaches_ship(&h, &gh).await;
    gh.auto_merge_on(7, &github_now());
    gh.fail_next_body_write("HTTP 502: Bad Gateway");
    settle_ship_agent(&h, "medium").await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    assert_eq!(gh.auto_merge_enabled_at(7), None);
    let calls = gh.calls();
    assert!(calls.iter().any(|c| c == DISABLE_SEVEN), "{calls:?}");
    assert_eq!(h.kv(ARMED_SEVEN).await, None);
}

/// A person's auto-merge turned on just before Archon's ask that GitHub
/// refused, or that changed nothing, stays theirs.
#[tokio::test]
async fn a_person_s_request_from_just_before_a_refused_ask_stays_theirs() {
    let (h, gh) = delivering().await;
    let item = enqueue(&h, "direct", true).await;
    h.dispatch().await;
    let person = (chrono::Utc::now() - chrono::TimeDelta::seconds(30))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    gh.auto_merge_on(1, &person);
    gh.fail_next("pr merge", "Auto merge is not allowed for this repository");
    let stage = h.running().await.remove(0);
    let risk = json!({"risk": {"level": "low", "why": "One docs line."}});
    let outcome = shipped_by(&h, &stage, "Changed it", risk).await;
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    succeeded(&h, &item).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();

    assert_eq!(gh.count("pr merge"), 1, "{:?}", gh.calls());
    assert_eq!(gh.auto_merge_enabled_at(1), Some(person));
    assert_eq!(h.kv(ARMED_ONE).await, None, "not recorded as Archon's");
}

/// An ask GitHub refused claims no request even when what GitHub shows after
/// it cannot be read: a person's later request is never taken for Archon's.
#[tokio::test]
async fn a_refused_ask_whose_answer_cannot_be_read_back_leaves_no_claim() {
    let (h, gh) = delivering().await;
    let item = enqueue(&h, "direct", true).await;
    h.dispatch().await;
    gh.fail_next("pr merge", "Auto merge is not allowed for this repository");
    gh.fail_view_after_failed_merge("HTTP 502: Bad Gateway");
    let stage = h.running().await.remove(0);
    let risk = json!({"risk": {"level": "low", "why": "One docs line."}});
    let outcome = shipped_by(&h, &stage, "Changed it", risk).await;
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    succeeded(&h, &item).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();

    let calls = gh.calls();
    assert_eq!(gh.count("pr merge"), 1, "{calls:?}");
    let readbacks = calls
        .iter()
        .filter(|c| c.contains("autoMergeRequest"))
        .count();
    assert_eq!(readbacks, 2, "read before the ask and after it: {calls:?}");
    assert_eq!(h.kv(ARMED_ONE).await, None, "no unread claim stays");
}
