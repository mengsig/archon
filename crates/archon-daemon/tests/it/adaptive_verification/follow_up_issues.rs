use archon_core::config::FollowUpIssues;
use archon_core::notify::NotificationKind;
use archon_core::pull_request::OntoTarget;
use archon_core::settings::OperatorSettings;

use super::*;
use crate::common::delivery::FAKE_TOKEN;

fn filing_config(set: FollowUpIssues) -> Config {
    let mut config = roles_config();
    config.review.follow_up_issues = set;
    config
}

async fn filing_harness(set: FollowUpIssues) -> (Harness, FakeGh) {
    let h = Harness::with_config(filing_config(set)).await;
    add_origin(&h);
    let gh = FakeGh::install(&h);
    (h, gh)
}

/// Ship a code change whose review accepts it with `findings`.
async fn ship_with(h: &Harness, findings: Value) -> QueueItem {
    ship_onto(h, None, findings).await
}

async fn ship_onto(h: &Harness, onto: Option<OntoTarget>, findings: Value) -> QueueItem {
    let request = EnqueueRequest {
        intent: None,
        onto,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(crate::common::REPO_NAME.into())),
        pipeline: Some("adaptive".into()),
        title: "follow-up change".into(),
        brief: "SECRET-BRIEF only the operator and agents read.".into(),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: Default::default(),
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: AutonomyPatch {
            review: Some(ReviewLevel::Standard),
            ..Default::default()
        },
        origin: None,
    };
    let Reply::Item(item) = h.cli(Request::Enqueue(request)).await.unwrap() else {
        panic!("enqueue must return item");
    };
    h.dispatch().await;
    let run = h.run(&item.id).await;
    let lead = lead_agent(&h.running().await.remove(0));
    let content = format!("pub fn ok() -> &'static str {{ \"{}\" }}\n", item.id);
    let built = commit_file(&run.workspace, "src/lib.rs", &content, "feat");
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &reviewer,
        role_outcome(
            "code_reviewer",
            "ACCEPTED_WITH_RECOMMENDATIONS",
            built["commit"].as_str().unwrap(),
            None,
            findings,
            json!([]),
            json!(["src/lib.rs"]),
        ),
    );
    executor::reviewer_settled(&h.ctx, &lead, &reviewer)
        .await
        .unwrap();
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(built.clone()),
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    item
}

fn finding(id: &str, summary: &str) -> Value {
    json!({"id": id, "blocking": false, "location": "src/lib.rs:1", "summary": summary})
}

#[tokio::test]
async fn each_follow_up_gets_a_redacted_labelled_issue_the_body_links() {
    let (h, gh) = filing_harness(FollowUpIssues::On).await;
    let workspace_file = h.repo.join("docs/a.md").display().to_string();
    let leaky = format!(
        "log leaks ghp_abcdefghij0123456789 and /home/op/.netrc, see {workspace_file} {FAKE_TOKEN}"
    );
    let item = ship_with(
        &h,
        json!([
            finding("REC-1", "add a doc comment"),
            finding("REC-2", &leaky)
        ]),
    )
    .await;

    let issues = gh.follow_up_issues();
    assert_eq!(issues.len(), 2, "{:?}", gh.calls());
    let body = issues[0]["body"].as_str().unwrap();
    for part in [
        "<!-- archon-follow-up:",
        "add a doc comment",
        "`src/lib.rs:1`",
        "https://github.com/o/r/pull/1",
        item.id.as_str(),
        "code_reviewer verdict ACCEPTED_WITH_RECOMMENDATIONS",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }
    assert_eq!(issues[0]["labels"], json!(["archon-follow-up"]));
    let all = serde_json::to_string(&issues).unwrap();
    for leak in ["ghp_", "/home/op", FAKE_TOKEN, "SECRET-BRIEF"] {
        assert!(!all.contains(leak), "{leak}: {all}");
    }
    assert!(all.contains("docs/a.md"), "{all}");
    assert!(!all.contains(&workspace_file), "{all}");
    let (_, pr) = gh.pr_labels(1);
    for leak in ["ghp_", "/home/op", FAKE_TOKEN, &workspace_file] {
        assert!(!pr.contains(leak), "{leak}: {pr}");
    }
    assert!(pr.contains("log leaks [redacted]"), "{pr}");
    assert!(pr.contains("### Follow-up issues"), "{pr}");
    assert!(pr.contains("https://github.com/o/r/issues/101"), "{pr}");
    assert!(pr.contains("https://github.com/o/r/issues/102"), "{pr}");
}

#[tokio::test]
async fn a_path_outside_every_known_root_reaches_neither_the_issue_nor_the_pr_note() {
    let (h, gh) = filing_harness(FollowUpIssues::On).await;
    let leaky = "temp /private/var/folders/ab/xyz/T/f.txt, key /opt/secret/x and ~/foo; \
                 see crates/x/y.rs:12 and https://example.com/docs/a";
    let mut raised = finding("REC-1", leaky);
    raised["location"] = json!("/opt/secret/src/lib.rs:4");
    ship_with(&h, json!([raised])).await;

    let issues = gh.follow_up_issues();
    assert_eq!(issues.len(), 1, "{:?}", gh.calls());
    let issue = serde_json::to_string(&issues).unwrap();
    let (_, pr) = gh.pr_labels(1);
    for (payload, text) in [("issue", &issue), ("pull request note", &pr)] {
        for leak in ["/private/", "/var/folders", "/opt/secret", "~/foo"] {
            assert!(!text.contains(leak), "{payload} leaks {leak}: {text}");
        }
        for kept in ["crates/x/y.rs:12", "https://example.com/docs/a"] {
            assert!(text.contains(kept), "{payload} keeps {kept}: {text}");
        }
    }
    assert!(issue.contains("<local path>"), "{issue}");
}

#[tokio::test]
async fn a_path_after_any_prefix_reaches_neither_the_issue_nor_the_pr_note() {
    let (h, gh) = filing_harness(FollowUpIssues::On).await;
    let leaky = "[INFO]C:\\build\\compiler.log [1/4]D:\\ci\\checkout\\src\\main.rs:22 \
                 (/opt/x) \"/opt/x\" =C:\\x [x]/private/var/y rustc[1/4]/private/var/z \
                 [INFO]buildC://ci/checkout/src/lib.rs";
    ship_with(&h, json!([finding("REC-1", leaky)])).await;

    let issue = serde_json::to_string(&gh.follow_up_issues()).unwrap();
    let (_, pr) = gh.pr_labels(1);
    for (payload, text) in [("issue", &issue), ("pull request note", &pr)] {
        for leak in [
            "compiler.log",
            "checkout",
            "main.rs",
            "/opt/",
            "C:",
            "/private",
        ] {
            assert!(!text.contains(leak), "{payload} leaks {leak}: {text}");
        }
        assert!(text.contains("[INFO]<local path>"), "{payload}: {text}");
    }
}

#[tokio::test]
async fn a_marked_issue_of_another_repository_is_refused() {
    let (h, gh) = filing_harness(FollowUpIssues::On).await;
    ship_with(&h, json!([finding("REC-1", "add a doc comment")])).await;
    {
        let mut store = h.ctx.store.lock().await;
        for (key, _) in store.kv_prefix("follow_up_issue:").unwrap() {
            store.kv_delete(&key).unwrap();
        }
    }
    gh.foreign_marked_issues();
    let second = ship_with(&h, json!([finding("REC-1", "add a doc comment")])).await;

    let why = filing_error(&h, &second)
        .await
        .expect("the lookup is refused");
    assert!(why.contains("outside o/r"), "{why}");
    assert!(!gh.pr_labels(2).1.contains("evil/r"), "no foreign link");
    let store = h.ctx.store.lock().await;
    for prefix in ["follow_up_issue:", "follow_up_issue_pr:"] {
        let stored = store.kv_prefix(prefix).unwrap();
        assert!(
            stored.iter().all(|(_, url)| !url.contains("evil/r")),
            "{stored:?}"
        );
    }
}

#[tokio::test]
async fn another_item_reuses_the_open_issue_and_refiles_a_closed_one() {
    let (h, gh) = filing_harness(FollowUpIssues::On).await;
    let mut with_column = finding("REC-1", "add a doc comment");
    with_column["location"] = json!("./src/lib.rs:12:5");
    ship_with(&h, json!([with_column])).await;
    let mut with_range = finding("REC-9", "Add a doc comment.");
    with_range["location"] = json!("src/lib.rs:32-34");
    ship_with(&h, json!([with_range.clone()])).await;
    assert_eq!(gh.follow_up_issues().len(), 1, "{:?}", gh.calls());
    assert!(
        gh.follow_up_issues()[0]["body"]
            .as_str()
            .unwrap()
            .contains("`src/lib.rs:12`")
    );
    assert!(
        gh.pr_labels(2)
            .1
            .contains("https://github.com/o/r/issues/101")
    );

    gh.close_follow_up(101);
    ship_with(&h, json!([with_range])).await;
    let issues = gh.follow_up_issues();
    assert_eq!(issues.len(), 2, "{:?}", gh.calls());
    assert!(
        issues
            .iter()
            .any(|issue| issue["body"].as_str().unwrap().contains("`src/lib.rs:32`"))
    );
}

#[tokio::test]
async fn shipping_into_the_same_pull_request_again_files_no_second_issue() {
    let (h, gh) = filing_harness(FollowUpIssues::On).await;
    let first = ship_with(&h, json!([finding("REC-1", "add a doc comment")])).await;
    gh.close_follow_up(101);
    let onto = Some(OntoTarget::Item(first.id.clone()));
    ship_onto(&h, onto, json!([finding("REC-1", "add a doc comment")])).await;

    assert_eq!(gh.follow_up_issues().len(), 1, "{:?}", gh.calls());
    let (_, pr) = gh.pr_labels(1);
    assert_eq!(pr.matches("### Follow-up issues").count(), 2, "{pr}");
}

#[tokio::test]
async fn a_pull_request_keeps_the_issue_it_reused_after_it_closes() {
    let (h, gh) = filing_harness(FollowUpIssues::On).await;
    ship_with(&h, json!([finding("REC-1", "add a doc comment")])).await;
    let second = ship_with(&h, json!([finding("REC-1", "add a doc comment")])).await;
    gh.close_follow_up(101);
    let onto = Some(OntoTarget::Item(second.id.clone()));
    ship_onto(&h, onto, json!([finding("REC-1", "add a doc comment")])).await;

    assert_eq!(gh.follow_up_issues().len(), 1, "{:?}", gh.calls());
    assert!(
        gh.pr_labels(2)
            .1
            .contains("https://github.com/o/r/issues/101")
    );
}

#[tokio::test]
async fn a_lost_record_finds_the_open_issue_by_its_marker() {
    let (h, gh) = filing_harness(FollowUpIssues::On).await;
    ship_with(&h, json!([finding("REC-1", "add a doc comment")])).await;
    {
        let mut store = h.ctx.store.lock().await;
        for (key, _) in store.kv_prefix("follow_up_issue:").unwrap() {
            store.kv_delete(&key).unwrap();
        }
    }
    ship_with(&h, json!([finding("REC-1", "add a doc comment")])).await;
    assert_eq!(gh.follow_up_issues().len(), 1, "{:?}", gh.calls());
}

async fn filing_error(h: &Harness, item: &QueueItem) -> Option<String> {
    let request = Request::GetItem {
        item: item.id.clone(),
    };
    let Reply::ItemDetail(detail) = h.cli(request).await.unwrap() else {
        panic!("item detail");
    };
    detail.follow_up_issue_error
}

#[tokio::test]
async fn a_mixed_case_repository_creates_and_reuses_its_linked_issue() {
    let (h, gh) = filing_harness(FollowUpIssues::On).await;
    gh.mixed_case_issue_urls();
    let first = ship_with(&h, json!([finding("REC-1", "add a doc comment")])).await;
    assert_eq!(gh.follow_up_issues().len(), 1, "{:?}", gh.calls());
    assert_eq!(
        filing_error(&h, &first).await,
        None,
        "a created issue files"
    );
    assert!(
        gh.pr_labels(1)
            .1
            .contains("https://github.com/O/R/issues/101")
    );

    let second = ship_with(&h, json!([finding("REC-1", "add a doc comment")])).await;
    assert_eq!(gh.follow_up_issues().len(), 1, "{:?}", gh.calls());
    assert_eq!(
        filing_error(&h, &second).await,
        None,
        "a reused issue files"
    );
    assert!(
        gh.pr_labels(2)
            .1
            .contains("https://github.com/O/R/issues/101")
    );
}

#[tokio::test]
async fn a_failure_to_file_is_recorded_shown_and_told_once_without_failing_the_item() {
    let (h, gh) = filing_harness(FollowUpIssues::On).await;
    gh.deny_issue_creation();
    let item = ship_with(
        &h,
        json!([finding("REC-1", "one thing"), finding("REC-2", "another")]),
    )
    .await;

    assert!(gh.follow_up_issues().is_empty());
    let Reply::ItemDetail(detail) = h
        .cli(Request::GetItem {
            item: item.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("item detail");
    };
    let why = detail.follow_up_issue_error.expect("recorded");
    assert!(why.contains("2 failure(s)") && why.contains("403"), "{why}");
    let told = h.notices(NotificationKind::Outcome).await;
    let about: Vec<_> = told.iter().filter(|n| n.contains("403")).collect();
    assert_eq!(about.len(), 1, "{told:?}");
    let (_, pr) = gh.pr_labels(1);
    assert!(
        pr.contains("one thing") && pr.contains("another"),
        "the follow-ups stay in the body: {pr}"
    );
}

#[tokio::test]
async fn the_setting_off_files_nothing() {
    let (h, gh) = filing_harness(FollowUpIssues::Off).await;
    ship_with(&h, json!([finding("REC-1", "add a doc comment")])).await;
    assert!(gh.follow_up_issues().is_empty());
    assert_eq!(gh.count("api "), 0, "{:?}", gh.calls());
    assert!(gh.pr_labels(1).1.contains("add a doc comment"));
}

#[tokio::test]
async fn only_a_github_pr_repository_may_turn_the_setting_on() {
    let h = Harness::with_config(filing_config(FollowUpIssues::Off)).await;
    add_origin(&h);
    let scope = || Some(RepoRef(crate::common::REPO_NAME.into()));
    let on = || Request::SetSettings {
        repo: scope(),
        settings: OperatorSettings {
            follow_up_issues: Some(FollowUpIssues::On),
            ..Default::default()
        },
        legacy_proposals: false,
    };

    let refused = h.cli(on()).await.expect_err("origin is a local path");
    assert!(
        refused.to_string().contains("github.com `origin`"),
        "{refused}"
    );
    crate::common::git(
        &h.repo,
        &["remote", "set-url", "origin", "https://github.com/o/r.git"],
    );
    let Reply::Settings(view) = h.cli(on()).await.expect("a GitHub repository") else {
        panic!("settings");
    };
    assert_eq!(view.effective.follow_up_issues, FollowUpIssues::On);
}
