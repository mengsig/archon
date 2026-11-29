//! The sections of a pull request body Archon delivers: the risk level and
//! what changed at a high level, the evidence, then, past the body's own text
//! (the technical detail), the risk section's reasons and evidence. Archon
//! owns only what lies between its markers.

use archon_core::risk::RiskLevel;

pub use crate::ship::MAX_BODY_CHARS;

pub const SUMMARY_START: &str = "<!-- archon-summary -->";
pub const SUMMARY_END: &str = "<!-- /archon-summary -->";
pub const EVIDENCE_START: &str = "<!-- archon-evidence -->";
pub const EVIDENCE_END: &str = "<!-- /archon-evidence -->";
pub const RISK_START: &str = "<!-- archon-risk -->";
pub const RISK_END: &str = "<!-- /archon-risk -->";
/// Every section Archon owns, by its markers.
const OWNED: [(&str, &str); 3] = [
    (SUMMARY_START, SUMMARY_END),
    (EVIDENCE_START, EVIDENCE_END),
    (RISK_START, RISK_END),
];

/// `text`, an agent's, with no HTML comment opener left to pass for a marker.
pub fn defused(text: &str) -> String {
    text.replace("<!--", "<! --")
}

/// The section `inner` between the markers `start` and `end`, each on a line
/// of its own; nothing inside can pass for a marker.
pub fn wrap(start: &str, end: &str, inner: &str) -> String {
    assert!(
        OWNED.contains(&(start, end)),
        "a pair of Archon's markers: {start}"
    );
    let text = format!("{start}\n{}\n{end}", defused(inner.trim()));
    debug_assert_eq!(text.matches("<!--").count(), 2, "only its own markers");
    text
}

/// The summary section: the risk level, then what changed at a high level
/// as stage `by` said in `summary`, or that it said nothing.
pub fn summary_section(level: RiskLevel, by: &str, summary: Option<&str>) -> String {
    assert!(!by.is_empty(), "a stage wrote the change");
    let summary = summary.map(str::trim).filter(|s| !s.is_empty());
    let what = match summary {
        Some(summary) => summary.to_owned(),
        None => format!("_No high-level summary: `{by}` gave no `pr.summary`._"),
    };
    let inner = format!("Risk level: {level}\n\n## What changed\n\n{what}");
    wrap(SUMMARY_START, SUMMARY_END, &inner)
}

/// The byte span of the first section between `start` and `end` in `body`:
/// the first end-marker line with a start-marker line before it, and the
/// nearest such start, so a stray marker never takes the text around it.
pub fn owned_span(body: &str, start: &str, end: &str) -> Option<(usize, usize)> {
    assert!(OWNED.contains(&(start, end)), "an Archon marker pair");
    let starts = marker_lines(body, start);
    marker_lines(body, end)
        .into_iter()
        .find_map(|(to, to_end)| {
            let from = starts.iter().rev().find(|(from, _)| *from < to)?;
            Some((from.0, to_end))
        })
}

/// The byte spans of the lines of `text` that hold `marker` alone, give or
/// take surrounding whitespace (GitHub may hand back `\r\n` line ends).
fn marker_lines(text: &str, marker: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let content = line.trim_end_matches(['\n', '\r']);
        if content.trim() == marker {
            spans.push((offset, offset + content.len()));
        }
        offset += line.len();
    }
    debug_assert_eq!(offset, text.len(), "every line counted");
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn risk(text: &str) -> String {
        format!("{RISK_START}\n{text}\n{RISK_END}")
    }

    #[test]
    fn a_section_spans_only_its_own_markers_on_lines_of_their_own() {
        let section = risk("x");
        let spanned = |body: &str| {
            owned_span(body, RISK_START, RISK_END).map(|(from, to)| body[from..to].to_owned())
        };
        assert_eq!(
            spanned(&format!("Owner's.\n{section}\nMore.")),
            Some(section.clone())
        );
        for owners in [
            format!("{RISK_START} what the owner wrote"),
            format!("{RISK_START}\nThe owner's text."),
            format!("Mentions {RISK_END} and {RISK_START} in a line."),
            format!("{RISK_END}\nThe owner's text."),
        ] {
            assert_eq!(spanned(&owners), None, "{owners}");
            let both = format!("{owners}\n{section}");
            assert_eq!(spanned(&both), Some(section.clone()), "{owners}");
        }
        let crlf = format!("{RISK_START}\r\nold\r\n{RISK_END}");
        assert_eq!(spanned(&format!("{crlf}\r\nText.")), Some(crlf));
    }

    #[test]
    fn wrapped_text_cannot_end_or_forge_a_section() {
        let forged = format!("a `{RISK_END}` check\n{RISK_END}\n{RISK_START}\nmore");
        let section = wrap(RISK_START, RISK_END, &forged);
        assert_eq!(section.matches("<!--").count(), 2, "{section}");
        assert_eq!(
            owned_span(&section, RISK_START, RISK_END),
            Some((0, section.len()))
        );
    }

    #[test]
    fn the_summary_leads_with_the_level_and_says_when_none_was_given() {
        let given = summary_section(
            RiskLevel::Medium,
            "build",
            Some(" before: slow. now: fast <!-- /archon-summary --> "),
        );
        assert!(given.starts_with(&format!(
            "{SUMMARY_START}\nRisk level: medium\n\n## What changed\n\nbefore: slow"
        )));
        assert_eq!(
            given.matches("<!--").count(),
            2,
            "an agent's marker is defused: {given}"
        );
        let missing = summary_section(RiskLevel::High, "build", Some("  "));
        assert!(
            missing.contains("_No high-level summary: `build` gave no `pr.summary`._"),
            "{missing}"
        );
    }
}
