//! A check round reads only the fix commits. A new blocker it reports counts only where
//! those commits changed code; anything else goes to the lead as a follow-up.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use archon_core::error::ArchonError;
use archon_pipeline::review::Verdict;

use archon_core::run::StageRun;

use super::record::Report;
use crate::context::DaemonContext;
use crate::worktree::daemon_git::DaemonGit;

/// Each file's lines the commits from `base` to `head` added or changed, as inclusive
/// ranges of the new file's line numbers. A pure deletion anchors the lines around it,
/// and a deleted file every line.
pub(super) struct Changed {
    root: PathBuf,
    files: BTreeMap<String, Vec<(u64, u64)>>,
}

pub(super) fn changed_lines(
    workspace: &Path,
    base: &str,
    head: &str,
) -> Result<Changed, ArchonError> {
    assert!(workspace.is_absolute(), "a run workspace is absolute");
    assert!(
        !base.is_empty() && !head.is_empty(),
        "a fix delta names both ends"
    );
    let range = format!("{base}..{head}");
    let names = |filter: &str| -> Result<BTreeSet<String>, ArchonError> {
        let out = git_bytes(
            workspace,
            &["diff", "--no-renames", filter, "--name-only", "-z", &range],
        )?;
        Ok(out
            .split(|b| *b == 0)
            .filter(|name| !name.is_empty())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect())
    };
    let deleted = names("--diff-filter=D")?;
    let mut files = BTreeMap::new();
    for path in names("--diff-filter=d")? {
        // One file per diff, read by its hunk headers alone: no file header is parsed.
        let spec = format!(":(literal){path}");
        let args = [
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-renames",
            "-U0",
            &range,
            "--",
            &spec,
        ];
        let ranges = hunks(&String::from_utf8_lossy(&git_bytes(workspace, &args)?));
        files.insert(path, ranges);
    }
    for path in deleted {
        files.insert(path, vec![(1, u64::MAX)]);
    }
    debug_assert!(files.values().flatten().all(|(from, to)| from <= to));
    Ok(Changed {
        root: workspace.to_path_buf(),
        files,
    })
}

fn git_bytes(workspace: &Path, args: &[&str]) -> Result<Vec<u8>, ArchonError> {
    let ran = DaemonGit::sealed_in(workspace)
        .args(args.iter().copied())
        .output()?;
    if !ran.status.success() {
        return Err(ran.failure());
    }
    Ok(ran.stdout)
}

/// The new-file line ranges of one file's `-U0` diff. Content lines start with `+`, `-` or
/// a space, so only a hunk header starts with `@@ `.
fn hunks(diff: &str) -> Vec<(u64, u64)> {
    diff.lines()
        .filter_map(|line| line.strip_prefix("@@ "))
        .filter_map(new_range)
        .collect()
}

/// The new-file lines a hunk header `-a,b +c,d @@` covers.
fn new_range(hunk: &str) -> Option<(u64, u64)> {
    let added = hunk
        .split_whitespace()
        .find_map(|word| word.strip_prefix('+'))?;
    let (start, count) = match added.split_once(',') {
        Some((start, count)) => (start.parse::<u64>().ok()?, count.parse::<u64>().ok()?),
        None => (added.parse::<u64>().ok()?, 1),
    };
    Some(match count {
        0 => (start.max(1), start + 1),
        _ => (start, start + count - 1),
    })
}

impl Changed {
    /// Whether `line` of `path`, relative to the workspace or under it, is one the fix changed.
    fn anchored(&self, path: &str, line: u64) -> bool {
        let root = self.root.to_string_lossy();
        let path = path.strip_prefix(root.as_ref()).unwrap_or(path);
        let path = path.trim_start_matches('/');
        let path = path.strip_prefix("./").unwrap_or(path);
        self.files.get(path).is_some_and(|ranges| {
            ranges
                .iter()
                .any(|(from, to)| (*from..=*to).contains(&line))
        })
    }
}

/// The IDs of the blocking findings `earlier` reports hold: the frozen fix-now list a check
/// round may name as still unfixed. Each finding's own `id` and its positional one count.
pub(super) fn open_ids<'a>(earlier: impl Iterator<Item = &'a Report>) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for report in earlier {
        for (index, finding) in report.findings.iter().enumerate() {
            if !finding.blocking {
                continue;
            }
            ids.insert(format!("{}:{}", report.agent, index + 1));
            ids.extend(finding.id.clone());
        }
    }
    assert!(ids.iter().all(|id| !id.is_empty()), "an ID names a finding");
    ids
}

/// Every finding ID `earlier` reports name, blocking or not: a finding the lead deferred is
/// stored demoted, yet a check round may list it again. Each own `id` and positional one.
pub(super) fn earlier_ids<'a>(earlier: impl Iterator<Item = &'a Report>) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for report in earlier {
        assert!(!report.agent.is_empty(), "a report names its reviewer");
        for (index, finding) in report.findings.iter().enumerate() {
            ids.insert(format!("{}:{}", report.agent, index + 1));
            ids.extend(finding.id.clone());
        }
    }
    ids
}

/// The finding IDs the `Review-Fix` trailers of the commits from `base` to `head` name: the
/// fix-now list, which the lead can no longer defer.
fn fixed_ids(workspace: &Path, base: &str, head: &str) -> Result<BTreeSet<String>, ArchonError> {
    assert!(workspace.is_absolute(), "a run workspace is absolute");
    assert_ne!(base, head, "a fix has commits");
    let log = crate::worktree::git(
        workspace,
        &[
            "log",
            "--no-merges",
            "--format=%(trailers:key=Review-Fix,valueonly,unfold,separator=%x0a)",
            &format!("{base}..{head}"),
            "--",
        ],
    )?;
    let ids = log.lines().map(str::trim).filter(|id| !id.is_empty());
    Ok(ids.map(str::to_owned).collect())
}

/// Hold a check round's `verdict` to the fix: a blocker that names no ID of the `open`
/// fix-now list and is not anchored on a line the fix `changed` becomes a follow-up.
/// Whether any did.
pub(super) fn confine(verdict: &mut Verdict, changed: &Changed, open: &BTreeSet<String>) -> bool {
    verdict.demote_blockers(|_, finding| {
        if finding.id.as_ref().is_some_and(|id| open.contains(id)) {
            return false;
        }
        let at = finding.path.as_deref().zip(finding.line);
        !at.is_some_and(|(path, line)| changed.anchored(path, line))
    })
}

/// Hold `verdict`, a delta read of `(base, head)`, to the fix when it is a check round: when
/// earlier reports of `stage` read `base` or its ancestors, only the commits after the last
/// such head are the fix. A whole read never reaches here. For a check round, the finding IDs
/// the lead may still defer: every one the earlier rounds named but no fix commit's trailer.
pub(super) async fn hold_to_fix(
    ctx: &DaemonContext,
    stage: &StageRun,
    (base, head): &(String, String),
    verdict: &mut Verdict,
) -> Result<Option<BTreeSet<String>>, ArchonError> {
    assert_ne!(base, head, "a delta read has commits");
    let workspace = ctx.store.lock().await.run(&stage.run)?.workspace;
    let tally = super::rounds::load_from(&*ctx.store.lock().await, &stage.id)?;
    let mut history = super::History::new(&workspace);
    let mut last: Option<String> = None;
    let mut earlier = Vec::new();
    for report in &tally.reports {
        let Some(read) = report.head.as_deref() else {
            continue;
        };
        let Some(read) = crate::worktree::commit_id(&workspace, read)? else {
            continue;
        };
        if read == *head || (read != *base && !history.holds(&read, base)?) {
            continue;
        }
        earlier.push(report);
        let later = match &last {
            Some(last) => history.holds(last, &read)?,
            None => true,
        };
        if later {
            last = Some(read);
        }
    }
    let Some(fixed_from) = last else {
        return Ok(None);
    };
    assert_ne!(&fixed_from, head, "a fix has commits");
    let changed = changed_lines(&workspace, &fixed_from, head)?;
    confine(verdict, &changed, &open_ids(earlier.iter().copied()));
    let fixed = fixed_ids(&workspace, &fixed_from, head)?;
    let mut deferrable = earlier_ids(earlier.into_iter());
    deferrable.retain(|id| !fixed.contains(id));
    Ok(Some(deferrable))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "core.quotePath=true",
            ])
            .args(args)
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn changed(files: &[(&str, Vec<(u64, u64)>)]) -> Changed {
        let files = files.iter().map(|(p, r)| ((*p).to_owned(), r.clone()));
        Changed {
            root: PathBuf::from("/work/tree"),
            files: files.collect(),
        }
    }

    #[test]
    fn hunk_headers_name_the_new_lines_and_a_deletion_anchors_around_it() {
        let diff = "@@ -10,2 +10,3 @@ fn a()\n+++ not a header\n@@ -40 +41,0 @@ fn b()\n";
        assert_eq!(hunks(diff), [(10, 12), (41, 42)]);
        let fix = changed(&[("src/a.rs", vec![(10, 12)])]);
        assert!(fix.anchored("./src/a.rs", 11));
        assert!(
            fix.anchored("/work/tree/src/a.rs", 11),
            "an absolute path in the tree"
        );
        assert!(!fix.anchored("src/a.rs", 13));
    }

    #[test]
    fn every_changed_file_is_read_whatever_its_name_or_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-q"]);
        git(repo, &["config", "diff.noprefix", "true"]);
        std::fs::write(repo.join("two words.rs"), "a\n").unwrap();
        std::fs::write(repo.join("café.rs"), "a\n").unwrap();
        std::fs::write(repo.join("latin.txt"), b"a\n").unwrap();
        std::fs::write(repo.join("gone.rs"), "a\nb\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-q", "-m", "base"]);
        let base = git(repo, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("two words.rs"), "a\n++ i;\n").unwrap();
        std::fs::write(repo.join("café.rs"), "a\nb\n").unwrap();
        std::fs::write(repo.join("latin.txt"), b"a\ncaf\xe9\n").unwrap();
        std::fs::remove_file(repo.join("gone.rs")).unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "fix"]);
        let head = git(repo, &["rev-parse", "HEAD"]);
        let fix = changed_lines(repo, &base, &head).unwrap();
        for path in ["two words.rs", "café.rs", "latin.txt"] {
            assert!(fix.anchored(path, 2), "{path}: {:?}", fix.files);
            assert!(!fix.anchored(path, 1), "{path}");
        }
        assert!(
            fix.anchored("gone.rs", 2),
            "a deleted file anchors every line"
        );
    }

    #[test]
    fn a_check_round_blocker_outside_the_fix_becomes_a_follow_up() {
        let fix = changed(&[("src/a.rs", vec![(10, 12)])]);
        let read = |path: &str, line: u64, id: Option<&str>| {
            let mut finding = json!({"blocking": true, "title": "t", "path": path,
                "line": line, "failure_scenario": "empty input panics"});
            if let Some(id) = id {
                finding["id"] = json!(id);
            }
            let data = json!({"verdict": "fail", "head": "1234567", "findings": [finding]});
            Verdict::explicit_round("VERDICT: FAIL", Some(&data), true).unwrap()
        };
        let open = BTreeSet::from(["agt_a:1".to_owned()]);
        let mut outside = read("src/a.rs", 99, None);
        assert!(!outside.pass && confine(&mut outside, &fix, &open));
        assert!(outside.pass && !outside.listed_findings[0].blocking);

        let mut invented = read("src/other.rs", 2, Some("agt_other:42"));
        assert!(
            confine(&mut invented, &fix, &open),
            "an unknown ID is no fix-now finding"
        );

        let mut inside = read("src/a.rs", 11, None);
        assert!(!confine(&mut inside, &fix, &open));
        let mut unfixed = read("src/other.rs", 2, Some("agt_a:1"));
        assert!(
            !confine(&mut unfixed, &fix, &open),
            "an open fix-now ID still blocks"
        );
        assert!(!unfixed.pass && unfixed.listed_findings[0].blocking);
    }
}
