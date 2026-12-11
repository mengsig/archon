//! The review scope a run carries from earlier reviews of its change: an earlier
//! run of the item on its branch, or the items an `onto` item continues
//! (ARCHITECTURE §8.2). Reviewers read the delta from the newest head an earlier
//! review read; a new finding outside it is a follow-up unless it is a crash,
//! data loss or a security defect, and the blockers handed over stay open by ID.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::pull_request::OntoTarget;
use archon_core::run::PipelineRun;
use archon_pipeline::review::roles::{
    CarriedScope, ReviewBudgetLedger, RoleEvaluation, RoleFinding, RoleRecordKind,
    RoleReviewRecord, RoleVerdict,
};
use archon_queue::{RunReview, Store};

use super::budget;
use crate::context::DaemonContext;
use crate::worktree;

/// Most earlier heads tried as a baseline, newest first: each costs a git call.
const MAX_BASELINES: usize = 16;

/// What earlier reviews of a run's change left it: the heads they read, newest
/// first, the item's own blockers still open, and those other items handed over.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Carried {
    pub(super) heads: Vec<String>,
    pub(super) own_open: BTreeSet<String>,
    pub(super) handed: BTreeMap<String, RoleFinding>,
}

impl Carried {
    fn carried_open(&self) -> BTreeSet<String> {
        self.own_open
            .iter()
            .chain(self.handed.keys())
            .cloned()
            .collect()
    }
}

/// The reviews `run`'s change carries: its item's earlier runs on the same branch
/// (a fresh retry has none) and, for an `onto` item, the items that delivered
/// to that pull request. `None` when no earlier review read any head of it.
pub(super) fn carried(store: &Store, run: &PipelineRun) -> Result<Option<Carried>, ArchonError> {
    let item = store.item(&run.item)?;
    assert_eq!(item.id, run.item, "a run belongs to its item");
    let mut found = Carried::default();
    let ledger = budget::load(store, &run.item)?;
    let runs = store.runs_for_item(&run.item)?;
    let earlier = runs.iter().take_while(|r| r.id != run.id);
    let same_branch = earlier.filter(|r| r.branch == run.branch && r.workspace == run.workspace);
    let mut own_records = Vec::new();
    for earlier in same_branch.collect::<Vec<_>>().into_iter().rev() {
        let (heads, records) = run_heads(store, earlier, &ledger)?;
        found.heads.extend(heads);
        own_records.extend(records);
    }
    found.own_open = open_in(own_records.into_iter()).into_keys().collect();
    // A fresh retry starts again from the base branch: it carries no other item's review.
    if let Some(onto) = item.onto.as_ref().filter(|_| item.fresh_retries == 0) {
        // Oldest first: an item target not yet delivered to the pull request is the newest.
        let mut sources = store.items_delivered_to(&onto.pr)?;
        if let OntoTarget::Item(target) = &onto.target {
            sources.push(target.clone());
        }
        sources.retain(|source| *source != item.id);
        let read = (dedupe(sources).iter())
            .map(|id| Source::read(store, id))
            .collect::<Result<Vec<_>, _>>()?;
        let mut open = BTreeMap::new();
        for (at, source) in read.iter().enumerate() {
            source.settle(at, &mut open);
        }
        found.handed = (open.into_iter())
            .filter_map(|(id, raised): (String, Vec<(usize, RoleFinding)>)| {
                Some((id, raised.last()?.1.clone()))
            })
            .collect();
        for source in read.into_iter().rev() {
            found.heads.extend(source.heads);
        }
    }
    found.heads = dedupe(found.heads);
    found.heads.truncate(MAX_BASELINES);
    assert!(
        found.handed.values().all(|f| f.blocking),
        "only blockers are handed over"
    );
    Ok((!found.heads.is_empty()).then_some(found))
}

/// The heads run `run`'s reviews read, newest first, and its role records.
fn run_heads<'a>(
    store: &Store,
    run: &PipelineRun,
    ledger: &'a ReviewBudgetLedger,
) -> Result<(Vec<String>, Vec<&'a RoleReviewRecord>), ArchonError> {
    let stages: BTreeSet<String> = (store.stage_runs(&run.id)?.into_iter())
        .map(|s| s.id.to_string())
        .collect();
    let records: Vec<_> = (ledger.records.iter())
        .filter(|r| stages.contains(&r.stage_run))
        .collect();
    let heads = reviewed_heads(store.run_review(&run.id)?, &records);
    assert!(
        records.len() <= ledger.records.len(),
        "a run's records are its item's"
    );
    Ok((heads, records))
}

/// What one item's reviews left a change that continues it.
struct Source {
    /// The heads they read, run by run from the newest.
    heads: Vec<String>,
    ledger: ReviewBudgetLedger,
    /// Whether its newest run passed a verified review.
    passed: bool,
}

impl Source {
    fn read(store: &Store, id: &QueueItemId) -> Result<Self, ArchonError> {
        let ledger: ReviewBudgetLedger = budget::load(store, id)?;
        let runs = store.runs_for_item(id)?;
        let mut heads = Vec::new();
        let mut passed = None;
        for run in runs.iter().rev() {
            let (read, _) = run_heads(store, run, &ledger)?;
            passed.get_or_insert(store.run_review(&run.id)?.is_some());
            heads.extend(read);
        }
        let all: Vec<&RoleReviewRecord> = ledger.records.iter().collect();
        heads.extend(reviewed_heads(None, &all));
        let passed = passed == Some(true);
        assert!(
            !passed || !heads.is_empty(),
            "a verified pass names its head"
        );
        assert!(heads.iter().all(|h| !h.is_empty()), "a head names a commit");
        Ok(Self {
            heads,
            ledger,
            passed,
        })
    }

    /// Replay this item's (source `at`'s) verdicts in order over `open`, each ID's
    /// blockers by source: a resolution by the blocker's role settles this item's
    /// own, else those older items handed it. A verified pass raises nothing.
    fn settle(&self, at: usize, open: &mut BTreeMap<String, Vec<(usize, RoleFinding)>>) {
        for record in &self.ledger.records {
            let RoleRecordKind::Verdict {
                findings,
                resolved_findings,
                ..
            } = &record.kind
            else {
                continue;
            };
            let by_role = |f: &RoleFinding| record.role.is_none_or(|role| role == f.role);
            for id in resolved_findings {
                let Some(raised) = open.get_mut(id) else {
                    continue;
                };
                let own = raised.iter().any(|(from, f)| *from == at && by_role(f));
                raised.retain(|(from, f)| !by_role(f) || (own && *from != at));
            }
            for finding in findings.iter().filter(|f| f.blocking && !self.passed) {
                let raised = open.entry(finding.id.clone()).or_default();
                raised.retain(|(from, _)| *from != at);
                raised.push((at, finding.clone()));
            }
        }
        assert!(
            open.values()
                .flatten()
                .all(|(from, f)| *from <= at && f.blocking),
            "only blockers raised so far are open"
        );
    }
}

/// The heads a run's reviews read, newest first: the one archond verified, then
/// each readable verdict's from the newest.
fn reviewed_heads(review: Option<RunReview>, records: &[&RoleReviewRecord]) -> Vec<String> {
    let verdicts = records
        .iter()
        .rev()
        .filter(|r| matches!(r.kind, RoleRecordKind::Verdict { .. }))
        .filter_map(|r| r.head.clone());
    let heads: Vec<String> = review.map(|r| r.head).into_iter().chain(verdicts).collect();
    assert!(
        heads.iter().all(|h| !h.is_empty()),
        "a reviewed head names a commit"
    );
    heads
}

/// The blocking findings `records` raised that none of them resolved, by ID.
fn open_in<'a>(
    records: impl Iterator<Item = &'a RoleReviewRecord>,
) -> BTreeMap<String, RoleFinding> {
    let mut raised = BTreeMap::new();
    let mut resolved = BTreeSet::new();
    for record in records {
        let RoleRecordKind::Verdict {
            findings,
            resolved_findings,
            ..
        } = &record.kind
        else {
            continue;
        };
        resolved.extend(resolved_findings.iter().cloned());
        for finding in findings.iter().filter(|f| f.blocking) {
            raised.insert(finding.id.clone(), finding.clone());
        }
    }
    raised.retain(|id, _| !resolved.contains(id));
    assert!(
        raised.values().all(|f| f.blocking),
        "only blockers stay open"
    );
    raised
}

/// Each value once, at its first place.
fn dedupe<T: Ord + Clone>(values: Vec<T>) -> Vec<T> {
    let mut seen = BTreeSet::new();
    values
        .into_iter()
        .filter(|v| seen.insert(v.clone()))
        .collect()
}

/// The carried scope of a review of `head`: the newest carried head that is
/// `head` or one of its ancestors, and the paths changed since. `None` when none is.
pub(super) fn scope_in(
    workspace: &Path,
    carried: &Carried,
    head: &str,
) -> Result<Option<CarriedScope>, ArchonError> {
    assert!(!head.is_empty(), "a review names its head");
    let Some(head) = worktree::commit_id(workspace, head)? else {
        return Ok(None);
    };
    for candidate in &carried.heads {
        let Some(base) = worktree::commit_id(workspace, candidate)? else {
            continue;
        };
        if !worktree::is_ancestor(workspace, &base, &head)? {
            continue;
        }
        let paths = git_paths(
            workspace,
            &[
                "diff",
                "-z",
                "--name-only",
                &format!("{base}..{head}"),
                "--",
            ],
        )?;
        assert!(
            base != head || paths.is_empty(),
            "a head changes nothing from itself"
        );
        let tracked = git_paths(workspace, &["ls-tree", "-r", "-z", "--name-only", &head])?;
        return Ok(Some(CarriedScope::new(
            &base,
            (&paths, &tracked),
            carried.carried_open(),
        )));
    }
    Ok(None)
}

/// The NUL-separated paths a git command lists, unquoted. A path that is not
/// UTF-8 is left out: no finding's location can name it.
fn git_paths(workspace: &Path, args: &[&str]) -> Result<Vec<String>, ArchonError> {
    assert!(args.contains(&"-z"), "paths are read NUL-separated");
    let ran = crate::worktree::daemon_git::DaemonGit::sealed_in(workspace)
        .args(args.iter().copied())
        .output()?;
    if !ran.status.success() {
        return Err(ran.failure());
    }
    let paths: Vec<String> = (ran.stdout.split(|b| *b == 0))
        .filter_map(|p| std::str::from_utf8(p).ok())
        .map(|p| p.trim_matches('\n'))
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    assert!(
        paths.iter().all(|p| !p.contains('\0')),
        "a path holds no NUL"
    );
    Ok(paths)
}

/// Make `verdict`'s blocking findings outside its run's carried scope follow-ups;
/// returns their IDs. A verdict with no blocker, or a run that carries nothing, is unchanged.
pub(super) async fn freeze(
    ctx: &DaemonContext,
    run: &PipelineRun,
    verdict: &mut RoleVerdict,
    head: &str,
) -> Result<Vec<String>, ArchonError> {
    assert!(!head.is_empty(), "a verdict names the head it read");
    if !verdict.findings.iter().any(|f| f.blocking) {
        return Ok(Vec::new());
    }
    let Some(carried) = carried(&*ctx.store.lock().await, run)? else {
        return Ok(Vec::new());
    };
    let (workspace, head_owned) = (run.workspace.clone(), head.to_owned());
    let scope = tokio::task::spawn_blocking(move || scope_in(&workspace, &carried, &head_owned))
        .await
        .map_err(|e| {
            ArchonError::io("read the carried review scope", std::io::Error::other(e))
        })??;
    let Some(scope) = scope else {
        return Ok(Vec::new());
    };
    let freed = verdict.freeze(&scope);
    assert!(
        freed
            .iter()
            .all(|id| verdict.findings.iter().any(|f| f.id == *id && !f.blocking)),
        "each freed finding is listed as a follow-up"
    );
    if !freed.is_empty() {
        tracing::info!(run = %run.id, baseline = %scope.baseline, ?freed, "findings outside the carried review scope are follow-ups");
    }
    Ok(freed)
}

/// Hold each blocker other items handed over open in `eval` until a review in
/// `ledger` of its role, at `head` or an ancestor, resolves its ID.
pub(super) fn hold_handed(
    handed: &BTreeMap<String, RoleFinding>,
    ledger: &ReviewBudgetLedger,
    head: &str,
    mut holds: impl FnMut(&str, &str) -> Result<bool, String>,
    eval: &mut RoleEvaluation,
) -> Result<(), String> {
    assert!(!head.is_empty(), "the gate reads a head");
    let mut resolved = BTreeSet::new();
    for record in &ledger.records {
        let (
            RoleRecordKind::Verdict {
                resolved_findings, ..
            },
            Some(read),
        ) = (&record.kind, record.head.as_deref())
        else {
            continue;
        };
        let wanted = resolved_findings.iter().filter(|id| {
            handed
                .get(*id)
                .is_some_and(|f| record.role.is_none_or(|role| role == f.role))
        });
        let wanted: Vec<&String> = wanted.collect();
        if !wanted.is_empty() && holds(read, head)? {
            resolved.extend(wanted);
        }
    }
    for (id, finding) in handed.iter().filter(|(id, _)| !resolved.contains(id)) {
        assert!(finding.blocking, "only blockers are handed over");
        eval.open_blockers
            .insert((finding.role, id.clone()), finding.clone());
        eval.roles_needing_recheck.insert(finding.role);
        eval.passed = false;
        eval.infra_only = false;
    }
    assert!(
        eval.open_blockers.is_empty() || !eval.passed,
        "an open blocker never passes"
    );
    Ok(())
}

/// The handed-over blockers `run` must settle; empty unless it continues other items.
pub(super) fn handed_to(
    store: &Store,
    run: &PipelineRun,
) -> Result<BTreeMap<String, RoleFinding>, ArchonError> {
    Ok(carried(store, run)?.map(|c| c.handed).unwrap_or_default())
}

/// The reviewer-facing rule for a run that carries a review scope, or `None`.
pub(in crate::executor) fn handoff_text(
    store: &Store,
    run: &PipelineRun,
) -> Result<Option<String>, ArchonError> {
    Ok(carried(store, run)?.map(|carried| rule_text(&carried)))
}

/// A handed blocker as a reviewer reads it: role, location, summary and evidence.
fn handed_line(finding: &RoleFinding) -> String {
    const MAX_EVIDENCE: usize = 600;
    let mut line = format!(
        "{} at {}: {}",
        finding.role,
        finding.location.as_deref().unwrap_or("no location"),
        finding.summary
    );
    if let Some(evidence) = finding.evidence.as_deref().filter(|e| !e.trim().is_empty()) {
        let cut: String = evidence.chars().take(MAX_EVIDENCE).collect();
        line.push_str(&format!(" Evidence: {cut}"));
    }
    assert!(
        line.contains(&finding.summary),
        "the line carries the summary"
    );
    line.replace('\n', " ")
}

fn rule_text(carried: &Carried) -> String {
    let baseline = carried.heads.first().expect("a carried scope has a head");
    let mut text = format!(
        "\n\n## Carried review scope\n\nAn earlier review of this change read `{baseline}`. \
Have each reviewer read the delta from the newest such head that is an ancestor of the reviewed head. \
A new finding in code outside that delta is `\"blocking\": false` (a follow-up) unless its `category` is \
`crash`, `panic`, `data-loss`, `corruption` or `security` or its summary names one. Have each finding set `category` and a `location` of `path:line` relative to the repository. Archon enforces this on the reviewer's record.\n"
    );
    let open: Vec<String> = carried.carried_open().into_iter().collect();
    if !open.is_empty() {
        text.push_str(&format!(
            "These blocking IDs are carried over and stay open until a reviewer lists each in `resolved_findings`, fixed or rejected with its reason: {}.\n",
            open.join(", ")
        ));
    }
    for finding in carried.handed.values() {
        text.push_str(&format!("- `{}`: {}\n", finding.id, handed_line(finding)));
    }
    assert!(
        text.contains(baseline.as_str()),
        "the rule names its baseline"
    );
    text
}

#[cfg(test)]
mod tests;
