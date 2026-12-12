use super::*;

/// One recorded role review outcome in the durable item ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleReviewRecord {
    pub agent: String,
    pub stage_run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<VerificationRole>,
    pub model: String,
    pub vendor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    pub kind: RoleRecordKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RoleRecordKind {
    Verdict {
        outcome: RoleOutcome,
        findings: Vec<RoleFinding>,
        resolved_findings: Vec<String>,
        unresolved_findings: Vec<String>,
        scope_paths: Vec<String>,
    },
    Infra {
        reason: String,
    },
    /// A review that counts for nothing: Archon's policy voided it (it ran above the effort
    /// cap, its clamp never finished, or policy cancelled it), or its result contradicted
    /// itself while claiming a blocker (`blocker`). Neither a verdict nor an outage, it
    /// excuses no delivery without review, and its role still needs an eligible reviewer:
    /// after a `blocker` claim, a later verdict of that role.
    Ineligible {
        reason: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        blocker: bool,
    },
}

impl RoleRecordKind {
    /// Whether this outcome is blocker evidence, which no later outcome erases: a blocking
    /// verdict, or an unreadable result that claims a blocker.
    pub fn carries_blocker(&self) -> bool {
        match self {
            Self::Verdict { outcome, .. } => !outcome.is_accepted(),
            Self::Ineligible { blocker, .. } => *blocker,
            Self::Infra { .. } => false,
        }
    }
}

/// An accepted head whose later re-checks ended only in infrastructure outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedThenInfra<'a> {
    pub head: &'a str,
    pub roles: Vec<VerificationRole>,
    /// The first infrastructure outcome after the accept.
    pub infra: &'a RoleReviewRecord,
}

/// Durable item review budget and outcome history.
/// Shared across stage retries, respawned pipelines, replacement reviewers,
/// and daemon restarts so retries never get a fresh limit.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewBudgetLedger {
    /// Distinct committed heads that received at least one readable review verdict.
    pub reviewed_heads: Vec<String>,
    /// Fix/re-check batches started after the first reviewed head.
    pub fix_batches: usize,
    /// Distinct reviewer agent IDs spawned across all attempts and pipelines.
    pub spawned_reviewers: Vec<String>,
    /// Active spawn reservations by reviewer, bound to the issuing stage and head.
    pub reservations: std::collections::BTreeMap<String, (String, String)>,
    /// Chronological review outcomes (both readable verdicts and infra outcomes).
    pub records: Vec<RoleReviewRecord>,
    /// True once a draft PR was delivered at budget exhaustion (blocks auto re-entry).
    pub draft_delivered: bool,
}

impl ReviewBudgetLedger {
    /// Verify accounting and record identities when reopening the item ledger.
    pub fn validate(&self) -> Result<(), String> {
        let mut heads = std::collections::BTreeSet::new();
        for record in &self.records {
            if record.agent.is_empty() || !self.spawned_reviewers.contains(&record.agent) {
                return Err("review outcome lacks a recorded spawn".into());
            }
            if matches!(record.kind, RoleRecordKind::Ineligible { .. }) && record.head.is_some() {
                return Err("an ineligible review names a reviewed head".into());
            }
            if let RoleRecordKind::Verdict {
                outcome,
                findings,
                unresolved_findings,
                ..
            } = &record.kind
            {
                let head = record.head.as_deref().ok_or("verdict missing its head")?;
                if !matches!(head.len(), 40 | 64)
                    || !head.bytes().all(|b| b.is_ascii_hexdigit())
                    || record.role.is_none()
                {
                    return Err("verdict has invalid coordinates or role".into());
                }
                if findings
                    .iter()
                    .any(|f| Some(f.role) != record.role || !valid_role_finding_id(&f.id))
                {
                    return Err("finding has invalid role or ID".into());
                }
                if settle_outcome(*outcome, findings, unresolved_findings)? != *outcome {
                    return Err("an accepted verdict lists blocking findings".into());
                }
                heads.insert(head);
            }
        }
        if self
            .reservations
            .keys()
            .any(|agent| !self.spawned_reviewers.contains(agent))
        {
            return Err("review reservation lacks its spawn".into());
        }
        if self.fix_batches != heads.len().saturating_sub(1)
            || heads.len() > DEFAULT_MAX_REVIEWED_HEADS
            || heads.len() != self.reviewed_heads.len()
            || heads != self.reviewed_heads.iter().map(String::as_str).collect()
        {
            return Err("reviewed heads disagree with recorded outcomes".into());
        }
        Ok(())
    }

    /// Record a reviewer spawn (deduped by agent ID). Returns true if newly recorded.
    pub fn record_spawn(&mut self, agent: &str) -> bool {
        assert!(!agent.is_empty(), "a spawned reviewer has an agent id");
        if self.spawned_reviewers.iter().any(|a| a == agent) {
            return false;
        }
        self.spawned_reviewers.push(agent.to_owned());
        true
    }

    /// Record or update a review outcome. Readable verdicts consume a reviewed-head
    /// slot if their head is new; infra outcomes never spend a reviewed head.
    pub fn record_outcome(&mut self, record: RoleReviewRecord) -> bool {
        assert!(!record.agent.is_empty(), "a review record names its agent");
        let spawned = self.record_spawn(&record.agent);
        let released = self.reservations.remove(&record.agent).is_some();
        if let RoleRecordKind::Ineligible { .. } = &record.kind {
            return self.replace_with_ineligible(record) || spawned || released;
        }
        // A voided review stays void: a later read of it adds only blocker evidence.
        let voided = self.records.iter().any(|r| {
            r.agent == record.agent && matches!(r.kind, RoleRecordKind::Ineligible { .. })
        });
        if voided && !record.kind.carries_blocker() {
            return spawned || released;
        }
        if matches!(record.kind, RoleRecordKind::Verdict { .. })
            && record
                .head
                .as_ref()
                .is_some_and(|head| !self.can_review_head(head))
        {
            return spawned || released;
        }
        if let RoleRecordKind::Verdict { .. } = &record.kind
            && let Some(head) = record.head.as_deref().filter(|h| !h.is_empty())
            && !self
                .reviewed_heads
                .iter()
                .any(|existing| same_commit_id(existing, head))
        {
            self.reviewed_heads.push(head.to_owned());
            self.fix_batches = self.reviewed_heads.len().saturating_sub(1);
        }
        if self.records.iter().any(|r| {
            r.agent == record.agent && same_opt_commit(r.head.as_deref(), record.head.as_deref())
        }) {
            return spawned || released;
        }
        self.records.push(record);
        true
    }

    /// Void every outcome `agent` has on record once its review turns out ineligible:
    /// all but its blocker evidence become one [`RoleRecordKind::Ineligible`] record, and
    /// a reviewed head only its voided verdicts held is released. True if the ledger changed.
    pub fn void_reviewer(&mut self, agent: &str, reason: &str) -> bool {
        assert!(!agent.is_empty(), "a voided reviewer has an agent id");
        assert!(!reason.is_empty(), "a voided review says why");
        let Some(latest) = self.records.iter().rev().find(|r| r.agent == agent) else {
            return false;
        };
        let voided = RoleReviewRecord {
            head: None,
            base: None,
            kind: RoleRecordKind::Ineligible {
                reason: reason.to_owned(),
                blocker: false,
            },
            ..latest.clone()
        };
        self.replace_with_ineligible(voided)
    }

    /// Replace every record of `voided.agent` but its blocker evidence with `voided`;
    /// false when nothing else is left to replace.
    fn replace_with_ineligible(&mut self, voided: RoleReviewRecord) -> bool {
        assert!(
            matches!(voided.kind, RoleRecordKind::Ineligible { .. }),
            "only an ineligible review replaces a reviewer's outcomes"
        );
        assert!(
            voided.head.is_none(),
            "an ineligible review reviewed no head"
        );
        let replaced = |r: &RoleReviewRecord| r.agent == voided.agent && !r.kind.carries_blocker();
        let kept = self.records.contains(&voided);
        if kept
            && self
                .records
                .iter()
                .filter(|r| replaced(r))
                .all(|r| *r == voided)
        {
            return false;
        }
        self.records.retain(|r| !replaced(r) && *r != voided);
        self.records.push(voided);
        let records = &self.records;
        self.reviewed_heads.retain(|head| {
            records.iter().any(|r| {
                matches!(r.kind, RoleRecordKind::Verdict { .. })
                    && r.head.as_deref().is_some_and(|at| same_commit_id(at, head))
            })
        });
        self.fix_batches = self.reviewed_heads.len().saturating_sub(1);
        assert!(self.validate().is_ok(), "voiding keeps the ledger valid");
        true
    }

    /// Whether a reviewer may review `head` without exceeding the persistent budget.
    pub fn can_review_head(&self, head: &str) -> bool {
        assert!(!head.is_empty(), "a head commit is non-empty");
        if self.draft_delivered {
            return false;
        }
        if self.reviewed_heads.iter().any(|h| same_commit_id(h, head)) {
            return true;
        }
        self.reviewed_heads.len() < DEFAULT_MAX_REVIEWED_HEADS
    }

    /// Whether the persistent review budget has no room for any further new head.
    pub fn is_exhausted(&self) -> bool {
        self.draft_delivered || self.reviewed_heads.len() >= DEFAULT_MAX_REVIEWED_HEADS
    }

    /// Whether the total reviewer spawn cap has been reached.
    pub fn spawns_exhausted(&self) -> bool {
        self.spawned_reviewers.len() >= DEFAULT_MAX_REVIEWER_SPAWNS
    }

    /// Whether at least one infrastructure outcome was recorded; a voided review is none.
    pub fn has_any_infra(&self) -> bool {
        self.records
            .iter()
            .any(|r| matches!(r.kind, RoleRecordKind::Infra { .. }))
    }

    /// Whether every recorded outcome is an infrastructure outcome (and at least one exists).
    /// A voided review is no outage: one on record leaves the review owed.
    pub fn has_only_infra(&self) -> bool {
        !self.records.is_empty()
            && self
                .records
                .iter()
                .all(|r| matches!(r.kind, RoleRecordKind::Infra { .. }))
    }

    /// The last readable verdict's head and the roles whose latest verdict accepted it,
    /// when every role's latest verdict accepts and only infrastructure outcomes follow it.
    /// A voided review anywhere excuses nothing, as in [`Self::has_only_infra`].
    pub fn accepted_then_infra(&self) -> Option<AcceptedThenInfra<'_>> {
        let voided = |r: &RoleReviewRecord| matches!(r.kind, RoleRecordKind::Ineligible { .. });
        if self.records.iter().any(voided) {
            return None;
        }
        let is_verdict = |r: &RoleReviewRecord| matches!(r.kind, RoleRecordKind::Verdict { .. });
        let last = self.records.iter().rposition(is_verdict)?;
        let after = &self.records[last + 1..];
        if !after
            .iter()
            .all(|r| matches!(r.kind, RoleRecordKind::Infra { .. }))
        {
            return None;
        }
        let infra = after.first()?;
        let head = self.records[last].head.as_deref()?;
        let mut latest = std::collections::BTreeMap::new();
        for record in self.records[..=last].iter().filter(|r| is_verdict(r)) {
            let RoleRecordKind::Verdict { outcome, .. } = &record.kind else {
                unreachable!("filtered to verdicts");
            };
            latest.insert(record.role, (*outcome, record.head.as_deref()));
        }
        if !latest.values().all(|(outcome, _)| outcome.is_accepted()) {
            return None;
        }
        let roles: Vec<VerificationRole> = latest
            .iter()
            .filter(|(_, (_, at))| at.is_some_and(|at| same_commit_id(at, head)))
            .filter_map(|(role, _)| *role)
            .collect();
        assert!(
            !roles.is_empty(),
            "the last verdict's role accepted its head"
        );
        assert!(
            matches!(infra.kind, RoleRecordKind::Infra { .. }),
            "an outage follows the last verdict"
        );
        Some(AcceptedThenInfra { head, roles, infra })
    }

    pub fn mark_draft_delivered(&mut self) {
        self.draft_delivered = true;
    }
}

fn same_opt_commit(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same_commit_id(a, b),
        (None, None) => true,
        _ => false,
    }
}
