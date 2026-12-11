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

/// The #622 merge-review probe: a review Archon's policy voided (here one run above the
/// effort cap) is no outage. Its only reviewer voided, a failed lead delivers nothing.
#[tokio::test]
async fn a_policy_voided_review_never_delivers_unreviewed() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let built = commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let head = built["commit"].as_str().unwrap();
    let over_cap = h.backend.delegate(&lead, REVIEW_MODEL);
    let marker = format!("link_over_cap_{over_cap}");
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&marker, "x_high:high")
        .unwrap();
    let accepted = role_outcome(
        "code_reviewer",
        "ACCEPTED",
        head,
        None,
        json!([]),
        json!([]),
        json!(["src/lib.rs"]),
    );
    h.backend.complete_delegated_with(&over_cap, accepted);
    h.settle_running(|_| StageOutcome::Failed {
        error: "bailing out because my subagent died unexpectedly".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Succeeded { .. }),
        "a voided review delivered the change unreviewed: {state:?}"
    );
    assert_eq!(gh.count("pr create"), 0, "nothing is delivered");
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
}

/// The #622 re-review probe: a reviewer that stopped above the effort cap, read before the
/// watchdog ever marked it (as at a reconnect), is voided, not an outage that delivers.
#[tokio::test]
async fn a_stopped_over_cap_reviewer_read_before_the_watchdog_never_delivers() {
    let mut config = Config::default();
    config.models.max_effort = Some(archon_core::model::Effort::High);
    let h = roles_harness_with(config).await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let lead = lead_agent(&h.running().await.remove(0));
    commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend
        .set_delegated_effort(&reviewer, archon_core::model::Effort::XHigh);
    h.backend.stop_delegated(
        &reviewer,
        StageOutcome::Failed {
            error: "provider HTTP 503 upstream timeout".into(),
            infra: true,
        },
    );
    h.settle_running(|_| StageOutcome::Failed {
        error: "bailing out because my subagent died unexpectedly".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Succeeded { .. }),
        "an over-cap reviewer's stop delivered the change unreviewed: {state:?}"
    );
    assert_eq!(gh.count("pr create"), 0, "nothing is delivered");
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    assert_eq!(
        h.kv(&format!("link_over_cap_{reviewer}")).await.as_deref(),
        Some("x_high:high")
    );
}

/// The #622 re-review probe: a result that contradicts itself while claiming a blocker
/// (a structured acceptance under a BLOCKED verdict line) is no outage: it stays owed.
#[tokio::test]
async fn a_contradictory_result_claiming_a_blocker_never_delivers() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let lead = lead_agent(&h.running().await.remove(0));
    let built = commit_file(&run.workspace, "src/lib.rs", "pub fn ok() {}\n", "work");
    let head = built["commit"].as_str().unwrap();
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    let StageOutcome::Completed { structured, .. } = role_outcome(
        "code_reviewer",
        "ACCEPTED",
        head,
        None,
        json!([]),
        json!([]),
        json!(["src/lib.rs"]),
    ) else {
        unreachable!("a role outcome is completed");
    };
    let contradictory = StageOutcome::Completed {
        summary: "VERDICT: BLOCKED\nThe change loses data.\nVERDICT: ACCEPTED".into(),
        structured,
    };
    h.backend.complete_delegated_with(&reviewer, contradictory);
    h.settle_running(|_| StageOutcome::Failed {
        error: "bailing out because my subagent died unexpectedly".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Succeeded { .. }),
        "a contradictory blocker delivered the change unreviewed: {state:?}"
    );
    assert_eq!(gh.count("pr create"), 0, "nothing is delivered");
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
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
