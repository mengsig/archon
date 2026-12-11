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
        let stages: BTreeSet<String> = (store.stage_runs(&earlier.id)?.into_iter())
            .map(|s| s.id.to_string())
            .collect();
        let records: Vec<_> = (ledger.records.iter())
            .filter(|r| stages.contains(&r.stage_run))
            .collect();
        found
            .heads
            .extend(reviewed_heads(store.run_review(&earlier.id)?, &records));
        own_records.extend(records);
    }
    found.own_open = open_in(own_records.into_iter()).into_keys().collect();
    // A fresh retry starts again from the base branch: it carries no other item's review.
    if let Some(onto) = item.onto.as_ref().filter(|_| item.fresh_retries == 0) {
        let mut sources = store.items_delivered_to(&onto.pr)?;
        if let OntoTarget::Item(target) = &onto.target {
            sources.push(target.clone());
        }
        sources.retain(|source| *source != item.id);
        for source in dedupe(sources).into_iter().rev() {
            handed_from(store, &source, &mut found)?;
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

/// Add what item `source`'s reviews left: the heads they read and its open blockers.
fn handed_from(
    store: &Store,
    source: &QueueItemId,
    found: &mut Carried,
) -> Result<(), ArchonError> {
    let ledger: ReviewBudgetLedger = budget::load(store, source)?;
    let records: Vec<&RoleReviewRecord> = ledger.records.iter().collect();
    let heads_before = found.heads.len();
    let runs = store.runs_for_item(source)?;
    let mut verified = Vec::new();
    for run in runs.iter().rev() {
        verified.push(store.run_review(&run.id)?.map(|r| r.head));
    }
    // A verified pass of its newest run leaves nothing open, however its IDs were settled.
    let passed = verified.first().is_some_and(Option::is_some);
    found.heads.extend(verified.into_iter().flatten());
    found.heads.extend(reviewed_heads(None, &records));
    if !passed {
        for (id, finding) in open_in(records.into_iter()) {
            found.handed.entry(id).or_insert(finding);
        }
    }
    assert!(found.heads.len() >= heads_before, "heads are only added");
    assert!(
        !passed || found.heads.len() > heads_before,
        "a verified pass names its head"
    );
    Ok(())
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
        let paths = budget::diff_names(workspace, &base, &head)?;
        assert!(
            base != head || paths.is_empty(),
            "a head changes nothing from itself"
        );
        return Ok(Some(CarriedScope::new(
            &base,
            &paths,
            carried.carried_open(),
        )));
    }
    Ok(None)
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
/// `ledger` resolves its ID: fixed, or rejected with a reason.
pub(super) fn hold_handed(
    handed: &BTreeMap<String, RoleFinding>,
    ledger: &ReviewBudgetLedger,
    eval: &mut RoleEvaluation,
) {
    let resolved: BTreeSet<&String> = ledger
        .records
        .iter()
        .filter_map(|r| match &r.kind {
            RoleRecordKind::Verdict {
                resolved_findings, ..
            } => Some(resolved_findings),
            RoleRecordKind::Infra { .. } => None,
        })
        .flatten()
        .collect();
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

fn rule_text(carried: &Carried) -> String {
    let baseline = carried.heads.first().expect("a carried scope has a head");
    let mut text = format!(
        "\n\n## Carried review scope\n\nAn earlier review of this change read `{baseline}`. \
Have each reviewer read the delta from the newest such head that is an ancestor of the reviewed head. \
A new finding in code outside that delta is `\"blocking\": false` (a follow-up) unless its `category` is \
`crash`, `panic`, `data-loss`, `corruption` or `security`. Archon enforces this on the reviewer's record.\n"
    );
    let open: Vec<String> = carried.carried_open().into_iter().collect();
    if !open.is_empty() {
        text.push_str(&format!(
            "These blocking IDs are carried over and stay open until a reviewer lists each in `resolved_findings`, fixed or rejected with its reason: {}.\n",
            open.join(", ")
        ));
    }
    assert!(
        text.contains(baseline.as_str()),
        "the rule names its baseline"
    );
    text
}

#[cfg(test)]
mod tests;
