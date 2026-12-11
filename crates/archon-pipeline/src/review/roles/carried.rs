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
        let normalized = |paths: &[String]| -> BTreeSet<String> {
            (paths.iter().map(|p| normalize_path(p)))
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
    /// its location names a file tracked at the reviewed head outside the delta.
    /// Anything else keeps its blocking flag.
    pub fn frees(&self, finding: &RoleFinding) -> bool {
        assert!(!finding.id.is_empty(), "a role finding has an ID");
        if !finding.blocking || self.carried_open.contains(&finding.id) {
            return false;
        }
        let category = finding.category.as_deref();
        if !may_follow_up(category) || always_blocks(Some(&finding.summary)) {
            return false;
        }
        let path = finding.path().map(normalize_path).unwrap_or_default();
        let outside = self.tracked_paths.contains(&path) && !self.delta_paths.contains(&path);
        assert!(!outside || !path.is_empty(), "a freed finding names a file");
        outside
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

    /// [`Self::freeze`] a result read from `summary`, unless that would accept it while a
    /// review record its summary holds lists a blocker freezing did not make a follow-up:
    /// then `Err`, leaving `self` as read, since its result is ambiguous.
    pub fn freeze_read(
        &mut self,
        scope: &CarriedScope,
        summary: &str,
    ) -> Result<Vec<String>, String> {
        let mut frozen = self.clone();
        let freed = frozen.freeze(scope);
        let accepted = frozen.outcome.is_accepted() && !self.outcome.is_accepted();
        if accepted {
            let accounted = |f: &RoleFinding| freed.contains(&f.id) && scope.frees(f);
            super::text::text_blockers_accounted(summary, self.role, accounted)?;
        }
        assert_eq!(frozen.head, self.head, "freezing keeps the head read");
        *self = frozen;
        Ok(freed)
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

    fn old_naming() -> RoleVerdict {
        verdict(vec![finding(
            "agt_r:1",
            Some("src/old.rs:12"),
            Some("naming"),
        )])
    }

    const OLD_NAMING: &str = r#"{"id":"agt_r:1","blocking":true,"summary":"a defect","location":"src/old.rs:12","category":"naming"}"#;

    #[test]
    fn a_text_record_naming_only_the_freed_finding_still_accepts() {
        let mut read = old_naming();
        let summary = format!("Review result: {{\"findings\":[{OLD_NAMING}]}}\nVERDICT: BLOCKED");
        assert_eq!(read.freeze_read(&scope(&[]), &summary).unwrap().len(), 1);
        assert_eq!(read.outcome, RoleOutcome::AcceptedWithRecommendations);
    }

    #[test]
    fn a_text_blocker_freezing_cannot_account_for_refuses_the_acceptance() {
        let crash = r#"{"id":"B2","blocking":true,"summary":"a crash","location":"src/new.rs:3"}"#;
        let unnamed = r#"{"blocking":true,"summary":"a defect","location":"src/old.rs:12","category":"naming"}"#;
        let flagged_text = r#"{"id":"agt_r:1","blocking":"true","summary":"a defect","location":"src/old.rs:12","category":"naming"}"#;
        let summaries = [
            format!("Review result: {{\"findings\":[{OLD_NAMING},{crash}]}}\nVERDICT: BLOCKED"),
            format!("> ```json\n> {{\"findings\":[{crash}]}}\n> ```\nVERDICT: BLOCKED"),
            format!("Review result: {{\"findings\":[{unnamed}]}}\nVERDICT: BLOCKED"),
            format!("Review result: {{\"findings\":[{flagged_text}]}}\nVERDICT: BLOCKED"),
            "Review result: {\"unresolved_findings\":[\"B9\"]}\nVERDICT: BLOCKED".to_owned(),
            "Review result: {\"outcome\":\"BLOCKED\",\"findings\":[{\"id\":\"B3\",\"summary\":\"x\"}]}"
                .to_owned(),
        ];
        for summary in summaries {
            let mut read = old_naming();
            assert!(
                read.freeze_read(&scope(&[]), &summary).is_err(),
                "{summary}"
            );
            assert_eq!(
                read,
                old_naming(),
                "a refused freeze leaves the result as read"
            );
        }
    }

    #[test]
    fn a_blocker_hidden_in_any_text_shape_refuses_the_acceptance() {
        let summaries = [
            // Unflagged, its blocking outcome stated only by the verdict line.
            "Review result: {\"findings\":[{\"id\":\"B2\",\"summary\":\"crash\",\"location\":\"src/new.rs:3\"}]}\nVERDICT: BLOCKED",
            // A multi-line record in a quoted fence.
            "> ```json\n> {\"findings\": [\n>   {\"id\": \"B2\", \"blocking\": true, \"summary\": \"crash\"}\n> ]}\n> ```\nVERDICT: BLOCKED",
            // An open resolution beside an unreadable one.
            "> {\"resolutions\":[{\"id\":\"B9\",\"resolved\":false},{\"x\":1}]}\nVERDICT: BLOCKED",
            // A record no parser reads.
            "Review result: {\"findings\": [{\"id\": \"B2\", \"blocking\": true,}]}\nVERDICT: BLOCKED",
            // A record encoded in a string.
            "Review result: \"{\\\"findings\\\":[{\\\"id\\\":\\\"B2\\\",\\\"blocking\\\":true}]}\"",
            // A bare string finding.
            "Review result: {\"findings\":[\"crash in src/new.rs\"]}\nVERDICT: BLOCKED",
        ];
        for summary in summaries {
            let mut read = old_naming();
            assert!(read.freeze_read(&scope(&[]), summary).is_err(), "{summary}");
            assert_eq!(
                read,
                old_naming(),
                "a refused freeze leaves the result as read"
            );
        }
    }

    #[test]
    fn an_echoed_record_and_code_braces_still_accept() {
        let summary = format!(
            "`fn f() {{ x }}` is fine.\n```json\n{{\n  \"outcome\": \"BLOCKED\",\n  \"findings\": [\n    \
             {OLD_NAMING}\n  ],\n  \"resolved_findings\": []\n}}\n```\nVERDICT: BLOCKED"
        );
        let mut read = old_naming();
        assert_eq!(read.freeze_read(&scope(&[]), &summary).unwrap().len(), 1);
        assert_eq!(read.outcome, RoleOutcome::AcceptedWithRecommendations);
    }

    #[test]
    fn a_verdict_that_stays_blocked_needs_no_text_accounting() {
        let mut read = verdict(vec![
            finding("agt_r:1", Some("src/old.rs:12"), Some("naming")),
            finding("agt_r:2", Some("src/new.rs:1"), Some("naming")),
        ]);
        let summary =
            "Review result: {\"findings\":[{\"id\":\"B2\",\"blocking\":true,\"summary\":\"x\"}]}";
        assert_eq!(read.freeze_read(&scope(&[]), summary).unwrap().len(), 1);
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
