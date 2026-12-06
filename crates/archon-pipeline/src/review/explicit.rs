//! The adaptive reviewer states its decision on one explicit line.

use super::{LineKind, ReviewFinding, Value, Verdict, commit_of, markdown_lines};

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

pub fn explicit_blocker(data: &Value) -> bool {
    data.get("findings")
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|f| blocking_flag(f) == Some(true)))
}

fn blocking_flag(finding: &Value) -> Option<bool> {
    finding.get("blocking").and_then(Value::as_bool)
}

#[derive(serde::Deserialize)]
struct ReportedRange {
    #[serde(default)]
    head: Value,
    #[serde(default)]
    base: Value,
}

fn reported_ranges(summary: &str) -> Vec<ReportedRange> {
    let mut expects_range = true;
    markdown_lines(summary)
        .filter(|(_, line)| !line.trim().is_empty())
        .filter_map(|(kind, line)| {
            if expects_range && kind == LineKind::FenceOpen {
                let tag = line.trim_start_matches(['`', '~']).trim();
                expects_range = tag.is_empty() || tag.eq_ignore_ascii_case("json");
                return None;
            }
            let payload = expects_range && matches!(kind, LineKind::Prose | LineKind::Fenced);
            let introduction = line
                .trim_end()
                .rsplit(". ")
                .next()
                .unwrap_or_default()
                .trim_start();
            expects_range = kind == LineKind::Prose
                && (introduction.eq_ignore_ascii_case("Review range:")
                    || matches!(
                        introduction,
                        "My review range is below." | "My actual review range is below."
                    ));
            if !payload || !line.trim_start().starts_with('{') {
                return None;
            }
            let offset = line.as_ptr() as usize - summary.as_ptr() as usize;
            serde_json::Deserializer::from_str(&summary[offset..])
                .into_iter::<ReportedRange>()
                .next()?
                .ok()
        })
        .collect()
}

fn coordinate(
    summary: &str,
    data: Option<&Value>,
    reported: &[ReportedRange],
    label: &str,
) -> Result<Option<String>, String> {
    let lines = super::labelled_lines(summary, label).map(Value::String);
    let fields = data
        .into_iter()
        .flat_map(|data| [data.get(label), data["assigned_range"].get(label)])
        .flatten()
        .chain(reported.iter().map(|range| {
            if label == "head" {
                &range.head
            } else {
                &range.base
            }
        }))
        .filter(|v| !v.is_null())
        .cloned();
    let mut agreed = None;
    for field in lines.chain(fields) {
        let commit = commit_of(Some(&field))
            .ok_or_else(|| format!("review coverage has an unresolved {label} {field}"))?;
        super::same_commit(
            label,
            agreed.as_ref(),
            Some(commit.clone()),
            "reported range",
        )?;
        if agreed
            .as_ref()
            .is_none_or(|prior| commit.len() > prior.len())
        {
            agreed = Some(commit);
        }
    }
    Ok(agreed)
}

pub fn stated_range(summary: &str, data: Option<&Value>) -> Value {
    let reported = reported_ranges(summary);
    let field = |label| match coordinate(summary, data, &reported, label) {
        Ok(value) => serde_json::json!(value),
        Err(why) => Value::String(why),
    };
    serde_json::json!({"head":field("head"), "base":field("base")})
}

impl Verdict {
    /// Read the decision independently of the evidence of which diff it covered.
    pub fn explicit(summary: &str, structured: Option<&Value>) -> Result<Self, String> {
        let pass = explicit_verdict(summary)?;
        let reported = reported_ranges(summary);
        let reported_head = coordinate(summary, structured, &reported, "head");
        let reported_base = coordinate(summary, structured, &reported, "base");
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
        let list = structured.and_then(|s| s.get("findings")?.as_array());
        let findings = list
            .into_iter()
            .flatten()
            .filter_map(|value| {
                let flag = blocking_flag(value);
                if flag.is_none() && super::describe(value).is_none() {
                    return None;
                }
                Some(ReviewFinding {
                    blocking: flag == Some(true),
                    ..ReviewFinding::from_value(value)
                })
            })
            .collect();
        let resolved = structured.and_then(|s| s.get("resolved_findings"));
        let mut review = Self::from_findings(pass, head, base, findings, list.is_some(), resolved);
        review.coverage_error = coverage_error;
        Ok(review)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "1234567890abcdef";

    fn read(summary: &str, data: Option<&Value>, head: Option<&str>) -> Result<Verdict, String> {
        let summary = head.map_or_else(
            || summary.to_owned(),
            |head| format!("head: {head}\n{summary}"),
        );
        Verdict::explicit(&summary, data)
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
        let review = read("base: HEAD~1\nVERDICT: PASS", None, Some(HEAD)).unwrap();
        assert!(review.pass && review.coverage_error.is_some());
        assert!(
            read("head: abcdef0\nhead: abcdef1\nVERDICT: PASS", None, None)
                .unwrap()
                .coverage_error
                .is_some()
        );
        for word in ["PASS", "FAIL"] {
            for data in [
                json!({"head":HEAD, "base":42}),
                json!({"head":HEAD, "base":"1234567", "assigned_range":{"base":"abcdef0"}}),
                json!({"head":"opaque", "assigned_range":{"head":HEAD}}),
            ] {
                let review = Verdict::explicit(&format!("VERDICT: {word}"), Some(&data)).unwrap();
                assert_eq!(review.pass, word == "PASS");
                assert!(review.coverage_error.is_some());
            }
        }
        assert_eq!(
            stated_range("base: abcdef0\nhead: abcdef1", None),
            json!({"base":"abcdef0","head":"abcdef1"})
        );
    }

    #[test]
    fn only_structured_findings_with_a_true_flag_block() {
        let blocked = json!({"findings":[{"title":"crashes", "blocking":true}]});
        let summary = format!(
            "Only non-blocking findings remain.\n```json\n{blocked}\n```\n{blocked}\nVERDICT: PASS"
        );
        let meta =
            json!({"findings":[{}, {"title":"follow up"}, {"blocking":"true"}], "status":"failed"});
        let parsed = read(&summary, Some(&meta), Some(HEAD)).unwrap();
        assert!(parsed.pass);
        assert_eq!(parsed.findings, Some(1));
        let parsed = read(&summary, Some(&blocked), Some(HEAD)).unwrap();
        assert!(!parsed.pass);
        assert_eq!(parsed.blocking_findings, ["crashes"]);
    }

    #[test]
    fn status_and_shape_do_not_decide_the_verdict() {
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
