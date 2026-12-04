//! A child delegated beneath a running stage's lead is sent its item's request
//! verbatim the moment Archon sees it created, once per child and stage run.

mod create;
mod delivery;
mod plain;
mod resume;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::common;

use archon_aether::AetherEvent;
use archon_aether::events::EventKind;
use archon_aether::fake::{self, FakeAether, Scripted};
use archon_aether::wire::CHILD_PREAMBLE_FEATURE;
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::notify::{FeedEntry, NotificationKind};
use archon_core::protocol::{Reply, Request, StageQuery};
use archon_core::queue::QueueItem;
use archon_daemon::{dispatcher, executor, pump};
use archon_pipeline::child_brief::{
    BRIEF_BEGIN, BRIEF_END, CHILD_BRIEF_LIMIT, CHILD_PREAMBLE_LIMIT, FIX_REVIEW_ORDER,
    FIX_REVIEW_SCOPE, INSPECTION_RULE, REVIEW_PRINCIPLES, REVIEWER_ORDER_BEFORE_PROBES,
    ReviewerOrder, child_preamble, reviewer_order_note,
};
use archon_pipeline::contract::PROBE_RULE;
use common::Harness;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// What the fake Aether holds of each child: its role and its instructions.
type Held = HashMap<String, (&'static str, String)>;

/// Answer `get_agent` for the children in `held`, and not_found for others.
fn hold_children(aether: &FakeAether, held: Held) {
    aether.set_responder(
        "get_agent",
        Arc::new(move |frame: &Value| {
            let id = frame["id"].as_str().expect("agent id");
            let Some((role, instructions)) = held.get(id) else {
                return Scripted::refuse("not_found", "no such agent");
            };
            let mut agent = fake::agent(id, None);
            agent["role"] = json!(role);
            agent["config"] = json!({"instructions": instructions, "effort": "medium"});
            Scripted::reply("agent", agent)
        }),
    );
}

fn created(parent: &AetherAgentId, child: &AetherAgentId, seq: u64) -> AetherEvent {
    created_on(common::REVIEW_MODEL, parent, child, seq)
}

/// [`created`] for a child running on `model`.
fn created_on(model: &str, parent: &AetherAgentId, child: &AetherAgentId, seq: u64) -> AetherEvent {
    AetherEvent {
        seq,
        at: archon_core::now(),
        agent: Some(child.clone()),
        task: None,
        parent: Some(parent.clone()),
        run: None,
        kind: EventKind::AgentCreated {
            model: model.parse().expect("model"),
            name: "child".into(),
        },
    }
}

fn notes_to(h: &Harness, agent: &AetherAgentId) -> Vec<String> {
    let notes = h.backend.notes().into_iter();
    notes
        .filter(|(to, _)| to == agent)
        .map(|(_, note)| note)
        .collect()
}

fn held(child: &AetherAgentId, role: &'static str) -> (String, (&'static str, String)) {
    (child.to_string(), (role, String::new()))
}

/// Where item `item`'s whole request `brief` is written in `workspace`: a file
/// named by its content, so no amendment rewrites what a child was pointed at.
fn request_file(workspace: &Path, item: &QueueItem, brief: &str) -> PathBuf {
    let name = format!("request-{}-{}.txt", item.id, sha16(brief));
    workspace.join(".archon/reports").join(name)
}

/// The first 16 hex digits of `text`'s SHA-256, as Archon names it by.
fn sha16(text: &str) -> String {
    let hex: String = (Sha256::digest(text.as_bytes()).iter().take(8))
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(hex.len(), 16, "eight bytes, two digits each");
    hex
}

/// Every warning `get_stage` shows on the stage runs of item `item`'s run.
async fn stage_warnings(h: &Harness, item: &QueueItem) -> Vec<String> {
    let query = StageQuery {
        item: item.id.clone(),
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
    (detail.stages.into_iter())
        .flat_map(|stage| stage.warnings)
        .collect()
}

/// A pipeline whose first stage's lead may delegate, so it gets a preamble.
const DELEGATING: &str = "brief-delegating";
const DELEGATING_TOML: &str = r#"[pipeline]
name = "brief-delegating"
description = "an implementer with helpers"
version = 1
workspace = "worktree"
requires_repo = true

[[stage]]
id = "implement"
kind = "work"
prompt = "implement.md"
allow_delegation = true
timeout_minutes = 30

[[stage]]
id = "review"
kind = "review"
prompt = "review.md"
fan_out = 2
gate = "all_pass"
timeout_minutes = 30

[[stage]]
id = "ship"
kind = "ship"
prompt = "ship.md"
timeout_minutes = 90
"#;

/// An item whose brief is exactly `brief`, dispatched to its first stage.
async fn item_with_brief(h: &Harness, brief: &str) -> QueueItem {
    item_in(h, common::PIPELINE, brief).await
}

/// [`item_with_brief`] in pipeline `pipeline`.
async fn item_in(h: &Harness, pipeline: &str, brief: &str) -> QueueItem {
    let mut request =
        common::enqueue_request(common::REPO_NAME, pipeline, "a change", common::plan());
    request.brief = brief.to_owned();
    let Reply::Item(item) = h.cli(Request::Enqueue(request)).await.expect("enqueued") else {
        panic!("enqueue replies with the item");
    };
    assert_eq!(item.brief, brief, "the brief is stored as given");
    h.dispatch().await;
    item
}

async fn handle(h: &Harness, event: &AetherEvent) {
    pump::handle_fleet_event(&h.ctx, event)
        .await
        .expect("handled");
}

#[tokio::test]
async fn every_new_child_gets_the_verbatim_request_once_and_a_reviewer_its_order() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let brief = "\n  Fix the parser.\nDo not use sub-agents.  \n\n";
    let item = item_with_brief(&h, brief).await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let delegate = |role| h.backend.delegate_as(&lead, common::REVIEW_MODEL, role);
    let (worker, reviewer) = (delegate("worker"), delegate("Reviewer"));
    let (holding_reviewer, mismatched, incomplete) =
        (delegate("reviewer"), delegate("worker"), delegate("worker"));
    let block = format!("{BRIEF_BEGIN}\n{brief}\n{BRIEF_END}\n");
    hold_children(
        &aether,
        Held::from([
            (worker.to_string(), ("worker", String::new())),
            (reviewer.to_string(), ("Reviewer", "read only".into())),
            // Text in a child's instructions never counts as delivery.
            (holding_reviewer.to_string(), ("reviewer", block.clone())),
            (
                mismatched.to_string(),
                (
                    "worker",
                    format!("{BRIEF_BEGIN}\nanother request\n{BRIEF_END}"),
                ),
            ),
            (
                incomplete.to_string(),
                ("worker", format!("{BRIEF_BEGIN}\n{brief}")),
            ),
        ]),
    );
    let children = [
        &worker,
        &reviewer,
        &holding_reviewer,
        &mismatched,
        &incomplete,
    ];
    for (seq, child) in children.into_iter().enumerate() {
        let event = created(&lead, child, 10 + seq as u64);
        handle(&h, &event).await;
        // A replayed event sends nothing new.
        handle(&h, &event).await;
    }
    for child in children {
        let [note] = notes_to(&h, child).try_into().expect("one note per child");
        assert!(note.contains(&block), "{note}");
        assert!(note.contains(item.id.as_str()), "{note}");
        let reviews = [&reviewer, &holding_reviewer].contains(&child);
        assert_eq!(note.contains(REVIEW_PRINCIPLES), reviews, "{child}: {note}");
    }
    assert!(
        notes_to(&h, &lead).is_empty(),
        "nothing went wrong to warn of"
    );
    let [request] = h.backend.requests().try_into().expect("one lead");
    assert_eq!(
        request.child_preamble, None,
        "an older Aether gets notes only"
    );
}

#[tokio::test]
async fn with_child_preamble_the_lead_carries_the_request_and_only_a_reviewer_gets_a_note() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    let brief = "\n  Fix the parser.\nDo not use sub-agents.  \n\n";
    let item = item_in(&h, DELEGATING, brief).await;
    let [request] = h.backend.requests().try_into().expect("one lead");
    let preamble = child_preamble(item.id.as_str(), brief, "");
    assert_eq!(request.child_preamble.as_deref(), Some(preamble.as_str()));
    assert!(preamble.contains(&format!("{BRIEF_BEGIN}\n{brief}\n{BRIEF_END}\n")));
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let reviewer = h
        .backend
        .delegate_as(&lead, common::REVIEW_MODEL, "Reviewer");
    // The worker's own child inherits the preamble too.
    let grandchild = h
        .backend
        .delegate_as(&worker, common::REVIEW_MODEL, "worker");
    let held = |child: &AetherAgentId, role| (child.to_string(), (role, String::new()));
    hold_children(
        &aether,
        Held::from([
            held(&worker, "worker"),
            held(&reviewer, "Reviewer"),
            held(&grandchild, "worker"),
        ]),
    );
    let events = [
        created(&lead, &worker, 70),
        created(&lead, &reviewer, 71),
        created(&worker, &grandchild, 72),
    ];
    for event in &events {
        handle(&h, event).await;
        handle(&h, event).await;
    }
    assert!(notes_to(&h, &worker).is_empty(), "no duplicate request");
    assert!(notes_to(&h, &grandchild).is_empty(), "no duplicate request");
    let [note] = notes_to(&h, &reviewer).try_into().expect("one order");
    let order = reviewer_order_note(item.id.as_str(), ReviewerOrder::Probes);
    assert_eq!(
        note, order,
        "a lead that holds no review has today's order sent"
    );
    assert!(!note.contains(&format!("{BRIEF_BEGIN}\n")), "{note}");
    assert!(notes_to(&h, &lead).is_empty(), "nothing to warn of");
}

/// A lead issued its contract before blockers needed a probe has its review read by the
/// rule of then, so its reviewer is told that order, with a preamble or without.
#[tokio::test]
async fn a_reviewer_of_a_lead_issued_before_probes_is_told_the_order_of_then() {
    for features in [&[CHILD_PREAMBLE_FEATURE][..], &[]] {
        let h = Harness::new().await;
        let aether = common::connect_aether_featuring(&h, features).await;
        crate::executor::adaptive_item(&h).await;
        let stage = h.running().await.remove(0);
        let lead = stage.aether_agent.clone().expect("a lead");
        let spawn = h.kv(&format!("spawn_request:{}", stage.id)).await;
        let spawn: Value = serde_json::from_str(&spawn.expect("a stored spawn")).unwrap();
        let issued = spawn["request"]["instructions"].as_str().unwrap();
        assert!(issued.contains(PROBE_RULE), "today's contract states it");
        let before = issued.replace(PROBE_RULE, "Archon refuses a blocker with neither.");
        let amended = json!(before);
        crate::link_common::amend_spawn_request(&h.ctx, &stage, "instructions", amended).await;

        // The watchdog cancels a reviewer on any model but the one the lead's contract names.
        let policy = h.backend.requests()[0].delegation_policy.clone();
        let named = policy.expect("a lead is bounded").exempt_models;
        let named = named.first().expect("a named reviewer model").to_string();
        let reviewer = h.backend.delegate_as(&lead, &named, "reviewer");
        let held = Held::from([(reviewer.to_string(), ("reviewer", String::new()))]);
        hold_children(&aether, held);
        handle(&h, &created_on(&named, &lead, &reviewer, 71)).await;
        let [note] = notes_to(&h, &reviewer).try_into().expect("one note");
        let order = format!("\n{REVIEWER_ORDER_BEFORE_PROBES}\n");
        assert!(note.ends_with(&order), "{note}");
        assert!(!note.contains(INSPECTION_RULE), "{note}");
        let whole = note.contains(&format!("{BRIEF_BEGIN}\n"));
        assert_eq!(whole, features.is_empty(), "the request once: {note}");
    }
}

#[tokio::test]
async fn the_child_receives_only_the_order_for_its_review_scope() {
    for features in [&[CHILD_PREAMBLE_FEATURE][..], &[]] {
        let h = Harness::new().await;
        let aether = common::connect_aether_featuring(&h, features).await;
        crate::capped_retry::strict_item(&h).await;
        let lead = h.running().await.remove(0).aether_agent.expect("a lead");
        let policy = h.backend.requests()[0].delegation_policy.clone().unwrap();
        let model = policy.exempt_models.first().unwrap().to_string();
        let first = h.backend.delegate_as(&lead, &model, "reviewer");
        let fix = h.backend.delegate_as(&lead, &model, "reviewer");
        hold_children(
            &aether,
            Held::from([
                (
                    first.to_string(),
                    ("reviewer", "Read the whole change".to_owned()),
                ),
                (
                    fix.to_string(),
                    (
                        "reviewer",
                        format!("{FIX_REVIEW_SCOPE}\nVerify agt_first:1"),
                    ),
                ),
            ]),
        );
        let initial = ReviewerOrder::Initial { inspection: true }.text();
        assert!(initial.contains(INSPECTION_RULE));
        for (seq, child, expected, other) in [
            (71, &first, initial.as_str(), FIX_REVIEW_ORDER),
            (72, &fix, FIX_REVIEW_ORDER, initial.as_str()),
        ] {
            handle(&h, &created_on(&model, &lead, child, seq)).await;
            let [note] = notes_to(&h, child).try_into().expect("one note");
            assert!(note.contains(expected), "{note}");
            assert!(!note.contains(other), "{note}");
            assert_eq!(
                note.contains(&format!("{BRIEF_BEGIN}\n")),
                features.is_empty()
            );
        }
    }
}

#[tokio::test]
async fn without_child_preamble_a_delegating_lead_gets_none_and_children_their_note() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_for_delegations(&h).await;
    let brief = "Fix the parser.";
    let item = item_in(&h, DELEGATING, brief).await;
    let [request] = h.backend.requests().try_into().expect("one lead");
    assert!(!request.leaf, "the lead may delegate");
    assert_eq!(request.child_preamble, None, "the Aether lacks the feature");
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let held = Held::from([(worker.to_string(), ("worker", String::new()))]);
    hold_children(&aether, held);
    handle(&h, &created(&lead, &worker, 80)).await;
    let [note] = notes_to(&h, &worker).try_into().expect("one note");
    let expected =
        archon_pipeline::child_brief::child_brief_note(item.id.as_str(), brief, None, "");
    assert_eq!(note, expected, "#549's note, unchanged");
}

#[tokio::test]
async fn with_child_preamble_a_long_request_is_cut_within_aethers_limit() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    // Short enough for a note, too long for a framed preamble.
    let brief = format!("{}é", "a".repeat(CHILD_BRIEF_LIMIT - 2));
    let item = item_in(&h, DELEGATING, &brief).await;
    let [request] = h.backend.requests().try_into().expect("one lead");
    let preamble = request.child_preamble.expect("a preamble");
    assert!(preamble.len() <= CHILD_PREAMBLE_LIMIT, "{}", preamble.len());
    let workspace = h.run(&item.id).await.workspace;
    let stage = h.running().await.remove(0);
    let path = request_file(&workspace, &item, &brief);
    let start = preamble.find(BRIEF_BEGIN).expect("delimited") + BRIEF_BEGIN.len() + 1;
    let end = preamble.rfind(BRIEF_END).expect("delimited") - 1;
    let shown = &preamble[start..end];
    assert!(brief.starts_with(shown), "the part sent is verbatim");
    let line = format!(
        "Archon: {} bytes of the request are omitted here; read it whole in {}\n",
        brief.len() - shown.len(),
        path.display()
    );
    assert!(
        preamble.ends_with(&line),
        "{}",
        &preamble[preamble.len() - 300..]
    );
    let whole = std::fs::read_to_string(&path).expect("the whole request is written");
    assert_eq!(whole, brief, "byte for byte");
    // An amendment's note writes its own file; the preamble's stays.
    let amended = amend(&h, &item, "Also keep the old flag.").await;
    let lead = stage.aether_agent.expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(
        &aether,
        Held::from([(worker.to_string(), ("worker", String::new()))]),
    );
    handle(&h, &created(&lead, &worker, 90)).await;
    let [note] = notes_to(&h, &worker)
        .try_into()
        .expect("the amended request");
    let noted = request_file(&workspace, &item, &amended.brief);
    assert_ne!(noted, path, "each request has a file of its own");
    assert!(
        note.contains(&noted.display().to_string()),
        "{}",
        &note[note.len() - 300..]
    );
    assert_eq!(std::fs::read_to_string(&noted).unwrap(), amended.brief);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), brief, "unchanged");
}

/// Amend running item `item`'s brief with `text`, as a live steer does.
async fn amend(h: &Harness, item: &QueueItem, text: &str) -> QueueItem {
    let mut store = h.ctx.store.lock().await;
    let mut item = store.item(&item.id).expect("the item");
    let before = item.brief.clone();
    item.amend_brief(text, archon_core::now()).expect("amended");
    assert_ne!(item.brief, before, "the brief changed");
    store.update_item(&item).expect("stored");
    item
}

#[tokio::test]
async fn with_child_preamble_a_child_after_an_amendment_gets_the_current_request() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    let item = item_in(&h, DELEGATING, "Fix the parser.").await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let amended = amend(&h, &item, "Also keep the old flag.").await;
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let reviewer = h
        .backend
        .delegate_as(&lead, common::REVIEW_MODEL, "reviewer");
    let held = |child: &AetherAgentId, role| (child.to_string(), (role, String::new()));
    hold_children(
        &aether,
        Held::from([held(&worker, "worker"), held(&reviewer, "reviewer")]),
    );
    handle(&h, &created(&lead, &worker, 91)).await;
    handle(&h, &created(&lead, &reviewer, 92)).await;
    let block = format!("{BRIEF_BEGIN}\n{}\n{BRIEF_END}\n", amended.brief);
    for child in [&worker, &reviewer] {
        let [note] = notes_to(&h, child).try_into().expect("the current request");
        assert!(note.contains(&block), "{note}");
        assert_eq!(
            note.contains(REVIEW_PRINCIPLES),
            child == &reviewer,
            "{note}"
        );
    }
}

#[tokio::test]
async fn a_request_past_the_bound_is_cut_with_the_path_of_its_whole_text() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let brief = format!(
        "{}é{}",
        "a".repeat(CHILD_BRIEF_LIMIT - 1),
        "tail ".repeat(1000)
    );
    let item = item_with_brief(&h, &brief).await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    hold_children(
        &aether,
        Held::from([(worker.to_string(), ("worker", String::new()))]),
    );
    handle(&h, &created(&lead, &worker, 30)).await;
    let [note] = notes_to(&h, &worker).try_into().expect("one note");
    let shown = &brief[..CHILD_BRIEF_LIMIT - 1];
    assert!(note.contains(&format!("{BRIEF_BEGIN}\n{shown}\n{BRIEF_END}\n")));
    let omitted = brief.len() - shown.len();
    let workspace = h.run(&item.id).await.workspace;
    let path = request_file(&workspace, &item, &brief);
    let line = format!(
        "Archon: {omitted} bytes of the request are omitted here; read it whole in {}\n",
        path.display()
    );
    assert!(note.contains(&line), "{}", &note[note.len() - 300..]);
    let whole = std::fs::read_to_string(&path).expect("the whole request is written");
    assert_eq!(whole, brief, "byte for byte");
}

#[tokio::test]
async fn a_refusal_is_skipped_only_for_an_ended_child_and_otherwise_warns_the_lead() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = h.enqueue("refused note").await;
    h.dispatch().await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let delegate = || h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let (live, unknown, ended) = (delegate(), delegate(), delegate());
    h.backend.keep_live(&live);
    // Neither live nor stopped: Aether names a state Archon does not know.
    h.backend.report_unknown_state(&unknown);
    let held = |child: &AetherAgentId| (child.to_string(), ("worker", String::new()));
    hold_children(
        &aether,
        Held::from([held(&live), held(&unknown), held(&ended)]),
    );
    for (seq, child) in [&live, &unknown, &ended].into_iter().enumerate() {
        let refusal = ArchonError::Invalid("aether: payload refused".into());
        h.backend.fail_next_message(refusal);
        handle(&h, &created(&lead, child, 20 + seq as u64)).await;
    }
    let warnings = notes_to(&h, &lead);
    assert_eq!(
        warnings.len(),
        2,
        "the live and the unknown child: {warnings:?}"
    );
    for (warning, child) in warnings.iter().zip([&live, &unknown]) {
        assert!(warning.contains(child.as_str()), "{warning}");
        assert!(warning.contains(item.id.as_str()), "{warning}");
        assert!(warning.contains("payload refused"), "{warning}");
        assert!(
            warning.contains("Give it the request verbatim yourself"),
            "{warning}"
        );
    }
    assert!(
        !warnings.iter().any(|w| w.contains(ended.as_str())),
        "ended: skipped"
    );
    // `get_stage` shows each refusal too, beside the stage it hit.
    let shown = stage_warnings(&h, &item).await;
    assert_eq!(shown.len(), 2, "{shown:?}");
    for child in [&live, &unknown] {
        let about = |w: &&String| w.contains(child.as_str()) && w.contains("payload refused");
        assert!(shown.iter().any(|w| about(&w)), "{child}: {shown:?}");
    }
    assert!(
        !shown.iter().any(|w| w.contains(ended.as_str())),
        "{shown:?}"
    );
    // A refused note is not delivery: the next event sends it.
    handle(&h, &created(&lead, &live, 40)).await;
    let [note] = notes_to(&h, &live).try_into().expect("sent on the retry");
    assert!(note.contains(BRIEF_BEGIN), "{note}");
}

#[tokio::test]
async fn a_lead_that_refuses_the_warning_leaves_it_with_the_operator() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = h.enqueue("refused twice").await;
    h.dispatch().await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let live = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    h.backend.keep_live(&live);
    hold_children(
        &aether,
        Held::from([(live.to_string(), ("worker", String::new()))]),
    );
    for _ in 0..2 {
        h.backend
            .fail_next_message(ArchonError::Invalid("aether: payload refused".into()));
    }
    handle(&h, &created(&lead, &live, 50)).await;
    let store = h.ctx.store.lock().await;
    let reported: Vec<String> = (store.feed_after(0, 10_000).unwrap().into_iter())
        .filter_map(|entry| match entry.entry {
            FeedEntry::Notification(n) if n.kind == NotificationKind::Decision => Some(n.text),
            _ => None,
        })
        .filter(|text| text.contains("original request"))
        .collect();
    let [report] = reported.try_into().expect("one report to the operator");
    assert!(
        report.contains(live.as_str()) && report.contains(item.id.as_str()),
        "{report}"
    );
    assert!(report.contains(&format!("lead {lead} refused")), "{report}");
}

#[tokio::test]
async fn a_child_gone_before_it_is_read_is_sent_nothing() {
    let h = Harness::new().await;
    let _aether = common::connect_aether_for_delegations(&h).await;
    h.enqueue("short lived").await;
    h.dispatch().await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let child = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    // The harness's Aether answers `get_agent` with not_found: the child ended.
    handle(&h, &created(&lead, &child, 7)).await;
    assert!(notes_to(&h, &child).is_empty());
    assert!(notes_to(&h, &lead).is_empty(), "a gone child is no warning");
}

/// A reviewer delegated by the lead of an item's first stage before Archon
/// records the lead's spawn reply: the stage is not bound yet.
async fn early_reviewer(h: &Harness, aether: &FakeAether) -> (QueueItem, AetherAgentId) {
    h.backend.lose_next_reply();
    let item = h.enqueue("early child").await;
    h.dispatch().await;
    assert_eq!(h.backend.created(), 1, "the lead exists, its reply lost");
    assert!(h.running().await.is_empty(), "the stage is not bound yet");
    // As Aether names its first agent; its parent is the run's node.
    let lead = AetherAgentId::parse(&format!("agt_{:04}", 1)).expect("agent id");
    let node = h.backend.requests()[0].parent.clone().expect("a run node");
    handle(h, &created(&node, &lead, 60)).await;
    let reviewer = h
        .backend
        .delegate_as(&lead, common::REVIEW_MODEL, "reviewer");
    let held = Held::from([(reviewer.to_string(), ("reviewer", String::new()))]);
    hold_children(aether, held);
    handle(h, &created(&lead, &reviewer, 61)).await;
    assert!(
        notes_to(h, &reviewer).is_empty(),
        "no stage to brief from yet"
    );
    (item, lead)
}

fn assert_briefed_reviewer(h: &Harness, item: &QueueItem, lead: &AetherAgentId) {
    let reviewer = AetherAgentId::parse(&format!("agt_{:026}", 1)).expect("agent id");
    let [note] = notes_to(h, &reviewer)
        .try_into()
        .expect("briefed once the stage runs");
    let block = format!("{BRIEF_BEGIN}\n{}\n{BRIEF_END}", item.brief);
    assert!(note.contains(&block), "{note}");
    assert!(note.contains(REVIEW_PRINCIPLES), "{note}");
    assert!(notes_to(h, lead).is_empty(), "nothing to warn the lead of");
}

#[tokio::test]
async fn a_child_created_before_its_stage_is_bound_is_briefed_once_it_runs() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let (item, lead) = early_reviewer(&h, &aether).await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(&lead),
        "the reply is recorded"
    );
    assert_briefed_reviewer(&h, &item, &lead);
    // A replay of its creation, or another pass, sends nothing more.
    let reviewer = AetherAgentId::parse(&format!("agt_{:026}", 1)).expect("agent id");
    handle(&h, &created(&lead, &reviewer, 61)).await;
    h.dispatch().await;
    assert_briefed_reviewer(&h, &item, &lead);
}

#[tokio::test]
async fn an_early_child_whose_brief_failed_at_the_stage_start_gets_it_next_pass() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let (item, lead) = early_reviewer(&h, &aether).await;
    // Aether does not answer while the spawn reply is recorded, nor at the
    // retry later in that dispatch.
    for _ in 0..2 {
        h.backend
            .fail_next_message(ArchonError::Unavailable("aether: no answer".into()));
    }
    executor::coordination::reconcile(&h.ctx)
        .await
        .expect("coordination");
    let failed = dispatcher::dispatch_once(&h.ctx).await;
    assert!(
        matches!(failed, Err(ArchonError::Unavailable(_))),
        "the pass reports the failure: {failed:?}"
    );
    assert_eq!(h.running().await.len(), 1, "the stage runs");
    let reviewer = AetherAgentId::parse(&format!("agt_{:026}", 1)).expect("agent id");
    let calls = h.backend.message_calls();
    assert_eq!(calls.len(), 2, "both tries failed: {calls:?}");
    assert!(notes_to(&h, &reviewer).is_empty(), "the note failed");
    // No other child is created: the next dispatch pass retries on its own.
    h.dispatch().await;
    assert_briefed_reviewer(&h, &item, &lead);
}
