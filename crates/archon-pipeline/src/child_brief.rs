//! Render the item scope Archon places in instructions or sends as a note.

use std::fmt::Write as _;

/// Most bytes Aether takes as an agent's child preamble, framing included.
pub const CHILD_PREAMBLE_LIMIT: usize = 16 * 1024;

/// The lines that delimit the verbatim request.
pub const BRIEF_BEGIN: &str = "<<<ARCHON ITEM REQUEST: BEGIN>>>";
pub const BRIEF_END: &str = "<<<ARCHON ITEM REQUEST: END>>>";

pub const REVIEW_PRINCIPLES: &str = "Read the full request and the specs it relies on. Identify \
    the behaviour changed, the guarantees that must hold, and plausible ways the change could \
    violate them. Run focused independent checks where possible. Ground each blocker in the \
    applicable requirement and include evidence another reviewer can verify, with expected and \
    observed behaviour for any executed check.";

/// The wording shared by the child order and its lead's contract.
pub const BLOCKER_CITATION: &str = "Where a requirement is written, give the blocker a \
    verbatim `citation` from the request or from a spec or doc with its path.";
pub const BLOCKER_PROBE: &str = "Where a check can be rerun, give a `probe` object with \
    non-empty `command`, `expected`, and `observed` strings that show the violation.";
pub const INSPECTION_RULE: &str = "For a violation provable by inspection, a code citation in \
    `evidence` with `path`, positive `line`, and verbatim `quote` can stand in place of the probe.";
pub const DEMOTION_RULE: &str = "A blocker needs at least one `evidence` entry of any kind, a \
    citation, a probe or a file location; Archon records a blocker with none as a follow-up.";
/// The [`DEMOTION_RULE`] contracts were issued with while a blocker needed a citation and a
/// probe: it still marks such a contract as issued after probes.
pub const ISSUED_PROBE_RULE: &str = "Archon records a new blocker lacking either as a follow-up.";

/// The rule for a contract issued before blockers needed a probe.
pub const REVIEWER_ORDER_BEFORE_PROBES: &str = "As a reviewer: check each requirement the \
    request states against the change, and report every one the change misses as a finding \
    with a `citation` or, for a defect that needs no spec, `evidence` another reviewer can verify.";

/// Round 1: one exhaustive read, so a change needs as few review rounds as possible.
pub const WHOLE_READ: &str = "Read the whole change: every changed file, and say which files \
    you covered. Return every finding in one verdict, general, design and UX ones and \
    follow-ups included, even after you find a blocker. Name a recurring pattern once and list \
    every instance. Attach each finding's evidence as an `evidence` list of any kind: a failing \
    command with its output or stderr, an exit status, a file:line or code quote, a screenshot \
    or artifact path, a doc reference, a URL or text; a `path` is optional. Block by impact: \
    wrong, unsafe, not what was asked, or worse than an approved design. Style nits and problems the change did not \
    introduce are non-blocking follow-ups.";

/// The lead includes this standalone line when delegating a fix review.
pub const FIX_REVIEW_SCOPE: &str = "Archon review scope: fix delta";

pub const FIX_REVIEW_ORDER: &str = "Fix review. Read the delta from the last reviewed head \
    and check each finding in the fix mandate. Check only the fixes and what they touched: \
    a new would-be blocker stays blocking when a fix caused it, when it is serious, or when \
    the comparison below is inconclusive; only a proven pre-existing non-serious one is a follow-up. Return verified IDs in `resolved_findings` \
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
    Probes,
    BeforeProbes,
    Inspection,
    Initial { inspection: bool },
    FixDelta,
}

impl ReviewerOrder {
    /// The order for a lead issued a contract with neither inspection nor a fix order.
    pub fn issued(issued_before_probes: bool) -> Self {
        match issued_before_probes {
            true => Self::BeforeProbes,
            false => Self::Probes,
        }
    }

    pub fn for_instructions(self, instructions: &str) -> Self {
        if !matches!(self, Self::Initial { .. }) {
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
    pub fn text(self) -> String {
        let (opening, inspection) = match self {
            Self::BeforeProbes => return REVIEWER_ORDER_BEFORE_PROBES.to_owned(),
            Self::FixDelta => return format!("{FIX_REVIEW_ORDER} {DEMOTION_RULE}"),
            Self::Probes => ("", false),
            Self::Inspection => ("", true),
            Self::Initial { inspection } => ("Initial review. ", inspection),
        };
        let mut order = format!("{opening}{REVIEW_PRINCIPLES} ");
        if self != Self::Probes {
            order.push_str(WHOLE_READ);
            order.push(' ');
        }
        order.push_str(BLOCKER_CITATION);
        order.push(' ');
        order.push_str(BLOCKER_PROBE);
        order.push(' ');
        if inspection {
            order.push_str(INSPECTION_RULE);
            order.push(' ');
        }
        order.push_str(DEMOTION_RULE);
        assert!(order.contains(BLOCKER_PROBE));
        assert_eq!(order.contains(INSPECTION_RULE), inspection);
        order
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
    fn a_reviewer_is_told_the_order_its_leads_contract_was_issued_with() {
        let blocking_rule = DEMOTION_RULE;
        assert!(ReviewerOrder::Probes.text().contains(blocking_rule));
        assert!(!ReviewerOrder::Probes.text().contains(INSPECTION_RULE));
        assert!(ReviewerOrder::Inspection.text().contains(INSPECTION_RULE));
        assert_eq!(ReviewerOrder::issued(false), ReviewerOrder::Probes);
        let before = ReviewerOrder::issued(true);
        assert_eq!(before.text(), REVIEWER_ORDER_BEFORE_PROBES);
        let note = reviewer_order_note("qi_1", before);
        assert!(note.ends_with(&format!("\n{REVIEWER_ORDER_BEFORE_PROBES}\n")));
        assert!(!note.contains(blocking_rule), "{note}");
        assert!(!note.contains("probe"), "{note}");
    }

    #[test]
    fn the_fix_scope_is_taken_from_the_delegation_and_only_for_new_contracts() {
        let request = scope(FIX_REVIEW_SCOPE).render(None);
        let delegation = format!("{request}\n{FIX_REVIEW_SCOPE}\nVerify agt_first:1");
        for inspection in [true, false] {
            let initial = ReviewerOrder::Initial { inspection };
            assert_eq!(initial.for_instructions(&request), initial);
            assert_eq!(
                initial.for_instructions(&delegation),
                ReviewerOrder::FixDelta
            );
        }
        for legacy in [ReviewerOrder::Probes, ReviewerOrder::BeforeProbes] {
            let order = legacy.for_instructions(&delegation);
            assert_eq!(order, legacy);
            assert!(!reviewer_order_note("qi_1", order).contains(WHOLE_READ));
        }
    }

    #[test]
    fn round_one_reads_exhaustively_and_round_two_verifies_only_the_fixes() {
        for inspection in [true, false] {
            let order = ReviewerOrder::Initial { inspection }.text();
            for said in [
                "every changed file, and say which files you covered",
                "general, design and UX ones",
                "Name a recurring pattern once and list every instance",
                "a `path` is optional",
                "Style nits and problems the change did not introduce are non-blocking",
            ] {
                assert!(order.contains(said), "{said}: {order}");
            }
        }
        let fix = ReviewerOrder::FixDelta.text();
        assert!(
            fix.contains("Check only the fixes and what they touched"),
            "{fix}"
        );
        assert!(fix.contains("stays blocking when a fix caused it"), "{fix}");
        assert!(!fix.contains(WHOLE_READ), "{fix}");
    }

    #[test]
    fn a_reviewer_order_note_never_repeats_the_request() {
        let note = reviewer_order_note("qi_1", ReviewerOrder::Probes);
        assert!(note.contains(REVIEW_PRINCIPLES), "{note}");
        assert!(note.contains("qi_1"), "{note}");
        let block = format!("{BRIEF_BEGIN}\n");
        assert!(!note.contains(&block), "never the request's block: {note}");
    }
}
