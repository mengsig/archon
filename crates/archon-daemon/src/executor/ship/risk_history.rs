//! Accumulate delivery reports inside Archon's markers and keep the body around them.

use archon_core::risk::RiskLevel;
use archon_pipeline::layout::{
    EVIDENCE_END, EVIDENCE_START, MAX_BODY_CHARS, RISK_END, RISK_START, SUMMARY_END, SUMMARY_START,
    owned_span,
};

const SECTION_MARKERS: [(&str, &str); 3] = [
    (SUMMARY_START, SUMMARY_END),
    (EVIDENCE_START, EVIDENCE_END),
    (RISK_START, RISK_END),
];
const DELIVERY: &str = "<!-- archon-delivery ";
const SEPARATOR: &str = "\n\n<!-- archon-delivery-part -->\n\n";
const OMITTED: &str = "_Delivery detail was shortened to fit. See the run summaries._";

/// A pull request's managed sections, with byte spans into the original body.
pub(super) struct History<'a> {
    body: &'a str,
    spans: [Option<(usize, usize)>; 3],
}

impl<'a> History<'a> {
    pub(super) fn read(body: &'a str) -> Result<Self, String> {
        let spans = SECTION_MARKERS.map(|(start, end)| owned_span(body, start, end));
        let mut ordered = spans.into_iter().flatten().collect::<Vec<_>>();
        ordered.sort_unstable();
        if ordered.windows(2).any(|pair| pair[0].1 > pair[1].0) {
            return Err("the pull request's Archon sections overlap".into());
        }
        for ((start, end), span) in SECTION_MARKERS.into_iter().zip(spans) {
            if span.is_some_and(|(_, to)| owned_span(&body[to..], start, end).is_some()) {
                return Err(format!(
                    "the pull request has more than one {start} section"
                ));
            }
        }
        Ok(Self { body, spans })
    }

    pub(super) fn level(&self) -> Option<RiskLevel> {
        let header = |index, prefix: &str| {
            RiskLevel::parse(self.inner(index).lines().next()?.strip_prefix(prefix)?)
        };
        header(0, "Risk level: ").max(header(2, "## Risk: "))
    }

    /// Add one report, or re-render its effective risk if it is already present.
    pub(super) fn append(
        &self,
        id: &str,
        level: RiskLevel,
        report: [&str; 3],
    ) -> (String, Option<String>) {
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
        assert!(!id.is_empty(), "a delivery has a stable identity");
        let [summary, evidence, risk] = std::array::from_fn(|index| self.inner(index));
        let mut keys = String::new();
        let mut summaries = String::new();
        for line in summary_text(&summary).split_inclusive('\n') {
            if line.trim_end().starts_with(DELIVERY) {
                keys.push_str(line.trim_end());
                keys.push('\n');
            } else {
                summaries.push_str(line);
            }
        }
        let marker = format!("{DELIVERY}{id} -->");
        let mut details = [
            summaries.trim_end().to_owned(),
            after_heading(&evidence, "## Evidence").to_owned(),
            risk_text(&risk).to_owned(),
        ];
        if !keys.lines().any(|line| line == marker) {
            keys.push_str(&marker);
            keys.push('\n');
            for (index, text) in details.iter_mut().enumerate() {
                if !text.is_empty() {
                    text.push_str(SEPARATOR);
                }
                text.push_str(report[index]);
            }
        }
        self.fit(level, &keys, details)
    }

    /// [`Self::append`] for a pull request this delivery opened: the text it
    /// opened it with is cut before any section is.
    pub(super) fn append_opening(
        &self,
        id: &str,
        level: RiskLevel,
        report: [&str; 3],
    ) -> (String, Option<String>) {
        let (text, full) = self.append(id, level, report);
        // Sections already there mean another delivery wrote since it opened.
        let Some(full) = full.as_ref().filter(|_| self.spans == [None; 3]) else {
            return (text, full);
        };
        let excess = full.chars().count().saturating_sub(MAX_BODY_CHARS);
        assert!(excess > 0, "only an oversized body is shortened");
        let own = truncated(self.body, self.body.chars().count().saturating_sub(excess));
        let shorter = History {
            body: &own,
            spans: self.spans,
        };
        let (text, _) = shorter.append(id, level, report);
        assert!(text.contains(level.meaning()), "the risk statement stays");
        (text, Some(full.clone()))
    }

    /// What section `index` holds. GitHub's web editor saves CRLF, which the
    /// separators between deliveries would not match.
    fn inner(&self, index: usize) -> String {
        let Some((start, end)) = self.spans[index] else {
            return String::new();
        };
        let (open, close) = SECTION_MARKERS[index];
        self.body[start..end]
            .trim()
            .strip_prefix(open)
            .and_then(|text| text.strip_suffix(close))
            .expect("the span starts and ends at its markers")
            .trim()
            .replace("\r\n", "\n")
    }

    fn fit(
        &self,
        level: RiskLevel,
        keys: &str,
        mut details: [String; 3],
    ) -> (String, Option<String>) {
        let full = self.render(level, keys, &details);
        let mut excess = full.chars().count().saturating_sub(MAX_BODY_CHARS);
        if excess == 0 {
            return (full, None);
        }
        for index in [2, 1, 0] {
            let detail = &mut details[index];
            let original = detail.chars().count();
            *detail = shorten(detail, original.saturating_sub(excess));
            excess = excess.saturating_sub(original.saturating_sub(detail.chars().count()));
            if excess == 0 {
                break;
            }
        }
        let text = self.render(level, keys, &details);
        debug_assert!(text.chars().count() < full.chars().count() || excess > 0);
        (text, Some(full))
    }

    fn render(&self, level: RiskLevel, keys: &str, details: &[String; 3]) -> String {
        let [summary, evidence, risk] = details;
        let summary = format!(
            "{SUMMARY_START}\nRisk level: {level}\n\n## What changed\n\n{summary}\n\n{keys}{SUMMARY_END}"
        );
        let evidence = format!("{EVIDENCE_START}\n## Evidence\n\n{evidence}\n{EVIDENCE_END}");
        let risk = format!(
            "{RISK_START}\n## Risk: {level}\n\n**{}**\n\n{risk}\n{RISK_END}",
            level.meaning()
        );
        let (size, after_summary) = (self.body.len(), self.spans[0].map_or(0, |span| span.1));
        let anchors = [0, after_summary, size];
        let mut edits: Vec<_> = [summary, evidence, risk]
            .into_iter()
            .enumerate()
            .map(|(index, text)| match self.spans[index] {
                Some((start, end)) => (start, end, text),
                None => {
                    let at = anchors[index];
                    let text = match index {
                        2 if size == 0 => format!("{text}\n"),
                        2 => format!("\n\n{text}\n"),
                        1 if after_summary > 0 => format!("\n\n{text}"),
                        _ => format!("{text}\n\n"),
                    };
                    (at, at, text)
                }
            })
            .collect();
        edits.sort_by_key(|(start, end, _)| (*start, *end));
        let mut body = String::new();
        let mut previous = 0;
        for (start, end, text) in edits {
            assert!(previous <= start && start <= end && end <= size);
            body.push_str(&self.body[previous..start]);
            body.push_str(&text);
            previous = end;
        }
        body.push_str(&self.body[previous..]);
        body
    }
}

fn after_heading<'a>(text: &'a str, heading: &str) -> &'a str {
    if text.lines().next() == Some(heading) {
        text.split_once('\n')
            .map_or("", |(_, rest)| rest.trim_start())
    } else {
        text
    }
}

fn summary_text(text: &str) -> &str {
    let content = if text.starts_with("Risk level: ") {
        text.split_once('\n')
            .map_or("", |(_, rest)| rest.trim_start())
    } else {
        text
    };
    after_heading(content, "## What changed")
}

fn risk_text(text: &str) -> &str {
    let details = if text.starts_with("## Risk: ") {
        text.split_once('\n')
            .map_or("", |(_, rest)| rest.trim_start())
    } else {
        text
    };
    let Some(line) = details.lines().next() else {
        return details;
    };
    if RiskLevel::ALL
        .iter()
        .any(|level| line == format!("**{}**", level.meaning()))
    {
        return after_heading(details, line);
    }
    details
}

/// The content of a fresh report, leaving the pull-request-wide headings to the history.
pub(super) fn report(sections: [&str; 3]) -> [&str; 3] {
    let [summary, evidence, risk] = std::array::from_fn(|index| {
        let (start, end) = SECTION_MARKERS[index];
        sections[index]
            .strip_prefix(start)
            .and_then(|text| text.strip_suffix(end))
            .expect("generated report section with both markers")
            .trim()
    });
    [
        summary_text(summary),
        after_heading(evidence, "## Evidence"),
        risk_text(risk),
    ]
}

fn shorten(text: &str, budget: usize) -> String {
    let note_size = OMITTED.chars().count();
    if text.chars().count() <= budget {
        return text.to_owned();
    }
    if budget < note_size {
        return String::new();
    }
    let mut left = budget.saturating_sub(note_size + 2);
    let mut kept = Vec::new();
    for part in text.rsplit(SEPARATOR) {
        let size = part.chars().count();
        if size > left {
            continue;
        }
        kept.push(part);
        left = left.saturating_sub(size + SEPARATOR.len());
    }
    assert!(kept.len() <= text.split(SEPARATOR).count());
    let recent = kept.into_iter().rev().collect::<Vec<_>>().join(SEPARATOR);
    if recent.is_empty() {
        return OMITTED.to_owned();
    }
    format!("{OMITTED}\n\n{recent}")
}

/// The start of `text` within `budget` characters, saying how much was cut.
fn truncated(text: &str, budget: usize) -> String {
    let total = text.chars().count();
    assert!(budget <= total, "shortening never adds room");
    let note =
        |cut: usize| format!("\n\n(truncated: {cut} chars omitted; full text in the run summary)");
    // The note naming every character is the longest it can be.
    let kept = budget.saturating_sub(note(total).chars().count());
    if kept == total {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(kept).collect();
    debug_assert!(kept < total, "the note counts omitted characters");
    format!("{prefix}{}", note(total - kept))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unlabelled_legacy_high_report_carries_forward_and_redelivery_is_idempotent() {
        let human = "  Owner's Markdown with a hard break.  \r\n\r\n";
        let initial = format!(
            "{human}{RISK_START}\n## Risk: high\n\nOld risk reasoning.\n{RISK_END}\n\n  Footer.  "
        );
        let old = History::read(&initial).unwrap();
        let high = old.level().unwrap();
        let report = [
            "Follow-up summary.",
            "Follow-up proof.",
            "Follow-up reasoning.",
        ];
        let (body, omitted) = old.append("prun_example", high, report);
        assert!(omitted.is_none());
        assert!(body.contains(human) && body.ends_with("\n\n  Footer.  "));
        assert!(body.contains("Old risk reasoning.") && body.contains("Follow-up proof."));
        assert!(body.contains(RiskLevel::High.meaning()));
        assert!(!body.contains(RiskLevel::Low.meaning()));
        let (again, _) = History::read(&body)
            .unwrap()
            .append("prun_example", high, report);
        assert_eq!(again, body);
    }

    #[test]
    fn a_body_saved_with_crlf_still_compacts_delivery_by_delivery() {
        let empty = History::read("").unwrap();
        let long = "x".repeat(MAX_BODY_CHARS / 2);
        let first = ["First summary.", "First proof.", long.as_str()];
        let (body, _) = empty.append("prun_first", RiskLevel::High, first);
        let second = ["Second summary.", "Second proof.", "Second facts."];
        let (body, _) =
            History::read(&body)
                .unwrap()
                .append("prun_second", RiskLevel::High, second);
        let edited = body.replace('\n', "\r\n");
        let third = ["Third summary.", "Third proof.", long.as_str()];
        let saved = History::read(&edited).unwrap();
        assert_eq!(saved.level(), Some(RiskLevel::High));
        let (body, full) = saved.append("prun_third", RiskLevel::High, third);
        assert!(full.is_some() && body.chars().count() <= MAX_BODY_CHARS);
        for kept in ["First summary.", "Second facts.", "Third proof."] {
            assert!(body.contains(kept), "{kept}");
        }
    }

    #[test]
    fn an_opened_body_too_long_is_cut_before_its_evidence() {
        let own = format!(
            "## Technical detail\n\n{}",
            "🦀".repeat(MAX_BODY_CHARS - 2_000)
        );
        let proof = "证".repeat(4_000);
        let report = ["Summary.", proof.as_str(), "Facts."];
        let opened = History::read(&own).unwrap();
        let (body, full) = opened.append_opening("prun_first", RiskLevel::High, report);
        assert!(body.chars().count() <= MAX_BODY_CHARS);
        assert!(body.contains(&proof) && body.contains("Summary.") && body.contains("Facts."));
        assert!(body.contains("chars omitted; full text in the run summary)"));
        assert!(full.unwrap().contains(&own));
        let (again, _) =
            History::read(&body)
                .unwrap()
                .append("prun_first", RiskLevel::High, report);
        assert_eq!(again, body);
    }

    #[test]
    fn compaction_keeps_the_highest_risk_the_new_summary_and_human_text() {
        let human = "🦀".repeat(MAX_BODY_CHARS - 1_200);
        let initial = format!(
            "{SUMMARY_START}\nRisk level: high\n\n## What changed\n\nFirst summary.\n{SUMMARY_END}\n\n\
             {EVIDENCE_START}\n## Evidence\n\nFirst proof.\n{EVIDENCE_END}\n\n{human}"
        );
        let old = History::read(&initial).unwrap();
        let high = old.level().unwrap();
        let long_proof = "证".repeat(2_000);
        let report = ["Latest summary.", &long_proof, "Latest facts."];
        let (body, full) = old.append("prun_later", high, report);
        assert!(body.chars().count() <= MAX_BODY_CHARS);
        assert!(full.unwrap().contains(&long_proof));
        for kept in [
            &human,
            "First summary.",
            "First proof.",
            "Latest summary.",
            high.meaning(),
        ] {
            assert!(body.contains(kept));
        }
        assert!(!body.contains(RiskLevel::Low.meaning()));
        let (again, _) = History::read(&body)
            .unwrap()
            .append("prun_later", high, report);
        assert_eq!(again, body);
    }
}
