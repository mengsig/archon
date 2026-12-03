use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use archon_aether::backend::LIVE_STATES;
use archon_client::ArchonClient;
use archon_core::config::Config;
use archon_core::ops::bare_version;
use archon_core::protocol::{
    ErrorCode, McpHealth, OrchestratorInfo, Reply, Request, Welcome, feature,
};
use archon_core::remote::RemoteView;
use archon_core::update_progress::Handover;
use serde::de::DeserializeOwned;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::cmd::daemon::transition::{self, Connection};
use crate::instance::{AETHER_PROGRAM, Instance, effective_aether, lifecycle};

use super::super::{aether, tools};
use super::state::{AetherBuild, Shutdown, State};
use super::{checked_program, handover_plan};

const RPC: Duration = Duration::from_secs(10);
const START: Duration = Duration::from_secs(120);
const BRIEF: Duration = Duration::from_secs(150);
const POLL: Duration = Duration::from_millis(500);
/// How long a refusal archond lifts by itself is retried before the update stops resumably.
const LINK_RETRY: Duration = Duration::from_secs(120);
const LINK_RETRY_EVERY: Duration = Duration::from_secs(3);

/// Update Aether, then check, before either daemon stops, that the installed
/// binary serves the installed Archon; a failed update is noted when it does.
pub(super) async fn update_aether(state: &mut State, instance: &Instance) -> anyhow::Result<()> {
    let program = super::super::super::doctor::find_program(Path::new(AETHER_PROGRAM))
        .context("no `aether` was found on PATH to update")?;
    let program = checked_program(&std::path::absolute(program)?)?;
    let needed = requirement(state).await?;
    let minimum: super::super::Version = needed
        .minimum_version
        .as_deref()
        .context("the Archon release has no Aether requirement")?
        .parse()?;
    let before = aether::version_line(&program, RPC).await?;
    let pin = aether::release_from_version_line(&before)? < minimum;
    let ran = run_aether_update(state, instance, &program, pin.then(|| minimum.tag())).await;
    let served = match (aether::served_by(&program).await, ran.as_ref()) {
        (Ok(served), _) => served,
        (Err(probe), Ok(())) => return Err(probe),
        // Both causes are kept: the update's is the one that explains the stop.
        (Err(probe), Err(update)) => {
            return Err(probe.context(format!(
                "{update:#}; then checking the installed Aether failed too"
            )));
        }
    };
    let archon = format!("archon {}", state.target()?);
    let (compatible, verdict) = aether::verdict(&archon, needed, Some(&served));
    let after = served.version.clone();
    let line = match (ran, compatible) {
        (Ok(()), true) if before == after => {
            format!("Aether is {after}; `aether update` changed nothing.")
        }
        (Ok(()), true) => format!("Updated Aether from {before} to {after}."),
        (Err(error), true) => format!(
            "`aether update` failed ({error:#}); the installed {after} serves {archon}, so the handover restarts onto it."
        ),
        (Ok(()), false) => anyhow::bail!("`aether update` left {after}. {verdict}"),
        (Err(error), false) => return Err(error.context(verdict)),
    };
    state.aether = Some(AetherBuild {
        program,
        version: aether::release_from_version_line(&after)?.to_string(),
    });
    state.note(line);
    Ok(())
}

/// The installed release's Aether protocols, asked of it for a checkpoint
/// an older updater wrote without them.
pub(super) async fn requirement(state: &mut State) -> anyhow::Result<aether::Requirement> {
    if state.requirement.is_none() {
        let asked = aether::Requirement::of(&state.archon).await?;
        state.minimum_aether = asked.minimum_version.clone();
        state.requirement = Some(asked);
    }
    let requirement = state
        .requirement
        .clone()
        .context("the requirement was read")?;
    assert!(
        requirement.min <= requirement.max,
        "a requirement is a protocol range"
    );
    Ok(requirement)
}

/// `aether update`, pinned to `pin` when the installed release is below it.
async fn run_aether_update(
    state: &State,
    instance: &Instance,
    program: &Path,
    pin: Option<String>,
) -> anyhow::Result<()> {
    assert!(program.is_absolute(), "the Aether to update is located");
    let mut args = vec!["update".to_owned(), "--yes".to_owned()];
    args.extend(
        pin.into_iter()
            .flat_map(|pin| ["--version".to_owned(), pin]),
    );
    let mut command = if state.dedicated {
        instance.aether_command(program, &args)
    } else {
        let mut command = std::process::Command::new(program);
        command.args(&args);
        command
    };
    command.env_remove("AETHER_REMOTE");
    let output = tools::run_command(command.into(), Duration::from_secs(600))
        .await
        .context("`aether update` failed")?;
    tracing::debug!(output = %String::from_utf8_lossy(&output.stdout), "aether update");
    Ok(())
}

pub(super) async fn stop_archond(
    state: &mut State,
    data: &Path,
    config: &Config,
    instance: &Instance,
    details: watch::Sender<Option<String>>,
) -> anyhow::Result<()> {
    let old = connection().await?;
    if state.handover.is_none() {
        state.handover = Some(plan(state, &old, config, instance).await?);
        state.save(data)?;
    }
    let plan = handover_plan(state)?;
    if !plan.restart_archond {
        if !plan.archond {
            state.note("archond is not running; nothing to restart.");
        }
        return Ok(());
    }
    if state.shutdown != Some(Shutdown::Committed) {
        if state.shutdown.take().is_some() {
            state.save(data)?;
        }
        let shutdown = stop_original(old, state, details).await?;
        state.shutdown = Some(shutdown);
        state.save(data)?;
        anyhow::ensure!(
            shutdown == Shutdown::Committed,
            "archond released the drain without stopping; its feed has the reason"
        );
    }
    transition::wait_for_update_shutdown().await?;
    state.note("Stopped archond. Aether can recover its running stage agents.");
    Ok(())
}

async fn stop_original(
    old: Connection,
    state: &mut State,
    details: watch::Sender<Option<String>>,
) -> anyhow::Result<Shutdown> {
    assert!(
        handover_plan(state)?.restart_archond,
        "the plan stops archond"
    );
    assert_ne!(
        state.shutdown,
        Some(Shutdown::Released),
        "a new attempt was saved"
    );
    match old {
        Connection::Down => {}
        Connection::Ready(client)
            if client
                .welcome()
                .features
                .iter()
                .any(|f| f == feature::UPDATE_HANDOVER) =>
        {
            return drain_and_stop(&client, state, details).await;
        }
        Connection::Ready(client) => {
            let note = grace(&client, state.wait, &details).await;
            state.note(note);
            tokio::time::timeout(RPC, crate::cmd::daemon::request_shutdown(&client))
                .await
                .context("waiting for archond to acknowledge shutdown")??;
        }
        Connection::Mismatch(peer) => {
            let pid = transition::stop(peer).await?;
            state.note(format!(
                "Stopped archond (pid {pid}) across a protocol change."
            ));
        }
    }
    Ok(Shutdown::Committed)
}

async fn plan(
    state: &State,
    old: &Connection,
    config: &Config,
    instance: &Instance,
) -> anyhow::Result<Handover> {
    let aether = state.aether.as_ref().context("Aether was not updated")?;
    let archond = !matches!(old, Connection::Down);
    let aetherd = state.dedicated && (archond || lifecycle::is_listening(&instance.socket));
    let probe = if aetherd {
        running_aether(config, instance).await
    } else {
        Ok(None)
    };
    let restart_aetherd = aetherd
        && (!matches!(probe, Ok(Some(ref version)) if version == &aether.version)
            || lifecycle::restart_is_due(instance)?);
    let target = state.target()?;
    let same_archond =
        matches!(old, Connection::Ready(client) if client.welcome().daemon_version == target);
    Ok(Handover {
        archond,
        restart_archond: archond && (!same_archond || restart_aetherd),
        aetherd,
        restart_aetherd,
    })
}

async fn drain_and_stop(
    client: &ArchonClient,
    state: &State,
    details: watch::Sender<Option<String>>,
) -> anyhow::Result<Shutdown> {
    let request = Request::PrepareUpdate {
        id: state.progress.id.clone(),
        drain_secs: state.wait,
        requeue: state.requeue,
    };
    match client.request_within(request, RPC).await {
        Ok(Reply::UpgradeStarted { text }) => {
            details.send_replace(Some(text));
        }
        Ok(reply) => return Err(crate::connect::unexpected(&reply, "upgrade_started")),
        Err(archon_core::ArchonError::Unavailable(_))
            if matches!(connection().await?, Connection::Down) =>
        {
            return Ok(Shutdown::Committed);
        }
        Err(error) => return Err(error.into()),
    }
    let deadline = Instant::now() + Duration::from_secs(state.wait) + START;
    await_drained_stop(client.welcome().pid, deadline, &details).await
}

/// Follow a draining archond until nothing accepts its socket. One that
/// accepts but misses the handshake is still stopping, so it is waited for.
async fn await_drained_stop(
    pid: u32,
    deadline: Instant,
    details: &watch::Sender<Option<String>>,
) -> anyhow::Result<Shutdown> {
    assert!(pid > 0, "the draining archond identified its process");
    loop {
        match connection().await {
            Ok(Connection::Ready(current)) => {
                anyhow::ensure!(
                    current.welcome().pid == pid,
                    "another archond started during handover"
                );
                match drain_progress(&current).await? {
                    DrainProgress::Active(text) => {
                        details.send_replace(Some(text));
                    }
                    DrainProgress::Released => return Ok(Shutdown::Released),
                    DrainProgress::Unanswered => {}
                }
            }
            Ok(Connection::Down) => return Ok(Shutdown::Committed),
            Ok(Connection::Mismatch(peer)) => {
                anyhow::bail!(
                    "an incompatible archond appeared during handover: {}",
                    peer.error()
                )
            }
            Err(error) => tracing::debug!(error = %format!("{error:#}"), "archond may be stopping"),
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "archond did not stop after its drain"
        );
        tokio::time::sleep(POLL).await;
    }
}

enum DrainProgress {
    Active(String),
    Released,
    Unanswered,
}

async fn drain_progress(client: &ArchonClient) -> anyhow::Result<DrainProgress> {
    let reply = client
        .request_within(Request::Status(Default::default()), RPC)
        .await;
    match reply {
        Ok(Reply::Status(status)) => Ok(status
            .upgrade
            .map_or(DrainProgress::Released, DrainProgress::Active)),
        Ok(other) => Err(crate::connect::unexpected(&other, "status")),
        Err(error) => {
            tracing::debug!(%error, "archond may be stopping");
            Ok(DrainProgress::Unanswered)
        }
    }
}

/// An earlier compatible archond cannot drain for the updater. Give it up to
/// the drain wait to finish the work it reports before it is stopped.
async fn grace(
    client: &ArchonClient,
    wait: u64,
    details: &watch::Sender<Option<String>>,
) -> String {
    assert!(wait > 0, "the update has a drain wait");
    let version = client.welcome().daemon_version.clone();
    let started = Instant::now();
    let deadline = started + Duration::from_secs(wait);
    let mut busy = "its work unreported".to_owned();
    loop {
        // No probe starts after the deadline, and each ends by it.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return format!(
                "archond {version} predates update handover; stopping it after its {wait}s grace with {busy}."
            );
        }
        // A failed probe is retried within the grace: it says nothing about the work.
        let reported = match client
            .request_within(Request::Status(Default::default()), RPC.min(left))
            .await
        {
            Ok(Reply::Status(status)) => busy_with(&status),
            Ok(other) => Some(format!(
                "its work unreported ({:#})",
                crate::connect::unexpected(&other, "status")
            )),
            Err(error) => Some(format!("its work unreported ({error})")),
        };
        let Some(reported) = reported else {
            let waited = started.elapsed().as_secs();
            return format!(
                "archond {version} predates update handover; stopping it with no work in hand after {waited}s."
            );
        };
        busy = reported;
        let left = deadline.saturating_duration_since(Instant::now());
        details.send_replace(Some(format!(
            "archond {version} predates update handover; waiting up to {}s for {busy}.",
            left.as_secs().max(1)
        )));
        tokio::time::sleep(POLL.min(left)).await;
    }
}

/// What an earlier archond reports that stopping it would cut short. Its
/// status has no per-run phase, so a run without a running agent is the best
/// available sign of a spawn, merge or delivery; agents in one run can hide another.
fn busy_with(status: &archon_core::protocol::DaemonStatus) -> Option<String> {
    if let Some(upgrade) = &status.upgrade {
        return Some(format!("its own upgrade ({upgrade})"));
    }
    if status.recovery.is_some() {
        return Some("its startup recovery".to_owned());
    }
    let between = status.active_runs.saturating_sub(status.running_agents);
    (between > 0).then(|| {
        format!("{between} runs without a running agent (likely spawning, merging or delivering)")
    })
}

async fn connection() -> anyhow::Result<Connection> {
    tokio::time::timeout(RPC, transition::connect())
        .await
        .context("no answer from archond")?
}

pub(super) async fn start_aether(
    state: &mut State,
    config: &Config,
    instance: &Instance,
    details: watch::Sender<Option<String>>,
) -> anyhow::Result<()> {
    let plan = handover_plan(state)?;
    if !plan.aetherd {
        if !state.dedicated {
            state.note("Shared aetherd stays under the operator's control.");
        }
        return Ok(());
    }
    let aether = state
        .aether
        .as_ref()
        .context("the installed Aether build is missing")?;
    let expected = &aether.version;
    let same_version = matches!(running_aether(config, instance).await, Ok(Some(ref version)) if version == expected);
    if same_version && !lifecycle::restart_is_due(instance)? {
        state.note(format!("Archon's aetherd {expected} is listening."));
        return Ok(());
    }
    anyhow::ensure!(
        plan.restart_aetherd || !lifecycle::is_listening(&instance.socket),
        "Archon's aetherd changed during handover"
    );
    let program = checked_program(&aether.program)?;
    let installed = aether::version_line(&program, RPC).await?;
    anyhow::ensure!(
        aether::release_from_version_line(&installed)?.to_string() == *expected,
        "the installed Aether changed after the update recorded {expected}"
    );
    if !same_version {
        stop_managed_aether(&program, instance).await?;
    }
    let instance = instance.clone();
    let started = tokio::task::spawn_blocking(move || {
        lifecycle::ensure_running_with_progress(&instance, &program, &|message| {
            details.send_replace(Some(message));
        })
    })
    .await
    .context("starting Archon's aetherd")??;
    let instance = Instance::resolve()?;
    let running = running_aether(config, &instance)
        .await?
        .context("Archon's aetherd did not answer after startup")?;
    anyhow::ensure!(
        &running == expected,
        "Archon's aetherd serves {running}, expected {expected}"
    );
    state.aether_started = matches!(
        started,
        lifecycle::Start::Started | lifecycle::Start::Restarted
    );
    state.note(format!("Archon's aetherd {running} is listening."));
    Ok(())
}

async fn stop_managed_aether(program: &Path, instance: &Instance) -> anyhow::Result<()> {
    if !lifecycle::is_listening(&instance.socket) {
        return Ok(());
    }
    let (_, line) = crate::cmd::instance::stop_aether_with(program.to_path_buf()).await?;
    tracing::info!("{line}");
    Ok(())
}

async fn running_aether(config: &Config, instance: &Instance) -> anyhow::Result<Option<String>> {
    if config.aether.mode == archon_core::config::AetherMode::Dedicated
        && !lifecycle::is_listening(&instance.socket)
    {
        return Ok(None);
    }
    let effective = effective_aether(&config.aether, instance);
    let client = super::super::super::doctor::connect_aether(&effective)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(Some(
        bare_version(&client.welcome().daemon_version).to_owned(),
    ))
}

pub(super) async fn start_archond(state: &mut State) -> anyhow::Result<()> {
    let plan = handover_plan(state)?;
    if !plan.archond {
        return check_none_stale(state.target()?).await;
    }
    #[derive(serde::Deserialize)]
    struct Started {
        welcome: Welcome,
    }
    let Started { welcome } =
        installed_archon::<Started>(state, &["daemon", "start"], START).await?;
    anyhow::ensure!(welcome.pid > 0, "archond did not identify its process");
    let target = state.target()?;
    anyhow::ensure!(
        welcome.daemon_version == target,
        "archond serves {}, expected {target}",
        welcome.daemon_version
    );
    let action = if plan.restart_archond {
        "Restarted"
    } else {
        "Checked"
    };
    state.note(format!("{action} archond {target} (pid {}).", welcome.pid));
    Ok(())
}

/// An update that found archond down starts none, so none may serve
/// another release now: an unanswered handshake or an old one is an error.
async fn check_none_stale(target: &str) -> anyhow::Result<()> {
    assert!(!target.is_empty(), "the update verified its release");
    match connection().await? {
        Connection::Down => Ok(()),
        Connection::Ready(client) => {
            let welcome = client.welcome();
            anyhow::ensure!(
                welcome.daemon_version == target,
                "archond {} (pid {}) is serving, but this update found archond down and installed {target}",
                welcome.daemon_version,
                welcome.pid
            );
            Ok(())
        }
        Connection::Mismatch(peer) => Err(anyhow::anyhow!(
            "an archond on another protocol is serving, but this update found archond down and installed {target}: {}",
            peer.error()
        )),
    }
}

pub(super) async fn orchestrator(
    state: &mut State,
    data: &Path,
    config: &Config,
    instance: &Instance,
    details: watch::Sender<Option<String>>,
) -> anyhow::Result<()> {
    let plan = handover_plan(state)?;
    if !plan.archond {
        return Ok(());
    }
    let target = state.target()?.to_owned();
    let deadline = Instant::now() + LINK_RETRY;
    for attempt in 1.. {
        let current = known_status(state, None, deadline, &details).await?;
        let ready = current.as_ref().filter(|current| {
            generation_ready(current, &target)
                && state
                    .prior_generation
                    .map_or(!plan.restart_archond, |before| current.generation > before)
        });
        if refresh_needed(state, plan, ready.is_some()) {
            refresh_tools(state, data, config, instance, deadline, &details).await?;
        } else if let Some(current) = ready {
            state.note(format!(
                "Orchestrator generation {} runs on archon {target} and has its brief.",
                current.generation
            ));
            return Ok(());
        }
        if state.prior_generation.is_none() {
            state.prior_generation = Some(current.as_ref().map_or(0, |info| info.generation));
            state.save(data)?;
        }
        match installed_archon::<OrchestratorInfo>(state, &["orchestrator", "restart"], BRIEF).await
        {
            Ok(info) => {
                let verified = known_status(state, Some(info), deadline, &details)
                    .await?
                    .context("archond no longer reports the replacement orchestrator")?;
                return record_replacement(state, &verified, &target);
            }
            Err(error) if is_transient(&error) => {
                wait_to_retry(deadline, &details, attempt, error).await?;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the retry loop returns")
}

async fn wait_to_retry(
    deadline: Instant,
    details: &watch::Sender<Option<String>>,
    attempt: u32,
    refusal: anyhow::Error,
) -> anyhow::Result<()> {
    assert!(attempt > 0, "the refusal follows a replacement attempt");
    assert!(is_transient(&refusal), "only retryable refusals wait");
    let now = Instant::now();
    if now < deadline {
        details.send_replace(Some(format!(
            "archond refused to replace the orchestrator (attempt {attempt}): {refusal:#}. Retrying."
        )));
        tokio::time::sleep_until((now + LINK_RETRY_EVERY).min(deadline)).await;
    }
    if Instant::now() >= deadline {
        return Err(refusal.context(format!(
            "archond kept refusing to replace the orchestrator for {}s",
            LINK_RETRY.as_secs()
        )));
    }
    Ok(())
}

fn record_replacement(
    state: &mut State,
    info: &OrchestratorInfo,
    target: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        generation_ready(info, target),
        "the new orchestrator is not ready on archon {target}"
    );
    anyhow::ensure!(
        state
            .prior_generation
            .is_some_and(|before| info.generation > before),
        "archond did not replace the previous orchestrator generation"
    );
    state.note(format!(
        "Restarted and briefed orchestrator generation {} on archon {target}.",
        info.generation
    ));
    Ok(())
}

/// A refusal archond lifts by itself: its Aether link is down or it is
/// still recovering its runs after the start.
fn is_transient(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<Refused>().is_some_and(|refused| {
            matches!(refused.code, ErrorCode::Unavailable | ErrorCode::Recovering)
        })
    })
}

fn refresh_needed(state: &State, plan: Handover, ready: bool) -> bool {
    let survives = !state.dedicated || (plan.aetherd && !state.aether_started);
    survives && !state.tools_refreshed && (plan.restart_archond || (!state.dedicated && !ready))
}

async fn refresh_tools(
    state: &mut State,
    data: &Path,
    config: &Config,
    instance: &Instance,
    deadline: Instant,
    details: &watch::Sender<Option<String>>,
) -> anyhow::Result<()> {
    assert!(
        !state.tools_refreshed,
        "this handover has not refreshed MCP yet"
    );
    assert_eq!(
        state.dedicated,
        config.aether.mode == archon_core::config::AetherMode::Dedicated
    );
    let effective = effective_aether(&config.aether, instance);
    let client = crate::cmd::doctor::connect_aether(&effective)
        .await
        .map_err(anyhow::Error::msg)
        .context("connecting to refresh Archon's MCP server")?;
    let health = tokio::time::timeout(RPC, client.refresh_mcp(archon_core::mcp_tools::SERVER_NAME))
        .await
        .context("timed out refreshing Archon's MCP server")?
        .context("refreshing Archon's MCP server")?;
    anyhow::ensure!(
        matches!(health, McpHealth::Ready { .. }),
        "Archon's MCP server is not ready after refresh: {health:?}"
    );
    let current = known_status(state, None, deadline, details).await?;
    state.prior_generation = Some(current.map_or(0, |info| info.generation));
    state.tools_refreshed = true;
    state.save(data)
}

fn generation_ready(info: &OrchestratorInfo, target: &str) -> bool {
    LIVE_STATES.contains(&info.status.as_str())
        && info
            .freshness
            .as_ref()
            .is_some_and(|fresh| bare_version(&fresh.created_by) == target)
}

async fn known_status(
    state: &State,
    mut info: Option<OrchestratorInfo>,
    deadline: Instant,
    details: &watch::Sender<Option<String>>,
) -> anyhow::Result<Option<OrchestratorInfo>> {
    if info.is_none() {
        info = orchestrator_status(state, deadline).await?;
    }
    while let Some(current) = info
        .as_ref()
        .filter(|current| current.status == "unknown" || current.status.starts_with("unknown ("))
    {
        let why = format!(
            "Waiting for live status of orchestrator generation {} ({})",
            current.generation, current.status
        );
        anyhow::ensure!(Instant::now() < deadline, "{why} timed out");
        details.send_replace(Some(format!("{why}.")));
        tokio::time::sleep_until((Instant::now() + LINK_RETRY_EVERY).min(deadline)).await;
        anyhow::ensure!(Instant::now() < deadline, "{why} timed out");
        info = orchestrator_status(state, deadline).await?;
    }
    Ok(info)
}

async fn orchestrator_status(
    state: &State,
    deadline: Instant,
) -> anyhow::Result<Option<OrchestratorInfo>> {
    let deadline = deadline.min(Instant::now() + RPC);
    let mut left = deadline.saturating_duration_since(Instant::now());
    anyhow::ensure!(
        !left.is_zero(),
        "the orchestrator status deadline has passed"
    );
    loop {
        let error = match installed_archon(state, &["orchestrator", "status"], left).await {
            Ok(info) => return Ok(info),
            Err(error) => error,
        };
        tokio::time::sleep_until((Instant::now() + POLL).min(deadline)).await;
        left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(error);
        }
        tracing::debug!(%error, "waiting for orchestrator status");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_status_command_returns_its_error_at_the_deadline() {
        let data = tempfile::tempdir().unwrap();
        let program = data.path().join("archon");
        archon_core::testing::write_script(
            &program,
            "#!/bin/sh\necho 'test status failed' >&2\nexit 1\n",
        );
        let state = State::open(
            data.path(),
            program,
            &crate::cli::UpdateArgs::everything(),
            true,
            "1.7.0",
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let error = orchestrator_status(&state, deadline).await.unwrap_err();
        assert!(Instant::now() >= deadline);
        assert!(
            format!("{error:#}").contains("test status failed"),
            "{error:#}"
        );
        let expired = orchestrator_status(&state, deadline).await.unwrap_err();
        assert!(
            expired.to_string().contains("status deadline has passed"),
            "{expired:#}"
        );
    }
}

pub(super) async fn remote(state: &mut State, config: &Config) -> anyhow::Result<()> {
    if handover_plan(state)?.archond {
        let view: RemoteView = installed_archon(state, &["remote", "status"], RPC).await?;
        let message = crate::cmd::remote::reapply(config, &view).await?;
        state.note(message);
    }
    Ok(())
}

/// What the installed archon printed for a refused request (`--json`).
#[derive(Debug)]
struct Refused {
    code: ErrorCode,
    message: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for Refused {}

async fn installed_archon<T: DeserializeOwned>(
    state: &State,
    words: &[&str],
    timeout: Duration,
) -> anyhow::Result<T> {
    assert!(!words.is_empty(), "the target Archon runs a command");
    let mut args = vec![OsStr::new("--json")];
    args.extend(words.iter().map(OsStr::new));
    let shown = words.join(" ");
    let output = tools::output(&state.archon, &args, timeout)
        .await
        .with_context(|| format!("running `archon {shown}`"))?;
    if !output.status.success() {
        let error = match refusal(&output.stdout) {
            Some(refused) => anyhow::Error::new(refused),
            None => anyhow::anyhow!(
                "exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        };
        return Err(error.context(format!("`archon {shown}` failed")));
    }
    serde_json::from_slice(&output.stdout).with_context(|| format!("decoding `archon {shown}`"))
}

/// The `{"error": {"code", "message"}}` envelope a failed `--json` command prints.
fn refusal(stdout: &[u8]) -> Option<Refused> {
    #[derive(serde::Deserialize)]
    struct Envelope {
        error: Body,
    }
    #[derive(serde::Deserialize)]
    struct Body {
        code: ErrorCode,
        message: String,
    }
    let Envelope { error } = serde_json::from_slice(stdout).ok()?;
    Some(Refused {
        code: error.code,
        message: error.message,
    })
}

pub(super) async fn inventory(state: &State, config: &Config) -> String {
    let archond = match connection().await {
        Ok(Connection::Ready(client)) => {
            format!("archond {} is running.", client.welcome().daemon_version)
        }
        Ok(Connection::Mismatch(_)) => "An archond on another protocol is listening.".to_owned(),
        Ok(Connection::Down) => "archond is not listening.".to_owned(),
        Err(error) => format!("archond status unavailable ({error:#})."),
    };
    let aether = match Instance::resolve() {
        Ok(instance) => match running_aether(config, &instance).await {
            Ok(Some(version)) => format!("aetherd {version} is running."),
            Ok(None) => "Archon's aetherd is not listening.".to_owned(),
            Err(error) => format!("aetherd version unavailable ({error:#})."),
        },
        Err(error) => format!("aetherd status unavailable ({error:#})."),
    };
    let orchestrator =
        match installed_archon::<Option<OrchestratorInfo>>(state, &["orchestrator", "status"], RPC)
            .await
        {
            Ok(Some(info)) => format!(
                "Orchestrator generation {} is {}.",
                info.generation, info.status
            ),
            Ok(None) => "No active orchestrator.".to_owned(),
            Err(_) => "Orchestrator status unavailable.".to_owned(),
        };
    format!("{archond} {aether} {orchestrator}")
}
