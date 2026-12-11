//! What a role reviewer's summary states at top level, held against its structured result.
//! Only top-level prose counts: fenced, quoted and indented lines are examples.

use archon_core::run::{LineKind, markdown_lines, message_object, strip_label};
use serde_json::Value;

use super::{RoleOutcome, VerificationRole, commit_of, same_commit_id};

/// The longest line quoted in a refusal.
const MAX_QUOTED_CHARS: usize = 120;

/// The verdicts a summary states at top level: each labelled `Verdict:` line's in order,
/// and the final line's when it is one. `Err` for a labelled line naming no one verdict.
pub(super) struct SummaryVerdicts {
    pub lines: Vec<RoleOutcome>,
    pub last: Option<RoleOutcome>,
}

pub(super) fn verdicts(summary: &str) -> Result<SummaryVerdicts, String> {
    let mut lines = Vec::new();
    let mut last = None;
    for (kind, line) in markdown_lines(summary).filter(|(_, l)| !l.trim().is_empty()) {
        last = None;
        if kind != LineKind::Prose {
            continue;
        }
        let Some(value) = strip_label(line, "verdict") else {
            continue;
        };
        let value = value
            .trim()
            .trim_matches(['*', '_', '`'])
            .trim_end_matches(['.', '!']);
        let outcome = RoleOutcome::parse_word(value)
            .ok_or_else(|| format!("unreadable verdict line `{}`", quoted(line)))?;
        lines.push(outcome);
        last = Some(outcome);
    }
    assert!(
        last.is_none_or(|last| lines.last() == Some(&last)),
        "the final verdict is one of the lines"
    );
    Ok(SummaryVerdicts { lines, last })
}

/// Whether every verdict line agrees with `outcome` on accepting or blocking.
pub(super) fn lines_agree(lines: &[RoleOutcome], outcome: RoleOutcome) -> Result<(), String> {
    match lines
        .iter()
        .find(|line| line.is_accepted() != outcome.is_accepted())
    {
        Some(line) => Err(format!(
            "the summary states verdict `{line}`, which disagrees with outcome `{outcome}`"
        )),
        None => Ok(()),
    }
}

/// What a result settled to, for comparison with the records its summary holds.
pub(super) struct Settled<'a> {
    pub role: VerificationRole,
    pub stated: RoleOutcome,
    pub outcome: RoleOutcome,
    pub head: Option<&'a str>,
    pub base: Option<&'a str>,
}

/// `Err` when a review record the summary holds at top level (a `Review result:` line or
/// the whole message) names another role, outcome, head or base than `settled`.
pub(super) fn records_agree(summary: &str, settled: &Settled<'_>) -> Result<(), String> {
    assert!(
        settled.head.is_none_or(|head| !head.is_empty()),
        "a settled head is a commit"
    );
    for record in records(summary)? {
        assert!(record.is_object(), "a review record is an object");
        record_agrees(&record, settled)?;
    }
    Ok(())
}

fn records(summary: &str) -> Result<Vec<Value>, String> {
    let mut found = Vec::new();
    for (kind, line) in markdown_lines(summary) {
        if kind != LineKind::Prose {
            continue;
        }
        let Some(raw) = strip_label(line, "review result") else {
            continue;
        };
        let record = serde_json::from_str::<Value>(raw.trim())
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| format!("unreadable `Review result:` line `{}`", quoted(line)))?;
        found.push(record);
    }
    found.extend(message_object(summary));
    Ok(found)
}

fn record_agrees(record: &Value, settled: &Settled<'_>) -> Result<(), String> {
    for key in ["outcome", "verdict"] {
        let Some(raw) = record.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
        let said = raw.as_str().and_then(RoleOutcome::parse_word);
        let said = said.ok_or_else(|| format!("its text record states an unreadable {key}"))?;
        if said.is_accepted() != settled.stated.is_accepted() {
            return Err(format!(
                "its text record states {key} `{said}`, its result `{}`",
                settled.stated
            ));
        }
    }
    let blocks = record["findings"]
        .as_array()
        .is_some_and(|list| list.iter().any(|f| f["blocking"] == Value::Bool(true)));
    if blocks && settled.outcome.is_accepted() {
        return Err("its text record lists a blocking finding its result accepts".into());
    }
    let named = ["role", "verification_role"]
        .iter()
        .map(|key| &record[*key])
        .chain([&record["review"]["role"]])
        .filter_map(Value::as_str)
        .find_map(VerificationRole::parse);
    if let Some(named) = named.filter(|named| *named != settled.role) {
        return Err(format!(
            "its text record names role {named}, its result {}",
            settled.role
        ));
    }
    for (key, settled) in [("head", settled.head), ("base", settled.base)] {
        commit_agrees(key, &record[key], settled)?;
    }
    Ok(())
}

fn commit_agrees(key: &str, said: &Value, settled: Option<&str>) -> Result<(), String> {
    if said.is_null() {
        return Ok(());
    }
    let said = commit_of(Some(said))
        .ok_or_else(|| format!("its text record names {key} {said}, which is no commit"))?;
    match settled {
        Some(settled) if !same_commit_id(&said, settled) => Err(format!(
            "its text record names {key} {said}, its result {settled}"
        )),
        _ => Ok(()),
    }
}

fn quoted(line: &str) -> String {
    line.trim().chars().take(MAX_QUOTED_CHARS).collect()
}
