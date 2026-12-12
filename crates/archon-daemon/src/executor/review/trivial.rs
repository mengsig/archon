use std::collections::BTreeSet;
use std::path::Path;

use archon_core::error::ArchonError;
use archon_pipeline::review::Verdict;

use super::{History, Read};
use crate::worktree;

/// A commit made after a review must be inside another reviewer's verified diff.
pub(super) fn pending(
    workspace: &Path,
    head: &str,
    reads: &[Read],
    verifies: impl Fn(&Verdict) -> bool,
) -> Result<Vec<String>, ArchonError> {
    assert!(workspace.is_absolute());
    assert!(super::is_commit_id(head));
    let mut history = History::new(workspace);
    let mut pending = BTreeSet::new();
    for (author, report) in reads {
        for commit in &report.trivial_commits {
            let Some(commit) = worktree::commit_id(workspace, commit)? else {
                continue;
            };
            if !history.holds(&commit, head)? {
                continue;
            }
            if !verified(&mut history, &commit, head, author, reads, &verifies)? {
                pending.insert(commit);
            }
        }
    }
    Ok(pending.into_iter().collect())
}

fn verified(
    history: &mut History<'_>,
    commit: &str,
    head: &str,
    author: &str,
    reads: &[Read],
    verifies: &impl Fn(&Verdict) -> bool,
) -> Result<bool, ArchonError> {
    assert!(!author.is_empty());
    assert!(super::is_commit_id(commit));
    for (reviewer, verdict) in reads {
        if reviewer == author || !verifies(verdict) || verdict.coverage_error.is_some() {
            continue;
        }
        if !history.holds(commit, &verdict.head)? || !history.holds(&verdict.head, head)? {
            continue;
        }
        if let Some(base) = &verdict.base
            && (!history.holds(base, commit)? || history.holds(commit, base)?)
        {
            continue;
        }
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn refused_verification(
    workspace: &Path,
    head: &str,
    reads: &[Read],
) -> Result<Option<String>, ArchonError> {
    if !reads.iter().any(|(_, verdict)| verdict.refused_pass()) {
        return Ok(None);
    }
    let pending = pending(workspace, head, reads, |verdict| {
        verdict.pass && !verdict.policy_refused
    })?;
    Ok((!pending.is_empty()).then(|| {
        format!(
            "Reviewer policy withheld verification of trivial commits: {}",
            pending.join(", ")
        )
    }))
}
