use super::*;

#[tokio::test]
async fn terminal_owner_is_replaced_and_the_fix_passes_precheck_on_first_submit() {
    let (h, gh, item, stage, work) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let initial = change(&work);
    let (owner, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let fail = failing_verdict(
        &initial["commit"], None, json!([blocking_finding("unchecked input")]), None,
    );
    h.backend.complete_delegated(&owner, fail);
    executor::reviewer_settled(&h.ctx, lead, &owner).await.unwrap();
    let fixed = change(&work);
    let id = format!("{owner}:1");
    let bad = ship_with(fixed.clone(), pass_by(std::slice::from_ref(&owner)));
    assert!(submit_verdict(&h, lead, "ship", Some(bad)).await.is_err());

    let (replacement, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None, "terminal owner needs a replacement");
    let notes = notes_for(&h, &replacement);
    assert!(notes.iter().any(|n| n.contains(&id)
        && n.contains(initial["commit"].as_str().unwrap())
        && n.contains(fixed["commit"].as_str().unwrap())), "{notes:?}");
    let pass = passing_verdict(&fixed["commit"], initial["commit"].as_str(), vec![id]);
    submit_round(&h, &replacement, "pass", pass.clone()).await;
    h.backend.complete_delegated(&replacement, pass);
    executor::reviewer_settled(&h.ctx, lead, &replacement).await.unwrap();
    let record = ship_with(fixed, pass_by(&[owner, replacement]));
    let precheck = submit_verdict(&h, lead, "ship", Some(record.clone())).await;
    assert!(matches!(precheck, Ok(Reply::Ok)), "{precheck:?}");
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Verified the fix.".into(), structured: Some(record.clone()),
    }).await;
    assert!(delivered_summary(&h, &item).await.contains("REVIEW: pass"));
    assert!(gh.created().1.contains("REVIEW: pass"));
}
