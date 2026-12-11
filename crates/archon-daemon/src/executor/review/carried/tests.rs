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
    git(repo, &["commit", "-qm", path]);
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
            outcome: RoleOutcome::Blocked,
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
            finding("agt_r:1", "src/old.rs:1", Some("correctness")),
            finding("agt_r:2", "src/old.rs:1", Some("crash")),
            finding("agt_r:3", "src/new.rs:1", None),
        ],
    );
    assert_eq!(read.freeze(&scope), vec!["agt_r:1".to_owned()]);
    let blocking: Vec<&str> = (read.findings.iter())
        .filter(|f| f.blocking)
        .map(|f| f.id.as_str())
        .collect();
    assert_eq!(blocking, ["agt_r:2", "agt_r:3"]);
    assert_eq!(read.outcome, RoleOutcome::Blocked);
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
    let mut read = blocked(&repo.head, vec![finding("agt_r:1", "src/old.rs:1", None)]);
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
        handed: BTreeMap::from([(
            "agt_other:2".to_owned(),
            finding("agt_other:2", "src/old.rs:1", None),
        )]),
    };
    let scope = scope_in(repo.path(), &carried, &repo.head)
        .unwrap()
        .unwrap();
    let mut read = blocked(
        &repo.head,
        vec![
            finding("agt_old:1", "src/old.rs:1", None),
            finding("agt_other:2", "src/old.rs:1", None),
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
    let mut ledger = ReviewBudgetLedger::default();
    let mut eval = evaluation(true);
    hold_handed(&handed, &ledger, &mut eval);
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
        .push(record(&"5".repeat(40), Vec::new(), &["agt_other:2"]));
    let mut eval = evaluation(true);
    hold_handed(&handed, &ledger, &mut eval);
    assert!(
        eval.passed && eval.open_blockers.is_empty(),
        "a resolved ID is settled"
    );
}

#[test]
fn the_reviewer_rule_names_the_baseline_the_exceptions_and_carried_ids() {
    let carried = Carried {
        heads: vec!["6".repeat(40)],
        own_open: BTreeSet::from(["agt_old:1".to_owned()]),
        handed: BTreeMap::new(),
    };
    let text = rule_text(&carried);
    assert!(text.contains(&"6".repeat(40)));
    assert!(text.contains("`\"blocking\": false`") && text.contains("`security`"));
    assert!(text.contains("agt_old:1"));
}
