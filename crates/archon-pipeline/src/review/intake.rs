//! The one step a reviewer's `structured` record takes where it enters the daemon. It
//! yields the canonical form every review consumer reads: verdict words, finding and
//! resolution statuses, fix-scope labels and evidence lists. A malformed field is
//! refused by name, never guessed at, so the reviewer corrects the same record.

use serde_json::{Map, Value};

use super::{EVIDENCE, Said, UNABLE, describe, finding_id, one_line, supported};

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
/// Words that show a label was meant as one of [`FIX_SCOPES`].
const FIX_SCOPE_WORDS: [&str; 5] = [
    "pre-existing",
    "preexisting",
    "regression",
    "security",
    "data-loss",
];

/// Normalize a reviewer's `structured` record in place. `Ok` holds one notice per
/// blocking finding the gate reads as a follow-up; `Err` names the field to correct.
pub fn normalize(structured: &mut Value) -> Result<Vec<String>, String> {
    let Some(fields) = structured.as_object_mut() else {
        return Ok(Vec::new());
    };
    canonical_verdict(fields);
    canonical_resolutions(fields)?;
    let findings = match fields.remove("findings") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(findings)) => findings,
        Some(other) => {
            let why = format!("is {}, not a list of findings", quoted(&other));
            return Err(refusal("findings", &why));
        }
    };
    let listed = findings.len();
    let mut kept = Vec::with_capacity(listed);
    let mut settled = Vec::new();
    for (at, finding) in findings.into_iter().enumerate() {
        let finding = canonical_finding(at, finding)?;
        match closed_id(&finding) {
            Some(entry) => settled.push(entry),
            None => kept.push(finding),
        }
    }
    assert_eq!(
        kept.len() + settled.len(),
        listed,
        "each finding is kept or settled"
    );
    let notices = kept.iter().filter_map(unsupported_notice).collect();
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
    Ok(notices)
}

/// A verdict word in any case, padded or with its explanation after it, as the word alone.
fn canonical_verdict(fields: &mut Map<String, Value>) {
    let Some(Value::String(word)) = fields.get("verdict") else {
        return;
    };
    let alone = serde_json::json!({ "verdict": word });
    let canonical = match Said::as_worded(&alone) {
        Some(Said::Pass) => "pass",
        Some(Said::Fail) => "fail",
        _ if word.trim().eq_ignore_ascii_case(UNABLE) => UNABLE,
        _ => return,
    };
    assert!(
        ["pass", "fail", UNABLE].contains(&canonical),
        "a verdict word"
    );
    fields.insert("verdict".into(), Value::from(canonical));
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
    canonical_evidence(&field, &mut fields)?;
    let closed = matches!(
        fields.get("status").and_then(Value::as_str),
        Some(RESOLVED | WITHDRAWN)
    );
    if closed {
        fields.insert("blocking".into(), Value::Bool(false));
    }
    let mut finding = Value::Object(fields);
    if describe(&finding).is_none() {
        return Err(refusal(
            &field,
            "gives no `title`, `path` or `remedy` to read it by",
        ));
    }
    canonical_scope(&field, &mut finding)?;
    assert!(finding.is_object(), "a canonical finding is an object");
    Ok(finding)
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

/// A fix-scope label in canonical words. `Err` for a supported blocker whose label
/// names a fix scope ambiguously: read as any one of them, it could pass or block wrongly.
fn canonical_scope(field: &str, finding: &mut Value) -> Result<(), String> {
    let Some(label) = finding.get("classification").and_then(Value::as_str) else {
        return Ok(());
    };
    let canonical = label.trim().to_ascii_lowercase().replace(['_', ' '], "-");
    let canonical = match canonical.as_str() {
        "preexisting" => "pre-existing".to_owned(),
        _ => canonical,
    };
    if FIX_SCOPES.contains(&canonical.as_str()) {
        finding["classification"] = Value::from(canonical);
        return Ok(());
    }
    let means_scope = FIX_SCOPE_WORDS.iter().any(|word| canonical.contains(word));
    if !means_scope || Said::is_advisory(finding) || !supported(finding) {
        return Ok(());
    }
    let why = format!(
        "is {}, which names no one fix scope: give exactly one of {}",
        quoted(&Value::from(label)),
        FIX_SCOPES.map(|scope| format!("\"{scope}\"")).join(", ")
    );
    Err(refusal(&format!("{field}.classification"), &why))
}

/// The `resolved_findings` entry a closed finding with an ID settles that ID with.
fn closed_id(finding: &Value) -> Option<Value> {
    let status = finding.get("status").and_then(Value::as_str)?;
    if status != RESOLVED && status != WITHDRAWN {
        return None;
    }
    let id = finding.get("id").and_then(finding_id)?;
    assert!(Said::is_follow_up(finding), "a closed finding never blocks");
    Some(serde_json::json!({ "id": id, "status": status }))
}

/// Whether a blocking finding gives no evidence and no location. One with an ID
/// continues an earlier finding, which the gate judges beside that finding's record.
fn unsupported(finding: &Value) -> bool {
    let continues = finding.get("id").and_then(finding_id).is_some();
    !continues && !Said::is_advisory(finding) && !supported(finding)
}

/// Why a blocking finding with no evidence and no location is read as a follow-up.
fn unsupported_notice(finding: &Value) -> Option<String> {
    if !unsupported(finding) {
        return None;
    }
    let described = describe(finding).expect("a canonical finding is readable");
    Some(format!(
        "{described}: marked blocking with no `evidence` and no `path`, so Archon reads it \
         as a follow-up; give either if it should block"
    ))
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
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::*;
    use crate::review::{ReviewFinding, Verdict};

    const HEAD: &str = "3333333333333333333333333333333333333333";
    const PRIOR: &str = "agt_01M8S7CF58VJJFZ3H6APQMFTCM:1";

    fn read(mut record: Value, open: &[&str]) -> Verdict {
        normalize(&mut record).expect("a well-formed record");
        let open: BTreeSet<String> = open.iter().map(|id| (*id).to_owned()).collect();
        let rounds = crate::review::PriorRounds {
            blockers: open.clone(),
            ..Default::default()
        };
        Verdict::read_result_settling("", Some(&record), (&open, &rounds), &open)
            .expect("the gate reads it")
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
        let reopened = json!({"id": PRIOR, "title": "still races", "blocking": true,
            "evidence": ["cargo test close_race: FAILED"]});
        let fixed = json!({"id": PRIOR, "title": "races on close", "status": "FIXED"});
        let record = json!({"verdict": "fail", "head": HEAD, "findings": [fixed, reopened]});
        let verdict = read(record, &[PRIOR]);
        assert!(
            !verdict.pass && verdict.resolved_findings.is_empty(),
            "open wins"
        );
        assert_eq!(verdict.open_findings, Some(Vec::new()));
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
        let mut record = json!({"verdict": "fail", "head": HEAD, "findings": [bare]});
        let notices = normalize(&mut record).unwrap();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("feels slow") && notices[0].contains("follow-up"));
        let verdict = read(record, &[]);
        assert_eq!(verdict.blocking, Some(0));
        assert!(!verdict.listed_findings[0].blocking);
    }

    #[test]
    fn numeric_and_flag_evidence_survive_persistence_and_a_retry() {
        let finding = json!({"title": "exit status lost", "blocking": true, "evidence": [2, false,
            {"command": "make check", "exit": 2}]});
        let mut record = json!({"verdict": "fail", "head": HEAD, "findings": [finding]});
        normalize(&mut record).unwrap();
        let first = record.clone();
        normalize(&mut record).unwrap();
        assert_eq!(record, first, "a retry reads the same record");
        let listed = read(record, &[]).listed_findings;
        let kept = &listed[0].evidence;
        assert_eq!(
            kept,
            &[
                json!(2),
                json!(false),
                json!({"command": "make check", "exit": 2})
            ]
        );
        let stored: ReviewFinding =
            serde_json::from_str(&serde_json::to_string(&listed[0]).unwrap()).unwrap();
        assert_eq!(stored, listed[0], "persisted with its evidence");
        assert!(
            stored.description.contains("evidence: 2; false;"),
            "{}",
            stored.description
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
            (json!({"resolved_findings": 5}), "`resolved_findings`"),
        ];
        for (mut record, field) in cases {
            record["verdict"] = json!("fail");
            let why = normalize(&mut record).expect_err("refused");
            assert!(why.starts_with(field), "{why}");
            assert!(why.ends_with("no new reviewer is needed"), "{why}");
        }
    }

    #[test]
    fn fix_scope_labels_are_canonical_and_an_ambiguous_one_is_refused() {
        let labelled = |label: &str| {
            json!({"verdict": "fail", "head": HEAD, "findings": [
            {"title": "t", "blocking": true, "classification": label, "evidence": ["log"]}]})
        };
        let mut record = labelled(" Pre_Existing ");
        normalize(&mut record).unwrap();
        assert_eq!(record["findings"][0]["classification"], "pre-existing");
        let why = normalize(&mut labelled("pre-existing or regression")).unwrap_err();
        assert!(why.starts_with("`findings[0].classification`"), "{why}");
        normalize(&mut labelled("bug")).expect("an unrelated label is ignored");
    }
}
