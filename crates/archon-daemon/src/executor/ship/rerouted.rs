//! An `onto` item whose pull request left GitHub's open state before its
//! change shipped. Merged at the head the item was queued onto, the change
//! still counts: it is merged over the base that pull request merged into, as
//! GitHub names it now, and delivered in a pull request of its own from the
//! run branch. Closed unmerged, merged at another head, or landed in a way no
//! tree or patch proves, the delivery stops with a blocker. Nothing is forced,
//! the merged pull request's branch is never pushed to, and the run branch
//! keeps every commit.
//!
//! As in `super::remote`, an inner `Err(String)` is a refusal no retry
//! changes; the outer error is a failure worth trying again.

use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::pull_request::OntoPullRequest;
use archon_core::repo::Repo;

use super::super::gh;
use super::super::repo_identity::{self, RepoIdentity};
use super::existing;
use crate::context::DaemonContext;
use crate::worktree::daemon_git::DaemonGit;
use crate::worktree::landed;
use crate::worktree::shadow::Shadow;
use crate::worktree::stack::{self, Identity};

/// Where `onto`'s pull request stands on GitHub now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Destination {
    Open,
    /// Merged into the branch `base`, at the head `head`.
    Merged {
        base: String,
        head: String,
    },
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
        "CLOSED" => Destination::Closed,
        "MERGED" => {
            let head = viewed.pr.head_ref_oid.ok_or_else(|| {
                ArchonError::Unavailable(format!("GitHub gave no head commit for {url}"))
            })?;
            assert!(stack::is_commit_id(&head), "checked by view_headed");
            let base = viewed.pr.base_ref_name;
            assert!(!base.is_empty(), "checked by view_headed");
            Destination::Merged { base, head }
        }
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

/// What the pull request says of a change first meant for `onto`, which
/// merged into `base`.
pub(super) fn note(onto: &OntoPullRequest, base: &str) -> String {
    assert!(!onto.review_only, "a review item delivers nothing");
    assert!(!base.is_empty(), "a merged pull request has a base");
    format!(
        "Rerouted: this change was queued to go into {} (head `{}`), which merged into `{base}` \
         before it shipped, so Archon merged it over `{base}`, with no conflict, and delivers it \
         here as a pull request of its own. Its checks and review ran before that merge.",
        onto.pr.url(),
        onto.head_ref,
    )
}

/// The commit to deliver for the `checked` head of `branch`, whose `onto` pull
/// request merged into `base` at `head`: `checked` merged over `origin`'s
/// `base`, where that holds the frozen head or a proven squash or rebase of
/// it. A merge an earlier try pushed is built on once proven the same.
pub(super) async fn merged_over(
    ctx: &DaemonContext,
    repo: &Repo,
    (branch, checked): (&str, &str),
    (onto, (base, head)): (&OntoPullRequest, (&str, &str)),
) -> Result<Result<String, String>, ArchonError> {
    assert!(stack::is_commit_id(checked), "the checked commit");
    assert!(stack::is_commit_id(&onto.head_sha), "frozen at enqueue");
    if head != onto.head_sha {
        return Ok(Err(moved(onto, branch, (base, head))));
    }
    let identity = RepoIdentity::merger(repo_identity::of(ctx, repo).await?.as_ref());
    let (data_dir, path) = (ctx.paths.data_dir.clone(), repo.path.clone());
    let at = (branch.to_owned(), checked.to_owned());
    let (onto, base) = (onto.clone(), base.to_owned());
    tokio::task::spawn_blocking(move || {
        let shadow = Shadow::of(&data_dir, &path)?;
        if let Some(refusal) = foreign_origin(&shadow, &path, &onto)? {
            return Ok(Err(refusal));
        }
        let base_head = super::super::landed::base_head(&shadow, &path, true, &base)?;
        let merging = Merging {
            shadow: &shadow,
            repo: &path,
            onto: &onto,
            base: (&base, &base_head),
        };
        merging.over(&at.0, &at.1, &identity)
    })
    .await
    .map_err(|e| ArchonError::io("the reroute merge task", std::io::Error::other(e)))?
}

/// Why nothing is fetched or pushed: `origin` is not the repository `onto`
/// merged in. `None` when it is.
fn foreign_origin(
    shadow: &Shadow,
    repo: &Path,
    onto: &OntoPullRequest,
) -> Result<Option<String>, ArchonError> {
    let Some(url) = stack::origin_url(repo)? else {
        return Ok(Some(
            "BLOCKED: the repository has no `origin` remote to deliver to".into(),
        ));
    };
    assert!(!url.is_empty(), "checked by origin_url");
    existing::bound_to(shadow, &url, onto, false)
}

/// One merge of a checked change over `origin`'s `base` (name and head),
/// which `onto` merged into.
struct Merging<'a> {
    shadow: &'a Shadow,
    repo: &'a Path,
    onto: &'a OntoPullRequest,
    base: (&'a str, &'a str),
}

impl Merging<'_> {
    /// [`merged_over`], blocking. The merge commit is written but no branch
    /// moves: its push moves `origin`'s run branch.
    fn over(
        &self,
        branch: &str,
        checked: &str,
        identity: &Identity,
    ) -> Result<Result<String, String>, ArchonError> {
        assert_eq!(
            stack::sha(self.repo, branch)?,
            checked,
            "the branch is at the checked commit"
        );
        let base_head = self.base.1;
        let pushed = self.pushed_merge(branch, checked)?;
        let start = pushed.as_deref().unwrap_or(checked);
        // Either holding the other leaves nothing to merge.
        if stack::contains(self.repo, start, base_head)?
            || stack::contains(self.repo, base_head, start)?
        {
            return Ok(Ok(start.to_owned()));
        }
        let tree = match pushed.is_some() {
            // The pushed merge holds the base it merged, so they fork there.
            true => Tree::from(stack::merge_tree(self.shadow, None, start, base_head)?),
            false => self.first_tree(checked, base_head)?,
        };
        let tree = match tree {
            Tree::Merged(tree) => tree,
            Tree::Conflict(files) => return Ok(Err(self.conflict(branch, &files))),
            Tree::Unproven => return Ok(Err(self.unproven())),
        };
        let message = format!(
            "Merge `{}` into {branch}\n\n{} merged into `{}` before this change shipped.",
            self.base.0,
            self.onto.pr.url(),
            self.base.0
        );
        let to = stack::commit_merge(self.shadow, &tree, (start, base_head), &message, identity)?;
        assert!(
            stack::contains(self.repo, checked, &to)?,
            "the merge keeps every commit"
        );
        Ok(Ok(to))
    }

    /// The tree of `checked` merged over `at`, a commit of the base: over
    /// their merge base when `at` holds the frozen head, over the frozen head
    /// when `at` holds a proven squash or rebase of it.
    fn first_tree(&self, checked: &str, at: &str) -> Result<Tree, ArchonError> {
        let dep = self.onto.head_sha.as_str();
        assert!(
            stack::contains(self.repo, dep, checked)?,
            "the change starts at the frozen head"
        );
        if stack::contains(self.repo, dep, at)? {
            return Ok(Tree::from(stack::merge_tree(
                self.shadow,
                None,
                checked,
                at,
            )?));
        }
        if landed::find(self.shadow, self.repo, dep, at)?.is_none() {
            return Ok(Tree::Unproven);
        }
        // What `at` changed since the frozen head, the head's own change aside.
        Ok(Tree::from(stack::merge_tree(
            self.shadow,
            Some(dep),
            checked,
            at,
        )?))
    }

    /// A merge of `checked` an earlier try pushed to `origin`'s `branch`, kept
    /// only when it is exactly the merge [`Self::first_tree`] makes over a
    /// commit the base holds. `None` when there is none such.
    fn pushed_merge(&self, branch: &str, checked: &str) -> Result<Option<String>, ArchonError> {
        let Some(url) = stack::origin_url(self.repo)? else {
            return Ok(None);
        };
        let Some(head) = stack::remote_head(self.shadow, &url, branch)? else {
            return Ok(None);
        };
        if head == checked {
            return Ok(None);
        }
        stack::fetch(self.shadow, self.repo, branch, &head)?;
        let parents = parents_of(self.repo, &head)?;
        let [first, second] = parents.as_slice() else {
            return Ok(None);
        };
        if first != checked || !stack::contains(self.repo, second, self.base.1)? {
            return Ok(None);
        }
        let same = match self.first_tree(checked, second)? {
            Tree::Merged(tree) => tree == stack::tree_of(self.repo, &head)?,
            Tree::Conflict(_) | Tree::Unproven => false,
        };
        Ok(same.then_some(head))
    }

    /// Why the change is not merged: the base holds neither the frozen head
    /// nor a squash or rebase of it that a tree or patch proves.
    fn unproven(&self) -> String {
        let (onto, base) = (self.onto, self.base.0);
        format!(
            "BLOCKED: {} merged into `{base}` before this change shipped, but `{base}` holds \
             neither its head {} nor a squash or rebase of it Archon can prove, so the change was \
             not merged over it and nothing was pushed. Merge `origin/{base}` into the item's \
             branch by hand and retry the item, or queue the work again without `onto`",
            onto.pr.url(),
            onto.head_sha
        )
    }

    /// Why the change is not delivered: merging it over the base conflicts.
    fn conflict(&self, branch: &str, files: &str) -> String {
        assert!(!files.is_empty(), "a conflict names its files");
        let base = self.base.0;
        format!(
            "BLOCKED: {} merged into `{base}` before this change shipped, and merging `{branch}` \
             over `{base}` conflicts in:\n{files}\nNothing was pushed and the commits stay on \
             `{branch}`. Merge `origin/{base}` into `{branch}` by hand and resolve it, then retry \
             the item; or queue the work again without `onto`",
            self.onto.pr.url()
        )
    }
}

/// A merge's tree, or why there is none.
enum Tree {
    Merged(String),
    /// The conflicting files, one per line.
    Conflict(String),
    /// The base holds no landing of the frozen head a tree or patch proves.
    Unproven,
}

impl From<Result<String, String>> for Tree {
    fn from(merged: Result<String, String>) -> Self {
        match merged {
            Ok(tree) => Self::Merged(tree),
            Err(files) => Self::Conflict(files),
        }
    }
}

/// The parents of `commit`, first parent first.
fn parents_of(repo: &Path, commit: &str) -> Result<Vec<String>, ArchonError> {
    let ran = DaemonGit::sealed_in(repo)
        .args(["rev-list", "--parents", "-n", "1", commit])
        .output()?;
    if !ran.status.success() {
        return Err(ran.failure());
    }
    let listed = String::from_utf8_lossy(&ran.stdout).into_owned();
    let mut ids: Vec<String> = listed.split_whitespace().map(str::to_owned).collect();
    assert_eq!(
        ids.first().map(String::as_str),
        Some(commit),
        "rev-list names the commit first"
    );
    ids.remove(0);
    assert!(
        ids.iter().all(|id| stack::is_commit_id(id)),
        "parents are commit ids"
    );
    Ok(ids)
}

/// Why the change is not delivered: `onto`'s pull request merged at `head`,
/// not at the head the change was queued onto, so what landed may differ.
fn moved(onto: &OntoPullRequest, branch: &str, (base, head): (&str, &str)) -> String {
    assert_ne!(head, onto.head_sha, "only a moved head");
    format!(
        "BLOCKED: {} merged into `{base}` at head {head}, not at {}, the head this change was \
         queued onto, so merging the change over what landed could bring back what that pull \
         request dropped; nothing was pushed and the commits stay on `{branch}`. Merge \
         `origin/{base}` into `{branch}` by hand and retry the item, or queue the work again \
         without `onto`",
        onto.pr.url(),
        onto.head_sha,
    )
}
