//! Install a verified Archon release, optionally handing it over to a detached updater.

pub(crate) mod aether;
mod interrupt;
mod launch;
mod location;
mod pipeline;
mod release;
mod tools;
pub(crate) mod version;

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use anyhow::Context as _;

use self::aether::Requirement;
use self::interrupt::{Interrupt, Interrupts};
use self::release::{BINARIES, Source};
use self::version::Version;
use super::{emit, to_json};
use crate::cli::{UpdateArgs, WorkerArgs};
use crate::connect::{archon_bin, connect_existing};
use archon_core::config::Config;

/// `archon update --check` exits with this when a newer release exists.
const UPDATE_AVAILABLE: u8 = 10;
const SMALL_FILE_TIMEOUT: Duration = Duration::from_secs(30);
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(600);
/// How often the question looks for the operator's answer.
/// A VERSION or .sha256 asset is one short line.
const SMALL_FILE_MAX_BYTES: u64 = 1024;

/// What a release means for the archon that is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    UpToDate,
    /// This archon is newer than the latest release.
    Ahead,
    Upgrade,
    /// Only a release asked for by version replaces a newer archon.
    Downgrade,
}

impl Step {
    fn decide(current: &Version, wanted: &Version, pinned: bool) -> Self {
        match (wanted.cmp(current), pinned) {
            (Ordering::Equal, _) => Self::UpToDate,
            (Ordering::Greater, _) => Self::Upgrade,
            (Ordering::Less, true) => Self::Downgrade,
            (Ordering::Less, false) => Self::Ahead,
        }
    }

    /// What an install of this step is called while it runs and once done.
    fn words(self) -> (&'static str, &'static str) {
        match self {
            Self::Downgrade => ("Downgrading", "Downgraded"),
            _ => ("Updating", "Updated"),
        }
    }
}

/// Before `archon`, `archon chat` or `archon tui` opens: check for newer
/// releases and offer the one-step update. After an accepted update this
/// process is replaced by the installed archon with the same arguments; an
/// update a signal ended returns the code to exit with instead.
pub async fn before_launch() -> anyhow::Result<Option<ExitCode>> {
    use std::os::unix::process::CommandExt as _;
    // Resolved first: once the update replaces it, the running file has no path.
    let bin = archon_bin()?;
    // A broken config is reported by the command that follows.
    let Ok(config) = Config::load_default() else {
        return Ok(None);
    };
    match launch::offer(&config.update).await {
        launch::Launch::Go => return Ok(None),
        launch::Launch::Exit(code) => return Ok(Some(code)),
        launch::Launch::Again => {}
    }
    let error = std::process::Command::new(bin)
        .args(std::env::args_os().skip(1))
        .env(launch::NO_CHECK_ENV, "1")
        .exec();
    Err(error).context("starting the updated archon")
}

pub async fn run(args: UpdateArgs, json: bool) -> anyhow::Result<ExitCode> {
    if args.requirements {
        let own = Requirement::own();
        emit(json, || to_json(&own), &own.render())?;
        return Ok(ExitCode::SUCCESS);
    }
    let mut interrupts = Interrupts::listen()?;
    if !args.check && !args.no_restart {
        let confirmation = tokio::select! {
            biased;
            signal = interrupts.next() => return interrupted(signal, None),
            choice = confirmation(&args, json) => choice?,
        };
        match confirmation {
            Confirmation::Full => return pipeline::launch(&args, json, &mut interrupts).await,
            Confirmation::InstallOnly => {}
            Confirmation::Declined => return Ok(ExitCode::SUCCESS),
        }
    }
    install_only(&args, json, &mut interrupts).await
}

pub async fn worker(args: WorkerArgs) -> anyhow::Result<ExitCode> {
    pipeline::worker(args).await
}

async fn install_only(
    args: &UpdateArgs,
    json: bool,
    interrupts: &mut Interrupts,
) -> anyhow::Result<ExitCode> {
    let place = if args.check {
        None
    } else {
        Some(Place::of_this_archon()?)
    };
    let _lock = place
        .as_ref()
        .map(|place| location::lock_install(&place.dir))
        .transpose()?;
    let prepared = tokio::select! {
        biased;
        interrupt = interrupts.next() => return interrupted(interrupt, place),
        prepared = prepare(args, place.as_ref(), json) => prepared?,
    };
    match (prepared, place) {
        (Prepared::Reported(code), _) => Ok(code),
        (Prepared::Staged(staged), Some(place)) => commit(&staged, &place, json),
        (Prepared::Staged(_), None) => unreachable!("--check stages nothing"),
    }
}

enum Confirmation {
    Full,
    InstallOnly,
    Declined,
}

async fn confirmation(args: &UpdateArgs, json: bool) -> anyhow::Result<Confirmation> {
    use std::io::{IsTerminal as _, Write as _};
    if args.yes || Config::load_default()?.update.auto_update {
        return Ok(Confirmation::Full);
    }
    if json || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(Confirmation::InstallOnly);
    }
    print!("Update Archon and Aether and hand over the running daemons? [Y/n] ");
    std::io::stdout()
        .flush()
        .context("writing the update question")?;
    let answer = read_answer(std::io::stdin()).await?;
    Ok(if is_yes(&answer) {
        Confirmation::Full
    } else {
        Confirmation::Declined
    })
}

fn is_yes(answer: &str) -> bool {
    matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "" | "y" | "yes"
    )
}

/// One line from `input`, read on a thread of its own: whatever the
/// terminal's mode, a read the runtime waited on would hold up a signal.
async fn read_answer(input: impl std::io::Read + Send + 'static) -> anyhow::Result<String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("update-answer".into())
        .spawn(move || {
            use std::io::BufRead as _;
            let mut answer = String::new();
            let read = std::io::BufReader::new(input)
                .read_line(&mut answer)
                .and_then(|read| {
                    if read == 0 {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "no update answer",
                        ))
                    } else {
                        Ok(answer)
                    }
                });
            // No one waits once a signal ended the update; the process exits.
            let _update_ended = sender.send(read);
        })
        .context("starting to read the answer")?;
    let read = receiver
        .await
        .context("the answer's reader ended without an answer")?;
    let answer = read.context("reading the answer")?;
    assert!(answer.len() <= 1 << 20, "a terminal line is short");
    Ok(answer)
}

/// How the part of an update that a signal may still stop has ended.
#[derive(Debug)]
enum Prepared {
    /// Nothing is installed, and the release's standing was reported.
    Reported(ExitCode),
    Staged(Staged),
}

/// A verified release in the staging directory with everything its report
/// needs, so that only the swap is left.
#[derive(Debug)]
struct Staged {
    binaries: PathBuf,
    step: Step,
    current: Version,
    wanted: Version,
    aether: (Option<bool>, String),
    archond: (Option<bool>, String),
}

/// Remove what the interrupted update staged, say so, and exit as a shell
/// reports the signal.
fn interrupted(interrupt: Interrupt, place: Option<Place>) -> anyhow::Result<ExitCode> {
    let mut line = format!("archon: update interrupted by {}", interrupt.name());
    if let Some(Place { dir, staging }) = place {
        let path = staging.path().to_path_buf();
        staging
            .close()
            .with_context(|| format!("removing {} after {}", path.display(), interrupt.name()))?;
        line.push_str(&format!("; nothing staged is left in {}", dir.display()));
    }
    eprintln!("{line}.");
    Ok(ExitCode::from(interrupt.exit_code()))
}

/// Everything before the swap: `place` is where to stage, `None` to only
/// report. Changes nothing outside the staging directory.
async fn prepare(args: &UpdateArgs, place: Option<&Place>, json: bool) -> anyhow::Result<Prepared> {
    assert_eq!(
        place.is_none(),
        args.check,
        "only --check runs without a place to install in"
    );
    let current = Version::current();
    let source = Source::from_env()?;
    let wanted = match &args.version {
        Some(text) => text.parse()?,
        None => latest(&source, SMALL_FILE_TIMEOUT).await?,
    };
    let step = Step::decide(&current, &wanted, args.version.is_some());
    let installs = matches!(step, Step::Upgrade | Step::Downgrade);
    if let Some(place) = place.filter(|_| installs) {
        let staged = stage(&source, place, step, (current, wanted), json).await?;
        return Ok(Prepared::Staged(staged));
    }
    let (status, text) = standing(step, &current, &wanted);
    let value = serde_json::json!({
        "status": status, "current": current.to_string(), "release": wanted.to_string(),
    });
    emit(json, || Ok(value), &text)?;
    let available = args.check && step == Step::Upgrade;
    let code = if available { UPDATE_AVAILABLE } else { 0 };
    Ok(Prepared::Reported(ExitCode::from(code)))
}

/// The directory this archon is installed in, with a staging directory
/// in it: proof that an update may write there. No older one is left in it.
#[derive(Debug)]
struct Place {
    dir: PathBuf,
    staging: tempfile::TempDir,
}

impl Place {
    fn of_this_archon() -> anyhow::Result<Self> {
        let exe = installed_archon()?;
        let dir = exe
            .parent()
            .expect("the installation binary has a directory")
            .to_owned();
        Self::new(dir)
    }

    fn new(dir: PathBuf) -> anyhow::Result<Self> {
        let staging = location::stage_in(&dir)?;
        location::remove_stale(&dir, staging.path(), SystemTime::now())?;
        Ok(Self { dir, staging })
    }
}

fn installed_archon() -> anyhow::Result<PathBuf> {
    let exe = archon_bin()?;
    pipeline::refuse_as_installation(&exe)?;
    if let Some(refused) = location::refusal(&exe, location::cargo_bin_dir().as_deref()) {
        anyhow::bail!(refused);
    }
    anyhow::ensure!(
        exe.parent().is_some(),
        "the archon executable has no directory"
    );
    Ok(exe)
}

/// The status name and the line for a release that is not being installed.
fn standing(step: Step, current: &Version, wanted: &Version) -> (&'static str, String) {
    match step {
        Step::UpToDate => ("up_to_date", format!("archon {current} is up to date.")),
        Step::Ahead => (
            "ahead",
            format!("archon {current} is newer than the latest release, {wanted}; nothing to do."),
        ),
        Step::Upgrade => (
            "update_available",
            format!("archon {wanted} is available; this is {current}. Run `archon update`."),
        ),
        Step::Downgrade => unreachable!("--check takes no version, so it never downgrades"),
    }
}

/// The latest release's version, as `--check` looks it up: no GitHub login needed.
pub(super) async fn latest_release(limit: Duration) -> anyhow::Result<Version> {
    latest(&Source::from_env()?, limit).await
}

/// The latest release's version, from its `VERSION` asset, within `limit`.
async fn latest(source: &Source, limit: Duration) -> anyhow::Result<Version> {
    let dir = tempfile::tempdir().context("creating a temporary directory")?;
    let path = dir.path().join("VERSION");
    let url = source.latest_version_url();
    tools::download(&url, &path, limit).await?;
    let text = read_small(&path).with_context(|| format!("reading {url}"))?;
    text.trim()
        .parse()
        .with_context(|| format!("{url} does not name a release"))
}

fn read_small(path: &Path) -> anyhow::Result<String> {
    let size = std::fs::metadata(path)?.len();
    anyhow::ensure!(
        size <= SMALL_FILE_MAX_BYTES,
        "{size} bytes where one short line was expected"
    );
    Ok(std::fs::read_to_string(path)?)
}

/// Download, verify and diagnose `wanted`, all before the swap: a signal that
/// ends any of it leaves the installed archon as it was.
async fn stage(
    source: &Source,
    place: &Place,
    step: Step,
    (current, wanted): (Version, Version),
    json: bool,
) -> anyhow::Result<Staged> {
    assert_ne!(current, wanted, "an equal version is never installed");
    assert!(
        matches!(step, Step::Upgrade | Step::Downgrade),
        "{step:?} installs nothing"
    );
    let Place { dir, staging } = place;
    if !json {
        let doing = step.words().0;
        println!("{doing} archon {current} to {wanted} in {}.", dir.display());
    }
    let binaries = stage_release(source, &wanted, staging.path())
        .await
        .with_context(|| format!("archon {current} is unchanged; installing {wanted} failed"))?;
    let needed = Requirement::of(&binaries.join(BINARIES[0])).await;
    let aether = aether_report(&wanted, needed).await;
    let archond = archond_report(&wanted).await;
    Ok(Staged {
        binaries,
        step,
        current,
        wanted,
        aether,
        archond,
    })
}

/// Swap the staged release in and report it. Nothing here waits, so no
/// signal can end an update between its swap and its report.
fn commit(staged: &Staged, place: &Place, json: bool) -> anyhow::Result<ExitCode> {
    let Staged {
        binaries,
        step,
        current,
        wanted,
        aether: (aether_ok, aether_line),
        archond: (running, archond_line),
    } = staged;
    assert!(
        binaries.starts_with(place.staging.path()),
        "{} was not staged for {}",
        binaries.display(),
        place.dir.display()
    );
    assert_ne!(current, wanted, "an equal version is never installed");
    location::replace(binaries, &place.dir, BINARIES)?;

    let done = step.words().1;
    let value = serde_json::json!({
        "status": done.to_lowercase(), "current": wanted.to_string(),
        "previous": current.to_string(), "directory": place.dir,
        "archond_running": running, "aether_compatible": aether_ok,
    });
    let text = format!("{done} archon {current} to {wanted}.\n{archond_line}\n{aether_line}");
    emit(json, || Ok(value), &text)?;
    Ok(ExitCode::SUCCESS)
}

/// Download the archive for this machine into `staging`, verify it against
/// the published SHA-256, and unpack binaries that report `version`.
async fn stage_release(
    source: &Source,
    version: &Version,
    staging: &Path,
) -> anyhow::Result<PathBuf> {
    let name = release::archive_name(release::current_target()?);
    let url = source.asset_url(version, &name);
    let (archive, sum) = (staging.join(&name), staging.join(format!("{name}.sha256")));
    tools::download(&url, &archive, ARCHIVE_TIMEOUT).await?;
    tools::download(&format!("{url}.sha256"), &sum, SMALL_FILE_TIMEOUT).await?;
    let published = read_small(&sum)
        .and_then(|text| tools::parse_checksum(&text))
        .with_context(|| format!("reading {url}.sha256"))?;
    let downloaded = tools::sha256(&archive).await?;
    anyhow::ensure!(
        published == downloaded,
        "checksum mismatch for {url}: published {published}, downloaded {downloaded}"
    );
    let unpacked = staging.join("unpacked");
    std::fs::create_dir(&unpacked).with_context(|| format!("creating {}", unpacked.display()))?;
    tools::unpack(&archive, &unpacked, BINARIES).await?;
    let reported = reported_version(&unpacked.join(BINARIES[0])).await?;
    anyhow::ensure!(
        &reported == version,
        "the archon in {url} reports version {reported}, not {version}"
    );
    Ok(unpacked)
}

/// The version `archon --version` prints: proof the binary runs here.
async fn reported_version(archon: &Path) -> anyhow::Result<Version> {
    let output = tools::run(
        archon,
        &[std::ffi::OsStr::new("--version")],
        SMALL_FILE_TIMEOUT,
    )
    .await
    .context("the downloaded archon does not run on this machine")?;
    let line = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    line.strip_prefix("archon ")
        .with_context(|| format!("the downloaded archon printed `{line}` as its version"))?
        .parse()
}

/// Whether the installed Aether serves what the new archon speaks, and the
/// line that says so. Never fails: what cannot be checked stops no update.
async fn aether_report(
    new: &Version,
    needed: anyhow::Result<Requirement>,
) -> (Option<bool>, String) {
    let unknown = |why: anyhow::Error| {
        let line = format!("Aether: could not be checked ({why:#}); run `archon doctor`.");
        (None, line)
    };
    let needed = match needed {
        Ok(needed) => needed,
        Err(error) => return unknown(error),
    };
    match aether::installed().await {
        Ok(served) => {
            let (ok, line) = aether::verdict(&format!("archon {new}"), needed, served.as_ref());
            (Some(ok), line)
        }
        Err(error) => unknown(error),
    }
}

/// Tell a binary-only install how to bring its running archond up to date.
async fn archond_report(new: &Version) -> (Option<bool>, String) {
    const RESTART: &str = "run `archon daemon restart --keep-aether`, which keeps running stage \
                           agents and gives the orchestrator the new tools";
    match connect_existing().await {
        Ok(Some(client)) => {
            let welcome = client.welcome();
            let line = format!(
                "archond (pid {}) still runs {}, and the update itself interrupts no running \
                     item; to switch it to {new}, {RESTART}.",
                welcome.pid, welcome.daemon_version
            );
            (Some(true), line)
        }
        Ok(None) => {
            let line = format!(
                "archond is not running; `archon daemon start`, or the next command that \
                 needs it, starts {new}."
            );
            (Some(false), line)
        }
        Err(error) => {
            let line = format!(
                "archond could not be asked whether it runs ({error:#}); if it does, {RESTART}."
            );
            (None, line)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(text: &str) -> Version {
        text.parse().unwrap()
    }

    /// The operator's end of a terminal, and the end the update reads.
    fn terminal_pair() -> (
        std::os::unix::net::UnixStream,
        std::os::unix::net::UnixStream,
    ) {
        std::os::unix::net::UnixStream::pair().unwrap()
    }

    #[tokio::test]
    async fn a_pending_answer_leaves_the_runtime_free_for_a_signal() {
        use std::io::Write as _;
        let (mut operator, terminal) = terminal_pair();
        operator.write_all(b"n").unwrap();
        // Answers in the end, so a read that blocked the runtime fails, not hangs.
        let answering = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            operator.write_all(b"o\n").unwrap();
        });
        let reading = read_answer(terminal);
        tokio::pin!(reading);
        let early = tokio::time::timeout(Duration::from_millis(300), &mut reading).await;
        assert!(early.is_err(), "the runtime waited on the read: {early:?}");
        let answer = tokio::time::timeout(Duration::from_secs(30), reading).await;
        assert_eq!(answer.expect("answered").unwrap(), "no\n");
        answering.join().unwrap();
    }

    #[tokio::test]
    async fn half_an_answer_then_the_end_of_input_is_the_answer() {
        use std::io::Write as _;
        let (mut operator, terminal) = terminal_pair();
        operator.write_all(b"n").unwrap();
        drop(operator);
        let answer = tokio::time::timeout(Duration::from_secs(30), read_answer(terminal)).await;
        let answer = answer.expect("input ended").unwrap();
        assert_eq!(answer, "n");
        assert!(!is_yes(&answer));
    }

    #[test]
    fn only_a_pinned_older_release_is_a_downgrade() {
        let current = version("1.2.0");
        let decide = |wanted: &str, pinned| Step::decide(&current, &version(wanted), pinned);
        assert_eq!(decide("1.2.0", false), Step::UpToDate);
        assert_eq!(decide("v1.2.0", true), Step::UpToDate);
        assert_eq!(decide("1.10.0", false), Step::Upgrade);
        assert_eq!(decide("1.2.1", true), Step::Upgrade);
        assert_eq!(decide("1.1.9", false), Step::Ahead);
        assert_eq!(decide("1.1.9", true), Step::Downgrade);
        assert_eq!(decide("1.2.0-rc.1", false), Step::Ahead);
    }

    #[test]
    fn each_standing_names_both_versions_or_that_nothing_changes() {
        let (current, wanted) = (version("1.0.0"), version("1.1.0"));
        let (status, text) = standing(Step::Upgrade, &current, &wanted);
        assert_eq!(status, "update_available");
        assert!(
            text.contains("archon 1.1.0 is available; this is 1.0.0"),
            "{text}"
        );
        assert!(text.contains("`archon update`"), "{text}");
        let (status, text) = standing(Step::UpToDate, &current, &current);
        assert_eq!(
            (status, text.as_str()),
            ("up_to_date", "archon 1.0.0 is up to date.")
        );
        let (status, text) = standing(Step::Ahead, &wanted, &current);
        assert_eq!(status, "ahead");
        assert!(
            text.contains("archon 1.1.0 is newer than the latest release, 1.0.0"),
            "{text}"
        );
    }

    #[test]
    fn a_small_file_is_read_and_a_large_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("VERSION");
        std::fs::write(&path, "v1.2.3\n").unwrap();
        assert_eq!(read_small(&path).unwrap(), "v1.2.3\n");
        std::fs::write(&path, "x".repeat(2000)).unwrap();
        let error = read_small(&path).unwrap_err().to_string();
        assert!(error.contains("2000 bytes"), "{error}");
        assert!(read_small(&dir.path().join("missing")).is_err());
    }
}
