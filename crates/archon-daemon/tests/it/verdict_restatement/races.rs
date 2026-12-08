//! Replacement requests under the races a lagging pump allows: late completions,
//! Archon's own cancellations, and two requests open at once.

use archon_aether::events::{AetherEvent, EventKind};
use archon_core::aether_ids::AetherAgentId;
use archon_core::protocol::Reply;
use archon_core::run::{StageOutcome, StageRun};
use serde_json::Value;

use super::only_running;
use super::records::precheck;
use super::task_result::{
    asked_for_replacement, completes, replacement_requested, spawned, task_completed, told_about,
    unreadable, watched, whole_pass,
};
use crate::common::delivery::{change, pass_by};
use crate::common::{Harness, git};
use crate::executor::adaptive_item;
use crate::review_rounds::handle;

/// Precheck of `delivery` as a lead that rests its pass on `reviewer`.
async fn shipped_on(
    h: &Harness,
    lead: &StageRun,
    delivery: &Value,
    reviewer: &AetherAgentId,
) -> Result<Reply, archon_core::error::ArchonError> {
    assert!(delivery["commit"].is_string(), "{delivery}");
    assert!(lead.aether_agent.is_some(), "a running lead");
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(std::slice::from_ref(reviewer))["review"].clone();
    precheck(h, lead, proposed).await
}

/// A reviewer delegated after a replacement settled, but before Archon read it, is no spare.
#[tokio::test]
async fn a_reviewer_delegated_after_a_queued_answer_gets_its_own_replacement() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let _aether = watched(&h).await;
    let delivery = replacement_requested(&h, &lead).await;
    let head = delivery["commit"].clone();
    let base = git(&h.repo, &["rev-parse", "main"]);

    let first = spawned(&h, &lead, 11).await;
    let pass = whole_pass(&head, &base);
    h.backend.complete_delegated_with(&first, pass.clone());
    let later = spawned(&h, &lead, 12).await;
    handle(&h, &task_completed(&lead, &first, &pass)).await;
    completes(&h, &lead, &later, unreadable(&head)).await;

    let asked = asked_for_replacement(&h);
    let about: Vec<_> = asked
        .iter()
        .filter(|n| n.contains(later.as_str()))
        .collect();
    assert!(
        about
            .iter()
            .any(|n| n.contains("Delegate one fresh reviewer")),
        "the later reviewer opens its own request: {asked:?}"
    );
    assert!(
        about.iter().all(|n| !n.contains("not counted")),
        "{asked:?}"
    );
}

/// The round cap never cancels the replacement of a request that still stands open.
#[tokio::test]
async fn a_requested_replacement_past_the_round_cap_is_not_cancelled() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let fake = watched(&h).await;
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let base = git(&h.repo, &["rev-parse", "main"]);

    let mut head = Value::Null;
    for seq in 10..13 {
        head = change(&workspace)["commit"].clone();
        let reader = spawned(&h, &lead, seq).await;
        completes(&h, &lead, &reader, whole_pass(&head, &base)).await;
    }
    let silent = spawned(&h, &lead, 13).await;
    completes(&h, &lead, &silent, unreadable(&head)).await;
    let asked = asked_for_replacement(&h);
    assert!(
        asked
            .iter()
            .any(|n| n.contains("Delegate one fresh reviewer")),
        "a request stands open: {asked:?}"
    );

    // A fourth head: any reviewer but the requested one is now past the cap.
    change(&workspace);
    spawned(&h, &lead, 14).await;
    let cancels = fake.received_named("cancel");
    assert!(cancels.is_empty(), "the replacement runs: {cancels:?}");
}

/// A reviewer the lead delegates on `model`, announced as Aether creates it.
async fn spawned_on(h: &Harness, lead: &StageRun, model: &str) -> AetherAgentId {
    let parent = lead.aether_agent.as_ref().expect("a running lead");
    let reviewer = h.backend.delegate(parent, model);
    assert_ne!(parent, &reviewer);
    let created = AetherEvent {
        seq: 11,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: Some(parent.clone()),
        run: None,
        kind: EventKind::AgentCreated {
            model: model.parse().expect("a model"),
            name: "reviewer".into(),
        },
    };
    handle(h, &created).await;
    reviewer
}

/// Aether's `task.cancelled` event, after `reviewer`'s task stopped.
fn stopped(h: &Harness, lead: &StageRun, reviewer: &AetherAgentId) -> AetherEvent {
    assert!(lead.aether_agent.is_some(), "a running lead");
    assert_ne!(lead.aether_agent.as_ref(), Some(reviewer));
    let reason = Some("archon policy: model".to_owned());
    let cancelled = StageOutcome::Cancelled {
        reason: reason.clone(),
    };
    h.backend.stop_delegated(reviewer, cancelled);
    AetherEvent {
        seq: 13,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: lead.aether_agent.clone(),
        run: None,
        kind: EventKind::TaskCancelled { reason },
    }
}

/// A replacement Archon cancels for its model spends no request; the next one still counts.
#[tokio::test]
async fn a_replacement_cancelled_for_its_model_spends_no_request() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let fake = watched(&h).await;
    let delivery = replacement_requested(&h, &lead).await;
    let head = delivery["commit"].clone();
    let base = git(&h.repo, &["rev-parse", "main"]);

    let wrong = spawned_on(&h, &lead, "claude-code/claude-haiku-5-5").await;
    assert_eq!(fake.received_named("cancel").len(), 1, "a policy cancel");
    handle(&h, &stopped(&h, &lead, &wrong)).await;
    let asked = asked_for_replacement(&h);
    assert!(
        asked.iter().all(|n| !n.contains("INFRASTRUCTURE")),
        "the lead may delegate again: {asked:?}"
    );

    let right = spawned(&h, &lead, 14).await;
    completes(&h, &lead, &right, whole_pass(&head, &base)).await;
    let reply = shipped_on(&h, &lead, &delivery, &right).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
}

/// Once one request is spent the review ends, though another still stands open.
#[tokio::test]
async fn a_spent_request_ends_the_review_while_another_stands_open() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let _aether = watched(&h).await;
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let delivery = change(&workspace);
    let silent = unreadable(&delivery["commit"]);

    let first = spawned(&h, &lead, 10).await;
    let second = spawned(&h, &lead, 11).await;
    completes(&h, &lead, &first, silent.clone()).await;
    // Replaces `first` only: it exists before `second` settles.
    let replacement = spawned(&h, &lead, 12).await;
    completes(&h, &lead, &second, silent.clone()).await;
    completes(&h, &lead, &replacement, silent).await;

    let about = told_about(&h, &second);
    assert!(
        about
            .iter()
            .any(|n| n.contains("Delegate one fresh reviewer")),
        "the second request is open: {about:?}"
    );
    let asked = asked_for_replacement(&h);
    assert!(
        asked.iter().any(|n| n.contains("INFRASTRUCTURE")),
        "the first request is spent: {asked:?}"
    );
    let reply = shipped_on(&h, &lead, &delivery, &first).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
}
