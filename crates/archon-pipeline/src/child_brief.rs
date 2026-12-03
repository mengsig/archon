//! Render the item scope Archon places in instructions or sends as a note.

use std::fmt::Write as _;

/// Most bytes Aether takes as an agent's child preamble, framing included.
pub const CHILD_PREAMBLE_LIMIT: usize = 16 * 1024;

/// The lines that delimit the verbatim request.
pub const BRIEF_BEGIN: &str = "<<<ARCHON ITEM REQUEST: BEGIN>>>";
pub const BRIEF_END: &str = "<<<ARCHON ITEM REQUEST: END>>>";

/// What a reviewer child is told beneath the request.
pub const REVIEWER_ORDER: &str = "As a reviewer: read the request and list the behaviour it \
    requires or clearly implies, including ordering and precedence, boundaries and windows, \
    invariants that hold when an operation is rejected, interface and return shapes, and \
    formats. Write and run your own small probes of the change for each, and report every \
    behaviour the change misses as a finding that quotes the request in `citation` and gives \
    the probe in `probe`: `{\"command\", \"expected\", \"observed\"}`, all filled, a command your \
    parent can rerun. Only such a finding blocks: mark one you cannot reproduce, or the \
    request does not require, `\"blocking\": false`, a follow-up.";

/// [`REVIEWER_ORDER`] as it read before a blocker needed a probe.
pub const REVIEWER_ORDER_BEFORE_PROBES: &str = "As a reviewer: check each requirement the \
    request states against the change, and report every one the change misses as a finding \
    that cites it.";

/// The order a reviewer child is told: the one its lead's contract was issued with, so
/// what it marks blocking is what the gate holds that lead to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewerOrder {
    /// [`REVIEWER_ORDER`]: only a finding with a citation and a probe blocks.
    Probes,
    /// [`REVIEWER_ORDER_BEFORE_PROBES`], for a lead issued its contract before that rule.
    BeforeProbes,
}

impl ReviewerOrder {
    /// The order for a lead whose contract was `issued_before_probes`.
    pub fn issued(issued_before_probes: bool) -> Self {
        match issued_before_probes {
            true => Self::BeforeProbes,
            false => Self::Probes,
        }
    }

    /// The order's words, as the note states them.
    pub fn text(self) -> &'static str {
        match self {
            Self::Probes => REVIEWER_ORDER,
            Self::BeforeProbes => REVIEWER_ORDER_BEFORE_PROBES,
        }
    }
}

/// One item version, either inline or as a pointer to its complete attachment.
#[derive(Debug, Clone, Copy)]
pub struct ScopeNote<'a> {
    pub item: &'a str,
    pub version: usize,
    pub provenance: &'a str,
    pub text: &'a str,
}

impl ScopeNote<'_> {
    pub fn attachment_needed(self) -> bool {
        let footer = format!("\n{BRIEF_END}\n");
        self.header().len() + BRIEF_BEGIN.len() + 1 + self.text.len() + footer.len()
            > CHILD_PREAMBLE_LIMIT
    }

    pub fn render(self, attachment: Option<&str>) -> String {
        assert!(self.version > 0 && !self.item.trim().is_empty());
        assert!(attachment.is_some() || !self.attachment_needed());
        let mut note = self.header();
        if let Some(path) = attachment {
            assert!(!path.is_empty() && !path.contains(['\n', '\r']));
            writeln!(
                note,
                "Read the complete request and any amendments in {path}."
            )
            .expect("writing to a String");
        } else {
            writeln!(note, "{BRIEF_BEGIN}\n{}\n{BRIEF_END}", self.text)
                .expect("writing to a String");
        }
        note
    }

    fn header(self) -> String {
        format!(
            "Archon: scope of item {}, version {}. Source: {}.\nHold your work to this scope. \
             Apply scope amendments in version order, even when notices arrive out of order. \
             Ask the lead about conflicts with the work order.\n\n",
            self.item, self.version, self.provenance
        )
    }
}

/// The review order sent alongside an inline or attached preamble.
pub fn reviewer_order_note(item: &str, order: ReviewerOrder) -> String {
    assert!(!item.trim().is_empty(), "an order belongs to an item");
    format!(
        "Archon: the retained scope of item {item} accompanies your instructions.\n{}\n",
        order.text()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(text: &str) -> ScopeNote<'_> {
        ScopeNote {
            item: "qi_1",
            version: 2,
            provenance: "request excerpt supplied at enqueue",
            text,
        }
    }

    #[test]
    fn the_inline_request_preserves_unicode_and_whitespace() {
        let text = "\n  Révise the report. Keep its title.  \n";
        let scope = scope(text);
        assert!(!scope.attachment_needed());
        let note = scope.render(None);
        assert!(note.contains(&format!("{BRIEF_BEGIN}\n{text}\n{BRIEF_END}")));
        assert!(note.contains("version 2"));
    }

    #[test]
    fn an_attachment_omits_the_entire_inline_request() {
        let text = "révise ".repeat(CHILD_PREAMBLE_LIMIT);
        let scope = scope(&text);
        assert!(scope.attachment_needed());
        let note = scope.render(Some("/w/request.txt"));
        assert!(note.contains("/w/request.txt"));
        assert!(!note.contains("révise"));
        assert!(!note.contains(BRIEF_BEGIN));
    }

    #[test]
    fn inline_cutover_counts_framing_and_bytes() {
        let overhead = scope("").render(None).len();
        let text = "a".repeat(CHILD_PREAMBLE_LIMIT - overhead);
        let fits = scope(&text);
        assert!(!fits.attachment_needed());
        assert_eq!(fits.render(None).len(), CHILD_PREAMBLE_LIMIT);
        assert!(scope(&(text + "é")).attachment_needed());
    }
}
