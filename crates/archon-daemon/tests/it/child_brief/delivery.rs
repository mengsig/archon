//! What reaches a child, and when: only once the policy admits it, as a note
//! frozen at its first attempt and sent under one key, pointing at a file
//! named by the request's content on one line, and retried until it lands
//! without holding back the children beside it.

use std::time::Duration;

use archon_core::model::Effort;
use archon_core::ports::AgentBackend;
use archon_pipeline::child_brief::{child_brief_note, one_line};

use super::*;

/// A request too long for a note, so the note points at its file.
pub(super) fn long_brief() -> String {
    format!("{}tail", "a".repeat(CHILD_BRIEF_LIMIT))
}

/// One dispatch pass that must fail, as when a child's brief is retried.
pub(super) async fn failing_pass(h: &Harness) -> ArchonError {
    executor::coordination::reconcile(&h.ctx)
        .await
        .expect("coordination");
    let pass = dispatcher::dispatch_once(&h.ctx).await;
    pass.expect_err("the pass reports the brief that failed")
}

#[tokio::test]
async fn a_request_file_that_cannot_be_written_holds_the_note_and_warns() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let brief = long_brief();
    let item = item_with_brief(&h, &brief).await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let workspace = h.run(&item.id).await.workspace;
    let reports = workspace.join(".archon/reports");
    let aside = workspace.join(".archon/reports-aside");
    std::fs::create_dir_all(workspace.join(".archon")).unwrap();
    if reports.exists() {
        std::fs::rename(&reports, &aside).unwrap();
    }
    std::fs::write(&reports, "not a directory").unwrap();
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    handle(&h, &created(&lead, &worker, 30)).await;
    assert!(notes_to(&h, &worker).is_empty(), "no note without its file");
    let error = failing_pass(&h).await;
    assert!(matches!(error, ArchonError::Io { .. }), "{error:?}");
    let [warning] = notes_to(&h, &lead).try_into().expect("warned once");
    assert!(warning.contains("could not write"), "{warning}");
    assert!(warning.contains(item.id.as_str()), "{warning}");
    assert!(!warning.contains("queue show"), "no mutable fallback");
    assert_eq!(stage_warnings(&h, &item).await, vec![warning]);
    // Once the file can be written, the next pass sends the note.
    std::fs::remove_file(&reports).unwrap();
    if aside.exists() {
        std::fs::rename(&aside, &reports).unwrap();
    }
    h.dispatch().await;
    let [note] = notes_to(&h, &worker).try_into().expect("sent at last");
    let path = request_file(&workspace, &item, &brief);
    assert!(note.ends_with(&format!("read it whole in {}\n", path.display())));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), brief);
    assert_eq!(notes_to(&h, &lead).len(), 1, "no second warning");
}

#[tokio::test]
async fn a_note_whose_first_file_write_failed_keeps_its_request_across_an_amendment() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let brief = long_brief();
    let item = item_with_brief(&h, &brief).await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let workspace = h.run(&item.id).await.workspace;
    let reports = workspace.join(".archon/reports");
    let aside = workspace.join(".archon/reports-aside");
    std::fs::create_dir_all(workspace.join(".archon")).unwrap();
    if reports.exists() {
        std::fs::rename(&reports, &aside).unwrap();
    }
    std::fs::write(&reports, "not a directory").unwrap();
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    handle(&h, &created(&lead, &worker, 35)).await;
    assert!(notes_to(&h, &worker).is_empty(), "no note without its file");
    // Amended before the reports can be written: the first attempt's request stands.
    let amended = amend(&h, &item, "Also keep the old flag.").await;
    std::fs::remove_file(&reports).unwrap();
    if aside.exists() {
        std::fs::rename(&aside, &reports).unwrap();
    }
    h.dispatch().await;
    let [note] = notes_to(&h, &worker).try_into().expect("sent at last");
    let path = request_file(&workspace, &item, &brief);
    assert!(note.ends_with(&format!("read it whole in {}\n", path.display())));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), brief);
    let amended_path = request_file(&workspace, &item, &amended.brief);
    assert!(!amended_path.exists(), "the amended request is not sent");
}

#[tokio::test]
async fn a_workspace_path_with_a_newline_is_named_on_one_line() {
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
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    handle(&h, &created(&lead, &worker, 31)).await;
    let [note] = notes_to(&h, &worker).try_into().expect("one note");
    let path = request_file(&workspace, &item, &brief);
    let line = one_line(&path.display().to_string());
    assert!(line.starts_with('"') && !line.contains('\n'), "{line}");
    assert!(
        note.ends_with(&format!("read it whole in {line}\n")),
        "{note}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), brief);
}

#[tokio::test]
async fn a_retry_after_a_lost_reply_repeats_the_frozen_note_across_an_amendment() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = item_with_brief(&h, "Fix the parser.").await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.clone().expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    // Aether delivers the note, but its reply is lost; then the item is amended.
    h.backend.lose_next_message_reply();
    handle(&h, &created(&lead, &worker, 32)).await;
    amend(&h, &item, "Also keep the old flag.").await;
    for _ in 0..2 {
        h.dispatch().await;
    }
    let [note] = notes_to(&h, &worker)
        .try_into()
        .expect("one note, never two");
    assert!(note.contains(&format!("{BRIEF_BEGIN}\n{}\n", item.brief)));
    assert!(!note.contains("old flag"), "the note as first sent");
    let key = format!("child-brief:{}:{worker}", stage.id);
    let calls: Vec<String> = h.backend.message_calls();
    assert_eq!(
        calls,
        vec![key.clone(), key],
        "the retry under the first key"
    );
    assert!(notes_to(&h, &lead).is_empty(), "no refusal to warn of");
    assert!(stage_warnings(&h, &item).await.is_empty());
}

#[tokio::test]
async fn two_attempts_racing_an_amendment_send_one_note() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = item_with_brief(&h, "Fix the parser.").await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    // The event's attempt is held in flight while the item is amended and a
    // dispatch pass makes its own attempt.
    let gate = h.backend.hold_next_message(&worker);
    let (ctx, event) = (h.ctx.clone(), created(&lead, &worker, 33));
    let first = tokio::spawn(async move { pump::handle_fleet_event(&ctx, &event).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while h.backend.messages_held() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first attempt is in flight");
    amend(&h, &item, "Also keep the old flag.").await;
    h.dispatch().await;
    gate.add_permits(1);
    first.await.expect("joined").expect("handled");
    let [note] = notes_to(&h, &worker).try_into().expect("one note");
    assert!(note.contains(&format!("{BRIEF_BEGIN}\n{}\n", item.brief)));
    assert!(!note.contains("old flag"), "the first attempt's note");
}

#[tokio::test]
async fn a_note_an_earlier_build_sent_is_not_sent_again() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = item_with_brief(&h, "Fix the parser.").await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.clone().expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    // An earlier build sent the note under its key; its reply was lost.
    let note = child_brief_note(item.id.as_str(), &item.brief, None, "");
    let legacy = format!("child-brief:{}:{worker}", stage.id);
    h.backend
        .send_note(&worker, &note, &legacy)
        .await
        .expect("sent");
    handle(&h, &created(&lead, &worker, 34)).await;
    assert_eq!(notes_to(&h, &worker), vec![note], "taken for the first");
    assert!(notes_to(&h, &lead).is_empty(), "no refusal to warn of");
}

#[tokio::test]
async fn a_pending_child_is_briefed_only_once_admitted() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = h.enqueue("pending before admission").await;
    h.dispatch().await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let run = h.run(&item.id).await.id;
    let delegate = || h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let (refused, unchecked, unproven) = (delegate(), delegate(), delegate());
    hold_children(
        &aether,
        Held::from([
            held(&refused, "worker"),
            held(&unchecked, "worker"),
            held(&unproven, "worker"),
        ]),
    );
    // Rows an earlier build queued before the policy's check, which for one
    // child refused it and for another had not ended; the third's adoption
    // was interrupted before its unchecked mark, so it only looks checked.
    let pending = |child: &AetherAgentId| format!("child_brief_pending/{run}/{lead}/{child}");
    {
        let mut store = h.ctx.store.lock().await;
        for (key, value) in [
            (pending(&refused), "1".to_owned()),
            (pending(&unchecked), "1".to_owned()),
            (pending(&unproven), "1".to_owned()),
            (format!("link_child_{unproven}"), json!(item.id).to_string()),
            (format!("link_cancelled_{refused}"), "1".to_owned()),
            (
                format!("link_child_{unchecked}"),
                json!(item.id).to_string(),
            ),
            (format!("link_unchecked_{unchecked}"), "1".to_owned()),
        ] {
            store.kv_set(&key, &value).unwrap();
        }
    }
    h.dispatch().await;
    assert!(notes_to(&h, &refused).is_empty(), "refused: sent nothing");
    assert!(notes_to(&h, &unchecked).is_empty(), "not admitted yet");
    assert_eq!(h.kv(&pending(&refused)).await, None, "dropped");
    assert!(h.kv(&pending(&unchecked)).await.is_some(), "kept");
    assert!(
        notes_to(&h, &unproven).is_empty(),
        "no proof it was admitted"
    );
    assert_eq!(h.kv(&pending(&unproven)).await, None, "dropped, shown");
    let [shown] = stage_warnings(&h, &item).await.try_into().expect("shown");
    assert!(shown.contains(unproven.as_str()), "{shown}");
    // Its replayed event checks it, admits it and briefs it.
    handle(&h, &created(&lead, &unchecked, 35)).await;
    let [note] = notes_to(&h, &unchecked).try_into().expect("briefed");
    assert!(note.contains(&format!("{BRIEF_BEGIN}\n{}\n", item.brief)));
    assert_eq!(h.kv(&pending(&unchecked)).await, None, "settled");
}

#[tokio::test]
async fn a_warning_the_lead_never_answers_is_still_shown_by_get_stage() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = h.enqueue("unanswered warning").await;
    h.dispatch().await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let live = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    h.backend.keep_live(&live);
    hold_children(&aether, Held::from([held(&live, "worker")]));
    let refusal = || ArchonError::Invalid("aether: payload refused".into());
    h.backend.fail_next_message(refusal());
    h.backend
        .fail_next_message(ArchonError::Protocol("aether: connection reset".into()));
    handle(&h, &created(&lead, &live, 37)).await;
    assert!(
        notes_to(&h, &lead).is_empty(),
        "the warning went unanswered"
    );
    let [shown] = stage_warnings(&h, &item).await.try_into().expect("shown");
    assert!(shown.contains("payload refused"), "{shown}");
    // The next pass delivers the owed warning before it retries the child.
    h.dispatch().await;
    let [warning] = notes_to(&h, &lead).try_into().expect("warned once");
    assert_eq!(stage_warnings(&h, &item).await, vec![warning]);
    assert_eq!(notes_to(&h, &live).len(), 1, "the retried child briefed");
}

/// Rewrite every note frozen for `item`'s run as the plain text an earlier
/// build froze, without the request it was composed from.
pub(super) async fn freeze_as_plain(h: &Harness, item: &QueueItem) {
    let prefix = format!("child_brief/{}/note/", h.run(&item.id).await.id);
    let mut store = h.ctx.store.lock().await;
    let frozen = store.kv_prefix(&prefix).unwrap();
    assert!(!frozen.is_empty(), "a note was frozen");
    for (key, raw) in frozen.into_iter().filter(|(_, raw)| raw.starts_with('{')) {
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        store.kv_set(&key, json["note"].as_str().unwrap()).unwrap();
    }
}

#[tokio::test]
async fn a_plain_frozen_note_is_sent_only_while_its_request_file_is_there() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let brief = long_brief();
    let item = item_with_brief(&h, &brief).await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let workspace = h.run(&item.id).await.workspace;
    let (kept, stale) = (
        h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker"),
        h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker"),
    );
    hold_children(
        &aether,
        Held::from([held(&kept, "worker"), held(&stale, "worker")]),
    );
    h.backend.fail_messages_to(&kept, 1);
    h.backend.fail_messages_to(&stale, 1);
    handle(&h, &created(&lead, &kept, 39)).await;
    handle(&h, &created(&lead, &stale, 40)).await;
    freeze_as_plain(&h, &item).await;
    let path = request_file(&workspace, &item, &brief);
    std::fs::remove_file(&path).expect("the file the frozen notes name");
    // Unamended, the item's request is the one the file held: written again.
    h.dispatch().await;
    let [note] = notes_to(&h, &kept)
        .try_into()
        .expect("kept is sent its note");
    assert!(note.ends_with(&format!("read it whole in {}\n", path.display())));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), brief);
    assert_eq!(notes_to(&h, &stale).len(), 1, "stale was sent with kept");
    let late = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&late, "worker")]));
    h.backend.fail_messages_to(&late, 1);
    handle(&h, &created(&lead, &late, 41)).await;
    freeze_as_plain(&h, &item).await;
    // The file gone once the request is amended: nothing can write it again.
    std::fs::remove_file(&path).expect("written again for late's note");
    amend(&h, &item, "Also keep the old flag.").await;
    let error = failing_pass(&h).await;
    assert!(
        error.to_string().contains("does not hold its request"),
        "{error}"
    );
    assert!(
        notes_to(&h, &late).is_empty(),
        "never pointed at a missing file"
    );
    let shown = stage_warnings(&h, &item).await;
    assert!(
        shown.iter().any(|w| w.contains(&format!("child {late}"))),
        "{shown:?}"
    );
}

#[tokio::test]
async fn a_retry_of_a_frozen_note_writes_its_request_file_again() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let brief = long_brief();
    let item = item_with_brief(&h, &brief).await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let workspace = h.run(&item.id).await.workspace;
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    // The first try freezes its note and fails before Aether takes it.
    h.backend.fail_messages_to(&worker, 1);
    handle(&h, &created(&lead, &worker, 38)).await;
    assert!(notes_to(&h, &worker).is_empty(), "its try failed");
    let path = request_file(&workspace, &item, &brief);
    std::fs::remove_file(&path).expect("the file the frozen note names");
    amend(&h, &item, "Also keep the old flag.").await;
    h.dispatch().await;
    let [note] = notes_to(&h, &worker).try_into().expect("sent at last");
    assert!(note.ends_with(&format!("read it whole in {}\n", path.display())));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        brief,
        "written again"
    );
}

#[tokio::test]
async fn a_warning_owed_when_archond_stopped_reaches_the_lead_or_else_the_operator() {
    let h = Harness::new().await;
    let item = h.enqueue("owed warning").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.clone().expect("a lead");
    // An earlier archond recorded each warning, owed, then stopped before
    // its lead answered; the children they were about ended meanwhile.
    let key = |kind: &str, purpose: &str| format!("stage_warning{kind}/{}/{purpose}", stage.id);
    let texts = [
        ("refused:a", "Child a refused its request."),
        ("refused:b", "Child b refused its request."),
    ];
    {
        let mut store = h.ctx.store.lock().await;
        for (purpose, text) in texts {
            store.kv_set(&key("", purpose), text).unwrap();
            let due = key("_due", &format!("{purpose}#{}", sha16(text)));
            store.kv_set(&due, text).unwrap();
        }
    }
    // The lead refuses the first, as one ended would, and takes the second.
    h.backend
        .fail_next_message(ArchonError::Invalid("aether: payload refused".into()));
    for _ in 0..2 {
        h.dispatch().await;
    }
    let store = h.ctx.store.lock().await;
    let posted: Vec<String> = (store.feed_after(0, 10_000).unwrap().into_iter())
        .filter_map(|entry| match entry.entry {
            FeedEntry::Notification(n) if n.kind == NotificationKind::Decision => Some(n.text),
            _ => None,
        })
        .filter(|text| text.contains("refused this warning"))
        .collect();
    let [notice] = posted.try_into().expect("the operator told once");
    assert!(notice.starts_with(texts[0].1), "{notice}");
    assert!(notice.contains(&format!("lead {lead} refused")), "{notice}");
    assert_eq!(
        notes_to(&h, &lead),
        vec![texts[1].1.to_owned()],
        "the lead took b"
    );
    assert!(
        store.kv_prefix(&key("_due", "")).unwrap().is_empty(),
        "settled"
    );
    let receipts = store.kv_prefix(&key("_told", "")).unwrap();
    let [(receipt, told)] = receipts.try_into().expect("a told alone");
    assert!(
        receipt.starts_with(&key("_told", "refused:a#")),
        "{receipt}"
    );
    assert_eq!(told, texts[0].1);
    assert_eq!(item.id, store.run(&stage.run).unwrap().item);
}

#[tokio::test]
async fn warnings_an_earlier_build_left_reach_whom_it_owed_them() {
    let h = Harness::new().await;
    h.enqueue("legacy warnings").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.clone().expect("a lead");
    let key = |kind: &str, purpose: &str| format!("stage_warning{kind}/{}/{purpose}", stage.id);
    let notice = format!("Child d refused. The stage's lead {lead} refused this warning (gone).");
    {
        // As an earlier build left them, before this one ever ran.
        let mut store = h.ctx.store.lock().await;
        store.kv_delete("stage_warning_legacy_replayed").unwrap();
        store
            .kv_set(&key("", "refused:c"), "Child c refused.")
            .unwrap();
        store
            .kv_set(&key("", "refused:d"), "Child d refused.")
            .unwrap();
        store.kv_set(&key("_owed", "refused:d"), &notice).unwrap();
        store
            .kv_set(&key("", "refused:f"), "Child f refused.")
            .unwrap();
        store.kv_set(&key("_told", "refused:f"), "then").unwrap();
        store
            .kv_set(&key("", "unproven:e"), "Child e unproven.")
            .unwrap();
    }
    for _ in 0..2 {
        h.dispatch().await;
    }
    // c stopped before its lead answered; d's notice was owed the operator.
    assert_eq!(notes_to(&h, &lead), vec!["Child c refused.".to_owned()]);
    let store = h.ctx.store.lock().await;
    let posted: Vec<String> = (store.feed_after(0, 10_000).unwrap().into_iter())
        .filter_map(|entry| match entry.entry {
            FeedEntry::Notification(n) if n.kind == NotificationKind::Decision => Some(n.text),
            _ => None,
        })
        .filter(|text| text.contains("refused this warning"))
        .collect();
    assert_eq!(posted, vec![notice], "the operator told once, as owed");
    for purpose in ["refused:c", "refused:d"] {
        assert_eq!(store.kv_get(&key("_owed", purpose)).unwrap(), None);
    }
    assert!(
        store.kv_prefix(&key("_due", "")).unwrap().is_empty(),
        "settled"
    );
    let d_told = store.kv_prefix(&key("_told", "refused:d#")).unwrap();
    assert_eq!(d_told.len(), 1, "the notice receipted: {d_told:?}");
}

#[tokio::test]
async fn a_changed_warning_reaches_the_operator_though_an_older_text_was_told() {
    let h = Harness::new().await;
    h.enqueue("changed warning").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let key = |kind: &str| format!("stage_warning{kind}/{}/request-file:x", stage.id);
    let due = |text: &str| format!("{}#{}", key("_due"), sha16(text));
    let texts = [
        "Could not write it (disk full).",
        "Could not write it (read-only).",
    ];
    for text in texts {
        // Owed, as a failed request-file write leaves it; the lead refuses it.
        {
            let mut store = h.ctx.store.lock().await;
            store.kv_set(&key(""), text).unwrap();
            store.kv_set(&due(text), text).unwrap();
        }
        h.backend
            .fail_next_message(ArchonError::Invalid("aether: payload refused".into()));
        h.dispatch().await;
        assert_eq!(h.kv(&due(text)).await, None, "settled");
    }
    let store = h.ctx.store.lock().await;
    let posted: Vec<String> = (store.feed_after(0, 10_000).unwrap().into_iter())
        .filter_map(|entry| match entry.entry {
            FeedEntry::Notification(n) if n.kind == NotificationKind::Decision => Some(n.text),
            _ => None,
        })
        .filter(|text| text.contains("refused this warning"))
        .collect();
    let [first, second] = posted.try_into().expect("each text told");
    assert!(first.starts_with(texts[0]), "{first}");
    assert!(second.starts_with(texts[1]), "{second}");
}

/// A model `[models] deny` refuses.
const DENIED: &str = "claude-code/claude-haiku-4-5";

/// `parent` created `child` on `model`, as Aether reports it.
fn created_on(parent: &AetherAgentId, child: &AetherAgentId, model: &str, seq: u64) -> AetherEvent {
    let mut event = created(parent, child, seq);
    event.kind = EventKind::AgentCreated {
        model: model.parse().expect("model"),
        name: "child".into(),
    };
    event
}

#[tokio::test]
async fn a_child_the_policy_refuses_is_cancelled_without_the_request() {
    let mut config = archon_core::config::Config::default();
    config.review.auto_repair = false;
    config.learning.explore_rate = 0.0;
    config.models.deny = vec![DENIED.parse().expect("model")];
    let h = Harness::with_config(config).await;
    let aether = common::connect_aether_for_delegations(&h).await;
    aether.set_default("cancel", Scripted::ok());
    let item = h.enqueue("an off-policy child").await;
    h.dispatch().await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let denied = h.backend.delegate_as(&lead, DENIED, "worker");
    let children = [held(&worker, "worker"), held(&denied, "worker")];
    hold_children(&aether, Held::from(children));
    handle(&h, &created(&lead, &worker, 33)).await;
    let event = created_on(&lead, &denied, DENIED, 34);
    handle(&h, &event).await;
    handle(&h, &event).await;
    let cancels = aether.received_named("cancel");
    let [cancel] = cancels.try_into().expect("cancelled once");
    assert_eq!(cancel["agent"], json!(denied.as_str()));
    assert!(notes_to(&h, &denied).is_empty(), "refused before any note");
    assert_eq!(
        notes_to(&h, &worker).len(),
        1,
        "an admitted child is briefed"
    );

    let query = StageQuery {
        item: item.id,
        run: None,
        stage: None,
        attempt: None,
        slot: None,
        offset: 0,
        limit: None,
    };
    let Reply::StageDetail(detail) = h.cli(Request::GetStage(query)).await.expect("get_stage")
    else {
        panic!("get_stage replies with the stage detail");
    };
    let [stage] = detail.stages.as_slice() else {
        panic!("one running stage");
    };
    assert!(matches!(stage.state, archon_core::run::StageState::Running));
    let delegation = stage.delegation.as_ref().expect("recorded delegates");
    let refused = delegation.agents.iter().find(|agent| agent.agent == denied);
    assert_eq!(
        refused.expect("refused child is listed").effort,
        Some(Effort::Medium)
    );
}

#[tokio::test]
async fn an_admitted_child_whose_note_keeps_failing_is_briefed_by_a_later_pass() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = h.enqueue("unanswered notes").await;
    h.dispatch().await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    h.backend.fail_messages_to(&worker, 10);
    // The event is handled, and its cursor may move on: the brief is kept.
    let event = created(&lead, &worker, 36);
    handle(&h, &event).await;
    handle(&h, &event).await;
    assert!(notes_to(&h, &worker).is_empty(), "every try failed");
    assert!(aether.received_named("cancel").is_empty(), "admitted");
    h.backend.fail_messages_to(&worker, 0);
    h.dispatch().await;
    let [note] = notes_to(&h, &worker).try_into().expect("sent by the pass");
    assert!(note.contains(&format!("{BRIEF_BEGIN}\n{}\n", item.brief)));
}

#[tokio::test]
async fn an_early_child_that_keeps_failing_never_holds_back_its_sibling() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    h.backend.lose_next_reply();
    h.enqueue("early children").await;
    h.dispatch().await;
    assert!(h.running().await.is_empty(), "the stage is not bound yet");
    let lead = AetherAgentId::parse(&format!("agt_{:04}", 1)).expect("agent id");
    let node = h.backend.requests()[0].parent.clone().expect("a run node");
    handle(&h, &created(&node, &lead, 60)).await;
    // Briefed in the order they were created: the failing one first.
    let failing = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let healthy = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let children = [held(&failing, "worker"), held(&healthy, "worker")];
    hold_children(&aether, Held::from(children));
    handle(&h, &created(&lead, &failing, 61)).await;
    handle(&h, &created(&lead, &healthy, 62)).await;
    h.backend.fail_messages_to(&failing, 10);
    let error = failing_pass(&h).await;
    assert!(matches!(error, ArchonError::Protocol(_)), "{error:?}");
    assert_eq!(h.running().await.len(), 1, "the stage runs");
    assert!(notes_to(&h, &failing).is_empty(), "every try failed");
    assert_eq!(notes_to(&h, &healthy).len(), 1, "briefed in that pass");
    h.backend.fail_messages_to(&failing, 0);
    h.dispatch().await;
    for child in [&failing, &healthy] {
        assert_eq!(notes_to(&h, child).len(), 1, "{child}: once each");
    }
}

/// A child a note reached, as an earlier build delivered it, whose record of
/// admission and frozen note are gone: its replayed event finds its receipt
/// and settles it unsent, with nothing for the operator to redo.
#[tokio::test]
async fn a_delivered_child_without_its_admission_record_is_settled_silently() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = h.enqueue("delivered before admission records").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.clone().expect("a lead");
    let run = stage.run.clone();
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(&aether, Held::from([held(&worker, "worker")]));
    handle(&h, &created(&lead, &worker, 37)).await;
    let [note] = notes_to(&h, &worker).try_into().expect("delivered");
    let receipt = format!("child_brief/{run}/{}/{worker}", stage.id);
    assert!(h.kv(&receipt).await.is_some(), "its delivery is recorded");
    {
        let mut store = h.ctx.store.lock().await;
        store.kv_delete(&format!("link_admitted_{worker}")).unwrap();
        store
            .kv_delete(&format!("child_brief/{run}/note/{}/{worker}", stage.id))
            .unwrap();
    }
    handle(&h, &created(&lead, &worker, 38)).await;
    h.dispatch().await;
    assert_eq!(notes_to(&h, &worker), vec![note], "still exactly one note");
    let pending = format!("child_brief_pending/{run}/{lead}/{worker}");
    assert_eq!(h.kv(&pending).await, None, "settled");
    assert!(
        stage_warnings(&h, &item).await.is_empty(),
        "nothing to redo"
    );
}
