//! What the updater a command started reports to that command alone: the
//! job it drove, as it ended, whatever job later replaces the shared record.

use std::fs::{File, Metadata};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use anyhow::Context as _;
use archon_core::update_progress::Phase;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use tempfile::NamedTempFile;

use super::state::State;

const PREFIX: &str = ".update-receipt-";

/// A receipt's own file, by device and inode: its updater writes no other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileId {
    pub dev: u64,
    pub ino: u64,
}

impl FileId {
    fn of(meta: &Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
}

/// An empty receipt in `data` for the updater this command starts, held open
/// to read back; removed once this command no longer waits for it.
pub(super) fn create(data: &Path) -> anyhow::Result<(NamedTempFile, FileId)> {
    assert!(data.is_absolute(), "the data directory is resolved");
    let receipt = tempfile::Builder::new()
        .prefix(PREFIX)
        .tempfile_in(data)
        .with_context(|| format!("creating an update receipt in {}", data.display()))?;
    check_place(data, receipt.path())?;
    let meta = receipt
        .as_file()
        .metadata()
        .with_context(|| format!("inspecting {}", receipt.path().display()))?;
    assert!(
        meta.is_file() && meta.len() == 0,
        "a new receipt is an empty file"
    );
    Ok((receipt, FileId::of(&meta)))
}

/// The job the updater reported in `receipt`, read from the file this command
/// made, whatever lies at its path now; `None` before it reported one.
pub(super) fn read(receipt: &NamedTempFile) -> anyhow::Result<Option<State>> {
    let mut file = receipt.as_file();
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_to_end(&mut bytes))
        .with_context(|| format!("reading {}", receipt.path().display()))?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let job: State = serde_json::from_slice(&bytes)
        .with_context(|| format!("reading the job in {}", receipt.path().display()))?;
    assert!(
        job.progress.phase == Phase::Done || job.progress.error.is_some(),
        "an updater reports only a job that ended"
    );
    Ok(Some(job))
}

/// Report `job`, as it ended, to the command that started this updater. A
/// command that stopped following removed its receipt; nobody is told then.
pub(super) fn write(data: &Path, receipt: &Path, made: FileId, job: &State) -> anyhow::Result<()> {
    check_place(data, receipt)?;
    assert!(
        job.progress.phase == Phase::Done || job.progress.error.is_some(),
        "only a job that ended is reported"
    );
    let bytes = serde_json::to_vec(job)?;
    let Some(mut file) = open_made(receipt, made)? else {
        return Ok(());
    };
    file.set_len(0)
        .and_then(|()| file.write_all(&bytes))
        .with_context(|| format!("writing {}", receipt.display()))
}

/// `receipt` opened to write, only while it is the lone, private file `made`
/// by its command: never through a link. `None` once that command removed it.
fn open_made(receipt: &Path, made: FileId) -> anyhow::Result<Option<File>> {
    // Not blocking: a FIFO put in its place must not hold the updater open.
    let flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match rustix::fs::open(receipt, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(errno) => {
            return Err(io::Error::from(errno))
                .with_context(|| format!("opening {}", receipt.display()));
        }
    };
    let meta = file
        .metadata()
        .with_context(|| format!("inspecting {}", receipt.display()))?;
    let owner = rustix::process::geteuid().as_raw();
    anyhow::ensure!(
        meta.file_type().is_file()
            && meta.nlink() == 1
            && meta.uid() == owner
            && FileId::of(&meta) == made,
        "{} is not the private receipt a command made for this updater; it is left unwritten",
        receipt.display()
    );
    Ok(Some(file))
}

/// That `receipt` is one a command made in `data`, the private directory
/// whose update this is.
fn check_place(data: &Path, receipt: &Path) -> anyhow::Result<()> {
    let named = receipt
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(PREFIX));
    anyhow::ensure!(
        named && receipt.parent() == Some(data),
        "{} is no update receipt in {}",
        receipt.display(),
        data.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::UpdateArgs;

    fn ended(data: &Path) -> State {
        let archon = data.join("bin/archon");
        let mut job = State::open(data, archon, &UpdateArgs::everything(), true, "1.6.7").unwrap();
        job.progress.error = Some("the download failed".into());
        job
    }

    /// A FIFO at `path`, made by the system's `mkfifo`, as every Unix has one.
    fn make_fifo(path: &Path) {
        use std::os::unix::fs::FileTypeExt as _;
        let made = std::process::Command::new("mkfifo")
            .args(["-m", "600"])
            .arg(path)
            .status()
            .expect("running mkfifo");
        assert!(made.success(), "mkfifo {}: {made}", path.display());
        let kind = std::fs::symlink_metadata(path).unwrap().file_type();
        assert!(kind.is_fifo(), "{} is a FIFO", path.display());
    }

    #[test]
    fn a_receipt_carries_the_job_its_updater_ended_and_nothing_before() {
        let data = tempfile::tempdir().unwrap();
        let (receipt, made) = create(data.path()).unwrap();
        assert!(read(&receipt).unwrap().is_none(), "nothing reported yet");
        let job = ended(data.path());
        write(data.path(), receipt.path(), made, &job).unwrap();
        let reported = read(&receipt).unwrap().expect("the job was reported");
        assert_eq!(reported.progress, job.progress);

        let path = receipt.path().to_owned();
        drop(receipt);
        write(data.path(), &path, made, &job).unwrap();
        assert!(
            !path.exists(),
            "a receipt nobody waits for is not made again"
        );
    }

    #[test]
    fn a_receipt_replaced_by_a_link_is_never_written_through() {
        let data = tempfile::tempdir().unwrap();
        let job = ended(data.path());
        let sentinel = data.path().join("config.toml");
        std::fs::write(&sentinel, "kept").unwrap();
        let (receipt, made) = create(data.path()).unwrap();
        let path = receipt.path().to_owned();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&sentinel, &path).unwrap();
        let refused = write(data.path(), &path, made, &job).unwrap_err();
        assert!(format!("{refused:#}").contains("opening"), "{refused:#}");

        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&sentinel, &path).unwrap();
        let refused = write(data.path(), &path, made, &job)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("is not the private receipt"), "{refused}");
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "kept");
    }

    #[test]
    fn only_the_file_a_command_made_carries_its_receipt_both_ways() {
        let data = tempfile::tempdir().unwrap();
        let job = ended(data.path());
        let (receipt, made) = create(data.path()).unwrap();
        let path = receipt.path().to_owned();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "").unwrap();
        let refused = write(data.path(), &path, made, &job)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("is not the private receipt"), "{refused}");
        assert!(
            std::fs::read(&path).unwrap().is_empty(),
            "another file is left unwritten"
        );
        assert!(
            read(&receipt).unwrap().is_none(),
            "the command reads its own file"
        );

        std::fs::remove_file(&path).unwrap();
        make_fifo(&path);
        let refused = write(data.path(), &path, made, &job).unwrap_err();
        assert!(format!("{refused:#}").contains("opening"), "{refused:#}");
        assert!(
            read(&receipt).unwrap().is_none(),
            "a FIFO in its place is never read"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_command_reads_the_job_its_updater_reported_after_the_path_was_replaced() {
        let data = tempfile::tempdir().unwrap();
        let job = ended(data.path());
        let (receipt, made) = create(data.path()).unwrap();
        write(data.path(), receipt.path(), made, &job).unwrap();
        std::fs::remove_file(receipt.path()).unwrap();
        std::fs::write(receipt.path(), "{}").unwrap();
        let reported = read(&receipt).unwrap().expect("its own file was read");
        assert_eq!(reported.progress, job.progress);
    }

    #[test]
    fn only_a_receipt_in_the_data_directory_is_written() {
        let data = tempfile::tempdir().unwrap();
        let job = ended(data.path());
        let elsewhere = tempfile::tempdir().unwrap();
        for receipt in [
            elsewhere.path().join(format!("{PREFIX}x")),
            data.path().join("update-state.json"),
        ] {
            let made = FileId { dev: 0, ino: 0 };
            let refused = write(data.path(), &receipt, made, &job)
                .unwrap_err()
                .to_string();
            assert!(refused.contains("is no update receipt"), "{refused}");
        }
        assert!(
            !data.path().join("update-state.json").exists(),
            "the record is never written as a receipt"
        );
    }
}
