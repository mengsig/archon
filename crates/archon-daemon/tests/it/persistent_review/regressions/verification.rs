use archon_core::error::ArchonError;

use super::*;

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
