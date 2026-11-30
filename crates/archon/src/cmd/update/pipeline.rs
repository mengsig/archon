//! Drive and observe the update across both daemon lifetimes.

mod handover;
mod state;

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read as _, Seek as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use archon_client::Principal;
use archon_core::config::{AetherMode, Config};
use archon_core::update_progress::{self, Phase};
use tokio::process::Child;
use tokio::sync::watch;

use self::state::State;
use super::{Interrupts, Place, Requirement, Source, Step, Version, installed_archon, location};
use crate::cli::UpdateArgs;

const HEARTBEAT: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(250);
const ATTACH: u8 = 75;

pub(super) async fn launch(
    args: &UpdateArgs,
    json: bool,
    interrupts: &mut Interrupts,
) -> anyhow::Result<ExitCode> {
    let archon = installed_archon()?;
    authorize()?;
    let data = std::path::absolute(archon_core::paths::data_dir())?;
    crate::instance::create_private_dir(&data)?;
    let mut diagnostics = tempfile::tempfile_in(&data).context("opening updater diagnostics")?;
    let before = update_progress::read(&data)?.map(|snapshot| (snapshot.id, snapshot.lines.len()));
    let mut child = spawn(args, &archon, &data, &diagnostics)?;
    let mut observer = Observer {
        cursor: before.clone(),
        spoken: Instant::now(),
    };
    let end = tokio::select! {
        biased;
        signal = interrupts.next() => {
            eprintln!("archon: stopped following the update ({}) while it runs independently. Follow with `archon status`.", signal.name());
            return Ok(ExitCode::from(signal.exit_code()));
        }
        end = observer.follow(&data, &mut child) => end?,
    };
    observer.publish(&data, false)?;
    let state = State::load(&data)?;
    let finished = state.as_ref().is_some_and(|state| {
        let position = (state.progress.id.clone(), state.progress.lines.len());
        before.as_ref() != Some(&position)
            && (state.progress.phase == Phase::Done || state.progress.error.is_some())
    });
    if !end && !finished {
        diagnostics.rewind()?;
        let mut detail = String::new();
        diagnostics.take(16_384).read_to_string(&mut detail)?;
        anyhow::bail!(
            "the updater stopped before recording a result. {} Resume with `archon update --yes`.",
            detail.trim()
        );
    }
    let state = state.context("the updater did not write a result")?;
    if json {
        crate::connect::print_json(&state.report())?;
    }
    Ok(if end {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn authorize() -> anyhow::Result<()> {
    anyhow::ensure!(
        matches!(crate::connect::principal(), Principal::Operator),
        "only the operator may update Archon and its daemons"
    );
    crate::cmd::daemon::refuse_mixed_locations("update")
}

fn spawn(args: &UpdateArgs, archon: &Path, data: &Path, log: &File) -> anyhow::Result<Child> {
    assert!(
        archon.is_absolute() && data.is_absolute(),
        "the updater has resolved paths"
    );
    let config = std::path::absolute(archon_core::paths::config_dir())?;
    let socket = std::path::absolute(archon_client::default_socket())?;
    let mut command = archon_core::daemon_env::detached_command(archon)?;
    command
        .args(["_update-worker", "--yes", "--wait", &args.wait.to_string()])
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .env("ARCHON_DATA_DIR", data)
        .env("ARCHON_CONFIG_DIR", config)
        .env("ARCHON_SOCKET", socket);
    if args.requeue {
        command.arg("--requeue");
    }
    if let Some(version) = &args.version {
        let version: Version = version.parse()?;
        command.args(["--version", &version.tag()]);
    }
    tokio::process::Command::from(command)
        .kill_on_drop(false)
        .spawn()
        .context("starting the detached updater")
}

struct Observer {
    cursor: Option<(String, usize)>,
    spoken: Instant,
}

impl Observer {
    async fn follow(&mut self, data: &Path, child: &mut Child) -> anyhow::Result<bool> {
        let mut interval = tokio::time::interval(POLL);
        loop {
            tokio::select! {
                status = child.wait() => {
                    let status = status.context("waiting for the detached updater")?;
                    return match status.code() {
                        Some(code) if code == i32::from(ATTACH) => self.attach(data).await,
                        _ => Ok(status.success()),
                    };
                }
                _ = interval.tick() => self.publish(data, true)?,
            }
        }
    }

    async fn attach(&mut self, data: &Path) -> anyhow::Result<bool> {
        eprintln!("archon: an updater is already running; following its progress.");
        self.cursor = None;
        while update_progress::active(data)? {
            self.publish(data, true)?;
            tokio::time::sleep(POLL).await;
        }
        Ok(update_progress::read(data)?.is_some_and(|snapshot| snapshot.phase == Phase::Done))
    }

    fn publish(&mut self, data: &Path, heartbeat: bool) -> anyhow::Result<()> {
        let Some(snapshot) = update_progress::read(data)? else {
            return Ok(());
        };
        let seen = self
            .cursor
            .as_ref()
            .filter(|(id, _)| *id == snapshot.id)
            .map_or(0, |(_, count)| *count);
        for line in snapshot.lines.iter().skip(seen) {
            eprintln!("archon: {line}");
            self.spoken = Instant::now();
        }
        self.cursor = Some((snapshot.id.clone(), snapshot.lines.len()));
        if heartbeat && self.spoken.elapsed() >= HEARTBEAT {
            eprintln!("archon: {}", snapshot.describe());
            self.spoken = Instant::now();
        }
        Ok(())
    }
}

pub(super) async fn worker(args: UpdateArgs) -> anyhow::Result<ExitCode> {
    anyhow::ensure!(args.yes, "the updater requires a confirmed update");
    authorize()?;
    let session = rustix::process::setsid().context("starting the updater's own session")?;
    assert_eq!(
        session,
        rustix::process::getpid(),
        "the updater leads its session"
    );
    assert_eq!(
        session,
        rustix::process::getpgrp(),
        "the updater leads its process group"
    );

    let data = std::path::absolute(archon_core::paths::data_dir())?;
    let Some(_ownership) = claim(&data)? else {
        return Ok(ExitCode::from(ATTACH));
    };
    let archon = installed_archon()?;
    let dir = archon
        .parent()
        .context("locating the installation directory")?;
    let _installation = location::lock_install(dir)?;
    let config = Config::load_default().context("loading the updater's configuration")?;
    let mut state = State::open(
        &data,
        archon,
        &args,
        config.aether.mode == AetherMode::Dedicated,
    )?;
    state.save(&data)?;
    if let Err(error) = drive(&mut state, &data, &config).await {
        let running = handover::inventory(&state, &config).await;
        state.progress.error = Some(format!("{error:#}. {running}"));
        state.note(state.progress.describe());
        state.save(&data).context("recording the update failure")?;
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

fn claim(data: &Path) -> anyhow::Result<Option<File>> {
    assert!(
        data.is_absolute(),
        "the updater resolves its data directory"
    );
    let path = update_progress::lock_path(data);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error).context("locking the updater"),
    }
}

async fn drive(state: &mut State, data: &Path, config: &Config) -> anyhow::Result<()> {
    let instance = crate::instance::Instance::resolve()?;
    while state.progress.phase != Phase::Done {
        let (details, mut updates) = watch::channel(None);
        let effect = apply(state, data, config, &instance, details);
        tokio::pin!(effect);
        let result = loop {
            tokio::select! {
                result = &mut effect => break result,
                changed = updates.changed(), if updates.has_changed().is_ok() => {
                    if changed.is_ok() {
                        // Read progress here only after the effect releases the mutable state.
                        let detail = updates.borrow_and_update().clone();
                        persist_detail(data, detail)?;
                    }
                }
            }
        };
        result?;
    }
    Ok(())
}

fn persist_detail(data: &Path, detail: Option<String>) -> anyhow::Result<()> {
    let Some(mut state) = State::load(data)? else {
        anyhow::bail!("the running updater lost its checkpoint");
    };
    state.progress.detail = detail;
    state.save(data)
}

async fn apply(
    state: &mut State,
    data: &Path,
    config: &Config,
    instance: &crate::instance::Instance,
    details: watch::Sender<Option<String>>,
) -> anyhow::Result<()> {
    let next = match state.progress.phase {
        Phase::Release => {
            release(state, data).await?;
            Phase::UpdateAether
        }
        Phase::UpdateAether => {
            handover::update_aether(state, instance).await?;
            Phase::StopArchond
        }
        Phase::StopArchond => {
            handover::stop_archond(state, data, config, instance, details).await?;
            Phase::StartAether
        }
        Phase::StartAether => {
            handover::start_aether(state, config, instance, details).await?;
            Phase::StartArchond
        }
        Phase::StartArchond => {
            handover::start_archond(state).await?;
            Phase::Orchestrator
        }
        Phase::Orchestrator => {
            handover::orchestrator(state, data, config).await?;
            Phase::Remote
        }
        Phase::Remote => {
            handover::remote(state, config).await?;
            Phase::Done
        }
        Phase::Done => unreachable!("a completed update requires no more steps"),
    };
    state.advance(next);
    state.save(data)
}

async fn release(state: &mut State, data: &Path) -> anyhow::Result<()> {
    let source = Source::from_env()?;
    let current: Version = state.previous.parse()?;
    let wanted = resolve_release(state, &source).await?;
    let step = Step::decide(&current, &wanted, state.requested.is_some());
    let target = if step == Step::Ahead {
        &current
    } else {
        &wanted
    };
    assert!(
        state.release.is_some(),
        "the selected release can be retried"
    );
    state.target = Some(target.to_string());
    state.save(data)?;
    let installed = super::reported_version(&state.archon).await?;
    if &installed != target {
        anyhow::ensure!(
            installed == current,
            "the installed Archon changed during the update"
        );
        let dir = state
            .archon
            .parent()
            .context("locating the installation directory")?;
        let place = Place::new(dir.to_owned())?;
        let staged = super::stage_release(&source, target, place.staging.path()).await?;
        let requirement = Requirement::of(&staged.join(super::BINARIES[0])).await?;
        state.minimum_aether = requirement.minimum_version;
        state.save(data)?;
        location::replace(&staged, dir, super::BINARIES)?;
    }
    if state.minimum_aether.is_none() {
        state.minimum_aether = Requirement::of(&state.archon).await?.minimum_version;
    }
    let line = match step {
        Step::Upgrade | Step::Downgrade => {
            format!("{} archon {current} to {target}.", step.words().1)
        }
        Step::Ahead | Step::UpToDate => super::standing(step, &current, &wanted).1,
    };
    state.note(line);
    Ok(())
}

async fn resolve_release(state: &mut State, source: &Source) -> anyhow::Result<Version> {
    if let Some(text) = state.release.as_deref().or(state.requested.as_deref()) {
        let wanted: Version = text.parse()?;
        state.release = Some(wanted.to_string());
        return Ok(wanted);
    }
    let wanted = super::latest(source, super::SMALL_FILE_TIMEOUT).await?;
    state.release = Some(wanted.to_string());
    Ok(wanted)
}

fn handover_plan(state: &State) -> anyhow::Result<state::Handover> {
    state.handover.context("archond's handover was not planned")
}

fn checked_program(path: &Path) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        path.is_absolute() && path.is_file(),
        "{} is not an installed program",
        path.display()
    );
    Ok(path.to_owned())
}
