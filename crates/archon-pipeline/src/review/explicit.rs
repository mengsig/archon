//! The adaptive reviewer states its decision on one explicit line.

use std::collections::BTreeSet;

use super::{
    LineKind, PriorRounds, ReviewFinding, Said, Value, Verdict, answers_earlier, commit_of,
    is_new_test_gap, labelled, markdown_lines, summary_json,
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
            rest.starts_with(':')
                || rest.eq_ignore_ascii_case("PASS")
                || rest.eq_ignore_ascii_case("FAIL")
        })
        .last();
    match line {
        Some("VERDICT: PASS") => Ok(true),
        Some("VERDICT: FAIL") => Ok(false),
        _ => Err(REQUIRED.to_owned()),
    }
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
        let json = summary_json(summary).or_else(|| {
            markdown_lines(summary)
                .filter(|(kind, line)| *kind == LineKind::Prose && line.starts_with('{'))
                .find_map(|(_, line)| summary_json(line))
        });
        let sources = [structured, json.as_ref().filter(|j| Some(*j) != structured)];
        let commit = |label: &str| {
            labelled(summary, label)
                .and_then(|s| commit_of(Some(&Value::String(s))))
                .or_else(|| {
                    [json.as_ref(), structured]
                        .into_iter()
                        .flatten()
                        .find_map(|s| commit_of(s.get(label)))
                })
        };
        let head = commit("head")
            .or_else(|| delegated_head.map(str::to_owned))
            .ok_or("the reviewed commit is unavailable")?;
        let base = commit("base");
        let later = rounds.precede(&head)
            || sources
                .iter()
                .flatten()
                .any(|data| answers_earlier(data, earlier));
        let mut listed_findings = Vec::new();
        let mut has_list = false;
        for list in sources
            .iter()
            .flatten()
            .filter_map(|s| s.get("findings")?.as_array())
        {
            has_list = true;
            for value in list {
                let mut finding = ReviewFinding::from_value(value);
                finding.blocking = Said::blocks(value) && !(later && is_new_test_gap(value));
                listed_findings.push(finding);
            }
        }
        let resolved = sources
            .iter()
            .flatten()
            .find_map(|s| s.get("resolved_findings"));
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
    fn only_listed_blockers_change_the_stated_decision() {
        let blocked = json!({"findings":[{"title":"crashes", "blocking":true}]});
        let summary = format!("Reviewed changes.\n{blocked}\nVERDICT: PASS");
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
