//! A copy of the updater that wrote a job's record, kept to resume the job
//! while it installs an older release whose `archon` may not read that record.

use std::fs::File;
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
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

/// Under the kept updaters' root, the directory a claim marks before it takes
/// a release's name: no release is named so, and no updater runs from it.
const STAGING: &str = "claim";

/// The data directory `exe` was kept under, from its own place and marker,
/// whatever `ARCHON_DATA_DIR` says; `None` when `exe` is no kept updater.
fn kept_under(exe: &Path) -> anyhow::Result<Option<PathBuf>> {
    let Some(data) = kept_shape(exe) else {
        return Ok(None);
    };
    let release = exe.parent().context("locating the kept updater")?;
    let marked = marker_names(release, data)
        .with_context(|| format!("reading {}", release.join(MARKER).display()))?;
    let Some(ours) = marked else {
        return Ok(None);
    };
    anyhow::ensure!(
        ours,
        "{} lies in {}, but was kept for the data of another directory; run the installed \
         `archon` instead",
        exe.display(),
        data.display()
    );
    Ok(Some(data.to_owned()))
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
    state.progress.resume = Some(resume_with(&kept));
    state.recovery = Some(kept);
    Ok(())
}

/// The command that finishes a job with the updater kept at `kept`.
fn resume_with(kept: &Path) -> String {
    assert!(kept.is_absolute(), "a kept updater is named whole");
    format!("{} update --yes", shell_word(kept))
}

/// The updater kept for the data in `data`, as one shell word, the newest
/// when several are; `None` when none is kept. It reads a record it wrote.
pub(super) fn kept_updater(data: &Path) -> anyhow::Result<Option<String>> {
    assert!(data.is_absolute(), "the data directory is resolved");
    let root = root(data);
    let dirs = kept_dirs(&root, data).with_context(|| format!("listing {}", root.display()))?;
    let mut newest: Option<(Version, PathBuf)> = None;
    for dir in dirs {
        let kept = dir.join(BINARIES[0]);
        let release = dir.file_name().and_then(|name| name.to_str());
        let release: Version = release.context("naming a kept release")?.parse()?;
        if kept.is_file() && newest.as_ref().is_none_or(|(held, _)| *held < release) {
            newest = Some((release, kept));
        }
    }
    let Some((_, kept)) = newest else {
        return Ok(None);
    };
    let kept = kept
        .canonicalize()
        .with_context(|| format!("resolving {}", kept.display()))?;
    assert!(
        kept_shape(&kept).is_some(),
        "a kept updater lies in its place"
    );
    Ok(Some(shell_word(&kept)))
}

/// The directory to keep `release`'s updater in for the data in `owner`: one
/// already marked for it, or a new one that takes the name with its marker
/// in it, so an interrupted claim leaves no unmarked directory to refuse.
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
    let inspecting = || format!("inspecting {}", dir.display());
    if kept_by(&dir, owner).with_context(inspecting)? {
        return Ok(dir);
    }
    let staged = stage_claim(root, owner)?;
    // Takes the name only where nothing, or an empty directory, has it.
    if let Err(error) = std::fs::rename(&staged, &dir) {
        return Err(unclaimed(&staged, &dir, error));
    }
    assert!(
        kept_by(&dir, owner).with_context(inspecting)?,
        "a claimed directory carries its marker"
    );
    Ok(dir)
}

/// Why `staged` could not take the name `dir`: `error`, with what became of
/// `staged`, which is discarded.
fn unclaimed(staged: &Path, dir: &Path, error: std::io::Error) -> anyhow::Error {
    assert_ne!(staged, dir, "a claim is staged beside the name it takes");
    let taken = matches!(
        error.kind(),
        ErrorKind::DirectoryNotEmpty | ErrorKind::AlreadyExists | ErrorKind::NotADirectory
    );
    let reason = if taken {
        anyhow::anyhow!(
            "{} already exists and holds no updater kept for this Archon; move it away, then downgrade again",
            dir.display()
        )
    } else {
        anyhow::Error::from(error).context(format!("claiming {}", dir.display()))
    };
    match discard_claim(staged) {
        Ok(true) => reason,
        Ok(false) => reason.context(format!("leaving {} behind", staged.display())),
        Err(left) => reason.context(format!("leaving {} behind ({left})", staged.display())),
    }
}

/// A private directory under `root` that holds only the marker for `owner`,
/// ready to take a release's name; what an interrupted claim left is cleared.
fn stage_claim(root: &Path, owner: &Path) -> anyhow::Result<PathBuf> {
    assert!(owner.is_absolute(), "the owning data directory is resolved");
    let staged = root.join(STAGING);
    let free = discard_claim(&staged)
        .with_context(|| format!("clearing the unfinished claim in {}", staged.display()))?;
    anyhow::ensure!(
        free,
        "{} is where a downgrade prepares the directory of its kept updater, and it holds \
         something else, which is left as it is. Move it elsewhere, or install Archon elsewhere \
         if it is installed there, then downgrade again",
        staged.display()
    );
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&staged)
        .with_context(|| format!("creating {}", staged.display()))?;
    let marker = staged.join(MARKER);
    // Synced: the directory must not outlive a crash with half a marker.
    File::create_new(&marker)
        .and_then(|mut file| {
            file.write_all(owner.as_os_str().as_bytes())?;
            file.sync_all()
        })
        .with_context(|| format!("writing {}", marker.display()))?;
    let marked =
        marker_names(&staged, owner).with_context(|| format!("reading {}", marker.display()))?;
    assert_eq!(marked, Some(true), "the staged claim names its owner");
    Ok(staged)
}

/// Remove what an interrupted claim left at `staged`: an empty directory or
/// one with only a marker file. `false` for anything else, which is no claim
/// and is left untouched, as an installation there is.
fn discard_claim(staged: &Path) -> std::io::Result<bool> {
    assert!(
        staged.file_name().is_some_and(|name| name == STAGING),
        "only a staged claim is discarded"
    );
    match std::fs::symlink_metadata(staged) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    }
    let mut marked = false;
    for entry in std::fs::read_dir(staged)? {
        let entry = entry?;
        if entry.file_name() != MARKER || !entry.file_type()?.is_file() {
            return Ok(false);
        }
        marked = true;
    }
    if marked {
        std::fs::remove_file(staged.join(MARKER))?;
    }
    std::fs::remove_dir(staged)?;
    assert!(!staged.exists(), "a discarded claim is gone");
    Ok(true)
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
    // Only a claim is cleared: anything else at its place is no kept updater.
    let staged = root.join(STAGING);
    if let Err(error) = discard_claim(&staged) {
        state.note(format!(
            "Could not clear {}, where a downgrade prepares its kept updater ({error}); it is left as it is.",
            staged.display()
        ));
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
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    Ok(marker_names(dir, owner)? == Some(true))
}

/// Whether the marker in `dir` names `owner`; `None` when `dir` has no marker
/// file of its own. Read only as far as tells another name apart.
fn marker_names(dir: &Path, owner: &Path) -> std::io::Result<Option<bool>> {
    assert!(owner.is_absolute(), "the owning data directory is resolved");
    let marker = dir.join(MARKER);
    match std::fs::symlink_metadata(&marker) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let file = File::open(&marker)?;
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    names(file, owner.as_os_str().as_bytes()).map(Some)
}

/// Whether `marker` holds exactly `expected`, reading one byte past its
/// length at most: enough to tell a longer name apart, whatever its size.
fn names(marker: impl std::io::Read, expected: &[u8]) -> std::io::Result<bool> {
    assert!(!expected.is_empty(), "a marker names a directory");
    let limit = expected.len() + 1;
    let mut named = Vec::with_capacity(limit);
    marker.take(limit as u64).read_to_end(&mut named)?;
    assert!(named.len() <= limit, "the marker is read bounded");
    Ok(named == expected)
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
            refused.contains("was kept for the data of another directory"),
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
        let owner = data.path().canonicalize().unwrap();
        stage_claim(&root(data.path()), &owner).unwrap();
        retire(&mut job, data.path());
        assert!(
            !root(data.path()).exists(),
            "the kept updater and the claim an interrupted downgrade staged went"
        );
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
        assert!(kept_by(&dir, &owner).unwrap(), "it is claimed marked");
        assert!(!root(&owner).join(STAGING).exists(), "nothing stays staged");
        std::fs::remove_file(dir.join(MARKER)).unwrap();
        std::fs::write(dir.join("archon"), "someone's program").unwrap();
        let refused = claim_kept_dir(&root(&owner), &release, &owner).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("already exists and holds no updater kept for this Archon"),
            "{refused}"
        );
        assert!(
            !dir.join(MARKER).exists() && !root(&owner).join(STAGING).exists(),
            "a refused claim marks nothing and leaves nothing staged"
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

    #[test]
    fn a_claim_an_interrupted_downgrade_left_is_cleared_and_made_again() {
        let release: Version = "1.7.0".parse().unwrap();
        let leftovers: [fn(&Path); 4] = [
            |root| std::fs::create_dir(root.join(STAGING)).unwrap(),
            |root| {
                std::fs::create_dir(root.join(STAGING)).unwrap();
                std::fs::write(root.join(STAGING).join(MARKER), "/half a na").unwrap();
            },
            // What a claim that made the directory before its marker left.
            |root| std::fs::create_dir(root.join("1.7.0")).unwrap(),
            |root| {
                let dir = claim_kept_dir(root, &"1.7.0".parse().unwrap(), root.parent().unwrap());
                std::fs::write(dir.unwrap().join(".tmpAb12"), "half a copy").unwrap();
            },
        ];
        for (case, leave) in leftovers.into_iter().enumerate() {
            let data = tempfile::tempdir().unwrap();
            let owner = data.path().canonicalize().unwrap();
            std::fs::create_dir(root(&owner)).unwrap();
            leave(&root(&owner));
            let dir = claim_kept_dir(&root(&owner), &release, &owner)
                .unwrap_or_else(|error| panic!("leftover {case}: {error:#}"));
            assert_eq!(dir, root(&owner).join("1.7.0"), "leftover {case}");
            assert!(kept_by(&dir, &owner).unwrap(), "leftover {case}");
            assert!(!root(&owner).join(STAGING).exists(), "leftover {case}");
        }
    }

    #[test]
    fn what_is_no_claim_at_the_staging_place_is_left_whole_and_never_called_removable() {
        let data = tempfile::Builder::new()
            .prefix("remove-delete-")
            .tempdir()
            .unwrap();
        let owner = data.path().canonicalize().unwrap();
        let release: Version = "1.7.0".parse().unwrap();
        let staged = root(&owner).join(STAGING);
        std::fs::create_dir_all(&staged).unwrap();
        // As an Archon installed there, with a file named as the marker is.
        std::fs::write(staged.join("archon"), "an installation").unwrap();
        std::fs::write(staged.join(MARKER), "theirs").unwrap();
        let whole = || {
            std::fs::read(staged.join("archon")).unwrap() == b"an installation"
                && std::fs::read(staged.join(MARKER)).unwrap() == b"theirs"
        };
        let refused = claim_kept_dir(&root(&owner), &release, &owner).unwrap_err();
        assert_eq!(
            format!("{refused:#}"),
            format!(
                "{} is where a downgrade prepares the directory of its kept updater, and it holds \
                 something else, which is left as it is. Move it elsewhere, or install Archon elsewhere \
                 if it is installed there, then downgrade again",
                staged.display()
            )
        );
        assert!(whole(), "nothing of it was touched");
        assert!(!root(&owner).join("1.7.0").exists(), "nothing was claimed");

        let mut job = pending(&owner, "v1.6.0", None);
        let lines = job.progress.lines.len();
        retire(&mut job, &owner);
        assert!(whole(), "retiring kept updaters leaves it too");
        assert_eq!(job.progress.lines.len(), lines, "it is no kept updater");

        std::fs::remove_dir_all(&staged).unwrap();
        std::fs::write(&staged, "a file").unwrap();
        assert!(claim_kept_dir(&root(&owner), &release, &owner).is_err());
        assert_eq!(std::fs::read(&staged).unwrap(), b"a file");
    }

    /// A marker far longer than any name, counting what is read of it.
    struct Endless(usize);

    impl std::io::Read for Endless {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let served = buffer.len().min((1 << 20) - self.0);
            buffer[..served].fill(b'/');
            self.0 += served;
            Ok(served)
        }
    }

    #[test]
    fn a_marker_is_read_one_byte_past_the_expected_name_at_most() {
        let expected = b"/home/op/.local/share/archon";
        assert!(names(&expected[..], expected).unwrap());
        assert!(!names(&b"/home/op/.local/share/archon2"[..], expected).unwrap());
        assert!(!names(&b"/home/op/.local/share"[..], expected).unwrap());
        let mut endless = Endless(0);
        assert!(!names(&mut endless, expected).unwrap());
        assert_eq!(
            endless.0,
            expected.len() + 1,
            "an unrelated marker is not read whole"
        );

        let data = tempfile::tempdir().unwrap();
        let owner = data.path().canonicalize().unwrap();
        assert_eq!(marker_names(&owner, &owner).unwrap(), None, "no marker");
        std::fs::create_dir(owner.join(MARKER)).unwrap();
        assert_eq!(marker_names(&owner, &owner).unwrap(), None, "no file");
        std::fs::remove_dir(owner.join(MARKER)).unwrap();
        let mut long = owner.as_os_str().as_bytes().to_vec();
        std::fs::write(owner.join(MARKER), &long).unwrap();
        assert_eq!(marker_names(&owner, &owner).unwrap(), Some(true));
        long.resize(1 << 16, b'x');
        std::fs::write(owner.join(MARKER), &long).unwrap();
        assert_eq!(marker_names(&owner, &owner).unwrap(), Some(false));
    }

    #[test]
    fn the_updater_kept_for_this_data_is_found_as_one_shell_word() {
        let data = tempfile::tempdir().unwrap();
        // A space: the word must be quoted to be run as it is printed.
        let owner = data.path().canonicalize().unwrap().join("my data");
        std::fs::create_dir(&owner).unwrap();
        assert_eq!(kept_updater(&owner).unwrap(), None, "nothing kept");
        let exe = kept_at(&owner);
        assert_eq!(kept_updater(&owner).unwrap(), None, "a claim, no copy");
        std::fs::write(&exe, "").unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let foreign = root(&owner).join("1.9.0");
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(foreign.join("archon"), "").unwrap();
        mark(&foreign, elsewhere.path());
        let found = kept_updater(&owner).unwrap().expect("one is kept");
        assert_eq!(found, shell_word(&exe), "only the one kept for this data");
        assert!(
            found.starts_with('\'') && found.ends_with("/my data/update-worker/1.7.0/archon'"),
            "{found}"
        );
        let newer = root(&owner).join("1.8.0");
        std::fs::create_dir(&newer).unwrap();
        std::fs::write(newer.join("archon"), "").unwrap();
        mark(&newer, &owner);
        let found = kept_updater(&owner).unwrap().unwrap();
        assert!(found.ends_with("/1.8.0/archon'"), "{found}");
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
