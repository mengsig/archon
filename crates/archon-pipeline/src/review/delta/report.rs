use super::{BTreeSet, Said, Value, Verdict, commit_of};
use archon_core::run::strip_label;

pub(super) fn check_pass<'a>(
    verdict: &Verdict,
    open: &BTreeSet<String>,
    sources: [Option<&Value>; 3],
    lines: impl Iterator<Item = &'a str>,
) -> Result<(), String> {
    if PassEvidence::from_verdict(verdict, open).undisputed(sources, lines) {
        return Ok(());
    }
    Err(
        "its fix-review prose disputes the pass or is ambiguous: record each blocker in \
        `findings` and each confirmed fix in `resolved_findings`, and give a bare verdict \
        in the summary"
            .into(),
    )
}

/// Facts the classified record establishes before checking its prose.
struct PassEvidence {
    all_open_ids_settled: bool,
    only_follow_ups: bool,
}

impl PassEvidence {
    fn from_verdict(verdict: &Verdict, open: &BTreeSet<String>) -> Self {
        let confirmed = verdict
            .resolved_findings
            .iter()
            .filter(|id| open.contains(*id))
            .count();
        debug_assert!(verdict.pass && verdict.blocking_findings.is_empty());
        debug_assert!(confirmed <= open.len());
        Self {
            all_open_ids_settled: confirmed > 0 && confirmed == open.len(),
            only_follow_ups: !verdict.listed_findings.is_empty(),
        }
    }

    fn undisputed<'a>(
        &self,
        sources: [Option<&Value>; 3],
        mut lines: impl Iterator<Item = &'a str>,
    ) -> bool {
        lines.all(|line| self.clear_line(line))
            && sources
                .into_iter()
                .flatten()
                .all(|record| self.clear_record(record))
    }

    fn clear_record(&self, record: &Value) -> bool {
        let mut words = ["verdict", "result", "status"]
            .into_iter()
            .filter_map(|key| record.get(key));
        let clear_summary = ["summary", "explanation"].into_iter().all(|key| {
            let given = record.get(key).filter(|value| !value.is_null());
            given.is_none_or(|value| {
                value
                    .as_str()
                    .is_some_and(|text| text.lines().all(|line| self.clear_line(line)))
            })
        });
        clear_summary
            && words.all(|value| {
                value.as_str().is_some_and(|text| {
                    Said::passes_with_follow_ups(text) || self.clear_verdict(text)
                })
            })
    }

    fn clear_line(&self, line: &str) -> bool {
        if let Some(commit) = strip_label(line, "head").or_else(|| strip_label(line, "base")) {
            return commit_of(Some(&Value::from(commit.trim().trim_matches('`')))).is_some();
        }
        let text = strip_label(line, "verdict").unwrap_or(line);
        self.clear_statement(line) || self.clear_verdict(text)
    }

    fn clear_verdict(&self, text: &str) -> bool {
        let (word, explanation) = text.split_once('.').unwrap_or((text, ""));
        let allowed = match Said::of_phrase(word.trim().trim_matches('*')) {
            Some(Said::Pass) => true,
            Some(Said::Fail) => self.only_follow_ups && word.trim().eq_ignore_ascii_case("fail"),
            _ => false,
        };
        allowed && self.clear_statement(explanation)
    }

    fn clear_statement(&self, text: &str) -> bool {
        let statement = text.trim();
        match statement
            .trim_end_matches(['.', '!'])
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "no blockers" | "no blockers remain" | "no blocking findings" => true,
            "all tests passed" | "all tests pass" | "all checks passed" => true,
            "the blocker was fixed" | "remaining blockers: none" => self.all_open_ids_settled,
            _ => false,
        }
    }
}
