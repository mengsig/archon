use super::*;

/// ACCEPTED_WITH_RECOMMENDATIONS never triggers a fix cycle and records
/// recommendations on the PR body without forcing a draft PR.
#[tokio::test]
async fn recommendations_never_trigger_fix_cycle_and_land_on_pr_body() {
    let h = Harness::with_config(Config::default()).await;
    let marker = h.dir.path().join("checked-head");
    let command = format!("git rev-parse HEAD > '{}'", marker.display());
    crate::fast_check_gate::fast_check(&h, &command).await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    let h1 = commit_file(
        &run.workspace,
        "src/lib.rs",
        "pub fn ok() -> bool { true }\n",
        "feat",
    );
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &reviewer,
        role_outcome(
            "code_reviewer",
            "ACCEPTED_WITH_RECOMMENDATIONS",
            h1["commit"].as_str().unwrap(),
            None,
            json!([{"id": "REC-1", "blocking": false, "location": "src/lib.rs:1", "summary": "add doc comment"}]),
            json!([]),
            json!(["src/lib.rs"]),
        ),
    );
    executor::reviewer_settled(&h.ctx, &lead, &reviewer)
        .await
        .unwrap();
    assert!(
        h.backend.messages().is_empty(),
        "recommendations must never send a fix-cycle notification: {:?}",
        h.backend.messages()
    );

    let precheck = Request::SubmitVerdict {
        caller: Some(lead.clone()),
        restating: false,
        summary: "Done.".into(),
        structured: Some(h1.clone()),
    };
    assert!(matches!(
        crate::verdict_restatement::forwarded_reply(&h, &lead, precheck)
            .await
            .unwrap(),
        Reply::Ok
    ));
    let state = crate::fast_check_gate::settled(&h, &item.id, h1.clone()).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert_eq!(
        std::fs::read_to_string(marker).unwrap().trim(),
        h1["commit"].as_str().unwrap()
    );
    assert!(
        !gh.is_draft(1),
        "recommendations alone must open a ready PR, not draft"
    );
    let (_, body) = gh.pr_labels(1);
    assert!(
        body.contains("REC-1") && body.contains("add doc comment"),
        "recommendations must be recorded on the PR body: {body}"
    );
}

/// Role selection honours review-level minimums (`none`=0, `standard`>=1, `strict`>=2
/// across vendors when available) and the code-reviewer rule (required for code,
/// optional for docs-only).
#[tokio::test]
async fn code_needs_a_code_reviewer() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    let h1 = commit_file(&run.workspace, "src/lib.rs", "pub fn x() {}\n", "code");
    let qa = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &qa,
        role_outcome(
            "qa",
            "ACCEPTED",
            h1["commit"].as_str().unwrap(),
            None,
            json!([]),
            json!([]),
            json!([]),
        ),
    );
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(h1.clone()),
    })
    .await;
    h.dispatch().await;
    assert_eq!(
        gh.count("pr create"),
        0,
        "code change without code_reviewer must not ship"
    );
    let settled = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    let unverified = settled.structured.as_ref().unwrap()["review"]["unverified"]
        .as_str()
        .expect("review refusal recorded");
    assert!(
        unverified.contains("code_reviewer"),
        "refusal must cite code_reviewer rule: {unverified}"
    );
}

#[tokio::test]
async fn qa_can_accept_docs_alone() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    let h1 = commit_file(&run.workspace, "docs/guide.md", "# Guide\n", "docs");
    let qa = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &qa,
        role_outcome(
            "qa",
            "ACCEPTED",
            h1["commit"].as_str().unwrap(),
            None,
            json!([]),
            json!([]),
            json!(["docs/guide.md"]),
        ),
    );
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Docs updated.".into(),
        structured: Some(h1.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert_eq!(gh.count("pr create"), 1);
}

#[tokio::test]
async fn strict_accepts_independent_vendors() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    let h1 = commit_file(
        &run.workspace,
        "src/lib.rs",
        "pub fn strict() {}\n",
        "strict",
    );
    // Only 1 role (same vendor) -> refused if settled now.
    let cr = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &cr,
        role_outcome(
            "code_reviewer",
            "ACCEPTED",
            h1["commit"].as_str().unwrap(),
            None,
            json!([]),
            json!([]),
            json!(["src/lib.rs"]),
        ),
    );
    // Add a second role on the OTHER vendor -> strict passes!
    let tester = h.backend.delegate(&lead, MODEL);
    h.backend.complete_delegated_with(
        &tester,
        role_outcome(
            "tester",
            "ACCEPTED",
            h1["commit"].as_str().unwrap(),
            None,
            json!([]),
            json!([]),
            json!(["src/lib.rs"]),
        ),
    );
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Strict verified.".into(),
        structured: Some(h1.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert_eq!(gh.count("pr create"), 1);
}

#[tokio::test]
async fn review_none_ships_without_reviewers() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::None).await;
    let run = h.run(&item.id).await;
    let h1 = commit_file(&run.workspace, "src/lib.rs", "pub fn none() {}\n", "none");
    h.settle_running(|_| StageOutcome::Completed {
        summary: "No review owed.".into(),
        structured: Some(h1.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert_eq!(gh.count("pr create"), 1);
}

/// Only blocking roles re-check when a fix does not touch accepted roles' scopes;
/// acceptance IS invalidated when a fix touches an accepted role's scope materially.
#[tokio::test]
async fn untouched_tester_scope_keeps_its_acceptance() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    let h1 = commit_file(
        &run.workspace,
        "src/core.rs",
        "pub fn a() -> u8 { 0 }\n",
        "h1",
    );
    let cr = h.backend.delegate(&lead, REVIEW_MODEL);
    let tester = h.backend.delegate(&lead, MODEL);
    h.backend.complete_delegated_with(
        &cr,
        role_outcome(
            "code_reviewer",
            "BLOCKED",
            h1["commit"].as_str().unwrap(),
            None,
            json!([{"id": "CR-1", "blocking": true, "location": "src/core.rs:1", "summary": "returns 0"}]),
            json!([]),
            json!(["src/core.rs"]),
        ),
    );
    h.backend.complete_delegated_with(
        &tester,
        role_outcome(
            "tester",
            "ACCEPTED",
            h1["commit"].as_str().unwrap(),
            None,
            json!([]),
            json!([]),
            json!(["src/api.rs"]),
        ),
    );
    executor::reviewer_settled(&h.ctx, &lead, &cr)
        .await
        .unwrap();
    executor::reviewer_settled(&h.ctx, &lead, &tester)
        .await
        .unwrap();

    // Fix touches ONLY src/core.rs.
    let h2 = commit_file(
        &run.workspace,
        "src/core.rs",
        "pub fn a() -> u8 { 1 }\n",
        "h2",
    );
    let cr2 = h.backend.delegate(&lead, REVIEW_MODEL);
    let extra = h.backend.delegate(&lead, MODEL);
    let children = h.ctx.backend.descendants(&lead).await.unwrap();
    // Only 1 role (code_reviewer) needs re-check; spawning a 2nd reviewer for head 2 is refused.
    assert!(
        executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &cr2, &children, 2)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        executor::adaptive_reviewer_slot(&h.ctx, &stage, &lead, &extra, &children, 2)
            .await
            .unwrap()
            .is_some(),
        "only blocking roles should re-check on head 2"
    );
    h.backend.complete_delegated_with(
        &cr2,
        role_outcome(
            "code_reviewer",
            "ACCEPTED",
            h2["commit"].as_str().unwrap(),
            Some(h1["commit"].as_str().unwrap()),
            json!([]),
            json!([{"id": "CR-1", "resolved": true, "evidence": "returns 1"}]),
            json!(["src/core.rs"]),
        ),
    );
    // Cancel the unused extra agent before finishing.
    h.backend.stop_delegated(
        &extra,
        StageOutcome::Cancelled {
            reason: Some("not needed".into()),
        },
    );
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Fixed CR-1.".into(),
        structured: Some(h2.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert_eq!(gh.count("pr create"), 1);
}

#[tokio::test]
async fn changed_tester_scope_needs_another_read() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    let h1 = commit_file(
        &run.workspace,
        "src/api.rs",
        "pub fn api() -> u8 { 0 }\n",
        "h1",
    );
    let cr = h.backend.delegate(&lead, REVIEW_MODEL);
    let tester = h.backend.delegate(&lead, MODEL);
    h.backend.complete_delegated_with(
        &cr,
        role_outcome(
            "code_reviewer",
            "BLOCKED",
            h1["commit"].as_str().unwrap(),
            None,
            json!([{"id": "CR-2", "blocking": true, "location": "src/api.rs:1", "summary": "bad"}]),
            json!([]),
            json!(["src/api.rs"]),
        ),
    );
    h.backend.complete_delegated_with(
        &tester,
        role_outcome(
            "tester",
            "ACCEPTED",
            h1["commit"].as_str().unwrap(),
            None,
            json!([]),
            json!([]),
            json!(["src/api.rs"]),
        ),
    );

    // Fix modifies src/api.rs, materially touching tester's scope.
    let h2 = commit_file(
        &run.workspace,
        "src/api.rs",
        "pub fn api() -> u8 { 2 }\n",
        "h2",
    );
    let cr2 = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &cr2,
        role_outcome(
            "code_reviewer",
            "ACCEPTED",
            h2["commit"].as_str().unwrap(),
            Some(h1["commit"].as_str().unwrap()),
            json!([]),
            json!([{"id": "CR-2", "resolved": true, "evidence": "returns 2"}]),
            json!(["src/api.rs"]),
        ),
    );
    // Settling without re-checking invalidated tester must be refused!
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Fixed CR-2.".into(),
        structured: Some(h2.clone()),
    })
    .await;
    h.dispatch().await;
    assert_eq!(
        gh.count("pr create"),
        0,
        "invalidated tester must block shipping"
    );
    let settled = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    let unverified = settled.structured.as_ref().unwrap()["review"]["unverified"]
        .as_str()
        .expect("review refusal recorded");
    assert!(
        unverified.contains("tester"),
        "refusal should name invalidated role: {unverified}"
    );
}

#[tokio::test]
async fn initial_review_of_only_the_last_commit_cannot_ship() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let first = commit_file(
        &run.workspace,
        "first.rs",
        "fn first() {}",
        "unreviewed work",
    );
    let last = commit_file(&run.workspace, "second.rs", "fn second() {}", "last commit");
    let reader = h.backend.delegate(&lead_agent(&stage), MODEL);
    h.backend.complete_delegated_with(
        &reader,
        role_outcome(
            "code_reviewer",
            "ACCEPTED",
            last["commit"].as_str().unwrap(),
            first["commit"].as_str(),
            json!([]),
            json!([]),
            json!([]),
        ),
    );
    h.settle_running(|_| StageOutcome::Completed {
        summary: "reviewed delta".into(),
        structured: Some(last.clone()),
    })
    .await;
    h.dispatch().await;
    assert_eq!(gh.count("pr create"), 0);
    let settled = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert!(settled.structured.unwrap()["review"]["unverified"].is_string());
}
