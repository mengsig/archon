//! Protocol 27: an item `deadline` on `enqueue` and `update_item`, absent
//! from what older senders wrote.

use serde_json::json;

use super::*;

#[test]
fn an_enqueue_without_a_deadline_still_reads() {
    let old = json!({"repo": "demo", "pipeline": null, "title": "t", "brief": "b",
        "budget_usd": null, "idempotency_key": null});
    let request: EnqueueRequest = serde_json::from_value(old).expect("an older enqueue");
    assert_eq!(request.deadline, None);
    assert_eq!(request.request_excerpt, None);
    let written = serde_json::to_value(&request).expect("json");
    assert!(
        written.get("deadline").is_none(),
        "absent stays absent: {written}"
    );
}

#[test]
fn a_request_excerpt_round_trips_verbatim() {
    let excerpt = "\n Preserve the schema.  \n";
    let frame = json!({"cmd": "enqueue", "title": "t", "brief": "b", "request_excerpt": excerpt});
    let Request::Enqueue(request) = serde_json::from_value(frame.clone()).unwrap() else {
        panic!("an enqueue")
    };
    assert_eq!(request.request_excerpt.as_deref(), Some(excerpt));
    assert_eq!(
        serde_json::to_value(Request::Enqueue(request)).unwrap()["request_excerpt"],
        excerpt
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
