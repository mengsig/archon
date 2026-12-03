//! Follow an updater that another command started, only while its job is
//! the one this command asked for: the same installation and release.

use std::path::{Path, PathBuf};
use std::time::Duration;

use archon_core::update_progress::{self, Phase};
use tokio::time::Instant;

use super::super::Version;
use super::state::State;
use crate::cli::UpdateArgs;

/// How long a running updater may take to record the job it claimed.
const BIND_WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);

/// What this command asked for: the installation it updates, and the
/// release it pinned, if any.
pub(super) struct Wanted {
    archon: PathBuf,
    config: PathBuf,
    socket: PathBuf,
    release: Option<Version>,
}

impl Wanted {
    pub fn new(args: &UpdateArgs, archon: &Path) -> anyhow::Result<Self> {
        assert!(archon.is_absolute(), "the installation is resolved");
        let release = args.version.as_deref().map(str::parse).transpose()?;
        Ok(Self {
            archon: archon.to_owned(),
            config: std::path::absolute(archon_core::paths::config_dir())?,
            socket: std::path::absolute(archon_client::default_socket())?,
            release,
        })
    }

    /// Why the running `job` is not this command's to follow.
    pub fn check(&self, job: &State) -> anyhow::Result<()> {
        job.check_installation(&self.archon, &self.config, &self.socket)?;
        let Some(wanted) = &self.release else {
            return Ok(());
        };
        let running = job.installs()?;
        let shown = running.as_ref().map_or_else(
            || "the latest release".to_owned(),
            |release| release.to_string(),
        );
        anyhow::ensure!(
            running.as_ref() == Some(wanted),
            "another update, to {shown}, is running (job {}); it does not install {wanted}. \
             Follow it with `archon status`, then run `archon update --yes --version {}`",
            job.progress.id,
            wanted.tag()
        );
        Ok(())
    }

    /// Whether `last`, the followed job's record once its updater ended,
    /// completed this command: done, on the release asked for.
    pub fn completed(&self, last: &State) -> Result<(), String> {
        assert!(!last.progress.id.is_empty(), "a followed job has an id");
        if last.progress.phase != Phase::Done {
            return Err(last.progress.describe());
        }
        let Some(wanted) = &self.release else {
            return Ok(());
        };
        let installed = last.target.as_deref().map(str::parse::<Version>);
        if let Some(Ok(installed)) = installed
            && &installed == wanted
        {
            return Ok(());
        }
        Err(format!(
            "the update this command followed finished on {}, not on {wanted}; run `archon update --yes --version {}`",
            last.target.as_deref().unwrap_or("an unknown release"),
            wanted.tag()
        ))
    }
}

/// The job the running updater holds, once its worker has recorded it;
/// `None` when the updater ended before it did.
pub(super) async fn running_job(data: &Path) -> anyhow::Result<Option<State>> {
    assert!(data.is_absolute(), "the data directory is resolved");
    let deadline = Instant::now() + BIND_WAIT;
    while update_progress::active(data)? {
        if let Some(job) = State::load(data)?.filter(in_flight) {
            return Ok(Some(job));
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "the running updater did not record its job within {}s; check `archon status`",
            BIND_WAIT.as_secs()
        );
        tokio::time::sleep(POLL).await;
    }
    Ok(None)
}

/// A record the running updater may hold: unfinished, with no failure, and
/// naming a worker that still runs. A live pid alone proves nothing (it may
/// be a reused one, or an unreaped earlier worker), so a finished record is
/// never the claimer's: its job is done, and its holder would have reopened it.
fn in_flight(job: &State) -> bool {
    if job.progress.phase == Phase::Done || job.progress.error.is_some() {
        return false;
    }
    let pid = job.worker.and_then(|pid| i32::try_from(pid).ok());
    pid.and_then(rustix::process::Pid::from_raw)
        .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(data: &Path, requested: Option<&str>) -> (State, Wanted) {
        let archon = data.join("bin/archon");
        let args = UpdateArgs {
            version: requested.map(str::to_owned),
            ..UpdateArgs::everything()
        };
        let state = State::open(data, archon.clone(), &args, true, "1.6.7").unwrap();
        let wanted = Wanted {
            archon,
            config: std::path::absolute(archon_core::paths::config_dir()).unwrap(),
            socket: std::path::absolute(archon_client::default_socket()).unwrap(),
            release: None,
        };
        (state, wanted)
    }

    #[test]
    fn a_pinned_command_follows_only_a_job_for_its_installation_and_release() {
        let data = tempfile::tempdir().unwrap();
        let (mut running, mut wanted) = job(data.path(), Some("v1.6.8"));
        wanted.check(&running).unwrap();
        wanted.release = Some("1.6.8".parse().unwrap());
        wanted.check(&running).unwrap();
        wanted.release = Some("1.6.9".parse().unwrap());
        let refused = wanted.check(&running).unwrap_err().to_string();
        assert!(
            refused.contains("another update, to 1.6.8, is running")
                && refused.contains("--version v1.6.9"),
            "{refused}"
        );
        running.requested = None;
        let refused = wanted.check(&running).unwrap_err().to_string();
        assert!(refused.contains("to the latest release"), "{refused}");
        running.release = Some("1.6.9".into());
        running.target = Some("1.7.0".into());
        let ahead = wanted.check(&running).unwrap_err().to_string();
        assert!(
            ahead.contains("to 1.7.0, is running"),
            "an unpinned update keeps a newer installed release: {ahead}"
        );
        running.target = Some("1.6.9".into());
        wanted.check(&running).unwrap();
        wanted.archon = data.path().join("elsewhere/archon");
        let refused = wanted.check(&running).unwrap_err().to_string();
        assert!(refused.contains("pending update belongs to"), "{refused}");
    }

    #[test]
    fn a_followed_job_completes_a_command_only_when_done_on_its_release() {
        let data = tempfile::tempdir().unwrap();
        let (mut last, mut wanted) = job(data.path(), None);
        last.note("Selecting the release.");
        last.target = Some("1.6.8".into());
        last.progress.error = Some("the download failed".into());
        let failed = wanted.completed(&last).unwrap_err();
        assert!(failed.contains("the download failed"), "{failed}");
        last.progress.error = None;
        last.progress.phase = Phase::Done;
        wanted.completed(&last).unwrap();
        wanted.release = Some("1.6.8".parse().unwrap());
        wanted.completed(&last).unwrap();
        wanted.release = Some("1.6.9".parse().unwrap());
        let other = wanted.completed(&last).unwrap_err();
        assert!(other.contains("finished on 1.6.8, not on 1.6.9"), "{other}");
    }

    #[test]
    fn only_an_unfinished_record_whose_worker_still_runs_is_bound() {
        let data = tempfile::tempdir().unwrap();
        let (mut record, _) = job(data.path(), None);
        assert!(!in_flight(&record), "an older record names no worker");
        record.worker = Some(std::process::id());
        assert!(in_flight(&record));
        let mut ended = std::process::Command::new("true").spawn().unwrap();
        record.worker = Some(ended.id());
        assert!(ended.wait().unwrap().success());
        assert!(!in_flight(&record), "a reaped worker is gone");
    }

    #[test]
    fn a_finished_record_is_never_bound_even_while_its_worker_lingers_unreaped() {
        let data = tempfile::tempdir().unwrap();
        let (mut record, _) = job(data.path(), None);
        let mut unreaped = std::process::Command::new("true").spawn().unwrap();
        // Signalling an exited, unreaped child still succeeds, as for a live one.
        std::thread::sleep(Duration::from_millis(200));
        record.worker = Some(unreaped.id());
        assert!(in_flight(&record), "its pid still answers");
        record.progress.phase = Phase::Done;
        assert!(!in_flight(&record), "a done job is no running one");
        record.progress.phase = Phase::StopArchond;
        record.progress.error = Some("archond did not answer".into());
        assert!(!in_flight(&record), "a failed job is no running one");
        assert!(unreaped.wait().unwrap().success());
    }
}
