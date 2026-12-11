use super::*;

/// Infra-only review history + committed head + clean tree -> delivered with
/// outage note, whatever arbitrary text the lead failed with.
#[tokio::test]
async fn infra_only_history_with_committed_head_delivers_with_note() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    let h1 = commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.stop_delegated(
        &reviewer,
        StageOutcome::Failed {
            error: "provider HTTP 503 upstream timeout".into(),
            infra: true,
        },
    );

    // Lead fails with arbitrary text that does NOT match any `delivery::reported` prefix!
    h.settle_running(|_| StageOutcome::Failed {
        error: "bailing out because my subagent died unexpectedly".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!(
            "infra-only history + committed head must deliver with note: {:?}",
            h.state(&item.id).await
        );
    };
    assert!(
        summary.contains("Review could not be completed")
            && summary.contains("delivered unreviewed"),
        "summary must carry outage note: {summary}"
    );
    assert_eq!(
        pushed(&origin_of(&h), &run.branch).as_deref(),
        h1["commit"].as_str()
    );
    assert_eq!(gh.count("pr create"), 1);
    assert!(!gh.is_draft(1));
}

/// An accepted head whose fix touched the accepted scope, with a re-check that ended
/// only in an outage, delivers with a note naming the accepted and final heads.
#[tokio::test]
async fn accepted_head_with_an_outage_recheck_delivers_with_note() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let first = commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let first = first["commit"].as_str().unwrap().to_owned();
    let cr = h.backend.delegate(&lead, MODEL);
    let accepted = role_outcome(
        "code_reviewer",
        "ACCEPTED",
        &first,
        None,
        json!([]),
        json!([]),
        json!(["src/lib.rs"]),
    );
    h.backend.complete_delegated_with(&cr, accepted);
    executor::reviewer_settled(&h.ctx, &lead, &cr)
        .await
        .unwrap();
    let fixed = commit_file(
        &run.workspace,
        "src/lib.rs",
        "pub fn ok() -> u8 { 1 }\n",
        "fix",
    );
    let recheck = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.stop_delegated(
        &recheck,
        StageOutcome::Cancelled {
            reason: Some("reviewer infrastructure".into()),
        },
    );
    h.settle_running(|_| StageOutcome::Failed {
        error: "required review could not be recorded".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!("accepted work must deliver: {:?}", h.state(&item.id).await)
    };
    let fixed = fixed["commit"].as_str().unwrap();
    assert!(
        summary.contains(&format!("code_reviewer accepted {}", &first[..12]))
            && summary.contains(&format!("re-check at {}", &fixed[..12]))
            && summary.contains("delivered unreviewed"),
        "{summary}"
    );
    assert_eq!(pushed(&origin_of(&h), &run.branch).as_deref(), Some(fixed));
    assert_eq!(gh.count("pr create"), 1);
    assert!(!gh.is_draft(1));
}

/// Infra outcome + known open blocker + committed head -> draft PR listing open
/// finding IDs (known open blockers take precedence over infra-only delivery).
#[tokio::test]
async fn infra_plus_open_blocker_delivers_draft_pr() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    let h1 = commit_file(&run.workspace, "src/lib.rs", "pub fn buggy() {}\n", "work");
    let cr = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &cr,
        role_outcome(
            "code_reviewer",
            "BLOCKED",
            h1["commit"].as_str().unwrap(),
            None,
            json!([{"id": "CR-42", "blocking": true, "location": "src/lib.rs:1", "summary": "missing check"}]),
            json!([]),
            json!(["src/lib.rs"]),
        ),
    );
    let tester = h.backend.delegate(&lead, MODEL);
    h.backend.stop_delegated(
        &tester,
        StageOutcome::Failed {
            error: "sandbox crashed".into(),
            infra: true,
        },
    );

    h.settle_running(|_| StageOutcome::Failed {
        error: "tester crashed while code_reviewer had blockers".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert!(
        matches!(h.state(&item.id).await, QueueState::Succeeded { .. }),
        "infra + open blocker delivers as draft PR: {:?}",
        h.state(&item.id).await
    );
    assert!(
        gh.is_draft(1),
        "must open as draft PR when open blockers exist"
    );
    let (_, body) = gh.pr_labels(1);
    assert!(
        body.contains("CR-42"),
        "draft PR must list open finding ID: {body}"
    );
    assert_eq!(h.running().await.len(), 0, "no auto re-entry after draft");
}

/// Infra-only history with NO committed work beyond base (or dirty tree) stays Failed.
#[tokio::test]
async fn no_committed_work_stays_failed() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);

    // No commit beyond base; reviewer crashes.
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.stop_delegated(
        &reviewer,
        StageOutcome::Failed {
            error: "provider outage".into(),
            infra: true,
        },
    );
    h.settle_running(|_| StageOutcome::Failed {
        error: "reviewer died".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
    assert_eq!(gh.count("pr create"), 0);
    assert!(pushed(&origin_of(&h), &run.branch).is_none());
}

#[tokio::test]
async fn mixed_readable_and_infra_results_do_not_excuse_a_failed_lead() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Strict).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let ship = commit_file(&run.workspace, "src/lib.rs", "fn a() {}", "work");
    let cr = h.backend.delegate(&lead, MODEL);
    h.backend.complete_delegated_with(
        &cr,
        role_outcome(
            "code_reviewer",
            "ACCEPTED",
            ship["commit"].as_str().unwrap(),
            None,
            json!([]),
            json!([]),
            json!([]),
        ),
    );
    let tester = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend
        .stop_delegated(&tester, StageOutcome::Cancelled { reason: None });
    h.settle_running(|_| StageOutcome::Failed {
        error: "Reviewer infrastructure: outage".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
    assert_eq!(gh.count("pr create"), 0);
}

#[tokio::test]
async fn corrupt_item_review_records_propagate_through_outage_recovery() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    commit_file(&run.workspace, "docs/a.md", "work", "work");
    let key = review_budget_key(&item.id);
    h.ctx.store.lock().await.kv_set(&key, "{}").unwrap();
    let error = executor::stage_settled(
        &h.ctx,
        &lead,
        StageOutcome::Failed {
            error: "Reviewer infrastructure: unavailable".into(),
            infra: false,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, archon_core::error::ArchonError::Corrupt(_)),
        "{error}"
    );
    assert_eq!(h.kv(&key).await.as_deref(), Some("{}"));
    assert_eq!(gh.count("pr create"), 0);
}

/// A lead that ended in text owing its ship record is held, even with a
/// committed head and only outages in its review; when the hold runs out
/// unattended the failure is the decision's, so nothing is delivered.
#[tokio::test]
async fn a_text_end_hold_is_never_delivered_unreviewed() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.stop_delegated(
        &reviewer,
        StageOutcome::Failed {
            error: "provider HTTP 503 upstream timeout".into(),
            infra: true,
        },
    );
    h.backend
        .end_in_text(stage.aether_task.as_ref().expect("a task"));
    h.settle_running(|_| StageOutcome::Completed {
        summary: "My reviewer died; the work is committed.".into(),
        structured: None,
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Running { .. }
    ));
    assert_eq!(gh.count("pr create"), 0, "held, not delivered");

    let key = format!("text_end:{}", stage.id);
    {
        let mut store = h.ctx.store.lock().await;
        let raw = store.kv_get(&key).unwrap().expect("held");
        let mut hold: serde_json::Value = serde_json::from_str(&raw).unwrap();
        hold["decide_by"] = json!(archon_core::now() - chrono::Duration::minutes(1));
        hold["at"] = json!(archon_core::now() - chrono::Duration::minutes(31));
        store.kv_set(&key, &hold.to_string()).unwrap();
    }
    h.dispatch().await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Succeeded { .. }),
        "a held failure is not delivered: {state:?}"
    );
    assert_eq!(gh.count("pr create"), 0);
}

/// The resolution a reviewer sent on 2026-12-11: prose naming no finding.
const PROSE_RESOLUTION: &str =
    "New restack and refresh constructors clear the acceptance flag and citation.";

/// A code review accepting `head` whose only resolution is [`PROSE_RESOLUTION`].
fn malformed_accept(head: &str) -> StageOutcome {
    role_outcome(
        "code_reviewer",
        "ACCEPTED",
        head,
        None,
        json!([]),
        json!([PROSE_RESOLUTION]),
        json!(["src/lib.rs"]),
    )
}

/// The error `stage` failed with; empty when it did not fail.
async fn stage_error(h: &Harness, stage: &StageRun) -> String {
    let settled = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    match settled.state {
        archon_core::run::StageState::Failed { error } => error,
        _ => String::new(),
    }
}

/// `reviewer` ends with `outcome`, as the daemon then hears.
async fn reviewer_ends(
    h: &Harness,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    outcome: StageOutcome,
) {
    h.backend.complete_delegated_with(reviewer, outcome);
    executor::reviewer_settled(&h.ctx, lead, reviewer)
        .await
        .unwrap();
}

/// The incident: a malformed resolution is asked for once more, and when the
/// restate is malformed too the stage fails naming it; nothing ships unreviewed.
#[tokio::test]
async fn a_malformed_resolution_restated_badly_fails_the_stage() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let built = commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let head = built["commit"].as_str().unwrap().to_owned();
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);

    reviewer_ends(&h, &lead, &reviewer, malformed_accept(&head)).await;
    let asked = h.backend.reopens();
    assert_eq!(
        asked.len(),
        1,
        "the malformed record goes back once: {asked:?}"
    );
    assert!(
        asked[0].1.contains("must be a finding ID"),
        "{}",
        asked[0].1
    );
    reviewer_ends(&h, &lead, &reviewer, malformed_accept(&head)).await;
    assert_eq!(h.backend.reopens().len(), 1, "never asked twice");

    h.settle_running(|_| StageOutcome::Completed {
        summary: "Implemented and reviewed.".into(),
        structured: Some(built.clone()),
    })
    .await;
    h.dispatch().await;
    let failed = stage_error(&h, &stage).await;
    assert!(
        failed.starts_with(&format!(
            "Review record unreadable: reviewer {reviewer}: resolution"
        )) && failed.contains(PROSE_RESOLUTION),
        "the stage fails naming the reviewer and entry: {failed:?} {:?}",
        h.state(&item.id).await
    );
    assert!(
        !matches!(h.state(&item.id).await, QueueState::Succeeded { .. }),
        "an unreadable review never ships"
    );
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    assert_eq!(gh.count("pr create"), 0);
}

/// A malformed resolution restated as a readable verdict counts as the review.
#[tokio::test]
async fn a_malformed_resolution_restated_readably_ships_reviewed() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let built = commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let head = built["commit"].as_str().unwrap().to_owned();
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);

    reviewer_ends(&h, &lead, &reviewer, malformed_accept(&head)).await;
    assert_eq!(
        h.backend.reopens().len(),
        1,
        "the malformed record goes back once"
    );
    let readable = role_outcome(
        "code_reviewer",
        "ACCEPTED",
        &head,
        None,
        json!([]),
        json!([]),
        json!(["src/lib.rs"]),
    );
    reviewer_ends(&h, &lead, &reviewer, readable).await;

    let mut shipped = built.clone();
    shipped["review"] = json!({"verdict": "pass", "reviewers": [reviewer.as_str()]});
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Implemented and reviewed.".into(),
        structured: Some(shipped.clone()),
    })
    .await;
    h.dispatch().await;
    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!("a readable restate ships: {:?}", h.state(&item.id).await)
    };
    assert!(!summary.contains("delivered unreviewed"), "{summary}");
    assert_eq!(
        pushed(&origin_of(&h), &run.branch).as_deref(),
        Some(head.as_str())
    );
    assert_eq!(gh.count("pr create"), 1);
}

/// The second incident: a role result whose verdict line cannot be read never
/// ships unreviewed; once its restate is unreadable too, the stage fails.
#[tokio::test]
async fn an_unreadable_verdict_line_never_ships_unreviewed() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let built = commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let head = built["commit"].as_str().unwrap().to_owned();
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    let unreadable = StageOutcome::Completed {
        summary: "Looks good to me.\nVERDICT: SHIP IT".into(),
        structured: Some(json!({"role": "code_reviewer", "head": head, "findings": []})),
    };

    reviewer_ends(&h, &lead, &reviewer, unreadable.clone()).await;
    assert_eq!(
        h.backend.reopens().len(),
        1,
        "the unreadable record goes back once"
    );
    reviewer_ends(&h, &lead, &reviewer, unreadable).await;

    h.settle_running(|_| StageOutcome::Failed {
        error: "required review could not be recorded".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let failed = stage_error(&h, &stage).await;
    assert!(
        failed.starts_with(&format!(
            "Review record unreadable: reviewer {reviewer}: unreadable verdict line"
        )),
        "{failed:?}"
    );
    assert!(!matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    assert_eq!(gh.count("pr create"), 0);
}

/// A reviewer that says it could not run had an outage, not an unreadable record:
/// it is never asked to restate, and the outage keeps its delivery with a note.
#[tokio::test]
async fn an_unable_report_stays_an_outage() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let built = commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    let unable = StageOutcome::Completed {
        summary: "My sandbox cannot run cargo.".into(),
        structured: Some(json!({"verdict": "unable", "reason": "bwrap: cannot mount proc"})),
    };
    reviewer_ends(&h, &lead, &reviewer, unable).await;
    assert!(h.backend.reopens().is_empty(), "an outage is not restated");

    h.settle_running(|_| StageOutcome::Failed {
        error: "bailing out because my reviewer could not run".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!(
            "an outage keeps its delivery: {:?}",
            h.state(&item.id).await
        )
    };
    assert!(summary.contains("delivered unreviewed"), "{summary}");
    assert!(summary.contains("bwrap: cannot mount proc"), "{summary}");
    assert_eq!(
        pushed(&origin_of(&h), &run.branch).as_deref(),
        built["commit"].as_str()
    );
    assert_eq!(gh.count("pr create"), 1);
}

/// Another role's readable accept never stands in for an unreadable result: a
/// ship record claiming a pass is refused and the stage fails naming the tester.
#[tokio::test]
async fn an_accept_beside_an_unreadable_tester_never_ships_as_reviewed() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let built = commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let head = built["commit"].as_str().unwrap().to_owned();
    let code = h.backend.delegate(&lead, REVIEW_MODEL);
    let tester = h.backend.delegate(&lead, REVIEW_MODEL);
    let accept = role_outcome(
        "code_reviewer",
        "ACCEPTED",
        &head,
        None,
        json!([]),
        json!([]),
        json!(["src/lib.rs"]),
    );
    let malformed = role_outcome(
        "tester",
        "ACCEPTED",
        &head,
        None,
        json!([]),
        json!([PROSE_RESOLUTION]),
        json!(["src/lib.rs"]),
    );
    reviewer_ends(&h, &lead, &code, accept).await;
    reviewer_ends(&h, &lead, &tester, malformed.clone()).await;
    assert_eq!(
        h.backend.reopens().len(),
        1,
        "the tester is asked once more"
    );
    reviewer_ends(&h, &lead, &tester, malformed).await;

    let mut shipped = built.clone();
    shipped["review"] = json!({"verdict": "pass", "reviewers": [code.as_str()]});
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Implemented and reviewed.".into(),
        structured: Some(shipped.clone()),
    })
    .await;
    h.dispatch().await;
    let failed = stage_error(&h, &stage).await;
    assert!(
        failed.starts_with(&format!(
            "Review record unreadable: reviewer {tester}: resolution"
        )),
        "{failed:?} {:?}",
        h.state(&item.id).await
    );
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    assert_eq!(gh.count("pr create"), 0);
}
