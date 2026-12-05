use super::*;

async fn retry(h: &Harness, item: &QueueItem) -> StageRun {
    h.settle_running(|_| StageOutcome::Failed {
        error: "ESCALATE: the lead needs help".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    crate::capped_retry::retried(h, item, false).await
}

#[tokio::test]
async fn retry_keeps_the_requested_second_review() {
    let (h, _gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let ship = change(&workspace);
    let mut pass = passing_verdict(&ship["commit"], None, vec![]);
    pass["escalate"] =
        json!({"model":SECOND_REVIEW_MODEL,"reason":"risk","focus":"independent coverage"});
    submit_round(&h, &r1, "needs second review", pass.clone()).await;
    h.backend.complete_delegated(&r1, pass);
    executor::reviewer_settled(&h.ctx, lead, &r1).await.unwrap();
    let outcome = finish_with_ship(ship.clone(), Some(pass_by(std::slice::from_ref(&r1))));
    let StageOutcome::Completed { structured, .. } = outcome.clone() else {
        unreachable!()
    };
    let before = submit_verdict(&h, lead, "ship", structured).await;
    assert!(before.is_err(), "{before:?}");
    retry(&h, &item).await;
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Succeeded { .. }),
        "retry accepted only R1"
    );
}

#[tokio::test]
async fn a_strict_retry_admits_the_requested_second_reviewer() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::capped_retry::strict_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&stage.run).unwrap().workspace;
    let ship = change(&workspace);
    let pass = passing_verdict(&ship["commit"], None, vec![]);

    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let mut request = pass.clone();
    request["escalate"] =
        json!({"model":SECOND_REVIEW_MODEL,"focus":"runtime","reason":"high risk"});
    submit_round(&h, &r1, "requested second review", request.clone()).await;
    h.backend.complete_delegated(&r1, request);
    executor::reviewer_settled(&h.ctx, lead, &r1).await.unwrap();

    let next = retry(&h, &item).await;
    let lead = next.aether_agent.as_ref().unwrap();
    let (r2, refusal) = admit_reviewer(&h, &next, lead, SECOND_REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    submit_round(&h, &r2, "second whole read passed", pass.clone()).await;
    h.backend.complete_delegated(&r2, pass);
    executor::reviewer_settled(&h.ctx, lead, &r2).await.unwrap();

    let outcome = finish_with_ship(ship, Some(pass_by(&[r1, r2])));
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert!(gh.created().1.contains("REVIEW: pass"));
}

#[tokio::test]
async fn retry_keeps_the_verified_delta() {
    let (h, _gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let initial = change(&workspace);
    let fail = failing_verdict(
        &initial["commit"],
        None,
        json!([blocking_finding("missing check")]),
        None,
    );
    submit_round(&h, &r1, "initial fail", fail).await;
    let fixed = change(&workspace);
    let pass = passing_verdict(
        &fixed["commit"],
        initial["commit"].as_str(),
        vec![format!("{r1}:1")],
    );
    submit_round(&h, &r1, "verified", pass.clone()).await;
    h.backend.complete_delegated(&r1, pass);
    executor::reviewer_settled(&h.ctx, lead, &r1).await.unwrap();
    let outcome = finish_with_ship(fixed, Some(pass_by(std::slice::from_ref(&r1))));
    let StageOutcome::Completed { structured, .. } = outcome.clone() else {
        unreachable!()
    };
    let before = submit_verdict(&h, lead, "ship", structured.clone()).await;
    assert!(matches!(before, Ok(Reply::Ok)), "{before:?}");
    let next = retry(&h, &item).await;
    let after = submit_verdict(&h, next.aether_agent.as_ref().unwrap(), "ship", structured).await;
    assert!(
        matches!(after, Ok(Reply::Ok)),
        "retry refused previously accepted owner pass: {after:?}"
    );
}

#[tokio::test]
async fn terminal_fail_keeps_findings_added_on_the_same_head() {
    let (h, gh, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let mut last = change(&workspace);
    for i in 0..3 {
        if i > 0 {
            last = change(&workspace);
        }
        submit_round(
            &h,
            &r1,
            "failure",
            failing_verdict(
                &last["commit"],
                None,
                json!([blocking_finding("first issue")]),
                None,
            ),
        )
        .await;
    }
    let amended_report = failing_verdict(
        &last["commit"],
        None,
        json!([
            blocking_finding("first issue"),
            blocking_finding("severe new regression")
        ]),
        None,
    );
    h.backend.complete_delegated(&r1, amended_report);
    let outcome = finish_with_ship(last, None);
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    let body = gh.created().1;
    assert!(
        body.contains("severe new regression") && body.contains("open blocking findings: 2"),
        "{body}"
    );
}

#[tokio::test]
async fn a_worker_cannot_supply_the_missing_strict_review() {
    let h = Harness::new().await;
    let _gh = FakeGh::install(&h);
    let item = crate::capped_retry::strict_item(&h).await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.as_ref().unwrap();
    let workspace = h.ctx.store.lock().await.run(&stage.run).unwrap().workspace;
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let worker = h.backend.delegate_as(lead, REVIEW_MODEL, "worker");
    let ship = change(&workspace);
    let pass = passing_verdict(&ship["commit"], None, vec![]);
    h.backend.complete_delegated(&r1, pass.clone());
    h.backend.complete_delegated(&worker, pass);
    let outcome = finish_with_ship(
        ship,
        Some(json!({"review":{"verdict":"pass","reviewers":["agt_unknown"]}})),
    );
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    assert!(
        !matches!(h.state(&item.id).await, QueueState::Succeeded { .. }),
        "worker {worker} supplied the strict pass"
    );
}

#[tokio::test]
async fn a_whole_read_can_correct_a_discarded_delta() {
    let (h, _gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let fork = crate::common::git(&workspace, &["rev-parse", "HEAD"]);
    let first = change(&workspace);
    submit_round(
        &h,
        &r1,
        "whole",
        passing_verdict(&first["commit"], Some(&fork), vec![]),
    )
    .await;
    std::fs::write(workspace.join("change.txt"), "amended content").unwrap();
    crate::common::git(&workspace, &["add", "change.txt"]);
    crate::common::git(&workspace, &["commit", "--amend", "--no-edit"]);
    let amended = crate::common::delivery::record(&workspace);
    submit_round(
        &h,
        &r1,
        "first delta",
        passing_verdict(&amended["commit"], first["commit"].as_str(), vec![]),
    )
    .await;
    let whole = passing_verdict(&amended["commit"], Some(&fork), vec![]);
    submit_round(&h, &r1, "fresh whole-change read", whole.clone()).await;
    h.backend.complete_delegated(&r1, whole);
    let outcome = finish_with_ship(amended, Some(pass_by(&[r1])));
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(
        matches!(state, QueueState::Succeeded { .. }),
        "whole read after discarded delta was refused: {state:?}"
    );
}

#[tokio::test]
async fn unreadable_retry_retains_the_previous_open_list() {
    let (h, gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let ship = change(&workspace);
    let fail = failing_verdict(
        &ship["commit"],
        None,
        json!([blocking_finding("must retain prior open issue")]),
        None,
    );
    submit_round(&h, &r1, "failure", fail.clone()).await;
    h.backend.complete_delegated(&r1, fail);
    executor::reviewer_settled(&h.ctx, lead, &r1).await.unwrap();
    let next = retry(&h, &item).await;
    let (r2, _) =
        admit_reviewer(&h, &next, next.aether_agent.as_ref().unwrap(), REVIEW_MODEL).await;
    for _ in 0..2 {
        assert!(submit_verdict(&h, &r2, "???", None).await.is_err());
    }
    h.backend.end_delegated(&r2, DescendantState::Stopped);
    let outcome = finish_with_ship(ship, None);
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    let body = gh.created().1;
    assert!(
        body.contains("open blocking findings: 1") && body.contains("must retain prior open issue"),
        "{body}"
    );
}

#[tokio::test]
async fn a_whole_read_on_retry_still_owes_the_original_finding() {
    for forget_owner in [false, true] {
        retry_with_open_finding(forget_owner).await;
    }
}

async fn retry_with_open_finding(forget_owner: bool) {
    let (h, _gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let ship = change(&workspace);
    let fail = failing_verdict(
        &ship["commit"],
        None,
        json!([blocking_finding("must retain prior open issue")]),
        None,
    );
    submit_round(&h, &r1, "failure", fail.clone()).await;
    h.backend.complete_delegated(&r1, fail);
    executor::reviewer_settled(&h.ctx, lead, &r1).await.unwrap();
    let next = retry(&h, &item).await;
    if forget_owner {
        h.backend.forget_delegated(&r1);
    }
    let (r2, _) =
        admit_reviewer(&h, &next, next.aether_agent.as_ref().unwrap(), REVIEW_MODEL).await;
    let pass = passing_verdict(&ship["commit"], None, vec![]);
    submit_round(&h, &r2, "whole diff looks clean", pass.clone()).await;
    h.backend.complete_delegated(&r2, pass);
    let outcome = finish_with_ship(ship, Some(pass_by(&[r2])));
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    assert!(
        !matches!(h.state(&item.id).await, QueueState::Succeeded { .. }),
        "the original finding was left open"
    );
}

#[tokio::test]
async fn replacement_requires_the_owner_verified_fix_to_remain_on_the_branch() {
    for keep_fix in [true, false] {
        replace_reviewer_after_fix(keep_fix).await;
    }
}

async fn replace_reviewer_after_fix(keep_fix: bool) {
    let (h, _gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let initial = change(&workspace);
    let findings = json!([blocking_finding("missing check")]);
    let fail = failing_verdict(&initial["commit"], None, findings, None);
    submit_round(&h, &r1, "failure", fail).await;
    let fixed = change(&workspace);
    let pass = passing_verdict(
        &fixed["commit"],
        initial["commit"].as_str(),
        vec![format!("{r1}:1")],
    );
    submit_round(&h, &r1, "verified fix", pass).await;
    let unable = json!({"verdict":"unable","reason":"tools failed during final check"});
    assert!(
        submit_verdict(&h, &r1, "unable", Some(unable.clone()))
            .await
            .is_err()
    );
    h.backend.complete_delegated(&r1, unable);
    executor::reviewer_settled(&h.ctx, lead, &r1).await.unwrap();
    let (r2, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    let delivered = if keep_fix {
        fixed
    } else {
        crate::common::git(
            &workspace,
            &["reset", "--hard", initial["commit"].as_str().unwrap()],
        );
        initial
    };
    let pass2 = passing_verdict(&delivered["commit"], None, vec![]);
    let round = submit_verdict(&h, &r2, "whole review passed", Some(pass2.clone())).await;
    if keep_fix {
        assert!(matches!(round, Ok(Reply::Ok)), "{round:?}");
    } else {
        let error = round.unwrap_err().to_string();
        assert!(error.contains(&format!("{r1}:1")), "{error}");
    }
    h.backend.complete_delegated(&r2, pass2);
    let outcome = finish_with_ship(delivered, Some(pass_by(&[r2])));
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    assert_eq!(
        matches!(h.state(&item.id).await, QueueState::Succeeded { .. }),
        keep_fix
    );
}

#[tokio::test]
async fn fallback_counts_the_second_reviewers_updated_terminal_list() {
    let (h, gh, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (first, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let mut ship = change(&workspace);
    let mut blocking = failing_verdict(
        &ship["commit"],
        None,
        json!([blocking_finding("primary issue")]),
        Some(json!({"model":SECOND_REVIEW_MODEL,"reason":"risk","focus":"other component"})),
    );
    submit_round(&h, &first, "failure", blocking.clone()).await;
    let (second, refused) = admit_reviewer(&h, &stage, lead, SECOND_REVIEW_MODEL).await;
    assert_eq!(refused, None);
    for _ in 1..3 {
        ship = change(&workspace);
        blocking = failing_verdict(
            &ship["commit"],
            None,
            json!([blocking_finding("primary issue")]),
            None,
        );
        submit_round(&h, &first, "failure", blocking.clone()).await;
    }
    h.backend.complete_delegated(&first, blocking);
    let fail = failing_verdict(
        &ship["commit"],
        None,
        json!([blocking_finding("secondary issue")]),
        None,
    );
    submit_round(&h, &second, "failure", fail).await;
    let final_fail = failing_verdict(
        &ship["commit"],
        None,
        json!([
            blocking_finding("secondary issue"),
            blocking_finding("secondary terminal regression")
        ]),
        None,
    );
    h.backend.complete_delegated(&second, final_fail);
    let outcome = finish_with_ship(
        ship,
        Some(json!({"review":{"verdict":"pass","reviewers":["agt_unknown"]}})),
    );
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    let body = gh.created().1;
    assert!(
        body.contains("open blocking findings: 3")
            && body.contains("secondary terminal regression"),
        "{body}"
    );
}

#[tokio::test]
async fn same_head_correction_keeps_the_stated_id() {
    let (h, _gh, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (reviewer, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let initial = change(&workspace);
    let id = format!("{reviewer}:1");
    for (title, correction) in [
        ("missing validation", false),
        ("missing range validation", true),
    ] {
        let mut finding = blocking_finding(title);
        if correction {
            finding["id"] = json!(id);
        }
        let verdict = failing_verdict(&initial["commit"], None, json!([finding]), None);
        submit_round(&h, &reviewer, "fail", verdict).await;
    }
    let fix = change(&workspace);
    let confirmed = passing_verdict(&fix["commit"], initial["commit"].as_str(), vec![id]);
    submit_round(&h, &reviewer, "verified the reported issue", confirmed).await;
}

#[tokio::test]
async fn a_review_before_the_request_cannot_supply_an_escalation() {
    let (h, _gh, item, first, workspace) = setup_shipping_adaptive().await;
    let lead = first.aether_agent.as_ref().unwrap();
    let (earlier, refusal) = admit_reviewer(&h, &first, lead, SECOND_REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let ship = change(&workspace);
    let mut pass = passing_verdict(&ship["commit"], None, vec![]);
    submit_round(&h, &earlier, "whole read", pass.clone()).await;
    h.backend.complete_delegated(&earlier, pass.clone());
    executor::reviewer_settled(&h.ctx, lead, &earlier)
        .await
        .unwrap();

    let second = retry(&h, &item).await;
    let lead = second.aether_agent.as_ref().unwrap();
    let (primary, refusal) = admit_reviewer(&h, &second, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    pass["escalate"] =
        json!({"model":SECOND_REVIEW_MODEL,"reason":"risk","focus":"additional review"});
    submit_round(&h, &primary, "requested second review", pass.clone()).await;
    h.backend.complete_delegated(&primary, pass);
    executor::reviewer_settled(&h.ctx, lead, &primary)
        .await
        .unwrap();
    let final_stage = retry(&h, &item).await;
    let structured = ship_with(ship, pass_by(&[earlier, primary]));
    let result = submit_verdict(
        &h,
        final_stage.aether_agent.as_ref().unwrap(),
        "ship",
        Some(structured),
    )
    .await;
    assert!(result.is_err(), "{result:?}");
}

#[tokio::test]
async fn strict_terminal_loss_allows_the_remaining_read_and_accounts_for_both_slots() {
    let h = Harness::new().await;
    FakeGh::install(&h);
    crate::capped_retry::strict_item(&h).await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.as_ref().unwrap();
    let workspace = h.ctx.store.lock().await.run(&stage.run).unwrap().workspace;
    let ship = change(&workspace);
    let (first, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    h.backend
        .complete_delegated(&first, json!({"summary":"unclear"}));
    executor::reviewer_settled(&h.ctx, lead, &first)
        .await
        .unwrap();
    let (second, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    h.backend
        .complete_delegated(&second, passing_verdict(&ship["commit"], None, vec![]));
    executor::reviewer_settled(&h.ctx, lead, &second)
        .await
        .unwrap();
    let incomplete = json!({"review":{"verdict":"incomplete","reviewers":[first,second]}});
    submit_round(&h, lead, "incomplete", ship_with(ship, incomplete)).await;
}
