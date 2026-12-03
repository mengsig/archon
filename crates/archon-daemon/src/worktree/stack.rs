//! Merge-only stack maintenance through the shadow (ARCHITECTURE §13.4): a
//! parent is merged into a run branch with `merge-tree` and `commit-tree`,
//! the branch and a worktree it is checked out in are moved forward, and the
//! branch is pushed from the shadow. Nothing an agent configured runs.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use archon_core::error::ArchonError;

use super::clean;
use super::daemon_git::{Config, DaemonGit, Ran, config_hook_options, no_programs, shell_quote};
use super::shadow::Shadow;
use crate::gh_account::Token;

/// Who the daemon's merge commits are made by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    pub name: String,
    pub email: String,
}

/// What merging a parent into a branch came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Merge {
    /// The branch holds the parent already.
    Contained,
    /// The merge commit `to`, whose first parent is the branch's `from`.
    Merged { from: String, to: String },
    /// The files that conflict, one per line; nothing was written.
    Conflict(String),
}

pub(crate) fn is_commit_id(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The tree of `commit`, a full commit id, in `repo`.
pub(crate) fn tree_of(repo: &Path, commit: &str) -> Result<String, ArchonError> {
    assert!(is_commit_id(commit), "a commit id in full");
    let spec = format!("{commit}^{{tree}}");
    let tree = DaemonGit::sealed_in(repo)
        .args(["rev-parse", "--verify", &spec])
        .text()?;
    if !is_commit_id(&tree) {
        return Err(ArchonError::Invalid(
            "git returned an invalid tree id".into(),
        ));
    }
    Ok(tree)
}

/// The commit `refs/heads/<branch>` names in `repo`.
pub(crate) fn sha(repo: &Path, branch: &str) -> Result<String, ArchonError> {
    super::check_branch(branch)?;
    let spec = format!("refs/heads/{branch}^{{commit}}");
    let sha = DaemonGit::sealed_in(repo)
        .args(["rev-parse", "--verify", &spec])
        .text()?;
    if !is_commit_id(&sha) {
        return Err(ArchonError::Invalid(
            "git returned an invalid commit id".into(),
        ));
    }
    assert!(!sha.contains('\n'));
    Ok(sha)
}

/// Whether `rev` in `dir` holds the commit `sha`.
pub(crate) fn contains(dir: &Path, sha: &str, rev: &str) -> Result<bool, ArchonError> {
    assert!(is_commit_id(sha), "a stack parent is a commit id");
    assert!(
        !rev.is_empty() && !rev.starts_with('-'),
        "a revision, no option"
    );
    let args = ["merge-base", "--is-ancestor", sha, rev];
    let ran = DaemonGit::sealed_in(dir).args(args).output()?;
    match ran.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(ran.failure()),
    }
}

/// Merge the commit `sha` into `branch` of `repo` without touching any work
/// tree: the result is a commit no ref names yet, or the conflicting files.
pub(crate) fn merge(
    shadow: &Shadow,
    repo: &Path,
    branch: &str,
    sha: &str,
    identity: &Identity,
) -> Result<Merge, ArchonError> {
    assert!(is_commit_id(sha), "a stack parent is a commit id");
    assert!(!identity.email.is_empty(), "a merge has an author");
    let ours = self::sha(repo, branch)?;
    if contains(repo, sha, &ours)? {
        return Ok(Merge::Contained);
    }
    let tree = match merge_tree(shadow, None, &ours, sha)? {
        Ok(tree) => tree,
        Err(files) => return Ok(Merge::Conflict(files)),
    };
    let message = format!("Merge commit '{sha}' into {branch}");
    let to = commit_merge(shadow, &tree, (&ours, sha), &message, identity)?;
    Ok(Merge::Merged { from: ours, to })
}

/// The tree of merging `theirs` into `ours`, over `base` when given instead
/// of their merge base, or the conflicting files, one per line.
pub(crate) fn merge_tree(
    shadow: &Shadow,
    base: Option<&str>,
    ours: &str,
    theirs: &str,
) -> Result<Result<String, String>, ArchonError> {
    let merged = merge_tree_paths(shadow, base, ours, theirs)?;
    Ok(merged.map_err(|files| files.join("\n")))
}

/// [`merge_tree`], the conflicting files each whole as git names them.
pub(crate) fn merge_tree_paths(
    shadow: &Shadow,
    base: Option<&str>,
    ours: &str,
    theirs: &str,
) -> Result<Result<String, Vec<String>>, ArchonError> {
    assert!(is_commit_id(ours) && is_commit_id(theirs), "commit ids");
    assert!(base.is_none_or(is_commit_id), "a merge base is a commit id");
    let mut args = vec![
        "merge-tree".to_owned(),
        "--write-tree".to_owned(),
        "--name-only".to_owned(),
        "--no-messages".to_owned(),
        "-z".to_owned(),
    ];
    args.extend(base.map(|base| format!("--merge-base={base}")));
    args.extend([ours.to_owned(), theirs.to_owned()]);
    let ran = shadow
        .git(None, Config::Sealed)?
        .args(args.iter().map(String::as_str))
        .output()?;
    let printed = String::from_utf8_lossy(&ran.stdout).into_owned();
    let mut fields = printed.split('\0').filter(|field| !field.is_empty());
    let tree = fields.next().unwrap_or_default().to_owned();
    // `merge-tree --write-tree` exits 1 exactly when the merge conflicts.
    match ran.status.code() {
        Some(0) if is_commit_id(&tree) => Ok(Ok(tree)),
        Some(1) => Ok(Err(fields.map(str::to_owned).collect())),
        _ => Err(ran.failure()),
    }
}

/// A merge commit of `tree` with the parents `ours` and `theirs`, made by
/// `identity`, which no ref names yet.
pub(crate) fn commit_merge(
    shadow: &Shadow,
    tree: &str,
    (ours, theirs): (&str, &str),
    message: &str,
    identity: &Identity,
) -> Result<String, ArchonError> {
    assert!(is_commit_id(tree), "a written tree");
    assert!(!identity.email.is_empty(), "a merge has an author");
    let to = shadow
        .git(None, Config::Sealed)?
        .env("GIT_AUTHOR_NAME", &identity.name)
        .env("GIT_AUTHOR_EMAIL", &identity.email)
        .env("GIT_COMMITTER_NAME", &identity.name)
        .env("GIT_COMMITTER_EMAIL", &identity.email)
        .args([
            "commit-tree",
            "--no-gpg-sign",
            tree,
            "-p",
            ours,
            "-p",
            theirs,
            "-m",
            message,
        ])
        .text()?;
    assert!(is_commit_id(&to), "commit-tree prints the commit");
    Ok(to)
}

/// Move `branch` of `repo` from `from` to `to`, and the worktree it is
/// checked out in with it; that worktree must be under `owned` and clean.
pub(crate) fn advance(
    shadow: &Shadow,
    repo: &Path,
    owned: &Path,
    branch: &str,
    from: &str,
    to: &str,
) -> Result<(), ArchonError> {
    assert!(is_commit_id(from) && is_commit_id(to), "commit ids");
    assert!(
        contains(repo, from, to)?,
        "a merge moves its branch forward"
    );
    let reference = format!("refs/heads/{branch}");
    let update = ["update-ref", "-m", "archon: restack", &reference, to, from];
    let Some(tree) = owned_worktree(repo, owned, branch)? else {
        return DaemonGit::sealed_in(repo).args(update).text().map(drop);
    };
    let index = clean::index_of(&tree)?;
    if !clean::is_clean(shadow, &tree, &index, from)? {
        return Err(ArchonError::Invalid(format!(
            "restack waits for a clean worktree: {} has uncommitted changes",
            tree.display()
        )));
    }
    checkout(shadow, &tree, &index, from, to)?;
    let Err(error) = DaemonGit::sealed_in(repo).args(update).text() else {
        return Ok(());
    };
    // The branch moved meanwhile: put the worktree back where the branch was.
    match checkout(shadow, &tree, &index, to, from) {
        Ok(()) => Err(error),
        Err(undo) => {
            Err(error.with_detail(&format!("restoring {} also failed: {undo}", tree.display())))
        }
    }
}

/// Finish an [`advance`] of `branch` from `from` to `to` that stopped once
/// its worktree, one under `owned`, held `to` in both index and files: only
/// the branch is moved. `false`, with nothing done, in any other state.
pub(crate) fn finish_advance(
    shadow: &Shadow,
    repo: &Path,
    owned: &Path,
    (branch, from, to): (&str, &str, &str),
) -> Result<bool, ArchonError> {
    assert!(is_commit_id(from) && is_commit_id(to), "commit ids");
    assert!(
        contains(repo, from, to)?,
        "a merge moves its branch forward"
    );
    let Some(tree) = owned_worktree(repo, owned, branch)? else {
        return Ok(false);
    };
    let index = clean::index_of(&tree)?;
    if !clean::is_clean(shadow, &tree, &index, to)? {
        return Ok(false);
    }
    let reference = format!("refs/heads/{branch}");
    let update = ["update-ref", "-m", "archon: reroute", &reference, to, from];
    DaemonGit::sealed_in(repo).args(update).text()?;
    Ok(true)
}

/// The worktree of `repo` with `branch` checked out, if one has; `Err` when
/// it is not under `owned`, where archond keeps every worktree it may move.
fn owned_worktree(repo: &Path, owned: &Path, branch: &str) -> Result<Option<PathBuf>, ArchonError> {
    let Some(tree) = checked_out(repo, &format!("refs/heads/{branch}"))? else {
        return Ok(None);
    };
    assert!(tree.is_absolute(), "git lists absolute worktree paths");
    let owned = std::fs::canonicalize(owned)
        .map_err(|e| ArchonError::io(format!("resolving {}", owned.display()), e))?;
    assert!(owned.is_absolute(), "a canonical path");
    if !tree.starts_with(&owned) {
        return Err(ArchonError::Invalid(format!(
            "`{branch}` is checked out in {}, which is no worktree of archond's",
            tree.display()
        )));
    }
    Ok(Some(tree))
}

/// The canonical worktree of `repo` with `reference` checked out, if one has.
fn checked_out(repo: &Path, reference: &str) -> Result<Option<PathBuf>, ArchonError> {
    assert!(reference.starts_with("refs/heads/"), "a branch");
    let listed = DaemonGit::sealed_in(repo)
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()?;
    if !listed.status.success() {
        return Err(listed.failure());
    }
    let text = String::from_utf8_lossy(&listed.stdout);
    let mut tree = None;
    for field in text.split('\0') {
        if let Some(path) = field.strip_prefix("worktree ") {
            tree = Some(PathBuf::from(path));
        } else if field.strip_prefix("branch ") == Some(reference) {
            let tree = tree.ok_or_else(|| {
                ArchonError::Protocol("git worktree list named a branch before a worktree".into())
            })?;
            let found = std::fs::canonicalize(&tree)
                .map_err(|e| ArchonError::io(format!("resolving {}", tree.display()), e))?;
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Move the clean worktree `tree` and its index from `from` to `to`.
fn checkout(
    shadow: &Shadow,
    tree: &Path,
    index: &Path,
    from: &str,
    to: &str,
) -> Result<(), ArchonError> {
    assert!(is_commit_id(from) && is_commit_id(to), "commit ids");
    assert!(tree.is_absolute() && index.is_absolute(), "absolute paths");
    shadow
        .git(Some(tree), Config::Operator)?
        .env("GIT_INDEX_FILE", path_str(index)?)
        .args(["read-tree", "-m", "-u", from, to])
        .text()
        .map(drop)
}

/// Where `repo`'s `origin` takes a push, read as data: `None` without one.
pub(crate) fn origin_url(repo: &Path) -> Result<Option<String>, ArchonError> {
    for key in ["remote.origin.pushurl", "remote.origin.url"] {
        let ran = DaemonGit::sealed_in(repo)
            .args(["config", "--get", key])
            .output()?;
        // `git config --get` exits 1 exactly when the key is unset.
        match ran.status.code() {
            Some(0) => return one_url(&ran.stdout_text_untrimmed()?).map(Some),
            Some(1) => continue,
            _ => return Err(ran.failure()),
        }
    }
    Ok(None)
}

/// `url`, when git reaches it by ssh, https or as a local repository; a
/// remote helper (`<transport>::<address>`) or an option is refused.
fn check_url(url: &str) -> Result<String, ArchonError> {
    let helper = url
        .split_once("::")
        .is_some_and(|(transport, _)| !transport.contains('/'));
    if url.is_empty() || url.starts_with('-') || helper || url.contains('\n') {
        return Err(ArchonError::Invalid(
            "Git remote URL is unsupported; use an SSH URL, HTTPS URL or local path".into(),
        ));
    }
    Ok(url.to_owned())
}

/// Whether git reaches `url` as a repository on this machine, where its
/// receive-pack would run that repository's hooks.
pub(crate) fn is_local(url: &str) -> bool {
    if let Some((scheme, _)) = url.split_once("://") {
        return scheme == "file";
    }
    // `host:path` is ssh unless a slash comes before the colon.
    match url.split_once(':') {
        Some((host, _)) => host.contains('/'),
        None => true,
    }
}

/// The directory of the local repository `url` names, for one git runs in `base`.
fn local_path(url: &str, base: &Path) -> Result<PathBuf, ArchonError> {
    assert!(
        base.is_absolute(),
        "local remotes are resolved from an absolute directory"
    );
    let path = url.strip_prefix("file://").unwrap_or(url);
    if path.contains('%') || (url.starts_with("file://") && !path.starts_with('/')) {
        return Err(ArchonError::Invalid(
            "the local remote must name a plain repository path".into(),
        ));
    }
    let path = base.join(path);
    if is_receiver(&path) {
        return receiver_git_dir(&path, base);
    }
    if path.is_dir() {
        let mut entries = std::fs::read_dir(&path)
            .map_err(|e| ArchonError::io(format!("reading {}", path.display()), e))?;
        if entries
            .next()
            .transpose()
            .map_err(|e| ArchonError::io("reading local receiver", e))?
            .is_some()
        {
            return Err(ArchonError::Invalid(format!(
                "cannot identify local receiver {url:?}"
            )));
        }
    } else if path.exists() {
        return Err(ArchonError::Invalid(format!(
            "cannot identify local receiver {url:?}"
        )));
    }
    let mut suffixed = path.as_os_str().to_owned();
    suffixed.push(".git");
    let suffixed = PathBuf::from(suffixed);
    if is_receiver(&suffixed) {
        return receiver_git_dir(&suffixed, base);
    }
    Err(ArchonError::Invalid(format!(
        "cannot identify local receiver {url:?}"
    )))
}

fn receiver_git_dir(path: &Path, base: &Path) -> Result<PathBuf, ArchonError> {
    assert!(path.is_absolute());
    assert!(base.is_absolute());
    let dot_git = path.join(".git");
    let candidate = if dot_git.exists() { &dot_git } else { path };
    let candidate = candidate.to_str().ok_or_else(|| {
        ArchonError::Invalid(format!("local receiver {} is not UTF-8", path.display()))
    })?;
    let ran = DaemonGit::configured_in(base)
        .args(["rev-parse", "--resolve-git-dir", candidate])
        .output()?;
    if !ran.status.success() {
        return Err(ran.failure());
    }
    let output = ran.stdout_text_untrimmed()?;
    let resolved = PathBuf::from(git_line(&output).ok_or_else(|| {
        ArchonError::Invalid("Git did not print one local receiver directory".into())
    })?);
    if !resolved.is_absolute() {
        return Err(ArchonError::Invalid(format!(
            "invalid local receiver {}",
            path.display()
        )));
    }
    Ok(resolved)
}

fn is_receiver(path: &Path) -> bool {
    path.is_dir()
        && (path.join(".git").exists()
            || (path.join("HEAD").is_file()
                && path.join("objects").is_dir()
                && (path.join("refs").is_dir() || path.join("commondir").is_file())))
}

/// Push `commit` to `refs/heads/<branch>` of `url`, never forced, from the
/// shadow with the operator's credentials, or only `token`'s when given; a
/// local receiver runs no hook.
pub(crate) fn push(
    shadow: &Shadow,
    url: &str,
    branch: &str,
    commit: &str,
    token: Option<&Token>,
) -> Result<Ran, ArchonError> {
    push_with(shadow, PushUrl::Origin(url), (branch, commit), None, token)
}

/// A push URL, optionally pinned to the effective URL already checked.
#[derive(Clone, Copy)]
pub(crate) enum PushUrl<'a> {
    Origin(&'a str),
    Resolved { origin: &'a str, effective: &'a str },
}

/// [`push`] unless `check` refuses.
/// The check's guard is held through the start of `git push`.
pub(crate) fn push_unless<G>(
    shadow: &Shadow,
    url: PushUrl<'_>,
    (branch, commit): (&str, &str),
    token: Option<&Token>,
    check: impl FnOnce() -> Result<Result<G, String>, ArchonError>,
) -> Result<Result<Ran, String>, ArchonError> {
    super::check_branch(branch)?;
    assert!(is_commit_id(commit), "the checked commit is pushed");
    let refspec = format!("{commit}:refs/heads/{branch}");
    push_command(shadow, url, &refspec, None, token)?.output_unless(check)
}

/// Where the screenshots a delivery shows are pushed, one ref per upload.
pub(crate) const EVIDENCE_REFS: &str = "refs/archon/evidence/";

/// Push `commit` to `target`, a new ref under [`EVIDENCE_REFS`] that only
/// Archon writes and names by the commit it holds: never forced, and what
/// `url` already has is a success.
pub(crate) fn push_evidence(
    shadow: &Shadow,
    url: PushUrl<'_>,
    (commit, target): (&str, &str),
    token: Option<&Token>,
) -> Result<Ran, ArchonError> {
    assert!(is_commit_id(commit), "an evidence commit is pushed");
    let name = target.strip_prefix(EVIDENCE_REFS).unwrap_or("");
    let plain = |part: &str| {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    assert!(
        name.split('/').count() == 2 && name.split('/').all(plain) && name.ends_with(commit),
        "an evidence ref: {target}"
    );
    push_refspec(shadow, url, &format!("{commit}:{target}"), None, token)
}

/// A temporary remote with an explicit push URL to bypass `pushInsteadOf`.
struct Pinned {
    /// New for each command, so no config file can set anything for it.
    name: String,
    settings: Vec<(String, String)>,
}

impl Pinned {
    fn new(origin: &str, effective: Option<&str>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        assert!(
            !origin.is_empty() && !origin.contains('\n'),
            "a checked origin"
        );
        assert!(
            effective.is_none_or(|url| !url.is_empty() && !url.contains('\n')),
            "a checked effective URL"
        );
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let name = format!("archon-pinned-{}-{n}-{nanos}", std::process::id());
        // The unique alias rewrites once to the validated URL, even if another
        // insteadOf rule is added for the original or resolved URL.
        let (target, mut settings) = match effective {
            Some(url) => (
                name.as_str(),
                vec![(format!("url.{url}.insteadOf"), name.clone())],
            ),
            None => (origin, Vec::new()),
        };
        settings.push((format!("remote.{name}.url"), origin.to_owned()));
        settings.push((format!("remote.{name}.pushurl"), target.to_owned()));
        Self { name, settings }
    }
}

/// `url` after the operator's `url.<base>.pushInsteadOf`, the longest prefix
/// winning as in git; `None` if none matches.
fn push_instead_of(shadow: &Shadow, url: &str) -> Result<Option<String>, ArchonError> {
    let args = ["config", "-z", "--get-regexp", r"^url\..*\.pushinsteadof$"];
    let ran = shadow.git(None, Config::Operator)?.args(args).output()?;
    match ran.status.code() {
        Some(0) => {}
        Some(1) => return Ok(None),
        _ => return Err(ran.failure()),
    }
    let listed = ran.stdout_text_untrimmed()?;
    let mut best: Option<(usize, String)> = None;
    for entry in listed.split('\0').filter(|entry| !entry.is_empty()) {
        let Some((key, prefix)) = entry.split_once('\n') else {
            continue;
        };
        let base = key.strip_prefix("url.").and_then(|k| k.rsplit_once('.'));
        let Some((base, _)) = base else { continue };
        if url.starts_with(prefix) && best.as_ref().is_none_or(|(len, _)| prefix.len() > *len) {
            best = Some((prefix.len(), format!("{base}{}", &url[prefix.len()..])));
        }
    }
    Ok(best.map(|(_, rewritten)| rewritten))
}

/// Where [`push_from`] to `url` without a token goes, as git resolves it with
/// the operator's config in the same shadow: `url` after their `insteadOf`.
pub(crate) fn pinned_url(shadow: &Shadow, url: &str) -> Result<String, ArchonError> {
    let url = check_url(url)?;
    let pinned = Pinned::new(&url, None);
    let ran = shadow
        .git(None, Config::Operator)?
        .secret_config(&pinned.settings)
        .args(["ls-remote", "--get-url", &pinned.name])
        .output()?;
    if !ran.status.success() {
        return Err(ran.failure());
    }
    one_url(&ran.stdout_text_untrimmed()?)
}

/// A single Git URL line. Spaces can be part of a local destination.
fn one_url(output: &str) -> Result<String, ArchonError> {
    let url = git_line(output).ok_or_else(|| {
        ArchonError::Invalid("Git did not print one complete remote URL line".into())
    })?;
    check_url(url)
}

fn git_line(output: &str) -> Option<&str> {
    output
        .strip_suffix('\n')
        .filter(|line| !line.is_empty() && !line.contains('\n'))
}

/// [`push`] of `commit` to `branch` only while `url` holds `expected` there,
/// which the receiver checks in the same update. The caller proves `commit`
/// descends from `expected`, so the update is a fast-forward. It goes where
/// [`pinned_url`] says.
pub(crate) fn push_from(
    shadow: &Shadow,
    url: &str,
    (branch, commit): (&str, &str),
    expected: &str,
    token: Option<&Token>,
) -> Result<Ran, ArchonError> {
    assert!(is_commit_id(expected), "a lease names a commit");
    assert_ne!(expected, commit, "an update moves the branch");
    let effective = match token {
        Some(_) => check_url(url)?,
        None => pinned_url(shadow, url)?,
    };
    let route = PushUrl::Resolved {
        origin: url,
        effective: &effective,
    };
    let lease = format!("--force-with-lease=refs/heads/{branch}:{expected}");
    push_with(shadow, route, (branch, commit), Some(&lease), token)
}

/// [`push`], with `lease` the extra `--force-with-lease` argument, if any.
fn push_with(
    shadow: &Shadow,
    url: PushUrl<'_>,
    (branch, commit): (&str, &str),
    lease: Option<&str>,
    token: Option<&Token>,
) -> Result<Ran, ArchonError> {
    super::check_branch(branch)?;
    assert!(
        lease.is_none_or(|l| l.starts_with("--force-with-lease=refs/heads/")),
        "only a lease on the pushed branch"
    );
    assert!(is_commit_id(commit), "the checked commit is pushed");
    let refspec = format!("{commit}:refs/heads/{branch}");
    push_refspec(shadow, url, &refspec, lease, token)
}

/// [`push_with`] of `refspec`, which names no `+`: nothing is forced.
fn push_refspec(
    shadow: &Shadow,
    url: PushUrl<'_>,
    refspec: &str,
    lease: Option<&str>,
    token: Option<&Token>,
) -> Result<Ran, ArchonError> {
    push_command(shadow, url, refspec, lease, token)?.output()
}

/// The `git push` that [`push_refspec`] runs, ready to start: where it goes,
/// its receiver and its credentials are read, so running it looks up no more.
fn push_command(
    shadow: &Shadow,
    url: PushUrl<'_>,
    refspec: &str,
    lease: Option<&str>,
    token: Option<&Token>,
) -> Result<DaemonGit, ArchonError> {
    assert!(
        !refspec.starts_with(['+', '-']) && refspec.contains(":refs/"),
        "an unforced refspec"
    );
    let (origin, effective) = match url {
        PushUrl::Origin(origin) => (origin, None),
        PushUrl::Resolved { origin, effective } => (origin, Some(effective)),
    };
    let origin = check_url(origin)?;
    // The operator's `insteadOf` and `pushInsteadOf` may send the push to this machine.
    let pushed_to = match (token, effective) {
        (_, Some(effective)) => check_url(effective)?,
        (Some(_), None) => origin.clone(),
        (None, None) => match push_instead_of(shadow, &origin)? {
            Some(rewritten) => check_url(&rewritten)?,
            None => pinned_url(shadow, &origin)?,
        },
    };
    let receive_pack = format!("--receive-pack={}", receive_pack(shadow, &pushed_to)?);
    let pinned = effective
        .filter(|_| token.is_none())
        .map(|url| Pinned::new(&origin, Some(url)));
    let remote = match (&pinned, token) {
        (Some(pinned), _) => pinned.name.as_str(),
        (None, Some(_)) => pushed_to.as_str(),
        (None, None) => origin.as_str(),
    };
    let mut command = vec!["push", "--porcelain", "--no-verify", &receive_pack];
    command.extend(lease);
    command.extend([remote, refspec]);
    let Some(token) = token else {
        let git = shadow.git(None, Config::Operator)?.network();
        let git = match &pinned {
            Some(pinned) => git.secret_config(&pinned.settings),
            None => git,
        };
        return Ok(git.args(command));
    };
    // No operator config: no credential helper, URL rewrite or proxy of theirs.
    assert!(
        pushed_to.starts_with("https://github.com/"),
        "only github.com"
    );
    let git = shadow.git(None, Config::Sealed)?.network();
    Ok(git.secret_config(&token.push_settings()).args(command))
}

/// Disable hooks in a local receiver, whose config is separate from the shadow.
fn receive_pack(shadow: &Shadow, destination: &str) -> Result<String, ArchonError> {
    assert!(
        !destination.is_empty() && !destination.contains('\n'),
        "a checked URL"
    );
    if !is_local(destination) {
        return Ok("git-receive-pack".into());
    }
    let git = shadow.git(None, Config::Operator)?;
    let receiver = local_path(destination, git.place())?;
    assert!(
        receiver.is_absolute(),
        "the receiver is resolved from the shadow"
    );
    let hooks = config_hook_options(&receiver, Config::Operator)?;
    let words = ["git".to_owned()]
        .into_iter()
        .chain(no_programs())
        .chain(hooks);
    let words: Vec<String> = words.map(|word| shell_quote(&word)).collect();
    Ok(format!("{} receive-pack", words.join(" ")))
}

/// Make `sha`, the head of `branch` on `origin`, readable in `repo`. No ref
/// or `FETCH_HEAD` is written; the objects land in the repository's store.
pub(crate) fn fetch(
    shadow: &Shadow,
    repo: &Path,
    branch: &str,
    sha: &str,
) -> Result<(), ArchonError> {
    super::check_branch(branch)?;
    fetch_ref(shadow, repo, &format!("refs/heads/{branch}"), sha)
}

/// [`fetch`] of `origin`'s full ref `remote_ref`, such as `refs/pull/7/head`.
pub(crate) fn fetch_ref(
    shadow: &Shadow,
    repo: &Path,
    remote_ref: &str,
    sha: &str,
) -> Result<(), ArchonError> {
    assert!(is_commit_id(sha), "a commit id");
    let plain = remote_ref
        .strip_prefix("refs/")
        .is_some_and(|rest| super::check_branch(rest).is_ok());
    assert!(plain, "a full ref name: {remote_ref:?}");
    let spec = format!("{sha}^{{commit}}");
    if DaemonGit::sealed_in(repo)
        .args(["cat-file", "-e", &spec])
        .output()?
        .status
        .success()
    {
        return Ok(());
    }
    let Some(url) = origin_url(repo)? else {
        return Err(ArchonError::Invalid(format!(
            "{sha} is on no branch here and the repository has no `origin`"
        )));
    };
    let mut args = vec![
        "fetch".to_owned(),
        "--quiet".to_owned(),
        "--no-tags".to_owned(),
        "--no-write-fetch-head".to_owned(),
        "--no-recurse-submodules".to_owned(),
        "--upload-pack=git-upload-pack".to_owned(),
    ];
    // The shadow has no refs: the repository's branch heads say what it has.
    args.extend(
        local_heads(repo)?
            .into_iter()
            .map(|head| format!("--negotiation-tip={head}")),
    );
    args.extend([url, remote_ref.to_owned()]);
    let fetched = shadow.git(None, Config::Operator)?.network();
    fetched.args(args.iter().map(String::as_str)).text()?;
    let found = DaemonGit::sealed_in(repo)
        .args(["rev-parse", "--verify", &spec])
        .text()?;
    if found != sha {
        return Err(ArchonError::Unavailable(format!(
            "`origin` no longer has {sha} on `{remote_ref}`"
        )));
    }
    Ok(())
}

/// `origin`'s head of `branch`, its objects fetched into `repo` and recorded as
/// `refs/remotes/origin/<branch>`, as `git fetch` would; no other ref or work tree
/// is touched. `None` when the repository has no `origin`.
pub(crate) fn fetch_head(
    shadow: &Shadow,
    repo: &Path,
    branch: &str,
) -> Result<Option<String>, ArchonError> {
    super::check_branch(branch)?;
    let Some(url) = origin_url(repo)? else {
        return Ok(None);
    };
    let Some(sha) = remote_head(shadow, &url, branch)? else {
        return Err(ArchonError::Invalid(format!(
            "`origin` has no branch `{branch}`"
        )));
    };
    fetch(shadow, repo, branch, &sha)?;
    let tracking = format!("refs/remotes/origin/{branch}");
    let update = ["update-ref", "-m", "archon: fetch", &tracking, &sha];
    DaemonGit::sealed_in(repo).args(update).text()?;
    assert!(is_commit_id(&sha), "ls-remote names a full commit id");
    Ok(Some(sha))
}

/// The commit `url` names as the head of `branch`; `None` when it has no such branch.
pub(crate) fn remote_head(
    shadow: &Shadow,
    url: &str,
    branch: &str,
) -> Result<Option<String>, ArchonError> {
    remote_head_as(shadow, url, branch, None)
}

/// [`remote_head`], read as `token`'s login when given, with none of the
/// operator's config, as [`push`] with that token goes.
pub(crate) fn remote_head_as(
    shadow: &Shadow,
    url: &str,
    branch: &str,
    token: Option<&Token>,
) -> Result<Option<String>, ArchonError> {
    super::check_branch(branch)?;
    let wanted = format!("refs/heads/{branch}");
    let args = ["ls-remote", "--upload-pack=git-upload-pack", url, &wanted];
    let listed = match token {
        None => shadow
            .git(None, Config::Operator)?
            .network()
            .args(args)
            .text()?,
        Some(token) => {
            assert!(url.starts_with("https://github.com/"), "only github.com");
            let git = shadow.git(None, Config::Sealed)?.network();
            let ran = git
                .secret_config(&token.push_settings())
                .args(args)
                .output()?;
            if !ran.status.success() {
                let said = token.redact(&ran.stderr_text());
                let what = format!("git ls-remote of `{branch}` as {}", token.user());
                return Err(ArchonError::io(what, std::io::Error::other(said)));
            }
            ran.stdout_text()?
        }
    };
    let head = listed.lines().find_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        (name == wanted && is_commit_id(sha)).then(|| sha.to_owned())
    });
    debug_assert!(head.as_deref().is_none_or(is_commit_id));
    Ok(head)
}

/// Create `branch` on `origin` at `origin`'s head of `from` when `origin` has
/// no `branch`, never forced, as `token`'s login when given. `false`: it had
/// one, or there is no `origin`.
pub(crate) fn ensure_remote_branch(
    shadow: &Shadow,
    repo: &Path,
    (branch, from): (&str, &str),
    token: Option<&Token>,
) -> Result<bool, ArchonError> {
    super::check_branch(from)?;
    assert_ne!(
        branch, from,
        "validated: the integration branch is not the release branch"
    );
    let Some(url) = origin_url(repo)? else {
        return Ok(false);
    };
    if remote_head(shadow, &url, branch)?.is_some() {
        return Ok(false);
    }
    let Some(sha) = remote_head(shadow, &url, from)? else {
        return Err(ArchonError::Invalid(format!(
            "`origin` has neither `{branch}` nor `{from}` to create it from"
        )));
    };
    // The local `from` may be behind: the push needs `origin`'s commit here.
    fetch(shadow, repo, from, &sha)?;
    let push_to = match token {
        Some(token) => crate::gh_account::push_url(repo, token.user())?
            .map_err(|why| ArchonError::Invalid(format!("BLOCKED: {why}")))?,
        None => url.clone(),
    };
    create_remote_branch(shadow, (&push_to, &url), (branch, &sha), token)
}

/// Push `commit` as `branch` to `push_to`, which must not have it yet, as
/// `token`'s login when given; `read` is where to look for it after a failed
/// push. `false`: another creator made it first, and its branch is left as it is.
fn create_remote_branch(
    shadow: &Shadow,
    (push_to, read): (&str, &str),
    (branch, commit): (&str, &str),
    token: Option<&Token>,
) -> Result<bool, ArchonError> {
    assert!(is_commit_id(commit), "a commit id");
    assert!(
        token.is_none() || push_to.starts_with("https://github.com/"),
        "a token only goes to github.com"
    );
    // An empty expected value refuses a branch that exists, even a fast-forward.
    let lease = format!("--force-with-lease=refs/heads/{branch}:");
    let pushed = push_with(
        shadow,
        PushUrl::Origin(push_to),
        (branch, commit),
        Some(&lease),
        token,
    )?;
    if pushed.status.success() {
        return Ok(true);
    }
    if remote_head(shadow, read, branch)?.is_some() {
        return Ok(false);
    }
    let Some(token) = token else {
        return Err(pushed.failure());
    };
    let said = token.redact(&pushed.stderr_text());
    let what = format!("git push creating `{branch}` as {}", token.user());
    Err(ArchonError::io(what, std::io::Error::other(said)))
}

/// Up to a few commits `repo`'s branches name, for a fetch to negotiate with.
fn local_heads(repo: &Path) -> Result<Vec<String>, ArchonError> {
    const MAX_TIPS: usize = 64;
    let args = [
        "for-each-ref",
        "--format=%(objectname)",
        "--sort=-committerdate",
        "refs/heads/",
        "refs/remotes/",
    ];
    let listed = DaemonGit::sealed_in(repo).args(args).text()?;
    let heads: Vec<String> = listed
        .lines()
        .filter(|l| is_commit_id(l))
        .take(MAX_TIPS)
        .map(str::to_owned)
        .collect();
    assert!(heads.len() <= MAX_TIPS);
    Ok(heads)
}

fn path_str(path: &Path) -> Result<&str, ArchonError> {
    path.to_str()
        .ok_or_else(|| ArchonError::Invalid(format!("{} is not UTF-8", path.display())))
}

#[cfg(test)]
#[path = "stack_advance_tests.rs"]
mod advance_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_ssh_https_or_local_origin_is_used() {
        for url in [
            "git@github.com:o/r.git",
            "https://github.com/o/r",
            "/srv/r.git",
            "file:///srv/r",
        ] {
            assert_eq!(check_url(url).unwrap(), url);
        }
        for url in ["ext::sh -c x", "fd::3", "-uevil", "", "https://x\nmore"] {
            assert!(check_url(url).is_err(), "{url:?}");
        }
        assert!(is_local("/srv/r.git") && is_local("file:///srv/r") && is_local("./a:b"));
        assert!(!is_local("git@github.com:o/r.git") && !is_local("ssh://h/r"));
    }

    /// The remote has one `url` and one `pushurl` entry, as git before 2.46
    /// would otherwise keep an empty one first and resolve it to nothing.
    #[test]
    fn a_pinned_remote_defines_each_url_once_and_never_empty() {
        let url = "https://github.com/o/r.git";
        let pinned = Pinned::new(url, None);
        assert_eq!(
            pinned.settings,
            [
                (format!("remote.{}.url", pinned.name), url.to_owned()),
                (format!("remote.{}.pushurl", pinned.name), url.to_owned()),
            ]
        );
        let destination = "/srv/r.git ";
        let resolved = Pinned::new(url, Some(destination));
        assert_eq!(
            resolved.settings,
            [
                (
                    format!("url.{destination}.insteadOf"),
                    resolved.name.clone()
                ),
                (format!("remote.{}.url", resolved.name), url.to_owned()),
                (
                    format!("remote.{}.pushurl", resolved.name),
                    resolved.name.clone()
                ),
            ]
        );
    }

    #[test]
    fn remote_url_lines_keep_spaces_and_hide_invalid_destinations() {
        assert_eq!(one_url("/srv/r.git \n").unwrap(), "/srv/r.git ");
        for bad in [
            "",
            "a\nb\n",
            "hg::https://demo:example-secret@mirror.invalid/r\n",
            "https://demo:example-secret@mirror.invalid/r\nother\n",
        ] {
            let error = one_url(bad).unwrap_err();
            assert!(matches!(error, ArchonError::Invalid(_)));
            assert!(!error.to_string().contains("example-secret"));
        }
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@archon.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A branch another creator made between the absence check and the push,
    /// even at an ancestor of ours, is adopted and never moved.
    #[test]
    fn creating_a_remote_branch_never_moves_one_made_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, origin) = (dir.path().join("repo"), dir.path().join("origin.git"));
        run_git(dir.path(), &["init", "--quiet", "--bare", "origin.git"]);
        run_git(dir.path(), &["init", "--quiet", "-b", "main", "repo"]);
        run_git(&repo, &["commit", "--quiet", "--allow-empty", "-m", "one"]);
        let first = run_git(&repo, &["rev-parse", "HEAD"]);
        run_git(&repo, &["commit", "--quiet", "--allow-empty", "-m", "two"]);
        let second = run_git(&repo, &["rev-parse", "HEAD"]);
        let url = origin.to_str().unwrap();
        run_git(
            &repo,
            &["push", "--quiet", url, &format!("{first}:refs/heads/next")],
        );
        let shadow = Shadow::of(&dir.path().join("data"), &repo).unwrap();

        assert!(!create_remote_branch(&shadow, (url, url), ("next", &second), None).unwrap());
        assert_eq!(remote_head(&shadow, url, "next").unwrap(), Some(first));
        assert!(create_remote_branch(&shadow, (url, url), ("fresh", &second), None).unwrap());
        assert_eq!(remote_head(&shadow, url, "fresh").unwrap(), Some(second));
    }

    /// A tip that moved off the expected commit after it was read, even to
    /// an ancestor of the pushed one, refuses the update and is kept.
    #[test]
    fn a_push_from_a_commit_refuses_a_tip_that_moved_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, origin) = (dir.path().join("repo"), dir.path().join("origin.git"));
        run_git(dir.path(), &["init", "--quiet", "--bare", "origin.git"]);
        run_git(dir.path(), &["init", "--quiet", "-b", "main", "repo"]);
        let mut commits = Vec::new();
        for message in ["frozen", "between", "ours"] {
            run_git(
                &repo,
                &["commit", "--quiet", "--allow-empty", "-m", message],
            );
            commits.push(run_git(&repo, &["rev-parse", "HEAD"]));
        }
        let [frozen, between, ours] = commits.as_slice() else {
            unreachable!("three commits")
        };
        let url = origin.to_str().unwrap();
        let tip = |sha: &str| format!("{sha}:refs/heads/feature");
        run_git(&repo, &["push", "--quiet", url, &tip(between)]);
        let shadow = Shadow::of(&dir.path().join("data"), &repo).unwrap();

        assert_eq!(
            pinned_url(&shadow, url).unwrap(),
            url,
            "nothing rewrites it"
        );
        let moved = push_from(&shadow, url, ("feature", ours), frozen, None).unwrap();
        assert!(!moved.status.success(), "the lease refuses it");
        assert_eq!(
            remote_head(&shadow, url, "feature").unwrap().as_ref(),
            Some(between)
        );
        run_git(&repo, &["push", "--quiet", "--force", url, &tip(frozen)]);
        let pushed = push_from(&shadow, url, ("feature", ours), frozen, None).unwrap();
        assert!(pushed.status.success(), "{pushed:?}");
        assert_eq!(
            remote_head(&shadow, url, "feature").unwrap().as_ref(),
            Some(ours)
        );
    }

    const HOOKED_ENV: &str = "ARCHON_TEST_HOOKED_ORIGIN";

    #[test]
    fn a_suffixed_local_receiver_is_probed_without_parent_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        run_git(&home, &["init", "--quiet", "-b", "main", "repo"]);
        let repo = home.join("repo");
        run_git(&repo, &["commit", "--quiet", "--allow-empty", "-m", "one"]);
        let commit = run_git(&repo, &["rev-parse", "HEAD"]);
        run_git(&repo, &["init", "--quiet", "--bare", "target.git"]);
        let target = repo.join("target.git");
        let marker = home.join("hook-ran");
        let command = format!("touch '{}'", marker.display());
        run_git(&target, &["config", "hook.arbitrary.command", &command]);
        run_git(&target, &["config", "hook.arbitrary.event", "pre-receive"]);
        let shadow = Shadow::of(&home.join("data"), &repo).unwrap();
        let alias = repo.join("target");
        let url = alias.to_str().unwrap();
        let first = push(&shadow, url, "first", &commit, None).unwrap();
        assert!(first.status.success(), "{first:?}");
        std::fs::create_dir(&alias).unwrap();
        let second = push(&shadow, url, "second", &commit, None).unwrap();
        assert!(second.status.success(), "{second:?}");
        assert_eq!(
            run_git(&target, &["rev-parse", "refs/heads/second"]),
            commit
        );
        assert!(!marker.exists(), "receiver hook must not run");
    }

    #[test]
    fn an_unidentifiable_local_receiver_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        run_git(&home, &["init", "--quiet", "repo"]);
        let repo = home.join("repo");
        let target = repo.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("unrelated"), "not a repository").unwrap();
        assert!(local_path(target.to_str().unwrap(), &repo).is_err());
        std::fs::write(target.join(".git"), "not a gitfile").unwrap();
        assert!(local_path(target.to_str().unwrap(), &repo).is_err());
    }

    #[test]
    fn a_nested_git_directory_cannot_hide_receiver_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        run_git(&home, &["init", "--quiet", "-b", "main", "source"]);
        let source = home.join("source");
        run_git(
            &source,
            &["commit", "--quiet", "--allow-empty", "-m", "one"],
        );
        let commit = run_git(&source, &["rev-parse", "HEAD"]);
        run_git(&home, &["init", "--quiet", "receiver"]);
        let receiver = home.join("receiver");
        let git_dir = receiver.join(".git");
        let marker = home.join("hook-ran");
        let command = format!("touch '{}'", marker.display());
        run_git(&receiver, &["config", "hook.bypass.command", &command]);
        run_git(&receiver, &["config", "hook.bypass.event", "pre-receive"]);
        run_git(&git_dir, &["init", "--quiet", "--bare", ".git"]);
        let shadow = Shadow::of(&home.join("data"), &source).unwrap();
        let pushed = push(&shadow, receiver.to_str().unwrap(), "proof", &commit, None).unwrap();
        assert!(pushed.status.success(), "{pushed:?}");
        assert!(!marker.exists(), "the outer receiver hook must not run");
    }

    /// A push is refused by what it asks once it is prepared, and never asks
    /// when preparing it failed: the answer is the last thing before `git push`.
    #[test]
    fn a_push_refused_as_it_would_start_reaches_no_receiver() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        run_git(&home, &["init", "--quiet", "-b", "main", "source"]);
        let source = home.join("source");
        run_git(
            &source,
            &["commit", "--quiet", "--allow-empty", "-m", "one"],
        );
        let commit = run_git(&source, &["rev-parse", "HEAD"]);
        run_git(&home, &["init", "--quiet", "--bare", "receiver"]);
        let receiver = home.join("receiver");
        let url = receiver.to_str().unwrap();
        let shadow = Shadow::of(&home.join("data"), &source).unwrap();
        let landed = || remote_head(&shadow, url, "proof").unwrap().is_some();

        let unprepared = push_unless::<()>(
            &shadow,
            PushUrl::Origin(""),
            ("proof", &commit),
            None,
            || panic!("asked before the push was prepared"),
        );
        assert!(matches!(unprepared, Err(ArchonError::Invalid(_))));
        let route = PushUrl::Origin(url);
        let refused = push_unless::<()>(&shadow, route, ("proof", &commit), None, || {
            Ok(Err("the pass was lost".to_owned()))
        });
        assert_eq!(refused.unwrap().err().as_deref(), Some("the pass was lost"));
        assert!(!landed(), "a refused push starts no git");

        let mut asked = false;
        let pushed = push_unless(&shadow, route, ("proof", &commit), None, || {
            asked = !landed();
            Ok(Ok(()))
        });
        let pushed = pushed.unwrap().expect("nothing refused it");
        assert!(pushed.status.success(), "{pushed:?}");
        assert!(
            asked && landed(),
            "asked before the push, which then landed"
        );
    }

    /// An operator `insteadOf` sending the GitHub URL to a repository on this
    /// machine still runs none of its hooks; run under that global config.
    #[test]
    fn a_push_rewritten_to_a_local_repository_runs_none_of_its_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let inner = module_path!().split_once("::").unwrap().1;
        let inner = format!("{inner}::a_rewritten_push_under_the_operator_s_config");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([inner.as_str(), "--exact", "--ignored", "--quiet"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env(HOOKED_ENV, &home)
            .status()
            .expect("the inner test runs");
        assert!(status.success(), "the inner test failed");
    }

    #[test]
    #[ignore = "run by a_push_rewritten_to_a_local_repository_runs_none_of_its_hooks"]
    fn a_rewritten_push_under_the_operator_s_config() {
        let home = PathBuf::from(std::env::var_os(HOOKED_ENV).expect("run by the outer test"));
        let (repo, origin) = (home.join("repo"), home.join("origin.git"));
        run_git(&home, &["init", "--quiet", "--bare", "origin.git"]);
        let marker = home.join("hook-ran");
        let hook = origin.join("hooks/pre-receive");
        let script = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
        archon_core::testing::write_script(&hook, &script);
        // Hooks the receiver's config names, whatever the name holds, run no
        // program, and the name is no shell code.
        let injected = home.join("injected");
        let planted = format!("touch '{}'", marker.display());
        let hostile = format!("x$(touch {})", injected.display());
        for name in [hostile.as_str(), "has space", "it's;quoted"] {
            for (key, value) in [("command", planted.as_str()), ("event", "pre-receive")] {
                let key = format!("hook.{name}.{key}");
                run_git(&origin, &["config", &key, value]);
            }
        }
        let github = "https://github.com/o/r.git";
        // Conflicting rewrites: a pinned push follows `insteadOf` to `origin`, a
        // raw one `pushInsteadOf` to `other`, and both receivers hold hooks.
        let both = "https://github.com/o/both.git";
        let other = home.join("other.git");
        run_git(&home, &["init", "--quiet", "--bare", "other.git"]);
        let marker_other = home.join("other-hook-ran");
        let script = format!("#!/bin/sh\ntouch '{}'\n", marker_other.display());
        archon_core::testing::write_script(&other.join("hooks/pre-receive"), &script);
        for key in ["command", "event"] {
            let value = if key == "event" {
                "pre-receive"
            } else {
                planted.as_str()
            };
            run_git(&other, &["config", &format!("hook.planted.{key}"), value]);
        }
        let rewrite = format!(
            "[url \"{o}\"]\n\tinsteadOf = {github}\n\tinsteadOf = {both}\n[url \"{x}\"]\n\tpushInsteadOf = {both}\n",
            o = origin.display(),
            x = other.display()
        );
        std::fs::create_dir_all(home.join("git")).unwrap();
        std::fs::write(home.join("git/config"), rewrite).unwrap();
        run_git(&home, &["init", "--quiet", "-b", "main", "repo"]);
        let mut commits = Vec::new();
        for message in ["frozen", "ours"] {
            run_git(
                &repo,
                &["commit", "--quiet", "--allow-empty", "-m", message],
            );
            commits.push(run_git(&repo, &["rev-parse", "HEAD"]));
        }
        let [frozen, ours] = commits.as_slice() else {
            unreachable!("two commits")
        };
        let to_origin = format!("{frozen}:refs/heads/feature");
        run_git(
            &repo,
            &["push", "--quiet", origin.to_str().unwrap(), &to_origin],
        );
        std::fs::remove_file(&marker).ok();
        let shadow = Shadow::of(&home.join("data"), &repo).unwrap();

        assert_eq!(
            pinned_url(&shadow, github).unwrap(),
            origin.to_str().unwrap()
        );
        let pushed = push_from(&shadow, github, ("feature", ours), frozen, None).unwrap();
        assert!(pushed.status.success(), "{pushed:?}");
        assert_eq!(
            remote_head(&shadow, github, "feature").unwrap().as_ref(),
            Some(ours)
        );
        assert!(!marker.exists(), "the receiver ran its pre-receive hook");
        let seed = format!("{frozen}:refs/heads/conflict");
        run_git(&repo, &["push", "--quiet", origin.to_str().unwrap(), &seed]);
        std::fs::remove_file(&marker).ok();
        let pinned = push_from(&shadow, both, ("conflict", ours), frozen, None);
        assert!(pinned.unwrap().status.success());
        assert_eq!(
            run_git(&origin, &["rev-parse", "refs/heads/conflict"]),
            *ours,
            "a pinned push follows insteadOf"
        );
        let raw = push(&shadow, both, "raw", ours, None).unwrap();
        assert!(raw.status.success(), "{raw:?}");
        assert_eq!(
            run_git(&other, &["rev-parse", "refs/heads/raw"]),
            *ours,
            "a raw push follows pushInsteadOf"
        );
        assert!(
            !marker.exists() && !marker_other.exists(),
            "a receiver hook ran"
        );
        assert!(!injected.exists(), "a hook name ran as shell code");
        assert_resolved_push_ignores_later_rewrites(&shadow, &home, github, (&other, ours));
    }

    fn assert_resolved_push_ignores_later_rewrites(
        shadow: &Shadow,
        home: &Path,
        url: &str,
        (other, commit): (&Path, &str),
    ) {
        let other_url = other.to_str().unwrap();
        let spaced_name = "other.git ";
        run_git(home, &["init", "--quiet", "--bare", spaced_name]);
        let checked = home.join(spaced_name);
        let config = home.join("git/config");
        let rewrite = format!("[url \"{}\"]\n\tinsteadOf = {url}\n", checked.display());
        std::fs::write(&config, rewrite).unwrap();
        let resolved = pinned_url(shadow, url).unwrap();
        assert_eq!(Path::new(&resolved), checked);
        assert_eq!(local_path(&resolved, home).unwrap(), checked);
        let route = PushUrl::Resolved {
            origin: url,
            effective: &resolved,
        };
        let rewrite =
            format!("[url \"{other_url}\"]\n\tinsteadOf = {url}\n\tinsteadOf = \"{resolved}\"\n");
        let pushed = push_unless(shadow, route, ("fixed-target", commit), None, || {
            // The last check runs after the command is built, before it starts.
            std::fs::write(&config, rewrite).unwrap();
            assert_eq!(pinned_url(shadow, url).unwrap(), other_url);
            Ok(Ok(()))
        })
        .unwrap()
        .unwrap();
        assert!(pushed.status.success(), "{pushed:?}");
        let reference = "refs/heads/fixed-target";
        assert_eq!(run_git(&checked, &["rev-parse", reference]), commit);
        assert!(run_git(other, &["for-each-ref", reference]).is_empty());

        assert_pinned_remote_selects_credentials(shadow, home, url, &resolved);
    }

    fn assert_pinned_remote_selects_credentials(
        shadow: &Shadow,
        home: &Path,
        origin: &str,
        resolved: &str,
    ) {
        let credentials = home.join("credentials.config");
        std::fs::write(
            &credentials,
            "[credential]\n\thelper = selected-for-origin\n",
        )
        .unwrap();
        let condition = format!(
            "[includeIf \"hasconfig:remote.*.url:{origin}\"]\n\tpath = {}\n",
            credentials.display()
        );
        std::fs::write(home.join("git/config"), condition).unwrap();
        let pinned = Pinned::new(origin, Some(resolved));
        let selected = shadow
            .git(None, Config::Operator)
            .unwrap()
            .secret_config(&pinned.settings)
            .args(["config", "--get", "credential.helper"])
            .text()
            .unwrap();
        assert_eq!(selected, "selected-for-origin");
        assert_ne!(
            origin, resolved,
            "the credential rule matches the original URL"
        );
    }
}
