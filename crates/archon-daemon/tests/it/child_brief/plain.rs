//! Which file a frozen note points at, and when it may be sent: a note this
//! build froze says so itself, whatever its request quotes, and a plain note
//! an earlier build froze is sent only while the report file of its own run
//! holds the very request it was cut from.

use archon_pipeline::child_brief::one_line;

use super::delivery::{failing_pass, freeze_as_plain, long_brief};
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

#[tokio::test]
async fn a_plain_frozen_note_is_held_while_its_file_holds_other_bytes() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let brief = long_brief();
    let item = item_with_brief(&h, &brief).await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let workspace = h.run(&item.id).await.workspace;
    let delegate = || h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let (kept, late) = (delegate(), delegate());
    hold_children(
        &aether,
        Held::from([held(&kept, "worker"), held(&late, "worker")]),
    );
    // The same length and shown part as the request, yet not its bytes.
    let other = format!("{}liat", "a".repeat(CHILD_BRIEF_LIMIT));
    let path = request_file(&workspace, &item, &brief);
    h.backend.fail_messages_to(&kept, 1);
    handle(&h, &created(&lead, &kept, 44)).await;
    freeze_as_plain(&h, &item).await;
    std::fs::write(&path, &other).expect("the file the frozen note names");
    // Unamended, the item's request is the one the note was cut from.
    h.dispatch().await;
    assert_eq!(notes_to(&h, &kept).len(), 1, "sent once written again");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), brief);
    h.backend.fail_messages_to(&late, 1);
    handle(&h, &created(&lead, &late, 45)).await;
    freeze_as_plain(&h, &item).await;
    std::fs::write(&path, &other).expect("altered again");
    amend(&h, &item, "Also keep the old flag.").await;
    let error = failing_pass(&h).await;
    assert!(
        error.to_string().contains("does not hold its request"),
        "{error}"
    );
    assert!(notes_to(&h, &late).is_empty(), "held, never settled");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        other,
        "not guessed"
    );
    let shown = stage_warnings(&h, &item).await;
    assert!(
        shown.iter().any(|w| w.contains(&format!("child {late}"))),
        "{shown:?}"
    );
    // Still pending: sent once the file holds the request again.
    std::fs::write(&path, brief).expect("restored");
    h.dispatch().await;
    let [note] = notes_to(&h, &late).try_into().expect("sent at last");
    assert!(note.ends_with(&format!("read it whole in {}\n", path.display())));
}

#[tokio::test]
async fn a_frozen_note_in_a_workspace_with_a_control_character_outlives_an_amendment() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let brief = long_brief();
    let item = item_with_brief(&h, &brief).await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let workspace = h.dir.path().join("work\nspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut run = h.run(&item.id).await;
    run.workspace = workspace.clone();
    h.ctx.store.lock().await.update_run(&run).unwrap();
    let delegate = || h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let (plain, fresh) = (delegate(), delegate());
    hold_children(
        &aether,
        Held::from([held(&plain, "worker"), held(&fresh, "worker")]),
    );
    // One note as an earlier build froze it, one as this build does.
    h.backend.fail_messages_to(&plain, 1);
    handle(&h, &created(&lead, &plain, 46)).await;
    freeze_as_plain(&h, &item).await;
    h.backend.fail_messages_to(&fresh, 1);
    handle(&h, &created(&lead, &fresh, 47)).await;
    amend(&h, &item, "Also keep the old flag.").await;
    h.dispatch().await;
    let path = request_file(&workspace, &item, &brief);
    let line = one_line(&path.display().to_string());
    assert!(line.starts_with('"') && !line.contains('\n'), "{line}");
    for child in [&plain, &fresh] {
        let [note] = notes_to(&h, child).try_into().expect("still sent");
        assert!(
            note.ends_with(&format!("read it whole in {line}\n")),
            "{note}"
        );
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), brief);
    assert!(stage_warnings(&h, &item).await.is_empty(), "none held");
}
