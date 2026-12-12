use archon_core::error::ArchonError;
use archon_core::protocol::Reply;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{RecordRepair, RunState, StageOutcome, StageRun};
use serde_json::{Value, json};

use super::{call, forwarded_reply, only_running, settle};
use crate::capped_retry::{
    first_run_escalates, lead_agent, retried, strict_item, structured_strict_item,
};
use crate::common::delivery::record as unshipped;
use crate::common::delivery::{change, pass_by, reviewed_by, shipped_by, verdict_on};
use crate::common::{Harness, REVIEW_MODEL, git};
use crate::executor::adaptive_item;

const SUMMARY: &str = "Built and reviewed.";

async fn precheck(h: &Harness, lead: &StageRun, record: Value) -> Result<Reply, ArchonError> {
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

fn refusal(reply: Result<Reply, ArchonError>) -> String {
    match reply {
        Err(ArchonError::Invalid(why)) => why,
        other => panic!("expected a record refusal, got {other:?}"),
    }
}

async fn settlement_refusal(h: &Harness, item: &QueueItem, proposed: Value) -> String {
    settle(h, SUMMARY, proposed).await;
    let RunState::Failed { stage_id, error } = h.run(&item.id).await.state else {
        panic!("settlement must refuse the malformed record");
    };
    assert_eq!(stage_id, "build");
    archon_pipeline::record_refusal(&error)
        .unwrap_or_else(|| panic!("expected a record refusal, got {error}"))
        .to_owned()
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
                json!({"verdict": "pass", "head": proposed["commit"], "findings":[]}),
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
    proposed["review"] = pass_by(std::slice::from_ref(&reviewer))["review"].clone();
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
async fn a_reviewer_corrects_a_contradictory_pass_before_completing() {
    let h = Harness::new().await;
    crate::common::delivery::FakeGh::install(&h);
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
        "findings": [crate::common::delivery::blocker("retry loses pending write")]
    });
    let submit = |verdict| {
        let request = call(
            Some(&reviewer),
            "Only non-blocking findings remain.\nVERDICT: PASS",
            verdict,
            false,
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            forwarded_reply(&h, &reviewer, request),
        )
    };
    for metadata in [
        json!(["legacy"]),
        json!({"status": "failed", "findings": null}),
    ] {
        assert!(refusal(submit(metadata).await.unwrap()).contains("Restate"));
    }
    let why = refusal(submit(verdict.clone()).await.unwrap());
    assert!(why.contains("lists a blocking finding"), "{why}");
    assert!(why.contains("Call `submit_verdict` again"), "{why}");
    verdict["findings"][0]
        .as_object_mut()
        .unwrap()
        .remove("blocking");
    assert!(matches!(
        submit(verdict.clone()).await.unwrap(),
        Ok(Reply::Ok)
    ));
    verdict["findings"][0]["blocking"] = json!(false);
    assert!(matches!(
        submit(verdict.clone()).await.unwrap(),
        Ok(Reply::Ok)
    ));
    h.backend.complete_delegated(&reviewer, verdict);
    proposed["review"] = pass_by(std::slice::from_ref(&reviewer))["review"].clone();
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
async fn a_missing_reviewer_record_is_repaired_without_moving_the_reviewed_head() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let workspace = h.run(&item.id).await.workspace;
    let mut proposed = change(&workspace);
    let parent = lead.aether_agent.as_ref().unwrap();
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    h.ctx
        .store
        .lock()
        .await
        .record_delegated(&reviewer, parent, &REVIEW_MODEL.parse().unwrap(), None)
        .unwrap();
    let submit = |text, restating| {
        forwarded_reply(
            &h,
            &reviewer,
            call(Some(&reviewer), text, json!({"status":"failed"}), restating),
        )
    };
    for _ in 0..2 {
        assert!(refusal(submit("VERDICT: PASS\nVERDICT FAIL", false).await).contains("Restate"));
    }
    assert!(refusal(submit("VERDICT: PASS", true).await).contains("Restate"));
    let valid = json!({"head":proposed["commit"], "findings":[], "verdict":"pass"});
    let corrected = forwarded_reply(
        &h,
        &reviewer,
        call(Some(&reviewer), "VERDICT: PASS", valid.clone(), true),
    )
    .await;
    assert!(matches!(corrected, Ok(Reply::Ok)), "{corrected:?}");
    proposed["review"] = pass_by(std::slice::from_ref(&reviewer))["review"].clone();
    h.backend.complete_delegated(&reviewer, valid);
    assert!(matches!(precheck(&h, &lead, proposed).await, Ok(Reply::Ok)));
}

#[tokio::test]
async fn a_reviewer_issued_the_previous_contract_keeps_its_structured_verdict() {
    let h = Harness::new().await;
    let (_, lead, proposed) = reviewed_lead(&h).await;
    let key = format!("spawn_request:{}", lead.id);
    let mut spawn: Value = serde_json::from_str(&h.kv(&key).await.unwrap()).unwrap();
    assert!(
        spawn
            .as_object_mut()
            .unwrap()
            .remove("explicit_reviews")
            .is_some()
    );
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &spawn.to_string())
        .unwrap();
    let id = archon_core::aether_ids::AetherAgentId::parse(
        proposed["review"]["reviewers"][0].as_str().unwrap(),
    )
    .unwrap();
    h.backend.complete_delegated_with(
        &id,
        StageOutcome::Completed {
            summary: "Reviewed.".into(),
            structured: Some(json!({"verdict":"pass","head":proposed["commit"]})),
        },
    );
    assert!(matches!(precheck(&h, &lead, proposed).await, Ok(Reply::Ok)));
}

#[tokio::test]
async fn a_fresh_pass_on_the_requested_head_completes_the_original_round() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let original = h.backend.delegate(parent, REVIEW_MODEL);
    let parallel = h.backend.delegate(parent, REVIEW_MODEL);
    let built = shipped_by(&h, &lead, SUMMARY, pass_by(std::slice::from_ref(&original))).await;
    // Its first recordless end is asked again; the second asks for a replacement.
    for _ask in 0..2 {
        h.backend
            .complete_delegated_with(&original, crate::common::completed("Done."));
        archon_daemon::executor::reviewer_settled(&h.ctx, parent, &original)
            .await
            .unwrap();
    }
    assert_eq!(h.backend.reopens().len(), 1, "asked once");
    h.backend
        .complete_delegated(&parallel, verdict_on(&built, "pass"));
    let mut proposed = record(built.clone());
    proposed["review"] = pass_by(std::slice::from_ref(&parallel))["review"].clone();
    let reason = refusal(precheck(&h, &lead, proposed).await);
    assert!(reason.contains("fresh reviewer"), "{reason}");
    let fresh = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend
        .complete_delegated(&fresh, verdict_on(&built, "pass"));
    let mut proposed = record(built);
    proposed["review"] = pass_by(std::slice::from_ref(&fresh))["review"].clone();
    assert!(matches!(precheck(&h, &lead, proposed).await, Ok(Reply::Ok)));
    assert!(
        crate::review_rounds::read_tally(&h, &lead).await["fails"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
}

#[tokio::test]
async fn an_unreadable_clarification_gets_replaced_on_the_same_head() {
    for (answered, missing_result) in [(false, false), (true, false), (false, true)] {
        let h = Harness::new().await;
        adaptive_item(&h).await;
        let lead = only_running(&h, "build").await;
        let parent = lead.aether_agent.as_ref().unwrap();
        let original = h.backend.delegate(parent, REVIEW_MODEL);
        let built = shipped_by(&h, &lead, SUMMARY, pass_by(std::slice::from_ref(&original))).await;
        let meta = verdict_on(&built, "pass");
        let range = json!({"head":meta["head"]});
        h.backend.settle_delegated_task(&original, range.clone());
        archon_daemon::executor::reviewer_settled(&h.ctx, parent, &original)
            .await
            .unwrap();
        assert!(
            h.backend
                .notes()
                .iter()
                .any(|(to, text)| to == &original && text.contains("Restate your decision"))
        );
        let summary = if answered {
            "I still cannot decide."
        } else {
            "reviewed"
        };
        h.backend.complete_delegated_with(
            &original,
            StageOutcome::Completed {
                summary: summary.into(),
                structured: Some(range),
            },
        );
        if missing_result {
            h.backend
                .unreadable_delegated(&original, "review result unavailable after disconnection");
        }
        archon_daemon::executor::reviewer_settled(&h.ctx, parent, &original)
            .await
            .unwrap();
        assert!(h.backend.notes().iter().any(
            |(to, text)| to == parent && text.contains("one fresh reviewer for the same diff")
        ));
        let fresh = h.backend.delegate(parent, REVIEW_MODEL);
        h.backend.complete_delegated(&fresh, meta);
        let mut proposed = record(built);
        proposed["review"] = pass_by(&[fresh])["review"].clone();
        let result = precheck(&h, &lead, proposed).await;
        assert!(matches!(result, Ok(Reply::Ok)), "{result:?}");
    }
}

#[tokio::test]
async fn a_corrected_review_replaces_prior_format_slips_at_settlement() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    let built = shipped_by(&h, &lead, SUMMARY, pass_by(std::slice::from_ref(&reviewer))).await;
    h.ctx
        .store
        .lock()
        .await
        .record_delegated(&reviewer, parent, &REVIEW_MODEL.parse().unwrap(), None)
        .unwrap();
    let submit = |restating| {
        forwarded_reply(
            &h,
            &reviewer,
            call(Some(&reviewer), "No decision.", json!({}), restating),
        )
    };
    assert!(refusal(submit(false).await).contains("Restate"));
    assert!(refusal(submit(true).await).contains("Restate"));
    h.backend
        .complete_delegated(&reviewer, verdict_on(&built, "pass"));
    assert!(matches!(
        precheck(&h, &lead, record(built)).await,
        Ok(Reply::Ok)
    ));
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
async fn an_empty_pr_body_gets_a_repair_turn_with_or_without_a_precheck() {
    for prechecked in [true, false] {
        empty_body_needs_repair(prechecked).await;
    }
}

async fn empty_body_needs_repair(prechecked: bool) {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let mut proposed = record(reviewed_by(&h, &lead, SUMMARY, &[reviewer]).await);
    proposed["pr"]["body"] = " \n ".into();
    let told = if prechecked {
        Some(refusal(precheck(&h, &lead, proposed.clone()).await))
    } else {
        None
    };
    assert_eq!(only_running(&h, "build").await.id, lead.id);

    // Finished, reviewed work is not lost to the slip: the stage is entered once more.
    settle(&h, SUMMARY, proposed.clone()).await;
    let repair = only_running(&h, "build").await;
    assert_ne!(repair.id, lead.id, "the repair turn is a new attempt");
    assert_eq!(repair.record_repair, Some(RecordRepair::Spent));
    let settled = settlement_refusal(&h, &item, proposed).await;
    assert!(settled.contains("`pr.body` is empty"), "{settled}");
    if let Some(told) = told {
        assert_eq!(settled, gate_headline(&told));
    }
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
    assert!(matches!(
        precheck(&h, &lead, wrong.clone()).await,
        Ok(Reply::Ok)
    ));
    settle(&h, SUMMARY, wrong).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
}

#[tokio::test]
async fn handoff_repairs_a_blocked_review_record() {
    repaired_handoff("BLOCKED: the review record was refused", true).await;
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
    let (item, lead, mut proposed) = reviewed_lead(&h).await;
    if prechecked {
        assert!(refusal(precheck(&h, &lead, untitled(&proposed)).await).contains("pr.title"));
    }
    stop_handoff(&h, error).await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    let repair = only_running(&h, "build").await;
    assert_eq!(repair.attempt, lead.attempt + 1);
    assert_eq!(repair.record_repair, Some(RecordRepair::Spent));
    if prechecked {
        proposed.as_object_mut().unwrap().remove("review");
    }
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
    fail["findings"] = json!([crate::common::delivery::blocker(
        "the change drops valid input"
    )]);
    h.backend.complete_delegated(&reviewer, fail);
    assert_handoff_stops(&h, &item, "BLOCKED: the review record was refused").await;
}

#[tokio::test]
async fn handoff_cannot_use_a_policy_refused_pass() {
    let h = Harness::new().await;
    let (item, _, proposed) = reviewed_lead(&h).await;
    assert!(proposed["commit"].is_string());
    assert_eq!(proposed["review"]["verdict"], "pass");
    h.repo_config("[models]\nmax_effort = \"low\"\n");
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
    assert!(matches!(precheck(&h, &lead, unnamed).await, Ok(Reply::Ok)));
    let told = refusal(precheck(&h, &lead, untitled(&proposed)).await);
    assert!(told.contains("`pr.title` must be one line"), "{told}");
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
        let item = structured_strict_item(&h).await;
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
    structured_strict_item(&h).await;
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
    structured_strict_item(&h).await;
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
async fn an_actual_review_counts_when_the_lead_claims_it_was_skipped() {
    let h = Harness::new().await;
    let (_, lead, mut proposed) = reviewed_lead(&h).await;
    for review in [
        json!({"verdict": "skipped"}),
        json!({"verdict": "skipped", "reason": "a typo"}),
    ] {
        proposed["review"] = review;
        assert!(matches!(
            precheck(&h, &lead, proposed.clone()).await,
            Ok(Reply::Ok)
        ));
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
async fn an_unknown_id_cannot_use_a_worker_as_a_reviewer() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let stopped = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend
        .stop_delegated(&stopped, StageOutcome::Cancelled { reason: None });
    let worker = h.backend.delegate_as(parent, REVIEW_MODEL, "worker");
    let built = shipped_by(&h, &lead, SUMMARY, pass_by(std::slice::from_ref(&worker))).await;
    h.backend.complete_delegated_with(
        &worker,
        StageOutcome::Completed {
            summary: "Work done.".into(),
            structured: Some(verdict_on(&built, "pass")),
        },
    );
    let mut proposed = record(built);
    proposed["review"]["reviewers"] = json!(["agt_nobody"]);

    let told = refusal(precheck(&h, &lead, proposed.clone()).await);
    assert!(told.contains("only 0 completed reviewer(s)"), "{told}");
    settle(&h, SUMMARY, proposed).await;
    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!("committed work is delivered after the reviewer stops");
    };
    assert!(summary.contains("delivered unreviewed"), "{summary}");
    assert!(summary.contains(stopped.as_str()), "{summary}");
    let store = h.ctx.store.lock().await;
    assert!(store.run_review(&lead.run).unwrap().is_none());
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
        assert!(
            told.contains("readable verdict") || told.contains("fresh reviewer"),
            "{told}"
        );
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
    let item = structured_strict_item(&h).await;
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
async fn a_lead_cannot_turn_a_finished_pass_into_a_failure() {
    let h = Harness::new().await;
    let (item, lead, proposed) = reviewed_lead(&h).await;
    let mut failed = proposed.clone();
    failed["review"]["verdict"] = "fail".into();
    assert!(matches!(
        precheck(&h, &lead, failed.clone()).await,
        Ok(Reply::Ok)
    ));
    settle(&h, SUMMARY, failed).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
}

#[tokio::test]
async fn a_correction_never_drops_a_failed_review_by_claiming_no_change() {
    for failed_first in [false, true] {
        let h = Harness::new().await;
        let item = crate::executor::structured_review_item(&h).await;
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

#[tokio::test]
async fn strict_peers_share_one_head_and_the_third_head_hands_off_open_blockers() {
    use crate::review_rounds::{handle, reporter};
    let h = Harness::new().await;
    let gh = crate::common::delivery::FakeGh::install(&h);
    let item = strict_item(&h).await;
    let lead = only_running(&h, "build").await;
    let workspace = h.run(&item.id).await.workspace;
    let first = change(&workspace);
    for _ in 0..3 {
        let peer = reporter(
            &h,
            &lead,
            json!({"head":first["commit"], "verdict":"fail", "findings":[crate::common::delivery::blocker("first blocker")]}),
        );
        handle(&h, &peer).await;
    }
    let cap_notes = || {
        h.backend
            .notes()
            .into_iter()
            .filter(|(_, note)| note.contains("End the review loop"))
            .collect::<Vec<_>>()
    };
    assert!(cap_notes().is_empty(), "three peers read only one head");
    let second = change(&workspace);
    let middle = reporter(
        &h,
        &lead,
        json!({"head":second["commit"], "base":first["commit"], "verdict":"fail","findings":[crate::common::delivery::blocker("second blocker")]}),
    );
    handle(&h, &middle).await;
    assert!(cap_notes().is_empty());
    let third = change(&workspace);
    let last = reporter(
        &h,
        &lead,
        json!({"head":third["commit"], "base":second["commit"], "verdict":"fail","findings":[crate::common::delivery::blocker("third blocker")]}),
    );
    handle(&h, &last).await;
    handle(&h, &last).await;
    let notes = cap_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    let path = notes[0]
        .1
        .split_once("descriptions in `")
        .unwrap()
        .1
        .split('`')
        .next()
        .unwrap();
    let evidence = std::fs::read_to_string(workspace.join(path)).unwrap();
    for blocker in ["first blocker", "second blocker", "third blocker"] {
        assert!(evidence.contains(blocker), "{evidence}");
    }
    assert!(matches!(
        precheck(&h, &lead, third.clone()).await,
        Ok(Reply::Ok)
    ));
    settle(&h, SUMMARY, third).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Running { .. }
    ));
    assert!(gh.is_draft(1));
    assert_eq!(only_running(&h, "build").await.attempt, 2);
    let saved = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert!(
        saved.structured.unwrap()["review"]["archon_cap_findings"]["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b.as_str().unwrap().contains("third blocker"))
    );
}

#[tokio::test]
async fn a_corrected_saved_delta_passes_without_a_reviewer_list_or_fix_trailer() {
    use crate::review_rounds::{handle, reporter};
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let workspace = h.run(&item.id).await.workspace;
    let first = change(&workspace);
    let fail = reporter(
        &h,
        &lead,
        json!({"head":first["commit"], "verdict":"fail","findings":[crate::common::delivery::blocker("invalid input accepted")]}),
    );
    handle(&h, &fail).await;
    let id = format!("{}:1", fail.agent.unwrap());
    let second = change(&workspace);
    let middle = reporter(
        &h,
        &lead,
        json!({"head":second["commit"],"base":first["commit"],"verdict":"fail","findings":[{"blocking":true,"title":"still open","id":id}]}),
    );
    handle(&h, &middle).await;
    let third = change(&workspace);
    let later = reporter(
        &h,
        &lead,
        json!({"head":third["commit"], "base":second["commit"], "verdict":"fail","findings":[{"blocking":true,"title":"still open", "id":id}]}),
    );
    handle(&h, &later).await;
    h.backend.complete_delegated(later.agent.as_ref().unwrap(), json!({"head":third["commit"],"base":second["commit"], "verdict":"pass","resolved_findings":[crate::common::delivery::closure(&id,&third["commit"])],"findings":[]}));
    let mut proposed = third;
    proposed["review"] = json!({"reviewers":[later.task], "verdict":"fail"});
    assert!(matches!(
        precheck(&h, &lead, proposed.clone()).await,
        Ok(Reply::Ok)
    ));
    settle(&h, SUMMARY, proposed).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    let saved = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    let saved = saved.structured.unwrap();
    assert_eq!(saved["review"]["verdict"], "pass");
    assert!(saved["review"].get("archon_cap_note").is_none());
    assert_eq!(
        saved["review_rounds"]["findings"][id]["resolved_in"]["number"],
        3
    );
}

#[tokio::test]
async fn a_repaired_earlier_record_allows_a_whole_final_pass() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let workspace = h.run(&item.id).await.workspace;
    let first = change(&workspace);
    let old = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend.complete_delegated(
        &old,
        json!({"verdict":"pass", "head":first["commit"], "base":42,"findings":[]}),
    );
    archon_daemon::executor::reviewer_settled(&h.ctx, parent, &old)
        .await
        .unwrap();
    h.backend.complete_delegated(
        &old,
        json!({"verdict":"pass", "head":first["commit"],"findings":[]}),
    );
    let proposed = change(&workspace);
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend.complete_delegated(
        &reviewer,
        json!({"verdict":"pass", "head":proposed["commit"],"findings":[]}),
    );
    assert!(matches!(
        precheck(&h, &lead, proposed.clone()).await,
        Ok(Reply::Ok)
    ));
    settle(&h, SUMMARY, proposed).await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    let saved = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert!(
        saved.structured.unwrap()["review"]["reviewer_agents"]
            .as_array()
            .unwrap()
            .contains(&json!(reviewer))
    );
}

#[tokio::test]
async fn old_evidence_contract_retains_an_inflight_blocker() {
    let h = Harness::new().await;
    let (_, lead, proposed) = reviewed_lead(&h).await;
    let key = format!("spawn_request:{}", lead.id);
    let mut spawn: Value = serde_json::from_str(&h.kv(&key).await.unwrap()).unwrap();
    assert!(
        spawn
            .as_object_mut()
            .unwrap()
            .remove("evidenced_reviews")
            .is_some()
    );
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &spawn.to_string())
        .unwrap();
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    h.backend.complete_delegated(&reviewer, json!({"verdict":"fail","head":proposed["commit"],"findings":[{"blocking":true,"title":"drops pending writes"}]}));
    let error = refusal(precheck(&h, &lead, proposed).await);
    assert!(
        error.contains("drops pending writes") || error.contains(&format!("{reviewer} failed")),
        "{error}"
    );
}

#[tokio::test]
async fn malformed_range_repairs_the_assigned_diff_after_the_branch_moves() {
    use crate::review_rounds::{handle, read_tally, reporter};
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let workspace = h.run(&item.id).await.workspace;
    let first = change(&workspace);
    let second = change(&workspace);
    let moved = change(&workspace);
    let malformed = reporter(
        &h,
        &lead,
        json!({"head":moved["commit"],"base":first["commit"],"assigned_range":{"head":second["commit"]},"verdict":"pass","findings":[]}),
    );
    handle(&h, &malformed).await;
    let notes = h.backend.notes();
    let note = &notes
        .iter()
        .find(|(_, note)| note.contains("fresh reviewer"))
        .unwrap()
        .1;
    assert!(note.contains(second["commit"].as_str().unwrap()));
    assert!(note.contains(first["commit"].as_str().unwrap()));
    let unrelated = reporter(
        &h,
        &lead,
        json!({"head":second["commit"],"verdict":"pass","findings":[]}),
    );
    handle(&h, &unrelated).await;
    let tally = read_tally(&h, &lead).await;
    assert!(tally["reports"].as_array().is_none_or(Vec::is_empty));
    h.backend.complete_delegated(
        unrelated.agent.as_ref().unwrap(),
        json!({"head":second["commit"],"base":first["commit"],"verdict":"pass","findings":[]}),
    );
    handle(&h, &unrelated).await;
    assert_eq!(
        read_tally(&h, &lead).await["reports"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    h.backend.complete_delegated(
        unrelated.agent.as_ref().unwrap(),
        json!({"head":moved["commit"],"base":first["commit"],"verdict":"pass","findings":[]}),
    );
    handle(&h, &unrelated).await;
    let third = reporter(
        &h,
        &lead,
        json!({"head":moved["commit"],"verdict":"pass","findings":[]}),
    );
    handle(&h, &third).await;
    let tally = read_tally(&h, &lead).await;
    assert!(tally["reports"].as_array().is_none_or(Vec::is_empty));
}

#[tokio::test]
async fn unreadable_replacement_with_missing_base_exhausts_one_assignment() {
    use crate::review_rounds::{handle, read_tally, reporter};
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let workspace = h.run(&item.id).await.workspace;
    let first = change(&workspace);
    let head = change(&workspace);
    for record in [
        json!({"head":head["commit"], "base":first["commit"], "verdict":"pass"}),
        json!({"head":head["commit"], "verdict":"pass"}),
        json!({"head":head["commit"], "verdict":"fail"}),
    ] {
        let reader = reporter(&h, &lead, record);
        handle(&h, &reader).await;
    }
    let notes = h.backend.notes();
    assert_eq!(
        notes
            .iter()
            .filter(|(_, note)| note.contains("one fresh reviewer"))
            .count(),
        1
    );
    assert!(
        notes
            .iter()
            .any(|(_, note)| note.contains("REVIEWER INFRASTRUCTURE"))
    );
    let tally = read_tally(&h, &lead).await;
    assert!(tally["reports"].as_array().is_none_or(Vec::is_empty));
}
