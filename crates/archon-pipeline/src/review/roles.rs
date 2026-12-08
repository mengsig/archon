//! Role-based adaptive verification: roles, outcomes, selection rules,
//! scope-aware re-check invalidation, and durable item/stage review budgets.

use std::collections::{BTreeMap, BTreeSet};

use archon_core::autonomy::ReviewLevel;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ReviewFinding, Verdict, commit_of};

/// At most three verification roles run in parallel on a committed head.
pub const MAX_VERIFICATION_ROLES: usize = 3;

/// Default hard cap on distinct reviewed heads (1 full review + 2 fix cycles).
pub const DEFAULT_MAX_REVIEWED_HEADS: usize = 3;

/// Default maximum fix/re-check cycles after the initial full review.
pub const DEFAULT_MAX_FIX_CYCLES: usize = 2;

/// Default cap on total reviewer spawns across retries and replacements.
pub const DEFAULT_MAX_REVIEWER_SPAWNS: usize = 12;

/// The three adaptive verification roles. Reviewers never edit the implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationRole {
    CodeReviewer,
    Tester,
    Qa,
}

impl VerificationRole {
    pub const ALL: [Self; 3] = [Self::CodeReviewer, Self::Tester, Self::Qa];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::CodeReviewer => "code_reviewer",
            Self::Tester => "tester",
            Self::Qa => "qa",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "code_reviewer" | "code" | "code_review" => Some(Self::CodeReviewer),
            "tester" | "test" => Some(Self::Tester),
            "qa" | "quality_assurance" => Some(Self::Qa),
            _ => None,
        }
    }

    /// Minimal, role-focused prompt for each verification role.
    pub fn prompt(self) -> &'static str {
        match self {
            Self::CodeReviewer => {
                "Verify the committed change for logic, correctness, security, concurrency, \
                 and regressions. Never edit the implementation."
            }
            Self::Tester => {
                "Run and exercise the changed behaviour, edge cases, and failure modes \
                 (launch the app and take screenshots when relevant). Never edit the implementation."
            }
            Self::Qa => {
                "Check the committed result against the original item brief/request text verbatim \
                 (not a restatement) plus repository docs and conventions. Never edit the implementation."
            }
        }
    }

    /// Extract `Review role: <role>` from an objective string.
    pub fn from_objective(objective: &str) -> Option<Self> {
        objective.lines().find_map(|line| {
            let trimmed = line.trim();
            let value = trimmed
                .strip_prefix("Review role:")
                .or_else(|| trimmed.strip_prefix("Verification role:"))
                .or_else(|| trimmed.strip_prefix("Role:"))?;
            Self::parse(value)
        })
    }

    /// Extract role from structured data (`role`, `verification_role`, or `assigned_role`).
    pub fn from_structured(data: Option<&Value>) -> Option<Self> {
        let data = data?;
        for key in ["role", "verification_role", "assigned_role"] {
            if let Some(role) = data.get(key).and_then(Value::as_str).and_then(Self::parse) {
                return Some(role);
            }
        }
        None
    }
}

impl std::fmt::Display for VerificationRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The three readable verification outcomes. An unreadable, cancelled or crashed
/// reviewer is an infrastructure outcome, never a pass and never a defect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RoleOutcome {
    Accepted,
    AcceptedWithRecommendations,
    Blocked,
}

impl RoleOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "ACCEPTED",
            Self::AcceptedWithRecommendations => "ACCEPTED_WITH_RECOMMENDATIONS",
            Self::Blocked => "BLOCKED",
        }
    }

    pub fn is_accepted(self) -> bool {
        matches!(self, Self::Accepted | Self::AcceptedWithRecommendations)
    }

    pub fn parse_word(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_uppercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "ACCEPTED" => Some(Self::Accepted),
            "ACCEPTED_WITH_RECOMMENDATIONS" => Some(Self::AcceptedWithRecommendations),
            "BLOCKED" => Some(Self::Blocked),
            _ => None,
        }
    }

    /// Read `VERDICT: ACCEPTED|ACCEPTED_WITH_RECOMMENDATIONS|BLOCKED` on the final non-empty line.
    pub fn from_final_line(summary: &str) -> Option<Self> {
        let last = summary.trim_end().lines().next_back()?.trim();
        let word = last.strip_prefix("VERDICT:")?.trim();
        Self::parse_word(word)
    }

    /// Read outcome from structured JSON (`outcome` or `verdict`).
    pub fn from_structured(data: Option<&Value>) -> Option<Self> {
        let data = data?;
        for key in ["outcome", "verdict"] {
            if let Some(word) = data.get(key).and_then(Value::as_str)
                && let Some(outcome) = Self::parse_word(word)
            {
                return Some(outcome);
            }
        }
        None
    }
}

impl std::fmt::Display for RoleOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One short finding returned by a verification role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleFinding {
    pub id: String,
    pub role: VerificationRole,
    pub blocking: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

impl RoleFinding {
    /// One-line formatted entry for PR bodies and draft blocker lists.
    pub fn display_line(&self) -> String {
        assert!(!self.id.is_empty(), "a role finding has an ID");
        let mut line = format!("[{}] {}: {}", self.role, self.id, self.summary);
        if let Some(loc) = &self.location {
            line.push_str(&format!(" ({loc})"));
        }
        if let Some(ev) = &self.evidence {
            line.push_str(&format!(" — {ev}"));
        }
        line
    }

    /// Repository-relative path portion of `location` (`path:line` -> `path`), if any.
    pub fn path(&self) -> Option<&str> {
        let loc = self.location.as_deref()?.trim();
        let path = loc
            .rsplit_once(':')
            .filter(|(_, tail)| tail.chars().all(|c| c.is_ascii_digit()))
            .map_or(loc, |(p, _)| p)
            .strip_prefix("./")
            .unwrap_or(loc);
        (!path.is_empty()).then_some(path)
    }
}

/// Parsed readable verdict of a single verification role agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleVerdict {
    pub role: VerificationRole,
    pub outcome: RoleOutcome,
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default)]
    pub findings: Vec<RoleFinding>,
    #[serde(default)]
    pub resolved_findings: Vec<String>,
    #[serde(default)]
    pub unresolved_findings: Vec<String>,
    #[serde(default)]
    pub scope_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_error: Option<String>,
}

impl RoleVerdict {
    /// Parse a role reviewer's result. Returns `Err` for unreadable, incomplete,
    /// or contradictory outputs (which Archon treats as infrastructure outcomes).
    pub fn parse(agent: &str, summary: &str, structured: Option<&Value>) -> Result<Self, String> {
        assert!(!agent.is_empty(), "a reviewer agent has an id");
        if let Some(reason) = super::unable_to_run(summary, structured) {
            return Err(format!("reviewer reported unable: {reason}"));
        }
        let role = VerificationRole::from_structured(structured)
            .or_else(|| VerificationRole::from_objective(summary))
            .ok_or_else(|| {
                "missing verification role (`role`: code_reviewer, tester, or qa)".to_owned()
            })?;
        let outcome = parse_outcome(summary, structured)?;
        let (head, base, coverage_error) = parse_coordinates(structured);
        let (findings, scope_paths) = parse_findings(agent, role, outcome, structured)?;
        let (resolved_findings, unresolved_findings) = parse_resolutions(structured);
        validate_outcome_findings(outcome, &findings, &unresolved_findings)?;
        Ok(Self {
            role,
            outcome,
            head,
            base,
            findings,
            resolved_findings,
            unresolved_findings,
            scope_paths,
            coverage_error,
        })
    }

    /// Convert into Archon's standard [`Verdict`] representation for reporting.
    pub fn to_verdict(&self) -> Verdict {
        let listed_findings: Vec<ReviewFinding> = self
            .findings
            .iter()
            .map(|f| ReviewFinding {
                description: f.display_line(),
                blocking: f.blocking,
                id: Some(f.id.clone()),
                path: f.path().map(str::to_owned),
                category: Some(self.role.as_str().to_owned()),
            })
            .collect();
        let blocking_findings: Vec<String> = listed_findings
            .iter()
            .filter(|f| f.blocking)
            .map(|f| f.description.clone())
            .collect();
        let pass = self.outcome.is_accepted() && blocking_findings.is_empty();
        assert!(
            !pass || blocking_findings.is_empty(),
            "an accepted verdict carries no blockers"
        );
        Verdict {
            coverage_error: self.coverage_error.clone(),
            pass,
            head: self.head.clone(),
            base: self.base.clone(),
            findings: Some(listed_findings.len()),
            blocking: Some(blocking_findings.len()),
            blocking_findings,
            listed_findings,
            resolved_findings: self.resolved_findings.clone(),
            trivial_commits: Vec::new(),
        }
    }
}

fn parse_outcome(summary: &str, structured: Option<&Value>) -> Result<RoleOutcome, String> {
    let from_line = RoleOutcome::from_final_line(summary);
    let from_data = RoleOutcome::from_structured(structured);
    match (from_line, from_data) {
        (Some(a), Some(b)) if a != b => Err(format!(
            "verdict line `{a}` disagrees with structured outcome `{b}`"
        )),
        (Some(outcome), _) | (_, Some(outcome)) => Ok(outcome),
        (None, None) => Err(
            "missing readable outcome: expected ACCEPTED, ACCEPTED_WITH_RECOMMENDATIONS, or BLOCKED"
                .to_owned(),
        ),
    }
}

fn parse_coordinates(structured: Option<&Value>) -> (String, Option<String>, Option<String>) {
    let parse_field = |label: &str| -> Result<Option<String>, String> {
        let Some(data) = structured else {
            return Ok(None);
        };
        let parse_val = |v: &Value| -> Result<Option<String>, String> {
            if v.is_null() {
                return Ok(None);
            }
            commit_of(Some(v))
                .map(Some)
                .ok_or_else(|| format!("unresolved {label} {v}"))
        };
        let reported = parse_val(&data[label])?;
        let assigned = parse_val(&data["assigned_range"][label])?;
        super::same_commit(label, reported.as_ref(), assigned.clone(), "assigned range")?;
        Ok(reported.into_iter().chain(assigned).max_by_key(String::len))
    };
    let head = parse_field("head");
    let base = parse_field("base");
    let mut err = head.as_ref().err().or(base.as_ref().err()).cloned();
    let head = head.ok().flatten().unwrap_or_else(|| {
        err.get_or_insert_with(|| "the reviewed commit is unavailable".to_owned());
        "unattributed".to_owned()
    });
    (head, base.ok().flatten(), err)
}

fn parse_findings(
    agent: &str,
    role: VerificationRole,
    outcome: RoleOutcome,
    structured: Option<&Value>,
) -> Result<(Vec<RoleFinding>, Vec<String>), String> {
    let mut scope_paths = extract_scope_paths(structured);
    let Some(list) = structured
        .and_then(|s| s.get("findings"))
        .and_then(Value::as_array)
    else {
        return Ok((Vec::new(), scope_paths));
    };
    let mut findings = Vec::with_capacity(list.len());
    for (idx, item) in list.iter().enumerate() {
        let finding = parse_one_finding(agent, role, outcome, idx, item)?;
        if let Some(p) = finding.path()
            && !scope_paths.iter().any(|s| s == p)
        {
            scope_paths.push(p.to_owned());
        }
        findings.push(finding);
    }
    Ok((findings, scope_paths))
}

fn parse_one_finding(
    agent: &str,
    role: VerificationRole,
    outcome: RoleOutcome,
    idx: usize,
    item: &Value,
) -> Result<RoleFinding, String> {
    let str_field = |key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .map(one_line)
            .filter(|s| !s.is_empty())
    };
    let id = str_field("id")
        .filter(|id| valid_role_finding_id(id))
        .unwrap_or_else(|| format!("{agent}:{}", idx + 1));
    let summary = [
        "summary",
        "title",
        "detail",
        "description",
        "issue",
        "message",
    ]
    .into_iter()
    .find_map(str_field)
    .or_else(|| item.as_str().map(one_line).filter(|s| !s.is_empty()))
    .ok_or_else(|| format!("finding {} has no summary or description", idx + 1))?;
    let location = str_field("location").or_else(|| {
        let path = str_field("path").or_else(|| str_field("file"))?;
        match item.get("line").and_then(Value::as_u64) {
            Some(line) if line > 0 => Some(format!("{path}:{line}")),
            _ => Some(path),
        }
    });
    let evidence = str_field("evidence").or_else(|| str_field("failure_scenario"));
    let blocking = item
        .get("blocking")
        .and_then(Value::as_bool)
        .unwrap_or(outcome == RoleOutcome::Blocked);
    Ok(RoleFinding {
        id,
        role,
        blocking,
        summary,
        location,
        evidence,
    })
}

fn validate_outcome_findings(
    outcome: RoleOutcome,
    findings: &[RoleFinding],
    unresolved: &[String],
) -> Result<(), String> {
    let has_blocking = findings.iter().any(|f| f.blocking);
    match outcome {
        RoleOutcome::Accepted | RoleOutcome::AcceptedWithRecommendations if has_blocking => {
            Err("an accepted outcome cannot list blocking findings; return BLOCKED".to_owned())
        }
        RoleOutcome::Blocked if !has_blocking && unresolved.is_empty() => {
            Err("BLOCKED requires at least one blocking finding or unresolved ID".to_owned())
        }
        _ => Ok(()),
    }
}

fn parse_resolutions(structured: Option<&Value>) -> (Vec<String>, Vec<String>) {
    let mut resolved = Vec::new();
    let mut unresolved = Vec::new();
    let Some(data) = structured else {
        return (resolved, unresolved);
    };
    let entries = data
        .get("resolved_findings")
        .or_else(|| data.get("resolutions"))
        .and_then(Value::as_array);
    for entry in entries.into_iter().flatten() {
        if let Some(id) = entry.as_str().filter(|s| valid_role_finding_id(s)) {
            resolved.push(id.to_owned());
            continue;
        }
        let Some(id) = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| valid_role_finding_id(s))
        else {
            continue;
        };
        let is_resolved = match entry.get("resolved").and_then(Value::as_bool) {
            Some(flag) => flag,
            None => match entry.get("status").and_then(Value::as_str) {
                Some(status) => matches!(
                    status.trim().to_ascii_lowercase().as_str(),
                    "resolved" | "fixed" | "withdrawn"
                ),
                None => true,
            },
        };
        if is_resolved {
            resolved.push(id.to_owned());
        } else {
            unresolved.push(id.to_owned());
        }
    }
    (resolved, unresolved)
}

fn extract_scope_paths(structured: Option<&Value>) -> Vec<String> {
    structured
        .and_then(|s| s.get("scope_paths"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(normalize_path)
        .filter(|p| !p.is_empty())
        .collect()
}

fn valid_role_finding_id(id: &str) -> bool {
    let trimmed = id.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 80
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.'))
}

fn one_line(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_path(raw: &str) -> String {
    raw.trim().trim_start_matches("./").to_owned()
}

/// Minimum number of verification roles required by `level`.
pub fn min_roles(level: ReviewLevel) -> usize {
    match level {
        ReviewLevel::None => 0,
        ReviewLevel::Standard => 1,
        ReviewLevel::Strict => 2,
    }
}

/// Whether `path` is a documentation/prose-only file (not code or pipeline prompts).
pub fn is_doc_path(path: &str) -> bool {
    let clean = normalize_path(path);
    if clean.is_empty()
        || clean.starts_with("pipelines/")
        || clean.starts_with("docs/examples/pipelines/")
    {
        return false;
    }
    let file_name = clean.rsplit('/').next().unwrap_or(&clean);
    if matches!(
        file_name,
        "LICENSE" | "NOTICE" | "THIRD-PARTY-NOTICES" | "AUTHORS" | "PATENTS"
    ) {
        return true;
    }
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    matches!(
        ext.as_deref(),
        Some("md" | "markdown" | "rst" | "adoc" | "txt" | "png" | "jpg" | "jpeg" | "gif" | "webp")
    )
}

/// True only when at least one path is present and every path is documentation-only.
pub fn is_docs_only<S: AsRef<str>>(changed_paths: &[S]) -> bool {
    !changed_paths.is_empty() && changed_paths.iter().all(|p| is_doc_path(p.as_ref()))
}

/// A selected verification role and the vendor/provider running it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleAssignment {
    pub role: VerificationRole,
    pub vendor: String,
}

/// Context for validating role selection on a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionCheck {
    pub level: ReviewLevel,
    pub touches_code: bool,
    pub multiple_vendors_available: bool,
}

/// Validate a set of verification role assignments against level minimums,
/// the code-reviewer rule, uniqueness, max 3 roles, and vendor diversity for strict.
pub fn validate_selection(
    assignments: &[RoleAssignment],
    check: SelectionCheck,
) -> Result<(), String> {
    if check.level == ReviewLevel::None {
        return Ok(());
    }
    if assignments.len() > MAX_VERIFICATION_ROLES {
        return Err(format!(
            "at most {MAX_VERIFICATION_ROLES} verification roles may run (got {})",
            assignments.len()
        ));
    }
    let mut seen_roles = BTreeSet::new();
    for entry in assignments {
        if !seen_roles.insert(entry.role) {
            return Err(format!(
                "duplicate verification role `{}`: at most one agent per role",
                entry.role
            ));
        }
    }
    let min = min_roles(check.level);
    if assignments.len() < min {
        return Err(format!(
            "review level `{}` requires at least {min} verification role(s), got {}",
            check.level,
            assignments.len()
        ));
    }
    if check.touches_code && !seen_roles.contains(&VerificationRole::CodeReviewer) {
        return Err(
            "changes touching code must include the `code_reviewer` verification role".to_owned(),
        );
    }
    if check.level == ReviewLevel::Strict && check.multiple_vendors_available {
        let vendors: BTreeSet<String> = assignments
            .iter()
            .map(|a| a.vendor.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
            .collect();
        if vendors.len() < 2 {
            return Err(
                "strict review requires at least 2 verification roles from different vendors when multiple vendors are available"
                    .to_owned(),
            );
        }
    }
    assert!(
        assignments.len() >= min && assignments.len() <= MAX_VERIFICATION_ROLES,
        "validated selection lies within role bounds"
    );
    Ok(())
}

/// Whether a fix diff changing `fix_changed_paths` materially touches `role`'s scope,
/// invalidating an earlier acceptance from that role.
pub fn fix_touches_role_scope<S: AsRef<str>>(
    role: VerificationRole,
    scope_paths: &[String],
    fix_changed_paths: &[S],
) -> bool {
    if fix_changed_paths.is_empty() {
        return false;
    }
    let matches_recorded = |path: &str| {
        scope_paths.iter().any(|scope| {
            let s = normalize_path(scope);
            !s.is_empty()
                && (path == s
                    || path.starts_with(&format!("{s}/"))
                    || s.starts_with(&format!("{path}/")))
        })
    };
    fix_changed_paths.iter().any(|raw| {
        let path = normalize_path(raw.as_ref());
        if path.is_empty() {
            return false;
        }
        if matches_recorded(&path) {
            return true;
        }
        match role {
            VerificationRole::CodeReviewer => !is_doc_path(&path),
            VerificationRole::Tester => is_test_or_surface_path(&path),
            VerificationRole::Qa => is_doc_or_contract_path(&path),
        }
    })
}

fn is_test_or_surface_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    let in_dir = [
        "tests/",
        "/tests/",
        "test/",
        "/test/",
        "e2e/",
        "/e2e/",
        "web/",
        "/web/",
        "ui/",
        "/ui/",
        "frontend/",
        "/frontend/",
        "cli/",
        "/cli/",
        "bin/",
        "/bin/",
        "routes/",
        "/routes/",
        "handlers/",
        "/handlers/",
    ]
    .iter()
    .any(|seg| lower.starts_with(seg.trim_start_matches('/')) || lower.contains(seg));
    let test_file = file.contains("_test.")
        || file.contains(".test.")
        || file.contains(".spec.")
        || file.starts_with("main.");
    in_dir || test_file
}

fn is_doc_or_contract_path(path: &str) -> bool {
    if is_doc_path(path) {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    file.contains("config")
        || file.contains("schema")
        || matches!(
            file,
            "pipeline.toml" | "cargo.toml" | "package.json" | "makefile"
        )
        || lower.starts_with("pipelines/")
        || lower.contains("/proto/")
}

/// One recorded role review outcome in the durable item/logical-stage ledger.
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
        #[serde(default)]
        findings: Vec<RoleFinding>,
        #[serde(default)]
        resolved_findings: Vec<String>,
        #[serde(default)]
        unresolved_findings: Vec<String>,
        #[serde(default)]
        scope_paths: Vec<String>,
    },
    Infra {
        reason: String,
    },
}

fn default_max_reviewed_heads() -> usize {
    DEFAULT_MAX_REVIEWED_HEADS
}

fn default_max_fix_cycles() -> usize {
    DEFAULT_MAX_FIX_CYCLES
}

fn default_max_reviewer_spawns() -> usize {
    DEFAULT_MAX_REVIEWER_SPAWNS
}

/// Durable item/logical-stage review budget and outcome history.
/// Shared across stage retries, respawned pipelines, replacement reviewers,
/// and daemon restarts so retries never get a fresh limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewBudgetLedger {
    #[serde(default = "default_max_reviewed_heads")]
    pub max_reviewed_heads: usize,
    #[serde(default = "default_max_fix_cycles")]
    pub max_fix_cycles: usize,
    #[serde(default = "default_max_reviewer_spawns")]
    pub max_reviewer_spawns: usize,
    /// Distinct committed heads that received at least one readable review verdict.
    #[serde(default)]
    pub reviewed_heads: Vec<String>,
    /// Fix/re-check batches started after the first reviewed head.
    #[serde(default)]
    pub fix_batches: usize,
    /// Distinct reviewer agent IDs spawned across all attempts and pipelines.
    #[serde(default)]
    pub spawned_reviewers: Vec<String>,
    /// Chronological review outcomes (both readable verdicts and infra outcomes).
    #[serde(default)]
    pub records: Vec<RoleReviewRecord>,
    /// True once a draft PR was delivered at budget exhaustion (blocks auto re-entry).
    #[serde(default)]
    pub draft_delivered: bool,
}

impl Default for ReviewBudgetLedger {
    fn default() -> Self {
        Self {
            max_reviewed_heads: DEFAULT_MAX_REVIEWED_HEADS,
            max_fix_cycles: DEFAULT_MAX_FIX_CYCLES,
            max_reviewer_spawns: DEFAULT_MAX_REVIEWER_SPAWNS,
            reviewed_heads: Vec::new(),
            fix_batches: 0,
            spawned_reviewers: Vec::new(),
            records: Vec::new(),
            draft_delivered: false,
        }
    }
}

impl ReviewBudgetLedger {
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
        self.record_spawn(&record.agent);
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
        if let Some(existing) = self.records.iter_mut().find(|r| {
            r.agent == record.agent && same_opt_commit(r.head.as_deref(), record.head.as_deref())
        }) {
            if *existing == record {
                return false;
            }
            *existing = record;
            return true;
        }
        self.records.push(record);
        true
    }

    /// Effective cap on distinct reviewed heads (`min(max_reviewed_heads, 1 + max_fix_cycles)`).
    pub fn head_cap(&self) -> usize {
        self.max_reviewed_heads
            .min(self.max_fix_cycles.saturating_add(1))
            .max(1)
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
        self.reviewed_heads.len() < self.head_cap()
    }

    /// Whether the persistent review budget has no room for any further new head.
    pub fn is_exhausted(&self) -> bool {
        self.draft_delivered || self.reviewed_heads.len() >= self.head_cap()
    }

    /// Whether the total reviewer spawn cap has been reached.
    pub fn spawns_exhausted(&self) -> bool {
        self.spawned_reviewers.len() >= self.max_reviewer_spawns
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

    /// First infrastructure failure reason recorded, if any.
    pub fn first_infra_reason(&self) -> Option<&str> {
        self.records.iter().find_map(|r| match &r.kind {
            RoleRecordKind::Infra { reason } => Some(reason.as_str()),
            RoleRecordKind::Verdict { .. } => None,
        })
    }

    pub fn mark_draft_delivered(&mut self) {
        self.draft_delivered = true;
    }
}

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

/// Summary of role-based verification state at a branch `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleEvaluation {
    pub reviewed_heads: usize,
    pub exhausted: bool,
    pub role_states: BTreeMap<VerificationRole, RoleStatus>,
    /// Roles that must run/re-check before `head` can pass (blocking + scope-invalidated).
    pub roles_needing_recheck: BTreeSet<VerificationRole>,
    pub open_blockers: BTreeMap<String, RoleFinding>,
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
    mut is_ancestor: A,
    changed_paths_between: D,
) -> Result<RoleEvaluation, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
    D: FnMut(&str, &str) -> Result<Vec<String>, String>,
{
    assert!(!head.is_empty(), "evaluation requires a head commit");
    let mut folded = fold_records(&ledger.records, head, &mut is_ancestor)?;
    let roles_needing_recheck =
        invalidate_accepted_scopes(&mut folded.role_states, head, changed_paths_between)?;
    let assignments: Vec<RoleAssignment> = folded
        .role_states
        .keys()
        .map(|role| RoleAssignment {
            role: *role,
            vendor: folded.role_vendors.get(role).cloned().unwrap_or_default(),
        })
        .collect();
    let selection_error = validate_selection(&assignments, selection_check).err();
    let exhausted = ledger.is_exhausted();
    let infra_only = folded.has_infra && folded.open_blockers.is_empty() && !folded.has_readable;
    let passed = selection_error.is_none()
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
    open_blockers: BTreeMap<String, RoleFinding>,
    recommendations: Vec<RoleFinding>,
    has_infra: bool,
    has_readable: bool,
}

fn fold_records<A>(
    records: &[RoleReviewRecord],
    head: &str,
    is_ancestor: &mut A,
) -> Result<FoldedRecords, String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    let mut out = FoldedRecords::default();
    let mut origins: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for record in records {
        match &record.kind {
            RoleRecordKind::Infra { .. } => out.has_infra = true,
            RoleRecordKind::Verdict {
                outcome,
                findings,
                resolved_findings,
                unresolved_findings,
                scope_paths,
            } => {
                let Some(commit) = record.head.as_deref() else {
                    out.has_infra = true;
                    continue;
                };
                if !is_ancestor(commit, head)? {
                    continue;
                }
                out.has_readable = true;
                let Some(role) = record.role else {
                    out.has_infra = true;
                    continue;
                };
                out.role_vendors.insert(role, record.vendor.clone());
                fold_role_findings(
                    findings,
                    commit,
                    &mut out.open_blockers,
                    &mut origins,
                    &mut out.recommendations,
                );
                fold_role_resolutions(
                    resolved_findings,
                    unresolved_findings,
                    commit,
                    &mut out.open_blockers,
                    &origins,
                    is_ancestor,
                )?;
                let has_open = out.open_blockers.values().any(|f| f.role == role);
                let status = if outcome.is_accepted() && !has_open {
                    RoleStatus::Accepted {
                        head: commit.to_owned(),
                        scope_paths: scope_paths.clone(),
                    }
                } else {
                    RoleStatus::Blocked {
                        head: commit.to_owned(),
                    }
                };
                out.role_states.insert(role, status);
            }
        }
    }
    Ok(out)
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
    open_blockers: &mut BTreeMap<String, RoleFinding>,
    blocker_origins: &mut BTreeMap<String, Vec<String>>,
    recommendations: &mut Vec<RoleFinding>,
) {
    for finding in findings {
        if finding.blocking {
            open_blockers.insert(finding.id.clone(), finding.clone());
            blocker_origins
                .entry(finding.id.clone())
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
    resolved_findings: &[String],
    unresolved_findings: &[String],
    commit: &str,
    open_blockers: &mut BTreeMap<String, RoleFinding>,
    blocker_origins: &BTreeMap<String, Vec<String>>,
    is_ancestor: &mut A,
) -> Result<(), String>
where
    A: FnMut(&str, &str) -> Result<bool, String>,
{
    for id in resolved_findings {
        if unresolved_findings.iter().any(|u| u == id) {
            continue;
        }
        let Some(origins) = blocker_origins.get(id) else {
            continue;
        };
        let mut covers_all = !origins.is_empty();
        for origin in origins {
            if same_commit_id(origin, commit) || !is_ancestor(origin, commit)? {
                covers_all = false;
                break;
            }
        }
        if covers_all {
            open_blockers.remove(id);
        }
    }
    Ok(())
}

fn same_commit_id(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    !a.is_empty() && !b.is_empty() && (a.starts_with(&b) || b.starts_with(&a))
}

fn same_opt_commit(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same_commit_id(a, b),
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const H1: &str = "1111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222";
    const H3: &str = "3333333333333333333333333333333333333333";
    const H4: &str = "4444444444444444444444444444444444444444";

    fn linear_ancestor(a: &str, b: &str) -> Result<bool, String> {
        let order = [H1, H2, H3, H4];
        let pos = |h: &str| order.iter().position(|c| same_commit_id(c, h));
        Ok(match (pos(a), pos(b)) {
            (Some(i), Some(j)) => i <= j,
            _ => false,
        })
    }

    fn verdict_record(
        (agent, role, vendor): (&str, VerificationRole, &str),
        head: &str,
        outcome: RoleOutcome,
        findings: Vec<RoleFinding>,
        resolved: Vec<&str>,
        scope_paths: Vec<&str>,
    ) -> RoleReviewRecord {
        RoleReviewRecord {
            agent: agent.into(),
            stage_run: "stg_1".into(),
            role: Some(role),
            model: format!("{vendor}/model"),
            vendor: vendor.into(),
            head: Some(head.into()),
            base: None,
            kind: RoleRecordKind::Verdict {
                outcome,
                findings,
                resolved_findings: resolved.into_iter().map(str::to_owned).collect(),
                unresolved_findings: Vec::new(),
                scope_paths: scope_paths.into_iter().map(str::to_owned).collect(),
            },
        }
    }

    fn finding(id: &str, role: VerificationRole, blocking: bool, loc: &str) -> RoleFinding {
        RoleFinding {
            id: id.into(),
            role,
            blocking,
            summary: format!("issue {id}"),
            location: Some(loc.into()),
            evidence: Some("repro".into()),
        }
    }

    #[test]
    fn role_selection_honours_level_minimums_vendor_diversity_and_code_reviewer_rule() {
        let cr_a = RoleAssignment {
            role: VerificationRole::CodeReviewer,
            vendor: "claude-code".into(),
        };
        let tester_a = RoleAssignment {
            role: VerificationRole::Tester,
            vendor: "claude-code".into(),
        };
        let tester_b = RoleAssignment {
            role: VerificationRole::Tester,
            vendor: "codex".into(),
        };
        let qa_a = RoleAssignment {
            role: VerificationRole::Qa,
            vendor: "claude-code".into(),
        };

        // none = 0
        assert!(
            validate_selection(
                &[],
                SelectionCheck {
                    level: ReviewLevel::None,
                    touches_code: true,
                    multiple_vendors_available: true,
                },
            )
            .is_ok()
        );

        // standard + code: needs >= 1 and must include code_reviewer
        assert!(
            validate_selection(
                std::slice::from_ref(&qa_a),
                SelectionCheck {
                    level: ReviewLevel::Standard,
                    touches_code: true,
                    multiple_vendors_available: true,
                },
            )
            .is_err()
        );
        assert!(
            validate_selection(
                std::slice::from_ref(&cr_a),
                SelectionCheck {
                    level: ReviewLevel::Standard,
                    touches_code: true,
                    multiple_vendors_available: true,
                },
            )
            .is_ok()
        );

        // standard + docs-only: QA alone is allowed
        assert!(is_docs_only(&["docs/configuration.md", "README.md"]));
        assert!(!is_docs_only(&["docs/configuration.md", "src/lib.rs"]));
        assert!(
            validate_selection(
                std::slice::from_ref(&qa_a),
                SelectionCheck {
                    level: ReviewLevel::Standard,
                    touches_code: false,
                    multiple_vendors_available: true,
                },
            )
            .is_ok()
        );

        // strict: needs >= 2 roles from different vendors where available
        assert!(
            validate_selection(
                std::slice::from_ref(&cr_a),
                SelectionCheck {
                    level: ReviewLevel::Strict,
                    touches_code: true,
                    multiple_vendors_available: true,
                },
            )
            .is_err()
        );
        assert!(
            validate_selection(
                &[cr_a.clone(), tester_a.clone()],
                SelectionCheck {
                    level: ReviewLevel::Strict,
                    touches_code: true,
                    multiple_vendors_available: true,
                },
            )
            .is_err()
        );
        assert!(
            validate_selection(
                &[cr_a.clone(), tester_a.clone()],
                SelectionCheck {
                    level: ReviewLevel::Strict,
                    touches_code: true,
                    multiple_vendors_available: false,
                },
            )
            .is_ok()
        );
        assert!(
            validate_selection(
                &[cr_a.clone(), tester_b.clone()],
                SelectionCheck {
                    level: ReviewLevel::Strict,
                    touches_code: true,
                    multiple_vendors_available: true,
                },
            )
            .is_ok()
        );

        // duplicate role rejected
        assert!(
            validate_selection(
                &[cr_a.clone(), cr_a],
                SelectionCheck {
                    level: ReviewLevel::Standard,
                    touches_code: true,
                    multiple_vendors_available: false,
                },
            )
            .is_err()
        );
    }

    #[test]
    fn recommendations_never_trigger_a_fix_cycle() {
        let data = json!({
            "role": "code_reviewer",
            "outcome": "ACCEPTED_WITH_RECOMMENDATIONS",
            "head": H1,
            "findings": [
                {"id": "CR-1", "summary": "prefer a helper function", "location": "src/lib.rs:12"}
            ]
        });
        let verdict = RoleVerdict::parse(
            "agt_cr",
            "Looks good.\nVERDICT: ACCEPTED_WITH_RECOMMENDATIONS",
            Some(&data),
        )
        .unwrap();
        assert_eq!(verdict.outcome, RoleOutcome::AcceptedWithRecommendations);
        assert!(!verdict.findings[0].blocking);
        assert!(verdict.to_verdict().pass);

        let mut ledger = ReviewBudgetLedger::default();
        ledger.record_outcome(verdict_record(
            ("agt_cr", VerificationRole::CodeReviewer, "claude-code"),
            H1,
            RoleOutcome::AcceptedWithRecommendations,
            verdict.findings,
            vec![],
            vec![],
        ));
        let eval = evaluate_role_rounds(
            &ledger,
            H1,
            SelectionCheck {
                level: ReviewLevel::Standard,
                touches_code: true,
                multiple_vendors_available: false,
            },
            linear_ancestor,
            |_, _| Ok(vec![]),
        )
        .unwrap();
        assert!(eval.passed);
        assert!(eval.open_blockers.is_empty());
        assert!(eval.roles_needing_recheck.is_empty());
        assert_eq!(eval.recommendations.len(), 1);
    }

    #[test]
    fn only_blocking_roles_recheck_when_fix_stays_outside_accepted_scopes() {
        let mut ledger = ReviewBudgetLedger::default();
        ledger.record_outcome(verdict_record(
            ("agt_cr", VerificationRole::CodeReviewer, "claude-code"),
            H1,
            RoleOutcome::Blocked,
            vec![finding(
                "CR-1",
                VerificationRole::CodeReviewer,
                true,
                "src/internal.rs:40",
            )],
            vec![],
            vec![],
        ));
        ledger.record_outcome(verdict_record(
            ("agt_qa", VerificationRole::Qa, "codex"),
            H1,
            RoleOutcome::Accepted,
            vec![],
            vec![],
            vec!["docs/guide.md"],
        ));
        ledger.record_outcome(verdict_record(
            ("agt_t", VerificationRole::Tester, "codex"),
            H1,
            RoleOutcome::Accepted,
            vec![],
            vec![],
            vec!["tests/e2e.rs"],
        ));

        // Lead commits H2 fixing only src/internal.rs (does not touch docs or tests).
        let before_recheck = evaluate_role_rounds(
            &ledger,
            H2,
            SelectionCheck {
                level: ReviewLevel::Strict,
                touches_code: true,
                multiple_vendors_available: true,
            },
            linear_ancestor,
            |_, _| Ok(vec!["src/internal.rs".into()]),
        )
        .unwrap();
        assert!(!before_recheck.passed);
        assert_eq!(
            before_recheck.roles_needing_recheck,
            BTreeSet::from([VerificationRole::CodeReviewer])
        );

        // Only CodeReviewer re-checks on H2 and resolves CR-1.
        ledger.record_outcome(verdict_record(
            ("agt_cr", VerificationRole::CodeReviewer, "claude-code"),
            H2,
            RoleOutcome::Accepted,
            vec![],
            vec!["CR-1"],
            vec![],
        ));
        let after_recheck = evaluate_role_rounds(
            &ledger,
            H2,
            SelectionCheck {
                level: ReviewLevel::Strict,
                touches_code: true,
                multiple_vendors_available: true,
            },
            linear_ancestor,
            |_, _| Ok(vec!["src/internal.rs".into()]),
        )
        .unwrap();
        assert!(after_recheck.passed);
        assert!(after_recheck.roles_needing_recheck.is_empty());
        assert!(after_recheck.open_blockers.is_empty());
    }

    #[test]
    fn acceptance_is_invalidated_when_fix_touches_accepted_role_scope() {
        let mut ledger = ReviewBudgetLedger::default();
        // CodeReviewer accepted H1, QA blocked on H1.
        ledger.record_outcome(verdict_record(
            ("agt_cr", VerificationRole::CodeReviewer, "claude-code"),
            H1,
            RoleOutcome::Accepted,
            vec![],
            vec![],
            vec![],
        ));
        ledger.record_outcome(verdict_record(
            ("agt_qa", VerificationRole::Qa, "codex"),
            H1,
            RoleOutcome::Blocked,
            vec![finding(
                "QA-1",
                VerificationRole::Qa,
                true,
                "docs/configuration.md:10",
            )],
            vec![],
            vec!["docs/configuration.md"],
        ));
        ledger.record_outcome(verdict_record(
            ("agt_t", VerificationRole::Tester, "codex"),
            H1,
            RoleOutcome::Accepted,
            vec![],
            vec![],
            vec!["tests/smoke.rs"],
        ));

        // Fix H2 edits code AND tests/smoke.rs, materially touching CodeReviewer & Tester scopes.
        ledger.record_outcome(verdict_record(
            ("agt_qa", VerificationRole::Qa, "codex"),
            H2,
            RoleOutcome::Accepted,
            vec![],
            vec!["QA-1"],
            vec!["docs/configuration.md"],
        ));
        let eval = evaluate_role_rounds(
            &ledger,
            H2,
            SelectionCheck {
                level: ReviewLevel::Strict,
                touches_code: true,
                multiple_vendors_available: true,
            },
            linear_ancestor,
            |_, _| Ok(vec!["src/engine.rs".into(), "tests/smoke.rs".into()]),
        )
        .unwrap();
        assert!(!eval.passed);
        assert_eq!(
            eval.roles_needing_recheck,
            BTreeSet::from([VerificationRole::CodeReviewer, VerificationRole::Tester])
        );
        assert!(matches!(
            eval.role_states[&VerificationRole::CodeReviewer],
            RoleStatus::Invalidated { .. }
        ));
        assert!(matches!(
            eval.role_states[&VerificationRole::Tester],
            RoleStatus::Invalidated { .. }
        ));
    }

    #[test]
    fn persistent_budget_caps_at_three_reviewed_heads_and_infra_spends_no_head() {
        let mut ledger = ReviewBudgetLedger::default();
        // Infra failure spends spawn count, NOT a reviewed head.
        ledger.record_outcome(RoleReviewRecord {
            agent: "agt_infra".into(),
            stage_run: "stg_1".into(),
            role: Some(VerificationRole::CodeReviewer),
            model: "codex/model".into(),
            vendor: "codex".into(),
            head: Some(H1.into()),
            base: None,
            kind: RoleRecordKind::Infra {
                reason: "crashed".into(),
            },
        });
        assert_eq!(ledger.reviewed_heads.len(), 0);
        assert_eq!(ledger.spawned_reviewers.len(), 1);
        assert!(ledger.has_only_infra());

        for (agent, head) in [("agt_1", H1), ("agt_2", H2), ("agt_3", H3)] {
            assert!(ledger.can_review_head(head));
            ledger.record_outcome(verdict_record(
                (agent, VerificationRole::CodeReviewer, "claude-code"),
                head,
                RoleOutcome::Blocked,
                vec![finding(
                    "CR-1",
                    VerificationRole::CodeReviewer,
                    true,
                    "src/a.rs:1",
                )],
                vec![],
                vec![],
            ));
        }
        assert_eq!(ledger.reviewed_heads.len(), 3);
        assert_eq!(ledger.fix_batches, 2);
        assert!(ledger.is_exhausted());
        assert!(!ledger.can_review_head(H4));
        assert!(!ledger.has_only_infra());
    }
}
