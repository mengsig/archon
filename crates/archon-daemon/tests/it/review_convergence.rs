//! Review rounds end: a re-review's new test gaps are follow-ups, a defect
//! still blocks, and a capped lead is never left waiting on Archon.

use archon_core::error::ArchonError;
use archon_core::run::{StageRun, StageState, review_tally_key};
use archon_daemon::pump;
use archon_pipeline::contract::REVIEW_CAP_WAIT_MINUTES;
use serde_json::{Value, json};

use crate::common::Harness;
use crate::common::delivery::{change, record};
use crate::executor::adaptive_item;
use crate::review_rounds::{
    Fixes, Loop, fail, findings_notes, finish, handle, read_tally, reporter,
};

fn rounds(tally: &Value) -> usize {
    tally["fails"].as_array().map_or(0, Vec::len)
}

/// Each fix round's re-review finds one more test to ask for, as small models
/// did until the stage timed out. The gaps become follow-ups: the defect the
/// second round found is fixed, the third round passes and the change ships.
#[tokio::test]
async fn successive_new_test_gaps_converge_as_follow_ups() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let whole = fail(
        &h,
        &lead,
        &first["commit"],
        None,
        json!([{"title": "lock held across await", "blocking": true}]),
    );
    let first_id = format!("{}:1", whole.agent.as_ref().unwrap());
    handle(&h, &whole).await;

    let second = change(&workspace);
    let gap_and_defect = reporter(
        &h,
        &lead,
        json!({
            "verdict": "fail", "head": second["commit"], "base": first["commit"],
            "resolved_findings": [first_id],
            "findings": [
                {"title": "the fix releases the lock twice", "blocking": true},
                {"title": "no test for the lock timeout", "blocking": true, "category": "test-gap"}
            ]
        }),
    );
    let defect_id = format!("{}:1", gap_and_defect.agent.as_ref().unwrap());
    let first_gap = format!("{}:2", gap_and_defect.agent.as_ref().unwrap());
    handle(&h, &gap_and_defect).await;
    assert_eq!(
        rounds(&read_tally(&h, &lead).await),
        2,
        "the defect is a round"
    );
    let notes = findings_notes(&h);
    let last = notes.last().expect("the open defect is told");
    assert!(last.contains(&defect_id), "{last}");
    assert!(
        !last.contains(&first_gap),
        "a new test gap is no blocker: {last}"
    );

    let third = change(&workspace);
    let gap_only = reporter(
        &h,
        &lead,
        json!({
            "verdict": "fail", "head": third["commit"], "base": second["commit"],
            "resolved_findings": [defect_id],
            "findings": [
                {"title": "no test for a poisoned lock", "blocking": true, "category": "Test-Gap"}
            ]
        }),
    );
    let second_gap = format!("{}:1", gap_only.agent.as_ref().unwrap());
    handle(&h, &gap_only).await;
    assert_eq!(
        rounds(&read_tally(&h, &lead).await),
        2,
        "a gap adds no round"
    );
    assert_eq!(
        findings_notes(&h).len(),
        notes.len(),
        "nothing is open to tell"
    );

    let reviewers = [whole, gap_and_defect, gap_only].map(|e| e.agent.unwrap());
    finish(&h, &record(&workspace), &reviewers).await;
    let stage = stage_of(&h, &lead).await;
    assert_eq!(stage.state, StageState::Completed, "the change ships");
    let findings = &stage.structured.unwrap()["review_rounds"]["findings"];
    for gap in [&first_gap, &second_gap] {
        assert_eq!(
            findings[gap]["blocking"], false,
            "{gap} is a follow-up: {findings}"
        );
    }
    assert_eq!(findings[&defect_id]["blocking"], true, "{findings}");
}

/// A re-review's new defect blocks, and so does an earlier ID it still
/// lists, whatever category it gives it.
#[tokio::test]
async fn a_defect_or_an_open_earlier_id_in_a_re_review_still_blocks() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let whole = fail(
        &h,
        &lead,
        &first["commit"],
        None,
        json!([{"title": "no test for concurrent writers", "blocking": true, "category": "test-gap"}]),
    );
    let first_id = format!("{}:1", whole.agent.as_ref().unwrap());
    handle(&h, &whole).await;
    assert_eq!(
        rounds(&read_tally(&h, &lead).await),
        1,
        "a first read's gap blocks"
    );

    let second = change(&workspace);
    let still_open = reporter(
        &h,
        &lead,
        json!({
            "verdict": "fail", "head": second["commit"], "base": first["commit"],
            "findings": [
                {"title": "deadlock when both writers retry", "blocking": true, "category": "defect"},
                {"title": "writers test still missing", "blocking": true, "category": "test-gap", "id": first_id}
            ]
        }),
    );
    let defect_id = format!("{}:1", still_open.agent.as_ref().unwrap());
    handle(&h, &still_open).await;
    assert_eq!(
        rounds(&read_tally(&h, &lead).await),
        2,
        "the re-review is a round"
    );
    let notes = findings_notes(&h);
    let last = notes.last().unwrap();
    assert!(
        last.contains(&defect_id) && last.contains(&first_id),
        "{last}"
    );
    assert_eq!(stage_of(&h, &lead).await.state, StageState::Running);
}

/// Inbox report: a capped lead said it was "waiting for Archon's one final
/// confirmation request" and sat idle for hours. Archon names the trailers it
/// still owes, then ends the stage itself once the bound passes.
#[tokio::test]
async fn a_capped_lead_missing_trailers_is_told_and_then_ended() {
    let review = Loop::at_cap(Fixes::OnlyOne).await;
    let owed = format!("trailer for {}", review.new_id);
    assert!(
        review
            .h
            .backend
            .messages()
            .iter()
            .any(|(_, note)| note.contains(&owed)),
        "the lead is told which trailer it owes"
    );
    review.h.dispatch().await;
    assert_eq!(
        review.stage().await.state,
        StageState::Running,
        "within the bound"
    );
    age_lead_wait(&review.h, &review.lead).await;
    review.h.dispatch().await;
    let StageState::Failed { error } = review.stage().await.state else {
        panic!("the sweep ends a stage left waiting");
    };
    assert!(error.starts_with("ESCALATE:"), "{error}");
    assert!(
        error.contains("no commit carried a `Review-Fix` trailer"),
        "{error}"
    );
    assert!(error.contains(&review.new_id), "{error}");
}

/// Fixes committed and the confirmation instructions sent, but no reviewer
/// follows: the bound starts again at the instructions and then ends the stage.
#[tokio::test]
async fn a_capped_lead_that_never_delegates_the_confirmation_is_ended() {
    let review = Loop::at_cap(Fixes::All).await;
    let told = review.h.backend.messages();
    assert!(
        told.iter()
            .any(|(_, note)| note.contains("exactly one reviewer"))
    );
    review.h.dispatch().await;
    assert_eq!(review.stage().await.state, StageState::Running);
    let tally = read_tally(&review.h, &review.lead).await;
    assert!(
        tally["fix_wait"].is_null(),
        "the instructions were delivered"
    );
    age_lead_wait(&review.h, &review.lead).await;
    review.h.dispatch().await;
    let StageState::Failed { error } = review.stage().await.state else {
        panic!("the sweep ends a stage left waiting");
    };
    assert!(
        error.contains("no confirmation reviewer passed or failed"),
        "{error}"
    );
    assert_eq!(
        review.h.backend.messages().len(),
        told.len(),
        "the sweep resends no instructions"
    );
}

/// A tally saved before the bound existed, its confirmation instructions
/// delivered: the sweep still revisits it, starts the bound and ends the stage.
#[tokio::test]
async fn a_confirmation_delivered_before_the_upgrade_is_still_ended() {
    let review = Loop::at_cap(Fixes::All).await;
    review.h.dispatch().await;
    let mut tally = read_tally(&review.h, &review.lead).await;
    assert!(
        tally["fix_wait"].is_null() && tally["confirm"].is_object(),
        "{tally}"
    );
    let legacy = tally.as_object_mut().unwrap();
    legacy.remove("lead_wait");
    legacy.remove("lead_wait_head");
    write_tally(&review.h, &review.lead, &tally).await;

    review.h.dispatch().await;
    assert_eq!(review.stage().await.state, StageState::Running);
    age_lead_wait(&review.h, &review.lead).await;
    review.h.dispatch().await;
    let StageState::Failed { error } = review.stage().await.state else {
        panic!("the sweep ends a legacy stage left waiting");
    };
    assert!(
        error.contains("no confirmation reviewer passed or failed"),
        "{error}"
    );
}

/// The lead keeps committing while the confirmation is awaited: a commit just
/// before the deadline is progress, so the next sweep starts the bound again.
#[tokio::test]
async fn a_commit_during_the_confirmation_wait_restarts_the_bound() {
    let review = Loop::at_cap(Fixes::All).await;
    review.h.dispatch().await;
    assert!(read_tally(&review.h, &review.lead).await["fix_wait"].is_null());
    age_lead_wait(&review.h, &review.lead).await;
    let workspace = review
        .h
        .ctx
        .store
        .lock()
        .await
        .run(&review.lead.run)
        .unwrap()
        .workspace;
    let latest = change(&workspace);

    review.h.dispatch().await;
    assert_eq!(
        review.stage().await.state,
        StageState::Running,
        "a new commit is progress"
    );
    let tally = read_tally(&review.h, &review.lead).await;
    assert_eq!(tally["lead_wait_head"], latest["commit"], "{tally}");
    age_lead_wait(&review.h, &review.lead).await;
    review.h.dispatch().await;
    let StageState::Failed { error } = review.stage().await.state else {
        panic!("with no further commit the bound still ends the stage");
    };
    assert!(
        error.contains("no confirmation reviewer passed or failed"),
        "{error}"
    );
}

/// The confirmation instructions fail to arrive at first and reach the lead
/// on a later sweep: the bound starts at that delivery, not before it.
#[tokio::test]
async fn a_retried_confirmation_delivery_starts_the_bound_when_it_arrives() {
    let (review, third) = Loop::pending_cap(Fixes::All).await;
    let h = &review.h;
    h.backend
        .fail_next_message(ArchonError::Unavailable("no delivery receipt".into()));
    let failed = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        pump::handle_fleet_event(&h.ctx, &third),
    )
    .await
    .expect("the review event responds");
    assert!(matches!(failed, Err(ArchonError::Unavailable(_))));
    let mut tally = read_tally(h, &review.lead).await;
    assert!(
        tally["fix_wait"].is_object() && tally["lead_wait"].is_null(),
        "no bound runs before the instructions arrive: {tally}"
    );
    // The delivery stayed refused for longer than the bound.
    let stale = archon_core::now() - chrono::Duration::minutes(REVIEW_CAP_WAIT_MINUTES + 1);
    tally["lead_wait"] = json!(stale);
    write_tally(h, &review.lead, &tally).await;

    h.dispatch().await;
    assert_eq!(review.stage().await.state, StageState::Running);
    let tally = read_tally(h, &review.lead).await;
    assert!(tally["fix_wait"].is_null(), "delivered on retry: {tally}");
    let started = tally["lead_wait"].clone();
    let since: archon_core::Timestamp = serde_json::from_value(started.clone()).unwrap();
    assert!(since > stale, "the bound starts at delivery: {tally}");
    h.dispatch().await;
    assert_eq!(
        read_tally(h, &review.lead).await["lead_wait"],
        started,
        "a later sweep does not start it again"
    );
    let confirmations = h.backend.messages();
    let confirmations = confirmations
        .iter()
        .filter(|(_, note)| note.contains("exactly one reviewer"));
    assert_eq!(confirmations.count(), 1, "the lead is told once");
}

/// The first send reached the lead but its acknowledgement was lost, or archond
/// died before saving it: a retry long after starts the bound no later than one
/// bound after that first send, so no number of retries keeps the stage waiting.
#[tokio::test]
async fn a_lost_delivery_acknowledgement_cannot_extend_the_bound() {
    for (sent_ago, ends) in [
        (REVIEW_CAP_WAIT_MINUTES + 1, false),
        (REVIEW_CAP_WAIT_MINUTES * 2 + 1, true),
    ] {
        let (review, third) = Loop::pending_cap(Fixes::All).await;
        let h = &review.h;
        h.backend
            .fail_next_message(ArchonError::Unavailable("no delivery receipt".into()));
        let lost = pump::handle_fleet_event(&h.ctx, &third).await;
        assert!(matches!(lost, Err(ArchonError::Unavailable(_))));
        let mut tally = read_tally(h, &review.lead).await;
        assert!(
            tally["confirm_sent"].is_string(),
            "the first send is kept: {tally}"
        );
        let sent = archon_core::now() - chrono::Duration::minutes(sent_ago);
        tally["confirm_sent"] = json!(sent);
        write_tally(h, &review.lead, &tally).await;

        h.dispatch().await;
        let state = review.stage().await.state;
        if ends {
            let StageState::Failed { error } = state else {
                panic!("a send two bounds ago leaves no time: {state:?}");
            };
            assert!(
                error.contains("no confirmation reviewer passed or failed"),
                "{error}"
            );
            continue;
        }
        assert_eq!(state, StageState::Running, "the bound has not passed");
        let tally = read_tally(h, &review.lead).await;
        let start: archon_core::Timestamp =
            serde_json::from_value(tally["lead_wait"].clone()).unwrap();
        let latest = sent + chrono::Duration::minutes(REVIEW_CAP_WAIT_MINUTES);
        assert_eq!(
            start, latest,
            "capped one bound after the first send: {tally}"
        );
        assert!(
            tally["confirm_sent"].is_null() && tally["fix_wait"].is_null(),
            "{tally}"
        );
    }
}

async fn stage_of(h: &Harness, lead: &StageRun) -> StageRun {
    h.ctx.store.lock().await.stage_run(&lead.id).unwrap()
}

/// Move the cap's wait on the lead past the bound, as if it had sat idle.
async fn age_lead_wait(h: &Harness, lead: &StageRun) {
    let mut tally = read_tally(h, lead).await;
    assert!(
        tally["lead_wait"].is_string(),
        "the cap waits on the lead: {tally}"
    );
    let minutes = archon_pipeline::contract::REVIEW_CAP_WAIT_MINUTES + 1;
    let since = archon_core::now() - chrono::Duration::minutes(minutes);
    tally["lead_wait"] = json!(since);
    write_tally(h, lead, &tally).await;
}

async fn write_tally(h: &Harness, lead: &StageRun, tally: &Value) {
    let key = review_tally_key(&lead.id);
    let mut store = h.ctx.store.lock().await;
    store.kv_set(&key, &tally.to_string()).unwrap();
}
