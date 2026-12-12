//! The real [`OpsPort`]: the programs on this machine, run without a shell
//! under a time limit, and the detached `archon daemon relaunch` helper.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use archon_core::{error::ArchonError, paths, update_progress};
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command};

use super::install::{InstallStep, Program};
use super::{OpsPort, RestartPlan};
use crate::context::DaemonPaths;
use crate::executor::clip;

/// Most one install may take: `cargo install` builds Archon from source.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(45 * 60);
/// Leave room for the reply within the client's 60-second request timeout.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Characters of a failed command's output kept in its error.
const MAX_DETAIL_CHARS: usize = 1_500;
/// `<program> update --check` exits with this when a newer release exists.
const UPDATE_AVAILABLE: i32 = 10;
/// The worker found an updater that already owns the changes.
pub const UPDATE_ATTACH: u8 = 75;
/// A worker sends this after claiming ownership and saving its checkpoint.
pub const UPDATE_READY: &[u8] = b"Release worker ready\n";
const UPDATE_START_WAIT: Duration = Duration::from_secs(5);

pub fn open_update_log(data: &Path) -> io::Result<File> {
    assert!(data.is_absolute(), "the update data directory is resolved");
    OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .mode(0o600)
        .open(update_progress::log_path(data))
}

/// Both the terminal and the chat start the same worker with resolved instance paths.
pub fn update_worker_command(
    archon: &Path,
    data: &Path,
    socket: &Path,
    args: &[&str],
    log: &File,
) -> io::Result<Command> {
    assert!(archon.is_absolute(), "the installed binary is named whole");
    assert!(
        data.is_absolute() && socket.is_absolute(),
        "the worker uses resolved instance paths"
    );
    let config = std::path::absolute(paths::config_dir())?;
    let mut command = archon_core::daemon_env::detached_command(archon)?;
    command
        .args(["_update-worker", "--yes"])
        .args(args)
        .env("ARCHON_DATA_DIR", data)
        .env("ARCHON_CONFIG_DIR", config)
        .env("ARCHON_SOCKET", socket)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?);
    Ok(Command::from(command))
}

#[derive(Debug, Clone)]
pub struct SystemOps {
    /// This archond's executable; the restart helper is the same binary.
    pub archon_bin: PathBuf,
    /// Where commands run: never a repository, nor the operator's directory.
    pub workdir: PathBuf,
    /// archond's startup log, which the restart helper appends to.
    pub startup_log: PathBuf,
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl SystemOps {
    /// Prepare the helper, which redirects diagnostics to archond's startup log.
    pub fn restart_command(
        &self,
        plan: &RestartPlan,
        previous_pid: u32,
    ) -> Result<Command, ArchonError> {
        assert!(previous_pid > 1, "the previous daemon has a real PID");
        assert!(
            self.workdir.is_absolute(),
            "the helper's working directory is resolved"
        );
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.startup_log)
            .map_err(|e| ArchonError::io(format!("opening {}", self.startup_log.display()), e))?;
        let stderr = log
            .try_clone()
            .map_err(|e| ArchonError::io("sharing the startup log", e))?;
        let mut command = Command::from(
            archon_core::daemon_env::detached_command(&self.archon_bin)
                .map_err(|e| ArchonError::io("preparing an independent archond relaunch", e))?,
        );
        command
            .args(plan.helper_args())
            .env(
                archon_core::ops::RELAUNCH_PREVIOUS_PID,
                previous_pid.to_string(),
            )
            .current_dir(&self.workdir)
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(stderr)
            .process_group(0)
            .kill_on_drop(false);
        Ok(command)
    }

    async fn run(
        &self,
        program: &Path,
        args: &[&str],
        limit: Duration,
    ) -> Result<Ran, ArchonError> {
        let what = format!("{} {}", program.display(), args.join(" "));
        let child = Command::new(program)
            .args(args)
            .current_dir(&self.workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ArchonError::io(format!("running {what}"), e))?;
        let group = child
            .id()
            .and_then(|pid| rustix::process::Pid::from_raw(pid as i32));
        let Ok(output) = tokio::time::timeout(limit, child.wait_with_output()).await else {
            if let Some(group) = group {
                // Gone already is fine: kill_on_drop reaps it.
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            }
            return Err(ArchonError::Unavailable(format!(
                "{what} timed out after {}s",
                limit.as_secs()
            )));
        };
        let output = output.map_err(|e| ArchonError::io(what, e))?;
        Ok(Ran {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

#[async_trait::async_trait]
impl OpsPort for SystemOps {
    fn locate(&self, program: Program) -> Option<PathBuf> {
        match program {
            Program::Archon => Some(self.archon_bin.clone()),
            Program::Aether => find_on_path(program.name()),
        }
    }

    fn cargo_bin(&self) -> Option<PathBuf> {
        archon_core::paths::cargo_bin_dir()
    }

    async fn install(&self, step: &InstallStep) -> Result<Option<String>, ArchonError> {
        let args: Vec<&str> = step.args.iter().map(String::as_str).collect();
        let ran = self.run(&step.command, &args, INSTALL_TIMEOUT).await?;
        if ran.code == Some(0) {
            let notes = if step.program == Program::Aether && args.first() == Some(&"update") {
                aether_update_notes(&ran.stdout).map(str::to_owned)
            } else {
                None
            };
            return Ok(notes);
        }
        let said = format!("{}{}", ran.stderr.trim(), ran.stdout.trim());
        Err(ArchonError::Unavailable(format!(
            "{} failed ({}): {}",
            step.describe(),
            exit_text(ran.code),
            tail(&said)
        )))
    }

    async fn installed_version(&self, program: Program) -> Result<Option<String>, ArchonError> {
        let Some(binary) = self.locate(program) else {
            return Ok(None);
        };
        let ran = self.run(&binary, &["--version"], PROBE_TIMEOUT).await?;
        if ran.code != Some(0) {
            return Err(ArchonError::Unavailable(format!(
                "`{} --version` failed ({})",
                binary.display(),
                exit_text(ran.code)
            )));
        }
        let line = ran.stdout.lines().next().unwrap_or("");
        let version = archon_core::ops::bare_version(line);
        Ok((!version.is_empty()).then(|| version.to_owned()))
    }

    async fn latest_release(&self, program: Program) -> Result<Option<String>, ArchonError> {
        let Some(binary) = self.locate(program) else {
            return Ok(None);
        };
        let args = ["update", "--check", "--json"];
        let ran = self.run(&binary, &args, PROBE_TIMEOUT).await?;
        if !matches!(ran.code, Some(0 | UPDATE_AVAILABLE)) {
            return Err(ArchonError::Unavailable(format!(
                "`{} update --check` failed ({}): {}",
                binary.display(),
                exit_text(ran.code),
                tail(ran.stderr.trim())
            )));
        }
        latest_in(&ran.stdout).map(Some)
    }

    async fn start_release_worker(
        &self,
        paths: &DaemonPaths,
        version: Option<&str>,
        wait: u64,
        requeue: bool,
    ) -> Result<(), ArchonError> {
        let data = &paths.data_dir;
        assert_eq!(
            self.archon_bin, paths.archon_bin,
            "upgrade the running installation"
        );
        assert!(
            (1..=archon_core::ops::MAX_DRAIN_SECS).contains(&wait),
            "the drain wait is validated"
        );
        let log = open_update_log(data).map_err(|error| {
            ArchonError::io(
                format!("opening {}", update_progress::log_path(data).display()),
                error,
            )
        })?;
        let wait = wait.to_string();
        let version = version.map(|v| format!("v{v}"));
        let mut args = vec!["--wait", &wait];
        if requeue {
            args.push("--requeue");
        }
        if let Some(version) = &version {
            args.extend(["--version", version]);
        }
        let mut child = update_worker_command(&self.archon_bin, data, &paths.socket, &args, &log)
            .and_then(|mut command| {
                command
                    .stdout(Stdio::piped())
                    .current_dir(&self.workdir)
                    .spawn()
            })
            .map_err(|error| ArchonError::io("starting the release updater", error))?;
        let result =
            tokio::time::timeout(UPDATE_START_WAIT, wait_for_worker(&mut child, data)).await;
        reap_update_worker(child, update_progress::log_path(data));
        result.map_err(|_| {
            update_start_error(
                data,
                "The release updater did not acknowledge its start in time",
            )
        })?
    }

    fn spawn_restart(&self, plan: &RestartPlan) -> Result<(), ArchonError> {
        let mut child = self
            .restart_command(plan, std::process::id())?
            .spawn()
            .map_err(|e| ArchonError::io("starting `archon daemon relaunch`", e))?;
        // Reaped while archond still runs; once it exits, init adopts it.
        tokio::spawn(async move {
            match child.wait().await {
                Ok(status) => tracing::info!(%status, "restart helper exited"),
                Err(error) => tracing::warn!(%error, "restart helper not reaped"),
            }
        });
        Ok(())
    }
}

async fn wait_for_worker(child: &mut Child, data: &Path) -> Result<(), ArchonError> {
    assert!(data.is_absolute(), "the update checkpoint is resolved");
    let mut stdout = child
        .stdout
        .take()
        .expect("chat captures the worker's acknowledgement");
    let mut ready = [0; UPDATE_READY.len()];
    match stdout.read_exact(&mut ready).await {
        Ok(_) if ready.as_slice() == UPDATE_READY => Ok(()),
        Ok(_) => Err(update_start_error(
            data,
            "The release updater sent an unexpected acknowledgement",
        )),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            let status = child
                .wait()
                .await
                .map_err(|error| ArchonError::io("waiting for the release updater", error))?;
            if status.code() == Some(i32::from(UPDATE_ATTACH)) {
                return Err(ArchonError::Unavailable(
                    "A release update is already running. Follow it with `archon status`.".into(),
                ));
            }
            Err(update_start_error(
                data,
                format!("The release updater exited with {status} before acknowledging its start"),
            ))
        }
        Err(error) => Err(update_start_error(
            data,
            format!("Could not read the release updater's acknowledgement ({error})"),
        )),
    }
}

fn update_start_error(data: &Path, reason: impl std::fmt::Display) -> ArchonError {
    ArchonError::Unavailable(format!(
        "{reason}. See {} and retry with `archon update --yes`.",
        update_progress::log_path(data).display()
    ))
}

fn reap_update_worker(mut child: Child, log: PathBuf) {
    tokio::spawn(async move {
        match child.wait().await {
            Ok(status) if status.success() || status.code() == Some(i32::from(UPDATE_ATTACH)) => {}
            Ok(status) => tracing::error!(%status, path = %log.display(), "release updater failed"),
            Err(error) => {
                tracing::error!(%error, path = %log.display(), "waiting for the release updater")
            }
        }
    });
}

/// Aether prints these sections between the release summary and the download URL.
pub fn aether_update_notes(stdout: &str) -> Option<&str> {
    let (release, _) = stdout.split_once("\nDownloading ")?;
    let start = release.find("\nBefore updating to ")?;
    Some(release[start..].trim())
}

/// The release a `<program> update --check --json` names: archon's
/// `release`, aether's `latest`.
fn latest_in(json: &str) -> Result<String, ArchonError> {
    let value: serde_json::Value = serde_json::from_str(json.trim())?;
    let release = ["release", "latest"]
        .into_iter()
        .find_map(|key| value[key].as_str())
        .ok_or_else(|| {
            ArchonError::Protocol(format!("no release named in {}", tail(json.trim())))
        })?;
    Ok(archon_core::ops::bare_version(release).to_owned())
}

fn exit_text(code: Option<i32>) -> String {
    code.map_or_else(
        || "killed by a signal".into(),
        |code| format!("exit {code}"),
    )
}

/// The end of a command's output, where its error is.
fn tail(text: &str) -> String {
    let chars = text.chars().count();
    let skipped: String = text
        .chars()
        .skip(chars.saturating_sub(MAX_DETAIL_CHARS))
        .collect();
    clip(&skipped, MAX_DETAIL_CHARS)
}

/// The executable `name` on archond's `PATH`, canonical.
fn find_on_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .and_then(|found| found.canonicalize().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::ops::UpgradeTarget;

    #[test]
    fn the_latest_release_is_read_from_either_programs_check() {
        let archon = r#"{"status":"upgrade","current":"1.2.2","release":"1.2.3"}"#;
        assert_eq!(latest_in(archon).unwrap(), "1.2.3");
        let aether = r#"{"current":"1.0.6","latest":"v1.0.7","update_available":true}"#;
        assert_eq!(latest_in(aether).unwrap(), "1.0.7");
        assert!(latest_in(r#"{"current":"1.0.6"}"#).is_err());
        assert!(latest_in("not json").is_err());
    }

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        archon_core::testing::write_script(&path, &format!("#!/bin/sh\n{body}\n"));
        path
    }

    fn ops(dir: &Path, archon_bin: PathBuf) -> SystemOps {
        SystemOps {
            archon_bin,
            workdir: dir.to_path_buf(),
            startup_log: dir.join("archond.log"),
        }
    }

    #[tokio::test]
    async fn a_fake_archon_reports_its_versions_and_a_failed_install() {
        let dir = tempfile::tempdir().unwrap();
        let body = r#"case "$1" in
--version) echo "archon 1.2.2" ;;
update) echo '{"status":"upgrade","current":"1.2.2","release":"1.2.3"}'; exit 10 ;;
esac"#;
        let ops = ops(dir.path(), script(dir.path(), "archon", body));
        let version = ops.installed_version(Program::Archon).await.unwrap();
        assert_eq!(version.as_deref(), Some("1.2.2"));
        let latest = ops.latest_release(Program::Archon).await.unwrap();
        assert_eq!(latest.as_deref(), Some("1.2.3"));

        let failing = script(dir.path(), "installer", "echo 'no such tag' >&2; exit 3");
        let step = InstallStep {
            program: Program::Archon,
            command: failing,
            args: vec!["update".into()],
        };
        let error = ops.install(&step).await.unwrap_err().to_string();
        assert!(
            error.contains("exit 3") && error.contains("no such tag"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_aether_release_install_confirms_migration_without_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let body = r#"
[ "$1" = update ] || exit 2
for arg in "$@"; do
    if [ "$arg" = --yes ]; then
        printf '%s\n' 'Updating aether to 1.5.5.' '' 'What 1.5.5 brings:' '' 'Release summary.' '' \
            'Before updating to 1.5.5:' '' 'The store migrates one way. Backups go in migration-backups/.' '' \
            'Downloading https://example.invalid/archive' 'Installed aether 1.5.5.'
        exit 0
    fi
done
echo 'migration not confirmed' >&2
exit 1
"#;
        let aether = script(dir.path(), "aether", body);
        let ops = ops(dir.path(), dir.path().join("archon"));
        for target in [
            UpgradeTarget::Latest,
            UpgradeTarget::Version("1.5.5".into()),
        ] {
            let step =
                super::super::install::plan(Program::Aether, &target, &aether, None).unwrap();
            assert_eq!(step.command, aether);
            let notes = tokio::time::timeout(Duration::from_secs(2), ops.install(&step))
                .await
                .expect("the fake installer exits promptly")
                .unwrap();
            assert_eq!(
                notes.as_deref(),
                Some(
                    "Before updating to 1.5.5:\n\nThe store migrates one way. Backups go in migration-backups/."
                )
            );
        }
    }

    #[tokio::test]
    async fn a_probe_that_stalls_returns_a_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ops = ops(dir.path(), script(dir.path(), "stall", "sleep 60"));
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            ops.run(&ops.archon_bin, &["--version"], Duration::from_millis(50)),
        )
        .await
        .expect("the probe must stop promptly");
        let error = result.err().expect("a stalled probe fails").to_string();
        assert!(
            error.contains("--version") && error.contains("timed out"),
            "{error}"
        );
        assert!(PROBE_TIMEOUT < Duration::from_secs(60));
    }

    #[tokio::test]
    async fn a_chat_worker_gets_resolved_paths_and_reports_an_exit_before_its_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let body = r#"
printf '%s\n' "$*" "$ARCHON_DATA_DIR" "$ARCHON_CONFIG_DIR" "$ARCHON_SOCKET" >&2
test -z "${AETHER_BACKGROUND_JOB:-}" || exit 62
exit 23
"#;
        let archon = script(dir.path(), "archon", body);
        let ops = ops(dir.path(), archon.clone());
        let mut paths = DaemonPaths::resolve(&archon_core::config::Config::default(), archon);
        paths.data_dir = dir.path().to_owned();
        paths.socket = dir.path().join("archond.sock");
        let error = ops
            .start_release_worker(&paths, Some("1.7.1"), 30, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("exit status: 23") && error.contains("archon update --yes"),
            "{error}"
        );
        let log = std::fs::read_to_string(update_progress::log_path(dir.path())).unwrap();
        assert_eq!(
            log.lines().next(),
            Some("_update-worker --yes --wait 30 --requeue --version v1.7.1")
        );
        assert_eq!(log.lines().nth(1), paths.data_dir.to_str());
        assert_eq!(log.lines().nth(3), paths.socket.to_str());
    }

    #[tokio::test]
    async fn a_chat_pin_is_refused_when_another_worker_owns_the_update() {
        let dir = tempfile::tempdir().unwrap();
        let body = format!("exit {UPDATE_ATTACH}");
        let archon = script(dir.path(), "archon", &body);
        let ops = ops(dir.path(), archon.clone());
        let mut paths = DaemonPaths::resolve(&archon_core::config::Config::default(), archon);
        paths.data_dir = dir.path().to_owned();
        paths.socket = dir.path().join("archond.sock");
        let error = ops
            .start_release_worker(&paths, Some("1.7.1"), 30, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("already running"), "{error}");
        assert!(error.contains("`archon status`"), "{error}");
    }

    #[tokio::test]
    async fn the_restart_helper_is_the_same_binary_detached() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("args");
        let body = format!("echo \"$@\" > {}.part && mv {0}.part {0}", seen.display());
        let ops = ops(dir.path(), script(dir.path(), "archon", &body));
        let plan = RestartPlan {
            restart_aether: false,
        };
        ops.spawn_restart(&plan).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !seen.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let args = std::fs::read_to_string(&seen).expect("the helper ran");
        assert_eq!(args.trim(), "daemon relaunch --keep-aether");
    }
}
