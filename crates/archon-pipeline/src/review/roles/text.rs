//! What a role reviewer's summary states at top level, held against its structured result.
//! Only top-level prose states a verdict: fenced, quoted and indented lines are examples,
//! but every verdict line, at any depth, must agree with the outcome.

use archon_core::run::{
    LineKind, any_json_object, markdown_lines, message_object, strip_label, strip_list_marker,
    strip_nested_label,
};
use serde_json::Value;

use super::{RoleFinding, RoleOutcome, VerificationRole, commit_of, same_commit_id};

/// The longest line quoted in a refusal.
const MAX_QUOTED_CHARS: usize = 120;

/// The verdicts a summary states at top level: each labelled `Verdict:` line's in order,
/// and the final line's when it is one. `unreadable` names the first labelled line naming
/// no one verdict. A list item's verdict must agree, but never states the outcome: a list
/// may be examples. Nor does a decorated line (bold, heading): only a bare `Verdict:` line
/// states it. `anywhere` holds every readable verdict line's at any depth, examples included.
pub(super) struct SummaryVerdicts {
    pub lines: Vec<RoleOutcome>,
    pub last: Option<RoleOutcome>,
    pub anywhere: Vec<RoleOutcome>,
    pub unreadable: Option<String>,
}

pub(super) fn verdicts(summary: &str) -> SummaryVerdicts {
    let mut lines = Vec::new();
    let mut last = None;
    let mut unreadable = None;
    for (kind, line) in markdown_lines(summary).filter(|(_, l)| !l.trim().is_empty()) {
        last = None;
        if kind != LineKind::Prose {
            continue;
        }
        let Some(value) = strip_nested_label(line, "verdict") else {
            continue;
        };
        let listed = strip_list_marker(line.trim_start()).is_some();
        // A listed line may explain its verdict; it never states the outcome either way.
        let outcome = if listed {
            leading_verdict(value)
        } else {
            verdict_word(value)
        };
        let Some(outcome) = outcome else {
            unreadable.get_or_insert_with(|| format!("unreadable verdict line `{}`", quoted(line)));
            continue;
        };
        lines.push(outcome);
        if !listed && is_bare_label(line) {
            last = Some(outcome);
        }
    }
    assert!(
        last.is_none_or(|last| lines.last() == Some(&last)),
        "the final verdict is one of the lines"
    );
    let anywhere = every_verdict(summary);
    assert!(
        anywhere.len() >= lines.len(),
        "every top-level verdict line is one at some depth"
    );
    SummaryVerdicts {
        lines,
        last,
        anywhere,
        unreadable,
    }
}

/// Every `Verdict:` line's outcome at any depth (fenced, quoted, indented or listed), read
/// by its leading word so an explained verdict counts; a line naming none is skipped.
fn every_verdict(summary: &str) -> Vec<RoleOutcome> {
    summary
        .lines()
        .filter_map(|line| strip_nested_label(line, "verdict"))
        .filter_map(leading_verdict)
        .collect()
}

/// The verdict a value names whole, else its leading word's: `BLOCKED (data loss)` blocks.
fn leading_verdict(value: &str) -> Option<RoleOutcome> {
    verdict_word(value).or_else(|| {
        let word = value.trim_start_matches(|c: char| !c.is_alphanumeric());
        let end = word
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(word.len());
        RoleOutcome::parse_word(&word[..end])
    })
}

/// The verdict a `Verdict:` label's value names, light markdown and end punctuation aside.
fn verdict_word(value: &str) -> Option<RoleOutcome> {
    let value = value.trim().trim_matches(['*', '_', '`']);
    RoleOutcome::parse_word(value.trim_end_matches(['.', '!']))
}

/// Whether `line` opens with the `Verdict` label itself, undecorated.
fn is_bare_label(line: &str) -> bool {
    let line = line.trim_start();
    line.get(..7)
        .is_some_and(|label| label.eq_ignore_ascii_case("verdict"))
}

/// Whether a summary or its structured result claims a blocker anywhere: a blocking verdict
/// line at any depth, or a blocking verdict, finding or open ID in any readable record or
/// structured. A reviewer unable to run claims none: that is an outage.
pub fn claims_blocker(summary: &str, structured: Option<&Value>) -> bool {
    if crate::review::unable_to_run(summary, structured).is_some()
        || structured.is_some_and(states_unable)
    {
        return false;
    }
    structured.is_some_and(record_claims_blocker)
        || every_verdict(summary)
            .iter()
            .any(|said| !said.is_accepted())
        || summary_claims_blocker(summary)
}

/// Whether a record's `verdict` or `outcome` is `unable`: an outage, as Aether reads it.
fn states_unable(record: &Value) -> bool {
    ["outcome", "verdict"].iter().any(|key| {
        record[*key]
            .as_str()
            .is_some_and(|said| said.trim().eq_ignore_ascii_case("unable"))
    })
}

fn record_claims_blocker(record: &Value) -> bool {
    stated_blocks(record) || lists_blocker(record) || leaves_id_open(record)
}

/// Whether a record states any word but an acceptance: `REJECTED` blocks too.
fn stated_blocks(record: &Value) -> bool {
    ["outcome", "verdict"].iter().any(|key| {
        record[*key]
            .as_str()
            .is_some_and(|said| !leading_verdict(said).is_some_and(RoleOutcome::is_accepted))
    })
}

/// Whether a record lists a finding flagged blocking, as a boolean or the string `"true"`.
fn lists_blocker(record: &Value) -> bool {
    let flagged = |f: &Value| f["blocking"] == Value::Bool(true) || f["blocking"] == "true";
    record["findings"]
        .as_array()
        .is_some_and(|list| list.iter().any(flagged))
}

/// Whether a record names an open ID directly or through a resolution.
fn leaves_id_open(record: &Value) -> bool {
    record["unresolved_findings"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id.is_string() || id["id"].is_string()))
        || super::parse_resolutions(Some(record)).is_ok_and(|(_, open)| !open.is_empty())
}

/// Whether any JSON object in the summary, at any depth and under any Markdown prefix or
/// `Review result:` label, is a blocking record or a finding flagged blocking.
fn summary_claims_blocker(summary: &str) -> bool {
    let claims = |object: &Value| {
        let flagged = object["blocking"] == Value::Bool(true) || object["blocking"] == "true";
        flagged || (!states_unable(object) && record_claims_blocker(object))
    };
    any_json_object(summary, &claims) || message_object(summary).as_ref().is_some_and(claims)
}

/// The keys of a review record or finding: each one a summary states must sit in an object
/// [`text_blockers_accounted`] read, or a record it cannot read may hide a blocker.
const RECORD_KEYS: [&str; 5] = [
    "findings",
    "blocking",
    "unresolved_findings",
    "resolutions",
    "resolved_findings",
];

/// `Err` naming a blocker the summary states anywhere that freezing left unaccounted for: an
/// open or unreadable resolution, or a blocking finding `accounted` does not hold. Fails
/// closed: a record key outside every readable object is unaccounted for too.
pub(super) fn text_blockers_accounted(
    summary: &str,
    role: VerificationRole,
    mut accounted: impl FnMut(&RoleFinding) -> bool,
) -> Result<(), String> {
    let text: Vec<&str> = summary.lines().map(strip_nesting).collect();
    let text = text.join("\n");
    let objects = every_object(&text);
    for key in RECORD_KEYS {
        let read = objects.iter().filter(|o| o.get(key).is_some()).count();
        if key_mentions(&text, key) > read {
            return Err(format!(
                "its summary holds an unreadable record naming `{key}`"
            ));
        }
    }
    for object in &objects {
        assert!(object.is_object(), "only objects are read");
        let resolves = ["unresolved_findings", "resolutions", "resolved_findings"];
        if resolves.iter().any(|key| object.get(key).is_some()) {
            super::parse_resolutions(Some(object))
                .map_err(|why| format!("its summary states unreadable resolutions: {why}"))?;
            if let Some(id) = open_ids(object).first() {
                return Err(format!("a review record in its summary leaves {id} open"));
            }
        }
        if object.get("blocking").is_some_and(|flag| flag != false) {
            finding_accounted(object, role, 0, &mut accounted)?;
        }
        // As in a structured result, an unflagged finding blocks unless its record accepts.
        let accepts = ["outcome", "verdict"]
            .iter()
            .any(|key| object.get(*key).is_some())
            && !stated_blocks(object);
        let listed = object["findings"].as_array().into_iter().flatten();
        for (idx, item) in listed
            .enumerate()
            .filter(|(_, f)| f.get("blocking").is_none())
        {
            if !accepts {
                finding_accounted(item, role, idx, &mut accounted)?;
            }
        }
    }
    Ok(())
}

/// `Ok` when `item` reads as a named blocking finding that `accounted` holds.
fn finding_accounted(
    item: &Value,
    role: VerificationRole,
    idx: usize,
    accounted: &mut impl FnMut(&RoleFinding) -> bool,
) -> Result<(), String> {
    // An unreadable or unnamed blocker is accounted for by nothing.
    let read = super::parse_one_finding("text", role, RoleOutcome::Blocked, idx, item);
    let freed = read.is_ok_and(|finding| {
        assert!(
            finding.blocking,
            "an unflagged finding of a blocked result blocks"
        );
        item["id"].is_string() && accounted(&finding)
    });
    if freed {
        return Ok(());
    }
    Err(format!(
        "its summary lists blocking finding {} its result does not make a follow-up",
        item["id"]
    ))
}

/// Every JSON object in `text` at any position, objects within objects included.
fn every_object(text: &str) -> Vec<Value> {
    let mut found = Vec::new();
    for (at, _) in text.match_indices('{') {
        let mut stream = serde_json::Deserializer::from_str(&text[at..]).into_iter::<Value>();
        if let Some(Ok(value)) = stream.next()
            && value.is_object()
        {
            found.push(value);
        }
    }
    assert!(
        found.len() <= text.matches('{').count(),
        "each object opens with a brace"
    );
    found
}

/// How often `text` names `key` as a JSON key: quoted and followed by a colon, escaped
/// quotes counted too, so a record encoded inside a string is never read as none.
fn key_mentions(text: &str, key: &str) -> usize {
    let text = text.replace("\\\"", "\"");
    let quoted = format!("\"{key}\"");
    text.match_indices(&quoted)
        .filter(|(at, _)| text[at + quoted.len()..].trim_start().starts_with(':'))
        .count()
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
    pub head: Option<&'a str>,
    pub base: Option<&'a str>,
    pub resolved: &'a [String],
    pub unresolved: &'a [String],
}

/// `Err` when a top-level record disagrees with the settled result.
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
    let lines: Vec<&str> = summary.lines().collect();
    let mut found = Vec::new();
    for (at, (kind, line)) in markdown_lines(summary).enumerate() {
        if kind != LineKind::Prose {
            continue;
        }
        let Some(raw) = strip_label(line, "review result") else {
            continue;
        };
        assert_eq!(lines[at], line, "markdown lines are the summary's lines");
        if let Some(record) = labelled_record(raw, &lines[at + 1..]) {
            found.push(record);
            continue;
        }
        // A label naming a verdict in words is checked as one; any other value is unreadable.
        let said = leading_verdict(raw)
            .ok_or_else(|| format!("unreadable `Review result:` line `{}`", quoted(line)))?;
        found.push(serde_json::json!({ "outcome": said.to_string() }));
    }
    found.extend(message_object(summary));
    Ok(found)
}

/// The object a `Review result:` label's value `raw` opens, read across the lines `after`
/// it when it is printed over several, as pretty-printed or fenced JSON is.
fn labelled_record(raw: &str, after: &[&str]) -> Option<Value> {
    let alone = serde_json::from_str::<Value>(raw.trim()).ok();
    let opened = after.iter().position(|line| !line.trim().is_empty());
    let after = match opened {
        Some(at) if raw.trim().is_empty() && after[at].trim_start().starts_with("```") => {
            &after[at + 1..]
        }
        _ => after,
    };
    let record = alone.or_else(|| {
        let text = std::iter::once(raw)
            .chain(after.iter().copied())
            .collect::<Vec<_>>();
        let text = text.join("\n");
        let mut json = serde_json::Deserializer::from_str(text.trim_start()).into_iter::<Value>();
        json.next()?.ok()
    })?;
    record.is_object().then_some(record)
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
