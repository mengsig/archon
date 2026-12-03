//! A reviewer the lead delegated after a fail was read is a later round,
//! whatever head it reads and whether or not it answers that fail's IDs.
//! Parallel reads delegated before that fail was read are one round.

use archon_core::aether_ids::AetherAgentId;
use archon_core::ports::AgentBackend;
use archon_daemon::executor;
use serde_json::{Value, json};

use crate::common::{Harness, MODEL, REVIEW_MODEL};
use crate::executor::adaptive_item;
use crate::review_rounds::use_issued_probe_rules;

const HEAD: &str = "0000003abcdef";

/// `reviewer` of `lead`'s failed `HEAD` on `finding`, read as the pump reads it.
async fn failed(h: &Harness, lead: &AetherAgentId, reviewer: &AetherAgentId, finding: Value) {
    let verdict = json!({"verdict": "fail", "head": HEAD, "findings": [finding]});
    h.backend.complete_delegated(reviewer, verdict);
    executor::reviewer_settled(&h.ctx, lead, reviewer)
        .await
        .unwrap();
}

fn vague() -> Value {
    json!({"title": "Consider the error path", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}})
}

/// Whether `lead` was told it cannot count `reviewer`.
fn refused(h: &Harness, lead: &AetherAgentId, reviewer: &AetherAgentId) -> Option<String> {
    let named = format!("cannot count reviewer {reviewer}");
    let messages = h.backend.messages();
    let note = messages
        .iter()
        .find(|(to, text)| to == lead && text.contains(&named));
    note.map(|(_, text)| text.clone())
}

#[tokio::test]
async fn a_reviewer_delegated_after_a_fail_of_the_same_head_needs_a_scenario() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    use_issued_probe_rules(&h, &lead).await;
    let lead = lead.aether_agent.clone().expect("a lead agent");
    let first = h.backend.delegate(&lead, REVIEW_MODEL);
    let peer = h.backend.delegate(&lead, REVIEW_MODEL);
    let concrete = json!({
        "title": "an invalid input panics", "blocking": true,
        "failure_scenario": "a crafted input reaches it",
        "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"},
    });
    failed(&h, &lead, &first, concrete).await;
    assert_eq!(refused(&h, &lead, &first), None, "a concrete fail counts");

    failed(&h, &lead, &peer, vague()).await;
    assert_eq!(
        refused(&h, &lead, &peer),
        None,
        "a parallel read is one round"
    );

    let next = h.backend.delegate(&lead, REVIEW_MODEL);
    failed(&h, &lead, &next, vague()).await;
    let note = refused(&h, &lead, &next).expect("a later read's vague blocker is refused");
    assert!(note.contains("names no concrete failure"), "{note}");
}

/// A fail Archon reads only after the lead delegated the next reviewer still
/// came first: Aether's events say which reviewers existed when it settled.
#[tokio::test]
async fn a_fail_read_late_still_precedes_the_reviewer_delegated_after_it() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    use_issued_probe_rules(&h, &lead).await;
    let lead = lead.aether_agent.clone().expect("a lead agent");
    let first = h.backend.delegate(&lead, REVIEW_MODEL);
    let peer = h.backend.delegate(&lead, REVIEW_MODEL);
    let concrete = json!({
        "title": "an invalid input panics", "blocking": true,
        "failure_scenario": "a crafted input reaches it",
        "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"},
    });
    let verdict = json!({"verdict": "fail", "head": HEAD, "findings": [concrete]});
    h.backend.complete_delegated(&first, verdict);
    let next = h.backend.delegate(&lead, REVIEW_MODEL);
    executor::reviewer_settled(&h.ctx, &lead, &first)
        .await
        .unwrap();
    assert_eq!(refused(&h, &lead, &first), None, "a concrete fail counts");

    failed(&h, &lead, &peer, vague()).await;
    assert_eq!(
        refused(&h, &lead, &peer),
        None,
        "delegated before it settled"
    );
    failed(&h, &lead, &next, vague()).await;
    let note = refused(&h, &lead, &next).expect("delegated after it settled");
    assert!(note.contains("names no concrete failure"), "{note}");
}

/// A worker's own child, which Aether lists after every child of the lead,
/// moves no reviewer's place: one delegated after a fail settled is still later.
#[tokio::test]
async fn a_grandchild_moves_no_reviewer_delegated_after_a_fail() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    use_issued_probe_rules(&h, &lead).await;
    let lead = lead.aether_agent.clone().expect("a lead agent");
    let first = h.backend.delegate(&lead, REVIEW_MODEL);
    let worker = h.backend.delegate_as(&lead, MODEL, "worker");
    h.backend.delegate_as(&worker, MODEL, "worker");
    let concrete = json!({
        "title": "an invalid input panics", "blocking": true,
        "failure_scenario": "a crafted input reaches it",
        "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"},
    });
    let verdict = json!({"verdict": "fail", "head": HEAD, "findings": [concrete]});
    h.backend.complete_delegated(&first, verdict);
    let next = h.backend.delegate(&lead, REVIEW_MODEL);
    let listed = h.backend.descendants(&lead).await.unwrap();
    let order: Vec<_> = listed.iter().map(|d| d.parent == lead).collect();
    assert_eq!(
        order,
        [true, true, true, false],
        "the grandchild comes last"
    );
    executor::reviewer_settled(&h.ctx, &lead, &first)
        .await
        .unwrap();
    assert_eq!(refused(&h, &lead, &first), None, "a concrete fail counts");

    failed(&h, &lead, &next, vague()).await;
    let note = refused(&h, &lead, &next).expect("delegated after it settled");
    assert!(note.contains("names no concrete failure"), "{note}");
}
