use super::*;

/// Baseline switch: `[review] strategy = "legacy"` still runs the old gate, and
/// in-flight runs without a stored strategy still settle under legacy after upgrading
/// to default `"roles"`.
#[tokio::test]
async fn legacy_knob_and_inflight_legacy_runs_settle_under_old_gate() {
    // 1. Explicit `strategy = "legacy"` runs the legacy gate.
    let mut legacy_cfg = Config::default();
    legacy_cfg.review.strategy = ReviewStrategy::Legacy;
    legacy_cfg.review.auto_repair = false;
    legacy_cfg.learning.explore_rate = 0.0;
    let h = Harness::with_config(legacy_cfg).await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let req = h.backend.requests()[0].clone();
    assert!(
        req.instructions.contains("VERDICT: PASS"),
        "legacy strategy must render legacy contract"
    );
    assert!(
        !req.instructions
            .contains("VERDICT: ACCEPTED_WITH_RECOMMENDATIONS"),
        "legacy strategy must not render role contract"
    );
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let h1 = commit_file(
        &run.workspace,
        "src/lib.rs",
        "pub fn legacy() {}\n",
        "legacy",
    );
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated(
        &reviewer,
        json!({"verdict": "pass", "head": h1["commit"], "findings": []}),
    );
    let mut ship = h1.clone();
    ship["review"] = json!({"verdict": "pass", "reviewers": [reviewer.as_str()]});
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Legacy pass.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert_eq!(gh.count("pr create"), 1);
}

/// An earlier reviewer the watchdog found over the effort cap anchors nothing in the
/// settled pick: the fresh reviewer that replaced it still carries the review.
#[tokio::test]
async fn an_over_cap_earlier_reviewer_does_not_strand_its_replacement() {
    let mut legacy_cfg = Config::default();
    legacy_cfg.review.strategy = ReviewStrategy::Legacy;
    legacy_cfg.review.auto_repair = false;
    legacy_cfg.learning.explore_rate = 0.0;
    let h = Harness::with_config(legacy_cfg).await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let h1 = commit_file(&run.workspace, "src/lib.rs", "pub fn v() {}\n", "change");
    let pass = json!({"verdict": "pass", "head": h1["commit"], "findings": []});
    let over_cap = h.backend.delegate(&lead, REVIEW_MODEL);
    let marker = format!("link_over_cap_{over_cap}");
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&marker, "x_high:high")
        .unwrap();
    h.backend.complete_delegated(&over_cap, pass.clone());
    let fresh = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated(&fresh, pass);
    let mut ship = h1.clone();
    ship["review"] = json!({"verdict": "pass", "reviewers": [fresh.as_str()]});
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Pass by the replacement.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert_eq!(gh.count("pr create"), 1);
    let settled = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    let review = &settled.structured.as_ref().unwrap()["review"];
    assert!(
        review["unverified"].is_null(),
        "the replacement was refused: {review}"
    );
    assert_eq!(review["reviewers"], json!([fresh.as_str()]));
}

#[tokio::test]
async fn a_pre_strategy_manifest_keeps_the_legacy_gate_after_restart() {
    // Simulate a run whose frozen manifest and stored spawn predate review strategies.
    //    restarting under default `strategy = "roles"`: it MUST still settle under legacy!
    let mut h2 = Harness::new().await;
    let gh2 = FakeGh::install(&h2);
    let item2 = enqueue_adaptive(&h2, ReviewLevel::Standard).await;
    let run2 = h2.run(&item2.id).await;
    let stage2 = h2.running().await.remove(0);
    {
        let mut store = h2.ctx.store.lock().await;
        let manifest = h2
            .ctx
            .paths
            .data_dir
            .join("pipeline-runs")
            .join(run2.id.as_str())
            .join("adaptive/pipeline.toml");
        let frozen = std::fs::read_to_string(&manifest).unwrap();
        assert!(frozen.contains("review_strategy = \"legacy\""));
        std::fs::write(manifest, frozen.replace("review_strategy = \"legacy\"", "")).unwrap();
        let spawn_key = format!("spawn_request:{}", stage2.id);
        let raw = store.kv_get(&spawn_key).unwrap().unwrap();
        let mut spawn: Value = serde_json::from_str(&raw).unwrap();
        spawn.as_object_mut().unwrap().remove("review_strategy");
        store.kv_set(&spawn_key, &spawn.to_string()).unwrap();
    }
    let mut upgraded = roles_config();
    upgraded.github.binary = h2.ctx.config.github.binary.clone();
    h2.restart_with(upgraded);
    archon_daemon::executor::recover(&h2.ctx).await.unwrap();
    let lead2 = lead_agent(&stage2);
    let commit2 = commit_file(
        &run2.workspace,
        "src/lib.rs",
        "pub fn inflight() {}\n",
        "inflight",
    );
    let rev2 = h2.backend.delegate(&lead2, REVIEW_MODEL);
    h2.backend.complete_delegated(
        &rev2,
        json!({"verdict": "pass", "head": commit2["commit"], "findings": []}),
    );
    let mut ship2 = commit2.clone();
    ship2["review"] = json!({"verdict": "pass", "reviewers": [rev2.as_str()]});
    h2.settle_running(|_| StageOutcome::Completed {
        summary: "In-flight legacy pass.".into(),
        structured: Some(ship2.clone()),
    })
    .await;
    h2.dispatch().await;
    assert!(
        matches!(h2.state(&item2.id).await, QueueState::Succeeded { .. }),
        "in-flight legacy run must still settle after upgrading to default roles strategy: {:?}",
        h2.state(&item2.id).await
    );
    assert_eq!(gh2.count("pr create"), 1);
}

/// A role reviewer that finished with no record is asked once more for it,
/// in the role record's exact shape naming its role, and its lead is told to
/// wait; one that again gives none is not asked a third time.
#[tokio::test]
async fn a_role_reviewer_without_a_record_is_asked_once_more_for_it() {
    let h = roles_harness().await;
    enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    let recordless = StageOutcome::Completed {
        summary: "I read the change and it looks fine.".into(),
        structured: None,
    };
    h.backend
        .complete_delegated_with(&reviewer, recordless.clone());
    executor::reviewer_settled(&h.ctx, &lead, &reviewer)
        .await
        .unwrap();
    let asked = h.backend.reopens();
    assert_eq!(asked.len(), 1, "{asked:?}");
    let (woken, text, _) = &asked[0];
    assert_eq!(woken, &reviewer);
    assert!(
        text.contains("\"role\": \"code_reviewer\"") && text.contains("VERDICT: <that outcome>"),
        "{text}"
    );
    let told = h.backend.messages();
    let waits = format!("asked reviewer {reviewer} once more");
    assert!(
        told.iter()
            .any(|(to, note)| to == &lead && note.contains(&waits)),
        "{told:?}"
    );
    h.backend.complete_delegated_with(&reviewer, recordless);
    executor::reviewer_settled(&h.ctx, &lead, &reviewer)
        .await
        .unwrap();
    assert_eq!(h.backend.reopens().len(), 1, "asked once only");
}
