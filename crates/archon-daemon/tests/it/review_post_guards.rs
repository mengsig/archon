//! What guards a kept review post: the comment names the head it reviewed
//! and is kept verbatim within GitHub's limit, a malformed report is refused,
//! only the stage holding the review reports a post, a retry is credited only
//! with the kept pass's own reviewers, a stack keeps reading the pass while a
//! retry delivers it, a retry that reviews again and fails drops it, an
//! unreadable head keeps it, and `get_stage` shows it.

use crate::common;
use crate::review_only::{
    fork_pull_request, own_commit, retry_with, review_item, settle_stacked, shown_pr, stacked_on,
};
use crate::review_post::{
    REASON, comment, kept, record, refused_post, reviewed_by_one, submit, try_submit,
};

use archon_core::autonomy::ReviewLevel;
use archon_core::protocol::{Reply, Request, StageQuery};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::StageOutcome;
use common::delivery::origin_of;
use common::{Harness, REVIEW_MODEL, git};
use serde_json::{Value, json};

fn fresh_retry(item: &QueueItem) -> Request {
    let mut fresh = retry_with(item, None);
    let Request::RetryItem { fresh: asked, .. } = &mut fresh else {
        unreachable!("a retry request")
    };
    *asked = true;
    fresh
}

/// The running lead fails with `error`, as a lead that found a blocking finding does.
async fn fail_lead(h: &Harness, error: &str) {
    let failed = StageOutcome::Failed {
        error: error.to_owned(),
        infra: false,
    };
    h.settle_running(|_| failed.clone()).await;
    h.dispatch().await;
}

#[tokio::test]
async fn a_comment_that_does_not_name_its_head_is_refused_and_nothing_is_kept() {
    let (h, _gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    let (lead, reviewer) = reviewed_by_one(&h, &item, &head).await;

    let unnamed = json!({"state": "prepared", "body": "PASS: no blocking findings."});
    let told = try_submit(&h, &lead, record(&reviewer, unnamed)).await;

    let told = told
        .expect_err("a comment that could pass any head")
        .to_string();
    assert!(
        told.contains("does not name the head") && told.contains(&head),
        "{told}"
    );
    assert!(kept(&h, &item).await.is_none(), "nothing kept to post");
}

#[tokio::test]
async fn a_malformed_or_bodiless_report_is_refused_before_the_post() {
    let (h, _gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    let (lead, reviewer) = reviewed_by_one(&h, &item, &head).await;

    for (report, says) in [
        (
            json!({"state": "prepared"}),
            "`publication.body` is missing",
        ),
        (
            json!({"state": "maybe", "body": comment(&head)}),
            "not one Archon knows",
        ),
        (json!({"state": "prepared", "body": 7}), "is not text"),
        (json!("prepared"), "`publication` is"),
    ] {
        let told = try_submit(&h, &lead, record(&reviewer, report.clone())).await;
        let told = told.expect_err("unsaved, so not posted").to_string();
        assert!(told.contains(says), "{report}: {told}");
        assert!(kept(&h, &item).await.is_none(), "{report}: nothing kept");
    }
}

#[tokio::test]
async fn a_comment_is_kept_verbatim_and_one_github_would_refuse_is_not() {
    let (h, _gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    let (lead, reviewer) = reviewed_by_one(&h, &item, &head).await;

    let oversized = format!("PASS at {head}\n{}", "x".repeat(65_536));
    let report = json!({"state": "prepared", "body": oversized});
    let told = try_submit(&h, &lead, record(&reviewer, report)).await;
    let told = told.expect_err("GitHub refuses it").to_string();
    assert!(told.contains("65536") && told.contains("shorten"), "{told}");
    assert!(kept(&h, &item).await.is_none(), "nothing kept");

    let spaced = format!("\n  PASS at {head}\n\n```\n  indented\n```\n  ");
    let report = json!({"state": "prepared", "body": spaced});
    submit(&h, &lead, record(&reviewer, report)).await;
    let kept = kept(&h, &item).await.expect("kept");
    assert_eq!(kept["body"].as_str(), Some(spaced.as_str()), "verbatim");
}

#[tokio::test]
async fn a_stage_that_holds_no_review_reports_no_post() {
    let (h, _gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::None).await;
    let told = &h.backend.requests()[0].instructions;
    assert!(!told.contains("\n## Posting the review\n"), "{told}");

    let lead = h.running().await.remove(0);
    let report = json!({"publication": {"state": "prepared", "body": comment(&head)}});
    let refused = try_submit(&h, &lead, report).await;

    refused.expect_err("no review to post");
    assert!(kept(&h, &item).await.is_none(), "nothing kept");
}

#[tokio::test]
async fn a_retry_is_credited_only_with_the_kept_pass_s_own_reviewers() {
    let (h, _gh, head, item, reviewer) = refused_post().await;
    let key = format!("review_post:{}", item.id);
    let mut tampered: Value = kept(&h, &item).await.expect("kept");
    tampered["reviewers"] = json!(["agt_01NEVERVERIFIED0000000000"]);
    let raw = tampered.to_string();
    h.ctx.store.lock().await.kv_set(&key, &raw).unwrap();

    h.cli(retry_with(&item, None)).await.expect("retried");
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    let prepared = record(&reviewer, json!({"state": "prepared"}));
    let told = try_submit(&h, &lead, prepared).await;

    told.expect_err("the kept record names no reviewer Archon verified");
    assert_eq!(h.kv(&key).await.as_deref(), Some(raw.as_str()), "unchanged");
    assert!(
        kept(&h, &item)
            .await
            .is_some_and(|kept| kept["head"] == head.as_str())
    );
}

#[tokio::test]
async fn a_stack_keeps_reading_the_pass_while_a_retry_delivers_it() {
    let (h, _gh, head, review, _) = refused_post().await;
    let fork = kept(&h, &review).await.expect("kept")["fork"].clone();
    assert!(
        fork.is_string(),
        "the kept pass knows where the change starts"
    );
    let stacked = stacked_on(&h, &review, &head).await;

    let refused = h.cli(fresh_retry(&review)).await;
    let refused = refused.expect_err("a fresh retry drops the pass the stack stands on");
    assert!(
        refused.to_string().contains(&stacked.id.to_string()),
        "{refused}"
    );
    h.cli(retry_with(&review, None))
        .await
        .expect("a retry that only posts keeps the pass");
    let state = h.state(&review.id).await;
    assert!(matches!(state, QueueState::Queued), "{state:?}");

    settle_stacked(&h, &stacked, own_commit).await;
    let state = h.state(&stacked.id).await;
    assert!(
        matches!(state, QueueState::Succeeded { .. }),
        "the stack still stands on the kept pass: {state:?}"
    );
    assert_eq!(kept(&h, &review).await.expect("still owed")["fork"], fork);
}

#[tokio::test]
async fn a_retry_that_reviews_again_with_an_adverse_verdict_drops_the_pass() {
    let (h, _gh, head, item, _) = refused_post().await;
    h.cli(retry_with(&item, None)).await.expect("retried");
    h.dispatch().await;

    let lead = h.running().await.remove(0);
    let own = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let runs = h.ctx.store.lock().await.runs_for_item(&item.id).unwrap();
    let retry = runs
        .iter()
        .max_by_key(|run| run.started_at)
        .expect("the retry");
    let base = git(&retry.workspace, &["merge-base", "HEAD", "origin/main"]);
    let finding = json!({"file": "patch.txt", "line": 1, "summary": "wrong", "blocking": true});
    let verdict = json!({"verdict": "fail", "head": head, "base": base, "findings": [finding]});
    h.backend.complete_delegated(&own, verdict);
    fail_lead(&h, "the review found a blocking finding").await;

    assert!(
        kept(&h, &item).await.is_none(),
        "a review of its own that failed outweighs the earlier pass"
    );
}

#[tokio::test]
async fn a_retry_that_only_delivers_and_fails_keeps_the_pass() {
    let (h, _gh, head, item, _) = refused_post().await;
    h.cli(retry_with(&item, None)).await.expect("retried");
    h.dispatch().await;

    fail_lead(&h, "the engine stopped before the post").await;

    let state = h.state(&item.id).await;
    assert!(!matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let kept = kept(&h, &item)
        .await
        .expect("no review contradicts the pass");
    assert_eq!(kept["body"], comment(&head));
}

#[tokio::test]
async fn a_github_answer_without_a_head_keeps_the_pass() {
    let (h, gh, head, item, _) = refused_post().await;
    let base = git(&origin_of(&h), &["rev-parse", "main"]);
    let mut headless = shown_pr(&head, &base);
    headless["headRefOid"] = Value::Null;
    gh.headed(200, &headless);
    gh.forget_head();

    let refused = h.cli(retry_with(&item, None)).await;

    let refused = refused.expect_err("the head cannot be read").to_string();
    assert!(refused.contains("gave no head commit"), "{refused}");
    assert!(
        kept(&h, &item).await.is_some(),
        "never taken for a moved head"
    );
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

#[tokio::test]
async fn get_stage_shows_the_kept_post_beside_its_review_stage() {
    let (h, _gh, head, item, _) = refused_post().await;
    let stage = kept(&h, &item).await.expect("kept")["stage"].clone();
    let query = StageQuery {
        item: item.id.clone(),
        run: None,
        stage: stage.as_str().map(str::to_owned),
        attempt: None,
        slot: None,
        offset: 0,
        limit: None,
    };

    let Ok(Reply::StageDetail(detail)) = h.cli(Request::GetStage(query)).await else {
        panic!("the review stage is shown")
    };

    let shown = detail.stages.iter().filter_map(|s| s.output.as_ref());
    let text: String = shown.map(|page| page.text.as_str()).collect();
    assert!(
        text.contains("kept review post") && text.contains(REASON),
        "{text}"
    );
    assert!(text.contains(&comment(&head)), "{text}");
}
