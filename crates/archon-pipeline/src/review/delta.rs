use super::{
    PriorRounds, Said, Value, Verdict, commit_of, finding_id, is_new_test_gap,
    keep_recorded_probes, states_failure, summary_json, validate_findings,
};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeltaHistory {
    pub reviewed_heads: BTreeSet<String>,
    pub first_reviewed: Option<String>,
    pub first_failed: Option<String>,
}

impl DeltaHistory {
    pub fn comparison_head(&self) -> Option<&str> {
        self.first_failed
            .as_deref()
            .or(self.first_reviewed.as_deref())
    }

    pub fn record(&mut self, head: &str, failed: bool) {
        assert!(!head.is_empty(), "a review names a commit");
        self.first_reviewed.get_or_insert_with(|| head.to_owned());
        if failed {
            self.first_failed.get_or_insert_with(|| head.to_owned());
        }
        self.reviewed_heads.insert(head.to_owned());
        assert!(
            self.comparison_head().is_some(),
            "the first review is known"
        );
    }
}

pub(super) fn read(
    summary: &str,
    structured: Option<&Value>,
    rounds: &PriorRounds,
) -> Option<Result<Verdict, String>> {
    let history = rounds.delta.as_ref()?;
    let json;
    let data = match structured.filter(|data| data.get("verdict").is_some()) {
        Some(data) => data,
        None => {
            json = summary_json(summary)?;
            &json
        }
    };
    let (head, base) = (commit_of(data.get("head"))?, commit_of(data.get("base"))?);
    if same_commit(&head, &base)
        || !history
            .reviewed_heads
            .iter()
            .any(|known| same_commit(known, &base))
    {
        return None;
    }
    Some(judge(
        summary,
        data,
        rounds,
        (history.comparison_head(), &base, &head),
    ))
}

fn judge(
    summary: &str,
    data: &Value,
    rounds: &PriorRounds,
    (first, base, head): (Option<&str>, &str, &str),
) -> Result<Verdict, String> {
    if !matches!(Said::as_worded(data), Some(Said::Pass | Said::Fail)) {
        return Err("a fix review gives `verdict` as `pass` or `fail`".to_owned());
    }
    let mut data = data.clone();
    keep_recorded_probes(&mut data, &rounds.probes);
    let fields = data.as_object_mut().expect("a verdict names its commits");
    if let Some(list) = fields.get_mut("findings") {
        let findings = list
            .as_array_mut()
            .ok_or("a fix review gives `findings` as an array")?;
        validate_findings(Some(findings))?;
        let mut blocked = false;
        for finding in findings.iter_mut() {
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
        }
    }
    let verdict = Verdict::read(Some(&data))?;
    verdict.claims_agree(summary, Some(&data))?;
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
    let (Some(old), Some(delivered)) =
        (quote(pair, "first", first), quote(pair, "delivered", head))
    else {
        return false;
    };
    old == delivered && (same_commit(first, base) || quote(pair, "base", base) == Some(old))
}

fn quote<'a>(pair: &'a Value, key: &str, expected: &str) -> Option<&'a str> {
    let location = pair.get(key)?;
    let cited = commit_of(location.get("head"))?;
    let line = location.get("line")?.as_u64()?;
    if line == 0 || !matches!(cited.len(), 40 | 64) || !same_commit(&cited, expected) {
        return None;
    }
    let quote = location.get("quote")?.as_str()?.trim();
    (!quote.is_empty() && !quote.contains('\n')).then_some(quote)
}

fn same_commit(a: &str, b: &str) -> bool {
    a.starts_with(b) || b.starts_with(a)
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
    fn incomplete_or_wrong_comparisons_leave_blockers_in_place() {
        for (pointer, bad) in [
            ("/paired_heads/base", Value::Null),
            ("/paired_heads/first/head", json!(BASE)),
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
