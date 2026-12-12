use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use archon_pipeline::review::roles::{
    RoleEvaluation, RoleFinding, RoleOutcome, RoleRecordKind, RoleReviewRecord, RoleVerdict,
    VerificationRole,
};
use archon_queue::RunReview;

use super::*;

fn git(dir: &Path, args: &[&str]) -> String {
    crate::worktree::daemon_git::DaemonGit::sealed_in(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
        .args(args.iter().copied())
        .text()
        .unwrap()
}

fn commit_file(repo: &Path, path: &str, text: &str) -> String {
    let full = repo.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", &format!("update {path:?}")]);
    git(repo, &["rev-parse", "HEAD"])
}

fn finding(id: &str, location: &str, category: Option<&str>) -> RoleFinding {
    RoleFinding {
        id: id.into(),
        role: VerificationRole::CodeReviewer,
        blocking: true,
        summary: format!("defect {id}"),
        location: Some(location.into()),
        evidence: None,
        category: category.map(str::to_owned),
    }
}

fn record(head: &str, findings: Vec<RoleFinding>, resolved: &[&str]) -> RoleReviewRecord {
    RoleReviewRecord {
        agent: "agt_reviewer".into(),
        stage_run: "stg_earlier".into(),
        role: Some(VerificationRole::CodeReviewer),
        model: "codex/model".into(),
        vendor: "codex".into(),
        head: Some(head.into()),
        base: None,
        kind: RoleRecordKind::Verdict {
            outcome: match findings.iter().any(|f| f.blocking) {
                true => RoleOutcome::Blocked,
                false => RoleOutcome::Accepted,
            },
            findings,
            resolved_findings: resolved.iter().map(|id| (*id).to_owned()).collect(),
            unresolved_findings: Vec::new(),
            scope_paths: Vec::new(),
        },
    }
}

fn blocked(head: &str, findings: Vec<RoleFinding>) -> RoleVerdict {
    RoleVerdict {
        role: VerificationRole::CodeReviewer,
        outcome: RoleOutcome::Blocked,
        head: head.into(),
        base: None,
        findings,
        resolved_findings: Vec::new(),
        unresolved_findings: Vec::new(),
        scope_paths: Vec::new(),
        coverage_error: None,
    }
}

/// A repository with `old.rs` reviewed at `reviewed`, then `new.rs` added at `head`,
/// and a fresh line from the root that never carried the reviewed head.
struct Repo {
    _dir: tempfile::TempDir,
    reviewed: String,
    head: String,
    fresh: String,
}

fn repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "-q", "-b", "main"]);
    let root = commit_file(path, "README.md", "root\n");
    let reviewed = commit_file(path, "src/old.rs", "fn old() {}\n");
    let head = commit_file(path, "src/new.rs", "fn new() {}\n");
    git(path, &["checkout", "-q", "--detach", &root]);
    let fresh = commit_file(path, "src/new.rs", "fn fresh() {}\n");
    Repo {
        _dir: dir,
        reviewed,
        head,
        fresh,
    }
}

impl Repo {
    fn path(&self) -> &Path {
        self._dir.path()
    }
}

#[test]
fn an_onto_items_old_code_finding_is_a_follow_up_but_a_crash_still_blocks() {
    let repo = repo();
    let carried = Carried {
        heads: vec![repo.reviewed.clone()],
        ..Carried::default()
    };
    let scope = scope_in(repo.path(), &carried, &repo.head)
        .unwrap()
        .unwrap();
    assert_eq!(scope.baseline, repo.reviewed);
    assert_eq!(scope.delta_paths, BTreeSet::from(["src/new.rs".to_owned()]));
    let mut read = blocked(
        &repo.head,
        vec![
            finding("agt_r:1", "src/old.rs:1", Some("maintainability")),
            finding("agt_r:2", "src/old.rs:1", Some("crash")),
            finding("agt_r:3", "src/new.rs:1", None),
            finding("agt_r:4", "src/old.rs:1", Some("correctness")),
            finding("agt_r:5", "src/old.rs:1", None),
        ],
    );
    assert_eq!(read.freeze(&scope), vec!["agt_r:1".to_owned()]);
    let blocking: Vec<&str> = (read.findings.iter())
        .filter(|f| f.blocking)
        .map(|f| f.id.as_str())
        .collect();
    assert_eq!(blocking, ["agt_r:2", "agt_r:3", "agt_r:4", "agt_r:5"]);
    assert_eq!(read.outcome, RoleOutcome::Blocked);
}

#[test]
fn a_changed_newline_filename_keeps_the_review_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "-q", "-b", "main"]);
    commit_file(path, ":7", "unchanged\n");
    commit_file(path, "\n spaced \n", "unchanged\n");
    let baseline = commit_file(path, "\n", "before\n");
    let head = commit_file(path, "\n", "after\n");
    let carried = Carried {
        heads: vec![baseline],
        ..Carried::default()
    };
    let scope = scope_in(path, &carried, &head).unwrap().unwrap();
    let mut read = blocked(&head, vec![finding("agt_r:1", "\n:7", Some("style"))]);
    let freed = read.freeze(&scope);
    assert_eq!(read.outcome, RoleOutcome::Blocked);
    assert!(freed.is_empty());
    assert_eq!(scope.delta_paths, BTreeSet::from(["\n".to_owned()]));
    assert_eq!(
        scope.tracked_paths,
        BTreeSet::from(["\n".to_owned(), ":7".to_owned(), "\n spaced \n".to_owned()])
    );
}

#[test]
fn a_non_utf8_filename_disables_carried_scope() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "-q", "-b", "main"]);
    let baseline = commit_file(path, "notes.md", "before\n");
    let invalid = path.join(OsStr::from_bytes(b"report-\x81.txt"));
    std::fs::write(&invalid, "new\n").unwrap();
    let added = commit_file(path, "notes.md", "after\n");
    let carried_from = |head: String| Carried {
        heads: vec![head],
        ..Carried::default()
    };
    assert_eq!(
        scope_in(path, &carried_from(baseline), &added).unwrap(),
        None
    );

    let updated = commit_file(path, "notes.md", "updated\n");
    let carried = carried_from(added);
    assert_eq!(scope_in(path, &carried, &updated).unwrap(), None);

    std::fs::rename(invalid, path.join("report.txt")).unwrap();
    let renamed = commit_file(path, "notes.md", "final\n");
    assert_eq!(scope_in(path, &carried, &renamed).unwrap(), None);
}

#[test]
fn a_location_that_could_name_an_unchanged_whitespace_only_file_keeps_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "-q", "-b", "main"]);
    commit_file(path, ":7", "unchanged\n");
    let baseline = commit_file(path, "\n", "unchanged\n");
    let head = commit_file(path, "changed", "new\n");
    let carried = Carried {
        heads: vec![baseline],
        ..Carried::default()
    };
    let scope = scope_in(path, &carried, &head).unwrap().unwrap();
    for location in [":7", "", "\n"] {
        let mut read = blocked(&head, vec![finding("agt_r:1", location, Some("style"))]);
        assert!(
            freeze_findings(&mut read, &scope).is_empty(),
            "{location:?}"
        );
        assert!(read.findings[0].blocking);
        assert_eq!(read.outcome, RoleOutcome::Blocked);
    }
}

#[test]
fn only_old_code_findings_accept_with_recommendations() {
    let repo = repo();
    let carried = Carried {
        heads: vec![repo.reviewed.clone()],
        ..Carried::default()
    };
    let scope = scope_in(repo.path(), &carried, &repo.head)
        .unwrap()
        .unwrap();
    let mut read = blocked(
        &repo.head,
        vec![finding("agt_r:1", "src/old.rs:1", Some("style"))],
    );
    assert_eq!(read.freeze(&scope).len(), 1);
    assert_eq!(read.outcome, RoleOutcome::AcceptedWithRecommendations);
    assert!(
        read.to_verdict().pass,
        "a frozen-out fail passes the gate's read"
    );
}

#[test]
fn a_fresh_line_carries_no_baseline_and_reviews_in_full() {
    let repo = repo();
    let carried = Carried {
        heads: vec![repo.reviewed.clone()],
        ..Carried::default()
    };
    assert_eq!(scope_in(repo.path(), &carried, &repo.fresh).unwrap(), None);
}

#[test]
fn the_newest_carried_ancestor_is_the_baseline() {
    let repo = repo();
    let carried = Carried {
        heads: vec![repo.fresh.clone(), repo.head.clone(), repo.reviewed.clone()],
        ..Carried::default()
    };
    let scope = scope_in(repo.path(), &carried, &repo.head)
        .unwrap()
        .unwrap();
    assert_eq!(scope.baseline, repo.head, "the fresh line is no ancestor");
    assert!(
        scope.delta_paths.is_empty(),
        "nothing changed since the read head"
    );
}

#[test]
fn carried_open_blockers_keep_blocking_in_old_code() {
    let repo = repo();
    let carried = Carried {
        heads: vec![repo.reviewed.clone()],
        own_open: BTreeSet::from(["agt_old:1".to_owned()]),
        own_raised: BTreeSet::new(),
        handed: BTreeMap::from([(
            "agt_other:2".to_owned(),
            finding("agt_other:2", "src/old.rs:1", None),
        )]),
        settled: BTreeMap::new(),
    };
    let scope = scope_in(repo.path(), &carried, &repo.head)
        .unwrap()
        .unwrap();
    let mut read = blocked(
        &repo.head,
        vec![
            finding("agt_old:1", "src/old.rs:1", Some("style")),
            finding("agt_other:2", "src/old.rs:1", Some("style")),
        ],
    );
    assert!(read.freeze(&scope).is_empty());
    assert!(read.findings.iter().all(|f| f.blocking));
}

#[test]
fn open_blockers_are_those_no_record_resolved_and_heads_run_newest_first() {
    let records = [
        record(
            &"1".repeat(40),
            vec![finding("a:1", "x.rs:1", None), finding("a:2", "y.rs", None)],
            &[],
        ),
        record(&"2".repeat(40), Vec::new(), &["a:1"]),
    ];
    let refs: Vec<&RoleReviewRecord> = records.iter().collect();
    let open = open_in(refs.iter().copied());
    assert_eq!(open.keys().collect::<Vec<_>>(), ["a:2"]);
    let verified = RunReview {
        head: "3".repeat(40),
        tree: "4".repeat(40),
    };
    let heads = reviewed_heads(Some(verified), &refs);
    assert_eq!(heads, ["3".repeat(40), "2".repeat(40), "1".repeat(40)]);
}

fn evaluation(passed: bool) -> RoleEvaluation {
    RoleEvaluation {
        reviewed_heads: 1,
        exhausted: false,
        role_states: BTreeMap::new(),
        roles_needing_recheck: BTreeSet::new(),
        open_blockers: BTreeMap::new(),
        recommendations: Vec::new(),
        selection_error: None,
        has_infra: false,
        infra_only: false,
        unanchored: Vec::new(),
        passed,
    }
}

#[test]
fn a_handed_blocker_holds_the_gate_until_a_review_resolves_it() {
    let handed = BTreeMap::from([(
        "agt_other:2".to_owned(),
        finding("agt_other:2", "src/old.rs:1", None),
    )]);
    let head = "5".repeat(40);
    let always = |_: &str, _: &str| Ok(true);
    let mut ledger = ReviewBudgetLedger::default();
    let mut eval = evaluation(true);
    hold_handed(
        (&handed, &BTreeMap::new()),
        &ledger,
        &head,
        always,
        &mut eval,
    )
    .unwrap();
    assert!(!eval.passed);
    assert!(
        eval.open_blockers
            .contains_key(&(VerificationRole::CodeReviewer, "agt_other:2".to_owned()))
    );
    assert!(
        eval.roles_needing_recheck
            .contains(&VerificationRole::CodeReviewer)
    );

    ledger
        .records
        .push(record(&head, Vec::new(), &["agt_other:2"]));
    let mut eval = evaluation(true);
    hold_handed(
        (&handed, &BTreeMap::new()),
        &ledger,
        &head,
        |_, _| Ok(false),
        &mut eval,
    )
    .unwrap();
    assert!(
        !eval.passed,
        "a resolution off the reviewed line settles nothing"
    );
    let mut eval = evaluation(true);
    hold_handed(
        (&handed, &BTreeMap::new()),
        &ledger,
        &head,
        always,
        &mut eval,
    )
    .unwrap();
    assert!(
        eval.passed && eval.open_blockers.is_empty(),
        "a resolved ID is settled"
    );
}

#[test]
fn only_the_handed_blockers_role_settles_it() {
    let handed = BTreeMap::from([(
        "agt_other:2".to_owned(),
        finding("agt_other:2", "src/old.rs:1", None),
    )]);
    let head = "5".repeat(40);
    let mut ledger = ReviewBudgetLedger::default();
    ledger.records.push(RoleReviewRecord {
        role: Some(VerificationRole::Qa),
        ..record(&head, Vec::new(), &["agt_other:2"])
    });
    let mut eval = evaluation(true);
    hold_handed(
        (&handed, &BTreeMap::new()),
        &ledger,
        &head,
        |_, _| Ok(true),
        &mut eval,
    )
    .unwrap();
    assert!(!eval.passed, "another role's resolution settles nothing");
}

#[test]
fn the_reviewer_rule_names_the_baseline_the_exceptions_and_carried_ids() {
    let carried = Carried {
        heads: vec!["6".repeat(40)],
        own_open: BTreeSet::from(["agt_old:1".to_owned()]),
        own_raised: BTreeSet::new(),
        handed: BTreeMap::new(),
        settled: BTreeMap::new(),
    };
    let text = rule_text(&carried);
    assert!(text.contains(&"6".repeat(40)));
    assert!(text.contains("UTF-8, have each reviewer read the whole change"));
    assert!(text.contains("`\"blocking\": false`") && text.contains("`security`"));
    assert!(text.contains("agt_old:1"));
    assert!(
        text.contains("category"),
        "the rule names the category field"
    );
}

#[test]
fn the_reviewer_rule_describes_each_handed_blocker() {
    let mut handed = finding("agt_a:2", "src/b.rs:7", None);
    handed.evidence = Some("the loop never ends\non empty input".into());
    let carried = Carried {
        heads: vec!["6".repeat(40)],
        own_open: BTreeSet::new(),
        own_raised: BTreeSet::new(),
        handed: BTreeMap::from([("agt_a:2".to_owned(), handed)]),
        settled: BTreeMap::new(),
    };
    let text = rule_text(&carried);
    assert!(text.contains("- `agt_a:2`: code_reviewer at src/b.rs:7: defect agt_a:2"));
    assert!(text.contains("Evidence: the loop never ends on empty input"));
}

mod gathered {
    use archon_core::id::{PipelineRunId, QueueItemId};
    use archon_core::model::Effort;
    use archon_core::pull_request::{OntoPullRequest, OntoTarget, PullRequestRef};
    use archon_core::queue::{QueueItem, QueueState};
    use archon_core::run::{PipelineRun, RunState, StageState};
    use archon_queue::{RunReview, Store};

    use archon_pipeline::review::roles::VerificationRole;

    use super::super::{budget, carried, handed_id, scope_in};
    use super::{finding, record};

    fn pr() -> PullRequestRef {
        PullRequestRef::from_url("https://github.com/o/r/pull/621").unwrap()
    }

    fn enqueue(store: &mut Store, onto: Option<OntoPullRequest>) -> QueueItemId {
        let now = chrono::Utc::now();
        let item = QueueItem {
            intent: None,
            onto: onto.map(Box::new),
            id: QueueItemId::new(),
            repo: None,
            pipeline: "adaptive".into(),
            title: "t".into(),
            brief: "b".into(),
            priority: archon_core::queue::Priority::Normal,
            dependencies: vec![],
            tags: vec![],
            model_plan: Default::default(),
            model_reasons: None,
            budget_usd: None,
            autonomy: archon_core::autonomy::Autonomy::default(),
            origin: None,
            stage_timeouts: Default::default(),
            deadline: None,
            fresh_retries: 0,
            routed_provider: None,
            provider_switch: None,
            initiative: None,
            risk: None,
            risk_accepted: false,
            risk_acceptance: None,
            supersedes: None,
            imported_from: None,
            state: QueueState::Queued,
            created_at: now,
            updated_at: now,
        };
        store.insert_item(&item, None).unwrap().id
    }

    fn start(store: &mut Store, item: &QueueItemId, branch: &str) -> PipelineRun {
        let now = chrono::Utc::now();
        store
            .transition_item(item, QueueState::Dispatching, now)
            .unwrap();
        let run = PipelineRun {
            id: PipelineRunId::new(),
            item: item.clone(),
            pipeline: "adaptive".into(),
            shipped: false,
            aether_run: None,
            workspace: format!("/tmp/{branch}").into(),
            team_root: None,
            kept_services: Vec::new(),
            branch: branch.into(),
            state: RunState::Running {
                stage_id: "build".into(),
                attempt: 1,
            },
            cost_usd: 0.0,
            started_at: now,
            finished_at: None,
        };
        store.insert_run(&run).unwrap();
        run
    }

    #[test]
    fn an_onto_item_carries_the_pull_requests_heads_and_open_blockers() {
        let mut store = Store::open_in_memory().unwrap();
        let earlier = enqueue(&mut store, None);
        let earlier_run = start(&mut store, &earlier, "archon/part-1");
        store
            .record_run_pull_request(&earlier_run.id, &pr(), None)
            .unwrap();
        let (read, fixed) = ("1".repeat(40), "2".repeat(40));
        let mut ledger = budget::load(&store, &earlier).unwrap();
        let raised = vec![
            finding("agt_a:1", "src/a.rs:3", None),
            finding("agt_a:2", "src/b.rs", None),
        ];
        ledger.record_outcome(record(&read, raised, &[]));
        ledger.record_outcome(super::RoleReviewRecord {
            agent: "agt_b".into(),
            ..record(&fixed, Vec::new(), &["agt_a:1"])
        });
        budget::save(&mut store, &earlier, &ledger).unwrap();
        let onto = OntoPullRequest {
            target: OntoTarget::Pr(621),
            pr: pr(),
            node_id: None,
            head_repository: "o/r".into(),
            head_ref: "archon/part-1".into(),
            base_ref: "next".into(),
            head_sha: fixed.clone(),
            review_only: false,
        };
        let later = enqueue(&mut store, Some(onto));
        let later_run = start(&mut store, &later, "archon/part-1");

        let found = carried(&store, &later_run)
            .unwrap()
            .expect("a reviewed change carries");
        assert_eq!(
            found.heads,
            [fixed.clone(), read.clone()],
            "newest read first"
        );
        let mut expected = ["agt_a:1", "agt_a:2"]
            .map(|id| handed_id(&earlier, VerificationRole::CodeReviewer, id));
        expected.sort();
        assert_eq!(
            found.handed.keys().cloned().collect::<Vec<_>>(),
            expected,
            "a draft hands over every blocker it raised, resolved or not"
        );
        assert!(found.own_open.is_empty(), "the item has no earlier run");

        let verified = RunReview {
            head: fixed.clone(),
            tree: "3".repeat(40),
        };
        store.record_run_review(&earlier_run.id, &verified).unwrap();
        let found = carried(&store, &later_run).unwrap().unwrap();
        assert!(
            found.handed.is_empty(),
            "a verified pass hands nothing over"
        );
        assert_eq!(found.heads[0], fixed);
    }

    fn finish(store: &mut Store, run: &mut PipelineRun) {
        let now = chrono::Utc::now();
        run.finish(
            RunState::Failed {
                stage_id: "build".into(),
                error: "retry".into(),
            },
            now,
        )
        .unwrap();
        let failed = QueueState::Failed {
            run: Some(run.id.clone()),
            error: "retry".into(),
        };
        store.finish_run(run, failed, now).unwrap();
        store
            .transition_item(&run.item, QueueState::Queued, now)
            .unwrap();
    }

    #[test]
    fn a_plain_retry_carries_its_earlier_runs_head_and_a_fresh_one_does_not() {
        let mut store = Store::open_in_memory().unwrap();
        let item = enqueue(&mut store, None);
        let mut first = start(&mut store, &item, "archon/branch");
        let verified = RunReview {
            head: "4".repeat(40),
            tree: "5".repeat(40),
        };
        store.record_run_review(&first.id, &verified).unwrap();
        finish(&mut store, &mut first);
        let mut retry = start(&mut store, &item, "archon/branch");
        let found = carried(&store, &retry).unwrap().expect("a retry carries");
        assert_eq!(found.heads, ["4".repeat(40)]);
        finish(&mut store, &mut retry);
        let fresh = start(&mut store, &item, "archon/branch-fresh-1");
        assert_eq!(
            carried(&store, &fresh).unwrap(),
            None,
            "a fresh branch carries nothing"
        );
    }

    #[test]
    fn a_newer_runs_role_head_is_carried_before_an_older_verified_head() {
        let repo = super::repo();
        let mut store = Store::open_in_memory().unwrap();
        let source = enqueue(&mut store, None);
        let mut first = start(&mut store, &source, "archon/part-1");
        let verified = RunReview {
            head: repo.reviewed.clone(),
            tree: "3".repeat(40),
        };
        store.record_run_review(&first.id, &verified).unwrap();
        finish(&mut store, &mut first);

        let second = start(&mut store, &source, "archon/part-1");
        store
            .record_run_pull_request(&second.id, &pr(), None)
            .unwrap();
        let failed = StageState::Failed {
            error: "review blocked".into(),
        };
        let mut stage = archon_core::run::StageRun {
            run: second.id,
            stage_id: "build".into(),
            ..crate::executor::failure_class::tests::stage(failed, Effort::Medium)
        };
        stage.finished_at = Some(archon_core::now());
        store.upsert_stage_run(&stage).unwrap();
        let mut ledger = budget::load(&store, &source).unwrap();
        ledger.record_outcome(super::RoleReviewRecord {
            stage_run: stage.id.to_string(),
            ..record(&repo.head, vec![finding("CR-1", "src/new.rs:1", None)], &[])
        });
        budget::save(&mut store, &source, &ledger).unwrap();

        let next = enqueue(&mut store, Some(onto_pr(&repo.head)));
        let run = start(&mut store, &next, "archon/part-1");
        let found = carried(&store, &run).unwrap().unwrap();
        let scope = scope_in(repo.path(), &found, &repo.head).unwrap().unwrap();
        assert_eq!(found.heads, [repo.head.clone(), repo.reviewed]);
        assert_eq!(scope.baseline, repo.head);
        assert!(
            scope.delta_paths.is_empty(),
            "the newer run already read this head"
        );
    }

    fn onto_pr(head_sha: &str) -> OntoPullRequest {
        OntoPullRequest {
            target: OntoTarget::Pr(621),
            pr: pr(),
            node_id: None,
            head_repository: "o/r".into(),
            head_ref: "archon/part-1".into(),
            base_ref: "next".into(),
            head_sha: head_sha.into(),
            review_only: false,
        }
    }

    fn delivered(
        store: &mut Store,
        item: &QueueItemId,
        ledger_records: Vec<super::RoleReviewRecord>,
    ) -> PipelineRun {
        let run = start(store, item, "archon/part-1");
        store.record_run_pull_request(&run.id, &pr(), None).unwrap();
        let mut ledger = budget::load(store, item).unwrap();
        for record in ledger_records {
            ledger.record_outcome(record);
        }
        budget::save(store, item, &ledger).unwrap();
        run
    }

    #[test]
    fn a_retry_without_a_delivery_row_keeps_its_blocker_after_an_older_pass() {
        let mut store = Store::open_in_memory().unwrap();
        let (passed_head, pushed_head) = ("1".repeat(40), "2".repeat(40));
        let source = enqueue(&mut store, None);
        let mut first = delivered(&mut store, &source, vec![]);
        let verified = RunReview {
            head: passed_head.clone(),
            tree: "3".repeat(40),
        };
        store.record_run_review(&first.id, &verified).unwrap();
        finish(&mut store, &mut first);

        let mut retry = start(&mut store, &source, &first.branch);
        let blocker = finding("CR-1", "src/a.rs:3", None);
        let id = handed_id(&source, blocker.role, &blocker.id);
        let mut ledger = budget::load(&store, &source).unwrap();
        ledger.record_outcome(record(&pushed_head, vec![blocker], &[]));
        budget::save(&mut store, &source, &ledger).unwrap();
        finish(&mut store, &mut retry);

        let next = enqueue(&mut store, Some(onto_pr(&pushed_head)));
        let run = start(&mut store, &next, &first.branch);
        let found = carried(&store, &run).unwrap().unwrap();
        assert!(found.heads.contains(&passed_head) && found.heads.contains(&pushed_head));
        assert_eq!(
            found.handed.keys().collect::<Vec<_>>(),
            [&id],
            "the older pass cannot clear the pushed retry's blocker"
        );

        let fresh = start(&mut store, &source, "archon/part-1-fresh-1");
        let other = PullRequestRef::from_url("https://github.com/o/r/pull/622").unwrap();
        store
            .record_run_pull_request(&fresh.id, &other, None)
            .unwrap();
        let fresh_pass = RunReview {
            head: "4".repeat(40),
            tree: "5".repeat(40),
        };
        store.record_run_review(&fresh.id, &fresh_pass).unwrap();
        assert!(
            carried(&store, &run)
                .unwrap()
                .unwrap()
                .handed
                .contains_key(&id),
            "a newer pass elsewhere cannot prove where the unrecorded retry pushed"
        );
    }

    #[test]
    fn an_undelivered_item_target_uses_its_newest_runs_review() {
        let mut store = Store::open_in_memory().unwrap();
        let (read, fixed) = ("1".repeat(40), "2".repeat(40));
        let source = enqueue(&mut store, None);
        let mut first = start(&mut store, &source, "archon/part-1");
        let blocker = finding("CR-1", "src/a.rs:3", None);
        let id = handed_id(&source, blocker.role, &blocker.id);
        let mut ledger = budget::load(&store, &source).unwrap();
        ledger.record_outcome(record(&read, vec![blocker], &[]));
        budget::save(&mut store, &source, &ledger).unwrap();
        finish(&mut store, &mut first);

        let newest = start(&mut store, &source, &first.branch);
        let mut onto = onto_pr(&fixed);
        onto.target = OntoTarget::Item(source);
        let next = enqueue(&mut store, Some(onto));
        let run = start(&mut store, &next, &first.branch);
        let before_pass = carried(&store, &run).unwrap().unwrap();
        assert_eq!(before_pass.handed.keys().collect::<Vec<_>>(), [&id]);

        let verified = RunReview {
            head: fixed.clone(),
            tree: "3".repeat(40),
        };
        store.record_run_review(&newest.id, &verified).unwrap();
        let after_pass = carried(&store, &run).unwrap().unwrap();
        assert!(after_pass.handed.is_empty());
        assert_eq!(after_pass.heads, [fixed, read]);
    }

    #[test]
    fn a_drafts_blocker_fixed_on_one_sibling_line_only_is_handed_over() {
        let mut store = Store::open_in_memory().unwrap();
        let (h2, h3, h4) = ("2".repeat(40), "3".repeat(40), "4".repeat(40));
        let source = enqueue(&mut store, Some(onto_pr(&h2)));
        let line = |agent: &str, head: &str, resolved: &[&str]| super::RoleReviewRecord {
            agent: agent.into(),
            base: Some(h2.clone()),
            ..record(head, Vec::new(), resolved)
        };
        let records = vec![
            record(&h2, vec![finding("R1", "src/bug.rs:1", None)], &[]),
            line("agt_right", &h4, &[]),
            line("agt_left", &h3, &["R1"]),
        ];
        delivered(&mut store, &source, records);

        let next = enqueue(&mut store, Some(onto_pr(&h4)));
        let run = start(&mut store, &next, "archon/part-1");
        let found = carried(&store, &run).unwrap().unwrap();
        let id = handed_id(&source, VerificationRole::CodeReviewer, "R1");
        assert_eq!(found.handed.keys().collect::<Vec<_>>(), [&id]);
        assert!(
            found.settled.is_empty(),
            "a draft's own fix settles nothing"
        );
        let mut eval = super::evaluation(true);
        let ledger = budget::load(&store, &next).unwrap();
        let handoff = (&found.handed, &found.settled);
        super::hold_handed(handoff, &ledger, &h4, |_, _| Ok(true), &mut eval).unwrap();
        assert!(
            !eval.passed,
            "the successor must resolve the draft's blocker"
        );
    }

    #[test]
    fn a_verified_fresh_retry_on_another_pull_request_keeps_the_drafts_blockers() {
        let mut store = Store::open_in_memory().unwrap();
        let (draft_head, fresh_head) = ("1".repeat(40), "2".repeat(40));
        let source = enqueue(&mut store, Some(onto_pr(&draft_head)));
        let blocker = finding("CR-1", "src/a.rs:3", None);
        let records = vec![record(&draft_head, vec![blocker], &[])];
        let mut draft = delivered(&mut store, &source, records);
        finish(&mut store, &mut draft);
        let fresh = start(&mut store, &source, "archon/part-1-fresh-1");
        let other = PullRequestRef::from_url("https://github.com/o/r/pull/622").unwrap();
        store
            .record_run_pull_request(&fresh.id, &other, None)
            .unwrap();
        let verified = RunReview {
            head: fresh_head,
            tree: "3".repeat(40),
        };
        store.record_run_review(&fresh.id, &verified).unwrap();

        let next = enqueue(&mut store, Some(onto_pr(&draft_head)));
        let run = start(&mut store, &next, "archon/part-1");
        let found = carried(&store, &run).unwrap().unwrap();
        let id = handed_id(&source, VerificationRole::CodeReviewer, "CR-1");
        assert_eq!(
            found.handed.keys().collect::<Vec<_>>(),
            [&id],
            "a pass on another pull request settles nothing on this one"
        );
    }

    fn delivered_crash(store: &mut Store, head: &str, location: &str) -> PipelineRun {
        let source = enqueue(store, Some(onto_pr(head)));
        let blocker = finding("CR-1", location, Some("crash"));
        delivered(store, &source, vec![record(head, vec![blocker], &[])])
    }

    #[test]
    fn resolving_one_handed_id_keeps_the_other_items_reused_id_open() {
        let mut store = Store::open_in_memory().unwrap();
        let head = "1".repeat(40);
        let older = "src/old.rs:2";
        let newer = "src/new.rs:8";
        delivered_crash(&mut store, &head, older);
        delivered_crash(&mut store, &head, newer);

        let resolver = enqueue(&mut store, Some(onto_pr(&head)));
        let run = delivered(&mut store, &resolver, vec![]);
        let found = carried(&store, &run).unwrap().unwrap();
        let (id, _) = found
            .handed
            .iter()
            .find(|(_, f)| f.location.as_deref() == Some(newer))
            .expect("the newer blocker was handed over");
        let mut ledger = budget::load(&store, &resolver).unwrap();
        ledger.record_outcome(record(&head, vec![], &[id]));
        budget::save(&mut store, &resolver, &ledger).unwrap();
        let mut eval = super::evaluation(true);
        super::hold_handed(
            (&found.handed, &found.settled),
            &ledger,
            &head,
            |_, _| Ok(true),
            &mut eval,
        )
        .unwrap();

        let next = enqueue(&mut store, Some(onto_pr(&head)));
        let run = start(&mut store, &next, "archon/part-1");
        let next = carried(&store, &run).unwrap().unwrap();
        assert_eq!(
            next.handed.len(),
            1,
            "only the newer source's blocker was resolved"
        );
        let (older_id, still_open) = next.handed.first_key_value().unwrap();
        assert_eq!(still_open.location.as_deref(), Some(older));
        assert!(eval.open_blockers.values().eq([still_open]));
        assert!(!eval.passed, "the older blocker still holds the gate");
        assert_eq!(found.handed.len(), 2, "both blockers were handed over");
        assert_ne!(older_id, id, "each item supplies a different ID");
    }

    #[test]
    fn another_items_resolution_holds_only_while_its_fix_is_in_the_reviewed_head() {
        let mut store = Store::open_in_memory().unwrap();
        let (fix, amended) = ("1".repeat(40), "2".repeat(40));
        delivered_crash(&mut store, &fix, "src/old.rs:2");
        let resolver = enqueue(&mut store, Some(onto_pr(&fix)));
        let resolver_run = delivered(&mut store, &resolver, vec![]);
        let handed = carried(&store, &resolver_run).unwrap().unwrap().handed;
        let (id, _) = handed.first_key_value().expect("the crash was handed over");
        let mut ledger = budget::load(&store, &resolver).unwrap();
        ledger.record_outcome(record(&fix, vec![], &[id]));
        budget::save(&mut store, &resolver, &ledger).unwrap();

        // The resolver's fix commit was amended away before the next item continued it.
        let next = enqueue(&mut store, Some(onto_pr(&amended)));
        let run = start(&mut store, &next, "archon/part-1");
        let found = carried(&store, &run).unwrap().unwrap();
        assert!(found.handed.is_empty(), "the blocker moved to settled");
        let settled = found
            .settled
            .get(id)
            .expect("the resolution keeps its head");
        assert_eq!(settled.at, std::collections::BTreeSet::from([fix.clone()]));
        assert!(
            found.carried_open().contains(id),
            "a settled ID never becomes a follow-up"
        );
        assert!(super::rule_text(&found).contains(id.as_str()));
        let own = budget::load(&store, &next).unwrap();
        for fix_in_head in [true, false] {
            let mut eval = super::evaluation(true);
            let holds = |at: &str, of: &str| {
                assert_eq!((at, of), (fix.as_str(), amended.as_str()));
                Ok(fix_in_head)
            };
            let handoff = (&found.handed, &found.settled);
            super::hold_handed(handoff, &own, &amended, holds, &mut eval).unwrap();
            assert_eq!(eval.open_blockers.len(), usize::from(!fix_in_head));
            assert_eq!(
                eval.passed, fix_in_head,
                "a fix outside the head holds the gate"
            );
        }
    }

    #[test]
    fn a_later_items_resolution_of_a_settled_blocker_is_kept_for_the_next() {
        let mut store = Store::open_in_memory().unwrap();
        let (fix, amended, replacement) = ("1".repeat(40), "2".repeat(40), "3".repeat(40));
        delivered_crash(&mut store, &fix, "src/old.rs:2");
        let first = enqueue(&mut store, Some(onto_pr(&fix)));
        let first_run = delivered(&mut store, &first, vec![]);
        let handed = carried(&store, &first_run).unwrap().unwrap().handed;
        let (id, _) = handed.first_key_value().expect("the crash was handed over");
        let mut ledger = budget::load(&store, &first).unwrap();
        ledger.record_outcome(record(&fix, vec![], &[id]));
        budget::save(&mut store, &first, &ledger).unwrap();
        // The next item lost that fix, then resolved the blocker again at its own head.
        let second = enqueue(&mut store, Some(onto_pr(&amended)));
        delivered(
            &mut store,
            &second,
            vec![record(&replacement, vec![], &[id])],
        );

        let last = enqueue(&mut store, Some(onto_pr(&replacement)));
        let run = start(&mut store, &last, "archon/part-1");
        let found = carried(&store, &run).unwrap().unwrap();
        let settled = found.settled.get(id).expect("the blocker stays settled");
        let both = std::collections::BTreeSet::from([fix.clone(), replacement.clone()]);
        assert_eq!(settled.at, both, "each resolving head is kept");
        let own = budget::load(&store, &last).unwrap();
        let mut eval = super::evaluation(true);
        let holds = |at: &str, of: &str| Ok(at == replacement && of == replacement);
        let handoff = (&found.handed, &found.settled);
        super::hold_handed(handoff, &own, &replacement, holds, &mut eval).unwrap();
        assert!(eval.open_blockers.is_empty(), "{:?}", eval.open_blockers);
        assert!(eval.passed, "the replacement fix is in the reviewed head");

        // A later item that raises the handed ID again reopens it.
        let reraise = enqueue(&mut store, Some(onto_pr(&replacement)));
        let again = finding(id, "src/old.rs:2", Some("crash"));
        delivered(
            &mut store,
            &reraise,
            vec![record(&replacement, vec![again], &[])],
        );
        let next = enqueue(&mut store, Some(onto_pr(&replacement)));
        let run = start(&mut store, &next, "archon/part-1");
        let found = carried(&store, &run).unwrap().unwrap();
        assert!(
            found.handed.contains_key(id),
            "a raised-again blocker reopens"
        );
        assert!(!found.settled.contains_key(id));
    }

    #[test]
    fn another_roles_resolution_never_frees_a_raised_again_own_blocker() {
        let repo = super::repo();
        let mut store = Store::open_in_memory().unwrap();
        let item = enqueue(&mut store, None);
        let mut first = start(&mut store, &item, "archon/part-1");
        let failed = StageState::Failed {
            error: "review blocked".into(),
        };
        let mut stage = archon_core::run::StageRun {
            run: first.id.clone(),
            stage_id: "build".into(),
            ..crate::executor::failure_class::tests::stage(failed, Effort::Medium)
        };
        stage.finished_at = Some(archon_core::now());
        store.upsert_stage_run(&stage).unwrap();
        let blocker = finding("CR-1", "src/old.rs:1", Some("naming"));
        let mut ledger = budget::load(&store, &item).unwrap();
        ledger.record_outcome(super::RoleReviewRecord {
            stage_run: stage.id.to_string(),
            ..record(&repo.reviewed, vec![blocker.clone()], &[])
        });
        ledger.record_outcome(super::RoleReviewRecord {
            stage_run: stage.id.to_string(),
            agent: "agt_qa".into(),
            role: Some(VerificationRole::Qa),
            ..record(&repo.reviewed, vec![], &["CR-1"])
        });
        budget::save(&mut store, &item, &ledger).unwrap();
        finish(&mut store, &mut first);

        let retry = start(&mut store, &item, "archon/part-1");
        let found = carried(&store, &retry).unwrap().unwrap();
        assert!(
            found.own_open.is_empty(),
            "QA listed it resolved: {found:?}"
        );
        assert!(found.own_raised.contains("CR-1"), "{found:?}");
        let scope = scope_in(repo.path(), &found, &repo.head).unwrap().unwrap();
        let mut read = super::blocked(&repo.head, vec![blocker]);
        assert!(
            read.freeze(&scope).is_empty(),
            "a raised own ID stays blocking"
        );
        assert!(read.findings.iter().all(|f| f.blocking));
    }

    #[test]
    fn an_older_resolution_landing_late_never_settles_a_newer_raise() {
        late_resolution_stays_open(|head, id| {
            let again = finding(id, "src/old.rs:2", Some("crash"));
            record(head, vec![again], &[])
        });
    }

    #[test]
    fn an_older_resolution_landing_late_never_settles_a_newer_unresolved_report() {
        late_resolution_stays_open(|head, id| {
            let mut left_open = record(head, vec![], &[]);
            let super::RoleRecordKind::Verdict {
                outcome,
                unresolved_findings,
                ..
            } = &mut left_open.kind
            else {
                unreachable!("a verdict record");
            };
            *outcome = super::RoleOutcome::Blocked;
            unresolved_findings.push(id.to_owned());
            left_open
        });
    }

    /// A draft whose newer head leaves a handed blocker open, recorded before its
    /// older head's resolution, hands it over open for the next item.
    fn late_resolution_stays_open(newer_report: fn(&str, &str) -> super::RoleReviewRecord) {
        let mut store = Store::open_in_memory().unwrap();
        let (fix, older, newer, next) = (
            "1".repeat(40),
            "2".repeat(40),
            "3".repeat(40),
            "4".repeat(40),
        );
        let source = delivered_crash(&mut store, &fix, "src/old.rs:2").item;
        let id = &handed_id(&source, VerificationRole::CodeReviewer, "CR-1");
        let draft = enqueue(&mut store, Some(onto_pr(&fix)));
        // The newer head's re-raise is recorded before the older head's resolution.
        delivered(
            &mut store,
            &draft,
            vec![newer_report(&newer, id), record(&older, vec![], &[id])],
        );

        let last = enqueue(&mut store, Some(onto_pr(&newer)));
        let run = start(&mut store, &last, "archon/part-1");
        let found = carried(&store, &run).unwrap().unwrap();
        let settled = found.settled.get(id).expect("the late resolution is kept");
        assert_eq!(
            settled.reraised,
            std::collections::BTreeSet::from([newer.clone()])
        );
        // Heads of one line: each is an ancestor of every later one.
        let holds = |at: &str, of: &str| Ok(at <= of);
        let own = budget::load(&store, &last).unwrap();
        let mut eval = super::evaluation(true);
        let handoff = (&found.handed, &found.settled);
        super::hold_handed(handoff, &own, &next, holds, &mut eval).unwrap();
        assert!(!eval.passed, "the newer raise stays open");
        assert!(eval.open_blockers.values().any(|f| f.id == *id));

        let mut later = found.settled.clone();
        later.get_mut(id).unwrap().at.insert(next.clone());
        let mut eval = super::evaluation(true);
        super::hold_handed((&found.handed, &later), &own, &next, holds, &mut eval).unwrap();
        assert!(eval.passed, "a resolution after the raise settles it");
    }

    #[test]
    fn an_ambiguous_legacy_resolution_never_rebinds_to_the_only_open_source() {
        let mut store = Store::open_in_memory().unwrap();
        let head = "1".repeat(40);
        delivered_crash(&mut store, &head, "src/old.rs:2");
        let mut newer = delivered_crash(&mut store, &head, "src/new.rs:8");
        let resolver = enqueue(&mut store, Some(onto_pr(&head)));
        let resolved = delivered(
            &mut store,
            &resolver,
            vec![record(&head, vec![], &["CR-1"])],
        );
        let verified = RunReview {
            head: head.clone(),
            tree: "3".repeat(40),
        };
        store.record_run_review(&resolved.id, &verified).unwrap();
        let next = enqueue(&mut store, Some(onto_pr(&head)));
        let run = start(&mut store, &next, "archon/part-1");
        let initial = carried(&store, &run).unwrap().unwrap();
        assert_eq!(initial.handed.len(), 2, "the bare ID was ambiguous");

        store.record_run_review(&newer.id, &verified).unwrap();
        let passed = carried(&store, &run).unwrap().unwrap();
        assert_eq!(
            passed.handed.len(),
            1,
            "the pass cannot make the older blocker resolve"
        );
        assert_eq!(
            passed.handed.values().next().unwrap().location.as_deref(),
            Some("src/old.rs:2")
        );

        finish(&mut store, &mut newer);
        delivered(&mut store, &newer.item, vec![]);
        let reordered = carried(&store, &run).unwrap().unwrap();
        assert_eq!(
            reordered.handed, initial.handed,
            "a later delivery cannot rebind the resolution"
        );
    }

    #[test]
    fn a_verified_legacy_pass_can_settle_an_unambiguous_handed_id() {
        let mut store = Store::open_in_memory().unwrap();
        let (read, fixed) = ("1".repeat(40), "2".repeat(40));
        let first = enqueue(&mut store, None);
        delivered(
            &mut store,
            &first,
            vec![record(
                &read,
                vec![finding("agt_a:1", "src/a.rs:3", None)],
                &[],
            )],
        );
        let second = enqueue(&mut store, Some(onto_pr(&read)));
        let second_run = delivered(
            &mut store,
            &second,
            vec![super::RoleReviewRecord {
                agent: "agt_b".into(),
                ..record(&fixed, Vec::new(), &["agt_a:1"])
            }],
        );
        let third = enqueue(&mut store, Some(onto_pr(&fixed)));
        let run = start(&mut store, &third, "archon/part-1");
        assert_eq!(carried(&store, &run).unwrap().unwrap().handed.len(), 1);
        store
            .record_run_review(
                &second_run.id,
                &RunReview {
                    head: fixed.clone(),
                    tree: "3".repeat(40),
                },
            )
            .unwrap();
        let found = carried(&store, &run)
            .unwrap()
            .expect("a reviewed change carries");
        assert!(
            found.handed.is_empty(),
            "agt_a:1 was settled by the second item"
        );
        assert!(found.heads.contains(&fixed) && found.heads.contains(&read));
    }

    #[test]
    fn an_item_settling_its_own_id_keeps_another_items_blocker_of_that_id_open() {
        let mut store = Store::open_in_memory().unwrap();
        let (read, fixed) = ("1".repeat(40), "2".repeat(40));
        let first = enqueue(&mut store, None);
        delivered(
            &mut store,
            &first,
            vec![record(
                &read,
                vec![finding("CR-1", "src/a.rs:3", Some("crash"))],
                &[],
            )],
        );
        let second = enqueue(&mut store, Some(onto_pr(&read)));
        let second_run = delivered(
            &mut store,
            &second,
            vec![
                record(&fixed, vec![finding("CR-1", "src/b.rs:1", None)], &[]),
                super::RoleReviewRecord {
                    agent: "agt_b".into(),
                    ..record(&fixed, Vec::new(), &["CR-1"])
                },
            ],
        );
        let third = enqueue(&mut store, Some(onto_pr(&fixed)));
        let run = start(&mut store, &third, "archon/part-1");
        let before_pass = carried(&store, &run)
            .unwrap()
            .expect("a reviewed change carries");
        assert_eq!(
            before_pass.handed.len(),
            2,
            "the draft hands its own CR-1 too"
        );
        let first_id = handed_id(&first, VerificationRole::CodeReviewer, "CR-1");
        let open = &before_pass.handed[&first_id];
        assert_eq!(open.location.as_deref(), Some("src/a.rs:3"));

        let verified = RunReview {
            head: fixed,
            tree: "3".repeat(40),
        };
        store.record_run_review(&second_run.id, &verified).unwrap();
        let after_pass = carried(&store, &run).unwrap().unwrap();
        assert_eq!(
            after_pass.handed.keys().collect::<Vec<_>>(),
            [&first_id],
            "a verified pass cannot change which source a resolution belongs to"
        );
        assert_eq!(after_pass.handed[&first_id], before_pass.handed[&first_id]);
    }

    #[test]
    fn a_resolution_by_another_role_settles_no_handed_blocker() {
        let mut store = Store::open_in_memory().unwrap();
        let (read, fixed) = ("1".repeat(40), "2".repeat(40));
        let first = enqueue(&mut store, None);
        let blocker = finding("CR-1", "src/a.rs:3", None);
        let id = handed_id(&first, blocker.role, &blocker.id);
        delivered(&mut store, &first, vec![record(&read, vec![blocker], &[])]);
        let second = enqueue(&mut store, Some(onto_pr(&read)));
        delivered(
            &mut store,
            &second,
            vec![super::RoleReviewRecord {
                agent: "agt_b".into(),
                role: Some(VerificationRole::Qa),
                ..record(&fixed, Vec::new(), &[&id])
            }],
        );
        let third = enqueue(&mut store, Some(onto_pr(&fixed)));
        let run = start(&mut store, &third, "archon/part-1");
        let found = carried(&store, &run).unwrap().unwrap();
        assert!(
            found.handed.contains_key(&id),
            "only code_reviewer settles CR-1"
        );
    }

    #[test]
    fn a_fresh_retry_of_an_onto_item_carries_nothing_from_the_pull_request() {
        let mut store = Store::open_in_memory().unwrap();
        let read = "1".repeat(40);
        let first = enqueue(&mut store, None);
        delivered(
            &mut store,
            &first,
            vec![record(
                &read,
                vec![finding("agt_a:1", "src/a.rs:3", None)],
                &[],
            )],
        );
        let later = enqueue(&mut store, Some(onto_pr(&read)));
        let mut item = store.item(&later).unwrap();
        item.fresh_retries = 1;
        store.update_item(&item).unwrap();
        let run = start(&mut store, &later, "archon/part-1-fresh-1");
        assert_eq!(
            carried(&store, &run).unwrap(),
            None,
            "a fresh retry is reviewed in full"
        );
    }

    #[test]
    fn an_item_with_no_earlier_review_carries_nothing() {
        let mut store = Store::open_in_memory().unwrap();
        let item = enqueue(&mut store, None);
        let run = start(&mut store, &item, "archon/new");
        assert_eq!(carried(&store, &run).unwrap(), None);
    }
}
