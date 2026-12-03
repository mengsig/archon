//! Hand over archond when it can no longer take lifecycle requests over RPC.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use archon_client::{ArchonClient, Principal};
use archon_core::error::ArchonError;
use archon_core::ops::RELAUNCH_PREVIOUS_PID;
use archon_core::paths::{self, data_dir, data_lock_path_for};
use archon_core::protocol::ClientKind;
use archon_daemon::ops::{RestartPlan, system::SystemOps};
use tokio::time::Instant;

use crate::connect::{connect_or_start, principal};
use crate::startup_lock::{LockState, probe};

use super::{STOP_POLL, STOP_WAIT};

const RELAUNCH_WAIT: Duration = Duration::from_secs(120);

pub(crate) enum Connection {
    Ready(ArchonClient),
    Down,
    Mismatch(Mismatch),
}

pub(crate) struct Mismatch {
    error: ArchonError,
    peer: Option<u32>,
}

impl Mismatch {
    pub(crate) fn error(&self) -> &ArchonError {
        &self.error
    }

    pub(crate) fn pid(&self) -> anyhow::Result<u32> {
        self.peer.with_context(|| {
            format!(
                "{}. The OS did not identify the socket peer, so no process was signalled",
                self.error
            )
        })
    }
}

/// `Down` only when nothing accepts the connection. A daemon that accepts it
/// but misses or fails the handshake is up, so that is an error, never `Down`.
pub(crate) async fn connect() -> anyhow::Result<Connection> {
    let socket = archon_client::default_socket();
    let accepted = match ArchonClient::connect_with_peer_pid(&socket, ClientKind::ArchonCli).await {
        Ok(accepted) => accepted,
        Err(ArchonError::Unavailable(_)) => return Ok(Connection::Down),
        Err(error) => return Err(error.into()),
    };
    let peer = accepted.peer;
    match accepted.handshake {
        Ok(client) => Ok(Connection::Ready(client.acting_for(principal()))),
        Err(error) if archon_client::is_incompatible(&error) => {
            Ok(Connection::Mismatch(Mismatch { error, peer }))
        }
        Err(error) => {
            let pid = peer.map_or_else(String::new, |pid| format!(" (pid {pid})"));
            Err(anyhow::Error::new(error).context(format!(
                "archond{pid} accepted the connection at {} but did not complete its handshake",
                socket.display()
            )))
        }
    }
}

pub(crate) async fn stop(mismatch: Mismatch) -> anyhow::Result<u32> {
    let pid = mismatch.pid()?;
    let lock = data_lock()?;
    signal(&mismatch, &lock, &socket()?, pid)?;
    let deadline = Instant::now() + STOP_WAIT;
    while probe(&lock)? == LockState::Exclusive {
        anyhow::ensure!(
            Instant::now() < deadline,
            "archond (pid {pid}) was sent SIGTERM, but {} is still held after {STOP_WAIT:?}",
            lock.display()
        );
        tokio::time::sleep(STOP_POLL).await;
    }
    Ok(pid)
}

fn signal(mismatch: &Mismatch, lock: &Path, socket: &Path, pid: u32) -> anyhow::Result<()> {
    assert_eq!(
        mismatch.peer,
        Some(pid),
        "only the incompatible peer can be stopped"
    );
    assert_ne!(
        pid,
        std::process::id(),
        "the CLI does not serve as the daemon"
    );
    anyhow::ensure!(
        matches!(principal(), Principal::Operator),
        "only the operator may stop archond"
    );
    crate::store_holders::terminate_archond(lock, pid, socket).with_context(|| {
        format!(
            "{}; could not safely stop archond (pid {pid})",
            mismatch.error
        )
    })
}

pub(crate) async fn restart(mismatch: Mismatch, installed_archon: &Path) -> anyhow::Result<()> {
    assert!(
        installed_archon.is_absolute(),
        "the replacement binary is named whole"
    );
    let pid = mismatch.pid()?;
    let socket = socket()?;
    let ops = SystemOps {
        archon_bin: installed_archon.to_owned(),
        workdir: std::env::current_dir().context("locating the restart working directory")?,
        startup_log: paths::startup_log_for(&socket),
    };
    let plan = RestartPlan {
        restart_aether: false,
    };
    let mut command = ops.restart_command(&plan, pid)?;
    signal(&mismatch, &data_lock()?, &socket, pid)?;
    eprintln!("archon: archond (pid {pid}) speaks another protocol. Sent SIGTERM to restart it.");
    let status = command
        .status()
        .await
        .context("archond was sent SIGTERM, but its relaunch helper could not run")?;
    anyhow::ensure!(
        status.success(),
        "archond relaunch exited with {status}; see {}",
        ops.startup_log.display()
    );
    Ok(())
}

/// The restart helper can outlive archond and the CLI that requested it.
pub(super) async fn relaunch(keep_aether: bool) -> anyhow::Result<ArchonClient> {
    let socket = socket()?;
    let previous = std::env::var_os(RELAUNCH_PREVIOUS_PID)
        .map(|value| value.to_string_lossy().parse::<u32>())
        .transpose()
        .context("invalid previous archond PID")?;
    wait_for_shutdown(&socket, previous).await?;
    if !keep_aether && super::owns_aetherd()? {
        let (_, text) = crate::cmd::instance::stop_aether().await?;
        println!("{text}");
    }
    connect_or_start().await
}

async fn wait_for_shutdown(socket: &Path, previous: Option<u32>) -> anyhow::Result<()> {
    let data = data_lock()?;
    let log = paths::startup_log_for(socket).with_extension("log.lock");
    assert_ne!(data, log, "the store and the log have independent locks");
    let deadline = Instant::now() + RELAUNCH_WAIT;
    loop {
        let held = match (probe(&data)?, probe(&log)?) {
            (LockState::Free, LockState::Free) => return Ok(()),
            (LockState::Free, _) => &log,
            _ => &data,
        };
        anyhow::ensure!(
            Instant::now() < deadline,
            "timed out after {RELAUNCH_WAIT:?} waiting for {} to be released",
            held.display()
        );
        // An autostart that won the race can already be serving the replacement.
        if let Some(previous) = previous
            && let Ok(Ok(Connection::Ready(client))) =
                tokio::time::timeout_at(deadline, connect()).await
            && client.welcome().pid != previous
        {
            return Ok(());
        }
        tokio::time::sleep(STOP_POLL).await;
    }
}

pub(crate) async fn wait_for_update_shutdown() -> anyhow::Result<()> {
    wait_for_shutdown(&socket()?, None).await
}

fn data_lock() -> anyhow::Result<PathBuf> {
    Ok(data_lock_path_for(
        &std::path::absolute(data_dir()).context("resolving the data directory")?,
    ))
}

fn socket() -> anyhow::Result<PathBuf> {
    std::path::absolute(archon_client::default_socket()).context("resolving the archond socket")
}
