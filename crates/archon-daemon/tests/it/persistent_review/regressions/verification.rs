use archon_core::error::ArchonError;

use super::*;

#[tokio::test]
async fn terminal_blockers_without_a_verdict_hold_the_earlier_live_pass() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let ship = change(&workspace);
    let pass = passing_verdict(&ship["commit"], None, vec![]);
    submit_round(&h, &owner, "pass", pass).await;
    let terminal = json!({"findings": [blocking_finding("observed a failing check")]});
    h.backend.complete_delegated(&owner, terminal);
    let record = ship_with(ship, pass_by(std::slice::from_ref(&owner)));
    let error = submit_verdict(&h, lead, "ship", Some(record))
        .await
        .unwrap_err();
    assert!(error.to_string().contains(owner.as_str()), "{error}");
    assert!(
        notes_for(&h, lead)
            .iter()
            .any(|note| note.contains("replacement"))
    );
}

#[tokio::test]
async fn invalid_journaled_finding_id_names_the_record_to_repair() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let ship = change(&workspace);
    report_blocker(&h, lead, &owner, &ship).await;
    let key = archon_core::run::review_tally_key(&stage.id);
    let mut journal: Value = serde_json::from_str(&h.kv(&key).await.unwrap()).unwrap();
    let ids = journal["reports"][0]["finding_ids"].as_array_mut().unwrap();
    assert_eq!(ids.as_slice(), [json!(format!("{owner}:1"))]);
    ids[0] = json!("");
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &journal.to_string())
        .unwrap();

    let record = ship_with(ship, pass_by(std::slice::from_ref(&owner)));
    let error = submit_verdict(&h, lead, "ship", Some(record))
        .await
        .unwrap_err();
    let reason = error.to_string();
    assert!(reason.contains(&key), "{reason}");
    assert!(
        reason.contains(owner.as_str()) && reason.contains("nonempty ID"),
        "{reason}"
    );
}

#[tokio::test]
async fn same_head_restatement_keeps_the_owners_finding_id() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let first = change(&workspace);
    report_blocker(&h, lead, &owner, &first).await;

    let id = format!("{owner}:1");
    let mut finding = blocking_finding("bounds check is missing before indexing");
    finding["id"] = json!(id);
    let clarified = failing_verdict(&first["commit"], None, json!([finding]), None);
    submit_round(&h, &owner, "clarified the same finding", clarified).await;
    let notes = notes_for(&h, lead);
    let latest = notes.last().unwrap();
    assert!(latest.contains(&format!("{id}: bounds check")), "{latest}");
    assert!(!latest.contains(&format!("{owner}:2")), "{latest}");

    let fixed = change(&workspace);
    let pass = passing_verdict(&fixed["commit"], first["commit"].as_str(), vec![id]);
    submit_round(&h, &owner, "verified the bounds check", pass.clone()).await;
    h.backend.complete_delegated(&owner, pass);
    let record = ship_with(fixed, pass_by(&[owner]));
    let accepted = submit_verdict(&h, lead, "ship", Some(record)).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
}

#[tokio::test]
async fn named_result_lookup_is_retried_on_the_next_submission() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let ship = change(&workspace);
    let (reviewer, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let pass = passing_verdict(&ship["commit"], None, vec![]);
    h.backend.complete_delegated(&reviewer, pass);
    let record = ship_with(ship, pass_by(&[reviewer]));
    h.backend
        .fail_next_outcome(ArchonError::Forbidden("result is inaccessible".into()));

    let first = submit_verdict(&h, lead, "ship", Some(record.clone())).await;
    let error = first.expect_err("one submission must use one result snapshot");
    assert!(
        error.to_string().contains("result is inaccessible"),
        "{error}"
    );

    let retry = submit_verdict(&h, lead, "ship", Some(record)).await;
    assert!(matches!(retry, Ok(Reply::Ok)), "{retry:?}");
}

#[tokio::test]
async fn omitted_result_lookup_is_retried_on_the_next_submission() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let ship = change(&workspace);
    let (named, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let pass = passing_verdict(&ship["commit"], None, vec![]);
    h.backend.complete_delegated(&named, pass.clone());
    executor::reviewer_settled(&h.ctx, lead, &named)
        .await
        .unwrap();
    let omitted = h.backend.delegate(lead, REVIEW_MODEL);
    h.backend.complete_delegated(&omitted, pass);
    let record = ship_with(ship, pass_by(&[named]));
    h.backend
        .fail_next_outcome(ArchonError::Forbidden("result is inaccessible".into()));

    let first = submit_verdict(&h, lead, "ship", Some(record.clone())).await;
    let error = first.expect_err("an omitted result could fail the head");
    let why = error.to_string();
    assert!(
        why.contains(omitted.as_str()) && why.contains("result is inaccessible"),
        "{why}"
    );

    let retry = submit_verdict(&h, lead, "ship", Some(record)).await;
    assert!(matches!(retry, Ok(Reply::Ok)), "{retry:?}");
}

#[tokio::test]
async fn retry_cannot_use_a_secondary_that_finished_before_the_request() {
    let (h, _, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (primary, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let earlier = h.backend.delegate(lead, SECOND_REVIEW_MODEL);
    let ship = change(&workspace);
    let mut pass = passing_verdict(&ship["commit"], None, vec![]);
    h.backend.complete_delegated(&earlier, pass.clone());
    pass["escalate"] =
        json!({"model":SECOND_REVIEW_MODEL,"reason":"risk","focus":"additional review"});
    submit_round(&h, &primary, "request a new review", pass.clone()).await;
    h.backend.complete_delegated(&primary, pass);
    executor::reviewer_settled(&h.ctx, lead, &primary)
        .await
        .unwrap();
    let next = retry_after_escalation(&h, &item).await;
    let record = ship_with(ship, pass_by(&[primary, earlier]));
    let result = submit_verdict(
        &h,
        next.aether_agent.as_ref().unwrap(),
        "ship",
        Some(record),
    )
    .await;
    let error = result.expect_err("the already completed review predates the request");
    assert!(
        error.to_string().contains("requested escalation"),
        "{error}"
    );
}

async fn retry_after_escalation(h: &Harness, item: &QueueItem) -> StageRun {
    h.settle_running(|_| StageOutcome::Failed {
        error: "ESCALATE: the lead needs help".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let next = crate::capped_retry::retried(h, item, false).await;
    assert!(next.aether_agent.is_some());
    assert!(!next.state.is_terminal());
    next
}

async fn report_blocker(
    h: &Harness,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    ship: &Value,
) -> Value {
    let fail = failing_verdict(
        &ship["commit"],
        None,
        json!([blocking_finding("missing boundary check")]),
        None,
    );
    submit_round(h, reviewer, "found a blocker", fail.clone()).await;
    assert!(
        notes_for(h, lead)
            .iter()
            .any(|note| note.contains("missing boundary check"))
    );
    assert_ne!(lead, reviewer);
    fail
}

#[tokio::test]
async fn cold_incomplete_delivery_uses_the_original_confirmation() {
    for (legacy, discarded) in [(false, true), (true, true), (true, false)] {
        cold_incomplete_delivery(legacy, discarded).await;
    }
}

async fn cold_incomplete_delivery(legacy: bool, discarded: bool) {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::capped_retry::strict_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&stage.run).unwrap().workspace;
    let (initial, fixed, id) = verify_blocker_fix(&h, &stage, &workspace).await;
    let next = retry_after_escalation(&h, &item).await;
    assert_ne!(stage.run, next.run);
    let run = h.ctx.store.lock().await.run(&next.run).unwrap();
    assert_eq!(run.workspace, workspace);
    check_saved_confirmation(&h, &stage, &id, &fixed["commit"], legacy).await;
    let proposed = if discarded {
        crate::common::git(
            &workspace,
            &["reset", "--hard", initial["commit"].as_str().unwrap()],
        );
        initial
    } else {
        change(&workspace)
    };
    let summary = settle_incomplete_after_two_stops(&h, &next, proposed).await;
    for result in [summary, gh.created().1] {
        assert!(result.contains("REVIEW: incomplete"), "{result}");
        assert_eq!(result.contains(&id), discarded, "{result}");
        assert_eq!(
            result.contains("missing boundary check"),
            discarded,
            "{result}"
        );
    }
}

async fn verify_blocker_fix(
    h: &Harness,
    stage: &StageRun,
    workspace: &std::path::Path,
) -> (Value, Value, String) {
    let lead = stage.aether_agent.as_ref().unwrap();
    let initial = change(workspace);
    let (owner, refused) = admit_reviewer(h, stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    report_blocker(h, lead, &owner, &initial).await;
    let id = format!("{owner}:1");
    let fixed = change(workspace);
    assert_ne!(initial["commit"], fixed["commit"]);
    let verified = passing_verdict(
        &fixed["commit"],
        initial["commit"].as_str(),
        vec![id.clone()],
    );
    submit_round(h, &owner, "verified", verified.clone()).await;
    h.backend.complete_delegated(&owner, verified);
    executor::reviewer_settled(&h.ctx, lead, &owner)
        .await
        .unwrap();
    (initial, fixed, id)
}

async fn check_saved_confirmation(
    h: &Harness,
    stage: &StageRun,
    id: &str,
    fix: &Value,
    legacy: bool,
) {
    let mut store = h.ctx.store.lock().await;
    let mut settled = store.stage_run(&stage.id).unwrap();
    let finding = &mut settled.structured.as_mut().unwrap()["review_rounds"]["findings"][id];
    assert_eq!(finding["resolved_in"]["stage"], stage.id.as_str());
    assert_eq!(finding["resolved_head"], *fix);
    if legacy {
        finding.as_object_mut().unwrap().remove("resolved_head");
        store.upsert_stage_run(&settled).unwrap();
    }
}

async fn settle_incomplete_after_two_stops(
    h: &Harness,
    next: &StageRun,
    proposed: Value,
) -> String {
    let lead = next.aether_agent.as_ref().unwrap();
    let mut reviewers = Vec::new();
    for _ in 0..2 {
        let (reviewer, refused) = admit_reviewer(h, next, lead, REVIEW_MODEL).await;
        assert_eq!(refused, None);
        h.backend.end_delegated(&reviewer, DescendantState::Stopped);
        executor::on_reviewer_ended(&h.ctx, &reviewer)
            .await
            .unwrap();
        reviewers.push(reviewer);
    }
    assert_ne!(reviewers[0], reviewers[1]);
    let record = ship_with(
        proposed,
        json!({"review":{"verdict":"incomplete","reviewers":reviewers}}),
    );
    submit_round(h, lead, "ship", record.clone()).await;
    h.settle_running(|_| StageOutcome::Completed {
        summary: "committed".into(),
        structured: Some(record.clone()),
    })
    .await;
    let RunState::Succeeded { summary } = h.ctx.store.lock().await.run(&next.run).unwrap().state
    else {
        panic!("expected incomplete delivery to succeed");
    };
    summary
}

#[tokio::test]
async fn retry_keeps_a_forgotten_owners_journaled_failure_in_the_review() {
    let (h, _, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let ship = change(&workspace);
    let fail = report_blocker(&h, lead, &owner, &ship).await;
    h.backend.complete_delegated(&owner, fail);
    executor::reviewer_settled(&h.ctx, lead, &owner)
        .await
        .unwrap();
    let next = retry_after_escalation(&h, &item).await;
    h.backend.forget_delegated(&owner);

    let next_lead = next.aether_agent.as_ref().unwrap();
    let (reviewer, refused) = admit_reviewer(&h, &next, next_lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let pass = passing_verdict(&ship["commit"], None, vec![]);
    h.backend.complete_delegated(&reviewer, pass);
    let record = ship_with(ship, pass_by(&[reviewer]));
    let result = submit_verdict(&h, next_lead, "ship", Some(record)).await;
    let error = result.expect_err("forgetting the owner cannot erase its issue");
    assert!(
        error
            .to_string()
            .contains(&format!("Open blocking finding IDs: {owner}:1")),
        "{error}"
    );
}

#[tokio::test]
async fn retry_reopens_a_blocker_after_the_owners_verified_fix_is_discarded() {
    let (h, _, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let failed = change(&workspace);
    report_blocker(&h, lead, &owner, &failed).await;
    let fixed = change(&workspace);
    let confirmed = passing_verdict(
        &fixed["commit"],
        failed["commit"].as_str(),
        vec![format!("{owner}:1")],
    );
    submit_round(&h, &owner, "verified the fix", confirmed.clone()).await;
    h.backend.complete_delegated(&owner, confirmed);
    executor::reviewer_settled(&h.ctx, lead, &owner)
        .await
        .unwrap();
    let next = retry_after_escalation(&h, &item).await;
    crate::common::git(
        &workspace,
        &["reset", "--hard", failed["commit"].as_str().unwrap()],
    );
    std::fs::write(workspace.join("replacement.txt"), "different change").unwrap();
    crate::common::git(&workspace, &["add", "replacement.txt"]);
    let ship = change(&workspace);
    assert_ne!(fixed["commit"], ship["commit"]);
    let next_lead = next.aether_agent.as_ref().unwrap();
    let (reviewer, refused) = admit_reviewer(&h, &next, next_lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    h.backend
        .complete_delegated(&reviewer, passing_verdict(&ship["commit"], None, vec![]));
    for reviewers in [vec![reviewer.clone()], vec![owner.clone(), reviewer]] {
        let record = ship_with(ship.clone(), pass_by(&reviewers));
        let result = submit_verdict(&h, next_lead, "ship", Some(record)).await;
        let error = result.expect_err("the owner's verified fix is no longer on the branch");
        assert!(
            error
                .to_string()
                .contains(&format!("Open blocking finding IDs: {owner}:1")),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_named_owners_discarded_fix_still_leaves_its_blocker_open() {
    let (h, gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let failed = change(&workspace);
    report_blocker(&h, lead, &owner, &failed).await;
    let fixed = change(&workspace);
    let confirmed = passing_verdict(
        &fixed["commit"],
        failed["commit"].as_str(),
        vec![format!("{owner}:1")],
    );
    submit_round(&h, &owner, "verified the fix", confirmed.clone()).await;
    h.backend.complete_delegated(&owner, confirmed);
    executor::reviewer_settled(&h.ctx, lead, &owner)
        .await
        .unwrap();
    crate::common::git(
        &workspace,
        &["reset", "--hard", failed["commit"].as_str().unwrap()],
    );
    std::fs::write(workspace.join("replacement.txt"), "different change").unwrap();
    crate::common::git(&workspace, &["add", "replacement.txt"]);
    let ship = change(&workspace);
    assert_ne!(fixed["commit"], ship["commit"]);
    let second = h.backend.delegate(lead, REVIEW_MODEL);
    h.backend
        .complete_delegated(&second, passing_verdict(&ship["commit"], None, vec![]));

    let outcome = finish_with_ship(ship, Some(pass_by(&[owner, second])));
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    for note in [delivered_summary(&h, &item).await, gh.created().1] {
        assert!(
            note.contains("REVIEW: incomplete: round cap (3 rounds)"),
            "{note}"
        );
        assert!(note.contains("open blocking findings: 1"), "{note}");
        assert!(note.contains("missing boundary check"), "{note}");
    }
}

#[tokio::test]
async fn a_replayed_head_keeps_other_finding_ids_and_does_not_accept_supplied_recorded_ids() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let first = change(&workspace);
    report_blocker(&h, lead, &owner, &first).await;
    let second = change(&workspace);
    let next = blocking_finding("second boundary check");
    let second_fail = failing_verdict(
        &second["commit"],
        first["commit"].as_str(),
        json!([next]),
        None,
    );
    submit_round(&h, &owner, "found another blocker", second_fail).await;
    let mut extra = blocking_finding("third boundary check");
    extra["recorded_id"] = json!(format!("{owner}:2"));
    let earlier_fail = failing_verdict(&first["commit"], None, json!([extra]), None);
    submit_round(&h, &owner, "updated my first review", earlier_fail).await;

    let latest = notes_for(&h, lead).pop().unwrap();
    assert!(
        latest.contains(&format!("{owner}:1: missing boundary check")),
        "{latest}"
    );
    assert!(
        latest.contains(&format!("{owner}:2: second boundary check")),
        "{latest}"
    );
    assert!(
        latest.contains(&format!("{owner}:3: third boundary check")),
        "{latest}"
    );
}

#[tokio::test]
async fn replacement_confirmations_must_read_past_the_failed_head() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let ship = change(&workspace);
    report_blocker(&h, lead, &owner, &ship).await;
    h.backend.end_delegated(&owner, DescendantState::Stopped);
    let (successor, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let id = format!("{owner}:1");
    let same_head = passing_verdict(&ship["commit"], None, vec![id.clone()]);
    h.backend.complete_delegated(&successor, same_head);
    let claimed = ship_with(ship, pass_by(&[successor]));
    let error = submit_verdict(&h, lead, "ship", Some(claimed))
        .await
        .unwrap_err();
    let why = error.to_string();
    assert!(why.contains(&id), "{why}");
    assert!(why.contains("fix"), "{why}");
}

#[tokio::test]
async fn a_terminal_unreadable_review_keeps_one_slot_for_a_replacement() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let ship = change(&workspace);
    let (owner, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    h.backend
        .complete_delegated(&owner, json!({"explanation": "no readable review"}));
    executor::reviewer_settled(&h.ctx, lead, &owner)
        .await
        .unwrap();
    assert!(notes_for(&h, &owner).is_empty());
    let notes = notes_for(&h, lead);
    assert!(
        notes
            .iter()
            .any(|n| n.contains("unreadable verdict") && n.contains("replacement")),
        "{notes:?}"
    );
    assert!(notes.iter().all(|n| !n.contains("incomplete")), "{notes:?}");

    let claimed = ship_with(ship, json!({"review": {"verdict": "incomplete"}}));
    let error = submit_verdict(&h, lead, "ship", Some(claimed))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("cap"), "{error}");
}

#[tokio::test]
async fn retry_requires_all_journaled_blockers_when_the_owner_listing_is_lost() {
    let (h, _, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let first = change(&workspace);
    report_blocker(&h, lead, &owner, &first).await;
    let last = change(&workspace);
    let another = failing_verdict(
        &last["commit"],
        first["commit"].as_str(),
        json!([blocking_finding("missing edge validation")]),
        None,
    );
    submit_round(&h, &owner, "found an additional blocker", another.clone()).await;
    h.backend.complete_delegated(&owner, another);
    executor::reviewer_settled(&h.ctx, lead, &owner)
        .await
        .unwrap();
    let next = retry_after_escalation(&h, &item).await;
    h.backend.forget_delegated(&owner);

    let next_lead = next.aether_agent.as_ref().unwrap();
    let (reviewer, refused) = admit_reviewer(&h, &next, next_lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let ship = change(&workspace);
    h.backend
        .complete_delegated(&reviewer, passing_verdict(&ship["commit"], None, vec![]));
    let claimed = ship_with(ship, pass_by(&[reviewer]));
    let error = submit_verdict(&h, next_lead, "ship", Some(claimed))
        .await
        .unwrap_err();
    let why = error.to_string();
    let listed = why.split_once("Open blocking finding IDs: ").expect(&why).1;
    let ids: std::collections::BTreeSet<_> =
        listed.split('.').next().unwrap().split(", ").collect();
    let first = format!("{owner}:1");
    let second = format!("{owner}:2");
    assert_eq!(
        ids,
        [first.as_str(), second.as_str()].into_iter().collect(),
        "{why}"
    );
}

#[tokio::test]
async fn a_retry_cannot_credit_a_pass_withdrawn_at_completion() {
    let (h, _, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let ship = change(&workspace);
    submit_round(
        &h,
        &owner,
        "pass",
        passing_verdict(&ship["commit"], None, vec![]),
    )
    .await;
    h.backend.complete_delegated(
        &owner,
        json!({"findings":[blocking_finding("data is lost")]}),
    );
    let claim = ship_with(ship, pass_by(&[owner]));
    assert!(
        submit_verdict(&h, lead, "ship", Some(claim.clone()))
            .await
            .is_err()
    );
    let next = retry_after_escalation(&h, &item).await;
    assert!(
        submit_verdict(&h, next.aether_agent.as_ref().unwrap(), "ship", Some(claim))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_lost_incomplete_round_still_holds_its_head_on_retry() {
    let (h, _, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let ship = change(&workspace);
    let incomplete = json!({"verdict":"incomplete","head":ship["commit"],"findings":[]});
    submit_round(&h, &owner, "incomplete", incomplete.clone()).await;
    h.backend.complete_delegated(&owner, incomplete);
    executor::reviewer_settled(&h.ctx, lead, &owner)
        .await
        .unwrap();
    let next = retry_after_escalation(&h, &item).await;
    h.backend.forget_delegated(&owner);
    let lead = next.aether_agent.as_ref().unwrap();
    let (reader, refusal) = admit_reviewer(&h, &next, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    h.backend
        .complete_delegated(&reader, passing_verdict(&ship["commit"], None, vec![]));
    let why = submit_verdict(&h, lead, "ship", Some(ship_with(ship, pass_by(&[reader]))))
        .await
        .unwrap_err();
    assert!(why.to_string().contains(owner.as_str()), "{why}");
}

#[tokio::test]
async fn a_discarded_resolution_reopens_in_live_intake_and_handoff() {
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let failed = change(&workspace);
    report_blocker(&h, lead, &owner, &failed).await;
    let fixed = change(&workspace);
    let id = format!("{owner}:1");
    let verified = passing_verdict(
        &fixed["commit"],
        failed["commit"].as_str(),
        vec![id.clone()],
    );
    submit_round(&h, &owner, "verified", verified.clone()).await;
    crate::common::git(
        &workspace,
        &["reset", "--hard", failed["commit"].as_str().unwrap()],
    );
    let bare = passing_verdict(&failed["commit"], None, vec![]);
    let why = submit_verdict(&h, &owner, "pass", Some(bare))
        .await
        .unwrap_err();
    assert!(why.to_string().contains(&id), "{why}");
    h.backend.complete_delegated(&owner, verified);
    let (successor, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    assert!(notes_for(&h, &successor).join(" ").contains(&id));
}
