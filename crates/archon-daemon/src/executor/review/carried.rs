//! The review scope a run carries from earlier reviews of its change: an earlier
//! run of the item on its branch, or the items an `onto` item continues
//! (ARCHITECTURE §8.2). Reviewers read the delta from the newest head an earlier
//! review read; a new finding outside it is a follow-up only when its category
//! is a low-stakes one, and the blockers handed over stay open by ID.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::pull_request::{OntoTarget, PullRequestRef};
use archon_core::run::PipelineRun;
use archon_pipeline::review::roles::{
    CarriedScope, FOLLOW_UP_CATEGORIES, ReviewBudgetLedger, RoleEvaluation, RoleFinding,
    RoleRecordKind, RoleReviewRecord, RoleVerdict, VerificationRole,
};
use archon_queue::{RunReview, Store};
use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine};
use sha2::{Digest, Sha256};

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
    /// Every blocker ID the item's own earlier reviews raised, resolved or not.
    pub(super) own_raised: BTreeSet<String>,
    pub(super) handed: BTreeMap<String, RoleFinding>,
    /// Handed blockers a later item resolved, with the heads it resolved them at:
    /// each stays settled only while one of those heads is in the reviewed head.
    pub(super) settled: BTreeMap<String, Settled>,
}

/// A handed blocker and the heads at which another item's review resolved it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Settled {
    pub(super) finding: RoleFinding,
    pub(super) at: BTreeSet<String>,
    /// Heads at which a source raised it again: a resolution holds only when newer.
    pub(super) reraised: BTreeSet<String>,
}

/// Each inherited blocker's re-raises by ID, at the head read; `None` for no head.
type Reraised = BTreeMap<String, BTreeSet<Option<String>>>;

/// The handed blockers still open and those a later item settled, by handed ID.
pub(super) type Handoff = (BTreeMap<String, RoleFinding>, BTreeMap<String, Settled>);
type HandoffMut<'a> = (
    &'a mut BTreeMap<String, RoleFinding>,
    &'a mut BTreeMap<String, Settled>,
);

impl Carried {
    /// Every carried blocker ID, settled and resolved ones too: none may become a follow-up.
    fn carried_open(&self) -> BTreeSet<String> {
        self.own_open
            .iter()
            .chain(&self.own_raised)
            .chain(self.handed.keys())
            .chain(self.settled.keys())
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
        let review = store.run_review(&earlier.id)?;
        let (heads, records) = run_heads(store, earlier, &ledger, review)?;
        found.heads.extend(heads);
        own_records.extend(records);
    }
    found.own_open = open_in(own_records.iter().copied()).into_keys().collect();
    // Record order and roles cannot show a resolution outlived a later re-raise.
    found.own_raised = raised_in(own_records.into_iter());
    assert!(
        found.own_open.is_subset(&found.own_raised),
        "an open blocker was raised"
    );
    // A fresh retry starts again from the base branch: it carries no other item's review.
    if let Some(onto) = item.onto.as_ref().filter(|_| item.fresh_retries == 0) {
        // Oldest first: an item target not yet delivered to the pull request is the newest.
        let mut sources = store.items_delivered_to(&onto.pr)?;
        if let OntoTarget::Item(target) = &onto.target {
            sources.push(target.clone());
        }
        sources.retain(|source| *source != item.id);
        let read = (dedupe(sources).iter())
            .map(|id| Source::read(store, id, &onto.pr))
            .collect::<Result<Vec<_>, _>>()?;
        (found.handed, found.settled) = handed_from(&read);
        for source in read.into_iter().rev() {
            found.heads.extend(source.heads);
        }
    }
    found.heads = dedupe(found.heads);
    found.heads.truncate(MAX_BASELINES);
    assert!(
        found.handed.iter().all(|(id, f)| f.blocking && *id == f.id),
        "each handed blocker is keyed by its displayed ID"
    );
    assert!(
        (found.settled.iter()).all(|(id, s)| *id == s.finding.id && !s.at.is_empty()),
        "each settled blocker is keyed by its ID and names a head"
    );
    Ok((!found.heads.is_empty()).then_some(found))
}

/// The heads run `run`'s reviews read, newest first, and its role records.
fn run_heads<'a>(
    store: &Store,
    run: &PipelineRun,
    ledger: &'a ReviewBudgetLedger,
    review: Option<RunReview>,
) -> Result<(Vec<String>, Vec<&'a RoleReviewRecord>), ArchonError> {
    let stages: BTreeSet<String> = (store.stage_runs(&run.id)?.into_iter())
        .map(|s| s.id.to_string())
        .collect();
    let records: Vec<_> = (ledger.records.iter())
        .filter(|r| stages.contains(&r.stage_run))
        .collect();
    let heads = reviewed_heads(review, &records);
    assert!(
        records.len() <= ledger.records.len(),
        "a run's records are its item's"
    );
    Ok((heads, records))
}

/// What one item's reviews left a change that continues it.
struct Source {
    item: QueueItemId,
    /// The heads they read, run by run from the newest.
    heads: Vec<String>,
    ledger: ReviewBudgetLedger,
    /// Whether a verified pass clears this source's own blockers for the handoff.
    passed: bool,
}

type LegacyHandoffs<'a> = BTreeMap<&'a str, Option<(&'a QueueItemId, VerificationRole)>>;

impl Source {
    fn read(store: &Store, id: &QueueItemId, pr: &PullRequestRef) -> Result<Self, ArchonError> {
        let ledger: ReviewBudgetLedger = budget::load(store, id)?;
        let runs = store.runs_for_item(id)?;
        let mut heads = Vec::new();
        let (mut passed, mut newest) = (None, None);
        let mut newer_delivery_missing = false;
        for run in runs.iter().rev() {
            let review = store.run_review(&run.id)?;
            newest.get_or_insert(review.is_some());
            match store.run_pull_request(&run.id)? {
                Some(delivery) if delivery.pr == *pr => {
                    passed.get_or_insert(review.is_some() && !newer_delivery_missing);
                }
                // A retry can push before recording its delivery.
                None => newer_delivery_missing = true,
                Some(_) => {}
            }
            let (read, _) = run_heads(store, run, &ledger, review)?;
            heads.extend(read);
        }
        // Require the newest run's pass even if it delivered elsewhere. With no
        // matching delivery, its pass is enough for an explicit item target.
        let passed = newest == Some(true) && passed.or(newest) == Some(true);
        // Records without a surviving stage still supply fallback baselines.
        let all: Vec<&RoleReviewRecord> = ledger.records.iter().collect();
        heads.extend(reviewed_heads(None, &all));
        assert!(
            !passed || !heads.is_empty(),
            "a verified pass names its head"
        );
        assert!(heads.iter().all(|h| !h.is_empty()), "a head names a commit");
        Ok(Self {
            item: id.clone(),
            heads,
            ledger,
            passed,
        })
    }

    /// Replay this item's verdicts over the inherited blockers and its own findings.
    /// An inherited blocker it resolved moves to `settled_out` with the heads it was
    /// resolved at, so the gate can check that fix is still in the reviewed head; one
    /// it raises again reopens. A draft hands over every blocker it raised: its own
    /// resolution of one may sit on a line its delivered head does not keep.
    fn settle(
        &self,
        (open, settled_out): HandoffMut<'_>,
        legacy: &LegacyHandoffs<'_>,
        reraised: &mut Reraised,
    ) {
        let own_ids: BTreeSet<_> = self.findings().map(|f| (f.role, f.id.as_str())).collect();
        let mut raised = BTreeMap::new();
        let mut settled: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for record in &self.ledger.records {
            let RoleRecordKind::Verdict {
                findings,
                resolved_findings,
                unresolved_findings,
                ..
            } = &record.kind
            else {
                continue;
            };
            let role = record.role.expect("a validated verdict has a role");
            let head = record.head.as_ref();
            for id in resolved_findings {
                let local = (role, id.as_str());
                let bare_barred = !self.passed || own_ids.contains(&local);
                let key = self.inherited_key((open, settled_out), legacy, local, bare_barred);
                // A resolution with no head read can never be shown to hold.
                if let (Some(key), Some(head)) = (key, record.head.as_ref()) {
                    settled.entry(key).or_default().insert(head.clone());
                }
            }
            // A blocker left unresolved by ID is raised again as much as a repeated finding.
            for id in unresolved_findings {
                let handoff = (&mut *open, &mut *settled_out);
                raise_again(handoff, (&mut settled, reraised), (role, id, head));
            }
            for finding in findings.iter().filter(|f| f.blocking) {
                let handoff = (&mut *open, &mut *settled_out);
                let again = (role, finding.id.as_str(), head);
                if !raise_again(handoff, (&mut settled, reraised), again) && !self.passed {
                    raised.insert((role, finding.id.as_str()), finding);
                }
            }
        }
        move_settled(open, settled_out, settled);
        assert!(
            !self.passed || raised.is_empty(),
            "a verified pass raises no blockers"
        );
        for finding in raised.into_values() {
            let id = handed_id(&self.item, finding.role, &finding.id);
            let prior = open.insert(id, finding.clone());
            assert!(prior.is_none(), "each source raises its own handed IDs");
        }
    }

    /// The handed key an inherited blocker of `role` resolved as `id` has, open or
    /// settled. A bare legacy ID binds only when `bare_barred` is false: a verified
    /// legacy pass that never raised it itself.
    fn inherited_key(
        &self,
        (open, settled_out): (&BTreeMap<String, RoleFinding>, &BTreeMap<String, Settled>),
        legacy: &LegacyHandoffs<'_>,
        (role, id): (VerificationRole, &str),
        bare_barred: bool,
    ) -> Option<String> {
        let found = inherited(open, settled_out, id)
            .map(|f| (id.to_owned(), f))
            .or_else(|| {
                if bare_barred {
                    return None;
                }
                let (source, role) = *legacy.get(id)?.as_ref()?;
                let key = handed_id(source, role, id);
                inherited(open, settled_out, &key).map(|f| (key, f))
            });
        let (key, finding) = found.filter(|(_, f)| f.role == role)?;
        assert!(finding.blocking, "the handoff holds blockers");
        assert!(!key.is_empty(), "a handed blocker has a key");
        Some(key)
    }

    fn findings(&self) -> impl Iterator<Item = &RoleFinding> {
        self.ledger
            .records
            .iter()
            .flat_map(|record| match &record.kind {
                RoleRecordKind::Verdict { findings, .. } => findings.as_slice(),
                RoleRecordKind::Infra { .. } | RoleRecordKind::PolicyRefused { .. } => &[],
            })
    }
}

/// Raise the inherited blocker `id` of `role` again at `head`: it reopens, leaves the
/// source's own settlements and keeps that head. False when no such blocker is inherited.
fn raise_again(
    (open, settled_out): HandoffMut<'_>,
    (settled, reraised): (&mut BTreeMap<String, BTreeSet<String>>, &mut Reraised),
    (role, id, head): (VerificationRole, &str, Option<&String>),
) -> bool {
    if !inherited(open, settled_out, id).is_some_and(|f| f.role == role) {
        return false;
    }
    reraised
        .entry(id.to_owned())
        .or_default()
        .insert(head.cloned());
    settled.remove(id);
    if let Some(reopened) = settled_out.remove(id) {
        open.insert(id.to_owned(), reopened.finding);
    }
    assert!(open.contains_key(id), "a blocker raised again is open");
    assert!(!settled.contains_key(id), "and no longer settled here");
    true
}

/// The inherited blocker `id` names, open or settled by an earlier source.
fn inherited<'a>(
    open: &'a BTreeMap<String, RoleFinding>,
    settled_out: &'a BTreeMap<String, Settled>,
    id: &str,
) -> Option<&'a RoleFinding> {
    let found = open
        .get(id)
        .or_else(|| settled_out.get(id).map(|s| &s.finding));
    assert!(
        !(open.contains_key(id) && settled_out.contains_key(id)),
        "a blocker is either open or settled"
    );
    found
}

/// Settle each blocker in `settled` at the heads it was resolved at: an open one
/// moves to `settled_out`, a settled one gains the heads.
fn move_settled(
    open: &mut BTreeMap<String, RoleFinding>,
    settled_out: &mut BTreeMap<String, Settled>,
    settled: BTreeMap<String, BTreeSet<String>>,
) {
    for (id, at) in settled {
        assert!(
            !at.is_empty(),
            "a settlement names the heads it was read at"
        );
        if let Some(known) = settled_out.get_mut(&id) {
            known.at.extend(at);
            continue;
        }
        let finding = open.remove(&id);
        let finding = finding.expect("a settlement names an inherited blocker");
        let reraised = BTreeSet::new();
        settled_out.insert(
            id,
            Settled {
                finding,
                at,
                reraised,
            },
        );
    }
}

/// The blockers `sources` hand over still open, and those a later source resolved.
fn handed_from(sources: &[Source]) -> Handoff {
    let legacy = legacy_handoffs(sources);
    let (mut open, mut settled) = (BTreeMap::new(), BTreeMap::new());
    let mut reraised = Reraised::new();
    for source in sources {
        source.settle((&mut open, &mut settled), &legacy, &mut reraised);
    }
    attach_reraises(&mut open, &mut settled, reraised);
    let findings = (open.iter_mut()).chain(settled.iter_mut().map(|(id, s)| (id, &mut s.finding)));
    for (id, finding) in findings {
        assert_ne!(id, &finding.id, "a handed blocker has a source-scoped ID");
        finding.id.clone_from(id);
    }
    (open, settled)
}

/// Give each settled blocker the heads it was raised again at, whatever order the
/// records landed in. One raised again with no head read cannot be ordered: it reopens.
fn attach_reraises(
    open: &mut BTreeMap<String, RoleFinding>,
    settled: &mut BTreeMap<String, Settled>,
    reraised: Reraised,
) {
    for (id, heads) in reraised {
        let Some(mut settlement) = settled.remove(&id) else {
            continue;
        };
        assert!(
            !open.contains_key(&id),
            "a blocker is either open or settled"
        );
        if heads.contains(&None) {
            open.insert(id, settlement.finding);
            continue;
        }
        settlement.reraised = heads.into_iter().flatten().collect();
        assert!(!settlement.reraised.is_empty(), "a re-raise names a head");
        settled.insert(id, settlement);
    }
}

/// Judge a bare ID across all source histories so later passes and deliveries
/// cannot change which blocker a historical resolution names.
fn legacy_handoffs(sources: &[Source]) -> LegacyHandoffs<'_> {
    let mut legacy = BTreeMap::new();
    for source in sources {
        for finding in source.findings().filter(|f| f.blocking) {
            let origin = (&source.item, finding.role);
            let unique = legacy.entry(finding.id.as_str()).or_insert(Some(origin));
            if unique.is_some_and(|known| known != origin) {
                *unique = None;
            }
        }
    }
    legacy
}

fn handed_id(source: &QueueItemId, role: VerificationRole, finding_id: &str) -> String {
    assert!(!finding_id.is_empty(), "the source finding has an ID");
    // Keep the full source ID and fit any original ID within the verdict's 80-character limit.
    let key = format!("{role}:{finding_id}");
    let digest = BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(key.as_bytes()));
    let id = format!("{source}:{digest}");
    assert!(id.len() <= 80, "a reviewer can report the handed ID");
    id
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

/// Every blocking finding ID `records` raised.
fn raised_in<'a>(records: impl Iterator<Item = &'a RoleReviewRecord>) -> BTreeSet<String> {
    let mut raised = BTreeSet::new();
    for record in records {
        if let RoleRecordKind::Verdict { findings, .. } = &record.kind {
            let blocking = findings.iter().filter(|f| f.blocking);
            raised.extend(blocking.map(|f| f.id.clone()));
        }
    }
    assert!(
        raised.iter().all(|id| !id.is_empty()),
        "a raised blocker has an ID"
    );
    raised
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
/// `head` or one of its ancestors, and the paths changed since. Returns `None`
/// when there is no baseline or a changed or tracked path is unrepresentable.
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
        let Some(paths) = git_paths(
            workspace,
            &[
                "diff",
                "-z",
                "--name-only",
                "--no-renames",
                &format!("{base}..{head}"),
                "--",
            ],
        )?
        else {
            return Ok(None);
        };
        assert!(
            base != head || paths.is_empty(),
            "a head changes nothing from itself"
        );
        let Some(tracked) = git_paths(workspace, &["ls-tree", "-r", "-z", "--name-only", &head])?
        else {
            return Ok(None);
        };
        return Ok(Some(CarriedScope::new(
            &base,
            (&paths, &tracked),
            carried.carried_open(),
        )));
    }
    Ok(None)
}

/// The NUL-terminated paths Git lists, with whitespace intact. Any non-UTF-8
/// path makes the entire list unrepresentable in review locations.
fn git_paths(workspace: &Path, args: &[&str]) -> Result<Option<Vec<String>>, ArchonError> {
    assert!(args.contains(&"-z"), "paths are read NUL-separated");
    let ran = crate::worktree::daemon_git::DaemonGit::sealed_in(workspace)
        .args(args.iter().copied())
        .output()?;
    if !ran.status.success() {
        return Err(ran.failure());
    }
    let Ok(names) = std::str::from_utf8(&ran.stdout) else {
        return Ok(None);
    };
    assert!(
        names.is_empty() || names.ends_with('\0'),
        "Git terminates each path"
    );
    let paths: Vec<String> = names.split_terminator('\0').map(str::to_owned).collect();
    assert!(
        paths.iter().all(|path| !path.is_empty()),
        "each Git path has a name"
    );
    Ok(Some(paths))
}

/// Make `verdict`'s blocking findings outside its run's carried scope follow-ups;
/// returns their IDs. A verdict with no blocker, or a run that carries nothing, is unchanged.
/// Only the parsed `structured` result is frozen: the gate reads no record from a summary.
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
    let freed = freeze_findings(verdict, &scope);
    if !freed.is_empty() {
        tracing::info!(run = %run.id, baseline = %scope.baseline, ?freed, "findings outside the carried review scope are follow-ups");
    }
    Ok(freed)
}

fn freeze_findings(verdict: &mut RoleVerdict, scope: &CarriedScope) -> Vec<String> {
    // A whitespace-only path can collapse to an empty path, leaving a location
    // like `:7` that appears to name a different file.
    if scope
        .tracked_paths
        .iter()
        .any(|path| path.trim().is_empty())
    {
        return Vec::new();
    }
    let outcome = verdict.outcome;
    let freed = verdict.freeze(scope);
    assert!(
        freed
            .iter()
            .all(|id| verdict.findings.iter().any(|f| f.id == *id && !f.blocking)),
        "each freed finding is listed as a follow-up"
    );
    assert!(
        !freed.is_empty() || verdict.outcome == outcome,
        "the outcome only changes when a finding is freed"
    );
    freed
}

/// Hold each blocker other items handed over open in `eval` until a review in
/// `ledger` of its role, at `head` or an ancestor, resolves its ID. A blocker a later
/// item settled is resolved only while a head it was settled at is `head` or an
/// ancestor and is newer than every head in `head` it was raised again at.
pub(super) fn hold_handed(
    (open, settled): (&BTreeMap<String, RoleFinding>, &BTreeMap<String, Settled>),
    ledger: &ReviewBudgetLedger,
    head: &str,
    mut holds: impl FnMut(&str, &str) -> Result<bool, String>,
    eval: &mut RoleEvaluation,
) -> Result<(), String> {
    assert!(!head.is_empty(), "the gate reads a head");
    let mut handed = open.clone();
    let mut resolved = BTreeSet::new();
    for (id, settlement) in settled {
        let prior = handed.insert(id.clone(), settlement.finding.clone());
        assert!(prior.is_none(), "a blocker is either open or settled");
        if settlement_holds(settlement, head, &mut holds)? {
            resolved.insert(id);
        }
    }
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

/// Whether a resolution of `settlement` in `head` descends from every re-raise in
/// `head`. A re-raise at the resolving head itself cannot be ordered, so it holds open.
fn settlement_holds(
    settlement: &Settled,
    head: &str,
    holds: &mut impl FnMut(&str, &str) -> Result<bool, String>,
) -> Result<bool, String> {
    assert!(!settlement.at.is_empty(), "a settlement names a head");
    let mut raised_here = Vec::new();
    for raised in &settlement.reraised {
        if holds(raised, head)? {
            raised_here.push(raised.as_str());
        }
    }
    'resolutions: for at in &settlement.at {
        if !holds(at, head)? {
            continue;
        }
        for raised in &raised_here {
            if super::rounds::same_commit(raised, at) || !holds(raised, at)? {
                continue 'resolutions;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

/// The handed-over blockers `run` must settle, open and settled by a later item;
/// empty unless it continues other items.
pub(super) fn handed_to(store: &Store, run: &PipelineRun) -> Result<Handoff, ArchonError> {
    let carried = carried(store, run)?.unwrap_or_default();
    Ok((carried.handed, carried.settled))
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
    let categories = (FOLLOW_UP_CATEGORIES.iter())
        .map(|c| format!("`{c}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut text = format!(
        "\n\n## Carried review scope\n\nAn earlier review of this change read `{baseline}`. \
Have each reviewer read the delta from the newest such head that is an ancestor of the reviewed head. \
If any changed or tracked path cannot be decoded as UTF-8, have each reviewer read the whole change. \
With a carried scope, a new finding in code outside the delta is `\"blocking\": false` (a follow-up) only when its `category` is \
one of {categories} and its summary names no crash, panic, data loss, corruption or security defect; \
any other or missing `category` (such as `correctness`, `security`, `data-loss` or `concurrency`) keeps it blocking. \
Have each finding set `category` and a `location` of `path:line` relative to the repository. Archon enforces this on the reviewer's record.\n"
    );
    let open: Vec<&String> = (carried.own_open.iter())
        .chain(carried.handed.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !open.is_empty() {
        text.push_str(&format!(
            "These blocking IDs are carried over and stay open until a reviewer lists each in `resolved_findings`, fixed or rejected with its reason: {}.\n",
            open.iter().map(|id| id.as_str()).collect::<Vec<_>>().join(", ")
        ));
    }
    for finding in carried.handed.values() {
        text.push_str(&format!("- `{}`: {}\n", finding.id, handed_line(finding)));
    }
    if !carried.settled.is_empty() {
        text.push_str(
            "These blocking IDs an earlier item resolved stay resolved only while the commit that resolved each is in the reviewed head; \
if it is not, the ID stays open until a reviewer lists it in `resolved_findings`:\n",
        );
    }
    for settled in carried.settled.values() {
        let finding = &settled.finding;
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
