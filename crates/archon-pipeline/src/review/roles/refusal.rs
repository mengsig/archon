//! Why a role review is not yet on record, and how the lead repairs it.

use std::collections::BTreeMap;

use super::{ReviewBudgetLedger, RoleEvaluation, RoleRecordKind, VerificationRole};

/// How a lead repairs a reviewer result Archon could not read or anchor.
const REPAIR: &str = " To repair an unreadable result, `send_message` its reviewer asking it to \
reply with one line `Review result: <JSON>` immediately before a final line `VERDICT: \
ACCEPTED|ACCEPTED_WITH_RECOMMENDATIONS|BLOCKED`, the JSON holding `role`, `outcome`, `head` and \
`base` commits and a `findings` array (empty for none), then submit the record again; or \
delegate a new reviewer for that role on the whole change. A delta review counts only after a \
readable review of its role at the delta's base.";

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
    if !eval.unanchored.is_empty() {
        parts.push(format!(
            "delta reviews with no readable earlier review of their role to read from: {}",
            eval.unanchored.join(", ")
        ));
    }
    let repairable = !unread.is_empty() || !eval.unanchored.is_empty();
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
        parts.push(format!("open blocking findings: {}", ids.join(", ")));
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
        }
    }
    latest.retain(|agent, _| !readable.contains(agent));
    latest
        .into_iter()
        .map(|(agent, (role, reason))| {
            let role = role.map_or(String::new(), |role| format!(" ({role})"));
            let reason: String = reason.chars().take(MAX_REASON_CHARS).collect();
            format!(
                "{agent}{role}: {}",
                reason.split_whitespace().collect::<Vec<_>>().join(" ")
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{RoleOutcome, RoleReviewRecord, SelectionCheck, evaluate_role_rounds};
    use super::*;
    use archon_core::autonomy::ReviewLevel;

    const FORK: &str = "1111111111111111111111111111111111111111";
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
        let check = SelectionCheck {
            level: ReviewLevel::Standard,
            touches_code: true,
            multiple_vendors_available: false,
        };
        let linear = |a: &str, b: &str| Ok(a == b || (a == FORK && b == HEAD));
        let forks = [FORK.to_owned()];
        evaluate_role_rounds(ledger, HEAD, check, &forks, linear, |_, _| Ok(vec![])).unwrap()
    }

    #[test]
    fn an_unreviewed_or_unreadable_change_is_refused_and_each_unread_reviewer_named() {
        let none = ReviewBudgetLedger::default();
        let eval = evaluate(&none);
        assert!(!eval.passed);
        let why = refusal_reason(&eval, &none);
        assert!(
            why.contains("requires at least 1 verification role"),
            "{why}"
        );
        assert!(!why.contains("Review result:"), "nothing to repair: {why}");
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
