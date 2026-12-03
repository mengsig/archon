//! Follow an updater that another command started, only while its job is
//! the one this command asked for: the same installation and release.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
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

/// The job the running updater holds, once it has published it; `None`
/// when the updater ended before it did, or once that job ended.
pub(super) async fn running_job(data: &Path) -> anyhow::Result<Option<State>> {
    assert!(data.is_absolute(), "the data directory is resolved");
    let deadline = Instant::now() + BIND_WAIT;
    let mut told = false;
    while update_progress::active(data)? {
        if let Some(job) = published(data)? {
            return Ok(Some(job));
        }
        if !told {
            eprintln!("archon: an updater is running; waiting for it to record its job.");
            told = true;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "the running updater did not record its job within {}s, as an updater of an older \
             release never does; follow it with `archon status`",
            BIND_WAIT.as_secs()
        );
        tokio::time::sleep(POLL).await;
    }
    Ok(None)
}

/// The record of the job the running updater published, while that job
/// runs. Any other record, unfinished or not, may be an interrupted job's
/// that the running updater has not reopened, or never will.
fn published(data: &Path) -> anyhow::Result<Option<State>> {
    let id = update_progress::published_job(data).with_context(|| {
        let path = update_progress::job_path(data);
        format!("reading the running job from {}", path.display())
    })?;
    let Some(id) = id else {
        return Ok(None);
    };
    let job = State::load(data)?.filter(|job| {
        job.progress.id == id && job.progress.phase != Phase::Done && job.progress.error.is_none()
    });
    Ok(job)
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
    fn only_the_unfinished_job_the_running_updater_published_is_bound() {
        let data = tempfile::tempdir().unwrap();
        let (mut record, _) = job(data.path(), None);
        record.save(data.path()).unwrap();
        let bound = |data: &Path| published(data).unwrap().map(|job| job.progress.id);
        assert_eq!(bound(data.path()), None, "an interrupted job nobody holds");
        let held = update_progress::publish_job(data.path(), &record.progress.id).unwrap();
        assert_eq!(bound(data.path()), Some(record.progress.id.clone()));
        for (phase, error) in [
            (Phase::Done, None),
            (Phase::StopArchond, Some("archond did not answer")),
        ] {
            record.progress.phase = phase;
            record.progress.error = error.map(str::to_owned);
            record.save(data.path()).unwrap();
            assert_eq!(
                bound(data.path()),
                None,
                "a job that ended is no running one"
            );
        }
        drop(held);
        record.progress.phase = Phase::Release;
        record.progress.error = None;
        record.save(data.path()).unwrap();
        let other = update_progress::publish_job(data.path(), "01OTHER").unwrap();
        assert_eq!(
            bound(data.path()),
            None,
            "the record is not the job the running updater published"
        );
        drop(other);
    }
}
