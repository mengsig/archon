//! How a retry delivers a kept review post: credited from the store whatever
//! Aether still remembers and in whatever order its lead names the reviewers,
//! told of no review to run, and dropped once a reviewer the retry tallied
//! failed it. An owed post leads the item's own summary.

use crate::common;
use crate::review_only::{fork_pull_request, retry_with, review_item};
use crate::review_post::{
    REASON, comment, kept, latest_stages, refused_post, reviewed_head, settle, submit,
};

use archon_core::aether_ids::AetherAgentId;
use archon_core::autonomy::ReviewLevel;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, review_tally_key};
use common::{Harness, REVIEW_MODEL, git};
use serde_json::{Value, json};

/// `publication` beside a pass naming `reviewers` in this order.
fn named(reviewers: &[&AetherAgentId], publication: Value) -> Value {
    let reviewers: Vec<&str> = reviewers.iter().map(|r| r.as_str()).collect();
    json!({"review": {"verdict": "pass", "reviewers": reviewers}, "publication": publication})
}

/// Retry `item`, dispatched; the new lead's instructions.
async fn retried(h: &Harness, item: &QueueItem) -> String {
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
    assert!(first.contains("Delegate all 3 yourself"), "{first}");

    let told = retried(&h, &item).await;

    assert!(told.contains("\n## Kept review to post\n"), "{told}");
    assert!(!told.contains("\n## Review on record\n"), "{told}");
    assert!(!told.contains("Delegate all 3"), "{told}");
    assert!(
        reviewers.iter().all(|r| told.contains(r.as_str())),
        "{told}"
    );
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
