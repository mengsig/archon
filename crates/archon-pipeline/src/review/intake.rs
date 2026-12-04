//! The one step a reviewer's record takes where it enters the daemon. It yields the
//! canonical form every review consumer reads: verdict words, finding and resolution
//! statuses, blocking marks, fix-scope labels and evidence lists. A malformed field is
//! refused by name, never guessed at, so the reviewer corrects the same record.

use serde_json::{Map, Value};

use std::collections::BTreeSet;

use super::{
    EVIDENCE, PriorRounds, Said, UNABLE, delta, describe, finding_id, one_line, resolved,
    summary_json, unproven_blockers, wrapped_summary,
};

/// Ends every refusal: the reviewer that wrote the record corrects it.
const CORRECT_IN_PLACE: &str =
    "correct that field and submit the same record again; no new reviewer is needed";

/// The closed state a finding or resolution entry is read in.
const RESOLVED: &str = "resolved";
/// Closed, and settled as a finding its reviewer no longer upholds.
const WITHDRAWN: &str = "withdrawn";
const OPEN: &str = "open";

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

/// Normalize a submission where it enters: its `structured` record in place, and a summary
/// that is only a review record, as the contract asks when `structured` is unavailable,
/// rewritten canonical. A record beside prose is checked alike; `Err` names the field.
pub fn normalize_submission(
    summary: &mut String,
    structured: Option<&mut Value>,
) -> Result<(), String> {
    if let Some(data) = structured {
        normalize(data)?;
    }
    canonical_text(summary, true)?;
    let inner = wrapped_summary(summary);
    for text in [Some(summary.as_str()), inner.as_deref()]
        .into_iter()
        .flatten()
    {
        if let Some(mut data) = summary_json(text) {
            normalize(&mut data)?;
        }
    }
    Ok(())
}

/// Rewrite `text` canonical when it is only a review record, or (`unwrap`) a wrapper of
/// one whose own summary may be one in turn. Prose around a record is left as written.
fn canonical_text(text: &mut String, unwrap: bool) -> Result<(), String> {
    let Ok(mut whole) = serde_json::from_str::<Value>(text.trim()) else {
        return Ok(());
    };
    if !whole.is_object() {
        return Ok(());
    }
    let wrapped = whole.get("verdict").is_none()
        && whole.get("summary").is_some_and(Value::is_string)
        && whole.get("structured").is_some_and(Value::is_object);
    if !wrapped {
        normalize(&mut whole)?;
    } else if unwrap {
        normalize(&mut whole["structured"])?;
        let Some(Value::String(inner)) = whole.get_mut("summary") else {
            unreachable!("a wrapper's summary was checked text");
        };
        canonical_text(inner, false)?;
    }
    let canonical = whole.to_string();
    if serde_json::from_str::<Value>(&canonical).is_err() {
        return Err(refusal(
            "summary",
            "nests too deeply to read once normalized",
        ));
    }
    *text = canonical;
    Ok(())
}

/// A review record a summary carries, in canonical form. Intake refused one that does not
/// normalize, so the raw record is kept for the readers' own checks to refuse it again.
pub(super) fn summary_record(summary: &str) -> Option<Value> {
    summary_json(summary).map(canonical)
}

pub(super) fn canonical(raw: Value) -> Value {
    let mut data = raw.clone();
    match normalize(&mut data) {
        Ok(()) => data,
        Err(_) => raw,
    }
}

/// Normalize a reviewer's `structured` record in place; `Err` names the field to correct.
pub fn normalize(structured: &mut Value) -> Result<(), String> {
    let Some(fields) = structured.as_object_mut() else {
        return Ok(());
    };
    canonical_verdict(fields);
    canonical_resolutions(fields)?;
    let findings = match fields.get_mut("findings") {
        None => return readable_resolutions(structured),
        Some(Value::Null) => {
            fields.remove("findings");
            return readable_resolutions(structured);
        }
        Some(Value::Array(findings)) => std::mem::take(findings),
        Some(other) => {
            let why = format!("is {}, not a list of findings", quoted(other));
            return Err(refusal("findings", &why));
        }
    };
    let listed = findings.len();
    let mut kept = Vec::with_capacity(listed);
    let mut settled = Vec::new();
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
        if resolutions.is_null() {
            *resolutions = Value::Array(Vec::new());
        }
        let list = resolutions
            .as_array_mut()
            .expect("resolutions were checked a list");
        list.extend(settled);
    }
    readable_resolutions(structured)
}

/// `Err` when a `resolved_findings` entry names no finding ID or an unknown status.
fn readable_resolutions(structured: &Value) -> Result<(), String> {
    match resolved::unread(structured) {
        Some(why) => Err(format!("{why}: {CORRECT_IN_PLACE}")),
        None => Ok(()),
    }
}

/// What the precheck tells a reviewer of the record the gate reads, `structured` or else
/// the summary's: a notice per blocker it reads as a follow-up for want of evidence and
/// location, decided as the gate decides it. `Err` names a fix scope a fix review gives
/// ambiguously, which could pass or block wrongly.
pub fn follow_ups(
    summary: &str,
    structured: Option<&Value>,
    rounds: &PriorRounds,
) -> Result<Vec<String>, String> {
    let record = structured.cloned().or_else(|| summary_record(summary));
    let Some(findings) = record
        .as_ref()
        .and_then(|r| r.get("findings")?.as_array().cloned())
    else {
        return Ok(Vec::new());
    };
    let fix_review = delta::read(summary, record.as_ref(), rounds, &BTreeSet::new()).is_some();
    let unproven = match fix_review {
        true => fix_review_follow_ups(&findings, rounds)?,
        false => unproven_blockers(&findings, rounds),
    };
    assert_eq!(unproven.len(), findings.len(), "one answer per finding");
    let notice = |finding: &Value| {
        let described = describe(finding).expect("a finding lacking proof is readable");
        format!(
            "{described}: marked blocking with no `evidence` and no `path`, so Archon reads \
             it as a follow-up; give either if it should block"
        )
    };
    let read = findings.iter().zip(unproven);
    Ok(read
        .filter(|(_, unproven)| *unproven)
        .map(|(finding, _)| notice(finding))
        .collect())
}

/// For each finding of a fix review, whether the gate reads its blocking mark as a
/// follow-up; `Err` for a supported blocker whose label names two fix scopes.
fn fix_review_follow_ups(findings: &[Value], rounds: &PriorRounds) -> Result<Vec<bool>, String> {
    let named = |text: &str| {
        let names = |words: &[&str]| words.iter().any(|word| text.contains(word));
        SCOPE_WORDS.into_iter().filter(|words| names(words)).count()
    };
    let mut read = Vec::with_capacity(findings.len());
    for (at, finding) in findings.iter().enumerate() {
        let blocker = !Said::is_advisory(finding) && !closed(finding);
        let unproven = blocker && delta::unsupported(finding, rounds);
        let label = finding.get("classification").and_then(Value::as_str);
        if blocker && !unproven && label.is_some_and(|text| named(&scope_words(text)) > 1) {
            let why = format!(
                "is {}, which names no one fix scope: give exactly one of {}",
                quoted(&finding["classification"]),
                FIX_SCOPES.map(|scope| format!("\"{scope}\"")).join(", ")
            );
            return Err(refusal(&format!("findings[{at}].classification"), &why));
        }
        read.push(unproven);
    }
    assert_eq!(read.len(), findings.len(), "one answer per finding");
    Ok(read)
}

/// A verdict word in any case or padding as the word alone, and prose after it set off
/// by punctuation as `"<word>. <prose>"`: readers take the word, a fix review the prose.
fn canonical_verdict(fields: &mut Map<String, Value>) {
    const SEPARATORS: &str = ".:;,-–—";
    let Some(Value::String(verdict)) = fields.get_mut("verdict") else {
        return;
    };
    let text = verdict.trim();
    let lead = text
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("");
    let word = lead.to_ascii_lowercase();
    let after = text[lead.len()..].trim_start();
    let set_off = after.chars().next().is_none_or(|c| SEPARATORS.contains(c));
    if !["pass", "fail", UNABLE].contains(&word.as_str()) || !set_off {
        return;
    }
    let prose = after.trim_start_matches(|c: char| c.is_whitespace() || SEPARATORS.contains(c));
    *verdict = match prose.trim_end() {
        "" => word,
        prose => format!("{word}. {prose}"),
    };
    assert!(!verdict.trim().is_empty(), "a verdict word leads");
}

/// `resolved_findings` entries with their `status` in canonical words; `Err` when it is no list.
fn canonical_resolutions(fields: &mut Map<String, Value>) -> Result<(), String> {
    let entries = match fields.get_mut("resolved_findings") {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Array(entries)) => entries,
        Some(other) => {
            let why = format!("is {}, not a list of finding IDs", quoted(other));
            return Err(refusal("resolved_findings", &why));
        }
    };
    let listed = entries.len();
    entries
        .iter_mut()
        .filter_map(Value::as_object_mut)
        .for_each(canonical_status);
    assert_eq!(entries.len(), listed, "normalizing keeps every entry");
    Ok(())
}

/// A `status` that closes or opens a finding, in any case, as its one canonical word.
fn canonical_status(fields: &mut Map<String, Value>) {
    let Some(Value::String(status)) = fields.get_mut("status") else {
        return;
    };
    let canonical = match status.trim().to_ascii_lowercase().as_str() {
        "resolved" | "fixed" | "superseded" => RESOLVED,
        "withdrawn" => WITHDRAWN,
        "open" => OPEN,
        _ => return,
    };
    *status = canonical.to_owned();
    assert!(!status.is_empty(), "a canonical status is a word");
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
    canonical_status(&mut fields);
    canonical_blocking(&field, &mut fields)?;
    canonical_evidence(&field, &mut fields)?;
    if is_closed(&fields) {
        fields.insert("blocking".into(), Value::Bool(false));
    }
    let mut finding = Value::Object(fields);
    if disposition(&finding).is_some() {
        return Ok(finding);
    }
    if describe(&finding).is_none() {
        let why = "gives no `title`, `path` or `remedy` to read it by";
        return Err(refusal(&field, why));
    }
    canonical_scope(&field, &mut finding)?;
    assert!(finding.is_object(), "a canonical finding is an object");
    Ok(finding)
}

/// A `blocking` mark as a flag: `"true"` or `"false"` text in any case is read as one.
fn canonical_blocking(field: &str, fields: &mut Map<String, Value>) -> Result<(), String> {
    let Some(mark) = fields.get_mut("blocking") else {
        return Ok(());
    };
    let flag = match &*mark {
        Value::Bool(_) => return Ok(()),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    };
    let Some(flag) = flag else {
        let why = format!("is {}, not `true` or `false`", quoted(mark));
        return Err(refusal(&format!("{field}.blocking"), &why));
    };
    *mark = Value::Bool(flag);
    assert!(mark.is_boolean(), "a canonical mark is a flag");
    Ok(())
}

/// `evidence` as a list of entries, a single one wrapped; `Err` for a null or blank entry.
fn canonical_evidence(field: &str, fields: &mut Map<String, Value>) -> Result<(), String> {
    let (entries, listed) = match fields.remove(EVIDENCE) {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Array(entries)) => (entries, true),
        Some(one) => (vec![one], false),
    };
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

/// A fix-scope label as text in canonical words when it names one of [`FIX_SCOPES`];
/// any other text is kept, as an initial review describes its findings freely.
fn canonical_scope(field: &str, finding: &mut Value) -> Result<(), String> {
    let label = match finding.get("classification") {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::String(label)) => scope_words(label),
        Some(other) => {
            let why = format!("is {}, not a text label", quoted(other));
            return Err(refusal(&format!("{field}.classification"), &why));
        }
    };
    let label = match label.as_str() {
        "preexisting" => "pre-existing",
        label => label,
    };
    if FIX_SCOPES.contains(&label) {
        finding["classification"] = Value::from(label);
    }
    assert!(finding.get("classification").is_some(), "a label is kept");
    Ok(())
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
    let id = finding.get("id").and_then(finding_id)?;
    let holds_open = status == OPEN && describe(finding).is_none();
    if !closed(finding) && !holds_open {
        return None;
    }
    assert!(
        holds_open || Said::is_follow_up(finding),
        "a closed finding never blocks"
    );
    Some(serde_json::json!({ "id": id, "status": status }))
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
    use serde_json::json;

    use super::*;
    use crate::review::{DeltaHistory, ReviewFinding, Verdict};

    const HEAD: &str = "3333333333333333333333333333333333333333";
    const FIRST: &str = "1111111111111111111111111111111111111111";
    const PRIOR: &str = "agt_01M8S7CF58VJJFZ3H6APQMFTCM:1";

    fn rounds(open: &[&str]) -> PriorRounds {
        PriorRounds {
            blockers: open.iter().map(|id| (*id).to_owned()).collect(),
            ..Default::default()
        }
    }

    fn read_in(summary: &str, mut record: Value, rounds: &PriorRounds) -> Verdict {
        let mut summary = summary.to_owned();
        normalize_submission(&mut summary, Some(&mut record)).expect("a well-formed record");
        let open = rounds.blockers.clone();
        Verdict::read_result_settling(&summary, Some(&record), (&open, rounds), &open)
            .expect("the gate reads it")
    }

    fn read(record: Value, open: &[&str]) -> Verdict {
        read_in("", record, &rounds(open))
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
    fn verdict_words_read_in_any_case_and_padding() {
        for word in ["PASS", " Pass ", "pass", "Pass — no blockers"] {
            let verdict = read(json!({"verdict": word, "head": HEAD, "findings": []}), &[]);
            assert!(verdict.pass, "{word:?}");
        }
        let mut unable = json!({"verdict": " UNABLE ", "reason": "no shell"});
        normalize(&mut unable).unwrap();
        assert_eq!(unable["verdict"], "unable");
        for (said, kept) in [
            ("FAIL. Do not merge.", "fail. Do not merge."),
            ("PASS — no blockers", "pass. no blockers"),
            ("unable to review", "unable to review"),
        ] {
            let mut prose = json!({"verdict": said});
            normalize(&mut prose).unwrap();
            assert_eq!(prose["verdict"], kept, "prose is kept");
        }
        let settles = json!({"verdict": "PASS. No blockers.", "findings": []});
        assert!(crate::review::could_settle(&canonical(settles)));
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
        let notices = follow_ups("", Some(&record), &rounds(&[])).unwrap();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains("feels slow") && notices[0].contains("follow-up"));
        let verdict = read(record.clone(), &[]);
        assert_eq!(verdict.blocking, Some(0));
        assert!(!verdict.listed_findings[0].blocking);
        let upheld = follow_ups("", Some(&record), &rounds(&["agt_unseen:1"])).unwrap();
        assert_eq!(upheld.len(), 1, "a recorded blocker is upheld: {upheld:?}");
        let summary_only = follow_ups(&record.to_string(), None, &rounds(&[])).unwrap();
        assert_eq!(
            summary_only, notices,
            "a record in the summary is told alike"
        );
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
        let notices = follow_ups("", Some(&record), &fix_rounds()).unwrap();
        assert!(
            notices.len() == 1 && notices[0].starts_with("new crash"),
            "{notices:?}"
        );
        let verdict = read_in("", record, &fix_rounds());
        assert!(verdict.pass && verdict.blocking == Some(0), "{verdict:?}");
        let advisory = json!({"title": "rename x", "blocking": false});
        let warned = json!({"verdict": "FAIL. One blocker remains.", "head": HEAD, "base": FIRST,
            "resolved_findings": [PRIOR], "findings": [advisory]});
        let (rounds, mut record) = (fix_rounds(), warned);
        normalize(&mut record).unwrap();
        let open = &rounds.blockers;
        let read = Verdict::read_result_settling("", Some(&record), (open, &rounds), open);
        assert!(
            read.is_err() || !read.unwrap().pass,
            "a warning is never a pass"
        );
        let resolves = json!({"verdict": "pass", "head": HEAD, "base": FIRST,
            "resolved_findings": [PRIOR]});
        let holds = json!({"verdict": "pass", "head": HEAD, "base": FIRST,
            "resolved_findings": [{"id": PRIOR, "status": "open"}]});
        let verdict = read_in(&holds.to_string(), resolves, &rounds);
        assert!(
            verdict.resolved_findings.is_empty(),
            "open wins: {verdict:?}"
        );
    }

    #[test]
    fn a_record_in_the_summary_is_read_as_the_structured_one_is() {
        let withdrawn = json!({"verdict": "pass", "head": HEAD, "findings": [{"id": PRIOR,
            "title": "races", "status": "Withdrawn", "blocking": true, "evidence": ["x.png"]}]});
        let rounds = rounds(&[PRIOR]);
        let open = &rounds.blockers;
        let wrapped = json!({"summary": "Reviewed.", "structured": withdrawn.clone()});
        for record in [withdrawn, wrapped] {
            let mut summary = record.to_string();
            normalize_submission(&mut summary, None).unwrap();
            let read = Verdict::read_result_settling(&summary, None, (open, &rounds), open);
            let verdict = read.expect("the gate reads it");
            assert!(
                verdict.pass && verdict.resolved_findings == [PRIOR],
                "{verdict:?}"
            );
        }
        let inner = json!({"verdict": "pass", "findings": [{"id": PRIOR, "title": "races",
            "status": "FIXED", "blocking": true}]});
        let passing = json!({"verdict": "pass", "head": HEAD, "resolved_findings": [PRIOR]});
        let mut wrapper = json!({"summary": inner.to_string(), "structured": passing}).to_string();
        normalize_submission(&mut wrapper, None).unwrap();
        let inner = summary_json(&wrapped_summary(&wrapper).unwrap()).unwrap();
        assert_eq!(
            inner["findings"],
            json!([]),
            "the inner record is canonical too"
        );
        let malformed =
            json!({"verdict": "fail", "findings": [{"title": "t", "evidence": [null]}]});
        let why = normalize_submission(&mut malformed.to_string(), None).unwrap_err();
        assert!(why.starts_with("`findings[0].evidence[0]`"), "{why}");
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
        let kept = &listed[0].evidence;
        let given = [
            json!(2),
            json!(false),
            json!({"command": "make check", "exit": 2}),
            code,
            json!("after.png"),
        ];
        assert_eq!(kept, &given);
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
                json!({"findings": [{"title": "t", "blocking": "maybe"}]}),
                "`findings[0].blocking`",
            ),
            (
                json!({"findings": [{"title": "t", "blocking": null}]}),
                "`findings[0].blocking`",
            ),
            (
                json!({"findings": [{"title": "t", "blocking": false, "classification": 3}]}),
                "`findings[0].classification`",
            ),
            (json!({"resolved_findings": 5}), "`resolved_findings`"),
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
        let mut flagged = json!({"findings": [{"title": "t", "blocking": " FALSE "}]});
        normalize(&mut flagged).unwrap();
        assert_eq!(flagged["findings"][0]["blocking"], false);
        let mut none = json!({"verdict": "pass", "findings": null});
        normalize(&mut none).unwrap();
        assert_eq!(
            none,
            json!({"verdict": "pass"}),
            "null findings are no list"
        );
    }

    #[test]
    fn fix_scope_labels_are_canonical_and_an_ambiguous_one_is_refused_in_a_fix_review() {
        let labelled = |label: Value| {
            json!({"verdict": "fail", "head": HEAD, "base": FIRST, "findings": [
            {"title": "t", "blocking": true, "classification": label, "evidence": ["log"]}]})
        };
        let mut record = labelled(json!(" Pre_Existing "));
        normalize(&mut record).unwrap();
        assert_eq!(record["findings"][0]["classification"], "pre-existing");
        let why = normalize(&mut labelled(json!(["regression"]))).unwrap_err();
        assert!(why.starts_with("`findings[0].classification`"), "{why}");
        let ambiguous = labelled(json!("security regression"));
        let mut initial = ambiguous.clone();
        normalize(&mut initial).expect("an initial review labels freely");
        follow_ups("", Some(&initial), &rounds(&[])).expect("no fix scope to name");
        let why = follow_ups("", Some(&initial), &fix_rounds()).unwrap_err();
        assert!(why.starts_with("`findings[0].classification`"), "{why}");
        for one in [json!("bug"), json!("security")] {
            let mut kept = labelled(one);
            normalize(&mut kept).unwrap();
            follow_ups("", Some(&kept), &fix_rounds()).expect("one scope or none");
        }
    }
}
