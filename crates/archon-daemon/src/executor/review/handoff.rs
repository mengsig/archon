use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::id::ReportId;
use rustix::fs::{Mode, OFlags, mkdirat, open, openat, renameat, unlinkat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const INLINE_BYTES: usize = 2_048;
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The inline list or a worktree-relative link to the complete list.
pub(super) fn findings(workspace: &Path, list: &[(&str, &str)]) -> Result<String, ArchonError> {
    let (prompt, file) = prepare(list);
    if let Some(file) = file {
        file.install(workspace)?;
    }
    Ok(prompt)
}

pub(super) fn prepare(list: &[(&str, &str)]) -> (String, Option<FindingsFile>) {
    assert!(!list.is_empty());
    assert!(
        list.iter()
            .all(|(id, text)| !id.is_empty() && !text.is_empty())
    );
    let mut text = String::new();
    for (id, description) in list {
        writeln!(&mut text, "- {id}: {description}").expect("writing to a String");
    }
    if text.len() <= INLINE_BYTES {
        return (text, None);
    }
    let file = FindingsFile { text };
    let name = file.name();
    let prompt = format!(
        "Read all finding IDs and descriptions in `.archon/reports/{name}` in the shared worktree. \
         Cite that file in the reviewer prompt so the reviewer can read the full list."
    );
    (prompt, Some(file))
}

/// A large handoff reserved with its objective and installed before sending it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::executor) struct FindingsFile {
    text: String,
}

impl FindingsFile {
    pub(in crate::executor) fn install(&self, workspace: &Path) -> Result<(), ArchonError> {
        assert!(self.text.len() > INLINE_BYTES, "a short list is inline");
        write_report(workspace, &self.name(), &self.text)
            .map_err(|e| ArchonError::io("writing the complete review finding list", e))
    }

    fn name(&self) -> String {
        format!("review-findings-{}.txt", digest(&self.text))
    }
}

pub(super) fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Write `text` to `.archon/reports/<name>` in `workspace` whole or not at all:
/// a reader never sees part of it, and concurrent writers of one name agree.
pub(in crate::executor) fn write_report(
    workspace: &Path,
    name: &str,
    text: &str,
) -> io::Result<()> {
    assert!(workspace.is_absolute());
    assert!(!text.is_empty() && !name.is_empty() && !name.contains('/'));
    let worktree = open(workspace, DIRECTORY, Mode::empty())?;
    let archon = subdirectory(&File::from(worktree), ".archon")?;
    let reports = subdirectory(&archon, "reports")?;
    let temporary = format!(".{name}-{}", ReportId::new());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
    let mut file = File::from(openat(
        &reports,
        temporary.as_str(),
        flags,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = file.write_all(text.as_bytes()).and_then(|()| {
        renameat(&reports, temporary.as_str(), &reports, name).map_err(io::Error::from)
    });
    if result.is_err()
        && let Err(error) = unlinkat(&reports, temporary.as_str(), rustix::fs::AtFlags::empty())
    {
        tracing::warn!(%error, %temporary, "could not remove an incomplete report file");
    }
    result
}

/// Read `.archon/reports/<name>` in `workspace` as [`write_report`] leaves it:
/// through the same directories, following no link at its end, from a regular
/// file of at most `limit` bytes.
pub(in crate::executor) fn read_report(
    workspace: &Path,
    name: &str,
    limit: usize,
) -> io::Result<String> {
    assert!(workspace.is_absolute());
    assert!(!name.is_empty() && !name.contains('/'));
    let worktree = File::from(open(workspace, DIRECTORY, Mode::empty())?);
    let archon = File::from(openat(&worktree, ".archon", DIRECTORY, Mode::empty())?);
    let reports = File::from(openat(&archon, "reports", DIRECTORY, Mode::empty())?);
    // Non-blocking, so a FIFO planted under the name is refused, not waited on.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(openat(&reports, name, flags, Mode::empty())?);
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    let bound = u64::try_from(limit).expect("a limit fits a file size");
    if metadata.len() > bound {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "larger than expected",
        ));
    }
    let size = usize::try_from(metadata.len()).expect("bounded by a usize");
    let mut held = Vec::with_capacity(size);
    // One byte past the bound shows a file that grew after its size was read.
    file.take(bound + 1).read_to_end(&mut held)?;
    if held.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "larger than expected",
        ));
    }
    String::from_utf8(held).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn subdirectory(parent: &File, name: &str) -> io::Result<File> {
    assert!(!name.is_empty() && !name.contains('/'));
    match mkdirat(parent, name, Mode::RWXU) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(File::from(openat(parent, name, DIRECTORY, Mode::empty())?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn a_report_is_read_only_from_a_regular_file_within_its_bound() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        write_report(root, "kept.txt", "the request").unwrap();
        assert_eq!(read_report(root, "kept.txt", 11).unwrap(), "the request");
        let longer = read_report(root, "kept.txt", 10).unwrap_err();
        assert_eq!(longer.kind(), io::ErrorKind::InvalidData, "{longer}");
        let reports = root.join(".archon/reports");
        let outside = root.join("outside.txt");
        std::fs::write(&outside, "elsewhere").unwrap();
        std::os::unix::fs::symlink(&outside, reports.join("link.txt")).unwrap();
        assert!(
            read_report(root, "link.txt", 64).is_err(),
            "no link followed"
        );
        std::fs::create_dir(reports.join("dir.txt")).unwrap();
        assert!(read_report(root, "dir.txt", 64).is_err(), "a directory");
        let fifo = rustix::fs::FileType::Fifo;
        let mode = Mode::RUSR | Mode::WUSR;
        rustix::fs::mknodat(rustix::fs::CWD, &reports.join("pipe.txt"), fifo, mode, 0).unwrap();
        let pipe = read_report(root, "pipe.txt", 64).unwrap_err();
        assert_eq!(pipe.kind(), io::ErrorKind::InvalidData, "never waited on");
        std::fs::rename(&reports, root.join("moved")).unwrap();
        std::os::unix::fs::symlink(root.join("moved"), &reports).unwrap();
        assert!(
            read_report(root, "kept.txt", 64).is_err(),
            "nor a linked directory"
        );
    }

    #[test]
    fn concurrent_publication_leaves_one_complete_file_per_list() {
        let workspace = tempfile::tempdir().unwrap();
        let (result, received) = mpsc::channel();
        let publishers: Vec<_> = ['a', 'b', 'a', 'b']
            .into_iter()
            .map(|label| {
                let path = workspace.path().to_owned();
                let result = result.clone();
                std::thread::spawn(move || {
                    let description = label.to_string().repeat(INLINE_BYTES);
                    let prompt = findings(&path, &[("agt_test:1", &description)]).unwrap();
                    let relative = prompt.split('`').nth(1).expect("the linked list");
                    let full = std::fs::read_to_string(path.join(relative)).unwrap();
                    result.send((description, full)).unwrap();
                })
            })
            .collect();
        for _ in 0..publishers.len() {
            let (description, full) = received
                .recv_timeout(Duration::from_secs(5))
                .expect("bounded concurrent writes");
            assert_eq!(full, format!("- agt_test:1: {description}\n"));
        }
        for publisher in publishers {
            publisher.join().unwrap();
        }
        assert_eq!(
            workspace
                .path()
                .join(".archon/reports")
                .read_dir()
                .unwrap()
                .count(),
            2
        );
    }
}
