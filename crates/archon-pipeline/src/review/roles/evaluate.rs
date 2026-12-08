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
        passed,
    })
}

#[derive(Default)]
struct FoldedRecords {
    role_states: BTreeMap<VerificationRole, RoleStatus>,
    role_vendors: BTreeMap<VerificationRole, String>,
    rounds: BTreeMap<String, BTreeSet<VerificationRole>>,
    open_blockers: BTreeMap<(VerificationRole, String), RoleFinding>,
    recommendations: Vec<RoleFinding>,
    has_infra: bool,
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

    let mut origins: BTreeMap<(VerificationRole, String), Vec<String>> = BTreeMap::new();
    for record in records {
        let RoleRecordKind::Verdict {
            outcome,
            findings,
            resolved_findings,
            unresolved_findings,
            scope_paths,
        } = &record.kind
        else {
            out.has_infra = true;
            continue;
        };
        let (Some(commit), Some(role)) = (record.head.as_deref(), record.role) else {
            return Err("verdict missing its role or reviewed head".into());
        };
        fold_role_findings(
            findings,
            commit,
            &mut out.open_blockers,
            &mut origins,
            &mut out.recommendations,
        );
        if !is_ancestor(commit, head)? {
            continue;
        }
        if whole_change(record.base.as_deref(), forks, is_ancestor)? {
            out.rounds
                .entry(commit.to_owned())
                .or_default()
                .insert(role);
        } else if !anchored_delta(record, out.role_states.get(&role), is_ancestor)? {
            continue;
        }
        out.role_vendors.insert(role, record.vendor.clone());
        fold_role_resolutions(
            role,
            resolved_findings,
            unresolved_findings,
            (record.base.as_deref(), commit),
            &mut out.open_blockers,
            &origins,
            is_ancestor,
        )?;
        let accepted = outcome.is_accepted() && !out.open_blockers.values().any(|f| f.role == role);
        out.role_states
            .insert(role, RoleStatus::reviewed(accepted, commit, scope_paths));
    }
    Ok(out)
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

fn fold_role_findings(
    findings: &[RoleFinding],
    commit: &str,
    open_blockers: &mut BTreeMap<(VerificationRole, String), RoleFinding>,
    blocker_origins: &mut BTreeMap<(VerificationRole, String), Vec<String>>,
    recommendations: &mut Vec<RoleFinding>,
) {
    for finding in findings {
        if finding.blocking {
            let key = (finding.role, finding.id.clone());
            open_blockers.insert(key.clone(), finding.clone());
            blocker_origins
                .entry(key)
                .or_default()
                .push(commit.to_owned());
        } else if !recommendations
            .iter()
            .any(|existing| existing.id == finding.id && existing.summary == finding.summary)
        {
            recommendations.push(finding.clone());
        }
    }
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
        let mut covers_all = !origins.is_empty();
        for origin in origins {
            if same_commit_id(origin, commit) || !is_ancestor(origin, commit)? {
                covers_all = false;
                break;
            }
        }
        if let Some(last_report) = origins.last()
            && covers_all
            && is_ancestor(base, last_report)?
        {
            open_blockers.remove(&key);
        }
    }
    Ok(())
}
