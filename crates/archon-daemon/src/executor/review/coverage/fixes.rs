use std::collections::BTreeSet;
use std::path::Path;

use archon_core::error::ArchonError;

use crate::worktree::{daemon_git::DaemonGit, git, stack::is_commit_id};

/// Fix trailers are evidence only for commits whose changed paths are still at
/// the fixed revision. A subsequent edit on those paths needs an explicit disposition.
pub(super) fn retained(
    dir: &Path,
    after: &str,
    head: &str,
) -> Result<BTreeSet<String>, ArchonError> {
    assert!(is_commit_id(after) && is_commit_id(head));
    assert_ne!(after, head, "fix evidence is from a later revision");
    let range = format!("{after}..{head}");
    let log = git(
        dir,
        &[
            "log",
            "--no-merges",
            "--ancestry-path",
            "--format=%x00%H%n%(trailers:key=Review-Fix,valueonly,unfold,separator=%x0a)",
            &range,
            "--",
        ],
    )?;
    let mut net = None;
    let mut fixes = BTreeSet::new();
    for entry in log.split('\0').map(str::trim).filter(|e| !e.is_empty()) {
        let mut lines = entry.lines();
        let commit = lines.next().expect("each log entry has a commit");
        assert!(is_commit_id(commit), "git emits full fix commit IDs");
        let mut ids = lines.map(str::trim).filter(|id| !id.is_empty()).peekable();
        if ids.peek().is_none() {
            continue;
        }
        let changed = paths(dir, &format!("{commit}^"), commit)?;
        let overwritten = paths(dir, commit, head)?;
        if net.is_none() {
            net = Some(paths(dir, after, head)?);
        }
        if changed.is_empty()
            || !changed.is_disjoint(&overwritten)
            || !changed.is_subset(net.as_ref().expect("net paths were read"))
        {
            continue;
        }
        fixes.extend(ids.map(str::to_owned));
    }
    Ok(fixes)
}

fn paths(dir: &Path, from: &str, to: &str) -> Result<BTreeSet<Vec<u8>>, ArchonError> {
    let diff = DaemonGit::sealed_in(dir).args([
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        from,
        to,
        "--",
    ]);
    let ran = diff.output()?;
    if !ran.status.success() {
        return Err(ran.failure());
    }
    let output = ran.stdout;
    assert!(output.is_empty() || output.ends_with(&[0]));
    Ok(output
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}
