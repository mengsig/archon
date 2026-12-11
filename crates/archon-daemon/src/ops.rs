//! Install any upgrades, drain archond's own work, and hand the restart to a
//! detached helper. Aether recovers its headless stage agents on restart.

pub mod install;
pub mod system;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use archon_core::config::AetherMode;
use archon_core::error::ArchonError;
use archon_core::notify::NotificationKind;
use archon_core::ops::{
    DEFAULT_DRAIN_SECS, ProgramVersions, RestartControl, UpgradeRequest, UpgradeTarget, Versions,
    bare_version,
};
use archon_core::protocol::McpHealth;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;

pub use self::install::{InstallStep, Program};
use crate::context::{DaemonContext, DaemonPaths};
use crate::feed;

/// How often a drain counts what still runs.
pub const DRAIN_POLL: Duration = Duration::from_secs(5);
/// How often the installed versions are read again, from disk only.
const PROBE_EVERY: Duration = Duration::from_secs(10 * 60);
/// How long the report after a restart waits for Aether's version.
const LINK_WAIT: Duration = Duration::from_secs(60);
const LINK_POLL: Duration = Duration::from_millis(500);
/// `kv`: the upgrade whose restart the next archond reports.
const RESTART_KEY: &str = "upgrade_restart";
const SHARED_AETHER: &str = "[aether] mode is \"shared\": the operator's aetherd is theirs \
     to upgrade, with `aether update`; upgrade archon alone";

/// What only the operating system can do for an upgrade; faked in tests.
#[async_trait::async_trait]
pub trait OpsPort: Send + Sync + 'static {
    /// The binary an upgrade of `program` replaces; `None` when absent.
    fn locate(&self, program: Program) -> Option<PathBuf>;
    /// cargo's bin directory, canonical; `None` when there is none.
    fn cargo_bin(&self) -> Option<PathBuf>;
    /// Install the program, returning its migration notes when present.
    async fn install(&self, step: &InstallStep) -> Result<Option<String>, ArchonError>;
    /// What the binary on disk says it is; `None` when there is none.
    async fn installed_version(&self, program: Program) -> Result<Option<String>, ArchonError>;
    /// The latest published release, asked of the network.
    async fn latest_release(&self, program: Program) -> Result<Option<String>, ArchonError>;
    /// Start the release worker independently of archond.
    async fn start_release_worker(
        &self,
        paths: &DaemonPaths,
        version: Option<&str>,
        wait: u64,
        requeue: bool,
    ) -> Result<(), ArchonError>;
    /// Start the detached helper that waits for this archond to exit and
    /// then starts the next one; it must outlive archond.
    fn spawn_restart(&self, plan: &RestartPlan) -> Result<(), ArchonError>;
}

/// What the restart helper is told. It waits for this archond's lock on
/// the data directory to go, so it needs no pid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartPlan {
    /// Stop Archon's own aetherd too, so its next start runs what is installed.
    pub restart_aether: bool,
}

impl RestartPlan {
    /// `archon` arguments of the helper.
    pub fn helper_args(&self) -> Vec<&'static str> {
        match self.restart_aether {
            true => vec!["daemon", "relaunch"],
            false => vec!["daemon", "relaunch", "--keep-aether"],
        }
    }
}

/// The upgrade state of one archond, in its context.
pub struct OpsState {
    port: Arc<dyn OpsPort>,
    poll: Duration,
    /// Set while an upgrade holds dispatch; every dispatch snapshot reads it.
    draining: AtomicBool,
    job: Mutex<Job>,
    wake: Notify,
    steer: Notify,
    /// Signalled once the restart is handed off: archond stops then.
    stop: Notify,
    /// Installed and latest versions as last read; `running` is read live.
    seen: Mutex<Versions>,
}

#[derive(Debug, Default)]
struct Job {
    /// Accepted, and not yet taken by the worker.
    queued: Option<UpgradeRequest>,
    /// What the upgrade under way is doing; `None` while there is none.
    phase: Option<String>,
    pending: Option<PendingRestart>,
    handover: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct PendingRestart {
    keep_aether: bool,
    action: DrainAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainAction {
    Wait,
    Cancel,
    Now,
}

impl Job {
    fn queue(&mut self, request: UpgradeRequest, action: DrainAction) {
        assert!(
            self.pending.is_none() && self.queued.is_none(),
            "no restart is queued"
        );
        assert!(self.phase.is_none(), "only one restart runs at a time");
        self.phase = Some(format!("{}: about to start", request.describe()));
        self.pending = Some(PendingRestart {
            keep_aether: request.keep_aether,
            action,
        });
        self.queued = Some(request);
    }
}

impl std::fmt::Debug for OpsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpsState")
            .field("draining", &self.draining())
            .finish_non_exhaustive()
    }
}

impl OpsState {
    pub fn new(port: Arc<dyn OpsPort>, poll: Duration) -> Self {
        assert!(!poll.is_zero(), "a drain waits between counts");
        Self {
            port,
            poll,
            draining: AtomicBool::new(false),
            job: Mutex::new(Job::default()),
            wake: Notify::new(),
            steer: Notify::new(),
            stop: Notify::new(),
            seen: Mutex::new(Versions::default()),
        }
    }

    pub fn draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Resolves once an upgrade handed the restart off.
    pub async fn stopping(&self) {
        self.stop.notified().await;
    }

    fn hold(&self, ctx: &DaemonContext, held: bool) {
        self.draining.store(held, Ordering::SeqCst);
        ctx.dispatch.notify_one();
    }
}

/// Start the full release updater or queue a targeted upgrade or restart.
pub async fn start(ctx: &DaemonContext, request: UpgradeRequest) -> Result<String, ArchonError> {
    if ctx.config.aether.mode == AetherMode::Dedicated
        && request.archon == Some(UpgradeTarget::Latest)
        && request.aether == Some(UpgradeTarget::Latest)
        && installer_binaries(ctx.ops.port.as_ref())
    {
        request.check()?;
        return start_release_update(ctx, None, request.drain_secs, request.requeue).await;
    }
    start_job(ctx, request, None).await
}

fn installer_binaries(port: &dyn OpsPort) -> bool {
    let cargo_bin = port.cargo_bin();
    [Program::Archon, Program::Aether]
        .into_iter()
        .all(|program| {
            port.locate(program)
                .is_some_and(|binary| !install::by_cargo(&binary, cargo_bin.as_deref()))
        })
}

pub(crate) async fn start_release_update(
    ctx: &DaemonContext,
    version: Option<&str>,
    wait: u64,
    requeue: bool,
) -> Result<String, ArchonError> {
    assert!(
        (1..=archon_core::ops::MAX_DRAIN_SECS).contains(&wait),
        "the drain wait is validated"
    );
    assert!(
        version.is_none_or(|version| matches!(
            UpgradeTarget::parse(version),
            Ok(UpgradeTarget::Version(_))
        )),
        "a pinned release has a version"
    );
    let job = ctx.ops.job.lock().await;
    if let Some(phase) = &job.phase {
        return Err(ArchonError::Unavailable(format!(
            "an upgrade is already under way: {phase}"
        )));
    }
    ctx.ops
        .port
        .start_release_worker(&ctx.paths, version, wait, requeue)
        .await?;
    drop(job);
    Ok("Release update requested. Follow it with `archon status` and in the feed.".into())
}

pub(crate) async fn prepare_update(
    ctx: &DaemonContext,
    id: String,
    drain_secs: u64,
    requeue: bool,
) -> Result<String, ArchonError> {
    if !owns_handover(ctx, &id)? {
        return Err(ArchonError::Invalid(
            "no local updater owns this handover".into(),
        ));
    }
    let request = UpgradeRequest {
        archon: None,
        aether: None,
        drain_secs,
        requeue,
        keep_aether: true,
    };
    start_job(ctx, request, Some(id)).await
}

fn owns_handover(ctx: &DaemonContext, id: &str) -> Result<bool, ArchonError> {
    archon_core::update_progress::owns_handover(&ctx.paths.data_dir, id)
        .map_err(|error| ArchonError::io("checking the local update record", error))
}

async fn start_job(
    ctx: &DaemonContext,
    request: UpgradeRequest,
    handover: Option<String>,
) -> Result<String, ArchonError> {
    request.check()?;
    if request.aether.is_some() && ctx.config.aether.mode != AetherMode::Dedicated {
        return Err(ArchonError::Invalid(SHARED_AETHER.into()));
    }
    let what = request.describe();
    let mut job = ctx.ops.job.lock().await;
    if handover.is_none() {
        refuse_during_local_update(ctx)?;
    }
    if let Some(phase) = &job.phase {
        if handover.is_some() && handover == job.handover {
            return Ok(phase.clone());
        }
        return Err(ArchonError::Unavailable(format!(
            "an upgrade is already under way: {phase}"
        )));
    }
    // The local updater decides about aetherd itself.
    let kept = kept_aether(ctx, request.keep_aether && handover.is_none());
    job.queue(request, DrainAction::Wait);
    job.handover = handover;
    drop(job);
    ctx.ops.wake.notify_one();
    Ok(format!(
        "Accepted {what}; each step is reported in the feed, and `archon status` shows how far it is.{kept}"
    ))
}

/// Steer the accepted restart until its drain is committed to handoff or give-up.
pub async fn steer(ctx: &DaemonContext, control: RestartControl) -> Result<String, ArchonError> {
    let mut job = ctx.ops.job.lock().await;
    if let Some(pending) = job.pending.as_mut() {
        return steer_pending(ctx, pending, control);
    }
    if let Some(phase) = &job.phase {
        return Err(ArchonError::Unavailable(format!(
            "the restart can no longer be changed: {phase}"
        )));
    }
    let RestartControl::Now { keep_aether } = control else {
        return Err(ArchonError::Unavailable("no restart is pending".into()));
    };
    refuse_during_local_update(ctx)?;
    let kept = kept_aether(ctx, keep_aether);
    job.queue(
        UpgradeRequest {
            archon: None,
            aether: None,
            drain_secs: DEFAULT_DRAIN_SECS,
            requeue: false,
            keep_aether,
        },
        DrainAction::Now,
    );
    drop(job);
    ctx.ops.wake.notify_one();
    Ok(format!(
        "Accepted an immediate restart. Follow it in the feed and `archon status`.{kept}"
    ))
}

/// How a reply acknowledges that Archon's aetherd stays up; empty when it
/// restarts or when archond does not manage one.
fn kept_aether(ctx: &DaemonContext, keep_aether: bool) -> &'static str {
    match keep_aether && ctx.config.aether.mode == AetherMode::Dedicated {
        true => " Archon's aetherd and its stage agents keep running.",
        false => "",
    }
}

fn refuse_during_local_update(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let data = &ctx.paths.data_dir;
    let active = archon_core::update_progress::active(data)
        .map_err(|error| ArchonError::io("checking the updater lock", error))?;
    let holds = archon_core::update_progress::holds_autostart(data)
        .map_err(|error| ArchonError::io("checking the update record", error))?;
    if active || holds {
        return Err(ArchonError::Unavailable(
            "a local update owns the restart. Follow it with `archon status` or resume with `archon update --yes`".into(),
        ));
    }
    Ok(())
}

fn steer_pending(
    ctx: &DaemonContext,
    pending: &mut PendingRestart,
    control: RestartControl,
) -> Result<String, ArchonError> {
    if pending.action == DrainAction::Cancel {
        return Err(ArchonError::Unavailable(
            "the pending restart is being cancelled".into(),
        ));
    }
    let kept = kept_aether(ctx, pending.keep_aether);
    let (action, text) = match control {
        RestartControl::Cancel => (
            DrainAction::Cancel,
            "Cancelling the pending restart.".to_owned(),
        ),
        RestartControl::Now { keep_aether: true }
            if !pending.keep_aether && ctx.config.aether.mode == AetherMode::Dedicated =>
        {
            return Err(ArchonError::Invalid(
                "the pending restart includes Archon's aetherd; use `archon daemon restart --now` to advance it".into()
            ));
        }
        RestartControl::Now { .. } => (
            DrainAction::Now,
            format!("Advancing the pending restart without waiting for the drain.{kept}"),
        ),
    };
    pending.action = action;
    ctx.ops.steer.notify_one();
    Ok(text)
}

/// What the upgrade under way is doing, for `status`.
pub async fn phase(ctx: &DaemonContext) -> Option<String> {
    ctx.ops.job.lock().await.phase.clone()
}

/// The running versions, with the installed and latest ones last read.
pub async fn versions(ctx: &DaemonContext) -> Versions {
    let mut versions = ctx.ops.seen.lock().await.clone();
    versions.archon.running = Some(env!("CARGO_PKG_VERSION").to_owned());
    versions.aether.running = ctx
        .aether
        .client()
        .ok()
        .map(|client| bare_version(&client.welcome().daemon_version).to_owned());
    versions
}

/// Ask the network for the latest releases (the operator's request) and
/// read the installed versions again.
pub async fn check_updates(ctx: &DaemonContext) -> Result<Versions, ArchonError> {
    let (_, archon, aether) = tokio::join!(
        refresh_installed(ctx),
        ctx.ops.port.latest_release(Program::Archon),
        ctx.ops.port.latest_release(Program::Aether),
    );
    {
        let mut seen = ctx.ops.seen.lock().await;
        seen.archon.latest = archon?;
        seen.aether.latest = aether?;
    }
    Ok(versions(ctx).await)
}

fn program_versions(versions: &mut Versions, program: Program) -> &mut ProgramVersions {
    match program {
        Program::Archon => &mut versions.archon,
        Program::Aether => &mut versions.aether,
    }
}

/// Read the installed versions; one that cannot be read keeps the last.
async fn refresh_installed(ctx: &DaemonContext) {
    let (archon, aether) = tokio::join!(
        ctx.ops.port.installed_version(Program::Archon),
        ctx.ops.port.installed_version(Program::Aether),
    );
    for (program, installed) in [(Program::Archon, archon), (Program::Aether, aether)] {
        match installed {
            Ok(installed) => {
                let mut seen = ctx.ops.seen.lock().await;
                program_versions(&mut seen, program).installed = installed;
            }
            Err(error) => tracing::warn!(%program, %error, "installed version not read"),
        }
    }
}

/// The ops worker: reports a restart this archond came from, keeps the
/// installed versions current and runs each accepted upgrade.
pub async fn run(ctx: Arc<DaemonContext>) -> Result<(), ArchonError> {
    report_restart(&ctx).await?;
    release_interrupted(&ctx).await?;
    loop {
        refresh_installed(&ctx).await;
        if tokio::time::timeout(PROBE_EVERY, ctx.ops.wake.notified())
            .await
            .is_err()
        {
            continue;
        }
        let Some(request) = ctx.ops.job.lock().await.queued.take() else {
            continue;
        };
        if upgrade(&ctx, &request).await? {
            ctx.ops.stop.notify_one();
            // archond stops now and aborts this worker with the others.
            return std::future::pending().await;
        }
    }
}

/// An upgrade the worker was restarted in the middle of will never finish:
/// release dispatch and say so, so the operator can ask again.
async fn release_interrupted(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let interrupted = {
        let job = ctx.ops.job.lock().await;
        job.queued.is_none() && job.phase.is_some()
    };
    if !interrupted {
        return Ok(());
    }
    let why = "An upgrade was interrupted by a failure in archond's upgrade task, so nothing more \
               was installed and dispatch goes on. Ask again with `archon update`."
        .to_owned();
    give_up(ctx, why).await
}

/// One upgrade; `true` once the restart is handed off. Any other end is
/// reported and releases dispatch; only a store failure is returned.
async fn upgrade(ctx: &DaemonContext, request: &UpgradeRequest) -> Result<bool, ArchonError> {
    let handover = ctx.ops.job.lock().await.handover.clone();
    let what = request.describe();
    let before = versions(ctx).await;
    feed::system(ctx, format!("Upgrade started: {what}.")).await?;
    if cancellation_requested(ctx).await {
        return cancelled(ctx).await;
    }
    match install_all(ctx, request, &what).await {
        Ok(()) => {}
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            let why = format!("{what} stopped: {error}. Archon did not hand off a restart.");
            return give_up(ctx, why).await.map(|()| false);
        }
    }
    if cancellation_requested(ctx).await {
        return cancelled(ctx).await;
    }
    let limit = Duration::from_secs(request.drain_secs);
    ctx.ops.hold(ctx, true);
    match drain(ctx, &what, limit, request.requeue).await? {
        DrainResult::Ready => {}
        DrainResult::Cancelled => return cancelled(ctx).await,
        DrainResult::Expired(own) => {
            let why = drain_expired(&what, own, request, handover.is_some());
            return finish_job(ctx, NotificationKind::Blocker, why)
                .await
                .map(|()| false);
        }
    }
    if let Some(id) = handover {
        return hand_off_to_updater(ctx, &id).await;
    }
    let agents = ctx
        .store
        .lock()
        .await
        .dispatch_snapshot(archon_core::now())?
        .running_total;
    let restart_aether = ctx.config.aether.mode == AetherMode::Dedicated && !request.keep_aether;
    hand_off(
        ctx,
        Restarted {
            what,
            before,
            restart_aether,
        },
        agents,
    )
    .await
}

fn drain_expired(what: &str, own: usize, request: &UpgradeRequest, handover: bool) -> String {
    assert!(own > 0, "only unfinished work can expire a drain");
    assert!(request.drain_secs > 0, "a drain has a deadline");
    let next = match (handover, request.keep_aether) {
        (true, _) => "archon update --yes --requeue",
        (false, true) => "archon daemon restart --keep-aether --now",
        (false, false) => "archon daemon restart --now",
    };
    format!(
        "{what} gave up: {own} archond spawns, merges or deliveries still ran after {}s. \
         Dispatch resumed. To restart now, run `{next}`.",
        request.drain_secs
    )
}

async fn hand_off_to_updater(ctx: &DaemonContext, id: &str) -> Result<bool, ArchonError> {
    if !owns_handover(ctx, id)? {
        give_up(
            ctx,
            "The updater stopped before handover. Dispatch resumed. Run `archon update --yes`."
                .into(),
        )
        .await?;
        return Ok(false);
    }
    set_phase(ctx, "Stopping archond for the local updater".into()).await;
    feed::system(ctx, "Handing over archond to the local updater.").await?;
    Ok(true)
}

async fn cancellation_requested(ctx: &DaemonContext) -> bool {
    ctx.ops
        .job
        .lock()
        .await
        .pending
        .is_some_and(|p| p.action == DrainAction::Cancel)
}

async fn cancelled(ctx: &DaemonContext) -> Result<bool, ArchonError> {
    let text = "Cancelled the pending restart. Dispatch continues.".to_owned();
    finish_job(ctx, NotificationKind::Outcome, text)
        .await
        .map(|()| false)
}

/// Plan every install before running any, so a refused one installs nothing.
async fn install_all(
    ctx: &DaemonContext,
    request: &UpgradeRequest,
    what: &str,
) -> Result<(), ArchonError> {
    let mut steps = Vec::new();
    for (program, target) in [
        (Program::Aether, &request.aether),
        (Program::Archon, &request.archon),
    ] {
        if let Some(target) = target {
            steps.push(install_step(ctx, program, target).await?);
        }
    }
    for step in &steps {
        if !begin_install(ctx, format!("{what}: installing {}", step.program)).await {
            break;
        }
        feed::system(
            ctx,
            format!("Installing {} with {}.", step.program, step.describe()),
        )
        .await?;
        if let Some(notes) = ctx.ops.port.install(step).await? {
            feed::system(ctx, notes).await?;
        }
    }
    Ok(())
}

async fn begin_install(ctx: &DaemonContext, phase: String) -> bool {
    let mut job = ctx.ops.job.lock().await;
    let pending = job.pending.expect("the install precedes the restart drain");
    assert!(
        job.queued.is_none(),
        "the worker has taken the upgrade request"
    );
    if pending.action == DrainAction::Cancel {
        return false;
    }
    job.phase = Some(phase);
    true
}

/// The command that installs `target` of `program`; a cargo build's
/// `latest` is first named by the program's own release check.
async fn install_step(
    ctx: &DaemonContext,
    program: Program,
    target: &UpgradeTarget,
) -> Result<InstallStep, ArchonError> {
    let port = &ctx.ops.port;
    let binary = port.locate(program).ok_or_else(|| {
        ArchonError::Unavailable(format!("no installed {program} was found to upgrade"))
    })?;
    let cargo_bin = port.cargo_bin();
    let target = match target {
        UpgradeTarget::Latest if install::by_cargo(&binary, cargo_bin.as_deref()) => {
            let latest = port.latest_release(program).await?.ok_or_else(|| {
                ArchonError::Unavailable(format!("the latest {program} release is unknown"))
            })?;
            UpgradeTarget::parse(&latest)?
        }
        target => target.clone(),
    };
    install::plan(program, &target, &binary, cargo_bin.as_deref())
}

enum DrainResult {
    Ready,
    Cancelled,
    Expired(usize),
}

async fn drain(
    ctx: &DaemonContext,
    what: &str,
    limit: Duration,
    requeue: bool,
) -> Result<DrainResult, ArchonError> {
    assert!(
        !limit.is_zero(),
        "a drain waits at least a second unless steered"
    );
    let deadline = Instant::now() + limit;
    let mut told = false;
    loop {
        let own = {
            let table = ctx.runs.lock().await;
            table.in_flight.len() + table.merging.len() + table.shipping.len()
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if let Some(result) = drain_step(ctx, what, own, left, requeue).await {
            return Ok(result);
        }
        if !told {
            feed::system(ctx, format!(
                "Holding dispatch for {} archond spawns, merges or deliveries for up to {}s. \
                 Use `archon daemon restart --now` or `archon daemon restart --cancel` to steer it.",
                own, limit.as_secs()
            )).await?;
            told = true;
        }
        tokio::select! {
            () = tokio::time::sleep(ctx.ops.poll.min(left)) => {}
            () = ctx.ops.steer.notified() => {}
        }
    }
}

async fn drain_step(
    ctx: &DaemonContext,
    what: &str,
    own: usize,
    left: Duration,
    requeue: bool,
) -> Option<DrainResult> {
    let mut job = ctx.ops.job.lock().await;
    let action = job
        .pending
        .expect("the drain still owns the pending restart")
        .action;
    let result = match action {
        DrainAction::Cancel => DrainResult::Cancelled,
        DrainAction::Now => DrainResult::Ready,
        DrainAction::Wait if own == 0 || (left.is_zero() && requeue) => DrainResult::Ready,
        DrainAction::Wait if left.is_zero() => DrainResult::Expired(own),
        DrainAction::Wait => {
            job.phase = Some(format!(
                "{what}: draining, {own} still running, {}s left",
                left.as_secs()
                    .saturating_add(u64::from(left.subsec_nanos() != 0))
            ));
            return None;
        }
    };
    assert!(
        job.queued.is_none(),
        "the worker has taken its queued request"
    );
    job.pending = None;
    job.phase = Some(format!("{what}: finishing the drain"));
    Some(result)
}

/// Record the upgrade for the next archond, then start the restart helper.
async fn hand_off(
    ctx: &DaemonContext,
    restarted: Restarted,
    agents: u32,
) -> Result<bool, ArchonError> {
    let record = serde_json::to_string(&restarted)?;
    ctx.store.lock().await.kv_set(RESTART_KEY, &record)?;
    let plan = RestartPlan {
        restart_aether: restarted.restart_aether,
    };
    if let Err(error) = ctx.ops.port.spawn_restart(&plan) {
        ctx.store.lock().await.kv_delete(RESTART_KEY)?;
        let why = format!(
            "{} stopped: the restart could not start: {error}",
            restarted.what
        );
        return give_up(ctx, why).await.map(|()| false);
    }
    set_phase(ctx, format!("{}: restarting", restarted.what)).await;
    feed::system(ctx, restart_note(restarted.restart_aether, agents)).await?;
    Ok(true)
}

fn restart_note(restart_aether: bool, agents: u32) -> String {
    let (what, left) = match restart_aether {
        true => (
            "archond and Archon's own aetherd",
            "are interrupted and Aether recovers them when it is back",
        ),
        false => ("archond", "keep running in Aether for the next archond"),
    };
    match agents {
        0 => format!("Restarting {what} now."),
        n => format!("Restarting {what} now; the {n} stage agents still running {left}."),
    }
}

/// Lift the hold, end the upgrade and say why.
async fn give_up(ctx: &DaemonContext, why: String) -> Result<(), ArchonError> {
    finish_job(ctx, NotificationKind::Outcome, why).await
}

async fn finish_job(
    ctx: &DaemonContext,
    kind: NotificationKind,
    why: String,
) -> Result<(), ArchonError> {
    let mut job = ctx.ops.job.lock().await;
    assert!(job.phase.is_some(), "only the active job can finish");
    assert!(
        job.queued.is_none(),
        "the worker has taken its queued request"
    );
    ctx.ops.hold(ctx, false);
    *job = Job::default();
    drop(job);
    feed::notify(ctx, kind, why, None, None).await?;
    Ok(())
}

async fn set_phase(ctx: &DaemonContext, phase: String) {
    ctx.ops.job.lock().await.phase = Some(phase);
}

/// An upgrade whose restart the next archond reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Restarted {
    what: String,
    before: Versions,
    restart_aether: bool,
}

impl Restarted {
    fn report(&self, now: &Versions) -> String {
        let change = |program: &str, before: &ProgramVersions, now: &ProgramVersions| {
            let show = |v: &Option<String>| v.clone().unwrap_or_else(|| "unknown".into());
            match (before.running == now.running, &now.running) {
                (true, Some(version)) => format!("{program} {version} (unchanged)"),
                _ => format!(
                    "{program} {} → {}",
                    show(&before.running),
                    show(&now.running)
                ),
            }
        };
        let mut text = format!(
            "Back after {}: {}, {}.",
            self.what,
            change("archon", &self.before.archon, &now.archon),
            change("aether", &self.before.aether, &now.aether)
        );
        if !self.restart_aether && self.before.archon.running != now.archon.running {
            text.push_str(
                " Agents started before keep the old archon tools; \
                 `archon orchestrator restart` gives the orchestrator the new ones.",
            );
        }
        text
    }
}

/// What the restart under way is for, while archond hands it off or the next
/// archond has yet to report it, when it stops Archon's own aetherd too: an
/// absence of that aetherd meanwhile is planned. `None` when none is under way.
pub(crate) async fn planned_aether_restart(
    ctx: &DaemonContext,
) -> Result<Option<String>, ArchonError> {
    let Some(record) = ctx.store.lock().await.kv_get(RESTART_KEY)? else {
        return Ok(None);
    };
    match serde_json::from_str::<Restarted>(&record) {
        Ok(restarted) => {
            assert!(!restarted.what.is_empty(), "an upgrade describes itself");
            Ok(restarted.restart_aether.then_some(restarted.what))
        }
        Err(error) => {
            tracing::warn!(%error, "the upgrade record is unreadable; the restart is not known");
            Ok(None)
        }
    }
}

/// Report the upgrade this archond was restarted for, once Aether's
/// version is known or `LINK_WAIT` passes.
async fn report_restart(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let Some(record) = ctx.store.lock().await.kv_get(RESTART_KEY)? else {
        return Ok(());
    };
    let deadline = Instant::now() + LINK_WAIT;
    while !ctx.aether.is_connected() && Instant::now() < deadline {
        tokio::time::sleep(LINK_POLL).await;
    }
    match serde_json::from_str::<Restarted>(&record) {
        Ok(restarted) => {
            let now = versions(ctx).await;
            let mut text = restarted.report(&now);
            if !restarted.restart_aether && restarted.before.archon.running != now.archon.running {
                text.push_str(&refresh_bridge(ctx).await);
            }
            feed::notify(ctx, NotificationKind::Outcome, text, None, None).await?;
        }
        Err(error) => tracing::warn!(%error, "the upgrade record is unreadable; not reported"),
    }
    ctx.store.lock().await.kv_delete(RESTART_KEY)?;
    Ok(())
}

/// Aether keeps the `archon mcp` process it spawned, which after an Archon
/// upgrade is the old binary. Refresh it so Aether starts the new one, and
/// owe the orchestrator a restart for the new tools. The sentence added to the report.
async fn refresh_bridge(ctx: &DaemonContext) -> String {
    let by_hand = refresh_by_hand(ctx.config.aether.mode);
    let client = match ctx.aether.client() {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(%error, "the archon MCP server was not refreshed after the upgrade");
            return format!(
                " archond is not connected to Aether, so Aether may still run the previous `archon mcp`. {by_hand}"
            );
        }
    };
    match client
        .refresh_mcp(archon_core::mcp_tools::SERVER_NAME)
        .await
    {
        Ok(McpHealth::Ready { .. }) => {
            crate::supervisor::owe_orchestrator_restart(ctx).await;
            crate::supervisor::check_mcp_soon(ctx);
            " Aether now runs the installed `archon mcp`; the orchestrator restarts to load its tools."
                .to_owned()
        }
        Ok(health) => {
            tracing::warn!(
                ?health,
                "the archon MCP server is not ready after the refresh"
            );
            format!(
                " Aether restarted the `archon mcp` server, but it is not ready ({health:?}). {by_hand}"
            )
        }
        Err(error) => {
            tracing::warn!(%error, "the archon MCP server was not refreshed after the upgrade");
            format!(" Aether could not restart the `archon mcp` server: {error}. {by_hand}")
        }
    }
}

/// The commands that load the installed `archon mcp` into the Aether archond uses.
fn refresh_by_hand(mode: AetherMode) -> &'static str {
    match mode {
        AetherMode::Dedicated => {
            "Run `archon aether mcp refresh archon`, then `archon orchestrator restart`."
        }
        AetherMode::Shared => {
            "Run `aether mcp refresh archon` against the shared aetherd, then `archon orchestrator restart`."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn versions(archon: &str, aether: Option<&str>) -> Versions {
        let running = |v: Option<&str>| ProgramVersions {
            running: v.map(Into::into),
            ..ProgramVersions::default()
        };
        Versions {
            archon: running(Some(archon)),
            aether: running(aether),
        }
    }

    #[test]
    fn the_report_names_each_change() {
        let restarted = Restarted {
            what: "upgrade archon to main".into(),
            before: versions("1.2.2", Some("1.0.6")),
            restart_aether: true,
        };
        assert_eq!(
            restarted.report(&versions("1.2.3", Some("1.0.6"))),
            "Back after upgrade archon to main: archon 1.2.2 → 1.2.3, aether 1.0.6 (unchanged)."
        );
        assert_eq!(
            restarted.report(&versions("1.2.2", None)),
            "Back after upgrade archon to main: archon 1.2.2 (unchanged), aether 1.0.6 → unknown."
        );
        let kept = Restarted {
            restart_aether: false,
            ..restarted
        };
        assert!(
            kept.report(&versions("1.2.3", Some("1.0.6")))
                .contains("orchestrator restart")
        );
    }

    #[test]
    fn the_helper_keeps_aetherd_unless_told_to_restart_it() {
        let plan = RestartPlan {
            restart_aether: true,
        };
        assert_eq!(plan.helper_args(), ["daemon", "relaunch"]);
        let kept = RestartPlan {
            restart_aether: false,
        };
        assert_eq!(kept.helper_args(), ["daemon", "relaunch", "--keep-aether"]);
    }

    #[test]
    fn an_expired_drain_names_the_restart_or_update_command_that_finishes_it() {
        let request = |keep_aether| UpgradeRequest {
            archon: None,
            aether: None,
            drain_secs: DEFAULT_DRAIN_SECS,
            requeue: false,
            keep_aether,
        };
        let restart = drain_expired("a drained restart", 2, &request(false), false);
        assert!(
            restart.contains("run `archon daemon restart --now`"),
            "{restart}"
        );
        assert!(
            restart.contains("2 archond spawns") && restart.contains("after 30s"),
            "{restart}"
        );
        let kept = drain_expired("a drained restart", 1, &request(true), false);
        assert!(
            kept.contains("run `archon daemon restart --keep-aether --now`"),
            "{kept}"
        );
        for keep_aether in [false, true] {
            let update = drain_expired("a drained restart", 1, &request(keep_aether), true);
            assert!(
                update.contains("run `archon update --yes --requeue`"),
                "{update}"
            );
            assert!(!update.contains("daemon restart"), "{update}");
        }
    }

    #[test]
    fn the_mcp_refresh_by_hand_names_the_aether_archond_uses() {
        let dedicated = refresh_by_hand(AetherMode::Dedicated);
        assert!(
            dedicated.starts_with("Run `archon aether mcp refresh archon`"),
            "{dedicated}"
        );
        let shared = refresh_by_hand(AetherMode::Shared);
        assert!(
            shared.starts_with("Run `aether mcp refresh archon`"),
            "{shared}"
        );
        assert!(!shared.contains("archon aether"), "{shared}");
    }

    #[test]
    fn a_restart_note_says_what_happens_to_what_still_runs() {
        assert_eq!(restart_note(false, 0), "Restarting archond now.");
        assert!(restart_note(true, 2).contains("2 stage agents still running are interrupted"));
        assert!(restart_note(false, 1).contains("keep running in Aether"));
    }
}
