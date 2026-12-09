//! The role verdict a reviewer wrote into its summary when it left `structured`
//! to Archon's assignment, bound to that assignment.

use serde_json::{Map, Value};

use super::RoleOutcome;

const VERDICT_LABEL: &str = "VERDICT:";

/// Opens a role result restated on one line, as a warm re-check gives it.
const RESULT_LABEL: &str = "Review result:";

/// Labels, lowercased without their colon, that name the verdict object they open.
const VERDICT_NAMES: [&str; 9] = [
    "review result",
    "result",
    "verdict",
    "final verdict",
    "verdict json",
    "outcome",
    "outcome json",
    "json",
    "structured result",
];

/// Markdown a reviewer wraps a label in.
const EMPHASIS: [char; 4] = ['*', '_', '`', '#'];

/// What ends the sentence before an inline `Review result:`.
const SENTENCE_ENDS: [char; 5] = ['.', '!', '?', ';', ')'];

/// What Archon writes into a reviewer's `structured` from its assignment.
const ASSIGNMENT_KEYS: [&str; 3] = ["assigned_role", "head", "base"];

/// `structured` replaced by the verdict JSON closing `summary`, when the reviewer left
/// `structured` to Archon's assignment. `Err` when that JSON names no head or contradicts
/// the verdict it follows or precedes.
pub(super) fn summary_verdict(
    summary: &str,
    structured: Option<&Value>,
) -> Result<Option<Value>, String> {
    if !assignment_only(structured) {
        return Ok(None);
    }
    let Some(given) = closing_verdict(summary)? else {
        return Ok(None);
    };
    assert!(
        states_outcome(&given),
        "only a stated outcome replaces structured"
    );
    if given.get("head").is_none_or(Value::is_null) {
        return Err("the verdict JSON closing the summary must name its reviewed `head`".into());
    }
    let bound = with_assignment(given, structured);
    assert!(
        structured
            .and_then(|data| data.get("assigned_role"))
            .is_none_or(|role| bound.get("assigned_role") == Some(role)),
        "a summary verdict keeps the role Archon assigned"
    );
    Ok(Some(bound))
}

/// Whether `structured` holds nothing the reviewer wrote: only what Archon assigned.
fn assignment_only(structured: Option<&Value>) -> bool {
    match structured {
        None | Some(Value::Null) => true,
        Some(Value::Object(fields)) => fields
            .keys()
            .all(|key| ASSIGNMENT_KEYS.contains(&key.as_str())),
        Some(_) => false,
    }
}

fn states_outcome(data: &Value) -> bool {
    data.is_object() && (data.get("outcome").is_some() || data.get("verdict").is_some())
}

fn verdict_object(text: &str) -> Option<Value> {
    let data = serde_json::from_str::<Value>(text.trim()).ok()?;
    states_outcome(&data).then_some(data)
}

/// The verdict object closing a summary.
struct Closing {
    /// Offset of the object's opening brace in the text searched.
    brace: usize,
    /// Whether Archon's own `Review result:` label opens it.
    result_label: bool,
    given: Value,
}

/// The verdict object that ends `summary` or comes right before its closing `VERDICT:`
/// line. The verdict line, else the last `VERDICT:` before the object, must agree with
/// it; with neither, only Archon's `Review result:` label marks it as the verdict.
fn closing_verdict(summary: &str) -> Result<Option<Value>, String> {
    let body = summary.trim_end();
    let last_start = body.rfind('\n').map_or(0, |at| at + 1);
    let closing = body[last_start..].trim();
    let closing = closing.starts_with(VERDICT_LABEL).then_some(closing);
    let text = match closing {
        Some(_) => body[..last_start].trim_end(),
        None => body,
    };
    let Some(found) = trailing_object(text) else {
        return Ok(None);
    };
    assert!(found.brace < text.len(), "the object opens inside the text");
    let said = match closing {
        Some(line) => RoleOutcome::from_final_line(line).ok_or("unreadable verdict line")?,
        None => match last_mention(&text[..found.brace]) {
            Some(said) => said?,
            None if found.result_label => return Ok(Some(found.given)),
            None => return Ok(None),
        },
    };
    match RoleOutcome::from_structured(Some(&found.given)) {
        Some(stated) if stated.is_accepted() != said.is_accepted() => Err(format!(
            "verdict `{said}` disagrees with outcome `{stated}` in the JSON closing the summary"
        )),
        _ => Ok(Some(found.given)),
    }
}

/// The verdict object ending `text` and opening one of its lines, alone or after a
/// label that names it the verdict.
fn trailing_object(text: &str) -> Option<Closing> {
    let starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(at, _)| at + 1))
        .collect();
    starts.into_iter().rev().find_map(|start| {
        let line = text[start..].split('\n').next().unwrap_or_default();
        let (label, offset) = opening(line)?;
        assert!(offset < line.len(), "the object opens on its line");
        if !names_verdict(label, previous_line(&text[..start])) {
            return None;
        }
        let given = verdict_object(&text[start + offset..])?;
        let result_label = plain(label).ends_with(RESULT_LABEL);
        Some(Closing {
            brace: start + offset,
            result_label,
            given,
        })
    })
}

/// The text before the object opening `line` and the object's offset in `line`: right
/// after the last `Review result:` on it, else at its first brace.
fn opening(line: &str) -> Option<(&str, usize)> {
    let labelled = line.rfind(RESULT_LABEL).and_then(|at| {
        let after = &line[at + RESULT_LABEL.len()..];
        let object = after.trim_start_matches(|c: char| c.is_whitespace() || EMPHASIS.contains(&c));
        object.starts_with('{').then(|| line.len() - object.len())
    });
    let brace = labelled.or_else(|| line.find('{'))?;
    assert!(!line.contains('\n'), "an object's opening is one line");
    assert!(line[brace..].starts_with('{'), "an object opens at a brace");
    Some((&line[..brace], brace))
}

/// Whether `label`, the text before an object on its line, names the object the verdict.
/// Prose before an inline `Review result:` must end its sentence; a bare object or label
/// may not follow an `intro` line that introduces it as something else, as an example.
fn names_verdict(label: &str, intro: &str) -> bool {
    assert!(
        !label.contains('\n') && !intro.contains('\n'),
        "a label and its intro are single lines"
    );
    let label = plain(label);
    if let Some(prose) = label.strip_suffix(RESULT_LABEL).map(plain)
        && !prose.is_empty()
    {
        return prose.ends_with(SENTENCE_ENDS);
    }
    let introduced_otherwise = plain(intro).ends_with(':') && !is_verdict_name(intro);
    (label.is_empty() || is_verdict_name(label)) && !introduced_otherwise
}

/// Whether `label` is a whole label naming the verdict, as `Outcome JSON:`.
fn is_verdict_name(label: &str) -> bool {
    let Some(name) = plain(label).strip_suffix(':') else {
        return false;
    };
    VERDICT_NAMES.contains(&name.trim().to_ascii_lowercase().as_str())
}

/// `text` without surrounding whitespace or markdown emphasis.
fn plain(text: &str) -> &str {
    text.trim()
        .trim_matches(|c: char| c.is_whitespace() || EMPHASIS.contains(&c))
}

/// The last non-empty line of `text`, empty for none.
fn previous_line(text: &str) -> &str {
    text.trim_end().rsplit('\n').next().unwrap_or_default()
}

/// The outcome the last `VERDICT:` in `text` names; `Err` when no outcome follows it.
fn last_mention(text: &str) -> Option<Result<RoleOutcome, String>> {
    let at = text.rfind(VERDICT_LABEL)?;
    let rest = text[at + VERDICT_LABEL.len()..].trim_start();
    let rest = rest.trim_start_matches(['*', '`']);
    let word: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .collect();
    Some(RoleOutcome::parse_word(&word).ok_or_else(|| format!("unreadable verdict `{word}`")))
}

/// `given` bound to the role and range Archon assigned. A head or base `given` states
/// otherwise moves the assigned one beside it, so the parse refuses the mismatch.
fn with_assignment(mut given: Value, structured: Option<&Value>) -> Value {
    let fields = given
        .as_object_mut()
        .expect("a stated verdict is an object");
    fields.remove("assigned_role");
    fields.remove("assigned_range");
    let Some(known) = structured.and_then(Value::as_object) else {
        return given;
    };
    if let Some(role) = known.get("assigned_role") {
        fields.insert("assigned_role".into(), role.clone());
    }
    let mut range = Map::new();
    for key in ["head", "base"] {
        let Some(assigned) = known.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
        match fields.get(key) {
            None | Some(Value::Null) => {
                fields.insert(key.into(), assigned.clone());
            }
            Some(stated) if stated != assigned => {
                range.insert(key.into(), assigned.clone());
            }
            Some(_) => {}
        }
    }
    if !range.is_empty() {
        fields.insert("assigned_range".into(), Value::Object(range));
    }
    given
}

#[cfg(test)]
mod tests {
    use super::super::{RoleOutcome, RoleVerdict, VerificationRole};
    use serde_json::{Value, json};

    const HEAD: &str = "40955168897bbd9d415ffdd84f5e742f50f4e40e";
    const BASE: &str = "2087897afeaff94fbdd40babaf3363b9a77c31cd";

    /// What Aether hands Archon for a reviewer that completed without `structured`.
    fn assigned(role: &str) -> Value {
        json!({"assigned_role": role, "head": HEAD, "base": BASE})
    }

    fn stated(role: &str, outcome: &str, findings: Value) -> Value {
        json!({"role": role, "outcome": outcome, "head": HEAD, "base": BASE,
            "findings": findings, "resolved_findings": []})
    }

    fn blocker() -> Value {
        json!([{"id": "F1", "blocking": true, "location": "api.py:28",
            "summary": "a malformed cursor raises TypeError", "evidence": "after=['x',1]"}])
    }

    fn advice() -> Value {
        json!([{"id": "R1", "blocking": false, "summary": "no fsync before replace"}])
    }

    fn parse(summary: &str, role: &str) -> Result<RoleVerdict, String> {
        RoleVerdict::parse("agt_reviewer", summary, Some(&assigned(role)))
    }

    /// A readable verdict on the assigned range.
    fn read(summary: &str, role: &str) -> RoleVerdict {
        let parsed = parse(summary, role).unwrap_or_else(|why| panic!("{why}: {summary}"));
        assert_eq!(
            (parsed.head.as_str(), parsed.base.as_deref()),
            (HEAD, Some(BASE))
        );
        assert!(parsed.coverage_error.is_none(), "{summary}");
        parsed
    }

    #[test]
    fn a_verdict_object_closing_the_summary_after_its_verdict_line_is_read() {
        // haiku bundle-3 and bundle-19 (no blank line), bundle-8 and bundle-1 (a blank
        // line), and bundle-4 (a `Review result:` line with a lowercase outcome).
        for (line, outcome, findings, gap) in [
            ("BLOCKED", "BLOCKED", blocker(), "\n"),
            (
                "ACCEPTED_WITH_RECOMMENDATIONS",
                "ACCEPTED_WITH_RECOMMENDATIONS",
                advice(),
                "\n\n",
            ),
            (
                "ACCEPTED_WITH_RECOMMENDATIONS",
                "accepted_with_recommendations",
                advice(),
                "\nReview result: ",
            ),
        ] {
            let json = stated("code_reviewer", outcome, findings);
            let summary = format!("Prose: VERDICT {line}.\n\nVERDICT: {line}{gap}{json}");
            let parsed = read(&summary, "code_reviewer");
            assert_eq!(parsed.outcome.as_str(), line);
            assert_eq!(
                (parsed.role, parsed.findings.len()),
                (VerificationRole::CodeReviewer, 1)
            );
        }
    }

    #[test]
    fn a_review_result_line_or_an_object_before_the_closing_verdict_line_is_read() {
        // haiku bundle-15 (lowercase outcome) and luna bundle-14 (implicit completion).
        let labelled = format!(
            "Prose.\n\nReview result: {}\n\nVERDICT: BLOCKED",
            stated("qa", "blocked", blocker())
        );
        let parsed = read(&labelled, "qa");
        assert_eq!(
            (parsed.role, parsed.outcome),
            (VerificationRole::Qa, RoleOutcome::Blocked)
        );
        assert!(parsed.findings[0].blocking);
        let leading = format!(
            "{}\n\nVERDICT: ACCEPTED",
            stated("code_reviewer", "ACCEPTED", json!([]))
        );
        let parsed = read(&leading, "code_reviewer");
        assert_eq!(parsed.outcome, RoleOutcome::Accepted);
        assert!(parsed.findings.is_empty());
    }

    #[test]
    fn an_object_closing_the_summary_alone_or_after_a_label_is_read() {
        // haiku bundle-17 (`Review result:` on its own line or ending a prose line),
        // bundle-22 (bare) and bundle-5 (`Outcome JSON:`), after prose naming the verdict.
        // An object in the prose before the inline label does not hide it.
        let json = stated("code_reviewer", "ACCEPTED_WITH_RECOMMENDATIONS", advice());
        let pretty = serde_json::to_string_pretty(&json).expect("a verdict serialises");
        for summary in [
            format!("Review done. Verdict: accepted with notes.\n\nReview result: {json}"),
            format!("Review done. VERDICT: ACCEPTED_WITH_RECOMMENDATIONS. No blockers.\n\n{json}"),
            format!("Review done. VERDICT: ACCEPTED_WITH_RECOMMENDATIONS.\n\nOutcome JSON: {json}"),
            format!("VERDICT: ACCEPTED_WITH_RECOMMENDATIONS.\n{pretty}"),
            format!("VERDICT: ACCEPTED_WITH_RECOMMENDATIONS\n\n**Outcome JSON:** {json}"),
            format!("Review done; no blockers. Review result: {json}"),
            format!("Tests passed for an empty object {{}}. Review result: {json}"),
        ] {
            let parsed = read(&summary, "code_reviewer");
            assert_eq!(parsed.outcome, RoleOutcome::AcceptedWithRecommendations);
            assert!(!parsed.findings[0].blocking, "{summary}");
        }
    }

    #[test]
    fn a_summary_verdict_is_held_to_its_verdict_head_and_assignment() {
        let accepted = stated("code_reviewer", "ACCEPTED", json!([]));
        let headless = json!({"role": "code_reviewer", "outcome": "ACCEPTED", "findings": []});
        let refused = [
            format!("VERDICT: BLOCKED\n{accepted}"),
            format!("Review result: {accepted}\nVERDICT: BLOCKED"),
            format!("VERDICT: MAYBE\n{accepted}"),
            format!("I found a blocker. VERDICT: BLOCKED.\n\n{accepted}"),
            format!("VERDICT: BLOCKED, a regression remains. Review result: {accepted}"),
            format!("VERDICT: ACCEPTED\n{headless}"),
        ];
        for summary in refused {
            assert!(parse(&summary, "code_reviewer").is_err(), "{summary}");
        }
        assert!(parse(&format!("VERDICT: ACCEPTED\n{accepted}"), "qa").is_err());
        let blocked = stated("code_reviewer", "BLOCKED", blocker());
        let restated = format!("Earlier:\nReview result: {accepted}\nVERDICT: BLOCKED\n{blocked}");
        let parsed = read(&restated, "code_reviewer");
        assert_eq!(
            parsed.outcome,
            RoleOutcome::Blocked,
            "the closing verdict wins"
        );
        let elsewhere = json!({"assigned_role": "code_reviewer", "head": "abcdef1234567"});
        let summary = format!("VERDICT: ACCEPTED\n{accepted}");
        let other = RoleVerdict::parse("agt_reviewer", &summary, Some(&elsewhere)).unwrap();
        assert!(other.coverage_error.is_some(), "another head than assigned");
        let advised = stated("code_reviewer", "ACCEPTED", blocker());
        let parsed = read(&format!("VERDICT: ACCEPTED\n{advised}"), "code_reviewer");
        assert_eq!(
            parsed.outcome,
            RoleOutcome::Blocked,
            "a listed blocker blocks"
        );
    }

    #[test]
    fn an_example_glued_json_or_reviewer_metadata_is_never_read_as_a_verdict() {
        let accepted = stated("code_reviewer", "ACCEPTED", json!([]));
        let unread = [
            // luna bundle-14's QA: the object and its verdict words share a line.
            format!("{}Verdict: BLOCKED.", stated("qa", "BLOCKED", blocker())),
            format!("Example:\n```text\nReview result: {accepted}\n```\nI could not review it."),
            format!("Example:\n```json\n{accepted}\n```\nI never ran this review."),
            format!("{accepted}\nVERDICT: BLOCKED\nI found a blocking regression."),
            "No blocking findings.\n\nVERDICT: ACCEPTED".to_owned(),
            // An object only an example label, intro or nothing marks as the verdict.
            format!("Review done.\n{accepted}"),
            format!("VERDICT: ACCEPTED\nExample: {accepted}"),
            format!("VERDICT: ACCEPTED\nHere is the verdict format:\n{accepted}"),
            format!("Example: Review result: {accepted}"),
            format!("Here is an example:\nReview result: {accepted}"),
            format!("VERDICT: ACCEPTED\nExample:\n{accepted}\nVERDICT: ACCEPTED"),
        ];
        for summary in unread {
            assert!(parse(&summary, "code_reviewer").is_err(), "{summary}");
        }
        let summary = format!("VERDICT: ACCEPTED\n{accepted}");
        for (key, value) in [
            ("role", json!("qa")),
            ("resolutions", json!([{"id": "R1", "resolved": false}])),
            ("assigned_range", json!({"head": "abcdef1234567"})),
        ] {
            let mut structured = assigned("code_reviewer");
            structured[key] = value;
            let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&structured));
            assert!(
                read.is_err(),
                "the reviewer's own `{key}` keeps its structured"
            );
        }
        let mut structured = stated("code_reviewer", "BLOCKED", blocker());
        structured["assigned_role"] = json!("code_reviewer");
        let summary = format!("Review result: {accepted}");
        let read = RoleVerdict::parse("agt_reviewer", &summary, Some(&structured)).unwrap();
        assert_eq!(
            read.outcome,
            RoleOutcome::Blocked,
            "structured states the verdict"
        );
    }

    #[test]
    fn an_entry_listed_as_resolved_is_resolved_unless_it_says_otherwise() {
        // haiku bundle-22: objects under `resolved_findings` with evidence and no flag.
        let mut data = stated("code_reviewer", "ACCEPTED", json!([]));
        data["resolved_findings"] = json!([
            {"id": "R1", "evidence": "next_id is assigned after the check"},
            {"id": "R2", "status": "open"},
            {"id": "R3", "resolved": false},
        ]);
        let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data)).unwrap();
        assert_eq!(read.resolved_findings, ["R1"]);
        assert_eq!(read.unresolved_findings, ["R2", "R3"]);
        let mut data = stated("code_reviewer", "ACCEPTED", json!([]));
        data.as_object_mut().unwrap().remove("resolved_findings");
        data["resolutions"] = json!([{"id": "R1", "evidence": "a neutral list says neither"}]);
        let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data));
        assert!(read.is_err(), "a neutral resolution must state its status");
        for malformed in [
            json!({"id": "R1", "resolved": "false"}),
            json!({"id": "R1", "status": 5}),
        ] {
            let mut data = stated("code_reviewer", "ACCEPTED", json!([]));
            data["resolved_findings"] = json!([malformed]);
            let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data));
            assert!(
                read.is_err(),
                "a malformed flag never resolves: {malformed}"
            );
        }
    }

    #[test]
    fn a_resolution_names_its_id_alone_or_before_its_evidence() {
        // luna bundle-10: `"R1: <evidence>"` resolved R1.
        let mut data = stated("code_reviewer", "ACCEPTED", json!([]));
        data["resolved_findings"] = json!(["R1: cursor positions are now validated", "agt_a:2"]);
        let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data)).unwrap();
        assert_eq!(read.resolved_findings, ["R1", "agt_a:2"]);
        for vague in ["Fixed the cursor bug", "R1 is fixed now", "R 1: fixed"] {
            data["resolved_findings"] = json!([vague]);
            let read = RoleVerdict::parse("agt_reviewer", "VERDICT: ACCEPTED", Some(&data));
            assert!(read.is_err(), "{vague}");
        }
    }
}
