mod report;

use super::intake::{canonical, closed, single_fix_scope};
use super::{
    BlockerMentions, PriorRounds, Said, Value, Verdict, commit_of, continued_ids, describe,
    finding_id, is_new_test_gap, keep_recorded_probes, labelled_lines, states_failure, supported,
    validate_findings, wrapped_summary,
};
use archon_core::run::summary_json_and_prose;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, VecDeque};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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

    fn evidence_heads(
        &self,
        base: &str,
        head: &str,
        failed: &BTreeSet<String>,
    ) -> Option<(&str, &str)> {
        let first = self.comparison_head()?;
        let latest = self.latest_reviewed.as_deref()?;
        if ![first, latest, head].into_iter().all(full_commit) || !same_commit(latest, base) {
            return None;
        }
        let review_heads = self.reviewed_heads.iter().chain(failed);
        let unambiguous = review_heads
            .filter(|known| same_commit(known, base))
            .all(|known| same_commit(known, latest));
        unambiguous.then_some((first, latest))
    }
}

pub(super) fn read(
    summary: &str,
    structured: Option<&Value>,
    rounds: &PriorRounds,
    open: &BTreeSet<String>,
) -> Option<Result<Verdict, String>> {
    let history = rounds.delta.as_ref()?;
    let (json, prose) = summary_json_and_prose(summary);
    let inner = wrapped_summary(summary);
    let (inner_json, inner_prose) = inner
        .as_deref()
        .map(summary_json_and_prose)
        .unwrap_or_default();
    let (json, inner_json) = (json.map(canonical), inner_json.map(canonical));
    let sources = [structured, json.as_ref(), inner_json.as_ref()];
    let summaries = [Some(summary), inner.as_deref()];
    let bases = commit_claims("base", sources, summaries);
    let reviewed = history.reviewed_heads.iter().chain(&rounds.failed_heads);
    let anchored = reviewed
        .clone()
        .any(|known| bases.iter().flatten().any(|base| same_commit(known, base)));
    if !anchored {
        return None;
    }
    Some((|| {
        if inner.as_deref().and_then(wrapped_summary).is_some() {
            return Err("a fix review may wrap its summary only once".into());
        }
        let base = agreed_commit("base", &bases)?;
        if !reviewed.clone().any(|known| same_commit(known, base)) {
            return Err("a fix review's reconciled base was not reviewed".to_owned());
        }
        let heads = commit_claims("head", sources, summaries);
        let head = agreed_commit("head", &heads)?;
        if same_commit(base, head) {
            return Err("a fix review must name distinct base and head commits".to_owned());
        }
        let evidence = history.evidence_heads(base, head, &rounds.failed_heads);
        let (first, comparison_base) =
            evidence.map_or((None, base), |(first, latest)| (Some(first), latest));
        let (mut data, [primary, secondary]) =
            primary_result(summary, structured, json.as_ref())
                .ok_or("a fix review gives a readable pass or fail verdict")?;
        let classify = |finding: &Value, continued: Option<&str>| {
            blocks(finding, continued, rounds, (first, comparison_base, head))
        };
        let findings = gathered_findings([primary, secondary, inner_json.as_ref()], classify)?;
        let fields = data.as_object_mut().expect("a review result is an object");
        fields.insert("base".into(), Value::from(base));
        fields.insert("head".into(), Value::from(head));
        // Every representation's dispositions are read together, so an open entry wins.
        let resolutions: Vec<Value> = sources
            .into_iter()
            .flatten()
            .filter_map(|source| source.get("resolved_findings")?.as_array())
            .flatten()
            .cloned()
            .collect();
        if !resolutions.is_empty() {
            fields.insert("resolved_findings".into(), Value::Array(resolutions));
        }
        let verdict = judge(&mut data, findings, rounds)?;
        if verdict.pass {
            report::check_pass(
                &verdict,
                open,
                sources,
                prose.into_iter().chain(inner_prose),
            )?;
            if verdict.listed_findings.is_empty() {
                Verdict::refuse_disputed_pass(summary, Some(&data), &|_| false, open)?;
            }
        }
        Ok(verdict)
    })())
}

fn commit_claims(
    label: &str,
    sources: [Option<&Value>; 3],
    summaries: [Option<&str>; 2],
) -> Vec<Option<String>> {
    let fields = sources
        .into_iter()
        .flatten()
        .filter_map(|source| source.get(label));
    let lines = summaries
        .into_iter()
        .flatten()
        .flat_map(|s| labelled_lines(s, label));
    fields
        .filter(|field| !field.is_null())
        .map(|field| commit_of(Some(field)))
        .chain(lines.map(|line| commit_of(Some(&Value::from(line)))))
        .collect()
}

fn agreed_commit<'a>(label: &str, claims: &'a [Option<String>]) -> Result<&'a str, String> {
    let longest = claims
        .iter()
        .flatten()
        .max_by_key(|id| id.len())
        .ok_or_else(|| format!("a fix review names its {label} commit"))?;
    if claims
        .iter()
        .any(|claim| claim.as_deref().is_none_or(|id| !same_commit(id, longest)))
    {
        return Err(format!(
            "a fix review gives conflicting or invalid {label} commits"
        ));
    }
    Ok(longest)
}

type ResultSources<'a> = [Option<&'a Value>; 2];

fn primary_result<'a>(
    summary: &str,
    structured: Option<&'a Value>,
    json: Option<&'a Value>,
) -> Option<(Value, ResultSources<'a>)> {
    let structured_first = [structured, json];
    if let Some(data) = structured.filter(|data| Said::as_worded(data).is_some()) {
        return Some((data.clone(), structured_first));
    }
    if let Some(json) = json.filter(|data| data.get("verdict").is_some()) {
        return Some((
            Verdict::json_fields(json.clone(), summary, structured),
            [Some(json), structured],
        ));
    }
    let word = match Said::from_summary_reading(summary, BlockerMentions::Settled)? {
        Said::Pass => "pass",
        Said::Fail => "fail",
        Said::Unknown => return None,
    };
    let mut data = structured
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    data.insert("verdict".into(), Value::from(word));
    Some((Value::Object(data), structured_first))
}

#[derive(PartialEq, Eq, Hash)]
enum FindingKey {
    Id(String),
    Named(String, String),
    Unnamed(String),
    Description(String),
}

struct FindingIdentity {
    id: Option<String>,
    description: String,
}

impl FindingIdentity {
    fn of(finding: &Value) -> Self {
        Self {
            id: finding.get("id").and_then(finding_id).map(str::to_owned),
            description: describe(finding).expect("a validated finding"),
        }
    }

    fn named_key(&self) -> Option<FindingKey> {
        Some(FindingKey::Named(
            self.id.clone()?,
            self.description.clone(),
        ))
    }

    fn id_key(&self) -> Option<FindingKey> {
        self.id.clone().map(FindingKey::Id)
    }

    fn unnamed_key(&self) -> FindingKey {
        FindingKey::Unnamed(self.description.clone())
    }

    fn description_key(&self) -> FindingKey {
        FindingKey::Description(self.description.clone())
    }
}

type FindingIndex = HashMap<FindingKey, VecDeque<usize>>;

fn finding_index(findings: &[Value]) -> FindingIndex {
    let mut index = FindingIndex::new();
    for (at, finding) in findings.iter().enumerate() {
        let identity = FindingIdentity::of(finding);
        let keys = [
            identity.named_key(),
            identity.id_key(),
            identity.id.is_none().then(|| identity.unnamed_key()),
            Some(identity.description_key()),
        ];
        for key in keys.into_iter().flatten() {
            index.entry(key).or_default().push_back(at);
        }
    }
    assert!(index.values().all(|positions| !positions.is_empty()));
    index
}

fn finding_matches(earlier: &[Value], later: &[Value]) -> Vec<Option<usize>> {
    if earlier.is_empty() || later.is_empty() {
        return vec![None; later.len()];
    }
    let mut index = finding_index(earlier);
    let mut used = vec![false; earlier.len()];
    let identities: Vec<_> = later.iter().map(FindingIdentity::of).collect();
    let mut matches = vec![None; later.len()];
    let mut reserve = |key: fn(&FindingIdentity) -> Option<FindingKey>| {
        for (slot, identity) in matches.iter_mut().zip(&identities) {
            if slot.is_some() {
                continue;
            }
            let Some(positions) = key(identity).and_then(|key| index.get_mut(&key)) else {
                continue;
            };
            while let Some(at) = positions.pop_front() {
                if !used[at] {
                    used[at] = true;
                    *slot = Some(at);
                    break;
                }
            }
        }
    };

    // Reserve stable IDs across the whole source before matching unnamed descriptions.
    reserve(FindingIdentity::named_key);
    reserve(FindingIdentity::id_key);
    reserve(|i| i.id.is_some().then(|| i.unnamed_key()));
    reserve(|i| i.id.is_none().then(|| i.unnamed_key()));
    reserve(|i| i.id.is_none().then(|| i.description_key()));
    debug_assert!(matches.iter().flatten().all(|at| *at < earlier.len()));
    debug_assert_eq!(
        matches.iter().flatten().count(),
        used.iter().filter(|u| **u).count()
    );
    matches
}

fn gathered_findings(
    sources: [Option<&Value>; 3],
    classify: impl Fn(&Value, Option<&str>) -> bool,
) -> Result<Vec<Value>, String> {
    let mut findings = Vec::new();
    for data in sources.into_iter().flatten() {
        let Some(list) = data.get("findings").filter(|list| !list.is_null()) else {
            continue;
        };
        let list = list
            .as_array()
            .ok_or("a fix review gives `findings` as an array")?;
        validate_findings(Some(list))?;
        let matches = finding_matches(&findings, list);
        let continued = continued_ids(list);
        for (at, (stated, matched)) in list.iter().zip(matches).enumerate() {
            single_fix_scope(at, stated)?;
            let blocks = classify(stated, continued[at]);
            let mut finding = match stated {
                Value::String(title) => serde_json::json!({"title": title}),
                _ => stated.clone(),
            };
            finding["blocking"] = Value::Bool(blocks);
            if let Some(at) = matched {
                keep_stronger(&mut findings[at], finding);
            } else {
                findings.push(finding);
            }
        }
    }
    Ok(findings)
}

fn keep_stronger(earlier: &mut Value, later: Value) {
    let id = [earlier.get("id"), later.get("id")]
        .into_iter()
        .flatten()
        .find(|id| finding_id(id).is_some())
        .cloned();
    let blocks = !Said::is_advisory(earlier) || !Said::is_advisory(&later);
    if Said::is_advisory(earlier) && !Said::is_advisory(&later) {
        *earlier = later;
    }
    if let Some(id) = id {
        earlier["id"] = id;
    }
    assert_eq!(!Said::is_advisory(earlier), blocks);
}

fn judge(data: &mut Value, findings: Vec<Value>, rounds: &PriorRounds) -> Result<Verdict, String> {
    if !matches!(Said::as_worded(data), Some(Said::Pass | Said::Fail)) {
        return Err("a fix review gives `verdict` as `pass` or `fail`".to_owned());
    }
    let count = findings.len();
    if count != 0 {
        let fields = data.as_object_mut().expect("a verdict names its commits");
        let word = if findings.iter().all(Said::is_advisory) {
            "pass"
        } else {
            "fail"
        };
        fields.insert("verdict".into(), Value::from(word));
        fields.insert("findings".into(), Value::Array(findings));
    }
    keep_recorded_probes(data, &rounds.probes);
    let verdict = Verdict::read(Some(data))?;
    assert_eq!(
        verdict.listed_findings.len(),
        count,
        "each classified finding is kept"
    );
    assert!(!verdict.pass || verdict.blocking_findings.is_empty());
    Ok(verdict)
}

/// Whether a fix review's finding blocks; `continued` is the ID it is the first in its
/// list to give, the one listing that may continue a recorded blocker.
fn blocks(
    finding: &Value,
    continued: Option<&str>,
    rounds: &PriorRounds,
    heads: (Option<&str>, &str, &str),
) -> bool {
    if closed(finding) || unsupported(finding, continued, rounds) {
        return false;
    }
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

/// Whether a fix review reads a finding, whatever its fix scope, as a follow-up for want
/// of evidence and location; one `continued` from a recorded blocker needs none of its own.
fn unsupported(finding: &Value, continued: Option<&str>, rounds: &PriorRounds) -> bool {
    let reopens = continued.is_some_and(|id| rounds.blockers.contains(id));
    !reopens && !closed(finding) && !supported(finding)
}

/// For each of a fix review's `findings`, whether it is marked blocking and the gate
/// reads it as a follow-up for want of evidence and location.
pub(super) fn unsupported_blockers(findings: &[Value], rounds: &PriorRounds) -> Vec<bool> {
    let continued = continued_ids(findings);
    let read: Vec<bool> = findings
        .iter()
        .zip(continued)
        .map(|(finding, id)| !Said::is_advisory(finding) && unsupported(finding, id, rounds))
        .collect();
    assert_eq!(read.len(), findings.len(), "one answer per finding");
    read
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
    if line == 0 || cited != expected {
        return None;
    }
    let quote = location.get("quote")?.as_str()?;
    (!quote.trim().is_empty() && !quote.contains('\n')).then_some((line, quote))
}

/// What a pass's explanation may say alone: it neither qualifies the pass nor names a blocker.
pub(super) const PLAIN_PASSES: [&str; 7] = [
    "",
    "no blockers",
    "no blockers remain",
    "no blocking findings",
    "all tests passed",
    "all tests pass",
    "all checks passed",
];

/// A verdict split at its first `.`, `!`, `:`, `;`, `,` or dash into its word and the
/// prose after it, as in `"PASS — no blockers"`.
pub(super) fn verdict_and_prose(verdict: &str) -> (&str, &str) {
    let split = verdict.split_once(['.', '!', ':', ';', ',', '-', '–', '—']);
    let (word, prose) = split.unwrap_or((verdict, ""));
    assert!(word.len() + prose.len() < verdict.len() || prose.is_empty());
    (word, prose)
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
            "",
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
            "classification": "serious-security-or-data-loss", "evidence": ["save.log"]});
        let read = verdict(&rounds(), vec![existing(), regression, serious]);
        assert!(!read.pass);
        assert_eq!(read.blocking, Some(2));
        assert!(!read.listed_findings[0].blocking);
        assert!(read.listed_findings[1..].iter().all(|f| f.blocking));
    }

    #[test]
    fn alternate_and_split_results_keep_classified_blockers() {
        let serious = json!({"title": "Saved values disappear", "blocking": true,
            "classification": "serious-security-or-data-loss", "evidence": ["save.log"]});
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
    fn a_base_in_the_supplemental_result_anchors_the_delta() {
        let primary = json!({"verdict": "pass", "head": HEAD, "findings": []});
        let summary = json!({"head": HEAD, "base": BASE, "findings": [{
            "title": "Saved values disappear", "blocking": false,
            "classification": "serious-security-or-data-loss", "evidence": ["save.log"]
        }]})
        .to_string();
        let rounds = rounds();
        let read = Verdict::read_result_settling(
            &summary,
            Some(&primary),
            (&rounds.blockers, &rounds),
            &rounds.blockers,
        )
        .unwrap();
        assert_eq!(read.base.as_deref(), Some(BASE));
        assert!(!read.pass && read.blocking == Some(1));
    }

    #[test]
    fn conflicting_commit_claims_and_withdrawals_refuse_a_pass() {
        let primary = json!({"verdict": "pass", "head": HEAD, "base": BASE, "findings": []});
        let other = format!("{HEAD}{}", "a".repeat(24));
        let rounds = rounds();
        let read = |summary: &str, structured: Option<&Value>| {
            Verdict::read_result_settling(
                summary,
                structured,
                (&rounds.blockers, &rounds),
                &rounds.blockers,
            )
        };
        for conflicting in [other.as_str(), "invalid"] {
            let summary = json!({"head": conflicting, "base": BASE}).to_string();
            assert!(
                read(&summary, Some(&primary))
                    .unwrap_err()
                    .contains("head commits")
            );
        }
        let lines = format!("head: {HEAD}\nbase: {BASE}\nVERDICT: PASS\nDo not merge yet.");
        assert!(read(&lines, None).is_err());
        let mut advisory = primary;
        advisory["findings"] = json!([{"title": "Consider clearer names", "blocking": false}]);
        assert!(read(&lines, Some(&advisory)).is_err());
    }

    #[test]
    fn delta_lines_allow_settled_mentions_and_preserve_withdrawals() {
        let rounds = rounds();
        let supplemental = json!({"resolved_findings": [ID], "findings": [existing()]});
        let stated =
            json!({"verdict": "pass", "resolved_findings": [ID], "findings": [existing()]});
        for report in [&supplemental, &stated] {
            let read = |line: &str| {
                let summary = format!("head: {HEAD}\nbase: {BASE}\nVERDICT: {line}");
                Verdict::read_result_settling(
                    &summary,
                    Some(report),
                    (&rounds.blockers, &rounds),
                    &rounds.blockers,
                )
            };
            let pass = read("PASS. The blocker was fixed.").unwrap();
            assert!(pass.pass);
            assert_eq!(pass.blocking, Some(0));
            assert_eq!(pass.resolved_findings, [ID]);
            for held in [
                "PASS. The blocker was not fixed.",
                "PASS (if the blocker is fixed)",
                "PASS. The blocker was fixed.\nDo not merge yet.",
            ] {
                assert!(read(held).is_err(), "{held}");
            }
        }
    }

    #[test]
    fn delta_lines_require_settled_ids_and_reject_remaining_blockers() {
        let rounds = rounds();
        let advisory = json!({"title": "Consider a shorter name", "blocking": false});
        for structured_pass in [false, true] {
            for confirmed in [false, true] {
                let mut report = json!({"findings": [advisory]});
                if structured_pass {
                    report["verdict"] = json!("pass");
                }
                if confirmed {
                    report["resolved_findings"] = json!([ID]);
                }
                let read = |tail: &str| {
                    let summary = format!("head: {HEAD}\nbase: {BASE}\nVERDICT: PASS\n{tail}");
                    Verdict::read_result_settling(
                        &summary,
                        Some(&report),
                        (&rounds.blockers, &rounds),
                        &rounds.blockers,
                    )
                };
                assert!(read("One blocker remains.").is_err(), "{report}");
                assert!(
                    read("One blocker remains.\nNo regressions.").is_err(),
                    "{report}"
                );
                assert!(read("There is still one blocker.").is_err(), "{report}");
                for proposal in [
                    "Open blockers will all be fixed in the next release.",
                    "The blocker might have been resolved.",
                ] {
                    assert!(read(proposal).is_err(), "{report}");
                }
                assert!(
                    read("A blocking finding is still open.").is_err(),
                    "{report}"
                );
                for settled in ["The blocker was fixed.", "Remaining blockers: none."] {
                    assert_eq!(read(settled).is_ok_and(|v| v.pass), confirmed, "{report}");
                }
                assert!(read("No blockers remain.").unwrap().pass);
            }
        }
    }

    #[test]
    fn a_settlement_mention_needs_every_open_id_in_the_record() {
        let mut rounds = rounds();
        let other = "agt_first:2";
        rounds.blockers.insert(other.into());
        let summary = format!("head: {HEAD}\nbase: {BASE}\nVERDICT: PASS. The blocker was fixed.");
        for (ids, confirmed) in [
            (json!([]), false),
            (json!([ID]), false),
            (json!([ID, other]), true),
        ] {
            let record = json!({"resolved_findings": ids});
            let read = Verdict::read_result_settling(
                &summary,
                Some(&record),
                (&rounds.blockers, &rounds),
                &rounds.blockers,
            );
            assert_eq!(read.is_ok_and(|v| v.pass), confirmed, "{record}");
        }
    }

    #[test]
    fn a_scoped_zero_cannot_cancel_a_positive_blocker_count() {
        let rounds = rounds();
        let data = json!({"verdict": "pass", "head": HEAD, "base": BASE,
            "resolved_findings": [ID], "findings": [existing()]});
        let counts = "Remaining blockers: none in the first file and one in the second.";
        for summary in [
            format!("VERDICT: PASS. {counts}"),
            "VERDICT: PASS. Remaining blockers: none in the reader and one in the writer.".into(),
            "VERDICT: PASS\nRemaining blockers: zero in the reader and 2 in the writer.".into(),
            format!("{counts}\nVERDICT: PASS"),
            counts.to_owned(),
            format!("{data}\n{counts}"),
            format!("{counts}\n```json\n{data}\n```"),
            json!({"structured": data, "summary": counts}).to_string(),
            json!({"structured": data, "summary": json!({"structured": data, "summary": counts}).to_string()}).to_string(),
        ] {
            let read = Verdict::read_result_settling(
                &summary,
                Some(&data),
                (&rounds.blockers, &rounds),
                &rounds.blockers,
            );
            assert!(read.is_err(), "accepted {summary}");
        }
    }

    #[test]
    fn proposed_or_ambiguous_fixes_hold_even_with_confirmed_ids() {
        let rounds = rounds();
        let record = json!({"verdict": "pass", "head": HEAD, "base": BASE,
            "resolved_findings": [ID], "findings": []});
        for claim in ["The blocker will be fixed.", "Its disposition is unclear."] {
            let wrapped = json!({"structured": record, "summary": claim}).to_string();
            for summary in [claim, &wrapped] {
                let read = Verdict::read_result_settling(
                    summary,
                    Some(&record),
                    (&rounds.blockers, &rounds),
                    &rounds.blockers,
                );
                assert!(read.is_err(), "accepted {summary}");
            }
        }
    }

    #[test]
    fn a_shared_prefix_cannot_anchor_an_unreviewed_full_base() {
        let unrelated = format!("{}{}", &BASE[..7], "f".repeat(33));
        let primary = json!({"verdict": "fail", "head": HEAD, "base": unrelated,
            "findings": [{"title": "Consider clearer names", "blocking": false}]});
        let summary = json!({"head": HEAD, "base": &BASE[..7]}).to_string();
        let rounds = rounds();
        let read = Verdict::read_result_settling(
            &summary,
            Some(&primary),
            (&rounds.blockers, &rounds),
            &rounds.blockers,
        );
        assert!(read.unwrap_err().contains("base was not reviewed"));
    }

    #[test]
    fn an_abbreviated_review_base_needs_evidence_at_the_recorded_commit() {
        let mut issue = existing();
        let stale = format!("{}{}", &BASE[..7], "f".repeat(33));
        let rounds = rounds();
        for (base, pass) in [(stale.as_str(), false), (BASE, true)] {
            issue["paired_heads"]["base"]["head"] = json!(base);
            let submitted = json!({"verdict": "fail", "base": &BASE[..7], "head": HEAD,
                "findings": [issue]});
            let read = Verdict::read_result_settling(
                "",
                Some(&submitted),
                (&rounds.blockers, &rounds),
                &rounds.blockers,
            )
            .unwrap();
            assert_eq!(read.pass, pass);
            assert_eq!(read.blocking, Some(usize::from(!pass)));
        }
    }

    #[test]
    fn different_wording_for_one_id_carries_the_stronger_judgment_once() {
        let primary = json!({"verdict": "pass", "head": HEAD, "base": BASE, "findings": [{
            "id": ID, "title": "The list still needs work", "blocking": false
        }]});
        let summary = json!({"head": HEAD, "base": BASE, "findings": [{
            "id": ID, "title": "Empty input discards saved values", "classification": "regression"
        }]})
        .to_string();
        let rounds = rounds();
        let read = Verdict::read_result_settling(
            &summary,
            Some(&primary),
            (&rounds.blockers, &rounds),
            &rounds.blockers,
        )
        .unwrap();
        assert_eq!(read.findings, Some(1));
        assert!(!read.pass && read.blocking == Some(1));
        assert_eq!(read.listed_findings[0].id.as_deref(), Some(ID));
    }

    #[test]
    fn reconciliation_consumes_each_earlier_match_once_and_keeps_the_id() {
        let rounds = rounds();
        let first = json!({"verdict": "pass", "head": HEAD, "base": BASE,
            "findings": [{"title": "Check the list", "blocking": false}]});
        let first_named = json!({"verdict": "fail", "head": HEAD, "base": BASE, "findings": [
            {"id": ID, "title": "Check the list", "blocking": false},
            {"id": ID, "title": "The list loses an item", "classification": "regression",
                "path": "src/list.rs"}
        ]});
        let summary = first_named.to_string();
        for (text, structured) in [("", &first_named), (summary.as_str(), &first)] {
            let read = Verdict::read_result_settling(
                text,
                Some(structured),
                (&rounds.blockers, &rounds),
                &rounds.blockers,
            )
            .unwrap();
            assert_eq!(read.findings, Some(2));
            assert_eq!(read.blocking, Some(1));
            assert_eq!(read.listed_findings[0].id.as_deref(), Some(ID));
            assert_eq!(read.listed_findings[0].description, "Check the list");
        }
    }

    #[test]
    fn stable_ids_reserve_their_matches_before_descriptions() {
        let rounds = rounds();
        let primary = json!({"verdict": "fail", "head": HEAD, "base": BASE, "findings": [
            {"id": ID, "title": "Check the list", "blocking": false},
            {"id": "agt_first:2", "title": "Check the list", "blocking": false}
        ]});
        let summary = json!({"findings": [
            {"title": "Check the list", "blocking": false},
            {"id": ID, "title": "An item disappears", "classification": "regression"}
        ]})
        .to_string();
        let read = Verdict::read_result_settling(
            &summary,
            Some(&primary),
            (&rounds.blockers, &rounds),
            &rounds.blockers,
        )
        .unwrap();
        assert_eq!(read.findings, Some(2));
        assert!(!read.pass && read.blocking == Some(1));
        let [first, second] = read.listed_findings.as_slice() else {
            panic!("two findings")
        };
        assert_eq!(first.id.as_deref(), Some(ID));
        assert!(first.blocking && first.description == "An item disappears");
        assert_eq!(second.id.as_deref(), Some("agt_first:2"));
        assert!(!second.blocking && second.description == "Check the list");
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
    fn a_whole_read_or_legacy_contract_keeps_one_evidence_rule() {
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
            let located = verdict(rounds, vec![existing()]);
            assert_eq!(located.blocking, Some(1), "a file location supports it");
            let mut bare = existing();
            bare.as_object_mut().unwrap().remove("path");
            bare.as_object_mut().unwrap().remove("paired_heads");
            let unproven = verdict(rounds, vec![bare]);
            assert!(unproven.pass, "the evidence rule still applies");
            assert_eq!(unproven.blocking, Some(0));
        }
    }
}
