//! Verification roles (`[review] strategy = "roles"`): what each role
//! returns, which roles a change needs and which must re-check a fix.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::{ReviewFinding, Verdict, describe, explicit, one_line};

/// What a role's summary must end with, as Archon asks for it again.
pub const ROLE_ENDING: &str = "the final non-empty line must be exactly VERDICT: ACCEPTED, \
VERDICT: ACCEPTED_WITH_RECOMMENDATIONS or VERDICT: BLOCKED";

/// Most roles one review runs, one agent each per head.
pub const MAX_ROLES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// Logic, correctness, security, concurrency and regressions.
    Code,
    /// Runs and exercises the behaviour: edge cases and failure modes.
    Tester,
    /// The result against the original request, repository docs and conventions.
    Qa,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Tester => "tester",
            Self::Qa => "qa",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let word = text.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match word.as_str() {
            "code" | "code_reviewer" | "reviewer" => Some(Self::Code),
            "tester" | "test" => Some(Self::Tester),
            "qa" => Some(Self::Qa),
            _ => None,
        }
    }

    /// Whether a change to `path` can alter what this role accepted: docs
    /// never change the code reviewer's or the tester's judgement.
    fn weighs(self, path: &str) -> bool {
        self == Self::Qa || !is_docs(path)
    }
}

/// What a role returns on its summary's final non-empty line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Accepted,
    AcceptedWithRecommendations,
    Blocked,
}

/// The role outcome `summary` ends with; `None` when it states none.
pub fn outcome(summary: &str) -> Option<Outcome> {
    match summary.trim_end().lines().next_back().map(str::trim)? {
        "VERDICT: ACCEPTED" => Some(Outcome::Accepted),
        "VERDICT: ACCEPTED_WITH_RECOMMENDATIONS" => Some(Outcome::AcceptedWithRecommendations),
        "VERDICT: BLOCKED" => Some(Outcome::Blocked),
        _ => None,
    }
}

/// Whether `path` is documentation, which no build or test reads.
pub fn is_docs(path: &str) -> bool {
    let path = path.trim().trim_start_matches("./");
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    let prose = [".md", ".markdown", ".rst", ".adoc", ".txt"]
        .iter()
        .any(|ext| name.ends_with(ext));
    let notice = ["license", "changelog", "readme", "notice"]
        .iter()
        .any(|stem| name.starts_with(stem));
    prose || notice || lower.starts_with("docs/")
}

/// Whether a change of `paths` touches code, so its review needs a code reviewer.
pub fn touches_code<'a>(paths: impl IntoIterator<Item = &'a str>) -> bool {
    paths.into_iter().any(|path| !is_docs(path))
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    let found = value.get(key)?.as_str()?.trim();
    (!found.is_empty()).then_some(found)
}

/// A blocker names where it is (`path` and `line`) or how it shows (`evidence`).
fn located(finding: &Value) -> bool {
    let at = text(finding, "path").is_some() && finding["line"].as_u64().is_some_and(|n| n > 0);
    at || text(finding, "evidence").is_some()
}

/// The finding `value` lists, blocking only under a BLOCKED outcome, when it
/// says it blocks (or leaves it unsaid) and is located; `None` when unreadable.
fn finding(value: &Value, blocked: bool) -> Option<ReviewFinding> {
    let said = value.get("blocking").and_then(Value::as_bool);
    describe(value)?;
    let mut finding = ReviewFinding::from_value(value);
    finding.blocking = blocked && said != Some(false) && located(value);
    if let Some(evidence) = text(value, "evidence").filter(|_| finding.blocking) {
        finding.description = one_line(&format!("{} — evidence: {evidence}", finding.description));
    }
    Some(finding)
}

/// The finding IDs a re-check resolved at `head`: each entry names its `id`
/// and the `evidence` it rests on, and states no other head nor `resolved: false`.
fn resolutions(data: Option<&Value>, head: &str) -> Vec<String> {
    let entries = data.and_then(|s| s["resolved_findings"].as_array());
    entries
        .into_iter()
        .flatten()
        .filter(|entry| text(entry, "evidence").is_some())
        .filter(|entry| entry.get("resolved").and_then(Value::as_bool) != Some(false))
        .filter(|entry| {
            text(entry, "head").is_none_or(|at| {
                let at = at.to_ascii_lowercase();
                head.starts_with(&at) || at.starts_with(head)
            })
        })
        .filter_map(|entry| text(entry, "id").map(str::to_owned))
        .collect()
}

/// The repository paths a role's acceptance rests on, as it listed them.
fn scope(data: Option<&Value>) -> Vec<String> {
    let listed = data.and_then(|s| s["scope"].as_array());
    let paths = listed.into_iter().flatten().filter_map(Value::as_str);
    paths
        .map(|p| p.trim().trim_start_matches("./").to_owned())
        .filter(|p| !p.is_empty())
        .collect()
}

/// A role's verdict: its `outcome`, its role and scope, and its findings,
/// read on `head` from `base`. `Err` says what the role must repair.
pub(super) fn verdict(
    outcome: Outcome,
    data: Option<&Value>,
    (head, base): (String, Option<String>),
) -> Result<Verdict, String> {
    assert!(!head.is_empty(), "a verdict names its head");
    let role = data
        .and_then(|d| text(d, "role"))
        .and_then(Role::parse)
        .ok_or("name your role in `structured.role`: code, tester or qa")?;
    let blocked = outcome == Outcome::Blocked;
    let list = data.and_then(|s| s.get("findings")?.as_array());
    let findings: Vec<_> = list
        .into_iter()
        .flatten()
        .filter_map(|value| finding(value, blocked))
        .collect();
    if blocked && !findings.iter().any(|f| f.blocking) {
        return Err(
            "VERDICT: BLOCKED needs a blocking finding with `path` and `line`, or `evidence`"
                .into(),
        );
    }
    let mut read = Verdict::from_findings(!blocked, head, base, findings, list.is_some(), None);
    read.resolved_findings = resolutions(data, &read.head);
    read.role = Some(role.name().to_owned());
    read.scope = scope(data);
    assert_eq!(read.pass, !blocked, "only BLOCKED fails a role");
    Ok(read)
}

impl Verdict {
    /// A verification role's read: its outcome line, `role`, findings and the
    /// range it states. `Err` says what the role must repair.
    pub fn role_read(summary: &str, structured: Option<&Value>) -> Result<Self, String> {
        let outcome = outcome(summary).ok_or(ROLE_ENDING)?;
        let head = explicit::coordinate(structured, "head")?
            .ok_or("state the full reviewed commit as `structured.head`")?;
        let base = explicit::coordinate(structured, "base")?;
        if structured.is_none_or(|data| !data["findings"].is_array()) {
            return Err("include a findings array (empty for zero findings)".into());
        }
        verdict(outcome, structured, (head, base))
    }
}

/// One readable role read, as the roles assessment weighs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleRead<'a> {
    pub agent: &'a str,
    /// The provider of the model it ran on, such as `codex`.
    pub vendor: &'a str,
    pub role: Role,
    pub head: &'a str,
    pub pass: bool,
    /// The paths it listed as its scope; empty for the whole change.
    pub scope: &'a [String],
}

/// What a review owes before its head passes under the roles strategy.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Assessment {
    /// Selection rules the reads break, as remedies for the lead.
    pub gaps: Vec<String>,
    /// Roles that must still read the head, each with why.
    pub owed: Vec<(Role, String)>,
}

impl Assessment {
    pub fn holds(&self) -> bool {
        self.gaps.is_empty() && self.owed.is_empty()
    }

    /// Every gap and owed re-check, one line each.
    pub fn lines(&self) -> Vec<String> {
        let owed = self
            .owed
            .iter()
            .map(|(role, why)| format!("role {} must re-check: {why}", role.name()));
        self.gaps.iter().cloned().chain(owed).collect()
    }
}

/// What the item's review level and the change ask of the roles.
#[derive(Debug, Clone, Copy)]
pub struct Selection {
    /// Fewest distinct roles; 0 at review level `none`.
    pub minimum: u32,
    /// Roles on two vendors are owed where `vendors` allows two.
    pub strict: bool,
    /// The change touches code, so a code reviewer is owed.
    pub code: bool,
    /// Distinct vendors the model policy offers reviewers.
    pub vendors: usize,
}

/// Hold `reads` (oldest first) to `selection` for `head`. `changed_since(at)`
/// lists the paths changed from commit `at` to `head`.
pub fn assess(
    reads: &[RoleRead<'_>],
    head: &str,
    selection: Selection,
    changed_since: impl Fn(&str) -> Vec<String>,
) -> Assessment {
    assert!(!head.is_empty(), "a head is assessed");
    let mut assessment = Assessment {
        gaps: selection_gaps(reads, selection),
        owed: Vec::new(),
    };
    let mut latest: BTreeMap<Role, &RoleRead<'_>> = BTreeMap::new();
    for read in reads {
        latest.insert(read.role, read);
    }
    for (role, read) in latest {
        if same_commit(read.head, head) {
            continue;
        }
        if !read.pass {
            let why = format!("it blocked {} and has not read {head}", short(read.head));
            assessment.owed.push((role, why));
            continue;
        }
        let touched = in_scope(role, read.scope, &changed_since(read.head));
        if let Some(path) = touched.first() {
            let why = format!(
                "the fix since {} changed {path} in its scope",
                short(read.head)
            );
            assessment.owed.push((role, why));
        }
    }
    assert!(assessment.owed.len() <= MAX_ROLES, "one entry per role");
    assessment
}

fn selection_gaps(reads: &[RoleRead<'_>], selection: Selection) -> Vec<String> {
    let roles: BTreeSet<Role> = reads.iter().map(|r| r.role).collect();
    let vendors: BTreeSet<&str> = reads.iter().map(|r| r.vendor).collect();
    let mut gaps = Vec::new();
    if (roles.len() as u32) < selection.minimum {
        gaps.push(format!(
            "this item's review level needs at least {} distinct roles; {} read the change",
            selection.minimum,
            roles.len()
        ));
    }
    if selection.code && !roles.contains(&Role::Code) {
        gaps.push("the change touches code, so a code reviewer must read it".into());
    }
    if selection.strict && selection.vendors >= 2 && vendors.len() < 2 && !reads.is_empty() {
        gaps.push("a strict review needs roles on models from two vendors".into());
    }
    gaps
}

/// The `changed` paths that fall in `role`'s `scope` (prefixes; empty is the
/// whole change) and can alter what it accepted.
fn in_scope(role: Role, scope: &[String], changed: &[String]) -> Vec<String> {
    let covered = |path: &str| {
        scope.is_empty()
            || scope.iter().any(|s| {
                let s = s.trim_end_matches('/');
                path == s || path.starts_with(&format!("{s}/"))
            })
    };
    changed
        .iter()
        .filter(|path| role.weighs(path) && covered(path))
        .cloned()
        .collect()
}

fn same_commit(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && (a.starts_with(b) || b.starts_with(a))
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

#[cfg(test)]
mod tests;
