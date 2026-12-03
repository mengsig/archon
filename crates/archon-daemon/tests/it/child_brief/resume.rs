//! A lead resumed warm after an early end runs under a new stage run, yet each
//! child it delegated keeps the note frozen for it and the key it went under.

use archon_core::run::StageOutcome;

use super::*;
use crate::capped_retry::strict_item;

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
    let item = strict_item(&h).await;
    let first = h.running().await.remove(0);
    let lead = first.aether_agent.clone().expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    // Aether delivers the note, but its reply is lost; then the item is amended.
    h.backend.lose_next_message_reply();
    handle(&h, &created(&lead, &worker, 40)).await;
    amend(&h, &item, "Also keep the old flag.").await;
    h.settle_running(|_| early_end()).await;
    h.dispatch().await;
    let resumed = h.running().await.remove(0);
    assert_ne!(resumed.id, first.id, "resumed under a new stage run");
    assert_eq!(resumed.aether_agent.as_ref(), Some(&lead), "the same lead");
    h.dispatch().await;
    let [note] = notes_to(&h, &worker)
        .try_into()
        .expect("one note, never two");
    assert!(note.contains(&format!("{BRIEF_BEGIN}\n{}\n", item.brief)));
    assert!(!note.contains("old flag"), "the note as first sent");
    let key = format!("child-brief:{}:{worker}", first.id);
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
