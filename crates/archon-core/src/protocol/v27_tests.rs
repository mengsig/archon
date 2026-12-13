//! Protocol 27: an item `deadline` on `enqueue` and `update_item`, absent
//! from what older senders wrote.

use serde_json::json;

use super::*;

#[test]
fn an_enqueue_without_a_deadline_still_reads() {
    const { assert!(PROTOCOL_VERSION >= 27, "27 added the item deadline") };
    let old = json!({"repo": "demo", "pipeline": null, "title": "t", "brief": "b",
        "budget_usd": null, "idempotency_key": null});
    let request: EnqueueRequest = serde_json::from_value(old).expect("an older enqueue");
    assert_eq!(request.deadline, None);
    let written = serde_json::to_value(&request).expect("json");
    assert!(
        written.get("deadline").is_none(),
        "absent stays absent: {written}"
    );
}

#[test]
fn a_deadline_round_trips_on_enqueue_and_update() {
    let at: crate::Timestamp = "2026-12-01T18:00:00Z".parse().unwrap();
    let patch: ItemPatch =
        serde_json::from_value(json!({"deadline": "2026-12-01T18:00:00Z"})).expect("a patch");
    assert_eq!(patch.deadline, Some(at));
    let back = serde_json::to_value(&patch).expect("json");
    let again: ItemPatch = serde_json::from_value(back).expect("read back");
    assert_eq!(again, patch);
}
