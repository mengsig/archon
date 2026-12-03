//! What archond proves about a run worktree before it delivers anything
//! (ARCHITECTURE §8.7): it is the run's own worktree, on the run branch,
//! with no uncommitted change, holding the tree the pipeline verified, ahead
//! of its base, and every commit it adds carries the repository's identity
//! and, under the attribution policy `none`, no attribution line.
//! Blocking git, none of it running a program the worktree's config names:
//! callers run it off the async runtime.

mod lfs;

use std::path::{Path, PathBuf};

use archon_core::error::ArchonError;
use archon_core::repo::Attribution;
use archon_pipeline::risk::DiffStat;
use archon_pipeline::swarm::PLAN_FILE;
use archon_pipeline::{ShipRecord, attribution_lines};

use crate::reaper::services;
use crate::worktree::daemon_git::{Config, DaemonGit};
use crate::worktree::head;
use crate::worktree::shadow::Shadow;
use crate::worktree::team::{check_worktree, common_dir};

/// Paths or commits named in one refusal.
const MAX_LISTED: usize = 5;
/// Where stages write the pages Archon shows the operator; never part of a change.
const REPORTS_DIR: &str = ".archon/reports/";
/// Where an agent leaves the screenshots its pull request shows, uploaded
/// apart from the branch ([`super::evidence`]).
const EVIDENCE_DIR: &str = ".archon/evidence/";

/// How the refusals open that the record stage can fix in its own worktree,
/// so its one automatic repair may: what it left uncommitted or committed
/// after its record, a commit not under the repository's identity (after
/// the count), an attribution line, a file that must not ship.
const UNCOMMITTED: &str = "the run worktree has uncommitted changes, which would not ship";
const TREE_CHANGED: &str = "the run branch holds tree ";
const FOREIGN: &str =
    " commit(s) on the run branch were not made under this repository's git identity";
const ATTRIBUTED: &str = "this repository's attribution policy is `none`";
const UNSHIPPABLE: &str = "the change carries files that must not ship";

/// Whether delivery refusal `error` names something the record stage can fix
/// in its worktree and on its branch; never a reason to accept it unfixed.
pub(in crate::executor) fn repairable(error: &str) -> bool {
    let after_count = error.trim_start_matches(|c: char| c.is_ascii_digit());
    let counted = after_count.len() < error.len() && after_count.starts_with(FOREIGN);
    counted
        || [UNCOMMITTED, TREE_CHANGED, ATTRIBUTED, UNSHIPPABLE]
            .iter()
            .any(|opening| error.starts_with(opening))
}

/// The worktree a run ships from and what it must hold.
#[derive(Debug, Clone)]
pub(super) struct Target {
    /// Where the shadow the clean check reads through lives.
    pub data_dir: PathBuf,
    pub repo_path: PathBuf,
    pub workspace: PathBuf,
    pub branch: String,
    /// The branch the change is for: the stack parent's, else the repository's.
    pub base: String,
    /// The commit the run's own commits start after, when not `base`: the
    /// frozen head of the pull request an `onto` item delivers into, or the
    /// reviewed head of the pull request it is stacked on. Only commits after
    /// it must carry the repository's identity.
    pub since: Option<String>,
    /// For a stack on a reviewed head (`since`), `origin`'s head of `base`
    /// read at delivery: a commit after `since` it lacks must carry the
    /// identity even when a local ref or a remote holds it.
    pub reviewed_base: Option<String>,
    /// The branch the repository's new work forks from, which a stack's
    /// other parents may have merged in ahead of `base`.
    pub repository_base: Option<String>,
    /// The commit of `base` the run forked from, recorded at dispatch.
    pub forked: Option<String>,
    /// The addresses a commit the run adds may carry, recorded at registration.
    pub allowed: Vec<String>,
    /// The repository's attribution policy at delivery.
    pub attribution: Attribution,
}

/// A worktree that may be delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Checked {
    /// The run branch's head, which is what ships.
    pub commit: String,
    /// What the run's own commits change; `None` when git could not say.
    pub diff: Option<DiffStat>,
}

/// Prove `target` holds what `record` names. The inner `Err` is a refusal no
/// retry changes, in words for the orchestrator; the outer one is git failing.
pub(super) fn check(
    target: &Target,
    record: &ShipRecord,
) -> Result<Result<Checked, String>, ArchonError> {
    assert!(target.workspace.is_absolute(), "run worktrees are absolute");
    assert!(!target.branch.is_empty() && !target.base.is_empty());
    let tree = &target.workspace;
    if let Err(refusal) = own_worktree(target)? {
        return Ok(Err(refusal));
    }
    let on = head(tree)?;
    if !on.is_branch(&target.branch) {
        return Ok(Err(format!(
            "the run worktree is on {on}, not on the run branch `{}`",
            target.branch
        )));
    }
    let commit = git(tree, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let dirty = changed_files(target, &commit)?;
    if !dirty.is_empty() {
        return Ok(Err(format!("{UNCOMMITTED}: {}", listed(dirty.lines()))));
    }
    let found = git(tree, &["rev-parse", "--verify", "HEAD^{tree}"])?;
    if found != record.tree {
        return Ok(Err(format!(
            "{TREE_CHANGED}{found} at commit {commit}, not the tree {} that was \
             verified at commit {}: it changed after the ship record was written",
            record.tree, record.commit
        )));
    }
    let base = match floor(tree, target)? {
        Ok(base) => base,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let ahead = git(tree, &["rev-list", "--count", &format!("{base}..HEAD")])?;
    if ahead == "0" {
        let since = target.since.as_deref().unwrap_or(&target.base);
        return Ok(Err(format!(
            "nothing to ship: `{}` has no commit beyond `{since}`",
            target.branch
        )));
    }
    let held = held_elsewhere(tree, target)?;
    if let Err(refusal) = foreign_commits(tree, &base, &held, &target.allowed)? {
        return Ok(Err(refusal));
    }
    if target.attribution == Attribution::None
        && let Err(refusal) = unattributed(tree, (&base, &held), record)?
    {
        return Ok(Err(refusal));
    }
    if let Err(refusal) = unshippable_files(tree, &base)? {
        return Ok(Err(refusal));
    }
    let diff = match diff_stat(tree, &base, &commit) {
        Ok(diff) => Some(diff),
        Err(error) => {
            tracing::warn!(%error, "the delivered change's diff could not be read");
            None
        }
    };
    Ok(Ok(Checked { commit, diff }))
}

/// Prove the run worktree holds no change at all: its own worktree, on the
/// run branch, clean, with no commit beyond its base. The inner `Err` says why
/// a claim of "no change needed" is false.
pub(super) fn check_unchanged(target: &Target) -> Result<Result<(), String>, ArchonError> {
    assert!(target.workspace.is_absolute(), "run worktrees are absolute");
    assert!(!target.branch.is_empty() && !target.base.is_empty());
    let tree = &target.workspace;
    if let Err(refusal) = own_worktree(target)? {
        return Ok(Err(refusal));
    }
    let on = head(tree)?;
    if !on.is_branch(&target.branch) {
        return Ok(Err(format!(
            "the run worktree is on {on}, not on the run branch `{}`",
            target.branch
        )));
    }
    let commit = git(tree, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let dirty = changed_files(target, &commit)?;
    if !dirty.is_empty() {
        return Ok(Err(format!(
            "the run worktree has uncommitted changes, so a change exists: {}",
            listed(dirty.lines())
        )));
    }
    let staged = nul_paths(
        tree,
        &["diff", "--cached", "--name-only", "--no-renames", "-z"],
    )?;
    let untracked = nul_paths(tree, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let present = staged
        .iter()
        .chain(&untracked)
        .map(String::as_str)
        .filter(|path| !is_unshippable(path) && !services::is_pid_file(path))
        .collect::<Vec<_>>();
    if !present.is_empty() {
        return Ok(Err(format!(
            "the run worktree has staged or untracked files, so a change exists: {}",
            listed(present.into_iter())
        )));
    }
    let base = match floor(tree, target)? {
        Ok(base) => base,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let ahead = git(tree, &["rev-list", "--count", &format!("{base}..HEAD")])?;
    if ahead != "0" {
        return Ok(Err(format!(
            "`{}` holds {ahead} commit(s) beyond {}, so a change exists",
            target.branch,
            floor_label(target, &base)
        )));
    }
    Ok(Ok(()))
}

/// Whether `path` is output that is never part of a change: a Python
/// bytecode cache, the swarm plan the workers built from, a page Archon
/// shows the operator (a proposal or change report) or a screenshot its
/// pull request shows.
fn is_unshippable(path: &str) -> bool {
    path == PLAN_FILE
        || path.starts_with(REPORTS_DIR)
        || path.starts_with(EVIDENCE_DIR)
        || path.starts_with(".archon/intent/")
        || path.split('/').any(|part| part == "__pycache__")
        || path.ends_with(".pyc")
        || path.ends_with(".pyo")
}

/// Refuse a change that adds a build cache, the swarm plan file or a report
/// page, naming each so the author removes it in a commit.
fn unshippable_files(tree: &Path, base: &str) -> Result<Result<(), String>, ArchonError> {
    assert!(is_floor(base), "a full ref name or a commit id");
    let range = format!("{base}...HEAD");
    let ran = DaemonGit::sealed_in(tree)
        .args([
            "diff",
            "--name-only",
            "--diff-filter=d",
            "-z",
            range.as_str(),
        ])
        .output()?;
    if !ran.status.success() {
        return Err(ran.failure());
    }
    let names: Vec<String> = ran
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    let found: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|path| is_unshippable(path))
        .collect();
    if found.is_empty() {
        return Ok(Ok(()));
    }
    Ok(Err(format!(
        "{UNSHIPPABLE}: {}. Remove them in a commit \
         (`git rm --cached`; a build cache belongs in `.gitignore`)",
        listed(found.iter().copied())
    )))
}

/// What the commits after `base`, a [`floor`], change up to `commit`.
pub(super) fn diff_stat(tree: &Path, base: &str, commit: &str) -> Result<DiffStat, ArchonError> {
    assert!(is_floor(base), "a full ref name or a commit id");
    assert!(
        crate::worktree::stack::is_commit_id(commit),
        "the checked or delivered commit"
    );
    let range = format!("{base}...{commit}");
    let raw = DaemonGit::sealed_in(tree)
        .args(["diff", "--numstat", "-z", "--no-color", range.as_str()])
        .text()?;
    let diff = DiffStat::from_numstat(&raw).map_err(ArchonError::Protocol)?;
    assert!(
        diff.files.iter().all(|f| !f.path.is_empty()),
        "every file is named"
    );
    Ok(diff)
}

/// Git in the run worktree under the repository's config, running none of
/// the programs it names; its stdout.
fn git(tree: &Path, args: &[&str]) -> Result<String, ArchonError> {
    DaemonGit::sealed_in(tree).args(args.iter().copied()).text()
}

/// The paths git lists NUL-separated (`-z`, so unquoted) in `tree`; a name
/// that is not UTF-8 is shown with replacement characters.
fn nul_paths(tree: &Path, args: &[&str]) -> Result<Vec<String>, ArchonError> {
    assert!(args.contains(&"-z"), "only NUL-separated output is split");
    let ran = DaemonGit::sealed_in(tree)
        .args(args.iter().copied())
        .output()?;
    if !ran.status.success() {
        return Err(ran.failure());
    }
    let paths: Vec<String> = ran
        .stdout
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    assert!(
        paths.iter().all(|path| !path.contains('\0')),
        "split on NUL"
    );
    Ok(paths)
}

/// The run worktree's tracked files that differ from `commit`, compared through the
/// shadow in its own index, so no configured filter runs and the worktree is not written.
fn changed_files(target: &Target, commit: &str) -> Result<String, ArchonError> {
    assert!(crate::worktree::stack::is_commit_id(commit), "a commit id");
    let shadow = Shadow::of(&target.data_dir, &target.repo_path)?;
    let index = shadow.scratch_index();
    let compared = compare(&shadow, &target.workspace, &index, commit);
    match std::fs::remove_file(&index) {
        Ok(()) => compared,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => compared,
        Err(e) => compared.and(Err(ArchonError::io(
            format!("removing {}", index.display()),
            e,
        ))),
    }
}

fn compare(
    shadow: &Shadow,
    tree: &Path,
    index: &Path,
    commit: &str,
) -> Result<String, ArchonError> {
    let index = index
        .to_str()
        .ok_or_else(|| ArchonError::Invalid(format!("{} is not UTF-8", index.display())))?;
    let git = || -> Result<DaemonGit, ArchonError> {
        Ok(shadow
            .git(Some(tree), Config::Operator)?
            .env("GIT_INDEX_FILE", index))
    };
    git()?.args(["read-tree", commit]).text()?;
    git()?.args(["update-index", "-q", "--refresh"]).text()?;
    let changed = git()?
        .args(["diff-files", "--raw", "--no-abbrev", "-z"])
        .output()?;
    if !changed.status.success() {
        return Err(changed.failure());
    }
    lfs::dirty_paths(shadow, tree, &changed.stdout)
}

/// Refuse a workspace that is not the worktree git registered for the run:
/// git run there could otherwise act on the operator's checkout.
fn own_worktree(target: &Target) -> Result<Result<(), String>, ArchonError> {
    let tree = &target.workspace;
    if !tree.is_dir() {
        return Ok(Err(format!("the run worktree {} is gone", tree.display())));
    }
    let common = common_dir(&target.repo_path)?;
    match check_worktree(tree, &common) {
        Ok(admin) => {
            assert!(admin.starts_with(&common), "a worktree's git directory");
            Ok(Ok(()))
        }
        Err(ArchonError::Invalid(why)) => Ok(Err(format!(
            "the run worktree cannot be shipped from: {why}"
        ))),
        Err(error) => Err(error),
    }
}

/// Why the base branch cannot be found, naming a missing `origin` remote
/// rather than blaming the base for it.
fn missing_base(target: &Target) -> String {
    let no_origin = matches!(
        crate::worktree::stack::origin_url(&target.repo_path),
        Ok(None)
    );
    match no_origin {
        true => format!(
            "the base branch `{}` is not in the repository and it has no `origin` remote",
            target.base
        ),
        false => format!(
            "the base branch `{}` exists neither in the repository nor on `origin`",
            target.base
        ),
    }
}

/// Where the run's own commits start: `target.since` when it is an ancestor
/// of the run's head, else where it forked from `target.base` ([`fork_floor`]).
fn floor(tree: &Path, target: &Target) -> Result<Result<String, String>, ArchonError> {
    let Some(since) = &target.since else {
        return fork_floor(tree, target);
    };
    assert!(
        crate::worktree::stack::is_commit_id(since),
        "a frozen commit id"
    );
    let held = DaemonGit::sealed_in(tree)
        .args(["merge-base", "--is-ancestor", since, "HEAD"])
        .output()?;
    // `merge-base --is-ancestor` exits 1 exactly when it is not one.
    match held.status.code() {
        Some(0) => Ok(Ok(since.clone())),
        Some(1) => Ok(Err(format!(
            "the run branch `{}` does not hold {since}, the head of the pull request it \
             delivers into or is stacked on: its commits must stay as they are, beneath the \
             run's own",
            target.branch
        ))),
        _ => Err(held.failure()),
    }
}

/// Where the run's own commits start on `target.base`: the newest commit
/// that its head holds of the commit it forked from, recorded at dispatch,
/// and `origin`'s base, which a refresh may have merged; without a recorded
/// fork, of the local base and `origin`'s. The base's ref when they share no
/// history. A local base the run's commits landed in never hides them.
fn fork_floor(tree: &Path, target: &Target) -> Result<Result<String, String>, ArchonError> {
    let Some(named) = base_ref(tree, &target.base)? else {
        return Ok(Err(missing_base(target)));
    };
    let commits = base_commits(tree, target)?;
    assert!(!commits.is_empty(), "the base's ref names a commit");
    let mut args = vec!["merge-base", "HEAD"];
    args.extend(commits.iter().map(String::as_str));
    let ran = DaemonGit::sealed_in(tree).args(args).output()?;
    // `merge-base` exits 1 exactly when the commits share no history.
    match ran.status.code() {
        Some(0) => {
            let fork = ran.stdout_text()?;
            assert!(crate::worktree::stack::is_commit_id(&fork), "a merge base");
            Ok(Ok(fork))
        }
        Some(1) => Ok(Ok(named)),
        _ => Err(ran.failure()),
    }
}

/// The commits of the base [`fork_floor`] measures from: the recorded fork
/// when it is still in the repository, else the local base; and `origin`'s.
fn base_commits(tree: &Path, target: &Target) -> Result<Vec<String>, ArchonError> {
    let base = &target.base;
    let forked = match target.forked.as_deref() {
        Some(fork) if crate::worktree::stack::is_commit_id(fork) => commit_of(tree, fork)?,
        _ => None,
    };
    let start = match forked {
        Some(fork) => Some(fork),
        None => commit_of(tree, &format!("refs/heads/{base}"))?,
    };
    let remote = commit_of(tree, &format!("refs/remotes/origin/{base}"))?;
    let commits: Vec<String> = start.into_iter().chain(remote).collect();
    assert!(commits.len() <= 2, "a start and `origin`'s base");
    Ok(commits)
}

/// The commit `name` resolves to in `tree`; `None` when it names none.
fn commit_of(tree: &Path, name: &str) -> Result<Option<String>, ArchonError> {
    assert!(
        is_floor(name),
        "a full ref name or a commit id, never an option"
    );
    let spec = format!("{name}^{{commit}}");
    let ran = DaemonGit::sealed_in(tree)
        .args(["rev-parse", "-q", "--verify", spec.as_str()])
        .output()?;
    // `rev-parse -q --verify` exits 1 exactly when the name is no commit.
    match ran.status.code() {
        Some(0) => Ok(Some(ran.stdout_text()?)),
        Some(1) => Ok(None),
        _ => Err(ran.failure()),
    }
}

/// How a refusal names `floor`: the base branch and the commit of it the run
/// forked from, or the frozen head an `onto` item starts after.
fn floor_label(target: &Target, floor: &str) -> String {
    assert!(is_floor(floor), "a full ref name or a commit id");
    let forked = target.since.is_none() && crate::worktree::stack::is_commit_id(floor);
    match forked {
        true => format!("`{}` (from {})", target.base, &floor[..12]),
        false => format!("`{floor}`"),
    }
}

/// The ref `base` names: the local branch, else `origin`'s.
fn base_ref(tree: &Path, base: &str) -> Result<Option<String>, ArchonError> {
    assert!(!base.is_empty(), "a run has a base branch");
    for candidate in [
        format!("refs/heads/{base}"),
        format!("refs/remotes/origin/{base}"),
    ] {
        let listed = git(tree, &["for-each-ref", "--format=%(refname)", &candidate])?;
        if listed.lines().any(|name| name == candidate) {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

/// Where commits beyond the floor may already be, exempt from the identity
/// check: `origin`'s heads of the base and of the repository's base, never
/// another remote branch; for a reviewed stack only `origin`'s base head as
/// read at delivery, which no ref in the worktree can stand in for.
fn held_elsewhere(tree: &Path, target: &Target) -> Result<Vec<String>, ArchonError> {
    if let Some(base) = &target.reviewed_base {
        assert!(
            target.since.is_some(),
            "a reviewed stack starts at the reviewed head"
        );
        assert!(
            crate::worktree::stack::is_commit_id(base),
            "origin's base head is a full commit id"
        );
        return Ok(vec![base.clone()]);
    }
    let mut held = Vec::new();
    for branch in std::iter::once(&target.base).chain(&target.repository_base) {
        assert!(!branch.is_empty(), "a base branch has a name");
        let tracking = format!("refs/remotes/origin/{branch}");
        if let Some(commit) = commit_of(tree, &tracking)?
            && !held.contains(&commit)
        {
            held.push(commit);
        }
    }
    assert!(held.len() <= 2, "the base's head and the repository's");
    Ok(held)
}

/// Refuse a commit the run adds, one neither `base` nor `held` holds, that
/// was not made under the repository's git identity or the daemon's own.
fn foreign_commits(
    tree: &Path,
    base: &str,
    held: &[String],
    allowed: &[String],
) -> Result<Result<(), String>, ArchonError> {
    assert!(
        !allowed.is_empty(),
        "the daemon's own address is always allowed"
    );
    assert!(is_floor(base), "a full ref name or a commit id");
    assert!(
        held.iter().all(|h| is_floor(h)),
        "full ref names or commit ids"
    );
    let format = "--format=%H%x09%ae%x09%ce";
    let mut args = vec!["log", format, "HEAD", "--not", base];
    args.extend(held.iter().map(String::as_str));
    let log = git(tree, &args)?;
    let mut foreign = Vec::new();
    for line in log.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let [commit, author, committer] = fields.as_slice() else {
            return Err(ArchonError::Protocol(format!(
                "git log printed {line:?}, not a commit and its two e-mail addresses"
            )));
        };
        let known = |email: &&str| allowed.iter().any(|a| a == *email);
        if !known(author) || !known(committer) {
            foreign.push(format!(
                "{} (author <{author}>, committer <{committer}>)",
                &commit[..commit.len().min(12)]
            ));
        }
    }
    if foreign.is_empty() {
        return Ok(Ok(()));
    }
    Ok(Err(format!(
        "{}{FOREIGN} (<{}>): {}. Commits must inherit the local git configuration; Archon \
         records it at `archon repo add`, and again at `archon repo set` after a deliberate \
         change. The stage can make them again under that configuration, never by setting an \
         identity itself (`git rebase --exec 'git commit --amend --no-edit --reset-author' \
         <base>`). A plain `archon queue retry` keeps these commits and is refused again: run \
         `archon repo set` if their identity is the one to accept, else `archon queue retry \
         --fresh`",
        foreign.len(),
        allowed[0],
        listed(foreign.iter().map(String::as_str))
    )))
}

/// Refuse a record whose `pr.body`, or a commit the run adds (one neither
/// `base` nor `held` holds), carries a line attributing the change to a
/// model or a tool, quoting each such line.
fn unattributed(
    tree: &Path,
    (base, held): (&str, &[String]),
    record: &ShipRecord,
) -> Result<Result<(), String>, ArchonError> {
    assert!(is_floor(base), "a full ref name or a commit id");
    assert!(
        held.iter().all(|h| is_floor(h)),
        "full ref names or commit ids"
    );
    assert!(!record.body.trim().is_empty(), "a read record has a body");
    let mut found: Vec<String> = attribution_lines(&record.body)
        .into_iter()
        .map(|line| format!("`pr.body` has {line:?}"))
        .collect();
    let mut args = vec!["log", "-z", "--format=%H%n%B", "HEAD", "--not", base];
    args.extend(held.iter().map(String::as_str));
    let log = git(tree, &args)?;
    for entry in log.split('\0').filter(|entry| !entry.trim().is_empty()) {
        let entry = entry.trim_start();
        let (commit, message) = entry.split_once('\n').unwrap_or((entry, ""));
        if !crate::worktree::stack::is_commit_id(commit) {
            return Err(ArchonError::Protocol(format!(
                "git log printed {entry:?}, not a commit and its message"
            )));
        }
        let short = &commit[..12];
        let lines = attribution_lines(message).into_iter();
        found.extend(lines.map(|line| format!("commit {short} has {line:?}")));
    }
    if found.is_empty() {
        return Ok(Ok(()));
    }
    // Every line is quoted, not `listed`: each is one the stage must remove.
    Ok(Err(format!(
        "{ATTRIBUTED}, so nothing that ships may credit a model or a tool, and {} line(s) \
         do: {}. Retry the item so its stage writes `pr.body` \
         without them and rewords those commits (no `Co-Authored-By:` trailer, no \
         `Generated with` line), then records the new `commit` and `tree`",
        found.len(),
        found.join("; ")
    )))
}

/// Whether `base` is what [`floor`] gives: a full ref name or a commit id.
fn is_floor(base: &str) -> bool {
    base.starts_with("refs/") || crate::worktree::stack::is_commit_id(base)
}

/// The first few of `items` on one line, saying how many more there are.
fn listed<'a>(items: impl Iterator<Item = &'a str>) -> String {
    let items: Vec<&str> = items.map(str::trim).collect();
    assert!(!items.is_empty(), "only a non-empty list is shown");
    let mut text = items[..items.len().min(MAX_LISTED)].join("; ");
    if items.len() > MAX_LISTED {
        text.push_str(&format!("; and {} more", items.len() - MAX_LISTED));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_refusals_the_stage_can_fix_are_repairable() {
        for error in [
            format!("{UNCOMMITTED}: README.md"),
            format!("{TREE_CHANGED}abc at commit def, not the tree"),
            format!("12{FOREIGN} (<a@b>): 0123 (author <x@y>, committer <x@y>)"),
            format!("{ATTRIBUTED}, so nothing that ships may credit a model"),
            format!("{UNSHIPPABLE}: x.pyc. Remove them in a commit"),
        ] {
            assert!(repairable(&error), "{error}");
        }
        for error in [
            "nothing to ship: `b` has no commit beyond `main`",
            "the run worktree /w is gone",
            "the run worktree is on a detached HEAD, not on the run branch `b`",
            &FOREIGN[1..],
            "delivery failed 3 times, last with: the run worktree has uncommitted changes",
        ] {
            assert!(!repairable(error), "{error}");
        }
    }

    #[test]
    fn caches_and_the_swarm_plan_are_unshippable() {
        for path in [
            ".archon/swarm-plan.json",
            ".archon/reports/proposal/index.html",
            ".archon/reports/change/diagram.svg",
            ".archon/evidence/after.png",
            ".archon/intent/approved/1/reference.png",
            "pkg/__pycache__/m.cpython-312.pyc",
            "x.pyc",
            "src/y.pyo",
        ] {
            assert!(is_unshippable(path), "{path}");
        }
        for path in [
            ".archon/config.toml",
            "src/lib.rs",
            "docs/swarm-plan.json",
            "docs/.archon/reports/a.html",
            ".archon/reports.md",
        ] {
            assert!(!is_unshippable(path), "{path}");
        }
    }
}
