//! [`Merging::pushed_merge`] against a real `origin`: a merge an earlier try
//! pushed is built on only when a try makes that very merge again.

use std::path::{Path, PathBuf};

use archon_core::pull_request::{OntoTarget, PullRequestRef};

use super::*;

struct Fixture {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    shadow: Shadow,
    onto: OntoPullRequest,
    identity: Identity,
    /// The run branch's checked commit, one past the frozen head.
    checked: String,
    /// The base's head, one commit past the merge pull request #100 landed as.
    base: String,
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

fn commit(repo: &Path, file: &str, content: &str) -> String {
    std::fs::write(repo.join(file), content).unwrap();
    git(repo, &["add", file]);
    git(repo, &["commit", "--quiet", "-m", file]);
    git(repo, &["rev-parse", "HEAD"])
}

/// `feature` (#100) forks from `main` and `run` adds a commit to it; `main`
/// then takes `feature` with a merge commit and gains a commit of its own.
/// `origin` is a bare repository.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (repo, origin) = (root.join("repo"), root.join("origin.git"));
    git(&root, &["init", "--quiet", "--bare", "origin.git"]);
    git(&root, &["init", "--quiet", "-b", "main", "repo"]);
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    commit(&repo, "base.txt", "base\n");
    git(&repo, &["checkout", "--quiet", "-b", "feature"]);
    let frozen = commit(&repo, "feature.txt", "feature\n");
    git(&repo, &["checkout", "--quiet", "-b", "run"]);
    let checked = commit(&repo, "other.txt", "other\n");
    git(&repo, &["checkout", "--quiet", "main"]);
    let merge = ["merge", "--quiet", "--no-ff", "-m", "Merge #100", "feature"];
    git(&repo, &merge);
    let base = commit(&repo, "later.txt", "later\n");
    let onto = OntoPullRequest {
        target: OntoTarget::Pr(100),
        pr: PullRequestRef::from_url("https://github.com/o/r/pull/100").unwrap(),
        node_id: None,
        head_repository: "o/r".into(),
        head_ref: "feature".into(),
        base_ref: "main".into(),
        head_sha: frozen,
        review_only: false,
    };
    let identity = Identity {
        name: "Archon".into(),
        email: "archon@localhost".into(),
    };
    let shadow = Shadow::of(&root.join("data"), &repo).unwrap();
    Fixture {
        _dir: dir,
        repo,
        shadow,
        onto,
        identity,
        checked,
        base,
    }
}

impl Fixture {
    fn merging(&self) -> Merging<'_> {
        Merging {
            shadow: &self.shadow,
            repo: &self.repo,
            onto: &self.onto,
            base: ("main", self.base.as_str()),
            branch: "run",
            identity: &self.identity,
        }
    }

    /// `origin`'s run branch as an earlier try, or anyone else, left it.
    fn pushed(&self, tip: &str) {
        let update = format!("{tip}:refs/heads/run");
        git(
            &self.repo,
            &["push", "--quiet", "--force", "origin", &update],
        );
    }

    fn tree(&self, commit: &str) -> String {
        git(&self.repo, &["rev-parse", &format!("{commit}^{{tree}}")])
    }
}

/// A second "merge" of a base commit the first already holds has the first's
/// tree, yet no try makes one: a try that holds the base merges nothing.
#[test]
fn a_pushed_link_no_try_makes_is_not_built_on_whatever_its_tree() {
    let f = fixture();
    let merging = f.merging();
    let first = merging.plain(&f.checked, &f.base).unwrap().unwrap();
    assert_ne!(first, f.checked, "a merge commit over the base");
    f.pushed(&first);
    let built_on = merging.pushed_merge(&f.checked).unwrap();
    assert_eq!(built_on, Some(first.clone()), "a try's own merge");

    let tree = f.tree(&first);
    let parents = ["-p", first.as_str(), "-p", f.base.as_str()];
    let forged = [
        &["commit-tree", tree.as_str()][..],
        &parents,
        &["-m", "Merge"],
    ]
    .concat();
    let forged = git(&f.repo, &forged);
    assert_eq!(f.tree(&forged), tree, "the tree of the link below it");
    f.pushed(&forged);
    assert_eq!(merging.pushed_merge(&f.checked).unwrap(), None);
}

/// A link whose tree is not the one its merge gives is not built on either.
#[test]
fn a_pushed_link_with_another_tree_than_its_merge_is_not_built_on() {
    let f = fixture();
    let merging = f.merging();
    let tree = f.tree(&f.checked);
    let parents = ["-p", f.checked.as_str(), "-p", f.base.as_str()];
    let ours = [
        &["commit-tree", tree.as_str()][..],
        &parents,
        &["-m", "Merge"],
    ]
    .concat();
    let ours = git(&f.repo, &ours);
    f.pushed(&ours);
    assert_eq!(merging.pushed_merge(&f.checked).unwrap(), None);
}
