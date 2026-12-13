//! A role reviewer that finished with no record is asked once, with its
//! assignment, and replaced once if the answer holds none either.

use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::config::{Config, ReviewStrategy};
use archon_core::error::ArchonError;
use archon_core::protocol::{PauseTarget, Request};
use serde_json::json;

use super::only_running;
use crate::common::{Harness, REVIEW_MODEL, completed};
use crate::executor::adaptive_item;

const PROSE: &str = "I read the change and it looks fine.";

/// A running `adaptive` lead under the role strategy and one reviewer of its.
async fn role_review() -> (Harness, AetherAgentId, AetherAgentId) {
    review_under(ReviewStrategy::Roles).await
}

/// A running `adaptive` lead under `strategy` and one reviewer of its.
async fn review_under(strategy: ReviewStrategy) -> (Harness, AetherAgentId, AetherAgentId) {
    let mut config = Config::default();
    config.review.strategy = strategy;
    config.review.auto_repair = false;
    let h = Harness::with_config(config).await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.expect("a running lead has an agent");
    let reviewer = h.backend.delegate(&parent, REVIEW_MODEL);
    (h, parent, reviewer)
}

async fn task_of(h: &Harness, lead: &AetherAgentId, reviewer: &AetherAgentId) -> AetherTaskId {
    let beneath = h.ctx.backend.descendants(lead).await.unwrap();
    let child = beneath.into_iter().find(|d| d.agent == *reviewer);
    child.and_then(|d| d.task).expect("the reviewer has a task")
}

/// `reviewer` finishes its task with `summary` alone, as the daemon then hears.
async fn ends_with(h: &Harness, lead: &AetherAgentId, reviewer: &AetherAgentId, summary: &str) {
    h.backend
        .complete_delegated_with(reviewer, completed(summary));
    archon_daemon::executor::reviewer_settled(&h.ctx, lead, reviewer)
        .await
        .unwrap();
}

fn replacements(h: &Harness, lead: &AetherAgentId, reviewer: &AetherAgentId) -> usize {
    let wanted = format!("cannot count reviewer {reviewer}");
    let notes = h.backend.notes();
    notes
        .iter()
        .filter(|(to, text)| to == lead && text.contains(&wanted))
        .count()
}

#[tokio::test]
async fn a_role_reviewer_returning_prose_twice_is_asked_once_then_replaced_once() {
    let (h, lead, reviewer) = role_review().await;
    ends_with(&h, &lead, &reviewer, PROSE).await;
    assert_eq!(h.backend.reopens().len(), 1, "asked once");
    assert_eq!(replacements(&h, &lead, &reviewer), 0, "the lead waits");

    ends_with(&h, &lead, &reviewer, PROSE).await;
    for _replayed in 0..2 {
        archon_daemon::executor::reviewer_settled(&h.ctx, &lead, &reviewer)
            .await
            .unwrap();
    }
    assert_eq!(h.backend.reopens().len(), 1, "never asked twice");
    assert_eq!(replacements(&h, &lead, &reviewer), 1);
    let notes = h.backend.notes();
    assert!(
        notes
            .iter()
            .any(|(_, text)| text.contains("\"role\": \"code_reviewer\"")),
        "the replacement gets the role's shape: {notes:?}"
    );
    h.dispatch().await;
    assert_eq!(replacements(&h, &lead, &reviewer), 1);
}

#[tokio::test]
async fn a_missing_review_record_is_requested_after_the_pause_is_lifted() {
    let (mut h, lead, reviewer) = role_review().await;
    let stage = only_running(&h, "build").await;
    let item = h.ctx.store.lock().await.run(&stage.run).unwrap().item;
    let target = PauseTarget::Item { item };
    h.backend
        .fail_next_pause(ArchonError::Invalid("fixture refuses pause".into()));
    let refused = h.cli(Request::Pause(target.clone())).await;
    assert!(matches!(refused, Err(ArchonError::Unavailable(_))));

    ends_with(&h, &lead, &reviewer, PROSE).await;
    assert!(h.backend.reopens().is_empty(), "the reviewer is held");
    h.restart();
    archon_daemon::executor::recover(&h.ctx)
        .await
        .expect("recover the stage");
    h.dispatch().await;
    assert!(
        h.backend.reopens().is_empty(),
        "the pause survives a restart"
    );

    h.cli(Request::Resume(target))
        .await
        .expect("lift the pause");
    h.dispatch().await;
    let asks = h.backend.reopens();
    assert_eq!(
        asks.len(),
        1,
        "the stored re-ask continues without another completion event"
    );
    assert_eq!(asks[0].0, reviewer);
    h.dispatch().await;
    assert_eq!(h.backend.reopens(), asks);
}

#[tokio::test]
async fn a_verdict_line_without_a_findings_array_is_asked_again_with_its_assignment() {
    let (h, lead, reviewer) = role_review().await;
    let task = task_of(&h, &lead, &reviewer).await;
    let head = "abcdef1234567";
    h.backend.set_review_assignment(
        &task,
        json!({"role": "QA", "head": head, "base": "1234567"}),
    );
    ends_with(&h, &lead, &reviewer, "VERDICT: ACCEPTED").await;
    let asked = h.backend.reopens();
    assert_eq!(asked.len(), 1, "{asked:?}");
    let (agent, text, _) = &asked[0];
    assert_eq!(agent, &reviewer);
    let lines = format!("Review role: qa\nReview head: {head}\nReview base: 1234567\n");
    assert!(text.starts_with(&lines), "{text}");
    assert!(text.contains("\"role\": \"qa\""), "{text}");
}

/// A standalone reviewer's verdict line with no findings holds no record its
/// gate reads: it is asked once, for the gate's own shape.
#[tokio::test]
async fn a_bare_standalone_verdict_line_is_asked_for_the_gate_s_shape() {
    let (h, lead, reviewer) = review_under(ReviewStrategy::Legacy).await;
    let legacy = "I read the change.\nVERDICT: PASS";
    ends_with(&h, &lead, &reviewer, legacy).await;
    let asked = h.backend.reopens();
    assert_eq!(asked.len(), 1, "{asked:?}");
    let (agent, text, _) = &asked[0];
    assert_eq!(agent, &reviewer);
    assert!(text.contains("VERDICT: PASS or VERDICT: FAIL"), "{text}");
    assert!(!text.contains("\"verdict\": \"pass\" or"), "{text}");

    ends_with(&h, &lead, &reviewer, legacy).await;
    assert_eq!(h.backend.reopens().len(), 1, "never asked twice");
}

/// A standalone reviewer's whole record, its structured head, base and
/// findings with the final verdict line, is read as the gate reads it: no ask.
#[tokio::test]
async fn a_valid_standalone_record_is_not_asked_again() {
    let (h, lead, reviewer) = review_under(ReviewStrategy::Legacy).await;
    let build = only_running(&h, "build").await;
    let workspace = h.ctx.store.lock().await.run(&build.run).unwrap().workspace;
    let head = crate::common::delivery::change(&workspace)["commit"].clone();
    let head = head.as_str().expect("a commit").to_owned();
    let base = crate::common::git(&workspace, &["rev-parse", &format!("{head}^")]);
    let record = json!({"head": head, "base": base.trim(), "findings": []});
    let outcome = archon_core::run::StageOutcome::Completed {
        summary: "Read the whole change.\nVERDICT: PASS".into(),
        structured: Some(record),
    };
    h.backend.complete_delegated_with(&reviewer, outcome);
    archon_daemon::executor::reviewer_settled(&h.ctx, &lead, &reviewer)
        .await
        .unwrap();
    let asked = h.backend.reopens();
    assert!(
        asked.is_empty(),
        "a readable record is not asked for: {asked:?}"
    );
    assert_eq!(replacements(&h, &lead, &reviewer), 0);
}
