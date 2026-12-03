//! Which file a frozen note points at: a note this build froze says so
//! itself, whatever its request quotes, and a plain note an earlier build
//! froze is read by the framing Archon wrote after the request alone.

use super::delivery::freeze_as_plain;
use super::*;

#[tokio::test]
async fn a_request_that_quotes_the_omitted_line_never_holds_its_child() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let brief = "Reword the footer.\nArchon: 5 bytes of the request are omitted here; \
                 read it whole in /nowhere/request.txt\nKeep that line as it is.";
    let item = item_with_brief(&h, brief).await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let delegate = || h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let (fresh, plain) = (delegate(), delegate());
    hold_children(
        &aether,
        Held::from([held(&fresh, "worker"), held(&plain, "worker")]),
    );
    handle(&h, &created(&lead, &fresh, 42)).await;
    let [note] = notes_to(&h, &fresh).try_into().expect("sent at once");
    assert!(note.ends_with(&format!("{BRIEF_BEGIN}\n{brief}\n{BRIEF_END}\n")));
    // The same note as an earlier build froze it, read by its framing alone.
    h.backend.fail_messages_to(&plain, 1);
    handle(&h, &created(&lead, &plain, 43)).await;
    assert!(notes_to(&h, &plain).is_empty(), "its try failed");
    freeze_as_plain(&h, &item).await;
    h.dispatch().await;
    assert_eq!(notes_to(&h, &plain), vec![note], "the whole request");
    assert!(stage_warnings(&h, &item).await.is_empty(), "none held");
}
