use super::*;

#[tokio::test]
async fn deadline_waits_for_the_settlement_claim_and_honors_a_late_blocker() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.as_ref().unwrap();
    let built = change(&run.workspace);
    let claim = std::sync::Arc::new(tokio::sync::Mutex::new(()));
    let guard = claim.lock().await;
    h.ctx
        .runs
        .lock()
        .await
        .settle_claims
        .insert(stage.id.clone(), std::sync::Arc::downgrade(&claim));
    h.ctx
        .store
        .lock()
        .await
        .kv_set(
            &format!("stall_intent:{}", stage.id),
            "ESCALATE: Required review could not be counted",
        )
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        executor::stage_deadline_stopped(&h.ctx, lead, None)
            .await
            .unwrap();
        let pending = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
        assert_eq!(
            pending.state, stage.state,
            "the claim owner is still settling"
        );
        let reviewer = h.backend.delegate(lead, REVIEW_MODEL);
        h.backend.complete_delegated(
            &reviewer,
            json!({
                "head": built["commit"], "verdict": "fail",
                "findings": [common::delivery::blocker("committed work loses data")]
            }),
        );
        executor::reviewer_settled(&h.ctx, lead, &reviewer)
            .await
            .unwrap();
        drop(guard);
        executor::stage_deadline_stopped(&h.ctx, lead, None)
            .await
            .unwrap();
        h.dispatch().await;
        assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
        assert_eq!(gh.count("pr create"), 0);
        assert!(pushed(&origin_of(&h), &run.branch).is_none());
    })
    .await
    .expect("deadline settlement is bounded");
}

#[tokio::test]
async fn an_unreadable_review_tally_delivers_the_commit_and_warns_on_the_item_and_pr() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let lead = h.running().await.remove(0);
    let built = change(&run.workspace);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(
            &archon_core::run::review_tally_key(&lead.id),
            "unreadable tally",
        )
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        settle_with(&h, built.clone()),
    )
    .await
    .expect("delivery finishes");
    let summary = succeeded(&h, &item).await;
    assert_eq!(
        summary.matches("delivered unreviewed").count(),
        1,
        "{summary}"
    );
    assert_eq!(
        pushed(&origin_of(&h), &run.branch).as_deref(),
        built["commit"].as_str()
    );
    assert!(gh.pr_labels(1).1.contains("Review could not be completed"));
    let store = h.ctx.store.lock().await;
    assert!(store.run_review(&run.id).unwrap().is_none());
    let stage = store.stage_run(&lead.id).unwrap();
    assert!(
        stage
            .summary
            .unwrap()
            .starts_with("Review could not be completed")
    );
}

#[tokio::test]
async fn advancing_the_base_keeps_the_first_reviewed_head_in_the_cap() {
    for forget_first in [false, true] {
        let h = Harness::new().await;
        let gh = FakeGh::install(&h);
        let item = crate::executor::adaptive_item(&h).await;
        let run = h.run(&item.id).await;
        let lead = h.running().await.remove(0);
        let agent = lead.aether_agent.as_ref().unwrap();
        let heads: Vec<_> = (0..4).map(|_| change(&run.workspace)).collect();
        let readers: Vec<_> = (0..4)
            .map(|_| h.backend.delegate(agent, REVIEW_MODEL))
            .collect();
        let complete = |i: usize| {
            h.backend.complete_delegated(
                &readers[i],
                json!({"head":heads[i]["commit"], "verdict":"pass", "findings":[]}),
            )
        };
        complete(0);
        complete(1);
        executor::reviewer_settled(&h.ctx, agent, &readers[1])
            .await
            .unwrap();
        if forget_first {
            h.backend.forget_delegated(&readers[0]);
        }
        complete(3);
        executor::reviewer_settled(&h.ctx, agent, &readers[3])
            .await
            .unwrap();
        complete(2);
        let first = heads[0]["commit"].as_str().unwrap();
        git(&h.repo, &["merge", "--ff-only", first]);
        git(&h.repo, &["push", "origin", "main"]);
        let fourth = heads[3].clone();
        settle_with(&h, fourth).await;
        assert_eq!(gh.count("pr create"), 0);
        assert!(
            h.ctx
                .store
                .lock()
                .await
                .run_review(&run.id)
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn passing_advisories_without_issue_permission_keep_the_verified_delivery() {
    for (capped, full_body) in [(false, false), (false, true), (true, false)] {
        let h = Harness::new().await;
        let gh = FakeGh::install(&h);
        let item = crate::executor::adaptive_item(&h).await;
        let run = h.run(&item.id).await;
        let built = if full_body {
            unhostable_advisories(&h, &run).await
        } else if capped {
            capped_review(&h, &run, false, &["clarify retry timing".into()]).await
        } else {
            short_advisory(&h, &run).await
        };
        let head = built["commit"].as_str().unwrap().to_owned();
        let number = if full_body {
            gh.open(&run.branch, "main");
            gh.label_pr(7, &[], &"x".repeat(65_536));
            7
        } else {
            1
        };
        gh.deny_issue_creation();
        settle_with(&h, built).await;
        assert!(
            succeeded(&h, &item)
                .await
                .contains(&format!("/pull/{number}"))
        );
        assert!(!gh.is_draft(number));
        let queries = gh.count("api --hostname github.com --paginate repos/o/r/issues");
        assert_eq!(queries, usize::from(full_body || capped));
        if full_body {
            assert_eq!(gh.pr_labels(7).1, "x".repeat(65_536));
            assert!(gh.review_entry("issue-1").contains("clarify retry timing"));
        } else {
            assert!(gh.pr_labels(1).1.contains("clarify retry timing"));
        }
        let store = h.ctx.store.lock().await;
        assert_eq!(store.run_review(&run.id).unwrap().unwrap().head, head);
        assert!(
            store
                .kv_get(&format!("ship_retry:{}", run.id))
                .unwrap()
                .is_none()
        );
    }
}

async fn unhostable_advisories(h: &Harness, run: &PipelineRun) -> Value {
    git(
        &origin_of(h),
        &["config", "receive.hideRefs", "refs/archon/evidence/"],
    );
    let artifacts = h.ctx.paths.artifacts().join(run.item.as_str());
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::File::create(artifacts.join("previous-output"))
        .unwrap()
        .set_len(h.ctx.config.artifacts.max_item_bytes())
        .unwrap();
    let built = change(&run.workspace);
    let findings: Vec<_> = (0..50)
        .map(|i| {
            json!({"blocking":false,
        "title":format!("clarify retry timing {i} {}", "x".repeat(100))})
        })
        .collect();
    let lead = h.running().await.remove(0);
    cap_read(
        h,
        &lead,
        json!({"head":built["commit"], "verdict":"pass", "findings":findings}),
    );
    built
}

async fn short_advisory(h: &Harness, run: &PipelineRun) -> Value {
    let built = change(&run.workspace);
    let lead = h.running().await.remove(0);
    cap_read(
        h,
        &lead,
        json!({"head":built["commit"],"verdict":"pass",
        "findings":[{"blocking":false,"title":"clarify retry timing"}]}),
    );
    built
}

#[tokio::test]
async fn a_head_moved_during_publication_stays_in_draft() {
    for (during_ready, lost_reply) in [(false, false), (true, false), (true, true)] {
        let mut h = Harness::new().await;
        let gh = FakeGh::install(&h);
        let item = crate::executor::adaptive_item(&h).await;
        let run = h.run(&item.id).await;
        let built = short_advisory(&h, &run).await;
        let other = git(
            &run.workspace,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-m",
                "concurrent writer",
            ],
        );
        git(
            &run.workspace,
            &[
                "push",
                origin_of(&h).to_str().unwrap(),
                &format!("{other}:refs/heads/concurrent"),
            ],
        );
        if lost_reply {
            gh.lose_moved_ready_reply(&run.branch);
        }
        assert_ne!(built["commit"].as_str().unwrap(), other);
        gh.move_head_when_marking_ready(&other, during_ready);
        settle_with(&h, built).await;
        if lost_reply {
            assert!(!gh.is_draft(1));
            assert_eq!(
                pushed(&origin_of(&h), &run.branch).as_deref(),
                Some(other.as_str())
            );
            retry_cap_delivery(&mut h, &run).await;
        }
        assert!(gh.is_draft(1), "{:?}", gh.calls());
        assert_eq!(gh.count("pr ready"), if during_ready { 2 } else { 0 });
        assert!(!matches!(
            h.state(&item.id).await,
            QueueState::Succeeded { .. }
        ));
    }
}

/// A lost readiness reply on the last allowed delivery attempt ends the run,
/// and the next sweep still returns the moved, unreviewed head to draft.
#[tokio::test]
async fn a_lost_ready_reply_on_the_final_attempt_is_reconciled_after_the_run_ends() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let built = short_advisory(&h, &run).await;
    let other = git(
        &run.workspace,
        &[
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-m",
            "concurrent writer",
        ],
    );
    let origin = origin_of(&h);
    let concurrent = format!("{other}:refs/heads/concurrent");
    git(
        &run.workspace,
        &["push", origin.to_str().unwrap(), &concurrent],
    );
    let final_attempt = json!({"failures":4, "next_at":"2000-01-01T00:00:00Z"});
    let retry_key = format!("ship_retry:{}", run.id);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&retry_key, &final_attempt.to_string())
        .unwrap();
    gh.lose_moved_ready_reply(&run.branch);
    gh.move_head_when_marking_ready(&other, true);
    let reviewed = built["commit"].clone();
    settle_with(&h, built).await;

    let pending = format!("review-cap-pending-ready:{}", run.id);
    assert!(
        h.run(&run.item).await.state.is_terminal(),
        "the tries are used up"
    );
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
    assert!(!h.ctx.runs.lock().await.ships.contains_key(&run.id));

    h.dispatch().await;
    assert!(gh.is_draft(1), "{:?}", gh.calls());
    assert!(h.kv(&pending).await.is_none(), "the request is resolved");
    let readiness: Vec<_> = (gh.calls().into_iter())
        .filter(|call| call.starts_with("pr ready"))
        .collect();
    assert_eq!(readiness.len(), 2, "{readiness:?}");
    assert!(readiness[1].ends_with("--undo"), "{readiness:?}");
    owners_lifecycle_cannot_strand_readiness(&h, &gh, &run, &reviewed).await;
}

/// A readiness record of a finished run waits for a delivery still in flight,
/// and needs neither its repository's registration nor the run's history.
async fn owners_lifecycle_cannot_strand_readiness(
    h: &Harness,
    gh: &FakeGh,
    run: &PipelineRun,
    reviewed: &Value,
) {
    let repo_id = h.ctx.store.lock().await.item(&run.item).unwrap().repo;
    let repos = h.ctx.store.lock().await.repos().unwrap();
    let repo = repos.into_iter().find(|r| Some(&r.id) == repo_id.as_ref());
    let record =
        json!({"url":"https://github.com/o/r/pull/1", "commit":reviewed, "repo":repo.unwrap()});
    let owned = format!("review-cap-pending-ready:{}", run.id);
    let pruned = format!(
        "review-cap-pending-ready:{}",
        archon_core::id::PipelineRunId::new()
    );
    ready_at_moved_head(h, gh, &owned, &record).await;
    h.ctx.runs.lock().await.shipping.insert(run.id.clone());
    h.dispatch().await;
    assert!(!gh.is_draft(1), "an in-flight delivery owns its record");
    assert!(h.kv(&owned).await.is_some());
    h.ctx.runs.lock().await.shipping.remove(&run.id);

    let removed = repo_id.unwrap();
    h.ctx.store.lock().await.remove_repo(&removed).unwrap();
    h.dispatch().await;
    assert!(
        gh.is_draft(1),
        "an unregistered repository: {:?}",
        gh.calls()
    );
    assert!(h.kv(&owned).await.is_none());

    ready_at_moved_head(h, gh, &pruned, &record).await;
    h.dispatch().await;
    assert!(gh.is_draft(1), "a pruned run: {:?}", gh.calls());
    assert!(h.kv(&pruned).await.is_none());
}

/// Leaves PR 1 ready at its moved head with `record` pending under `key`.
async fn ready_at_moved_head(h: &Harness, gh: &FakeGh, key: &str, record: &Value) {
    assert!(gh.is_draft(1), "the earlier record was resolved");
    gh.draft(1, false);
    let mut store = h.ctx.store.lock().await;
    store.kv_set(key, &record.to_string()).unwrap();
}
