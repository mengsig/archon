use std::time::Duration;

use archon_aether::events::{AetherEvent, EventKind};
use archon_aether::wire::TaskResult;
use archon_core::error::ArchonError;
use archon_core::ports::AgentBackend;

use super::*;

#[tokio::test]
async fn terminal_owner_is_replaced_and_the_fix_passes_precheck_on_first_submit() {
    completed_owner_replacement(true).await;
}

#[tokio::test]
async fn replacement_admission_counts_a_completed_result_before_its_event() {
    completed_owner_replacement(false).await;
}

#[tokio::test]
async fn a_task_result_does_not_release_a_reviewer_that_can_still_receive_a_fix() {
    let (h, _gh, _item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let initial = change(&work);
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let fail = failing_verdict(
        &initial["commit"],
        None,
        json!([blocking_finding("unchecked input")]),
        None,
    );
    h.backend.settle_delegated_task(&owner, fail.clone());
    let event = AetherEvent {
        seq: 42,
        at: archon_core::now(),
        agent: Some(owner.clone()),
        task: None,
        parent: Some(lead.clone()),
        run: None,
        kind: EventKind::TaskCompleted {
            result: TaskResult {
                summary: String::new(),
                structured: Some(fail),
                artifacts: Vec::new(),
            },
        },
    };
    crate::review_rounds::handle(&h, &event).await;
    let active = h.kv("review_active").await.unwrap();
    assert!(active.contains(owner.as_str()), "{active}");
    let fixed = change(&work);
    let fix = format!(
        "Verify fix: base={} head={}",
        initial["commit"], fixed["commit"]
    );
    h.backend
        .send_message(&owner, &fix, "review-fix")
        .await
        .unwrap();
    assert!(h.backend.messages().contains(&(owner.clone(), fix)));
    let (_extra, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert!(
        refusal
            .unwrap()
            .contains("requires the first reviewer's escalation")
    );
}

async fn completed_owner_replacement(settled_event: bool) {
    let (h, gh, item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let initial = change(&work);
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let fail = failing_verdict(
        &initial["commit"],
        None,
        json!([blocking_finding("unchecked input")]),
        None,
    );
    if settled_event {
        submit_round(&h, &owner, "fail", fail).await;
        h.backend.complete_delegated(&owner, json!({}));
        executor::reviewer_settled(&h.ctx, lead, &owner)
            .await
            .unwrap();
        assert!(notes_for(&h, lead).iter().any(|note| {
            note.contains("completed after reporting a fail")
                && note.contains(&format!("{owner}:1"))
        }));
    } else {
        h.backend.complete_delegated(&owner, fail);
    }
    let fixed = change(&work);
    assert_fix_message_refused(&h, lead, &owner, &initial, &fixed).await;
    let id = format!("{owner}:1");
    let replacement = replace_reviewer(&h, &stage, lead).await;
    let notes = notes_for(&h, &replacement);
    assert!(
        notes.iter().any(|n| n.contains(&id)
            && n.contains(initial["commit"].as_str().unwrap())
            && n.contains(fixed["commit"].as_str().unwrap())),
        "{notes:?}"
    );
    let pass = passing_verdict(&fixed["commit"], initial["commit"].as_str(), vec![id]);
    submit_round(&h, &replacement, "pass", pass.clone()).await;
    let final_result = if settled_event { json!({}) } else { pass };
    h.backend.complete_delegated(&replacement, final_result);
    executor::on_reviewer_ended(&h.ctx, &replacement)
        .await
        .unwrap();
    executor::reviewer_settled(&h.ctx, lead, &replacement)
        .await
        .unwrap();
    let record = ship_with(fixed, pass_by(&[owner, replacement]));
    let precheck = submit_verdict(&h, lead, "ship", Some(record.clone())).await;
    assert!(matches!(precheck, Ok(Reply::Ok)), "{precheck:?}");
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Verified the fix.".into(),
        structured: Some(record.clone()),
    })
    .await;
    assert!(delivered_summary(&h, &item).await.contains("REVIEW: pass"));
    assert!(gh.created().1.contains("REVIEW: pass"));
}

async fn assert_fix_message_refused(
    h: &Harness,
    lead: &AetherAgentId,
    owner: &AetherAgentId,
    base: &Value,
    head: &Value,
) {
    assert!(
        h.backend
            .descendants(lead)
            .await
            .unwrap()
            .iter()
            .any(|child| { child.agent == *owner && child.state == DescendantState::Completed })
    );
    let refusal = "cannot send message to a completed agent";
    h.backend
        .fail_next_message(ArchonError::Invalid(refusal.into()));
    let fix = format!(
        "Verify fix: base={} head={}",
        base["commit"], head["commit"]
    );
    let result = h.backend.send_message(owner, &fix, "review-fix").await;
    assert!(matches!(result, Err(ArchonError::Invalid(reason)) if reason == refusal));
    assert!(
        h.backend
            .messages()
            .iter()
            .all(|(to, text)| to != owner || text != &fix)
    );
}

#[tokio::test]
async fn stopped_owner_can_be_replaced_but_its_blockers_need_dispositions() {
    let (h, _gh, _item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let initial = change(&work);
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let fail = failing_verdict(
        &initial["commit"],
        None,
        json!([blocking_finding("unchecked input")]),
        None,
    );
    submit_round(&h, &owner, "fail", fail).await;
    h.backend.end_delegated(&owner, DescendantState::Stopped);
    let fixed = change(&work);
    let replacement = replace_reviewer(&h, &stage, lead).await;
    let id = format!("{owner}:1");
    let no_disposition = passing_verdict(&fixed["commit"], initial["commit"].as_str(), vec![]);
    let refusal = submit_verdict(&h, &replacement, "pass", Some(no_disposition))
        .await
        .unwrap_err();
    assert!(refusal.to_string().contains(&id), "{refusal}");
    assert!(refusal.to_string().contains("disposition"), "{refusal}");

    let pass = passing_verdict(&fixed["commit"], initial["commit"].as_str(), vec![id]);
    submit_round(&h, &replacement, "pass", pass.clone()).await;
    h.backend.complete_delegated(&replacement, pass);
    let record = ship_with(fixed, pass_by(&[replacement]));
    let precheck = submit_verdict(&h, lead, "ship", Some(record)).await;
    assert!(matches!(precheck, Ok(Reply::Ok)), "{precheck:?}");
}

#[tokio::test]
async fn stopped_owner_without_a_result_is_replaced_with_a_whole_change_review() {
    replace_owner_without_a_verdict(DescendantState::Stopped).await;
}

#[tokio::test]
async fn a_stopped_replacement_exhausts_the_cap_without_a_third_request() {
    let (h, gh, item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let initial = change(&work);
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let fail = failing_verdict(
        &initial["commit"],
        None,
        json!([blocking_finding("unchecked input")]),
        None,
    );
    submit_round(&h, &owner, "fail", fail).await;
    h.backend.end_delegated(&owner, DescendantState::Stopped);
    let fixed = change(&work);
    let successor = replace_reviewer(&h, &stage, lead).await;
    let incomplete = json!({"review":{"verdict":"incomplete","reviewers":[owner]}});
    let record = ship_with(fixed, incomplete);
    executor::on_reviewer_ended(&h.ctx, &successor)
        .await
        .unwrap();
    let while_live = submit_verdict(&h, lead, "ship", Some(record.clone())).await;
    assert!(while_live.is_err(), "a live replacement can keep reviewing");

    h.backend
        .end_delegated(&successor, DescendantState::Stopped);
    executor::on_reviewer_ended(&h.ctx, &successor)
        .await
        .unwrap();

    let precheck = submit_verdict(&h, lead, "ship", Some(record.clone())).await;
    assert!(matches!(precheck, Ok(Reply::Ok)), "{precheck:?}");
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Committed the fix.".into(),
        structured: Some(record.clone()),
    })
    .await;
    let summary = delivered_summary(&h, &item).await;
    assert!(summary.contains("reviewer cap"), "{summary}");
    assert!(summary.contains("open blocking findings: 1"), "{summary}");
    assert!(gh.created().1.contains("REVIEW: incomplete"));
}

#[tokio::test]
async fn completed_owner_with_unusable_result_gets_replaced() {
    replace_owner_without_a_verdict(DescendantState::Completed).await;
}

async fn replace_owner_without_a_verdict(state: DescendantState) {
    let (h, _gh, _item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let committed = change(&work);
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    if state == DescendantState::Completed {
        h.backend
            .complete_delegated(&owner, json!({"explanation": "Review did not run"}));
        executor::reviewer_settled(&h.ctx, lead, &owner)
            .await
            .unwrap();
    } else {
        assert_eq!(state, DescendantState::Stopped);
        h.backend.end_delegated(&owner, state);
    }
    let replacement = replace_reviewer(&h, &stage, lead).await;
    if state == DescendantState::Completed {
        executor::reviewer_settled(&h.ctx, lead, &owner)
            .await
            .unwrap();
    }
    let notes = notes_for(&h, &replacement);
    assert!(
        notes.iter().any(|note| note.contains("whole change")
            && note.contains(owner.as_str())
            && note.contains(committed["commit"].as_str().unwrap())),
        "{notes:?}"
    );
    let pass = passing_verdict(&committed["commit"], None, vec![]);
    submit_round(&h, &replacement, "pass", pass.clone()).await;
    h.backend.complete_delegated(&replacement, pass);
    let record = ship_with(committed, pass_by(&[replacement]));
    let precheck = submit_verdict(&h, lead, "ship", Some(record)).await;
    assert!(matches!(precheck, Ok(Reply::Ok)), "{precheck:?}");
}

#[tokio::test]
async fn replacement_handoff_is_stable_when_admission_replays_after_head_moves() {
    let (h, _gh, _item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let initial = change(&work);
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    h.backend
        .complete_delegated(&owner, passing_verdict(&initial["commit"], None, vec![]));
    let reviewed = change(&work);
    let successor = replace_reviewer(&h, &stage, lead).await;
    let notes = notes_for(&h, &successor);
    assert_eq!(notes.len(), 1);
    assert!(
        notes[0].contains(initial["commit"].as_str().unwrap()),
        "{notes:?}"
    );
    assert!(
        notes[0].contains(reviewed["commit"].as_str().unwrap()),
        "{notes:?}"
    );

    let final_head = change(&work);
    let replay = tokio::time::timeout(
        Duration::from_secs(5),
        executor::on_reviewer_created(&h.ctx, &stage, lead, &successor, None),
    )
    .await
    .expect("replacement replay must finish")
    .expect("replay must keep the first handoff");
    assert_eq!(replay, None);
    assert_eq!(notes_for(&h, &successor), notes);
    let old_admission = executor::on_reviewer_created(&h.ctx, &stage, lead, &owner, None).await;
    assert!(matches!(old_admission, Ok(None)), "{old_admission:?}");
    let active = h.kv("review_active").await.unwrap();
    assert!(
        active.contains(successor.as_str()) && !active.contains(owner.as_str()),
        "{active}"
    );
    let pass = passing_verdict(&final_head["commit"], initial["commit"].as_str(), vec![]);
    submit_round(&h, &successor, "pass", pass.clone()).await;
    h.backend.complete_delegated(&successor, pass);
    let record = ship_with(final_head, pass_by(&[owner, successor]));
    let precheck = submit_verdict(&h, lead, "ship", Some(record)).await;
    assert!(matches!(precheck, Ok(Reply::Ok)), "{precheck:?}");
}

#[tokio::test]
async fn a_late_owner_failure_must_be_disposed_of_before_shipping() {
    let (h, _gh, _item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let base = change(&work);
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    h.backend.unsettle_delegated(&owner);
    let fixed = change(&work);
    let successor = replace_reviewer(&h, &stage, lead).await;
    assert!(notes_for(&h, &successor)[0].contains("whole change"));
    let pass = passing_verdict(&fixed["commit"], None, vec![]);
    submit_round(&h, &successor, "pass", pass).await;

    let failing = failing_verdict(
        &base["commit"],
        None,
        json!([blocking_finding("late finding")]),
        None,
    );
    h.backend.complete_delegated(&owner, failing);
    executor::reviewer_settled(&h.ctx, lead, &owner)
        .await
        .unwrap();
    let record = ship_with(fixed.clone(), pass_by(std::slice::from_ref(&successor)));
    let refused = submit_verdict(&h, lead, "ship", Some(record.clone())).await;
    assert!(
        refused.is_err(),
        "a pass cannot drop the late finding: {refused:?}"
    );

    let verified = passing_verdict(&fixed["commit"], None, vec![format!("{owner}:1")]);
    submit_round(&h, &successor, "pass with disposition", verified.clone()).await;
    h.backend.complete_delegated(&successor, verified);
    let precheck = submit_verdict(&h, lead, "ship", Some(record)).await;
    assert!(matches!(precheck, Ok(Reply::Ok)), "{precheck:?}");
}

#[tokio::test]
async fn a_queued_replacement_retries_its_handoff_before_it_resumes() {
    let (h, stage, owner) = admit_owner_at_cap().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    h.backend.end_delegated(&owner, DescendantState::Stopped);
    let successor = h.backend.delegate(lead, REVIEW_MODEL);
    h.backend
        .fail_next_message(ArchonError::Unavailable("handoff reply lost".into()));
    let result = executor::on_reviewer_created(&h.ctx, &stage, lead, &successor, None).await;
    assert!(
        matches!(result, Err(ArchonError::Unavailable(_))),
        "{result:?}"
    );
    assert_eq!(
        h.backend.paused_agents(),
        [owner.clone(), successor.clone()]
    );
    assert!(notes_for(&h, &successor).is_empty());

    let work = h.ctx.store.lock().await.run(&stage.run).unwrap().workspace;
    let old = crate::common::delivery::record(&work);
    let next = change(&work);
    crate::review_rounds::handle(&h, &lead_waiting(lead, 44)).await;
    assert_eq!(h.backend.resumed_agents(), [owner, successor.clone()]);
    let notes = notes_for(&h, &successor);
    assert_eq!(notes.len(), 1);
    assert!(
        notes[0].contains(old["commit"].as_str().unwrap()),
        "{notes:?}"
    );
    assert!(
        !notes[0].contains(next["commit"].as_str().unwrap()),
        "{notes:?}"
    );
}

#[tokio::test]
async fn stopped_replacement_waiter_does_not_spend_the_second_admission() {
    replace_stopped_waiter(true).await;
}

#[tokio::test]
async fn replacement_admission_can_remove_a_stopped_waiter_before_its_event() {
    replace_stopped_waiter(false).await;
}

async fn replace_stopped_waiter(ended_event: bool) {
    let (h, stage, owner) = admit_owner_at_cap().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    h.backend.end_delegated(&owner, DescendantState::Stopped);
    let waiter = replace_reviewer(&h, &stage, lead).await;
    assert_eq!(h.backend.paused_agents(), [owner.clone(), waiter.clone()]);
    h.backend.end_delegated(&waiter, DescendantState::Stopped);
    if ended_event {
        tokio::time::timeout(
            Duration::from_secs(5),
            executor::on_reviewer_ended(&h.ctx, &waiter),
        )
        .await
        .expect("terminal waiter removal must finish")
        .unwrap();
    }

    let successor = replace_reviewer(&h, &stage, lead).await;
    assert_eq!(
        h.backend.paused_agents(),
        [owner, waiter, successor.clone()]
    );
    assert_eq!(notes_for(&h, &successor).len(), 1);
}

async fn admit_owner_at_cap() -> (Harness, StageRun, AetherAgentId) {
    let mut config = Config::default();
    config.limits.max_parallel_agents = 1;
    let h = Harness::with_config(config).await;
    adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    assert_eq!(h.backend.paused_agents(), std::slice::from_ref(&owner));
    let waiting = lead_waiting(lead, 42);
    crate::review_rounds::handle(&h, &waiting).await;
    assert_eq!(h.backend.resumed_agents(), std::slice::from_ref(&owner));
    let started = AetherEvent {
        seq: 43,
        kind: EventKind::AgentStarted { turn: 2 },
        ..waiting
    };
    crate::review_rounds::handle(&h, &started).await;
    (h, stage, owner)
}

fn lead_waiting(lead: &AetherAgentId, seq: u64) -> AetherEvent {
    AetherEvent {
        seq,
        at: archon_core::now(),
        agent: Some(lead.clone()),
        task: None,
        parent: None,
        run: None,
        kind: EventKind::AgentWaiting { idle: false },
    }
}

async fn replace_reviewer(h: &Harness, stage: &StageRun, lead: &AetherAgentId) -> AetherAgentId {
    let (agent, refusal) = tokio::time::timeout(
        Duration::from_secs(5),
        admit_reviewer(h, stage, lead, REVIEW_MODEL),
    )
    .await
    .expect("replacement admission must finish");
    assert_ne!(&agent, lead);
    assert_eq!(refusal, None, "terminal owner needs a replacement");
    agent
}

#[tokio::test]
async fn a_delayed_inbox_fail_transfers_to_a_completed_successor() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let first = change(&workspace);
    let fail = failing_verdict(
        &first["commit"],
        None,
        json!([blocking_finding("dropped record")]),
        None,
    );
    h.backend.end_delegated(&owner, DescendantState::Stopped);
    let msg = format!("REVIEW VERDICT: {fail}");
    executor::reviewer_message(&h.ctx, lead, &owner, 7, &msg)
        .await
        .unwrap();
    let id = format!("{owner}:1");
    assert!(notes_for(&h, lead).join(" ").contains(&id));
    let next = h.backend.delegate(lead, REVIEW_MODEL);
    let fixed = change(&workspace);
    h.backend
        .complete_delegated(&next, passing_verdict(&fixed["commit"], None, vec![id]));
    let admission = executor::on_reviewer_created(&h.ctx, &stage, lead, &next, None)
        .await
        .unwrap();
    assert_eq!(admission, None);
    submit_round(&h, lead, "ship", ship_with(fixed, pass_by(&[next]))).await;
}

#[tokio::test]
async fn an_escalated_successor_can_verify_its_terminal_owners_findings() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let first = change(&workspace);
    let request = json!({"model":SECOND_REVIEW_MODEL,"focus":"boundary check","reason":"risk"});
    let fail = failing_verdict(
        &first["commit"],
        None,
        json!([blocking_finding("drops rows")]),
        Some(request),
    );
    submit_round(&h, &owner, "fail", fail.clone()).await;
    h.backend.complete_delegated(&owner, fail);
    let next = h.backend.delegate(lead, SECOND_REVIEW_MODEL);
    let model = SECOND_REVIEW_MODEL.parse().unwrap();
    h.ctx
        .store
        .lock()
        .await
        .record_delegation_event(&next, lead, &model, 10)
        .unwrap();
    let fixed = change(&workspace);
    let id = format!("{owner}:1");
    let pass = passing_verdict(&fixed["commit"], None, vec![id.clone()]);
    let early = submit_verdict(&h, &next, "pass", Some(pass.clone()))
        .await
        .unwrap_err();
    assert!(early.to_string().contains("admission pending"), "{early}");
    assert_eq!(
        executor::on_reviewer_created(&h.ctx, &stage, lead, &next, Some(&model))
            .await
            .unwrap(),
        None
    );
    let note = notes_for(&h, &next).join(" ");
    assert!(
        note.contains(&id) && note.contains("boundary check"),
        "{note}"
    );
    submit_round(&h, &next, "pass", pass.clone()).await;
    h.backend.complete_delegated(&next, pass);
    submit_round(&h, lead, "ship", ship_with(fixed, pass_by(&[owner, next]))).await;
}

#[tokio::test]
async fn a_journaled_owner_fail_can_be_named_beside_its_successor() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let first = change(&workspace);
    let fail = failing_verdict(
        &first["commit"],
        None,
        json!([blocking_finding("drops rows")]),
        None,
    );
    submit_round(&h, &owner, "fail", fail).await;
    h.backend
        .complete_delegated(&owner, json!({"summary":"unclear"}));
    let (next, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let fixed = change(&workspace);
    h.backend.complete_delegated(
        &next,
        passing_verdict(&fixed["commit"], None, vec![format!("{owner}:1")]),
    );
    submit_round(&h, lead, "ship", ship_with(fixed, pass_by(&[owner, next]))).await;
}
