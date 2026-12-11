//! What a role reviewer's summary states at top level, held against its structured result.
//! Only top-level prose counts: fenced, quoted and indented lines are examples.

use archon_core::run::{LineKind, markdown_lines, message_object, strip_label};
use serde_json::Value;

use super::{RoleOutcome, VerificationRole, commit_of, same_commit_id};

/// The longest line quoted in a refusal.
const MAX_QUOTED_CHARS: usize = 120;

/// The verdicts a summary states at top level: each labelled `Verdict:` line's in order,
/// and the final line's when it is one. `Err` for a labelled line naming no one verdict.
/// A list item's verdict must agree, but never states the outcome: a list may be examples.
/// Nor does a decorated line (bold, heading): only a bare `Verdict:` line states it.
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
        let outcome = RoleOutcome::parse_word(value);
        if is_list_item(line) {
            lines.extend(outcome);
            continue;
        }
        let outcome =
            outcome.ok_or_else(|| format!("unreadable verdict line `{}`", quoted(line)))?;
        lines.push(outcome);
        if is_bare_label(line) {
            last = Some(outcome);
        }
    }
    assert!(
        last.is_none_or(|last| lines.last() == Some(&last)),
        "the final verdict is one of the lines"
    );
    Ok(SummaryVerdicts { lines, last })
}

/// Whether `line` opens with the `Verdict` label itself, undecorated.
fn is_bare_label(line: &str) -> bool {
    let line = line.trim_start();
    line.get(..7)
        .is_some_and(|label| label.eq_ignore_ascii_case("verdict"))
}

/// A top-level list item: a `-`, `*` or `+` bullet or a numbered item.
fn is_list_item(line: &str) -> bool {
    let line = line.trim_start();
    if let Some(rest) = line.strip_prefix(['-', '*', '+']) {
        return rest.starts_with([' ', '\t']);
    }
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    digits > 0 && line[digits..].starts_with(['.', ')'])
}

/// Whether a summary or its structured result claims a blocker anywhere a reader takes as
/// meant: a blocking verdict or blocking finding at top level, in a record, or structured.
pub fn claims_blocker(summary: &str, structured: Option<&Value>) -> bool {
    let blocks = |record: &Value| {
        let stated = ["outcome", "verdict"].iter().any(|key| {
            record[*key]
                .as_str()
                .and_then(RoleOutcome::parse_word)
                .is_some_and(|said| !said.is_accepted())
        });
        let listed = record["findings"]
            .as_array()
            .is_some_and(|list| list.iter().any(|f| f["blocking"] == Value::Bool(true)));
        stated || listed
    };
    let said = markdown_lines(summary)
        .filter(|(kind, _)| *kind == LineKind::Prose)
        .filter_map(|(_, line)| strip_label(line, "verdict"))
        .any(|value| {
            let value = value.trim().trim_matches(['*', '_', '`']);
            let value = value.trim_end_matches(['.', '!']);
            RoleOutcome::parse_word(value).is_some_and(|said| !said.is_accepted())
        });
    let recorded = records(summary).is_ok_and(|found| found.iter().any(blocks));
    said || recorded || structured.is_some_and(blocks)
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
    pub resolved: &'a [String],
    pub unresolved: &'a [String],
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
        .filter_map(VerificationRole::parse);
    for named in named {
        if named != settled.role {
            return Err(format!(
                "its text record names role {named}, its result {}",
                settled.role
            ));
        }
    }
    commit_agrees("head", &record["head"], settled.head)?;
    // A result with no base is a whole-change review: a text record naming one disagrees.
    if settled.base.is_none() && !record["base"].is_null() {
        return Err(format!(
            "its text record names base {}, its result none",
            record["base"]
        ));
    }
    commit_agrees("base", &record["base"], settled.base)?;
    resolutions_agree(record, settled)
}

/// `Err` when a record's resolutions differ from the result's, by ID and resolved or not.
fn resolutions_agree(record: &Value, settled: &Settled<'_>) -> Result<(), String> {
    if record.get("resolved_findings").is_none() && record.get("resolutions").is_none() {
        return Ok(());
    }
    let (resolved, unresolved) = super::parse_resolutions(Some(record))
        .map_err(|why| format!("its text record states unreadable resolutions: {why}"))?;
    let sorted = |ids: &[String]| {
        let mut ids = ids.to_vec();
        ids.sort();
        ids.dedup();
        ids
    };
    if sorted(&resolved) != sorted(settled.resolved)
        || sorted(&unresolved) != sorted(settled.unresolved)
    {
        return Err(format!(
            "its text record resolves {resolved:?} and leaves {unresolved:?} open, its result \
             resolves {:?} and leaves {:?} open",
            settled.resolved, settled.unresolved
        ));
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
