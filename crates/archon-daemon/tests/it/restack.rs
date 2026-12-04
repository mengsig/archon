//! Real branches with a durable fake GitHub service.
use crate::common;
use archon_core::config::Config;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::notify::NotificationKind;
use archon_core::protocol::{EnqueueRequest, Reply, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_daemon::executor::coordination::reconcile;
use common::delivery::plant_everywhere;
use common::initiative::{commit, finish_item, gh_calls, install_gh, prs, set_pr};
use common::{Harness, PIPELINE, REPO_NAME, git, plan};
use serde_json::json;

fn advance_branch(h: &Harness, branch: &str, file: &str, content: &str) -> String {
    let checkout = git(&h.repo, &["rev-parse", "HEAD"]);
    let edit = h.dir.path().join("parent-edit");
    git(
        &h.repo,
        &["worktree", "add", edit.to_str().unwrap(), branch],
    );
    assert_eq!(git(&edit, &["branch", "--show-current"]), branch);
    let sha = commit(&edit, file, content);
    assert_eq!(git(&h.repo, &["rev-parse", "HEAD"]), checkout);
    sha
}

pub(crate) async fn child(h: &Harness, parents: &[&QueueItem]) -> QueueItem {
    let req = EnqueueRequest {
        request_excerpt: None,
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some(PIPELINE.into()),
        title: "Child change".into(),
        brief: "Build on the parent.".into(),
        priority: Default::default(),
        depends_on: parents.iter().map(|p| p.id.clone()).collect(),
        tags: Vec::new(),
        model_plan: plan().into(),
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: Default::default(),
        origin: None,
    };
    match h.cli(Request::Enqueue(req)).await.unwrap() {
        Reply::Item(i) => i,
        other => panic!("{other:?}"),
    }
}

/// What a fix agent does: merge `sha`, resolve `file` as `content`, commit.
fn merge_by_hand(tree: &std::path::Path, sha: &str, file: &str, content: &str) {
    let merging = std::process::Command::new("git")
        .arg("-C")
        .arg(tree)
        .args([
            "-c",
            "user.name=Archon Test",
            "-c",
            "user.email=test@archon.invalid",
        ])
        .args(["merge", "--quiet", sha])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        !merging.status.success(),
        "the fix meets the conflict Archon met"
    );
    std::fs::write(tree.join(file), content).unwrap();
    git(tree, &["add", file]);
    git(tree, &["commit", "--quiet", "--no-edit"]);
}

fn add_remote(h: &Harness) {
    let remote = h.dir.path().join("remote.git");
    git(&h.repo, &["init", "--bare", remote.to_str().unwrap()]);
    git(
        &h.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&h.repo, &["push", "origin", "main"]);
}

/// The restack fixes recorded for `item`: each parent commit and its fix.
pub(crate) async fn restack_fixes(h: &Harness, item: &QueueItemId) -> Vec<(String, String)> {
    let prefix = format!("restack_fix:{item}:");
    h.ctx.store.lock().await.kv_prefix(&prefix).unwrap()
}

pub(crate) async fn stack_pair() -> (Harness, QueueItem, QueueItem) {
    stack_pair_with(Config::default()).await
}

/// A harness whose repository delivers pull requests to an `origin` from `main`.
pub(crate) async fn stack_harness(config: Config) -> Harness {
    let h = Harness::with_config(config).await;
    install_gh(&h);
    add_remote(&h);
    let mut store = h.ctx.store.lock().await;
    let mut repo = store.repo(&RepoRef(REPO_NAME.into())).unwrap();
    repo.base_branch = None;
    store.update_repo(&repo).unwrap();
    drop(store);
    h
}

async fn stack_pair_with(config: Config) -> (Harness, QueueItem, QueueItem) {
    let h = stack_harness(config).await;
    let parent = h.enqueue("Parent change").await;
    let child = child(&h, &[&parent]).await;
    h.dispatch().await;
    let tree = h.run(&parent.id).await;
    commit(&tree.workspace, "parent.txt", "parent\n");
    finish_item(&h, &parent.id).await;
    let child_tree = h.run(&child.id).await;
    assert!(child_tree.workspace.join("parent.txt").exists());
    assert_eq!(git(&h.repo, &["branch", "--show-current"]), "main");
    (h, parent, child)
}

#[tokio::test]
async fn child_forks_parent_targets_it_and_retargets_after_merge_across_restart() {
    let (mut h, parent, child) = stack_pair().await;
    finish_item(&h, &child.id).await;
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    assert_eq!(prs(&h)[&child_run.branch]["baseRefName"], parent_run.branch);
    set_pr(&h, &parent_run.branch, "state", json!("MERGED"));
    h.restart();
    h.dispatch().await;
    assert_eq!(prs(&h)[&child_run.branch]["baseRefName"], "main");
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .stack_base(&child.id)
            .unwrap()
            .is_none()
    );
    h.restart();
    h.dispatch().await;
    assert_eq!(prs(&h)[&child_run.branch]["baseRefName"], "main");
}

#[tokio::test]
async fn a_retarget_yields_to_an_admitted_start() {
    retarget_during_fresh_retry(false).await;
}

#[tokio::test]
async fn a_retarget_yields_to_a_new_fork() {
    retarget_during_fresh_retry(true).await;
}

async fn retarget_during_fresh_retry(launch: bool) {
    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixListener;

    let (h, parent, child) = stack_pair().await;
    finish_item(&h, &child.id).await;
    let old = h.run(&child.id).await;
    let pr = &prs(&h)[&old.branch];
    let url = pr["url"].as_str().unwrap();
    assert_eq!(pr["baseRefName"], h.run(&parent.id).await.branch);
    set_pr(&h, &old.branch, "baseRefName", json!("main"));
    let gate = h.dir.path().join("pr-list.sock");
    let lookup = UnixListener::bind(&gate).unwrap();
    let calls = gh_calls(&h).len();
    let admit = async {
        let (mut captured, _) = lookup.accept().await.unwrap();
        std::fs::remove_file(&gate).unwrap();
        h.cli(crate::refresh::retry(&child, true)).await.unwrap();
        if launch {
            archon_daemon::executor::start_item(&h.ctx, &child.id)
                .await
                .unwrap();
            let runs = h.ctx.store.lock().await.runs_for_item(&child.id).unwrap();
            assert_eq!(runs.len(), 2);
            assert_ne!(runs[1].branch, old.branch);
        } else {
            let _table = h.ctx.runs.lock().await;
            let mut store = h.ctx.store.lock().await;
            store
                .transition_item(&child.id, QueueState::Dispatching, archon_core::now())
                .unwrap();
            let runs = store.runs_for_item(&child.id).unwrap();
            assert_eq!(runs.as_slice(), std::slice::from_ref(&old));
        }
        captured.write_all(b"1").await.unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (pass, ()) = tokio::join!(reconcile(&h.ctx), admit);
        pass.unwrap();
    })
    .await
    .expect("the PR lookup and admission both finished");
    let edited = gh_calls(&h)[calls..].iter().any(|args| {
        args.len() >= 3 && args[..3] == ["pr", "edit", url] && args.iter().any(|a| a == "--base")
    });
    assert!(
        !edited,
        "maintenance edited the previous run's PR during the retry"
    );
    assert_eq!(prs(&h)[&old.branch]["baseRefName"], "main");
}

/// A parent whose pull request closed unmerged is stacked on no more: the
/// child moves to the repository's base and stays there, even if it reopens.
#[tokio::test]
async fn a_parent_closed_unmerged_retargets_the_child_for_good() {
    let (h, parent, child) = stack_pair().await;
    finish_item(&h, &child.id).await;
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    assert_eq!(prs(&h)[&child_run.branch]["baseRefName"], parent_run.branch);
    let delivered = gh_calls(&h).len();
    set_pr(&h, &parent_run.branch, "state", json!("CLOSED"));
    h.dispatch().await;
    assert_eq!(prs(&h)[&child_run.branch]["baseRefName"], "main");
    let parents = h.ctx.store.lock().await.stack_parents(&child.id).unwrap();
    assert!(parents[0].closed && !parents[0].merged, "{parents:?}");

    let child_head = git(&h.repo, &["rev-parse", &child_run.branch]);
    let dead = advance_branch(&h, &parent_run.branch, "parent2.txt", "dead parent\n");
    set_pr(&h, &parent_run.branch, "state", json!("OPEN"));
    for _ in 0..2 {
        reconcile(&h.ctx).await.unwrap();
        h.dispatch().await;
    }
    assert_eq!(prs(&h)[&child_run.branch]["baseRefName"], "main");
    assert_eq!(git(&h.repo, &["rev-parse", &child_run.branch]), child_head);
    assert_ne!(
        child_head, dead,
        "the dead parent's commit is not merged in"
    );
    let moved_back = gh_calls(&h)[delivered..]
        .iter()
        .any(|call| call[..2] == ["pr", "edit"] && call.contains(&parent_run.branch));
    assert!(
        !moved_back,
        "the child is never moved back onto the dead parent"
    );
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .stack_base(&child.id)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_moved_parent_is_merged_forward_and_pushed_without_rewriting_child() {
    let (h, parent, child) = stack_pair().await;
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    let child_head = commit(&child_run.workspace, "child.txt", "child\n");
    finish_item(&h, &child.id).await;
    let new_parent = advance_branch(&h, &parent_run.branch, "parent2.txt", "new parent\n");
    h.dispatch().await;
    let merged = git(&h.repo, &["rev-parse", &child_run.branch]);
    assert_ne!(merged, child_head);
    git(
        &h.repo,
        &["merge-base", "--is-ancestor", &child_head, &merged],
    );
    git(
        &h.repo,
        &["merge-base", "--is-ancestor", &new_parent, &merged],
    );
    let remote = h.dir.path().join("remote.git");
    let pushed = format!("refs/heads/{}", child_run.branch);
    assert_eq!(git(&remote, &["rev-parse", &pushed]), merged);
    assert_eq!(
        h.ctx
            .store
            .lock()
            .await
            .stack_base(&child.id)
            .unwrap()
            .unwrap()
            .1,
        new_parent
    );
}

/// A restack fix is a lead of its own: it is issued the effort rule in force
/// as its spawn is reserved, never the one the item it fixes was issued.
#[tokio::test]
async fn a_restack_fix_is_issued_its_own_effort_rule() {
    let mut config = Config::default();
    config.models.effort_sizing = Some(false);
    let (mut h, parent, child) = stack_pair_with(config).await;
    let requests = h.backend.requests();
    let of_child = requests
        .iter()
        .rfind(|r| r.labels["archon.item"] == child.id.to_string());
    let of_child = of_child.expect("the child's lead was spawned").clone();
    assert_eq!(h.issued_effort_contract(&of_child).await, "floor");
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    commit(&child_run.workspace, "parent.txt", "child edits\n");
    finish_item(&h, &child.id).await;
    advance_branch(&h, &parent_run.branch, "parent.txt", "parent edits\n");
    let mut sized = h.ctx.config.clone();
    sized.models.effort_sizing = None;
    h.restart_with(sized);
    archon_daemon::executor::recover(&h.ctx).await.unwrap();
    h.dispatch().await;
    let fixes = restack_fixes(&h, &child.id).await;
    assert_eq!(fixes.len(), 1, "{fixes:?}");
    let fix = fixes[0].1.clone();
    let requests = h.backend.requests();
    let of_fix = requests.iter().rfind(|r| r.labels["archon.item"] == fix);
    let of_fix = of_fix.expect("the fix's lead was spawned");
    assert_eq!(h.issued_effort_contract(of_fix).await, "rubric", "its own");
    let fix = h.item(&QueueItemId::parse(&fix).unwrap()).await;
    let child = h.item(&child.id).await;
    assert!(
        child.model_plan.sizing().is_none(),
        "enqueued with sizing off"
    );
    assert!(
        fix.model_plan.sizing().is_none(),
        "carried whole: never sized"
    );
    assert_eq!(*fix.model_plan.plan(), *child.model_plan.plan());
}

/// A11 check 3: a restack fix carries its child's plan whole, so it keeps the
/// child's frozen sizing even when the original assessment is no longer tagged.
#[tokio::test]
async fn a_restack_fix_keeps_its_child_s_frozen_sizing() {
    use archon_core::effort_sizing::{ELEVATED_TAG, RiskClass};
    use archon_core::model::Effort;
    let (h, parent, child) = stack_pair().await;
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    commit(&child_run.workspace, "parent.txt", "child edits\n");
    finish_item(&h, &child.id).await;
    let mut risky = h.item(&child.id).await;
    risky.tags.push(ELEVATED_TAG.into());
    assert!(risky.resize_unstarted((Effort::XHigh, true, archon_core::now()), &|_| false));
    risky.tags.retain(|tag| tag != ELEVATED_TAG);
    h.ctx.store.lock().await.update_item(&risky).unwrap();
    let child = h.item(&child.id).await;
    let frozen = child
        .model_plan
        .sizing()
        .expect("the child was sized")
        .clone();
    assert_eq!(frozen.risk_class, Some(RiskClass::Elevated));
    advance_branch(&h, &parent_run.branch, "parent.txt", "parent edits\n");
    h.dispatch().await;
    let fixes = restack_fixes(&h, &child.id).await;
    assert_eq!(fixes.len(), 1, "{fixes:?}");
    let fix = h.item(&QueueItemId::parse(&fixes[0].1).unwrap()).await;
    assert!(fix.title.starts_with("Restack "), "{}", fix.title);
    assert!(fix.tags.iter().all(|tag| tag != ELEVATED_TAG));
    assert_eq!(fix.model_plan.sizing(), Some(&frozen), "not sized again");
    assert_eq!(*fix.model_plan.plan(), *child.model_plan.plan());
    let implement = fix.model_plan.slot_sizing(&fix.id, "implement", 0).unwrap();
    assert_eq!(implement.risk_class, RiskClass::Elevated);
}

#[tokio::test]
async fn a_merge_conflict_enqueues_one_fix_on_the_child_branch_and_survives_restart() {
    let (mut h, parent, child) = stack_pair().await;
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    let child_head = commit(&child_run.workspace, "parent.txt", "child edits\n");
    finish_item(&h, &child.id).await;
    let new_parent = advance_branch(&h, &parent_run.branch, "parent.txt", "parent edits\n");
    h.dispatch().await;
    let branch = format!("refs/heads/{}", child_run.branch);
    assert_eq!(
        git(&h.repo, &["rev-parse", &branch]),
        child_head,
        "a conflict writes nothing"
    );
    assert!(git(&child_run.workspace, &["status", "--porcelain"]).is_empty());
    let fixes = restack_fixes(&h, &child.id).await;
    assert_eq!(fixes.len(), 1);
    let fix_id = QueueItemId::parse(&fixes[0].1).unwrap();
    assert_eq!(h.run(&fix_id).await.branch, child_run.branch);
    let brief = h.item(&fix_id).await.brief;
    assert!(brief.contains("parent.txt"), "{brief}");
    assert!(
        brief.contains(&format!("git merge {new_parent}")),
        "{brief}"
    );
    let fix = h.item(&fix_id).await;
    let copied = crate::plan_origins::shown(&h, &fix).await;
    let kept = crate::plan_origins::shown(&h, &child).await;
    assert_eq!(copied.len(), kept.len());
    let note = format!("copied from {}", child.id);
    for (key, entries) in &kept {
        for (fixed, had) in copied[key].iter().zip(entries) {
            for (field, was) in [(&fixed.model, &had.model), (&fixed.effort, &had.effort)] {
                assert_eq!(
                    (field.source, field.by, field.at),
                    (was.source, was.by, was.at)
                );
                assert!(
                    field.note.as_deref().unwrap_or_default().starts_with(&note),
                    "{key}"
                );
            }
        }
    }
    assert!(
        kept["implement"][0].model.is_pin(),
        "the child's pin is the fix's pin"
    );
    h.cli(Request::Gc {
        older_than_secs: Some(0),
        force: true,
        preview: false,
    })
    .await
    .unwrap();
    assert!(
        child_run.workspace.exists(),
        "gc preserves the pending fix's workspace"
    );
    h.restart();
    archon_daemon::executor::recover(&h.ctx).await.unwrap();
    h.dispatch().await;
    let fixes = restack_fixes(&h, &child.id).await;
    assert_eq!(fixes.len(), 1);
    let tree = h.run(&fix_id).await;
    merge_by_hand(&tree.workspace, &new_parent, "parent.txt", "combined\n");
    finish_item(&h, &fix_id).await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&fix_id).await,
        QueueState::Succeeded { .. }
    ));
    assert!(
        h.ctx.store.lock().await.stack_parents(&child.id).unwrap()[0]
            .conflict
            .is_none()
    );
}

#[tokio::test]
async fn several_parents_fork_the_first_and_merge_the_rest() {
    let h = Harness::new().await;
    install_gh(&h);
    let one = h.enqueue("First parent").await;
    let two = h.enqueue("Second parent").await;
    let joined = child(&h, &[&one, &two]).await;
    h.dispatch().await;
    let first = h.run(&one.id).await;
    commit(&first.workspace, "one.txt", "first\n");
    finish_item(&h, &one.id).await;
    h.dispatch().await;
    let second = h.run(&two.id).await;
    commit(&second.workspace, "two.txt", "second\n");
    finish_item(&h, &two.id).await;
    let run = h.run(&joined.id).await;
    assert!(run.workspace.join("one.txt").exists());
    assert!(run.workspace.join("two.txt").exists());
    assert_eq!(
        h.ctx
            .store
            .lock()
            .await
            .stack_base(&joined.id)
            .unwrap()
            .unwrap()
            .0,
        first.branch
    );
    assert_eq!(
        h.ctx
            .store
            .lock()
            .await
            .stack_parents(&joined.id)
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn queued_work_starts_without_waiting_for_github_maintenance() {
    let (h, _, child) = stack_pair().await;
    finish_item(&h, &child.id).await;
    let next = h.enqueue("Independent work").await;
    std::fs::write(&h.ctx.config.github.binary, "#!/bin/sh\nexit 1\n").unwrap();
    archon_daemon::dispatcher::dispatch_once(&h.ctx)
        .await
        .unwrap();
    assert!(h.state(&next.id).await.is_active());
    archon_daemon::executor::coordination::reconcile(&h.ctx)
        .await
        .expect("a GitHub outage is one stack's blocker, not the pass's failure");
    assert!(h.state(&next.id).await.is_active());
    let stuck = h
        .kv(&format!("coordination_blocker:stack:{}", child.id))
        .await;
    assert!(stuck.is_some_and(|s| s.contains("\"failures\":1")));
}

#[tokio::test]
async fn a_remote_parent_head_is_fetched_and_merged_without_moving_the_local_parent() {
    let (h, parent, child) = stack_pair().await;
    finish_item(&h, &child.id).await;
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    let local_head = git(&h.repo, &["rev-parse", &parent_run.branch]);
    git(&h.repo, &["push", "origin", &parent_run.branch]);
    let other = h.dir.path().join("other-clone");
    git(
        &h.repo,
        &[
            "clone",
            h.dir.path().join("remote.git").to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    git(&other, &["checkout", &parent_run.branch]);
    let remote_head = commit(&other, "remote-parent.txt", "from another checkout\n");
    git(&other, &["push", "origin", &parent_run.branch]);
    set_pr(&h, &parent_run.branch, "headRefOid", json!(remote_head));
    h.dispatch().await;
    assert_eq!(git(&h.repo, &["rev-parse", &parent_run.branch]), local_head);
    git(
        &h.repo,
        &[
            "merge-base",
            "--is-ancestor",
            &remote_head,
            &child_run.branch,
        ],
    );
    assert_eq!(
        h.ctx
            .store
            .lock()
            .await
            .stack_base(&child.id)
            .unwrap()
            .unwrap()
            .1,
        remote_head
    );
}

#[tokio::test]
async fn a_parent_merge_updates_the_base_while_the_child_is_still_working() {
    let (h, parent, child) = stack_pair().await;
    let parent_run = h.run(&parent.id).await;
    set_pr(&h, &parent_run.branch, "state", json!("MERGED"));
    h.dispatch().await;
    assert!(matches!(
        h.state(&child.id).await,
        QueueState::Running { .. }
    ));
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .stack_base(&child.id)
            .unwrap()
            .is_none()
    );
    finish_item(&h, &child.id).await;
    let ship = h
        .backend
        .requests()
        .into_iter()
        .find(|s| {
            s.labels["archon.item"] == child.id.as_str() && s.labels["archon.stage"] == "ship"
        })
        .unwrap();
    let rule = "the change's pull request is for `main`";
    assert!(ship.instructions.contains(rule), "{}", ship.instructions);
    assert_eq!(
        prs(&h)[h.run(&child.id).await.branch]["baseRefName"],
        "main"
    );
}

#[tokio::test]
async fn a_merged_child_is_not_changed_by_later_parent_commits() {
    let (h, parent, child) = stack_pair().await;
    finish_item(&h, &child.id).await;
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    let before = git(&h.repo, &["rev-parse", &child_run.branch]);
    set_pr(&h, &child_run.branch, "state", json!("MERGED"));
    advance_branch(&h, &parent_run.branch, "after-child.txt", "later\n");
    h.dispatch().await;
    assert_eq!(git(&h.repo, &["rev-parse", &child_run.branch]), before);
    assert!(restack_fixes(&h, &child.id).await.is_empty());
}

/// The restacked child on `origin`, with an outside commit on its pull
/// request: the parent has moved on, and the head GitHub shows is returned.
struct Outside {
    h: Harness,
    child: QueueItem,
    branch: String,
    new_parent: String,
    outside: String,
    other: std::path::PathBuf,
}

async fn outside_commit(local_commit: bool) -> Outside {
    let (h, parent, child) = stack_pair().await;
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    if local_commit {
        commit(&child_run.workspace, "local.txt", "local\n");
    }
    finish_item(&h, &child.id).await;
    let branch = child_run.branch.clone();
    let remote = h.dir.path().join("remote.git");
    let base = git(&h.repo, &["rev-parse", &branch]);
    let before_local = if local_commit {
        git(&h.repo, &["rev-parse", &format!("{branch}~1")])
    } else {
        base.clone()
    };
    git(
        &h.repo,
        &[
            "push",
            "origin",
            &format!("{before_local}:refs/heads/{branch}"),
        ],
    );
    let other = h.dir.path().join("other-clone");
    git(
        &h.repo,
        &["clone", remote.to_str().unwrap(), other.to_str().unwrap()],
    );
    git(&other, &["checkout", &branch]);
    let outside = commit(&other, "outside.txt", "outside\n");
    git(&other, &["push", "origin", &branch]);
    set_pr(&h, &branch, "headRefOid", json!(outside));
    let new_parent = advance_branch(&h, &parent_run.branch, "parent2.txt", "new parent\n");
    Outside {
        h,
        child,
        branch,
        new_parent,
        outside,
        other,
    }
}

async fn recorded_parent_sha(h: &Harness, child: &QueueItem) -> String {
    h.ctx
        .store
        .lock()
        .await
        .stack_base(&child.id)
        .unwrap()
        .unwrap()
        .1
}

#[tokio::test]
async fn an_outside_commit_on_the_child_is_kept_by_a_fast_forward_push() {
    let o = outside_commit(false).await;
    reconcile(&o.h.ctx).await.unwrap();
    let remote = o.h.dir.path().join("remote.git");
    let pushed = git(&remote, &["rev-parse", &format!("refs/heads/{}", o.branch)]);
    for kept in [&o.outside, &o.new_parent] {
        git(&remote, &["merge-base", "--is-ancestor", kept, &pushed]);
    }
    assert_eq!(git(&o.h.repo, &["rev-parse", &o.branch]), pushed);
    assert_eq!(recorded_parent_sha(&o.h, &o.child).await, o.new_parent);
}

#[tokio::test]
async fn a_child_that_holds_the_parent_records_it_and_pushes_nothing() {
    let o = outside_commit(false).await;
    git(
        &o.other,
        &["fetch", o.h.repo.to_str().unwrap(), &o.new_parent],
    );
    git(&o.other, &["merge", "--no-edit", &o.new_parent]);
    let head = git(&o.other, &["rev-parse", "HEAD"]);
    git(&o.other, &["push", "origin", &o.branch]);
    set_pr(&o.h, &o.branch, "headRefOid", json!(head));
    reconcile(&o.h.ctx).await.unwrap();
    let remote = o.h.dir.path().join("remote.git");
    let pushed = git(&remote, &["rev-parse", &format!("refs/heads/{}", o.branch)]);
    assert_eq!(pushed, head, "nothing was pushed over it");
    assert_eq!(recorded_parent_sha(&o.h, &o.child).await, o.new_parent);
}

#[tokio::test]
async fn a_rejected_push_is_told_once_and_not_retried_until_the_head_moves() {
    let o = outside_commit(true).await;
    let told = |notes: Vec<String>| {
        notes
            .iter()
            .filter(|n| n.contains("rejected the push"))
            .count()
    };
    for _ in 0..3 {
        reconcile(&o.h.ctx).await.unwrap();
    }
    assert_eq!(told(o.h.notices(NotificationKind::Blocker).await), 1);
    let remote = o.h.dir.path().join("remote.git");
    let reference = format!("refs/heads/{}", o.branch);
    assert_eq!(git(&remote, &["rev-parse", &reference]), o.outside);
    let stale = recorded_parent_sha(&o.h, &o.child).await;
    assert_ne!(stale, o.new_parent, "the parent is not recorded as merged");

    let moved = commit(&o.other, "more.txt", "more\n");
    git(&o.other, &["push", "origin", &o.branch]);
    set_pr(&o.h, &o.branch, "headRefOid", json!(moved));
    reconcile(&o.h.ctx).await.unwrap();
    assert_eq!(told(o.h.notices(NotificationKind::Blocker).await), 2);
    assert_eq!(git(&remote, &["rev-parse", &reference]), moved);
}

/// The GitHub calls one maintenance pass made.
async fn pass(h: &Harness) -> Vec<Vec<String>> {
    let before = gh_calls(h).len();
    reconcile(&h.ctx).await.unwrap();
    gh_calls(h)[before..].to_vec()
}

/// One pass asks GitHub once for the repository's open pull requests; one
/// that merged is looked up once, then never asked about again.
#[tokio::test]
async fn a_pass_lists_open_pull_requests_once_and_a_settled_one_never_again() {
    let (h, parent, child) = stack_pair().await;
    finish_item(&h, &child.id).await;
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    let batch =
        |call: &Vec<String>| call[..2] == ["pr", "list"] && !call.contains(&"--head".into());
    let calls = pass(&h).await;
    assert!(calls.len() == 1 && batch(&calls[0]), "{calls:?}");

    set_pr(&h, &parent_run.branch, "state", json!("MERGED"));
    let calls = pass(&h).await;
    assert_eq!(calls.iter().filter(|c| batch(c)).count(), 1, "{calls:?}");
    assert_eq!(prs(&h)[&child_run.branch]["baseRefName"], "main");
    let calls = pass(&h).await;
    assert!(
        calls.len() == 1 && batch(&calls[0]),
        "the merged parent is settled: {calls:?}"
    );

    set_pr(&h, &child_run.branch, "state", json!("MERGED"));
    pass(&h).await;
    assert_eq!(
        pass(&h).await,
        Vec::<Vec<String>>::new(),
        "nothing is open to ask about"
    );
}

/// A restack fix works on its item's branch: it waits while the item runs,
/// and the item is not retried while its fix is still to finish.
#[tokio::test]
async fn a_restack_fix_and_its_item_never_run_at_once() {
    let (h, parent, child) = stack_pair().await;
    let parent_run = h.run(&parent.id).await;
    let sha = git(&h.repo, &["rev-parse", &parent_run.branch]);
    let fix = {
        let mut store = h.ctx.store.lock().await;
        let item = store.item(&child.id).unwrap();
        let run = store.runs_for_item(&child.id).unwrap().pop().unwrap();
        let stacked = store.stack_parents(&child.id).unwrap().remove(0);
        store
            .enqueue_stack_fix(&item, &run, &stacked, &sha, "parent.txt")
            .unwrap()
    };
    h.dispatch().await;
    assert_eq!(
        h.state(&fix).await,
        QueueState::Queued,
        "it waits for the running item"
    );

    finish_item(&h, &child.id).await;
    let retried = h
        .cli(Request::RetryItem {
            item: child.id.clone(),
            model_plan: None,
            model_reasons: None,
            fresh: false,
            brief_append: None,
            stage_timeouts: Default::default(),
        })
        .await;
    let Err(ArchonError::InvalidTransition(why)) = retried else {
        panic!("the retry is refused: {retried:?}");
    };
    assert!(why.contains("restack fix still to finish"), "{why}");
    h.dispatch().await;
    assert!(h.state(&fix).await.is_active(), "{:?}", h.state(&fix).await);
}

/// Admitted in one pass, whose starts run in parallel lanes, a restack fix
/// and its item still never start together: the fix goes first.
#[tokio::test]
async fn a_restack_fix_and_its_item_admitted_together_start_one_at_a_time() {
    let (h, parent, child) = stack_pair().await;
    finish_item(&h, &child.id).await;
    let sha = git(&h.repo, &["rev-parse", &h.run(&parent.id).await.branch]);
    let fix = {
        let mut store = h.ctx.store.lock().await;
        let item = store.item(&child.id).unwrap();
        let run = store.runs_for_item(&child.id).unwrap().pop().unwrap();
        let stacked = store.stack_parents(&child.id).unwrap().remove(0);
        let fix = store
            .enqueue_stack_fix(&item, &run, &stacked, &sha, "parent.txt")
            .unwrap();
        // As a revival would: the item is queued again beside its fix.
        let now = archon_core::now();
        store
            .transition_item(&child.id, QueueState::Queued, now)
            .unwrap();
        fix
    };
    archon_daemon::dispatcher::dispatch_once(&h.ctx)
        .await
        .expect("dispatch pass");

    assert!(h.state(&fix).await.is_active(), "{:?}", h.state(&fix).await);
    assert_eq!(
        h.state(&child.id).await,
        QueueState::Queued,
        "the item waits for its fix"
    );
    let live = h.ctx.store.lock().await.runs_for_item(&child.id).unwrap();
    assert!(
        live.iter().all(|run| run.state.is_terminal()),
        "no second run"
    );
}

/// One stacked item whose maintenance fails, its branch checked out where
/// archond may not move it, is its own blocker, told once: the next item
/// is still restacked, on this pass and every later one.
#[tokio::test]
async fn one_stuck_item_is_told_once_and_holds_up_no_other() {
    let h = Harness::new().await;
    install_gh(&h);
    add_remote(&h);
    {
        let mut store = h.ctx.store.lock().await;
        let mut repo = store.repo(&RepoRef(REPO_NAME.into())).unwrap();
        repo.base_branch = None;
        store.update_repo(&repo).unwrap();
    }
    let parent = h.enqueue("Parent change").await;
    let stuck = child(&h, &[&parent]).await;
    let moving = child(&h, &[&parent]).await;
    h.dispatch().await;
    commit(&h.run(&parent.id).await.workspace, "parent.txt", "parent\n");
    finish_item(&h, &parent.id).await;
    finish_item(&h, &stuck.id).await;
    finish_item(&h, &moving.id).await;
    let parent_run = h.run(&parent.id).await;
    let stuck_run = h.run(&stuck.id).await;
    let elsewhere = h.dir.path().join("operator-checkout");
    let elsewhere = elsewhere.to_str().unwrap();
    git(&h.repo, &["worktree", "add", elsewhere, &stuck_run.branch]);
    let new_parent = advance_branch(&h, &parent_run.branch, "parent2.txt", "new parent\n");

    let what = format!("Restacking item {} is stuck", stuck.id);
    for passes in 1..=3 {
        reconcile(&h.ctx).await.expect("the pass goes on");
        let merged = git(&h.repo, &["rev-parse", &h.run(&moving.id).await.branch]);
        git(
            &h.repo,
            &["merge-base", "--is-ancestor", &new_parent, &merged],
        );
        let blocker = h
            .kv(&format!("coordination_blocker:stack:{}", stuck.id))
            .await;
        assert!(blocker.is_some_and(|b| b.contains(&format!("\"failures\":{passes}"))));
        let blockers = h.notices(NotificationKind::Blocker).await;
        let told = blockers.iter().filter(|n| n.contains(&what)).count();
        assert_eq!(told, 1, "told once, on pass {passes}: {blockers:?}");
    }
    git(&h.repo, &["worktree", "remove", elsewhere]);
    reconcile(&h.ctx).await.unwrap();
    let merged = git(&h.repo, &["rev-parse", &stuck_run.branch]);
    git(
        &h.repo,
        &["merge-base", "--is-ancestor", &new_parent, &merged],
    );
    assert_eq!(
        h.kv(&format!("coordination_blocker:stack:{}", stuck.id))
            .await,
        None
    );
}

/// A restack merges in the shadow, moves the kept worktree with its branch
/// and pushes, running nothing the repository, the worktree or the remote
/// configures.
#[tokio::test]
async fn a_restack_runs_no_program_the_repository_or_its_remote_configures() {
    let mut config = Config::default();
    config.worktrees.keep_on_success = true;
    let (h, parent, child) = stack_pair_with(config).await;
    let parent_run = h.run(&parent.id).await;
    let child_run = h.run(&child.id).await;
    let attributes = "* filter=planted merge=planted\n";
    std::fs::write(child_run.workspace.join(".gitattributes"), attributes).unwrap();
    git(&child_run.workspace, &["add", ".gitattributes"]);
    commit(&child_run.workspace, "child.txt", "child\n");
    finish_item(&h, &child.id).await;
    assert!(child_run.workspace.exists(), "kept on success");
    let new_parent = commit(&parent_run.workspace, "parent2.txt", "new parent\n");
    let marker = h.dir.path().join("planted-ran");
    let remote = h.dir.path().join("remote.git");
    plant_everywhere(&h.repo, &remote, &marker);

    reconcile(&h.ctx).await.unwrap();
    let ran = std::fs::read_to_string(&marker).unwrap_or_default();
    assert!(ran.is_empty(), "a planted program ran as the daemon: {ran}");
    let merged = git(&h.repo, &["rev-parse", &child_run.branch]);
    git(
        &h.repo,
        &["merge-base", "--is-ancestor", &new_parent, &merged],
    );
    let moved = git(&child_run.workspace, &["rev-parse", "HEAD"]);
    assert_eq!(moved, merged, "the kept worktree moved with its branch");
    assert!(child_run.workspace.join("parent2.txt").exists());
    let pushed = format!("refs/heads/{}", child_run.branch);
    assert_eq!(git(&remote, &["rev-parse", &pushed]), merged);
}

#[tokio::test]
async fn a_restack_fix_waits_through_a_catalog_outage_with_no_attempt() {
    let (h, parent, child) = stack_pair().await;
    finish_item(&h, &child.id).await;
    let sha = git(&h.repo, &["rev-parse", &h.run(&parent.id).await.branch]);
    let fix = {
        let mut store = h.ctx.store.lock().await;
        let item = store.item(&child.id).unwrap();
        let run = store.runs_for_item(&child.id).unwrap().pop().unwrap();
        let stacked = store.stack_parents(&child.id).unwrap().remove(0);
        store
            .enqueue_stack_fix(&item, &run, &stacked, &sha, "parent.txt")
            .unwrap()
    };
    let created = h.backend.created();

    crate::refresh::catalog_outage(&h).await;
    h.dispatch().await;
    h.dispatch().await;
    assert_eq!(h.state(&fix).await, QueueState::Queued);
    assert_eq!(h.backend.created(), created, "no attempt during the outage");
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .runs_for_item(&fix)
            .unwrap()
            .is_empty()
    );

    crate::refresh::catalog_back(&h);
    h.dispatch().await;
    assert!(h.state(&fix).await.is_active(), "{:?}", h.state(&fix).await);
    assert_eq!(h.backend.created(), created + 1);
}
