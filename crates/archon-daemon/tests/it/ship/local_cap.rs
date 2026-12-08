use super::*;
use archon_core::protocol::{Clearable, TiersPatch};
use archon_core::run::{RunState, StageState};
use archon_pipeline::review::CapFindings;

#[derive(Clone, Copy)]
enum Delivery {
    Fresh,
    Recorded,
    LegacySuccess,
}

#[tokio::test]
async fn local_cap_delivers_the_branch_with_its_findings_and_refuses_merge() {
    for (pipeline, delivery) in [
        ("adaptive", Delivery::Fresh),
        ("direct", Delivery::Fresh),
        ("adaptive", Delivery::Recorded),
        ("direct", Delivery::LegacySuccess),
    ] {
        check_local_cap(pipeline, delivery).await;
    }
}

async fn check_local_cap(pipeline: &str, delivery: Delivery) {
    let (mut h, gh) = delivering().await;
    let base = git(&h.repo, &["rev-parse", "main"]);
    let fast_check = match delivery {
        Delivery::Fresh => Clearable::default(),
        _ => Clearable::Set("true".into()),
    };
    update_repo(
        &h,
        RepoPatch {
            ship: Some(ShipMode::Local),
            grant_merge: Some(true),
            tiers: TiersPatch {
                fast_check,
                ..TiersPatch::default()
            },
            ..RepoPatch::default()
        },
    )
    .await;
    let item = enqueue(&h, pipeline, asking(ReviewLevel::Standard))
        .await
        .unwrap();
    h.dispatch().await;
    let run = h.run(&item.id).await;
    let built = capped_review(&h, &run, true, &["loses unacknowledged writes".into()]).await;
    let head = built["commit"].as_str().unwrap().to_owned();
    match delivery {
        Delivery::Fresh => settle_with(&h, built).await,
        _ => {
            seed_old_delivery(&h, &run, built, &head, delivery).await;
            if matches!(delivery, Delivery::Recorded) {
                h.restart();
                executor::recover(&h.ctx).await.unwrap();
                h.dispatch().await;
            }
        }
    }
    assert_local_cap(&h, &item, &head, delivery).await;
    assert_eq!(git(&h.repo, &["rev-parse", "main"]), base);
    assert_eq!(git(&h.repo, &["rev-parse", &run.branch]), head);
    assert_eq!(pushed(&origin_of(&h), &run.branch), None);
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

async fn seed_old_delivery(
    h: &Harness,
    run: &PipelineRun,
    built: Value,
    head: &str,
    delivery: Delivery,
) {
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Changed it".into(),
        structured: Some(built.clone()),
    })
    .await;
    let mut store = h.ctx.store.lock().await;
    let mut run = store.run(&run.id).unwrap();
    assert!(
        !run.state.is_terminal(),
        "the delivery waits for its fast check"
    );
    let mut stage = store.stage_runs(&run.id).unwrap().pop().unwrap();
    assert_eq!(stage.state, StageState::Completed);
    stage.structured.as_mut().unwrap()["local_commit"] = head.into();
    store.upsert_stage_run(&stage).unwrap();
    let recorded = json!({"outcome": "shipped", "commit": head});
    store
        .kv_set(&format!("ship:{}", run.id), &recorded.to_string())
        .unwrap();
    if matches!(delivery, Delivery::LegacySuccess) {
        let summary = format!("SHIPPED: commit {head} on the run branch");
        run.shipped = true;
        let now = archon_core::now();
        run.finish(
            RunState::Succeeded {
                summary: summary.clone(),
            },
            now,
        )
        .unwrap();
        let state = QueueState::Succeeded {
            run: run.id.clone(),
            summary,
        };
        store.finish_run(&run, state, now).unwrap();
    }
}

async fn assert_local_cap(h: &Harness, item: &QueueItem, head: &str, delivery: Delivery) {
    let legacy = matches!(delivery, Delivery::LegacySuccess);
    let summary = succeeded(h, item).await;
    assert!(
        summary.contains(&format!("SHIPPED: commit {head} on the run branch")),
        "{summary}"
    );
    assert!(h.run(&item.id).await.shipped);
    assert!(h.notices(NotificationKind::Blocker).await.is_empty());
    let stage = h.stages(&item.id).await.pop().unwrap();
    let data = stage.structured.as_ref().unwrap();
    if !legacy {
        assert!(
            summary.contains("REVIEW: capped: Review cap reached"),
            "{summary}"
        );
        assert!(summary.contains("loses unacknowledged writes"), "{summary}");
    }
    let cap = CapFindings::read(Some(data)).expect("the cap findings are kept");
    assert!(!cap.before_cap);
    assert!(
        cap.blockers
            .iter()
            .any(|blocker| blocker.contains("loses unacknowledged writes"))
    );
    assert_eq!(data["local_commit"], head);
    let error = h
        .orchestrator(crate::operator_merge::request_merge(item))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("open review blockers"),
        "{error}"
    );
    assert!(crate::operator_merge::merges(h, item).await.is_empty());
}
