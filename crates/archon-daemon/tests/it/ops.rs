//! The operator's upgrade and restart against a fake installer and restart helper.

use crate::common;

use std::path::PathBuf;
use std::time::Duration;

use archon_core::config::{AetherMode, Config};
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::notify::{FeedEntry, NotificationKind};
use archon_core::ops::{
    DEFAULT_DRAIN_SECS, MAX_DRAIN_SECS, RestartControl, UpgradeRequest, UpgradeTarget,
};
use archon_core::protocol::{ClientKind, DaemonStatus, Reply, RepoAdd, Request, WaitingReasonCode};
use archon_core::update_progress::{self, Phase, Snapshot};
use archon_daemon::handlers;
use archon_daemon::ops::{self, Program, RestartPlan};
use common::Harness;
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(10);

fn restart(drain_secs: u64, requeue: bool) -> UpgradeRequest {
    UpgradeRequest {
        archon: None,
        aether: None,
        drain_secs,
        requeue,
        keep_aether: false,
    }
}

fn worker(h: &Harness) -> JoinHandle<Result<(), ArchonError>> {
    tokio::spawn(ops::run(h.ctx.clone()))
}

async fn start(h: &Harness, request: UpgradeRequest) -> String {
    match h.cli(Request::Upgrade(request)).await {
        Ok(Reply::UpgradeStarted { text }) => text,
        other => panic!("upgrade replied {other:?}"),
    }
}

async fn status(h: &Harness) -> DaemonStatus {
    match h.cli(Request::Status(Default::default())).await {
        Ok(Reply::Status(status)) => *status,
        other => panic!("status replied {other:?}"),
    }
}

async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + WAIT;
    while !check().await {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn system_lines(h: &Harness) -> Vec<String> {
    let feed = h.ctx.store.lock().await.feed_after(0, 10_000).unwrap();
    feed.into_iter()
        .filter_map(|item| match item.entry {
            FeedEntry::System { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

async fn handed_off(h: &Harness) {
    tokio::time::timeout(WAIT, h.ctx.ops.stopping())
        .await
        .expect("the restart was handed off");
}

async fn begin_spawn(h: &Harness) -> StageRunId {
    let id = StageRunId::new();
    assert!(h.ctx.runs.lock().await.in_flight.insert(id.clone()));
    id
}

async fn steer(h: &Harness, control: RestartControl) -> String {
    match h.cli(Request::SteerRestart { control }).await {
        Ok(Reply::UpgradeStarted { text }) => text,
        other => panic!("restart control replied {other:?}"),
    }
}

#[tokio::test]
async fn a_restart_holds_dispatch_until_running_work_finishes() {
    let h = Harness::new().await;
    let spawning = begin_spawn(&h).await;
    let worker = worker(&h);

    let text = start(&h, restart(60, false)).await;
    assert!(text.starts_with("Accepted a drained restart"), "{text}");
    eventually("the drain holds dispatch", || async {
        h.ctx.ops.draining()
    })
    .await;
    let waiting = h.enqueue("waits for the restart").await;
    h.dispatch().await;
    let now = status(&h).await;
    let held = now
        .waiting_items
        .iter()
        .find(|row| row.item.id == waiting.id)
        .and_then(|row| row.waiting_reason.as_ref())
        .expect("the new item waits");
    assert_eq!(held.code, WaitingReasonCode::Draining);
    assert!(
        now.upgrade
            .as_deref()
            .is_some_and(|u| u.contains("draining"))
    );
    assert!(h.ops.snapshot().restarts.is_empty(), "nothing restarts yet");

    assert!(h.ctx.runs.lock().await.in_flight.remove(&spawning));
    handed_off(&h).await;
    let plan = RestartPlan {
        restart_aether: true,
    };
    assert_eq!(h.ops.snapshot().restarts, [plan], "dedicated: aetherd too");
    assert!(
        h.kv("upgrade_restart").await.is_some(),
        "recorded for the next archond"
    );
    assert!(h.ctx.ops.draining(), "the hold lasts until archond stops");
    assert_eq!(h.ops.snapshot().installs, [], "a restart installs nothing");
    worker.abort();
}

#[tokio::test]
async fn the_local_updater_owns_the_handoff_and_can_advance_the_drain() {
    let h = Harness::new().await;
    let _spawning = begin_spawn(&h).await;
    let worker = worker(&h);
    let (request, lock) = updater_checkpoint(&h, 30);
    assert!(matches!(
        h.cli(request.clone()).await,
        Err(ArchonError::Invalid(_))
    ));

    lock.lock().unwrap();
    assert!(
        matches!(h.cli(request.clone()).await, Err(ArchonError::Invalid(_))),
        "the general lock alone does not own the checkpoint"
    );
    let _publication = publish_updater(&h, &request);
    let competing = h.cli(Request::Upgrade(restart(30, false))).await;
    assert!(
        matches!(competing, Err(ArchonError::Unavailable(ref text)) if text.contains("local update owns"))
    );
    assert!(matches!(
        h.cli(request).await,
        Ok(Reply::UpgradeStarted { .. })
    ));
    eventually("local handover holds dispatch", || async {
        h.ctx.ops.draining()
    })
    .await;
    steer(&h, RestartControl::Now { keep_aether: false }).await;
    handed_off(&h).await;
    assert!(
        h.ops.snapshot().restarts.is_empty(),
        "the updater starts the replacement"
    );
    assert!(
        system_lines(&h)
            .await
            .iter()
            .any(|line| line.contains("Handing over archond to the local updater"))
    );
    worker.abort();
}

fn updater_checkpoint(h: &Harness, drain_secs: u64) -> (Request, std::fs::File) {
    planned_update(h, drain_secs, false)
}

fn planned_update(h: &Harness, drain_secs: u64, restart_aetherd: bool) -> (Request, std::fs::File) {
    let data = &h.ctx.paths.data_dir;
    std::fs::create_dir_all(data).unwrap();
    let mut progress = Snapshot::new();
    progress.phase = Phase::StopArchond;
    let request = Request::PrepareUpdate {
        id: progress.id.clone(),
        drain_secs,
        requeue: false,
    };
    let plan = update_progress::Handover {
        archond: true,
        restart_archond: true,
        aetherd: true,
        restart_aetherd,
    };
    let record =
        serde_json::to_vec(&serde_json::json!({"progress": progress, "handover": plan})).unwrap();
    std::fs::write(update_progress::path(data), record).unwrap();
    let lock = std::fs::File::create(update_progress::lock_path(data)).unwrap();
    (request, lock)
}

fn publish_updater(h: &Harness, request: &Request) -> update_progress::Publication {
    let Request::PrepareUpdate { id, .. } = request else {
        panic!("an updater prepares a named handover");
    };
    let data = &h.ctx.paths.data_dir;
    assert!(
        update_progress::active(data).unwrap(),
        "the updater holds the general claim"
    );
    assert!(
        update_progress::published_job(data).unwrap().is_none(),
        "no job is published yet"
    );
    update_progress::publish_job(data, id).unwrap()
}

#[tokio::test]
async fn keeping_aether_on_advance_requires_the_updaters_saved_plan() {
    for (mode, restart_aetherd) in [
        (AetherMode::Dedicated, false),
        (AetherMode::Dedicated, true),
        (AetherMode::Shared, true),
    ] {
        let mut config = Config::default();
        config.aether.mode = mode;
        let h = Harness::with_config(config).await;
        let _spawning = begin_spawn(&h).await;
        let (request, lock) = planned_update(&h, 30, restart_aetherd);
        lock.lock().unwrap();
        let _publication = publish_updater(&h, &request);
        let worker = worker(&h);
        let Ok(Reply::UpgradeStarted { text }) = h.cli(request).await else {
            panic!("the updater's drain was refused");
        };
        assert_eq!(text.contains("plans to restart"), restart_aetherd, "{text}");
        let control = RestartControl::Now { keep_aether: true };
        let reply = h.cli(Request::SteerRestart { control }).await;
        if restart_aetherd {
            assert!(
                matches!(reply, Err(ArchonError::Invalid(ref text)) if text.contains("includes Archon's aetherd")),
                "{reply:?}"
            );
            eventually(
                "the refused advance leaves the drain in progress",
                || async {
                    status(&h)
                        .await
                        .upgrade
                        .is_some_and(|phase| phase.contains("draining"))
                },
            )
            .await;
            steer(&h, RestartControl::Now { keep_aether: false }).await;
        } else {
            assert!(
                matches!(reply, Ok(Reply::UpgradeStarted { ref text }) if text.contains("aetherd and its stage agents keep running")),
                "{reply:?}"
            );
        }
        handed_off(&h).await;
        assert!(
            h.ops.snapshot().restarts.is_empty(),
            "the updater takes over"
        );
        worker.abort();
    }
}

#[tokio::test]
async fn an_expired_local_handover_releases_dispatch_and_names_the_resume_command() {
    let h = Harness::new().await;
    let _spawning = begin_spawn(&h).await;
    let worker = worker(&h);
    let (request, lock) = updater_checkpoint(&h, 1);
    lock.lock().unwrap();
    let _publication = publish_updater(&h, &request);
    assert!(matches!(
        h.cli(request).await,
        Ok(Reply::UpgradeStarted { .. })
    ));
    tokio::time::timeout(
        Duration::from_secs(4),
        eventually("handover expiry", || async {
            h.notices(NotificationKind::Blocker)
                .await
                .iter()
                .any(|text| {
                    text.contains("Dispatch resumed")
                        && text.contains("archon update --yes --requeue")
                })
        }),
    )
    .await
    .unwrap();
    assert!(!h.ctx.ops.draining());
    assert!(h.ops.snapshot().restarts.is_empty());
    worker.abort();
}

#[tokio::test]
async fn losing_the_updater_during_a_drain_leaves_archond_and_dispatch_running() {
    let h = Harness::new().await;
    let _spawning = begin_spawn(&h).await;
    let worker = worker(&h);
    let (request, lock) = updater_checkpoint(&h, 30);
    lock.lock().unwrap();
    let publication = publish_updater(&h, &request);
    assert!(matches!(
        h.cli(request).await,
        Ok(Reply::UpgradeStarted { .. })
    ));
    eventually("local handover holds dispatch", || async {
        h.ctx.ops.draining()
    })
    .await;
    drop(publication);
    drop(lock);
    steer(&h, RestartControl::Now { keep_aether: false }).await;
    eventually("the lost updater releases dispatch", || async {
        h.notices(NotificationKind::Outcome)
            .await
            .iter()
            .any(|text| text.contains("updater stopped before handover"))
    })
    .await;
    assert!(!h.ctx.ops.draining());
    assert!(h.ops.snapshot().restarts.is_empty());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), h.ctx.ops.stopping())
            .await
            .is_err()
    );
    worker.abort();
}

#[tokio::test]
async fn a_successor_claim_cannot_authorize_the_dead_updaters_handover() {
    let h = Harness::new().await;
    let _spawning = begin_spawn(&h).await;
    let worker = worker(&h);
    let (request, lock) = updater_checkpoint(&h, 30);
    lock.lock().unwrap();
    let publication = publish_updater(&h, &request);
    assert!(matches!(
        h.cli(request).await,
        Ok(Reply::UpgradeStarted { .. })
    ));
    eventually("local handover holds dispatch", || async {
        h.ctx.ops.draining()
    })
    .await;

    // A new worker has the general claim with the old checkpoint still on disk.
    drop(publication);
    let data = &h.ctx.paths.data_dir;
    assert!(update_progress::active(data).unwrap());
    let _successor = update_progress::publish_job(data, "01SUCCESSOR").unwrap();
    steer(&h, RestartControl::Now { keep_aether: false }).await;
    tokio::select! {
        () = h.ctx.ops.stopping() => panic!("the old updater cannot start the replacement"),
        () = eventually("the dead updater's drain is released", || async {
            h.notices(NotificationKind::Outcome)
                .await
                .iter()
                .any(|text| text.contains("updater stopped before handover"))
        }) => {}
    }
    assert!(!h.ctx.ops.draining(), "dispatch resumed");
    assert!(h.ops.snapshot().restarts.is_empty());
    worker.abort();
}

#[tokio::test]
async fn a_restart_that_keeps_aether_hands_off_at_once_while_a_stage_agent_runs() {
    let h = Harness::new().await;
    h.enqueue("keeps running in Aether").await;
    h.dispatch().await;
    let running = h.running().await;
    assert_eq!(running.len(), 1, "one stage agent runs");
    let worker = worker(&h);

    let started = tokio::time::Instant::now();
    let request = UpgradeRequest {
        keep_aether: true,
        ..restart(60, false)
    };
    start(&h, request).await;
    handed_off(&h).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "waited {:?} for an agent Aether keeps",
        started.elapsed()
    );
    let plan = RestartPlan {
        restart_aether: false,
    };
    assert_eq!(h.ops.snapshot().restarts, [plan], "aetherd keeps running");
    assert_eq!(h.running().await, running, "the stage agent still runs");
    let lines = system_lines(&h).await;
    assert!(
        lines
            .iter()
            .any(|t| t.contains("the 1 stage agents still running keep running in Aether")),
        "{lines:?}"
    );
    worker.abort();
}

#[tokio::test]
async fn aetherd_restart_hands_off_while_the_existing_stage_agent_runs() {
    let h = Harness::new().await;
    h.enqueue("Aether recovers me on restart").await;
    h.dispatch().await;
    let running = h.running().await;
    assert_eq!(running.len(), 1);
    let worker = worker(&h);

    start(&h, restart(DEFAULT_DRAIN_SECS, false)).await;
    tokio::time::timeout(Duration::from_secs(3), handed_off(&h))
        .await
        .unwrap();
    assert_eq!(
        h.ops.snapshot().restarts,
        [RestartPlan {
            restart_aether: true
        }]
    );
    assert_eq!(
        h.running().await,
        running,
        "the restart has not requeued the stage"
    );
    assert!(
        system_lines(&h)
            .await
            .iter()
            .any(|line| line.contains("Aether recovers them"))
    );
    worker.abort();
}

#[test]
fn the_drain_default_is_short_and_the_maximum_excludes_half_an_hour() {
    assert_eq!(DEFAULT_DRAIN_SECS, 30);
    assert!(restart(30 * 60, false).check().is_err());
    assert!(restart(MAX_DRAIN_SECS, false).check().is_ok());
}

#[tokio::test]
async fn cancelling_a_drain_releases_dispatch_and_accepts_another_restart() {
    let h = Harness::new().await;
    let spawning = begin_spawn(&h).await;
    let worker = worker(&h);
    start(&h, restart(DEFAULT_DRAIN_SECS, false)).await;
    eventually("the restart is draining", || async { h.ctx.ops.draining() }).await;

    assert!(
        steer(&h, RestartControl::Cancel)
            .await
            .contains("Cancelling")
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        eventually("dispatch is released", || async { !h.ctx.ops.draining() }).await;
    })
    .await
    .unwrap();
    assert!(h.ops.snapshot().restarts.is_empty());
    assert!(h.ctx.runs.lock().await.in_flight.remove(&spawning));
    start(&h, restart(DEFAULT_DRAIN_SECS, false)).await;
    handed_off(&h).await;
    worker.abort();
}

#[tokio::test]
async fn advancing_a_pending_restart_preserves_its_aether_choice() {
    let h = Harness::new().await;
    begin_spawn(&h).await;
    let worker = worker(&h);
    start(
        &h,
        UpgradeRequest {
            keep_aether: true,
            ..restart(DEFAULT_DRAIN_SECS, false)
        },
    )
    .await;
    eventually("the restart is draining", || async { h.ctx.ops.draining() }).await;

    assert!(
        steer(&h, RestartControl::Now { keep_aether: false })
            .await
            .contains("Advancing")
    );
    tokio::time::timeout(Duration::from_secs(3), handed_off(&h))
        .await
        .unwrap();
    assert_eq!(
        h.ops.snapshot().restarts,
        [RestartPlan {
            restart_aether: false
        }]
    );
    worker.abort();
}

#[tokio::test]
async fn the_default_drain_acknowledges_a_kept_aetherd_and_can_be_advanced_at_once() {
    let h = Harness::new().await;
    begin_spawn(&h).await;
    let worker = worker(&h);
    let started = tokio::time::Instant::now();
    let accepted = start(
        &h,
        UpgradeRequest {
            keep_aether: true,
            ..restart(DEFAULT_DRAIN_SECS, false)
        },
    )
    .await;
    assert!(
        accepted.starts_with("Accepted a drained restart;"),
        "{accepted}"
    );
    assert!(
        accepted.ends_with(" Archon's aetherd and its stage agents keep running."),
        "{accepted}"
    );
    eventually("the drain tells how to steer it", || async {
        system_lines(&h).await.iter().any(|line| {
            line.contains("for up to 30s")
                && line.contains("`archon daemon restart --now`")
                && line.contains("`archon daemon restart --cancel`")
        })
    })
    .await;
    let advanced = steer(&h, RestartControl::Now { keep_aether: true }).await;
    assert_eq!(
        advanced,
        "Advancing the pending restart without waiting for the drain. Archon's aetherd and its stage agents keep running."
    );
    tokio::time::timeout(Duration::from_secs(3), handed_off(&h))
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(DEFAULT_DRAIN_SECS),
        "advanced before the drain ran out"
    );
    let plan = RestartPlan {
        restart_aether: false,
    };
    assert_eq!(h.ops.snapshot().restarts, [plan]);
    worker.abort();
}

#[tokio::test]
async fn an_expired_drain_posts_the_exact_restart_command_and_releases_dispatch() {
    let h = Harness::new().await;
    begin_spawn(&h).await;
    let worker = worker(&h);

    start(&h, restart(1, false)).await;
    eventually("the upgrade posted a blocker", || async {
        h.notices(NotificationKind::Blocker)
            .await
            .iter()
            .any(|text| {
                text.contains("gave up: 1 archond spawns")
                    && text.contains("`archon daemon restart --now`")
            })
    })
    .await;
    assert!(!h.ctx.ops.draining(), "dispatch is released");
    assert!(h.ops.snapshot().restarts.is_empty());
    assert_eq!(h.kv("upgrade_restart").await, None);

    assert!(
        steer(&h, RestartControl::Now { keep_aether: false })
            .await
            .contains("Accepted")
    );
    handed_off(&h).await;
    assert_eq!(
        h.ops.snapshot().restarts,
        [RestartPlan {
            restart_aether: true
        }]
    );
    worker.abort();
}

#[tokio::test]
async fn requeue_advances_an_expired_drain() {
    let h = Harness::new().await;
    begin_spawn(&h).await;
    let worker = worker(&h);

    start(&h, restart(1, true)).await;
    tokio::time::timeout(Duration::from_secs(3), handed_off(&h))
        .await
        .unwrap();
    assert_eq!(
        h.ops.snapshot().restarts,
        [RestartPlan {
            restart_aether: true
        }]
    );
    assert!(h.notices(NotificationKind::Blocker).await.is_empty());
    worker.abort();
}

#[tokio::test]
async fn a_failed_install_holds_nothing_and_restarts_nothing() {
    let h = Harness::new().await;
    {
        let mut fake = h.ops.state.lock().unwrap();
        fake.binaries
            .insert(Program::Archon, PathBuf::from("/opt/archon/bin/archon"));
        fake.install_fails = Some("no release v9.9.9".into());
    }
    let worker = worker(&h);
    let request = UpgradeRequest {
        archon: Some(UpgradeTarget::Version("9.9.9".into())),
        ..restart(60, false)
    };
    start(&h, request).await;
    eventually("the upgrade stopped", || async {
        status(&h).await.upgrade.is_none()
    })
    .await;
    let fake = h.ops.snapshot();
    assert_eq!(fake.installs.len(), 1);
    assert_eq!(
        fake.installs[0].args,
        ["update", "--no-restart", "--version", "v9.9.9"]
    );
    assert!(fake.restarts.is_empty());
    assert!(!h.ctx.ops.draining());
    let outcomes = h.notices(NotificationKind::Outcome).await;
    assert!(
        outcomes
            .iter()
            .any(|t| t.contains("no release v9.9.9") && t.contains("Nothing was restarted")),
        "{outcomes:?}"
    );
    worker.abort();
}

#[tokio::test]
async fn a_cargo_build_installs_the_latest_release_by_its_tag() {
    let h = Harness::new().await;
    {
        let mut fake = h.ops.state.lock().unwrap();
        let cargo_bin = PathBuf::from("/home/op/.cargo/bin");
        fake.binaries
            .insert(Program::Archon, cargo_bin.join("archon"));
        fake.cargo_bin = Some(cargo_bin);
        fake.latest.insert(Program::Archon, "1.2.3".into());
    }
    let worker = worker(&h);
    let request = UpgradeRequest {
        archon: Some(UpgradeTarget::Latest),
        ..restart(60, false)
    };
    start(&h, request).await;
    handed_off(&h).await;
    let fake = h.ops.snapshot();
    assert_eq!(fake.installs.len(), 1);
    assert_eq!(fake.installs[0].command, PathBuf::from("cargo"));
    assert!(
        fake.installs[0]
            .args
            .join(" ")
            .ends_with("--tag v1.2.3 archon"),
        "{:?}",
        fake.installs[0].args
    );
    worker.abort();
}

#[tokio::test]
async fn one_upgrade_runs_at_a_time_and_shared_mode_keeps_aether_out() {
    let h = Harness::new().await;
    begin_spawn(&h).await;
    let worker = worker(&h);
    start(&h, restart(60, false)).await;
    let second = h.cli(Request::Upgrade(restart(60, false))).await;
    assert!(
        matches!(&second, Err(ArchonError::Unavailable(m)) if m.contains("already under way")),
        "{second:?}"
    );
    worker.abort();

    let mut config = Config::default();
    config.aether.mode = AetherMode::Shared;
    let shared = Harness::with_config(config).await;
    let request = UpgradeRequest {
        aether: Some(UpgradeTarget::Latest),
        ..restart(60, false)
    };
    let refused = shared.cli(Request::Upgrade(request)).await;
    assert!(
        matches!(&refused, Err(ArchonError::Invalid(m)) if m.contains("aether update")),
        "{refused:?}"
    );
}

#[tokio::test]
async fn only_the_operator_upgrades_checks_releases_or_watches_github() {
    let h = Harness::new().await;
    let watch = RepoAdd {
        path: h.repo.clone(),
        name: Some("watched".into()),
        ship: None,
        base_branch: None,
        default_pipeline: None,
        auto_merge: false,
        github_watch: true,
    };
    for request in [
        Request::Upgrade(restart(60, false)),
        Request::PrepareUpdate {
            id: "update-test".into(),
            drain_secs: 30,
            requeue: false,
        },
        Request::SteerRestart {
            control: RestartControl::Cancel,
        },
        Request::CheckUpdates,
        Request::RepoAdd(watch.clone()),
    ] {
        let over_mcp = handlers::handle(&h.ctx, ClientKind::ArchonMcp, request.clone()).await;
        assert!(
            matches!(over_mcp, Err(ArchonError::Forbidden(_))),
            "{over_mcp:?}"
        );
        let for_agent = h.orchestrator(request).await;
        assert!(
            matches!(for_agent, Err(ArchonError::Forbidden(_))),
            "{for_agent:?}"
        );
    }
    assert!(h.ops.snapshot().restarts.is_empty() && h.ops.snapshot().latest_checks == 0);
    let Reply::Repos(repos) = h.cli(Request::RepoList).await.unwrap() else {
        panic!("repos")
    };
    assert!(
        repos.iter().all(|r| r.name != "watched"),
        "nothing was registered"
    );
}

#[tokio::test]
async fn a_watch_that_cannot_be_set_up_registers_nothing() {
    let h = Harness::new().await;
    // A second repository, with no origin remote.
    let other = unregistered_repo(&h);
    let add = RepoAdd {
        path: other.clone(),
        name: Some("unwatchable".into()),
        ship: None,
        base_branch: None,
        default_pipeline: None,
        auto_merge: false,
        github_watch: true,
    };
    let refused = h.cli(Request::RepoAdd(add.clone())).await;
    assert!(
        matches!(&refused, Err(ArchonError::Invalid(m)) if m.contains("no origin remote")),
        "{refused:?}"
    );
    common::git(
        &other,
        &["remote", "add", "origin", "https://gitlab.com/o/r.git"],
    );
    let refused = h.cli(Request::RepoAdd(add.clone())).await;
    assert!(
        matches!(&refused, Err(ArchonError::Invalid(m)) if m.contains("not a github.com repository")),
        "{refused:?}"
    );

    let mut config = Config::default();
    config.aether.mode = AetherMode::Shared;
    let shared = Harness::with_config(config).await;
    let add = RepoAdd {
        path: unregistered_repo(&shared),
        ..add
    };
    let refused = shared.cli(Request::RepoAdd(add)).await;
    assert!(
        matches!(&refused, Err(ArchonError::Invalid(m)) if m.contains("needs Archon's own Aether")),
        "{refused:?}"
    );
    for h in [&h, &shared] {
        let Reply::Repos(repos) = h.cli(Request::RepoList).await.unwrap() else {
            panic!("repos")
        };
        assert!(repos.iter().all(|r| r.name != "unwatchable"));
    }
}

/// A repository next to the harness's, which the registry has not seen.
fn unregistered_repo(h: &Harness) -> PathBuf {
    let path = h.dir.path().join("other");
    std::fs::create_dir_all(&path).expect("repository directory");
    common::init_repo(&path)
}

#[tokio::test]
async fn adding_a_registered_repository_says_it_is_registered() {
    let h = Harness::new().await;
    // Its own config asks for ship = pr and it has no origin: still "registered" first.
    h.repo_config("[repo]\nship = \"pr\"\n");
    for ship in [None, Some(archon_core::repo::ShipMode::Pr)] {
        let add = RepoAdd {
            path: h.repo.clone(),
            name: Some("again".into()),
            ship,
            base_branch: None,
            default_pipeline: None,
            auto_merge: false,
            github_watch: false,
        };
        let refused = h.cli(Request::RepoAdd(add)).await;
        assert!(
            matches!(&refused, Err(ArchonError::Invalid(m))
                if m.contains("already registered as demo") && !m.contains("origin")),
            "{refused:?}"
        );
    }
}

#[tokio::test]
async fn status_shows_versions_that_differ_and_check_updates_reads_the_latest() {
    let h = Harness::new().await;
    let running = env!("CARGO_PKG_VERSION");
    {
        let mut fake = h.ops.state.lock().unwrap();
        fake.installed.insert(Program::Archon, running.into());
        fake.latest.insert(Program::Archon, "99.0.0".into());
    }
    let reply = h.cli(Request::CheckUpdates).await.unwrap();
    let Reply::Versions(versions) = reply else {
        panic!("versions: {reply:?}")
    };
    assert_eq!(versions.archon.running.as_deref(), Some(running));
    assert_eq!(versions.archon.latest.as_deref(), Some("99.0.0"));
    assert_eq!(h.ops.snapshot().latest_checks, 2, "archon and aether");
    let lines = status(&h).await.versions.expect("versions").lines();
    assert_eq!(
        lines,
        [format!(
            "archon running {running}, installed {running}, latest 99.0.0"
        )]
    );
}

#[tokio::test]
async fn an_upgrade_keeps_dispatch_open_during_install_and_drains_before_restart() {
    let h = Harness::new().await;
    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    {
        let mut fake = h.ops.state.lock().unwrap();
        fake.binaries
            .insert(Program::Archon, PathBuf::from("/opt/archon/bin/archon"));
        fake.install_barrier = Some(gate.clone());
    }
    let spawning = begin_spawn(&h).await;
    let worker = worker(&h);
    start(
        &h,
        UpgradeRequest {
            archon: Some(UpgradeTarget::Latest),
            ..restart(60, false)
        },
    )
    .await;
    eventually("installation has started", || async {
        !h.ops.snapshot().installs.is_empty()
    })
    .await;
    assert!(
        !h.ctx.ops.draining(),
        "dispatch stays open during installation"
    );

    tokio::time::timeout(Duration::from_secs(3), gate.wait())
        .await
        .unwrap();
    eventually("dispatch is held for the restart", || async {
        h.ctx.ops.draining()
    })
    .await;
    assert!(h.ops.snapshot().restarts.is_empty());
    assert!(h.ctx.runs.lock().await.in_flight.remove(&spawning));
    handed_off(&h).await;
    assert_eq!(h.ops.snapshot().installs.len(), 1);
    worker.abort();
}

#[tokio::test]
async fn update_checks_start_all_four_probes_concurrently() {
    let h = Harness::new().await;
    h.ops.state.lock().unwrap().probe_barrier =
        Some(std::sync::Arc::new(tokio::sync::Barrier::new(4)));
    let reply = tokio::time::timeout(Duration::from_secs(2), h.cli(Request::CheckUpdates))
        .await
        .expect("all four probes must start together")
        .unwrap();
    assert!(matches!(reply, Reply::Versions(_)));
    assert_eq!(h.ops.snapshot().latest_checks, 2);
}
