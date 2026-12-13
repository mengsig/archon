//! The delivery archond makes itself (ARCHITECTURE §8.7): no agent ships a
//! built-in pipeline. What is proved before anything leaves the machine,
//! the pull request found or opened once, a restart mid-delivery, the review
//! level an item asks for, `direct`, and a stage that escalates.

mod local_cap;
mod review_delivery;

use crate::common;

use std::path::Path;
use std::process::Command;

use archon_core::aether_ids::AetherAgentId;
use archon_core::autonomy::{AutonomyPatch, MergeMode, ReviewLevel};
use archon_core::error::ArchonError;
use archon_core::notify::NotificationKind;
use archon_core::outcome::{Correction, FailureClass};
use archon_core::ports::resumed_reply_outcome;
use archon_core::protocol::{EnqueueRequest, Reply, RepoPatch, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::repo::{Attribution, ShipMode};
use archon_core::run::{PipelineRun, StageOutcome, StageRun};
use archon_core::steer::Steer;
use archon_daemon::executor;
use archon_daemon::triggers::{self, TriggerEvent};
use common::delivery::{
    FakeGh, add_origin, change, origin_of, pass_by, pushed, record, shipped_by, verdict_on,
};
use common::{Harness, REPO_NAME, REVIEW_MODEL, REVIEWED, REVIEWED_TOML, git, verdict};
use serde_json::{Value, json};

const PR_ONE: &str = "https://github.com/o/r/pull/1";

#[tokio::test]
async fn validation_failures_refuse_delivery_without_retry() {
    for (message, action, wrong_action) in [
        (
            "GraphQL: No commits between main and feature (createPullRequest)",
            "add commits to",
            "check that head branch",
        ),
        (
            "GraphQL: Base sha can't be blank, No commits between main and feature, Base ref must be a branch (createPullRequest)",
            "check that base branch",
            "add commits to",
        ),
        (
            "GraphQL: Head sha can't be blank, Base sha can't be blank, No commits between main and feature, Head ref must be a branch (createPullRequest)",
            "check that head branch",
            "add commits to",
        ),
        (
            "GraphQL: No commits between main and feature, Base ref must be a branch, Head ref must be a branch (createPullRequest)",
            "exists and head branch",
            "add commits to",
        ),
    ] {
        let (h, gh) = delivering().await;
        let (item, run) = started(&h, "direct").await;
        gh.fail_next("pr create", message);
        settle_changed(&h, json!({})).await;
        let error = failed(&h, &item).await;
        assert!(error.contains(action), "{error}");
        assert!(!error.contains(wrong_action), "{error}");
        assert!(error.contains(message), "{error}");
        assert_eq!(gh.count("pr create"), 1);
        assert!(h.kv(&format!("ship_retry:{}", run.id)).await.is_none());
    }
}

#[tokio::test]
async fn create_transport_failure_is_retried() {
    let (mut h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    gh.fail_next("pr create", "HTTP 502: Bad Gateway");
    settle_changed(&h, json!({})).await;
    let key = format!("ship_retry:{}", run.id);
    assert!(h.kv(&key).await.is_some());
    assert_eq!(gh.count("pr create"), 1);
    let due = json!({"failures": 1, "next_at": "2000-01-01T00:00:00Z"});
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &due.to_string())
        .unwrap();
    h.restart();
    executor::recover(&h.ctx).await.unwrap();
    h.dispatch().await;
    assert!(succeeded(&h, &item).await.contains(PR_ONE));
    assert_eq!(gh.count("pr create"), 2);
}

/// `direct`, the quick build, opens a normal pull request for an item that
/// belongs to no atomic initiative: nothing reviews it and nothing drafts it.
#[tokio::test]
async fn a_direct_item_opens_a_ready_pull_request() {
    let h = Harness::with_config(Default::default()).await;
    add_origin(&h);
    let gh = FakeGh::install(&h);
    let (item, _) = started(&h, "direct").await;
    assert_eq!(
        item.autonomy.review,
        ReviewLevel::None,
        "direct holds no review"
    );
    assert_eq!(item.initiative, None, "no atomic initiative drafts it");
    settle_changed(&h, json!({})).await;
    assert!(succeeded(&h, &item).await.contains(PR_ONE));
    assert_eq!(gh.count("pr create"), 1);
    assert!(!gh.is_draft(1), "{:?}", gh.calls());
}

/// A `direct` record carrying a `review` object gets its stage's repair turn:
/// the quick build takes no review.
#[tokio::test]
async fn a_direct_record_with_a_review_is_refused() {
    let (h, gh) = delivering().await;
    let (item, _) = started(&h, "direct").await;
    let review = json!({"review": {"verdict": "pass", "reviewers": ["agt_x"]}});
    let stage = h.running().await.remove(0);
    let outcome = shipped_by(&h, &stage, "Changed it; cargo test passes", review).await;
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    in_repair_turn(&h, &item, "this stage takes no review").await;
    assert_eq!(gh.count("pr create"), 0, "nothing ships before the rewrite");
}

#[tokio::test]
async fn listed_pr_wins_over_create_validation_failure() {
    let (h, gh) = delivering().await;
    let (item, _) = started(&h, "direct").await;
    gh.refuse_after_create("GraphQL: No commits between main and feature (createPullRequest)");
    settle_changed(&h, json!({})).await;
    assert!(succeeded(&h, &item).await.contains(PR_ONE));
    assert_eq!(gh.count("pr create"), 1);
}

#[tokio::test]
async fn capped_follow_ups_survive_lost_create_and_issue_replies() {
    let mut h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let built = capped_review(&h, &run, false, &["tighten the help text".into()]).await;
    gh.lose_next_create_reply();
    let head = built["commit"].as_str().unwrap().to_owned();
    settle_with(&h, built).await;
    assert!(gh.is_draft(1));
    gh.lose_next_review_reply();
    retry_cap_delivery(&mut h, &run).await;
    assert!(gh.review_entry("issue-1").contains("tighten the help text"));

    assert!(succeeded(&h, &item).await.contains(PR_ONE));
    let verified = h
        .ctx
        .store
        .lock()
        .await
        .run_review(&run.id)
        .unwrap()
        .unwrap();
    assert_eq!(verified.head, head);
    assert!(!gh.is_draft(1));
    assert_eq!(gh.count("pr create"), 1);
    assert_eq!(gh.count("api --hostname github.com --method POST"), 1);
    assert!(gh.pr_labels(1).1.contains("tighten the help text"));
}

#[tokio::test]
async fn the_cap_never_readies_a_fourth_unreviewed_head() {
    for titles in [vec![], vec!["extra note".into()]] {
        let h = Harness::new().await;
        let gh = FakeGh::install(&h);
        let item = crate::executor::adaptive_item(&h).await;
        let run = h.run(&item.id).await;
        capped_review(&h, &run, false, &titles).await;
        let fourth = change(&run.workspace);
        settle_with(&h, fourth).await;
        assert_eq!(gh.count("pr create"), 0);
        assert!(
            h.ctx
                .store
                .lock()
                .await
                .run_review(&run.id)
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn a_fourth_completed_review_cannot_authorize_delivery() {
    for forget_first in [false, true] {
        let h = Harness::new().await;
        let gh = FakeGh::install(&h);
        let item = crate::executor::adaptive_item(&h).await;
        let run = h.run(&item.id).await;
        let lead = h.running().await.remove(0);
        let agent = lead.aether_agent.as_ref().unwrap();
        capped_review(&h, &run, false, &[]).await;
        if forget_first {
            let readers = h.ctx.backend.descendants(agent).await.unwrap();
            executor::reviewer_settled(&h.ctx, agent, &readers[2].agent)
                .await
                .unwrap();
            h.backend.forget_delegated(&readers[0].agent);
        }
        let fourth = change(&run.workspace);
        cap_read(
            &h,
            &lead,
            json!({"head":fourth["commit"], "verdict":"pass", "findings":[]}),
        );
        settle_with(&h, fourth).await;
        assert_eq!(gh.count("pr create"), 0);
        assert!(
            h.ctx
                .store
                .lock()
                .await
                .run_review(&run.id)
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn passing_advisories_on_a_reused_pr_keep_the_existing_body_and_verified_head() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let lead = h.running().await.remove(0);
    let mut built = change(&run.workspace);
    built["pr"]["body"] = "x".repeat(31000).into();
    cap_read(
        &h,
        &lead,
        json!({"head":built["commit"],"verdict":"pass","findings":[{"blocking":false,"title":"clarify the example"}]}),
    );
    gh.open(&run.branch, "main");
    let original = "Operator context\n\n```html\n<!-- archon-risk -->\nKeep the release criteria\n<!-- /archon-risk -->\n```";
    gh.label_pr(7, &[], original);
    settle_with(&h, built).await;
    assert!(succeeded(&h, &item).await.contains("/pull/7"));
    assert_eq!(
        gh.count("api --hostname github.com --paginate repos/o/r/issues"),
        0
    );
    let body = gh.pr_labels(7).1;
    assert!(body.contains(original) && body.contains("clarify the example"));
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .run_review(&run.id)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn a_long_operator_body_survives_ordinary_advisory_publication() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let lead = h.running().await.remove(0);
    let built = change(&run.workspace);
    cap_read(
        &h,
        &lead,
        json!({"head":built["commit"],"verdict":"pass","findings":[{"title":"clarify example","blocking":false}]}),
    );
    let original = format!(
        "{}\n```html\n<!-- archon-risk -->\nOperator acceptance criteria\n<!-- /archon-risk -->\n```",
        "x".repeat(60_000)
    );
    gh.open(&run.branch, "main");
    gh.label_pr(7, &[], &original);
    settle_with(&h, built).await;
    assert!(succeeded(&h, &item).await.contains("/pull/7"));
    assert_eq!(gh.pr_labels(7).1, original);
    assert!(gh.review_entry("issue-1").contains("clarify example"));
    assert!(gh.review_entry("issue-2").contains("/issues/2"));
}

#[tokio::test]
async fn capped_issue_link_fits_a_full_operator_draft_and_ignores_example_markers() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let built = capped_review(&h, &run, false, &["update the documentation".into()]).await;
    let marker = format!("<!-- archon:review-cap-draft:{} -->", run.id);
    let manual =
        format!("{marker}\n\n> {marker}\n\n```html\n{marker}\n```\n\n<pre>\n{marker}\n</pre>");
    let padding = "x".repeat(65_536 - manual.chars().count() - 2);
    gh.open(&run.branch, "main");
    gh.draft(7, true);
    gh.label_pr(7, &[], &format!("{manual}\n\n{padding}"));
    settle_with(&h, built).await;
    assert!(succeeded(&h, &item).await.contains("/pull/7"));
    assert_eq!(gh.count("pr create"), 0);
    assert_eq!(gh.count("pr ready"), 0);
    assert!(gh.is_draft(7), "{:?}", gh.calls());
    let body = gh.pr_labels(7).1;
    assert!(
        body.contains("https://github.com/o/r/issues/2")
            || gh
                .review_entry("issue-2")
                .contains("https://github.com/o/r/issues/2")
    );
    assert!(body.contains(&marker));
}

#[tokio::test]
async fn capped_blockers_publish_a_draft_then_one_fix_round_and_blocker_notice() {
    let mut h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let titles = (0..45)
        .map(|i| format!("drops the tail {i}: {}", "x".repeat(100)))
        .collect::<Vec<_>>();
    let built = capped_review(&h, &run, true, &titles).await;
    let head = built["commit"].clone();
    gh.open(&run.branch, "main");
    let operator_body = format!(
        "{}\n```html\n<!-- archon-summary -->\nOperator release criteria\n<!-- /archon-summary -->\n```",
        "x".repeat(65_400)
    );
    gh.label_pr(7, &[], &operator_body);
    gh.lose_next_review_reply();
    settle_with(&h, built).await;
    assert!(gh.is_draft(7), "{:?}", gh.calls());
    assert!(h.running().await.is_empty(), "fix waits for the note");
    let origin = origin_of(&h);
    let initial = full_review_findings(&origin, &gh.review_entry("issue-1"));
    retry_cap_delivery(&mut h, &run).await;
    assert_eq!(gh.pr_labels(7).1, operator_body);
    let note = gh.review_entry("issue-1");
    assert_eq!(note.matches("## Review blockers").count(), 1);
    assert!(note.contains("drops the tail") && initial.contains("drops the tail 44"));
    assert_eq!(full_review_findings(&origin, &note), initial);
    let refs = git(&origin, &["for-each-ref", "refs/archon/evidence/"]);
    assert_eq!(refs.lines().count(), 1);
    let fix = h.running().await.pop().unwrap();
    assert_eq!(fix.attempt, 2);
    let built = change(&run.workspace);
    cap_read(
        &h,
        &fix,
        json!({"head":built["commit"], "base":head, "verdict":"fail",
        "findings":[common::delivery::blocker("second blocker")]}),
    );
    settle_with(&h, built).await;
    assert!(failed(&h, &item).await.contains("/pull/7"));
    assert!(h.running().await.is_empty());
    assert_eq!(h.notices(NotificationKind::Blocker).await.len(), 1);
    assert!(gh.is_draft(7));
    assert_eq!(gh.count("pr ready"), 1, "only the conversion to draft");
    assert_eq!(gh.pr_labels(7).1, operator_body);
    let update = gh.review_entry("issue-3");
    assert_eq!(update.matches("## Review blockers").count(), 1);
    assert!(full_review_findings(&origin, &update).contains("second blocker"));
    assert_eq!(gh.review_entry("issue-1"), note);
}

#[tokio::test]
async fn a_lost_inline_blocker_note_reply_keeps_the_operator_text_on_retry() {
    let mut h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let built = capped_review(&h, &run, true, &["drops the tail".into()]).await;
    gh.open(&run.branch, "main");
    let original = "Operator acceptance criteria\n\n```html\n<!-- archon-evidence -->\nKeep this example\n<!-- /archon-evidence -->\n```";
    gh.label_pr(7, &[], original);
    gh.lose_next_blocker_note_reply();
    settle_with(&h, built).await;
    assert!(gh.is_draft(7));
    assert!(h.running().await.is_empty());
    retry_cap_delivery(&mut h, &run).await;
    let body = gh.pr_labels(7).1;
    assert_eq!(body.matches("## Review blockers").count(), 1);
    assert!(body.contains(original));
    assert_eq!(h.running().await.pop().unwrap().attempt, 2);
}

#[tokio::test]
async fn capped_blocker_note_publishes_when_origin_rejects_evidence_refs() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let origin = origin_of(&h);
    git(
        &origin,
        &["config", "receive.hideRefs", "refs/archon/evidence/"],
    );
    let titles = (0..45)
        .map(|i| format!("finding {i}: {}", "x".repeat(100)))
        .collect::<Vec<_>>();
    let built = capped_review(&h, &run, true, &titles).await;
    settle_with(&h, built).await;

    assert!(gh.is_draft(1));
    assert_eq!(gh.count("pr ready"), 0);
    let body = gh.pr_labels(1).1;
    assert!(body.contains("## Review blockers"));
    let artifact = format!("review-findings-{}.txt", run.id);
    assert!(body.contains(&artifact));
    let full = std::fs::read_to_string(
        h.ctx
            .paths
            .artifacts()
            .join(item.id.as_str())
            .join(artifact),
    )
    .unwrap();
    assert!(full.contains("finding 44"));
    assert_eq!(h.running().await.pop().unwrap().attempt, 2);
}

fn full_review_findings(origin: &Path, body: &str) -> String {
    let commit = body
        .split_once("/blob/")
        .unwrap()
        .1
        .split('/')
        .next()
        .unwrap();
    assert_eq!(commit.len(), 40);
    let text = git(origin, &["show", &format!("{commit}:review-findings.txt")]);
    assert!(!text.is_empty());
    text
}

#[tokio::test]
async fn capped_draft_becomes_ready_after_its_fix_delta_passes() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let lead = h.running().await.pop().unwrap();
    let agent = lead.aether_agent.as_ref().unwrap();
    let built = capped_review(&h, &run, true, &["drops the tail".into()]).await;
    let readers = h.ctx.backend.descendants(agent).await.unwrap();
    assert_eq!(readers.len(), 3);
    executor::reviewer_settled(&h.ctx, agent, &readers[2].agent)
        .await
        .unwrap();
    let base = built["commit"].clone();
    settle_with(&h, built).await;
    assert!(gh.is_draft(1));
    let body = gh.pr_labels(1).1;
    let id = format!("{}:1", readers[2].agent);
    assert!(body.contains(&id), "the draft lists the blocker to resolve");
    let padding = "x".repeat(65_536 - body.chars().count() - 2);
    gh.label_pr(1, &[], &format!("{body}\n\n{padding}"));
    gh.fail_next("pr view", "HTTP 502: Bad Gateway");
    let fix = h.running().await.pop().unwrap();
    assert_eq!(fix.attempt, 2);
    let built = change(&run.workspace);
    cap_read(
        &h,
        &fix,
        json!({"head":built["commit"], "base":base, "verdict":"pass", "findings":[], "resolved_findings":[common::delivery::closure(&id, &built["commit"])]}),
    );
    h.backend.forget_delegated(&readers[0].agent);
    settle_with(&h, built).await;
    let saved = h.ctx.store.lock().await.stage_run(&fix.id).unwrap();
    assert!(
        matches!(
            h.state(&item.id).await,
            archon_core::queue::QueueState::Succeeded { .. }
        ),
        "{:?} {:?}",
        saved.state,
        saved.structured
    );
    assert!(succeeded(&h, &item).await.contains(PR_ONE));
    assert!(!gh.is_draft(1));
    assert_eq!(gh.count("pr ready"), 1);
    assert!(!gh.pr_labels(1).1.contains("## Review blockers"));
    assert!(h.notices(NotificationKind::Blocker).await.is_empty());
}

async fn capped_review(h: &Harness, run: &PipelineRun, blocking: bool, titles: &[String]) -> Value {
    let lead = h.running().await.pop().unwrap();
    for round in 1..=3 {
        let built = change(&run.workspace);
        let findings = if round == 3 {
            Value::Array(
                titles
                    .iter()
                    .map(|title| {
                        if blocking {
                            common::delivery::blocker(title)
                        } else {
                            json!({"title":title, "blocking":false})
                        }
                    })
                    .collect(),
            )
        } else if round == 2 && blocking {
            let mut advisory = common::delivery::blocker("bounded retry");
            advisory.as_object_mut().unwrap().remove("severity");
            json!([advisory])
        } else {
            json!([])
        };
        let verdict = if round >= 2 && blocking {
            "fail"
        } else {
            "pass"
        };
        cap_read(
            h,
            &lead,
            json!({"head":built["commit"], "verdict":verdict, "findings":findings}),
        );
        if round == 3 {
            return built;
        }
    }
    unreachable!("the cap is three reads")
}

fn cap_read(h: &Harness, stage: &StageRun, result: Value) {
    let reviewer = h
        .backend
        .delegate(stage.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    h.backend.complete_delegated(&reviewer, result);
}

async fn retry_cap_delivery(h: &mut Harness, run: &PipelineRun) {
    let key = format!("ship_retry:{}", run.id);
    assert!(h.kv(&key).await.is_some(), "the delivery is held for retry");
    let due = json!({"failures":1, "next_at":"2000-01-01T00:00:00Z"});
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &due.to_string())
        .unwrap();
    h.restart();
    executor::recover(&h.ctx).await.unwrap();
    h.dispatch().await;
}

/// A harness whose repository has an `origin` and whose `gh` keeps the pull
/// requests archond opens.
async fn delivering() -> (Harness, FakeGh) {
    let h = Harness::new().await;
    h.add_pipeline(REVIEWED, REVIEWED_TOML);
    add_origin(&h);
    let gh = FakeGh::install(&h);
    (h, gh)
}

/// Enqueue into `pipeline` with no model plan, asking for `autonomy`.
async fn enqueue(
    h: &Harness,
    pipeline: &str,
    autonomy: AutonomyPatch,
) -> Result<QueueItem, ArchonError> {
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
    match h.cli(Request::Enqueue(request)).await? {
        Reply::Item(item) => Ok(item),
        other => panic!("enqueue replied {other:?}"),
    }
}

/// An item on `pipeline`, dispatched: its first stage's agent runs.
async fn started(h: &Harness, pipeline: &str) -> (QueueItem, PipelineRun) {
    let item = enqueue(h, pipeline, AutonomyPatch::default())
        .await
        .expect("enqueue");
    h.dispatch().await;
    let run = h.run(&item.id).await;
    (item, run)
}

/// The one running stage commits a change and completes with its ship
/// record, plus `extra`; then the dispatcher runs once.
async fn settle_changed(h: &Harness, extra: Value) -> StageRun {
    let stage = h.running().await.remove(0);
    let outcome = shipped_by(h, &stage, "Changed it; cargo test passes", extra).await;
    let settled = h.settle_running(|_| outcome.clone()).await;
    assert_eq!(settled.len(), 1, "one agent ran");
    h.dispatch().await;
    stage
}

/// The one running stage completes with `structured`, written beforehand.
async fn settle_with(h: &Harness, structured: Value) {
    let outcome = StageOutcome::Completed {
        summary: "Changed it".into(),
        structured: Some(structured),
    };
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
}

async fn succeeded(h: &Harness, item: &QueueItem) -> String {
    match h.state(&item.id).await {
        QueueState::Succeeded { summary, .. } => summary,
        other => panic!("the item ships: {other:?}"),
    }
}

async fn failed(h: &Harness, item: &QueueItem) -> String {
    match h.state(&item.id).await {
        QueueState::Failed { error, .. } => error,
        other => panic!("the item fails: {other:?}"),
    }
}

/// The item still runs, in its stage's one repair turn, whose objective
/// quotes `refusal`: finished work is not lost to its record. Returns it.
async fn in_repair_turn(h: &Harness, item: &QueueItem, refusal: &str) -> String {
    assert_eq!(
        h.state(&item.id).await.kind(),
        "running",
        "repaired in stage"
    );
    let requests = h.backend.requests();
    let objective = requests
        .last()
        .expect("the repair's request")
        .objective
        .clone();
    assert!(
        objective.contains("Archon record repair: attempt 1"),
        "{objective}"
    );
    assert!(objective.contains(refusal), "{objective}");
    objective
}

fn stage_labels(h: &Harness) -> Vec<String> {
    let requests = h.backend.requests();
    let label = |r: &archon_core::ports::SpawnRequest| r.labels["archon.stage"].clone();
    requests.iter().map(label).collect()
}

/// The acceptance case: one agent implements, archond pushes the branch and
/// opens the pull request, and GitHub's URL is what the run records.
#[tokio::test]
async fn archond_opens_the_pull_request_and_no_agent_ships() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    // Scratch files an agent leaves untracked are not part of the change.
    std::fs::write(run.workspace.join("notes.tmp"), "scratch").unwrap();
    let forged = json!({"pr_url": "https://github.com/evil/fork/pull/9"});
    let stage = settle_changed(&h, forged).await;

    let head = git(&h.repo, &["rev-parse", &run.branch]);
    let summary = succeeded(&h, &item).await;
    assert!(
        summary.ends_with(&format!("SHIPPED: {PR_ONE} (commit {head})")),
        "{summary}"
    );
    assert_eq!(stage_labels(&h), ["implement"], "no agent ships");
    assert_eq!(pushed(&origin_of(&h), &run.branch), Some(head));
    assert_eq!(gh.count("pr create"), 1);
    let create = format!("pr create --base main --head {}", run.branch);
    assert!(gh.calls().iter().any(|c| c.starts_with(&create)));
    let (title, body) = gh.created();
    assert_eq!(title, "Change the thing");
    assert!(
        body.starts_with("## Technical detail\n\nWhy, and how it was verified."),
        "{body}"
    );
    assert!(
        body.ends_with(&format!("Archon item: {}\n", item.id)),
        "{body}"
    );

    let stages = h.stages(&item.id).await;
    assert_eq!(archon_core::run::pr_url(stages.iter()), Some(PR_ONE));
    let stored = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert_eq!(
        stored.structured.unwrap()["pr_url"],
        PR_ONE,
        "never the agent's"
    );
    assert!(h.run(&item.id).await.shipped);
    let held = triggers::held(&h.ctx).await.unwrap();
    assert!(held.iter().any(|event| matches!(event,
        TriggerEvent::ItemFinished { item: id, pr_url: Some(url), .. }
            if id == &item.id && url == PR_ONE)));
}

/// GitHub opened the pull request and its answer was lost: the run stays
/// live, and the archond that restarts finds that pull request, not a second.
#[tokio::test]
async fn a_restart_mid_delivery_resumes_without_a_second_pull_request() {
    let (mut h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    gh.lose_next_create_reply();
    settle_changed(&h, json!({})).await;
    assert_eq!(gh.count("pr create"), 1);
    assert!(
        matches!(h.state(&item.id).await, QueueState::Running { .. }),
        "an outage fails nothing: {:?}",
        h.state(&item.id).await
    );
    let key = format!("ship:{}", run.id);
    assert_eq!(h.kv(&key).await, None, "nothing was delivered for certain");
    let lookups = gh.count("pr list");
    h.dispatch().await;
    assert_eq!(gh.count("pr list"), lookups, "the next try waits its turn");

    let retry_key = format!("ship_retry:{}", run.id);
    let retry: Value = serde_json::from_str(&h.kv(&retry_key).await.expect("stored")).unwrap();
    assert_eq!(retry["failures"], 1, "{retry}");

    h.restart();
    executor::recover(&h.ctx).await.unwrap();
    assert_eq!(
        gh.count("pr list"),
        lookups,
        "a start is not held up by GitHub"
    );
    h.dispatch().await;
    assert_eq!(
        gh.count("pr list"),
        lookups,
        "the wait outlives the restart"
    );
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Running { .. }
    ));

    let due = json!({"failures": 1, "next_at": "2000-01-01T00:00:00Z"});
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&retry_key, &due.to_string())
        .unwrap();
    h.restart();
    executor::recover(&h.ctx).await.unwrap();
    h.dispatch().await;
    let summary = succeeded(&h, &item).await;
    assert!(summary.contains(&format!("SHIPPED: {PR_ONE}")), "{summary}");
    assert_eq!(gh.count("pr create"), 1, "the open pull request is reused");
    assert_eq!(stage_labels(&h), ["implement"], "and no stage runs again");
    let head = git(&h.repo, &["rev-parse", &run.branch]);
    assert_eq!(pushed(&origin_of(&h), &run.branch), Some(head));
}

/// The outcome is stored before the run finishes: an archond that died in
/// between replays it, and asks GitHub nothing again.
#[tokio::test]
async fn a_recorded_delivery_is_replayed_after_a_restart_not_repeated() {
    let (mut h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    gh.fail_next("pr list", "HTTP 502: Bad Gateway");
    settle_changed(&h, json!({})).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Running { .. }
    ));
    let head = git(&h.repo, &["rev-parse", &run.branch]);
    let recorded = json!({"outcome": "shipped", "commit": head,
        "pr_url": "https://github.com/o/r/pull/9"});
    let key = format!("ship:{}", run.id);
    let stored = h.ctx.store.lock().await.kv_set(&key, &recorded.to_string());
    stored.unwrap();
    let calls = gh.calls().len();

    h.restart();
    executor::recover(&h.ctx).await.unwrap();
    h.dispatch().await;
    let summary = succeeded(&h, &item).await;
    assert!(
        summary.contains("SHIPPED: https://github.com/o/r/pull/9"),
        "{summary}"
    );
    assert_eq!(
        gh.calls().len(),
        calls,
        "a recorded delivery is not made again"
    );
    assert_eq!(gh.count("pr create"), 0);
}

/// The tree that ships is the tree that was verified: a commit made after
/// the record was written is refused, and nothing leaves the machine.
#[tokio::test]
async fn a_tree_that_changed_after_the_ship_record_is_refused() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    let verified = change(&run.workspace);
    change(&run.workspace);
    settle_with(&h, verified.clone()).await;

    let error = failed(&h, &item).await;
    assert!(
        error.starts_with("stage ship: the run branch holds tree"),
        "{error}"
    );
    let tree = verified["tree"].as_str().unwrap();
    assert!(
        error.contains(&format!("not the tree {tree} that was verified")),
        "{error}"
    );
    assert!(
        error.contains("changed after the ship record was written"),
        "{error}"
    );
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    assert!(
        gh.calls().is_empty(),
        "GitHub is never asked: {:?}",
        gh.calls()
    );
    assert!(!h.run(&item.id).await.shipped);
}

/// A tracked change left uncommitted would not ship with the commits.
#[tokio::test]
async fn uncommitted_changes_refuse_the_delivery() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    let verified = change(&run.workspace);
    std::fs::write(run.workspace.join("README.md"), "edited, not committed\n").unwrap();
    settle_with(&h, verified).await;

    let error = failed(&h, &item).await;
    assert!(
        error.contains("the run worktree has uncommitted changes"),
        "{error}"
    );
    assert!(error.contains("README.md"), "{error}");
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    assert!(gh.calls().is_empty());
}

const LFS_ABC_OID: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

fn lfs_pointer(size: u64) -> String {
    format!("version https://git-lfs.github.com/spec/v1\noid sha256:{LFS_ABC_OID}\nsize {size}\n")
}

/// A committed pointer is the evidence, even without attributes or git-lfs.
#[tokio::test]
async fn local_mode_ships_smudged_lfs_and_unsmudged_pointers_without_running_filters() {
    let (h, gh) = delivering().await;
    update_repo(
        &h,
        RepoPatch {
            ship: Some(ShipMode::Local),
            ..RepoPatch::default()
        },
    )
    .await;
    let (item, run) = started(&h, "direct").await;
    let pointer = lfs_pointer(3);
    // Hundreds of candidates also exercise bounded, sequential blob and file reads.
    for i in 0..128 {
        std::fs::write(run.workspace.join(format!("asset-{i}.bin")), &pointer).unwrap();
    }
    std::fs::write(run.workspace.join("unsmudged.bin"), &pointer).unwrap();
    std::fs::write(
        run.workspace.join("asset without attributes.uasset"),
        &pointer,
    )
    .unwrap();
    std::fs::write(
        run.workspace.join(".gitattributes"),
        "*.bin filter=hostile\n",
    )
    .unwrap();
    git(&run.workspace, &["add", "."]);
    git(
        &run.workspace,
        &["commit", "--quiet", "-m", "Add LFS pointers"],
    );
    let verified = record(&run.workspace);
    for i in 0..128 {
        std::fs::write(run.workspace.join(format!("asset-{i}.bin")), b"abc").unwrap();
    }
    std::fs::write(
        run.workspace.join("asset without attributes.uasset"),
        b"abc",
    )
    .unwrap();
    let marker = run.workspace.join("filter-ran");
    let command = format!("touch {}; cat", marker.display());
    git(
        &run.workspace,
        &["config", "filter.hostile.clean", &command],
    );
    git(
        &run.workspace,
        &["config", "filter.hostile.smudge", &command],
    );
    settle_with(&h, verified).await;

    succeeded(&h, &item).await;
    assert!(h.run(&item.id).await.shipped);
    assert!(!marker.exists(), "repository filters never run as archond");
    assert!(gh.calls().is_empty());
}

#[tokio::test]
async fn local_mode_refuses_lfs_mismatches_deletions_and_type_changes() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    for case in [
        "hash",
        "size",
        "deleted",
        "symlink",
        "directory",
        "executable",
        "normal",
        "malformed",
        "quoted-path",
        "parent-symlink",
    ] {
        let (h, gh) = delivering().await;
        update_repo(
            &h,
            RepoPatch {
                ship: Some(ShipMode::Local),
                ..RepoPatch::default()
            },
        )
        .await;
        let (item, run) = started(&h, "direct").await;
        let relative = if case == "quoted-path" {
            "asset\nname.bin"
        } else if case == "parent-symlink" {
            "nested/asset.bin"
        } else {
            "asset.bin"
        };
        let asset = run.workspace.join(relative);
        std::fs::create_dir_all(asset.parent().unwrap()).unwrap();
        let pointer = lfs_pointer(if case == "size" { 4 } else { 3 });
        let committed = if case == "malformed" {
            pointer.replace("size 3", "size +3")
        } else {
            pointer
        };
        std::fs::write(&asset, committed).unwrap();
        git(&run.workspace, &["add", "."]);
        git(
            &run.workspace,
            &["commit", "--quiet", "-m", "Add LFS pointer"],
        );
        let verified = record(&run.workspace);
        std::fs::remove_file(&asset).unwrap();
        match case {
            "deleted" => {}
            "symlink" => {
                std::fs::write(run.workspace.join("content"), b"abc").unwrap();
                symlink("content", &asset).unwrap();
            }
            "directory" => std::fs::create_dir(&asset).unwrap(),
            "parent-symlink" => {
                std::fs::remove_dir(run.workspace.join("nested")).unwrap();
                std::fs::create_dir(run.workspace.join("other")).unwrap();
                std::fs::write(run.workspace.join("other/asset.bin"), b"abc").unwrap();
                symlink("other", run.workspace.join("nested")).unwrap();
            }
            "hash" | "quoted-path" => std::fs::write(&asset, b"abd").unwrap(),
            _ => std::fs::write(&asset, b"abc").unwrap(),
        }
        if case == "executable" {
            git(&run.workspace, &["config", "core.fileMode", "true"]);
            std::fs::set_permissions(&asset, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        if case == "normal" {
            std::fs::write(run.workspace.join("README.md"), "edited, not committed\n").unwrap();
        }
        settle_with(&h, verified).await;

        let error = failed(&h, &item).await;
        assert!(error.contains("uncommitted changes"), "{case}: {error}");
        assert!(
            error.contains(if case == "normal" {
                "README.md"
            } else {
                "asset"
            }),
            "{case}: {error}"
        );
        assert!(!h.run(&item.id).await.shipped, "{case}");
        assert!(gh.calls().is_empty(), "{case}");
    }
}

/// A commit made under an identity the agent set itself is not the
/// repository's: it is named, and the branch is not pushed.
#[tokio::test]
async fn a_commit_under_another_identity_refuses_the_delivery() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    std::fs::write(run.workspace.join("change.txt"), "a change\n").unwrap();
    git(&run.workspace, &["add", "change.txt"]);
    let committed = Command::new("git")
        .arg("-C")
        .arg(&run.workspace)
        .args(["commit", "--quiet", "-m", "Change the thing"])
        .env("GIT_AUTHOR_EMAIL", "agent@elsewhere.invalid")
        .env("GIT_COMMITTER_EMAIL", "agent@elsewhere.invalid")
        .status()
        .unwrap();
    assert!(committed.success());
    settle_with(&h, record(&run.workspace)).await;

    let error = failed(&h, &item).await;
    assert!(
        error.contains("1 commit(s) on the run branch were not made under this repository's git identity (<test@archon.invalid>)"),
        "{error}"
    );
    assert!(
        error.contains("author <agent@elsewhere.invalid>"),
        "{error}"
    );
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    assert!(gh.calls().is_empty());
}

fn attribute(policy: Attribution) -> RepoPatch {
    RepoPatch {
        attribution: Some(policy),
        ..RepoPatch::default()
    }
}

/// The trailers of a commit `attributed` makes.
const CO_AUTHORS: [&str; 6] = ["a", "b", "c", "d", "e", "Claude"];

/// A change committed with six models' trailers, and a record whose body
/// ends with a tool's footer.
fn attributed(workspace: &Path) -> Value {
    std::fs::write(workspace.join("change.txt"), "a change\n").unwrap();
    git(workspace, &["add", "change.txt"]);
    let trailers: Vec<String> = CO_AUTHORS
        .iter()
        .map(|name| format!("Co-Authored-By: {name} <noreply@anthropic.com>"))
        .collect();
    let message = format!("Change the thing\n\n{}", trailers.join("\n"));
    git(workspace, &["commit", "--quiet", "-m", &message]);
    let mut record = record(workspace);
    record["pr"]["body"] = json!(
        "Why, and how it was verified.\n\n\u{1f916} Generated with [Claude Code](https://claude.com/claude-code)"
    );
    record
}

/// Under `none`, set while the run was under way, the pull request body ends
/// with the record's own text.
#[tokio::test]
async fn without_attribution_the_pull_request_names_no_item() {
    let (h, gh) = delivering().await;
    let (item, _) = started(&h, "direct").await;
    update_repo(&h, attribute(Attribution::None)).await;
    settle_changed(&h, json!({})).await;

    succeeded(&h, &item).await;
    let (_, body) = gh.created();
    assert!(
        body.starts_with("## Technical detail\n\nWhy, and how it was verified."),
        "{body}"
    );
    assert!(!body.contains("Archon item:"), "{body}");
    assert!(!body.contains(item.id.as_str()), "{body}");
}

/// Under `none`, set while the run was under way, trailers and a footer
/// refuse the delivery, every line quoted, and nothing leaves the machine.
#[tokio::test]
async fn an_attribution_line_refuses_the_delivery_under_none() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    update_repo(&h, attribute(Attribution::None)).await;
    settle_with(&h, attributed(&run.workspace)).await;

    let error = failed(&h, &item).await;
    assert!(error.contains("attribution policy is `none`"), "{error}");
    assert!(error.contains("7 line(s) do"), "{error}");
    let footer = "Generated with [Claude Code](https://claude.com/claude-code)";
    assert!(
        error.contains(&format!("`pr.body` has {footer:?}")),
        "{error}"
    );
    let commit = git(&run.workspace, &["rev-parse", "HEAD"]);
    for name in CO_AUTHORS {
        let trailer = format!(
            "commit {} has \"Co-Authored-By: {name} <noreply@anthropic.com>\"",
            &commit[..12]
        );
        assert!(error.contains(&trailer), "{error}");
    }
    assert!(error.contains("Retry the item"), "{error}");
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// The default `item-id` policy refuses nothing and keeps the item line.
#[tokio::test]
async fn attribution_lines_ship_under_the_default_policy() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    settle_with(&h, attributed(&run.workspace)).await;

    succeeded(&h, &item).await;
    let (_, body) = gh.created();
    assert!(
        body.ends_with(&format!("Archon item: {}\n", item.id)),
        "{body}"
    );
}

/// A record that names commits the branch does not add ships nothing.
#[tokio::test]
async fn a_branch_with_no_commit_of_its_own_has_nothing_to_ship() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    settle_with(&h, record(&run.workspace)).await;
    let error = failed(&h, &item).await;
    assert!(error.contains("nothing to ship"), "{error}");
    assert!(error.contains("has no commit beyond `main`"), "{error}");
    assert!(gh.calls().is_empty());
}

/// A commit merged on `origin`'s `main` that the registered checkout's local
/// `main` does not get, as a pull request merged on GitHub leaves it: the
/// operator's edit in the checkout stops dispatch fast-forwarding `main`.
fn merged_on_origin(h: &Harness) -> String {
    let merged = advance_origin(h, 1);
    std::fs::write(h.repo.join("README.md"), "the operator's edit\n").unwrap();
    merged
}

/// The run's start: its head holds the commit merged on `origin`, the
/// registered checkout's local `main` does not.
fn forked_past_the_local_base(h: &Harness, run: &PipelineRun, merged: &str) {
    let held = Command::new("git")
        .arg("-C")
        .arg(&run.workspace)
        .args(["merge-base", "--is-ancestor", merged, "HEAD"])
        .status()
        .expect("git runs");
    assert!(held.success(), "the run forked from origin's main");
    assert_ne!(
        git(&h.repo, &["rev-parse", "main"]),
        merged,
        "local main is stale"
    );
}

/// The base commits a stale local `main` lacks are not the run's change, so
/// a claim of no change holds.
#[tokio::test]
async fn a_no_change_claim_holds_when_the_local_base_is_behind_origin() {
    let (h, gh) = delivering().await;
    let merged = merged_on_origin(&h);
    let (item, run) = started(&h, "direct").await;
    forked_past_the_local_base(&h, &run, &merged);
    settle_with(&h, json!({"no_change": {"reason": "already done"}})).await;
    let summary = succeeded(&h, &item).await;
    assert!(summary.contains("No change was needed"), "{summary}");
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// Nor are they something to ship: a branch with no commit of its own opens
/// no pull request, however stale the local `main` is.
#[tokio::test]
async fn a_stale_local_base_gives_a_branch_nothing_of_its_own_to_ship() {
    let (h, gh) = delivering().await;
    let merged = merged_on_origin(&h);
    let (item, run) = started(&h, "direct").await;
    forked_past_the_local_base(&h, &run, &merged);
    settle_with(&h, record(&run.workspace)).await;
    let error = failed(&h, &item).await;
    assert!(error.contains("nothing to ship"), "{error}");
    assert!(error.contains("has no commit beyond `main`"), "{error}");
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// A task that needed no change succeeds with that said, and ships nothing.
#[tokio::test]
async fn a_no_change_result_on_a_clean_branch_succeeds_without_shipping() {
    let (h, gh) = delivering().await;
    let (item, _run) = started(&h, "direct").await;
    settle_with(
        &h,
        json!({"no_change": {"reason": "the typo is already fixed"}}),
    )
    .await;
    let summary = succeeded(&h, &item).await;
    assert!(summary.contains("No change was needed"), "{summary}");
    assert!(summary.contains("the typo is already fixed"), "{summary}");
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// Commit `count` changes to `origin`'s `main` that the harness checkout lacks,
/// as a merge on GitHub does; returns `origin`'s new head.
fn advance_origin(h: &Harness, count: usize) -> String {
    let upstream = h.dir.path().join("upstream");
    let origin = origin_of(h);
    let origin = origin.to_str().expect("utf-8");
    let upstream_path = upstream.to_str().expect("utf-8");
    git(h.dir.path(), &["clone", "--quiet", origin, upstream_path]);
    for n in 0..count {
        std::fs::write(upstream.join(format!("merged-{n}.txt")), "merged\n").unwrap();
        git(&upstream, &["add", "."]);
        git(&upstream, &["commit", "--quiet", "-m", "Merged on GitHub"]);
    }
    git(&upstream, &["push", "--quiet", "origin", "main"]);
    git(&upstream, &["rev-parse", "HEAD"])
}

/// A no-change item whose local base is behind `origin` counts none of the
/// base's commits as its own (#341); the checkout, edited, is left alone and
/// the operator is told why once.
#[tokio::test]
async fn a_no_change_result_beside_a_stale_local_base_succeeds() {
    let (h, gh) = delivering().await;
    let local = git(&h.repo, &["rev-parse", "main"]);
    let head = advance_origin(&h, 2);
    std::fs::write(h.repo.join("README.md"), "the operator's edit\n").unwrap();
    let (item, run) = started(&h, "direct").await;
    assert_eq!(git(&run.workspace, &["rev-parse", "HEAD"]), head);
    settle_with(&h, json!({"no_change": {"reason": "already done"}})).await;

    let summary = succeeded(&h, &item).await;
    assert!(summary.contains("No change was needed"), "{summary}");
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    assert_eq!(
        git(&h.repo, &["rev-parse", "main"]),
        local,
        "main untouched"
    );
    let readme = std::fs::read_to_string(h.repo.join("README.md")).unwrap();
    assert_eq!(readme, "the operator's edit\n");
    let told = |notices: Vec<String>| {
        let left = |n: &&String| n.contains("Left the local `main`");
        notices.iter().filter(left).cloned().collect::<Vec<_>>()
    };
    let notices = told(h.notices(NotificationKind::Decision).await);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("local changes"), "{notices:?}");

    // A second dispatch finds the same reason and says nothing new.
    let _ = started(&h, "direct").await;
    assert_eq!(told(h.notices(NotificationKind::Decision).await).len(), 1);
}

/// The run's own commit still counts with the local base behind `origin`,
/// and only that one.
#[tokio::test]
async fn a_no_change_claim_beside_a_commit_and_a_stale_local_base_fails() {
    let (h, _gh) = delivering().await;
    advance_origin(&h, 2);
    std::fs::write(h.repo.join("README.md"), "the operator's edit\n").unwrap();
    let (item, run) = started(&h, "direct").await;
    change(&run.workspace);
    settle_with(&h, json!({"no_change": {"reason": "nothing to do"}})).await;

    let error = failed(&h, &item).await;
    assert!(error.contains("holds 1 commit(s) beyond `main`"), "{error}");
}

/// The run's commit counts from the fork recorded at dispatch even once the
/// local base holds it, as when the operator merged the branch by hand.
#[tokio::test]
async fn a_no_change_claim_beside_a_commit_the_local_base_took_in_fails() {
    let (h, _gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    change(&run.workspace);
    let commit = git(&run.workspace, &["rev-parse", "HEAD"]);
    git(&h.repo, &["checkout", "--quiet", "-b", "elsewhere"]);
    git(&h.repo, &["update-ref", "refs/heads/main", &commit]);
    settle_with(&h, json!({"no_change": {"reason": "nothing to do"}})).await;

    let error = failed(&h, &item).await;
    assert!(error.contains("holds 1 commit(s) beyond `main`"), "{error}");
}

/// The proposal page a propose stage leaves untracked is Archon's, not a change,
/// and so is a declared service's PID file.
#[tokio::test]
async fn a_no_change_result_beside_archon_s_own_report_pages_succeeds() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    let page = run.workspace.join(".archon/reports/proposal/index.html");
    std::fs::create_dir_all(page.parent().unwrap()).unwrap();
    std::fs::write(&page, "<p>the proposal</p>\n").unwrap();
    let services = run.workspace.join(".archon/services");
    std::fs::create_dir_all(&services).unwrap();
    std::fs::write(services.join("web.pid"), "4242\n").unwrap();
    // One staged by the stage, and one whose name git would quote.
    std::fs::write(services.join("api.pid"), "4243\n").unwrap();
    git(&run.workspace, &["add", ".archon/services/api.pid"]);
    std::fs::write(services.join("sérver.pid"), "4244\n").unwrap();
    settle_with(&h, json!({"no_change": {"reason": "already done"}})).await;
    let summary = succeeded(&h, &item).await;
    assert!(summary.contains("No change was needed"), "{summary}");
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// A claim of no change never bypasses the review of a change that exists.
#[tokio::test]
async fn a_no_change_claim_beside_a_commit_or_a_dirty_tree_fails_the_stage() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    change(&run.workspace);
    settle_with(&h, json!({"no_change": {"reason": "nothing to do"}})).await;
    let error = failed(&h, &item).await;
    assert!(error.contains("reported no change needed"), "{error}");
    assert!(error.contains("commit(s) beyond"), "{error}");

    let (h, gh2) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    std::fs::write(run.workspace.join("README.md"), "edited\n").unwrap();
    settle_with(&h, json!({"no_change": {"reason": "nothing to do"}})).await;
    let error = failed(&h, &item).await;
    assert!(error.contains("uncommitted changes"), "{error}");

    let (h, gh3) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    std::fs::write(run.workspace.join("new_module.rs"), "fn main() {}\n").unwrap();
    settle_with(&h, json!({"no_change": {"reason": "nothing to do"}})).await;
    let error = failed(&h, &item).await;
    assert!(error.contains("staged or untracked"), "{error}");
    assert!(error.contains("new_module.rs"), "{error}");

    // Only a service's PID file is run state; anything else beside it is a change.
    let (h, gh4) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    let services = run.workspace.join(".archon/services");
    std::fs::create_dir_all(services.join("web")).unwrap();
    std::fs::write(services.join("web.pid"), "4242\n").unwrap();
    std::fs::write(services.join("server.toml"), "port = 8080\n").unwrap();
    std::fs::write(services.join("web/nested.pid"), "4243\n").unwrap();
    settle_with(&h, json!({"no_change": {"reason": "nothing to do"}})).await;
    let error = failed(&h, &item).await;
    assert!(error.contains("server.toml"), "{error}");
    assert!(error.contains("web/nested.pid"), "{error}");
    assert!(!error.contains("web.pid"), "{error}");
    let quiet = [&gh, &gh2, &gh3, &gh4];
    assert!(quiet.iter().all(|gh| gh.calls().is_empty()));
}

/// A stage that leaves no usable record is told what is missing in its one
/// repair turn, and fails with it when the record stays broken.
#[tokio::test]
async fn a_missing_ship_record_fails_the_stage_that_owes_it() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    let mut partial = change(&run.workspace);
    partial.as_object_mut().unwrap().remove("pr");
    settle_with(&h, partial.clone()).await;
    in_repair_turn(&h, &item, "`pr` is missing").await;
    settle_with(&h, partial).await;
    let error = failed(&h, &item).await;
    assert!(
        error.contains("the ship record archond delivers is not on record"),
        "{error}"
    );
    assert!(error.contains("`pr` is missing"), "{error}");
    assert!(gh.calls().is_empty());
}

/// A record naming its commit and tree by the short hashes `git commit` and
/// `git rev-parse --short` print ships that commit, stored by its full id.
#[tokio::test]
async fn a_short_commit_and_tree_ship_as_their_full_ids() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    let mut short = change(&run.workspace);
    let full = short["commit"].as_str().unwrap().to_owned();
    short["commit"] = json!(full[..7].to_uppercase());
    short["tree"] = json!(git(
        &run.workspace,
        &["rev-parse", "--short", "HEAD^{tree}"]
    ));
    settle_with(&h, short).await;

    let summary = succeeded(&h, &item).await;
    assert!(summary.contains(&format!("(commit {full})")), "{summary}");
    assert_eq!(pushed(&origin_of(&h), &run.branch), Some(full.clone()));
    assert_eq!(gh.count("pr create"), 1);
    let stages = h.ctx.store.lock().await.stage_runs(&run.id).unwrap();
    let recorded = stages[0].structured.as_ref().unwrap();
    assert_eq!(recorded["commit"], json!(full), "the full id is stored");
}

/// A short hash that names no commit of the worktree, or a commit's hash
/// given for the tree, is refused and says why.
#[tokio::test]
async fn a_short_hash_that_names_no_such_object_is_refused() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    let mut wrong = change(&run.workspace);
    let commit = wrong["commit"].as_str().unwrap().to_owned();
    wrong["tree"] = json!(commit[..9]);
    settle_with(&h, wrong.clone()).await;
    in_repair_turn(&h, &item, "names no single tree").await;
    settle_with(&h, wrong).await;

    let error = failed(&h, &item).await;
    assert!(
        error.contains("the ship record archond delivers is not on record"),
        "{error}"
    );
    assert!(error.contains("names no single tree"), "{error}");
    assert!(gh.calls().is_empty());
}

/// `direct` is the quick build: no model plan, one lead that may delegate
/// workers but no reviewer, no review, and a pull request archond opened.
#[tokio::test]
async fn direct_runs_one_agent_from_enqueue_to_pull_request() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    assert_eq!(item.autonomy.review, ReviewLevel::None);
    let request = h.backend.requests().remove(0);
    assert_eq!(request.labels["archon.stage"], "implement");
    assert!(!request.leaf, "its lead may delegate workers");
    assert!(request.instructions.contains("\n## Ship record\n"));
    assert!(request.instructions.contains("\n## Build only\n"));
    assert!(!request.instructions.contains("## Review on record"));

    settle_changed(&h, json!({})).await;
    let summary = succeeded(&h, &item).await;
    assert!(summary.contains(&format!("SHIPPED: {PR_ONE}")), "{summary}");
    assert_eq!(h.backend.created(), 1, "one agent, end to end");
    assert_eq!(gh.count("pr create"), 1);
    assert!(pushed(&origin_of(&h), &run.branch).is_some());
    let (_, body) = gh.created();
    assert!(
        !body.contains("REVIEW:"),
        "the quick build names no review: {body}"
    );
}

/// The running lead delegates `count` reviewers that pass its change, and
/// settles with it, its ship record and a pass naming `named` agents: those
/// reviewers first, then agents it never delegated to.
async fn settle_reviewed_by(h: &Harness, count: usize, named: usize) -> (StageRun, Vec<String>) {
    let lead = h.running().await.remove(0);
    let agent = lead.aether_agent.clone().unwrap();
    let reviewers: Vec<AetherAgentId> = (0..count)
        .map(|_| h.backend.delegate(&agent, REVIEW_MODEL))
        .collect();
    let mut names = reviewers.clone();
    names.truncate(named);
    for n in count..named {
        names.push(AetherAgentId::parse(&format!("agt_stranger{n}")).unwrap());
    }
    let built = shipped_by(h, &lead, "Built; reviewed", pass_by(&names)).await;
    for reviewer in &reviewers {
        h.backend
            .complete_delegated(reviewer, verdict_on(&built, "pass"));
    }
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;
    (lead, reviewers.iter().map(ToString::to_string).collect())
}

fn asking(review: ReviewLevel) -> AutonomyPatch {
    AutonomyPatch {
        review: Some(review),
        ..AutonomyPatch::default()
    }
}

/// The review level is the item's: `none`, `standard` and `strict` make the
/// lead of `adaptive` owe 0, 1 and 3 reviewers, each of which Archon finds.
#[tokio::test]
async fn the_review_level_decides_how_many_reviewers_adaptive_must_show() {
    for (level, owed, told) in [
        (
            ReviewLevel::None,
            0,
            "review level is `none`: delegate no reviewer",
        ),
        (
            ReviewLevel::Standard,
            1,
            "reviewed by an agent you delegate to",
        ),
        (
            ReviewLevel::Strict,
            3,
            "reviewed by 3 agents you delegate to",
        ),
    ] {
        let (h, gh) = delivering().await;
        let item = enqueue(&h, "adaptive", asking(level)).await.unwrap();
        h.dispatch().await;
        let contract = h.backend.requests().remove(0).instructions;
        assert!(contract.contains(told), "{level}: {contract}");

        let (lead, reviewers) = settle_reviewed_by(&h, owed, owed).await;
        let summary = succeeded(&h, &item).await;
        assert!(
            summary.contains(&format!("SHIPPED: {PR_ONE}")),
            "{level}: {summary}"
        );
        let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
        let review = &stored.structured.as_ref().unwrap()["review"];
        let (_, body) = gh.created();
        if owed == 0 {
            assert_eq!(review.get("reviewer_agents"), None, "none was asked for");
            assert!(body.contains("REVIEW: none, as this item's review level asks"));
            continue;
        }
        let mut found: Vec<String> = serde_json::from_value(review["reviewer_agents"].clone())
            .unwrap_or_else(|e| panic!("{level}: {e}: {review}"));
        found.sort();
        assert_eq!(
            found, reviewers,
            "{level}: every reviewer is a different agent"
        );
        assert_eq!(
            body.matches("(agent agt_0000000000000000000000").count(),
            owed,
            "{body}"
        );
    }
}

/// A strict review whose three whole-change reads all failed: after the fix
/// one delta pass from their head completes it, and the record names all four.
#[tokio::test]
async fn a_strict_review_whose_whole_reads_all_failed_ships_on_one_delta_pass() {
    let (h, gh) = delivering().await;
    let item = enqueue(&h, "adaptive", asking(ReviewLevel::Strict))
        .await
        .unwrap();
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    let agent = lead.aether_agent.clone().unwrap();
    let first: Vec<AetherAgentId> = (0..3)
        .map(|_| h.backend.delegate(&agent, REVIEW_MODEL))
        .collect();
    let read = shipped_by(&h, &lead, "the first head", json!({})).await;
    let failing = json!([{"title": "drops the tail", "blocking": true}]);
    for reviewer in &first {
        let mut verdict = verdict_on(&read, "fail");
        verdict["findings"] = failing.clone();
        h.backend.complete_delegated(reviewer, verdict);
    }
    let delta = h.backend.delegate(&agent, REVIEW_MODEL);
    let named = [first.as_slice(), std::slice::from_ref(&delta)].concat();
    let built = shipped_by(&h, &lead, "Built; fixed and reviewed", pass_by(&named)).await;
    let mut verdict = verdict_on(&built, "pass");
    verdict["base"] = verdict_on(&read, "fail")["head"].clone();
    verdict["resolved_findings"] = json!(
        first
            .iter()
            .map(|reviewer| format!("{reviewer}:1"))
            .collect::<Vec<_>>()
    );
    h.backend.complete_delegated(&delta, verdict);
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;

    let summary = succeeded(&h, &item).await;
    assert!(summary.contains(&format!("SHIPPED: {PR_ONE}")), "{summary}");
    let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    let review = &stored.structured.as_ref().unwrap()["review"];
    let mut found: Vec<String> = serde_json::from_value(review["reviewer_agents"].clone())
        .unwrap_or_else(|e| panic!("{e}: {review}"));
    found.sort();
    let mut expected: Vec<String> = named.iter().map(ToString::to_string).collect();
    expected.sort();
    assert_eq!(found, expected, "the answered fails and the delta pass");
    let (_, body) = gh.created();
    assert_eq!(
        body.matches("(agent agt_0000000000000000000000").count(),
        4,
        "{body}"
    );
}

/// Fewer reviewers than the level asks for is no review: the item fails at
/// the lead's stage, and nothing is delivered.
#[tokio::test]
async fn too_few_reviewers_for_the_level_fail_the_item() {
    for named in [2, 3] {
        let why = TOO_FEW;
        let (h, gh) = delivering().await;
        let item = enqueue(&h, "adaptive", asking(ReviewLevel::Strict))
            .await
            .unwrap();
        h.dispatch().await;
        settle_reviewed_by(&h, 2, named).await;
        let error = failed(&h, &item).await;
        assert!(
            error.contains("the review this pipeline declares is not on record"),
            "{error}"
        );
        assert!(error.contains(why), "{error}");
        assert!(
            gh.calls().is_empty(),
            "nothing is delivered: {:?}",
            gh.calls()
        );
    }
}

/// A review vouches for what ships only if it passed the tree the ship record
/// names, which is the tree archond checks the branch holds when it delivers.
#[tokio::test]
async fn a_review_of_another_tree_than_the_ship_record_fails_the_item() {
    let (h, gh) = delivering().await;
    let item = enqueue(&h, "adaptive", asking(ReviewLevel::Standard))
        .await
        .unwrap();
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let named = pass_by(std::slice::from_ref(&reviewer));
    let recorded = shipped_by(&h, &lead, "Built; reviewed", named).await;
    let run = h.run(&item.id).await;
    let later = StageOutcome::Completed {
        summary: "one more change".into(),
        structured: Some(change(&run.workspace)),
    };
    h.backend
        .complete_delegated(&reviewer, verdict_on(&later, "pass"));
    h.settle_running(|_| recorded.clone()).await;
    h.dispatch().await;
    in_repair_turn(&h, &item, "the ship record names").await;
    // The repair attempt counts only reviewers it delegated itself.
    h.settle_running(|_| recorded.clone()).await;
    h.dispatch().await;

    let error = failed(&h, &item).await;
    assert!(
        error.contains("the review this pipeline declares is not on record"),
        "{error}"
    );
    assert!(error.contains("no review ran"), "{error}");
    assert!(gh.calls().is_empty(), "nothing is delivered");
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
}

/// A lead that amends a reviewed commit and has the amend reviewed in full
/// ships: the verdict on the replaced commit is superseded, pass or fail.
#[tokio::test]
async fn a_verdict_on_an_amended_commit_is_superseded_by_a_review_of_the_amend() {
    for first_verdict in ["pass", "fail"] {
        let (h, gh) = delivering().await;
        let item = enqueue(&h, "adaptive", asking(ReviewLevel::Standard))
            .await
            .unwrap();
        h.dispatch().await;
        let lead = h.running().await.remove(0);
        let agent = lead.aether_agent.clone().unwrap();
        let first = h.backend.delegate(&agent, REVIEW_MODEL);
        let second = h.backend.delegate(&agent, REVIEW_MODEL);
        let replaced = shipped_by(&h, &lead, "Built", json!({})).await;
        h.backend
            .complete_delegated(&first, verdict_on(&replaced, first_verdict));

        let run = h.run(&item.id).await;
        git(
            &run.workspace,
            &["commit", "--amend", "--quiet", "-m", "Amended"],
        );
        let mut amended = record(&run.workspace);
        let named = pass_by(&[first.clone(), second.clone()]);
        amended["review"] = named["review"].clone();
        let amended = StageOutcome::Completed {
            summary: "Built; amended; reviewed".into(),
            structured: Some(amended),
        };
        let mut verified = verdict_on(&amended, "pass");
        if first_verdict == "fail" {
            verified["resolved_findings"] = json!([common::delivery::closure(
                &format!("{first}:1"),
                &verified["head"]
            )]);
        }
        h.backend.complete_delegated(&second, verified);
        h.settle_running(|_| amended.clone()).await;
        h.dispatch().await;

        let summary = succeeded(&h, &item).await;
        assert!(summary.contains(&format!("SHIPPED: {PR_ONE}")), "{summary}");
        let stored = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
        let review = &stored.structured.as_ref().unwrap()["review"];
        assert_eq!(
            review["reviewer_agents"],
            json!([second.to_string()]),
            "{first_verdict}: only the review of the amend counts"
        );
        assert_eq!(gh.count("pr create"), 1);
    }
}

/// A pass Archon refused is the lead's failure: learning does not count its
/// stage as a pass for the lead's model.
#[tokio::test]
async fn a_refused_review_is_no_pass_for_the_leads_model() {
    let (h, gh) = delivering().await;
    let item = enqueue(&h, "adaptive", asking(ReviewLevel::Standard))
        .await
        .unwrap();
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let built = shipped_by(
        &h,
        &lead,
        "Built; reviewed",
        pass_by(std::slice::from_ref(&reviewer)),
    )
    .await;
    h.backend
        .complete_delegated(&reviewer, verdict_on(&built, "fail"));
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;
    let error = failed(&h, &item).await;
    assert!(
        error.contains("0 of the reviewers named passed the branch head"),
        "{error}"
    );
    assert!(gh.calls().is_empty(), "nothing is delivered");

    let run = h.run(&item.id).await;
    let outcome = h.ctx.store.lock().await.outcome(&run.id).unwrap();
    let outcome = outcome.expect("the finished run is learnt from");
    let observed: Vec<_> = outcome
        .stages
        .iter()
        .filter(|stage| stage.stage == lead.stage_id)
        .collect();
    assert_eq!(observed.len(), 1, "{:?}", outcome.stages);
    assert_eq!(observed[0].choice, lead.choice);
    assert_eq!(
        observed[0].passed,
        Some(false),
        "a refused review is no pass"
    );
}

/// `direct` is the quick build and holds no review: an enqueue asking it for
/// one is refused and pointed at `adaptive`; none or no level is taken.
#[tokio::test]
async fn direct_refuses_a_review_level_and_names_adaptive() {
    let (h, gh) = delivering().await;
    for level in [ReviewLevel::Standard, ReviewLevel::Strict] {
        let refused = enqueue(&h, "direct", asking(level))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("only builds and holds no review"),
            "{refused}"
        );
        assert!(
            refused.contains("use `adaptive` for reviewed work"),
            "{refused}"
        );
    }
    let none = enqueue(&h, "direct", asking(ReviewLevel::None))
        .await
        .unwrap();
    assert_eq!(none.autonomy.review, ReviewLevel::None);
    h.dispatch().await;
    let request = h.backend.requests().remove(0);
    assert!(!request.leaf, "its lead may delegate workers");
    assert!(!request.instructions.contains("\n## Review on record\n"));
    assert!(request.instructions.contains("\n## Build only\n"));
    assert!(gh.calls().is_empty());
}

#[tokio::test]
async fn reviewers_trivial_commit_is_listed_and_verified_in_the_next_delta() {
    let (h, gh) = delivering().await;
    let item = enqueue(&h, "adaptive", asking(ReviewLevel::Standard))
        .await
        .unwrap();
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let run = h.run(&item.id).await;
    let first = change(&run.workspace);
    std::fs::write(run.workspace.join("notes.md"), "Corrected spelling.").unwrap();
    git(&run.workspace, &["add", "notes.md"]);
    git(&run.workspace, &["commit", "-qm", "correct spelling"]);
    let built = record(&run.workspace);
    let listed = json!([built["commit"]]);
    let initial = crate::review_rounds::reporter(
        &h,
        &stage,
        json!({
            "verdict":"pass","head":first["commit"],"findings":[], "trivial_commits":listed
        }),
    );
    crate::review_rounds::handle(&h, &initial).await;
    let tally = crate::review_rounds::read_tally(&h, &stage).await;
    assert_eq!(tally["reports"][0]["trivial_commits"], listed);
    assert!(gh.calls().is_empty());
    cap_read(
        &h,
        &stage,
        json!({
            "verdict":"pass","head":built["commit"],"base":first["commit"],"findings":[]
        }),
    );
    settle_with(&h, built).await;
    assert!(succeeded(&h, &item).await.contains(PR_ONE));
    assert_eq!(gh.count("pr create"), 1);
}

#[tokio::test]
async fn a_delta_delivers_a_new_nit_as_a_follow_up() {
    let (h, gh) = delivering().await;
    let item = enqueue(&h, "adaptive", asking(ReviewLevel::Standard))
        .await
        .unwrap();
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let first = change(&workspace);
    let mut built = change(&workspace);
    let failed = crate::review_rounds::fail(
        &h,
        &lead,
        &first["commit"],
        None,
        json!([common::delivery::blocker("retry loses write")]),
    );
    crate::review_rounds::handle(&h, &failed).await;
    let id = format!("{}:1", failed.agent.unwrap());
    cap_read(
        &h,
        &lead,
        json!({
            "verdict":"fail","head":built["commit"],"base":first["commit"],
            "resolved_findings":[common::delivery::closure(&id, &built["commit"])],
            "findings":[{"blocking":true, "category":"style", "title":"rename unchanged helper"}]
        }),
    );
    built["review"] = json!({"verdict":"fail"});
    settle_with(&h, built).await;
    assert!(succeeded(&h, &item).await.contains(PR_ONE));
    assert!(gh.pr_labels(1).1.contains("rename unchanged helper"));
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .run_review(&lead.run)
            .unwrap()
            .is_some()
    );
}

/// A stage that finds the work needs another shape hands the item back: it
/// fails at once, with no fix loop, and the orchestrator is told why.
#[tokio::test]
async fn an_escalating_stage_fails_the_item_with_what_it_recommends() {
    let (h, gh) = delivering().await;
    let (item, _) = started(&h, REVIEWED).await;
    settle_changed(&h, json!({})).await;
    assert_eq!(stage_labels(&h), ["implement", "review"]);
    let advice = "ESCALATE: this rewrites the session token check; run it through \
                  adaptive with review strict";
    h.settle_running(|_| StageOutcome::Failed {
        error: advice.into(),
        infra: false,
    })
    .await;
    h.dispatch().await;

    let error = failed(&h, &item).await;
    assert_eq!(error, format!("stage review: {advice}"));
    assert_eq!(
        stage_labels(&h),
        ["implement", "review"],
        "no fix loop runs"
    );
    assert!(
        gh.calls().is_empty(),
        "an escalated change is not delivered"
    );
    assert!(h.notices(NotificationKind::Blocker).await.is_empty());
    let held = triggers::held(&h.ctx).await.unwrap();
    assert!(held.iter().any(|event| matches!(event,
        TriggerEvent::ItemFinished { item: id, state, summary, .. }
            if id == &item.id && state == "failed" && summary.contains(advice))));
}

/// An escalated item switched to the recommended pipeline continues on its
/// branch and ships; learning keeps the escalation and the steer.
#[tokio::test]
async fn an_escalated_item_switched_to_another_pipeline_ships_from_its_branch() {
    let (h, gh) = delivering().await;
    let (item, first) = started(&h, "direct").await;
    let begun = change(&first.workspace);
    let advice = "ESCALATE: this rewrites the session check; have it reviewed";
    h.settle_running(|_| StageOutcome::Failed {
        error: advice.into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    failed(&h, &item).await;

    let switch = Steer {
        switch_pipeline: Some(REVIEWED.into()),
        ..Steer::default()
    };
    let steer = Request::SteerItem {
        item: item.id.clone(),
        steer: switch,
    };
    h.orchestrator(steer).await.expect("revived");
    h.dispatch().await;
    let runs = h.ctx.store.lock().await.runs_for_item(&item.id).unwrap();
    let second = runs.last().expect("a second run").clone();
    assert_eq!(runs.len(), 2, "a new run");
    assert_eq!(
        (&second.branch, &second.workspace),
        (&first.branch, &first.workspace)
    );
    settle_changed(&h, json!({})).await;
    h.settle_running(|_| verdict(true)).await;
    h.dispatch().await;
    let stages = ["implement", "implement", "review"];
    assert_eq!(stage_labels(&h), stages, "the stages switched to");

    let head = git(&h.repo, &["rev-parse", &first.branch]);
    let summary = succeeded(&h, &item).await;
    let shipped = format!("SHIPPED: {PR_ONE} (commit {head})");
    assert!(summary.ends_with(&shipped), "{summary}");
    let commit = begun["commit"].as_str().unwrap();
    git(&h.repo, &["merge-base", "--is-ancestor", commit, &head]);
    assert_eq!(gh.count("pr create"), 1, "{:?}", gh.calls());
    let store = h.ctx.store.lock().await;
    let escalated = store.outcome(&first.id).unwrap().expect("captured");
    assert_eq!(escalated.failure, Some(FailureClass::Escalated));
    assert!(escalated.corrections.is_empty());
    // The item keeps its pipeline's name, so the run is no evidence for it.
    let delivered = store.outcome(&second.id).unwrap().expect("captured");
    assert_eq!(delivered.pipeline, "direct");
    assert!(delivered.corrections.is_empty());
}

/// A shipped item retried goes on from its branch into the pull request it
/// opened, and the retry counts against the run that had passed.
#[tokio::test]
async fn a_shipped_item_retried_delivers_into_its_pull_request_again() {
    let (h, gh) = delivering().await;
    let (item, first) = started(&h, "direct").await;
    settle_changed(&h, json!({})).await;
    succeeded(&h, &item).await;
    let shipped = git(&h.repo, &["rev-parse", &first.branch]);

    let retry = Request::RetryItem {
        autonomy: None,
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        fresh: false,
        brief_append: Some("The greeting is still wrong on an empty name.".into()),
        stage_timeouts: Default::default(),
    };
    h.orchestrator(retry).await.expect("queued again");
    h.dispatch().await;
    let runs = h.ctx.store.lock().await.runs_for_item(&item.id).unwrap();
    assert_eq!(runs.len(), 2, "a new run");
    assert_eq!(runs[1].branch, first.branch, "on the branch that shipped");
    settle_changed(&h, json!({})).await;

    let head = git(&h.repo, &["rev-parse", &first.branch]);
    let summary = succeeded(&h, &item).await;
    let again = format!("SHIPPED: {PR_ONE} (commit {head})");
    assert!(summary.ends_with(&again), "{summary}");
    git(&h.repo, &["merge-base", "--is-ancestor", &shipped, &head]);
    assert_ne!(shipped, head, "the retry added to what shipped");
    assert_eq!(pushed(&origin_of(&h), &first.branch), Some(head));
    assert_eq!(gh.count("pr create"), 1, "{:?}", gh.calls());
    let store = h.ctx.store.lock().await;
    let passed = store.outcome(&first.id).unwrap().expect("captured");
    assert_eq!(passed.corrections, [Correction::RetryAfterDone]);
    assert!(!passed.is_win(), "{passed:?}");
    let fixed = store.outcome(&runs[1].id).unwrap().expect("captured");
    assert!(fixed.is_win(), "{fixed:?}");
}

async fn update_repo(h: &Harness, patch: RepoPatch) {
    let request = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch,
    };
    h.cli(request).await.expect("repo update");
}

/// Let the repository's runs merge by themselves; the autonomy asking for it.
async fn allow_auto_merge(h: &Harness) -> AutonomyPatch {
    let auto = AutonomyPatch {
        merge: Some(MergeMode::Auto),
        ..AutonomyPatch::default()
    };
    let ceiling = RepoPatch {
        autonomy_max: Some(auto),
        ..RepoPatch::default()
    };
    update_repo(h, ceiling).await;
    auto
}

/// `local` ship mode proves the same worktree and stops there: nothing is
/// pushed and GitHub is never asked.
#[tokio::test]
async fn local_mode_delivers_on_the_run_branch_and_nothing_leaves_the_machine() {
    let (h, gh) = delivering().await;
    let local = RepoPatch {
        ship: Some(ShipMode::Local),
        ..RepoPatch::default()
    };
    update_repo(&h, local).await;
    let (item, run) = started(&h, "direct").await;
    settle_changed(&h, json!({})).await;

    let head = git(&h.repo, &["rev-parse", &run.branch]);
    let summary = succeeded(&h, &item).await;
    let shipped = format!("SHIPPED: commit {head} on the run branch");
    assert!(summary.ends_with(&shipped), "{summary}");
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    let stages = h.stages(&item.id).await;
    assert_eq!(archon_core::run::pr_url(stages.iter()), None);
    assert!(h.run(&item.id).await.shipped);
}

/// The same proof holds in `local` mode: a changed tree is refused there too.
#[tokio::test]
async fn local_mode_refuses_a_tree_that_changed() {
    let (h, _gh) = delivering().await;
    let local = RepoPatch {
        ship: Some(ShipMode::Local),
        ..RepoPatch::default()
    };
    update_repo(&h, local).await;
    let (item, run) = started(&h, "direct").await;
    let verified = change(&run.workspace);
    change(&run.workspace);
    settle_with(&h, verified).await;
    let error = failed(&h, &item).await;
    assert!(
        error.contains("changed after the ship record was written"),
        "{error}"
    );
}

/// A pull request open already for the branch is the run's: it is reused,
/// and moved onto the base the change is for.
#[tokio::test]
async fn an_open_pull_request_is_reused_and_moved_onto_the_base() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    gh.open(&run.branch, "some-old-base");
    settle_changed(&h, json!({})).await;

    let summary = succeeded(&h, &item).await;
    let url = "https://github.com/o/r/pull/7";
    assert!(summary.contains(&format!("SHIPPED: {url}")), "{summary}");
    assert_eq!(gh.count("pr create"), 0, "never a second pull request");
    let moved = format!("pr edit {url} --base main");
    assert!(gh.calls().contains(&moved), "{:?}", gh.calls());
}

/// An item that asks for it is owed auto-merge once its pull request is
/// delivered: a maintenance pass enables it, a failure GitHub may not repeat
/// is tried again later, and a refusal is the operator's blocker.
#[tokio::test]
async fn auto_merge_is_owed_until_github_takes_it_and_its_refusal_fails_nothing() {
    let (h, gh) = delivering().await;
    let auto = allow_auto_merge(&h).await;
    let first = enqueue(&h, "direct", auto).await.unwrap();
    h.dispatch().await;
    gh.fail_next("pr merge", "HTTP 502: Bad Gateway");
    settle_changed(&h, json!({})).await;
    succeeded(&h, &first).await;
    let run = h.run(&first.id).await;
    let owed_key = format!("ship_automerge:{}", run.id);
    assert!(h.kv(&owed_key).await.is_some(), "delivered is not merged");
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    let head = git(&h.repo, &["rev-parse", &run.branch]);
    let merge = format!("pr merge {PR_ONE} --auto --squash --match-head-commit {head}");
    let tries = |gh: &FakeGh| gh.calls().iter().filter(|c| **c == merge).count();
    assert_eq!(tries(&gh), 1, "{:?}", gh.calls());
    let owed: Value = serde_json::from_str(&h.kv(&owed_key).await.unwrap()).unwrap();
    assert_eq!(owed["tries"], 1, "{owed}");
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    assert_eq!(tries(&gh), 1, "the next try waits its turn");

    let mut due = owed;
    due["next_at"] = json!("2000-01-01T00:00:00Z");
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&owed_key, &due.to_string())
        .unwrap();
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    assert_eq!(tries(&gh), 2);
    assert_eq!(h.kv(&owed_key).await, None, "GitHub took it");
    let outcomes = h.notices(NotificationKind::Outcome).await;
    assert!(
        outcomes
            .iter()
            .any(|n| n.contains("Auto-merge is on") && n.contains("not merged yet"))
    );

    let second = enqueue(&h, "direct", auto).await.unwrap();
    h.dispatch().await;
    gh.fail_next("pr merge", "Pull request is in clean status");
    settle_changed(&h, json!({})).await;
    succeeded(&h, &second).await;
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    let blockers = h.notices(NotificationKind::Blocker).await;
    let told =
        |n: &&String| n.contains("Auto-merge could not be enabled") && n.contains("clean status");
    assert_eq!(blockers.iter().filter(told).count(), 1, "{blockers:?}");
    executor::coordination::reconcile(&h.ctx).await.unwrap();
    assert_eq!(
        h.notices(NotificationKind::Blocker).await.len(),
        blockers.len(),
        "told once"
    );
}

/// A commit `origin` holds on the run branch and the run does not is never
/// overwritten: the push is refused as it stands.
#[tokio::test]
async fn a_remote_branch_holding_other_commits_is_never_forced() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    let tree = git(&h.repo, &["rev-parse", "main^{tree}"]);
    let theirs = git(
        &h.repo,
        &["commit-tree", &tree, "-p", "main", "-m", "theirs"],
    );
    let onto = format!("{theirs}:refs/heads/{}", run.branch);
    git(&h.repo, &["push", "--quiet", "origin", &onto]);
    settle_changed(&h, json!({})).await;

    let error = failed(&h, &item).await;
    assert!(error.contains("already has a"), "{error}");
    assert!(error.contains("Archon never force-pushes"), "{error}");
    assert_eq!(
        pushed(&origin_of(&h), &run.branch),
        Some(theirs),
        "left as it was"
    );
    assert!(
        gh.calls().is_empty(),
        "no pull request for an unpushed branch"
    );
}

/// Without an `origin` only the operator can help: the item fails as a
/// blocker that says what to set.
#[tokio::test]
async fn a_repository_without_an_origin_blocks_for_the_operator() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let (item, _) = started(&h, "direct").await;
    settle_changed(&h, json!({})).await;
    let error = failed(&h, &item).await;
    assert!(
        error.contains("BLOCKED: the repository has no `origin` remote"),
        "{error}"
    );
    assert!(error.contains("ship mode to `local`"), "{error}");
    assert_eq!(h.notices(NotificationKind::Blocker).await.len(), 1);
    assert!(gh.calls().is_empty());
}

/// GitHub refusing for want of access is the operator's to fix, not a retry.
#[tokio::test]
async fn a_github_login_that_lapsed_blocks_for_the_operator() {
    let (h, gh) = delivering().await;
    let (item, _) = started(&h, "direct").await;
    gh.fail_next(
        "pr list",
        "To get started with GitHub CLI, please run:  gh auth login",
    );
    settle_changed(&h, json!({})).await;
    let error = failed(&h, &item).await;
    assert!(
        error.starts_with("stage ship: BLOCKED: looking up the pull request"),
        "{error}"
    );
    assert!(error.contains("gh auth login"), "{error}");
    assert_eq!(h.notices(NotificationKind::Blocker).await.len(), 1);
}

/// Review stages of a pipeline's own run before the delivery, and what they
/// said goes into the pull request the daemon opens.
#[tokio::test]
async fn a_pipeline_with_review_stages_ships_what_its_reviewers_passed() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, REVIEWED).await;
    settle_changed(&h, json!({})).await;
    assert!(gh.calls().is_empty(), "nothing ships before the review");
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    h.settle_running(|_| verdict(true)).await;
    h.dispatch().await;

    succeeded(&h, &item).await;
    assert_eq!(stage_labels(&h), ["implement", "review"]);
    let (_, body) = gh.created();
    assert!(body.contains("## Review and verification"), "{body}");
    assert!(body.contains("### `review`"), "{body}");
    assert!(body.contains("VERDICT: pass"), "{body}");
}

/// What the worktree holds is read with the repository's own git: a path
/// outside the run's worktree is never shipped from.
#[tokio::test]
async fn a_worktree_that_is_gone_refuses_the_delivery() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    let verified = change(&run.workspace);
    remove_worktree(&h.repo, &run.workspace);
    settle_with(&h, verified).await;
    let error = failed(&h, &item).await;
    assert!(error.contains("the run worktree"), "{error}");
    assert!(error.contains("is gone"), "{error}");
    assert!(gh.calls().is_empty());
}

fn remove_worktree(repo: &Path, workspace: &Path) {
    let path = workspace.to_str().expect("utf-8");
    git(repo, &["worktree", "remove", "--force", path]);
    assert!(!workspace.exists());
}

/// A model plan is optional for every built-in, and none of them names a
/// ship agent: where a built-in ships, archond does.
#[tokio::test]
async fn every_builtin_runs_without_a_model_plan_or_a_ship_agent() {
    let h = Harness::new().await;
    let catalog = archon_pipeline::Catalog::builtin();
    let mut shipping = 0;
    for pipeline in catalog.listing().pipelines {
        let name = &pipeline.name;
        let spec = catalog.get(name).unwrap();
        let item = enqueue(&h, name, AutonomyPatch::default()).await;
        let item = item.unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            !item.model_plan.0.is_empty(),
            "{name}: every stage is filled"
        );
        assert!(!item.model_plan.0.contains_key("ship"), "{name}");
        let by_daemon = spec.ship_record_stage().is_some();
        assert_eq!(by_daemon, archon_pipeline::autonomy::ships(spec), "{name}");
        shipping += usize::from(by_daemon);
    }
    assert_eq!(
        shipping, 5,
        "adaptive, direct, swarm, refactor and performance ship"
    );
}

/// [`delivering`], with the automatic repair retry on or off.
async fn delivering_repairing(auto_repair: bool) -> (Harness, FakeGh) {
    let mut config = archon_core::config::Config::default();
    config.review.strategy = archon_core::config::ReviewStrategy::Legacy;
    config.review.auto_repair = auto_repair;
    let h = Harness::with_config(config).await;
    h.add_pipeline(REVIEWED, REVIEWED_TOML);
    add_origin(&h);
    let gh = FakeGh::install(&h);
    (h, gh)
}

async fn brief_of(h: &Harness, item: &QueueItem) -> String {
    h.ctx.store.lock().await.item(&item.id).unwrap().brief
}

const REPAIR_OPENING: &str = "Automatic repair (archond retries a refused record once).";
const TOO_FEW: &str =
    "only 2 completed reviewer(s) returned a readable verdict and this item's review level needs 3";

/// A strict item whose lead names 2 of the 3 reviewers it owes is refused.
async fn refused_lead(h: &Harness, strict: &QueueItem) {
    assert_eq!(h.state(&strict.id).await.kind(), "running");
    settle_reviewed_by(h, 2, 2).await;
}

#[tokio::test]
async fn a_refused_review_is_repaired_by_one_automatic_retry_that_passes() {
    let (h, gh) = delivering_repairing(true).await;
    let item = enqueue(&h, "adaptive", asking(ReviewLevel::Strict))
        .await
        .unwrap();
    h.dispatch().await;
    let first = h.run(&item.id).await;
    refused_lead(&h, &item).await;

    assert_eq!(
        h.state(&item.id).await.kind(),
        "running",
        "retried, not failed"
    );
    let brief = brief_of(&h, &item).await;
    assert!(brief.contains(REPAIR_OPENING), "{brief}");
    assert!(brief.contains(TOO_FEW), "{brief}");
    assert!(brief.contains("Repair the record only."), "{brief}");
    let notices = h.notices(NotificationKind::Progress).await;
    let line = notices
        .iter()
        .find(|n| n.starts_with("review gate refused"));
    let line = line.unwrap_or_else(|| panic!("{notices:?}"));
    assert!(
        line.contains("retrying once to repair the record"),
        "{line}"
    );
    assert!(h.notices(NotificationKind::Outcome).await.is_empty());

    let runs = h.ctx.store.lock().await.runs_for_item(&item.id).unwrap();
    let second = runs.last().expect("a second run").clone();
    assert_eq!(
        (&second.branch, &second.workspace),
        (&first.branch, &first.workspace)
    );
    settle_reviewed_by(&h, 3, 3).await;
    succeeded(&h, &item).await;
    let runs = h.ctx.store.lock().await.runs_for_item(&item.id).unwrap();
    assert_eq!(runs.len(), 2, "the failed run stays in the history");
    assert!(matches!(
        runs[0].state,
        archon_core::run::RunState::Failed { .. }
    ));
    assert_eq!(gh.count("pr create"), 1, "{:?}", gh.calls());
}

/// The repair run keeps the first run's two reads, so it is refused for a fail it names.
#[tokio::test]
async fn a_second_refusal_fails_the_item_with_both_reasons() {
    let (h, _gh) = delivering_repairing(true).await;
    let item = enqueue(&h, "adaptive", asking(ReviewLevel::Strict))
        .await
        .unwrap();
    h.dispatch().await;
    refused_lead(&h, &item).await;
    assert_eq!(h.state(&item.id).await.kind(), "running");
    let repair = h.running().await.remove(0);
    let reviewer = h
        .backend
        .delegate(repair.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let built = shipped_by(
        &h,
        &repair,
        "Built; reviewed",
        pass_by(std::slice::from_ref(&reviewer)),
    )
    .await;
    h.backend
        .complete_delegated(&reviewer, verdict_on(&built, "fail"));
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;

    let error = failed(&h, &item).await;
    assert!(
        error.contains("the review this pipeline declares is not on record"),
        "{error}"
    );
    let first = format!(
        "The first refusal was: the review this pipeline declares is not on record: \
         `review.reviewers`: {TOO_FEW}"
    );
    assert!(error.contains(&first), "both reasons: {error}");
    let second = format!("{reviewer} failed");
    assert!(
        error.contains("0 of the reviewers named passed the branch head"),
        "{error}"
    );
    assert!(error.contains(&second), "both reasons: {error}");
    let brief = brief_of(&h, &item).await;
    assert_eq!(brief.matches(REPAIR_OPENING).count(), 1, "repaired once");
    assert_eq!(
        h.notices(NotificationKind::Outcome).await.len(),
        1,
        "told once"
    );
}

#[tokio::test]
async fn a_failure_that_is_not_a_record_refusal_is_not_repaired() {
    let (h, _gh) = delivering_repairing(true).await;
    let (item, _) = started(&h, "direct").await;
    h.settle_running(|_| StageOutcome::Failed {
        error: "the build is broken".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    failed(&h, &item).await;
    assert!(!brief_of(&h, &item).await.contains(REPAIR_OPENING));
}

#[tokio::test]
async fn the_config_switch_turns_the_automatic_repair_off() {
    let (h, _gh) = delivering_repairing(false).await;
    let item = enqueue(&h, "adaptive", asking(ReviewLevel::Strict))
        .await
        .unwrap();
    h.dispatch().await;
    refused_lead(&h, &item).await;

    let error = failed(&h, &item).await;
    assert!(error.contains(TOO_FEW), "{error}");
    assert!(!brief_of(&h, &item).await.contains(REPAIR_OPENING));
}

#[tokio::test]
async fn a_cancelled_item_is_not_repaired() {
    let (h, _gh) = delivering_repairing(true).await;
    let item = enqueue(&h, "adaptive", asking(ReviewLevel::Strict))
        .await
        .unwrap();
    h.dispatch().await;
    let cancel = Request::CancelItem {
        item: item.id.clone(),
        reason: None,
    };
    h.cli(cancel).await.expect("cancelled");
    h.dispatch().await;

    assert_eq!(h.state(&item.id).await.kind(), "cancelled");
    assert!(!brief_of(&h, &item).await.contains(REPAIR_OPENING));
}

#[tokio::test]
async fn a_steered_run_is_not_repaired() {
    let (h, _gh) = delivering_repairing(true).await;
    let item = enqueue(&h, "adaptive", asking(ReviewLevel::Strict))
        .await
        .unwrap();
    h.dispatch().await;
    let steer = Request::SteerItem {
        item: item.id.clone(),
        steer: Steer {
            abort: Some(archon_core::steer::Then::Retry),
            ..Steer::default()
        },
    };
    h.orchestrator(steer).await.expect("steered");
    h.dispatch().await;
    let run = h.run(&item.id).await;
    let edits = h.ctx.store.lock().await.run_edits(&run.id).unwrap();
    assert!(!edits.is_empty(), "the steer is on record");
    h.dispatch().await;
    refused_lead(&h, &item).await;

    failed(&h, &item).await;
    assert!(!brief_of(&h, &item).await.contains(REPAIR_OPENING));
}

/// A record whose hash names no object is repaired in its stage by asking
/// for the hashes alone: the work stands, and `direct` owes no review.
#[tokio::test]
async fn a_refused_ship_record_is_repaired_without_redoing_the_work() {
    let (h, gh) = delivering_repairing(true).await;
    let (item, run) = started(&h, "direct").await;
    let mut wrong = change(&run.workspace);
    let commit = wrong["commit"].as_str().unwrap().to_owned();
    wrong["tree"] = json!(commit[..9]);
    settle_with(&h, wrong).await;

    let objective = in_repair_turn(&h, &item, "names no single tree").await;
    assert!(
        objective.contains("redo nothing that is done"),
        "{objective}"
    );
    assert!(
        !objective.contains("delegate exactly one reviewer"),
        "{objective}"
    );
    let brief = brief_of(&h, &item).await;
    assert!(!brief.contains(REPAIR_OPENING), "no item repair: {brief}");

    settle_with(&h, record(&run.workspace)).await;
    succeeded(&h, &item).await;
    assert_eq!(pushed(&origin_of(&h), &run.branch), Some(commit));
    assert_eq!(gh.count("pr create"), 1, "{:?}", gh.calls());
}

/// Uncommitted changes the stage left are its to commit: the delivery's
/// refusal is repaired once, quoted, and the fixed branch ships.
#[tokio::test]
async fn a_delivery_refused_for_uncommitted_changes_is_repaired() {
    let (h, gh) = delivering_repairing(true).await;
    let (item, run) = started(&h, "direct").await;
    let verified = change(&run.workspace);
    std::fs::write(run.workspace.join("README.md"), "edited, not committed\n").unwrap();
    settle_with(&h, verified).await;

    assert_eq!(h.state(&item.id).await.kind(), "running", "repaired");
    let brief = brief_of(&h, &item).await;
    assert!(brief.contains(REPAIR_OPENING), "{brief}");
    assert!(brief.contains("Archon refused to deliver"), "{brief}");
    assert!(brief.contains("uncommitted changes"), "{brief}");
    assert!(brief.contains("never one you set"), "{brief}");
    let notices = h.notices(NotificationKind::Progress).await;
    let line = notices.iter().find(|n| n.starts_with("delivery refused"));
    let line = line.unwrap_or_else(|| panic!("{notices:?}"));
    assert!(line.contains("retrying once to repair it"), "{line}");

    git(
        &run.workspace,
        &["commit", "--quiet", "-am", "Commit the README"],
    );
    settle_with(&h, record(&run.workspace)).await;
    succeeded(&h, &item).await;
    assert_eq!(gh.count("pr create"), 1, "{:?}", gh.calls());
}

/// A foreign identity is routed to the repair with a note that says how to
/// fix it without setting one, and stays refused while the commits keep it.
#[tokio::test]
async fn a_foreign_identity_is_repaired_once_and_still_refused() {
    let (h, gh) = delivering_repairing(true).await;
    let (item, run) = started(&h, "direct").await;
    std::fs::write(run.workspace.join("change.txt"), "a change\n").unwrap();
    git(&run.workspace, &["add", "change.txt"]);
    let committed = Command::new("git")
        .arg("-C")
        .arg(&run.workspace)
        .args(["commit", "--quiet", "-m", "Change the thing"])
        .env("GIT_AUTHOR_EMAIL", "agent@elsewhere.invalid")
        .env("GIT_COMMITTER_EMAIL", "agent@elsewhere.invalid")
        .status()
        .unwrap();
    assert!(committed.success());
    settle_with(&h, record(&run.workspace)).await;

    assert_eq!(h.state(&item.id).await.kind(), "running", "repaired");
    let brief = brief_of(&h, &item).await;
    assert!(
        brief.contains("never by setting an identity itself"),
        "{brief}"
    );

    settle_with(&h, record(&run.workspace)).await;
    let error = failed(&h, &item).await;
    assert!(error.contains("were not made under this repository's git identity"));
    assert!(error.contains("The first refusal was"), "{error}");
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    assert!(gh.calls().is_empty());
}

/// A refusal the stage cannot fix in its worktree is not repaired.
#[tokio::test]
async fn a_delivery_refusal_the_stage_cannot_fix_is_not_repaired() {
    let (h, _gh) = delivering_repairing(true).await;
    let (item, run) = started(&h, "direct").await;
    let tree = git(&h.repo, &["rev-parse", "main^{tree}"]);
    let theirs = git(
        &h.repo,
        &["commit-tree", &tree, "-p", "main", "-m", "theirs"],
    );
    let onto = format!("{theirs}:refs/heads/{}", run.branch);
    git(&h.repo, &["push", "--quiet", "origin", &onto]);
    settle_changed(&h, json!({})).await;

    let error = failed(&h, &item).await;
    assert!(error.contains("Archon never force-pushes"), "{error}");
    assert!(!brief_of(&h, &item).await.contains(REPAIR_OPENING));
}

/// A `direct` agent that failed for infrastructure is woken in place, hands
/// in its ship record in its answer, and ends with its attempt.
#[tokio::test]
async fn a_woken_agent_ships_from_its_answer_and_ends() {
    let (h, gh) = delivering().await;
    let (item, run) = started(&h, "direct").await;
    let agent = h.running().await.remove(0).aether_agent.unwrap();
    h.backend.fail_agent(&agent);
    h.settle_running(|_| StageOutcome::Failed {
        error: "the engine went away".into(),
        infra: true,
    })
    .await;
    h.dispatch().await;
    assert_eq!(h.backend.woken(), std::slice::from_ref(&agent));
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent");

    let record = change(&run.workspace);
    let reply = format!("Finished it.\n\n```json\n{record}\n```\n");
    h.backend.answer(&agent, resumed_reply_outcome(&reply));
    executor::turn_ended(&h.ctx, &agent)
        .await
        .expect("turn end");
    h.dispatch().await;

    succeeded(&h, &item).await;
    assert_eq!(gh.count("pr create"), 1, "{:?}", gh.calls());
    assert!(
        h.backend.cancelled().contains(&agent),
        "it ends with its attempt"
    );
}
