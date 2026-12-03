//! Drive and observe the update across both daemon lifetimes.

mod attach;
mod handover;
mod receipt;
mod recheck;
mod recovery;
mod state;

pub(super) use self::recovery::refuse_as_installation;

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use archon_client::Principal;
use archon_core::config::{AetherMode, Config};
use archon_core::update_progress::{self, Phase, Snapshot};
use tempfile::NamedTempFile;
use tokio::process::Child;
use tokio::sync::watch;

use self::attach::Wanted;
use self::recovery::Installation;
use self::state::State;
use super::{Interrupts, Place, Requirement, Source, Step, Version, location};
use crate::cli::{UpdateArgs, WorkerArgs};

const HEARTBEAT: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(250);
const ATTACH: u8 = 75;
/// How often a command starts its own updater when the one it found ends
/// before it could follow that one's job.
const SPAWNS: usize = 3;

pub(super) async fn launch(
    args: &UpdateArgs,
    json: bool,
    interrupts: &mut Interrupts,
) -> anyhow::Result<ExitCode> {
    let data = std::path::absolute(archon_core::paths::data_dir())?;
    let installation = Installation::resolve(&data, args)?;
    authorize()?;
    crate::instance::create_private_dir(&data)?;
    let wanted = Wanted::new(args, &installation.archon)?;
    for _ in 0..SPAWNS {
        let mut run = Run::start(args, &installation.worker, &data)?;
        let mut observer = Observer {
            cursor: run.before.clone(),
            spoken: Instant::now(),
        };
        let followed = tokio::select! {
            biased;
            signal = interrupts.next() => {
                eprintln!("archon: stopped following the update ({}) while it runs independently. Follow with `archon status`.", signal.name());
                return Ok(ExitCode::from(signal.exit_code()));
            }
            followed = observer.follow(&data, &mut run.child, &wanted) => followed?,
        };
        match followed {
            Followed::Own(success) => {
                return run.result(&data, &wanted, &mut observer, success, json);
            }
            Followed::Attached { job, last } => {
                return attached(&data, &wanted, &job, last, json);
            }
            Followed::Ended => {}
        }
    }
    anyhow::bail!(
        "other updaters kept finishing before this one could start or follow a job; run `archon update --yes` again"
    )
}

/// The report of a job another command started and this one followed.
fn attached(
    data: &Path,
    wanted: &Wanted,
    job: &str,
    last: Option<Box<State>>,
    json: bool,
) -> anyhow::Result<ExitCode> {
    assert!(!job.is_empty(), "a followed job has an id");
    let last = last
        .filter(|last| last.progress.id == job)
        .with_context(|| {
            format!(
                "the updater this command followed (job {job}) stopped before it reported how the job \
                 ended; check `archon status`, and {}",
                attach::resume_guidance(data, job)
            )
        })?;
    if json {
        crate::connect::print_json(&last.report())?;
    }
    match wanted.completed(&last) {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(reason) => {
            eprintln!("archon: {reason}");
            Ok(ExitCode::FAILURE)
        }
    }
}

/// This command's own detached updater, the receipt it reports its job
/// in, and where its output and the shared record stood when it started.
struct Run {
    child: Child,
    receipt: NamedTempFile,
    log: File,
    from: u64,
    before: Option<(String, usize)>,
}

impl Run {
    fn start(args: &UpdateArgs, worker: &Path, data: &Path) -> anyhow::Result<Self> {
        let (log, from) = updater_log(data)?;
        let before =
            update_progress::read(data)?.map(|snapshot| (snapshot.id, snapshot.lines.len()));
        let (receipt, made) = receipt::create(data)?;
        let child = spawn(args, worker, data, &log, receipt.path(), made)?;
        Ok(Self {
            child,
            receipt,
            log,
            from,
            before,
        })
    }

    /// The job the updater this command started reported, or its output when it
    /// reported none; whatever job the shared record names by now.
    fn result(
        self,
        data: &Path,
        wanted: &Wanted,
        observer: &mut Observer,
        success: bool,
        json: bool,
    ) -> anyhow::Result<ExitCode> {
        let Some(job) = receipt::read(&self.receipt)? else {
            observer.publish(data, false)?;
            return Err(self.stopped(data)?);
        };
        observer.show(&job.progress, false);
        anyhow::ensure!(
            !success || job.progress.phase == Phase::Done,
            "the updater exited successfully but reported job {} unfinished; check `archon status`",
            job.progress.id
        );
        if json {
            crate::connect::print_json(&job.report())?;
        }
        if !success {
            return Ok(ExitCode::FAILURE);
        }
        if let Err(reason) = wanted.completed(&job) {
            eprintln!("archon: {reason}");
            return Ok(ExitCode::FAILURE);
        }
        Ok(ExitCode::SUCCESS)
    }

    /// Why the updater ended before it reported a job: its own output.
    fn stopped(mut self, data: &Path) -> anyhow::Result<anyhow::Error> {
        self.log.seek(SeekFrom::Start(self.from))?;
        let mut detail = String::new();
        self.log.take(16_384).read_to_string(&mut detail)?;
        let state = State::load(data)?;
        let resume = state.as_ref().map_or("archon update --yes", |state| {
            state.progress.resume_command()
        });
        Ok(anyhow::anyhow!(
            "the updater stopped before recording a result. {} Its full output is in {}. Resume with `{resume}`.",
            detail.trim(),
            update_progress::log_path(data).display()
        ))
    }
}

/// The updater's own output, kept after this terminal closes, and where this run's begins.
fn updater_log(data: &Path) -> anyhow::Result<(File, u64)> {
    assert!(
        data.is_absolute(),
        "the updater resolves its data directory"
    );
    let path = update_progress::log_path(data);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let from = log.metadata()?.len();
    Ok((log, from))
}

fn authorize() -> anyhow::Result<()> {
    anyhow::ensure!(
        matches!(crate::connect::principal(), Principal::Operator),
        "only the operator may update Archon and its daemons"
    );
    crate::cmd::daemon::refuse_mixed_locations("update")
}

fn spawn(
    args: &UpdateArgs,
    worker: &Path,
    data: &Path,
    log: &File,
    receipt: &Path,
    made: receipt::FileId,
) -> anyhow::Result<Child> {
    assert!(
        worker.is_absolute() && data.is_absolute(),
        "the updater has resolved paths"
    );
    assert!(
        receipt.starts_with(data),
        "the receipt is private to the update's data"
    );
    let config = std::path::absolute(archon_core::paths::config_dir())?;
    let socket = std::path::absolute(archon_client::default_socket())?;
    let mut command = archon_core::daemon_env::detached_command(worker)?;
    command
        .args(["_update-worker", "--yes", "--wait", &args.wait.to_string()])
        .arg("--receipt")
        .arg(receipt)
        .args(["--receipt-dev", &made.dev.to_string()])
        .args(["--receipt-ino", &made.ino.to_string()])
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

/// How following an update ended.
enum Followed {
    /// This command's own updater exited, successfully or not.
    Own(bool),
    /// Another command's updater, running this command's job `job`, ended;
    /// `last` is that job as it ended.
    Attached {
        job: String,
        last: Option<Box<State>>,
    },
    /// The running updater ended before this command could follow its job.
    Ended,
}

impl Observer {
    async fn follow(
        &mut self,
        data: &Path,
        child: &mut Child,
        wanted: &Wanted,
    ) -> anyhow::Result<Followed> {
        let mut interval = tokio::time::interval(POLL);
        loop {
            tokio::select! {
                // Its exit first: the shared record may already be a later job's.
                biased;
                status = child.wait() => {
                    let status = status.context("waiting for the detached updater")?;
                    return match status.code() {
                        Some(code) if code == i32::from(ATTACH) => self.attach(data, wanted).await,
                        _ => Ok(Followed::Own(status.success())),
                    };
                }
                _ = interval.tick() => self.publish(data, true)?,
            }
        }
    }

    /// Follow the running updater's job to its end, once it is the one
    /// this command asked for.
    async fn attach(&mut self, data: &Path, wanted: &Wanted) -> anyhow::Result<Followed> {
        let Some((mut published, job)) = attach::running_job(data).await? else {
            return Ok(Followed::Ended);
        };
        wanted.check_installation(&job)?;
        if let Some(job) = attach::decided(data, &published, job, wanted).await? {
            wanted.check(&job)?;
        }
        let id = published.id().to_owned();
        eprintln!("archon: an updater is already running job {id}; following its progress.");
        self.cursor = None;
        while attach::running(&published)? {
            self.publish_of(data, &id)?;
            tokio::time::sleep(POLL).await;
        }
        let last = attach::outcome(&mut published)?;
        if let Some(last) = &last {
            self.show(&last.progress, false);
        }
        Ok(Followed::Attached {
            job: id,
            last: last.map(Box::new),
        })
    }

    fn publish(&mut self, data: &Path, heartbeat: bool) -> anyhow::Result<()> {
        if let Some(snapshot) = update_progress::read(data)? {
            self.show(&snapshot, heartbeat);
        }
        Ok(())
    }

    /// Like [`Self::publish`], but only while the shared record is `job`'s.
    fn publish_of(&mut self, data: &Path, job: &str) -> anyhow::Result<()> {
        assert!(!job.is_empty(), "a followed job has an id");
        let snapshot = update_progress::read(data)?.filter(|snapshot| snapshot.id == job);
        if let Some(snapshot) = snapshot {
            self.show(&snapshot, true);
        }
        Ok(())
    }

    /// The lines of `snapshot` not yet shown, and while it runs, a
    /// heartbeat when nothing was said for a while.
    fn show(&mut self, snapshot: &Snapshot, heartbeat: bool) {
        assert!(!snapshot.id.is_empty(), "a shown job has an id");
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
    }
}

pub(super) async fn worker(args: WorkerArgs) -> anyhow::Result<ExitCode> {
    let WorkerArgs {
        update: args,
        receipt,
        receipt_dev,
        receipt_ino,
    } = args;
    let made = receipt::FileId {
        dev: receipt_dev,
        ino: receipt_ino,
    };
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
    let installation = Installation::resolve(&data, &args)?;
    let dir = installation
        .archon
        .parent()
        .context("locating the installation directory")?;
    let _installation = location::lock_install(dir)?;
    let config = Config::load_default().context("loading the updater's configuration")?;
    let mut state = open_job(&data, &installation, &args, &config)?;
    // Released before the claim: a published job always has its updater.
    let mut published =
        update_progress::publish_job(&data, &state.progress.id).with_context(|| {
            let path = update_progress::job_path(&data);
            format!("publishing the job in {}", path.display())
        })?;
    let outcome = drive(&mut state, &data, &config).await;
    let code = if outcome.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    };
    if let Err(error) = outcome {
        let running = handover::inventory(&state, &config).await;
        state.progress.error = Some(format!("{error:#}. {running}"));
        state.note(state.progress.describe());
    }
    report_end(&state, &data, &receipt, made, &mut published)?;
    Ok(code)
}

/// Record the ended `job`, then report it to the command that started this
/// updater and to those following it; each is tried whatever else failed.
fn report_end(
    job: &State,
    data: &Path,
    receipt: &Path,
    made: receipt::FileId,
    published: &mut update_progress::Publication,
) -> anyhow::Result<()> {
    let failed = job.progress.error.is_some();
    assert!(
        failed || job.progress.phase == Phase::Done,
        "only an ended job is reported"
    );
    let mut errors = Vec::new();
    if failed {
        errors.extend(job.save(data).context("recording the update failure").err());
    }
    errors.extend(receipt::write(data, receipt, made, job).err());
    let finished = serde_json::to_vec(job)
        .context("serializing the job's end")
        .and_then(|outcome| published.finish(&outcome).map_err(anyhow::Error::from))
        .context("reporting the job's end to its followers");
    errors.extend(finished.err());
    if errors.is_empty() {
        return Ok(());
    }
    let reasons: Vec<String> = errors.iter().map(|error| format!("{error:#}")).collect();
    anyhow::bail!(
        "{}. The update itself: {}",
        reasons.join("; "),
        job.progress.describe()
    )
}

/// The job this worker drives, recorded as held by it. A job that keeps no
/// updater leaves none behind from an earlier one.
fn open_job(
    data: &Path,
    installation: &Installation,
    args: &UpdateArgs,
    config: &Config,
) -> anyhow::Result<State> {
    // Unless kept to finish a pending job, this worker is the installed file the launcher started.
    let installed = Version::current().to_string();
    let mut state = State::open(
        data,
        installation.archon.clone(),
        args,
        config.aether.mode == AetherMode::Dedicated,
        &installed,
    )?;
    assert_eq!(
        state.archon, installation.archon,
        "the job is the installation's"
    );
    assert!(
        !installation.is_kept() || state.recovery.as_ref() == Some(&installation.worker),
        "a kept updater resumes only the job that keeps it"
    );
    if state.recovery.is_none() {
        recovery::retire(&mut state, data);
    }
    state.save(data)?;
    Ok(state)
}

fn claim(data: &Path) -> anyhow::Result<Option<File>> {
    update_progress::claim(data).with_context(|| {
        let path = update_progress::lock_path(data);
        format!("locking the updater at {}", path.display())
    })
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
    match state.progress.phase {
        Phase::Release | Phase::Done => {}
        // Steps that run the installed archon, or record the job as done on it.
        Phase::UpdateAether | Phase::Orchestrator | Phase::Remote => {
            recheck::archon(state).await?;
        }
        Phase::StopArchond | Phase::StartAether | Phase::StartArchond => {
            recheck::installed(state).await?;
        }
    }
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
            handover::orchestrator(state, data, config, details).await?;
            Phase::Remote
        }
        Phase::Remote => {
            handover::remote(state, config).await?;
            Phase::Done
        }
        Phase::Done => unreachable!("a completed update requires no more steps"),
    };
    state.advance(next);
    state.save(data)?;
    if next == Phase::Done {
        // Only once done is recorded: until then a resume may need the kept updater.
        recovery::retire(state, data);
        state.save(data)?;
    }
    Ok(())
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
        swap_in(state, data, &source, &installed, target).await?;
    }
    if state.requirement.is_none() {
        let requirement = Requirement::of(&state.archon).await?;
        state.minimum_aether = requirement.minimum_version.clone();
        state.requirement = Some(requirement);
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

/// Stage `target` and put it in place of `installed`, first keeping this
/// updater when `target` is older than it.
async fn swap_in(
    state: &mut State,
    data: &Path,
    source: &Source,
    installed: &Version,
    target: &Version,
) -> anyhow::Result<()> {
    assert_ne!(installed, target, "only another release is swapped in");
    let dir = state
        .archon
        .parent()
        .context("locating the installation directory")?
        .to_owned();
    let place = Place::new(dir.clone())?;
    let staged = super::stage_release(source, target, place.staging.path()).await?;
    assert!(
        staged.starts_with(place.staging.path()),
        "the release is staged beside the installation"
    );
    let requirement = Requirement::of(&staged.join(super::BINARIES[0])).await?;
    state.minimum_aether = requirement.minimum_version.clone();
    state.requirement = Some(requirement);
    if target < &Version::current() {
        recovery::keep(state, data, installed, target).await?;
    }
    state.save(data)?;
    location::replace(&staged, &dir, super::BINARIES)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_left_unrecorded_keeps_its_cause_and_still_reaches_both_reports() {
        let data = tempfile::tempdir().unwrap();
        let archon = data.path().join("bin/archon");
        let args = UpdateArgs::everything();
        let mut job = State::open(data.path(), archon, &args, true, "1.6.7").unwrap();
        job.save(data.path()).unwrap();
        let (receipt, made) = receipt::create(data.path()).unwrap();
        let mut published = update_progress::publish_job(data.path(), &job.progress.id).unwrap();
        let mut follower = update_progress::published_job(data.path())
            .unwrap()
            .unwrap();
        job.progress.error = Some("the download failed".into());
        let record = update_progress::path(data.path());
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir_all(record.join("occupied")).unwrap();

        let failed = report_end(&job, data.path(), receipt.path(), made, &mut published);
        let failed = format!("{:#}", failed.unwrap_err());
        assert!(
            failed.contains("recording the update failure")
                && failed.contains("the download failed"),
            "{failed}"
        );
        let told = receipt::read(&receipt)
            .unwrap()
            .expect("the command was told");
        assert_eq!(told.progress, job.progress);
        drop(published);
        let said = follower
            .outcome()
            .unwrap()
            .expect("its followers were told");
        assert!(said.contains("the download failed"), "{said}");
    }

    #[test]
    fn a_job_that_cannot_be_serialized_still_reports_every_cause() {
        use std::os::unix::ffi::OsStringExt as _;
        let data = tempfile::tempdir().unwrap();
        let unwritable = PathBuf::from(std::ffi::OsString::from_vec(b"/\xff/archon".to_vec()));
        let args = UpdateArgs::everything();
        let mut job = State::open(data.path(), unwritable, &args, true, "1.6.7").unwrap();
        let (receipt, made) = receipt::create(data.path()).unwrap();
        let mut published = update_progress::publish_job(data.path(), &job.progress.id).unwrap();
        job.progress.error = Some("the download failed".into());

        let failed = report_end(&job, data.path(), receipt.path(), made, &mut published);
        let failed = format!("{:#}", failed.unwrap_err());
        for cause in [
            "recording the update failure",
            "reporting the job's end to its followers",
            "The update itself",
            "the download failed",
        ] {
            assert!(failed.contains(cause), "{cause}: {failed}");
        }
    }
}
