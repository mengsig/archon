//! Delivery beyond the machine (ARCHITECTURE §8.7): the push of the checked
//! commit to the run branch on `origin`, from the shadow, and its pull
//! request through `gh`. Nothing is ever forced, no repository hook runs,
//! and a pull request counts only as GitHub lists it.
//!
//! An inner `Err(String)` is a refusal no retry changes; the outer error is a
//! failure worth trying again (the network, GitHub, a timeout).

use std::path::Path;

use archon_core::error::ArchonError;
use archon_queue::Store;
use serde::Deserialize;
use tokio::sync::MutexGuard;

use archon_core::pull_request::{OntoPullRequest, PullRequestRef};
use archon_core::repo::Repo;

use super::super::gh::{self, needs_operator};
use crate::context::DaemonContext;
use crate::gh_account::{self, Token};
use crate::worktree::shadow::Shadow;
use crate::worktree::stack;

/// The pull request a run branch is delivered as.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Request<'a> {
    pub branch: &'a str,
    pub base: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    /// Opened as a draft: a member of an atomic initiative, until all pass.
    pub draft: bool,
    /// For a reroute, the original PR identifies the repository and the commit pins the head.
    pub within: Option<(&'a PullRequestRef, &'a str)>,
}

/// What one delivery pushes: `commit` to `branch`, and, for a change first
/// meant for the pull request `bound`, only to the repository holding it.
pub(super) struct Push<'a> {
    pub branch: &'a str,
    pub commit: &'a str,
    pub bound: Option<&'a OntoPullRequest>,
}

/// Where a push to `origin` goes and as whom, read ahead of the push: no
/// credential lookup then stands between its last check and `git push`.
pub(super) struct Prepared {
    url: String,
    effective: Option<String>,
    token: Option<Token>,
}

impl Prepared {
    fn target(&self) -> stack::PushUrl<'_> {
        match self.effective.as_deref() {
            Some(effective) => stack::PushUrl::Resolved {
                origin: &self.url,
                effective,
            },
            None => stack::PushUrl::Origin(&self.url),
        }
    }
}

/// The destination and credentials of a push to `repo`'s `origin`, as the
/// repository's GitHub login when it has one; an inner `Err` says why not.
pub(super) async fn prepare(
    binary: &Path,
    repo: &Repo,
) -> Result<Result<Prepared, String>, ArchonError> {
    assert!(repo.path.is_absolute(), "a registered repository");
    let token = match gh::token(binary, repo).await {
        Ok(token) => token,
        Err(ArchonError::Invalid(blocked)) => return Ok(Err(blocked)),
        Err(error) => return Err(error),
    };
    let path = repo.path.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        let url = push_target(&path, token.as_ref())?;
        let named = !matches!(&url, Ok(url) if url.is_empty());
        assert!(named, "a push destination is a URL");
        Ok(url.map(|url| Prepared {
            url,
            effective: None,
            token,
        }))
    });
    prepared
        .await
        .map_err(|e| ArchonError::io("preparing the push", std::io::Error::other(e)))?
}

type PushGuard<'a> = Result<Result<Option<MutexGuard<'a, Store>>, String>, ArchonError>;

/// The blocking worker's last check. A successful check may hold the store
/// lock until the Git process starts.
pub(super) type PushCheck = Box<dyn for<'a> FnOnce(&'a DaemonContext) -> PushGuard<'a> + Send>;

/// Push `commit`, the one the checks proved, to `branch` on `repo`'s `origin` as
/// `prepared`, never forced, unless `check` refuses; what `origin`
/// already has is a success. Return the destination and credentials it used.
pub(super) async fn push(
    ctx: &DaemonContext,
    repo: &Repo,
    prepared: Prepared,
    push: Push<'_>,
    check: PushCheck,
) -> Result<Result<Prepared, String>, ArchonError> {
    let Push {
        branch,
        commit,
        bound,
    } = push;
    assert!(!branch.is_empty(), "a run has a branch");
    assert!(stack::is_commit_id(commit), "the checked commit is pushed");
    let (ctx, path) = (ctx.arc(), repo.path.clone());
    let (branch, commit) = (branch.to_owned(), commit.to_owned());
    let bound = bound.cloned();
    let pushing = move || {
        let push = Push {
            branch: &branch,
            commit: &commit,
            bound: bound.as_ref(),
        };
        push_now(&ctx, &path, push, prepared, check)
    };
    tokio::task::spawn_blocking(pushing)
        .await
        .map_err(|e| ArchonError::io("the push task", std::io::Error::other(e)))?
}

fn push_now(
    ctx: &DaemonContext,
    repo: &Path,
    push: Push<'_>,
    mut prepared: Prepared,
    check: PushCheck,
) -> Result<Result<Prepared, String>, ArchonError> {
    let Push {
        branch,
        commit,
        bound,
    } = push;
    let shadow = Shadow::of(&ctx.paths.data_dir, repo)?;
    if let Some(onto) = bound {
        prepared.effective = match super::existing::bound_destination(
            &shadow,
            &prepared.url,
            onto,
            prepared.token.is_some(),
        )? {
            Ok(url) => Some(url),
            Err(refusal) => return Ok(Err(refusal)),
        };
    }
    let pushed = stack::push_unless(
        &shadow,
        prepared.target(),
        (branch, commit),
        prepared.token.as_ref(),
        || check(ctx),
    )?;
    let pushed = match pushed {
        Ok(pushed) => pushed,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if pushed.status.success() {
        return Ok(Ok(prepared));
    }
    let shown = |text: String| match &prepared.token {
        Some(token) => token.redact(&text),
        None => text,
    };
    let doing = format!("pushing `{branch}` to `origin`");
    let said = shown(pushed.stderr_text());
    let stdout = shown(String::from_utf8_lossy(&pushed.stdout).into_owned());
    match push_refusal(branch, &stdout).or_else(|| needs_operator(&doing, &said)) {
        Some(refusal) => Ok(Err(refusal)),
        None => Err(ArchonError::Unavailable(format!(
            "git push of `{branch}` failed: {said}"
        ))),
    }
}

/// Where a push to `repo`'s `origin` goes: as `token`'s login when given,
/// else with the operator's credentials.
fn push_target(repo: &Path, token: Option<&Token>) -> Result<Result<String, String>, ArchonError> {
    match token {
        Some(token) => match gh_account::push_url(repo, token.user())? {
            Ok(url) => Ok(Ok(url)),
            Err(why) => Ok(Err(format!("BLOCKED: {why}"))),
        },
        None => origin(repo),
    }
}

/// Push `commit`, the screenshots of a delivery, to `target` under
/// [`stack::EVIDENCE_REFS`] on `repo`'s `origin`, as [`push`] would; the
/// destination URL, or an inner `Err` saying why it was not taken. A reroute
/// reuses the resolved destination and credentials from its branch push.
pub(super) async fn push_evidence(
    binary: &Path,
    data_dir: &Path,
    repo: &Repo,
    (commit, target): (&str, &str),
    rerouted: Option<Prepared>,
) -> Result<Result<String, String>, ArchonError> {
    assert!(stack::is_commit_id(commit), "an evidence commit");
    assert!(target.starts_with(stack::EVIDENCE_REFS), "an evidence ref");
    let prepared = match rerouted {
        Some(prepared) => {
            assert!(
                prepared.effective.is_some(),
                "a reroute used a verified destination"
            );
            prepared
        }
        None => match prepare(binary, repo).await? {
            Ok(prepared) => prepared,
            Err(refusal) => return Ok(Err(refusal)),
        },
    };
    let (data_dir, path) = (data_dir.to_owned(), repo.path.clone());
    let (commit, target) = (commit.to_owned(), target.to_owned());
    let pushed = tokio::task::spawn_blocking(move || {
        let shadow = Shadow::of(&data_dir, &path)?;
        let to = (commit.as_str(), target.as_str());
        let ran = stack::push_evidence(&shadow, prepared.target(), to, prepared.token.as_ref())?;
        let said = format!(
            "{} {}",
            ran.stderr_text(),
            String::from_utf8_lossy(&ran.stdout)
        );
        let said = prepared
            .token
            .as_ref()
            .map_or_else(|| said.clone(), |t| t.redact(&said));
        Ok(match ran.status.success() {
            true => Ok(prepared.effective.unwrap_or(prepared.url)),
            false => Err(format!("`origin` did not take `{target}`: {}", said.trim())),
        })
    });
    pushed
        .await
        .map_err(|e| ArchonError::io("the evidence push task", std::io::Error::other(e)))?
}

/// Where `repo`'s `origin` takes a push with the operator's credentials.
fn origin(repo: &Path) -> Result<Result<String, String>, ArchonError> {
    match stack::origin_url(repo) {
        Ok(Some(url)) => Ok(Ok(url)),
        Ok(None) => Ok(Err(
            "BLOCKED: the repository has no `origin` remote to push to; add one, or set the \
             repository's ship mode to `local`"
                .into(),
        )),
        Err(ArchonError::Invalid(why)) => Ok(Err(format!("BLOCKED: {why}"))),
        Err(error) => Err(error),
    }
}

/// Why `origin` will not take the branch, read from `git push --porcelain`.
fn push_refusal(branch: &str, stdout: &str) -> Option<String> {
    let line = stdout.lines().find(|line| line.starts_with('!'))?;
    let why = line.rsplit('\t').next().unwrap_or(line).trim();
    if why.contains("[remote rejected]") {
        return Some(format!(
            "BLOCKED: `origin` refused the push of `{branch}`: {why}. Its branch rules or your \
             access decide this"
        ));
    }
    Some(format!(
        "`origin` already has a `{branch}` that holds commits this run does not: {why}. Archon \
         never force-pushes; delete or rename the remote branch, then retry the item"
    ))
}

/// The open pull requests whose head is `branch`, or a refusal for want of access.
async fn open_prs(
    binary: &Path,
    repo: &Repo,
    branch: &str,
) -> Result<Result<Vec<gh::PullRequest>, String>, ArchonError> {
    match gh::of_branch(binary, repo, branch, true).await {
        Ok(prs) => Ok(Ok(prs)),
        Err(ArchonError::Invalid(blocked)) => Ok(Err(blocked)),
        Err(error) => Err(error),
    }
}

/// The URL of the one open pull request of `branch`; `Err` when GitHub lists
/// none or several. What a pipeline's own ship agent claims is checked here.
pub(in crate::executor) async fn open_pr(
    binary: &Path,
    repo: &Repo,
    branch: &str,
) -> Result<String, ArchonError> {
    let prs = open_prs(binary, repo, branch)
        .await?
        .map_err(ArchonError::Unavailable)?;
    let [pr] = prs.as_slice() else {
        return Err(ArchonError::Unavailable(format!(
            "expected one open PR, found {}",
            prs.len()
        )));
    };
    Ok(pr.url.clone())
}

/// The open pull request of `request.branch`, reused (moved onto
/// `request.base`) when GitHub lists one, else opened: never a second.
pub(crate) async fn pull_request(
    binary: &Path,
    repo: &Repo,
    request: Request<'_>,
) -> Result<Result<String, String>, ArchonError> {
    Ok(pull_request_with_times(binary, repo, request)
        .await?
        .map(|pr| pr.url))
}

pub(super) async fn pull_request_with_times(
    binary: &Path,
    repo: &Repo,
    request: Request<'_>,
) -> Result<Result<gh::PullRequest, String>, ArchonError> {
    assert!(!request.title.is_empty() && !request.body.is_empty());
    assert_ne!(
        request.branch, request.base,
        "a change is for another branch"
    );
    let found = match delivery_prs(binary, repo, request).await? {
        Ok(found) => found,
        Err(refusal) => return Ok(Err(refusal)),
    };
    match found.as_slice() {
        [] => create(binary, repo, request).await,
        [pr] => {
            if pr.base_ref_name == request.base {
                return Ok(Ok(pr.clone()));
            }
            retarget(binary, repo, &pr.url, request.base).await?;
            if request.within.is_none() {
                return Ok(Ok(pr.clone()));
            }
            let after = match delivery_prs(binary, repo, request).await? {
                Ok(after) => after,
                Err(blocked) => return Ok(Err(blocked)),
            };
            match after.as_slice() {
                [same] if same.url == pr.url => Ok(verified_base(same, request.base)),
                _ => Ok(Err(format!(
                    "BLOCKED: {} could not be confirmed after retargeting",
                    pr.url
                ))),
            }
        }
        several => Ok(Err(format!(
            "GitHub lists {} open pull requests for `{}`; close all but one, then retry the item",
            several.len(),
            request.branch
        ))),
    }
}

/// A rerouted delivery can only take a PR whose head is the branch and commit it pushed.
async fn delivery_prs(
    binary: &Path,
    repo: &Repo,
    request: Request<'_>,
) -> Result<Result<Vec<gh::PullRequest>, String>, ArchonError> {
    let branch = request.branch;
    let Some((within, commit)) = request.within else {
        return open_prs(binary, repo, branch).await;
    };
    assert!(stack::is_commit_id(commit), "pinned before the push");
    let repository = repository_of(within);
    let listed = match gh::open_headed_of_branch(binary, repo, branch, &repository).await {
        Ok(listed) => listed,
        Err(ArchonError::Invalid(blocked)) => return Ok(Err(blocked)),
        Err(ArchonError::Protocol(why)) => {
            return Ok(Err(format!(
                "BLOCKED: cannot verify the pull request for `{branch}`: {why}"
            )));
        }
        Err(ArchonError::Unavailable(why)) if why.to_lowercase().contains("unknown json field") => {
            return Ok(Err(format!(
                "BLOCKED: cannot verify the pull request for `{branch}`: {why}"
            )));
        }
        Err(error) => return Err(error),
    };
    if listed.len() > 1 {
        return Ok(Err(format!(
            "BLOCKED: GitHub lists {} open pull requests for `{branch}` in {repository}; close all but one and retry",
            listed.len()
        )));
    }
    let found = listed
        .into_iter()
        .map(|headed| verified_head(headed, within, branch, commit));
    Ok(found.collect())
}

fn verified_head(
    headed: gh::Headed,
    within: &PullRequestRef,
    branch: &str,
    commit: &str,
) -> Result<gh::PullRequest, String> {
    let pr = &headed.pr;
    assert!(pr.is_open(), "checked when listed");
    assert_eq!(pr.head_ref_name, branch, "checked when listed");
    if let Some(blocked) = outside(within, &pr.url) {
        return Err(blocked);
    }
    let head_repo = headed.head_repository();
    if headed.is_cross_repository
        || !head_repo
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(&within.repository))
    {
        return Err(format!(
            "BLOCKED: GitHub did not confirm {} has its head branch `{branch}` in {} (reported head repository: {})",
            pr.url,
            repository_of(within),
            head_repo.as_deref().unwrap_or("unknown")
        ));
    }
    if pr.head_ref_oid.as_deref() != Some(commit) {
        return Err(format!(
            "BLOCKED: {} shows head {} for `{branch}`; the pushed commit was {commit}",
            pr.url,
            pr.head_ref_oid.as_deref().unwrap_or("unknown")
        ));
    }
    Ok(headed.pr)
}

/// Open `request` and return its URL as GitHub then lists it. A refused
/// creation is no failure when the pull request is there all the same.
async fn create(
    binary: &Path,
    repo: &Repo,
    request: Request<'_>,
) -> Result<Result<gh::PullRequest, String>, ArchonError> {
    assert!(!request.branch.is_empty() && !request.base.is_empty());
    assert_ne!(request.branch, request.base);
    let mut args = vec![
        "pr",
        "create",
        "--base",
        request.base,
        "--head",
        request.branch,
        "--title",
        request.title,
        "--body-file",
        "-",
    ];
    if request.draft {
        args.push("--draft");
    }
    let named = request.within.map(|(within, _)| repository_of(within));
    if let Some(named) = &named {
        // Named, so no other repository `gh` selects by now is written to.
        args.extend(["--repo", named.as_str()]);
    }
    let created = gh::run(binary, repo, &args, Some(request.body)).await?;
    let listed = match delivery_prs(binary, repo, request).await? {
        Ok(listed) => listed,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if let [pr] = listed.as_slice() {
        return Ok(if request.within.is_some() {
            verified_base(pr, request.base)
        } else {
            Ok(pr.clone())
        });
    }
    let said = created.detail();
    if let Some(blocked) = needs_operator("opening the pull request", &said) {
        return Ok(Err(blocked));
    }
    if !created.ok
        && listed.is_empty()
        && let Some(refusal) = create_refusal(request, &said)
    {
        return Ok(Err(refusal));
    }
    let outcome = match created.ok {
        true => "succeeded",
        false => "failed",
    };
    Err(ArchonError::Unavailable(format!(
        "`gh pr create` {outcome}, and GitHub lists {} open pull request(s) for `{}`: {said}",
        listed.len(),
        request.branch
    )))
}

fn verified_base(pr: &gh::PullRequest, base: &str) -> Result<gh::PullRequest, String> {
    assert!(pr.is_open(), "verified open on this listing");
    assert!(!base.is_empty(), "the requested destination");
    if pr.base_ref_name == base {
        return Ok(pr.clone());
    }
    Err(format!(
        "BLOCKED: {} targets `{}` after the change, but delivery requires `{base}`",
        pr.url, pr.base_ref_name
    ))
}

fn create_refusal(request: Request<'_>, said: &str) -> Option<String> {
    assert!(!request.branch.is_empty() && !request.base.is_empty());
    assert_ne!(request.branch, request.base);
    let lower = said.to_lowercase();
    let base = lower.contains("base ref must be a branch");
    let head = lower.contains("head ref must be a branch");
    let action = if base && head {
        format!(
            "check that base branch `{}` exists and head branch `{}` was pushed to GitHub",
            request.base, request.branch
        )
    } else if base {
        format!("check that base branch `{}` exists on GitHub", request.base)
    } else if head {
        format!(
            "check that head branch `{}` was pushed to GitHub",
            request.branch
        )
    } else if lower.contains("no commits between") {
        format!(
            "add commits to `{}` that are not in `{}`",
            request.branch, request.base
        )
    } else if lower.contains("base sha can't be blank") {
        format!("check that base branch `{}` exists on GitHub", request.base)
    } else if lower.contains("head sha can't be blank") {
        format!(
            "check that head branch `{}` was pushed to GitHub",
            request.branch
        )
    } else {
        return None;
    };
    Some(format!(
        "GitHub refused to open the pull request: {said}. {action}, then retry the item"
    ))
}

/// Point the pull request at `url` to `base`, the branch its change is for.
async fn retarget(binary: &Path, repo: &Repo, url: &str, base: &str) -> Result<(), ArchonError> {
    assert!(url.starts_with("https://") && !base.is_empty());
    gh::text(binary, repo, &["pr", "edit", url, "--base", base])
        .await
        .map(drop)
}

/// The merge methods a repository allows, as `gh repo view` reports them.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeMethods {
    #[serde(default)]
    squash_merge_allowed: bool,
    #[serde(default)]
    merge_commit_allowed: bool,
    #[serde(default)]
    rebase_merge_allowed: bool,
}

/// Why auto-merge is not on, or a merge method is not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::executor) enum MergeRefusal {
    /// GitHub or the network failed; another try may pass.
    Retry(String),
    /// The repository or the operator's access rules it out.
    Never(String),
}

/// Ask GitHub to merge the pull request at `url` once its checks and reviews
/// allow, by the first method the repository permits. With `head`, only
/// that commit: GitHub refuses when the branch moved on.
pub(in crate::executor) async fn auto_merge(
    binary: &Path,
    repo: &Repo,
    url: &str,
    head: Option<&str>,
) -> Result<(), MergeRefusal> {
    assert!(url.starts_with("https://"), "a verified pull request URL");
    let method = merge_method(binary, repo).await?;
    let mut merge = vec!["pr", "merge", url, "--auto", method];
    if let Some(head) = head {
        assert!(!head.is_empty(), "a pinned commit is named");
        merge.extend(["--match-head-commit", head]);
    }
    gh::text(binary, repo, &merge)
        .await
        .map(drop)
        .map_err(refusal)
}

/// The repository holding `pr` as `gh --repo` takes it, its host named too.
pub(super) fn repository_of(pr: &PullRequestRef) -> String {
    assert!(!pr.host.is_empty(), "a pull request is on a host");
    assert!(pr.repository.contains('/'), "an `owner/name`");
    format!("{}/{}", pr.host, pr.repository)
}

/// Why `gh` in `repo` is not asked to find, open or label anything for a
/// change bound to the repository holding `within`: it works on another
/// one, or on one of that name on another host. `None` when it selects it.
pub(super) async fn selects_elsewhere(
    binary: &Path,
    repo: &Repo,
    within: &PullRequestRef,
) -> Result<Option<String>, ArchonError> {
    let ours = format!("https://{}", repository_of(within));
    let viewed = match gh::text(binary, repo, &["repo", "view", "--json", "url"]).await {
        Ok(viewed) => viewed,
        Err(ArchonError::Invalid(blocked)) => return Ok(Some(blocked)),
        Err(error) => return Err(error),
    };
    let selected: Selected = serde_json::from_str(&viewed)
        .map_err(|e| ArchonError::Protocol(format!("invalid `gh repo view` response: {e}")))?;
    let theirs = selected.url.trim_end_matches('/');
    if !theirs.starts_with("https://") {
        return Err(ArchonError::Protocol(format!(
            "`gh repo view` gave {theirs:?} for the repository's URL"
        )));
    }
    if theirs.eq_ignore_ascii_case(&ours) {
        return Ok(None);
    }
    Ok(Some(format!(
        "BLOCKED: `gh` in this repository works on {theirs}, not on {ours}, where this change's \
         pull request merged, so nothing was pushed, opened or changed there. Point `gh repo \
         set-default` at {ours} and retry the item"
    )))
}

#[derive(Deserialize)]
struct Selected {
    url: String,
}

/// Why the pull request at `url` is not taken for a change bound to the
/// repository holding `within`: it is in another one, or on another host.
pub(super) fn outside(within: &PullRequestRef, url: &str) -> Option<String> {
    assert!(!url.is_empty(), "a pull request GitHub listed");
    let ours = repository_of(within);
    let inside = |pr: PullRequestRef| repository_of(&pr).eq_ignore_ascii_case(&ours);
    if PullRequestRef::from_url(url).is_some_and(inside) {
        return None;
    }
    Some(format!(
        "BLOCKED: `gh` gave {url} for this change, which is not in {ours}, where its pull \
         request merged; it was not changed, labelled or recorded. Point `gh repo set-default` \
         at https://{ours} and retry the item"
    ))
}

/// The `gh pr merge` flag of the first method the repository allows:
/// squash, then a merge commit, then rebase.
pub(in crate::executor) async fn merge_method(
    binary: &Path,
    repo: &Repo,
) -> Result<&'static str, MergeRefusal> {
    let fields = "squashMergeAllowed,mergeCommitAllowed,rebaseMergeAllowed";
    let viewed = gh::text(binary, repo, &["repo", "view", "--json", fields])
        .await
        .map_err(refusal)?;
    let allowed: MergeMethods = serde_json::from_str(&viewed)
        .map_err(|e| MergeRefusal::Retry(format!("invalid `gh repo view` response: {e}")))?;
    let method = match allowed {
        MergeMethods {
            squash_merge_allowed: true,
            ..
        } => "--squash",
        MergeMethods {
            merge_commit_allowed: true,
            ..
        } => "--merge",
        MergeMethods {
            rebase_merge_allowed: true,
            ..
        } => "--rebase",
        _ => {
            return Err(MergeRefusal::Never(
                "the repository allows no merge method".into(),
            ));
        }
    };
    assert!(method.starts_with("--"), "a gh pr merge flag");
    Ok(method)
}

/// A `gh` failure as a [`MergeRefusal`]: GitHub refusing the request itself,
/// or access only the operator can grant, is final.
fn refusal(error: ArchonError) -> MergeRefusal {
    const FINAL: [&str; 5] = [
        "auto merge is not allowed",
        "auto-merge is not allowed",
        "protected branch rules not configured",
        "pull request is closed",
        "is in clean status",
    ];
    match error {
        ArchonError::Invalid(blocked) => MergeRefusal::Never(blocked),
        error => {
            let said = error.to_string();
            let lower = said.to_lowercase();
            match FINAL.iter().any(|sign| lower.contains(sign)) {
                true => MergeRefusal::Never(said),
                false => MergeRefusal::Retry(said),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejected_push_is_never_forced_and_says_what_holds_it() {
        let moved = "To github.com:o/r.git\n!\trefs/heads/a/b:refs/heads/a/b\t[rejected] (fetch first)\nDone\n";
        let refusal = push_refusal("a/b", moved).unwrap();
        assert!(refusal.contains("[rejected] (fetch first)"), "{refusal}");
        assert!(refusal.contains("never force-pushes") && !refusal.starts_with("BLOCKED:"));
        let ruled = "!\trefs/heads/a/b:refs/heads/a/b\t[remote rejected] (protected branch hook declined)\n";
        assert!(push_refusal("a/b", ruled).unwrap().starts_with("BLOCKED:"));
        assert_eq!(push_refusal("a/b", ""), None);
    }

    #[test]
    fn only_a_pull_request_of_the_named_repository_is_inside_it() {
        let within = PullRequestRef::from_url("https://github.com/o/r/pull/100").unwrap();
        assert_eq!(outside(&within, "https://github.com/o/r/pull/7"), None);
        assert_eq!(outside(&within, "https://github.com/O/R/pull/7"), None);
        for foreign in [
            "https://github.com/fork/r/pull/7",
            "https://github.com/o/r-evil/pull/7",
            "https://github.com/o/r/pull/",
            "https://github.com/o/r/pull/7/files",
            "https://evil.example/o/r/pull/7",
            "https://github.com/o/r/pull\u{e9}",
        ] {
            let refusal = outside(&within, foreign).expect(foreign);
            assert!(refusal.starts_with("BLOCKED:"), "{refusal}");
            assert!(refusal.contains(foreign) && refusal.contains("not in github.com/o/r,"));
        }
    }

    /// A repository of the same name on another host is another repository:
    /// a github.com mirror of an Enterprise one, or the other way round.
    #[test]
    fn a_repository_is_named_with_its_host() {
        let public = PullRequestRef::from_url("https://github.com/o/r/pull/100").unwrap();
        let hosted = PullRequestRef::from_url("https://ghe.example.com/o/r/pull/100").unwrap();
        assert_eq!(repository_of(&public), "github.com/o/r");
        assert_eq!(repository_of(&hosted), "ghe.example.com/o/r");

        assert_eq!(outside(&hosted, "https://ghe.example.com/o/r/pull/7"), None);
        let mirror = outside(&hosted, "https://github.com/o/r/pull/7").expect("another host");
        assert!(mirror.contains("not in ghe.example.com/o/r,"), "{mirror}");
        let other = outside(&public, "https://ghe.example.com/o/r/pull/7").expect("another host");
        assert!(other.contains("not in github.com/o/r,"), "{other}");
    }

    #[test]
    fn only_a_refusal_of_github_or_of_access_ends_the_auto_merge_tries() {
        let denied = ArchonError::Invalid("BLOCKED: gh pr merge was refused: HTTP 403".into());
        assert!(matches!(refusal(denied), MergeRefusal::Never(_)));
        let off = ArchonError::Unavailable(
            "gh pr merge failed: Auto merge is not allowed for this repository".into(),
        );
        assert!(matches!(refusal(off), MergeRefusal::Never(_)));
        let network = ArchonError::Unavailable("gh pr merge timed out after 60s".into());
        assert!(matches!(refusal(network), MergeRefusal::Retry(_)));
    }
}
