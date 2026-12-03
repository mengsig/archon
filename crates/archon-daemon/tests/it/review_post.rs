//! A `review` item whose brief asks for a pull request comment: the lead hands
//! Archon its verdict and comment before it posts, a post the engine's approval
//! refuses keeps the passed review and raises a blocker instead of failing the
//! item, and a retry posts the kept comment without a new review while the
//! pull request's head is unchanged. A moved head refuses the retry: a new
//! `review` item reviews the new head.

use crate::common;
use crate::review_only::{
    FORK_PR, contributor_commit, fork_pull_request, retry_with, review_item, shown_pr,
};

use archon_core::aether_ids::AetherAgentId;
use archon_core::autonomy::ReviewLevel;
use archon_core::id::RequestId;
use archon_core::notify::NotificationKind;
use archon_core::protocol::{ClientKind, Reply, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::handlers;
use archon_daemon::triggers::{self, TriggerEvent};
use common::delivery::{FakeGh, origin_of};
use common::{Harness, REVIEW_MODEL, git};
use serde_json::{Value, json};

pub(crate) const REASON: &str = "auto mode: posting to a public pull request needs a human";

/// The comment a lead posts for its review of `head`, which it names in full.
pub(crate) fn comment(head: &str) -> String {
    format!("PASS at {head}: no blocking findings. ```rust\nfn ok() {{}}\n```")
}

fn kept_key(item: &QueueItem) -> String {
    format!("review_post:{}", item.id)
}

pub(crate) async fn kept(h: &Harness, item: &QueueItem) -> Option<Value> {
    let raw = h.kv(&kept_key(item)).await?;
    Some(serde_json::from_str(&raw).expect("a kept post is JSON"))
}

/// `structured` as `archon mcp` forwards the lead's `submit_verdict` call.
pub(crate) async fn try_submit(
    h: &Harness,
    lead: &StageRun,
    structured: Value,
) -> Result<Reply, archon_core::error::ArchonError> {
    let agent: &AetherAgentId = lead.aether_agent.as_ref().expect("a running lead");
    let request = Request::SubmitVerdict {
        summary: format!("Reviewed {FORK_PR}"),
        structured: Some(structured),
        restating: false,
        caller: Some(agent.clone()),
    };
    let tracked = Request::Tracked {
        request_id: RequestId::new(),
        idempotency_key: None,
        request: Box::new(request),
    };
    let request = Request::ForAgent {
        caller: agent.clone(),
        request: Box::new(tracked),
    };
    handlers::handle(&h.ctx, ClientKind::ArchonMcp, request).await
}

pub(crate) async fn submit(h: &Harness, lead: &StageRun, structured: Value) -> Reply {
    let reply = try_submit(h, lead, structured).await;
    reply.expect("the lead's record is accepted")
}

/// GitHub shows #200 at `moved`, a commit pushed after the review.
pub(crate) fn push_after_review(h: &Harness, gh: &FakeGh) -> String {
    let moved = contributor_commit(h, "later.txt", "pushed after the review\n");
    let base = git(&origin_of(h), &["rev-parse", "main"]);
    gh.headed(200, &shown_pr(&moved, &base));
    gh.show(&moved, "MERGEABLE", json!([]));
    moved
}

pub(crate) fn record(reviewer: &AetherAgentId, publication: Value) -> Value {
    json!({
        "review": {"verdict": "pass", "reviewers": [reviewer.as_str()]},
        "publication": publication,
    })
}

/// The running lead's one reviewer passes `head` from the pull request's fork point.
pub(crate) async fn reviewed_by_one(
    h: &Harness,
    item: &QueueItem,
    head: &str,
) -> (StageRun, AetherAgentId) {
    let lead = h.running().await.remove(0);
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let runs = h.ctx.store.lock().await.runs_for_item(&item.id).unwrap();
    let newest = runs.iter().max_by_key(|run| run.started_at).expect("a run");
    let base = git(&newest.workspace, &["merge-base", "HEAD", "origin/main"]);
    let verdict = json!({"verdict": "pass", "head": head, "base": base, "findings": []});
    h.backend.complete_delegated(&reviewer, verdict);
    (lead, reviewer)
}

pub(crate) async fn settle(h: &Harness, structured: Value) {
    let done = StageOutcome::Completed {
        summary: format!("Reviewed {FORK_PR}"),
        structured: Some(structured),
    };
    let settled = h.settle_running(|_| done.clone()).await;
    assert_eq!(settled.len(), 1, "{settled:?}");
    h.dispatch().await;
}

/// A review of #200 that passed `head` and whose post the approval refused.
pub(crate) async fn refused_post() -> (Harness, FakeGh, String, QueueItem, AetherAgentId) {
    let (h, gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    let told = &h.backend.requests()[0].instructions;
    assert!(told.contains("\n## Posting the review\n"), "{told}");
    let (lead, reviewer) = reviewed_by_one(&h, &item, &head).await;

    let prepared = json!({"state": "prepared", "body": comment(&head)});
    submit(&h, &lead, record(&reviewer, prepared)).await;
    let before = kept(&h, &item).await.expect("kept before the post");
    assert_eq!(
        (before["state"].as_str(), before["head"].as_str()),
        (Some("prepared"), Some(head.as_str()))
    );
    assert_eq!(before["body"], comment(&head));

    let refused = json!({"state": "refused", "body": comment(&head), "reason": REASON});
    settle(&h, record(&reviewer, refused)).await;
    (h, gh, head, item, reviewer)
}

/// What the orchestrator is told of `item`'s finish.
pub(crate) async fn finished_news(h: &Harness, item: &QueueItem) -> String {
    let held = triggers::held(&h.ctx).await.expect("held triggers");
    let news = held.iter().rev().find_map(|event| match event {
        TriggerEvent::ItemFinished {
            item: id, summary, ..
        } if id == &item.id => Some(summary.clone()),
        _ => None,
    });
    news.expect("the orchestrator hears of the finish")
}

/// The stages of `item`'s newest run.
pub(crate) async fn latest_stages(h: &Harness, item: &QueueItem) -> Vec<StageRun> {
    let store = h.ctx.store.lock().await;
    let runs = store.runs_for_item(&item.id).unwrap();
    let newest = runs.iter().max_by_key(|run| run.started_at).expect("a run");
    store.stage_runs(&newest.id).unwrap()
}

pub(crate) fn reviewed_head(stages: &[StageRun]) -> Option<String> {
    let mut passed = stages
        .iter()
        .rev()
        .filter(|s| s.state == StageState::Completed);
    passed.find_map(|s| archon_pipeline::review::reviewed_head(s.structured.as_ref()))
}

#[tokio::test]
async fn a_refused_post_keeps_the_passed_review_and_raises_a_blocker() {
    let (h, _gh, head, item, _) = refused_post().await;

    let state = h.state(&item.id).await;
    assert!(
        matches!(state, QueueState::Succeeded { .. }),
        "not failed: {state:?}"
    );
    assert_eq!(reviewed_head(&h.stages(&item.id).await), Some(head.clone()));
    let kept = kept(&h, &item)
        .await
        .expect("the verdict and comment are kept");
    assert_eq!(kept["state"], "refused");
    assert_eq!(
        (kept["reason"].as_str(), kept["body"].as_str()),
        (Some(REASON), Some(comment(&head).as_str()))
    );
    let blockers = h.notices(NotificationKind::Blocker).await;
    let [told] = blockers.as_slice() else {
        panic!("one blocker, the run's completion notice: {blockers:?}")
    };
    assert!(
        told.contains("Review passed, post refused") && told.contains(REASON),
        "{told}"
    );
    assert!(
        told.contains(&format!("archon queue retry {}", item.id)),
        "{told}"
    );
    assert!(told.contains(&head), "{told}");
    let outcomes = h.notices(NotificationKind::Outcome).await;
    assert!(
        outcomes.is_empty(),
        "an outcome resolves the blocker: {outcomes:?}"
    );
    let news = finished_news(&h, &item).await;
    assert!(
        news.contains("Review passed, post refused") && news.contains(REASON),
        "the orchestrator hears the post is owed and why: {news}"
    );
}

#[tokio::test]
async fn a_retry_on_an_unchanged_head_posts_the_kept_comment_without_a_new_review() {
    let (h, _gh, head, item, reviewer) = refused_post().await;
    let spawned = h.backend.requests().len();

    h.cli(retry_with(&item, None)).await.expect("retried");
    h.dispatch().await;
    let told = &h.backend.requests()[spawned].instructions;
    assert!(
        told.contains("\n## Kept review to post\n") && told.contains(&comment(&head)),
        "{told}"
    );
    assert!(told.contains(reviewer.as_str()), "{told}");
    assert!(!told.contains("\n## Posting the review\n"), "{told}");

    // The new lead delegates no reviewer: it names the earlier one, checks the head and posts.
    let lead = h.running().await.remove(0);
    submit(&h, &lead, record(&reviewer, json!({"state": "prepared"}))).await;
    let posted = json!({"state": "posted", "url": format!("{FORK_PR}#issuecomment-1")});
    submit(&h, &lead, record(&reviewer, posted.clone())).await;
    assert!(
        kept(&h, &item).await.is_some(),
        "kept until the gate has read it"
    );
    settle(&h, record(&reviewer, posted)).await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let stages = latest_stages(&h, &item).await;
    assert_eq!(
        reviewed_head(&stages),
        Some(head),
        "the kept pass stands for the head"
    );
    assert!(
        kept(&h, &item).await.is_none(),
        "a posted comment is no longer owed"
    );
    assert_eq!(
        h.notices(NotificationKind::Blocker).await.len(),
        1,
        "no new blocker"
    );
    let outcomes = h.notices(NotificationKind::Outcome).await;
    assert_eq!(
        outcomes.len(),
        1,
        "the delivery resolves the blocker: {outcomes:?}"
    );
}

#[tokio::test]
async fn a_kept_post_cannot_bypass_a_pruned_fail_in_its_retry() {
    let (mut h, _gh, head, item, earlier) = refused_post().await;
    h.cli(retry_with(&item, None)).await.expect("retried");
    h.dispatch().await;
    let retry = h.running().await.remove(0);
    let findings = json!([{"title": "the callback drops records", "blocking": true,
        "citation": "the request", "failure_scenario": "an empty batch drops the next row",
        "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let event = crate::review_rounds::fail(&h, &retry, &json!(head), None, findings);
    crate::review_rounds::handle(&h, &event).await;
    let failed = event.agent.unwrap();
    let tally = crate::review_rounds::read_tally(&h, &retry).await;
    assert_eq!(tally["fails"][0]["agent"], failed.as_str());
    h.backend.forget_delegated(&failed);
    h.restart();
    archon_daemon::executor::recover(&h.ctx).await.unwrap();
    h.dispatch().await;

    let prepared = record(
        &earlier,
        json!({"state": "prepared", "body": comment(&head)}),
    );
    assert!(try_submit(&h, &retry, prepared).await.is_err());
    let posted = record(&earlier, json!({"state": "posted", "url": FORK_PR}));
    settle(&h, posted).await;
    assert!(!matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert!(kept(&h, &item).await.is_none());
}

#[tokio::test]
async fn a_retry_after_the_head_moved_is_refused_and_a_new_item_reviews_again() {
    let (h, gh, head, item, _) = refused_post().await;
    let moved = push_after_review(&h, &gh);

    let refused = h.cli(retry_with(&item, None)).await;
    let told = refused
        .expect_err("a retry would review the old head")
        .to_string();
    assert!(
        told.contains(&moved) && told.contains(&head) && told.contains("new `review` item"),
        "{told}"
    );
    let again = h.cli(retry_with(&item, None)).await;
    again.expect_err("still refused: the old head is never reviewed again");
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");

    let spawned = h.backend.requests().len();
    let again = review_item(&h, &moved, ReviewLevel::Standard).await;
    assert_ne!(again.id, item.id);
    let told = &h.backend.requests()[spawned].instructions;
    assert!(told.contains("\n## Posting the review\n"), "{told}");
    assert!(!told.contains("\n## Kept review to post\n"), "{told}");
}

#[tokio::test]
async fn a_final_record_without_its_post_still_raises_the_blocker() {
    let (h, _gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    let (lead, reviewer) = reviewed_by_one(&h, &item, &head).await;
    let prepared = json!({"state": "prepared", "body": comment(&head)});
    submit(&h, &lead, record(&reviewer, prepared)).await;

    let review = json!({"review": {"verdict": "pass", "reviewers": [reviewer.as_str()]}});
    settle(&h, review).await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let owed = kept(&h, &item).await.expect("still owed");
    assert_eq!(owed["body"], comment(&head));
    let blockers = h.notices(NotificationKind::Blocker).await;
    let [told] = blockers.as_slice() else {
        panic!("one blocker: {blockers:?}")
    };
    assert!(
        told.contains("Review passed, post refused") && told.contains("did not post"),
        "{told}"
    );
}

#[tokio::test]
async fn a_failed_run_forgets_the_pass_its_precheck_kept() {
    let (h, _gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    let (lead, reviewer) = reviewed_by_one(&h, &item, &head).await;
    let prepared = json!({"state": "prepared", "body": comment(&head)});
    submit(&h, &lead, record(&reviewer, prepared)).await;
    assert!(kept(&h, &item).await.is_some(), "kept before the post");

    let failed = StageOutcome::Failed {
        error: "a blocking finding after all".to_owned(),
        infra: false,
    };
    h.settle_running(|_| failed.clone()).await;
    h.dispatch().await;

    let state = h.state(&item.id).await;
    assert!(!matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert!(
        kept(&h, &item).await.is_none(),
        "a failed review leaves no pass to post"
    );
}

#[tokio::test]
async fn a_retry_that_reviews_again_and_fails_keeps_no_pass() {
    let (h, _gh, head, item, _) = refused_post().await;
    h.cli(retry_with(&item, None)).await.expect("retried");
    h.dispatch().await;

    // This lead reviews again with a reviewer of its own and a new comment, then fails.
    let (lead, reviewer) = reviewed_by_one(&h, &item, &head).await;
    let prepared = json!({"state": "prepared", "body": format!("a new comment on {head}")});
    submit(&h, &lead, record(&reviewer, prepared)).await;
    let failed = StageOutcome::Failed {
        error: "a blocking finding after all".to_owned(),
        infra: false,
    };
    h.settle_running(|_| failed.clone()).await;
    h.dispatch().await;

    assert!(
        kept(&h, &item).await.is_none(),
        "the failed run's own pass is not kept"
    );
}

#[tokio::test]
async fn a_fresh_retry_drops_the_kept_review_and_reviews_again() {
    let (h, _gh, _head, item, _) = refused_post().await;
    let spawned = h.backend.requests().len();
    let mut fresh = retry_with(&item, None);
    let Request::RetryItem { fresh: asked, .. } = &mut fresh else {
        unreachable!("a retry request")
    };
    *asked = true;

    h.cli(fresh).await.expect("retried fresh");
    assert!(
        kept(&h, &item).await.is_none(),
        "a new branch carries no reviewer"
    );
    h.dispatch().await;
    let told = &h.backend.requests()[spawned].instructions;
    assert!(told.contains("\n## Posting the review\n"), "{told}");
    assert!(!told.contains("\n## Kept review to post\n"), "{told}");
}

#[tokio::test]
async fn a_push_after_the_retry_was_queued_stops_the_kept_post() {
    let (h, gh, head, item, reviewer) = refused_post().await;
    h.cli(retry_with(&item, None)).await.expect("retried");
    h.dispatch().await;
    let moved = push_after_review(&h, &gh);

    let refused = h.cli(retry_with(&item, None)).await;
    refused.expect_err("a running item is not retried");
    assert!(
        kept(&h, &item).await.is_some(),
        "a refused retry changes nothing"
    );

    let lead = h.running().await.remove(0);
    let prepared = record(&reviewer, json!({"state": "prepared"}));
    let told = try_submit(&h, &lead, prepared)
        .await
        .expect_err("not posted");
    let told = told.to_string();
    assert!(
        told.contains("do not post") && told.contains(&moved) && told.contains(&head),
        "{told}"
    );
    assert!(
        kept(&h, &item).await.is_none(),
        "no later run posts it either"
    );
}
