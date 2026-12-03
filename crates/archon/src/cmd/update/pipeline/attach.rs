//! Follow an updater that another command started, only while its job is
//! the one this command asked for: the same installation and release.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use archon_core::update_progress::{self, Phase, Published};
use tokio::time::Instant;

use super::super::Version;
use super::recovery;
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

    /// Why the running `job` does not update this command's installation.
    pub fn check_installation(&self, job: &State) -> anyhow::Result<()> {
        job.check_installation(&self.archon, &self.config, &self.socket)
    }

    /// Why the running `job` is not this command's to follow.
    pub fn check(&self, job: &State) -> anyhow::Result<()> {
        self.check_installation(job)?;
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

    /// Whether `last`, the followed job as its updater ended it, completed
    /// this command: done without an error, on the release asked for.
    pub fn completed(&self, last: &State) -> Result<(), String> {
        assert!(!last.progress.id.is_empty(), "a followed job has an id");
        if last.progress.error.is_some() || last.progress.phase != Phase::Done {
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

/// The job the running updater published, and a handle on it that outlives
/// its updater; `None` when the updater ended before it published one.
pub(super) async fn running_job(data: &Path) -> anyhow::Result<Option<(Published, State)>> {
    assert!(data.is_absolute(), "the data directory is resolved");
    let deadline = Instant::now() + BIND_WAIT;
    let mut told = false;
    while update_progress::active(data)? {
        if let Some(bound) = published(data)? {
            return Ok(Some(bound));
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

/// The job the running updater published, while it runs. Any other record
/// may be an interrupted job's that the running updater never reopens.
fn published(data: &Path) -> anyhow::Result<Option<(Published, State)>> {
    let published = update_progress::published_job(data).with_context(|| {
        let path = update_progress::job_path(data);
        format!("reading the running job from {}", path.display())
    })?;
    let Some(published) = published else {
        return Ok(None);
    };
    let job = State::load(data)?.filter(|job| {
        job.progress.id == published.id()
            && job.progress.phase != Phase::Done
            && job.progress.error.is_none()
    });
    Ok(job.map(|job| (published, job)))
}

/// `job` once it names the release it installs, as a pinned command needs to
/// know; `None` when its updater ended first.
pub(super) async fn decided(
    data: &Path,
    published: &Published,
    mut job: State,
    wanted: &Wanted,
) -> anyhow::Result<Option<State>> {
    assert_eq!(
        job.progress.id,
        published.id(),
        "the job is the published one"
    );
    while wanted.release.is_some() && job.installs()?.is_none() {
        if !running(published)? {
            return Ok(None);
        }
        tokio::time::sleep(POLL).await;
        let id = published.id();
        match State::load(data)?.filter(|latest| latest.progress.id == id) {
            Some(latest) => job = latest,
            // Another job's record only once this job's updater ended.
            None if !running(published)? => return Ok(None),
            None => anyhow::bail!("the record of the running job {id} was replaced"),
        }
    }
    Ok(Some(job))
}

pub(super) fn running(published: &Published) -> anyhow::Result<bool> {
    published
        .running()
        .with_context(|| format!("probing the updater of job {}", published.id()))
}

/// The followed job as its updater ended it; `None` when that updater ended
/// without saying, as when killed: a later resume of the job is not its end.
pub(super) fn outcome(published: &mut Published) -> anyhow::Result<Option<State>> {
    let id = published.id().to_owned();
    let said = published
        .outcome()
        .with_context(|| format!("reading how job {id} ended"))?;
    let Some(said) = said else {
        return Ok(None);
    };
    let last: State =
        serde_json::from_str(&said).with_context(|| format!("reading how job {id} ended"))?;
    anyhow::ensure!(
        last.progress.id == id,
        "the updater of job {id} reported job {} instead",
        last.progress.id
    );
    anyhow::ensure!(
        last.progress.phase == Phase::Done || last.progress.error.is_some(),
        "the updater of job {id} reported it unfinished"
    );
    Ok(Some(last))
}

/// How to resume `job` after the updater a command followed ended without
/// reporting it: its pending record's command, else the updater kept for it.
pub(super) fn resume_guidance(data: &Path, job: &str) -> String {
    assert!(data.is_absolute(), "the data directory is resolved");
    assert!(!job.is_empty(), "a followed job has an id");
    let mut unread = Vec::new();
    let recorded = match State::load(data) {
        Ok(pending) => pending
            .filter(|pending| pending.progress.id == job)
            .map(|pending| pending.progress.resume_command().to_owned()),
        Err(error) => {
            unread.push(format!("{error:#}"));
            None
        }
    };
    // No record of this job to ask: an updater kept for a downgrade finishes it.
    let command = recorded.or_else(|| match recovery::kept_resume(data) {
        Ok(kept) => kept,
        Err(error) => {
            unread.push(format!("{error:#}"));
            None
        }
    });
    let command = command.as_deref().unwrap_or("archon update --yes");
    if unread.is_empty() {
        return format!("resume with `{command}` if it is unfinished");
    }
    format!(
        "resume with `{command}` if it is unfinished (looking for its resume failed: {})",
        unread.join("; ")
    )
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

    /// An updater kept under `data` as a downgrade keeps one, and its resume.
    fn keep_updater(data: &Path) -> String {
        let kept = data.join("update-worker/1.7.0");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("archon"), "").unwrap();
        std::fs::write(kept.join("kept-for"), data.as_os_str().as_encoded_bytes()).unwrap();
        format!("{} update --yes", kept.join("archon").display())
    }

    #[test]
    fn an_unreported_job_is_resumed_with_its_records_command_or_the_kept_updater() {
        let data = tempfile::tempdir().unwrap();
        let data = data.path().canonicalize().unwrap();
        let hint = |command: &str| format!("resume with `{command}` if it is unfinished");
        assert_eq!(resume_guidance(&data, "01J"), hint("archon update --yes"));

        let (mut pending, _) = job(&data, Some("v1.6.0"));
        pending.save(&data).unwrap();
        let id = pending.progress.id.clone();
        assert_eq!(resume_guidance(&data, &id), hint("archon update --yes"));
        let kept = keep_updater(&data);
        assert_eq!(
            resume_guidance(&data, &id),
            hint("archon update --yes"),
            "the record of a job that kept none decides"
        );
        pending.progress.resume = Some("/kept/archon update --yes".into());
        pending.save(&data).unwrap();
        assert_eq!(
            resume_guidance(&data, &id),
            hint("/kept/archon update --yes")
        );

        assert_eq!(
            resume_guidance(&data, "01J"),
            hint(&kept),
            "another job's record says nothing of this one"
        );
        std::fs::write(update_progress::path(&data), "{").unwrap();
        let unread = resume_guidance(&data, &id);
        assert!(
            unread.starts_with(&hint(&kept)) && unread.contains("looking for its resume failed"),
            "{unread}"
        );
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
        last.progress.phase = Phase::Done;
        let failed = wanted.completed(&last).unwrap_err();
        assert!(
            failed.contains("the download failed"),
            "a job recorded done with an error failed: {failed}"
        );
        assert_eq!(last.report()["status"], "failed");
        last.progress.error = None;
        wanted.completed(&last).unwrap();
        assert_eq!(last.report()["status"], "updated");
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
        let bound = |data: &Path| published(data).unwrap().map(|(_, job)| job.progress.id);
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

    /// Wait out a parallel test's fork, which holds a dropped lock until it execs.
    fn until_ended(handle: &Published) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while running(handle).unwrap() {
            assert!(
                std::time::Instant::now() < deadline,
                "the lock outlived its updater"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A job of its own, not the one recorded in `data`, which `job` resumes.
    fn another(data: &Path) -> State {
        let (mut other, _) = job(data, None);
        other.progress = update_progress::Snapshot::new();
        other
    }

    #[test]
    fn a_follower_reads_its_jobs_end_after_a_later_job_replaced_the_record() {
        let data = tempfile::tempdir().unwrap();
        let (mut first, _) = job(data.path(), None);
        first.save(data.path()).unwrap();
        let mut updater = update_progress::publish_job(data.path(), &first.progress.id).unwrap();
        let (mut followed, _) = published(data.path()).unwrap().unwrap();
        first.progress.error = Some("the download failed".into());
        first.save(data.path()).unwrap();
        updater
            .finish(&serde_json::to_vec(&first).unwrap())
            .unwrap();
        drop(updater);

        let later = another(data.path());
        assert_ne!(later.progress.id, first.progress.id);
        later.save(data.path()).unwrap();
        let next = update_progress::publish_job(data.path(), &later.progress.id).unwrap();
        until_ended(&followed);
        let last = outcome(&mut followed).unwrap().unwrap();
        assert_eq!(
            last.progress, first.progress,
            "its own job, not the later one"
        );

        let (mut silent, _) = published(data.path()).unwrap().unwrap();
        drop(next);
        let mut resumed = State::load(data.path()).unwrap().unwrap();
        resumed.progress.phase = Phase::Done;
        resumed.save(data.path()).unwrap();
        assert!(
            outcome(&mut silent).unwrap().is_none(),
            "a killed updater has no end to read, though a resume of its job finished"
        );
    }

    #[tokio::test]
    async fn a_pinned_follower_waits_for_an_unpinned_job_to_choose_its_release() {
        let data = tempfile::tempdir().unwrap();
        let (running_job, mut wanted) = job(data.path(), None);
        wanted.release = Some("1.6.8".parse().unwrap());
        running_job.save(data.path()).unwrap();
        let updater = update_progress::publish_job(data.path(), &running_job.progress.id).unwrap();
        let (handle, bound) = published(data.path()).unwrap().unwrap();
        assert!(bound.installs().unwrap().is_none(), "still choosing");

        let path = data.path().to_owned();
        let choose = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut chosen = State::load(&path).unwrap().unwrap();
            chosen.release = Some("1.6.8".into());
            chosen.target = Some("1.6.8".into());
            chosen.save(&path).unwrap();
        });
        let waited = decided(data.path(), &handle, bound, &wanted).await;
        let waited = waited.unwrap().expect("chosen while it ran");
        choose.await.unwrap();
        wanted.check(&waited).unwrap();

        running_job.save(data.path()).unwrap();
        drop(updater);
        let undecided = decided(data.path(), &handle, running_job, &wanted).await;
        assert!(undecided.unwrap().is_none(), "it ended before it chose");

        let first = another(data.path());
        first.save(data.path()).unwrap();
        let updater = update_progress::publish_job(data.path(), &first.progress.id).unwrap();
        let (handle, bound) = published(data.path()).unwrap().unwrap();
        let path = data.path().to_owned();
        let replace = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(updater);
            while update_progress::published_job(&path).unwrap().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            another(&path).save(&path).unwrap();
        });
        let replaced = decided(data.path(), &handle, bound, &wanted).await;
        replace.await.unwrap();
        assert!(
            replaced.unwrap().is_none(),
            "a later job's record once this one ended is its end, not an error"
        );
    }
}
