//! The one step a reviewer's record takes where it enters the daemon. It yields the one
//! canonical record every review consumer reads: in `structured`, with its verdict word,
//! finding and resolution statuses, fix-scope labels and evidence lists canonical. A
//! malformed field is refused by name, never guessed at, so the reviewer corrects it.

use serde_json::{Map, Value};

use std::collections::BTreeSet;

use archon_core::run::{summary_json_and_prose, wrapped_summary};

use super::{
    EVIDENCE, PriorRounds, Said, UNABLE, Verdict, commit_of, delta, describe, finding_id, one_line,
    resolved, unproven_blockers,
};

/// Ends every refusal: the reviewer that wrote the record corrects it.
const CORRECT_IN_PLACE: &str =
    "correct it and submit the same record again; no new reviewer is needed";

/// The closed state a finding or resolution entry is read in.
const RESOLVED: &str = "resolved";
/// Closed, and settled as a finding its reviewer no longer upholds.
const WITHDRAWN: &str = "withdrawn";
const OPEN: &str = "open";

/// Why a submission giving two review records is refused.
const TWICE: &str = "and `structured` give more than one review record: give it once, in \
                     `structured`, with any explanation as prose or an `explanation` field";

/// Why a review record given in the summary in any other form is refused.
const ELSEWHERE: &str = "gives review fields outside one record: give the record (with its \
                         `verdict` and any `findings`) as the whole summary, or in one fenced \
                         `json` block with the prose outside it";
/// The fields that make summary JSON a review record rather than evidence.
const RECORD_FIELDS: [&str; 3] = ["verdict", "findings", "resolved_findings"];

/// A finding's fields read as text; a null one is read as absent.
const TEXT_FIELDS: [&str; 8] = [
    "id",
    "title",
    "summary",
    "description",
    "path",
    "file",
    "remedy",
    "status",
];

/// The fix review's `classification` labels, as the delta gate reads them.
const FIX_SCOPES: [&str; 3] = [
    "pre-existing",
    "regression",
    "serious-security-or-data-loss",
];
/// The words naming each of [`FIX_SCOPES`]: a label naming two scopes is ambiguous.
const SCOPE_WORDS: [&[&str]; 3] = [
    &["pre-existing", "preexisting"],
    &["regression"],
    &["security", "data-loss"],
];

/// Normalize a submission where it enters, for the precheck and settlement alike. The
/// one record is left canonical in `structured`. A review record (JSON with a `verdict`)
/// that is the whole summary or its one fenced block moves there, its commits filled as
/// the gate fills them, and the prose stays the summary. Any other form is refused.
pub fn normalize_submission(
    summary: &mut String,
    structured: &mut Option<Value>,
) -> Result<(), String> {
    if structured.as_ref().is_some_and(Value::is_null) {
        *structured = None;
    }
    if let Some((inner, given)) = whole_wrapper(summary)? {
        if structured.as_ref().is_some_and(|outer| *outer != given) {
            return Err(refusal("summary", TWICE));
        }
        (*summary, *structured) = (inner, Some(given));
    }
    if let Some(given) = structured.as_mut() {
        normalize(given)?;
    }
    let Some((record, prose)) = summary_record(summary)? else {
        return Ok(());
    };
    // A `status` or `result` the gate reads as a verdict makes `structured` a record.
    let verdictless = structured
        .as_ref()
        .filter(|given| Said::as_worded(given).is_none());
    let mut record = Verdict::json_fields(record, summary, verdictless);
    normalize(&mut record)?;
    let differs = |(key, value): (&String, &Value)| {
        !value.is_null()
            && record
                .get(key)
                .is_some_and(|kept| !same_claim(key, kept, value))
    };
    if verdictless
        .and_then(Value::as_object)
        .is_some_and(|meta| meta.iter().any(differs))
    {
        return Err(refusal("summary", TWICE));
    }
    if structured
        .as_ref()
        .is_some_and(|given| verdictless.is_none() && *given != record)
    {
        return Err(refusal("summary", TWICE));
    }
    // Metadata beside the verdict, such as a stage's ship record, stays with it.
    if let (Some(Value::Object(meta)), Value::Object(fields)) = (verdictless, &mut record) {
        for (key, value) in meta
            .iter()
            .filter(|(key, _)| !RECORD_FIELDS.contains(&key.as_str()))
        {
            let kept = fields.entry(key.clone()).or_insert_with(|| value.clone());
            if longer_commit(key, value, kept) {
                *kept = value.clone();
            }
        }
    }
    *summary = prose;
    *structured = Some(record);
    assert!(
        summary_record(summary).is_ok_and(|record| record.is_none()),
        "one record, in `structured`"
    );
    Ok(())
}

/// Whether `given` spells an agreeing head or base more fully than `kept`, so the gate
/// keeps the full commit that full-commit checks need.
fn longer_commit(key: &str, given: &Value, kept: &Value) -> bool {
    let size = |value| commit_of(Some(value)).map_or(0, |commit| commit.len());
    matches!(key, "head" | "base") && size(given) > size(kept)
}

/// Whether two values of `key` say the same; a commit and its abbreviation agree, as the
/// gate reads them.
fn same_claim(key: &str, kept: &Value, given: &Value) -> bool {
    let commits = matches!(key, "head" | "base");
    match (commit_of(Some(kept)), commit_of(Some(given))) {
        (Some(kept), Some(given)) if commits => {
            kept.starts_with(&given) || given.starts_with(&kept)
        }
        _ => kept == given,
    }
}

/// The record standing for one intake refused: its verdict, the refusal, reads as
/// neither pass nor fail, so every reader treats it as an invalid verdict.
pub fn refused_record(why: &str) -> Value {
    assert!(!why.is_empty(), "a refusal says why");
    let record = serde_json::json!({ "verdict": format!("refused: {why}") });
    assert_eq!(Said::as_worded(&record), Some(Said::Unknown), "{why}");
    record
}

/// The `{summary, structured}` arguments written out as the whole summary, unwrapped;
/// `Err` for review fields beside `structured`, which unwrapping would drop.
fn whole_wrapper(summary: &str) -> Result<Option<(String, Value)>, String> {
    let Some(inner) = wrapped_summary(summary) else {
        return Ok(None);
    };
    let Ok(Value::Object(mut fields)) = serde_json::from_str::<Value>(summary) else {
        return Ok(None);
    };
    let given = fields
        .remove("structured")
        .expect("a wrapper carries `structured`");
    assert!(given.is_object(), "a wrapper's `structured` is an object");
    if let Some(key) = RECORD_FIELDS.iter().find(|key| fields.contains_key(**key)) {
        let why = "is beside `structured`, not in it: move it into `structured`";
        return Err(refusal(key, why));
    }
    // Without a verdict the wrapper is read as summary JSON, which states none.
    Ok(given.get("verdict").is_some().then_some((inner, given)))
}

/// The review record the summary carries, whole or as its one fenced block, and the prose
/// outside it. JSON without a `verdict` (a test report) is no record; `Err` refuses a
/// record in any other form or beside a second one.
fn summary_record(summary: &str) -> Result<Option<(Value, String)>, String> {
    let (record, prose) = summary_json_and_prose(summary);
    let Some(record) = record.filter(|record| record.get("verdict").is_some()) else {
        let why = "is missing: a summary record giving `findings` states \"pass\" or \"fail\"";
        return match holds_record(summary) {
            true if serde_json::from_str::<Value>(summary).is_ok() => Err(refusal("verdict", why)),
            true => Err(refusal("summary", ELSEWHERE)),
            false => Ok(None),
        };
    };
    let whole = serde_json::from_str::<Value>(summary).is_ok();
    let leading = opens_with_record(summary.trim_start());
    if !whole && (leading || wrapped_summary(summary).is_some()) {
        return Err(refusal("summary", ELSEWHERE));
    }
    let prose = prose.join("\n");
    if holds_record(&prose) {
        return Err(refusal("summary", TWICE));
    }
    assert!(record.is_object(), "a record with a `verdict` is an object");
    Ok(Some((record, prose)))
}

/// Whether `prose` holds a JSON object giving a review field anywhere, fenced or not.
fn holds_record(prose: &str) -> bool {
    prose
        .match_indices('{')
        .any(|(at, _)| opens_with_record(&prose[at..]))
}

/// Whether `text` opens with a JSON object giving a review field; leading test output
/// such as `{"tests": 12}` is no record.
fn opens_with_record(text: &str) -> bool {
    let record = |value: Value| RECORD_FIELDS.iter().any(|key| value.get(key).is_some());
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    text.starts_with('{') && values.next().is_some_and(|value| value.is_ok_and(record))
}

/// Normalize a reviewer's `structured` record in place; `Err` names the field to correct.
pub fn normalize(structured: &mut Value) -> Result<(), String> {
    let Some(fields) = structured.as_object_mut() else {
        return Ok(());
    };
    canonical_verdict(fields)?;
    if let Some(Value::Array(entries)) = fields.get_mut("resolved_findings") {
        entries
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .for_each(|entry| {
                canonical_status(entry);
            });
    }
    let findings = match fields.remove("findings") {
        None | Some(Value::Null) => return readable_resolutions(structured),
        Some(Value::Array(findings)) => findings,
        Some(other) => {
            let why = format!("is {}, not a list of findings", quoted(&other));
            return Err(refusal("findings", &why));
        }
    };
    let listed = findings.len();
    let (mut kept, mut settled) = (Vec::with_capacity(listed), Vec::new());
    for (at, finding) in findings.into_iter().enumerate() {
        let finding = canonical_finding(at, finding)?;
        match disposition(&finding) {
            Some(entry) => settled.push(entry),
            None => kept.push(finding),
        }
    }
    assert_eq!(
        kept.len() + settled.len(),
        listed,
        "each finding is kept or settled"
    );
    fields.insert("findings".into(), Value::Array(kept));
    if !settled.is_empty() {
        let resolutions = fields.entry("resolved_findings").or_insert(Value::Null);
        match resolutions {
            Value::Array(list) => list.extend(settled),
            Value::Null => *resolutions = Value::Array(settled),
            // A list of another type is refused just below.
            _ => {}
        }
    }
    readable_resolutions(structured)
}

/// `Err` when `resolved_findings` is no list, or an entry names no ID or an unknown status.
fn readable_resolutions(structured: &Value) -> Result<(), String> {
    match resolved::unread(structured) {
        Some(why) => Err(format!("{why}: {CORRECT_IN_PLACE}")),
        None => Ok(()),
    }
}

/// The precheck's notice for each blocker of a normalized `structured` record that the
/// gate reads as a follow-up for want of evidence and location, by the gate's own rule.
pub fn follow_ups(summary: &str, structured: Option<&Value>, rounds: &PriorRounds) -> Vec<String> {
    let findings = structured
        .and_then(|data| data.get("findings"))
        .and_then(Value::as_array);
    let Some(findings) = findings else {
        return Vec::new();
    };
    let unproven = match delta::read(summary, structured, rounds, &BTreeSet::new()) {
        Some(_) => delta::unsupported_blockers(findings, rounds),
        None => unproven_blockers(findings, rounds),
    };
    assert_eq!(unproven.len(), findings.len(), "one answer per finding");
    let unproven = findings
        .iter()
        .zip(unproven)
        .filter(|(_, unproven)| *unproven);
    let notices: Vec<String> = unproven
        .map(|(finding, _)| {
            let described = describe(finding).expect("a finding lacking proof is readable");
            format!(
                "{described}: marked blocking with no `evidence` and no `path`, so Archon \
                 reads it as a follow-up; give either if it should block"
            )
        })
        .collect();
    assert!(
        notices.len() <= findings.len(),
        "one notice per finding at most"
    );
    notices
}

/// `Err` naming `findings[at].classification` when a fix review's open finding gives a
/// label naming two fix scopes: read as either, it could pass or block wrongly.
pub(super) fn single_fix_scope(at: usize, finding: &Value) -> Result<(), String> {
    let Some(label) = finding.get("classification").and_then(Value::as_str) else {
        return Ok(());
    };
    let label = scope_words(label);
    let names = |words: &[&str]| words.iter().any(|word| label.contains(word));
    let named = SCOPE_WORDS.into_iter().filter(|words| names(words)).count();
    if named < 2 || closed(finding) {
        return Ok(());
    }
    let why = format!(
        "is {}, which names no one fix scope: give exactly one of {}",
        quoted(&finding["classification"]),
        FIX_SCOPES.map(|scope| format!("\"{scope}\"")).join(", ")
    );
    Err(refusal(&format!("findings[{at}].classification"), &why))
}

/// The verdict as its one word, `pass` or `fail` (or `unable`) in any case or padding;
/// any other text is refused, as the gate infers no verdict from prose.
fn canonical_verdict(fields: &mut Map<String, Value>) -> Result<(), String> {
    let Some(verdict) = fields.get_mut("verdict") else {
        return Ok(());
    };
    let word = verdict
        .as_str()
        .map(|word| word.trim().to_ascii_lowercase());
    if let Some(word) = word.filter(|word| ["pass", "fail", UNABLE].contains(&word.as_str())) {
        *verdict = Value::String(word);
        return Ok(());
    }
    let why = format!(
        "is {}, not exactly \"pass\" or \"fail\": put any explanation in the summary \
         prose or an `explanation` field",
        quoted(verdict)
    );
    Err(refusal("verdict", &why))
}

/// A `status` that closes or opens a finding, in any case, as its one canonical word;
/// `false` for another status.
fn canonical_status(fields: &mut Map<String, Value>) -> bool {
    let Some(Value::String(status)) = fields.get_mut("status") else {
        return true;
    };
    let canonical = match status.trim().to_ascii_lowercase().as_str() {
        "resolved" | "fixed" | "superseded" | "closed" => RESOLVED,
        "withdrawn" => WITHDRAWN,
        "open" => OPEN,
        _ => return false,
    };
    *status = canonical.to_owned();
    assert!(!status.is_empty(), "a canonical status is a word");
    true
}

/// The finding listed at `at`, its fields canonical; `Err` names what keeps it unreadable.
fn canonical_finding(at: usize, finding: Value) -> Result<Value, String> {
    let field = format!("findings[{at}]");
    let mut fields = match finding {
        Value::Object(fields) => fields,
        Value::String(text) if !text.trim().is_empty() => return Ok(Value::String(text)),
        other => {
            let why = format!("is {}, not a finding object with a `title`", quoted(&other));
            return Err(refusal(&field, &why));
        }
    };
    known_types(&field, &mut fields)?;
    if !canonical_status(&mut fields) {
        let why = "is not \"open\" or a closed status (\"withdrawn\", \"resolved\", \
                   \"fixed\", \"superseded\")";
        return Err(refusal(&format!("{field}.status"), why));
    }
    canonical_evidence(&field, &mut fields)?;
    delta_location(&field, &mut fields)?;
    if is_closed(&fields) {
        fields.insert("blocking".into(), Value::Bool(false));
    }
    canonical_scope(&mut fields);
    let finding = Value::Object(fields);
    if disposition(&finding).is_none() && describe(&finding).is_none() {
        let why = "gives no `title`, `path` or `remedy` to read it by";
        return Err(refusal(&field, why));
    }
    assert!(finding.is_object(), "a canonical finding is an object");
    Ok(finding)
}

/// `Err` for a known field of the wrong type: text fields, `blocking` and
/// `classification`. A null text field or label is dropped as absent.
fn known_types(field: &str, fields: &mut Map<String, Value>) -> Result<(), String> {
    fields.retain(|key, value| {
        !(value.is_null() && (TEXT_FIELDS.contains(&key.as_str()) || key == "classification"))
    });
    let texts = TEXT_FIELDS.into_iter().chain(["classification"]);
    if let Some(key) = texts
        .into_iter()
        .find(|key| fields.get(*key).is_some_and(|v| !v.is_string()))
    {
        let why = format!("is {}, not text", quoted(&fields[key]));
        return Err(refusal(&format!("{field}.{key}"), &why));
    }
    fields.retain(|key, value| !(value.is_null() && key == "line"));
    let text = fields.get("line").and_then(Value::as_str);
    if let Some(number) = text.and_then(|line| line.trim().parse::<u64>().ok()) {
        fields.insert("line".into(), Value::from(number));
    }
    let line = |line: &Value| line.is_u64() || line.as_str().is_some_and(|l| !l.trim().is_empty());
    if let Some(given) = fields.get("line").filter(|given| !line(given)) {
        let why = format!("is {}, not a line number", quoted(given));
        return Err(refusal(&format!("{field}.line"), &why));
    }
    if let Some(mark) = fields.get("blocking").filter(|mark| !mark.is_boolean()) {
        let why = format!("is {}, not `true` or `false`", quoted(mark));
        return Err(refusal(&format!("{field}.blocking"), &why));
    }
    assert!(
        fields.get("status").is_none_or(Value::is_string),
        "a status left is text"
    );
    Ok(())
}

/// `evidence` as a list of entries, a single one wrapped; `Err` for a null or blank entry.
fn canonical_evidence(field: &str, fields: &mut Map<String, Value>) -> Result<(), String> {
    let (entries, listed) = match fields.remove(EVIDENCE) {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Array(entries)) => (entries, true),
        Some(one) => (vec![one], false),
    };
    if let Some(at) = entries.iter().position(Value::is_array).filter(|_| listed) {
        let why = "is a list inside the evidence list: give each entry once, in `evidence`";
        return Err(refusal(&format!("{field}.evidence[{at}]"), why));
    }
    if let Some(at) = entries.iter().position(is_blank) {
        let name = match listed {
            true => format!("{field}.evidence[{at}]"),
            false => format!("{field}.evidence"),
        };
        let why = "is empty: drop it, or give the evidence (a path, URL, command and output, \
                   exit status, code quote, doc reference or text)";
        return Err(refusal(&name, why));
    }
    if !entries.is_empty() {
        fields.insert(EVIDENCE.into(), Value::Array(entries));
    }
    Ok(())
}

/// `Err` for a fix review's location of the wrong shape: `delta_lines` is a changed line
/// or a list of them, and `paired_heads` an object whose `path` is text. Null is absent.
fn delta_location(field: &str, fields: &mut Map<String, Value>) -> Result<(), String> {
    fields.retain(|key, value| {
        !(value.is_null() && ["delta_lines", "paired_heads"].contains(&key.as_str()))
    });
    let line = |value: &Value| value.as_str().is_some_and(|line| !line.trim().is_empty());
    if let Some(lines) = fields.get("delta_lines") {
        let listed = lines
            .as_array()
            .is_some_and(|lines| !lines.is_empty() && lines.iter().all(line));
        if !line(lines) && !listed {
            let why = format!(
                "is {}, not a changed line such as \"src/lib.rs:8\" or a list of them",
                quoted(lines)
            );
            return Err(refusal(&format!("{field}.delta_lines"), &why));
        }
    }
    let Some(pair) = fields.get("paired_heads") else {
        return Ok(());
    };
    let path = pair.get("path");
    if !pair.is_object() || path.is_some_and(|path| !path.is_string()) {
        let why = format!("is {}, not an object whose `path` is text", quoted(pair));
        return Err(refusal(&format!("{field}.paired_heads"), &why));
    }
    assert!(pair.is_object(), "a paired location is an object");
    Ok(())
}

/// Whether an evidence entry says nothing: null, blank text, or an empty list or object.
pub(super) fn is_blank(entry: &Value) -> bool {
    match entry {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        Value::Bool(_) | Value::Number(_) => false,
    }
}

/// A text label naming one of [`FIX_SCOPES`] in canonical words; any other is kept, as
/// an initial review describes its findings freely.
fn canonical_scope(finding: &mut Map<String, Value>) {
    let Some(Value::String(label)) = finding.get_mut("classification") else {
        return;
    };
    let words = scope_words(label);
    let words = match words.as_str() {
        "preexisting" => "pre-existing",
        words => words,
    };
    if FIX_SCOPES.contains(&words) {
        *label = words.to_owned();
    }
}
/// A label lowercased, its words joined by hyphens as [`FIX_SCOPES`] are.
fn scope_words(label: &str) -> String {
    label.trim().to_ascii_lowercase().replace(['_', ' '], "-")
}

fn is_closed(fields: &Map<String, Value>) -> bool {
    matches!(
        fields.get("status").and_then(Value::as_str),
        Some(RESOLVED | WITHDRAWN)
    )
}

/// Whether a canonical finding is closed: it never blocks, even by its fix scope.
pub(super) fn closed(finding: &Value) -> bool {
    finding.as_object().is_some_and(is_closed)
}

/// The `resolved_findings` entry a finding naming a prior ID settles that ID with: any
/// closed one, or an open one that only names the ID, so it holds the ID open.
fn disposition(finding: &Value) -> Option<Value> {
    let status = finding.get("status").and_then(Value::as_str)?;
    finding.get("id").and_then(finding_id)?;
    let holds_open = status == OPEN && describe(finding).is_none();
    if !closed(finding) && !holds_open {
        return None;
    }
    assert!(
        holds_open || Said::is_follow_up(finding),
        "a closed finding never blocks"
    );
    // The whole finding moves, so its summary and evidence persist with the resolution.
    Some(finding.clone())
}

fn refusal(field: &str, why: &str) -> String {
    assert!(
        !field.is_empty() && !why.is_empty(),
        "a refusal names a field and a defect"
    );
    format!("`{field}` {why}: {CORRECT_IN_PLACE}")
}

fn quoted(value: &Value) -> String {
    one_line(&value.to_string())
}

#[cfg(test)]
mod tests {
    use archon_core::run::summary_json;
    use serde_json::json;

    use super::*;
    use crate::review::{DeltaHistory, ReviewFinding};

    const HEAD: &str = "3333333333333333333333333333333333333333";
    const FIRST: &str = "1111111111111111111111111111111111111111";
    const PRIOR: &str = "agt_01M8S7CF58VJJFZ3H6APQMFTCM:1";

    fn rounds(open: &[&str]) -> PriorRounds {
        PriorRounds {
            blockers: open.iter().map(|id| (*id).to_owned()).collect(),
            ..Default::default()
        }
    }

    fn read_in(record: Value, rounds: &PriorRounds) -> Verdict {
        let (mut summary, mut record) = (String::new(), Some(record));
        normalize_submission(&mut summary, &mut record).expect("a well-formed record");
        let open = rounds.blockers.clone();
        Verdict::read_result_settling(&summary, record.as_ref(), (&open, rounds), &open)
            .expect("the gate reads it")
    }

    fn read(record: Value, open: &[&str]) -> Verdict {
        read_in(record, &rounds(open))
    }

    /// The rounds of a fix review of `HEAD` after `FIRST` failed with `PRIOR` open.
    fn fix_rounds() -> PriorRounds {
        let mut history = DeltaHistory::default();
        history.record(FIRST, true);
        PriorRounds {
            delta: Some(history),
            failed_heads: BTreeSet::from([FIRST.to_owned()]),
            ..rounds(&[PRIOR])
        }
    }

    #[test]
    fn only_a_bare_verdict_word_is_read() {
        for word in ["PASS", " Pass ", "pass"] {
            let verdict = read(json!({"verdict": word, "head": HEAD, "findings": []}), &[]);
            assert!(verdict.pass, "{word:?}");
        }
        let mut unable = json!({"verdict": " UNABLE ", "reason": "no shell"});
        normalize(&mut unable).unwrap();
        assert_eq!(unable["verdict"], "unable");
        for qualified in [
            json!("PASS — no blockers"),
            json!("PASS. No blockers."),
            json!("pass, contingent on CI passing"),
            json!("approve"),
            json!(true),
            Value::Null,
        ] {
            let mut record = json!({"verdict": qualified.clone(), "head": HEAD});
            let why = normalize(&mut record).expect_err("only the word is read");
            assert!(why.starts_with("`verdict`"), "{qualified}: {why}");
            assert!(why.ends_with("no new reviewer is needed"), "{why}");
        }
    }

    #[test]
    fn a_withdrawn_finding_with_a_prior_id_settles_that_blocker() {
        let withdrawn = json!({"id": PRIOR, "title": "races on close", "status": "Withdrawn",
            "blocking": true});
        let record = json!({"verdict": "pass", "head": HEAD, "findings": [withdrawn]});
        let verdict = read(record, &[PRIOR]);
        assert!(verdict.pass && verdict.listed_findings.is_empty());
        assert_eq!(verdict.resolved_findings, [PRIOR]);
        assert_eq!(verdict.withdrawn_findings, [PRIOR]);
        let bare = json!({"verdict": "pass", "head": HEAD,
            "findings": [{"id": PRIOR, "status": "withdrawn"}]});
        assert_eq!(
            read(bare, &[PRIOR]).withdrawn_findings,
            [PRIOR],
            "an ID alone"
        );
        let reopened = json!({"id": PRIOR, "title": "still races", "blocking": true,
            "evidence": ["cargo test close_race: FAILED"]});
        let fixed = json!({"id": PRIOR, "title": "races on close", "status": "FIXED"});
        let record = json!({"verdict": "fail", "head": HEAD, "findings": [fixed, reopened]});
        let verdict = read(record, &[PRIOR]);
        assert!(
            !verdict.pass && verdict.resolved_findings.is_empty(),
            "open wins"
        );
        let held = json!({"verdict": "pass", "head": HEAD, "findings": [
            {"id": PRIOR, "status": "withdrawn"}, {"id": PRIOR, "status": "open"}]});
        assert!(
            read(held, &[PRIOR]).resolved_findings.is_empty(),
            "an open ID alone"
        );
    }

    #[test]
    fn evidence_without_a_path_blocks() {
        let looks_bad = json!({"title": "the frontend looks bad", "blocking": true,
            "evidence": ["https://example.test/pr/1", ".archon/evidence/after.png"]});
        let record = json!({"verdict": "fail", "head": HEAD, "findings": [looks_bad]});
        let verdict = read(record, &[]);
        assert!(!verdict.pass);
        assert_eq!(verdict.blocking, Some(1));
        assert!(verdict.blocking_findings[0].contains("after.png"));
    }

    #[test]
    fn a_blocker_with_no_evidence_and_no_path_is_advisory_and_said_so() {
        let bare = json!({"title": "feels slow", "blocking": true});
        let given = json!({"title": "lags", "id": "agt_unseen:1", "blocking": true});
        let record = json!({"verdict": "fail", "head": HEAD, "findings": [bare, given]});
        let notices = follow_ups("", Some(&record), &rounds(&[]));
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains("feels slow") && notices[0].contains("follow-up"));
        let verdict = read(record.clone(), &[]);
        assert_eq!(verdict.blocking, Some(0));
        assert!(!verdict.listed_findings[0].blocking);
        let upheld = follow_ups("", Some(&record), &rounds(&["agt_unseen:1"]));
        assert_eq!(upheld.len(), 1, "a recorded blocker is upheld: {upheld:?}");
    }

    #[test]
    fn a_fix_review_holds_closed_and_bare_findings_to_the_same_rule() {
        let fixed = json!({"title": "button misaligned", "status": "fixed",
            "classification": "Regression", "evidence": ["after.png"]});
        let bare = json!({"title": "new crash", "blocking": true});
        let unmarked = json!({"title": "slower", "classification": "regression",
            "blocking": false});
        let record = json!({"verdict": "fail", "head": HEAD, "base": FIRST,
            "resolved_findings": [PRIOR], "findings": [fixed, bare, unmarked]});
        let notices = follow_ups("", Some(&record), &fix_rounds());
        assert!(
            notices.len() == 1 && notices[0].starts_with("new crash"),
            "{notices:?}"
        );
        let verdict = read_in(record, &fix_rounds());
        assert!(verdict.pass && verdict.blocking == Some(0), "{verdict:?}");
        let repeated = json!({"verdict": "fail", "head": HEAD, "base": FIRST, "findings": [
            {"id": PRIOR, "title": "races", "blocking": false, "path": "src/a.rs"},
            {"id": PRIOR, "title": "also hangs", "blocking": true}]});
        let told = follow_ups("", Some(&repeated), &fix_rounds());
        assert!(
            told.len() == 1 && told[0].starts_with("also hangs"),
            "{told:?}"
        );
        assert_eq!(read_in(repeated, &fix_rounds()).blocking, Some(0));
        let located = [
            json!({"delta_lines": "src/list.rs:8"}),
            json!({"paired_heads": {"path": "src/list.rs"}}),
        ];
        for place in located {
            let mut regression = json!({"title": "empty input panics", "blocking": true,
                "classification": "regression"});
            let fields = regression.as_object_mut().unwrap();
            fields.extend(place.as_object().unwrap().clone());
            let record = json!({"verdict": "fail", "head": HEAD, "base": FIRST,
                "resolved_findings": [PRIOR], "findings": [regression]});
            let verdict = read_in(record, &fix_rounds());
            assert_eq!(verdict.blocking, Some(1), "{place}");
            let handed = &verdict.blocking_findings[0];
            assert!(
                handed.contains("at src/list.rs"),
                "the handoff names it: {handed}"
            );
        }
    }

    #[test]
    fn a_record_in_the_summary_moves_to_structured_and_a_second_one_is_refused() {
        let withdrawn = json!({"verdict": "PASS", "head": HEAD, "findings": [{"id": PRIOR,
            "title": "races", "status": "Withdrawn", "blocking": true, "evidence": ["x.png"]}]});
        let wrapped = json!({"summary": "Reviewed.", "structured": withdrawn.clone()});
        let fenced = format!("Reviewed.\n\n```json\n{withdrawn}\n```\n");
        let rounds = rounds(&[PRIOR]);
        let open = &rounds.blockers;
        for mut summary in [withdrawn.to_string(), wrapped.to_string(), fenced] {
            let mut record = None;
            normalize_submission(&mut summary, &mut record).unwrap();
            assert!(
                record
                    .as_ref()
                    .is_some_and(|data| data["verdict"] == "pass")
            );
            assert!(summary_json(&summary).is_none(), "{summary}");
            let read =
                Verdict::read_result_settling(&summary, record.as_ref(), (open, &rounds), open);
            let verdict = read.expect("the gate reads it");
            assert!(
                verdict.pass && verdict.resolved_findings == [PRIOR],
                "{verdict:?}"
            );
        }
        let mut same = Some(withdrawn.clone());
        normalize_submission(&mut withdrawn.to_string(), &mut same).expect("one record twice");
        let other = json!({"verdict": "fail", "head": HEAD});
        let mut twice = Some(other);
        let why = normalize_submission(&mut withdrawn.to_string(), &mut twice).unwrap_err();
        assert!(
            why.starts_with("`summary`") && why.contains("more than one"),
            "{why}"
        );
        let malformed =
            json!({"verdict": "fail", "findings": [{"title": "t", "evidence": [null]}]});
        let why = normalize_submission(&mut malformed.to_string(), &mut None).unwrap_err();
        assert!(why.starts_with("`findings[0].evidence[0]`"), "{why}");
    }

    #[test]
    fn only_a_whole_or_fenced_record_with_a_verdict_moves_and_its_commits_are_filled() {
        let pass = json!({"verdict": "pass"});
        let wrapped =
            json!({"summary": "Reviewed.", "structured": {"verdict": "pass", "head": HEAD}});
        for mixed in [
            format!("{pass}\n\nDo not ship this yet."),
            format!("Reviewed.\n```json\n{wrapped}\n```\nVERDICT: FAIL"),
            format!("Reviewed.\n```json\n{pass}\n```\n\n{pass}"),
        ] {
            let why = normalize_submission(&mut mixed.clone(), &mut None).unwrap_err();
            assert!(why.starts_with("`summary`"), "{mixed}: {why}");
        }
        let given = json!({"verdict": "pass", "head": HEAD});
        for report in [
            json!({"tests": 42}).to_string(),
            "```json\n{\"tests\": 42}\n```".to_owned(),
        ] {
            let (mut summary, mut record) = (report.clone(), Some(given.clone()));
            normalize_submission(&mut summary, &mut record).expect("a test report is no record");
            assert_eq!((summary, record), (report, Some(given.clone())));
        }
        let approved = json!({"status": "approved", "head": HEAD}).to_string();
        let (mut summary, mut record) = (approved.clone(), None);
        normalize_submission(&mut summary, &mut record).unwrap();
        assert_eq!((summary.as_str(), record), (approved.as_str(), None));
        let no_rounds = PriorRounds::default();
        let none = BTreeSet::new();
        let read = Verdict::read_result_settling(&approved, None, (&none, &no_rounds), &none);
        assert!(read.is_err(), "no verdict, no pass: {read:?}");
        let (mut lines, mut record) = (format!("head: {HEAD}\n```json\n{pass}\n```"), None);
        normalize_submission(&mut lines, &mut record).unwrap();
        assert_eq!(record.as_ref().and_then(|r| r["head"].as_str()), Some(HEAD));
        let (mut bare, mut record) = (pass.to_string(), Some(json!({"head": HEAD})));
        normalize_submission(&mut bare, &mut record).unwrap();
        assert_eq!(record, Some(json!({"verdict": "pass", "head": HEAD})));
        let fenced = json!({"verdict": "pass", "head": HEAD, "findings": []});
        let (mut output, mut record) = (format!("{{\"tests\": 12}}\n```json\n{fenced}\n```"), None);
        normalize_submission(&mut output, &mut record).expect("leading test output is no record");
        assert_eq!(record.as_ref().and_then(|r| r["head"].as_str()), Some(HEAD));
    }

    #[test]
    fn promoting_a_summary_verdict_keeps_agreeing_metadata_and_the_ship_record() {
        let pass = json!({"verdict": "pass", "head": HEAD, "findings": []});
        let ship = json!({"head": &HEAD[..7], "commit": HEAD, "tree": FIRST,
            "pr": {"title": "t", "body": "b"}, "checks": ["make ci"]});
        let (mut summary, mut record) = (pass.to_string(), Some(ship));
        normalize_submission(&mut summary, &mut record).expect("an abbreviation agrees");
        let record = record.unwrap();
        assert_eq!(
            (record["verdict"].as_str(), record["head"].as_str()),
            (Some("pass"), Some(HEAD))
        );
        assert_eq!(
            (record["commit"].as_str(), record["pr"]["title"].as_str()),
            (Some(HEAD), Some("t"))
        );
        let short = json!({"verdict": "pass", "head": &HEAD[..7], "base": &FIRST[..7]});
        let mut record = Some(json!({"head": HEAD, "base": FIRST}));
        normalize_submission(&mut short.to_string(), &mut record)
            .expect("the full spelling agrees");
        let record = record.unwrap();
        assert_eq!(
            (record["head"].as_str(), record["base"].as_str()),
            (Some(HEAD), Some(FIRST)),
            "the full commit is kept over its abbreviation"
        );
        for abbreviated in [format!("{}...", &HEAD[..7]), HEAD[..7].to_ascii_uppercase()] {
            let mut given = Some(json!({"head": abbreviated}));
            normalize_submission(&mut pass.to_string(), &mut given)
                .expect("the gate's commit form");
        }
        let other = Some(json!({"head": FIRST}));
        let why = normalize_submission(&mut pass.to_string(), &mut other.clone()).unwrap_err();
        assert!(
            why.starts_with("`summary`"),
            "another commit is refused: {why}"
        );
    }

    #[test]
    fn a_closed_finding_keeps_its_summary_and_evidence_in_the_resolution() {
        let fixed = json!({"id": PRIOR, "title": "fixed resize", "status": "resolved",
            "blocking": false, "evidence": "fixed.png"});
        let mut record = json!({"verdict": "pass", "head": HEAD, "findings": [fixed]});
        normalize(&mut record).unwrap();
        let entry = &record["resolved_findings"][0];
        assert_eq!(
            (entry["id"].as_str(), entry["title"].as_str()),
            (Some(PRIOR), Some("fixed resize"))
        );
        assert_eq!(entry["evidence"], json!(["fixed.png"]), "{record}");
    }

    #[test]
    fn a_second_record_wrapper_without_verdict_or_other_head_is_refused_or_left() {
        let given = json!({"verdict": "pass", "head": HEAD, "resolved_findings": ["agt_a:1"]});
        let held = json!({"verdict": "fail", "findings": [{"id": "agt_a:1", "status": "open"}]});
        let report = json!({"tests": 1, "findings": [{"title": "t", "blocking": true}]});
        for summary in [
            format!("```json\n{held}\n```\n\n```json\n{given}\n```"),
            format!("Tests ran.\n```json\n{report}\n```"),
        ] {
            let why = normalize_submission(&mut summary.clone(), &mut Some(given.clone()));
            assert!(why.unwrap_err().starts_with("`summary`"), "{summary}");
        }
        let wrapper = json!({"summary": "", "structured": {"status": "approved", "head": HEAD}});
        let (mut summary, mut record) = (wrapper.to_string(), None);
        normalize_submission(&mut summary, &mut record).unwrap();
        assert_eq!(
            (summary, record),
            (wrapper.to_string(), None),
            "no verdict, not moved"
        );
        let pass = json!({"verdict": "pass", "head": HEAD}).to_string();
        let other = json!({"head": FIRST});
        let why = normalize_submission(&mut pass.clone(), &mut Some(other)).unwrap_err();
        assert!(why.starts_with("`summary`"), "{why}");
    }

    #[test]
    fn outer_fields_status_verdicts_line_text_and_nested_evidence_are_read_strictly() {
        let wrapper = json!({"summary": "Reviewed.", "structured": {"verdict": "pass"},
            "findings": [{"title": "t", "blocking": true, "path": "src/lib.rs"}]});
        let why = normalize_submission(&mut wrapper.to_string(), &mut None).unwrap_err();
        assert!(why.starts_with("`findings`"), "{why}");
        let pass = json!({"verdict": "pass", "head": HEAD, "findings": []}).to_string();
        let failed = Some(json!({"status": "fail", "head": HEAD}));
        let why = normalize_submission(&mut pass.clone(), &mut failed.clone()).unwrap_err();
        assert!(why.starts_with("`summary`"), "{why}");
        let mut lined = json!({"findings": [{"title": "t", "path": "a.rs", "line": " 8 "}]});
        normalize(&mut lined).unwrap();
        assert_eq!(
            lined["findings"][0]["line"],
            json!(8),
            "text and number read alike"
        );
        let mut nested =
            json!({"findings": [{"title": "t", "blocking": true, "evidence": [[null]]}]});
        let why = normalize(&mut nested).unwrap_err();
        assert!(why.starts_with("`findings[0].evidence[0]`"), "{why}");
        let long = format!("https://example.test/shot.png?sig={}", "a".repeat(600));
        let line = crate::review::evidence_line(&[json!(long.clone())]).unwrap();
        assert!(line.contains(&long), "evidence is rendered whole");
    }

    #[test]
    fn a_refused_record_reads_as_an_invalid_verdict_naming_the_field() {
        let why = normalize(&mut json!({"verdict": "PASS. No blockers."})).unwrap_err();
        let record = refused_record(&why);
        let read = Verdict::read_result("VERDICT: PASS", Some(&record), &BTreeSet::new());
        let read = read.unwrap_err();
        assert!(read.starts_with("its `verdict` is \"refused: "), "{read}");
        assert!(
            read.contains(CORRECT_IN_PLACE),
            "the correction is kept: {read}"
        );
    }

    #[test]
    fn numeric_and_flag_evidence_survive_persistence_and_a_retry() {
        let code = json!({"path": "src/run.rs", "line": 9, "quote": "Ok(())"});
        let finding = json!({"title": "exit status lost", "blocking": true, "evidence": [2, false,
            {"command": "make check", "exit": 2}, code, "after.png"],
            "citation": "exit non-zero on failure"});
        let mut record = json!({"verdict": "fail", "head": HEAD, "findings": [finding]});
        normalize(&mut record).unwrap();
        let first = record.clone();
        normalize(&mut record).unwrap();
        assert_eq!(record, first, "a retry reads the same record");
        let listed = read(record, &[]).listed_findings;
        let given = [
            json!(2),
            json!(false),
            json!({"command": "make check", "exit": 2}),
            code,
            json!("after.png"),
        ];
        assert_eq!(listed[0].evidence, given);
        let stored: ReviewFinding =
            serde_json::from_str(&serde_json::to_string(&listed[0]).unwrap()).unwrap();
        assert_eq!(stored, listed[0], "persisted with its evidence");
        let handed = &stored.description;
        assert!(handed.contains("citation: exit non-zero"), "{handed}");
        assert!(
            handed.contains("evidence: 2; false;") && handed.contains("after.png"),
            "beside the citation and inspection: {handed}"
        );
    }

    #[test]
    fn malformed_fields_are_refused_by_name_without_a_panic() {
        let cases = [
            (json!({"findings": [null]}), "`findings[0]`"),
            (json!({"findings": [42]}), "`findings[0]`"),
            (json!({"findings": "none"}), "`findings`"),
            (
                json!({"findings": [{"title": "t", "evidence": [1, null]}]}),
                "`findings[0].evidence[1]`",
            ),
            (
                json!({"findings": [{"title": "t", "evidence": "  "}]}),
                "`findings[0].evidence`",
            ),
            (json!({"findings": [{"evidence": ["x"]}]}), "`findings[0]`"),
            (
                json!({"findings": [{"title": "t", "blocking": "false"}]}),
                "`findings[0].blocking`",
            ),
            (
                json!({"findings": [{"title": "t", "blocking": null}]}),
                "`findings[0].blocking`",
            ),
            (json!({"findings": [{"title": 7}]}), "`findings[0].title`"),
            (
                json!({"findings": [{"title": "t", "path": ["a.rs"]}]}),
                "`findings[0].path`",
            ),
            (
                json!({"findings": [{"title": "t", "status": "maybe"}]}),
                "`findings[0].status`",
            ),
            (
                json!({"findings": [{"title": "t", "classification": 3}]}),
                "`findings[0].classification`",
            ),
            (json!({"resolved_findings": 5}), "`resolved_findings`"),
            (
                json!({"findings": [{"title": "t", "delta_lines": false}]}),
                "`findings[0].delta_lines`",
            ),
            (
                json!({"findings": [{"title": "t", "delta_lines": ["a.rs:1", 2]}]}),
                "`findings[0].delta_lines`",
            ),
            (
                json!({"findings": [{"title": "t", "paired_heads": {"path": 1}}]}),
                "`findings[0].paired_heads`",
            ),
            (
                json!({"findings": [{"title": "t", "path": "p", "line": {}}]}),
                "`findings[0].line`",
            ),
            (
                json!({"resolved_findings": [{}]}),
                "1 `resolved_findings` entry",
            ),
        ];
        for (mut record, field) in cases {
            record["verdict"] = json!("fail");
            let why = normalize(&mut record).expect_err("refused");
            assert!(why.starts_with(field), "{why}");
            assert!(why.ends_with("no new reviewer is needed"), "{why}");
        }
        let mut none = json!({"verdict": "pass", "findings": null});
        normalize(&mut none).unwrap();
        assert_eq!(
            none,
            json!({"verdict": "pass"}),
            "null findings are no list"
        );
        let mut nulls = json!({"findings": [{"title": "t", "path": null, "classification": null,
            "notes": {"any": "shape"}}]});
        normalize(&mut nulls).unwrap();
        let kept = json!({"title": "t", "notes": {"any": "shape"}});
        assert_eq!(
            nulls["findings"][0], kept,
            "null is absent; unknown fields stay"
        );
    }

    #[test]
    fn fix_scope_labels_are_canonical_and_an_ambiguous_one_is_refused_in_a_fix_review() {
        let labelled = |label: &str, extra: Value| {
            let mut finding = json!({"title": "t", "blocking": true, "classification": label});
            finding
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({"verdict": "fail", "head": HEAD, "base": FIRST, "findings": [finding]})
        };
        let mut record = labelled(" Pre_Existing ", json!({"evidence": ["log"]}));
        normalize(&mut record).unwrap();
        assert_eq!(record["findings"][0]["classification"], "pre-existing");
        let ambiguous = labelled("security regression", json!({"evidence": ["log"]}));
        assert!(
            !read(ambiguous.clone(), &[]).pass,
            "an initial review labels freely"
        );
        let rounds = fix_rounds();
        let open = &rounds.blockers;
        let relisted = labelled("security regression", json!({"id": PRIOR}));
        let advisory = labelled("pre-existing regression", json!({"blocking": false}));
        for record in [ambiguous, relisted, advisory] {
            let gate = Verdict::read_result_settling("", Some(&record), (open, &rounds), open);
            let why = gate.expect_err("a fix review refuses it");
            assert!(why.contains("`findings[0].classification`"), "{why}");
        }
        for one in ["bug", "security"] {
            let kept = labelled(one, json!({"evidence": ["log"]}));
            let gate = Verdict::read_result_settling("", Some(&kept), (open, &rounds), open);
            gate.expect("one scope or none");
        }
    }
}
