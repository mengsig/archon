//! The adaptive reviewer states its decision on one explicit line.

use std::collections::BTreeSet;

use super::{
    LineKind, PriorRounds, ReviewFinding, Value, Verdict, answers_earlier, commit_of, finding_id,
    is_new_test_gap, markdown_lines, states_failure,
};

const REQUIRED: &str = "end the review with VERDICT: PASS or VERDICT: FAIL on its own line";

pub fn explicit_verdict(summary: &str) -> Result<bool, String> {
    let line = markdown_lines(summary)
        .filter(|(kind, _)| *kind == LineKind::Prose)
        .map(|(_, line)| line.trim_end())
        .filter(|line| {
            let Some(label) = line.get(..7) else {
                return false;
            };
            if !label.eq_ignore_ascii_case("verdict") {
                return false;
            }
            let rest = line[7..].trim_start();
            let word = rest
                .trim_start_matches(|c: char| !c.is_alphanumeric())
                .split(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or("");
            rest.starts_with(':')
                || word.eq_ignore_ascii_case("PASS")
                || word.eq_ignore_ascii_case("FAIL")
        })
        .last();
    match line {
        Some("VERDICT: PASS") => Ok(true),
        Some("VERDICT: FAIL") => Ok(false),
        _ => Err(REQUIRED.to_owned()),
    }
}

fn findings_records(summary: &str) -> Vec<Value> {
    let mut records = Vec::new();
    let mut json_fence = false;
    let mut consumed = 0;
    for (kind, line) in markdown_lines(summary) {
        let offset = line.as_ptr() as usize - summary.as_ptr() as usize;
        if kind == LineKind::FenceOpen {
            json_fence = line
                .trim_start_matches(['`', '~'])
                .trim()
                .eq_ignore_ascii_case("json");
        }
        if offset < consumed
            || !(kind == LineKind::Prose || kind == LineKind::Fenced && json_fence)
            || !line.trim_start().starts_with('{')
        {
            continue;
        }
        let mut stream =
            serde_json::Deserializer::from_str(&summary[offset..]).into_iter::<Value>();
        if let Some(Ok(record)) = stream.next() {
            consumed = offset + stream.byte_offset();
            records.push(record);
        }
    }
    records
}

fn coordinate(summary: &str, records: &[&Value], label: &str) -> Result<Option<String>, String> {
    let lines = super::labelled_lines(summary, label).map(Value::String);
    let fields = records
        .iter()
        .filter_map(|data| data.get(label))
        .filter(|v| !v.is_null())
        .cloned();
    let mut agreed = None;
    for field in lines.chain(fields) {
        let Some(commit) = commit_of(Some(&field)) else {
            if label == "base" {
                return Err(format!("review coverage has an unresolved base {field}"));
            }
            continue;
        };
        super::same_commit(
            label,
            agreed.as_ref(),
            Some(commit.clone()),
            "reported range",
        )?;
        agreed = Some(commit);
    }
    Ok(agreed)
}

pub fn stated_range(summary: &str, data: Option<&Value>) -> Result<Value, String> {
    let objects = findings_records(summary);
    let records: Vec<_> = objects.iter().chain(data).collect();
    Ok(
        serde_json::json!({"head": coordinate(summary, &records, "head")?,
        "base": coordinate(summary, &records, "base")?}),
    )
}

impl Verdict {
    /// Read only the chosen result. The delegation's commit supplies omitted attribution.
    pub fn explicit(
        summary: &str,
        structured: Option<&Value>,
        delegated_head: Option<&str>,
        (earlier, rounds): (&BTreeSet<String>, &PriorRounds),
    ) -> Result<Self, String> {
        let pass = explicit_verdict(summary)?;
        let objects = findings_records(summary);
        let mut sources: Vec<_> = objects.iter().collect();
        if let Some(data) = structured
            && !sources.contains(&data)
        {
            sources.insert(0, data);
        }
        let commit = |label: &str| coordinate(summary, &sources, label);
        let head = commit("head")?
            .or_else(|| delegated_head.map(str::to_owned))
            .ok_or("the reviewed commit is unavailable")?;
        let base = commit("base")?;
        let later =
            rounds.precede(&head) || sources.iter().any(|data| answers_earlier(data, earlier));
        let mut listed_findings = Vec::new();
        let mut has_list = false;
        for list in sources.iter().filter_map(|s| s.get("findings")?.as_array()) {
            has_list = true;
            for value in list {
                let mut finding = ReviewFinding::from_value(value);
                if later && finding.blocking {
                    let known = value
                        .get("id")
                        .and_then(finding_id)
                        .is_some_and(|id| earlier.contains(id));
                    finding.blocking = known || (!is_new_test_gap(value) && states_failure(value));
                }
                listed_findings.push(finding);
            }
        }
        let resolved = sources.iter().find_map(|s| s.get("resolved_findings"));
        Ok(Self::from_findings(
            pass,
            head,
            base,
            listed_findings,
            has_list,
            resolved,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "1234567890abcdef";

    fn read(summary: &str, data: Option<&Value>, head: Option<&str>) -> Result<Verdict, String> {
        Verdict::explicit(
            summary,
            data,
            head,
            (&BTreeSet::new(), &PriorRounds::default()),
        )
    }

    #[test]
    fn only_the_last_verdict_declaration_decides() {
        for text in [
            "thanks",
            "VERDICT: PASS\nVERDICT FAIL",
            "VERDICT: PASS\nVERDICT FAIL — parser.rs:42 panics",
            "VERDICT: PASS\nVERDICT = FAIL",
            "VERDICT: PASS\nVERDICT: unclear",
            "VERDICT: pass",
            "> VERDICT: PASS",
            "```\nVERDICT: PASS\n```",
        ] {
            assert!(explicit_verdict(text).is_err(), "{text}");
        }
        assert_eq!(
            explicit_verdict("VERDICT: PASS\nVERDICT: FAIL\nVerdict acknowledged."),
            Ok(false)
        );
        assert_eq!(explicit_verdict("VERDICT: FAIL\nVERDICT: PASS"), Ok(true));
    }

    #[test]
    fn a_delta_never_widens_to_a_whole_read() {
        assert!(read("base: HEAD~1\nVERDICT: PASS", None, Some(HEAD)).is_err());
        assert!(read("head: abcdef0\nhead: abcdef1\nVERDICT: PASS", None, None).is_err());
        assert_eq!(
            stated_range("base: abcdef0\nhead: abcdef1", None).unwrap(),
            json!({"base":"abcdef0","head":"abcdef1"})
        );
    }

    #[test]
    fn later_suggestions_need_a_failure_scenario_to_block() {
        let data = json!({"findings":[{"title":"consider the error case", "blocking":true}]});
        let rounds = PriorRounds {
            after_a_fail: true,
            ..Default::default()
        };
        let review = Verdict::explicit(
            "VERDICT: FAIL",
            Some(&data),
            Some(HEAD),
            (&BTreeSet::new(), &rounds),
        )
        .unwrap();
        assert!(!review.pass);
        assert_eq!(review.blocking, Some(0));
        let unmarked = json!({"findings":[{"title":"file is truncated", "path":"file.rs"}]});
        assert!(
            !read("VERDICT: PASS", Some(&unmarked), Some(HEAD))
                .unwrap()
                .pass
        );
    }

    #[test]
    fn only_listed_blockers_change_the_stated_decision() {
        let blocked = json!({"findings":[{"title":"crashes", "blocking":true}]});
        let summary = format!(
            "Reviewed changes.\n```sh\ncargo test\n```\n```json\n{blocked:#}\n```\nVERDICT: PASS"
        );
        let meta = json!({"findings":[], "status":"pass"});
        let parsed = read(&summary, Some(&meta), Some(HEAD)).unwrap();
        assert!(!parsed.pass);
        assert_eq!(parsed.blocking_findings, ["crashes"]);
        let advisory = "Only non-blocking findings remain.\nVERDICT: PASS";
        for meta in [
            Value::Null,
            json!([]),
            json!({"status":"failed","verdict":"unable","findings":42}),
            json!({"findings":[{"blocking":false}]}),
        ] {
            let parsed = read(advisory, Some(&meta), Some(HEAD)).unwrap();
            assert!(parsed.pass);
            assert_eq!(parsed.head, HEAD);
        }
        assert!(read("Done.", Some(&json!({"verdict":"pass"})), Some(HEAD)).is_err());
    }
}
