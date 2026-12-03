//! Git worktrees per pipeline run (ARCHITECTURE §13), per team role
//! (`team`), and the snapshot a read-only run works in (`snapshot`). Shells
//! out to `git`; every failure carries git's stderr.

pub(crate) mod carried;
pub(crate) mod clean;
pub(crate) mod daemon_git;
pub(crate) mod design_git;
pub(crate) mod fast_forward;
pub(crate) mod landed;
pub(crate) mod shadow;
pub mod snapshot;
pub(crate) mod stack;
pub mod team;
pub(crate) mod users;

use std::path::{Path, PathBuf};
use std::process::Command;

use archon_core::catalog::SNAPSHOT_DIR;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;

/// Longest title slug in a branch name.
const MAX_SLUG_CHARS: usize = 40;
/// Trailing characters of the item's ULID used in branch names.
const ITEM_SHORT_CHARS: usize = 8;
/// Under the worktree root, which no repository name starts with a dot:
/// the shadow new worktrees are checked out through.
const SHADOW_HOME: &str = ".archon";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    /// Added by this call; `false` when an existing worktree was reused.
    pub added: bool,
    /// The commit this call created the branch at, read before the branch was
    /// made; `None` when the branch existed.
    pub forked: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WorktreeManager {
    root: PathBuf,
    branch_prefix: String,
    /// `worktrees.cache_dirs`: untracked files there never keep a worktree.
    cache_dirs: Vec<PathBuf>,
}

impl WorktreeManager {
    pub fn new(root: PathBuf, branch_prefix: String) -> Self {
        assert!(root.is_absolute(), "worktree root must be absolute");
        Self {
            root,
            branch_prefix,
            cache_dirs: Vec::new(),
        }
    }

    /// Also count untracked files in `cache_dirs`, relative to a worktree, as
    /// no change when removing one, besides the built-in caches.
    pub fn with_cache_dirs(mut self, cache_dirs: Vec<PathBuf>) -> Self {
        assert!(
            cache_dirs.iter().all(|dir| dir.is_relative()),
            "config validation keeps cache directories relative"
        );
        self.cache_dirs = cache_dirs;
        self
    }

    /// `<prefix><last 8 of item ulid, lowercase>-<slug(title), ≤ 40 chars>`,
    /// then `-fresh<n>` once the item was retried fresh `n` times.
    pub fn branch_name(&self, item: &QueueItemId, title: &str, fresh_retries: u32) -> String {
        let short = item_short(item);
        let slug = slug(title);
        let mut branch = match slug.is_empty() {
            true => format!("{}{short}", self.branch_prefix),
            false => format!("{}{short}-{slug}", self.branch_prefix),
        };
        if fresh_retries > 0 {
            branch.push_str(&format!("-fresh{fresh_retries}"));
        }
        debug_assert!(!branch.contains(".."), "slugs never contain dots");
        branch
    }

    /// Where the worktree of `item` in `repo_name` lives.
    pub fn path_for(&self, repo_name: &str, item: &QueueItemId) -> PathBuf {
        assert!(
            archon_core::repo::Repo::valid_name(repo_name),
            "repository name {repo_name:?} is not path-safe"
        );
        self.root.join(repo_name).join(item.as_str())
    }

    /// `git -C <repo> worktree add -b <branch> <root>/<repo_name>/<item> <base>`;
    /// `base` defaults to the repo's `HEAD` commit. Reuses an existing
    /// worktree for the same item (fix loops, restarts). `branch` is the
    /// item's [`Self::branch_name`].
    pub fn create(
        &self,
        repo_path: &Path,
        repo_name: &str,
        item: &QueueItemId,
        branch: &str,
        base: Option<&str>,
    ) -> Result<Worktree, ArchonError> {
        let path = self.path_for(repo_name, item);
        self.remove_leftover_snapshot(repo_path, &path)?;
        if holds_team_run(&path)? {
            return Err(ArchonError::Invalid(format!(
                "{} holds a team run of this item; remove it before running a single-worktree pipeline",
                path.display()
            )));
        }
        create_at(
            &self.shadow_home(),
            repo_path,
            path,
            check_branch(branch)?,
            base,
        )
    }

    /// As [`Self::create`], for a pipeline with a team stage: the item's
    /// directory holds the run worktree `main` and, beside it, one worktree
    /// per role ([`team::ensure_worker`]).
    pub fn create_team_run(
        &self,
        repo_path: &Path,
        repo_name: &str,
        item: &QueueItemId,
        branch: &str,
        base: Option<&str>,
    ) -> Result<Worktree, ArchonError> {
        let root = self.path_for(repo_name, item);
        if root.join(".git").exists() {
            return Err(ArchonError::Invalid(format!(
                "{} holds a single-worktree run of this item; remove it before running a team pipeline",
                root.display()
            )));
        }
        let path = root.join(archon_pipeline::team::RUN_TREE_DIR);
        let home = self.shadow_home();
        let created = create_at(&home, repo_path, path, check_branch(branch)?, base)?;
        debug_assert_eq!(created.path.parent(), Some(root.as_path()));
        Ok(created)
    }

    /// Ready a fresh retry of `item` onto the new `branch`, which must not
    /// exist yet, so its run forks it from the base: move the item's run
    /// worktree aside, the flat `<item>` worktree or a team run's
    /// `<item>/main`, as [`team::set_aside_for_fresh_retry`] does. `None`
    /// when neither is there, as when `archon gc` removed it.
    pub fn start_fresh(
        &self,
        repo_path: &Path,
        repo_name: &str,
        item: &QueueItemId,
        branch: &str,
    ) -> Result<Option<team::SetAside>, ArchonError> {
        if branch_exists(repo_path, check_branch(branch)?.as_str())? {
            return Err(ArchonError::Invalid(format!(
                "branch {branch:?} exists already, so a fresh run would not start from the \
                 base branch; delete or rename it, then retry"
            )));
        }
        let root = self.path_for(repo_name, item);
        let tree = if team::present(&root.join(".git"))? {
            root
        } else {
            let main = root.join(archon_pipeline::team::RUN_TREE_DIR);
            if !team::present(&main)? {
                return Ok(None);
            }
            main
        };
        let aside = team::set_aside_for_fresh_retry(repo_path, &tree)?;
        assert!(
            aside.kept_at.starts_with(&self.root),
            "a run worktree is kept under the worktree root"
        );
        assert_eq!(aside.worktree, tree, "the run worktree was set aside");
        Ok(Some(aside))
    }

    /// Where the shadow that checks out new worktrees ([`add_checked_out`]) lives.
    pub(crate) fn shadow_home(&self) -> PathBuf {
        self.root.join(SHADOW_HOME)
    }

    /// Remove a worktree that holds no work but untracked caches, asking the shadow
    /// under `data_dir` whether it is clean so no filter runs; the branch stays.
    pub fn remove(
        &self,
        data_dir: &Path,
        repo_path: &Path,
        worktree: &Path,
    ) -> Result<(), ArchonError> {
        assert!(
            worktree.starts_with(&self.root),
            "refusing to remove {} outside the worktree root",
            worktree.display()
        );
        assert!(repo_path.is_absolute(), "repository paths are canonical");
        // Reaped first: a process ending on SIGTERM may still write work.
        crate::reaper::clear_for_removal(&self.root, worktree)?;
        let shadow = shadow::Shadow::of(data_dir, repo_path)?;
        if let Some(why) = clean::unremovable(&shadow, worktree, &self.cache_dirs)? {
            return Err(ArchonError::Invalid(format!(
                "{} is kept: {why}",
                worktree.display()
            )));
        }
        // A locked worktree is still refused: that takes `--force` twice.
        let args = ["worktree", "remove", "--force", path_arg(worktree)?];
        daemon_git::DaemonGit::sealed_in(repo_path)
            .args(args)
            .text()?;
        debug_assert!(!worktree.exists(), "git reported success but left the tree");
        Ok(())
    }
}

/// Whether the item directory `path` is laid out as a team run: not a
/// worktree itself, but holding the run worktree, a role's worktree, which
/// stays after a finished run's worktree is removed, or worktrees set aside.
/// A `repo-readonly` run's snapshot left there is no team run.
fn holds_team_run(path: &Path) -> Result<bool, ArchonError> {
    assert!(path.is_absolute(), "item directories are absolute");
    if !path.is_dir() || path.join(".git").exists() {
        return Ok(false);
    }
    let run_tree = path.join(archon_pipeline::team::RUN_TREE_DIR);
    if run_tree.exists() || path.join(team::SET_ASIDE_DIR).exists() {
        return Ok(true);
    }
    let reading = |e| ArchonError::io(format!("reading {}", path.display()), e);
    for entry in std::fs::read_dir(path).map_err(reading)? {
        let entry = entry.map_err(reading)?;
        if entry.file_name() != SNAPSHOT_DIR && entry.path().join(".git").exists() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Add (or reuse) the worktree at `path` on `branch`, forking a new
/// branch from `base`, which defaults to the repo's `HEAD` commit.
fn create_at(
    shadow_home: &Path,
    repo_path: &Path,
    path: PathBuf,
    branch: String,
    base: Option<&str>,
) -> Result<Worktree, ArchonError> {
    assert!(repo_path.is_absolute(), "repository paths are canonical");
    assert!(path.is_absolute(), "worktree paths are absolute");
    let base = match base {
        // Git would read a base like `--no-checkout` as an option.
        Some(base) if base.starts_with('-') => {
            return Err(ArchonError::Invalid(format!(
                "base branch {base:?} is not a branch name"
            )));
        }
        Some(base) => base.to_owned(),
        None => git(repo_path, &["rev-parse", "--verify", "HEAD^{commit}"])?,
    };
    if path.exists() {
        return reuse(&path, branch, base);
    }
    let parent = path.parent().expect("worktree paths have a parent");
    std::fs::create_dir_all(parent)
        .map_err(|e| ArchonError::io(format!("creating {}", parent.display()), e))?;
    forget_missing(repo_path, &path)?;
    let path_text = path_arg(&path)?;
    // A kept branch (worktree removed by `archon gc`) is checked out again.
    // `-b` fails on a branch made meanwhile, so `forked` is this call's own.
    let existed = branch_exists(repo_path, &branch)?;
    // A new branch starts at the commit its base names now, given to git as that
    // commit: the name could move before git reads it. One naming none is git's to refuse.
    let start = match existed {
        true => None,
        false => commit_id(repo_path, &base)?,
    };
    let args: Vec<&str> = match (existed, &start) {
        (true, _) => vec![path_text, &branch],
        (false, Some(at)) => vec!["-b", &branch, path_text, at],
        (false, None) => vec!["-b", &branch, path_text, &base],
    };
    let forked = add_checked_out(shadow_home, repo_path, &path, &args)?;
    assert!(
        !existed || forked.is_none(),
        "a branch that was there is not made"
    );
    assert_eq!(
        forked, start,
        "a new branch is made at the commit read for it"
    );
    debug_assert!(
        head(&path)?.is_branch(&branch),
        "git added it on the branch"
    );
    Ok(Worktree {
        path,
        branch,
        base,
        added: true,
        forked,
    })
}

/// `git worktree add --no-checkout <args>` for `path`, then its files checked out through the
/// shadow under `shadow_home`, so no hook or filter a repository or agent configured runs.
/// Returns the commit a `-b` branch was made at, when its start point is that
/// commit's id: one given by name is read by git alone and proves no commit.
pub(crate) fn add_checked_out(
    shadow_home: &Path,
    repo_path: &Path,
    path: &Path,
    args: &[&str],
) -> Result<Option<String>, ArchonError> {
    assert!(shadow_home.is_absolute(), "the shadow's home is absolute");
    assert!(!path.exists(), "a worktree is added where nothing is");
    let shadow = shadow::Shadow::of(shadow_home, repo_path)?;
    // Never read from a name, before the add or after: it can move between the two.
    let created = match args {
        ["-b", branch, _, start] if stack::is_commit_id(start) => {
            Some((*branch, (*start).to_owned()))
        }
        _ => None,
    };
    let add = [&["worktree", "add", "--no-checkout"][..], args].concat();
    daemon_git::DaemonGit::sealed_in(repo_path)
        .args(add)
        .text()?;
    let Err(error) = check_out(&shadow, path) else {
        return Ok(created.map(|(_, at)| at));
    };
    match undo_add(repo_path, path, created) {
        Ok(()) => Err(error),
        Err(undo) => {
            let detail = format!("removing {} also failed: {undo}", path.display());
            Err(error.with_detail(&detail))
        }
    }
}

/// Take back a `worktree add` whose checkout failed: the worktree at `path`,
/// then the branch it `created`, while still at the commit it was made at.
fn undo_add(
    repo_path: &Path,
    path: &Path,
    created: Option<(&str, String)>,
) -> Result<(), ArchonError> {
    assert!(repo_path.is_absolute(), "repository paths are canonical");
    let remove = ["worktree", "remove", "--force", path_arg(path)?];
    daemon_git::DaemonGit::sealed_in(repo_path)
        .args(remove)
        .text()?;
    assert!(!path.exists(), "git removed the worktree it added");
    match created {
        Some((branch, at)) => delete_created_branch(repo_path, branch, &at),
        None => Ok(()),
    }
}

/// Check out `HEAD` into the worktree `tree`, added with no index and no files.
fn check_out(shadow: &shadow::Shadow, tree: &Path) -> Result<(), ArchonError> {
    let commit = daemon_git::DaemonGit::sealed_in(tree)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .text()?;
    assert!(
        stack::is_commit_id(&commit),
        "rev-parse --verify prints a commit id"
    );
    let index = clean::index_of(tree)?;
    assert!(!index.exists(), "--no-checkout writes no index");
    shadow
        .git(Some(tree), daemon_git::Config::Operator)?
        .env("GIT_INDEX_FILE", path_arg(&index)?)
        .args(["read-tree", "-m", "-u", &commit])
        .text()
        .map(drop)
}

/// A worktree directory deleted by hand stays registered in git, which
/// blocks `worktree add` there and keeps its branch checked out.
fn forget_missing(repo_path: &Path, path: &Path) -> Result<(), ArchonError> {
    let Some(registered) = registered_missing(repo_path, path)? else {
        return Ok(());
    };
    tracing::warn!(path = %path.display(), "worktree was deleted by hand; deregistering it");
    git(repo_path, &["worktree", "remove", &registered])?;
    Ok(())
}

/// The path git registered for the missing worktree `path`, as git lists
/// it, if git still has it; `path`'s parent must exist.
fn registered_missing(repo_path: &Path, path: &Path) -> Result<Option<String>, ArchonError> {
    assert!(!path.exists(), "only a missing worktree is looked up");
    let parent = path.parent().expect("worktree paths have a parent");
    let parent = std::fs::canonicalize(parent)
        .map_err(|e| ArchonError::io(format!("resolving {}", parent.display()), e))?;
    let canonical = parent.join(path.file_name().expect("worktree paths name an item"));
    let listed = git(repo_path, &["worktree", "list", "--porcelain"])?;
    let registered = listed
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .find(|p| Path::new(p) == path || Path::new(p) == canonical);
    Ok(registered.map(str::to_owned))
}

/// An existing directory is reused only if it is a worktree on `branch`;
/// anything else there is an error rather than silently shared.
fn reuse(path: &Path, branch: String, base: String) -> Result<Worktree, ArchonError> {
    check_own_worktree(path)?;
    let checked_out = head(path)?;
    if !checked_out.is_branch(&branch) {
        return Err(ArchonError::Invalid(format!(
            "{} exists but has {checked_out} checked out, not {branch:?}",
            path.display()
        )));
    }
    // An add stopped before its checkout: reused, every file would show deleted.
    if !clean::index_of(path)?.exists() {
        return Err(ArchonError::Invalid(format!(
            "{} is a worktree that was never checked out (an interrupted start may have left \
             it): remove it with `git worktree remove --force`, then retry",
            path.display()
        )));
    }
    Ok(Worktree {
        path: path.to_owned(),
        branch,
        base,
        added: false,
        forked: None,
    })
}

/// Git looks for a repository upwards from where it runs: make sure `path`
/// is a work tree's top level, not a directory inside some other one.
fn check_own_worktree(path: &Path) -> Result<(), ArchonError> {
    assert!(path.is_absolute(), "worktree paths are absolute");
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| ArchonError::io(format!("resolving {}", path.display()), e))?;
    let top = toplevel(path)?;
    if top != canonical {
        return Err(ArchonError::Invalid(format!(
            "{} is not a git worktree (git found the work tree {} around it)",
            path.display(),
            top.display()
        )));
    }
    Ok(())
}

/// What `HEAD` names in a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Head {
    /// A branch, by its name under `refs/heads/`.
    Branch(String),
    /// A commit.
    Detached,
    /// Some other reference, such as a tag: `HEAD` can be pointed anywhere
    /// under `refs/`.
    Other(String),
}

impl Head {
    pub(crate) fn is_branch(&self, name: &str) -> bool {
        matches!(self, Head::Branch(branch) if branch == name)
    }
}

impl std::fmt::Display for Head {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Head::Branch(name) | Head::Other(name) => write!(f, "`{name}`"),
            Head::Detached => f.write_str("a detached `HEAD`"),
        }
    }
}

/// What `HEAD` names in the worktree `tree`, read with `symbolic-ref`:
/// `rev-parse --abbrev-ref` would say `heads/<name>` were a tag so named.
pub(crate) fn head(tree: &Path) -> Result<Head, ArchonError> {
    let args = ["symbolic-ref", "--quiet", "HEAD"];
    let output = git_output(tree, &args)?;
    // `symbolic-ref --quiet` exits 1, silently, when `HEAD` is detached.
    match output.status.code() {
        Some(0) => {}
        Some(1) => return Ok(Head::Detached),
        _ => return Err(git_failure(tree, &args, &output)),
    }
    // Lossy: a name that is not UTF-8 is only ever shown or compared.
    let text = String::from_utf8_lossy(&output.stdout);
    let reference = text.trim_end_matches('\n');
    debug_assert!(!reference.is_empty(), "exit 0 names a reference");
    Ok(match reference.strip_prefix("refs/heads/") {
        Some(branch) => Head::Branch(branch.to_owned()),
        None => Head::Other(reference.to_owned()),
    })
}

/// Delete `branch` of `repo` only while it still names `tip`, the commit its
/// creator left it at, in one compare-and-delete: a branch that moved since,
/// or that another made, is refused and stays.
pub(crate) fn delete_created_branch(
    repo: &Path,
    branch: &str,
    tip: &str,
) -> Result<(), ArchonError> {
    let branch = check_branch(branch)?;
    assert!(repo.is_absolute(), "repository paths are canonical");
    assert!(
        stack::is_commit_id(tip),
        "the commit its creator left it at"
    );
    let reference = format!("refs/heads/{branch}");
    git(repo, &["update-ref", "-d", &reference, tip]).map(drop)
}

pub(crate) fn branch_exists(repo: &Path, branch: &str) -> Result<bool, ArchonError> {
    let reference = format!("refs/heads/{branch}");
    let output = git_output(repo, &["show-ref", "--verify", "--quiet", &reference])?;
    // `show-ref --verify --quiet` exits 1 exactly when the ref is missing.
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(git_failure(repo, &["show-ref", &reference], &output)),
    }
}

/// `branch`, when git cannot read it as an option or an empty name.
fn check_branch(branch: &str) -> Result<String, ArchonError> {
    if branch.is_empty() || branch.starts_with('-') {
        return Err(ArchonError::Invalid(format!(
            "{branch:?} is not a branch name"
        )));
    }
    Ok(branch.to_owned())
}

fn path_arg(path: &Path) -> Result<&str, ArchonError> {
    path.to_str()
        .ok_or_else(|| ArchonError::Invalid(format!("{} is not UTF-8", path.display())))
}

/// Run `git -C <dir> <args>` and return its trimmed stdout.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String, ArchonError> {
    let output = git_output(dir, args)?;
    if !output.status.success() {
        return Err(git_failure(dir, args, &output));
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| ArchonError::Invalid(format!("git {} printed non-UTF-8", args.join(" "))))?;
    Ok(stdout.trim().to_owned())
}

/// The full id of the commit `name` resolves to in `dir`; `None` when there is none.
pub(crate) fn commit_id(dir: &Path, name: &str) -> Result<Option<String>, ArchonError> {
    let commit = format!("{name}^{{commit}}");
    let id = git_exit(dir, &["rev-parse", "-q", "--verify", commit.as_str()])?;
    assert!(
        id.as_ref().is_none_or(|id| matches!(id.len(), 40 | 64)),
        "rev-parse --verify prints a full object id"
    );
    Ok(id)
}

/// Whether `ancestor` is `of` or one of its ancestors.
pub(crate) fn is_ancestor(dir: &Path, ancestor: &str, of: &str) -> Result<bool, ArchonError> {
    let args = ["merge-base", "--is-ancestor", ancestor, of];
    Ok(git_exit(dir, &args)?.is_some())
}

/// The best common ancestor of `head` and any of `bases`, the newest such commit
/// `head` holds; `None` when they share none.
pub(crate) fn merge_base(
    dir: &Path,
    head: &str,
    bases: &[String],
) -> Result<Option<String>, ArchonError> {
    assert!(!bases.is_empty(), "a merge base is of at least two commits");
    let mut args = vec!["merge-base", head];
    args.extend(bases.iter().map(String::as_str));
    git_exit(dir, &args)
}

/// The newest commit of `base_branch` (local or `origin`'s) that `head` holds:
/// where the change forked, however stale the local `base_branch` is.
pub(crate) fn branch_fork(
    dir: &Path,
    base_branch: &str,
    head: &str,
) -> Result<Option<String>, ArchonError> {
    if base_branch.is_empty() {
        return Ok(None);
    }
    let remote = format!("refs/remotes/origin/{base_branch}");
    let mut bases = Vec::with_capacity(2);
    for name in [base_branch, remote.as_str()] {
        if let Some(base) = commit_id(dir, name)? {
            bases.push(base);
        }
    }
    if bases.is_empty() {
        return Ok(None);
    }
    merge_base(dir, head, &bases)
}

/// Whether `path` exists, as a file or a directory, in commit `rev`.
pub(crate) fn has_path(dir: &Path, rev: &str, path: &str) -> Result<bool, ArchonError> {
    assert!(!rev.is_empty(), "a path is looked up in a commit");
    assert!(
        !path.is_empty() && !path.starts_with('/'),
        "a repository-relative path"
    );
    let object = format!("{rev}:{path}");
    Ok(git_exit(dir, &["rev-parse", "-q", "--verify", object.as_str()])?.is_some())
}

/// `git` whose exit 1 answers no (`None`) rather than failing; stdout on success.
/// Both `rev-parse -q --verify` and `merge-base --is-ancestor` exit 1 exactly so.
fn git_exit(dir: &Path, args: &[&str]) -> Result<Option<String>, ArchonError> {
    let output = git_output(dir, args)?;
    match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        )),
        Some(1) => Ok(None),
        _ => Err(git_failure(dir, args, &output)),
    }
}

fn git_output(dir: &Path, args: &[&str]) -> Result<std::process::Output, ArchonError> {
    assert!(!args.is_empty(), "a git command needs arguments");
    // A role controls its worktree: no hook or fsmonitor command it
    // configured runs as the daemon.
    let mut command = Command::new("git");
    command
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(dir)
        .args(daemon_git::no_programs());
    let hooks = daemon_git::config_hook_options_of(&command, dir)?;
    command.args(hooks);
    command
        .args(args)
        .output()
        .map_err(|e| ArchonError::io(format!("running git in {}", dir.display()), e))
}

fn git_failure(dir: &Path, args: &[&str], output: &std::process::Output) -> ArchonError {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    ArchonError::io(
        format!("git -C {} {}", dir.display(), args.join(" ")),
        std::io::Error::other(format!("{}: {stderr}", output.status)),
    )
}

/// The canonical top level of the work tree containing `path`.
pub(crate) fn toplevel(path: &Path) -> Result<PathBuf, ArchonError> {
    let top = git(path, &["rev-parse", "--show-toplevel"])?;
    canonical_toplevel(&top)
}

/// Check a proposed repository path and distinguish invalid input from a Git failure.
pub(crate) fn registration_toplevel(path: &Path) -> Result<PathBuf, ArchonError> {
    let args = ["rev-parse", "--show-toplevel"];
    let output = git_output(path, &args)?;
    if output.status.success() {
        let top = String::from_utf8(output.stdout)
            .map_err(|_| ArchonError::Invalid("git rev-parse printed non-UTF-8".into()))?;
        return canonical_toplevel(top.trim());
    }
    let error = git_failure(path, &args, &output);
    if output.stderr.starts_with(b"fatal: not a git repository")
        || output
            .stderr
            .starts_with(b"fatal: this operation must be run in a work tree")
    {
        return Err(ArchonError::Invalid(format!(
            "{} is not a git repository: {error}",
            path.display()
        )));
    }
    Err(error)
}

fn canonical_toplevel(top: &str) -> Result<PathBuf, ArchonError> {
    std::fs::canonicalize(top).map_err(|e| ArchonError::io(format!("resolving {top}"), e))
}

pub(crate) fn item_short(item: &QueueItemId) -> String {
    let ulid = &item.as_str()[QueueItemId::PREFIX.len() + 1..];
    assert!(ulid.len() >= ITEM_SHORT_CHARS, "ULIDs have 26 characters");
    ulid[ulid.len() - ITEM_SHORT_CHARS..].to_ascii_lowercase()
}

/// Lowercase ASCII letters and digits; every other run becomes one `-`.
fn slug(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        if out.len() >= MAX_SLUG_CHARS {
            break;
        }
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_names_are_short_slugged_and_prefixed() {
        let manager = WorktreeManager::new("/wt".into(), "archon/".into());
        let item = QueueItemId::parse("qi_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
        assert_eq!(
            manager.branch_name(&item, "Fix: the  Login bug!", 0),
            "archon/q69g5fav-fix-the-login-bug"
        );
        assert_eq!(manager.branch_name(&item, "¿?", 0), "archon/q69g5fav");
        let long = "a".repeat(100);
        let branch = manager.branch_name(&item, &long, 0);
        assert_eq!(branch.len(), "archon/q69g5fav-".len() + MAX_SLUG_CHARS);
        assert_eq!(
            manager.branch_name(&item, &long, 2),
            format!("{branch}-fresh2"),
            "a fresh retry's suffix is never clipped"
        );
        assert_eq!(
            manager.branch_name(&item, "¿?", 1),
            "archon/q69g5fav-fresh1"
        );
    }

    /// A repository whose `.gitattributes` names a smudge filter and whose
    /// post-checkout hook both leave a marker in `root` when anything runs them.
    fn planted_repo(root: &Path) -> PathBuf {
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let git = daemon_git::DaemonGit::sealed_in(&repo);
            git.args(args.to_vec()).text().unwrap()
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(repo.join(".gitattributes"), "*.txt filter=planted\n").unwrap();
        std::fs::write(repo.join("a.txt"), "tracked\n").unwrap();
        git(&["add", "."]);
        let who = ["-c", "user.name=a", "-c", "user.email=a@example.invalid"];
        git(&[&who[..], &["commit", "--quiet", "-m", "x"]].concat());
        let smudge = format!("touch {}; cat", root.join("smudged").display());
        git(&["config", "filter.planted.smudge", &smudge]);
        let hook = repo.join(".git/hooks/post-checkout");
        let script = format!("#!/bin/sh\ntouch {}\n", root.join("hooked").display());
        archon_core::testing::write_script(&hook, &script);
        repo
    }

    #[test]
    fn a_new_worktree_is_checked_out_without_the_repository_s_filters_or_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = planted_repo(&root);
        let manager = WorktreeManager::new(root.join("worktrees"), "archon/".into());
        let item = QueueItemId::parse("qi_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
        let branch = manager.branch_name(&item, "planted", 0);

        let created = manager.create(&repo, "demo", &item, &branch, None).unwrap();
        assert!(created.added && head(&created.path).unwrap().is_branch(&branch));
        let file = std::fs::read_to_string(created.path.join("a.txt")).unwrap();
        assert_eq!(file, "tracked\n");
        let status =
            daemon_git::DaemonGit::sealed_in(&created.path).args(["status", "--porcelain"]);
        assert_eq!(
            status.text().unwrap(),
            "",
            "index and files are the branch's"
        );
        assert!(
            !root.join("smudged").exists(),
            "the repository's filter never ran"
        );
        assert!(
            !root.join("hooked").exists(),
            "the repository's hook never ran"
        );

        let plain = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "add", "--quiet", "--detach"])
            .arg(root.join("plain"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(plain.success());
        assert!(
            root.join("smudged").exists() && root.join("hooked").exists(),
            "the planted filter and hook are real: plain git runs them"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_removal_keeps_what_a_process_saved_as_it_was_ended() {
        use crate::reaper::orphan::{Orphan, wait_file};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = planted_repo(&root);
        let manager = WorktreeManager::new(root.join("worktrees"), "archon/".into());
        let item = QueueItemId::parse("qi_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
        let branch = manager.branch_name(&item, "saved", 0);
        let created = manager.create(&repo, "demo", &item, &branch, None).unwrap();
        let ready = root.join("ready");
        let script = format!(
            "trap 'echo saved > late.txt; exit 0' TERM; touch {}; while :; do sleep 0.1; done",
            ready.display()
        );
        let writer = Orphan::start(&script, &created.path);
        wait_file(&ready);

        let kept = manager.remove(&root.join("data"), &repo, &created.path);
        let why = kept.unwrap_err().to_string();
        assert!(why.contains("uncommitted changes"), "{why}");
        assert!(writer.gone(), "the writer was ended");
        let saved = std::fs::read_to_string(created.path.join("late.txt")).unwrap();
        assert_eq!(saved, "saved\n", "what it saved on SIGTERM stays");
    }

    #[test]
    fn a_created_branch_is_deleted_only_at_the_tip_its_creator_left() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = planted_repo(&root);
        let manager = WorktreeManager::new(root.join("worktrees"), "archon/".into());
        let item = QueueItemId::parse("qi_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
        let branch = manager.branch_name(&item, "created", 0);
        let created = manager.create(&repo, "demo", &item, &branch, None).unwrap();
        let made_at = created.forked.clone().expect("this call made the branch");
        assert_eq!(commit_id(&repo, "main").unwrap(), Some(made_at.clone()));
        let again = manager.create(&repo, "demo", &item, &branch, None).unwrap();
        assert!(!again.added, "the worktree was there");
        assert_eq!(again.forked, None, "the branch was there");

        let who = ["-c", "user.name=a", "-c", "user.email=a@example.invalid"];
        let commit = ["commit", "--quiet", "--allow-empty", "-m", "moved"];
        let moving = daemon_git::DaemonGit::sealed_in(&created.path);
        moving
            .args([&who[..], &commit[..]].concat())
            .text()
            .unwrap();
        let moved = commit_id(&repo, &branch).unwrap().unwrap();
        assert_ne!(moved, made_at, "another writer moved the branch on");

        let refused = delete_created_branch(&repo, &branch, &made_at);
        assert!(refused.is_err(), "not where its creator made it");
        assert_eq!(commit_id(&repo, &branch).unwrap(), Some(moved.clone()));
        delete_created_branch(&repo, &branch, &moved).unwrap();
        assert!(
            !branch_exists(&repo, &branch).unwrap(),
            "deleted at its tip"
        );
    }

    /// The base moves on after its commit was read for a new branch: the
    /// branch is made at the commit read, which git was given, so the start
    /// that made it can take it back there. A start point given by name
    /// proves no commit, and the branch it makes is not claimed.
    #[test]
    fn a_new_branch_is_made_at_the_commit_read_for_it_though_its_base_moves() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = planted_repo(&root);
        let read = commit_id(&repo, "main").unwrap().unwrap();
        let who = ["-c", "user.name=a", "-c", "user.email=a@example.invalid"];
        let commit = ["commit", "--quiet", "--allow-empty", "-m", "moved"];
        let moving = daemon_git::DaemonGit::sealed_in(&repo);
        moving
            .args([&who[..], &commit[..]].concat())
            .text()
            .unwrap();
        let moved = commit_id(&repo, "main").unwrap().unwrap();
        assert_ne!(moved, read, "the base moved on");

        let path = root.join("tree");
        let place = path.to_str().unwrap();
        let at_commit = ["-b", "made", place, read.as_str()];
        let made = add_checked_out(&root, &repo, &path, &at_commit);
        assert_eq!(made.unwrap(), Some(read.clone()), "where it was read");
        assert_eq!(commit_id(&repo, "made").unwrap(), Some(read.clone()));
        git(&repo, &["worktree", "remove", "--force", place]).unwrap();
        delete_created_branch(&repo, "made", &read).unwrap();
        assert!(!branch_exists(&repo, "made").unwrap(), "taken back");

        let by_name = ["-b", "named", place, "main"];
        let named = add_checked_out(&root, &repo, &path, &by_name);
        assert_eq!(named.unwrap(), None, "a name proves no commit");
        assert_eq!(commit_id(&repo, "named").unwrap(), Some(moved));
    }

    /// `create` gives git the commit its base names, not the name: the new
    /// branch follows no upstream, which a remote-tracking name would set.
    #[test]
    fn a_new_worktree_s_branch_starts_from_a_commit_not_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = planted_repo(&root);
        let tip = commit_id(&repo, "main").unwrap().unwrap();
        let origin = root.join("origin.git");
        git(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        )
        .unwrap();
        git(&repo, &["update-ref", "refs/remotes/origin/main", &tip]).unwrap();
        let manager = WorktreeManager::new(root.join("worktrees"), "archon/".into());
        let item = QueueItemId::parse("qi_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
        let branch = manager.branch_name(&item, "tracked", 0);

        let base = Some("origin/main");
        let created = manager.create(&repo, "demo", &item, &branch, base).unwrap();
        assert_eq!(created.forked, Some(tip), "made at the commit read");
        assert_eq!(created.base, "origin/main", "its base keeps its name");
        let upstream = format!("branch.{branch}.merge");
        let followed = git_exit(&repo, &["config", "--get", &upstream]).unwrap();
        assert_eq!(followed, None, "git was given no name to follow");
    }

    #[test]
    fn an_add_that_was_never_checked_out_is_not_reused_and_is_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = planted_repo(&root);
        let at = commit_id(&repo, "main").unwrap().unwrap();
        let path = root.join("tree");
        let add = ["worktree", "add", "--no-checkout", "-b", "made"];
        let place = [path.to_str().unwrap(), "main"];
        let adding = daemon_git::DaemonGit::sealed_in(&repo);
        adding.args([&add[..], &place[..]].concat()).text().unwrap();

        let reused = reuse(&path, "made".into(), "main".into());
        let why = reused.unwrap_err().to_string();
        assert!(why.contains("never checked out"), "{why}");
        undo_add(&repo, &path, Some(("made", at))).unwrap();
        assert!(!path.exists(), "the worktree is removed");
        assert!(!branch_exists(&repo, "made").unwrap(), "and its branch");
    }

    #[test]
    fn slugs_never_end_in_a_dash() {
        assert_eq!(slug("abc -- "), "abc");
        assert_eq!(slug("--x"), "x");
        assert_eq!(slug(&format!("{}!b", "a".repeat(39))), "a".repeat(39));
    }
}
