//! Fold current reviewer results in creation order, retaining only resolutions on the delivered history.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use archon_core::error::ArchonError;
use archon_pipeline::review::{ReviewFinding, Verdict};

use super::Read;
use crate::worktree;

pub(super) struct Decision {
    pub heads: usize,
    pub outside_limit: bool,
    pub exceeded: bool,
    pub passed: bool,
    pub open: BTreeMap<String, ReviewFinding>,
}

#[cfg(test)]
fn decide(
    workspace: &Path,
    head: &str,
    reads: &[Read],
    limit: usize,
) -> Result<Decision, ArchonError> {
    let heads = reads
        .iter()
        .filter(|(_, verdict)| verdict.coverage_error.is_none())
        .map(|(_, verdict)| verdict.head.as_str());
    decide_with_heads(workspace, head, reads, heads, limit)
}

pub(super) fn decide_with_heads<'a>(
    workspace: &Path,
    head: &str,
    reads: &[Read],
    reviewed: impl Iterator<Item = &'a str>,
    limit: usize,
) -> Result<Decision, ArchonError> {
    assert!(limit > 0);
    assert!(!head.is_empty());
    let mut heads = BTreeSet::new();
    let mut in_budget = BTreeMap::new();
    let mut exceeded = false;
    for reviewed in reviewed {
        if let Some(commit) = worktree::commit_id(workspace, reviewed)? {
            if heads.len() == limit && !heads.contains(&commit) {
                exceeded = true;
                continue;
            }
            heads.insert(commit.clone());
            in_budget.insert(reviewed, commit);
        }
    }
    let mut history = super::History::new(workspace);
    let mut retained = Vec::new();
    for (agent, verdict) in reads.iter().filter(|(_, r)| r.coverage_error.is_none()) {
        if let Some(commit) = in_budget.get(verdict.head.as_str())
            && history.holds(commit, head)?
        {
            retained.push((agent.as_str(), verdict, commit.as_str()));
        }
    }
    let (passed, open) = fold_findings(&mut history, head, &retained)?;
    Ok(Decision {
        exceeded,
        heads: heads.len(),
        outside_limit: heads.len() == limit && !heads.contains(head),
        passed,
        open,
    })
}

type Retained<'a> = (&'a str, &'a Verdict, &'a str);

fn fold_findings(
    history: &mut super::History,
    head: &str,
    retained: &[Retained<'_>],
) -> Result<(bool, BTreeMap<String, ReviewFinding>), ArchonError> {
    let mut open = BTreeMap::new();
    let mut listings: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for (agent, verdict, commit) in retained {
        for (i, listed) in verdict.listed_findings.iter().enumerate() {
            let id = listed
                .id
                .clone()
                .unwrap_or_else(|| format!("{agent}:{}", i + 1));
            let finding = open.entry(id.clone()).or_insert_with(|| listed.clone());
            finding.blocking |= listed.blocking;
            listings.entry(id).or_default().insert(commit);
        }
    }
    let mut passed = false;
    for &(_, verdict, commit) in retained {
        if commit == head {
            passed = verdict.pass;
        }
        for id in &verdict.resolved_findings {
            if let Some(origins) = listings.get(id)
                && covers_listings(history, origins, commit)?
            {
                open.remove(id);
            }
        }
    }
    assert!(open.keys().all(|id| listings.contains_key(id)));
    Ok((passed && !open.values().any(|f| f.blocking), open))
}

fn covers_listings(
    history: &mut super::History,
    origins: &BTreeSet<&str>,
    commit: &str,
) -> Result<bool, ArchonError> {
    assert!(!origins.is_empty());
    for &origin in origins {
        if origin == commit || !history.holds(origin, commit)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_pipeline::review::Verdict;
    use serde_json::{Value, json};

    fn git(dir: &Path, args: &[&str]) -> String {
        crate::worktree::daemon_git::DaemonGit::sealed_in(dir)
            .args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
            .args(args.iter().copied())
            .text()
            .unwrap()
    }

    fn read(agent: &str, head: &str, pass: bool, findings: Value, resolved: Value) -> Read {
        let data = json!({"head":head,"findings":findings,"resolved_findings":resolved});
        let line = if pass {
            "VERDICT: PASS"
        } else {
            "VERDICT: FAIL"
        };
        (agent.into(), Verdict::explicit(line, Some(&data)).unwrap())
    }

    #[test]
    fn sibling_resolutions_and_explicitly_open_ids_survive_until_a_descendant_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        git(repo, &["init", "-q"]);
        git(repo, &["commit", "-qm", "first", "--allow-empty"]);
        let first = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["commit", "-qm", "discarded", "--allow-empty"]);
        let sibling = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["checkout", "--detach", &first]);
        git(repo, &["commit", "-qm", "retained", "--allow-empty"]);
        let head = git(repo, &["rev-parse", "HEAD"]);
        let mut reads = vec![
            read(
                "agt_a",
                &first,
                false,
                json!([{"blocking":true,"title":"bug","category":"correctness","path":"a","line":1,"failure_scenario":"empty input panics","trace":"empty -> index 0 -> panic","suggested_patch":"check length","siblings":[]},{"blocking":false,"title":"docs"}]),
                json!([]),
            ),
            read(
                "b",
                &sibling,
                true,
                json!([]),
                json!([{"id":"agt_a:1","head":sibling,"evidence":"empty input test passed"}]),
            ),
            read(
                "c",
                &head,
                true,
                json!([{"id":"agt_a:1","blocking":false,"title":"still open"}]),
                json!([{"id":"agt_a:1","head":head,"evidence":"empty input test passed"}]),
            ),
        ];
        let decision = decide(repo, &head, &reads, 3).unwrap();
        assert_eq!(decision.heads, 3);
        assert!(!decision.passed);
        assert_eq!(decision.open.len(), 2);
        reads[2] = read("c", &head, true, json!([]), json!([]));
        let omitted = decide(repo, &head, &reads, 3).unwrap();
        assert!(!omitted.passed);
        assert!(omitted.open["agt_a:1"].blocking);
        reads[2] = read(
            "c",
            &head,
            true,
            json!([]),
            json!([{"id":"agt_a:1","head":head,"evidence":"empty input test passed"}]),
        );
        let corrected = decide(repo, &head, &reads, 3).unwrap();
        assert!(corrected.passed);
        assert!(!corrected.open.contains_key("agt_a:1"));
        assert!(corrected.open.contains_key("agt_a:2"));
    }

    #[test]
    fn a_final_pass_with_only_follow_ups_ships_and_carries_them() {
        let tmp = tempfile::tempdir().unwrap();
        let (first, head) = two_commits(tmp.path());
        let resolved =
            json!({"id":"agt_a:1","evidence":"empty input test passed","status":"resolved"});
        let decision = decide(tmp.path(), &head, &final_pass(&first, &head, resolved), 3).unwrap();
        assert!(decision.passed, "a pass with only follow-ups ships");
        assert!(!decision.open.contains_key("agt_a:1"));
        assert_eq!(decision.open.len(), 2, "its follow-ups are carried");
        assert!(decision.open.values().all(|f| !f.blocking));
    }

    #[test]
    fn a_resolution_that_says_not_resolved_keeps_the_blocker_open() {
        let tmp = tempfile::tempdir().unwrap();
        let (first, head) = two_commits(tmp.path());
        for resolved in [
            json!({"id":"agt_a:1","resolved":false,"evidence":"empty input still panics"}),
            json!({"id":"agt_a:1","status":false,"evidence":"a flag is no status"}),
            json!({"id":"agt_a:1","resolved":"yes","evidence":"a string is no flag"}),
            json!({"id":"agt_a:1","status":"open","evidence":"not fixed"}),
        ] {
            let reads = final_pass(&first, &head, resolved.clone());
            let decision = decide(tmp.path(), &head, &reads, 3).unwrap();
            assert!(!decision.passed, "{resolved} must not ship the blocker");
            assert!(decision.open["agt_a:1"].blocking, "{resolved}");
        }
    }

    fn two_commits(repo: &Path) -> (String, String) {
        git(repo, &["init", "-q"]);
        git(repo, &["commit", "-qm", "first", "--allow-empty"]);
        let first = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["commit", "-qm", "fix", "--allow-empty"]);
        (first, git(repo, &["rev-parse", "HEAD"]))
    }

    /// A blocker found on `first`, then a passing re-check of `head` with two follow-ups.
    fn final_pass(first: &str, head: &str, resolved: Value) -> Vec<Read> {
        let follow_up = |id: &str| json!({"id":id,"blocking":false,"category":"correctness","classification":"regression","summary":"order the refresh checks"});
        vec![
            read(
                "agt_a",
                first,
                false,
                json!([{"blocking":true,"title":"bug","category":"correctness","path":"a","line":1,"failure_scenario":"empty input panics","trace":"empty -> index 0 -> panic","suggested_patch":"check length","siblings":[]}]),
                json!([]),
            ),
            read(
                "agt_b",
                head,
                true,
                json!([follow_up("N1"), follow_up("N2")]),
                json!([resolved]),
            ),
        ]
    }
}
