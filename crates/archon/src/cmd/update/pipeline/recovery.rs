//! A copy of the updater that wrote a job's record, kept to resume the job
//! while it installs an older release whose `archon` may not read that record.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use archon_core::update_progress::Phase;

use super::super::release::BINARIES;
use super::super::{Version, installed_archon, reported_version};
use super::state::State;
use crate::cli::UpdateArgs;

/// The directory, under a data directory, that holds kept updaters, one
/// directory per release.
const ROOT: &str = "update-worker";

/// Where kept updaters live, one directory per release.
fn root(data: &Path) -> PathBuf {
    data.join(ROOT)
}

/// Beside a kept updater, the data directory it was kept for: an ordinary
/// installation at a path of the same shape has none.
const MARKER: &str = "kept-for";

/// The data directory `exe` was kept under, from its own place and marker,
/// whatever `ARCHON_DATA_DIR` says; `None` when `exe` is no kept updater.
fn kept_under(exe: &Path) -> anyhow::Result<Option<PathBuf>> {
    let Some(data) = kept_shape(exe) else {
        return Ok(None);
    };
    let marker = exe.with_file_name(MARKER);
    let named = match std::fs::read(&marker) {
        Ok(bytes) => PathBuf::from(OsString::from_vec(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", marker.display())),
    };
    anyhow::ensure!(
        named == data,
        "{} was kept for the data in {}, but lies in {}; run the installed `archon` instead",
        exe.display(),
        named.display(),
        data.display()
    );
    Ok(Some(named))
}

/// The data directory of a program at a kept updater's place.
fn kept_shape(exe: &Path) -> Option<&Path> {
    assert!(exe.is_absolute(), "the running archon is resolved");
    let release = exe.parent()?;
    let root = release.parent()?;
    let named = release.file_name()?.to_str()?;
    let kept = root.file_name()? == ROOT && named.parse::<Version>().is_ok();
    kept.then(|| root.parent()).flatten()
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

/// The installation whose pending job keeps `exe`, or `None`. Any other run of a
/// kept updater is refused: it never installs anything of its own.
fn kept_for(data: &Path, exe: &Path, args: &UpdateArgs) -> anyhow::Result<Option<PathBuf>> {
    let Some(owner) = kept_under(exe)? else {
        return Ok(None);
    };
    let same = match data.canonicalize() {
        Ok(data) => data == owner,
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => return Err(error).with_context(|| format!("resolving {}", data.display())),
    };
    anyhow::ensure!(
        same,
        "{} was kept to finish the update of the Archon whose data is in {}, not {}; run it with \
         that instance's ARCHON_DATA_DIR, ARCHON_CONFIG_DIR and ARCHON_SOCKET",
        exe.display(),
        owner.display(),
        data.display()
    );
    let job = State::load(data)?
        .filter(|job| job.progress.phase != Phase::Done && job.recovery.as_deref() == Some(exe))
        .with_context(|| {
            format!(
                "{} was kept to finish an update that is no longer pending; run the installed `archon` instead",
                exe.display()
            )
        })?;
    let pending = job.installs()?;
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

/// A kept updater is no installation: it finishes the job that keeps it
/// with `update --yes`, and never installs a release into its directory.
pub(in crate::cmd::update) fn refuse_as_installation(exe: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        kept_under(exe)?.is_none(),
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
    let owner = data
        .canonicalize()
        .with_context(|| format!("resolving {}", data.display()))?;
    let dir = claim_kept_dir(&root(data), &current, &owner)?;
    refuse_installation_at(&dir, &state.archon)?;
    // Marked first: a copy without its marker would run as an installation.
    let marker = dir.join(MARKER);
    std::fs::write(&marker, owner.as_os_str().as_bytes())
        .with_context(|| format!("writing {}", marker.display()))?;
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

/// The directory to keep `release`'s updater in for the data in `owner`: made
/// now, or already marked for it; never one that holds anything else.
fn claim_kept_dir(root: &Path, release: &Version, owner: &Path) -> anyhow::Result<PathBuf> {
    assert!(owner.is_absolute(), "the owning data directory is resolved");
    crate::instance::create_private_dir(root)?;
    let meta = std::fs::symlink_metadata(root)
        .with_context(|| format!("inspecting {}", root.display()))?;
    anyhow::ensure!(
        meta.is_dir(),
        "{} is not a directory of its own, so no updater is kept in it; remove it, then downgrade again",
        root.display()
    );
    let dir = root.join(release.to_string());
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => return Ok(dir),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("creating {}", dir.display())),
    }
    let ours = kept_by(&dir, owner).with_context(|| format!("inspecting {}", dir.display()))?;
    anyhow::ensure!(
        ours,
        "{} already exists and holds no updater kept for this Archon; move it away, then downgrade again",
        dir.display()
    );
    Ok(dir)
}

/// Refuse to keep an updater in `dir` when it holds the installation `archon`.
fn refuse_installation_at(dir: &Path, archon: &Path) -> anyhow::Result<()> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("resolving {}", dir.display()))?;
    let installed = archon
        .parent()
        .context("locating the installation directory")?;
    let installed = installed
        .canonicalize()
        .with_context(|| format!("resolving {}", installed.display()))?;
    anyhow::ensure!(
        !installed.starts_with(&dir),
        "Archon is installed in {}, where this update keeps its updater to finish a downgrade; \
         install Archon elsewhere to downgrade it",
        installed.display()
    );
    Ok(())
}

/// Remove every kept updater, known by its marker, once the job needs none; one
/// that cannot be removed is noted, and harmless, as no later job keeps it.
pub(super) fn retire(state: &mut State, data: &Path) {
    assert!(data.is_absolute(), "the data directory is resolved");
    state.recovery = None;
    state.progress.resume = None;
    let root = root(data);
    assert!(
        root.starts_with(data) && root != data,
        "only the kept updaters are removed"
    );
    let kept = match kept_dirs(&root, data) {
        Ok(kept) => kept,
        Err(error) => return note_kept(state, &root, &error),
    };
    let installed = state.archon.parent().map(resolved);
    for dir in kept {
        if installed
            .as_ref()
            .is_some_and(|it| it.starts_with(resolved(&dir)))
        {
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(&dir) {
            note_kept(state, &dir, &error);
        }
    }
    match std::fs::remove_dir(&root) {
        Ok(()) => {}
        // Left when it holds anything but kept updaters.
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DirectoryNotEmpty | ErrorKind::NotFound
            ) => {}
        Err(error) => note_kept(state, &root, &error),
    }
}

/// The updaters kept under `root` for the data in `data`; a `root` that is no
/// directory of its own, as a link to another instance's, keeps none.
fn kept_dirs(root: &Path, data: &Path) -> std::io::Result<Vec<PathBuf>> {
    match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(std::io::Error::other("it is not a directory of its own")),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    let owner = data.canonicalize()?;
    let mut kept = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let dir = entry?.path();
        if kept_by(&dir, &owner)? {
            kept.push(dir);
        }
    }
    assert!(
        kept.iter().all(|dir| dir.parent() == Some(root)),
        "only the root's own entries"
    );
    Ok(kept)
}

/// `path` resolved, or as given when it cannot be, as when it is gone.
fn resolved(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

/// Whether `dir` is a release's own directory whose marker names `owner`, the
/// data it was kept for; an unmarked or foreign one is not.
fn kept_by(dir: &Path, owner: &Path) -> std::io::Result<bool> {
    assert!(owner.is_absolute(), "the owning data directory is resolved");
    let release = dir.file_name().and_then(|name| name.to_str());
    if !release.is_some_and(|name| name.parse::<Version>().is_ok()) {
        return Ok(false);
    }
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Ok(false);
    }
    let marker = dir.join(MARKER);
    match std::fs::symlink_metadata(&marker) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    Ok(std::fs::read(&marker)? == owner.as_os_str().as_bytes())
}

fn note_kept(state: &mut State, place: &Path, error: &std::io::Error) {
    state.note(format!(
        "Could not remove the kept updaters in {} ({error}); delete them by hand.",
        place.display()
    ));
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
    use std::os::unix::fs::PermissionsExt as _;

    /// Where `keep` puts this release's updater under `data`, marked as kept.
    fn kept_at(data: &Path) -> PathBuf {
        let exe = root(data).join("1.7.0/archon");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        mark(exe.parent().unwrap(), data);
        exe
    }

    /// Mark `dir` as kept for the data in `owner`, as `keep` does.
    fn mark(dir: &Path, owner: &Path) {
        let owner = owner.canonicalize().unwrap();
        std::fs::write(dir.join(MARKER), owner.as_os_str().as_bytes()).unwrap();
    }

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
        let exe = kept_at(&data);
        let installed = data.join("bin/archon");
        let args = UpdateArgs::everything();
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
    fn a_kept_updater_run_for_another_instance_refuses_before_any_job() {
        let data = tempfile::tempdir().unwrap();
        let data = data.path().canonicalize().unwrap();
        let exe = kept_at(&data);
        pending(&data, "v1.6.0", Some(exe.clone()));
        let elsewhere = tempfile::tempdir().unwrap();
        let args = UpdateArgs::everything();
        for other in [elsewhere.path().to_owned(), elsewhere.path().join("unmade")] {
            let refused = kept_for(&other, &exe, &args).unwrap_err().to_string();
            assert!(
                refused.contains(&format!(
                    "was kept to finish the update of the Archon whose data is in {}",
                    data.display()
                )),
                "{refused}"
            );
        }
        let refused = refuse_as_installation(&exe).unwrap_err().to_string();
        assert!(
            refused.contains("was kept only to finish a pending update"),
            "{refused}"
        );
        assert!(
            State::load(elsewhere.path()).unwrap().is_none(),
            "no job opened"
        );
    }

    #[test]
    fn only_a_program_in_a_release_directory_of_the_kept_root_is_a_kept_updater() {
        let data = Path::new("/d");
        let exe = root(data).join("1.7.0/archon");
        assert_eq!(kept_shape(&exe), Some(data));
        for installed in [
            "/d/bin/archon",
            "/d/update-worker-other/1.7.0/archon",
            "/home/op/update-worker/bin/archon",
            "/update-worker/archon",
        ] {
            assert_eq!(kept_shape(Path::new(installed)), None, "{installed}");
        }
    }

    #[test]
    fn an_installation_at_a_kept_updaters_place_is_kept_only_when_marked() {
        let data = tempfile::tempdir().unwrap();
        let data = data.path().canonicalize().unwrap();
        let exe = root(&data).join("1.7.0/archon");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        assert_eq!(
            kept_under(&exe).unwrap(),
            None,
            "no marker, an installation"
        );
        refuse_as_installation(&exe).unwrap();
        assert_eq!(kept_under(&kept_at(&data)).unwrap(), Some(data.clone()));

        std::fs::write(exe.with_file_name(MARKER), "/elsewhere").unwrap();
        let refused = kept_under(&exe).unwrap_err().to_string();
        assert!(
            refused.contains("was kept for the data in /elsewhere"),
            "a copy moved from where it was kept: {refused}"
        );
    }

    #[test]
    fn retiring_removes_every_kept_updater_and_the_resume_that_named_one() {
        let data = tempfile::tempdir().unwrap();
        let exe = kept_at(data.path());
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
    fn retiring_leaves_what_no_marker_names_and_the_live_installation() {
        let data = tempfile::tempdir().unwrap();
        let installed = root(data.path()).join("1.6.0/archon");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "an installation").unwrap();
        std::fs::write(installed.with_file_name("notes.txt"), "kept").unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let foreign = root(data.path()).join("1.5.0");
        let unnamed = root(data.path()).join("notes");
        for dir in [&foreign, &unnamed] {
            std::fs::create_dir_all(dir).unwrap();
        }
        mark(&foreign, elsewhere.path());
        mark(&unnamed, data.path());
        let exe = kept_at(data.path());
        let mut job = pending(data.path(), "v1.6.0", Some(exe.clone()));
        retire(&mut job, data.path());
        assert!(!exe.parent().unwrap().exists(), "the kept updater went");
        assert!(installed.is_file() && installed.with_file_name("notes.txt").is_file());
        assert!(
            foreign.join(MARKER).is_file() && unnamed.join(MARKER).is_file(),
            "what was kept for other data, or is no release's, stays"
        );

        mark(installed.parent().unwrap(), data.path());
        job.archon = installed.clone();
        retire(&mut job, data.path());
        assert!(
            installed.is_file(),
            "the live installation is never removed"
        );
    }

    #[test]
    fn retiring_never_follows_a_linked_root_to_another_instances_updaters() {
        let data = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let theirs = kept_at(other.path());
        std::fs::write(&theirs, "their updater").unwrap();
        std::os::unix::fs::symlink(root(other.path()), root(data.path())).unwrap();
        let mut job = pending(data.path(), "v1.6.0", None);
        let lines = job.progress.lines.len();
        retire(&mut job, data.path());
        assert_eq!(std::fs::read(&theirs).unwrap(), b"their updater");
        assert!(root(data.path()).is_symlink(), "the link itself is left");
        assert_eq!(
            job.progress.lines.len(),
            lines + 1,
            "the skipped root is noted"
        );
        let noted = job.progress.lines.last().unwrap();
        assert!(noted.contains("not a directory of its own"), "{noted}");
    }

    #[test]
    fn an_updater_is_kept_only_in_a_directory_made_or_marked_for_it() {
        let data = tempfile::tempdir().unwrap();
        let owner = data.path().canonicalize().unwrap();
        let release: Version = "1.7.0".parse().unwrap();
        let dir = claim_kept_dir(&root(&owner), &release, &owner).unwrap();
        assert_eq!(dir, root(&owner).join("1.7.0"));
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "a kept updater's directory is private");
        std::fs::write(dir.join("archon"), "someone's program").unwrap();
        let refused = claim_kept_dir(&root(&owner), &release, &owner).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("already exists and holds no updater kept for this Archon"),
            "{refused}"
        );
        let elsewhere = tempfile::tempdir().unwrap();
        mark(&dir, elsewhere.path());
        assert!(
            claim_kept_dir(&root(&owner), &release, &owner).is_err(),
            "kept for other data"
        );
        mark(&dir, &owner);
        assert_eq!(
            claim_kept_dir(&root(&owner), &release, &owner).unwrap(),
            dir
        );

        let linked = tempfile::tempdir().unwrap();
        let linked = linked.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(root(&owner), root(&linked)).unwrap();
        let refused = claim_kept_dir(&root(&linked), &release, &linked).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("is not a directory of its own"),
            "{refused}"
        );
        assert_eq!(
            std::fs::read(dir.join("archon")).unwrap(),
            b"someone's program"
        );
    }

    #[tokio::test]
    async fn an_updater_is_never_kept_over_the_installation() {
        let data = tempfile::tempdir().unwrap();
        let current = Version::current();
        let installed = root(data.path()).join(current.to_string()).join("archon");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "an installation").unwrap();
        let mut job = pending(data.path(), "v0.0.1", None);
        job.archon = installed.clone();
        let older: Version = "0.0.1".parse().unwrap();
        let refused = keep(&mut job, data.path(), &current, &older).await;
        let refused = refused.unwrap_err().to_string();
        assert!(
            refused.contains("holds no updater kept for this Archon"),
            "{refused}"
        );
        assert!(
            !installed.with_file_name(MARKER).exists(),
            "it was not marked"
        );

        mark(installed.parent().unwrap(), data.path());
        let refused = keep(&mut job, data.path(), &current, &older).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("install Archon elsewhere"), "{refused}");
        assert_eq!(std::fs::read(&installed).unwrap(), b"an installation");
        assert!(job.recovery.is_none());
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
