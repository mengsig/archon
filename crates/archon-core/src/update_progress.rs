//! The local update record, readable when either daemon is down.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
    /// The command that resumes this update when the installed `archon`
    /// cannot: a kept copy of the updater that wrote this record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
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
            resume: None,
        }
    }

    pub fn resume_command(&self) -> &str {
        self.resume.as_deref().unwrap_or("archon update --yes")
    }

    pub fn describe(&self) -> String {
        let phase = self.phase.describe();
        if let Some(error) = &self.error {
            let resume = self.resume_command();
            return format!("Update stopped at ‘{phase}’. {error} Resume with `{resume}`.");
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

/// What the detached updater writes to stdout and stderr, appended per run.
pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("update.log")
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

/// How long a claim waits out status probes, which hold the lock shared for an instant.
const PROBE_WAIT: Duration = Duration::from_secs(2);
const PROBE_RETRY: Duration = Duration::from_millis(5);

/// The updater's exclusive lock, or `None` while another updater holds it.
/// A shared holder is a status probe ([`active`]), never an updater, so the
/// claim waits it out instead of mistaking it for one.
pub fn claim(data_dir: &Path) -> io::Result<Option<File>> {
    assert!(
        data_dir.is_absolute(),
        "the updater resolves its data directory"
    );
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(lock_path(data_dir))?;
    let deadline = Instant::now() + PROBE_WAIT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(Some(lock)),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error),
        }
        // Only an exclusive holder, another updater, refuses a shared lock.
        match lock.try_lock_shared() {
            Ok(()) => lock.unlock()?,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("status probes held the updater lock for {PROBE_WAIT:?}"),
            ));
        }
        std::thread::sleep(PROBE_RETRY);
    }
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

/// Where the updater holding the claim names the job it drives.
pub fn job_path(data_dir: &Path) -> PathBuf {
    data_dir.join("update-job.lock")
}

/// Name `job`, whose record is saved, as the one the claim's holder drives
/// while the returned lock is held. Written before it is locked, so a
/// locked file never names an earlier job.
pub fn publish_job(data_dir: &Path, job: &str) -> io::Result<File> {
    assert!(
        data_dir.is_absolute(),
        "the updater resolves its data directory"
    );
    assert!(
        !job.is_empty() && !job.contains(char::is_whitespace),
        "a job id is one word"
    );
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(job_path(data_dir))?;
    file.write_all(job.as_bytes())?;
    let deadline = Instant::now() + PROBE_WAIT;
    // Only the claim's holder locks it exclusively; anything else is a probe.
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(PROBE_RETRY);
            }
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("probes held the job lock for {PROBE_WAIT:?}"),
                ));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// The job the running updater published; `None` while no updater holds
/// one, as between its claim and its record of the job.
pub fn published_job(data_dir: &Path) -> io::Result<Option<String>> {
    let mut file = match File::open(job_path(data_dir)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match file.try_lock_shared() {
        Ok(()) => return Ok(None),
        Err(TryLockError::WouldBlock) => {}
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let mut job = String::new();
    file.read_to_string(&mut job)?;
    // A later holder may be writing its own between its lock and this read.
    Ok(Some(job).filter(|job| !job.is_empty()))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_update_names_the_command_that_resumes_it() {
        let mut snapshot = Snapshot::new();
        snapshot.error = Some("The download failed.".into());
        assert!(
            snapshot
                .describe()
                .ends_with("The download failed. Resume with `archon update --yes`."),
            "{}",
            snapshot.describe()
        );
        snapshot.resume = Some("/data/update-worker/1.7.0/archon update --yes".into());
        assert!(
            snapshot
                .describe()
                .ends_with("Resume with `/data/update-worker/1.7.0/archon update --yes`."),
            "{}",
            snapshot.describe()
        );
        let record = serde_json::to_value(Snapshot::new()).unwrap();
        assert!(
            record.get("resume").is_none(),
            "a record without a kept updater is the one older releases read"
        );
    }

    fn probe_lock(data: &Path) -> File {
        let file = File::open(lock_path(data)).unwrap();
        file.try_lock_shared().unwrap();
        file
    }

    #[test]
    fn a_status_probe_holding_the_lock_does_not_turn_the_claim_away() {
        let data = tempfile::tempdir().unwrap();
        drop(claim(data.path()).unwrap().unwrap());
        let probe = probe_lock(data.path());
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(probe);
        });
        let started = Instant::now();
        let owner = claim(data.path()).unwrap();
        assert!(owner.is_some(), "a shared probe is not another updater");
        assert!(started.elapsed() < PROBE_WAIT, "the probe was waited out");
        assert!(
            active(data.path()).unwrap(),
            "the claim is visible to probes"
        );
        release.join().unwrap();
    }

    #[test]
    fn a_running_updater_keeps_the_claim_and_probes_see_it() {
        let data = tempfile::tempdir().unwrap();
        assert!(!active(data.path()).unwrap(), "no lock file, no updater");
        let first = claim(data.path())
            .unwrap()
            .expect("the first updater claims");
        let started = Instant::now();
        assert!(
            claim(data.path()).unwrap().is_none(),
            "a second updater attaches"
        );
        assert!(started.elapsed() < PROBE_WAIT, "an updater is told at once");
        assert!(active(data.path()).unwrap());
        drop(first);
        assert!(
            !active(data.path()).unwrap(),
            "the claim ends with the updater"
        );
        assert!(claim(data.path()).unwrap().is_some());
    }

    #[test]
    fn only_a_held_job_lock_names_the_running_job() {
        let data = tempfile::tempdir().unwrap();
        assert_eq!(published_job(data.path()).unwrap(), None, "none published");
        let held = publish_job(data.path(), "01FIRST").unwrap();
        assert_eq!(
            published_job(data.path()).unwrap().as_deref(),
            Some("01FIRST")
        );
        drop(held);
        assert_eq!(
            published_job(data.path()).unwrap(),
            None,
            "a job no updater holds is no running one, though its file remains"
        );
        let probe = File::open(job_path(data.path())).unwrap();
        probe.try_lock_shared().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(probe);
        });
        let held = publish_job(data.path(), "01NEXT").unwrap();
        assert_eq!(
            published_job(data.path()).unwrap().as_deref(),
            Some("01NEXT"),
            "a probe delays the next job's publication, and it replaces the first"
        );
        release.join().unwrap();
        drop(held);
    }
}
