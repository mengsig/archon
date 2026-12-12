//! A plain reviewer refused at read time withholds its pass and nothing more:
//! it neither ships a newer head unreviewed nor hides a later reviewer's blocker.

use archon_aether::events::{AetherEvent, EventKind};
use archon_aether::fake::{self, Scripted};
use archon_core::aether_ids::AetherAgentId;
use archon_core::model::Effort;
use archon_core::run::{StageOutcome, StageRun, review_tally_key};
use archon_daemon::executor::{adaptive_reviewer_slot, reviewer_settled};

use crate::common::delivery::{FakeGh, blocker, change, closure};
use crate::common::{Harness, MODEL, REVIEW_MODEL, choice};
use crate::executor::adaptive_item;
use crate::review_rounds::{fail, findings_notes, finish, handle, read_tally, reporter};
use serde_json::{Value, json};

const LOW_CAP: &str = "[models]\nmax_effort = \"low\"\n";

#[tokio::test]
async fn a_later_fail_does_not_refund_the_refused_pass_head() {
    check_refused_head_budget(false).await;
}

#[tokio::test]
async fn a_refused_reader_pruned_before_the_fail_keeps_its_reviewed_head() {
    check_refused_head_budget(true).await;
}

async fn check_refused_head_budget(forget_early: bool) {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    h.repo_config(LOW_CAP);
    let first = reporter(
        &h,
        &stage,
        json!({"verdict": "pass", "head": h1["commit"], "findings": []}),
    );
    handle(&h, &first).await;
    let tally = read_tally(&h, &stage).await;
    assert_eq!(tally["reports"][0]["head"], h1["commit"]);
    assert_eq!(tally["reports"][0]["policy_refused"], true);
    let refused = first.agent.unwrap();
    if forget_early {
        h.backend.forget_delegated(&refused);
    }
    h.repo_config("[models]\nmax_effort = \"high\"\n");
    let h2 = change(&workspace);
    let second = fail(
        &h,
        &stage,
        &h2["commit"],
        Some(&h1["commit"]),
        json!([blocker("invalid input panics")]),
    );
    handle(&h, &second).await;
    let h3 = change(&workspace);
    let third = reporter(
        &h,
        &stage,
        json!({
            "verdict": "pass", "head": h3["commit"], "base": h2["commit"], "findings": [],
            "resolved_findings": [closure(&format!("{}:1", second.agent.unwrap()), &h3["commit"])],
        }),
    );
    handle(&h, &third).await;
    let tally = read_tally(&h, &stage).await;
    assert_eq!(tally["read"].as_array().unwrap().len(), 3, "{tally}");
    change(&workspace);
    let fourth = h.backend.delegate(parent, REVIEW_MODEL);
    let children = h.ctx.backend.descendants(parent).await.unwrap();
    let refusal = adaptive_reviewer_slot(&h.ctx, &stage, parent, &fourth, &children, 1)
        .await
        .unwrap();
    assert!(refusal.is_some_and(|why| why.contains("Three reviewed heads")));
    if forget_early {
        return;
    }
    h.backend.forget_delegated(&refused);
    let children = h.ctx.backend.descendants(parent).await.unwrap();
    let refusal = adaptive_reviewer_slot(&h.ctx, &stage, parent, &fourth, &children, 1)
        .await
        .unwrap();
    assert!(refusal.is_some_and(|why| why.contains("Three reviewed heads")));
}

#[tokio::test]
async fn an_outage_cannot_use_a_refused_pass_to_clear_an_eligible_blocker() {
    check_outage_with_refused_resolution(false).await;
}

#[tokio::test]
async fn an_outage_keeps_an_eligible_blocker_after_its_reviewer_is_pruned() {
    check_outage_with_refused_resolution(true).await;
}

async fn check_outage_with_refused_resolution(prune_first: bool) {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let workspace = h.run(&item.id).await.workspace;
    let fork = crate::common::delivery::record(&workspace);
    let h1 = change(&workspace);
    let first = fail(
        &h,
        &stage,
        &h1["commit"],
        None,
        json!([blocker("loses writes")]),
    );
    handle(&h, &first).await;
    let original = first.agent.unwrap();
    let blocker_id = format!("{original}:1");
    assert_eq!(
        read_tally(&h, &stage).await["fails"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    if prune_first {
        h.backend.forget_delegated(&original);
    }
    let h2 = change(&workspace);
    let refused = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend.set_delegated_effort(&refused, None);
    let mut minor = blocker("incorrect diagnostic");
    minor["severity"] = json!("minor");
    let resolved = if prune_first {
        json!([])
    } else {
        json!([closure(&blocker_id, &h2["commit"])])
    };
    h.backend.complete_delegated(
        &refused,
        json!({
            "verdict": "fail", "head": h2["commit"], "findings": [minor],
            "assigned_range": {"head": h2["commit"], "base": fork["commit"]},
            "resolved_findings": resolved,
        }),
    );
    if prune_first {
        let h3 = change(&workspace);
        let fix = h.backend.delegate(parent, REVIEW_MODEL);
        let resolves_only_the_minor = closure(&format!("{refused}:1"), &h3["commit"]);
        h.backend.complete_delegated(
            &fix,
            json!({
                "verdict": "pass", "head": h3["commit"], "base": h2["commit"], "findings": [],
                "resolved_findings": [resolves_only_the_minor],
            }),
        );
    }
    h.settle_running(|_| StageOutcome::Failed {
        error: "REVIEWER INFRASTRUCTURE: worker lost".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert_eq!(gh.count("pr create"), 0, "{:?}", h.state(&item.id).await);
}

#[tokio::test]
async fn a_pruned_pass_does_not_reclassify_an_unread_outage_blocker() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let fork = crate::common::delivery::record(&workspace);
    let h1 = change(&workspace);
    let first = reporter(
        &h,
        &stage,
        json!({"verdict": "pass", "head": h1["commit"], "findings": []}),
    );
    handle(&h, &first).await;
    let first = first.agent.unwrap();
    assert_eq!(read_tally(&h, &stage).await["review_order"], json!([first]));
    h.backend.forget_delegated(&first);

    let h2 = change(&workspace);
    let mut minor = blocker("incorrect diagnostic");
    minor["severity"] = json!("minor");
    let second = reporter(
        &h,
        &stage,
        json!({
            "verdict": "fail", "head": h2["commit"], "findings": [minor],
            "assigned_range": {"head": h2["commit"], "base": fork["commit"]},
        }),
    );
    assert_ne!(first, second.agent.unwrap());
    let h3 = change(&workspace);
    assert_ne!(h2["commit"], h3["commit"]);
    h.settle_running(|_| StageOutcome::Failed {
        error: "REVIEWER INFRASTRUCTURE: worker lost".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert_eq!(gh.count("pr create"), 0, "{:?}", h.state(&item.id).await);
}

#[tokio::test]
async fn a_refused_pass_retains_independent_trivial_commit_verification() {
    check_trivial_commit_delivery(false).await;
}

#[tokio::test]
async fn a_pruned_legacy_refusal_without_commit_metadata_holds_delivery() {
    check_trivial_commit_delivery(true).await;
}

async fn check_trivial_commit_delivery(head_only: bool) {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let h2 = change(&workspace);
    h.repo_config(LOW_CAP);
    let first = reporter(
        &h,
        &stage,
        json!({
            "verdict": "pass", "head": h1["commit"], "findings": [],
            "trivial_commits": [h2["commit"]],
        }),
    );
    handle(&h, &first).await;
    let tally = read_tally(&h, &stage).await;
    assert_eq!(
        tally["reports"][0]["trivial_commits"],
        json!([h2["commit"]])
    );
    assert_eq!(tally["reports"][0]["policy_refused"], true);
    if head_only {
        prune_head_only_refusal(&h, &stage, first.agent.unwrap(), tally).await;
    }
    h.repo_config("[models]\nmax_effort = \"high\"\n");
    let second = fail(
        &h,
        &stage,
        &h2["commit"],
        None,
        json!([blocker("loses writes")]),
    );
    handle(&h, &second).await;
    let h3 = change(&workspace);
    let third = reporter(
        &h,
        &stage,
        json!({
            "verdict": "pass", "head": h3["commit"], "base": h2["commit"], "findings": [],
            "resolved_findings": [closure(&format!("{}:1", second.agent.unwrap()), &h3["commit"])],
        }),
    );
    handle(&h, &third).await;
    finish(&h, &h3, &[third.agent.unwrap()]).await;
    h.dispatch().await;
    if head_only {
        assert_eq!(gh.count("pr create"), 0, "{:?}", h.state(&item.id).await);
        return;
    }
    assert_eq!(gh.count("pr create"), 1, "{:?}", h.state(&item.id).await);
    assert!(gh.is_draft(1), "{:?}", gh.calls());
    let (_, body) = gh.pr_labels(1);
    assert!(
        body.contains(&format!("trivial-{}", h2["commit"].as_str().unwrap())),
        "{body}"
    );
}

async fn prune_head_only_refusal(
    h: &Harness,
    stage: &StageRun,
    reviewer: AetherAgentId,
    mut tally: Value,
) {
    let old_report = tally["reports"][0].as_object_mut().unwrap();
    assert_eq!(old_report["agent"], reviewer.as_str());
    assert!(old_report["seen"].is_number());
    old_report.remove("policy_refused");
    old_report.remove("trivial_commits");
    old_report.insert("pass".into(), Value::Null);
    old_report.insert("finding_count".into(), Value::Null);
    tally["read"] = json!([]);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&review_tally_key(&stage.id), &tally.to_string())
        .unwrap();
    h.backend.forget_delegated(&reviewer);
}

#[tokio::test]
async fn a_malformed_legacy_review_occupies_its_named_head_slot() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let key = format!("spawn_request:{}", stage.id);
    let mut spawn: Value = serde_json::from_str(&h.kv(&key).await.unwrap()).unwrap();
    assert_eq!(spawn["explicit_reviews"], true);
    spawn["evidenced_reviews"] = false.into();
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &spawn.to_string())
        .unwrap();
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let malformed = reporter(
        &h,
        &stage,
        json!({
            "verdict": "pass", "head": h1["commit"], "base": 42, "findings": [],
        }),
    );
    handle(&h, &malformed).await;
    let tally = read_tally(&h, &stage).await;
    assert_eq!(tally["reports"][0]["head"], h1["commit"]);
    assert!(tally["reports"][0]["coverage_error"].is_string(), "{tally}");
    assert_single_slot_filled(&h, &stage).await;
}

#[tokio::test]
async fn a_refused_pass_does_not_open_a_second_single_reviewer_slot() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    h.repo_config(LOW_CAP);
    let refused = reporter(
        &h,
        &stage,
        json!({"verdict": "pass", "head": h1["commit"], "findings": []}),
    );
    handle(&h, &refused).await;
    let tally = read_tally(&h, &stage).await;
    assert_eq!(tally["reports"][0]["pass"], true);
    assert_eq!(tally["reports"][0]["policy_refused"], true);
    h.repo_config("[models]\nmax_effort = \"high\"\n");
    // Ignore a replacement memo written by an earlier daemon for a readable PASS.
    h.ctx
        .store
        .lock()
        .await
        .kv_set(
            &format!("review_replacements:{}", stage.id),
            &json!([{"original": refused.agent.unwrap(), "head": h1["commit"], "seen": 1,
                 "reader": null, "pass_only": true}])
            .to_string(),
        )
        .unwrap();
    assert_single_slot_filled(&h, &stage).await;
}

async fn assert_single_slot_filled(h: &Harness, stage: &StageRun) {
    let lead = stage.aether_agent.as_ref().unwrap();
    let extra = h.backend.delegate(lead, REVIEW_MODEL);
    let children = h.ctx.backend.descendants(lead).await.unwrap();
    assert_eq!(children.len(), 2);
    let refusal = adaptive_reviewer_slot(&h.ctx, stage, lead, &extra, &children, 1)
        .await
        .unwrap()
        .expect("the existing review occupies the slot");
    assert!(
        refusal.contains("already has its 1 reviewer(s)"),
        "{refusal}"
    );
}

#[tokio::test]
async fn a_refused_whole_change_fail_cannot_pass_after_later_round_classification() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let workspace = h.run(&item.id).await.workspace;
    let fork = crate::common::delivery::record(&workspace);
    let h1 = change(&workspace);
    let first = reporter(
        &h,
        &stage,
        json!({"verdict": "pass", "head": h1["commit"], "findings": []}),
    );
    handle(&h, &first).await;
    let refused = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend.set_delegated_effort(&refused, None);
    let h2 = change(&workspace);
    let mut minor = blocker("incorrect diagnostic");
    minor["severity"] = json!("minor");
    h.backend.complete_delegated(
        &refused,
        json!({
            "verdict": "fail", "head": h2["commit"], "findings": [minor],
            "assigned_range": {"head": h2["commit"], "base": fork["commit"]},
        }),
    );
    reviewer_settled(&h.ctx, parent, &refused).await.unwrap();
    let tally = read_tally(&h, &stage).await;
    assert_eq!(
        tally["read"],
        json!([first.agent.unwrap(), refused]),
        "{tally}"
    );
    assert_eq!(tally["reports"][1]["pass"], true);
    assert_eq!(tally["reports"][1]["policy_refused"], true);
    let gh = FakeGh::install(&h);
    finish(&h, &h2, &[refused]).await;
    h.dispatch().await;
    assert_eq!(gh.count("pr create"), 0, "{:?}", h.state(&item.id).await);
}

#[tokio::test]
async fn a_fallback_allowance_does_not_cover_a_changed_effort_on_the_same_task() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let workspace = h.run(&item.id).await.workspace;
    let head = change(&workspace);
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    h.repo_config("[models]\nmax_effort = \"medium\"\n");
    let child = h.ctx.backend.descendants(parent).await.unwrap().remove(0);
    assert_eq!(child.agent, reviewer);
    assert_eq!(child.effort, Some(Effort::Medium));
    let task = child.task.unwrap();
    let memo = json!({
        "task": task,
        "refusal": null,
        "observed": {"model": child.model, "effort": Effort::Medium},
    });
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&format!("link_eligible_{reviewer}"), &memo.to_string())
        .unwrap();
    h.backend
        .set_delegated_effort(&reviewer, Some(Effort::High));
    h.backend.complete_delegated(
        &reviewer,
        json!({"verdict": "pass", "head": head["commit"], "findings": []}),
    );
    reviewer_settled(&h.ctx, parent, &reviewer).await.unwrap();
    assert_refused_pass_holds_delivery(&h, &stage, &head, reviewer).await;
}

#[tokio::test]
async fn a_changed_reviewer_model_cannot_bypass_its_issued_plan() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let workspace = h.run(&item.id).await.workspace;
    let head = change(&workspace);
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    admit_reviewer(&h, &stage, &reviewer).await;
    h.backend.set_delegated_model(&reviewer, MODEL);
    h.backend.complete_delegated(
        &reviewer,
        json!({"verdict": "pass", "head": head["commit"], "findings": []}),
    );
    reviewer_settled(&h.ctx, parent, &reviewer).await.unwrap();
    assert_refused_pass_holds_delivery(&h, &stage, &head, reviewer).await;
}

async fn assert_refused_pass_holds_delivery(
    h: &Harness,
    stage: &StageRun,
    ship: &Value,
    reviewer: AetherAgentId,
) {
    let tally = read_tally(h, stage).await;
    assert_eq!(tally["read"], json!([reviewer]));
    assert_eq!(tally["reports"][0]["pass"], true);
    assert_eq!(tally["reports"][0]["policy_refused"], true);
    let gh = FakeGh::install(h);
    finish(h, ship, &[reviewer]).await;
    h.dispatch().await;
    assert_eq!(gh.count("pr create"), 0, "{:?}", gh.calls());
}

#[tokio::test]
async fn replay_keeps_a_saved_admission_with_an_unchecked_marker() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let workspace = h.run(&item.id).await.workspace;
    let head = change(&workspace);
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    let created = admit_reviewer(&h, &stage, &reviewer).await;

    let unchecked = format!("link_unchecked_{reviewer}");
    h.ctx.store.lock().await.kv_set(&unchecked, "1").unwrap();
    h.repo_config(LOW_CAP);
    h.catalog_server.set_default("cancel", Scripted::ok());
    handle(&h, &created).await;
    assert!(h.catalog_server.received_named("cancel").is_empty());
    assert!(h.kv(&unchecked).await.is_none());
    h.backend.complete_delegated(
        &reviewer,
        json!({"verdict": "pass", "head": head["commit"], "findings": []}),
    );
    reviewer_settled(&h.ctx, parent, &reviewer).await.unwrap();
    assert_eq!(read_tally(&h, &stage).await["read"], json!([reviewer]));
}

async fn admit_reviewer(h: &Harness, stage: &StageRun, reviewer: &AetherAgentId) -> AetherEvent {
    let parent = stage.aether_agent.as_ref().unwrap();
    let key = format!("spawn_request:{}", stage.id);
    let mut spawn: Value = serde_json::from_str(&h.kv(&key).await.unwrap()).unwrap();
    spawn["issued_reviewers"] = json!([choice(REVIEW_MODEL, Effort::Medium)]);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &spawn.to_string())
        .unwrap();
    let model = REVIEW_MODEL.parse().unwrap();
    let mut held = fake::agent(reviewer.as_str(), None);
    held["role"] = json!("reviewer");
    held["model"] = json!(model);
    held["config"]["effort"] = json!(Effort::Medium);
    h.catalog_server
        .set_default("get_agent", Scripted::reply("agent", held));
    let created = AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: Some(parent.clone()),
        run: None,
        kind: EventKind::AgentCreated {
            model,
            name: reviewer.to_string(),
        },
    };
    handle(h, &created).await;
    assert!(h.kv(&format!("link_eligible_{reviewer}")).await.is_some());
    assert!(h.kv(&format!("link_unchecked_{reviewer}")).await.is_none());
    created
}

/// The only reviewer passed H1 under a cap tightened before the read; the lead
/// ships H2 naming it. The base holds the stale pass; so must the head.
#[tokio::test]
async fn a_refused_pass_on_an_older_head_does_not_ship_the_newer_head() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let pass = reporter(
        &h,
        &stage,
        json!({"verdict": "pass", "head": h1["commit"], "findings": []}),
    );
    h.repo_config(LOW_CAP);
    handle(&h, &pass).await;
    let h2 = change(&workspace);
    assert_ne!(h1["commit"], h2["commit"]);
    finish(&h, &h2, &[pass.agent.clone().unwrap()]).await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert_eq!(gh.count("pr create"), 0, "{state:?}");
}

/// A blocked verdict still counts after a readable, policy-refused PASS.
#[tokio::test]
async fn a_refused_pass_does_not_hide_a_later_reviewer_s_blocker() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let first = reporter(
        &h,
        &stage,
        json!({"verdict": "pass", "head": h1["commit"], "findings": []}),
    );
    h.repo_config(LOW_CAP);
    handle(&h, &first).await;
    h.repo_config("[models]\nmax_effort = \"high\"\n");
    let h2 = change(&workspace);
    let findings = json!([blocker("corrupts saved output")]);
    let second = fail(&h, &stage, &h2["commit"], Some(&h1["commit"]), findings);
    handle(&h, &second).await;
    let tally = read_tally(&h, &stage).await;
    let fails = tally["fails"].as_array().expect("a fails list");
    assert!(!fails.is_empty(), "{tally}");
    assert_eq!(tally["reports"][0]["pass"], true);
    assert_eq!(tally["reports"][0]["policy_refused"], true);
}

async fn unreadable_review(h: &Harness, lead: &StageRun, head: &Value) {
    let parent = lead.aether_agent.as_ref().unwrap();
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    let malformed = StageOutcome::Completed {
        summary: "No verdict was recorded.".into(),
        structured: Some(json!({"head": head})),
    };
    for _ in 0..2 {
        h.backend
            .complete_delegated_with(&reviewer, malformed.clone());
        reviewer_settled(&h.ctx, parent, &reviewer).await.unwrap();
    }
    assert_eq!(h.backend.reopens().len(), 1);
    assert!(h.backend.notes().iter().any(|(to, text)| {
        to == parent
            && text.contains("one fresh reviewer for the same diff")
            && text.contains(head.as_str().unwrap())
    }));
}

#[tokio::test]
async fn a_noncovering_replacement_fail_exhausts_the_slot() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let h2 = change(&workspace);
    unreadable_review(&h, &stage, &h2["commit"]).await;
    let bad = fail(
        &h,
        &stage,
        &h1["commit"],
        None,
        json!([blocker("invalid input panics")]),
    );
    handle(&h, &bad).await;

    let third = h.backend.delegate(parent, REVIEW_MODEL);
    let children = h.ctx.backend.descendants(parent).await.unwrap();
    let refusal = adaptive_reviewer_slot(&h.ctx, &stage, parent, &third, &children, 1)
        .await
        .unwrap();
    assert!(
        refusal.is_some_and(
            |reason| reason.contains("the replacement could not supply a review record")
        )
    );
    assert_eq!(read_tally(&h, &stage).await["read"], json!([]));
}

#[tokio::test]
async fn a_noncovering_replacement_fail_cannot_clear_an_earlier_blocker() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let first = fail(
        &h,
        &stage,
        &h1["commit"],
        None,
        json!([blocker("first bug")]),
    );
    handle(&h, &first).await;
    let r1 = format!("{}:1", first.agent.unwrap());
    let h2 = change(&workspace);
    unreadable_review(&h, &stage, &h2["commit"]).await;
    let h3 = change(&workspace);
    let bad = reporter(
        &h,
        &stage,
        json!({
            "verdict": "fail", "head": h3["commit"], "base": h1["commit"],
        "resolved_findings": [closure(&r1, &h3["commit"])], "findings": [blocker("second bug")],
        }),
    );
    handle(&h, &bad).await;

    let notes = findings_notes(&h);
    assert!(
        notes.last().is_some_and(|note| note.contains(&r1)),
        "{notes:?}"
    );
    let tally = read_tally(&h, &stage).await;
    assert_eq!(tally["fails"].as_array().unwrap().len(), 1, "{tally}");
}

#[tokio::test]
async fn a_covering_replacement_fail_leaves_room_for_the_fix_review() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    unreadable_review(&h, &stage, &h1["commit"]).await;
    let found = fail(
        &h,
        &stage,
        &h1["commit"],
        None,
        json!([blocker("invalid input panics")]),
    );
    handle(&h, &found).await;
    let found = found.agent.unwrap();

    let h2 = change(&workspace);
    let fixed = reporter(
        &h,
        &stage,
        json!({
            "verdict": "pass", "head": h2["commit"], "base": h1["commit"],
        "resolved_findings": [closure(&format!("{found}:1"), &h2["commit"])], "findings": [],
        }),
    );
    handle(&h, &fixed).await;
    let fixed = fixed.agent.unwrap();
    let tally = read_tally(&h, &stage).await;
    assert_eq!(tally["read"], json!([found, fixed]), "{tally}");
    finish(&h, &h2, &[found, fixed]).await;
    h.dispatch().await;
    assert_eq!(gh.count("pr create"), 1, "{:?}", h.state(&item.id).await);
    let saved = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    let review = archon_pipeline::review::on_record(saved.structured.as_ref());
    assert!(
        review.is_some_and(|line| line.starts_with("REVIEW: pass")),
        "{saved:?}"
    );
}

/// An eligible H1 blocker survives a reviewer outage when only a refused H2
/// pass resolves it: the outage rescan withholds that pass, as the gate does.
#[tokio::test]
async fn a_refused_pass_resolves_no_blocker_in_an_outage() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let findings = json!([blocker("corrupts saved output")]);
    let first = fail(&h, &stage, &h1["commit"], None, findings);
    let id = format!("{}:1", first.agent.as_ref().unwrap());
    handle(&h, &first).await;
    let h2 = change(&workspace);
    let verdict = json!({
        "verdict": "pass", "head": h2["commit"], "base": h1["commit"],
        "resolved_findings": [closure(&id, &h2["commit"])], "findings": []
    });
    let pass = reporter(&h, &stage, verdict);
    h.repo_config(LOW_CAP);
    handle(&h, &pass).await;
    h.settle_running(|_| StageOutcome::Failed {
        error: "Reviewer infrastructure: provider outage".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert_eq!(gh.count("pr create"), 0, "{state:?}");
}
