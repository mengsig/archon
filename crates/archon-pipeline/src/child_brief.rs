//! The note Archon sends every child delegated beneath a stage's lead: the
//! item's request verbatim and, for a reviewer, the order its scope requires.
//! A lead's own brief to a child is its paraphrase; requirements
//! it drops would otherwise reach no child at all.

/// Most bytes of the request a note carries; the rest is read from a file.
pub const CHILD_BRIEF_LIMIT: usize = 16 * 1024;

/// The lines that delimit the verbatim request.
pub const BRIEF_BEGIN: &str = "<<<ARCHON ITEM REQUEST: BEGIN>>>";
pub const BRIEF_END: &str = "<<<ARCHON ITEM REQUEST: END>>>";

/// The example shared by reviewer instructions and restatement requests.
pub const REVIEW_VERDICT_JSON: &str =
    r#"{"verdict": "pass", "head": "<commit>", "base": "<commit>", "findings": []}"#;
pub const REVIEW_VERDICT_FORMAT: &str = "Use full `head` and `base` commit hashes. Use `\"pass\"` \
    with only non-blocking follow-ups or `\"fail\"` with blockers. If review could not run, use `\"unable\"` with a reason. Mark every finding `\"blocking\": true` or `false` \
    and include `resolved_findings` when verifying fixes.";

pub const REVIEWER_ROUND_LIFECYCLE: &str = "Submit each round's JSON through the structured verdict \
    channel if available, then notify the lead with `send_message`. Otherwise submit and notify \
    the lead with `send_message` containing `REVIEW VERDICT: <verdict JSON>`. Immediately call \
    `wait_for(message_from=<parent>)` after notifying the lead, even after a pass. Resume when \
    asked to verify fixes or restate. Call `complete_task` with your last verdict only after \
    the lead explicitly releases you. Use the structured result field when available or the JSON as your summary.";

pub const REVIEW_PRINCIPLES: &str = "Round 1 is exhaustive: inspect every changed file and return \
    all critiques at once (design, behaviour, brief/operator rules) with evidence where possible \
    (file:line, command+output, screenshot, brief/doc quote). Block by impact only on wrong \
    behaviour reachable in normal operation; nits are non-blocking, and skip tampered persisted \
    state or theoretical races without a reproducer. Stay alive across fix rounds via \
    `send_message` + `wait_for` (verify fixes and regressions; no new unrelated findings unless \
    severe). For risk or uncertain coverage request at most ONE extra reviewer on the same or a stronger allowed model via `escalate: {model, focus, reason}` \
    (hard cap: 2 reviewers, 3 rounds).";

pub const LEGACY_REVIEW_PRINCIPLES: &str = "Read the full request and the specs it relies on. Identify \
    the behaviour changed, the guarantees that must hold, and plausible ways the change could \
    violate them. Run focused independent checks where possible. Ground each blocker in the \
    applicable requirement and include evidence another reviewer can verify, with expected and \
    observed behaviour for any executed check.";

/// The wording shared by the child order and its lead's contract.
pub const BLOCKER_CITATION: &str = "Give each new blocker a verbatim `citation` from the \
    request or from a spec or doc with its path.";
pub const BLOCKER_PROBE: &str = "Give a rerunnable `probe` object with non-empty `command`, \
    `expected`, and `observed` strings that show the violation.";
pub const INSPECTION_RULE: &str = "For a violation provable by inspection, a code citation in \
    `evidence` with `path`, positive `line`, and verbatim `quote` can stand in place of the probe.";
pub const DEMOTION_RULE: &str = "Archon records a new blocker lacking either as a follow-up.";

/// The rule for a contract issued before blockers needed a probe.
pub const REVIEWER_ORDER_BEFORE_PROBES: &str = "As a reviewer: check each requirement the \
    request states against the change, and report every one the change misses as a finding \
    with a `citation` or, for a defect that needs no spec, `evidence` another reviewer can verify.";

pub const WHOLE_READ: &str = "Read the whole change and return every finding in one verdict, \
    including follow-ups, even after you find a blocker.";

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
    Persistent,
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
            Self::Persistent => {
                return format!(
                    "{REVIEW_PRINCIPLES} {WHOLE_READ} Give the lead all findings and their evidence. \
                     Where applicable: {BLOCKER_CITATION} {BLOCKER_PROBE} {INSPECTION_RULE} \
                     Judge blockers by impact. Use the JSON example `{REVIEW_VERDICT_JSON}`. \
                     {REVIEW_VERDICT_FORMAT} {REVIEWER_ROUND_LIFECYCLE}"
                );
            }
            Self::BeforeProbes => return REVIEWER_ORDER_BEFORE_PROBES.to_owned(),
            Self::FixDelta => return FIX_REVIEW_ORDER.to_owned(),
            Self::Probes => ("", false),
            Self::Inspection => ("", true),
            Self::Initial { inspection } => ("Initial review. ", inspection),
        };
        let mut order = format!("{opening}{LEGACY_REVIEW_PRINCIPLES} ");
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

/// Whether `brief` is longer than a note carries, so its whole text must be
/// written where the child can read it.
pub fn is_cut(brief: &str) -> bool {
    brief.len() > CHILD_BRIEF_LIMIT
}

/// Archon's note to a child of item `item`'s stage, whose request is `brief`:
/// its bytes exactly, up to [`CHILD_BRIEF_LIMIT`] on a character boundary, then
/// one line with the bytes omitted and `whole`, where the full request is. A
/// reviewer is told its `order` beneath.
pub fn child_brief_note(
    item: &str,
    brief: &str,
    order: Option<ReviewerOrder>,
    whole: &str,
) -> String {
    assert!(!item.trim().is_empty(), "a request belongs to an item");
    assert!(!brief.trim().is_empty(), "an empty request is not sent");
    assert!(!whole.contains('\n'), "the pointer is one line");
    let shown = &brief[..floor_char_boundary(brief, CHILD_BRIEF_LIMIT)];
    let note = render(item, (shown, brief.len() - shown.len()), order, whole);
    debug_assert!(note.len() <= CHILD_BRIEF_LIMIT + 2048 + whole.len() + item.len());
    note
}

/// Most bytes Aether takes as an agent's `child_preamble`, framing included.
pub const CHILD_PREAMBLE_LIMIT: usize = 16 * 1024;

/// Whether item `item`'s request `brief`, framed as a preamble, is longer than
/// [`CHILD_PREAMBLE_LIMIT`], so its whole text must be written to a file.
pub fn preamble_is_cut(item: &str, brief: &str) -> bool {
    render(item, (brief, 0), None, "").len() > CHILD_PREAMBLE_LIMIT
}

/// The `child_preamble` of item `item`'s stage lead: the worker's note, its
/// request cut on a character boundary so the whole stays within
/// [`CHILD_PREAMBLE_LIMIT`], with the bytes omitted and `whole` named.
pub fn child_preamble(item: &str, brief: &str, whole: &str) -> String {
    assert!(!item.trim().is_empty(), "a request belongs to an item");
    assert!(!brief.trim().is_empty(), "an empty request is not sent");
    assert!(!whole.contains('\n'), "the pointer is one line");
    if !preamble_is_cut(item, brief) {
        return render(item, (brief, 0), None, whole);
    }
    // Omitting every byte has the longest count line: an upper bound on framing.
    let framing = render(item, ("", brief.len()), None, whole).len();
    assert!(
        framing < CHILD_PREAMBLE_LIMIT / 2,
        "the framing leaves room for the request: {framing} bytes"
    );
    let shown = &brief[..floor_char_boundary(brief, CHILD_PREAMBLE_LIMIT - framing)];
    let preamble = render(item, (shown, brief.len() - shown.len()), None, whole);
    assert!(
        preamble.len() <= CHILD_PREAMBLE_LIMIT,
        "Aether refuses a longer one"
    );
    preamble
}

/// What a reviewer is still sent when the request reached it as its lead's
/// preamble: its `order` alone, never the request a second time.
pub fn reviewer_order_note(item: &str, order: ReviewerOrder) -> String {
    assert!(!item.trim().is_empty(), "an order belongs to an item");
    let order = order.text();
    format!(
        "Archon: item {item}'s original request heads your instructions, between \
         {BRIEF_BEGIN} and {BRIEF_END}.\n{order}\n"
    )
}

/// The request's framing around `shown`, the part of it sent, noting the
/// `omitted` bytes and `whole` when any are, with a reviewer's `order` beneath.
fn render(
    item: &str,
    (shown, omitted): (&str, usize),
    order: Option<ReviewerOrder>,
    whole: &str,
) -> String {
    let cut = match omitted {
        0 => String::new(),
        _ => format!(
            "Archon: {omitted} bytes of the request are omitted here; read it whole in {whole}\n"
        ),
    };
    let review = match order {
        Some(order) => format!("\n{}\n", order.text()),
        None => String::new(),
    };
    let relationship = if order == Some(ReviewerOrder::FixDelta) {
        "Use it as reference for the fix mandate. The request's"
    } else {
        "Your parent's brief is its summary; the request's"
    };
    format!(
        "Archon: the original request of item {item}, verbatim. {relationship} \
         explicit constraints (process, scope, \"no sub-agents\", \
         file or tool limits) bind your part of the work too, and you read the documents \
         it names yourself. Ask your parent where the two conflict.\n\n\
         {BRIEF_BEGIN}\n{shown}\n{BRIEF_END}\n{cut}{review}"
    )
}

/// The largest index at most `limit` that starts a character of `text`.
fn floor_char_boundary(text: &str, limit: usize) -> usize {
    if limit >= text.len() {
        return text.len();
    }
    let mut at = limit;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    assert!(
        at > limit.saturating_sub(4),
        "a character is at most 4 bytes"
    );
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_of(note: &str) -> &str {
        let start = note.find(BRIEF_BEGIN).unwrap() + BRIEF_BEGIN.len() + 1;
        let end = note.rfind(BRIEF_END).unwrap() - 1;
        &note[start..end]
    }

    #[test]
    fn a_short_request_is_sent_whole_between_its_delimiters() {
        let brief = "Fix the parser.\nDo not use sub-agents. See `docs/SPEC.md`.";
        let note = child_brief_note("qi_1", brief, None, "/w/request.txt");
        let block = format!("{BRIEF_BEGIN}\n{brief}\n{BRIEF_END}\n");
        assert!(note.ends_with(&block), "{note}");
        assert!(!note.contains("omitted"), "{note}");
        assert!(!note.contains("/w/request.txt"), "no pointer when whole");
        assert!(
            !note.contains(LEGACY_REVIEW_PRINCIPLES),
            "a worker is not told to review"
        );
    }

    #[test]
    fn the_request_keeps_its_leading_and_trailing_whitespace() {
        for brief in ["\n  Fix the parser.\n\n", "\t Fix it \r\n", " x"] {
            let note = child_brief_note("qi_1", brief, None, "/w/r.txt");
            assert_eq!(block_of(&note), brief, "{brief:?}");
        }
    }

    #[test]
    fn a_reviewer_is_told_to_check_every_requirement() {
        let probes = Some(ReviewerOrder::Probes);
        let note = child_brief_note("qi_1", "Ship the thing.", probes, "/w/r.txt");
        let order = note.find(LEGACY_REVIEW_PRINCIPLES).expect("the order");
        assert!(order > note.find(BRIEF_END).unwrap(), "after the request");
    }

    #[test]
    fn a_persistent_reviewer_sends_each_verdict_and_waits_until_release() {
        let note = reviewer_order_note("qi_1", ReviewerOrder::Persistent);
        let example: serde_json::Value = serde_json::from_str(REVIEW_VERDICT_JSON).unwrap();
        assert_eq!(example["verdict"], "pass");
        assert!(example["findings"].is_array());
        assert!(note.contains(REVIEW_VERDICT_JSON));
        assert!(note.contains(REVIEWER_ROUND_LIFECYCLE));
        assert!(!note.contains("submit_verdict"));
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
        let whole = child_brief_note("qi_1", "Ship the thing.", Some(before), "/w/r.txt");
        for note in [whole, reviewer_order_note("qi_1", before)] {
            assert!(note.ends_with(&format!("\n{REVIEWER_ORDER_BEFORE_PROBES}\n")));
            assert!(!note.contains(blocking_rule), "not its lead's rule: {note}");
            assert!(!note.contains("probe"), "{note}");
        }
    }

    #[test]
    fn the_fix_scope_is_taken_from_the_delegation_and_only_for_new_contracts() {
        let request = child_preamble("qi_1", FIX_REVIEW_SCOPE, "/w/r.txt");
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
    fn a_long_request_is_cut_at_the_limit_and_names_its_file() {
        // A multi-byte character straddles the limit: the cut never splits it.
        let brief = format!(
            "{}é{}",
            "a".repeat(CHILD_BRIEF_LIMIT - 1),
            "b ".repeat(2500)
        );
        assert!(is_cut(&brief));
        let probes = Some(ReviewerOrder::Probes);
        let note = child_brief_note("qi_long", &brief, probes, "/w/.archon/reports/r.txt");
        let shown = block_of(&note);
        assert_eq!(shown.len(), CHILD_BRIEF_LIMIT - 1, "cut before the é");
        assert!(brief.starts_with(shown), "the part sent is verbatim");
        let omitted = brief.len() - shown.len();
        let line = format!(
            "\n{BRIEF_END}\nArchon: {omitted} bytes of the request are omitted here; \
             read it whole in /w/.archon/reports/r.txt\n"
        );
        assert!(note.contains(&line), "{}", &note[note.len() - 400..]);
        assert!(
            note.contains(LEGACY_REVIEW_PRINCIPLES),
            "the order survives the cut"
        );
        assert!(note.len() < CHILD_BRIEF_LIMIT + 2048);
    }

    #[test]
    fn a_request_at_the_limit_is_not_cut() {
        let brief = "a".repeat(CHILD_BRIEF_LIMIT);
        assert!(!is_cut(&brief));
        let note = child_brief_note("qi_edge", &brief, None, "/w/r.txt");
        assert_eq!(block_of(&note), brief);
        assert!(!note.contains("omitted"));
    }

    #[test]
    fn a_preamble_carries_the_workers_note_whole() {
        let brief = "Fix the parser.\nDo not use sub-agents.";
        let preamble = child_preamble("qi_1", brief, "/w/r.txt");
        assert_eq!(preamble, child_brief_note("qi_1", brief, None, "/w/r.txt"));
        assert!(!preamble_is_cut("qi_1", brief));
        assert!(
            !preamble.contains(REVIEW_PRINCIPLES),
            "the order is a reviewer's note"
        );
    }

    #[test]
    fn a_long_request_is_cut_so_the_preamble_fits_aethers_limit() {
        let whole = "/w/.archon/reports/request-qi_long.txt";
        // The note's cut alone would overflow once framed; this one never does.
        for brief in [
            "a".repeat(CHILD_BRIEF_LIMIT),
            format!(
                "{}é{}",
                "a".repeat(CHILD_PREAMBLE_LIMIT - 700),
                "é".repeat(5000)
            ),
        ] {
            assert!(preamble_is_cut("qi_long", &brief));
            let preamble = child_preamble("qi_long", &brief, whole);
            assert!(preamble.len() <= CHILD_PREAMBLE_LIMIT, "{}", preamble.len());
            let shown = block_of(&preamble);
            assert!(brief.starts_with(shown), "the part sent is verbatim");
            assert!(shown.len() > CHILD_PREAMBLE_LIMIT - 1024, "{}", shown.len());
            let omitted = brief.len() - shown.len();
            let line = format!(
                "\n{BRIEF_END}\nArchon: {omitted} bytes of the request are omitted here; \
                 read it whole in {whole}\n"
            );
            assert!(
                preamble.ends_with(&line),
                "{}",
                &preamble[preamble.len() - 300..]
            );
        }
    }

    #[test]
    fn a_reviewer_order_note_never_repeats_the_request() {
        let note = reviewer_order_note("qi_1", ReviewerOrder::Probes);
        assert!(note.contains(LEGACY_REVIEW_PRINCIPLES), "{note}");
        assert!(note.contains("qi_1"), "{note}");
        let block = format!("{BRIEF_BEGIN}\n");
        assert!(!note.contains(&block), "never the request's block: {note}");
    }
}
