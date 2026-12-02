//! [`advance`] and [`finish_advance`] against real worktrees: a branch moves
//! only with a worktree of archond's, and a move that stopped half way is
//! finished only when the index and the files both hold the commit.

use std::path::{Path, PathBuf};

use super::*;

struct Fixture {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    /// Where archond keeps its worktrees.
    owned: PathBuf,
    /// The worktree with `run` checked out at `from`.
    tree: PathBuf,
    shadow: Shadow,
    from: String,
    to: String,
}

fn git(dir: &Path, args: &[&str]) -> String {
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

/// `run` at `from` in a worktree under the directory `under`, and `to` one
/// commit ahead of it, changing `a.txt`.
fn fixture(under: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (repo, owned) = (root.join("repo"), root.join("worktrees"));
    git(&root, &["init", "--quiet", "-b", "main", "repo"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "--quiet", "-m", "one"]);
    let from = git(&repo, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("a.txt"), "two\n").unwrap();
    git(&repo, &["commit", "--quiet", "-am", "two"]);
    let to = git(&repo, &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(&owned).unwrap();
    let tree = root.join(under).join("run");
    let at = tree.to_str().unwrap();
    git(
        &repo,
        &["worktree", "add", "--quiet", "-b", "run", at, &from],
    );
    let shadow = Shadow::of(&root.join("data"), &repo).unwrap();
    Fixture {
        _dir: dir,
        repo,
        owned,
        tree,
        shadow,
        from,
        to,
    }
}

impl Fixture {
    fn run(&self) -> String {
        git(&self.repo, &["rev-parse", "refs/heads/run"])
    }

    fn finish(&self) -> Result<bool, ArchonError> {
        let step = ("run", self.from.as_str(), self.to.as_str());
        finish_advance(&self.shadow, &self.repo, &self.owned, step)
    }
}

/// Whether the files of `tree` hold `commit`, read as a stopped move was
/// read before its index was: against the commit alone.
fn files_alone_hold(tree: &Path, commit: &str) -> bool {
    let asked = std::process::Command::new("git")
        .arg("-C")
        .arg(tree)
        .args(["diff-index", "--quiet", commit, "--"])
        .status()
        .expect("git runs");
    asked.success()
}

/// Files that hold the commit say nothing of the index, which the worktree's
/// next commit is made from: the branch moves only once both hold it.
#[test]
fn a_stopped_advance_is_finished_only_when_the_index_holds_the_commit_too() {
    let f = fixture("worktrees");
    git(&f.tree, &["read-tree", "-m", "-u", &f.from, &f.to]);
    // Staged, then gone from the files: only the index holds it.
    std::fs::write(f.tree.join("extra.txt"), "extra\n").unwrap();
    git(&f.tree, &["add", "extra.txt"]);
    std::fs::remove_file(f.tree.join("extra.txt")).unwrap();
    assert!(
        files_alone_hold(&f.tree, &f.to),
        "the files against the commit do not show what is staged"
    );
    let staged = git(&f.tree, &["diff", "--cached", "--name-only", &f.to]);
    assert_eq!(staged, "extra.txt", "the index holds more than the commit");

    assert!(
        !f.finish().unwrap(),
        "an index elsewhere is no finished move"
    );
    assert_eq!(f.run(), f.from, "the branch stays");

    git(&f.tree, &["rm", "--quiet", "--cached", "extra.txt"]);
    assert!(f.finish().unwrap(), "index and files hold the commit");
    assert_eq!(f.run(), f.to);
    assert_eq!(git(&f.tree, &["status", "--porcelain"]), "");
}

/// A worktree elsewhere, as the operator's own checkout is, is not archond's
/// to move: neither a move nor the finishing of one moves its branch.
#[test]
fn a_branch_checked_out_outside_archond_s_worktrees_is_never_moved() {
    let f = fixture("elsewhere");
    // Index and files at the commit, as a move that stopped would leave them.
    git(&f.tree, &["read-tree", "-m", "-u", &f.from, &f.to]);
    assert_eq!(git(&f.tree, &["diff", "--name-only", &f.to]), "");
    assert_eq!(
        git(&f.tree, &["diff", "--cached", "--name-only", &f.to]),
        ""
    );

    let moved = advance(&f.shadow, &f.repo, &f.owned, "run", &f.from, &f.to);
    for refused in [moved.map(|()| true), f.finish()] {
        match refused {
            Err(ArchonError::Invalid(why)) => {
                assert!(why.contains("no worktree of archond's"), "{why}");
            }
            other => panic!("a foreign worktree's branch was touched: {other:?}"),
        }
    }
    assert_eq!(f.run(), f.from, "the branch stays");
}

/// A branch no worktree has checked out has nothing a stop could have left.
#[test]
fn a_branch_without_a_worktree_has_no_advance_to_finish() {
    let f = fixture("worktrees");
    let at = f.tree.to_str().unwrap();
    git(&f.repo, &["worktree", "remove", "--force", at]);
    assert!(!f.finish().unwrap());
    assert_eq!(f.run(), f.from, "the branch stays");
}
