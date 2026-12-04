//! A note an earlier build froze as plain text, without the request it was
//! cut from. Only its own framing says which file it points at, so that file
//! is checked before the note is sent: it must be this run's own report file
//! and hold the very bytes the note omits. It is written again while the
//! item's request is still that one; otherwise the child stays pending.

use std::path::{Path, PathBuf};

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::queue::QueueItem;
use archon_core::run::StageRun;
use archon_pipeline::child_brief::{self, Pointer};

use super::{DIGEST_HEX, digest, request_path, whole_request_at};
use crate::context::DaemonContext;
use crate::executor::{review, stage_note};

/// Check that plain `note`, frozen for `child` of `stage`, points at a file
/// holding the request it omits, writing it again from `item` while that is
/// the item's request; otherwise the child stays pending, shown by `get_stage`.
pub(super) async fn check_pointer(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    stage: &StageRun,
    (item, workspace): (&QueueItem, &Path),
    note: &str,
) -> Result<(), ArchonError> {
    assert!(!note.trim().is_empty(), "a frozen note says something");
    let Some(pointer) = child_brief::pointer(note) else {
        return Ok(());
    };
    assert!(!pointer.file.contains('\n'), "a pointer is one line");
    if let Some((path, named)) = pointed_report(workspace, &item.id, &pointer) {
        let name = path.file_name().and_then(|name| name.to_str());
        let name = name.expect("a report file is named in UTF-8");
        let length = pointer.shown.len() + pointer.omitted;
        match review::read_report(workspace, name, length) {
            Ok(held) if is_pointed_request(&held, &pointer, &named) => return Ok(()),
            Ok(_) => tracing::warn!(%child, "a frozen note's request file holds other bytes"),
            Err(error) => tracing::warn!(%child, %error, "a frozen note's request file not read"),
        }
        // Written again only from the very bytes the note was cut from.
        if is_pointed_request(&item.brief, &pointer, &named) {
            let written = whole_request_at(ctx, stage, item, workspace).await?;
            if written == pointer.file {
                return Ok(());
            }
        }
    }
    let file = pointer.file;
    let text = format!(
        "Archon has not sent child {child} its item's request: the note an earlier build \
         froze for it names {file}, which does not hold the request the note omits, and the \
         item's request is no longer that one. Give the child the request yourself."
    );
    let purpose = format!("request-missing:{child}");
    stage_note::warn(&mut *ctx.store.lock().await, &stage.id, &purpose, &text)?;
    Err(ArchonError::Unavailable(format!(
        "child {child}'s frozen note names {file}, which does not hold its request"
    )))
}

/// The report file of `item` in `workspace` that `pointer` names and the
/// digest in its name, derived from the workspace and never read from the
/// note; `None` when the note names any other path.
fn pointed_report(
    workspace: &Path,
    item: &QueueItemId,
    pointer: &Pointer<'_>,
) -> Option<(PathBuf, String)> {
    assert!(workspace.is_absolute(), "a run's workspace is absolute");
    // A path with a control character is written quoted.
    let unquoted = pointer.file.strip_suffix('"').unwrap_or(pointer.file);
    let stem = unquoted.strip_suffix(".txt")?;
    let named = stem.get(stem.len().checked_sub(DIGEST_HEX)?..)?;
    if !named
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let path = request_path(workspace, item, named);
    let written = child_brief::one_line(&path.display().to_string());
    (written == pointer.file).then(|| (path, named.to_owned()))
}

/// Whether `text` is the request `pointer`'s note was cut from, whose file is
/// named by the digest `named`.
fn is_pointed_request(text: &str, pointer: &Pointer<'_>, named: &str) -> bool {
    assert_eq!(named.len(), DIGEST_HEX, "a request's digest names it");
    assert!(pointer.omitted > 0, "a pointer omits some bytes");
    let omitted = text.strip_prefix(pointer.shown);
    omitted.is_some_and(|omitted| omitted.len() == pointer.omitted) && digest(text) == named
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_pipeline::child_brief::{
        CHILD_BRIEF_LIMIT, ReviewerOrder, child_brief_note, one_line,
    };

    #[test]
    fn a_pointer_is_checked_only_at_its_runs_own_report_file() {
        let item = QueueItemId::new();
        let brief = format!("{}tail", "a".repeat(CHILD_BRIEF_LIMIT));
        let named = digest(&brief);
        for workspace in ["/w/run", "/w/ru\nn \"x\""] {
            let workspace = Path::new(workspace);
            let path = request_path(workspace, &item, &named);
            let line = one_line(&path.display().to_string());
            let note = child_brief_note(
                item.as_str(),
                &brief,
                Some(ReviewerOrder::BeforeProbes),
                &line,
            );
            let pointer = child_brief::pointer(&note).expect("a cut note");
            let report = pointed_report(workspace, &item, &pointer);
            assert_eq!(report, Some((path, named.clone())), "{line}");
            let elsewhere = pointed_report(Path::new("/w/other"), &item, &pointer);
            assert_eq!(elsewhere, None, "another workspace's file");
            let another = pointed_report(workspace, &QueueItemId::new(), &pointer);
            assert_eq!(another, None, "another item's file");
        }
        let unnamed = "/w/run/.archon/reports/r.txt";
        for file in ["/etc/passwd", unnamed, ".txt", "é.txt", "ééééééééa.txt"] {
            let note = child_brief_note(item.as_str(), &brief, None, file);
            let pointer = child_brief::pointer(&note).expect("a cut note");
            let report = pointed_report(Path::new("/w/run"), &item, &pointer);
            assert_eq!(report, None, "{file} is no request file of the run");
        }
    }

    #[test]
    fn only_the_bytes_a_note_was_cut_from_are_its_request() {
        let brief = format!("{}tail", "a".repeat(CHILD_BRIEF_LIMIT));
        let named = digest(&brief);
        let note = child_brief_note("qi_1", &brief, None, "/w/r.txt");
        let pointer = child_brief::pointer(&note).expect("a cut note");
        assert!(is_pointed_request(&brief, &pointer, &named));
        // The same shown part and length, yet other bytes than its file's name.
        let same_length = format!("{}liat", "a".repeat(CHILD_BRIEF_LIMIT));
        assert!(!is_pointed_request(&same_length, &pointer, &named));
        for other in [format!("{brief}!"), format!("b{brief}"), String::new()] {
            for named in [&named, &digest(&other)] {
                let is_request = is_pointed_request(&other, &pointer, named);
                assert!(!is_request, "{} bytes named {named}", other.len());
            }
        }
        assert!(!is_pointed_request(
            &brief,
            &pointer,
            &"0".repeat(DIGEST_HEX)
        ));
    }
}
