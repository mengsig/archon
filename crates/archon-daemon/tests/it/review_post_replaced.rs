//! A kept review post across a lead replaced within one run. The run that
//! kept the pass reviews again under its new lead, which is told so; a run
//! that only delivers still delivers under a new lead, unless a lead it
//! replaced had a reviewer of its own, whose verdict then judges the run.

use crate::common;
use crate::review_only::{fork_pull_request, review_item};
use crate::review_post::{
    comment, kept, latest_stages, record, refused_post, reviewed_by_one, reviewed_head, settle,
    submit, try_submit,
};
use crate::review_post_delivery::{named, retried};

use archon_core::autonomy::ReviewLevel;
use archon_core::ports::SpawnRequest;
use archon_core::queue::QueueState;
use archon_core::run::{StageOutcome, StageRun};
use common::{Harness, REVIEW_MODEL, git};
use serde_json::json;

/// The running lead's engine dies twice: a wake revives it once, then a fresh
/// agent replaces it in the same run. That agent's stage and what it was sent.
async fn replace_lead(h: &Harness) -> (StageRun, SpawnRequest) {
    let replaced = h.running().await.remove(0);
    let agent = replaced.aether_agent.clone().expect("a running lead");
    let died = StageOutcome::Failed {
        error: "engine died".to_owned(),
        infra: true,
    };
    for _ in 0..2 {
        h.backend.fail_agent(&agent);
        h.settle_running(|_| died.clone()).await;
        h.dispatch().await;
    }
    let cold = h.running().await.remove(0);
    assert_eq!(cold.run, replaced.run, "a replacement joins the same run");
    assert_ne!(cold.aether_agent, Some(agent), "it is a fresh agent");
    let sent = h.backend.requests().pop().expect("the replacement's spawn");
    (cold, sent)
}

#[tokio::test]
async fn a_lead_replaced_in_the_run_that_kept_the_pass_is_told_to_review_again() {
    let (h, _gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    let (lead, reviewer) = reviewed_by_one(&h, &item, &head).await;
    let prepared = json!({"state": "prepared", "body": comment(&head)});
    submit(&h, &lead, record(&reviewer, prepared.clone())).await;
    assert!(kept(&h, &item).await.is_some(), "kept before the post");

    let (cold, sent) = replace_lead(&h).await;

    // Its own run's pass is never credited to it, so it is not told to deliver one.
    let told = &sent.instructions;
    assert!(told.contains("\n## Posting the review\n"), "{told}");
    assert!(!told.contains("\n## Kept review to post\n"), "{told}");
    assert!(told.contains("\n## Pull request under review\n"), "{told}");
    assert!(
        !sent.objective.starts_with("# Post the kept review"),
        "{}",
        sent.objective
    );
    let unreviewed = try_submit(&h, &cold, record(&reviewer, prepared.clone())).await;
    unreviewed.expect_err("the replaced lead's reviewer is not this lead's");

    let (again, own) = reviewed_by_one(&h, &item, &head).await;
    assert_eq!(again.id, cold.id, "the replacement reviews");
    submit(&h, &again, record(&own, prepared)).await;
    let kept = kept(&h, &item).await.expect("its own pass is kept");
    assert_eq!(kept["reviewers"], json!([own.as_str()]));
}

#[tokio::test]
async fn a_lead_replaced_in_a_delivering_run_still_delivers_the_kept_pass() {
    let (h, _gh, head, item, reviewer) = refused_post().await;
    retried(&h, &item).await;

    let (cold, sent) = replace_lead(&h).await;

    let told = &sent.instructions;
    assert!(told.contains("\n## Kept review to post\n"), "{told}");
    assert!(
        sent.objective.starts_with("# Post the kept review"),
        "{}",
        sent.objective
    );
    let delivered = [&reviewer];
    submit(&h, &cold, named(&delivered, json!({"state": "prepared"}))).await;
    let url = "https://github.com/o/r/pull/200#issuecomment-1";
    settle(
        &h,
        named(&delivered, json!({"state": "posted", "url": url})),
    )
    .await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let stages = latest_stages(&h, &item).await;
    assert_eq!(reviewed_head(&stages), Some(head), "the kept pass stands");
}

#[tokio::test]
async fn a_replacement_never_delivers_past_a_replaced_lead_s_failing_reviewer() {
    let (h, _gh, head, item, reviewer) = refused_post().await;
    retried(&h, &item).await;
    let first = h.running().await.remove(0);
    let agent = first.aether_agent.as_ref().expect("a running lead");
    let own = h.backend.delegate(agent, REVIEW_MODEL);
    let workspace = h.ctx.store.lock().await.run(&first.run).unwrap().workspace;
    let base = git(&workspace, &["merge-base", "HEAD", "origin/main"]);
    let finding = json!({"file": "patch.txt", "line": 1, "summary": "wrong", "blocking": true});
    let verdict = json!({"verdict": "fail", "head": head, "base": base, "findings": [finding]});
    h.backend.complete_delegated(&own, verdict);

    let (cold, _) = replace_lead(&h).await;
    let prepared = record(&reviewer, json!({"state": "prepared"}));
    let refused = try_submit(&h, &cold, prepared).await;

    refused.expect_err("this run's own adverse review outweighs the kept pass");
    let failed = StageOutcome::Failed {
        error: "the review found a blocking finding".to_owned(),
        infra: false,
    };
    h.settle_running(|_| failed.clone()).await;
    h.dispatch().await;
    assert!(
        kept(&h, &item).await.is_none(),
        "a run that reviewed again and failed keeps no pass"
    );
}
