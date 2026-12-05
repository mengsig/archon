use std::time::Duration;

use archon_aether::events::{AetherEvent, EventKind};

use super::*;

#[tokio::test]
async fn terminal_owner_is_replaced_and_the_fix_passes_precheck_on_first_submit() {
    completed_owner_replacement(true).await;
}

#[tokio::test]
async fn replacement_admission_counts_a_completed_result_before_its_event() {
    completed_owner_replacement(false).await;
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
    h.backend.complete_delegated(&owner, fail);
    if settled_event {
        executor::reviewer_settled(&h.ctx, lead, &owner)
            .await
            .unwrap();
    }
    let fixed = change(&work);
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
    h.backend.complete_delegated(&replacement, pass);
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
    let pass = passing_verdict(&final_head["commit"], initial["commit"].as_str(), vec![]);
    submit_round(&h, &successor, "pass", pass.clone()).await;
    h.backend.complete_delegated(&successor, pass);
    let record = ship_with(final_head, pass_by(&[owner, successor]));
    let precheck = submit_verdict(&h, lead, "ship", Some(record)).await;
    assert!(matches!(precheck, Ok(Reply::Ok)), "{precheck:?}");
}

#[tokio::test]
async fn stopped_replacement_waiter_does_not_spend_the_second_admission() {
    let mut config = Config::default();
    config.limits.max_parallel_agents = 1;
    let h = Harness::with_config(config).await;
    adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    assert_eq!(h.backend.paused_agents(), [owner.clone()]);
    let waiting = AetherEvent {
        seq: 42,
        at: archon_core::now(),
        agent: Some(lead.clone()),
        task: None,
        parent: None,
        run: None,
        kind: EventKind::AgentWaiting { idle: false },
    };
    crate::review_rounds::handle(&h, &waiting).await;
    assert_eq!(h.backend.resumed_agents(), [owner.clone()]);
    let started = AetherEvent {
        seq: 43,
        kind: EventKind::AgentStarted { turn: 2 },
        ..waiting
    };
    crate::review_rounds::handle(&h, &started).await;

    h.backend.end_delegated(&owner, DescendantState::Stopped);
    let waiter = replace_reviewer(&h, &stage, lead).await;
    assert_eq!(h.backend.paused_agents(), [owner.clone(), waiter.clone()]);
    h.backend.end_delegated(&waiter, DescendantState::Stopped);
    tokio::time::timeout(
        Duration::from_secs(5),
        executor::on_reviewer_ended(&h.ctx, &waiter),
    )
    .await
    .expect("terminal waiter removal must finish")
    .unwrap();

    let successor = replace_reviewer(&h, &stage, lead).await;
    assert_eq!(
        h.backend.paused_agents(),
        [owner, waiter, successor.clone()]
    );
    assert_eq!(notes_for(&h, &successor).len(), 1);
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
