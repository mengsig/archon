//! What guards a kept review post: the comment names the head it reviewed
//! and is kept verbatim within GitHub's limit, a malformed report is refused,
//! only the stage holding the review reports a post, never a reviewer it
//! delegated, while another item's own `publication` and that of a pipeline
//! declaring no review are left alone, a retry is credited only with the kept pass's
//! own reviewers, a stack keeps reading the pass while a retry delivers it and
//! ships nothing once that retry lost it, whatever a later run without a
//! review of its own ended as or still keeps, a retry that reviews again and fails drops
//! it, an unreadable head or a late
//! report keeps it, an unreadable final report raises a blocker, and
//! `get_stage` shows it.

use crate::common;
use crate::executor::adaptive_item;
use crate::review_only::{
    enqueue, enqueue_request, fork_pull_request, own_commit, retry_with, review_item,
    settle_stacked, shown_pr, stacked_on,
};
use crate::review_post::{
    REASON, comment, kept, latest_stages, push_after_review, record, refused_post, reviewed_by_one,
    settle, submit, try_submit,
};

use archon_core::autonomy::ReviewLevel;
use archon_core::id::PipelineRunId;
use archon_core::notify::NotificationKind;
use archon_core::protocol::{Reply, Request, StageQuery};
use archon_core::pull_request::OntoTarget;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{RunState, StageOutcome, StageRun};
use common::delivery::{FakeGh, origin_of, pushed, reviewed_by};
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
        (
            json!({"state": "refused", "body": comment(&head), "reason": {"why": "no"}}),
            "`publication.reason` is not text",
        ),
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

    fail_lead(&h, "the engine stopped before the post").await;
    let refused = h.cli(fresh_retry(&review)).await;
    let refused = refused.expect_err("the kept pass still stands for the stack");
    assert!(
        refused.to_string().contains(&stacked.id.to_string()),
        "{refused}"
    );
    assert!(kept(&h, &review).await.is_some(), "kept for the stack");
}

/// A retry of `review`, beside the item stacked on it that is still building,
/// reviews `head` again and fails: the pass under the stack is lost. The retry's lead.
async fn lose_the_pass(h: &Harness, review: &QueueItem, head: &str) -> StageRun {
    let building = h.running().await.remove(0);
    h.cli(retry_with(review, None))
        .await
        .expect("a retry that only posts");
    h.dispatch().await;
    let running = h.running().await;
    let lead = running.iter().find(|stage| stage.run != building.run);
    let lead = lead.expect("the retry's lead").clone();
    let agent = lead.aether_agent.clone().expect("a running lead");
    let own = h.backend.delegate(&agent, REVIEW_MODEL);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let base = git(&workspace, &["merge-base", "HEAD", "origin/main"]);
    let finding = json!({"file": "patch.txt", "line": 1, "summary": "wrong", "blocking": true});
    let verdict = json!({"verdict": "fail", "head": head, "base": base, "findings": [finding]});
    h.backend.complete_delegated(&own, verdict);
    let failed = StageOutcome::Failed {
        error: "the review found a blocking finding".to_owned(),
        infra: false,
    };
    archon_daemon::executor::stage_settled(&h.ctx, &agent, failed)
        .await
        .expect("the retry settles");
    h.dispatch().await;
    assert!(
        kept(h, review).await.is_none(),
        "the adverse review dropped the pass under the stack"
    );
    lead
}

/// The stacked item finished building: it failed on the pass `review` lost, and shipped nothing.
async fn refused_on_the_lost_pass(
    h: &Harness,
    gh: &FakeGh,
    stacked: &QueueItem,
    review: &QueueItem,
) {
    let state = h.state(&stacked.id).await;
    let QueueState::Failed { error, .. } = state else {
        panic!("a stack on a lost pass is refused: {state:?}")
    };
    assert!(error.contains("no longer holds that pass"), "{error}");
    assert!(error.contains(&review.id.to_string()), "{error}");
    let opened = gh.calls().iter().any(|call| call.starts_with("pr create"));
    assert!(!opened, "nothing ships on a lost pass");
}

/// A later run of `review` ends succeeded with no stage on record, as one does
/// once the stage holding its review was skipped: no pass of its own is verified.
async fn succeed_with_no_review(h: &Harness, review: &QueueItem, earlier: &StageRun) {
    let now = archon_core::now();
    let mut store = h.ctx.store.lock().await;
    let mut run = store.run(&earlier.run).unwrap();
    assert!(run.state.is_terminal(), "the earlier run is over");
    for next in [QueueState::Queued, QueueState::Dispatching] {
        store.transition_item(&review.id, next, now).unwrap();
    }
    run.id = PipelineRunId::new();
    run.state = RunState::Running {
        stage_id: earlier.stage_id.clone(),
        attempt: 1,
    };
    (run.started_at, run.finished_at) = (now, None);
    store.insert_run(&run).unwrap();
    let running = QueueState::Running {
        run: run.id.clone(),
    };
    store.transition_item(&review.id, running, now).unwrap();
    let summary = "the remaining check passed".to_owned();
    let done = RunState::Succeeded {
        summary: summary.clone(),
    };
    run.finish(done, now).unwrap();
    let succeeded = QueueState::Succeeded {
        run: run.id.clone(),
        summary,
    };
    store.finish_run(&run, succeeded, now).unwrap();
    assert!(store.stage_runs(&run.id).unwrap().is_empty(), "no review");
}

#[tokio::test]
async fn a_stack_ships_nothing_once_a_retry_lost_the_pass_it_stands_on() {
    let (h, gh, head, review, _) = refused_post().await;
    let stacked = stacked_on(&h, &review, &head).await;
    lose_the_pass(&h, &review, &head).await;

    settle_stacked(&h, &stacked, own_commit).await;

    refused_on_the_lost_pass(&h, &gh, &stacked, &review).await;
}

#[tokio::test]
async fn a_recorded_fork_cannot_push_after_its_pass_is_withdrawn_during_delivery() {
    let (h, gh, head, review, _) = refused_post().await;
    let stacked = stacked_on(&h, &review, &head).await;
    let branch = h.run(&stacked.id).await.branch;
    let store = h.ctx.store.lock().await;
    let fork = store
        .branch_stack_fork(&stacked.id, &branch)
        .unwrap()
        .unwrap();
    let carried = fork
        .review
        .expect("the branch records the review it carries");
    assert_eq!(carried.item, review.id);
    assert_eq!(carried.pr.head_sha, head);
    drop(store);

    gh.hold("--json url,baseRefName,baseRefOid");
    let withdraw = async {
        gh.held().await;
        let key = format!(
            "{}{}",
            archon_queue::store::keys::REVIEW_POST_PREFIX,
            review.id
        );
        let mut store = h.ctx.store.lock().await;
        assert!(
            store.kv_get(&key).unwrap().is_some(),
            "the claimed pass still stands"
        );
        store.kv_delete(&key).unwrap();
        gh.release();
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(settle_stacked(&h, &stacked, own_commit), withdraw)
    })
    .await
    .expect("delivery and pass withdrawal can acquire the store");

    refused_on_the_lost_pass(&h, &gh, &stacked, &review).await;
    assert_eq!(pushed(&origin_of(&h), &branch), None, "no branch pushed");
}

#[tokio::test]
async fn a_stack_ships_nothing_once_the_review_succeeded_with_no_pass_of_its_own() {
    let (h, gh, head, review, _) = refused_post().await;
    let stacked = stacked_on(&h, &review, &head).await;
    let lead = lose_the_pass(&h, &review, &head).await;
    succeed_with_no_review(&h, &review, &lead).await;

    settle_stacked(&h, &stacked, own_commit).await;

    refused_on_the_lost_pass(&h, &gh, &stacked, &review).await;
    // The retry that refusal names is taken: no pass stands for the stack to lose.
    h.cli(retry_with(&review, None))
        .await
        .expect("a review that holds no pass is reviewed again");
    let state = h.state(&review.id).await;
    assert!(matches!(state, QueueState::Queued), "{state:?}");
}

#[tokio::test]
async fn a_stack_ships_nothing_on_a_kept_pass_once_the_review_succeeded_without_it() {
    let (h, gh, head, review, _) = refused_post().await;
    let stacked = stacked_on(&h, &review, &head).await;
    let passed = latest_stages(&h, &review).await.remove(0);
    succeed_with_no_review(&h, &review, &passed).await;
    let older = kept(&h, &review)
        .await
        .expect("the older pass is still kept");
    assert_eq!(older["run"], passed.run.to_string(), "another run's pass");

    settle_stacked(&h, &stacked, own_commit).await;

    refused_on_the_lost_pass(&h, &gh, &stacked, &review).await;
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

/// A review whose lead holds the review, then a gated check stage that holds
/// none: only the lead's stage reports the post.
const GATED_REVIEW: &str = r#"[pipeline]
name = "gated-review"
description = "a lead reviews a pull request, then a gated check reads it"
version = 1
workspace = "worktree"
requires_repo = true

[pipeline.review]
level = "standard"
stage = "implement"

[[stage]]
id = "implement"
kind = "work"
prompt = "implement.md"
allow_delegation = true
timeout_minutes = 30

[[stage]]
id = "check"
kind = "review"
prompt = "review.md"
gate = "all_pass"
timeout_minutes = 30
"#;

#[tokio::test]
async fn a_verdict_stage_that_holds_no_review_reports_no_post() {
    let (h, _gh, head) = fork_pull_request().await;
    h.add_pipeline("gated-review", GATED_REVIEW);
    let mut asked = enqueue_request("review #200", "gated-review", ReviewLevel::Standard);
    asked.onto = Some(OntoTarget::Pr(200));
    let item = enqueue(&h, asked).await.expect("a review of #200");
    h.dispatch().await;
    let (_, reviewer) = reviewed_by_one(&h, &item, &head).await;
    settle(
        &h,
        json!({"review": {"verdict": "pass", "reviewers": [reviewer.as_str()]}}),
    )
    .await;

    let check = h.running().await.remove(0);
    assert_eq!(check.stage_id, "check", "{check:?}");
    let post = json!({"state": "prepared", "body": comment(&head)});
    let verdict = json!({"verdict": "pass", "head": head, "findings": [], "publication": post});
    let refused = try_submit(&h, &check, verdict).await;

    let refused = refused.expect_err("the check holds no review").to_string();
    assert!(refused.contains("only the stage that holds"), "{refused}");
    assert!(kept(&h, &item).await.is_none(), "nothing kept");
}

#[tokio::test]
async fn a_delegated_reviewer_reports_no_post_for_its_lead() {
    let (h, _gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    let lead = h.running().await.remove(0);
    let parent = lead.aether_agent.clone().expect("a running lead");
    let reviewer = h.backend.delegate(&parent, REVIEW_MODEL);
    h.ctx
        .store
        .lock()
        .await
        .record_delegated(&reviewer, &parent, &REVIEW_MODEL.parse().unwrap(), None)
        .unwrap();

    let as_reviewer = StageRun {
        aether_agent: Some(reviewer),
        ..lead
    };
    let post = json!({"state": "prepared", "body": comment(&head)});
    let verdict = json!({"verdict": "pass", "head": head, "findings": [], "publication": post});
    let refused = try_submit(&h, &as_reviewer, verdict).await;

    let refused = refused.expect_err("a reviewer holds no review").to_string();
    assert!(refused.contains("only the stage that holds"), "{refused}");
    assert!(kept(&h, &item).await.is_none(), "nothing kept");
}

/// A pull request read by a pipeline that declares no review and delivers
/// nothing: its stages' records are its own, a `publication` among them too.
const UNREVIEWED: &str = r#"[pipeline]
name = "read-only"
description = "a lead reads a pull request, then a gated check reads its notes"
version = 1
workspace = "worktree"
requires_repo = true

[[stage]]
id = "implement"
kind = "work"
prompt = "implement.md"
timeout_minutes = 30

[[stage]]
id = "check"
kind = "review"
prompt = "review.md"
gate = "all_pass"
timeout_minutes = 30
"#;

#[tokio::test]
async fn a_pipeline_that_declares_no_review_keeps_its_own_publication() {
    let (h, _gh, head) = fork_pull_request().await;
    h.add_pipeline("read-only", UNREVIEWED);
    // Its gated stage fixes the level: the pipeline declares no review a lead holds.
    let mut asked = enqueue_request("read #200", "read-only", ReviewLevel::Standard);
    asked.onto = Some(OntoTarget::Pr(200));
    let item = enqueue(&h, asked).await.expect("a read of #200");
    assert!(item.onto.as_deref().is_some_and(|onto| onto.review_only));
    h.dispatch().await;
    let told = &h.backend.requests()[0].instructions;
    assert!(!told.contains("\n## Posting the review\n"), "{told}");
    settle(&h, json!({"publication": "notes/pr-200.md"})).await;

    let check = h.running().await.remove(0);
    assert_eq!(check.stage_id, "check", "{check:?}");
    let own = json!({"channel": "notes", "state": "draft"});
    let verdict = json!({"verdict": "pass", "head": head, "findings": [], "publication": own});
    let accepted = try_submit(&h, &check, verdict.clone()).await;

    accepted.expect("a `publication` of its own is no review post");
    settle(&h, verdict).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert!(kept(&h, &item).await.is_none(), "nothing kept");
    let blockers = h.notices(NotificationKind::Blocker).await;
    assert!(blockers.is_empty(), "no post is owed: {blockers:?}");
}

#[tokio::test]
async fn another_item_s_own_publication_is_left_alone() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let built = reviewed_by(&h, &lead, "built", std::slice::from_ref(&reviewer)).await;
    let StageOutcome::Completed {
        structured: Some(mut structured),
        ..
    } = built
    else {
        panic!("a completed change")
    };

    structured["publication"] = json!("release notes for the blog");
    let accepted = try_submit(&h, &lead, structured).await;

    accepted.expect("a `publication` of its own is no review post");
    assert!(kept(&h, &item).await.is_none(), "nothing kept");
}

#[tokio::test]
async fn a_late_report_from_a_settled_lead_keeps_the_pass() {
    let (h, gh, _head, item, reviewer) = refused_post().await;
    let settled = latest_stages(&h, &item).await.remove(0);
    push_after_review(&h, &gh);

    let late = record(&reviewer, json!({"state": "prepared"}));
    let refused = try_submit(&h, &settled, late).await;

    refused.expect_err("its run has settled");
    let key = format!("review_post:{}", item.id);
    assert!(
        h.kv(&key).await.is_some(),
        "only a stage that still holds its run drops the pass"
    );
}

#[tokio::test]
async fn a_final_report_archon_cannot_read_raises_a_blocker() {
    let (h, _gh, head) = fork_pull_request().await;
    let item = review_item(&h, &head, ReviewLevel::Standard).await;
    let (_, reviewer) = reviewed_by_one(&h, &item, &head).await;

    let bodiless = json!({"state": "refused", "reason": REASON});
    settle(&h, record(&reviewer, bodiless)).await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert!(kept(&h, &item).await.is_none(), "no comment to keep");
    let blockers = h.notices(NotificationKind::Blocker).await;
    let [told] = blockers.as_slice() else {
        panic!("one blocker, never a routine success: {blockers:?}")
    };
    assert!(
        told.contains("Review passed, post refused or unconfirmed") && told.contains(&head),
        "{told}"
    );
    assert!(told.contains("could not be read"), "{told}");
}
