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
        /// The reviewer returned a result Archon could not read as a verdict: a
        /// record fault its restate repairs, never an outage that ships unreviewed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unreadable: bool,
    },
    PolicyRefused {
        reason: String,
        #[serde(default)]
        scope_paths: Vec<String>,
        #[serde(default)]
        findings: Vec<RoleFinding>,
        #[serde(default)]
        resolved_findings: Vec<String>,
    },
}

impl RoleRecordKind {
    pub fn accepted(&self) -> bool {
        matches!(self, Self::Verdict { outcome, .. } if outcome.is_accepted())
    }

    pub fn policy_refused(&self) -> bool {
        matches!(self, Self::PolicyRefused { .. })
    }

    pub fn counts_head(&self) -> bool {
        !matches!(self, Self::Infra { .. })
    }

    pub fn refuse_pass(&mut self, reason: String) -> bool {
        let Self::Verdict {
            outcome,
            findings,
            resolved_findings,
            unresolved_findings,
            scope_paths,
        } = self
        else {
            return false;
        };
        if !outcome.is_accepted() {
            return false;
        }
        assert!(findings.iter().all(|f| !f.blocking));
        assert!(unresolved_findings.is_empty());
        *self = Self::PolicyRefused {
            reason,
            scope_paths: std::mem::take(scope_paths),
            findings: std::mem::take(findings),
            resolved_findings: std::mem::take(resolved_findings),
        };
        true
    }
}

impl RoleRecordKind {
    /// A reviewer result Archon received but could not read as a verdict.
    pub fn is_unreadable(&self) -> bool {
        matches!(self, Self::Infra { unreadable, .. } if *unreadable)
    }

    /// No verdict for an infrastructure reason: the reviewer gave no result to read.
    pub fn is_outage(&self) -> bool {
        matches!(self, Self::Infra { unreadable, .. } if !*unreadable)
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
            if record.kind.counts_head() {
                let head = record.head.as_deref().ok_or("verdict missing its head")?;
                if !matches!(head.len(), 40 | 64)
                    || !head.bytes().all(|b| b.is_ascii_hexdigit())
                    || record.role.is_none()
                {
                    return Err("verdict has invalid coordinates or role".into());
                }
                heads.insert(head);
            }
            let (outcome, findings, unresolved) = match &record.kind {
                RoleRecordKind::Verdict {
                    outcome,
                    findings,
                    unresolved_findings,
                    ..
                } => (
                    *outcome,
                    findings.as_slice(),
                    unresolved_findings.as_slice(),
                ),
                RoleRecordKind::PolicyRefused { findings, .. } => {
                    (RoleOutcome::Accepted, findings.as_slice(), &[][..])
                }
                RoleRecordKind::Infra { .. } => continue,
            };
            if findings
                .iter()
                .any(|f| Some(f.role) != record.role || !valid_role_finding_id(&f.id))
            {
                return Err("verdict has a malformed finding".into());
            }
            if settle_outcome(outcome, findings, unresolved)? != outcome {
                return Err("an accepted verdict lists blocking findings".into());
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
        if record.kind.counts_head()
            && record
                .head
                .as_ref()
                .is_some_and(|head| !self.can_review_head(head))
        {
            return spawned || released;
        }
        if record.kind.counts_head()
            && let Some(head) = record.head.as_deref().filter(|h| !h.is_empty())
            && !self
                .reviewed_heads
                .iter()
                .any(|existing| same_commit_id(existing, head))
        {
            self.reviewed_heads.push(head.to_owned());
            self.fix_batches = self.reviewed_heads.len().saturating_sub(1);
        }
        let same = self.records.iter().position(|r| {
            r.agent == record.agent && same_opt_commit(r.head.as_deref(), record.head.as_deref())
        });
        if let Some(at) = same {
            return self.reread(at, record) || spawned || released;
        }
        self.records.push(record);
        true
    }

    /// Fold a re-read `record` into the one at `at` it matches; `true` when recorded.
    /// An unreadable result outranks an outage recorded for it, and is moved after
    /// any verdict its reviewer gave since, so that verdict cannot pass for its restate.
    fn reread(&mut self, at: usize, record: RoleReviewRecord) -> bool {
        assert!(at < self.records.len(), "the matched record exists");
        assert_eq!(
            self.records[at].agent, record.agent,
            "a re-read is of the same reviewer"
        );
        if let RoleRecordKind::PolicyRefused { reason, .. } = record.kind {
            return self.records[at].kind.refuse_pass(reason);
        }
        let existing = &self.records[at].kind;
        if !record.kind.is_unreadable() || !(existing.is_outage() || existing.is_unreadable()) {
            return false;
        }
        let verdict_since = self.records[at + 1..]
            .iter()
            .any(|later| later.agent == record.agent && later.kind.counts_head());
        if verdict_since {
            self.records.remove(at);
            self.records.push(record);
            return true;
        }
        if existing.is_outage() {
            self.records[at] = record;
            return true;
        }
        false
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

    /// Whether at least one infrastructure outcome was recorded.
    pub fn has_any_infra(&self) -> bool {
        self.records
            .iter()
            .any(|r| matches!(r.kind, RoleRecordKind::Infra { .. }))
    }

    /// Whether every recorded outcome is an infrastructure outcome (and at least one exists).
    pub fn has_only_infra(&self) -> bool {
        !self.records.is_empty()
            && self
                .records
                .iter()
                .all(|r| matches!(r.kind, RoleRecordKind::Infra { .. }))
    }

    /// The last readable verdict's head and the roles whose latest verdict accepted it,
    /// when every role's latest verdict accepts and only infrastructure outcomes follow it.
    pub fn accepted_then_infra(&self) -> Option<AcceptedThenInfra<'_>> {
        let is_verdict = |r: &&RoleReviewRecord| r.kind.counts_head();
        let last = self.records.iter().rposition(|r| is_verdict(&r))?;
        let infra = self.records.get(last + 1)?;
        let head = self.records[last].head.as_deref()?;
        let mut latest = std::collections::BTreeMap::new();
        for record in self.records[..=last].iter().filter(is_verdict) {
            let accepted = record.kind.accepted() || record.kind.policy_refused();
            latest.insert(record.role, (accepted, record.head.as_deref()));
        }
        if !latest.values().all(|(accepted, _)| *accepted) {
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
        assert!(matches!(infra.kind, RoleRecordKind::Infra { .. }));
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
