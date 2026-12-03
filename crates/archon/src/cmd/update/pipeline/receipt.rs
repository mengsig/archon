//! What the updater a command started reports to that command alone: the
//! job it drove, as it ended, whatever job later replaces the shared record.

use std::fs::File;
use std::io::{self, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use anyhow::Context as _;
use archon_core::update_progress::Phase;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use tempfile::TempPath;

use super::state::State;

const PREFIX: &str = ".update-receipt-";

/// An empty receipt in `data` for the updater this command starts; removed
/// once this command no longer waits for it.
pub(super) fn create(data: &Path) -> anyhow::Result<TempPath> {
    assert!(data.is_absolute(), "the data directory is resolved");
    let receipt = tempfile::Builder::new()
        .prefix(PREFIX)
        .tempfile_in(data)
        .with_context(|| format!("creating an update receipt in {}", data.display()))?
        .into_temp_path();
    check_place(data, &receipt)?;
    Ok(receipt)
}

/// The job the updater reported in `receipt`; `None` when it ended before
/// it reported one.
pub(super) fn read(receipt: &Path) -> anyhow::Result<Option<State>> {
    let bytes = std::fs::read(receipt).with_context(|| format!("reading {}", receipt.display()))?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let job: State = serde_json::from_slice(&bytes)
        .with_context(|| format!("reading the job in {}", receipt.display()))?;
    assert!(
        job.progress.phase == Phase::Done || job.progress.error.is_some(),
        "an updater reports only a job that ended"
    );
    Ok(Some(job))
}

/// Report `job`, as it ended, to the command that started this updater. A
/// command that stopped following removed its receipt; nobody is told then.
pub(super) fn write(data: &Path, receipt: &Path, job: &State) -> anyhow::Result<()> {
    check_place(data, receipt)?;
    assert!(
        job.progress.phase == Phase::Done || job.progress.error.is_some(),
        "only a job that ended is reported"
    );
    let bytes = serde_json::to_vec(job)?;
    let Some(mut file) = open_made(receipt)? else {
        return Ok(());
    };
    file.set_len(0)
        .and_then(|()| file.write_all(&bytes))
        .with_context(|| format!("writing {}", receipt.display()))
}

/// `receipt` opened to write, only while it is the lone, private file its
/// command made: never through a link. `None` once that command removed it.
fn open_made(receipt: &Path) -> anyhow::Result<Option<File>> {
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
        meta.file_type().is_file() && meta.nlink() == 1 && meta.uid() == owner,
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

    #[test]
    fn a_receipt_carries_the_job_its_updater_ended_and_nothing_before() {
        let data = tempfile::tempdir().unwrap();
        let receipt = create(data.path()).unwrap();
        assert!(read(&receipt).unwrap().is_none(), "nothing reported yet");
        let job = ended(data.path());
        write(data.path(), &receipt, &job).unwrap();
        let reported = read(&receipt).unwrap().expect("the job was reported");
        assert_eq!(reported.progress, job.progress);

        let path = receipt.to_path_buf();
        drop(receipt);
        write(data.path(), &path, &job).unwrap();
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
        let receipt = create(data.path()).unwrap();
        std::fs::remove_file(&receipt).unwrap();
        std::os::unix::fs::symlink(&sentinel, &receipt).unwrap();
        let refused = write(data.path(), &receipt, &job).unwrap_err();
        assert!(format!("{refused:#}").contains("opening"), "{refused:#}");

        std::fs::remove_file(&receipt).unwrap();
        std::fs::hard_link(&sentinel, &receipt).unwrap();
        let refused = write(data.path(), &receipt, &job).unwrap_err().to_string();
        assert!(refused.contains("is not the private receipt"), "{refused}");
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "kept");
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
            let refused = write(data.path(), &receipt, &job).unwrap_err().to_string();
            assert!(refused.contains("is no update receipt"), "{refused}");
        }
        assert!(
            !data.path().join("update-state.json").exists(),
            "the record is never written as a receipt"
        );
    }
}
