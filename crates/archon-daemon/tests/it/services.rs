//! A server a stage declares in `.archon/services/` outlives that stage's
//! end. A task-required service can also outlive the run.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use archon_core::error::ArchonError;
use archon_core::protocol::{GcReport, Reply, Request};
use archon_core::queue::QueueItem;
use archon_core::queue::QueueState;
use archon_core::run::{KeptService, PipelineRun};

use crate::common::delivery::{FakeGh, add_origin, shipped_by};
use crate::common::team::{branch, start_team, worker};
use crate::common::{self, Harness, REPO_NAME};

/// `sleep 300` orphaned in `cwd`, leading its own group as `setsid cmd &` leaves it.
fn orphan(cwd: &Path) -> i32 {
    start(cwd, "setsid sleep 300 </dev/null >/dev/null 2>&1 & echo $!")
}

fn start(cwd: &Path, command: &str) -> i32 {
    let out = Command::new("sh")
        .args(["-c", command])
        .env("AETHER_ENGINE_RUN", "archon-test")
        .env_remove("AETHER_KEEP_PROCESS")
        .current_dir(cwd)
        .output()
        .expect("sh runs");
    assert!(out.status.success(), "the launching shell exits");
    let pid: i32 = String::from_utf8(out.stdout)
        .expect("a pid")
        .trim()
        .parse()
        .expect("the shell printed the pid");
    assert!(pid > 1, "the shell printed a service PID");
    pid
}

fn start_kept(tree: &Path) -> i32 {
    start(
        tree,
        "AETHER_KEEP_PROCESS=1 setsid -w sh -c 'sleep 300 </dev/null >/dev/null 2>&1 & echo $!'",
    )
}

fn wait_for_sleep(pid: i32) {
    assert!(pid > 1, "waiting on a process the test started");
    let path = format!("/proc/{pid}/comm");
    let deadline = Instant::now() + Duration::from_secs(2);
    while std::fs::read_to_string(&path).as_deref().ok() != Some("sleep\n") {
        assert!(Instant::now() < deadline, "PID {pid} did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether `pid` runs: listed, and neither a zombie nor dead.
fn runs(pid: i32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = stat
        .rsplit_once(") ")
        .and_then(|(_, rest)| rest.chars().next());
    !matches!(state, Some('Z' | 'X'))
}

/// Whether `pid` ends within a few seconds.
fn ends(pid: i32) -> bool {
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        if !runs(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn declare(tree: &Path, name: &str, pid: i32) {
    let services = tree.join(".archon/services");
    std::fs::create_dir_all(&services).unwrap();
    std::fs::write(services.join(format!("{name}.pid")), format!("{pid}\n")).unwrap();
}

/// Kills what a failed test leaves running.
struct Started(Vec<i32>);

impl Drop for Started {
    fn drop(&mut self) {
        for pid in self.0.iter().filter(|&&pid| runs(pid)) {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_declared_service_outlives_its_stage_and_ends_with_the_run() {
    let h = Harness::new().await;
    let item = h.enqueue("serve the app for review").await;
    h.dispatch().await;
    let tree = h.run(&item.id).await.workspace;
    let (server, stray) = (orphan(&tree), orphan(&tree));
    let _started = Started(vec![server, stray]);
    declare(&tree, "web", server);

    h.settle_running(|_| common::completed("the app serves on :8080"))
        .await;
    h.dispatch().await;
    assert!(ends(stray), "the stage end reaps what nobody declared");
    assert!(runs(server), "the declared server serves the next stage");
    assert!(!h.running().await.is_empty(), "the run went on to review");

    let cancel = Request::CancelItem {
        item: item.id.clone(),
        reason: None,
    };
    h.cli(cancel).await.expect("cancel");
    assert!(ends(server), "the run's end stops the service");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_task_required_service_survives_run_settlement() {
    let h = Harness::new().await;
    let item = h.enqueue("leave the app serving after the run").await;
    h.dispatch().await;
    let tree = h.run(&item.id).await.workspace;
    let kept = start_kept(&tree);
    let normal = orphan(&tree);
    let unregistered = start_kept(&tree);
    let _started = Started(vec![kept, normal, unregistered]);
    wait_for_sleep(unregistered);
    for (name, pid) in [("deliverable", kept), ("review-only", normal)] {
        wait_for_sleep(pid);
        declare(&tree, name, pid);
    }
    h.cli(Request::CancelItem {
        item: item.id.clone(),
        reason: None,
    })
    .await
    .expect("settle the run");
    assert!(ends(normal), "the ordinary service was stopped");
    assert!(ends(unregistered), "handoff requires PID registration");
    assert!(runs(kept), "the task-required service survived");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn fresh_retry_cannot_expose_a_live_service_to_unforced_gc() {
    let h = Harness::new().await;
    let item = h.enqueue("leave a service up after cancellation").await;
    h.dispatch().await;
    let run = h.run(&item.id).await;
    let kept = start_kept(&run.workspace);
    let _started = Started(vec![kept]);
    wait_for_sleep(kept);
    declare(&run.workspace, "deliverable", kept);

    let cache = h
        .ctx
        .paths
        .cache()
        .join(REPO_NAME)
        .join("items")
        .join(item.id.as_str());
    assert!(cache.is_dir(), "the run has a build cache");
    let cancel = || Request::CancelItem {
        item: item.id.clone(),
        reason: None,
    };
    h.cli(cancel()).await.expect("cancel the first run");
    assert!(runs(kept), "the service was handed off");
    assert_handoff_recorded(&h, &run, kept).await;
    let fresh = h.cli(retry_service_item(&item, true)).await;
    if fresh.is_err() {
        h.cli(retry_service_item(&item, false))
            .await
            .expect("reuse the service worktree");
    }
    h.cli(cancel()).await.expect("cancel the queued retry");
    let preview = collect(&h, true).await;
    let sweep = collect(&h, false).await;
    assert!(
        runs(kept) && run.workspace.is_dir() && cache.is_dir(),
        "unforced GC must keep the live service's workspace and cache: {sweep:?}"
    );
    for report in [preview, sweep] {
        assert!(
            report.skipped.iter().any(|(tree, why)| {
                tree == &run.workspace && why.contains("task-required service is running")
            }),
            "{report:?}"
        );
    }
    assert!(
        matches!(fresh, Err(ArchonError::InvalidTransition(why)) if why.contains("task-required service") && why.contains(&kept.to_string())),
        "fresh retry must explain which service prevents the move"
    );
}

fn retry_service_item(item: &QueueItem, fresh: bool) -> Request {
    Request::RetryItem {
        item: item.id.clone(),
        autonomy: None,
        model_plan: None,
        model_reasons: None,
        fresh,
        brief_append: None,
        stage_timeouts: Default::default(),
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn fresh_retry_cannot_expose_a_team_roles_service() {
    let h = Harness::new().await;
    let (item, run) = start_team(&h, "leave the UI team's app serving").await;
    let ui = worker(&run, "ui");
    let kept = start_kept(&ui);
    let _started = Started(vec![kept]);
    wait_for_sleep(kept);
    declare(&ui, "deliverable", kept);

    h.cli(Request::CancelItem {
        item: item.id.clone(),
        reason: None,
    })
    .await
    .expect("cancel the team run");
    assert!(runs(kept), "the role handed off its service");
    assert_handoff_recorded(&h, &run, kept).await;
    let refused = h.cli(retry_service_item(&item, true)).await;
    assert!(
        matches!(&refused, Err(ArchonError::InvalidTransition(why)) if why.contains(&kept.to_string())),
        "{refused:?}"
    );
    assert!(
        run.workspace.is_dir() && ui.is_dir(),
        "neither workspace moved"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_team_role_cannot_set_aside_its_live_service() {
    a_role_keeps_its_service(true, true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_team_role_cannot_set_aside_a_service_registered_here_but_running_elsewhere() {
    a_role_keeps_its_service(false, true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_team_role_cannot_set_aside_a_service_running_here_but_registered_elsewhere() {
    a_role_keeps_its_service(true, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_team_role_can_be_set_aside_while_an_unrelated_service_runs() {
    a_role_keeps_its_service(false, false).await;
}

#[cfg(target_os = "linux")]
async fn a_role_keeps_its_service(runs_in_role: bool, declares_in_role: bool) {
    let h = Harness::new().await;
    let (item, run) = start_team(&h, "leave the UI team service running").await;
    let ui = worker(&run, "ui");
    let vendor = ui.join("vendor/lib");
    std::fs::create_dir_all(&vendor).unwrap();
    common::git(&vendor, &["init", "--quiet"]);
    std::fs::write(vendor.join("lib.rs"), "lib\n").unwrap();
    common::git(&vendor, &["add", "."]);
    common::git(&vendor, &["commit", "--quiet", "-m", "library"]);
    common::git(&ui, &["add", "vendor/lib"]);
    common::git(&ui, &["commit", "--quiet", "-m", "vendor lib"]);

    let service_tree = if runs_in_role { &ui } else { &run.workspace };
    let registration_tree = if declares_in_role {
        &ui
    } else {
        &run.workspace
    };
    let kept = start_kept(service_tree);
    let _started = Started(vec![kept]);
    wait_for_sleep(kept);
    declare(registration_tree, "deliverable", kept);
    let retry = archon_daemon::worktree::team::ensure_worker(
        &h.repo,
        &run.workspace,
        &ui,
        &branch(&run, "ui", 2),
        &run.branch,
    );
    assert!(runs(kept), "the service is still running");
    if runs_in_role || declares_in_role {
        assert!(
            vendor.join("lib.rs").is_file(),
            "the role's worktree was kept"
        );
        assert!(
            matches!(&retry, Err(ArchonError::InvalidTransition(why)) if why.contains(&kept.to_string())),
            "{retry:?}"
        );
    } else {
        assert!(
            retry
                .expect("the unrelated service permits a retry")
                .is_some()
        );
        assert!(!vendor.exists(), "the role has a fresh worktree");
    }
    h.cli(Request::CancelItem {
        item: item.id,
        reason: None,
    })
    .await
    .expect("cancel the run");
    assert_handoff_recorded(&h, &run, kept).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shipping_keeps_the_service_worktree_and_records_the_pid_in_item_details() {
    let h = Harness::new().await;
    add_origin(&h);
    let gh = FakeGh::install(&h);
    let item = h
        .enqueue_in(
            "direct",
            "ship and leave the app serving",
            Default::default(),
        )
        .await
        .expect("enqueue direct");
    h.dispatch().await;
    let run = h.run(&item.id).await;
    let cache = h
        .ctx
        .paths
        .cache()
        .join(REPO_NAME)
        .join("items")
        .join(item.id.as_str());
    assert!(cache.is_dir(), "the item has a build cache");
    let kept = start_kept(&run.workspace);
    let _started = Started(vec![kept]);
    wait_for_sleep(kept);
    declare(&run.workspace, "deliverable", kept);

    let stage = h.running().await.remove(0);
    let outcome = shipped_by(&h, &stage, "the app is serving", serde_json::json!({})).await;
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert_eq!(gh.count("pr create"), 1, "delivery took place");
    assert!(
        runs(kept) && run.workspace.is_dir(),
        "automatic cleanup spared the service and its tree"
    );
    assert_handoff_recorded(&h, &run, kept).await;
    for preview in [true, false] {
        let report = collect(&h, preview).await;
        assert!(
            report.skipped.iter().any(|(path, why)| {
                path == &run.workspace && why.contains("task-required service is running")
            }),
            "{report:?}"
        );
    }
    assert!(
        runs(kept) && run.workspace.is_dir() && cache.is_dir(),
        "routine gc spared the service, worktree and build cache"
    );
    let status = Command::new("kill").arg(kept.to_string()).status().unwrap();
    assert!(
        status.success() && ends(kept),
        "the operator can stop the service by PID"
    );
    h.dispatch().await;
    assert!(
        !cache.exists(),
        "the cache is released after the service exits"
    );
}

async fn assert_handoff_recorded(h: &Harness, run: &PipelineRun, kept: i32) {
    let Reply::ItemDetail(detail) = h
        .cli(Request::GetItem {
            item: run.item.clone(),
        })
        .await
        .expect("item details")
    else {
        panic!("get_item did not return item details");
    };
    assert_eq!(detail.runs.len(), 1);
    assert_eq!(detail.runs[0].id, run.id);
    assert_eq!(
        detail.runs[0].kept_services,
        [KeptService {
            pid: kept,
            name: "sleep".into()
        }]
    );
}

async fn collect(h: &Harness, preview: bool) -> GcReport {
    let Reply::Gc(report) = h
        .cli(Request::Gc {
            older_than_secs: Some(0),
            force: false,
            preview,
        })
        .await
        .expect("collect settled worktrees")
    else {
        panic!("gc did not return its report");
    };
    assert!(report.failed.is_empty(), "{report:?}");
    *report
}

/// Each team role declares its service in its own worktree, where it works,
/// under one name; neither PID file is committed or merged.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_team_role_s_service_outlives_the_team_stage() {
    let h = Harness::new().await;
    let (item, run) = start_team(&h, "serve the app for review").await;
    let (api, ui) = (worker(&run, "api"), worker(&run, "ui"));
    let (server, other, stray) = (orphan(&api), orphan(&ui), orphan(&ui));
    let kept = start_kept(&ui);
    let _started = Started(vec![server, other, stray, kept]);
    wait_for_sleep(kept);
    declare(&api, "web", server);
    declare(&ui, "web", other);
    declare(&ui, "deliverable", kept);
    // Work beside the PID files, one of them staged by its role.
    std::fs::write(api.join("api.txt"), "api\n").unwrap();
    std::fs::write(ui.join("ui.txt"), "ui\n").unwrap();
    common::git(&ui, &["add", "--all"]);

    h.settle_running(|_| common::completed("the app serves on :8080"))
        .await;
    h.dispatch().await;
    assert!(ends(stray), "the stage end reaps what nobody declared");
    assert!(
        runs(server) && runs(other),
        "both roles' servers serve the review"
    );
    let running = h.running().await;
    assert_eq!(running.len(), 1, "{running:?}");
    assert_eq!(running[0].stage_id, "review");
    let merged = common::git(&run.workspace, &["log", "--name-only", "--format="]);
    assert!(
        merged.contains("api.txt") && merged.contains("ui.txt"),
        "{merged}"
    );
    assert!(!merged.contains(".archon/services"), "{merged}");

    let cancel = Request::CancelItem {
        item: item.id.clone(),
        reason: None,
    };
    h.cli(cancel).await.expect("cancel");
    assert!(ends(server) && ends(other), "the run's end stops both");
    assert!(
        runs(kept),
        "the run hands over the team role's kept process"
    );
    assert_eq!(h.run(&item.id).await.kept_services[0].pid, kept);
}
