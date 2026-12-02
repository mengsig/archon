//! An `onto` item whose pull request left GitHub's open state before its
//! change shipped. Merged, the change still counts: it is merged over where
//! the base now holds that pull request's head and delivered in a pull
//! request of its own, from the run branch into the merged one's base.
//! Closed unmerged, the delivery stops with a blocker. Nothing is forced and
//! the merged pull request is never pushed to; the run branch keeps every
//! commit.
//!
//! As in `super::remote`, an inner `Err(String)` is a refusal no retry
//! changes; the outer error is a failure worth trying again.

use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::pull_request::OntoPullRequest;
use archon_core::repo::Repo;

use super::super::gh;
use super::super::repo_identity::{self, RepoIdentity};
use crate::context::DaemonContext;
use crate::worktree::daemon_git::DaemonGit;
use crate::worktree::landed;
use crate::worktree::shadow::Shadow;
use crate::worktree::stack::{self, Identity, Merge};

/// Where `onto`'s pull request stands on GitHub now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Destination {
    Open,
    Merged,
    /// Closed without being merged.
    Closed,
}

/// Where `onto`'s pull request stands now, as GitHub shows it; `Err` when only
/// the operator can let Archon read it.
pub(super) async fn destination(
    ctx: &DaemonContext,
    repo: &Repo,
    onto: &OntoPullRequest,
) -> Result<Result<Destination, String>, ArchonError> {
    assert!(!onto.review_only, "a review item delivers nothing");
    let url = onto.pr.url();
    let viewed = match gh::view_headed(&ctx.config.github.binary, repo, &url).await {
        Ok(viewed) => viewed,
        Err(ArchonError::Invalid(blocked)) => return Ok(Err(blocked)),
        Err(error) => return Err(error),
    };
    assert_eq!(viewed.pr.identity(), onto.pr, "checked by view_headed");
    let state = match viewed.pr.state.as_str() {
        "OPEN" => Destination::Open,
        "MERGED" => Destination::Merged,
        "CLOSED" => Destination::Closed,
        other => {
            return Err(ArchonError::Protocol(format!(
                "GitHub gave {url} the unknown state {other:?}"
            )));
        }
    };
    Ok(Ok(state))
}

/// Why the change is not delivered: `onto`'s pull request was closed unmerged.
pub(super) fn closed(onto: &OntoPullRequest, branch: &str) -> String {
    assert!(!branch.is_empty(), "a run has a branch");
    format!(
        "BLOCKED: {} was closed without being merged before this change shipped, so there is \
         no pull request to deliver it into and nothing was pushed. Its commits stay on `{branch}`. \
         Reopen {} and retry the item, or queue the work again without `onto`",
        onto.pr.url(),
        onto.pr.url()
    )
}

/// What the pull request body says of a change first meant for `onto`.
pub(super) fn note(onto: &OntoPullRequest) -> String {
    assert!(!onto.review_only, "a review item delivers nothing");
    format!(
        "Rerouted: this change was queued to go into {} (head `{}`), which merged into `{}` \
         before it shipped, so it is delivered here as a pull request of its own.",
        onto.pr.url(),
        onto.head_ref,
        onto.base_ref
    )
}

/// The commit to deliver for the `checked` head of `branch`, whose `onto` pull
/// request merged: `checked` when `origin`'s base holds that pull request's
/// frozen head, else a merge of `checked` over where the base holds its change
/// (a squash or rebase), or over the base's head. A merge pushed by an earlier
/// try is taken again. `Err` names the files that conflict.
pub(super) async fn merged_over(
    ctx: &DaemonContext,
    repo: &Repo,
    (branch, checked): (&str, &str),
    onto: &OntoPullRequest,
) -> Result<Result<String, String>, ArchonError> {
    assert!(stack::is_commit_id(checked), "the checked commit");
    assert!(stack::is_commit_id(&onto.head_sha), "frozen at enqueue");
    let identity = RepoIdentity::merger(repo_identity::of(ctx, repo).await?.as_ref());
    let (data_dir, path) = (ctx.paths.data_dir.clone(), repo.path.clone());
    let (branch, checked, onto) = (branch.to_owned(), checked.to_owned(), onto.clone());
    tokio::task::spawn_blocking(move || {
        let shadow = Shadow::of(&data_dir, &path)?;
        if let Some(pushed) = pushed_merge(&shadow, &path, &branch, &checked)? {
            return Ok(Ok(pushed));
        }
        let base = super::super::landed::base_head(&shadow, &path, true, &onto.base_ref)?;
        merge_now(
            &shadow,
            &path,
            (&branch, &checked),
            (&onto, &base),
            &identity,
        )
    })
    .await
    .map_err(|e| ArchonError::io("the reroute merge task", std::io::Error::other(e)))?
}

/// [`merged_over`] against `origin`'s `base` head, blocking. The merge commit is
/// written but no branch moves: the push of it moves `origin`'s run branch.
fn merge_now(
    shadow: &Shadow,
    repo: &Path,
    (branch, checked): (&str, &str),
    (onto, base): (&OntoPullRequest, &str),
    identity: &Identity,
) -> Result<Result<String, String>, ArchonError> {
    assert_eq!(
        stack::sha(repo, branch)?,
        checked,
        "the run branch is at the checked commit"
    );
    let dep = onto.head_sha.as_str();
    if stack::contains(repo, dep, base)? {
        // A merge commit or fast-forward: the base holds the head itself.
        return Ok(Ok(checked.to_owned()));
    }
    let merge = match landed::find(shadow, repo, dep, base)? {
        Some(landing) => landed::merge(shadow, repo, branch, (dep, &[], &landing), identity)?,
        None => stack::merge(shadow, repo, branch, base, identity)?,
    };
    match merge {
        Merge::Contained => Ok(Ok(checked.to_owned())),
        Merge::Merged { from, to } => {
            assert_eq!(from, checked, "merged over the checked commit");
            assert!(
                stack::contains(repo, checked, &to)?,
                "the merge keeps every commit"
            );
            Ok(Ok(to))
        }
        Merge::Conflict(files) => Ok(Err(conflict(onto, branch, &files))),
    }
}

/// A merge of `checked` an earlier try pushed to `origin`'s `branch`: a commit
/// with two parents, the first `checked`. `None` when there is none.
fn pushed_merge(
    shadow: &Shadow,
    repo: &Path,
    branch: &str,
    checked: &str,
) -> Result<Option<String>, ArchonError> {
    let Some(url) = stack::origin_url(repo)? else {
        return Ok(None);
    };
    let Some(head) = stack::remote_head(shadow, &url, branch)? else {
        return Ok(None);
    };
    if head == checked {
        return Ok(None);
    }
    stack::fetch(shadow, repo, branch, &head)?;
    let ran = DaemonGit::sealed_in(repo)
        .args(["rev-list", "--parents", "-n", "1", &head])
        .output()?;
    if !ran.status.success() {
        return Err(ran.failure());
    }
    let listed = String::from_utf8_lossy(&ran.stdout).into_owned();
    let ids: Vec<&str> = listed.split_whitespace().collect();
    assert_eq!(
        ids.first().copied(),
        Some(head.as_str()),
        "rev-list names the commit first"
    );
    Ok((ids.len() == 3 && ids[1] == checked).then_some(head))
}

/// Why the change is not delivered: merging it over the merged pull request's
/// base conflicts.
fn conflict(onto: &OntoPullRequest, branch: &str, files: &str) -> String {
    assert!(!files.is_empty(), "a conflict names its files");
    format!(
        "BLOCKED: {} merged into `{}` before this change shipped, and merging `{branch}` over \
         `{}` conflicts in:\n{files}\nNothing was pushed and the commits stay on `{branch}`. \
         Merge `origin/{}` into `{branch}` by hand and resolve it, then retry the item; or \
         queue the work again without `onto`",
        onto.pr.url(),
        onto.base_ref,
        onto.base_ref,
        onto.base_ref
    )
}
