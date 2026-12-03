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

pub const INITIAL_REVIEW_ORDER: &str = "Initial review. Read the whole change against the \
    original request, including required and implied behavior, boundaries, invariants, and \
    interface shapes. Run your own probes. Complete the read and return every finding in one \
    verdict, including follow-ups, even after you find a blocker. Give each blocker a verbatim \
    `citation` and a rerunnable `probe` with `command`, `expected`, and `observed`. A finding \
    without both is a follow-up.";

/// The lead includes this standalone line when delegating a fix review.
pub const FIX_REVIEW_SCOPE: &str = "Archon review scope: fix delta";

pub const FIX_REVIEW_ORDER: &str = "Fix review. Read the delta from the last reviewed head \
    and check each finding in the fix mandate. Return verified IDs in `resolved_findings` \
    and list any still open with its `id`. Use the original request for reference when \
    checking the fixes and their effects. For each new would-be blocker give the input and wrong \
    result in `failure_scenario` and set `classification` to `regression` (cite changed lines in \
    `delta_lines`), `pre-existing`, or `serious-security-or-data-loss` (explain the impact). \
    Use the serious classification even for a pre-existing defect. For `pre-existing`, \
    show the same failure at the same location at the first failed head (first reviewed \
    head if none failed) and the delivered head. Give `paired_heads` as \
    {\"path\":\"<path>\",\"first\":{\"head\":\"<full SHA>\",\"line\":1,\"quote\":\"<code line>\"},\"delivered\":{\"head\":\"<full SHA>\",\"line\":1,\"quote\":\"<code line>\"}}. \
    Match the delivered evidence to the finding's location. If the delta base differs from the first head, give a `base` entry there too to show \
    the same failure still existed before the fix. Check that the fix did not introduce, \
    reintroduce, or worsen the failure. Mark a proven pre-existing non-serious issue \
    as a follow-up. When the comparison is inconclusive, keep the blocker even if a \
    probe is unavailable. Give the reasons in the structured findings and dispositions. Use a bare \
    verdict in the summary. Ambiguous prose holds a pass.";

/// The order a reviewer child is told: the one its lead's contract was issued with, so
/// what it marks blocking is what the gate holds that lead to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewerOrder {
    /// [`REVIEWER_ORDER`]: only a finding with a citation and a probe blocks.
    Probes,
    /// [`REVIEWER_ORDER_BEFORE_PROBES`], for a lead issued its contract before that rule.
    BeforeProbes,
    Initial,
    FixDelta,
}

impl ReviewerOrder {
    /// The order for a lead whose contract was `issued_before_probes`.
    pub fn issued(issued_before_probes: bool) -> Self {
        match issued_before_probes {
            true => Self::BeforeProbes,
            false => Self::Probes,
        }
    }

    pub fn for_instructions(self, instructions: &str) -> Self {
        if self != Self::Initial {
            return self;
        }
        let marks_delta = |text: &str| text.lines().any(|line| line.trim() == FIX_REVIEW_SCOPE);
        let request = instructions
            .split_once(BRIEF_BEGIN)
            .and_then(|(before, rest)| Some((before, rest.rsplit_once(BRIEF_END)?.1)));
        let scoped = match request {
            Some((before, after)) => marks_delta(before) || marks_delta(after),
            None => marks_delta(instructions),
        };
        if scoped { Self::FixDelta } else { self }
    }

    /// The order's words, as the note states them.
    pub fn text(self) -> &'static str {
        match self {
            Self::Probes => REVIEWER_ORDER,
            Self::BeforeProbes => REVIEWER_ORDER_BEFORE_PROBES,
            Self::Initial => INITIAL_REVIEW_ORDER,
            Self::FixDelta => FIX_REVIEW_ORDER,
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

    #[test]
    fn the_fix_scope_is_taken_from_the_delegation_and_only_for_new_contracts() {
        let request = scope(FIX_REVIEW_SCOPE).render(None);
        assert_eq!(
            ReviewerOrder::Initial.for_instructions(&request),
            ReviewerOrder::Initial
        );
        let delegation = format!("{request}\n{FIX_REVIEW_SCOPE}\nVerify agt_first:1");
        assert_eq!(
            ReviewerOrder::Initial.for_instructions(&delegation),
            ReviewerOrder::FixDelta
        );
        for legacy in [ReviewerOrder::Probes, ReviewerOrder::BeforeProbes] {
            assert_eq!(legacy.for_instructions(&delegation), legacy);
        }
    }
}
