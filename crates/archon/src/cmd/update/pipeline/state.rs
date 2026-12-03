use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use archon_core::ops::DEFAULT_DRAIN_SECS;
use archon_core::update_progress::{self, Handover, Phase, Snapshot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::Requirement;
use crate::cli::UpdateArgs;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct State {
    pub progress: Snapshot,
    pub archon: PathBuf,
    config: PathBuf,
    socket: PathBuf,
    pub dedicated: bool,
    pub requested: Option<String>,
    pub previous: String,
    pub release: Option<String>,
    pub target: Option<String>,
    pub minimum_aether: Option<String>,
    /// The installed release's Aether protocols; absent from older checkpoints.
    #[serde(default)]
    pub requirement: Option<Requirement>,
    pub aether: Option<AetherBuild>,
    pub handover: Option<Handover>,
    /// The last drain's confirmed result. An in-progress or legacy drain is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutdown: Option<Shutdown>,
    /// This handover started dedicated Aether with the installed tools.
    #[serde(default)]
    pub aether_started: bool,
    pub prior_generation: Option<u64>,
    #[serde(default)]
    pub tools_refreshed: bool,
    pub wait: u64,
    pub requeue: bool,
    /// The kept updater that finishes this job after an older release was
    /// installed; absent from older checkpoints and from jobs that need none.
    #[serde(default)]
    pub recovery: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct AetherBuild {
    pub program: PathBuf,
    pub version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Shutdown {
    Released,
    Committed,
}

impl State {
    pub fn load(data: &Path) -> anyhow::Result<Option<Self>> {
        let path = update_progress::path(data);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("opening {}", path.display())),
        };
        let state =
            serde_json::from_reader(file).with_context(|| format!("reading {}", path.display()))?;
        Ok(Some(state))
    }

    /// The pending update, resumed, or a new one from the `installed` release.
    /// A different `--version` replaces a pending update that has not yet
    /// stopped archond; after that it must finish first.
    pub fn open(
        data: &Path,
        archon: PathBuf,
        args: &UpdateArgs,
        dedicated: bool,
        installed: &str,
    ) -> anyhow::Result<Self> {
        assert!(!installed.is_empty(), "the installed release is known");
        assert!(archon.is_absolute(), "the installed program is resolved");
        let config = std::path::absolute(archon_core::paths::config_dir())?;
        let socket = std::path::absolute(archon_client::default_socket())?;
        let switched = match Self::load(data)? {
            Some(mut pending) if pending.progress.phase != Phase::Done => {
                pending.check_owner(&archon, &config, &socket, dedicated)?;
                match pending.switch_from(args)? {
                    None => {
                        pending.resume(args);
                        return Ok(pending);
                    }
                    Some(line) => Some(line),
                }
            }
            _ => None,
        };
        let mut fresh = Self {
            progress: Snapshot::new(),
            archon,
            config,
            socket,
            dedicated,
            requested: args.version.clone(),
            previous: installed.to_owned(),
            release: None,
            target: None,
            minimum_aether: None,
            requirement: None,
            aether: None,
            handover: None,
            shutdown: None,
            aether_started: false,
            prior_generation: None,
            tools_refreshed: false,
            wait: args.wait,
            requeue: args.requeue,
            recovery: None,
        };
        if let Some(line) = switched {
            fresh.note(line);
        }
        Ok(fresh)
    }

    fn check_owner(
        &self,
        archon: &Path,
        config: &Path,
        socket: &Path,
        dedicated: bool,
    ) -> anyhow::Result<()> {
        self.check_installation(archon, config, socket)?;
        anyhow::ensure!(
            self.dedicated == dedicated,
            "[aether] mode changed during the update"
        );
        Ok(())
    }

    /// That this update is for the archon at `archon` with `config` and `socket`.
    pub fn check_installation(
        &self,
        archon: &Path,
        config: &Path,
        socket: &Path,
    ) -> anyhow::Result<()> {
        assert!(
            archon.is_absolute() && config.is_absolute() && socket.is_absolute(),
            "an installation is named by resolved paths"
        );
        anyhow::ensure!(
            self.archon == archon && self.config == config && self.socket == socket,
            "a pending update belongs to {}, config {}, socket {}; resume it there with `archon update --yes`",
            self.archon.display(),
            self.config.display(),
            self.socket.display()
        );
        Ok(())
    }

    /// The release this update leaves installed: its target once chosen (never
    /// an older latest), else the one asked for; `None` while still choosing.
    pub fn installs(&self) -> anyhow::Result<Option<super::super::Version>> {
        let named = self.target.as_deref().or(self.requested.as_deref());
        named.map(str::parse).transpose()
    }

    /// `Some` with the line recording the switch when `args` names a release this
    /// update does not install, allowed only before archond is stopped.
    fn switch_from(&self, args: &UpdateArgs) -> anyhow::Result<Option<String>> {
        let Some(requested) = &args.version else {
            return Ok(None);
        };
        let version: super::super::Version = requested.parse()?;
        let pending = self.installs()?;
        if pending.as_ref() == Some(&version) {
            return Ok(None);
        }
        let shown = pending.map_or_else(|| "the latest release".to_owned(), |v| v.to_string());
        let phase = self.progress.phase;
        anyhow::ensure!(
            matches!(phase, Phase::Release | Phase::UpdateAether)
                || (phase == Phase::StopArchond && self.shutdown == Some(Shutdown::Released)),
            "the pending update to {shown} already reached ‘{}’; finish it with `archon update --yes`, then choose {version}",
            phase.describe()
        );
        Ok(Some(format!(
            "Switched the pending update from {shown} to {version} before archond was stopped."
        )))
    }

    fn resume(&mut self, args: &UpdateArgs) {
        if args.wait != DEFAULT_DRAIN_SECS || args.requeue {
            self.wait = args.wait;
            self.requeue = args.requeue;
        }
        self.progress.error = None;
        self.progress.detail = None;
        self.progress.started_at = update_progress::now_secs();
        let phase = self.progress.phase.describe();
        self.note(format!("Resuming update. {phase}."));
    }

    pub fn save(&self, data: &Path) -> anyhow::Result<()> {
        assert!(
            data.is_absolute(),
            "the update record belongs to a resolved directory"
        );
        assert!(
            !self.progress.lines.is_empty(),
            "every update records its first phase"
        );
        let path = update_progress::path(data);
        let mut temporary = tempfile::NamedTempFile::new_in(data)
            .with_context(|| format!("staging {}", path.display()))?;
        serde_json::to_writer(&mut temporary, self)?;
        temporary.flush()?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(&path)
            .with_context(|| format!("checkpointing {}", path.display()))?;
        Ok(())
    }

    pub fn note(&mut self, text: impl Into<String>) {
        self.progress.lines.push(text.into());
    }

    pub fn advance(&mut self, next: Phase) {
        assert_ne!(self.progress.phase, next, "a completed phase advances");
        assert!(
            self.progress.error.is_none(),
            "only a successful phase advances"
        );
        self.progress.phase = next;
        self.progress.detail = None;
        self.progress.started_at = update_progress::now_secs();
        self.note(format!("{}.", next.describe()));
    }

    pub fn target(&self) -> anyhow::Result<&str> {
        self.target
            .as_deref()
            .context("the Archon release has not been verified")
    }

    pub fn report(&self) -> Value {
        let before_swap = self.progress.phase == Phase::Release;
        let current = if before_swap {
            Some(self.previous.as_str())
        } else {
            self.target.as_deref()
        };
        let restarted = matches!(
            self.progress.phase,
            Phase::Orchestrator | Phase::Remote | Phase::Done
        ) && self.handover.is_some_and(|plan| plan.restart_archond);
        json!({
            "status": self.release_status(),
            "current": current,
            "previous": self.previous,
            "release": self.release,
            "directory": self.archon.parent(),
            "update": self.progress,
            "restart": {
                "restarted": restarted,
                "steps": self.progress.lines,
                "warnings": self.progress.error.iter().collect::<Vec<_>>(),
            }
        })
    }

    fn release_status(&self) -> &'static str {
        if self.progress.error.is_some() || self.progress.phase != Phase::Done {
            return "failed";
        }
        let (Ok(previous), Some(Ok(target))) = (
            self.previous.parse(),
            self.target.as_deref().map(str::parse),
        ) else {
            return "failed";
        };
        match super::super::Step::decide(&previous, &target, true) {
            super::super::Step::UpToDate => "up_to_date",
            super::super::Step::Downgrade => "downgraded",
            _ => "updated",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupted_worker_keeps_the_first_unfinished_phase_and_its_inputs() {
        let data = tempfile::tempdir().unwrap();
        let archon = data.path().join("bin/archon");
        let args = UpdateArgs::everything();
        let mut state = State::open(data.path(), archon.clone(), &args, true, "1.6.7").unwrap();
        state.release = Some("1.6.8".into());
        state.target = state.release.clone();
        state.minimum_aether = Some("1.4.4".into());
        state.aether = Some(AetherBuild {
            program: data.path().join("bin/aether"),
            version: "1.4.4".into(),
        });
        state.aether_started = true;
        state.tools_refreshed = true;
        state.prior_generation = Some(2);
        for phase in [
            Phase::Release,
            Phase::UpdateAether,
            Phase::StopArchond,
            Phase::StartAether,
            Phase::StartArchond,
            Phase::Orchestrator,
            Phase::Remote,
        ] {
            state.progress.phase = phase;
            state.progress.error = Some("the previous worker stopped".into());
            state.save(data.path()).unwrap();
            let resumed = State::open(data.path(), archon.clone(), &args, true, "1.6.7").unwrap();
            assert_eq!(resumed.progress.phase, phase);
            assert_eq!(resumed.progress.id, state.progress.id);
            assert!(resumed.progress.error.is_none());
            assert!(resumed.progress.lines.starts_with(&state.progress.lines));
            assert_eq!(resumed.target().unwrap(), "1.6.8");
            assert_eq!(resumed.aether.unwrap().version, "1.4.4");
            assert!(resumed.aether_started && resumed.tools_refreshed);
            assert_eq!(resumed.prior_generation, Some(2));
        }
        state.progress.phase = Phase::Done;
        state.progress.error = None;
        state.save(data.path()).unwrap();
        let next = State::open(data.path(), archon, &args, true, "1.6.7").unwrap();
        assert_ne!(next.progress.id, state.progress.id);
        assert_eq!(next.progress.phase, Phase::Release);
    }

    #[test]
    fn a_pending_handover_only_resumes_for_the_same_installation_and_release() {
        let data = tempfile::tempdir().unwrap();
        let program = data.path().join("archon");
        let args = UpdateArgs::everything();
        let mut state = State::open(data.path(), program.clone(), &args, true, "1.6.7").unwrap();
        state.release = Some("1.6.8".into());
        state.target = state.release.clone();
        state.progress.phase = Phase::StartAether;
        state.save(data.path()).unwrap();

        let err = State::open(
            data.path(),
            program.with_file_name("other"),
            &args,
            true,
            "1.6.7",
        )
        .unwrap_err();
        assert!(err.to_string().contains("pending update belongs to"));
        let err = State::open(data.path(), program.clone(), &args, false, "1.6.7").unwrap_err();
        assert!(err.to_string().contains("mode changed"));

        let mut pinned = UpdateArgs {
            version: Some("1.6.9".into()),
            ..args
        };
        let err = State::open(data.path(), program.clone(), &pinned, true, "1.6.7").unwrap_err();
        assert!(
            err.to_string()
                .contains("finish it with `archon update --yes`"),
            "{err}"
        );
        assert!(err.to_string().contains("then choose 1.6.9"), "{err}");
        pinned.version = Some("v1.6.8".into());
        let resumed = State::open(data.path(), program, &pinned, true, "1.6.7").unwrap();
        assert_eq!(resumed.progress.id, state.progress.id);
        assert_eq!(resumed.progress.phase, Phase::StartAether);
    }

    #[test]
    fn a_pin_cannot_replace_a_committed_or_unconfirmed_shutdown() {
        let data = tempfile::tempdir().unwrap();
        let program = data.path().join("archon");
        let args = UpdateArgs::everything();
        let mut job = State::open(data.path(), program.clone(), &args, true, "1.6.7").unwrap();
        job.target = Some("1.6.8".into());
        job.progress.phase = Phase::StopArchond;
        let pinned = UpdateArgs {
            version: Some("1.6.9".into()),
            ..args
        };
        for shutdown in [None, Some(Shutdown::Committed)] {
            job.shutdown = shutdown;
            job.save(data.path()).unwrap();
            let error = State::open(data.path(), program.clone(), &pinned, true, "1.6.7")
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("pending update to 1.6.8 already reached"),
                "{error}"
            );
            assert_eq!(
                State::load(data.path()).unwrap().unwrap().progress.id,
                job.progress.id
            );
        }
    }

    #[test]
    fn a_pin_resumes_an_update_only_when_it_installs_the_pinned_release() {
        let data = tempfile::tempdir().unwrap();
        let program = data.path().join("archon");
        let args = UpdateArgs::everything();
        let mut ahead = State::open(data.path(), program.clone(), &args, true, "1.7.0").unwrap();
        // The latest release is 1.6.0; the unpinned update keeps 1.7.0.
        ahead.release = Some("1.6.0".into());
        ahead.target = Some("1.7.0".into());
        ahead.progress.phase = Phase::Remote;
        ahead.save(data.path()).unwrap();
        let pinned = UpdateArgs {
            version: Some("v1.6.0".into()),
            ..UpdateArgs::everything()
        };
        let refused = State::open(data.path(), program.clone(), &pinned, true, "1.7.0")
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("the pending update to 1.7.0 already reached")
                && refused.contains("then choose 1.6.0"),
            "{refused}"
        );
        let kept = UpdateArgs {
            version: Some("v1.7.0".into()),
            ..UpdateArgs::everything()
        };
        let resumed = State::open(data.path(), program.clone(), &kept, true, "1.7.0").unwrap();
        assert_eq!(resumed.progress.id, ahead.progress.id);

        ahead.progress.phase = Phase::UpdateAether;
        ahead.save(data.path()).unwrap();
        let switched = State::open(data.path(), program, &pinned, true, "1.7.0").unwrap();
        assert_ne!(
            switched.progress.id, ahead.progress.id,
            "a new update starts"
        );
        assert_eq!(switched.requested.as_deref(), Some("v1.6.0"));
    }

    #[test]
    fn another_release_replaces_a_pending_update_until_archond_is_stopped() {
        let data = tempfile::tempdir().unwrap();
        let program = data.path().join("archon");
        let args = UpdateArgs::everything();
        for phase in [Phase::Release, Phase::UpdateAether] {
            let mut state =
                State::open(data.path(), program.clone(), &args, true, "1.6.7").unwrap();
            state.release = Some("1.6.8".into());
            state.target = state.release.clone();
            state.progress.phase = phase;
            state.progress.error = Some("the download kept failing".into());
            state.save(data.path()).unwrap();

            let other = UpdateArgs {
                version: Some("v1.6.6".into()),
                ..UpdateArgs::everything()
            };
            let switched =
                State::open(data.path(), program.clone(), &other, true, "1.6.8").unwrap();
            assert_ne!(
                switched.progress.id, state.progress.id,
                "a new update starts"
            );
            assert_eq!(switched.progress.phase, Phase::Release);
            assert_eq!(
                switched.previous, "1.6.8",
                "it starts from what is installed"
            );
            assert_eq!(switched.requested.as_deref(), Some("v1.6.6"));
            assert!(switched.release.is_none() && switched.progress.error.is_none());
            assert!(
                switched
                    .progress
                    .lines
                    .iter()
                    .any(|line| line.contains("Switched the pending update from 1.6.8 to 1.6.6")),
                "{:?}",
                switched.progress.lines
            );
            std::fs::remove_file(update_progress::path(data.path())).unwrap();
        }
    }
}
