use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use archon_core::ops::DEFAULT_DRAIN_SECS;
use archon_core::update_progress::{self, Phase, Snapshot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
    pub aether: Option<AetherBuild>,
    pub handover: Option<Handover>,
    pub prior_generation: Option<u64>,
    pub wait: u64,
    pub requeue: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct AetherBuild {
    pub program: PathBuf,
    pub version: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(super) struct Handover {
    pub archond: bool,
    pub restart_archond: bool,
    pub aetherd: bool,
    pub restart_aetherd: bool,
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

    pub fn open(
        data: &Path,
        archon: PathBuf,
        args: &UpdateArgs,
        dedicated: bool,
    ) -> anyhow::Result<Self> {
        let config = std::path::absolute(archon_core::paths::config_dir())?;
        let socket = std::path::absolute(archon_client::default_socket())?;
        match Self::load(data)? {
            Some(mut pending) if pending.progress.phase != Phase::Done => {
                pending.resume(&archon, &config, &socket, args, dedicated)?;
                Ok(pending)
            }
            _ => Ok(Self {
                progress: Snapshot::new(),
                archon,
                config,
                socket,
                dedicated,
                requested: args.version.clone(),
                previous: super::super::Version::current().to_string(),
                release: None,
                target: None,
                minimum_aether: None,
                aether: None,
                handover: None,
                prior_generation: None,
                wait: args.wait,
                requeue: args.requeue,
            }),
        }
    }

    fn resume(
        &mut self,
        archon: &Path,
        config: &Path,
        socket: &Path,
        args: &UpdateArgs,
        dedicated: bool,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.archon == archon && self.config == config && self.socket == socket,
            "a pending update belongs to {}, config {}, socket {}; resume it there with `archon update --yes`",
            self.archon.display(),
            self.config.display(),
            self.socket.display()
        );
        anyhow::ensure!(
            self.dedicated == dedicated,
            "[aether] mode changed during the update"
        );
        if let Some(requested) = &args.version {
            let version: super::super::Version = requested.parse()?;
            let matches = self
                .release
                .as_deref()
                .or(self.requested.as_deref())
                .and_then(|saved| saved.parse().ok())
                .is_some_and(|saved| version == saved);
            anyhow::ensure!(
                matches,
                "a different release is already pending; resume with `archon update --yes`"
            );
        }
        if args.wait != DEFAULT_DRAIN_SECS || args.requeue {
            self.wait = args.wait;
            self.requeue = args.requeue;
        }
        self.progress.error = None;
        self.progress.detail = None;
        self.progress.started_at = update_progress::now_secs();
        let phase = self.progress.phase.describe();
        self.note(format!("Resuming update. {phase}."));
        Ok(())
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
        if self.progress.phase != Phase::Done {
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
