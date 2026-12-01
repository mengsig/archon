use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::Deserialize;

use super::{Instance, POLL, is_listening};

const REPORT_EVERY: Duration = Duration::from_secs(5);
const LOG_TAIL_BYTES: u64 = 8 * 1024;
const PROGRESS_PREFIX: &str = "AETHER_STARTUP_V1 ";
const ERROR_PREFIX: &str = "AETHER_STARTUP_ERROR_V1 ";
const STDERR_NAME: &str = "aetherd-stderr.log";

pub(super) fn start(
    instance: &Instance,
    aether: &Path,
    report: &dyn Fn(String),
) -> anyhow::Result<()> {
    assert!(
        instance.data_dir.is_dir(),
        "the data directory exists first"
    );
    assert!(
        instance.socket.is_absolute(),
        "the daemon gets an absolute socket"
    );
    let log = StartupLog::snapshot(&instance.socket);
    let (diagnostics, kept) = stderr_file(&instance.archon_data_dir)?;
    // The detached CLI can time out before its child does. Own the daemon directly.
    let child = instance
        .aether_daemon_command(aether)?
        .args(["daemon", "--foreground", "--detached"])
        .current_dir(&instance.data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(diagnostics.try_clone()?)
        .spawn()
        .with_context(|| format!("starting Archon's own aetherd with {}", aether.display()))?;
    wait_for_start(
        child,
        diagnostics,
        &instance.socket,
        &log,
        report,
        Instant::now,
    )
    .with_context(|| format!("aetherd's stderr is kept in {}", kept.display()))
}

/// aetherd's stderr for its whole life, under a name the operator can read
/// later. A fresh file replaces the name, so an earlier aetherd keeps its own.
fn stderr_file(dir: &Path) -> anyhow::Result<(File, PathBuf)> {
    assert!(dir.is_absolute(), "Archon's data directory is resolved");
    let path = dir.join(STDERR_NAME);
    let staged = tempfile::NamedTempFile::new_in(dir).with_context(|| {
        format!(
            "opening a private file in {} for aetherd's stderr",
            dir.display()
        )
    })?;
    let file = staged
        .persist(&path)
        .with_context(|| format!("keeping aetherd's stderr at {}", path.display()))?;
    assert_eq!(
        file.metadata()?.len(),
        0,
        "each start begins a new stderr file"
    );
    Ok((file, path))
}

fn wait_for_start(
    mut child: Child,
    mut diagnostics: File,
    socket: &Path,
    log: &StartupLog,
    publish: &dyn Fn(String),
    mut now: impl FnMut() -> Instant,
) -> anyhow::Result<()> {
    assert!(
        POLL < REPORT_EVERY,
        "process exits are checked between reports"
    );
    assert_ne!(
        log.path, socket,
        "startup evidence is separate from the socket"
    );
    let started = now();
    // A start that answers within the first interval reports nothing.
    let mut report_at = started + REPORT_EVERY;
    let mut warned = false;
    let pid = child.id();
    loop {
        let state = child
            .try_wait()
            .context("checking Archon's aetherd process")?;
        if is_listening(socket) {
            reap_in_background(child);
            return Ok(());
        }
        if let Some(status) = state {
            let failure = startup_failure(pid, log, &mut diagnostics);
            return Err(exited(socket, pid, status, &failure));
        }
        let at = now();
        if at >= report_at {
            let progress = match log.records() {
                Ok(records) => latest_progress(&records, pid),
                Err(error) => {
                    if !warned {
                        tracing::warn!(%error, path = %log.path.display(), "reading aetherd startup progress");
                        warned = true;
                    }
                    None
                }
            };
            let message = report(socket, pid, at.duration_since(started), progress.as_ref());
            tracing::debug!("{message}");
            publish(message);
            report_at = at + REPORT_EVERY;
        }
        std::thread::sleep(POLL);
    }
}

fn report(socket: &Path, pid: u32, elapsed: Duration, progress: Option<&Progress>) -> String {
    let step = progress.map_or_else(|| "process is running".to_owned(), Progress::describe);
    format!(
        "Archon's aetherd (pid {pid}) is starting on {} ({}s elapsed): {step}",
        socket.display(),
        elapsed.as_secs()
    )
}

fn reap_in_background(mut child: Child) {
    let pid = child.id();
    if let Err(error) = std::thread::Builder::new()
        .name("reap-aetherd".into())
        .spawn(move || {
            if let Err(error) = child.wait() {
                tracing::warn!(pid, %error, "waiting for aetherd to exit");
            }
        })
    {
        tracing::warn!(pid, %error, "starting a thread to reap aetherd on exit");
    }
}

fn exited(socket: &Path, pid: u32, status: ExitStatus, failure: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "Archon's aetherd (pid {pid}) exited with {status} before it listened on {}: {failure}",
        socket.display()
    )
}

/// aetherd's own failure record first, then what it wrote to stderr.
fn startup_failure(pid: u32, log: &StartupLog, diagnostics: &mut File) -> String {
    let record = match log.records() {
        Ok(records) => record_for::<Failure>(&records, ERROR_PREFIX, |record| record.pid == pid)
            .map(|record| record.error),
        Err(error) => Some(format!("reading {}: {error}", log.path.display())),
    };
    let stderr = match read_tail(diagnostics) {
        Ok(text) if text.trim().is_empty() => None,
        Ok(text) => Some(text.trim().to_owned()),
        Err(error) => Some(format!("reading the daemon's stderr: {error}")),
    };
    match (record, stderr) {
        (Some(record), Some(stderr)) => format!("{record}; stderr: {stderr}"),
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => "the daemon wrote nothing to stderr".to_owned(),
    }
}

#[derive(Deserialize)]
struct Progress {
    pid: u32,
    phase: String,
    done: Option<u64>,
    total: Option<u64>,
}

impl Progress {
    fn describe(&self) -> String {
        let phase = self.phase.replace('_', " ");
        let (Some(done), Some(total)) = (self.done, self.total) else {
            return phase;
        };
        match self.phase.as_str() {
            "migrating" => format!("{phase} schema {done} → {total}"),
            "compressing" | "verifying" => format!("{phase} {done}/{total} bytes"),
            _ => format!("{phase} {done}/{total}"),
        }
    }
}

#[derive(Deserialize)]
struct Failure {
    pid: u32,
    error: String,
}

fn latest_progress(records: &str, pid: u32) -> Option<Progress> {
    record_for(records, PROGRESS_PREFIX, |progress: &Progress| {
        progress.pid == pid
            && !progress.phase.is_empty()
            && progress
                .phase
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
    })
}

fn record_for<T: serde::de::DeserializeOwned>(
    text: &str,
    prefix: &str,
    matches: impl Fn(&T) -> bool,
) -> Option<T> {
    // A writer can be between writes. Parse only records terminated by a newline.
    let (complete, _) = text.rsplit_once('\n')?;
    complete
        .lines()
        .rev()
        .filter_map(|line| line.strip_prefix(prefix))
        .filter_map(|json| serde_json::from_str::<T>(json).ok())
        .find(matches)
}

#[derive(PartialEq, Eq)]
struct LogStamp {
    device: u64,
    inode: u64,
    len: u64,
    changed: (i64, i64),
}

impl From<Metadata> for LogStamp {
    fn from(meta: Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            len: meta.len(),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

struct StartupLog {
    path: PathBuf,
    before: Option<LogStamp>,
}

impl StartupLog {
    fn snapshot(socket: &Path) -> Self {
        let path = socket.with_extension("startup.log");
        let before = match std::fs::symlink_metadata(&path) {
            Ok(meta) => Some(meta.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "checking existing aetherd startup log");
                None
            }
        };
        Self { path, before }
    }

    fn records(&self) -> io::Result<String> {
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(flags.bits() as _)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
            Err(error) => return Err(error),
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "startup log is not a private regular file",
            ));
        }
        if self
            .before
            .as_ref()
            .is_some_and(|before| *before == LogStamp::from(meta))
        {
            return Ok(String::new());
        }
        read_tail(&mut file)
    }
}

fn read_tail(file: &mut File) -> io::Result<String> {
    let len = file.metadata()?.len();
    let first = len.saturating_sub(LOG_TAIL_BYTES);
    assert!(first <= len, "the tail offset is within the file");
    file.seek(SeekFrom::Start(first))?;
    let mut bytes = Vec::new();
    file.take(LOG_TAIL_BYTES).read_to_end(&mut bytes)?;
    assert!(
        bytes.len() as u64 <= LOG_TAIL_BYTES,
        "bounded startup diagnostics"
    );
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests;
