//! The adaptive reviewer states its decision on one explicit line.

use super::{
    LineKind, ReviewFinding, Said, Value, Verdict, commit_of, labelled, markdown_lines,
    summary_json,
};

const REQUIRED: &str = "end the review with VERDICT: PASS or VERDICT: FAIL on its own line";

pub fn explicit_verdict(summary: &str) -> Result<bool, String> {
    let line = markdown_lines(summary)
        .filter(|(kind, _)| *kind == LineKind::Prose)
        .map(|(_, line)| line.trim_end())
        .filter(|line| {
            line.split(|c: char| !c.is_alphanumeric())
                .next()
                .is_some_and(|label| label.eq_ignore_ascii_case("verdict"))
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
    ) -> Result<Self, String> {
        let pass = explicit_verdict(summary)?;
        let json = summary_json(summary);
        let sources = [structured, json.as_ref()];
        let commit = |label: &str| {
            labelled(summary, label)
                .and_then(|s| commit_of(Some(&Value::String(s))))
                .or_else(|| {
                    sources
                        .iter()
                        .flatten()
                        .find_map(|s| commit_of(s.get(label)))
                })
        };
        let head = commit("head")
            .or_else(|| delegated_head.map(str::to_owned))
            .ok_or("the reviewed commit is unavailable")?;
        let base = commit("base");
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
                finding.blocking = Said::blocks(value);
                listed_findings.push(finding);
            }
        }
        let blocking_findings: Vec<_> = listed_findings
            .iter()
            .filter(|f| f.blocking)
            .map(|f| f.description.clone())
            .collect();
        let resolved = sources
            .iter()
            .flatten()
            .find_map(|s| s.get("resolved_findings"));
        let read = Self {
            pass: pass && blocking_findings.is_empty(),
            head,
            base,
            findings: has_list.then_some(listed_findings.len()),
            blocking: has_list.then_some(blocking_findings.len()),
            blocking_findings,
            listed_findings,
            resolved_findings: ReviewFinding::resolved(resolved),
        };
        debug_assert!(read.blocking <= read.findings);
        debug_assert!(!read.pass || read.blocking_findings.is_empty());
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "1234567890abcdef";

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
            explicit_verdict("VERDICT: PASS\nVERDICT: FAIL\nAcknowledged."),
            Ok(false)
        );
        assert_eq!(explicit_verdict("VERDICT: FAIL\nVERDICT: PASS"), Ok(true));
    }

    #[test]
    fn only_listed_blockers_change_the_stated_decision() {
        let blocked = json!({"findings":[{"title":"crashes", "blocking":true}]});
        let summary = format!("{blocked}\nVERDICT: PASS");
        let meta = json!({"findings":[], "status":"pass"});
        let read = Verdict::explicit(&summary, Some(&meta), Some(HEAD)).unwrap();
        assert!(!read.pass);
        assert_eq!(read.blocking_findings, ["crashes"]);
        let advisory = "Only non-blocking findings remain.\nVERDICT: PASS";
        for meta in [
            Value::Null,
            json!([]),
            json!({"status":"failed","verdict":"unable","findings":42}),
            json!({"findings":[{"blocking":false}]}),
        ] {
            let read = Verdict::explicit(advisory, Some(&meta), Some(HEAD)).unwrap();
            assert!(read.pass);
            assert_eq!(read.head, HEAD);
        }
        assert!(Verdict::explicit("Done.", Some(&json!({"verdict":"pass"})), Some(HEAD)).is_err());
    }
}
