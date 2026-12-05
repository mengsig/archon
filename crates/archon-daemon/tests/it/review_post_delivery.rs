//! How a retry delivers a kept review post: credited from the store whatever
//! Aether still remembers and in whatever order its lead names the reviewers,
//! asked for the post alone and told of no review to run, unhindered by a
//! worker it delegates or by that worker's own failing check, refused once
//! the pull request's base no longer starts where its reviewers read from,
//! and dropped once a reviewer the retry tallied failed it. An owed post
//! leads the item's own summary.

use crate::common;
use crate::review_only::{fork_pull_request, retry_with, review_item, rewrite_base, shown_pr};
use crate::review_post::{
    REASON, comment, kept, latest_stages, record, refused_post, reviewed_head, settle, submit,
    try_submit,
};

use archon_core::aether_ids::AetherAgentId;
use archon_core::autonomy::ReviewLevel;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun, review_tally_key};
use common::delivery::origin_of;
use common::{Harness, REVIEW_MODEL, git};
use serde_json::{Value, json};

/// `publication` beside a pass naming `reviewers` in this order.
pub(crate) fn named(reviewers: &[&AetherAgentId], publication: Value) -> Value {
    let reviewers: Vec<&str> = reviewers.iter().map(|r| r.as_str()).collect();
    json!({"review": {"verdict": "pass", "reviewers": reviewers}, "publication": publication})
}

/// Retry `item`, dispatched; the new lead's instructions.
pub(crate) async fn retried(h: &Harness, item: &QueueItem) -> String {
    let spawned = h.backend.requests().len();
    h.cli(retry_with(item, None)).await.expect("retried");
    h.dispatch().await;
    h.backend.requests()[spawned].instructions.clone()
}

/// The running lead delivers the kept comment naming `reviewers`, and the item succeeds.
async fn deliver(h: &Harness, item: &QueueItem, reviewers: &[&AetherAgentId]) {
    let lead = h.running().await.remove(0);
    submit(h, &lead, named(reviewers, json!({"state": "prepared"}))).await;
    let url = "https://github.com/o/r/pull/200#issuecomment-1";
    settle(h, named(reviewers, json!({"state": "posted", "url": url}))).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert!(kept(h, item).await.is_none(), "posted, so no longer owed");
}

/// A strict review of #200 by three reviewers, its post refused.
async fn strict_refused_post() -> (Harness, String, QueueItem, Vec<AetherAgentId>) {
    let (h, _gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Strict).await;
    let lead = h.running().await.remove(0);
    let agent = lead.aether_agent.clone().expect("a running lead");
    let reviewers: Vec<AetherAgentId> = (0..3)
        .map(|_| h.backend.delegate(&agent, REVIEW_MODEL))
        .collect();
    let base = git(
        &h.run(&item.id).await.workspace,
        &["merge-base", "HEAD", "origin/main"],
    );
    let verdict = json!({"verdict": "pass", "head": head, "base": base, "findings": []});
    for reviewer in &reviewers {
        h.backend.complete_delegated(reviewer, verdict.clone());
    }
    let order = [&reviewers[2], &reviewers[0], &reviewers[1]];
    let prepared = json!({"state": "prepared", "body": comment(&head)});
    submit(&h, &lead, named(&order, prepared)).await;
    let refused = json!({"state": "refused", "body": comment(&head), "reason": REASON});
    settle(&h, named(&order, refused)).await;
    assert!(kept(&h, &item).await.is_some(), "owed");
    (h, head, item, reviewers)
}

#[tokio::test]
async fn a_retry_names_the_kept_reviewers_in_any_order() {
    let (h, head, item, reviewers) = strict_refused_post().await;
    retried(&h, &item).await;

    let order: Vec<&AetherAgentId> = reviewers.iter().collect();
    deliver(&h, &item, &order).await;

    let stages = latest_stages(&h, &item).await;
    assert_eq!(reviewed_head(&stages), Some(head), "the kept pass stands");
}

#[tokio::test]
async fn a_delivering_lead_is_told_of_no_review_to_run() {
    let (h, _head, item, reviewers) = strict_refused_post().await;
    let first = h.backend.requests()[0].instructions.clone();
    assert!(first.contains("Delegate all 2 yourself"), "{first}");

    let told = retried(&h, &item).await;

    assert!(told.contains("\n## Kept review to post\n"), "{told}");
    assert!(!told.contains("\n## Review on record\n"), "{told}");
    assert!(!told.contains("Delegate all 2"), "{told}");
    assert!(
        reviewers.iter().all(|r| told.contains(r.as_str())),
        "{told}"
    );
}

#[tokio::test]
async fn a_delivering_lead_is_asked_for_the_post_and_no_review() {
    let (h, _gh, head, item, _) = refused_post().await;
    let reviewing = h.backend.requests().remove(0);
    assert!(
        reviewing.instructions.contains("to reviewers as the base"),
        "the reviewing lead is told the base its reviewers read from"
    );
    assert!(
        reviewing.instructions.contains("\n## Delegation\n"),
        "the reviewing lead is told how to delegate its reviewers"
    );
    let spawned = h.backend.requests().len();

    retried(&h, &item).await;

    let delivering = h.backend.requests().remove(spawned);
    let asked = &delivering.objective;
    assert!(asked.starts_with("# Post the kept review: "), "{asked}");
    assert!(
        asked.contains(&head) && asked.contains(&item.title),
        "{asked}"
    );
    assert!(asked.contains("delegate no one"), "{asked}");
    assert_ne!(asked, &reviewing.objective, "not the stage's review prompt");
    let told = &delivering.instructions;
    assert!(told.contains("\n## Reviewed pull request\n"), "{told}");
    assert!(!told.contains("\n## Pull request under review\n"), "{told}");
    assert!(!told.contains("to reviewers as the base"), "{told}");
    assert!(!told.contains("\n## Delegation\n"), "{told}");
}

#[tokio::test]
async fn a_worker_the_delivering_lead_delegates_is_no_reviewer_of_its_own() {
    let (h, _gh, head, item, reviewer) = refused_post().await;
    retried(&h, &item).await;
    let lead = h.running().await.remove(0);
    let agent = lead.aether_agent.as_ref().expect("a running lead");
    let worker = h.backend.delegate_as(agent, REVIEW_MODEL, "worker");
    h.backend
        .complete_delegated(&worker, json!({"found": "the comment is not posted yet"}));

    deliver(&h, &item, &[&reviewer]).await;

    let tally = h.kv(&review_tally_key(&lead.id)).await;
    let tally = tally.expect("the attempt read its children");
    assert!(
        tally.contains(worker.as_str()),
        "the worker was read: {tally}"
    );
    let stages = latest_stages(&h, &item).await;
    assert_eq!(reviewed_head(&stages), Some(head), "the kept pass stands");
}

#[tokio::test]
async fn a_failed_retry_that_delegated_only_a_worker_keeps_the_pass() {
    let (h, _gh, head, item, _) = refused_post().await;
    retried(&h, &item).await;
    let lead = h.running().await.remove(0);
    let agent = lead.aether_agent.as_ref().expect("a running lead");
    let worker = h.backend.delegate_as(agent, REVIEW_MODEL, "worker");
    h.backend
        .complete_delegated(&worker, json!({"found": "the post is still refused"}));
    let read = json!({"fails": [], "read": [worker], "every_fail_kept": true});
    let key = review_tally_key(&lead.id);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &read.to_string())
        .unwrap();

    let failed = StageOutcome::Failed {
        error: "the engine stopped before the post".to_owned(),
        infra: false,
    };
    h.settle_running(|_| failed.clone()).await;
    h.dispatch().await;

    let kept = kept(&h, &item).await.expect("a worker reviewed nothing");
    assert_eq!(kept["body"], comment(&head));
}

/// A worker `lead` delegated returns a failing check of `head`, which Archon
/// tallies as a fail no reviewer reported.
async fn worker_fails_its_check(h: &Harness, lead: &StageRun, head: &str) -> AetherAgentId {
    let agent = lead.aether_agent.as_ref().expect("a running lead");
    let worker = h.backend.delegate_as(agent, REVIEW_MODEL, "worker");
    let finding =
        json!({"title": "its own check failed", "blocking": true, "evidence": "a failing test"});
    let failing = json!({"verdict": "fail", "head": head, "findings": [finding]});
    h.backend.complete_delegated(&worker, failing);
    archon_daemon::executor::reviewer_settled(&h.ctx, agent, &worker)
        .await
        .expect("the worker's result is read");
    let tally = h.kv(&review_tally_key(&lead.id)).await;
    let tally: Value = serde_json::from_str(&tally.expect("the attempt read its children"))
        .expect("a tally is JSON");
    let failed = format!("{}{}", tally["fails"], tally["other_fails"]);
    assert!(
        failed.contains(worker.as_str()),
        "its fail is tallied: {tally}"
    );
    assert!(tally["reports"].is_null(), "no reviewer reported: {tally}");
    worker
}

#[tokio::test]
async fn a_worker_s_failing_check_leaves_the_kept_pass_to_deliver() {
    let (h, _gh, head, item, reviewer) = refused_post().await;
    retried(&h, &item).await;
    let lead = h.running().await.remove(0);
    worker_fails_its_check(&h, &lead, &head).await;

    deliver(&h, &item, &[&reviewer]).await;

    let stages = latest_stages(&h, &item).await;
    assert_eq!(reviewed_head(&stages), Some(head), "the kept pass stands");
}

#[tokio::test]
async fn a_failed_retry_keeps_the_pass_past_a_worker_s_failing_check() {
    let (h, _gh, head, item, _) = refused_post().await;
    retried(&h, &item).await;
    let lead = h.running().await.remove(0);
    worker_fails_its_check(&h, &lead, &head).await;

    let failed = StageOutcome::Failed {
        error: "the engine stopped before the post".to_owned(),
        infra: false,
    };
    h.settle_running(|_| failed.clone()).await;
    h.dispatch().await;

    let kept = kept(&h, &item)
        .await
        .expect("a worker's check is no review");
    assert_eq!(kept["body"], comment(&head));
}

#[tokio::test]
async fn a_delivery_is_refused_once_the_base_no_longer_holds_the_reviewed_fork() {
    let (h, gh, head, item, reviewer) = refused_post().await;
    retried(&h, &item).await;
    // The base is rewritten while the delivering lead runs, before it posts.
    rewrite_base(&h, &gh, &head);

    let lead = h.running().await.remove(0);
    let prepared = record(&reviewer, json!({"state": "prepared"}));
    let refused = try_submit(&h, &lead, prepared).await;

    let refused = refused
        .expect_err("the pull request carries commits no reviewer read")
        .to_string();
    assert!(refused.contains("shares no history"), "{refused}");
    assert!(refused.contains("no longer covers"), "{refused}");
    // No item, this one or a new one, reads a change with no start: GitHub's base comes first.
    assert!(refused.contains("Post nothing"), "{refused}");
    let waits = "until GitHub shows a base commit that its head shares history with";
    assert!(refused.contains(waits), "{refused}");
    assert!(
        refused.contains("retry this item once it does"),
        "{refused}"
    );
    let promised = refused.contains("queue a new `review` item") || refused.contains("--fresh");
    assert!(!promised, "{refused}");
}

/// `refused` tells the lead to post nothing and names a new `review` item,
/// not a retry that would read the same frozen base, as the way to review.
fn asks_for_a_new_review_item(refused: &str) {
    assert!(refused.contains("Post nothing"), "{refused}");
    assert!(refused.contains("queue a new `review` item"), "{refused}");
    assert!(!refused.contains("--fresh"), "{refused}");
    assert!(!refused.contains("until GitHub shows"), "{refused}");
}

/// A pull request retargeted to another base branch: a retry, fresh or not,
/// still reads it against the branch the item froze, so none is advised.
#[tokio::test]
async fn a_delivery_to_a_retargeted_pull_request_asks_for_a_new_review_item() {
    let (h, gh, head, item, reviewer) = refused_post().await;
    retried(&h, &item).await;
    let base = git(&origin_of(&h), &["rev-parse", "main"]);
    let mut retargeted = shown_pr(&head, &base);
    retargeted["baseRefName"] = json!("staged");
    gh.headed(200, &retargeted);

    let lead = h.running().await.remove(0);
    let prepared = record(&reviewer, json!({"state": "prepared"}));
    let refused = try_submit(&h, &lead, prepared).await;

    let refused = refused
        .expect_err("the pass read the change against another base branch")
        .to_string();
    assert!(refused.contains("now targets `staged`"), "{refused}");
    assert!(refused.contains("no longer covers"), "{refused}");
    asks_for_a_new_review_item(&refused);
    let kept = kept(&h, &item).await.expect("a refused delivery keeps it");
    assert_eq!(kept["body"], comment(&head));
}

#[tokio::test]
async fn a_delivery_is_refused_once_the_change_starts_elsewhere_than_its_review_read() {
    let (h, _gh, head, item, reviewer) = refused_post().await;
    let key = format!("review_post:{}", item.id);
    let mut widened: Value = kept(&h, &item).await.expect("kept");
    let read_from = widened["fork"]
        .as_str()
        .expect("where the review read from");
    assert_ne!(read_from, head, "the change starts before its head");
    // As if its reviewers had read from the head alone: the base now starts the change earlier.
    widened["fork"] = json!(head);
    let raw = widened.to_string();
    h.ctx.store.lock().await.kv_set(&key, &raw).unwrap();
    retried(&h, &item).await;

    let lead = h.running().await.remove(0);
    let prepared = record(&reviewer, json!({"state": "prepared"}));
    let refused = try_submit(&h, &lead, prepared).await;

    let refused = refused
        .expect_err("the diff is wider than what was read")
        .to_string();
    assert!(refused.contains("commits none of them read"), "{refused}");
    // The base branch is the frozen one and holds a start: a fresh retry reviews from it.
    let fresh = format!("`archon queue retry {} --fresh` reviews", item.id);
    assert!(refused.contains(&fresh), "{refused}");
    assert_eq!(h.kv(&key).await.as_deref(), Some(raw.as_str()), "unchanged");
}

#[tokio::test]
async fn a_retry_delivers_the_kept_pass_after_aether_forgot_its_reviewer() {
    let (h, _gh, head, item, reviewer) = refused_post().await;
    h.backend
        .unreadable_delegated(&reviewer, "the task was pruned");
    h.backend.forget_delegated(&reviewer);

    let told = retried(&h, &item).await;
    assert!(told.contains("\n## Kept review to post\n"), "{told}");
    deliver(&h, &item, &[&reviewer]).await;

    let stages = latest_stages(&h, &item).await;
    assert_eq!(
        reviewed_head(&stages),
        Some(head),
        "credited from the store"
    );
}

#[tokio::test]
async fn a_failed_retry_whose_reviewer_archon_tallied_drops_the_pass() {
    let (h, _gh, head, item, _) = refused_post().await;
    retried(&h, &item).await;
    let lead = h.running().await.remove(0);
    let own = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let failed = json!({"agent": own, "head": head, "findings": ["wrong"]});
    let tally = json!({"fails": [failed], "read": [own]});
    let key = review_tally_key(&lead.id);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &tally.to_string())
        .unwrap();
    h.backend.forget_delegated(&own);

    let failed = StageOutcome::Failed {
        error: "the review found a blocking finding".to_owned(),
        infra: false,
    };
    h.settle_running(|_| failed.clone()).await;
    h.dispatch().await;

    assert!(
        kept(&h, &item).await.is_none(),
        "a reviewer on record outweighs what Aether no longer lists"
    );
}

#[tokio::test]
async fn an_owed_post_leads_the_item_s_own_summary() {
    let (h, _gh, head, item, _) = refused_post().await;

    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!("a passed review succeeds")
    };

    assert!(
        summary.starts_with("Review passed, post refused"),
        "{summary}"
    );
    assert!(
        summary.contains(REASON) && summary.contains(&head),
        "{summary}"
    );
}
