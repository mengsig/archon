use archon_core::error::ArchonError;
use archon_core::model::{Effort, ModelPlan};
use archon_core::protocol::Reply;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{RecordRepair, RunState, StageOutcome, StageRun};
use serde_json::{Value, json};

use super::{call, forwarded_reply, only_running, settle};
use crate::capped_retry::{first_run_escalates, lead_agent, retried, strict_item};
use crate::common::delivery::record as unshipped;
use crate::common::delivery::{change, pass_by, reviewed_by, shipped_by, verdict_on};
use crate::common::{Harness, MODEL, REVIEW_MODEL, choice, git};
use crate::executor::adaptive_item;

const SUMMARY: &str = "Built and reviewed.";

pub(super) async fn precheck(
    h: &Harness,
    lead: &StageRun,
    record: Value,
) -> Result<Reply, ArchonError> {
    let agent = lead
        .aether_agent
        .as_ref()
        .expect("a running lead has an agent");
    let request = call(Some(agent), SUMMARY, record, false);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        forwarded_reply(h, agent, request),
    )
    .await
    .expect("precheck returns without waiting on a daemon lock")
}

fn record(outcome: StageOutcome) -> Value {
    let StageOutcome::Completed {
        structured: Some(record),
        ..
    } = outcome
    else {
        panic!("expected a completion with a record, got {outcome:?}");
    };
    assert!(record.is_object());
    record
}

pub(super) fn refusal(reply: Result<Reply, ArchonError>) -> String {
    match reply {
        Err(ArchonError::Invalid(why)) => why,
        other => panic!("expected a record refusal, got {other:?}"),
    }
}

async fn assert_settlement_refuses(h: &Harness, item: &QueueItem, proposed: Value, why: &str) {
    settle(h, SUMMARY, proposed).await;
    let RunState::Failed { stage_id, error } = h.run(&item.id).await.state else {
        panic!("the run should fail with {why}");
    };
    assert_eq!(stage_id, "build");
    assert_eq!(
        archon_pipeline::record_refusal(&error),
        Some(why),
        "{error}"
    );
}

#[tokio::test]
async fn a_delta_only_review_has_the_settlement_refusal_and_can_be_corrected_in_stage() {
    for correct in [false, true] {
        let h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = only_running(&h, "build").await;
        let earlier = record(shipped_by(&h, &lead, SUMMARY, json!({})).await);
        let reviewer = h
            .backend
            .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
        let built = shipped_by(&h, &lead, SUMMARY, pass_by(std::slice::from_ref(&reviewer))).await;
        let mut delta = verdict_on(&built, "pass");
        delta["base"] = earlier["commit"].clone();
        h.backend.complete_delegated(&reviewer, delta);
        let proposed = record(built);
        let why = refusal(precheck(&h, &lead, proposed.clone()).await);
        assert!(why.contains("read only from"), "{why}");
        assert_eq!(only_running(&h, "build").await.id, lead.id);
        assert_eq!(
            h.ctx.store.lock().await.run_review(&lead.run).unwrap(),
            None
        );

        if correct {
            assert!(why.contains("exactly one reviewer"), "{why}");
            assert!(why.contains("`mcp__aether__delegate`"), "{why}");
            let repeat = refusal(precheck(&h, &lead, proposed.clone()).await);
            assert!(
                repeat.contains("The required work is unchanged"),
                "{repeat}"
            );
            let whole = h
                .backend
                .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
            h.backend.complete_delegated(
                &whole,
                json!({"verdict": "pass", "head": proposed["commit"]}),
            );
            assert!(matches!(
                precheck(&h, &lead, proposed.clone()).await,
                Ok(Reply::Ok)
            ));
            assert_eq!(
                h.ctx.store.lock().await.run_review(&lead.run).unwrap(),
                None
            );
            settle(&h, SUMMARY, proposed).await;
            assert!(matches!(
                h.state(&item.id).await,
                QueueState::Succeeded { .. }
            ));
        } else {
            settle(&h, SUMMARY, proposed).await;
            let owed = crate::review_final_read::owed_final_read(&h, &item.id).await;
            assert!(why.contains(&owed), "the precheck told the same: {why}");
        }
    }
}

#[tokio::test]
async fn a_verdict_with_no_review_runs_the_missing_step_in_the_repair_turn() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let workspace = h.run(&item.id).await.workspace;
    let mut proposed = change(&workspace);
    let omitted = refusal(precheck(&h, &lead, proposed.clone()).await);
    assert!(omitted.contains("no review ran"), "{omitted}");
    proposed["review"] = json!({"verdict": "pass", "reviewers": ["agt_invented"]});
    let why = refusal(precheck(&h, &lead, proposed.clone()).await);
    assert!(why.contains("no review ran"), "{why}");
    assert!(why.contains(proposed["commit"].as_str().unwrap()), "{why}");
    assert!(why.contains("`mcp__aether__delegate`"), "{why}");

    settle(&h, SUMMARY, proposed.clone()).await;
    h.dispatch().await;
    let repair = only_running(&h, "build").await;
    assert_eq!(repair.attempt, lead.attempt + 1);
    let reviewer = h
        .backend
        .delegate(repair.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    h.backend.complete_delegated(
        &reviewer,
        json!({
            "verdict": "pass", "head": proposed["commit"], "findings": []
        }),
    );
    proposed["review"] = pass_by(&[reviewer])["review"].clone();
    assert!(matches!(
        precheck(&h, &repair, proposed.clone()).await,
        Ok(Reply::Ok)
    ));
    settle(&h, SUMMARY, proposed).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
}

/// `verdict` with `field` taken from its first finding.
fn without(mut verdict: Value, field: &str) -> Value {
    let finding = verdict["findings"][0].as_object_mut();
    let removed = finding.expect("a first finding").remove(field);
    assert!(removed.is_some(), "the finding had `{field}`");
    verdict
}

#[tokio::test]
async fn a_reviewer_corrects_a_contradictory_pass_before_completing() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    h.ctx
        .store
        .lock()
        .await
        .record_delegated(&reviewer, parent, &REVIEW_MODEL.parse().unwrap(), None)
        .unwrap();
    let mut proposed = change(&h.run(&item.id).await.workspace);
    let mut verdict = json!({
        "verdict": "pass", "head": proposed["commit"],
        "findings": [{"title": "Check a boundary case in follow-up", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]
    });
    let submit = |verdict| {
        let request = call(Some(&reviewer), "Reviewed.", verdict, false);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            forwarded_reply(&h, &reviewer, request),
        )
    };
    let why = refusal(submit(verdict.clone()).await.unwrap());
    assert!(
        why.contains("pass and lists open blocking findings"),
        "{why}"
    );
    assert!(why.contains("Call `submit_verdict` again"), "{why}");
    let unclassified = without(verdict.clone(), "blocking");
    assert_eq!(refusal(submit(unclassified).await.unwrap()), why);
    // With no evidence and no location the blocker is a follow-up: the pass stands, said so.
    let unproven = without(without(verdict.clone(), "probe"), "citation");
    let accepted = submit(unproven.clone()).await.unwrap();
    assert!(
        matches!(&accepted, Ok(Reply::Guide { text }) if text.contains("reads it as a follow-up")),
        "{accepted:?}"
    );
    let mut inspected = unproven;
    inspected["findings"][0]["evidence"] =
        json!({"path": "src/lib.rs", "line": 42, "quote": "return Ok(())"});
    assert_eq!(refusal(submit(inspected).await.unwrap()), why);
    verdict["findings"][0]["blocking"] = json!(false);
    assert!(matches!(
        submit(verdict.clone()).await.unwrap(),
        Ok(Reply::Ok)
    ));
    h.backend.complete_delegated(&reviewer, verdict);
    proposed["review"] = pass_by(&[reviewer])["review"].clone();
    assert!(matches!(
        precheck(&h, &lead, proposed.clone()).await,
        Ok(Reply::Ok)
    ));
    settle(&h, SUMMARY, proposed).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
}

/// A malformed field is refused by name for the same reviewer to correct; evidence of
/// any kind, with no path, supports a blocking fail, whatever the verdict's letter case.
#[tokio::test]
async fn a_reviewer_corrects_a_malformed_finding_in_the_same_record() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    h.ctx
        .store
        .lock()
        .await
        .record_delegated(&reviewer, parent, &REVIEW_MODEL.parse().unwrap(), None)
        .unwrap();
    let proposed = change(&h.run(&item.id).await.workspace);
    let submit = |evidence: Value| {
        let verdict = json!({"verdict": " Fail ", "head": proposed["commit"], "findings": [
            {"title": "the frontend looks bad", "blocking": true, "evidence": evidence}]});
        let request = call(Some(&reviewer), "Reviewed.", verdict, false);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            forwarded_reply(&h, &reviewer, request),
        )
    };
    let why = refusal(submit(json!(["https://example.test", null])).await.unwrap());
    assert!(why.contains("`findings[0].evidence[1]`"), "{why}");
    assert!(why.contains("no new reviewer is needed"), "{why}");
    let shown = json!(["https://example.test/pr/1", ".archon/evidence/after.png"]);
    assert!(matches!(submit(shown).await.unwrap(), Ok(Reply::Ok)));
}

/// A confirmation the gate cannot read, naming no finding or giving an unknown
/// `status`, is refused while the reviewer can fix it, never dropped unseen.
#[tokio::test]
async fn a_reviewer_corrects_a_confirmation_naming_no_finding_before_completing() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    h.ctx
        .store
        .lock()
        .await
        .record_delegated(&reviewer, parent, &REVIEW_MODEL.parse().unwrap(), None)
        .unwrap();
    let proposed = change(&h.run(&item.id).await.workspace);
    let submit = |resolved: Value| {
        let verdict = json!({"verdict": "pass", "head": proposed["commit"], "findings": [],
            "resolved_findings": resolved});
        let request = call(Some(&reviewer), "Reviewed.", verdict, false);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            forwarded_reply(&h, &reviewer, request),
        )
    };
    let why = refusal(submit(json!(["A:1"])).await.unwrap());
    assert!(
        why.contains("1 `resolved_findings` entry names no finding ID (`\"A:1\"`)"),
        "{why}"
    );
    assert!(why.contains("Call `submit_verdict` again"), "{why}");
    let why = refusal(
        submit(json!([{"id": "agt_prior:1", "status": "maybe"}]))
            .await
            .unwrap(),
    );
    assert!(
        why.contains(
            "agt_prior:1 (`\"maybe\"`) is not `\"resolved\"`, `\"withdrawn\"` or `\"open\"`"
        ),
        "{why}"
    );
    for readable in [
        json!([{"id": "agt_prior:1", "summary": "guarded"}]),
        json!([{"id": "agt_prior:1", "status": "resolved", "note": "not fixed"}]),
        json!([{"id": "agt_prior:1", "status": "open"}]),
        json!([{"id": "agt_prior:1", "status": "withdrawn"}]),
        json!([{"id": "agt_prior:1", "status": " Fixed "}]),
    ] {
        assert!(matches!(submit(readable).await.unwrap(), Ok(Reply::Ok)));
    }
}

/// A reviewer's precheck accepts a blocker resting on nothing and says it reads as a
/// follow-up, never a refusal to restate. Any citation, probe or evidence is accepted as is.
#[tokio::test]
async fn a_reviewer_s_unproven_blocker_is_accepted_as_a_follow_up() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    h.ctx
        .store
        .lock()
        .await
        .record_delegated(&reviewer, parent, &REVIEW_MODEL.parse().unwrap(), None)
        .unwrap();
    let proposed = change(&h.run(&item.id).await.workspace);
    let submit = |finding: Value| {
        let verdict = json!({"verdict": "fail", "head": proposed["commit"], "findings": [finding]});
        let request = call(Some(&reviewer), "Reviewed.", verdict, false);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            forwarded_reply(&h, &reviewer, request),
        )
    };
    let probe = json!({"command": "curl -i /x", "expected": "404", "observed": "400"});
    let citation = "docs/api.md:12: \"an unknown id answers 404\"";
    let bare = json!({"title": "should answer 404", "blocking": true, "failure_scenario": "GET /x answers 400"});
    let Ok(Reply::Guide { text }) = submit(bare).await.unwrap() else {
        panic!("a bare blocker is accepted with a notice");
    };
    assert!(text.contains("reads it as a follow-up"), "{text}");
    for finding in [
        json!({"title": "should answer 404", "blocking": true, "probe": probe}),
        json!({"title": "should answer 404", "blocking": true, "citation": citation}),
        json!({"title": "should answer 404", "blocking": true, "citation": citation,
            "probe": {"command": "curl -i /x", "expected": "404"}}),
        json!({"title": "should answer 404", "blocking": true, "citation": citation, "probe": probe}),
    ] {
        let reply = submit(finding.clone()).await.unwrap();
        assert!(matches!(reply, Ok(Reply::Ok)), "{finding}: {reply:?}");
    }
}

#[tokio::test]
async fn head_moving_after_precheck_is_refused_at_settlement() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let proposed = record(reviewed_by(&h, &lead, SUMMARY, &[reviewer]).await);
    assert!(matches!(
        precheck(&h, &lead, proposed.clone()).await,
        Ok(Reply::Ok)
    ));
    let moved = change(&h.run(&item.id).await.workspace);
    assert_ne!(moved["commit"], proposed["commit"]);
    assert_ne!(moved["tree"], proposed["tree"]);

    settle(&h, SUMMARY, proposed).await;
    let owed = crate::review_final_read::owed_final_read(&h, &item.id).await;
    assert!(owed.contains("ship record"), "{owed}");
}

#[tokio::test]
async fn an_empty_pr_body_gets_the_repair_turn_then_has_the_settlement_refusal() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let mut proposed = record(reviewed_by(&h, &lead, SUMMARY, &[reviewer]).await);
    proposed["pr"]["body"] = " \n ".into();
    let told = refusal(precheck(&h, &lead, proposed.clone()).await);
    assert!(told.contains("`pr.body` is empty"), "{told}");
    assert_eq!(only_running(&h, "build").await.id, lead.id);

    // Finished, reviewed work is not lost to the slip: the stage is entered once more.
    settle(&h, SUMMARY, proposed.clone()).await;
    let repair = only_running(&h, "build").await;
    assert_ne!(repair.id, lead.id, "the repair turn is a new attempt");
    assert_eq!(repair.record_repair, Some(RecordRepair::Spent));
    assert_settlement_refuses(&h, &item, proposed, gate_headline(&told)).await;
}

/// What a malformed record's refusal says before the correction it offers.
fn gate_headline(told: &str) -> &str {
    let (headline, offered) = told
        .split_once(". Correct the record")
        .expect("a correction is offered");
    assert!(offered.contains("correction(s) left at head"), "{told}");
    headline
}

/// A running lead whose reviewer passed the change of the record returned.
async fn reviewed_lead(h: &Harness) -> (QueueItem, StageRun, Value) {
    let item = adaptive_item(h).await;
    let lead = only_running(h, "build").await;
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let proposed = record(reviewed_by(h, &lead, SUMMARY, &[reviewer]).await);
    (item, lead, proposed)
}

#[tokio::test]
async fn handoff_replaces_a_stopped_id_with_the_verified_reviewer_on_resubmission() {
    let h = Harness::new().await;
    let (item, lead, proposed) = reviewed_lead(&h).await;
    let stopped = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    h.backend
        .stop_delegated(&stopped, StageOutcome::Cancelled { reason: None });
    let mut wrong = proposed.clone();
    wrong["review"]["reviewers"] = json!([stopped]);
    let told = refusal(precheck(&h, &lead, wrong).await);
    assert!(told.contains(&proposed["review"].to_string()), "{told}");
    assert!(told.contains("2 correction(s) left"), "{told}");
    assert!(matches!(
        precheck(&h, &lead, proposed.clone()).await,
        Ok(Reply::Ok)
    ));
    settle(&h, SUMMARY, proposed).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
}

#[tokio::test]
async fn a_stopped_reviewer_cannot_make_a_worker_pass_count() {
    let h = Harness::new().await;
    crate::common::delivery::add_origin(&h);
    let plan = ModelPlan(
        [
            ("build".into(), vec![choice(MODEL, Effort::Medium)]),
            ("build.workers".into(), vec![choice(MODEL, Effort::Medium)]),
        ]
        .into(),
    );
    let item = h
        .enqueue_in("adaptive", "build with a worker", plan)
        .await
        .unwrap();
    h.dispatch().await;
    let lead = only_running(&h, "build").await;
    assert!(
        !h.backend.requests()[0]
            .delegation_policy
            .as_ref()
            .unwrap()
            .workers
            .is_empty()
    );
    let parent = lead.aether_agent.as_ref().unwrap();
    let stopped = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend
        .stop_delegated(&stopped, StageOutcome::Cancelled { reason: None });
    let worker = h.backend.delegate_as(parent, MODEL, "worker");
    let proposed = record(reviewed_by(&h, &lead, SUMMARY, &[worker]).await);
    let told = refusal(precheck(&h, &lead, proposed.clone()).await);
    assert!(told.contains("role `worker`"), "{told}");
    let mut unknown = proposed.clone();
    unknown["review"]["reviewers"] = json!(["agt_unknown"]);
    let told = refusal(precheck(&h, &lead, unknown).await);
    assert!(told.contains("only 0 completed reviewer(s)"), "{told}");
    settle(&h, SUMMARY, proposed).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("a worker verdict cannot deliver the change");
    };
    assert!(error.contains("role `worker`"), "{error}");
}

#[tokio::test]
async fn a_worker_cannot_anchor_a_reviewers_delta() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = only_running(&h, "build").await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let worker = h.backend.delegate_as(lead, MODEL, "worker");
    let prior = record(reviewed_by(&h, &stage, SUMMARY, &[worker]).await);
    let reviewer = h.backend.delegate(lead, REVIEW_MODEL);
    let latest = shipped_by(
        &h,
        &stage,
        SUMMARY,
        pass_by(std::slice::from_ref(&reviewer)),
    )
    .await;
    let mut verdict = verdict_on(&latest, "pass");
    verdict["base"] = prior["commit"].clone();
    assert_ne!(verdict["base"], verdict["head"]);
    h.backend.complete_delegated(&reviewer, verdict);
    let proposed = record(latest);
    let told = refusal(precheck(&h, &stage, proposed.clone()).await);
    assert!(told.contains("read only from"), "{told}");
    settle(&h, SUMMARY, proposed).await;
    let error = crate::review_final_read::owed_final_read(&h, &item.id).await;
    assert!(error.contains("read only from"), "{error}");
}

#[tokio::test]
async fn handoff_repairs_a_blocked_review_record() {
    repaired_handoff("BLOCKED: the review record was refused", true).await;
}

#[tokio::test]
async fn a_stopped_handoff_cannot_bypass_the_repairs_pruned_fail() {
    let mut h = Harness::new().await;
    let (item, lead, proposed) = reviewed_lead(&h).await;
    stop_handoff(&h, "BLOCKED: the review record was refused").await;
    h.dispatch().await;
    let repair = only_running(&h, "build").await;
    assert_eq!(repair.record_repair, Some(RecordRepair::Spent));
    assert_ne!(repair.aether_agent, lead.aether_agent);
    let first = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert!(first.stopped_review_handoff().is_some());
    let findings = json!([{"title": "missed an invalid input", "blocking": true,
        "citation": "the request", "failure_scenario": "an empty record crashes",
        "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let event = crate::review_rounds::fail(&h, &repair, &proposed["commit"], None, findings);
    crate::review_rounds::handle(&h, &event).await;
    let failed = event.agent.unwrap();
    let tally = crate::review_rounds::read_tally(&h, &repair).await;
    assert_eq!(tally["fails"][0]["agent"], failed.as_str());
    h.backend.forget_delegated(&failed);
    h.restart();
    archon_daemon::executor::recover(&h.ctx).await.unwrap();
    h.dispatch().await;

    let told = refusal(precheck(&h, &repair, proposed.clone()).await);
    assert!(told.contains(&format!("{failed}:1")), "{told}");
    settle(&h, SUMMARY, proposed).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the old handoff cannot clear the repair's own fail");
    };
    assert!(error.contains(&format!("{failed}:1")), "{error}");
}

#[tokio::test]
async fn handoff_repairs_a_stop_that_reports_completed_work() {
    repaired_handoff(
        "BLOCKED: The work is complete but I could not submit the review record",
        false,
    )
    .await;
}

async fn repaired_handoff(error: &str, prechecked: bool) {
    let h = Harness::new().await;
    let (item, lead, proposed) = reviewed_lead(&h).await;
    if prechecked {
        let mut wrong = proposed.clone();
        wrong["review"]["reviewers"] = json!([]);
        assert!(refusal(precheck(&h, &lead, wrong).await).contains("review.reviewers"));
    }
    stop_handoff(&h, error).await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    let repair = only_running(&h, "build").await;
    assert_eq!(repair.attempt, lead.attempt + 1);
    assert_eq!(repair.record_repair, Some(RecordRepair::Spent));
    assert!(matches!(
        precheck(&h, &repair, proposed.clone()).await,
        Ok(Reply::Ok)
    ));
    settle(&h, SUMMARY, proposed).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
}

#[tokio::test]
async fn handoff_keeps_a_real_blocker_visible_even_with_a_passing_review() {
    for error in [
        "BLOCKED: The work is complete and the review record was accepted, but I need credentials to run the checks",
        "BLOCKED: the review record was refused\n\nBLOCKED: I need credentials to run the checks",
        "BLOCKED: the review record was refused\nVERDICT: FAIL",
    ] {
        let h = Harness::new().await;
        let (item, _, _) = reviewed_lead(&h).await;
        assert_handoff_stops(&h, &item, error).await;
    }
}

#[tokio::test]
async fn handoff_cannot_use_a_failed_review() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let built = shipped_by(&h, &lead, SUMMARY, pass_by(std::slice::from_ref(&reviewer))).await;
    let mut fail = verdict_on(&built, "fail");
    fail["findings"] = json!([{"title": "the change drops valid input", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    h.backend.complete_delegated(&reviewer, fail);
    assert_handoff_stops(&h, &item, "BLOCKED: the review record was refused").await;
}

#[tokio::test]
async fn handoff_cannot_use_a_dirty_worktree() {
    let h = Harness::new().await;
    let (item, _, proposed) = reviewed_lead(&h).await;
    let workspace = h.run(&item.id).await.workspace;
    std::fs::write(workspace.join("change.txt"), "uncommitted work").unwrap();
    let head = git(&workspace, &["rev-parse", "HEAD"]);
    assert_eq!(Some(head.as_str()), proposed["commit"].as_str());
    assert_handoff_stops(&h, &item, "BLOCKED: the review record was refused").await;
}

#[tokio::test]
async fn handoff_checks_untracked_product_files_but_allows_evidence() {
    for restart in [false, true] {
        for source_file in [false, true] {
            untracked_handoff(restart, source_file).await;
        }
    }
}

#[tokio::test]
async fn a_reopened_handoff_rechecks_the_reviewed_worktree() {
    let mut h = Harness::new().await;
    let (item, _, proposed) = reviewed_lead(&h).await;
    stop_handoff(&h, "BLOCKED: the review record was refused").await;
    h.dispatch().await;
    let repair = only_running(&h, "build").await;
    assert_eq!(repair.record_repair, Some(RecordRepair::Spent));
    reopen(&mut h, true).await;
    let workspace = h.run(&item.id).await.workspace;
    std::fs::write(workspace.join("missing.rs"), "untracked").unwrap();
    let told = refusal(precheck(&h, &repair, proposed.clone()).await);
    assert!(told.contains("clean reviewed commit"), "{told}");
    settle(&h, SUMMARY, proposed).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the reopened repair cannot ship with untracked source");
    };
    assert!(error.contains("clean reviewed commit"), "{error}");
}

async fn untracked_handoff(restart: bool, source_file: bool) {
    let mut h = Harness::new().await;
    let (item, lead, proposed) = reviewed_lead(&h).await;
    let workspace = h.run(&item.id).await.workspace;
    let path = if source_file {
        "missing.rs"
    } else {
        ".archon/evidence/read.txt"
    };
    let path = workspace.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "untracked").unwrap();
    assert!(
        git(
            &workspace,
            &["status", "--porcelain", "--untracked-files=no"]
        )
        .is_empty()
    );
    assert!(
        git(
            &workspace,
            &["status", "--porcelain", "--untracked-files=all"]
        )
        .contains("?? ")
    );
    reopen(&mut h, restart).await;

    let error = "BLOCKED: the review record was refused";
    if source_file {
        assert_handoff_stops(&h, &item, error).await;
        assert!(
            h.ctx
                .store
                .lock()
                .await
                .stage_run(&lead.id)
                .unwrap()
                .stopped_review_handoff()
                .is_none()
        );
    } else {
        stop_handoff(&h, error).await;
        h.dispatch().await;
        let repair = only_running(&h, "build").await;
        assert_eq!(repair.record_repair, Some(RecordRepair::Spent));
        settle(&h, SUMMARY, proposed).await;
        assert!(matches!(
            h.state(&item.id).await,
            QueueState::Succeeded { .. }
        ));
    }
}

#[tokio::test]
async fn an_explicit_fail_takes_precedence_over_a_record_refusal_handoff() {
    for restart in [false, true] {
        for in_summary in [false, true] {
            explicit_fail_handoff(restart, in_summary).await;
        }
    }
}

async fn explicit_fail_handoff(restart: bool, in_summary: bool) {
    let mut h = Harness::new().await;
    let (item, lead, mut proposed) = reviewed_lead(&h).await;
    let summary = if in_summary {
        "BLOCKED: the review record was refused\nVERDICT: FAIL"
    } else {
        proposed["verdict"] = json!("fail");
        "BLOCKED: the review record was refused"
    };
    reopen(&mut h, restart).await;
    settle(&h, summary, proposed).await;
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
    assert!(h.running().await.is_empty(), "there is no repair turn");
    let saved = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(saved.verdict, Some(archon_core::run::Verdict::Fail));
    assert!(saved.stopped_review_handoff().is_none());
}

async fn reopen(h: &mut Harness, restart: bool) {
    if restart {
        h.restart();
        archon_daemon::executor::recover(&h.ctx).await.unwrap();
        assert_eq!(h.running().await.len(), 1);
    }
}

#[tokio::test]
async fn handoff_requires_a_pass_on_the_current_head() {
    let h = Harness::new().await;
    let (item, _, proposed) = reviewed_lead(&h).await;
    let changed = change(&h.run(&item.id).await.workspace);
    assert_ne!(changed["commit"], proposed["commit"]);
    assert_handoff_stops(&h, &item, "BLOCKED: the review record was refused").await;
}

#[tokio::test]
async fn handoff_cannot_repeat_the_repair_turn() {
    let h = Harness::new().await;
    let (item, lead, _) = reviewed_lead(&h).await;
    let error = "BLOCKED: the review record was refused";
    stop_handoff(&h, error).await;
    h.dispatch().await;
    let repair = only_running(&h, "build").await;
    assert_eq!(repair.attempt, lead.attempt + 1);
    assert_handoff_stops(&h, &item, error).await;
}

async fn assert_handoff_stops(h: &Harness, item: &QueueItem, error: &str) {
    stop_handoff(h, error).await;
    h.dispatch().await;
    let QueueState::Failed {
        error: recorded, ..
    } = h.state(&item.id).await
    else {
        panic!("the reported stop must fail the item");
    };
    assert_eq!(recorded, format!("stage build: {error}"));
    assert!(h.running().await.is_empty());
}

async fn stop_handoff(h: &Harness, error: &str) {
    assert!(StageOutcome::ends_run(error));
    let outcome = StageOutcome::Failed {
        error: error.into(),
        infra: false,
    };
    let stopped = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        h.settle_running(|_| outcome.clone()),
    )
    .await
    .expect("handoff settles within the test bound");
    assert_eq!(stopped.len(), 1);
}

/// `proposed` with its pull request title left out.
fn untitled(proposed: &Value) -> Value {
    let mut broken = proposed.clone();
    let title = broken["pr"].as_object_mut().unwrap().remove("title");
    assert!(title.is_some(), "the record had a title");
    broken
}

#[tokio::test]
async fn a_corrected_record_is_accepted_on_the_reviewed_head() {
    let h = Harness::new().await;
    let (item, lead, proposed) = reviewed_lead(&h).await;
    let mut unnamed = proposed.clone();
    unnamed["review"]["reviewers"] = json!([]);
    let told = refusal(precheck(&h, &lead, unnamed).await);
    assert!(
        told.contains("`review.reviewers` names no reviewer agent. Expected: `\"review\""),
        "{told}"
    );
    assert!(told.contains("2 correction(s) left"), "{told}");
    let told = refusal(precheck(&h, &lead, untitled(&proposed)).await);
    assert!(told.contains("`pr.title` must be one line"), "{told}");
    assert!(told.contains("1 correction(s) left"), "{told}");

    assert!(matches!(
        precheck(&h, &lead, proposed.clone()).await,
        Ok(Reply::Ok)
    ));
    settle(&h, SUMMARY, proposed).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
}

/// The cap ends the corrections, never the finished work: the lead completes
/// with its record, which the gate reads; a refused one gets the repair turn.
#[tokio::test]
async fn the_correction_cap_leaves_the_record_to_the_gate_and_its_repair_turn() {
    for corrected in [true, false] {
        let h = Harness::new().await;
        let (item, lead, proposed) = reviewed_lead(&h).await;
        for left in ["2 correction(s) left", "1 correction(s) left"] {
            let told = refusal(precheck(&h, &lead, untitled(&proposed)).await);
            assert!(told.contains(left), "{told}");
        }
        let told = refusal(precheck(&h, &lead, untitled(&proposed)).await);
        assert!(told.contains("do not call `fail_task`"), "{told}");
        // A further submission is not read, however good.
        let late = refusal(precheck(&h, &lead, proposed.clone()).await);
        assert!(late.contains("cap reached: 3 malformed records"), "{late}");
        assert!(told.starts_with(&late), "{told}");

        if corrected {
            settle(&h, SUMMARY, proposed).await;
            let state = h.state(&item.id).await;
            assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
            continue;
        }
        settle(&h, SUMMARY, untitled(&proposed)).await;
        let repair = only_running(&h, "build").await;
        assert_ne!(repair.id, lead.id, "the repair turn is a new attempt");
        assert_eq!(repair.record_repair, Some(RecordRepair::Spent));
    }
}

#[tokio::test]
async fn too_few_named_reviewers_are_corrected_within_the_cap() {
    for correct in [true, false] {
        let h = Harness::new().await;
        let item = strict_item(&h).await;
        let lead = only_running(&h, "build").await;
        let parent = lead.aether_agent.as_ref().unwrap();
        let reviewers: Vec<_> = (0..3)
            .map(|_| h.backend.delegate(parent, REVIEW_MODEL))
            .collect();
        let proposed = record(reviewed_by(&h, &lead, SUMMARY, &reviewers).await);
        let mut short = proposed.clone();
        short["review"] = pass_by(&reviewers[..1])["review"].clone();
        for left in ["2 correction(s) left", "1 correction(s) left"] {
            let told = refusal(precheck(&h, &lead, short.clone()).await);
            assert!(told.contains("review level needs 3"), "{told}");
            assert!(told.contains(left), "{told}");
        }
        if correct {
            assert!(matches!(
                precheck(&h, &lead, proposed.clone()).await,
                Ok(Reply::Ok)
            ));
            settle(&h, SUMMARY, proposed).await;
            assert!(matches!(
                h.state(&item.id).await,
                QueueState::Succeeded { .. }
            ));
        } else {
            let told = refusal(precheck(&h, &lead, short).await);
            assert!(told.contains("cap reached"), "{told}");
        }
    }
}

/// None, too many and one named twice are each a rewrite's to answer while the
/// lead has reviewers enough to name, so they share the cap.
#[tokio::test]
async fn every_faulty_reviewer_list_counts_toward_the_cap() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let reviewers: Vec<_> = (0..3)
        .map(|_| h.backend.delegate(parent, REVIEW_MODEL))
        .collect();
    let proposed = record(reviewed_by(&h, &lead, SUMMARY, &reviewers).await);
    let one = reviewers[0].as_str();
    let lists = [
        (vec![], "2 correction(s) left"),
        (vec![one; 13], "1 correction(s) left"),
        (vec![one; 3], "cap reached"),
    ];
    for (named, told_then) in lists {
        let mut faulty = proposed.clone();
        faulty["review"]["reviewers"] = json!(named);
        let told = refusal(precheck(&h, &lead, faulty).await);
        assert!(told.contains(told_then), "{told}");
    }
}

/// With fewer reviewers than the level needs, no list can be written right: the
/// lead owes a review, not a rewrite, whether it names them short or mistyped.
#[tokio::test]
async fn a_list_the_lead_cannot_fill_is_never_counted() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let one = h.backend.delegate(parent, REVIEW_MODEL);
    let proposed = record(reviewed_by(&h, &lead, SUMMARY, std::slice::from_ref(&one)).await);
    // Workers that completed are no reviewers to name.
    for _ in 0..2 {
        let worker = h.backend.delegate_as(parent, REVIEW_MODEL, "worker");
        h.backend.complete_delegated(&worker, json!({}));
    }
    let lists = [
        (vec![one.as_str()], "review level needs 3"),
        (vec!["agt_nobody"], "only 1 completed reviewer(s)"),
        (vec![], "names no reviewer"),
    ];
    for (named, why) in lists {
        let mut short = proposed.clone();
        short["review"]["reviewers"] = json!(named);
        let told = refusal(precheck(&h, &lead, short).await);
        assert!(told.contains(why), "{told}");
        assert!(!told.contains("correction"), "{told}");
    }
}

/// Where review is required no reason makes a skip acceptable, given or not.
#[tokio::test]
async fn a_required_review_skipped_is_never_counted() {
    let h = Harness::new().await;
    let (_, lead, mut proposed) = reviewed_lead(&h).await;
    for review in [
        json!({"verdict": "skipped"}),
        json!({"verdict": "skipped", "reason": "a typo"}),
    ] {
        proposed["review"] = review;
        for _ in 0..3 {
            let told = refusal(precheck(&h, &lead, proposed.clone()).await);
            assert!(told.contains("`review.verdict` is \"skipped\""), "{told}");
            assert!(!told.contains("correction"), "{told}");
        }
    }
}

/// The completed reviewers stand in for an unknown id, so their fail is what
/// refuses: no rewrite answers that, however often it is sent.
#[tokio::test]
async fn an_unknown_id_whose_stand_ins_fail_is_never_counted() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    let built = shipped_by(&h, &lead, SUMMARY, pass_by(std::slice::from_ref(&reviewer))).await;
    h.backend
        .complete_delegated(&reviewer, verdict_on(&built, "fail"));
    let mut unknown = record(built);
    unknown["review"]["reviewers"] = json!(["agt_nobody"]);
    for _ in 0..4 {
        let told = refusal(precheck(&h, &lead, unknown.clone()).await);
        assert!(told.contains(&format!("{reviewer} failed")), "{told}");
        assert!(!told.contains("correction"), "{told}");
    }
}

#[tokio::test]
async fn an_unknown_id_whose_stand_in_cannot_be_read_is_never_counted() {
    let h = Harness::new().await;
    let (_, lead, mut proposed) = reviewed_lead(&h).await;
    proposed["review"]["reviewers"] = json!(["agt_nobody"]);
    for _ in 0..4 {
        h.backend
            .fail_next_outcome(ArchonError::Forbidden("no such task".into()));
        let told = refusal(precheck(&h, &lead, proposed.clone()).await);
        assert!(told.contains("Aether could not show"), "{told}");
        assert!(!told.contains("correction"), "{told}");
    }
}

#[tokio::test]
async fn an_unlistable_lead_is_refused_after_one_lookup() {
    let h = Harness::new().await;
    let (_, lead, proposed) = reviewed_lead(&h).await;
    h.backend
        .fail_next_descendants(ArchonError::Forbidden("no such agent".into()));
    let before = h.backend.descendant_checks().len();
    let told = refusal(precheck(&h, &lead, proposed).await);
    assert!(told.contains("Aether could not list the agents"), "{told}");
    assert!(told.contains("Expected:"), "{told}");
    assert!(!told.contains("correction"), "{told}");
    assert_eq!(h.backend.descendant_checks().len(), before + 1);
}

/// With an earlier run's reads carried, one named delta reviewer is enough: its
/// refusal on the merits is never counted, while an oversized list still is.
#[tokio::test]
async fn carried_reads_leave_one_named_reviewer_enough() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let first = first_run_escalates(&h, &item).await;
    let lead = retried(&h, &item, false).await;
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let again = h.backend.delegate(&lead_agent(&lead), REVIEW_MODEL);
    let verdict = json!({"verdict": "pass", "head": first.head, "findings": []});
    h.backend.complete_delegated(&again, verdict);
    let mut unchanged = unshipped(&workspace);
    unchanged["review"] = pass_by(std::slice::from_ref(&again))["review"].clone();
    let failed = first.reviewers[0].to_string();
    for _ in 0..3 {
        let told = refusal(precheck(&h, &lead, unchanged.clone()).await);
        assert!(told.contains(&format!("{failed} failed")), "{told}");
        assert!(!told.contains("correction"), "{told}");
    }
    unchanged["review"]["reviewers"] = json!(vec![again.as_str(); 13]);
    let told = refusal(precheck(&h, &lead, unchanged).await);
    assert!(told.contains("2 correction(s) left"), "{told}");
}

#[tokio::test]
async fn a_head_left_and_returned_to_keeps_its_spent_cap() {
    let h = Harness::new().await;
    let (_, lead, proposed) = reviewed_lead(&h).await;
    for _ in 0..3 {
        refusal(precheck(&h, &lead, untitled(&proposed)).await);
    }
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let moved = change(&workspace);
    refusal(precheck(&h, &lead, untitled(&moved)).await);
    let head = proposed["commit"].as_str().unwrap();
    git(&workspace, &["reset", "--quiet", "--hard", head]);
    let why = refusal(precheck(&h, &lead, proposed).await);
    assert!(why.contains("cap reached"), "{why}");
}

#[tokio::test]
async fn a_new_head_gets_its_own_corrections_and_still_owes_its_review() {
    let h = Harness::new().await;
    let (_, lead, proposed) = reviewed_lead(&h).await;
    for _ in 0..3 {
        refusal(precheck(&h, &lead, untitled(&proposed)).await);
    }
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let mut moved = change(&workspace);
    moved["review"] = proposed["review"].clone();
    let why = refusal(precheck(&h, &lead, moved.clone()).await);
    assert!(
        why.starts_with("the review this pipeline declares is not on record"),
        "{why}"
    );
    assert!(!why.contains("correction"), "not a malformed record: {why}");
    let told = refusal(precheck(&h, &lead, untitled(&moved)).await);
    assert!(told.contains("2 correction(s) left"), "{told}");
}

#[tokio::test]
async fn a_correction_never_turns_a_failed_review_into_a_pass() {
    let h = Harness::new().await;
    let (item, lead, proposed) = reviewed_lead(&h).await;
    let mut failed = proposed.clone();
    failed["review"]["verdict"] = "fail".into();
    let why = refusal(precheck(&h, &lead, failed).await);
    assert!(why.contains("the reviewer's verdict is `fail`"), "{why}");
    let why = refusal(precheck(&h, &lead, proposed.clone()).await);
    assert!(why.contains("never changes the verdict"), "{why}");

    settle(&h, SUMMARY, proposed).await;
    let RunState::Failed { error, .. } = h.run(&item.id).await.state else {
        panic!("a rewritten verdict fails the run");
    };
    assert!(error.contains("never changes the verdict"), "{error}");
}

#[tokio::test]
async fn a_correction_never_drops_a_failed_review_by_claiming_no_change() {
    for failed_first in [false, true] {
        let h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = only_running(&h, "build").await;
        if failed_first {
            let failed = json!({"review": {"verdict": "fail", "reviewers": []}});
            refusal(precheck(&h, &lead, failed).await);
        }
        let unchanged = json!({"no_change": {"reason": "already done"}});
        let answered = precheck(&h, &lead, unchanged.clone()).await;
        if failed_first {
            let why = refusal(answered);
            assert!(why.contains("claims nothing"), "{why}");
        } else {
            assert!(matches!(answered, Ok(Reply::Ok)), "{answered:?}");
        }
        settle(&h, SUMMARY, unchanged).await;
        match h.run(&item.id).await.state {
            RunState::Failed { error, .. } if failed_first => {
                assert!(error.contains("never changes the verdict"), "{error}");
            }
            state => assert!(!failed_first, "the fail stands: {state:?}"),
        }
    }
}

#[tokio::test]
async fn a_wrong_tree_beside_a_held_review_is_a_counted_correction() {
    let h = Harness::new().await;
    let (item, lead, proposed) = reviewed_lead(&h).await;
    let workspace = h.run(&item.id).await.workspace;
    let mut wrong = proposed.clone();
    wrong["tree"] = git(&workspace, &["rev-parse", "HEAD~1^{tree}"]).into();
    let told = refusal(precheck(&h, &lead, wrong).await);
    assert!(told.contains("the ship record names tree"), "{told}");
    let right = proposed["tree"].as_str().expect("a recorded tree");
    assert!(told.contains(right), "{told}");
    assert!(told.contains("2 correction(s) left"), "{told}");

    assert!(matches!(
        precheck(&h, &lead, proposed.clone()).await,
        Ok(Reply::Ok)
    ));
    settle(&h, SUMMARY, proposed).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
}

#[tokio::test]
async fn a_wrong_tree_beside_an_anchored_delta_review_is_counted_too() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let agent = lead.aether_agent.clone().expect("a running lead");
    let first = h.backend.delegate(&agent, REVIEW_MODEL);
    let earlier = record(shipped_by(&h, &lead, SUMMARY, json!({})).await);
    let delta = h.backend.delegate(&agent, REVIEW_MODEL);
    let named = pass_by(std::slice::from_ref(&delta));
    let built = shipped_by(&h, &lead, SUMMARY, named).await;
    let mut on_fix = verdict_on(&built, "pass");
    on_fix["base"] = earlier["commit"].clone();
    h.backend.complete_delegated(&delta, on_fix);
    let whole = json!({"verdict": "pass", "head": earlier["commit"], "findings": []});
    h.backend.complete_delegated(&first, whole);

    let proposed = record(built);
    let mut wrong = proposed.clone();
    wrong["tree"] = earlier["tree"].clone();
    let told = refusal(precheck(&h, &lead, wrong).await);
    assert!(told.contains("the ship record names tree"), "{told}");
    assert!(told.contains("2 correction(s) left"), "{told}");
    assert!(matches!(precheck(&h, &lead, proposed).await, Ok(Reply::Ok)));
}

#[tokio::test]
async fn a_wrong_tree_never_hides_why_the_review_is_refused() {
    let h = Harness::new().await;
    let (item, lead, proposed) = reviewed_lead(&h).await;
    let workspace = h.run(&item.id).await.workspace;
    let mut moved = change(&workspace);
    moved["review"] = proposed["review"].clone();
    let alone = refusal(precheck(&h, &lead, moved.clone()).await);
    moved["tree"] = proposed["tree"].clone();
    let told = refusal(precheck(&h, &lead, moved).await);
    let (_, reason) = alone
        .split_once("`review.reviewers`: ")
        .expect("a review refusal");
    let reason = &reason[..reason.find(" (agt_").expect("who passed what")];
    assert!(told.contains(reason), "{told}");
    assert!(told.contains("names another tree"), "{told}");
    assert!(
        !told.contains("record the commit the reviewers passed"),
        "{told}"
    );
    assert!(!told.contains("correction"), "{told}");
}

/// The carried fail of the same head would refuse these reads; the run's own whole
/// reviews judge it afresh, whatever tree the record names.
#[tokio::test]
async fn a_wrong_tree_beside_fresh_reviews_over_a_carried_fail_is_counted() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let first = first_run_escalates(&h, &item).await;
    let lead = retried(&h, &item, false).await;
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let mut proposed = unshipped(&workspace);
    assert_eq!(proposed["commit"], first.head, "the head the fail read");
    let fresh: Vec<_> = (0..3)
        .map(|_| h.backend.delegate(&lead_agent(&lead), REVIEW_MODEL))
        .collect();
    for reviewer in &fresh {
        let verdict = json!({"verdict": "pass", "head": first.head, "findings": []});
        h.backend.complete_delegated(reviewer, verdict);
    }
    proposed["review"] = pass_by(&fresh)["review"].clone();
    let mut wrong = proposed.clone();
    wrong["tree"] = git(&workspace, &["rev-parse", "HEAD~1^{tree}"]).into();
    let told = refusal(precheck(&h, &lead, wrong).await);
    assert!(told.contains("the ship record names tree"), "{told}");
    assert!(told.contains("2 correction(s) left"), "{told}");
    assert!(matches!(precheck(&h, &lead, proposed).await, Ok(Reply::Ok)));
}

/// The cold lead after an early end claims no review for the head the earlier
/// lead's reviewers passed: the precheck names that review to record, rather
/// than asking for a new one.
#[tokio::test]
async fn a_cold_lead_claiming_no_review_is_told_the_carried_reviewers() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let (cold, reviewers, head) = crate::early_end::cold_after_two_early_ends(&h).await;
    let workspace = h.ctx.store.lock().await.run(&cold.run).unwrap().workspace;
    let unreviewed = unshipped(&workspace);
    assert_eq!(unreviewed["commit"], head, "the head is unchanged");

    let why = refusal(precheck(&h, &cold, unreviewed).await);
    assert!(why.contains("Set `structured.review` to"), "{why}");
    for reviewer in &reviewers {
        assert!(why.contains(reviewer.as_str()), "{reviewer}: {why}");
    }
}

/// The cold lead names a reviewer no earlier lead delegated beside the carried
/// ones: its pass rests on no review Archon holds, so it is refused and told
/// the carried review to name instead.
#[tokio::test]
async fn a_cold_lead_naming_an_uncarried_reviewer_is_told_the_carried_review() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let (cold, reviewers, _) = crate::early_end::cold_after_two_early_ends(&h).await;
    let workspace = h.ctx.store.lock().await.run(&cold.run).unwrap().workspace;
    let stray = "agt_00000000000000000000000009";
    let mut named = unshipped(&workspace);
    named["review"] = json!({"verdict": "pass", "reviewers": [reviewers[0].as_str(), stray]});

    let why = refusal(precheck(&h, &cold, named).await);
    assert!(why.contains("Set `structured.review` to"), "{why}");
    let offered = why.split("Set `structured.review` to").nth(1).unwrap();
    assert!(!offered.contains(stray), "{why}");
    for reviewer in &reviewers {
        assert!(offered.contains(reviewer.as_str()), "{reviewer}: {why}");
    }
}

/// The cold lead names no reviewer, or one carried reviewer twice, for a pass
/// only the carried review holds: each is refused and told the carried review.
#[tokio::test]
async fn a_cold_lead_naming_no_carried_reviewer_or_one_twice_is_told_the_carried_review() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let (cold, reviewers, _) = crate::early_end::cold_after_two_early_ends(&h).await;
    let workspace = h.ctx.store.lock().await.run(&cold.run).unwrap().workspace;
    let first = reviewers[0].as_str();
    let wrong_lists = [json!([]), json!([first, first, first])];
    for listed in wrong_lists {
        let mut named = unshipped(&workspace);
        named["review"] = json!({"verdict": "pass", "reviewers": listed});
        let why = refusal(precheck(&h, &cold, named).await);
        let offered = why.split("Set `structured.review` to").nth(1);
        let offered = offered.unwrap_or_else(|| panic!("{listed}: {why}"));
        for reviewer in &reviewers {
            assert!(offered.contains(reviewer.as_str()), "{reviewer}: {why}");
        }
    }
}
