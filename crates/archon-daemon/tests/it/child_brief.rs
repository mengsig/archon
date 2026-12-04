//! A child delegated beneath a running stage's lead is sent its item's request
//! verbatim the moment Archon sees it created, once per child and stage run.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::common;

use archon_aether::AetherEvent;
use archon_aether::events::EventKind;
use archon_aether::fake::{self, FakeAether, Scripted};
use archon_aether::wire::CHILD_PREAMBLE_FEATURE;
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::intent::{
    ApprovedIntent, IntentArtifact, IntentBinding, IntentSource, Requirement, RequirementKind,
};
use archon_core::notify::{FeedEntry, NotificationKind};
use archon_core::ports::DescendantState;
use archon_core::protocol::{ItemPatch, Reply, Request};
use archon_core::queue::QueueItem;
use archon_core::steer::Steer;
use archon_daemon::{dispatcher, executor, pump};
use archon_pipeline::child_brief::{
    BRIEF_BEGIN, BRIEF_END, CHILD_PREAMBLE_LIMIT, FIX_REVIEW_ORDER, FIX_REVIEW_SCOPE,
    INSPECTION_RULE, REVIEW_PRINCIPLES, REVIEWER_ORDER_BEFORE_PROBES, ReviewerOrder,
    reviewer_order_note,
};
use archon_pipeline::contract::PROBE_RULE;
use common::Harness;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// What the fake Aether holds of each child: its role and its instructions.
type Held = HashMap<String, (&'static str, String)>;

/// Answer `get_agent` for the children in `held`, and not_found for others.
fn hold_children(aether: &FakeAether, held: Held) {
    hold_scoped_children(aether, held, HashMap::new());
}

fn hold_scoped_children(aether: &FakeAether, held: Held, roots: HashMap<String, PathBuf>) {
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
            if let Some(root) = roots.get(id) {
                agent["scope"]["workspace_root"] = json!(root);
            }
            Scripted::reply("agent", agent)
        }),
    );
}

#[tokio::test]
async fn nested_reviewer_gets_the_inherited_scope_in_its_isolated_worktree() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    let source = "x".repeat(CHILD_PREAMBLE_LIMIT - 1);
    item_with_scope(&h, DELEGATING, "Fix the parser.", Some(&source)).await;
    let [request] = h.backend.requests().try_into().expect("one lead");
    let preamble = request.child_preamble.expect("a preamble");
    let lead_path = attachment_path(&preamble);
    assert_eq!(std::fs::read_to_string(&lead_path).unwrap(), source);
    let (worker, reviewer, isolated) = isolated_review_pair(&h, &aether, &request.workspace).await;
    for (child, root) in [(&reviewer, isolated.join("review")), (&worker, isolated)] {
        let [note] = notes_to(&h, child)
            .try_into()
            .expect("one local scope handoff");
        let path = attachment_path(&note);
        assert!(path.starts_with(&root), "{path:?} is outside {root:?}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), source);
        assert_eq!(note.contains(REVIEW_PRINCIPLES), child == &reviewer);
    }
}

async fn isolated_review_pair(
    h: &Harness,
    aether: &FakeAether,
    lead_workspace: &Path,
) -> (AetherAgentId, AetherAgentId, PathBuf) {
    let isolated = h.dir.path().join("isolated");
    common::git(
        lead_workspace,
        &["worktree", "add", "--detach", isolated.to_str().unwrap()],
    );
    assert!(!isolated.starts_with(lead_workspace));
    assert!(!isolated.join(".archon/reports").exists());
    let review_root = isolated.join("review");
    std::fs::create_dir(&review_root).unwrap();
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let worker = h.backend.delegate_as(&lead, common::REVIEW_MODEL, "worker");
    let reviewer = h
        .backend
        .delegate_as(&worker, common::REVIEW_MODEL, "reviewer");
    hold_scoped_children(
        aether,
        Held::from([
            (worker.to_string(), ("worker", String::new())),
            (reviewer.to_string(), ("reviewer", String::new())),
        ]),
        HashMap::from([
            (worker.to_string(), isolated.clone()),
            (reviewer.to_string(), review_root),
        ]),
    );
    handle(h, &created(&lead, &worker, 90)).await;
    handle(h, &created(&worker, &reviewer, 91)).await;
    (worker, reviewer, isolated)
}

#[tokio::test]
async fn a_scope_attachment_cannot_follow_a_recipient_workspace_link_outside_the_run() {
    use std::os::unix::fs::symlink;

    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let source = "x".repeat(CHILD_PREAMBLE_LIMIT);
    item_with_scope(&h, common::PIPELINE, "Fix the parser.", Some(&source)).await;
    let [request] = h.backend.requests().try_into().expect("one lead");
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let reviewer = h
        .backend
        .delegate_as(&lead, common::REVIEW_MODEL, "reviewer");
    h.backend.keep_live(&reviewer);
    let alias = request.workspace.join("review");
    symlink(&h.repo, &alias).unwrap();
    hold_scoped_children(
        &aether,
        Held::from([(reviewer.to_string(), ("reviewer", String::new()))]),
        HashMap::from([(reviewer.to_string(), alias)]),
    );
    handle(&h, &created(&lead, &reviewer, 92)).await;

    assert!(!h.repo.join(".archon/reports").exists());
    assert!(notes_to(&h, &reviewer).is_empty());
    let [warning] = notes_to(&h, &lead).try_into().expect("one refusal warning");
    assert!(warning.contains("recipient workspace"));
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

/// A pipeline whose first stage's lead may delegate, so it gets a preamble.
pub(super) const DELEGATING: &str = "brief-delegating";
pub(super) const DELEGATING_TOML: &str = r#"[pipeline]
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

/// An item with a short brief and no separate excerpt.
async fn item_in(h: &Harness, pipeline: &str, brief: &str) -> QueueItem {
    item_with_scope(h, pipeline, brief, None).await
}

async fn item_with_scope(
    h: &Harness,
    pipeline: &str,
    brief: &str,
    excerpt: Option<&str>,
) -> QueueItem {
    let mut request =
        common::enqueue_request(common::REPO_NAME, pipeline, "a change", common::plan());
    request.brief = brief.to_owned();
    request.request_excerpt = excerpt.map(str::to_owned);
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
    let item = item_with_scope(&h, common::PIPELINE, "Fix the parser.", Some(brief)).await;
    assert!(!item.brief.contains("Do not use sub-agents."));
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
async fn every_review_stage_gets_the_boundary_omitted_from_the_work_order() {
    let h = Harness::new().await;
    let source = "\nFix the parser. Keep the original flag name.  \n";
    let item = item_with_scope(&h, common::PIPELINE, "Fix the parser.", Some(source)).await;
    assert!(!item.brief.contains("flag"));
    h.settle_running(|_| common::completed("parser fixed"))
        .await;
    h.dispatch().await;
    let requests = h.backend.requests();
    let reviews: Vec<_> = requests
        .iter()
        .filter(|r| r.labels["archon.stage"] == "review")
        .collect();
    assert_eq!(reviews.len(), 2);
    let block = format!("{BRIEF_BEGIN}\n{source}\n{BRIEF_END}");
    assert!(reviews.iter().all(|r| r.objective.contains(&block)));
}

#[tokio::test]
async fn an_enqueue_replay_cannot_replace_the_source() {
    let h = Harness::new().await;
    let mut request = common::enqueue_request(
        common::REPO_NAME,
        common::PIPELINE,
        "parser change",
        common::plan(),
    );
    let source = "Keep the old flag. ";
    request.request_excerpt = Some(source.into());
    request.idempotency_key = Some("parser-work".into());
    let Reply::Item(first) = h.cli(Request::Enqueue(request.clone())).await.unwrap() else {
        panic!("enqueued item")
    };
    let Reply::Item(replayed) = h.cli(Request::Enqueue(request.clone())).await.unwrap() else {
        panic!("replayed item")
    };
    assert_eq!(first.id, replayed.id);
    request.request_excerpt = Some("Change the flag.".into());
    let error = h.cli(Request::Enqueue(request)).await.unwrap_err();
    assert!(error.to_string().contains("different request"), "{error}");
    let kept = h.item(&first.id).await;
    assert_eq!(kept.scope.original(&kept.brief), source);
    assert_eq!(kept.scope.version(), 1);
}

#[tokio::test]
async fn an_orchestrator_enqueue_requires_source_but_can_replay_an_earlier_key() {
    let h = Harness::new().await;
    let mut request = common::enqueue_request(
        common::REPO_NAME,
        common::PIPELINE,
        "parser change",
        common::plan(),
    );
    request.idempotency_key = Some("existing-work".into());
    let denied = h
        .orchestrator(Request::Enqueue(request.clone()))
        .await
        .unwrap_err();
    assert!(denied.to_string().contains("request_excerpt"), "{denied}");
    let Reply::Item(direct) = h.cli(Request::Enqueue(request.clone())).await.unwrap() else {
        panic!("direct enqueue")
    };
    let Reply::Item(replayed) = h.orchestrator(Request::Enqueue(request)).await.unwrap() else {
        panic!("replay")
    };
    assert_eq!(replayed.id, direct.id);
}

#[tokio::test]
async fn a_review_stage_is_told_when_an_older_item_has_legacy_provenance() {
    let h = Harness::new().await;
    let item = h.enqueue("older parser fix").await;
    let connection = rusqlite::Connection::open(&h.ctx.paths.store).unwrap();
    let changed = connection
        .execute(
            "UPDATE items SET data = json_remove(data, '$.scope') WHERE id = ?1",
            [item.id.as_str()],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(connection);
    h.dispatch().await;
    h.settle_running(|_| common::completed("parser fixed"))
        .await;
    h.dispatch().await;

    let requests = h.backend.requests();
    let review = requests
        .iter()
        .find(|request| request.labels["archon.stage"] == "review")
        .expect("a reviewer");
    assert!(
        review
            .objective
            .contains("legacy provenance (original request unavailable)")
    );
    let block = format!("{BRIEF_BEGIN}\n{}\n{BRIEF_END}", item.brief);
    assert!(review.objective.contains(&block));
}

#[tokio::test]
async fn a_child_gets_only_the_items_selected_approved_requirements() {
    let h = Harness::new().await;
    let aether = common::connect_aether_featuring(&h, &["references"]).await;
    let mut plan = common::plan();
    plan.0.insert(
        "intent-acceptance".into(),
        vec![common::choice(
            common::REVIEW_MODEL,
            archon_core::model::Effort::High,
        )],
    );
    let intent = split_intent(&h);
    h.ctx
        .store
        .lock()
        .await
        .save_approved_intent(&intent)
        .unwrap();
    let mut request =
        common::enqueue_request(common::REPO_NAME, common::PIPELINE, "parser change", plan);
    request.intent = Some(IntentBinding {
        id: intent.id,
        version: 1,
        requirements: vec!["parser".into()],
    });
    request.brief = "Fix the parser.".into();
    assert!(matches!(
        h.orchestrator(Request::Enqueue(request)).await.unwrap(),
        Reply::Item(_)
    ));
    h.dispatch().await;
    assert_split_stage(&h);
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let child = h
        .backend
        .delegate_as(&lead, common::REVIEW_MODEL, "reviewer");
    hold_children(
        &aether,
        Held::from([(child.to_string(), ("reviewer", String::new()))]),
    );
    handle(&h, &created(&lead, &child, 83)).await;
    let [note] = notes_to(&h, &child).try_into().expect("one scope note");
    assert!(note.contains("approved intent split v1"));
    assert!(note.contains("Keep the parser flag name exactly."));
    assert!(!note.contains("unrelated private chat"));
    assert!(!note.contains("Retain the export column order."));
}

fn assert_split_stage(h: &Harness) {
    let [stage] = h.backend.requests().try_into().expect("one stage");
    assert!(stage.instructions.contains("inherit_references=true"));
    for text in [&stage.instructions, &stage.objective] {
        assert!(!text.contains("unrelated private chat"));
        assert!(!text.contains("Retain the export column order."));
        assert!(!text.contains("export_layout"));
        assert!(!text.contains("whole-proposal.txt"));
    }
    let [image] = stage.references.try_into().expect("one scoped reference");
    let image: archon_core::reference::Reference = image;
    assert_eq!(image.label.as_deref(), Some("parser_layout"));
}

fn split_intent(h: &Harness) -> ApprovedIntent {
    let requirement = |id: &str, text: &str, image: &str| Requirement {
        id: id.into(),
        text: text.into(),
        kind: RequirementKind::Behaviour,
        images: vec![image.into()],
        owner: "proposal".into(),
    };
    let mut parser = crate::intent_acceptance::record(h).images.remove(0);
    parser.id = "parser_layout".into();
    let mut export = parser.clone();
    export.id = "export_layout".into();
    let artifact_path = h.dir.path().join("whole-proposal.txt");
    let artifact = "Proposal for both work orders.";
    std::fs::write(&artifact_path, artifact).unwrap();
    let sha256 = Sha256::digest(artifact)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    ApprovedIntent {
        id: "split".into(),
        version: 1,
        operator_words: "Fix the parser and exporter. Some unrelated private chat.".into(),
        source: IntentSource::Gate {
            item: "parent".into(),
            gate: "proposal".into(),
        },
        artifacts: vec![IntentArtifact {
            path: artifact_path,
            sha256,
        }],
        images: vec![parser, export],
        requirements: vec![
            requirement(
                "parser",
                "Keep the parser flag name exactly.",
                "parser_layout",
            ),
            requirement("export", "Retain the export column order.", "export_layout"),
        ],
    }
}

#[tokio::test]
async fn with_child_preamble_the_lead_carries_the_request_and_only_a_reviewer_gets_a_note() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    let brief = "\n  Fix the parser.\nDo not use sub-agents.  \n\n";
    let item = item_in(&h, DELEGATING, brief).await;
    let [request] = h.backend.requests().try_into().expect("one lead");
    let preamble = request.child_preamble.expect("a preamble");
    assert!(preamble.contains("version 1"));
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
    let held = |child: &AetherAgentId, role| {
        // The fake recipient exposes the instructions Aether would prepend to.
        (
            child.to_string(),
            (role, format!("{preamble}\nCheck the parser.")),
        )
    };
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

#[tokio::test]
async fn a_crash_after_freezing_a_full_create_reuses_it_after_aether_gains_preambles() {
    let mut h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = h
        .enqueue_in(DELEGATING, "frozen before send", common::plan())
        .await
        .unwrap();
    let gate = h.backend.stall_spawns(&item.brief);
    let frozen = {
        let frozen = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(stage) = h.live_stages().await.first() {
                    let raw = h.kv(&format!("spawn_request:{}", stage.id)).await.unwrap();
                    let stored: Value = serde_json::from_str(&raw).unwrap();
                    if stored["parent"] == "bound" {
                        assert_eq!(stored["request"]["idempotency_key"], stage.id.as_str());
                        assert_eq!(stage.state, archon_core::run::StageState::Spawning);
                        break stored["request"].clone();
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        tokio::select! {
            _ = h.dispatch() => panic!("stage create passed the gate"),
            frozen = frozen => frozen.expect("create frozen before sending"),
        }
    };
    assert!(h.backend.requests().is_empty(), "the create was never sent");
    assert!(frozen.get("child_preamble").is_none());

    h.restart();
    aether.set_features(vec![CHILD_PREAMBLE_FEATURE.into()]);
    let client = archon_aether::AetherClient::connect(&aether.endpoint())
        .await
        .unwrap();
    h.ctx.aether.replace(Some(Arc::new(client))).unwrap();
    executor::recover(&h.ctx).await.unwrap();
    steer_scope(&h, &item, "Keep the original flag.", 2).await;
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), h.dispatch())
        .await
        .unwrap();
    let [sent] = h
        .backend
        .requests()
        .try_into()
        .expect("one create after restart");
    assert_eq!(serde_json::to_value(sent).unwrap(), frozen);
    assert!(h.running().await[0].aether_agent.is_some());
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
            h.backend.end_delegated(child, DescendantState::Stopped);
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
    assert!(note.contains(item.id.as_str()));
    assert!(note.contains(&format!("{BRIEF_BEGIN}\n{brief}\n{BRIEF_END}")));
}

#[tokio::test]
async fn a_large_excerpt_uses_a_readable_attachment_for_each_scope_version() {
    for features in [&[CHILD_PREAMBLE_FEATURE][..], &[]] {
        let h = Harness::new().await;
        h.add_pipeline(DELEGATING, DELEGATING_TOML);
        let aether = common::connect_aether_featuring(&h, features).await;
        let source = format!("  Keep the flag.\n{}é\n", "a".repeat(CHILD_PREAMBLE_LIMIT));
        let item = item_with_scope(&h, DELEGATING, "Fix the parser.", Some(&source)).await;
        let [request] = h.backend.requests().try_into().expect("one lead");
        let stage = h.running().await.remove(0);
        let lead = stage.aether_agent.expect("a lead");
        let reviewer = h
            .backend
            .delegate_as(&lead, common::REVIEW_MODEL, "reviewer");
        hold_scoped_children(
            &aether,
            Held::from([(reviewer.to_string(), ("reviewer", String::new()))]),
            HashMap::from([(reviewer.to_string(), request.workspace.clone())]),
        );
        handle(&h, &created(&lead, &reviewer, 90)).await;
        let [note] = notes_to(&h, &reviewer).try_into().expect("a note");
        let delivered = request.child_preamble.as_deref().unwrap_or(&note);
        let first_path = attachment_path(delivered);
        assert!(delivered.len() < CHILD_PREAMBLE_LIMIT);
        assert!(!delivered.contains("Keep the flag."));
        assert!(!request.objective.contains("Keep the flag."));
        assert_eq!(std::fs::read_to_string(&first_path).unwrap(), source);
        assert!(note.contains(REVIEW_PRINCIPLES));

        amend(&h, &item, "  Also preserve whitespace.  ").await;
        let next = h
            .backend
            .delegate_as(&lead, common::REVIEW_MODEL, "reviewer");
        hold_scoped_children(
            &aether,
            Held::from([(next.to_string(), ("reviewer", String::new()))]),
            HashMap::from([(next.to_string(), request.workspace.clone())]),
        );
        handle(&h, &created(&lead, &next, 91)).await;
        let [note] = notes_to(&h, &next).try_into().expect("a newer scope");
        let next_path = attachment_path(&note);
        assert_ne!(first_path, next_path);
        assert!(note.contains("version 2"));
        assert_eq!(std::fs::read_to_string(&first_path).unwrap(), source);
        assert_eq!(
            std::fs::read_to_string(next_path).unwrap(),
            format!("{source}\n\n## Scope amendment (version 2)\n\n  Also preserve whitespace.  ")
        );
    }
}

#[tokio::test]
async fn a_long_brief_without_an_excerpt_is_also_attached_instead_of_inlined() {
    let h = Harness::new().await;
    let brief = format!("Keep the flag.\n{}\n", "é".repeat(CHILD_PREAMBLE_LIMIT));
    item_in(&h, common::PIPELINE, &brief).await;
    let [request] = h.backend.requests().try_into().expect("one lead");
    assert!(!request.objective.contains("Keep the flag."));
    assert_eq!(
        std::fs::read_to_string(attachment_path(&request.objective)).unwrap(),
        brief
    );
}

#[tokio::test]
async fn new_team_worktrees_receive_their_attachments_at_the_framed_cutoff() {
    use common::team::{TEAM_PIPELINE, TEAM_TOML, team_request};
    let h = Harness::new().await;
    h.add_pipeline(TEAM_PIPELINE, TEAM_TOML);
    let Request::Enqueue(mut request) = team_request("team parser change") else {
        panic!("team enqueue")
    };
    let boundary = "Do not push.";
    let padding = " ".repeat(CHILD_PREAMBLE_LIMIT - 1 - boundary.len());
    let brief = format!("{boundary}{padding}");
    request.brief.clone_from(&brief);
    assert!(matches!(
        h.cli(Request::Enqueue(request)).await.unwrap(),
        Reply::Item(_)
    ));
    h.dispatch().await;
    h.settle_running(|_| common::completed("split role assignments"))
        .await;
    h.dispatch().await;

    let mut requests = h.backend.requests();
    let roles = requests.split_off(1);
    assert_eq!(roles.len(), 2);
    for role in roles {
        assert!(role.objective.contains("Do not push. Finish"));
        assert!(!role.objective.contains(&padding));
        assert_eq!(role.objective.matches("Read the work order in ").count(), 1);
        let assigned = linked_attachment(&role.objective, "Read the work order in ");
        let scope = attachment_path(&role.objective);
        for path in [assigned, scope] {
            assert!(path.starts_with(&role.workspace));
            assert_eq!(std::fs::read_to_string(path).unwrap(), brief);
        }
    }
}

fn attachment_path(note: &str) -> std::path::PathBuf {
    linked_attachment(note, "Read the complete request and any amendments in ")
}

fn linked_attachment(note: &str, instruction: &str) -> std::path::PathBuf {
    let line = note
        .lines()
        .find_map(|line| line.split_once(instruction).map(|(_, path)| path))
        .expect("the note points to an attachment");
    let quoted = line.strip_suffix('.').expect("a complete line");
    std::path::PathBuf::from(serde_json::from_str::<String>(quoted).expect("quoted absolute path"))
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
    amend(&h, &item, "Also keep the old flag.").await;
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
    let block = format!(
        "{BRIEF_BEGIN}\nFix the parser.\n\n## Scope amendment (version 2)\n\nAlso keep the old flag.\n{BRIEF_END}\n"
    );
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
async fn a_replayed_delivery_keeps_its_scope_after_another_steer_and_restart() {
    let mut h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = crate::capped_retry::strict_item(&h).await;
    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let policy = h.backend.requests()[0].delegation_policy.clone().unwrap();
    let model = policy.exempt_models.first().unwrap().to_string();
    let first = "  Keep the old flag.  \n";
    steer_scope(&h, &item, first, 2).await;
    assert!(h.backend.relayed().iter().any(|(to, note)| {
        to == &lead && note.contains("scope version 2") && note.ends_with(first)
    }));

    let child = h.backend.delegate_as(&lead, &model, "reviewer");
    hold_children(
        &aether,
        Held::from([(child.to_string(), ("reviewer", FIX_REVIEW_SCOPE.into()))]),
    );
    let event = created_on(&model, &lead, &child, 91);
    h.backend
        .fail_next_message(ArchonError::Unavailable("lost reply".into()));
    assert!(pump::handle_fleet_event(&h.ctx, &event).await.is_err());

    let second = "Keep help text unchanged.";
    steer_scope(&h, &item, second, 3).await;
    hold_children(
        &aether,
        Held::from([(child.to_string(), ("reviewer", String::new()))]),
    );
    h.restart();
    handle(&h, &event).await;
    handle(&h, &event).await;
    let issued: Vec<_> = notes_to(&h, &child)
        .into_iter()
        .filter(|note| note.contains(BRIEF_BEGIN))
        .collect();
    let [note] = issued.try_into().expect("exactly one replayed scope note");
    assert!(note.contains("version 2"));
    assert!(note.contains(first));
    assert!(!note.contains(second));
    assert!(note.contains(FIX_REVIEW_ORDER), "{note}");
    assert!(!note.contains(REVIEW_PRINCIPLES), "{note}");
    assert_eq!(
        h.item(&item.id)
            .await
            .scope
            .amendments()
            .collect::<Vec<_>>(),
        [(2, first), (3, second)]
    );
}

async fn steer_scope(h: &Harness, item: &QueueItem, note: &str, version: usize) {
    let request = Request::SteerItem {
        item: item.id.clone(),
        steer: Steer {
            note: Some(note.into()),
            ..Steer::default()
        },
    };
    let Reply::Item(steered) = h.cli(request).await.unwrap() else {
        panic!("steered item")
    };
    assert_eq!(steered.id, item.id);
    assert_eq!(steered.scope.version(), version);
    assert_eq!(steered.scope.amendments().last(), Some((version, note)));
}

#[tokio::test]
async fn a_queued_brief_append_records_its_exact_text_at_the_next_version() {
    let h = Harness::new().await;
    let item = h.enqueue("parser update").await;
    let text = "\n  Keep the original flags.  \n";
    let request = Request::UpdateItem {
        item: item.id.clone(),
        patch: ItemPatch {
            brief_append: Some(text.into()),
            ..ItemPatch::default()
        },
    };
    h.cli(request).await.unwrap();
    let updated = h.item(&item.id).await;
    assert_eq!(updated.scope.original(&updated.brief), item.brief);
    assert_eq!(updated.scope.amendments().collect::<Vec<_>>(), [(2, text)]);
    h.dispatch().await;
    let [request] = h.backend.requests().try_into().expect("one lead");
    assert!(request.objective.contains(text));
    assert!(request.objective.contains("version 2"));
}

#[tokio::test]
async fn large_amendments_use_attachments_in_fresh_work_orders_and_live_steers() {
    let h = Harness::new().await;
    let aether = common::connect_aether_for_delegations(&h).await;
    let item = h.enqueue("parser update").await;
    let queued = "Preserve the old flag.\n".repeat(1100);
    let request = Request::UpdateItem {
        item: item.id.clone(),
        patch: ItemPatch {
            brief_append: Some(queued.clone()),
            ..ItemPatch::default()
        },
    };
    h.cli(request).await.unwrap();
    let work_order = h.item(&item.id).await.brief;
    h.dispatch().await;
    let [request] = h.backend.requests().try_into().expect("one lead");
    assert!(!request.objective.contains("Preserve the old flag."));
    let order_path = linked_attachment(&request.objective, "Read the work order in ");
    assert_eq!(std::fs::read_to_string(order_path).unwrap(), work_order);
    assert_eq!(
        std::fs::read_to_string(attachment_path(&request.objective)).unwrap(),
        format!(
            "{}\n\n## Scope amendment (version 2)\n\n{queued}",
            item.brief
        )
    );

    let lead = h.running().await.remove(0).aether_agent.expect("a lead");
    let child = h
        .backend
        .delegate_as(&lead, common::REVIEW_MODEL, "reviewer");
    hold_scoped_children(
        &aether,
        Held::from([(child.to_string(), ("reviewer", String::new()))]),
        HashMap::from([(child.to_string(), request.workspace.clone())]),
    );
    let live = "Retain the help text.\n".repeat(1100);
    steer_scope(&h, &item, &live, 3).await;
    let deliveries = h.backend.relayed();
    for recipient in [&lead, &child] {
        let (_, note) = deliveries
            .iter()
            .find(|(to, _)| to == recipient)
            .expect("live amendment");
        assert!(note.contains("scope version 3"));
        assert!(!note.contains("Retain the help text."));
        let path = linked_attachment(note, "Read the amendment in ");
        assert_eq!(std::fs::read_to_string(path).unwrap(), live);
    }
}

#[tokio::test]
async fn a_long_live_steer_reaches_a_nested_reviewer_in_its_isolated_worktree() {
    let h = Harness::new().await;
    h.add_pipeline(DELEGATING, DELEGATING_TOML);
    let aether = common::connect_aether_featuring(&h, &[CHILD_PREAMBLE_FEATURE]).await;
    let item = item_in(&h, DELEGATING, "Fix the parser.").await;
    let [request] = h.backend.requests().try_into().expect("one lead");
    let (worker, reviewer, isolated) = isolated_review_pair(&h, &aether, &request.workspace).await;
    let live = "Retain the help text.\n".repeat(1100);
    steer_scope(&h, &item, &live, 2).await;
    let deliveries = h.backend.relayed();
    let review_root = isolated.join("review");
    for (recipient, root) in [(&reviewer, &review_root), (&worker, &isolated)] {
        let (_, note) = deliveries
            .iter()
            .find(|(to, _)| to == recipient)
            .expect("live amendment");
        let path = linked_attachment(note, "Read the amendment in ");
        assert!(note.contains("scope version 2"));
        assert!(path.starts_with(root), "{path:?} is outside {root:?}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), live);
    }

    let later = h
        .backend
        .delegate_as(&worker, common::REVIEW_MODEL, "reviewer");
    hold_scoped_children(
        &aether,
        Held::from([(later.to_string(), ("reviewer", String::new()))]),
        HashMap::from([(later.to_string(), review_root.clone())]),
    );
    handle(&h, &created(&worker, &later, 93)).await;
    let [note] = notes_to(&h, &later).try_into().expect("one current scope");
    let path = attachment_path(&note);
    assert!(path.starts_with(review_root));
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        format!("{}\n\n## Scope amendment (version 2)\n\n{live}", item.brief)
    );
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
