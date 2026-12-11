//! The review scope a change carries from earlier items on it (ARCHITECTURE §8.2):
//! an `onto` item or a retry reviews the delta from the head an earlier review read.

use std::collections::BTreeSet;

use super::{RoleFinding, RoleOutcome, RoleVerdict, normalize_path};

/// Finding categories that block wherever they are: a crash or panic, data loss
/// or corruption, and a security defect.
const ALWAYS_BLOCKING: [&str; 6] = [
    "crash",
    "panic",
    "data-loss",
    "corruption",
    "data-corruption",
    "security",
];

/// Prefix Archon gives the summary of a finding the carried scope made a follow-up.
pub const CARRIED_SCOPE_NOTE: &str = "[outside the carried review scope]";

/// Whether a finding's `category` is one that blocks outside the carried delta too.
pub fn always_blocks(category: Option<&str>) -> bool {
    let Some(raw) = category else {
        return false;
    };
    let normalized: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c == '_' || c == ' ' { '-' } else { c })
        .collect();
    ALWAYS_BLOCKING.contains(&normalized.as_str())
}

/// The head an earlier review of this change last read, the paths changed since
/// it up to the reviewed head, and the blocking IDs it handed over still open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarriedScope {
    pub baseline: String,
    pub delta_paths: BTreeSet<String>,
    pub carried_open: BTreeSet<String>,
}

impl CarriedScope {
    pub fn new(baseline: &str, delta_paths: &[String], carried_open: BTreeSet<String>) -> Self {
        assert!(
            matches!(baseline.len(), 40 | 64) && baseline.bytes().all(|b| b.is_ascii_hexdigit()),
            "a carried baseline is a full commit id, not {baseline:?}"
        );
        assert!(
            carried_open.iter().all(|id| !id.trim().is_empty()),
            "a carried blocker has an ID"
        );
        let delta_paths = delta_paths
            .iter()
            .map(|p| normalize_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        Self {
            baseline: baseline.to_owned(),
            delta_paths,
            carried_open,
        }
    }

    /// Whether a blocking finding is a follow-up under this scope: it answers no
    /// carried ID, its category is not one that always blocks, and it names a path
    /// outside the delta. A finding with no path keeps its blocking flag.
    pub fn frees(&self, finding: &RoleFinding) -> bool {
        assert!(!finding.id.is_empty(), "a role finding has an ID");
        if !finding.blocking || self.carried_open.contains(&finding.id) {
            return false;
        }
        if always_blocks(finding.category.as_deref()) {
            return false;
        }
        let Some(path) = finding.path() else {
            return false;
        };
        !self.delta_paths.contains(&normalize_path(path))
    }
}

impl RoleVerdict {
    /// Make each blocking finding outside `scope` a follow-up and settle the
    /// outcome again: BLOCKED with nothing left blocking accepts with recommendations.
    /// Returns the IDs it made follow-ups.
    pub fn freeze(&mut self, scope: &CarriedScope) -> Vec<String> {
        let listed = self.findings.len();
        let mut freed = Vec::new();
        for finding in self.findings.iter_mut().filter(|f| scope.frees(f)) {
            finding.blocking = false;
            finding.summary = format!("{CARRIED_SCOPE_NOTE} {}", finding.summary);
            freed.push(finding.id.clone());
        }
        assert_eq!(self.findings.len(), listed, "freezing drops no finding");
        let blocks =
            self.findings.iter().any(|f| f.blocking) || !self.unresolved_findings.is_empty();
        if self.outcome == RoleOutcome::Blocked && !blocks {
            self.outcome = RoleOutcome::AcceptedWithRecommendations;
        }
        assert!(
            self.outcome != RoleOutcome::Blocked || blocks,
            "a blocked verdict keeps a blocker"
        );
        freed
    }
}

#[cfg(test)]
mod tests {
    use super::super::VerificationRole;
    use super::*;

    fn finding(id: &str, location: Option<&str>, category: Option<&str>) -> RoleFinding {
        RoleFinding {
            id: id.into(),
            role: VerificationRole::CodeReviewer,
            blocking: true,
            summary: "a defect".into(),
            location: location.map(str::to_owned),
            evidence: None,
            category: category.map(str::to_owned),
        }
    }

    fn scope(open: &[&str]) -> CarriedScope {
        let delta = vec!["src/new.rs".to_owned(), "./docs/a.md".to_owned()];
        let open = open.iter().map(|id| (*id).to_owned()).collect();
        CarriedScope::new(&"a".repeat(40), &delta, open)
    }

    fn verdict(findings: Vec<RoleFinding>) -> RoleVerdict {
        RoleVerdict {
            role: VerificationRole::CodeReviewer,
            outcome: RoleOutcome::Blocked,
            head: "b".repeat(40),
            base: None,
            findings,
            resolved_findings: Vec::new(),
            unresolved_findings: Vec::new(),
            scope_paths: Vec::new(),
            coverage_error: None,
        }
    }

    #[test]
    fn a_finding_in_old_code_is_a_follow_up_and_the_verdict_accepts() {
        let mut read = verdict(vec![finding("agt_r:1", Some("src/old.rs:12"), None)]);
        assert_eq!(read.freeze(&scope(&[])), vec!["agt_r:1".to_owned()]);
        assert!(!read.findings[0].blocking);
        assert!(read.findings[0].summary.starts_with(CARRIED_SCOPE_NOTE));
        assert_eq!(read.outcome, RoleOutcome::AcceptedWithRecommendations);
    }

    #[test]
    fn crash_data_loss_and_security_block_in_old_code() {
        for category in [
            "crash",
            "Panic",
            "data_loss",
            "data loss",
            "corruption",
            "security",
        ] {
            let mut read = verdict(vec![finding(
                "agt_r:1",
                Some("src/old.rs:3"),
                Some(category),
            )]);
            assert!(read.freeze(&scope(&[])).is_empty(), "{category} blocks");
            assert!(read.findings[0].blocking);
            assert_eq!(read.outcome, RoleOutcome::Blocked);
        }
    }

    #[test]
    fn delta_carried_and_pathless_findings_keep_blocking() {
        let mut read = verdict(vec![
            finding("agt_r:1", Some("src/new.rs:4"), Some("correctness")),
            finding("agt_r:2", Some("docs/a.md"), None),
            finding("agt_old:1", Some("src/old.rs:9"), None),
            finding("agt_r:3", None, None),
        ]);
        assert!(read.freeze(&scope(&["agt_old:1"])).is_empty());
        assert!(read.findings.iter().all(|f| f.blocking));
        assert_eq!(read.outcome, RoleOutcome::Blocked);
    }

    #[test]
    fn an_unresolved_carried_id_keeps_the_verdict_blocked() {
        let mut read = verdict(vec![finding("agt_r:1", Some("src/old.rs:1"), None)]);
        read.unresolved_findings = vec!["agt_old:1".into()];
        assert_eq!(read.freeze(&scope(&["agt_old:1"])).len(), 1);
        assert_eq!(read.outcome, RoleOutcome::Blocked);
    }

    #[test]
    fn a_location_gives_its_path_without_line_or_column() {
        let path = |loc: &str| {
            finding("agt_r:1", Some(loc), None)
                .path()
                .map(str::to_owned)
        };
        assert_eq!(path("src/a.rs:12").as_deref(), Some("src/a.rs"));
        assert_eq!(path("./src/a.rs:12:5").as_deref(), Some("src/a.rs"));
        assert_eq!(path("src/a.rs:10-20").as_deref(), Some("src/a.rs"));
        assert_eq!(path("docs/a.md").as_deref(), Some("docs/a.md"));
        assert_eq!(path(":3"), None);
    }
}
