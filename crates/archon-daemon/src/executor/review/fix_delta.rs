//! A check round reads only the fix commits. A new blocker it reports counts only where
//! those commits changed code; anything else goes to the lead as a follow-up.

use std::collections::BTreeMap;
use std::path::Path;

use archon_core::error::ArchonError;
use archon_pipeline::review::Verdict;

use crate::worktree::daemon_git::DaemonGit;

/// Each file's lines the commits from `base` to `head` added or changed, as inclusive
/// ranges of the new file's line numbers. A pure deletion anchors the lines around it.
pub(super) type Changed = BTreeMap<String, Vec<(u64, u64)>>;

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
    let diff = DaemonGit::sealed_in(workspace)
        .args(["diff", "--no-color", "--no-ext-diff", "-U0", &range])
        .text()?;
    Ok(parse(&diff))
}

fn parse(diff: &str) -> Changed {
    let mut changed = Changed::new();
    let mut file: Option<String> = None;
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            file = path.strip_prefix("b/").map(str::to_owned);
            continue;
        }
        let (Some(path), Some(hunk)) = (&file, line.strip_prefix("@@ ")) else {
            continue;
        };
        if let Some(range) = new_range(hunk) {
            changed.entry(path.clone()).or_default().push(range);
        }
    }
    debug_assert!(changed.values().flatten().all(|(from, to)| from <= to));
    changed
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

fn anchored(changed: &Changed, path: &str, line: u64) -> bool {
    let path = path.strip_prefix("./").unwrap_or(path);
    changed.get(path).is_some_and(|ranges| {
        ranges
            .iter()
            .any(|(from, to)| (*from..=*to).contains(&line))
    })
}

/// Hold a check round's `verdict` to the fix: a blocker that names no earlier finding ID and
/// is not anchored on a line the fix `changed` becomes a follow-up. Whether any did.
pub(super) fn confine(verdict: &mut Verdict, changed: &Changed) -> bool {
    verdict.demote_blockers(|_, finding| {
        if finding.id.is_some() {
            return false;
        }
        let at = finding.path.as_deref().zip(finding.line);
        !at.is_some_and(|(path, line)| anchored(changed, path, line))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DIFF: &str = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -10,2 +10,3 @@ fn a()
@@ -40 +41,0 @@ fn b()
diff --git a/gone.rs b/gone.rs
--- a/gone.rs
+++ /dev/null
@@ -1,3 +0,0 @@
";

    #[test]
    fn hunks_name_the_new_lines_and_a_deletion_anchors_around_it() {
        let changed = parse(DIFF);
        assert_eq!(changed["src/a.rs"], [(10, 12), (41, 42)]);
        assert!(
            !changed.contains_key("gone.rs"),
            "a deleted file has no new lines"
        );
        assert!(anchored(&changed, "./src/a.rs", 11));
        assert!(!anchored(&changed, "src/a.rs", 13));
    }

    #[test]
    fn a_check_round_blocker_outside_the_fix_becomes_a_follow_up() {
        let changed = parse(DIFF);
        let blocker = |path: &str, line: u64| {
            json!({"blocking": true, "title": "t", "path": path, "line": line,
                   "failure_scenario": "empty input panics"})
        };
        let data =
            json!({"verdict": "fail", "head": "1234567", "findings": [blocker("src/a.rs", 99)]});
        let mut outside = Verdict::explicit_round("VERDICT: FAIL", Some(&data), true).unwrap();
        assert!(!outside.pass && confine(&mut outside, &changed));
        assert!(
            outside.pass && !outside.listed_findings[0].blocking,
            "{outside:?}"
        );

        let data =
            json!({"verdict": "fail", "head": "1234567", "findings": [blocker("src/a.rs", 11)]});
        let mut inside = Verdict::explicit_round("VERDICT: FAIL", Some(&data), true).unwrap();
        assert!(!confine(&mut inside, &changed));
        assert!(!inside.pass && inside.listed_findings[0].blocking);
    }
}
