//! Role-based adaptive verification: roles, outcomes, selection rules,
//! scope-aware re-check invalidation, and durable item review budgets.

mod carried;
mod evaluate;
mod ledger;
mod refusal;
#[cfg(test)]
mod result_tests;
mod selection;
#[cfg(test)]
mod tests;
mod text;
pub use carried::{
    CARRIED_SCOPE_NOTE, CarriedScope, FOLLOW_UP_CATEGORIES, always_blocks, may_follow_up,
};
pub use evaluate::{RoleEvaluation, RoleStatus, evaluate_role_rounds};
pub use ledger::{AcceptedThenInfra, ReviewBudgetLedger, RoleRecordKind, RoleReviewRecord};
pub use refusal::refusal_reason;
pub use selection::{
    RoleAssignment, SelectionCheck, fix_touches_role_scope, is_doc_path, is_docs_only, min_roles,
    validate_selection,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use text::claims_blocker;

use super::{ReviewFinding, Verdict, commit_of};

/// Opens the refusal of a role result that states no outcome at all: the
/// reviewer gave no record, which it is asked once more for.
pub const NO_OUTCOME: &str = "missing readable outcome";

/// At most three verification roles run in parallel on a committed head.
pub const MAX_VERIFICATION_ROLES: usize = 3;

/// Default hard cap on distinct reviewed heads (1 full review + 2 fix cycles).
pub const DEFAULT_MAX_REVIEWED_HEADS: usize = DEFAULT_MAX_FIX_CYCLES + 1;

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

    /// Reads a role name, also when quoted, emphasised or followed by a description
    /// such as `code reviewer (logic, security)`.
    pub fn parse(raw: &str) -> Option<Self> {
        fn unquoted(text: &str) -> &str {
            text.trim().trim_matches(['`', '*', '"', '\'']).trim()
        }
        let cleaned = unquoted(raw);
        Self::parse_name(cleaned).or_else(|| {
            let name = cleaned.split(['(', ',', ';', '\u{2014}']).next()?;
            Self::parse_name(unquoted(name))
        })
    }

    fn parse_name(raw: &str) -> Option<Self> {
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

    /// The role a result is bound to: the one [`RoleVerdict::parse`] resolves, else (when
    /// its labels conflict) its known assigned role, so a correction can still repair it.
    pub fn of_result(structured: Option<&Value>) -> Option<Self> {
        let assigned = || {
            structured?
                .get("assigned_role")?
                .as_str()
                .and_then(Self::parse)
        };
        parse_role(structured).ok().or_else(assigned)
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
            "ACCEPTED" | "PASS" => Some(Self::Accepted),
            "ACCEPTED_WITH_RECOMMENDATIONS" => Some(Self::AcceptedWithRecommendations),
            "BLOCKED" | "FAIL" => Some(Self::Blocked),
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
    /// The reviewer's `category`; the carried scope frees only a [`may_follow_up`] one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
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
    /// A `path:line:column` or `path:start-end` location gives its path.
    pub fn path(&self) -> Option<&str> {
        self.path_and_line().0
    }

    /// Repository-relative path and first line of `path[:line[-end]][:column]`.
    pub fn path_and_line(&self) -> (Option<&str>, Option<u32>) {
        let Some(loc) = self.location.as_deref().map(str::trim) else {
            return (None, None);
        };
        let mut path = loc;
        let mut line = None;
        for _ in 0..2 {
            let Some((prefix, suffix)) = path.rsplit_once(':').filter(|(_, suffix)| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit() || b == b'-')
            }) else {
                break;
            };
            path = prefix;
            line = Some(suffix);
        }
        assert!(path.len() <= loc.len(), "a path is part of its location");
        assert!(
            line.is_none() || path.len() < loc.len(),
            "a line was cut off"
        );
        let path = path.strip_prefix("./").unwrap_or(path);
        if path.is_empty() {
            return (None, None);
        }
        let line = line.and_then(|suffix| suffix.split('-').next()?.parse().ok());
        (Some(path), line)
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
    /// or contradictory outputs. Unreadable blocker claims keep the review owed.
    /// An accepted outcome that lists structured blockers counts as BLOCKED.
    pub fn parse(agent: &str, summary: &str, structured: Option<&Value>) -> Result<Self, String> {
        assert!(!agent.is_empty(), "a reviewer agent has an id");
        if let Some(reason) = super::unable_to_run(summary, structured) {
            return Err(format!("reviewer reported unable: {reason}"));
        }
        let role = parse_role(structured)?;
        let stated = parse_outcome(summary, structured)?;
        let (head, base, coverage_error) = parse_coordinates(structured);
        let (findings, scope_paths) = parse_findings(agent, role, stated, structured)?;
        let (resolved_findings, unresolved_findings) = parse_resolutions(structured)?;
        let outcome = settle_outcome(stated, &findings, &unresolved_findings)?;
        // Only an acceptance is held to its text: a blocking outcome stands as stated.
        if outcome.is_accepted() {
            if claims_blocker(summary, structured) {
                return Err("the review claims a blocker alongside an acceptance".into());
            }
            let settled = text::Settled {
                role,
                stated,
                head: coverage_error.is_none().then_some(head.as_str()),
                base: base.as_deref(),
                resolved: &resolved_findings,
                unresolved: &unresolved_findings,
            };
            text::records_agree(summary, &settled)?;
        }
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

/// The reviewer's role: the first verification role it names in top-level `role`,
/// a nested `review.role` or `verification_role`, else its assigned role. An assigned
/// role must be known and agree with the named one. With neither (or only the generic
/// `reviewer`) it is the code review, which every code change has.
fn parse_role(structured: Option<&Value>) -> Result<VerificationRole, String> {
    let label = |path: &[&str]| {
        let found = path
            .iter()
            .try_fold(structured?, |data, key| data.get(*key))?;
        let raw = found.as_str()?.trim();
        (!raw.is_empty() && !raw.eq_ignore_ascii_case("reviewer")).then_some(raw)
    };
    let named = [&["role"][..], &["review", "role"], &["verification_role"]]
        .into_iter()
        .find_map(|path| label(path).and_then(VerificationRole::parse));
    let assigned = match label(&["assigned_role"]) {
        Some(raw) => Some(
            VerificationRole::parse(raw)
                .ok_or_else(|| format!("unknown assigned verification role `{raw}`"))?,
        ),
        None => None,
    };
    if let (Some(named), Some(assigned)) = (named, assigned)
        && named != assigned
    {
        return Err(format!(
            "reported role {named} differs from assigned role {assigned}"
        ));
    }
    Ok(named.or(assigned).unwrap_or(VerificationRole::CodeReviewer))
}

/// The outcome a result states: its final top-level `VERDICT:` line and its structured
/// `outcome`/`verdict`, which must agree. An acceptance must also agree with every other
/// verdict line its summary holds, each readable.
fn parse_outcome(summary: &str, structured: Option<&Value>) -> Result<RoleOutcome, String> {
    let said = text::verdicts(summary);
    let from_data = RoleOutcome::from_structured(structured);
    for key in ["outcome", "verdict"] {
        if let Some(raw) = structured.and_then(|s| s.get(key)) {
            let word = raw.as_str().and_then(RoleOutcome::parse_word);
            if word.is_none() || word != from_data {
                return Err(format!("invalid or conflicting structured {key}"));
            }
        }
    }
    let outcome = match (said.last, from_data) {
        (Some(a), Some(b)) if a != b => {
            return Err(format!(
                "verdict line `{a}` disagrees with structured outcome `{b}`"
            ));
        }
        (Some(outcome), _) | (_, Some(outcome)) => outcome,
        (None, None) => {
            return Err(format!(
                "{NO_OUTCOME}: expected ACCEPTED, ACCEPTED_WITH_RECOMMENDATIONS, or BLOCKED"
            ));
        }
    };
    // No example or explanation beside a blocking outcome unblocks it.
    if !outcome.is_accepted() {
        return Ok(outcome);
    }
    if let Some(why) = said.unreadable {
        return Err(why);
    }
    text::lines_agree(&said.lines, outcome)?;
    // An example verdict that disagrees leaves the acceptance ambiguous: it is restated.
    text::lines_agree(&said.anywhere, outcome)?;
    Ok(outcome)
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
        return Err("include a findings array, empty for zero findings".into());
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
    let blocking = match item.get("blocking") {
        None => outcome == RoleOutcome::Blocked,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| format!("finding {id} needs a boolean blocking flag"))?,
    };
    Ok(RoleFinding {
        id,
        role,
        blocking,
        summary,
        location,
        evidence,
        category: str_field("category"),
    })
}

/// The outcome that counts: an accepted outcome with a blocking finding or an
/// unresolved ID counts as BLOCKED so its findings get fixed.
fn settle_outcome(
    stated: RoleOutcome,
    findings: &[RoleFinding],
    unresolved: &[String],
) -> Result<RoleOutcome, String> {
    let blocks = findings.iter().any(|f| f.blocking) || !unresolved.is_empty();
    match stated {
        RoleOutcome::Accepted | RoleOutcome::AcceptedWithRecommendations if blocks => {
            Ok(RoleOutcome::Blocked)
        }
        RoleOutcome::Blocked if !blocks => {
            Err("BLOCKED requires at least one blocking finding or unresolved ID".to_owned())
        }
        _ => Ok(stated),
    }
}

fn parse_resolutions(structured: Option<&Value>) -> Result<(Vec<String>, Vec<String>), String> {
    let mut resolved = Vec::new();
    let mut unresolved = Vec::new();
    let Some(data) = structured else {
        return Ok((resolved, unresolved));
    };
    let (entries, listed_resolved) = match (data.get("resolved_findings"), data.get("resolutions"))
    {
        (Some(entries), _) => (entries, true),
        (None, Some(entries)) => (entries, false),
        (None, None) => return Ok((resolved, unresolved)),
    };
    for entry in entries.as_array().ok_or("resolutions must be an array")? {
        let (id, is_resolved) = parse_resolution(entry, listed_resolved)?;
        if is_resolved {
            resolved.push(id);
        } else {
            unresolved.push(id);
        }
    }
    assert!(
        resolved
            .iter()
            .chain(&unresolved)
            .all(|id| valid_role_finding_id(id)),
        "every resolution names a valid finding ID"
    );
    Ok((resolved, unresolved))
}

/// One resolution's finding ID and whether it is resolved. An entry listed under
/// `resolved_findings` is resolved unless it says otherwise.
fn parse_resolution(entry: &Value, listed_resolved: bool) -> Result<(String, bool), String> {
    if let Some(text) = entry.as_str() {
        let id = stated_id(text).ok_or_else(|| {
            format!(
                "resolution {:?} must be a finding ID, `<ID>: <evidence>`, or an object with `id`",
                one_line(text)
            )
        })?;
        return Ok((id.to_owned(), true));
    }
    let Some(id) = entry
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| valid_role_finding_id(s))
    else {
        return Err("resolution must name a finding ID".into());
    };
    let resolved = match entry.get("resolved") {
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => {
            return Err(format!(
                "resolution for {id} must give `resolved` as true or false"
            ));
        }
        None => None,
    };
    let status = match entry.get("status") {
        Some(Value::String(word)) => Some(matches!(
            word.trim().to_ascii_lowercase().as_str(),
            "resolved" | "fixed" | "withdrawn"
        )),
        Some(_) => {
            return Err(format!(
                "resolution for {id} must give `status` as a string"
            ));
        }
        None => None,
    };
    let is_resolved = match (resolved, status) {
        (Some(false), _) | (_, Some(false)) => false,
        (Some(true), _) | (_, Some(true)) => true,
        (None, None) if listed_resolved => true,
        (None, None) => return Err(format!("resolution for {id} must state resolved or not")),
    };
    Ok((id.to_owned(), is_resolved))
}

/// The finding ID a string resolution names: the whole string, or the ID
/// opening `<ID>: <evidence>`, as reviewers write a resolution with its reason.
fn stated_id(text: &str) -> Option<&str> {
    let text = text.trim();
    if valid_role_finding_id(text) {
        return Some(text);
    }
    let (id, evidence) = text.split_once(": ")?;
    let id = id.trim();
    (valid_role_finding_id(id) && !evidence.trim().is_empty()).then_some(id)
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

fn same_commit_id(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    !a.is_empty() && !b.is_empty() && (a.starts_with(&b) || b.starts_with(&a))
}
