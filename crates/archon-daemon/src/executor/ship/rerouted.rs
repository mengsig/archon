//! An `onto` item whose pull request left GitHub's open state before its
//! change shipped. Merged at the head and into the base the item was queued
//! onto, the change still counts: it is merged over that base and delivered in
//! a pull request of its own from the run branch. Closed unmerged, merged at
//! another head or into another base, or landed in a way no tree or patch
//! proves, the delivery stops with a blocker. Nothing is forced, the merged
//! pull request's branch is never pushed to, and the run branch keeps every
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
use super::existing;
use crate::context::DaemonContext;
use crate::worktree::daemon_git::DaemonGit;
use crate::worktree::landed;
use crate::worktree::shadow::Shadow;
use crate::worktree::stack::{self, Identity, Merge};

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
/// it. A chain of merges earlier tries pushed is built on once proven the same.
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
    if base != onto.base_ref {
        return Ok(Err(retargeted(onto, branch, base)));
    }
    let identity = RepoIdentity::merger(repo_identity::of(ctx, repo).await?.as_ref());
    // The fast check passed on the checked tree only.
    let gated = super::super::fast_check::trusted(repo)?.is_some();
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
            branch: &at.0,
            identity: &identity,
        };
        match merging.over(&at.1)? {
            Ok(to) if gated && stack::tree_of(&path, &to)? != stack::tree_of(&path, &at.1)? => {
                Ok(Err(unchecked(&onto, &at.0, &base)))
            }
            merged => Ok(merged),
        }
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

/// How many merges earlier tries may have stacked on the checked commit.
const MAX_PUSHED_MERGES: usize = 16;

/// One merge of `branch`'s checked change over `origin`'s `base` (name and
/// head), which `onto` merged into, as `identity`.
struct Merging<'a> {
    shadow: &'a Shadow,
    repo: &'a Path,
    onto: &'a OntoPullRequest,
    base: (&'a str, &'a str),
    branch: &'a str,
    identity: &'a Identity,
}

impl Merging<'_> {
    /// [`merged_over`], blocking. Merge commits are written but no branch
    /// moves: the push moves `origin`'s run branch.
    fn over(&self, checked: &str) -> Result<Result<String, String>, ArchonError> {
        assert_eq!(
            stack::sha(self.repo, self.branch)?,
            checked,
            "the branch is at the checked commit"
        );
        let base_head = self.base.1;
        let merged = match self.pushed_merge(checked)? {
            // Proven the same as a fresh merge over a commit the base holds.
            Some(pushed) => self.plain(&pushed, base_head)?,
            None => self.fresh(checked, base_head)?,
        };
        if let Ok(to) = &merged {
            assert!(
                stack::contains(self.repo, checked, to)?,
                "the merge keeps every commit"
            );
        }
        Ok(merged)
    }

    /// `checked` merged over `at`, a commit of the base, once `at` is proven
    /// to hold the frozen head or its landing: over a squash or rebase as if
    /// the change forked there, then over what `at` added since.
    fn fresh(&self, checked: &str, at: &str) -> Result<Result<String, String>, ArchonError> {
        let dep = self.onto.head_sha.as_str();
        assert!(
            stack::contains(self.repo, dep, checked)?,
            "the change starts at the frozen head"
        );
        if stack::contains(self.repo, dep, at)? {
            return self.plain(checked, at);
        }
        let Some(landing) = landed::find(self.shadow, self.repo, dep, at)? else {
            return Ok(Err(self.unproven()));
        };
        assert!(
            stack::contains(self.repo, landing.commit(), at)?,
            "the landing is a commit of the base"
        );
        let over = (dep, &[][..], &landing);
        let landed = match landed::merge(self.shadow, self.repo, self.branch, over, self.identity)?
        {
            Merge::Contained => checked.to_owned(),
            Merge::Merged { to, .. } => to,
            Merge::Conflict(files) => return Ok(Err(self.conflict(&files))),
        };
        self.plain(&landed, at)
    }

    /// `from` merged over `at` at their merge base, or `from` itself when
    /// either holds the other.
    fn plain(&self, from: &str, at: &str) -> Result<Result<String, String>, ArchonError> {
        assert!(
            stack::is_commit_id(from) && stack::is_commit_id(at),
            "commit ids"
        );
        if stack::contains(self.repo, at, from)? || stack::contains(self.repo, from, at)? {
            return Ok(Ok(from.to_owned()));
        }
        let tree = match stack::merge_tree(self.shadow, None, from, at)? {
            Ok(tree) => tree,
            Err(files) => return Ok(Err(self.conflict(&files))),
        };
        let (branch, base) = (self.branch, self.base.0);
        let message = format!(
            "Merge `{base}` into {branch}\n\n{} merged into `{base}` before this change shipped.",
            self.onto.pr.url(),
        );
        let to = stack::commit_merge(self.shadow, &tree, (from, at), &message, self.identity)?;
        assert_ne!(to, from, "a merge is a new commit");
        Ok(Ok(to))
    }

    /// The merges of `checked` earlier tries pushed to `origin`'s branch,
    /// kept only when their tip has exactly the tree [`Self::fresh`] makes
    /// over the newest base commit they merged. `None` when there are none.
    fn pushed_merge(&self, checked: &str) -> Result<Option<String>, ArchonError> {
        let Some(url) = stack::origin_url(self.repo)? else {
            return Ok(None);
        };
        let Some(head) = stack::remote_head(self.shadow, &url, self.branch)? else {
            return Ok(None);
        };
        if head == checked {
            return Ok(None);
        }
        stack::fetch(self.shadow, self.repo, self.branch, &head)?;
        let Some(newest) = self.merged_base(&head, checked)? else {
            return Ok(None);
        };
        let same = match self.fresh(checked, &newest)? {
            Ok(fresh) => stack::tree_of(self.repo, &fresh)? == stack::tree_of(self.repo, &head)?,
            Err(_) => false,
        };
        Ok(same.then_some(head))
    }

    /// The newest base commit a chain of merges from `checked` up to `tip`
    /// merged: every link a two-parent merge, its first parent the link
    /// below, its second a commit the tip's own second parent holds, which
    /// the base holds. `None` for any other history.
    fn merged_base(&self, tip: &str, checked: &str) -> Result<Option<String>, ArchonError> {
        let mut seconds = Vec::new();
        let mut at = tip.to_owned();
        while at != checked {
            if seconds.len() == MAX_PUSHED_MERGES {
                return Ok(None);
            }
            let parents = parents_of(self.repo, &at)?;
            let [first, second] = parents.as_slice() else {
                return Ok(None);
            };
            seconds.push(second.clone());
            at = first.clone();
        }
        let Some(newest) = seconds.first().cloned() else {
            return Ok(None);
        };
        if !stack::contains(self.repo, &newest, self.base.1)? {
            return Ok(None);
        }
        for second in &seconds {
            if !stack::contains(self.repo, second, &newest)? {
                return Ok(None);
            }
        }
        Ok(Some(newest))
    }

    /// Why the change is not merged: the base holds neither the frozen head
    /// nor a squash or rebase of it that a tree or patch proves.
    fn unproven(&self) -> String {
        let (onto, base) = (self.onto, self.base.0);
        format!(
            "BLOCKED: {} merged into `{base}` before this change shipped, but `{base}` holds \
             neither its head {} nor a squash or rebase of it Archon can prove, so the change was \
             not merged over it and nothing was pushed. Queue the work again without `onto` \
             (a retry stops here again)",
            onto.pr.url(),
            onto.head_sha
        )
    }

    /// Why the change is not delivered: merging it over the base conflicts.
    fn conflict(&self, files: &str) -> String {
        assert!(!files.is_empty(), "a conflict names its files");
        let (branch, base) = (self.branch, self.base.0);
        format!(
            "BLOCKED: {} merged into `{base}` before this change shipped, and merging `{branch}` \
             over `{base}` conflicts in:\n{files}\nNothing was pushed and the commits stay on \
             `{branch}`. Merge `origin/{base}` into `{branch}` by hand and resolve it, then retry \
             the item; or queue the work again without `onto`",
            self.onto.pr.url()
        )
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
         request dropped; nothing was pushed and the commits stay on `{branch}`. Queue the work \
         again without `onto` (a retry stops here again)",
        onto.pr.url(),
        onto.head_sha,
    )
}

/// Why the change is not delivered: merging it over `base` changed its tree,
/// which the repository's fast check has not passed on.
fn unchecked(onto: &OntoPullRequest, branch: &str, base: &str) -> String {
    assert!(!base.is_empty(), "a merged pull request has a base");
    format!(
        "BLOCKED: {} merged into `{base}` before this change shipped, and merging `{branch}` \
         over `{base}` changes its files beyond what the repository's fast check passed on, so \
         nothing was pushed and the commits stay on `{branch}`. Queue the work again without \
         `onto`: its run starts from `{base}` and is checked as it ships",
        onto.pr.url(),
    )
}

/// Why the change is not delivered: `onto`'s pull request merged into `base`,
/// not into the branch it targeted when the change was queued.
fn retargeted(onto: &OntoPullRequest, branch: &str, base: &str) -> String {
    assert_ne!(base, onto.base_ref, "only a retargeted pull request");
    format!(
        "BLOCKED: {} merged into `{base}`, but it targeted `{}` when this change was queued \
         onto it, and the item's refresh and merge follow that branch; nothing was pushed and \
         the commits stay on `{branch}`. Queue the work again without `onto` (a retry stops \
         here again)",
        onto.pr.url(),
        onto.base_ref,
    )
}
