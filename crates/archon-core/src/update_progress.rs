//! The local update record, readable when either daemon is down.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Release,
    UpdateAether,
    StopArchond,
    StartAether,
    StartArchond,
    Orchestrator,
    Remote,
    Done,
}

impl Phase {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Release => "Downloading and verifying the Archon release",
            Self::UpdateAether => "Updating Aether",
            Self::StopArchond => "Stopping archond for handover",
            Self::StartAether => "Starting Archon's aetherd on the installed build",
            Self::StartArchond => "Starting archond on the installed build",
            Self::Orchestrator => "Replacing and briefing the orchestrator",
            Self::Remote => "Reapplying the remote configuration",
            Self::Done => "Update complete",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: String,
    pub phase: Phase,
    pub lines: Vec<String>,
    pub detail: Option<String>,
    pub error: Option<String>,
    pub started_at: u64,
}

impl Snapshot {
    pub fn new() -> Self {
        Self {
            id: ulid::Ulid::generate().to_string(),
            phase: Phase::Release,
            lines: vec![Phase::Release.describe().to_owned()],
            detail: None,
            error: None,
            started_at: now_secs(),
        }
    }

    pub fn describe(&self) -> String {
        let phase = self.phase.describe();
        if let Some(error) = &self.error {
            return format!(
                "Update stopped at ‘{phase}’. {error} Resume with `archon update --yes`."
            );
        }
        if self.phase == Phase::Done {
            return format!("{phase}.");
        }
        let elapsed = now_secs().saturating_sub(self.started_at);
        match &self.detail {
            Some(detail) => format!("{phase} ({elapsed}s elapsed). {detail}"),
            None => format!("{phase} ({elapsed}s elapsed)."),
        }
    }
}

impl Default for Snapshot {
    fn default() -> Self {
        Self::new()
    }
}

pub fn now_secs() -> u64 {
    crate::now().timestamp().try_into().unwrap_or_default()
}

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("update-state.json")
}

pub fn lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join("update.lock")
}

pub fn read(data_dir: &Path) -> io::Result<Option<Snapshot>> {
    #[derive(Deserialize)]
    struct Record {
        progress: Snapshot,
    }

    let bytes = match std::fs::read(path(data_dir)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let record: Record = serde_json::from_slice(&bytes)?;
    if record.progress.id.is_empty()
        || record
            .progress
            .lines
            .iter()
            .any(|line| line.trim().is_empty())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "update progress is missing its id or a report",
        ));
    }
    Ok(Some(record.progress))
}

pub fn active(data_dir: &Path) -> io::Result<bool> {
    let lock = match File::open(lock_path(data_dir)) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match lock.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Only the active job can take archond down without its relaunch helper.
pub fn owns_handover(data_dir: &Path, id: &str) -> io::Result<bool> {
    Ok(active(data_dir)?
        && read(data_dir)?.is_some_and(|record| {
            record.id == id && record.phase == Phase::StopArchond && record.error.is_none()
        }))
}

pub fn holds_autostart(data_dir: &Path) -> io::Result<bool> {
    Ok(read(data_dir)?
        .is_some_and(|record| matches!(record.phase, Phase::StopArchond | Phase::StartAether)))
}
