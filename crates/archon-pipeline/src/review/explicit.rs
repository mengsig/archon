//! The adaptive reviewer's decision: its record's `verdict`, or else the end
//! of its final message, which [`ending`] reads; the two must not disagree.

mod ending;

use super::{ReviewFinding, Value, Verdict, commit_of};
use ending::Stated;

const REQUIRED: &str = "end your final message with exactly VERDICT: PASS or VERDICT: FAIL";

/// The decision the end of `message` states, by itself.
pub fn explicit_verdict(message: &str) -> Result<bool, String> {
    match ending::read(message).stated {
        Stated::Verdict(pass) => Ok(pass),
        Stated::Nothing | Stated::Unreadable => Err(REQUIRED.to_owned()),
    }
}

/// The reviewer's decision: its record's `verdict` when it states one, which
/// the end of `message` must not contradict; else what that end states.
pub fn explicit_decision(message: &str, structured: Option<&Value>) -> Result<bool, String> {
    let end = ending::read(message);
    same_findings(structured, end.json.as_ref())?;
    let Some(word) = structured.and_then(|s| s.get("verdict")) else {
        let record = structured.filter(|s| states(s)).or(end.json.as_ref());
        return match end.stated {
            Stated::Verdict(pass) => Ok(pass),
            // A record that marks a blocker and states no verdict has failed.
            Stated::Nothing if record.is_some_and(marks_blocker) => Ok(false),
            Stated::Nothing | Stated::Unreadable => Err(REQUIRED.to_owned()),
        };
    };
    let recorded = ending::decision_word(word)
        .ok_or_else(|| format!("the record's verdict {word} is not \"pass\" or \"fail\""))?;
    match end.stated {
        Stated::Nothing => Ok(recorded),
        Stated::Verdict(said) if said == recorded => Ok(recorded),
        Stated::Verdict(_) | Stated::Unreadable => Err(format!(
            "the record's verdict {word} disagrees with the message's final verdict; {REQUIRED}"
        )),
    }
}

/// Whether `record` lists a finding its reviewer marked `"blocking": true`.
fn marks_blocker(record: &Value) -> bool {
    record
        .get("findings")
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|f| blocking_flag(f) == Some(true)))
}

/// Whether a record states the decision or its findings.
fn states(data: &Value) -> bool {
    data.get("verdict").is_some() || data.get("findings").is_some()
}

/// A record and a final JSON that both list findings must list the same ones,
/// so findings the record omits cannot hide a blocker the message reports.
fn same_findings(structured: Option<&Value>, json: Option<&Value>) -> Result<(), String> {
    let (Some(record), Some(listed)) = (structured.filter(|s| states(s)), json) else {
        return Ok(());
    };
    let Some(findings) = listed.get("findings") else {
        return Ok(());
    };
    // A record that omits `findings` lists none, as an empty array does.
    let none = Value::Array(Vec::new());
    match record.get("findings").unwrap_or(&none) == findings {
        true => Ok(()),
        false => Err(format!(
            "the record's findings differ from those in the message's final JSON; {REQUIRED}"
        )),
    }
}

/// The review record: the reviewer's `structured` when it states a verdict or
/// findings, else the JSON object its final message ends with, else `structured`.
pub fn explicit_record(message: &str, structured: Option<&Value>) -> Option<Value> {
    if let Some(record) = structured.filter(|data| states(data)) {
        return Some(record.clone());
    }
    let json = ending::read(message).json;
    debug_assert!(
        json.as_ref().is_none_or(Value::is_object),
        "a final JSON is an object"
    );
    json.or_else(|| structured.cloned())
}

pub fn explicit_blocker(data: &Value) -> bool {
    data.get("findings")
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|f| evidenced_blocker(f, false)))
}

fn blocking_flag(finding: &Value) -> Option<bool> {
    finding.get("blocking").and_then(Value::as_bool)
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn evidenced_blocker(finding: &Value, later: bool) -> bool {
    let eligible = matches!(
        text(finding, "category"),
        Some("correctness" | "safety" | "security" | "data-loss" | "brief" | "operator-rule")
    );
    let major = text(finding, "severity") == Some("major") && text(finding, "impact").is_some();
    let proof = text(finding, "trace").is_some()
        || ["command", "expected", "observed"]
            .iter()
            .all(|k| text(&finding["probe"], k).is_some());
    blocking_flag(finding) == Some(true)
        && eligible
        && (!later || major)
        && text(finding, "failure_scenario").is_some()
        && text(finding, "path").is_some()
        && finding["line"].as_u64().is_some_and(|n| n > 0)
        && proof
        && text(finding, "suggested_patch").is_some()
        && finding["siblings"].as_array().is_some_and(|sites| {
            sites
                .iter()
                .all(|s| s.as_str().is_some_and(|s| !s.trim().is_empty()))
        })
}

fn finding(value: &Value, later: bool) -> Option<ReviewFinding> {
    if blocking_flag(value).is_none() && super::describe(value).is_none() {
        return None;
    }
    let mut finding = ReviewFinding::from_value(value);
    finding.blocking = evidenced_blocker(value, later);
    if finding.blocking {
        finding
            .description
            .push_str(&format!(" — evidence: {value}"));
    }
    Some(finding)
}

/// The IDs `data` resolves at `head`. A passing reviewer's pass is its evidence;
/// any other resolution must state its own.
fn resolutions(data: Option<&Value>, head: &str, pass: bool) -> Vec<String> {
    data.and_then(|s| s["resolved_findings"].as_array())
        .into_iter()
        .flatten()
        .filter(|entry| {
            commit_of(entry.get("head")).is_some_and(|reported| head.starts_with(&reported))
                && (pass || text(entry, "evidence").is_some())
                && matches!(text(entry, "status"), None | Some("resolved" | "withdrawn"))
        })
        .filter_map(|entry| text(entry, "id").map(str::to_owned))
        .collect()
}

/// The commit every source names as `label`, from its own field or its
/// `assigned_range`; `Err` when two name different commits.
fn coordinate(sources: &[&Value], label: &str) -> Result<Option<String>, String> {
    let mut found: Option<String> = None;
    for data in sources {
        for value in [&data[label], &data["assigned_range"][label]] {
            if value.is_null() {
                continue;
            }
            let commit = commit_of(Some(value))
                .ok_or_else(|| format!("review coverage has an unresolved {label} {value}"))?;
            super::same_commit(
                label,
                found.as_ref(),
                Some(commit.clone()),
                "record or final JSON",
            )?;
            if found
                .as_ref()
                .is_none_or(|known| commit.len() > known.len())
            {
                found = Some(commit);
            }
        }
    }
    debug_assert!(found.as_ref().is_none_or(|c| !c.is_empty()));
    Ok(found)
}

/// The sources that may name the reviewed range: the record and the final JSON.
fn range_sources<'a>(structured: Option<&'a Value>, json: Option<&'a Value>) -> Vec<&'a Value> {
    structured.into_iter().chain(json).collect()
}

/// The head and base the review states, or why they cannot be read.
pub fn stated_range(message: &str, structured: Option<&Value>) -> Value {
    let json = ending::read(message).json;
    let sources = range_sources(structured, json.as_ref());
    let field = |label| match coordinate(&sources, label) {
        Ok(value) => serde_json::json!(value),
        Err(why) => Value::String(why),
    };
    serde_json::json!({"head":field("head"), "base":field("base")})
}

impl Verdict {
    /// Read the decision independently of the evidence of which diff it covered.
    pub fn explicit(summary: &str, structured: Option<&Value>) -> Result<Self, String> {
        Self::explicit_round(summary, structured, false)
    }

    pub fn explicit_round(
        summary: &str,
        structured: Option<&Value>,
        later: bool,
    ) -> Result<Self, String> {
        Self::parse_explicit(summary, structured, Some(later))
    }

    /// Preserve the contract of reviews issued before the evidence fields were introduced.
    pub fn legacy_explicit(summary: &str, structured: Option<&Value>) -> Result<Self, String> {
        Self::parse_explicit(summary, structured, None)
    }

    fn parse_explicit(
        summary: &str,
        structured: Option<&Value>,
        later: Option<bool>,
    ) -> Result<Self, String> {
        let pass = explicit_decision(summary, structured)?;
        let json = ending::read(summary).json;
        let sources = range_sources(structured, json.as_ref());
        let reported_head = coordinate(&sources, "head");
        let reported_base = coordinate(&sources, "base");
        let mut coverage_error = reported_head
            .as_ref()
            .err()
            .or(reported_base.as_ref().err())
            .cloned();
        let head = reported_head.ok().flatten().unwrap_or_else(|| {
            coverage_error.get_or_insert_with(|| "the reviewed commit is unavailable".into());
            "unattributed".into()
        });
        let base = reported_base.ok().flatten();
        let record = explicit_record(summary, structured);
        let structured = record.as_ref();
        let list = structured.and_then(|s| s.get("findings")?.as_array());
        let findings: Vec<_> = list
            .into_iter()
            .flatten()
            .filter_map(|value| {
                let mut f = finding(value, later.unwrap_or(false))?;
                if later.is_none() {
                    f.blocking = blocking_flag(value) == Some(true);
                }
                Some(f)
            })
            .collect();
        let effective_pass = pass
            || (later.is_some() && !findings.is_empty() && findings.iter().all(|f| !f.blocking));
        let mut review =
            Self::from_findings(effective_pass, head, base, findings, list.is_some(), None);
        // Only a declared pass that still passes with its findings waives closure evidence.
        let resolved = if later.is_some() {
            resolutions(structured, &review.head, pass && review.pass)
        } else {
            ReviewFinding::resolved(structured.and_then(|s| s.get("resolved_findings")))
        };
        review.trivial_commits = super::trivial_commits(structured)?;
        review.resolved_findings = resolved;
        review.coverage_error = coverage_error;
        Ok(review)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "1234567890abcdef";

    #[test]
    fn only_the_end_of_the_message_decides() {
        for (text, expected) in [
            ("VERDICT: PASS", Some(true)),
            ("**VERDICT: FAIL**", Some(false)),
            ("VERDICT: PASS\nFollow-up noted.", None),
            ("VERDICT: PASS\nVERDICT: FAIL because tests failed", None),
            ("VERDICT: PASS if CI is green", None),
            ("", None),
            ("VERDICT: PASS\nVERDICT: FAIL", None),
            (r#"{"verdict":"pass","head":"1234567"}"#, Some(true)),
            (r#"{"review":{"verdict":"pass"}}"#, None),
        ] {
            assert_eq!(explicit_verdict(text).ok(), expected, "{text:?}");
        }
    }

    #[test]
    fn the_record_verdict_wins_and_must_agree_with_the_ending() {
        let pass = json!({"verdict":"pass","head":HEAD,"findings":[]});
        let fail = json!({"verdict":"FAIL","head":HEAD,"findings":[]});
        assert_eq!(explicit_decision("Reviewed.", Some(&pass)), Ok(true));
        assert_eq!(explicit_decision("VERDICT: PASS", Some(&pass)), Ok(true));
        assert_eq!(explicit_decision("Reviewed.", Some(&fail)), Ok(false));
        assert!(explicit_decision("**VERDICT: PASS**", Some(&fail)).is_err());
        assert!(explicit_decision(r#"{"verdict":"fail"}"#, Some(&pass)).is_err());
        for word in [json!("unable"), json!(null), json!(true), json!("approved")] {
            let odd = json!({"verdict":word,"head":HEAD,"findings":[]});
            assert!(
                explicit_decision("VERDICT: PASS", Some(&odd)).is_err(),
                "{word}"
            );
        }
        assert!(Verdict::explicit("VERDICT: PASS", Some(&fail)).is_err());
        assert!(!Verdict::explicit("Reviewed.", Some(&fail)).unwrap().pass);
        assert_eq!(
            explicit_decision("Submitted the review verdict.", Some(&fail)),
            Ok(false)
        );
        assert_eq!(
            explicit_decision(
                "Submitted the review verdict after the tests passed.",
                Some(&fail)
            ),
            Ok(false)
        );
        assert_eq!(
            explicit_decision("Submitted the review verdict.", Some(&pass)),
            Ok(true)
        );
        assert_eq!(
            explicit_decision(
                "Submitted the review verdict after the tests passed.",
                Some(&pass)
            ),
            Ok(true)
        );
        assert!(explicit_decision("Submitted the review verdict.", None).is_err());
        for trailing in [
            "VERDICT: FAIL\nOne blocker: retry drops pending writes.",
            "VERDICT: PASS\nPending CI, though.",
            "```json\n{\"verdict\":\"fail\",\"head\":\"1234567890abcdef\",\"findings\":[]}\n```\nFix before shipping.",
            "Final verdict is FAIL.",
            "The verdict is FAIL.",
            "The verdict is a failure.",
            "The verdict is that this change fails review.",
        ] {
            assert_eq!(
                explicit_decision(trailing, Some(&pass)),
                Ok(true),
                "{trailing:?}"
            );
            assert!(explicit_decision(trailing, None).is_err(), "{trailing:?}");
        }
    }

    #[test]
    fn a_final_json_is_the_record_only_when_the_reviewer_recorded_none() {
        let json = json!({"verdict":"fail","head":HEAD,"base":"abcdef0","findings":[major()]});
        let message = format!("Review verdict: **fail**\n```json\n{json}\n```");
        let assigned = json!({"head":HEAD});
        for structured in [None, Some(&assigned)] {
            let review = Verdict::explicit(&message, structured).unwrap();
            assert!(!review.pass);
            assert_eq!(review.blocking, Some(1));
            assert_eq!(review.base.as_deref(), Some("abcdef0"));
            assert!(review.coverage_error.is_none());
        }
        let recorded = json!({"verdict":"fail","head":HEAD,"findings":[]});
        assert_eq!(explicit_record(&message, Some(&recorded)), Some(recorded));
    }

    #[test]
    fn a_head_named_anywhere_must_be_the_assigned_head() {
        let other = "fedcba9876543210";
        let json = json!({"verdict":"pass","head":other,"findings":[]}).to_string();
        let assigned = json!({"head":HEAD});
        let recorded = json!({"verdict":"pass","head":HEAD,"findings":[]});
        let moved =
            json!({"verdict":"pass","head":other,"findings":[],"assigned_range":{"head":HEAD}});
        for (message, structured) in [
            (json.as_str(), &assigned),
            (json.as_str(), &recorded),
            ("VERDICT: PASS", &moved),
        ] {
            let review = Verdict::explicit(message, Some(structured)).unwrap();
            assert!(review.coverage_error.is_some(), "{message} {structured}");
        }
        assert!(
            stated_range(&json, Some(&assigned))["head"]
                .as_str()
                .unwrap()
                .contains("two commits")
        );
        let same = json!({"verdict":"pass","head":&HEAD[..7],"findings":[]}).to_string();
        let review = Verdict::explicit(&same, Some(&assigned)).unwrap();
        assert!(review.pass && review.coverage_error.is_none());
        assert_eq!(review.head, HEAD);
    }

    #[test]
    fn a_final_json_cannot_hide_another_head_or_a_blocker_from_the_record() {
        let other = "fedcba9876543210";
        let recorded = json!({"verdict":"pass","head":HEAD,"findings":[]});
        let moved = json!({"head":other,"findings":[]}).to_string();
        let review = Verdict::explicit(&format!("Done.\n{moved}"), Some(&recorded)).unwrap();
        assert!(
            review.coverage_error.is_some(),
            "a verdict-less JSON still names a head"
        );
        let advisory = json!({"head":HEAD,"findings":[{"title":"rename","blocking":false}]});
        let failing = json!({"verdict":"fail","head":HEAD,"findings":[major()]});
        for later in [false, true] {
            let read = Verdict::explicit_round(&failing.to_string(), Some(&advisory), later);
            assert!(read.is_err(), "findings that differ are unreadable");
        }
        let pass = json!({"verdict":"pass","head":HEAD,"findings":[]});
        let label = format!("VERDICT: PASS\n{failing}");
        assert!(explicit_decision(&label, Some(&pass)).is_err());
        assert!(explicit_decision(&format!("VERDICT: FAIL\n{failing}"), None) == Ok(false));
    }

    #[test]
    fn a_delta_never_widens_to_a_whole_read() {
        for word in ["PASS", "FAIL"] {
            for data in [
                Value::Null,
                json!({"head":HEAD, "base":42}),
                json!({"head":HEAD, "base":"1234567", "assigned_range":{"base":"abcdef0"}}),
                json!({"head":"opaque", "assigned_range":{"head":HEAD}}),
            ] {
                let review = Verdict::explicit(&format!("VERDICT: {word}"), Some(&data)).unwrap();
                assert_eq!(review.pass, word == "PASS");
                assert!(review.coverage_error.is_some());
            }
        }
    }

    #[test]
    fn only_structured_or_assigned_coordinates_establish_coverage() {
        let summary = r#"{"head":"abcdef1","base":"abcdef0"}
head: abcdef1
base: abcdef0
Review range:
```json
{"head":"abcdef1","base":"abcdef0"}
```
Range noted.
VERDICT: PASS"#;
        let range = json!({"head":HEAD,"base":"1234567"});
        for data in [range.clone(), json!({"assigned_range":range})] {
            let review = Verdict::explicit(summary, Some(&data)).unwrap();
            assert!(review.pass && review.coverage_error.is_none());
            assert_eq!(review.head, HEAD);
            assert_eq!(review.base.as_deref(), Some("1234567"));
        }
        let review = Verdict::explicit(summary, None).unwrap();
        assert!(review.pass && review.coverage_error.is_some());
        let adjacent = summary.replace("Range noted.\n", "");
        let review = Verdict::explicit(&adjacent, Some(&range)).unwrap();
        assert!(
            review.coverage_error.is_some(),
            "the final JSON names another head"
        );
    }

    #[test]
    fn evidence_free_blocking_flags_become_follow_ups() {
        let blocked = json!({"findings":[{"title":"crashes", "blocking":true}]});
        let summary = format!(
            "Only non-blocking findings remain.\n```json\n{blocked}\n```\n{blocked}\nVERDICT: PASS"
        );
        let meta =
            json!({"findings":[{}, {"title":"follow up"}, {"blocking":"true"}], "status":"failed"});
        assert!(Verdict::explicit(&summary, Some(&meta)).is_err());
        let plain = "Only non-blocking findings remain.\nVERDICT: PASS";
        let parsed = Verdict::explicit(plain, Some(&meta)).unwrap();
        assert!(parsed.pass);
        assert_eq!(parsed.findings, Some(1));
        let parsed = Verdict::explicit(&summary, Some(&blocked)).unwrap();
        assert!(parsed.pass);
        assert_eq!(parsed.blocking, Some(0));
        assert_eq!(parsed.listed_findings[0].description, "crashes");
    }

    fn major() -> Value {
        json!({"blocking":true,"title":"write lost","category":"data-loss",
            "failure_scenario":"a retry discards pending writes","path":"src/retry.rs","line":12,
            "trace":"timeout -> retry -> empty queue","suggested_patch":"retain pending writes",
            "siblings":["src/recovery.rs:18"],"severity":"major","impact":"operator changes are lost"})
    }

    #[test]
    fn every_required_piece_of_blocker_evidence_is_checked() {
        let classify = |f: Value, later| {
            let record = json!({"head":HEAD,"findings":[f]});
            Verdict::explicit_round("VERDICT: FAIL", Some(&record), later).unwrap()
        };
        for field in [
            "failure_scenario",
            "path",
            "line",
            "trace",
            "suggested_patch",
            "siblings",
            "category",
        ] {
            let mut finding = major();
            finding.as_object_mut().unwrap().remove(field);
            let verdict = classify(finding, false);
            assert!(verdict.pass, "{field}");
            assert_eq!(verdict.blocking, Some(0));
        }
        let mut observed = major();
        observed.as_object_mut().unwrap().remove("impact");
        assert!(!classify(observed.clone(), false).pass);
        assert!(classify(observed, true).pass);
        let verified = classify(major(), true);
        assert!(!verified.pass);
        assert!(verified.blocking_findings[0].contains("src/recovery.rs:18"));
    }

    #[test]
    fn a_record_marking_a_blocker_without_a_verdict_reads_as_a_fail() {
        let marked =
            json!({"head":HEAD,"findings":[{"title":"retry drops writes","blocking":true}]});
        let summary = "FAIL review of the change: retry drops pending writes.";
        assert_eq!(explicit_decision(summary, Some(&marked)), Ok(false));
        let evidenced = json!({"head":HEAD,"findings":[major()]});
        let review = Verdict::explicit(summary, Some(&evidenced)).unwrap();
        assert!(!review.pass, "an evidenced blocker fails");
        assert_eq!(review.blocking, Some(1));
        let downgraded = Verdict::explicit(summary, Some(&marked)).unwrap();
        assert!(downgraded.pass, "an unevidenced blocker stays a follow-up");
        let ending = format!("Reviewed.\n{marked}");
        assert_eq!(
            explicit_decision(&ending, None),
            Ok(false),
            "a final JSON record"
        );
        assert_eq!(explicit_decision("VERDICT: PASS", Some(&marked)), Ok(true));
        let hedged = "VERDICT: PASS if CI is green";
        assert_eq!(explicit_decision(hedged, Some(&marked)), Ok(false));
        let contradicted = "VERDICT: PASS\nVERDICT: FAIL";
        assert!(
            explicit_decision(contradicted, Some(&marked)).is_err(),
            "re-asked"
        );
        for unmarked in [
            json!({"head":HEAD,"findings":[]}),
            json!({"head":HEAD,"findings":[{"title":"naming","blocking":false}]}),
            json!({"head":HEAD}),
        ] {
            assert!(
                explicit_decision(summary, Some(&unmarked)).is_err(),
                "{unmarked}"
            );
            assert!(
                explicit_decision(hedged, Some(&unmarked)).is_err(),
                "{unmarked}"
            );
        }
    }

    #[test]
    fn a_passing_delta_resolves_the_ids_it_names_at_its_head() {
        let id = "agt_01M98HVKZ4E2R1JR4JFF6APB0V:1";
        let named = json!({"verdict":"PASS","head":HEAD,"base":"abcdef0",
            "resolved_findings":[{"id":id,"head":&HEAD[..7]}, {"id":"elsewhere:1","head":"fedcba9"}]});
        let summary = "Delta review of the fix.\nFinal verdict PASS.";
        let review = Verdict::explicit_round(summary, Some(&named), true).unwrap();
        assert!(review.pass);
        assert_eq!(review.resolved_findings, vec![id.to_owned()]);
        let wrap_up = json!({"verdict":"PASS","head":HEAD,"base":"abcdef0","findings":[]});
        let review = Verdict::explicit_round(&wrap_up.to_string(), Some(&named), true).unwrap();
        assert!(review.pass, "an empty findings list matches an omitted one");
        assert_eq!(review.resolved_findings, vec![id.to_owned()]);
        let listed = json!({"verdict":"PASS","head":HEAD,"findings":[major()]});
        assert!(
            Verdict::explicit_round(&listed.to_string(), Some(&named), true).is_err(),
            "a final JSON listing a finding the record omits still disagrees"
        );
        let mut failed = named.clone();
        failed["verdict"] = json!("fail");
        failed["findings"] = json!([{"title":"still drops writes","blocking":true}]);
        let review = Verdict::explicit_round("Delta.", Some(&failed), true).unwrap();
        assert!(
            review.resolved_findings.is_empty(),
            "a fail's closure states evidence"
        );
        let mut blocked = named.clone();
        blocked["findings"] = json!([major()]);
        let review = Verdict::explicit_round(summary, Some(&blocked), true).unwrap();
        assert!(!review.pass, "an evidenced blocker fails the declared pass");
        assert!(
            review.resolved_findings.is_empty(),
            "so its closure states evidence"
        );
        failed["resolved_findings"][0]["evidence"] = json!("The retry test keeps the write.");
        let review = Verdict::explicit_round("Delta.", Some(&failed), true).unwrap();
        assert_eq!(review.resolved_findings, vec![id.to_owned()]);
    }

    #[test]
    fn status_and_shape_do_not_decide_the_verdict() {
        let advisory = "Only non-blocking findings remain.\nVERDICT: PASS";
        for meta in [
            Value::Null,
            json!([]),
            json!({"status":"failed","findings":42}),
            json!({"findings":[{"blocking":false}]}),
        ] {
            let parsed = Verdict::explicit(advisory, Some(&meta)).unwrap();
            assert!(parsed.pass);
            assert!(parsed.coverage_error.is_some());
        }
        assert!(Verdict::explicit("Done.", Some(&json!({"status":"passed"}))).is_err());
    }
}
