//! The local update record, readable when either daemon is down.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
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

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Handover {
    pub archond: bool,
    pub restart_archond: bool,
    pub aetherd: bool,
    pub restart_aetherd: bool,
}

#[derive(Deserialize)]
struct Record {
    progress: Snapshot,
    handover: Option<Handover>,
}

pub fn read(data_dir: &Path) -> io::Result<Option<Snapshot>> {
    Ok(read_record(data_dir)?.map(|record| record.progress))
}

fn read_record(data_dir: &Path) -> io::Result<Option<Record>> {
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
    Ok(Some(record))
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

/// One updater's name for its job: a file of its own, locked while that
/// updater runs, which ends with the job as it ended.
#[derive(Debug)]
pub struct Publication {
    file: File,
}

/// Name `job`, whose record is saved, as the one the claim's holder drives.
/// Written and locked before it takes the name, so no reader sees it unlocked.
pub fn publish_job(data_dir: &Path, job: &str) -> io::Result<Publication> {
    assert!(
        data_dir.is_absolute(),
        "the updater resolves its data directory"
    );
    assert!(
        !job.is_empty() && !job.contains(char::is_whitespace),
        "a job id is one word"
    );
    let mut staged = tempfile::Builder::new()
        .prefix(".update-job-")
        .tempfile_in(data_dir)?;
    writeln!(staged, "{job}")?;
    staged.flush()?;
    match staged.as_file().try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(io::Error::other("an unnamed job file was already locked"));
        }
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let file = staged
        .persist(job_path(data_dir))
        .map_err(|error| error.error)?;
    Ok(Publication { file })
}

impl Publication {
    /// Leave `outcome`, the job as it ended, for the commands that follow it.
    pub fn finish(&mut self, outcome: &[u8]) -> io::Result<()> {
        assert!(!outcome.is_empty(), "an ended job is reported whole");
        assert!(!outcome.contains(&b'\n'), "the outcome is one line");
        self.file.seek(SeekFrom::End(0))?;
        self.file.write_all(outcome)?;
        self.file.sync_data()
    }
}

/// A command's handle on the job a running updater published: it names that
/// job, and later its outcome, whatever job is published after it.
#[derive(Debug)]
pub struct Published {
    file: File,
    id: String,
}

/// The job the running updater published; `None` while no updater holds
/// one, as between its claim and its record of the job.
pub fn published_job(data_dir: &Path) -> io::Result<Option<Published>> {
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
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let id = text.split('\n').next().unwrap_or_default().to_owned();
    if id.is_empty() || !text.contains('\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a published job file names no job",
        ));
    }
    Ok(Some(Published { file, id }))
}

impl Published {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether the updater that published this job still runs.
    pub fn running(&self) -> io::Result<bool> {
        match self.file.try_lock_shared() {
            Ok(()) => self.file.unlock().map(|()| false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// The job as its updater ended it; `None` when it ended without saying,
    /// as when it was killed. Read only once it no longer [runs](Self::running).
    pub fn outcome(&mut self) -> io::Result<Option<String>> {
        self.file.seek(SeekFrom::Start(0))?;
        let mut text = String::new();
        self.file.read_to_string(&mut text)?;
        let (named, outcome) = text.split_once('\n').unwrap_or((&text, ""));
        if named != self.id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the file that published job {} now names {named}", self.id),
            ));
        }
        Ok(Some(outcome.to_owned()).filter(|outcome| !outcome.is_empty()))
    }
}

/// The running job's saved plan for this drain. The general update lock
/// alone can belong to an updater that has yet to open and publish its job.
pub fn handover_plan(data_dir: &Path, id: &str) -> io::Result<Option<Handover>> {
    let Some(owner) = published_job(data_dir)? else {
        return Ok(None);
    };
    if owner.id() != id || !active(data_dir)? {
        return Ok(None);
    }
    let plan = read_record(data_dir)?.and_then(|record| {
        let progress = &record.progress;
        match record.handover {
            Some(plan)
                if progress.id == id
                    && progress.phase == Phase::StopArchond
                    && progress.error.is_none()
                    && plan.archond
                    && plan.restart_archond =>
            {
                Some(plan)
            }
            _ => None,
        }
    });
    if plan.is_some() && owner.running()? {
        return Ok(plan);
    }
    Ok(None)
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
    fn a_follower_keeps_the_job_it_read_and_its_outcome_after_another_is_published() {
        let data = tempfile::tempdir().unwrap();
        assert!(
            published_job(data.path()).unwrap().is_none(),
            "none published"
        );
        let mut first = publish_job(data.path(), "01FIRST").unwrap();
        let mut followed = published_job(data.path()).unwrap().expect("a running job");
        assert_eq!(followed.id(), "01FIRST");
        assert!(followed.running().unwrap() && followed.running().unwrap());

        first.finish(br#"{"ended":"first"}"#).unwrap();
        drop(first);
        until_released(data.path());
        let next = publish_job(data.path(), "01NEXT").unwrap();
        assert_eq!(published_job(data.path()).unwrap().unwrap().id(), "01NEXT");
        assert!(!followed.running().unwrap(), "the first updater ended");
        assert_eq!(followed.id(), "01FIRST", "a later job does not rename it");
        assert_eq!(
            followed.outcome().unwrap().as_deref(),
            Some(r#"{"ended":"first"}"#)
        );
        drop(next);
        until_released(data.path());
        let killed = publish_job(data.path(), "01KILLED").unwrap();
        let mut silent = published_job(data.path()).unwrap().unwrap();
        drop(killed);
        assert_eq!(silent.outcome().unwrap(), None, "ended unsaid");
    }

    /// Until no updater holds the job published in `data`; a parallel test's
    /// fork holds a dropped lock until it execs.
    fn until_released(data: &Path) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while published_job(data).unwrap().is_some() {
            assert!(
                Instant::now() < deadline,
                "a job no updater holds is no running one"
            );
            std::thread::sleep(PROBE_RETRY);
        }
    }
}
