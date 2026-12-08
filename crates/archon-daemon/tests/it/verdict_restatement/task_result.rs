//! The most common review sequence, read from Aether task results by the production
//! backend: a first reviewer fails with findings and no `verdict`, the lead fixes it,
//! and a delta reviewer passes, naming the finding it resolved. Neither read spends
//! the replacement budget, and a requested replacement is admitted as it spawns.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use archon_aether::AetherLink;
use archon_aether::backend::AetherBackend;
use archon_aether::client::AetherClient;
use archon_aether::events::{AetherEvent, EventKind};
use archon_aether::fake::{self, FakeAether, Scripted};
use archon_aether::wire::TaskResult;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::config::ModelsConfig;
use archon_core::protocol::Reply;
use archon_core::run::{StageOutcome, StageRun};
use serde_json::{Value, json};

use super::only_running;
use super::records::{precheck, refusal};
use crate::common::delivery::{blocker, change, pass_by, record};
use crate::common::{Harness, REVIEW_MODEL, connect_aether_for_delegations, git};
use crate::executor::adaptive_item;
use crate::review_rounds::handle;

/// Aether's `task.completed` event for `reviewer`'s `outcome`.
pub(super) fn task_completed(
    lead: &StageRun,
    reviewer: &AetherAgentId,
    outcome: &StageOutcome,
) -> AetherEvent {
    let StageOutcome::Completed {
        summary,
        structured,
    } = outcome
    else {
        panic!("a completed review: {outcome:?}");
    };
    AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: lead.aether_agent.clone(),
        run: None,
        kind: EventKind::TaskCompleted {
            result: TaskResult {
                summary: summary.clone(),
                structured: structured.clone(),
                artifacts: Vec::new(),
            },
        },
    }
}

/// An Aether that answers reviewer lookups and records cancellations.
pub(super) async fn watched(h: &Harness) -> FakeAether {
    let fake = connect_aether_for_delegations(h).await;
    let reviewer = json!({"role":"reviewer", "config":{"effort":"medium"}});
    fake.set_default("get_agent", Scripted::reply("agent", reviewer));
    fake.set_default("cancel", Scripted::ok());
    fake
}

/// A reviewer the lead delegates on the contract's model, announced as Aether creates it.
pub(super) async fn spawned(h: &Harness, lead: &StageRun, seq: u64) -> AetherAgentId {
    let (reviewer, created) = delegated(h, lead, seq);
    handle(h, &created).await;
    reviewer
}

/// A reviewer the lead delegates on the contract's model, and its creation event, not yet handled.
fn delegated(h: &Harness, lead: &StageRun, seq: u64) -> (AetherAgentId, AetherEvent) {
    let parent = lead.aether_agent.as_ref().unwrap();
    let request = h.backend.requests().into_iter().last().unwrap();
    let policy = request.delegation_policy.expect("a delegation policy");
    let model = policy.exempt_models.into_iter().next();
    let model = model.expect("the stage contract names a reviewer model");
    let reviewer = h.backend.delegate(parent, &model.to_string());
    let created = AetherEvent {
        seq,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: Some(parent.clone()),
        run: None,
        kind: EventKind::AgentCreated {
            model,
            name: "reviewer".into(),
        },
    };
    (reviewer, created)
}

/// Each reviewer task Aether serves: its owner, its result and the wrap-up message after it.
type Served = Arc<Mutex<BTreeMap<String, (String, StageOutcome, String)>>>;

/// An aetherd serving the `served` reviewer tasks, read by the production Aether backend.
async fn serve_reviews(h: &Harness) -> (FakeAether, Served) {
    let aether = FakeAether::start(&h.dir.path().join("reviews.sock"))
        .await
        .unwrap();
    let served: Served = Arc::default();
    let tasks = served.clone();
    aether.set_responder(
        "get_task",
        Arc::new(move |frame: &Value| {
            let id = frame["id"].as_str().expect("a task id");
            let tasks = tasks.lock().unwrap();
            let (owner, outcome, _) = tasks.get(id).expect("a served reviewer task");
            let StageOutcome::Completed {
                summary,
                structured,
            } = outcome
            else {
                panic!("a completed review");
            };
            let result = json!({"summary": summary, "structured": structured, "artifacts": []});
            let status = json!({"state": "completed", "result": result});
            Scripted::reply("task", fake::task(id, Some(owner), fake::FAKE_RUN, status))
        }),
    );
    let events = served.clone();
    aether.set_responder(
        "get_events",
        Arc::new(move |frame: &Value| {
            let query = &frame["query"];
            let id = query["task"].as_str().expect("a task-scoped query");
            let (owner, _, wrap_up) = events.lock().unwrap().get(id).cloned().unwrap();
            let message = query["types"]
                .as_array()
                .unwrap()
                .contains(&json!("agent.message"));
            let (seq, kind) = match message {
                true => (
                    9,
                    json!({"type":"agent.message", "role":"assistant",
                    "content":[{"type":"text","text": wrap_up}]}),
                ),
                false => (
                    8,
                    json!({"type":"task.completed", "result":{"summary":"settled"}}),
                ),
            };
            let mut event = fake::event(Some(&owner), Some(id), kind);
            event["seq"] = seq.into();
            event["at"] = "2026-12-07T12:00:00Z".into();
            Scripted::reply("events", json!([event]))
        }),
    );
    let link = Arc::new(AetherLink::new());
    let client = AetherClient::connect(&aether.endpoint()).await.unwrap();
    link.replace(Some(Arc::new(client))).unwrap();
    let reader = AetherBackend::new(link, ModelsConfig::default().policy());
    h.backend.read_reviews_through(Arc::new(reader));
    (aether, served)
}

/// `reviewer` completes its task with `outcome`, then ends its turn with `wrap_up`.
async fn served(
    h: &Harness,
    (lead, served): (&StageRun, &Served),
    reviewer: &AetherAgentId,
    (outcome, wrap_up): (StageOutcome, &str),
) {
    let task = h.backend.task_of(reviewer);
    let entry = (reviewer.to_string(), outcome.clone(), wrap_up.to_owned());
    served.lock().unwrap().insert(task.to_string(), entry);
    completes(h, lead, reviewer, outcome).await;
}

pub(super) async fn completes(
    h: &Harness,
    lead: &StageRun,
    reviewer: &AetherAgentId,
    outcome: StageOutcome,
) {
    h.backend.complete_delegated_with(reviewer, outcome.clone());
    handle(h, &task_completed(lead, reviewer, &outcome)).await;
}

pub(super) fn asked_for_replacement(h: &Harness) -> Vec<String> {
    let notes = h.backend.notes().into_iter().map(|(_, note)| note);
    let fresh =
        |note: &String| note.contains("no readable verdict") || note.contains("INFRASTRUCTURE");
    notes.filter(fresh).collect()
}

#[tokio::test]
async fn a_findings_only_fail_then_a_delta_pass_resolving_it_is_accepted() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await.id;
    let lead = only_running(&h, "build").await;
    let fake = watched(&h).await;
    let (aether, reviews) = serve_reviews(&h).await;
    let workspace = h.run(&item).await.workspace;
    let base = change(&workspace)["commit"].clone();

    let first = spawned(&h, &lead, 10).await;
    let finding = blocker("retry loses pending writes");
    let failed = StageOutcome::Completed {
        summary: "FAIL review of the change: retry loses pending writes.".into(),
        structured: Some(json!({"head": base, "findings": [finding]})),
    };
    let wrap_up = "Submitted the review.";
    served(&h, (&lead, &reviews), &first, (failed, wrap_up)).await;
    let id = format!("{first}:1");

    std::fs::write(workspace.join("change.txt"), "preserve pending writes\n").unwrap();
    git(&workspace, &["add", "change.txt"]);
    let trailer = format!("Review-Fix: {id}");
    git(
        &workspace,
        &["commit", "-qm", "Preserve pending writes", "-m", &trailer],
    );
    let delivery = record(&workspace);
    let fixed = delivery["commit"].clone();

    let delta = spawned(&h, &lead, 11).await;
    let passed = StageOutcome::Completed {
        summary: "Delta review of the fix: the retry keeps pending writes.\nFinal verdict PASS."
            .into(),
        structured: Some(json!({
            "verdict": "PASS", "head": fixed, "base": base,
            "resolved_findings": [{"id": id, "head": fixed}],
        })),
    };
    served(
        &h,
        (&lead, &reviews),
        &delta,
        (passed, "Final verdict PASS."),
    )
    .await;

    let tasks = [h.backend.task_of(&first), h.backend.task_of(&delta)];
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(&[first, delta])["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
    let asked = asked_for_replacement(&h);
    assert!(
        asked.is_empty(),
        "readable reads spend no replacement: {asked:?}"
    );
    let cancels = fake.received_named("cancel");
    assert!(cancels.is_empty(), "{cancels:?}");
    let read = aether.received_named("get_task");
    let read_task = |task: &AetherTaskId| read.iter().any(|f| f["id"] == task.as_str());
    assert!(
        tasks.iter().all(read_task),
        "Aether's backend read both results: {read:?}"
    );
}

pub(super) fn whole_pass(head: &Value, base: &str) -> StageOutcome {
    let pass = json!({"verdict": "pass", "head": head, "base": base, "findings": []});
    StageOutcome::Completed {
        summary: "Whole change read.\nVERDICT: PASS".into(),
        structured: Some(pass),
    }
}

#[tokio::test]
async fn replacements_spawned_while_one_is_requested_are_admitted_and_the_passing_one_counts() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await.id;
    let lead = only_running(&h, "build").await;
    let fake = watched(&h).await;
    let workspace = h.run(&item).await.workspace;
    let delivery = change(&workspace);
    let head = delivery["commit"].clone();
    let base = git(&h.repo, &["rev-parse", "main"]);

    let original = spawned(&h, &lead, 10).await;
    let unreadable = StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(json!({"head": head})),
    };
    completes(&h, &lead, &original, unreadable).await;
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(std::slice::from_ref(&original))["review"].clone();
    let refused = precheck(&h, &lead, proposed.clone()).await;
    assert!(
        refused.is_err(),
        "an unreadable read is no pass: {refused:?}"
    );
    assert!(
        asked_for_replacement(&h)
            .iter()
            .any(|n| n.contains("Delegate one fresh reviewer")),
        "one replacement is asked for"
    );

    let first = spawned(&h, &lead, 11).await;
    let second = spawned(&h, &lead, 12).await;
    let cancels = fake.received_named("cancel");
    assert!(
        cancels.is_empty(),
        "a requested replacement runs: {cancels:?}"
    );

    // The unreadable first settles, then the passing second, before Archon handles either.
    let spare = StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(json!({"head": head})),
    };
    let pass = whole_pass(&head, &base);
    h.backend.complete_delegated_with(&first, spare.clone());
    h.backend.complete_delegated_with(&second, pass.clone());
    handle(&h, &task_completed(&lead, &first, &spare)).await;
    handle(&h, &task_completed(&lead, &second, &pass)).await;
    proposed["review"] = pass_by(std::slice::from_ref(&second))["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
    let notes = h.backend.notes();
    assert!(
        notes
            .iter()
            .all(|(_, note)| !note.contains("INFRASTRUCTURE")),
        "{notes:?}"
    );

    // A reviewer spawned after the request was answered is not its spare.
    let later = spawned(&h, &lead, 13).await;
    completes(&h, &lead, &later, spare).await;
    let asked = asked_for_replacement(&h);
    let about_later = asked.iter().filter(|n| n.contains(later.as_str()));
    assert!(
        about_later
            .clone()
            .any(|n| n.contains("Delegate one fresh reviewer")),
        "{asked:?}"
    );
    assert!(
        about_later.clone().all(|n| !n.contains("not counted")),
        "{asked:?}"
    );
}

#[tokio::test]
async fn naming_a_stopped_reviewer_while_another_runs_asks_to_wait() {
    let h = Harness::new().await;
    let item = crate::executor::led_item(&h).await.id;
    let lead = only_running(&h, "build").await;
    let parent = lead.aether_agent.clone().unwrap();
    let workspace = h.run(&item).await.workspace;
    let delivery = change(&workspace);

    let stopped = h.backend.delegate(&parent, REVIEW_MODEL);
    let cancelled = StageOutcome::Failed {
        error: "cost budget reached".into(),
        infra: false,
    };
    h.backend.stop_delegated(&stopped, cancelled);
    h.backend.delegate(&parent, REVIEW_MODEL);
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(std::slice::from_ref(&stopped))["review"].clone();
    let why = refusal(precheck(&h, &lead, proposed).await);
    assert!(why.contains("wait for all delegated reviewers"), "{why}");
    assert!(!why.contains("mcp__aether__delegate"), "{why}");
}

/// `reviewer`'s task failed before it gave a verdict, as the pump reads it.
async fn task_fails(h: &Harness, lead: &StageRun, reviewer: &AetherAgentId) {
    let error = "bwrap: Can't mount proc on /newroot/proc: Operation not permitted";
    let failed = StageOutcome::Failed {
        error: error.into(),
        infra: false,
    };
    h.backend.stop_delegated(reviewer, failed);
    let event = AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: lead.aether_agent.clone(),
        run: None,
        kind: EventKind::TaskFailed {
            error: error.into(),
            structured: None,
        },
    };
    handle(h, &event).await;
}

/// The notes the lead was sent that name `reviewer`.
pub(super) fn told_about(h: &Harness, reviewer: &AetherAgentId) -> Vec<String> {
    let notes = h.backend.messages().into_iter().map(|(_, note)| note);
    notes.filter(|n| n.contains(reviewer.as_str())).collect()
}

#[tokio::test]
async fn a_failed_spare_replacement_neither_stops_the_lead_nor_spends_the_slot() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let fake = watched(&h).await;
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let delivery = change(&workspace);
    let head = delivery["commit"].clone();
    let base = git(&h.repo, &["rev-parse", "main"]);

    let original = spawned(&h, &lead, 10).await;
    task_fails(&h, &lead, &original).await;
    let first = spawned(&h, &lead, 11).await;
    let second = spawned(&h, &lead, 12).await;

    // The second fails while the first may still answer: it is a spare, not the stop.
    task_fails(&h, &lead, &second).await;
    let about = told_about(&h, &second);
    assert!(about.iter().any(|n| n.contains("not counted")), "{about:?}");
    assert!(
        about.iter().all(|n| !n.contains("INFRASTRUCTURE")),
        "{about:?}"
    );

    completes(&h, &lead, &first, whole_pass(&head, &base)).await;
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(std::slice::from_ref(&first))["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
    let cancels = fake.received_named("cancel");
    assert!(cancels.is_empty(), "{cancels:?}");
}

#[tokio::test]
async fn when_every_admitted_replacement_fails_the_last_one_stops_the_lead() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let _aether = watched(&h).await;

    let original = spawned(&h, &lead, 10).await;
    task_fails(&h, &lead, &original).await;
    let first = spawned(&h, &lead, 11).await;
    let second = spawned(&h, &lead, 12).await;
    task_fails(&h, &lead, &second).await;
    task_fails(&h, &lead, &first).await;

    let about = told_about(&h, &first);
    assert!(
        about
            .iter()
            .any(|n| n.contains("Delegate no other reviewer")),
        "{about:?}"
    );
}

#[tokio::test]
async fn a_live_builder_does_not_keep_an_unreadable_lone_replacement_pending() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let fake = watched(&h).await;
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let delivery = change(&workspace);
    let unreadable = StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(json!({"head": delivery["commit"]})),
    };

    let original = spawned(&h, &lead, 10).await;
    completes(&h, &lead, &original, unreadable.clone()).await;
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(std::slice::from_ref(&original))["review"].clone();
    assert!(precheck(&h, &lead, proposed).await.is_err());

    let parent = lead.aether_agent.as_ref().unwrap();
    let builder = h
        .backend
        .delegate_as(parent, crate::common::MODEL, "builder");
    let id = builder.to_string();
    fake.set_responder(
        "get_agent",
        Arc::new(move |frame: &Value| {
            let role = if frame["id"] == id.as_str() {
                "builder"
            } else {
                "reviewer"
            };
            let agent = json!({"role": role, "config":{"effort":"medium"}});
            Scripted::reply("agent", agent)
        }),
    );
    let created = AetherEvent {
        seq: 11,
        at: archon_core::now(),
        agent: Some(builder.clone()),
        task: None,
        parent: Some(parent.clone()),
        run: None,
        kind: EventKind::AgentCreated {
            model: crate::common::MODEL.parse().unwrap(),
            name: "builder".into(),
        },
    };
    handle(&h, &created).await;
    let only = spawned(&h, &lead, 12).await;
    completes(&h, &lead, &only, unreadable).await;

    let asked = asked_for_replacement(&h);
    let about_only = asked.iter().filter(|n| n.contains(only.as_str()));
    assert!(
        about_only.clone().all(|n| !n.contains("not counted")),
        "builder {builder} is no sibling replacement: {asked:?}"
    );
    assert!(
        asked.iter().any(|n| n.contains("INFRASTRUCTURE")),
        "the lone replacement spent the slot: {asked:?}"
    );
}

/// A lead whose only reviewer was unreadable, so one replacement is requested: the delivery.
pub(super) async fn replacement_requested(h: &Harness, lead: &StageRun) -> Value {
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let delivery = change(&workspace);
    let original = spawned(h, lead, 10).await;
    completes(h, lead, &original, unreadable(&delivery["commit"])).await;
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(std::slice::from_ref(&original))["review"].clone();
    assert!(precheck(h, lead, proposed).await.is_err());
    assert!(
        asked_for_replacement(h)
            .iter()
            .any(|n| n.contains("Delegate one fresh reviewer")),
        "one replacement is asked for"
    );
    delivery
}

pub(super) fn unreadable(head: &Value) -> StageOutcome {
    StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(json!({"head": head})),
    }
}

#[tokio::test]
async fn a_replacement_created_after_its_admitted_sibling_settled_unreadable_is_admitted() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let fake = watched(&h).await;
    let delivery = replacement_requested(&h, &lead).await;
    let head = delivery["commit"].clone();
    let base = git(&h.repo, &["rev-parse", "main"]);

    let first = spawned(&h, &lead, 11).await;
    let (second, created) = delegated(&h, &lead, 12);
    let spare = unreadable(&head);
    h.backend.complete_delegated_with(&first, spare.clone());
    // Aether lists the first as completed when the second's creation is handled.
    handle(&h, &created).await;
    let cancels = fake.received_named("cancel");
    assert!(cancels.is_empty(), "the second is admitted: {cancels:?}");
    handle(&h, &task_completed(&lead, &first, &spare)).await;

    completes(&h, &lead, &second, whole_pass(&head, &base)).await;
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(std::slice::from_ref(&second))["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
    let asked = asked_for_replacement(&h);
    assert!(
        asked.iter().all(|n| !n.contains("INFRASTRUCTURE")),
        "{asked:?}"
    );
}

#[tokio::test]
async fn cancelling_the_last_admitted_sibling_spends_the_slot_of_an_unreadable_spare() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let _aether = watched(&h).await;
    let delivery = replacement_requested(&h, &lead).await;

    let first = spawned(&h, &lead, 11).await;
    let second = spawned(&h, &lead, 12).await;
    completes(&h, &lead, &first, unreadable(&delivery["commit"])).await;
    let asked = asked_for_replacement(&h);
    assert!(asked.iter().any(|n| n.contains("not counted")), "{asked:?}");
    assert!(
        asked.iter().all(|n| !n.contains("INFRASTRUCTURE")),
        "{asked:?}"
    );

    let reason = Some("the lead stopped it".to_owned());
    let cancelled = StageOutcome::Cancelled {
        reason: reason.clone(),
    };
    h.backend.stop_delegated(&second, cancelled);
    let event = AetherEvent {
        seq: 13,
        at: archon_core::now(),
        agent: Some(second.clone()),
        task: None,
        parent: lead.aether_agent.clone(),
        run: None,
        kind: EventKind::TaskCancelled { reason },
    };
    handle(&h, &event).await;
    let asked = asked_for_replacement(&h);
    assert!(
        asked.iter().any(|n| n.contains("INFRASTRUCTURE")),
        "no admitted reviewer can answer: {asked:?}"
    );
}

#[tokio::test]
async fn a_sibling_settled_before_a_replacements_creation_check_waits_for_it() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let fake = watched(&h).await;
    let delivery = replacement_requested(&h, &lead).await;
    let head = delivery["commit"].clone();
    let base = git(&h.repo, &["rev-parse", "main"]);

    // The pump lags: the first's settlement is handled before the second's creation.
    let first = spawned(&h, &lead, 11).await;
    let (second, created) = delegated(&h, &lead, 12);
    completes(&h, &lead, &first, unreadable(&head)).await;
    let asked = asked_for_replacement(&h);
    assert!(asked.iter().any(|n| n.contains("not counted")), "{asked:?}");
    assert!(
        asked.iter().all(|n| !n.contains("INFRASTRUCTURE")),
        "{asked:?}"
    );
    handle(&h, &created).await;
    let cancels = fake.received_named("cancel");
    assert!(cancels.is_empty(), "the second runs: {cancels:?}");

    completes(&h, &lead, &second, whole_pass(&head, &base)).await;
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(std::slice::from_ref(&second))["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
}

#[tokio::test]
async fn a_replayed_cancellation_resends_the_stop_note_that_failed() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let _aether = watched(&h).await;
    let delivery = replacement_requested(&h, &lead).await;
    let first = spawned(&h, &lead, 11).await;
    let second = spawned(&h, &lead, 12).await;
    completes(&h, &lead, &first, unreadable(&delivery["commit"])).await;

    let reason = Some("the lead stopped it".to_owned());
    let cancelled = StageOutcome::Cancelled {
        reason: reason.clone(),
    };
    h.backend.stop_delegated(&second, cancelled);
    let event = AetherEvent {
        seq: 13,
        at: archon_core::now(),
        agent: Some(second.clone()),
        task: None,
        parent: lead.aether_agent.clone(),
        run: None,
        kind: EventKind::TaskCancelled { reason },
    };
    let down = archon_core::error::ArchonError::Unavailable("aetherd restarting".into());
    h.backend.fail_next_message(down);
    let first_try = archon_daemon::pump::handle_fleet_event(&h.ctx, &event).await;
    assert!(
        first_try.is_err(),
        "the failed note is retried: {first_try:?}"
    );
    let told = asked_for_replacement(&h);
    assert!(
        told.iter().all(|n| !n.contains("INFRASTRUCTURE")),
        "{told:?}"
    );

    handle(&h, &event).await;
    let told = asked_for_replacement(&h);
    assert!(
        told.iter().any(|n| n.contains("INFRASTRUCTURE")),
        "the replay tells the lead: {told:?}"
    );
}
