use super::*;
use archon_core::autonomy::ReviewLevel;
use std::collections::{BTreeMap, BTreeSet};

/// Per-role status folded across the retained branch history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleStatus {
    Accepted {
        head: String,
        scope_paths: Vec<String>,
    },
    Blocked {
        head: String,
    },
    /// Previously accepted at `accepted_head`, invalidated because the fix touched its scope.
    Invalidated {
        accepted_head: String,
    },
}

impl RoleStatus {
    fn reviewed(accepted: bool, head: &str, scope_paths: &[String]) -> Self {
        if accepted {
            Self::Accepted {
                head: head.to_owned(),
                scope_paths: scope_paths.to_vec(),
            }
        } else {
            Self::Blocked {
                head: head.to_owned(),
            }
        }
    }
}

/// Summary of role-based verification state at a branch `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleEvaluation {
    pub reviewed_heads: usize,
    pub exhausted: bool,
    pub role_states: BTreeMap<VerificationRole, RoleStatus>,
    /// Roles that must run/re-check before `head` can pass (blocking + scope-invalidated).
    pub roles_needing_recheck: BTreeSet<VerificationRole>,
    pub open_blockers: BTreeMap<(VerificationRole, String), RoleFinding>,
    pub recommendations: Vec<RoleFinding>,
    pub selection_error: Option<String>,
    pub has_infra: bool,
    /// True when review history holds only infra outcomes (at least one infra, zero open blockers).
    pub infra_only: bool,
    /// Agents whose delta review on `head`'s history had no readable review of its role to follow.
    pub unanchored: Vec<String>,
    pub passed: bool,
}

/// Evaluate role-based review state at `head` using durable ledger records, git ancestry,
/// and changed paths between an accepted commit and `head`.
pub fn evaluate_role_rounds<A, D>(
    ledger: &ReviewBudgetLedger,
    head: &str,
    selection_check: SelectionCheck,
    forks: &[String],
    mut is_ancestor: A,
    changed_paths_between: D,
) -> Result<RoleEvaluation, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
    D: FnMut(&str, &str) -> Result<Vec<String>, String>,
{
    assert!(!head.is_empty(), "evaluation requires a head commit");
    let mut folded = fold_records(&ledger.records, head, forks, &mut is_ancestor)?;
    let mut roles_needing_recheck =
        invalidate_accepted_scopes(&mut folded.role_states, head, changed_paths_between)?;
    roles_needing_recheck.extend(folded.open_blockers.values().map(|f| f.role));
    let assignments: Vec<RoleAssignment> = folded
        .role_states
        .keys()
        .map(|role| RoleAssignment {
            role: *role,
            vendor: folded.role_vendors.get(role).cloned().unwrap_or_default(),
        })
        .collect();
    let selection_error = validate_selection(&assignments, selection_check)
        .err()
        .or_else(|| {
            let shared = folded
                .rounds
                .values()
                .any(|roles| assignments.iter().all(|a| roles.contains(&a.role)));
            (!shared && !assignments.is_empty())
                .then(|| "initial verification roles must review the same committed head".into())
        });
    let exhausted = ledger.is_exhausted() || ledger.spawns_exhausted();
    let infra_only = ledger.has_only_infra();
    let passed = !ledger.draft_delivered
        && ledger.reviewed_heads.len() <= DEFAULT_MAX_REVIEWED_HEADS
        && selection_error.is_none()
        && folded.open_blockers.is_empty()
        && roles_needing_recheck.is_empty()
        && (selection_check.level == ReviewLevel::None || !folded.role_states.is_empty());

    assert!(
        !(passed && !folded.open_blockers.is_empty()),
        "an open blocker never passes"
    );
    assert!(
        !(infra_only && !folded.open_blockers.is_empty()),
        "known open blockers take precedence over infra-only"
    );
    Ok(RoleEvaluation {
        reviewed_heads: ledger.reviewed_heads.len(),
        exhausted,
        role_states: folded.role_states,
        roles_needing_recheck,
        open_blockers: folded.open_blockers,
        recommendations: folded.recommendations,
        selection_error,
        has_infra: folded.has_infra,
        infra_only,
        unanchored: folded.unanchored,
        passed,
    })
}

#[derive(Default)]
struct FoldedRecords {
    role_states: BTreeMap<VerificationRole, RoleStatus>,
    role_vendors: BTreeMap<VerificationRole, String>,
    rounds: BTreeMap<String, BTreeSet<VerificationRole>>,
    open_blockers: BTreeMap<(VerificationRole, String), RoleFinding>,
    /// Every blocker ever raised, so a later review can reopen a resolved one.
    raised: BTreeMap<(VerificationRole, String), RoleFinding>,
    origins: BTreeMap<(VerificationRole, String), Vec<String>>,
    recommendations: Vec<RoleFinding>,
    has_infra: bool,
    unanchored: Vec<String>,
}

/// How a readable review folded into its role's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Folded {
    /// It set the role's state.
    Read,
    /// A late review of an older head: it resolves nothing and keeps the newer state.
    Stale,
    /// Outside `head`'s history, or a delta no readable review of its role anchors yet.
    Unanchored,
}

fn fold_records<A>(
    records: &[RoleReviewRecord],
    head: &str,
    forks: &[String],
    is_ancestor: &mut A,
) -> Result<FoldedRecords, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let mut out = FoldedRecords::default();
    // Deltas recorded before the review they follow, as when that review was repaired later.
    let mut waiting: Vec<&RoleReviewRecord> = Vec::new();
    for record in records {
        let RoleRecordKind::Verdict { findings, .. } = &record.kind else {
            out.has_infra = true;
            continue;
        };
        let (Some(commit), Some(role)) = (record.head.as_deref(), record.role) else {
            return Err("verdict missing its role or reviewed head".into());
        };
        fold_role_findings(findings, commit, &mut out);
        match fold_review(record, head, forks, &mut out, is_ancestor)? {
            Folded::Read => fold_waiting(&mut waiting, role, head, forks, &mut out, is_ancestor)?,
            Folded::Unanchored if is_ancestor(commit, head)? => waiting.push(record),
            Folded::Unanchored | Folded::Stale => {}
        }
    }
    for record in waiting {
        let prior = record.role.and_then(|role| out.role_states.get(&role));
        let commit = record.head.as_deref().expect("a waiting delta has a head");
        // A delta a newer review of its role already read past needs no repair.
        if reads_past(prior, commit, is_ancestor)? {
            out.unanchored.push(record.agent.clone());
        }
    }
    Ok(out)
}

/// Folds `record`, a readable review whose findings are already folded, into its role's state.
fn fold_review<A>(
    record: &RoleReviewRecord,
    head: &str,
    forks: &[String],
    out: &mut FoldedRecords,
    is_ancestor: &mut A,
) -> Result<Folded, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let RoleRecordKind::Verdict {
        outcome,
        scope_paths,
        ..
    } = &record.kind
    else {
        unreachable!("only a verdict folds into a role's state");
    };
    let commit = record.head.as_deref().expect("a folded verdict has a head");
    let role = record.role.expect("a folded verdict has a role");
    let prior = out.role_states.get(&role);
    let Some(whole) = read_scope(record, head, forks, prior, is_ancestor)? else {
        return Ok(Folded::Unanchored);
    };
    let stale = !reads_past(prior, commit, is_ancestor)?;
    if whole {
        out.rounds
            .entry(commit.to_owned())
            .or_default()
            .insert(role);
    }
    if stale {
        return Ok(Folded::Stale);
    }
    out.role_vendors.insert(role, record.vendor.clone());
    let whole_at_head = whole && same_commit_id(commit, head);
    resolve_findings(
        record,
        whole_at_head,
        &mut out.open_blockers,
        &out.origins,
        is_ancestor,
    )?;
    reopen_unresolved(record, out);
    let accepted = outcome.is_accepted() && !out.open_blockers.values().any(|f| f.role == role);
    out.role_states
        .insert(role, RoleStatus::reviewed(accepted, commit, scope_paths));
    Ok(Folded::Read)
}

/// Folds each waiting delta of `role` that the role's new state anchors, the
/// earliest head by history first, so no delta reads past one that resolves a blocker.
fn fold_waiting<A>(
    waiting: &mut Vec<&RoleReviewRecord>,
    role: VerificationRole,
    head: &str,
    forks: &[String],
    out: &mut FoldedRecords,
    is_ancestor: &mut A,
) -> Result<(), String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    assert!(
        out.role_states.contains_key(&role),
        "a review was just read for the role"
    );
    while let Some(index) = earliest_anchored(waiting, role, head, forks, out, is_ancestor)? {
        let record = waiting.remove(index);
        let folded = fold_review(record, head, forks, out, is_ancestor)?;
        assert_ne!(folded, Folded::Unanchored, "an anchored delta folds");
    }
    assert!(
        waiting
            .iter()
            .all(|r| matches!(r.kind, RoleRecordKind::Verdict { .. })),
        "only readable reviews wait for an anchor"
    );
    Ok(())
}

/// The index of the waiting delta of `role` that the role's state anchors with
/// the earliest head by history, the first recorded among equal heads.
fn earliest_anchored<A>(
    waiting: &[&RoleReviewRecord],
    role: VerificationRole,
    head: &str,
    forks: &[String],
    out: &FoldedRecords,
    is_ancestor: &mut A,
) -> Result<Option<usize>, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let prior = out.role_states.get(&role);
    assert!(prior.is_some(), "a waiting delta needs its role's state");
    let mut earliest: Option<(usize, &str)> = None;
    for (index, record) in waiting.iter().enumerate() {
        if record.role != Some(role) {
            continue;
        }
        let Some(whole) = read_scope(record, head, forks, prior, is_ancestor)? else {
            continue;
        };
        assert!(!whole, "a whole-change read never waits for an anchor");
        let commit = record.head.as_deref().expect("a waiting delta has a head");
        let earlier = match earliest {
            None => true,
            Some((_, best)) => !same_commit_id(commit, best) && is_ancestor(commit, best)?,
        };
        if earlier {
            earliest = Some((index, commit));
        }
    }
    Ok(earliest.map(|(index, _)| index))
}

/// Whether `record` read the whole change; `None` when it lies outside
/// `head`'s history or is a delta that follows no earlier review of its role.
fn read_scope<A>(
    record: &RoleReviewRecord,
    head: &str,
    forks: &[String],
    prior: Option<&RoleStatus>,
    is_ancestor: &mut A,
) -> Result<Option<bool>, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let commit = record.head.as_deref().expect("verdict has a head");
    assert!(!head.is_empty(), "the history has a head");
    if !is_ancestor(commit, head)? {
        return Ok(None);
    }
    if whole_change(record.base.as_deref(), forks, is_ancestor)? {
        return Ok(Some(true));
    }
    Ok(anchored_delta(record, prior, is_ancestor)?.then_some(false))
}

/// Whether a review of `commit` reads past the role's prior review, so no
/// review of a newer head came first: a late verdict on an older head does not.
fn reads_past<A>(
    prior: Option<&RoleStatus>,
    commit: &str,
    is_ancestor: &mut A,
) -> Result<bool, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    assert!(!commit.is_empty(), "a verdict names its head");
    match prior {
        None => Ok(true),
        Some(RoleStatus::Accepted { head, .. } | RoleStatus::Blocked { head }) => {
            is_ancestor(head, commit)
        }
        Some(RoleStatus::Invalidated { .. }) => {
            unreachable!("scopes are invalidated after the fold")
        }
    }
}

fn whole_change<A>(
    base: Option<&str>,
    forks: &[String],
    is_ancestor: &mut A,
) -> Result<bool, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let Some(base) = base else {
        return Ok(true);
    };
    for fork in forks {
        if is_ancestor(base, fork)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn anchored_delta<A>(
    record: &RoleReviewRecord,
    prior: Option<&RoleStatus>,
    is_ancestor: &mut A,
) -> Result<bool, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let Some(RoleStatus::Accepted { head: prior, .. } | RoleStatus::Blocked { head: prior }) =
        prior
    else {
        return Ok(false);
    };
    let base = record.base.as_deref().expect("a delta has a base");
    let head = record.head.as_deref().expect("verdict has a head");
    Ok(is_ancestor(base, prior)? && is_ancestor(prior, head)?)
}

fn invalidate_accepted_scopes<D>(
    role_states: &mut BTreeMap<VerificationRole, RoleStatus>,
    head: &str,
    mut changed_paths_between: D,
) -> Result<BTreeSet<VerificationRole>, String>
where
    D: FnMut(&str, &str) -> Result<Vec<String>, String>,
{
    let mut recheck = BTreeSet::new();
    let snapshot: Vec<_> = role_states.iter().map(|(r, s)| (*r, s.clone())).collect();
    for (role, status) in snapshot {
        match status {
            RoleStatus::Blocked { .. } | RoleStatus::Invalidated { .. } => {
                recheck.insert(role);
            }
            RoleStatus::Accepted {
                head: accepted_head,
                scope_paths,
            } if !same_commit_id(&accepted_head, head) => {
                let fix_paths = changed_paths_between(&accepted_head, head)?;
                if fix_touches_role_scope(role, &scope_paths, &fix_paths) {
                    role_states.insert(role, RoleStatus::Invalidated { accepted_head });
                    recheck.insert(role);
                }
            }
            RoleStatus::Accepted { .. } => {}
        }
    }
    Ok(recheck)
}

fn fold_role_findings(findings: &[RoleFinding], commit: &str, out: &mut FoldedRecords) {
    for finding in findings {
        if finding.blocking {
            let key = (finding.role, finding.id.clone());
            out.open_blockers.insert(key.clone(), finding.clone());
            out.raised.insert(key.clone(), finding.clone());
            out.origins.entry(key).or_default().push(commit.to_owned());
        } else if !out
            .recommendations
            .iter()
            .any(|existing| existing.id == finding.id && existing.summary == finding.summary)
        {
            out.recommendations.push(finding.clone());
        }
    }
}

/// Holds open each known blocker of its role that `record`, a review just read,
/// lists as unresolved, reopening it if resolved, as reported again at its head.
fn reopen_unresolved(record: &RoleReviewRecord, out: &mut FoldedRecords) {
    let RoleRecordKind::Verdict {
        unresolved_findings,
        ..
    } = &record.kind
    else {
        unreachable!("only a verdict leaves findings unresolved");
    };
    let role = record.role.expect("a folded verdict has a role");
    let commit = record.head.as_deref().expect("a folded verdict has a head");
    for id in unresolved_findings {
        let key = (role, id.clone());
        let Some(finding) = out.raised.get(&key) else {
            continue;
        };
        out.open_blockers
            .entry(key.clone())
            .or_insert_with(|| finding.clone());
        let origins = out
            .origins
            .get_mut(&key)
            .expect("a raised blocker has origins");
        if !origins.iter().any(|origin| same_commit_id(origin, commit)) {
            origins.push(commit.to_owned());
        }
    }
}

/// Apply `record`'s resolutions: the IDs it names and, for a whole-change
/// acceptance of the evaluated head, every earlier blocker it does not raise again.
fn resolve_findings<A>(
    record: &RoleReviewRecord,
    whole_at_head: bool,
    open_blockers: &mut BTreeMap<(VerificationRole, String), RoleFinding>,
    blocker_origins: &BTreeMap<(VerificationRole, String), Vec<String>>,
    is_ancestor: &mut A,
) -> Result<(), String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let RoleRecordKind::Verdict {
        outcome,
        resolved_findings,
        unresolved_findings,
        ..
    } = &record.kind
    else {
        unreachable!("only a verdict resolves findings");
    };
    let role = record.role.expect("a folded verdict has a role");
    let commit = record.head.as_deref().expect("a folded verdict has a head");
    fold_role_resolutions(
        role,
        resolved_findings,
        unresolved_findings,
        (record.base.as_deref(), commit),
        open_blockers,
        blocker_origins,
        is_ancestor,
    )?;
    // A verdict with no base may be a delta, so only an explicit whole read counts.
    if whole_at_head && record.base.is_some() && outcome.is_accepted() {
        let reraised = unresolved_findings.as_slice();
        resolve_unraised(
            role,
            commit,
            reraised,
            open_blockers,
            blocker_origins,
            is_ancestor,
        )?;
    }
    Ok(())
}

fn fold_role_resolutions<A>(
    role: VerificationRole,
    resolved_findings: &[String],
    unresolved_findings: &[String],
    (base, commit): (Option<&str>, &str),
    open_blockers: &mut BTreeMap<(VerificationRole, String), RoleFinding>,
    blocker_origins: &BTreeMap<(VerificationRole, String), Vec<String>>,
    is_ancestor: &mut A,
) -> Result<(), String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let Some(base) = base else {
        return Ok(());
    };
    for id in resolved_findings {
        let key = (role, id.clone());
        if unresolved_findings.iter().any(|u| u == id) {
            continue;
        }
        let Some(origins) = blocker_origins.get(&key) else {
            continue;
        };
        if !raised_only_before(origins, commit, is_ancestor)? {
            continue;
        }
        let newest = newest_report(origins, is_ancestor)?;
        if is_ancestor(base, newest)? {
            open_blockers.remove(&key);
        }
    }
    Ok(())
}

/// The newest head in `origins` by history, whatever order reviews were recorded in,
/// as a repaired earlier review lands after the deltas that follow it.
fn newest_report<'a, A>(origins: &'a [String], is_ancestor: &mut A) -> Result<&'a str, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let (first, rest) = origins
        .split_first()
        .expect("a raised blocker has an origin");
    let mut newest = first.as_str();
    for origin in rest {
        if is_ancestor(newest, origin)? {
            newest = origin;
        }
    }
    assert!(
        origins.iter().any(|origin| origin == newest),
        "the newest report is one of the origins"
    );
    Ok(newest)
}

/// A whole-change acceptance at `commit` resolves every open blocker of its
/// role it does not raise again, when only older heads of this change raised it.
fn resolve_unraised<A>(
    role: VerificationRole,
    commit: &str,
    unresolved_findings: &[String],
    open_blockers: &mut BTreeMap<(VerificationRole, String), RoleFinding>,
    blocker_origins: &BTreeMap<(VerificationRole, String), Vec<String>>,
    is_ancestor: &mut A,
) -> Result<(), String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    assert!(!commit.is_empty(), "an acceptance names its head");
    let candidates: Vec<(VerificationRole, String)> = open_blockers
        .keys()
        .filter(|(r, id)| *r == role && !unresolved_findings.contains(id))
        .cloned()
        .collect();
    for key in candidates {
        let origins = blocker_origins
            .get(&key)
            .expect("every open blocker records where it was raised");
        assert!(!origins.is_empty(), "a raised blocker has an origin");
        if raised_only_before(origins, commit, is_ancestor)? {
            open_blockers.remove(&key);
        }
    }
    Ok(())
}

/// Whether every head in `origins` is a strict ancestor of `commit`: a review
/// of `commit` read each, and none raised the finding at `commit` itself.
fn raised_only_before<A>(
    origins: &[String],
    commit: &str,
    is_ancestor: &mut A,
) -> Result<bool, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    if origins.is_empty() {
        return Ok(false);
    }
    for origin in origins {
        if same_commit_id(origin, commit) || !is_ancestor(origin, commit)? {
            return Ok(false);
        }
    }
    Ok(true)
}
