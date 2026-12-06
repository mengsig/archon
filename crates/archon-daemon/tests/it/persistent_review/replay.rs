use super::*;
use crate::capped_retry::{retried, strict_item};
use crate::common;

#[tokio::test]
async fn incomplete_delivery_lists_blockers_reopened_by_a_discarded_fix() {
    let (h, gh, item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let initial = change(&work);
    let (owner, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let fail = failing_verdict(
        &initial["commit"],
        None,
        json!([blocking_finding("unhandled result")]),
        None,
    );
    let id = format!("{owner}:1");
    submit_round(&h, &owner, "fail", fail).await;
    let fixed = change(&work);
    let verified = passing_verdict(
        &fixed["commit"],
        initial["commit"].as_str(),
        vec![id.clone()],
    );
    submit_round(&h, &owner, "verified", verified.clone()).await;
    h.backend.complete_delegated(&owner, verified);
    executor::reviewer_settled(&h.ctx, lead, &owner)
        .await
        .unwrap();
    common::git(
        &work,
        &["reset", "--hard", initial["commit"].as_str().unwrap()],
    );
    let (second, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    assert!(notes_for(&h, &second).join(" ").contains(&id));
    h.backend.end_delegated(&second, DescendantState::Stopped);
    executor::on_reviewer_ended(&h.ctx, &second).await.unwrap();
    let record = ship_with(
        initial,
        json!({"review":{"verdict":"incomplete","reviewers":[owner,second]}}),
    );
    submit_round(&h, lead, "ship", record.clone()).await;
    h.settle_running(|_| StageOutcome::Completed {
        summary: "committed".into(),
        structured: Some(record.clone()),
    })
    .await;
    let summary = delivered_summary(&h, &item).await;
    assert!(
        summary.contains(&id) && gh.created().1.contains(&id),
        "{summary}"
    );
}

#[tokio::test]
async fn old_inbox_fail_after_verified_terminal_pass() {
    retry_after_inbox_failure(false).await;
}

#[tokio::test]
async fn old_inbox_fail_can_add_a_new_open_finding() {
    retry_after_inbox_failure(true).await;
}

async fn retry_after_inbox_failure(new_finding: bool) {
    let (h, _, item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, fixed, mut fail) = forgotten_owner_pass(&h, &stage, &work).await;
    let open_id = format!("{owner}:2");
    if new_finding {
        fail["findings"] = json!([
            blocking_finding("lost row"),
            blocking_finding("wrong column")
        ]);
    }
    executor::reviewer_message(&h.ctx, lead, &owner, 8, &format!("REVIEW VERDICT: {fail}"))
        .await
        .unwrap();
    if new_finding {
        let notes = notes_for(&h, lead);
        let note = notes.last().expect("a new blocker must reach the lead");
        assert!(note.contains(&open_id), "{note}");
        assert!(!note.contains(&format!("{owner}:1")), "{note}");
    }
    h.settle_running(|_| StageOutcome::Failed {
        error: "ESCALATE: need help".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let next = retried(&h, &item, false).await;
    let lead = next.aether_agent.as_ref().unwrap();
    let (reader, refused) = admit_reviewer(&h, &next, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    h.backend
        .complete_delegated(&reader, passing_verdict(&fixed["commit"], None, vec![]));
    let record = ship_with(fixed, pass_by(&[reader]));
    let result = submit_verdict(&h, lead, "ship", Some(record)).await;
    if new_finding {
        let why = result.expect_err("the later pass did not verify the new finding");
        assert!(why.to_string().contains(&open_id), "{why}");
    } else {
        assert!(matches!(result, Ok(Reply::Ok)), "{result:?}");
    }
}

async fn forgotten_owner_pass(
    h: &Harness,
    stage: &StageRun,
    work: &std::path::Path,
) -> (AetherAgentId, Value, Value) {
    let lead = stage.aether_agent.as_ref().unwrap();
    let initial = change(work);
    let (owner, refused) = admit_reviewer(h, stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let fail = failing_verdict(
        &initial["commit"],
        None,
        json!([blocking_finding("lost row")]),
        None,
    );
    submit_round(h, &owner, "fail", fail.clone()).await;
    let fixed = change(work);
    let verified = passing_verdict(
        &fixed["commit"],
        initial["commit"].as_str(),
        vec![format!("{owner}:1")],
    );
    h.backend.complete_delegated(&owner, verified);
    executor::reviewer_settled(&h.ctx, lead, &owner)
        .await
        .unwrap();
    submit_round(
        h,
        lead,
        "ship",
        ship_with(fixed.clone(), pass_by(std::slice::from_ref(&owner))),
    )
    .await;
    h.backend.forget_delegated(&owner);
    (owner, fixed, fail)
}

#[tokio::test]
async fn strict_review_admits_a_second_reader_after_the_first_stops() {
    let h = Harness::new().await;
    FakeGh::install(&h);
    strict_item(&h).await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.as_ref().unwrap();
    let (first, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    h.backend.end_delegated(&first, DescendantState::Stopped);
    executor::on_reviewer_ended(&h.ctx, &first).await.unwrap();
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Need to finish the review".into(),
        structured: None,
    })
    .await;
    h.dispatch().await;
    let resumed = h.running().await.remove(0);
    assert_ne!(resumed.id, stage.id);
    assert_eq!(
        (resumed.attempt, resumed.aether_agent.as_ref()),
        (stage.attempt, Some(lead))
    );
    let (_, refused) = admit_reviewer(&h, &resumed, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
}

#[tokio::test]
async fn strict_review_accepts_incomplete_after_both_readers_are_exhausted() {
    let h = Harness::new().await;
    FakeGh::install(&h);
    let item = strict_item(&h).await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.as_ref().unwrap();
    let workspace = h.ctx.store.lock().await.run(&stage.run).unwrap().workspace;
    let ship = change(&workspace);
    let (first, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    h.backend
        .complete_delegated(&first, passing_verdict(&ship["commit"], None, vec![]));
    executor::reviewer_settled(&h.ctx, lead, &first)
        .await
        .unwrap();
    executor::on_reviewer_ended(&h.ctx, &first).await.unwrap();
    let (second, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let record = ship_with(
        ship,
        json!({"review":{"verdict":"incomplete","reviewers":[first,second]}}),
    );
    let before_end = submit_verdict(&h, lead, "ship", Some(record.clone())).await;
    assert!(before_end.is_err(), "live reviewer: {before_end:?}");
    h.backend.end_delegated(&second, DescendantState::Stopped);
    executor::on_reviewer_ended(&h.ctx, &second).await.unwrap();
    submit_round(&h, lead, "ship", record.clone()).await;
    h.settle_running(|_| finish_with_ship(record.clone(), None))
        .await;
    let summary = delivered_summary(&h, &item).await;
    assert!(
        summary.contains("REVIEW: incomplete: reviewer cap"),
        "{summary}"
    );
}

#[tokio::test]
async fn unknown_creation_timing_cannot_supply_second_read() {
    let (h, _, _, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let ship = change(&work);
    let (first, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let pass = passing_verdict(&ship["commit"], None, vec![]);
    let second = h.backend.delegate(lead, SECOND_REVIEW_MODEL);
    let model = SECOND_REVIEW_MODEL.parse().unwrap();
    h.ctx
        .store
        .lock()
        .await
        .record_delegated(&second, lead, &model, None)
        .unwrap();
    h.backend.complete_delegated(&second, pass.clone());
    let mut escalation = pass;
    escalation["escalate"] =
        json!({"model":SECOND_REVIEW_MODEL,"focus":"boundary","reason":"risk"});
    let event = verdict_event(100, lead, &first, &escalation);
    crate::review_rounds::handle(&h, &event).await;
    assert_eq!(
        executor::on_reviewer_created(&h.ctx, &stage, lead, &second, Some(&model))
            .await
            .unwrap(),
        None
    );
    h.backend.complete_delegated(&first, escalation);
    let result = submit_verdict(
        &h,
        lead,
        "ship",
        Some(ship_with(ship, pass_by(&[first, second]))),
    )
    .await;
    assert!(result.is_err(), "early second read counted: {result:?}");
}

#[tokio::test]
async fn cold_attempt_withdrawn_requester_does_not_count() {
    let (h, _, item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let ship = change(&work);
    let (first, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let pass = passing_verdict(&ship["commit"], None, vec![]);
    let mut request = pass.clone();
    request["escalate"] =
        json!({"model":SECOND_REVIEW_MODEL,"focus":"independent coverage","reason":"risk"});
    submit_round(&h, &first, "escalation", request.clone()).await;
    h.backend.complete_delegated(
        &first,
        json!({"findings":[blocking_finding("cannot pass")]}),
    );
    executor::reviewer_settled(&h.ctx, lead, &first)
        .await
        .unwrap();
    h.settle_running(|_| StageOutcome::Failed {
        error: "ESCALATE: need help".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let next = retried(&h, &item, false).await;
    let lead = next.aether_agent.as_ref().unwrap();
    h.backend.forget_delegated(&first);
    let (second, refused) = admit_reviewer(&h, &next, lead, SECOND_REVIEW_MODEL).await;
    assert_eq!(refused, None);
    h.backend.complete_delegated(&second, pass);
    let record = ship_with(ship, pass_by(std::slice::from_ref(&second)));
    assert!(
        submit_verdict(&h, lead, "ship", Some(record.clone()))
            .await
            .is_err()
    );
    h.settle_running(|_| StageOutcome::Completed {
        summary: "ship".into(),
        structured: Some(record.clone()),
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(!matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

#[tokio::test]
async fn retry_refuses_a_failed_head_after_recovering_the_forgotten_sender() {
    let (h, _, item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let ship = change(&work);
    let (owner, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let fail = failing_verdict(
        &ship["commit"],
        None,
        json!([blocking_finding("missing data")]),
        None,
    );
    h.backend.end_delegated(&owner, DescendantState::Stopped);
    h.backend.forget_delegated(&owner);
    executor::reviewer_message(&h.ctx, lead, &owner, 7, &format!("REVIEW VERDICT: {fail}"))
        .await
        .unwrap();
    h.settle_running(|_| StageOutcome::Failed {
        error: "ESCALATE: need help".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let next = retried(&h, &item, false).await;
    let lead = next.aether_agent.as_ref().unwrap();
    let (reader, refused) = admit_reviewer(&h, &next, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    h.backend
        .complete_delegated(&reader, passing_verdict(&ship["commit"], None, vec![]));
    let record = ship_with(ship, pass_by(&[reader]));
    assert!(
        submit_verdict(&h, lead, "ship", Some(record.clone()))
            .await
            .is_err()
    );
    h.settle_running(|_| StageOutcome::Completed {
        summary: "ship".into(),
        structured: Some(record.clone()),
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(!matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}
