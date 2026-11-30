use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use archon_client::ArchonClient;
use archon_core::config::Config;
use archon_core::ops::bare_version;
use archon_core::protocol::{OrchestratorInfo, Reply, Request, Welcome, feature};
use archon_core::remote::RemoteView;
use serde::de::DeserializeOwned;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::cmd::daemon::transition::{self, Connection};
use crate::instance::{AETHER_PROGRAM, Instance, effective_aether, lifecycle};

use super::super::{aether, tools};
use super::state::{AetherBuild, Handover, State};
use super::{checked_program, handover_plan};

const RPC: Duration = Duration::from_secs(10);
const START: Duration = Duration::from_secs(120);
const BRIEF: Duration = Duration::from_secs(150);
const POLL: Duration = Duration::from_millis(500);

pub(super) async fn update_aether(state: &mut State, instance: &Instance) -> anyhow::Result<()> {
    let program = super::super::super::doctor::find_program(Path::new(AETHER_PROGRAM))
        .context("no `aether` was found on PATH to update")?;
    let program = checked_program(&std::path::absolute(program)?)?;
    let before = aether::version_line(&program, RPC).await?;
    let installed = aether::release_from_version_line(&before)?;
    let minimum: super::super::Version = state
        .minimum_aether
        .as_deref()
        .context("the Archon release has no Aether requirement")?
        .parse()?;
    let pin = minimum.tag();
    let mut args = vec!["update", "--yes"];
    if installed < minimum {
        args.extend(["--version", &pin]);
    }
    let mut command = if state.dedicated {
        instance.aether_command(&program, args)
    } else {
        let mut command = std::process::Command::new(&program);
        command.args(args);
        command
    };
    command.env_remove("AETHER_REMOTE");
    let output = tools::run_command(command.into(), Duration::from_secs(600)).await?;
    tracing::debug!(output = %String::from_utf8_lossy(&output.stdout), "aether update");
    let after = aether::version_line(&program, RPC).await?;
    let version = aether::release_from_version_line(&after)?;
    anyhow::ensure!(
        version >= minimum,
        "`aether update` left {after}; this Archon needs Aether {minimum}"
    );
    state.aether = Some(AetherBuild {
        program,
        version: version.to_string(),
    });
    state.note(if before == after {
        format!("Aether is {after}; `aether update` changed nothing.")
    } else {
        format!("Updated Aether from {before} to {after}.")
    });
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
    match old {
        Connection::Down => {}
        Connection::Ready(client)
            if client
                .welcome()
                .features
                .iter()
                .any(|f| f == feature::UPDATE_HANDOVER) =>
        {
            drain_and_stop(&client, state, details).await?;
        }
        Connection::Ready(client) => {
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
    transition::wait_for_update_shutdown().await?;
    state.note("Stopped archond. Aether can recover its running stage agents.");
    Ok(())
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
) -> anyhow::Result<()> {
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
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    let deadline = Instant::now() + Duration::from_secs(state.wait) + START;
    let pid = client.welcome().pid;
    loop {
        let Connection::Ready(current) = connection().await? else {
            return Ok(());
        };
        anyhow::ensure!(
            current.welcome().pid == pid,
            "another archond started during handover"
        );
        let reply = current
            .request_within(Request::Status(Default::default()), RPC)
            .await;
        if let Ok(Reply::Status(status)) = reply {
            let text = status
                .upgrade
                .context("archond released the drain without stopping; its feed has the reason")?;
            details.send_replace(Some(text));
        } else if let Err(error) = reply {
            tracing::debug!(%error, "archond may be stopping");
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "archond did not stop after its drain"
        );
        tokio::time::sleep(POLL).await;
    }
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
    tokio::task::spawn_blocking(move || {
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
        return Ok(());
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

pub(super) async fn orchestrator(
    state: &mut State,
    data: &Path,
    config: &Config,
) -> anyhow::Result<()> {
    let plan = handover_plan(state)?;
    if !plan.archond {
        return Ok(());
    }
    let current = orchestrator_status(state).await?;
    let target = state.target()?.to_owned();
    if let Some(current) = current.as_ref()
        && generation_ready(current, &target)
        && state
            .prior_generation
            .map_or(!plan.restart_archond, |before| current.generation > before)
    {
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
    assert!(
        state.prior_generation.is_some(),
        "the previous generation is checkpointed before replacement"
    );
    if !state.dedicated {
        refresh_shared_tools(state, config).await?;
    }
    let info: OrchestratorInfo =
        installed_archon(state, &["orchestrator", "restart"], BRIEF).await?;
    anyhow::ensure!(
        generation_ready(&info, &target),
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

async fn refresh_shared_tools(state: &State, config: &Config) -> anyhow::Result<()> {
    assert!(
        !state.dedicated,
        "the managed daemon loads its tools on startup"
    );
    let aether = state
        .aether
        .as_ref()
        .context("the installed Aether build is missing")?;
    let program = checked_program(&aether.program)?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(["mcp", "refresh", "archon"])
        .env_remove("AETHER_REMOTE");
    if let Some(socket) = &config.aether.socket {
        command.env("AETHER_SOCKET", socket);
    }
    tools::run_command(command, RPC)
        .await
        .context("refreshing Archon's tools in shared Aether")?;
    Ok(())
}

fn generation_ready(info: &OrchestratorInfo, target: &str) -> bool {
    !matches!(info.status.as_str(), "failed" | "cancelled" | "completed")
        && info
            .freshness
            .as_ref()
            .is_some_and(|fresh| bare_version(&fresh.created_by) == target)
}

async fn orchestrator_status(state: &State) -> anyhow::Result<Option<OrchestratorInfo>> {
    let deadline = Instant::now() + RPC;
    loop {
        let result = installed_archon(state, &["orchestrator", "status"], RPC).await;
        match result {
            Ok(info) => return Ok(info),
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(error) => tracing::debug!(%error, "waiting for orchestrator status"),
        }
        tokio::time::sleep(POLL).await;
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

async fn installed_archon<T: DeserializeOwned>(
    state: &State,
    words: &[&str],
    timeout: Duration,
) -> anyhow::Result<T> {
    assert!(!words.is_empty(), "the target Archon runs a command");
    let mut args = vec![OsStr::new("--json")];
    args.extend(words.iter().map(OsStr::new));
    let output = tools::run(&state.archon, &args, timeout)
        .await
        .with_context(|| format!("running `archon {}`", words.join(" ")))?;
    serde_json::from_slice(&output.stdout)
        .with_context(|| format!("decoding `archon {}`", words.join(" ")))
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
