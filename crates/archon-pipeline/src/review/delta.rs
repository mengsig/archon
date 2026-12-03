use super::{
    PriorRounds, Said, Value, Verdict, commit_of, finding_id, is_new_test_gap,
    keep_recorded_probes, labelled, states_failure, summary_json, validate_findings,
    wrapped_summary,
};
use std::collections::{BTreeSet, HashSet};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeltaHistory {
    pub reviewed_heads: BTreeSet<String>,
    pub first_reviewed: Option<String>,
    pub first_failed: Option<String>,
    pub latest_reviewed: Option<String>,
}

impl DeltaHistory {
    pub fn comparison_head(&self) -> Option<&str> {
        self.first_failed
            .as_deref()
            .or(self.first_reviewed.as_deref())
    }

    pub fn record(&mut self, head: &str, failed: bool) {
        assert!(!head.is_empty(), "a review names a commit");
        assert!(self.first_failed.is_none() || self.first_reviewed.is_some());
        self.first_reviewed.get_or_insert_with(|| head.to_owned());
        if failed {
            self.first_failed.get_or_insert_with(|| head.to_owned());
        }
        self.latest_reviewed = Some(head.to_owned());
        self.reviewed_heads.insert(head.to_owned());
    }
}

pub(super) fn read(
    summary: &str,
    structured: Option<&Value>,
    rounds: &PriorRounds,
) -> Option<Result<Verdict, String>> {
    let history = rounds.delta.as_ref()?;
    let json = summary_json(summary);
    let data = primary_result(summary, structured, json.as_ref())?;
    let (head, base) = (commit_of(data.get("head"))?, commit_of(data.get("base"))?);
    if same_commit(&head, &base)
        || !history
            .reviewed_heads
            .iter()
            .chain(&rounds.failed_heads)
            .any(|known| same_commit(known, &base))
    {
        return None;
    }
    let first = history.comparison_head().filter(|_| {
        history
            .latest_reviewed
            .as_deref()
            .is_some_and(|latest| same_commit(latest, &base))
    });
    let inner = wrapped_summary(summary);
    let inner_json = inner.as_deref().and_then(summary_json);
    let extras = [structured, json.as_ref(), inner_json.as_ref()];
    Some(
        judge(data, extras, rounds, (first, &base, &head)).and_then(|verdict| {
            verdict.claims_agree(summary, structured)?;
            if let Some(inner) = inner {
                verdict.claims_agree(&inner, None)?;
            }
            Ok(verdict)
        }),
    )
}

fn primary_result(
    summary: &str,
    structured: Option<&Value>,
    json: Option<&Value>,
) -> Option<Value> {
    if let Some(data) = structured.filter(|data| Said::as_worded(data).is_some()) {
        return Some(data.clone());
    }
    if let Some(json) = json.filter(|data| data.get("verdict").is_some()) {
        return Some(Verdict::json_fields(json.clone(), summary, structured));
    }
    let word = labelled(summary, "verdict")?;
    let mut data = structured
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for label in ["head", "base"] {
        if let Some(commit) = labelled(summary, label) {
            data.insert(label.into(), Value::from(commit));
        }
    }
    data.insert("verdict".into(), Value::from(word));
    Some(Value::Object(data))
}

fn gathered_findings(primary: &Value, extras: [Option<&Value>; 3]) -> Result<Vec<Value>, String> {
    let mut findings = Vec::new();
    let mut seen = HashSet::new();
    for data in std::iter::once(Some(primary)).chain(extras).flatten() {
        let Some(list) = data.get("findings").filter(|list| !list.is_null()) else {
            continue;
        };
        let list = list
            .as_array()
            .ok_or("a fix review gives `findings` as an array")?;
        validate_findings(Some(list))?;
        findings.extend(
            list.iter()
                .filter(|finding| !seen.contains(finding))
                .cloned(),
        );
        seen.extend(list);
    }
    assert!(
        seen.len() <= findings.len(),
        "every distinct finding is kept"
    );
    Ok(findings)
}

fn judge(
    mut data: Value,
    extras: [Option<&Value>; 3],
    rounds: &PriorRounds,
    (first, base, head): (Option<&str>, &str, &str),
) -> Result<Verdict, String> {
    if !matches!(Said::as_worded(&data), Some(Said::Pass | Said::Fail)) {
        return Err("a fix review gives `verdict` as `pass` or `fail`".to_owned());
    }
    let mut findings = gathered_findings(&data, extras)?;
    let fields = data.as_object_mut().expect("a verdict names its commits");
    let mut blocked = false;
    for finding in &mut findings {
        let blocks = blocks(finding, rounds, (first, base, head));
        if let Some(fields) = finding.as_object_mut() {
            fields.insert("blocking".into(), Value::Bool(blocks));
        }
        blocked |= blocks;
    }
    if !findings.is_empty() {
        fields.insert(
            "verdict".into(),
            Value::from(if blocked { "fail" } else { "pass" }),
        );
        fields.insert("findings".into(), Value::Array(findings));
    }
    keep_recorded_probes(&mut data, &rounds.probes);
    let verdict = Verdict::read(Some(&data))?;
    assert_eq!(
        verdict.head, head,
        "classifying preserves the reviewed head"
    );
    assert_eq!(
        verdict.base.as_deref(),
        Some(base),
        "classifying preserves the delta base"
    );
    Ok(verdict)
}

fn blocks(finding: &Value, rounds: &PriorRounds, heads: (Option<&str>, &str, &str)) -> bool {
    let continued = finding.get("id").and_then(finding_id);
    let class = finding.get("classification").and_then(Value::as_str);
    match class {
        Some("pre-existing") => {
            continued.is_some_and(|id| rounds.blockers.contains(id)) || !paired(finding, heads)
        }
        Some("regression" | "serious-security-or-data-loss") => true,
        None if is_new_test_gap(finding) => false,
        _ => !Said::is_advisory(finding),
    }
}

fn paired(finding: &Value, (first, base, head): (Option<&str>, &str, &str)) -> bool {
    let Some(first) = first.filter(|first| !same_commit(first, head)) else {
        return false;
    };
    let Some(pair) = finding
        .get("paired_heads")
        .filter(|_| states_failure(finding))
    else {
        return false;
    };
    let Some(path) = pair
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
    else {
        return false;
    };
    let location = finding.get("path").or_else(|| finding.get("file"));
    if location.is_some_and(|p| p.as_str() != Some(path)) {
        return false;
    }
    let (Some((_, old)), Some((line, delivered))) =
        (quote(pair, "first", first), quote(pair, "delivered", head))
    else {
        return false;
    };
    let same_line = finding
        .get("line")
        .is_none_or(|stated| stated.as_u64() == Some(line));
    let same_at_base =
        same_commit(first, base) || quote(pair, "base", base).is_some_and(|(_, code)| code == old);
    same_line && old == delivered && same_at_base
}

fn quote<'a>(pair: &'a Value, key: &str, expected: &str) -> Option<(u64, &'a str)> {
    let location = pair.get(key)?;
    let cited = commit_of(location.get("head"))?;
    let line = location.get("line")?.as_u64()?;
    if line == 0 || !full_commit(&cited) || !same_commit(&cited, expected) {
        return None;
    }
    let quote = location.get("quote")?.as_str()?;
    (!quote.trim().is_empty() && !quote.contains('\n')).then_some((line, quote))
}

fn same_commit(a: &str, b: &str) -> bool {
    a == b || (!full_commit(a) && b.starts_with(a)) || (!full_commit(b) && a.starts_with(b))
}

fn full_commit(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FIRST: &str = "1111111111111111111111111111111111111111";
    const BASE: &str = "2222222222222222222222222222222222222222";
    const HEAD: &str = "3333333333333333333333333333333333333333";
    const ID: &str = "agt_first:1";

    fn rounds() -> PriorRounds {
        let mut history = DeltaHistory::default();
        history.record(FIRST, true);
        history.record(BASE, false);
        PriorRounds {
            delta: Some(history),
            blockers: [ID.to_owned()].into(),
            ..PriorRounds::default()
        }
    }

    fn existing() -> Value {
        json!({"title": "An empty list panics", "blocking": true, "path": "src/list.rs",
            "classification": "pre-existing", "failure_scenario": "An empty list panics",
            "paired_heads": {"path": "src/list.rs",
                "first": {"head": FIRST, "line": 2, "quote": "list[0]"},
                "base": {"head": BASE, "line": 2, "quote": "list[0]"},
                "delivered": {"head": HEAD, "line": 3, "quote": "list[0]"}}})
    }

    fn verdict(rounds: &PriorRounds, findings: Vec<Value>) -> Verdict {
        let submitted = json!({"verdict": "fail", "base": BASE, "head": HEAD,
            "findings": findings, "resolved_findings": [ID]});
        Verdict::read_result_settling(
            "Review notes mention blocking findings.",
            Some(&submitted),
            (&rounds.blockers, rounds),
            &rounds.blockers,
        )
        .unwrap()
    }

    #[test]
    fn a_delta_uses_the_findings_even_when_the_report_says_fail() {
        let rounds = rounds();
        let advice = json!({"title": "Consider clearer names", "blocking": false});
        let pass = verdict(&rounds, vec![existing(), advice.clone()]);
        assert!(pass.pass);
        assert_eq!(pass.blocking, Some(0));
        assert_eq!(pass.resolved_findings, [ID]);
        assert!(verdict(&rounds, vec![advice]).pass);
        assert!(!verdict(&rounds, vec![]).pass, "a bare fail still stands");
    }

    #[test]
    fn a_mixed_delta_records_follow_ups_and_keeps_each_blocker() {
        let regression = json!({"title": "One item is skipped", "blocking": false,
            "classification": "regression", "delta_lines": "src/list.rs:8"});
        let serious = json!({"title": "The saved list is deleted", "blocking": false,
            "classification": "serious-security-or-data-loss"});
        let read = verdict(&rounds(), vec![existing(), regression, serious]);
        assert!(!read.pass);
        assert_eq!(read.blocking, Some(2));
        assert!(!read.listed_findings[0].blocking);
        assert!(read.listed_findings[1..].iter().all(|f| f.blocking));
    }

    #[test]
    fn alternate_and_split_results_keep_classified_blockers() {
        let serious = json!({"title": "Saved values disappear", "blocking": true,
            "classification": "serious-security-or-data-loss"});
        let status = json!({"status": "fail", "base": BASE, "head": HEAD, "findings": [serious]});
        let lines = format!("VERDICT: FAIL\nhead: {HEAD}\nbase: {BASE}");
        let blank = json!({"verdict": "pass", "base": BASE, "head": HEAD, "findings": []});
        let supplemental = json!({"findings": [serious]});
        let mixed = json!({"verdict": "fail", "base": BASE, "head": HEAD,
            "findings": [existing(), serious]})
        .to_string();
        let rounds = rounds();
        for (summary, structured, total) in [
            ("", &status, 1),
            (lines.as_str(), &supplemental, 1),
            ("", &blank, 0),
            (mixed.as_str(), &blank, 2),
            (mixed.as_str(), &supplemental, 2),
        ] {
            let read = Verdict::read_result_settling(
                summary,
                Some(structured),
                (&rounds.blockers, &rounds),
                &rounds.blockers,
            )
            .unwrap();
            assert_eq!(read.pass, total == 0, "{summary}, {structured}");
            assert_eq!(read.findings, Some(total));
            assert_eq!(read.blocking, Some(usize::from(total > 0)));
        }
    }

    #[test]
    fn a_recorded_failed_base_keeps_the_blocker_without_settle_timing() {
        let rounds = PriorRounds {
            delta: Some(DeltaHistory::default()),
            failed_heads: [BASE.to_owned()].into(),
            ..PriorRounds::default()
        };
        let read = verdict(&rounds, vec![existing()]);
        assert!(!read.pass);
        assert_eq!(read.blocking, Some(1));
    }

    #[test]
    fn an_older_delta_base_cannot_waive_a_defect_from_the_latest_fix() {
        let mut issue = existing();
        issue
            .as_object_mut()
            .unwrap()
            .get_mut("paired_heads")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("base");
        let submitted = json!({"verdict": "fail", "base": FIRST, "head": HEAD,
            "findings": [issue]});
        let rounds = rounds();
        let read = Verdict::read_result_settling(
            "",
            Some(&submitted),
            (&rounds.blockers, &rounds),
            &rounds.blockers,
        )
        .unwrap();
        assert!(!read.pass);
        assert_eq!(read.blocking, Some(1));
    }

    #[test]
    fn incomplete_or_wrong_comparisons_leave_blockers_in_place() {
        for (pointer, bad) in [
            ("/paired_heads/base", Value::Null),
            ("/paired_heads/first/head", json!(BASE)),
            (
                "/paired_heads/first/head",
                json!(format!("{FIRST}{}", "f".repeat(24))),
            ),
            ("/paired_heads/delivered/head", json!(BASE)),
            ("/paired_heads/delivered/line", json!(0)),
            ("/paired_heads/delivered/quote", json!("list.get(0)")),
            ("/paired_heads/path", json!("src/other.rs")),
            ("/failure_scenario", json!("")),
            ("/classification", Value::Null),
        ] {
            let mut issue = existing();
            *issue.pointer_mut(pointer).unwrap() = bad;
            let read = verdict(&rounds(), vec![issue]);
            assert!(!read.pass, "{pointer}");
            assert_eq!(read.blocking, Some(1), "{pointer}");
        }
        let mut wrong_line = existing();
        wrong_line["line"] = json!(55);
        let read = verdict(&rounds(), vec![wrong_line]);
        assert!(!read.pass && read.blocking == Some(1));
        let mut open = existing();
        open["id"] = json!(ID);
        let read = verdict(&rounds(), vec![open]);
        assert!(!read.pass, "a mandated fix cannot be deferred");
        assert!(read.resolved_findings.is_empty());
    }

    #[test]
    fn a_whole_read_or_legacy_contract_keeps_its_original_evidence_rules() {
        let mut current = rounds();
        let mut proven = existing();
        proven["citation"] = json!("Handle empty lists");
        proven["probe"] =
            json!({"command": "test empty", "expected": "empty result", "observed": "panic"});
        current.delta.as_mut().unwrap().reviewed_heads.clear();
        let legacy = PriorRounds::default();
        for rounds in [&current, &legacy] {
            let first_read = verdict(rounds, vec![proven.clone()]);
            assert!(!first_read.pass);
            assert_eq!(first_read.blocking, Some(1));
            let unproven = verdict(rounds, vec![existing()]);
            assert!(unproven.pass, "the probe rule still applies");
            assert_eq!(unproven.blocking, Some(0));
        }
    }
}
