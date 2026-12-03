use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use archon_core::error::ArchonError;

use crate::worktree::{daemon_git::DaemonGit, git, is_ancestor, stack::is_commit_id};

pub(super) type FixPaths = BTreeMap<String, BTreeSet<Vec<u8>>>;

/// Look for trailers in the reviewed delta and verify their paths through delivery.
pub(super) fn retained(
    dir: &Path,
    (after, reviewed, delivered): (&str, &str, &str),
) -> Result<FixPaths, ArchonError> {
    assert!(is_commit_id(after) && is_commit_id(reviewed) && is_commit_id(delivered));
    assert_ne!(after, reviewed, "fix evidence is from a later revision");
    let range = format!("{after}..{reviewed}");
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
    let mut fixes = FixPaths::new();
    for entry in log.split('\0').map(str::trim).filter(|e| !e.is_empty()) {
        let mut lines = entry.lines();
        let commit = lines.next().expect("each log entry has a commit");
        assert!(is_commit_id(commit), "git emits full fix commit IDs");
        let mut ids = lines.map(str::trim).filter(|id| !id.is_empty()).peekable();
        if ids.peek().is_none() {
            continue;
        }
        let changed = paths(dir, &format!("{commit}^"), commit)?;
        let overwritten = if commit == delivered {
            BTreeSet::new()
        } else {
            edited_paths(dir, commit, delivered)?
        };
        if net.is_none() {
            net = Some(paths(dir, after, delivered)?);
        }
        if changed.is_empty()
            || !changed.is_disjoint(&overwritten)
            || !changed.is_subset(net.as_ref().expect("net paths were read"))
        {
            continue;
        }
        for id in ids {
            fixes
                .entry(id.to_owned())
                .or_default()
                .extend(changed.iter().cloned());
        }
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
    read_paths(diff)
}

/// Any path touched after the fix, including edits whose final tree restores it.
fn edited_paths(dir: &Path, after: &str, head: &str) -> Result<BTreeSet<Vec<u8>>, ArchonError> {
    assert!(is_commit_id(after) && is_commit_id(head));
    assert_ne!(after, head, "later edits follow the reviewed revision");
    let range = format!("{after}..{head}");
    let log = DaemonGit::sealed_in(dir).args([
        "log",
        "--full-history",
        "--ancestry-path",
        "--no-merges",
        "--format=",
        "--name-only",
        "-z",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        &range,
        "--",
    ]);
    let mut edited = read_paths(log)?;
    let merges = git(
        dir,
        &[
            "rev-list",
            "--ancestry-path",
            "--merges",
            "--parents",
            &range,
            "--",
        ],
    )?;
    for line in merges.lines() {
        edited.extend(merge_edits(dir, line, after)?);
    }
    Ok(edited)
}

fn merge_edits(dir: &Path, line: &str, after: &str) -> Result<BTreeSet<Vec<u8>>, ArchonError> {
    let mut commits = line.split_ascii_whitespace();
    let merge = commits.next().expect("rev-list gives the merge commit");
    assert!(is_commit_id(merge));
    for parent in commits {
        assert!(is_commit_id(parent));
        // A merge that imports the fix unchanged has no edit relative to this parent.
        if is_ancestor(dir, after, parent)? {
            return paths(dir, parent, merge);
        }
    }
    Err(ArchonError::Corrupt(format!(
        "merge {merge} has no parent on the fix's ancestry from {after}"
    )))
}

fn read_paths(command: DaemonGit) -> Result<BTreeSet<Vec<u8>>, ArchonError> {
    let ran = command.output()?;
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
