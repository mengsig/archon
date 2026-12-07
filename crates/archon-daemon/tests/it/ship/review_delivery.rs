use super::*;

#[tokio::test]
async fn advancing_the_base_keeps_the_first_reviewed_head_in_the_cap() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = crate::executor::adaptive_item(&h).await;
    let run = h.run(&item.id).await;
    let lead = h.running().await.remove(0);
    let third = capped_review(&h, &run, false, &[]).await;
    let first = git(&run.workspace, &["rev-parse", "HEAD~2"]);
    git(&h.repo, &["merge", "--ff-only", &first]);
    git(&h.repo, &["push", "origin", "main"]);
    let fourth = change(&run.workspace);
    assert_ne!(third["commit"], fourth["commit"]);
    cap_read(
        &h,
        &lead,
        json!({"head":fourth["commit"],"verdict":"pass","findings":[]}),
    );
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

#[tokio::test]
async fn passing_advisories_without_issue_permission_keep_the_verified_delivery() {
    for (capped, full_body) in [(false, false), (false, true), (true, false)] {
        let h = Harness::new().await;
        let gh = FakeGh::install(&h);
        let item = crate::executor::adaptive_item(&h).await;
        let run = h.run(&item.id).await;
        let built = if capped {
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
    for during_ready in [false, true] {
        let h = Harness::new().await;
        let gh = FakeGh::install(&h);
        let item = crate::executor::adaptive_item(&h).await;
        let run = h.run(&item.id).await;
        let built = short_advisory(&h, &run).await;
        let other = git(&run.workspace, &["rev-parse", "HEAD^"]);
        assert_ne!(built["commit"].as_str().unwrap(), other);
        gh.move_head_when_marking_ready(&other, during_ready);
        settle_with(&h, built).await;
        assert!(gh.is_draft(1), "{:?}", gh.calls());
        assert_eq!(gh.count("pr ready"), if during_ready { 2 } else { 0 });
        assert!(!matches!(
            h.state(&item.id).await,
            QueueState::Succeeded { .. }
        ));
    }
}
