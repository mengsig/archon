//! Why a role review is not yet on record, and how the lead repairs it.

use std::collections::BTreeMap;

use super::{ReviewBudgetLedger, RoleEvaluation, RoleRecordKind, VerificationRole};

/// How a lead repairs a reviewer result Archon could not read or anchor.
const REPAIR: &str = " Delegate a fresh reviewer for each unreadable, voided or missing role (do \
not message a completed reviewer). Require its verification `role`, `outcome` (ACCEPTED, \
ACCEPTED_WITH_RECOMMENDATIONS or BLOCKED), full `head` and `base` commits, and a `findings` \
array (empty for none) in complete_task's top-level `structured` argument, ending its summary \
with `Review result: <JSON>` then `VERDICT: <outcome>`. For a re-check include \
`resolved_findings` listing each blocking ID it verified fixed. For an unanchored delta, \
delegate a fresh whole-change read for that role from the merge base. Then submit the ship \
record again.";

/// The longest reason quoted for one unreadable reviewer.
const MAX_REASON_CHARS: usize = 240;

/// Why `eval` does not pass, naming each reviewer in `ledger` whose result was
/// unreadable and each delta that had nothing to anchor to, with the repair.
pub fn refusal_reason(eval: &RoleEvaluation, ledger: &ReviewBudgetLedger) -> String {
    assert!(!eval.passed, "only a review that does not pass is refused");
    let mut parts = Vec::new();
    if eval.infra_only {
        parts.push(
            "Review could not be completed: all reviewer attempts ended in infrastructure outcomes"
                .to_owned(),
        );
    } else {
        parts.extend(open_work(eval));
    }
    let unread = unreadable(ledger);
    if !unread.is_empty() {
        parts.push(format!(
            "unreadable reviewer results: {}",
            unread.join("; ")
        ));
    }
    let voided = voided(ledger);
    if !voided.is_empty() {
        parts.push(format!(
            "voided reviews, which count for nothing: {}",
            voided.join("; ")
        ));
    }
    if !eval.unanchored.is_empty() {
        parts.push(format!(
            "delta reviews with no readable earlier review of their role to read from: {}",
            eval.unanchored.join(", ")
        ));
    }
    let repairable = !unread.is_empty() || !voided.is_empty() || !eval.unanchored.is_empty();
    let mut why = match parts.is_empty() {
        true => "required role verification is incomplete".to_owned(),
        false => parts.join("; "),
    };
    if repairable {
        why.push('.');
        why.push_str(REPAIR);
    }
    assert!(!why.is_empty(), "a refusal says why");
    why
}

fn open_work(eval: &RoleEvaluation) -> Vec<String> {
    let mut parts = Vec::new();
    if !eval.open_blockers.is_empty() {
        let ids: Vec<_> = eval.open_blockers.values().map(|f| f.id.as_str()).collect();
        parts.push(format!(
            "open blocking findings: {} (a re-check resolves one only by naming its ID in \
             `resolved_findings`)",
            ids.join(", ")
        ));
    }
    if !eval.roles_needing_recheck.is_empty() {
        let roles: Vec<_> = eval
            .roles_needing_recheck
            .iter()
            .map(|r| r.as_str())
            .collect();
        parts.push(format!("roles requiring re-check: {}", roles.join(", ")));
    }
    parts.extend(eval.selection_error.clone());
    parts
}

/// One entry per agent whose every record is an infrastructure outcome: its
/// role when known and the latest reason its result could not be read.
fn unreadable(ledger: &ReviewBudgetLedger) -> Vec<String> {
    let mut latest: BTreeMap<&str, (Option<VerificationRole>, &str)> = BTreeMap::new();
    let mut readable = Vec::new();
    for record in &ledger.records {
        match &record.kind {
            RoleRecordKind::Infra { reason } => {
                latest.insert(&record.agent, (record.role, reason));
            }
            RoleRecordKind::Verdict { .. } => readable.push(record.agent.as_str()),
            RoleRecordKind::Ineligible { .. } => {}
        }
    }
    latest.retain(|agent, _| !readable.contains(agent));
    latest
        .into_iter()
        .map(|(agent, (role, reason))| entry(agent, role, reason))
        .collect()
}

/// One entry per reviewer whose review was voided, with why.
fn voided(ledger: &ReviewBudgetLedger) -> Vec<String> {
    let mut voided: BTreeMap<&str, (Option<VerificationRole>, &str)> = BTreeMap::new();
    for record in &ledger.records {
        if let RoleRecordKind::Ineligible { reason, .. } = &record.kind {
            voided.insert(&record.agent, (record.role, reason));
        }
    }
    voided
        .into_iter()
        .map(|(agent, (role, reason))| entry(agent, role, reason))
        .collect()
}

fn entry(agent: &str, role: Option<VerificationRole>, reason: &str) -> String {
    assert!(!agent.is_empty(), "a reviewer has an agent id");
    let role = role.map_or(String::new(), |role| format!(" ({role})"));
    let reason: String = reason.chars().take(MAX_REASON_CHARS).collect();
    format!(
        "{agent}{role}: {}",
        reason.split_whitespace().collect::<Vec<_>>().join(" ")
    )
}

#[cfg(test)]
mod tests {
    use super::super::{RoleOutcome, RoleReviewRecord, SelectionCheck, evaluate_role_rounds};
    use super::*;
    use archon_core::autonomy::ReviewLevel;
    use serde_json::json;

    const FORK: &str = "1111111111111111111111111111111111111111";
    const EARLY: &str = "5555555555555555555555555555555555555555";
    const MID: &str = "4444444444444444444444444444444444444444";
    const HEAD: &str = "2222222222222222222222222222222222222222";

    fn record(agent: &str, base: Option<&str>, kind: RoleRecordKind) -> RoleReviewRecord {
        RoleReviewRecord {
            agent: agent.into(),
            stage_run: "stg_1".into(),
            role: Some(VerificationRole::CodeReviewer),
            model: "codex/model".into(),
            vendor: "codex".into(),
            head: matches!(kind, RoleRecordKind::Verdict { .. }).then(|| HEAD.into()),
            base: base.map(str::to_owned),
            kind,
        }
    }

    fn accepted() -> RoleRecordKind {
        RoleRecordKind::Verdict {
            outcome: RoleOutcome::Accepted,
            findings: Vec::new(),
            resolved_findings: Vec::new(),
            unresolved_findings: Vec::new(),
            scope_paths: Vec::new(),
        }
    }

    fn evaluate(ledger: &ReviewBudgetLedger) -> RoleEvaluation {
        evaluate_level(ledger, ReviewLevel::Standard)
    }

    fn evaluate_level(ledger: &ReviewBudgetLedger, level: ReviewLevel) -> RoleEvaluation {
        let check = SelectionCheck {
            level,
            touches_code: true,
            multiple_vendors_available: false,
        };
        let at = |commit: &str| [FORK, EARLY, MID, HEAD].iter().position(|c| *c == commit);
        let linear = |a: &str, b: &str| Ok(matches!((at(a), at(b)), (Some(a), Some(b)) if a <= b));
        let forks = [FORK.to_owned()];
        evaluate_role_rounds(ledger, HEAD, check, &forks, linear, |_, _| Ok(vec![])).unwrap()
    }

    #[test]
    fn an_unreviewed_or_unreadable_change_is_refused_and_each_unread_reviewer_named() {
        let none = ReviewBudgetLedger::default();
        for level in [ReviewLevel::Standard, ReviewLevel::Strict] {
            let eval = evaluate_level(&none, level);
            assert!(!eval.passed);
            let why = refusal_reason(&eval, &none);
            assert!(
                why.contains("verification role") && why.contains("got 0"),
                "{why}"
            );
            assert!(!why.contains("Review result:"), "nothing to repair: {why}");
        }
        let mut unread = ReviewBudgetLedger::default();
        let reason = "missing readable outcome".to_owned();
        unread.record_outcome(record("agt_r1", None, RoleRecordKind::Infra { reason }));
        let eval = evaluate(&unread);
        assert!(!eval.passed && eval.infra_only);
        let why = refusal_reason(&eval, &unread);
        assert!(
            why.contains("agt_r1 (code_reviewer): missing readable outcome"),
            "{why}"
        );
        assert!(why.contains("`Review result: <JSON>`"), "{why}");
        assert!(why.contains("Delegate a fresh reviewer"), "{why}");
        assert!(
            !why.contains("send_message"),
            "REPAIR must never instruct messaging a completed reviewer: {why}"
        );
        assert!(
            why.contains("`resolved_findings`"),
            "a re-check names what it resolved"
        );
    }

    #[test]
    fn a_voided_verdict_no_longer_passes_and_frees_only_its_own_head() {
        let mut ledger = ReviewBudgetLedger::default();
        let accepted = verdict(RoleOutcome::Accepted, &[], &[]);
        ledger.record_outcome(read_at("agt_over", HEAD, FORK, accepted));
        assert!(evaluate(&ledger).passed);
        assert!(ledger.void_reviewer("agt_over", "ran above the effort cap"));
        let eval = evaluate(&ledger);
        assert!(
            !eval.passed && !eval.infra_only,
            "a voided review is no outage"
        );
        assert!(ledger.reviewed_heads.is_empty() && ledger.fix_batches == 0);
        assert_eq!(ledger.validate(), Ok(()));
        assert!(
            !ledger.void_reviewer("agt_over", "ran above the effort cap"),
            "nothing left to void"
        );
        let why = refusal_reason(&eval, &ledger);
        assert!(
            why.contains("voided reviews") && why.contains("agt_over (code_reviewer): ran above"),
            "{why}"
        );
        assert!(why.contains("Delegate a fresh reviewer"), "{why}");
    }

    /// The #622 merge-review probe: a policy-voided review excuses no delivery without
    /// review, alone, after an acceptance, or recorded before as an outage.
    #[test]
    fn a_voided_review_is_never_an_outage() {
        let reason = || "ran above the effort cap".to_owned();
        let accepted = verdict(RoleOutcome::Accepted, &[], &[]);
        let mut alone = ReviewBudgetLedger::default();
        alone.record_outcome(record(
            "agt_over",
            None,
            RoleRecordKind::Ineligible {
                reason: reason(),
                blocker: false,
            },
        ));
        assert!(
            !alone.has_only_infra() && !alone.has_any_infra(),
            "{alone:?}"
        );
        let mut recheck = ReviewBudgetLedger::default();
        recheck.record_outcome(read_at("agt_first", HEAD, FORK, accepted));
        recheck.record_outcome(record(
            "agt_over",
            None,
            RoleRecordKind::Ineligible {
                reason: reason(),
                blocker: false,
            },
        ));
        assert_eq!(recheck.accepted_then_infra(), None, "{recheck:?}");
        let mut replaced = ReviewBudgetLedger::default();
        replaced.record_outcome(record(
            "agt_over",
            None,
            RoleRecordKind::Ineligible {
                reason: reason(),
                blocker: false,
            },
        ));
        replaced.record_outcome(read_at(
            "agt_first",
            HEAD,
            FORK,
            verdict(RoleOutcome::Accepted, &[], &[]),
        ));
        replaced.record_outcome(record(
            "agt_crash",
            None,
            RoleRecordKind::Infra {
                reason: "reviewer crashed".into(),
            },
        ));
        assert_eq!(
            replaced.accepted_then_infra(),
            None,
            "a voided review before the accept still excuses nothing: {replaced:?}"
        );
        let mut was_infra = ReviewBudgetLedger::default();
        was_infra.record_outcome(record(
            "agt_over",
            None,
            RoleRecordKind::Infra { reason: reason() },
        ));
        assert!(was_infra.has_only_infra());
        assert!(was_infra.void_reviewer("agt_over", "policy cancelled this reviewer"));
        assert!(!was_infra.has_only_infra(), "{was_infra:?}");
        assert_eq!(was_infra.records.len(), 1);
        assert_eq!(was_infra.validate(), Ok(()));
        let outage = "reviewer crashed".to_owned();
        alone.record_outcome(record(
            "agt_crash",
            None,
            RoleRecordKind::Infra { reason: outage },
        ));
        assert!(
            alone.has_any_infra(),
            "a real outage is recorded: {alone:?}"
        );
        assert!(
            !alone.has_only_infra(),
            "a voided role still owes an eligible review beside an outage: {alone:?}"
        );
    }

    /// A review of `head` from `base` with `kind`.
    fn read_at(agent: &str, head: &str, base: &str, kind: RoleRecordKind) -> RoleReviewRecord {
        RoleReviewRecord {
            head: Some(head.into()),
            ..record(agent, Some(base), kind)
        }
    }

    fn verdict(outcome: RoleOutcome, blockers: &[&str], resolved: &[&str]) -> RoleRecordKind {
        let findings = blockers
            .iter()
            .map(|id| json!({"id": id, "role": "code_reviewer", "blocking": true, "summary": "wrong"}))
            .collect::<Vec<_>>();
        RoleRecordKind::Verdict {
            outcome,
            findings: serde_json::from_value(json!(findings)).expect("role findings"),
            resolved_findings: resolved.iter().map(|id| id.to_string()).collect(),
            unresolved_findings: Vec::new(),
            scope_paths: Vec::new(),
        }
    }

    #[test]
    fn a_delta_counts_once_its_repaired_whole_review_lands_and_resolves_only_what_it_names() {
        // A warm repair records the whole review's verdict after the delta that follows it.
        let unread = RoleRecordKind::Infra {
            reason: "include a findings array".into(),
        };
        for (resolved, passes) in [(&["R1"][..], true), (&[][..], false)] {
            let mut ledger = ReviewBudgetLedger::default();
            ledger.record_outcome(record("agt_whole", None, unread.clone()));
            let fix = verdict(RoleOutcome::Accepted, &[], resolved);
            ledger.record_outcome(read_at("agt_delta", HEAD, MID, fix));
            let blocked = verdict(RoleOutcome::Blocked, &["R1"], &[]);
            ledger.record_outcome(read_at("agt_whole", MID, FORK, blocked));
            let eval = evaluate(&ledger);
            assert_eq!(eval.passed, passes, "{:?}", eval.open_blockers);
            assert!(
                eval.unanchored.is_empty(),
                "the repaired review anchors the delta"
            );
            if !passes {
                let why = refusal_reason(&eval, &ledger);
                assert!(why.contains("open blocking findings: R1"), "{why}");
                assert!(why.contains("ID in `resolved_findings`"), "{why}");
            }
        }
    }

    #[test]
    fn an_unreadable_delta_refusal_names_the_ids_needed_for_a_single_repair() {
        let mut ledger = ReviewBudgetLedger::default();
        let blocked = verdict(RoleOutcome::Blocked, &["R1"], &[]);
        ledger.record_outcome(read_at("agt_whole", MID, FORK, blocked));
        let reason = "missing readable outcome".into();
        ledger.record_outcome(record("agt_delta", None, RoleRecordKind::Infra { reason }));
        let before = evaluate(&ledger);
        let why = refusal_reason(&before, &ledger);
        for required in [
            "agt_delta",
            "open blocking findings: R1",
            "`resolved_findings`",
            "`role`",
            "`outcome`",
            "`head`",
            "`base`",
            "`findings`",
            "Delegate a fresh reviewer",
        ] {
            assert!(why.contains(required), "missing {required}: {why}");
        }
        assert!(
            !why.contains("send_message"),
            "REPAIR must never instruct send_message to a completed reviewer: {why}"
        );
        let fixed = verdict(RoleOutcome::Accepted, &[], &["R1"]);
        ledger.record_outcome(read_at("agt_delta", HEAD, MID, fixed));
        let after = evaluate(&ledger);
        assert!(after.passed && after.open_blockers.is_empty());
    }

    #[test]
    fn a_blocker_raised_twice_resolves_in_whatever_order_its_reviews_were_recorded() {
        // The whole review and a first delta raise R1; a second delta resolves it.
        let blocked = verdict(RoleOutcome::Blocked, &["R1"], &[]);
        let whole = read_at("agt_whole", EARLY, FORK, blocked.clone());
        let first = read_at("agt_first", MID, EARLY, blocked);
        let fixed = verdict(RoleOutcome::Accepted, &[], &["R1"]);
        let fix = read_at("agt_fix", HEAD, MID, fixed);
        let reason = "include a findings array".to_owned();
        let unread = record("agt_whole", None, RoleRecordKind::Infra { reason });
        let chronological = vec![whole.clone(), first.clone(), fix.clone()];
        let repaired_last = vec![unread, first, fix, whole];
        for order in [chronological, repaired_last] {
            let mut ledger = ReviewBudgetLedger::default();
            for outcome in order {
                ledger.record_outcome(outcome);
            }
            let eval = evaluate(&ledger);
            assert!(eval.passed, "{:?}", eval.open_blockers);
            assert!(eval.unanchored.is_empty(), "{:?}", eval.unanchored);
        }
    }

    #[test]
    fn a_delta_a_newer_review_read_past_is_not_named_for_repair() {
        let mut ledger = ReviewBudgetLedger::default();
        let accepted = verdict(RoleOutcome::Accepted, &[], &[]);
        ledger.record_outcome(read_at("agt_delta", MID, EARLY, accepted));
        let blocked = verdict(RoleOutcome::Blocked, &["R2"], &[]);
        ledger.record_outcome(read_at("agt_whole", HEAD, FORK, blocked));
        let eval = evaluate(&ledger);
        assert!(!eval.passed, "R2 stays open");
        assert!(eval.unanchored.is_empty(), "{:?}", eval.unanchored);
        let why = refusal_reason(&eval, &ledger);
        assert!(!why.contains("agt_delta"), "{why}");
    }

    #[test]
    fn a_delta_with_no_earlier_readable_review_is_named_and_a_readable_one_is_not() {
        let mut ledger = ReviewBudgetLedger::default();
        let reason = "include a findings array, empty for zero findings".to_owned();
        ledger.record_outcome(record("agt_whole", None, RoleRecordKind::Infra { reason }));
        ledger.record_outcome(record("agt_delta", Some("3333333"), accepted()));
        let eval = evaluate(&ledger);
        assert!(!eval.passed);
        assert_eq!(eval.unanchored, ["agt_delta"]);
        let why = refusal_reason(&eval, &ledger);
        assert!(
            why.contains("agt_whole (code_reviewer): include a findings array"),
            "{why}"
        );
        assert!(why.contains("to read from: agt_delta"), "{why}");
        assert!(
            !why.contains("agt_delta (code_reviewer)"),
            "a readable delta is not unread"
        );
    }
}
