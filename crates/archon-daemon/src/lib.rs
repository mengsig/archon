//! `archond`, the Archon daemon (ARCHITECTURE §2, §5, §16).
// The daemon's request futures nest deeper than the default limit checks.
#![recursion_limit = "256"]

mod agent_messages;
mod artifacts;
mod authority;
mod build_cache;
mod chat_answer;
mod chat_merge;
mod chat_ops;
pub mod clarifications;
mod command_notice;
pub mod compose;
pub mod context;
pub mod design;
pub mod disk;
pub mod dispatcher;
pub mod engine_login;
pub mod executor;
mod experiments;
pub mod feed;
pub mod gc;
mod gh_account;
pub mod github;
pub mod github_sync;
pub mod handlers;
pub mod host_load;
mod inbox_health;
pub mod integration;
mod legacy_owed;
pub mod mirror;
pub mod notification_center;
mod operator_commands;
mod operator_sentence;
pub mod ops;
pub mod posts;
pub mod prune;
pub mod pump;
pub mod push;
pub mod quota;
mod read_commands;
pub mod readers;
pub mod reaper;
pub mod recovery;
mod remote;
pub mod reports;
pub mod server;
mod standby;
pub mod status_health;
mod storage;
pub mod supervisor;
mod tracked;
pub mod triggers;
mod update_progress;
mod workers;
pub mod worktree;

mod knobs;
pub mod learned;
mod resolve;
pub mod settings;
mod sizing;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use archon_aether::AetherLink;
use archon_aether::backend::AetherBackend;
use archon_aether::client::Endpoint;
use archon_core::config::Config;
use archon_core::error::ArchonError;
use archon_core::notify::NotificationKind;
use archon_lavish::Lavish;
use archon_queue::Store;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Mutex, Notify, broadcast};

use crate::context::{DaemonContext, DaemonPaths};
use crate::github::GithubState;
use crate::supervisor::Supervisor;
use crate::triggers::TriggerQueue;
use crate::workers::{Ended, Policy, Workers};

pub use crate::workers::Policy as WorkerPolicy;

/// Feed items buffered per subscriber before it lags (and catches up from
/// the store).
const FEED_BROADCAST_CAPACITY: usize = 1024;
/// Most the daemon waits for its aborted workers to stop; a supervisor's
/// grace period (the bench's is 20 s) must cover it.
const WORKER_STOP: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct DaemonOptions {
    pub config: Config,
    /// This executable (for MCP registration hints and autostart).
    pub archon_bin: PathBuf,
    /// Starts Archon's own aetherd when it is gone; `None` in shared mode.
    pub aether_starter: Option<Arc<dyn pump::AetherStarter>>,
}

/// Run until `Shutdown` or SIGTERM/SIGINT: bind the socket, serve it, recover,
/// then run every worker; it serves while Aether is down, while it recovers
/// (reads only) and in standby.
pub async fn run(options: DaemonOptions) -> Result<(), ArchonError> {
    let started = archon_core::now();
    let result = run_until_stopped(options).await;
    if let Err(error) = &result {
        record_fatal_stop(&archon_core::paths::data_dir(), started, error);
    }
    result
}

async fn run_until_stopped(options: DaemonOptions) -> Result<(), ArchonError> {
    let endpoint = Endpoint::from_config(&options.config.aether)?;
    let starter = options.aether_starter.clone();
    // Holds the data directory's lock from before the store opens until the
    // store is dropped with the context, after the socket is gone.
    let ctx = build_context(options)?;
    let ctx = Arc::new(ctx);
    ctx.design.bind(&ctx);
    // Bound under the daemon lock before recovery, so a second daemon never
    // touches live runs. The lock is released only once the socket is gone.
    let (listener, lock) = server::bind(&ctx)?;
    let mut signals = Signals::install()?;
    warn_gh_at_start(&ctx, &ctx.config.github.binary).await;
    // Begun before the server starts, so no change slips in ahead of recovery.
    ctx.recovery.begin();
    let server: standby::Server = tokio::spawn(server::serve(ctx.clone(), listener));
    let result = match recover(&ctx).await {
        Ok(()) => {
            if let Err(error) = design::recover(&ctx).await {
                ctx.design.shutdown().await;
                tracing::error!(%error, "live design disabled until restart because recovery failed");
            }
            ctx.recovery.finish();
            remote::start(&ctx).await;
            supervise(ctx.clone(), server, endpoint, starter, &mut signals).await
        }
        Err(error @ ArchonError::DiskFull(_)) => {
            // Standby first: the changes waiting on recovery meet its refusal.
            standby::enter(&ctx, &error);
            ctx.recovery.fail();
            standby::serve(&ctx, server, signals.stop()).await
        }
        Err(error) => {
            ctx.recovery.fail();
            server.abort();
            Err(error)
        }
    };
    ctx.remote.shutdown().await;
    ctx.design.shutdown().await;
    remove_socket(&ctx.paths.socket);
    drop(lock);
    match &result {
        Ok(()) => tracing::info!("archond stopped"),
        Err(error) => {
            tracing::error!(%error, "archond stopped");
        }
    }
    result
}

/// Keep why archond stopped under the data directory, which outlives the
/// runtime directory's log. A panic marker this run already wrote keeps its
/// source location, and a refusal because another archond runs is no crash.
fn record_fatal_stop(data_dir: &Path, started: archon_core::Timestamp, error: &ArchonError) {
    if matches!(error, ArchonError::Unavailable(_)) {
        return;
    }
    match archon_core::crash::read_pending(data_dir) {
        Ok(Some(pending)) if pending.kind == "panic" && pending.at >= started => return,
        Ok(_) => {}
        Err(read_error) => tracing::error!(%read_error, "the crash marker cannot be read"),
    }
    let record = archon_core::crash::CrashRecord::new("fatal", &error.to_string(), None);
    if let Err(write_error) = archon_core::crash::write_pending(data_dir, &record) {
        tracing::error!(%write_error, "the crash marker was not written");
    }
}

/// Check the configured binary once at startup; a bad installation must not stop archond.
pub async fn warn_gh_at_start(ctx: &DaemonContext, binary: &Path) {
    let Some(problem) = gh_start_problem(binary).await else {
        return;
    };
    let text = format!(
        "GitHub CLI warning: {problem}. {}",
        archon_core::github::GH_INSTALL_HINT
    );
    tracing::warn!("{text}");
    if let Err(error) = feed::notify(ctx, NotificationKind::Blocker, text, None, None).await {
        tracing::warn!(%error, "could not post GitHub CLI startup warning");
    }
}

async fn gh_start_problem(binary: &Path) -> Option<String> {
    use archon_core::github::{MIN_GH, gh_version};
    let mut command = tokio::process::Command::new(binary);
    command
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = match tokio::time::timeout(Duration::from_secs(5), command.output()).await {
        Ok(Ok(output)) if output.status.success() => output,
        Ok(Ok(output)) => {
            return Some(format!(
                "`{} --version` exited with {}",
                binary.display(),
                output.status
            ));
        }
        Ok(Err(error)) => {
            return Some(format!(
                "`{} --version` could not run: {error}",
                binary.display()
            ));
        }
        Err(_) => return Some(format!("`{} --version` timed out", binary.display())),
    };
    let printed = String::from_utf8_lossy(&output.stdout);
    if gh_version(printed.trim()).is_some_and(|version| version >= MIN_GH) {
        return None;
    }
    let (major, minor, patch) = MIN_GH;
    Some(format!(
        "{} reports {:?}; Archon needs gh {major}.{minor}.{patch} or later",
        binary.display(),
        printed.trim()
    ))
}

/// Tell the operator, once, of the crash an earlier run left: in the log and
/// in the chat. The marker moves on only after the chat has it.
pub async fn report_crash(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let data_dir = &ctx.paths.data_dir;
    let pending = match archon_core::crash::read_pending(data_dir) {
        Ok(pending) => pending,
        Err(error) => {
            tracing::error!(%error, "the crash marker of an earlier run cannot be read");
            return Ok(());
        }
    };
    let Some(record) = pending else {
        return Ok(());
    };
    let text = record.describe();
    tracing::error!(kind = %record.kind, at = %record.at, "the previous run left a crash marker: {text}");
    let reported = record.at.to_string();
    let mut store = ctx.store.lock().await;
    if store.kv_get(CRASH_REPORTED_KEY)?.as_deref() != Some(reported.as_str()) {
        let notification = archon_core::notify::Notification {
            id: archon_core::id::NotificationId::new(),
            kind: NotificationKind::Blocker,
            text,
            item: None,
            run: None,
            at: archon_core::now(),
        };
        let entry = archon_core::notify::FeedEntry::Notification(notification);
        let item = store.append_feed_with_kv(
            entry,
            archon_core::now(),
            &[(CRASH_REPORTED_KEY, reported.as_str())],
        )?;
        drop(store);
        feed::publish(ctx, vec![item]);
    }
    archon_core::crash::acknowledge(data_dir)
}

/// `kv`: the time of the crash the chat was last told of, so a start cut off
/// before the marker moved on does not tell it twice.
const CRASH_REPORTED_KEY: &str = "crash_reported";

/// Recover runs, with the disk hold read first so a low disk defers the
/// spawns recovery would issue.
async fn recover(ctx: &DaemonContext) -> Result<(), ArchonError> {
    dispatcher::check_disk(ctx).await?;
    note_legacy_config(ctx, &archon_core::paths::config_dir()).await?;
    report_crash(ctx).await?;
    executor::recover(ctx).await
}

/// `kv`: set while the operator has been told of an ignored `archon.toml`.
const LEGACY_CONFIG_TOLD_KEY: &str = "legacy_config_told";

/// Tell the operator, once, that the `archon.toml` in `config_dir` is not
/// read: they may believe it sets the limits Archon runs with.
pub async fn note_legacy_config(ctx: &DaemonContext, config_dir: &Path) -> Result<(), ArchonError> {
    let notice = archon_core::config_files::legacy_config_notice(config_dir);
    let told = {
        let mut store = ctx.store.lock().await;
        let told = store.kv_get(LEGACY_CONFIG_TOLD_KEY)?.is_some();
        match (notice.is_some(), told) {
            // The file is gone: one that appears later is news again.
            (false, true) => store.kv_delete(LEGACY_CONFIG_TOLD_KEY)?,
            (true, false) => store.kv_set(LEGACY_CONFIG_TOLD_KEY, "1")?,
            _ => {}
        }
        told
    };
    let Some(text) = notice.filter(|_| !told) else {
        return Ok(());
    };
    feed::notify(ctx, NotificationKind::Blocker, text, None, None).await?;
    Ok(())
}

/// SIGTERM and SIGINT, which stop the daemon cleanly.
struct Signals {
    sigterm: tokio::signal::unix::Signal,
}

impl Signals {
    fn install() -> Result<Self, ArchonError> {
        let sigterm = signal(SignalKind::terminate())
            .map_err(|e| ArchonError::io("installing the SIGTERM handler", e))?;
        Ok(Self { sigterm })
    }

    async fn stop(&mut self) -> Result<(), ArchonError> {
        tokio::select! {
            _ = self.sigterm.recv() => {
                tracing::info!("SIGTERM received; stopping");
                Ok(())
            }
            interrupted = tokio::signal::ctrl_c() => {
                tracing::info!("SIGINT received; stopping");
                interrupted.map_err(|e| ArchonError::io("waiting for SIGINT", e))
            }
        }
    }
}

/// How long telling the operator of a failing task may hold up supervision.
const NOTICE_LIMIT: Duration = Duration::from_secs(5);

/// The server and every worker task; the first to end stops the daemon.
/// Only the server ends cleanly (on `Shutdown`); a worker ending is a
/// failure, and one on a full disk turns the daemon to standby. An
/// upgrade's handed-off restart also stops it cleanly.
async fn supervise(
    ctx: Arc<DaemonContext>,
    mut server: standby::Server,
    endpoint: Endpoint,
    starter: Option<Arc<dyn pump::AetherStarter>>,
    signals: &mut Signals,
) -> Result<(), ArchonError> {
    assert!(ctx.recovery.is_recovered(), "workers start once recovered");
    let mut workers = Workers::new(Policy::DAEMON);
    spawn_workers(&mut workers, &ctx, endpoint, starter);
    let result = loop {
        tokio::select! {
            stopped = signals.stop() => break stopped,
            served = &mut server => break server_ended(served),
            Some(ended) = workers.next_ended() => {
                if let Some(fatal) = worker_ended(&ctx, ended).await {
                    break Err(fatal);
                }
            }
            () = ctx.ops.stopping() => {
                tracing::info!("stopping for an upgrade's restart");
                break Ok(());
            }
        }
    };
    workers.stop(WORKER_STOP).await;
    match result {
        Err(error @ ArchonError::DiskFull(_)) if !server.is_finished() => {
            standby::enter(&ctx, &error);
            standby::serve(&ctx, server, signals.stop()).await
        }
        result => {
            server.abort();
            result
        }
    }
}

/// Run the worker `$run(ctx)` as `$name` in `$workers`, restarted as it ends.
macro_rules! supervised {
    ($workers:expr, $ctx:expr, $name:expr, $run:path) => {{
        let ctx = $ctx.clone();
        $workers.spawn($name, move || $run(ctx.clone()));
    }};
}

/// The workers that follow Aether: the event pump and the loops that act on
/// what it brings. Production and the link tests both start exactly these.
fn spawn_link_workers(
    workers: &mut Workers,
    ctx: &Arc<DaemonContext>,
    endpoint: Endpoint,
    starter: Option<Arc<dyn pump::AetherStarter>>,
) {
    let before = workers.len();
    {
        let ctx = ctx.clone();
        workers.spawn("event pump", move || {
            pump::link_to_aether(ctx.clone(), endpoint.clone(), starter.clone())
        });
    }
    supervised!(workers, ctx, "report polls", reports::supervise);
    supervised!(
        workers,
        ctx,
        "orchestrator revival",
        supervisor::revive_when_due
    );
    supervised!(
        workers,
        ctx,
        "orchestrator sweeps",
        supervisor::sweep_when_owed
    );
    supervised!(
        workers,
        ctx,
        "orchestrator stall check",
        supervisor::watch_stalls
    );
    supervised!(workers, ctx, "mcp health", supervisor::watch_mcp);
    supervised!(
        workers,
        ctx,
        "orchestrator economy",
        supervisor::watch_economy
    );
    supervised!(workers, ctx, "transcript posts", posts::run);
    supervised!(workers, ctx, "github watcher", github::watch_github);
    supervised!(
        workers,
        ctx,
        "memory feedback",
        handlers::deliver_memory_feedback
    );
    assert_eq!(
        workers.len(),
        before + 10,
        "every link worker is supervised"
    );
}

/// The link workers (`spawn_link_workers`) under `policy`, handled as the
/// daemon handles them, until one fails fatally: for tests without a server.
pub async fn run_link_workers(
    ctx: Arc<DaemonContext>,
    endpoint: Endpoint,
    starter: Option<Arc<dyn pump::AetherStarter>>,
    policy: WorkerPolicy,
) -> Result<(), ArchonError> {
    assert!(ctx.recovery.is_recovered(), "workers start once recovered");
    let mut workers = Workers::new(policy);
    spawn_link_workers(&mut workers, &ctx, endpoint, starter);
    assert_eq!(workers.len(), 10, "only the link workers run");
    while let Some(ended) = workers.next_ended().await {
        if let Some(fatal) = worker_ended(&ctx, ended).await {
            return Err(fatal);
        }
    }
    Err(ArchonError::Invalid(
        "every link worker failed too often and is switched off".into(),
    ))
}

fn spawn_workers(
    workers: &mut Workers,
    ctx: &Arc<DaemonContext>,
    endpoint: Endpoint,
    starter: Option<Arc<dyn pump::AetherStarter>>,
) {
    macro_rules! worker {
        ($name:expr, $run:path) => {
            supervised!(workers, ctx, $name, $run)
        };
    }
    spawn_link_workers(workers, ctx, endpoint, starter);
    worker!("dispatcher", dispatcher::run);
    worker!("coordination", executor::coordination::run);
    worker!("agent archiving", executor::archive::run);
    worker!(
        "mergeability waits",
        executor::coordination::watch_mergeability
    );
    worker!("quota waits", executor::quota_wait::watch);
    worker!("trigger delivery", triggers::deliver_loop);
    worker!("store pruning", prune::run);
    worker!("wal checkpoints", readers::checkpoint);
    worker!("change stream", handlers::changes::pump);
    worker!("repository mirrors", mirror::run);
    worker!("learning", learned::run);
    worker!("github sync", github_sync::run);
    worker!("github outbox", github::outbox::run);
    worker!("upgrades", ops::run);
    worker!("update progress", update_progress::run);
    worker!("design delivery", design::sweep);
    let auto_gc = ctx.config.worktrees.auto_gc;
    if auto_gc {
        worker!("worktree gc", gc::run);
    }
    let verifies = ctx.config.integration.enabled;
    if verifies {
        worker!("integration verification", integration::run);
    }
    assert_eq!(
        workers.len(),
        26 + usize::from(auto_gc) + usize::from(verifies),
        "every daemon worker is supervised"
    );
}

/// Log what became of a worker and tell the operator when it keeps failing;
/// `Some` only for a failure the daemon cannot go on past.
async fn worker_ended(ctx: &DaemonContext, ended: Ended) -> Option<ArchonError> {
    let (text, tell) = match ended {
        Ended::Fatal(error) => return Some(error),
        Ended::Restarting {
            name,
            error,
            failures,
            pause,
            tell,
        } => {
            tracing::error!(task = name, %error, failures, ?pause, "daemon task failed; restarting it");
            let text = format!(
                "The {name} task of archond has failed {failures} times in a row ({error}) and is \
                 restarted every time. Everything else keeps running. If it persists, run \
                 `archon doctor` and report its output."
            );
            (text, tell)
        }
        Ended::Disabled {
            name,
            error,
            failures,
        } => {
            tracing::error!(task = name, %error, failures, "daemon task disabled");
            let text = format!(
                "The {name} task of archond failed {failures} times in a row ({error}) and is \
                 switched off. Everything else keeps running. Run `archon daemon restart` to start it \
                 again, and report `archon doctor`'s output if it fails again."
            );
            (text, true)
        }
    };
    if !tell {
        return None;
    }
    let notice = feed::notify(ctx, NotificationKind::Blocker, text, None, None);
    match tokio::time::timeout(NOTICE_LIMIT, notice).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::error!(%error, "the operator could not be told of a failing daemon task");
        }
        Err(_) => tracing::error!("telling the operator of a failing daemon task timed out"),
    }
    None
}

/// The server ends cleanly only on `Shutdown`.
fn server_ended(
    served: Result<Result<(), ArchonError>, tokio::task::JoinError>,
) -> Result<(), ArchonError> {
    task_ended(served)
}

fn task_ended(
    done: Result<Result<(), ArchonError>, tokio::task::JoinError>,
) -> Result<(), ArchonError> {
    match done {
        Ok(result) => result,
        Err(error) => Err(ArchonError::io(
            "the server task",
            std::io::Error::other(format!("panicked or was cancelled: {error}")),
        )),
    }
}

/// Resolve absolute paths, create the directories, open the store, and
/// build the shared context.
fn build_context(options: DaemonOptions) -> Result<DaemonContext, ArchonError> {
    let DaemonOptions {
        config, archon_bin, ..
    } = options;
    let paths = absolute_paths(DaemonPaths::resolve(&config, archon_bin))?;
    let ops_port = Arc::new(ops::system::SystemOps {
        archon_bin: paths.archon_bin.clone(),
        workdir: paths.scratch.clone(),
        startup_log: archon_core::paths::startup_log_for(&paths.socket),
    });
    for dir in [
        &paths.data_dir,
        &paths.worktrees,
        &paths.orchestrator_workspace,
        &paths.scratch,
        &paths.reports,
        &paths.logs,
    ] {
        std::fs::create_dir_all(dir)
            .map_err(|e| ArchonError::io(format!("creating {}", dir.display()), e))?;
    }
    let mut store = open_store(&paths, &config)?;
    tracked::interrupt_left_pending(&mut store)?;
    let engines = engine_login::EngineLoginWatch::system();
    engines.restore(&mut store, std::time::Instant::now())?;
    let readers = readers::Readers::open(&store, &paths.store, readers::READERS)?;
    let (operator_settings, unreadable) = settings::SettingsBook::load_lenient(&store)?;
    for (key, error) in &unreadable {
        set_aside_settings(&paths.data_dir, key, error);
    }
    let lavish = Lavish::detect(&config.lavish)?;
    let remote = archon_remote::Remote::open(
        config.remote.clone(),
        &paths.data_dir,
        env!("CARGO_PKG_VERSION"),
    )?;
    let aether = Arc::new(AetherLink::new());
    let backend = Arc::new(AetherBackend::new(aether.clone(), config.models.policy()));
    let (feed, _) = broadcast::channel(FEED_BROADCAST_CAPACITY);
    let changes = handlers::changes::ChangeHub::new(
        handlers::changes::CHANGE_BUFFER,
        store.last_change_seq()?,
    );
    let dispatch = Arc::new(Notify::new());
    let design = Arc::new(design::DesignService::new(
        &config.design,
        paths.data_dir.clone(),
    ));
    let ctx = DaemonContext {
        storage: Default::default(),
        status_probes: Default::default(),
        quota: Default::default(),
        push: Default::default(),
        activity: Default::default(),
        config,
        paths,
        store: Mutex::new(store),
        readers,
        tracked: Default::default(),
        aether,
        backend,
        feed,
        changes,
        dispatch: dispatch.clone(),
        coordination: Default::default(),
        runs: Mutex::new(executor::RunTable::default()),
        seen: Mutex::new(feed::SeenEvents::default()),
        conversation: tokio::sync::watch::Sender::new(0),
        answering: Mutex::new(()),
        authority_changes: Mutex::new(()),
        learning_memory: Mutex::new(()),
        memory_curation: Mutex::new(()),
        memory_feedback_ready: Notify::new(),
        report_files: Arc::new(Mutex::new(())),
        triggers: TriggerQueue::default(),
        mirrors: mirror::MirrorQueue::default(),
        spawn_recorded: Notify::new(),
        operator_settings: std::sync::Mutex::new(operator_settings),
        lavish,
        supervisor: Supervisor::default(),
        github: GithubState::default(),
        started_at: archon_core::now(),
        disk: disk::DiskWatch::system(),
        engines,
        host: host_load::HostWatch::system(),
        standby: std::sync::OnceLock::new(),
        recovery: Default::default(),
        gc: Mutex::new(None),
        collecting: gc::Collecting::new(dispatch),
        ops: ops::OpsState::new(ops_port, ops::DRAIN_POLL),
        remote,
        design,
    };
    Ok(ctx)
}

/// The store, under the data dir's exclusive lock taken first and held as long as the store:
/// a second daemon on this data dir stops here, before it reads or migrates anything.
fn open_store(paths: &DaemonPaths, config: &Config) -> Result<Store, ArchonError> {
    assert!(
        paths.data_dir.is_dir(),
        "the data directory is created first"
    );
    assert_eq!(
        paths.store.parent(),
        Some(paths.data_dir.as_path()),
        "the store lives in the data directory its lock guards"
    );
    let lock = archon_queue::DataLock::acquire(&paths.data_dir, &paths.socket)?;
    let mut store = Store::open_owned(&paths.store, lock)?;
    posts::mark_start(&mut store)?;
    store.configure_learning(&config.learning)?;
    if !config.learning.enabled
        && let Err(error) = store.cancel_queued_distillations()
    {
        // Housekeeping only: a queued item it cannot read must not stop startup.
        tracing::error!(%error, "queued distillations were not cancelled; `archon doctor` names unreadable items");
    }
    Ok(store)
}

/// Relative paths (e.g. from `ARCHON_DATA_DIR=.`) resolve against the
/// working directory at start, so later directory changes cannot move them.
fn absolute_paths(paths: DaemonPaths) -> Result<DaemonPaths, ArchonError> {
    let cwd =
        std::env::current_dir().map_err(|e| ArchonError::io("reading the working directory", e))?;
    let abs = |p: PathBuf| if p.is_absolute() { p } else { cwd.join(p) };
    let paths = DaemonPaths {
        socket: abs(paths.socket),
        data_dir: abs(paths.data_dir),
        store: abs(paths.store),
        worktrees: abs(paths.worktrees),
        orchestrator_workspace: abs(paths.orchestrator_workspace),
        scratch: abs(paths.scratch),
        reports: abs(paths.reports),
        logs: abs(paths.logs),
        archon_bin: paths.archon_bin,
    };
    assert!(paths.socket.is_absolute() && paths.store.is_absolute());
    assert!(paths.worktrees.is_absolute() && paths.scratch.is_absolute());
    Ok(paths)
}

/// The socket and pid file are ours once bound; leftovers only cost the
/// next start a stale-socket check.
fn remove_socket(socket: &Path) {
    for path in [
        socket.to_path_buf(),
        archon_core::paths::pid_path_for(socket),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(path = %path.display(), %error, "not removed at exit"),
        }
    }
}

/// An overlay that does not parse runs on its defaults and is listed with
/// the command that clears it.
fn set_aside_settings(data_dir: &std::path::Path, key: &str, error: &ArchonError) {
    let repo = key.strip_prefix("operator_settings/repo/");
    let reset = match repo {
        Some(repo) => format!("archon settings --repo {repo} --reset"),
        None => "archon settings --reset".to_owned(),
    };
    let record = archon_core::quarantine::Quarantined::new(
        "settings",
        key,
        &format!("{error}; that scope runs on its defaults"),
        &reset,
        &reset,
    );
    tracing::error!(%key, %error, "stored settings unreadable; defaults apply to that scope");
    if let Err(write) = archon_core::quarantine::write(data_dir, &record) {
        tracing::error!(%write, "the quarantine record was not written");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fatal_stop_keeps_this_runs_panic_marker_and_records_startup_failures() {
        let dir = tempfile::tempdir().unwrap();
        let started = archon_core::now();
        let failure = ArchonError::Invalid("bad store".into());
        record_fatal_stop(dir.path(), started, &failure);
        let first = archon_core::crash::read_pending(dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(first.kind, "fatal");
        let panic = archon_core::crash::CrashRecord::new("panic", "boom", Some("a.rs:1".into()));
        archon_core::crash::write_pending(dir.path(), &panic).unwrap();
        record_fatal_stop(dir.path(), started, &failure);
        let kept = archon_core::crash::read_pending(dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(kept.kind, "panic");
        assert_eq!(kept.location.as_deref(), Some("a.rs:1"));
    }
}
