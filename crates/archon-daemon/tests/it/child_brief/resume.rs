//! A lead resumed warm after an early end runs under a new stage run, yet each
//! child it delegated keeps the note frozen for it and the key it went under.

use std::collections::BTreeMap;

use crate::common::delivery::add_origin;
use archon_core::autonomy::{AutonomyPatch, ReviewLevel};
use archon_core::model::{Effort, ModelPlan};
use archon_core::run::StageOutcome;

use super::*;

/// A strict `adaptive` item, dispatched, whose plan names its reviewers: its
/// lead builds alone and may delegate only those, at their effort or higher.
async fn reviewed_item(h: &Harness) -> QueueItem {
    add_origin(h);
    let plan = ModelPlan(BTreeMap::from([
        (
            "build".into(),
            vec![common::choice(common::MODEL, Effort::Medium)],
        ),
        (
            "build.review".into(),
            vec![common::choice(common::REVIEW_MODEL, Effort::Medium)],
        ),
    ]));
    let mut request = common::enqueue_request(common::REPO_NAME, "adaptive", "a change", plan);
    request.autonomy = AutonomyPatch {
        review: Some(ReviewLevel::Strict),
        ..Default::default()
    };
    let Reply::Item(item) = h.cli(Request::Enqueue(request)).await.expect("enqueued") else {
        panic!("enqueue replies with the item");
    };
    h.dispatch().await;
    item
}

/// Delegate `lead`'s reviewer, on the planned model at the planned effort.
fn planned_reviewer(h: &Harness, aether: &FakeAether, lead: &AetherAgentId) -> AetherAgentId {
    let child = h
        .backend
        .delegate_as(lead, common::REVIEW_MODEL, "reviewer");
    hold_children(aether, Held::from([held(&child, "reviewer")]));
    child
}

/// A completion in prose alone: an early end its lead is resumed warm after.
fn early_end() -> StageOutcome {
    StageOutcome::Completed {
        summary: "I made progress on the change.".into(),
        structured: None,
    }
}

#[tokio::test]
async fn a_note_whose_reply_was_lost_keeps_its_key_across_a_warm_resume() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = reviewed_item(&h).await;
    let first = h.running().await.remove(0);
    let lead = first.aether_agent.clone().expect("a lead");
    let child = planned_reviewer(&h, &aether, &lead);
    // Aether delivers the note, but its reply is lost; then the item is amended.
    h.backend.lose_next_message_reply();
    handle(&h, &created(&lead, &child, 40)).await;
    amend(&h, &item, "Also keep the old flag.").await;
    h.settle_running(|_| early_end()).await;
    h.dispatch().await;
    let resumed = h.running().await.remove(0);
    assert_ne!(resumed.id, first.id, "resumed under a new stage run");
    assert_eq!(resumed.aether_agent.as_ref(), Some(&lead), "the same lead");
    h.dispatch().await;
    let [note] = notes_to(&h, &child)
        .try_into()
        .expect("one note, never two");
    assert!(note.contains(&format!("{BRIEF_BEGIN}\n{}\n", item.brief)));
    assert!(!note.contains("old flag"), "the note as first sent");
    let key = format!("child-brief:{}:{child}", first.id);
    let calls: Vec<String> = (h.backend.message_calls().into_iter())
        .filter(|call| call.starts_with("child-brief:"))
        .collect();
    assert_eq!(
        calls,
        vec![key.clone(), key],
        "the retry under the first key"
    );
    assert!(
        stage_warnings(&h, &item).await.is_empty(),
        "nothing refused"
    );
}

/// The stage run that froze a child's note is unreadable when the resumed
/// lead's pass retries it: the child waits, never sent under a new key.
#[tokio::test]
async fn a_pending_note_waits_while_an_earlier_stage_run_of_its_lead_is_unreadable() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    reviewed_item(&h).await;
    let first = h.running().await.remove(0);
    let lead = first.aether_agent.clone().expect("a lead");
    let child = planned_reviewer(&h, &aether, &lead);
    h.backend.lose_next_message_reply();
    handle(&h, &created(&lead, &child, 40)).await;
    // Every retry as the lead resumes, at its start and in the pass, goes
    // unanswered, so the child stays pending.
    h.backend.fail_messages_to(&child, u32::MAX);
    h.settle_running(|_| early_end()).await;
    executor::coordination::reconcile(&h.ctx)
        .await
        .expect("coordination");
    if let Err(error) = dispatcher::dispatch_once(&h.ctx).await {
        assert!(matches!(error, ArchonError::Protocol(_)), "{error}");
    }
    let resumed = h.running().await.remove(0);
    assert_eq!(resumed.aether_agent.as_ref(), Some(&lead), "the same lead");
    h.backend.fail_messages_to(&child, 0);
    let pending = format!("child_brief_pending/{}/{lead}/{child}", first.run);
    assert!(h.kv(&pending).await.is_some(), "still pending");

    let db = rusqlite::Connection::open(&h.ctx.paths.store).unwrap();
    db.execute(
        "UPDATE stage_runs SET data = '{' WHERE id = ?1",
        [first.id.as_str()],
    )
    .unwrap();
    drop(db);
    // The pass reports the unreadable row; what matters is what it sent.
    let pass = dispatcher::dispatch_once(&h.ctx).await;
    let fresh = format!("child-brief:{}:{child}", resumed.id);
    let calls = h.backend.message_calls();
    assert!(
        !calls.contains(&fresh),
        "never a new key: {calls:?} ({pass:?})"
    );
    assert!(h.kv(&pending).await.is_some(), "the child still waits");
    let running = h.running().await;
    assert!(running.iter().any(|s| s.id == resumed.id), "{pass:?}");
    assert!(notes_to(&h, &child).len() <= 1, "never two notes");
}

/// An earlier build froze a child's note under its lead's first stage run and
/// recorded its delivery under the run it resumed warm as: the later receipt
/// settles the child's replayed event, though its admission record is gone.
#[tokio::test]
async fn a_receipt_under_a_later_stage_run_settles_a_child_frozen_under_an_earlier_one() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = reviewed_item(&h).await;
    let first = h.running().await.remove(0);
    let lead = first.aether_agent.clone().expect("a lead");
    let child = planned_reviewer(&h, &aether, &lead);
    handle(&h, &created(&lead, &child, 41)).await;
    let [note] = notes_to(&h, &child).try_into().expect("delivered");
    h.settle_running(|_| early_end()).await;
    h.dispatch().await;
    let resumed = h.running().await.remove(0);
    assert_ne!(resumed.id, first.id, "resumed under a new stage run");
    let run = &first.run;
    let receipt =
        |stage: &archon_core::id::StageRunId| format!("child_brief/{run}/{stage}/{child}");
    {
        let mut store = h.ctx.store.lock().await;
        let frozen = format!("child_brief/{run}/note/{}/{child}", first.id);
        assert!(store.kv_get(&frozen).unwrap().is_some(), "frozen first");
        let delivered = store.kv_get(&receipt(&first.id)).unwrap().expect("sent");
        store.kv_delete(&receipt(&first.id)).unwrap();
        store.kv_set(&receipt(&resumed.id), &delivered).unwrap();
        store.kv_delete(&format!("link_admitted_{child}")).unwrap();
    }
    handle(&h, &created(&lead, &child, 42)).await;
    h.dispatch().await;
    assert_eq!(notes_to(&h, &child), vec![note], "still exactly one note");
    let pending = format!("child_brief_pending/{run}/{lead}/{child}");
    assert_eq!(h.kv(&pending).await, None, "settled");
    assert!(
        stage_warnings(&h, &item).await.is_empty(),
        "nothing to redo"
    );
}
