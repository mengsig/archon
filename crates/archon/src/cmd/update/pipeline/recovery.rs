//! A copy of the updater that wrote a job's record, kept while the job
//! installs an older release whose `archon` may not read that record; the
//! job resumes with the copy until it is done.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use archon_core::update_progress::Phase;

use super::super::release::BINARIES;
use super::super::{Version, installed_archon, reported_version};
use super::state::State;
use crate::cli::UpdateArgs;

/// Where kept updaters live, one directory per release.
fn root(data: &Path) -> PathBuf {
    data.join("update-worker")
}

/// The installation an update works on, and the program that runs its worker.
pub(super) struct Installation {
    pub archon: PathBuf,
    pub worker: PathBuf,
}

impl Installation {
    /// The installed archon, or, when this is a kept updater, the
    /// installation whose pending job it was kept to finish.
    pub fn resolve(data: &Path, args: &UpdateArgs) -> anyhow::Result<Self> {
        let exe = crate::connect::archon_bin()?;
        if let Some(archon) = kept_for(data, &exe, args)? {
            return Ok(Self {
                archon,
                worker: exe,
            });
        }
        let archon = installed_archon()?;
        Ok(Self {
            worker: archon.clone(),
            archon,
        })
    }

    pub fn is_kept(&self) -> bool {
        self.worker != self.archon
    }
}

/// The installation whose pending job keeps `exe`; `None` when `exe` is not
/// a kept updater. One that no pending job keeps, or that is asked for
/// another release, is refused: it never installs anything of its own.
fn kept_for(data: &Path, exe: &Path, args: &UpdateArgs) -> anyhow::Result<Option<PathBuf>> {
    if !is_kept(data, exe)? {
        return Ok(None);
    }
    let job = State::load(data)?
        .filter(|job| job.progress.phase != Phase::Done && job.recovery.as_deref() == Some(exe))
        .with_context(|| {
            format!(
                "{} was kept to finish an update that is no longer pending; run the installed `archon` instead",
                exe.display()
            )
        })?;
    let pending = job.release_wanted()?;
    if let Some(asked) = args.version.as_deref() {
        let asked: Version = asked.parse()?;
        anyhow::ensure!(
            pending.as_ref() == Some(&asked),
            "{} only finishes the pending update to {}; run it without --version, then choose {asked} with the installed `archon`",
            exe.display(),
            pending.map_or_else(|| "the latest release".to_owned(), |v| v.to_string())
        );
    }
    assert!(
        job.archon.is_absolute(),
        "a job names its installation whole"
    );
    Ok(Some(job.archon))
}

/// Whether `exe` is an updater kept under `data`.
fn is_kept(data: &Path, exe: &Path) -> anyhow::Result<bool> {
    assert!(exe.is_absolute(), "the running archon is resolved");
    match root(data).canonicalize() {
        Ok(root) => Ok(exe.starts_with(root)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("resolving {}", root(data).display())),
    }
}

/// A kept updater is no installation: it finishes the job that keeps it
/// with `update --yes`, and never installs a release into its directory.
pub(in crate::cmd::update) fn refuse_as_installation(exe: &Path) -> anyhow::Result<()> {
    let data = std::path::absolute(archon_core::paths::data_dir())?;
    anyhow::ensure!(
        !is_kept(&data, exe)?,
        "{} was kept only to finish a pending update with `update --yes`; install releases with the installed `archon`",
        exe.display()
    );
    Ok(())
}

/// Keep this updater beside the job before the older `target` replaces
/// `installed`, this updater's own release, and name it as the resume.
pub(super) async fn keep(
    state: &mut State,
    data: &Path,
    installed: &Version,
    target: &Version,
) -> anyhow::Result<()> {
    let current = Version::current();
    assert!(
        target < &current,
        "only an older release needs a kept updater"
    );
    anyhow::ensure!(
        installed == &current,
        "{} is archon {installed}, but this updater is {current}, so it cannot be kept to finish \
         the update to {target}",
        state.archon.display()
    );
    let dir = root(data).join(current.to_string());
    crate::instance::create_private_dir(&dir)?;
    let kept = dir.join(BINARIES[0]);
    // Copied closed, then renamed: a file still open for writing cannot run.
    let partial = tempfile::Builder::new()
        .tempfile_in(&dir)
        .with_context(|| format!("staging in {}", dir.display()))?
        .into_temp_path();
    std::fs::copy(&state.archon, &partial)
        .with_context(|| format!("copying {}", state.archon.display()))?;
    partial
        .persist(&kept)
        .with_context(|| format!("keeping {}", kept.display()))?;
    let reported = reported_version(&kept).await?;
    anyhow::ensure!(
        reported == current,
        "the kept updater {} reports {reported}, not {current}",
        kept.display()
    );
    let kept = kept
        .canonicalize()
        .with_context(|| format!("resolving {}", kept.display()))?;
    state.note(format!(
        "Kept archon {current} at {} to finish this update: archon {target} may not read its record.",
        kept.display()
    ));
    state.progress.resume = Some(format!("{} update --yes", shell_word(&kept)));
    state.recovery = Some(kept);
    Ok(())
}

/// Remove every kept updater once the job needs none: when it is done, or
/// when the job that opens keeps none. A copy that cannot be removed is
/// noted, and harmless: no later job keeps it, so it refuses to run one.
pub(super) fn retire(state: &mut State, data: &Path) {
    assert!(data.is_absolute(), "the data directory is resolved");
    state.recovery = None;
    state.progress.resume = None;
    let root = root(data);
    assert!(
        root.starts_with(data) && root != data,
        "only the kept updaters are removed"
    );
    match std::fs::remove_dir_all(&root) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => state.note(format!(
            "Could not remove the kept updaters in {} ({error}); delete them by hand.",
            root.display()
        )),
    }
}

/// `path` as one word a POSIX shell reads back unchanged.
fn shell_word(path: &Path) -> String {
    let text = path.to_string_lossy();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+=:@%,".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        return text.into_owned();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(data: &Path, release: &str, kept: Option<PathBuf>) -> State {
        let args = UpdateArgs {
            version: Some(release.to_owned()),
            ..UpdateArgs::everything()
        };
        let archon = data.join("bin/archon");
        let mut job = State::open(data, archon, &args, true, "1.7.0").unwrap();
        job.progress.phase = Phase::UpdateAether;
        job.recovery = kept;
        job.save(data).unwrap();
        job
    }

    #[test]
    fn only_the_updater_a_pending_job_keeps_finishes_it_and_only_on_its_release() {
        let data = tempfile::tempdir().unwrap();
        let data = data.path().canonicalize().unwrap();
        let exe = root(&data).join("1.7.0/archon");
        let installed = data.join("bin/archon");
        let args = UpdateArgs::everything();
        assert!(kept_for(&data, &exe, &args).unwrap().is_none(), "none kept");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        assert!(
            kept_for(&data, &installed, &args).unwrap().is_none(),
            "the installed archon is no kept updater"
        );
        let refused = kept_for(&data, &exe, &args).unwrap_err().to_string();
        assert!(refused.contains("no longer pending"), "{refused}");

        let mut job = pending(&data, "v1.6.0", Some(exe.clone()));
        assert_eq!(kept_for(&data, &exe, &args).unwrap(), Some(installed));
        let other = UpdateArgs {
            version: Some("v1.6.5".into()),
            ..UpdateArgs::everything()
        };
        let refused = kept_for(&data, &exe, &other).unwrap_err().to_string();
        assert!(
            refused.contains("only finishes the pending update to 1.6.0"),
            "{refused}"
        );
        job.progress.phase = Phase::Done;
        job.save(&data).unwrap();
        let refused = kept_for(&data, &exe, &args).unwrap_err().to_string();
        assert!(refused.contains("no longer pending"), "{refused}");
    }

    #[test]
    fn only_a_program_under_the_kept_directory_is_a_kept_updater() {
        let data = tempfile::tempdir().unwrap();
        let data = data.path().canonicalize().unwrap();
        let exe = root(&data).join("1.7.0/archon");
        assert!(!is_kept(&data, &exe).unwrap(), "nothing is kept yet");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        assert!(is_kept(&data, &exe).unwrap());
        assert!(!is_kept(&data, &data.join("bin/archon")).unwrap());
        assert!(!is_kept(&data, &data.join("update-worker-other/archon")).unwrap());
    }

    #[test]
    fn retiring_removes_every_kept_updater_and_the_resume_that_named_one() {
        let data = tempfile::tempdir().unwrap();
        let exe = root(data.path()).join("1.7.0/archon");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "").unwrap();
        let mut job = pending(data.path(), "v1.6.0", Some(exe));
        job.progress.resume = Some("kept update --yes".into());
        let lines = job.progress.lines.len();
        retire(&mut job, data.path());
        assert!(!root(data.path()).exists());
        assert!(job.recovery.is_none() && job.progress.resume.is_none());
        retire(&mut job, data.path());
        assert_eq!(
            job.progress.lines.len(),
            lines,
            "nothing to remove is no failure"
        );
    }

    #[test]
    fn a_kept_path_is_one_shell_word() {
        assert_eq!(
            shell_word(Path::new("/d/update-worker/1.7.0/archon")),
            "/d/update-worker/1.7.0/archon"
        );
        assert_eq!(
            shell_word(Path::new("/my data/archon")),
            "'/my data/archon'"
        );
        assert_eq!(shell_word(Path::new("/it's/archon")), r"'/it'\''s/archon'");
    }
}
