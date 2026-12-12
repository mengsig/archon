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
    /// Roles that must run or re-check before `head` can pass.
    pub roles_needing_recheck: BTreeSet<VerificationRole>,
    /// Roles still owed a replacement after a policy refusal.
    pub replacement_roles: BTreeSet<VerificationRole>,
    pub open_blockers: BTreeMap<(VerificationRole, String), RoleFinding>,
    pub recommendations: Vec<RoleFinding>,
    pub selection_error: Option<String>,
    /// Distinct roles with a readable whole-change read of `head` itself.
    pub whole_roles_at_head: BTreeSet<VerificationRole>,
    /// Completed whole-change reads, including repeat reads of one role.
    pub whole_reviews_at_head: usize,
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
    roles_needing_recheck.extend(&folded.replacement_roles);
    let selection_error = selection_error(&folded, selection_check);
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
        replacement_roles: folded.replacement_roles,
        open_blockers: folded.open_blockers,
        recommendations: folded.recommendations,
        selection_error,
        whole_roles_at_head: folded.whole_roles_at_head,
        whole_reviews_at_head: folded.whole_reviews_at_head,
        has_infra: folded.has_infra,
        infra_only,
        unanchored: folded.unanchored,
        passed,
    })
}

fn selection_error(folded: &FoldedRecords, check: SelectionCheck) -> Option<String> {
    assert_eq!(folded.role_states.len(), folded.role_vendors.len());
    let assignments: Vec<_> = folded
        .role_vendors
        .iter()
        .map(|(role, vendor)| RoleAssignment {
            role: *role,
            vendor: vendor.clone(),
        })
        .collect();
    validate_selection(&assignments, check)
        .err()
        .or_else(|| eligible_selection_error(folded, &assignments, check))
        .or_else(|| {
            let shared = folded
                .rounds
                .values()
                .any(|roles| assignments.iter().all(|a| roles.contains(&a.role)));
            (!shared && !assignments.is_empty())
                .then(|| "initial verification roles must review the same committed head".into())
        })
}

fn eligible_selection_error(
    folded: &FoldedRecords,
    assignments: &[RoleAssignment],
    check: SelectionCheck,
) -> Option<String> {
    assert_eq!(assignments.len(), folded.role_states.len());
    assert!(folded.eligible_vendors.len() <= assignments.len());
    if assignments
        .iter()
        .all(|assignment| folded.eligible_vendors.get(&assignment.role) == Some(&assignment.vendor))
    {
        return None;
    }
    let eligible: Vec<_> = assignments
        .iter()
        .filter_map(|assignment| {
            let vendor = folded.eligible_vendors.get(&assignment.role)?.clone();
            Some(RoleAssignment {
                role: assignment.role,
                vendor,
            })
        })
        .collect();
    validate_selection(&eligible, check).err()
}

/// A blocker's identity: its role and finding ID.
type BlockerKey = (VerificationRole, String);

#[derive(Default)]
struct FoldedRecords {
    role_states: BTreeMap<VerificationRole, RoleStatus>,
    role_vendors: BTreeMap<VerificationRole, String>,
    eligible_vendors: BTreeMap<VerificationRole, String>,
    rounds: BTreeMap<String, BTreeSet<VerificationRole>>,
    whole_roles_at_head: BTreeSet<VerificationRole>,
    whole_reviews_at_head: usize,
    replacement_roles: BTreeSet<VerificationRole>,
    open_blockers: BTreeMap<BlockerKey, RoleFinding>,
    recommendations: Vec<RoleFinding>,
    has_infra: bool,
    unanchored: Vec<String>,
}

/// A recorded verdict and where its head sits relative to the evaluated head.
struct Review<'a> {
    record: &'a RoleReviewRecord,
    role: VerificationRole,
    head: &'a str,
    accepted: bool,
    policy_refused: bool,
    findings: &'a [RoleFinding],
    resolved: &'a [String],
    unresolved: &'a [String],
    scope_paths: &'a [String],
    /// Its head is the evaluated head or one of its ancestors.
    in_history: bool,
    /// Its head is in history or descends from the evaluated head: not on a rewritten line.
    in_line: bool,
    /// In history and read from a fork point.
    whole: bool,
    /// In history and either whole or a delta that a readable review of its role anchors.
    readable: bool,
}

impl<'a> Review<'a> {
    fn locate<A>(
        record: &'a RoleReviewRecord,
        head: &str,
        forks: &[String],
        is_ancestor: &mut A,
    ) -> Result<Self, String>
    where
        A: FnMut(&str, &str) -> Result<bool, String>,
    {
        let (accepted, findings, resolved, unresolved, scope_paths) = match &record.kind {
            RoleRecordKind::Verdict {
                outcome,
                findings,
                resolved_findings,
                unresolved_findings,
                scope_paths,
            } => (
                outcome.is_accepted(),
                findings.as_slice(),
                resolved_findings.as_slice(),
                unresolved_findings.as_slice(),
                scope_paths.as_slice(),
            ),
            RoleRecordKind::PolicyRefused { scope_paths, .. } => {
                (true, &[][..], &[][..], &[][..], scope_paths.as_slice())
            }
            RoleRecordKind::Infra { .. } => unreachable!("an infrastructure outcome read no diff"),
        };
        let (Some(commit), Some(role)) = (record.head.as_deref(), record.role) else {
            return Err("verdict missing its role or reviewed head".into());
        };
        assert!(!head.is_empty(), "the history has a head");
        let in_history = is_ancestor(commit, head)?;
        let in_line = in_history || is_ancestor(head, commit)?;
        let whole = in_history && whole_change(record.base.as_deref(), forks, is_ancestor)?;
        assert!(
            record.base.is_some() || whole == in_history,
            "a verdict with no base reads the whole change"
        );
        Ok(Self {
            record,
            role,
            head: commit,
            accepted,
            policy_refused: matches!(record.kind, RoleRecordKind::PolicyRefused { .. }),
            findings,
            resolved,
            unresolved,
            scope_paths,
            in_history,
            in_line,
            whole,
            readable: whole,
        })
    }

    fn base(&self) -> Option<&'a str> {
        self.record.base.as_deref()
    }

    /// Whether it reports `key` open: it raises the blocker, or lists it as
    /// unresolved from a head on the evaluated head's line.
    fn reports(&self, (role, id): &BlockerKey) -> bool {
        let raises = self
            .findings
            .iter()
            .any(|f| f.blocking && f.role == *role && f.id == *id);
        raises || (self.in_line && self.role == *role && self.unresolved.contains(id))
    }
}

/// Folds the ledger's records into role state at `head`. Each result depends on
/// the set of records only, never on the order they were recorded in.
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
    let mut reviews = Vec::with_capacity(records.len());
    for record in records {
        if matches!(record.kind, RoleRecordKind::Infra { .. }) {
            out.has_infra = true;
            continue;
        }
        let review = Review::locate(record, head, forks, is_ancestor)?;
        fold_recommendations(review.findings, &mut out.recommendations);
        reviews.push(review);
    }
    mark_anchored(&mut reviews, is_ancestor)?;
    out.replacement_roles = replacement_roles(records, &reviews, head, is_ancestor)?;
    for review in reviews.iter().filter(|r| r.whole) {
        if same_commit_id(review.head, head) {
            out.whole_reviews_at_head += 1;
            if !review.policy_refused {
                out.whole_roles_at_head.insert(review.role);
            }
        }
        if review.policy_refused {
            continue;
        }
        out.rounds
            .entry(review.head.to_owned())
            .or_default()
            .insert(review.role);
    }
    out.open_blockers = open_blockers(&reviews, head, is_ancestor)?;
    for role in VerificationRole::ALL {
        let Some(state) = role_state(role, &reviews, &out.open_blockers, is_ancestor)? else {
            continue;
        };
        out.role_states.insert(role, state.status);
        out.role_vendors.insert(role, state.vendor.to_owned());
        if let Some(vendor) = state.eligible_vendor {
            out.eligible_vendors.insert(role, vendor.to_owned());
        }
    }
    out.unanchored = unanchored(&reviews, &out.role_states, is_ancestor)?;
    assert_eq!(
        out.role_states.len(),
        out.role_vendors.len(),
        "each role state names its vendor"
    );
    assert!(
        out.role_states
            .keys()
            .all(|role| reviews.iter().any(|r| r.readable && r.role == *role)),
        "a role state comes from a readable review"
    );
    Ok(out)
}

fn replacement_roles<A>(
    records: &[RoleReviewRecord],
    reviews: &[Review],
    head: &str,
    is_ancestor: &mut A,
) -> Result<BTreeSet<VerificationRole>, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    assert!(!head.is_empty());
    let mut roles = BTreeSet::new();
    for refused in records
        .iter()
        .filter(|r| matches!(r.kind, RoleRecordKind::PolicyRefused { .. }))
    {
        let (Some(role), Some(at)) = (refused.role, refused.head.as_deref()) else {
            return Err("policy refusal missing its role or reviewed head".into());
        };
        if !is_ancestor(at, head)? {
            continue;
        }
        let mut replaced = false;
        for review in reviews
            .iter()
            .filter(|r| r.readable && r.role == role && !r.policy_refused)
        {
            if is_ancestor(at, review.head)?
                && (review.whole || review.base() == refused.base.as_deref())
            {
                replaced = true;
                break;
            }
        }
        if !replaced {
            roles.insert(role);
        }
    }
    assert!(roles.len() <= MAX_VERIFICATION_ROLES);
    Ok(roles)
}

fn fold_recommendations(findings: &[RoleFinding], recommendations: &mut Vec<RoleFinding>) {
    for finding in findings.iter().filter(|f| !f.blocking) {
        if !recommendations
            .iter()
            .any(|existing| existing.id == finding.id && existing.summary == finding.summary)
        {
            recommendations.push(finding.clone());
        }
    }
}

/// Marks readable each delta in history that a readable review of its role
/// anchors, whatever order they were recorded in, until no more anchor.
fn mark_anchored<A>(reviews: &mut [Review], is_ancestor: &mut A) -> Result<(), String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    assert!(
        reviews.iter().all(|r| r.readable == r.whole),
        "only whole reads start readable"
    );
    loop {
        let mut anchored = Vec::new();
        for (index, review) in reviews.iter().enumerate() {
            if review.in_history && !review.readable && is_anchored(index, reviews, is_ancestor)? {
                anchored.push(index);
            }
        }
        if anchored.is_empty() {
            break;
        }
        for index in anchored {
            reviews[index].readable = true;
        }
    }
    assert!(
        reviews.iter().all(|r| r.in_history || !r.readable),
        "only a review in history is readable"
    );
    Ok(())
}

/// Whether a readable review of the delta's role, other than the delta, read a
/// head from the delta's base up to its head, so the delta continues it.
fn is_anchored<A>(index: usize, reviews: &[Review], is_ancestor: &mut A) -> Result<bool, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let delta = &reviews[index];
    assert!(!delta.whole, "a whole read needs no anchor");
    assert!(delta.in_history, "only a delta in history is anchored");
    let base = delta.base().expect("a delta has a base");
    for (other, anchor) in reviews.iter().enumerate() {
        if other == index || !anchor.readable || anchor.role != delta.role {
            continue;
        }
        if is_ancestor(base, anchor.head)? && is_ancestor(anchor.head, delta.head)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Each blocker still open at `head`. A review of any head that raises a
/// blocker opens it, and it stays open until a review resolves it.
fn open_blockers<A>(
    reviews: &[Review],
    head: &str,
    is_ancestor: &mut A,
) -> Result<BTreeMap<BlockerKey, RoleFinding>, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let mut raised: BTreeMap<BlockerKey, Vec<(&str, &RoleFinding)>> = BTreeMap::new();
    for review in reviews {
        for finding in review.findings.iter().filter(|f| f.blocking) {
            let key = (finding.role, finding.id.clone());
            raised.entry(key).or_default().push((review.head, finding));
        }
    }
    let mut open = BTreeMap::new();
    for (key, raises) in raised {
        let reports: Vec<&str> = reviews
            .iter()
            .filter(|r| r.reports(&key))
            .map(|r| r.head)
            .collect();
        assert!(
            !reports.is_empty(),
            "a blocker is reported where it was raised"
        );
        if !resolved(&key, &reports, reviews, head, is_ancestor)? {
            let finding = newest_raise(&raises, is_ancestor)?.clone();
            open.insert(key, finding);
        }
    }
    assert!(
        open.iter()
            .all(|((role, id), f)| f.blocking && f.role == *role && f.id == *id),
        "an open blocker shows one of its own raises"
    );
    Ok(open)
}

/// Whether each line its role's newest reviews take carries a fix: a readable review of
/// the role after every report that names the blocker or accepts `head` whole.
fn resolved<A>(
    (role, id): &BlockerKey,
    reports: &[&str],
    reviews: &[Review],
    head: &str,
    is_ancestor: &mut A,
) -> Result<bool, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    assert!(!reports.is_empty(), "only a reported blocker is resolved");
    let newest = newest_heads(reports, is_ancestor)?;
    let mut fixes = Vec::new();
    let mut reads = Vec::new();
    for review in reviews.iter().filter(|r| r.readable && r.role == *role) {
        reads.push(review.head);
        if review.policy_refused {
            continue;
        }
        // A verdict with no base may be a delta, so only one that names its range resolves.
        let Some(base) = review.base() else {
            continue;
        };
        let named = review.resolved.contains(id);
        let whole_at_head = review.whole && review.accepted && same_commit_id(review.head, head);
        if !named && !whole_at_head {
            continue;
        }
        // A whole read of `head` read every report, so only a named fix must read the newest.
        if !follows_every(reports, review.head, is_ancestor)?
            || (!whole_at_head && !precedes_each(base, &newest, is_ancestor)?)
            || (review.whole && read_across(review, reviews, is_ancestor)?)
        {
            continue;
        }
        fixes.push(review.head);
    }
    if fixes.is_empty() {
        return Ok(false);
    }
    assert!(
        fixes.len() <= reads.len(),
        "a fix is one of its role's readable reviews"
    );
    // A merge can keep a sibling line that never carried the fix.
    for line in newest_heads(&reads, is_ancestor)? {
        if !carries_any(line, &fixes, is_ancestor)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether `line` is one of `fixes` or descends from one.
fn carries_any<A>(line: &str, fixes: &[&str], is_ancestor: &mut A) -> Result<bool, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    assert!(!line.is_empty(), "a line ends at a reviewed head");
    assert!(!fixes.is_empty(), "a line carries one of some fixes");
    for fix in fixes {
        if is_ancestor(fix, line)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `commit` strictly descends from every head in `heads`, so no report
/// at the same, a newer or an unrelated head keeps the blocker open.
fn follows_every<A>(heads: &[&str], commit: &str, is_ancestor: &mut A) -> Result<bool, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    assert!(!heads.is_empty(), "a resolution follows a report");
    assert!(!commit.is_empty(), "a resolution names its head");
    for head in heads {
        if same_commit_id(head, commit) || !is_ancestor(head, commit)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether `commit` is each of `heads` or one of its ancestors.
fn precedes_each<A>(commit: &str, heads: &[&str], is_ancestor: &mut A) -> Result<bool, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    assert!(!heads.is_empty(), "a commit precedes some head");
    assert!(!commit.is_empty(), "a review names its commits");
    for head in heads {
        if !is_ancestor(commit, head)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a newer readable delta of its role read across the head of `whole`
/// from an earlier base: a whole read that landed late resolves nothing.
fn read_across<A>(whole: &Review, reviews: &[Review], is_ancestor: &mut A) -> Result<bool, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    assert!(
        whole.whole && whole.readable,
        "only a whole read is read across"
    );
    for delta in reviews
        .iter()
        .filter(|r| r.readable && !r.whole && r.role == whole.role)
    {
        let base = delta.base().expect("a delta has a base");
        if !same_commit_id(whole.head, delta.head)
            && is_ancestor(whole.head, delta.head)?
            && !is_ancestor(whole.head, base)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The finding an open blocker shows: one raised at a newest head, the least by
/// summary, location and evidence among those, whatever the ledger order.
fn newest_raise<'f, A>(
    raises: &[(&str, &'f RoleFinding)],
    is_ancestor: &mut A,
) -> Result<&'f RoleFinding, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    assert!(!raises.is_empty(), "an open blocker was raised");
    let heads: Vec<&str> = raises.iter().map(|(head, _)| *head).collect();
    let newest = newest_heads(&heads, is_ancestor)?;
    let finding = raises
        .iter()
        .filter(|(head, _)| newest.iter().any(|n| same_commit_id(n, head)))
        .map(|(_, finding)| *finding)
        .min_by(|a, b| {
            (&a.summary, &a.location, &a.evidence).cmp(&(&b.summary, &b.location, &b.evidence))
        })
        .expect("a raised blocker has a newest raise");
    assert!(finding.blocking, "only a blocking finding is raised");
    Ok(finding)
}

/// The heads in `heads` that no other head in it descends from, each once.
fn newest_heads<'h, A>(heads: &[&'h str], is_ancestor: &mut A) -> Result<Vec<&'h str>, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let mut newest: Vec<&str> = Vec::new();
    for &candidate in heads {
        if newest.iter().any(|kept| same_commit_id(kept, candidate)) {
            continue;
        }
        let mut superseded = false;
        for &other in heads {
            if !same_commit_id(candidate, other) && is_ancestor(candidate, other)? {
                superseded = true;
                break;
            }
        }
        if !superseded {
            newest.push(candidate);
        }
    }
    assert_eq!(
        heads.is_empty(),
        newest.is_empty(),
        "history is acyclic, so heads have a newest"
    );
    Ok(newest)
}

struct RoleAtHead<'a> {
    status: RoleStatus,
    vendor: &'a str,
    eligible_vendor: Option<&'a str>,
}

/// The role's state and vendor from its newest readable reviews: blocked when one
/// of them blocked or a blocker of the role is open, else accepted with their scopes.
fn role_state<'a, A>(
    role: VerificationRole,
    reviews: &[Review<'a>],
    open_blockers: &BTreeMap<BlockerKey, RoleFinding>,
    is_ancestor: &mut A,
) -> Result<Option<RoleAtHead<'a>>, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let reads: Vec<&Review> = reviews
        .iter()
        .filter(|r| r.readable && r.role == role)
        .collect();
    if reads.is_empty() {
        return Ok(None);
    }
    let heads: Vec<&str> = reads.iter().map(|r| r.head).collect();
    let newest_heads = newest_heads(&heads, is_ancestor)?;
    let newest: Vec<&Review> = reads
        .into_iter()
        .filter(|r| newest_heads.iter().any(|h| same_commit_id(h, r.head)))
        .collect();
    // Of incomparable newest heads the least is kept, whatever the ledger order.
    let head = newest
        .iter()
        .map(|r| r.head)
        .min()
        .expect("reads have a newest");
    let at_head: Vec<&Review> = newest
        .iter()
        .copied()
        .filter(|r| same_commit_id(r.head, head))
        .collect();
    let blocked =
        newest.iter().any(|r| !r.accepted) || open_blockers.keys().any(|(r, _)| *r == role);
    let mut scope_paths: Vec<String> = at_head
        .iter()
        .flat_map(|r| r.scope_paths.iter().cloned())
        .collect();
    scope_paths.sort();
    scope_paths.dedup();
    assert!(
        at_head.iter().all(|r| r.role == role && r.readable),
        "a role's state rests on its own readable reviews"
    );
    let vendor = at_head
        .last()
        .map(|r| r.record.vendor.as_str())
        .expect("the newest head has a review");
    let eligible_vendor = at_head
        .iter()
        .rev()
        .find(|r| !r.policy_refused)
        .map(|r| r.record.vendor.as_str());
    let status = RoleStatus::reviewed(!blocked, head, &scope_paths);
    Ok(Some(RoleAtHead {
        status,
        vendor,
        eligible_vendor,
    }))
}

/// Agents whose delta in history no readable review anchors, unless a newer
/// readable review of its role already read past it, so it needs no repair.
fn unanchored<A>(
    reviews: &[Review],
    role_states: &BTreeMap<VerificationRole, RoleStatus>,
    is_ancestor: &mut A,
) -> Result<Vec<String>, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let mut agents = Vec::new();
    for delta in reviews.iter().filter(|r| r.in_history && !r.readable) {
        assert!(!delta.whole, "a whole read is always readable");
        let read_past = match role_states.get(&delta.role) {
            None => false,
            Some(RoleStatus::Accepted { head, .. } | RoleStatus::Blocked { head }) => {
                !is_ancestor(head, delta.head)?
            }
            Some(RoleStatus::Invalidated { .. }) => {
                unreachable!("scopes are invalidated after the fold")
            }
        };
        if !read_past {
            agents.push(delta.record.agent.clone());
        }
    }
    Ok(agents)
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
