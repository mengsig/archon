//! The review scope a change carries from earlier items on it (ARCHITECTURE §8.2):
//! an `onto` item or a retry reviews the delta from the head an earlier review read.

use std::collections::BTreeSet;

use super::{RoleFinding, RoleOutcome, RoleVerdict, normalize_path};

/// Words naming a defect that blocks wherever it is: a crash or panic, data loss
/// or corruption, and a security defect.
const ALWAYS_BLOCKING: [&str; 7] = [
    "crash",
    "panic",
    "data-loss",
    "corrupt",
    "security",
    "vulnerab",
    "secret",
];

/// The only categories a blocking finding outside the carried delta may be made
/// a follow-up for; any other, unknown or missing category keeps it blocking.
/// Not `performance`: a blocking one may be memory exhaustion or a killed worker.
pub const FOLLOW_UP_CATEGORIES: [&str; 10] = [
    "style",
    "docs",
    "documentation",
    "naming",
    "readability",
    "maintainability",
    "simplification",
    "test-coverage",
    "test-gap",
    "nit",
];

/// Prefix Archon gives the summary of a finding the carried scope made a follow-up.
pub const CARRIED_SCOPE_NOTE: &str = "[outside the carried review scope]";

/// `text` lowercased with each run of other characters as one `-`, trimmed.
fn normalized(text: &str) -> String {
    let dashed: String = (text.to_lowercase().chars())
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let joined = (dashed.split('-').filter(|part| !part.is_empty()))
        .collect::<Vec<_>>()
        .join("-");
    assert!(!joined.starts_with('-') && !joined.ends_with('-'));
    joined
}

/// Whether `category` is one of [`FOLLOW_UP_CATEGORIES`] exactly, case and
/// punctuation aside: only such a finding may leave the carried scope.
pub fn may_follow_up(category: Option<&str>) -> bool {
    let Some(category) = category.map(normalized).filter(|c| !c.is_empty()) else {
        return false;
    };
    let eligible = FOLLOW_UP_CATEGORIES.contains(&category.as_str());
    assert!(
        !eligible || !always_blocks(Some(&category)),
        "no follow-up category names a crash, data loss or security defect"
    );
    eligible
}

/// Whether `text` (a finding's category or summary) names a crash, data loss or
/// security defect, which blocks outside the carried delta too.
pub fn always_blocks(text: Option<&str>) -> bool {
    let Some(raw) = text else {
        return false;
    };
    let normalized = normalized(raw);
    let blocks = ALWAYS_BLOCKING.iter().any(|word| normalized.contains(word));
    assert!(
        blocks || !normalized.contains("crash"),
        "a crash always blocks"
    );
    blocks
}

/// The head an earlier review of this change last read, the paths changed since
/// it up to the reviewed head, the paths tracked at that head, and the blocking
/// IDs it handed over still open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarriedScope {
    pub baseline: String,
    pub delta_paths: BTreeSet<String>,
    pub tracked_paths: BTreeSet<String>,
    pub carried_open: BTreeSet<String>,
}

impl CarriedScope {
    pub fn new(
        baseline: &str,
        (delta_paths, tracked_paths): (&[String], &[String]),
        carried_open: BTreeSet<String>,
    ) -> Self {
        assert!(
            matches!(baseline.len(), 40 | 64) && baseline.bytes().all(|b| b.is_ascii_hexdigit()),
            "a carried baseline is a full commit id, not {baseline:?}"
        );
        assert!(
            carried_open.iter().all(|id| !id.trim().is_empty()),
            "a carried blocker has an ID"
        );
        // Git paths stay exact, edge whitespace included, so distinct files never merge.
        let normalized = |paths: &[String]| -> BTreeSet<String> {
            (paths
                .iter()
                .map(|p| p.strip_prefix("./").unwrap_or(p).to_owned()))
            .filter(|p| !p.is_empty())
            .collect()
        };
        Self {
            baseline: baseline.to_owned(),
            delta_paths: normalized(delta_paths),
            tracked_paths: normalized(tracked_paths),
            carried_open,
        }
    }

    /// Whether a blocking finding is a follow-up under this scope: it answers no
    /// carried ID, its category is one of [`FOLLOW_UP_CATEGORIES`], neither its
    /// category nor its summary names a crash, data loss or security defect, and
    /// its location names exactly one file tracked at the reviewed head and none in
    /// the delta. Anything else, an ambiguous location included, keeps its blocking flag.
    pub fn frees(&self, finding: &RoleFinding) -> bool {
        assert!(!finding.id.is_empty(), "a role finding has an ID");
        if !finding.blocking || self.carried_open.contains(&finding.id) {
            return false;
        }
        let category = finding.category.as_deref();
        if !may_follow_up(category) || always_blocks(Some(&finding.summary)) {
            return false;
        }
        let Some(location) = finding.location.as_deref() else {
            return false;
        };
        let readings = location_readings(location);
        // A parsed location has its whitespace collapsed, so compare paths collapsed too.
        let named = |path: &&String| readings.contains(&super::one_line(path));
        // A changed path no collapsed location can spell may be the one this finding names.
        let unspellable = |path: &&String| super::one_line(path) != **path;
        if self
            .delta_paths
            .iter()
            .any(|p| named(&p) || unspellable(&p))
        {
            return false;
        }
        let mut tracked = self.tracked_paths.iter().filter(named);
        let only_one = tracked.next().is_some() && tracked.next().is_none();
        assert!(
            !only_one || !readings.is_empty(),
            "a freed finding names a file"
        );
        only_one
    }
}

/// Every path `location` may name: itself, and without one or two trailing
/// `:line`, `:column` or `:start-end` parts, as a file name may hold those too.
fn location_readings(location: &str) -> Vec<String> {
    let mut rest = location.trim();
    let mut readings = vec![super::one_line(&normalize_path(rest))];
    for _ in 0..2 {
        let Some((prefix, _)) = rest.rsplit_once(':').filter(|(_, suffix)| {
            !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        }) else {
            break;
        };
        rest = prefix;
        readings.push(super::one_line(&normalize_path(rest)));
    }
    readings.retain(|reading| !reading.is_empty());
    assert!(readings.len() <= 3, "a location has at most three readings");
    readings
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
        let tracked: Vec<String> = ["src/new.rs", "src/old.rs", "docs/a.md", "src/né.rs"]
            .map(str::to_owned)
            .to_vec();
        let open = open.iter().map(|id| (*id).to_owned()).collect();
        CarriedScope::new(&"a".repeat(40), (&delta, &tracked), open)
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
    fn an_allowlisted_finding_in_old_code_is_a_follow_up_and_the_verdict_accepts() {
        let mut read = verdict(vec![finding(
            "agt_r:1",
            Some("src/old.rs:12"),
            Some("naming"),
        )]);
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
            "crash/panic",
            "data loss/corruption",
            "security defect",
            "Data-Corruption",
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
    fn a_missing_unknown_or_unlisted_category_keeps_blocking_in_old_code() {
        for category in [
            None,
            Some(""),
            Some("correctness"),
            Some("concurrency"),
            Some("data"),
            Some("regression"),
            Some("docs/correctness"),
            Some("style but wrong"),
        ] {
            let mut read = verdict(vec![finding("agt_r:1", Some("src/old.rs:3"), category)]);
            assert!(read.freeze(&scope(&[])).is_empty(), "{category:?} blocks");
            assert_eq!(read.outcome, RoleOutcome::Blocked);
        }
    }

    #[test]
    fn a_blocking_performance_finding_in_old_code_stays_blocking() {
        let mut raised = finding("agt_r:1", Some("src/old.rs:3"), Some("performance"));
        raised.summary =
            "Buffering every log line exhausts memory until the OS kills the worker".into();
        assert!(!always_blocks(Some(&raised.summary)), "no guarded word");
        let mut read = verdict(vec![raised]);
        assert!(read.freeze(&scope(&[])).is_empty());
        assert!(read.findings[0].blocking);
        assert_eq!(read.outcome, RoleOutcome::Blocked);
    }

    #[test]
    fn a_correctness_finding_deleting_records_stays_blocking() {
        let mut raised = finding("agt_r:1", Some("src/old.rs:3"), Some("correctness"));
        raised.summary =
            "Replacing the destination deletes the only copy of the customer records".into();
        let mut read = verdict(vec![raised]);
        assert!(read.freeze(&scope(&[])).is_empty());
        assert!(read.findings[0].blocking);
        assert_eq!(read.outcome, RoleOutcome::Blocked);
    }

    #[test]
    fn each_follow_up_category_frees_however_it_is_written() {
        for category in FOLLOW_UP_CATEGORIES.into_iter().chain([
            "Style",
            " DOCS ",
            "test_coverage",
            "Test Coverage",
            "nit.",
        ]) {
            let mut read = verdict(vec![finding(
                "agt_r:1",
                Some("src/old.rs:3"),
                Some(category),
            )]);
            assert_eq!(read.freeze(&scope(&[])).len(), 1, "{category:?} frees");
            assert_eq!(read.outcome, RoleOutcome::AcceptedWithRecommendations);
        }
    }

    #[test]
    fn delta_carried_and_pathless_findings_keep_blocking() {
        let mut read = verdict(vec![
            finding("agt_r:1", Some("src/new.rs:4"), Some("correctness")),
            finding("agt_r:2", Some("docs/a.md"), Some("docs")),
            finding("agt_old:1", Some("src/old.rs:9"), Some("style")),
            finding("agt_r:3", None, Some("style")),
        ]);
        assert!(read.freeze(&scope(&["agt_old:1"])).is_empty());
        assert!(read.findings.iter().all(|f| f.blocking));
        assert_eq!(read.outcome, RoleOutcome::Blocked);
    }

    #[test]
    fn a_summary_naming_a_crash_or_leak_blocks_without_a_category() {
        for summary in [
            "this unwrap panics on empty input",
            "Crashes the daemon",
            "leaks a secret token",
        ] {
            let mut raised = finding("agt_r:1", Some("src/old.rs:3"), Some("style"));
            raised.summary = summary.into();
            let mut read = verdict(vec![raised]);
            assert!(read.freeze(&scope(&[])).is_empty(), "{summary} blocks");
            assert_eq!(read.outcome, RoleOutcome::Blocked);
        }
    }

    #[test]
    fn a_location_naming_no_tracked_file_outside_the_delta_keeps_blocking() {
        for location in [
            "/home/u/work/src/old.rs:1",
            "`src/new.rs`:1",
            "src/new.rs#L1",
            "src/new.rs line 1",
            "src/new.rs (fn new)",
            "src/new.rs:1, src/old.rs:1",
            "new.rs:1",
            "fn new in the parser",
            "././:1",
            "./",
        ] {
            let mut read = verdict(vec![finding("agt_r:1", Some(location), Some("style"))]);
            assert!(read.freeze(&scope(&[])).is_empty(), "{location} blocks");
            assert_eq!(read.outcome, RoleOutcome::Blocked);
        }
        let mut read = verdict(vec![finding("agt_r:1", Some("src/né.rs:2"), Some("style"))]);
        assert_eq!(
            read.freeze(&scope(&[])).len(),
            1,
            "a tracked unicode path frees"
        );
    }

    #[test]
    fn an_unresolved_carried_id_keeps_the_verdict_blocked() {
        let mut read = verdict(vec![finding("agt_r:1", Some("src/old.rs:1"), Some("nit"))]);
        read.unresolved_findings = vec!["agt_old:1".into()];
        assert_eq!(read.freeze(&scope(&["agt_old:1"])).len(), 1);
        assert_eq!(read.outcome, RoleOutcome::Blocked);
    }

    #[test]
    fn a_blocker_inside_the_delta_keeps_the_verdict_blocked() {
        let mut read = verdict(vec![
            finding("agt_r:1", Some("src/old.rs:12"), Some("naming")),
            finding("agt_r:2", Some("src/new.rs:1"), Some("naming")),
        ]);
        assert_eq!(read.freeze(&scope(&[])), vec!["agt_r:1".to_owned()]);
        assert_eq!(read.outcome, RoleOutcome::Blocked);
    }

    fn ambiguous_scope(tracked: &[&str], delta: &[&str]) -> CarriedScope {
        let owned = |paths: &[&str]| paths.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
        let tracked = owned(tracked);
        CarriedScope::new(&"a".repeat(40), (&owned(delta), &tracked), BTreeSet::new())
    }

    #[test]
    fn a_location_naming_two_tracked_files_keeps_blocking() {
        let cases = [
            // The parsed location collapses whitespace: `a  b.md` reads as `a b.md`.
            (
                "docs/a b.md:7",
                ambiguous_scope(&["docs/a  b.md", "docs/a b.md"], &[]),
            ),
            (
                "docs/a b.md:7",
                ambiguous_scope(&["docs/a  b.md", "docs/a b.md"], &["docs/a  b.md"]),
            ),
            // `data:2:7` may be line 2 of `data` or line 7 of `data:2`.
            (
                "fixtures/data:2:7",
                ambiguous_scope(&["fixtures/data", "fixtures/data:2"], &[]),
            ),
            (
                "fixtures/data:2:7",
                ambiguous_scope(&["fixtures/data", "fixtures/data:2"], &["fixtures/data:2"]),
            ),
        ];
        for (location, scope) in cases {
            let mut read = verdict(vec![finding("agt_r:1", Some(location), Some("docs"))]);
            assert!(read.freeze(&scope).is_empty(), "{location} is ambiguous");
            assert!(read.findings[0].blocking);
            assert_eq!(read.outcome, RoleOutcome::Blocked);
        }
    }

    #[test]
    fn edge_whitespace_in_git_paths_keeps_findings_blocking() {
        let cases = [
            // Two tracked files differ only by a trailing space.
            (
                "docs/a.md:7",
                ambiguous_scope(&["docs/a.md", "docs/a.md "], &[]),
            ),
            // A changed file named ` ` at `:7` reads as the unchanged file `:7`.
            (" :7", ambiguous_scope(&[" ", ":7"], &[" "])),
            (
                "docs/b.md:1",
                ambiguous_scope(&["docs/b.md", "src/x  y.rs"], &["src/x  y.rs"]),
            ),
        ];
        for (location, scope) in cases {
            let mut read = verdict(vec![finding("agt_r:1", Some(location), Some("docs"))]);
            assert!(
                read.freeze(&scope).is_empty(),
                "{location:?} may name another file"
            );
            assert_eq!(read.outcome, RoleOutcome::Blocked);
        }
    }

    #[test]
    fn a_location_naming_one_tracked_file_with_spaces_or_colons_is_a_follow_up() {
        let cases = [
            (
                "docs/a b.md:7",
                ambiguous_scope(&["docs/a b.md", "docs/c.md"], &["docs/c.md"]),
            ),
            (
                "fixtures/data:2:7",
                ambiguous_scope(&["fixtures/data:2", "src/x.rs"], &["src/x.rs"]),
            ),
        ];
        for (location, scope) in cases {
            let mut read = verdict(vec![finding("agt_r:1", Some(location), Some("docs"))]);
            assert_eq!(
                read.freeze(&scope),
                vec!["agt_r:1".to_owned()],
                "{location}"
            );
            assert_eq!(read.outcome, RoleOutcome::AcceptedWithRecommendations);
        }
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
