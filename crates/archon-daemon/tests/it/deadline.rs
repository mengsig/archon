//! A stage at its deadline: Aether's stop wakes the same agent once with a
//! short extension to commit and report, and the sweep warns it beforehand.

use crate::common;

use archon_aether::AetherEvent;
use archon_aether::events::EventKind;
use archon_core::Timestamp;
use archon_core::error::ArchonError;
use archon_core::notify::NotificationKind;
use archon_core::ports::TreePulse;
use archon_core::queue::QueueState;
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::{dispatcher, executor, pump};
use common::Harness;

/// Aether's `agent.failed` for `stage`'s agent, stamped `at`.
fn agent_failed(stage: &StageRun, at: Timestamp) -> AetherEvent {
    AetherEvent {
        seq: 1,
        at,
        agent: stage.aether_agent.clone(),
        task: None,
        parent: None,
        run: None,
        kind: EventKind::AgentFailed {
            error: format!("deadline of {}", at.to_rfc3339()),
        },
    }
}

/// Aether stops `stage`'s agent at its deadline, holding it as failed so a
/// wake revives it when `wakeable`.
pub(crate) async fn stop_at_deadline(h: &Harness, stage: &StageRun, wakeable: bool) {
    let deadline = archon_core::now();
    assert!(
        deadline > stage.started_at,
        "the deadline follows the start"
    );
    common::set_deadline(h, stage, deadline).await;
    let agent = stage.aether_agent.as_ref().expect("an agent");
    if wakeable {
        h.backend.fail_agent(agent);
    }
    pump::handle_fleet_event(&h.ctx, &agent_failed(stage, deadline))
        .await
        .expect("handled");
    h.dispatch().await;
}

/// Run one item, with a deadline a day off, up to its first stage's agent
/// stopped at its deadline and woken.
pub(crate) async fn woken_at_deadline(h: &Harness) -> (StageRun, StageRun) {
    let mut request = common::enqueue_request(
        common::REPO_NAME,
        common::PIPELINE,
        "ran out of time",
        common::plan(),
    );
    request.deadline = Some(archon_core::now() + chrono::Duration::days(1));
    h.cli(archon_core::protocol::Request::Enqueue(request))
        .await
        .expect("enqueued");
    h.dispatch().await;
    let first = h.running().await.remove(0);
    stop_at_deadline(h, &first, true).await;
    let woken = h.running().await.remove(0);
    (first, woken)
}

#[tokio::test]
async fn an_agent_stopped_at_its_deadline_is_woken_once_to_commit_and_report() {
    let h = Harness::new().await;
    let (first, woken) = woken_at_deadline(&h).await;
    let agent = first.aether_agent.clone().expect("an agent");

    assert_eq!(h.backend.woken(), std::slice::from_ref(&agent));
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent");
    assert_ne!(woken.id, first.id);
    assert_eq!(
        (woken.attempt, woken.aether_agent.as_ref()),
        (1, Some(&agent))
    );
    let stages = h.ctx.store.lock().await.stage_runs(&first.run).unwrap();
    let timed_out = stages.iter().find(|s| s.id == first.id).unwrap();
    assert_eq!(timed_out.state, StageState::TimedOut);
    let told = h.backend.resumed_with(&woken);
    assert!(told.contains("commit what works now"), "{told}");
    assert!(told.contains("Archon now stops you"), "{told}");
    let until = common::stored_deadline(&h, &woken)
        .await
        .expect("a deadline");
    let extension = until - woken.started_at;
    assert_eq!(
        extension,
        chrono::Duration::minutes(10),
        "a short extension"
    );
    let notices = h.notices(NotificationKind::Progress).await;
    assert!(
        notices.iter().any(|n| n.contains("hit its deadline")),
        "{notices:?}"
    );

    let done = StageOutcome::Completed {
        summary: "committed what works".into(),
        structured: None,
    };
    h.backend.answer(&agent, done);
    executor::turn_ended(&h.ctx, &agent)
        .await
        .expect("turn end");
    h.dispatch().await;
    let settled = h.ctx.store.lock().await.stage_run(&woken.id).unwrap();
    assert_eq!(settled.state, StageState::Completed);
}

/// The woken agent stopped at its own short deadline times out for good.
#[tokio::test]
async fn a_woken_agent_stopped_at_its_deadline_again_times_out() {
    let h = Harness::new().await;
    let (_, woken) = woken_at_deadline(&h).await;
    stop_at_deadline(&h, &woken, true).await;

    let settled = h.ctx.store.lock().await.stage_run(&woken.id).unwrap();
    assert_eq!(settled.state, StageState::TimedOut);
    assert!(h.running().await.is_empty(), "no third run");
    assert_eq!(h.backend.woken().len(), 1, "woken once");
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent");
    let item = h.ctx.store.lock().await.run(&woken.run).unwrap().item;
    assert!(matches!(h.state(&item).await, QueueState::Failed { .. }));
}

/// Any failure of the woken run is final: no infrastructure retry gives it
/// a whole stage's time again.
#[tokio::test]
async fn a_woken_agent_that_fails_is_not_retried() {
    let h = Harness::new().await;
    let (_, woken) = woken_at_deadline(&h).await;
    h.settle_running(|_| StageOutcome::Failed {
        error: "engine died".into(),
        infra: true,
    })
    .await;
    h.dispatch().await;

    let settled = h.ctx.store.lock().await.stage_run(&woken.id).unwrap();
    assert!(matches!(settled.state, StageState::Failed { .. }));
    assert!(h.running().await.is_empty(), "no retry");
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent");
}

/// An agent Aether cannot wake leaves its stage timed out: a fresh agent
/// with a few minutes could not finish the work either.
#[tokio::test]
async fn a_refused_deadline_wake_times_out_without_a_fresh_agent() {
    let h = Harness::new().await;
    let item = h.enqueue("ran out of time, gone").await;
    h.dispatch().await;
    let first = h.running().await.remove(0);
    stop_at_deadline(&h, &first, false).await;

    assert!(h.backend.woken().is_empty());
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent");
    assert!(h.running().await.is_empty());
    let stages = h.stages(&item.id).await;
    assert!(
        stages.iter().all(|s| s.state == StageState::TimedOut),
        "{stages:?}"
    );
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
}

/// A deadline wake is a stage attempt on the stage's model: a pin the catalog
/// retired wakes nothing and times out, and the fleet event is handled.
#[tokio::test]
async fn a_retired_pin_is_not_woken_at_its_deadline_and_holds_no_fleet_event() {
    const HAIKU: &str = "claude-code/claude-haiku-5-5";
    let h = Harness::new().await;
    let mut plan = common::plan();
    let pin = common::choice(HAIKU, archon_core::model::Effort::Medium);
    plan.0.insert("implement".into(), vec![pin]);
    let item = h
        .enqueue_with("retired at its deadline", plan)
        .await
        .unwrap();
    h.dispatch().await;
    let first = h.running().await.remove(0);
    assert_eq!(first.choice.model.to_string(), HAIKU);
    let listed = common::catalog::default_models();
    let listed = listed.models().iter().map(|entry| entry.model.clone());
    let kept = listed.filter(|model| model.to_string() != HAIKU);
    common::catalog::answer(&h.catalog_server, &common::catalog::untiered(kept));
    let store = h.ctx.store.lock().await;
    store.invalidate_model_catalog("catalog changed".into());
    drop(store);
    stop_at_deadline(&h, &first, true).await;

    assert!(h.backend.woken().is_empty(), "a retired pin is not woken");
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent");
    let stages = h.stages(&item.id).await;
    assert!(
        stages.iter().all(|s| s.state == StageState::TimedOut),
        "{stages:?}"
    );
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
}

/// A deadline wake through a catalog outage waits for the catalog, then wakes
/// the same agent with its full extension: the outage never times it out.
#[tokio::test]
async fn a_deadline_wake_through_a_catalog_outage_wakes_once_the_catalog_answers() {
    let h = Harness::new().await;
    let item = h.enqueue("ran out of time in an outage").await;
    h.dispatch().await;
    let first = h.running().await.remove(0);
    let agent = first.aether_agent.clone().expect("an agent");
    crate::refresh::catalog_outage(&h).await;
    stop_at_deadline(&h, &first, true).await;

    assert!(h.backend.woken().is_empty(), "no wake without a catalog");
    assert!(h.state(&item.id).await.is_active(), "the item waits");
    let waiting = h.live_stages().await.remove(0);
    assert_eq!(waiting.state, StageState::Spawning, "a reserved wake");
    let told_before = archon_core::now() - chrono::Duration::minutes(5);
    common::set_deadline(&h, &waiting, told_before).await;

    crate::refresh::catalog_back(&h);
    h.dispatch().await;
    assert_eq!(h.backend.woken(), [agent], "its own agent is woken");
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent");
    let woken = h.ctx.store.lock().await.stage_run(&waiting.id).unwrap();
    assert_eq!(woken.state, StageState::Running);
    let until = common::stored_deadline(&h, &woken)
        .await
        .expect("a deadline");
    let left = until - archon_core::now();
    assert!(
        left > chrono::Duration::minutes(9),
        "a full extension: {left}"
    );
    let told = h.backend.resumed_with(&woken);
    let at = until.format("%Y-%m-%d %H:%M UTC").to_string();
    assert!(
        told.contains(&at),
        "told the restarted deadline {at}: {told}"
    );
}

/// The first stage's agent, running and steered alone onto `model`; its plan
/// keeps `common::MODEL`.
pub(crate) async fn steered_alone(h: &Harness, model: &str) -> StageRun {
    use archon_core::model::Effort;
    h.enqueue("runs beside its plan's model").await;
    h.dispatch().await;
    let first = h.running().await.remove(0);
    assert_eq!(first.choice.model.to_string(), common::MODEL);
    let store = h.ctx.store.lock().await;
    let steered = common::choice(model, Effort::Medium);
    let at = archon_core::now();
    store
        .record_model_segment(&first.id, "steered", &steered, at, false)
        .unwrap();
    let first = store.stage_run(&first.id).unwrap();
    assert_eq!(first.current_choice().model.to_string(), model);
    first
}

/// A deadline wake records the model its stopped agent runs, never the plan's.
#[tokio::test]
async fn a_deadline_wake_records_the_stopped_agent_s_model() {
    let h = Harness::new().await;
    let first = steered_alone(&h, common::REVIEW_MODEL).await;
    stop_at_deadline(&h, &first, true).await;

    let agent = first.aether_agent.clone().expect("an agent");
    assert_eq!(h.backend.woken(), [agent], "its agent is woken");
    let woken = h.running().await.remove(0);
    assert_ne!(woken.id, first.id);
    let recorded = woken.choice.model.to_string();
    assert_eq!(
        recorded,
        common::REVIEW_MODEL,
        "recorded on the agent's model"
    );
}

/// A deadline wake checks the model its stopped agent runs: one the catalog
/// does not list is not woken, though the plan's model is listed.
#[tokio::test]
async fn a_deadline_wake_of_an_agent_on_an_unlisted_model_times_out() {
    let h = Harness::new().await;
    let first = steered_alone(&h, "codex/unlisted").await;
    stop_at_deadline(&h, &first, true).await;

    assert!(
        h.backend.woken().is_empty(),
        "an unlisted model is not woken"
    );
    let stages = h.ctx.store.lock().await.stage_runs(&first.run).unwrap();
    assert!(
        stages.iter().all(|s| s.state == StageState::TimedOut),
        "{stages:?}"
    );
}

/// A wake resumes its agent and sends no delegation policy: a named reviewer
/// the catalog no longer lists never stops the wake of a listed lead.
#[tokio::test]
async fn a_deadline_wake_goes_on_though_its_named_reviewer_left_the_catalog() {
    use archon_core::model::{Effort, ModelPlan};
    let h = Harness::new().await;
    common::delivery::add_origin(&h);
    let lead_choice = common::choice(common::MODEL, Effort::Medium);
    let reviewer = common::choice(common::REVIEW_MODEL, Effort::Medium);
    let plan = ModelPlan(
        [
            ("build".to_owned(), vec![lead_choice]),
            ("build.review".to_owned(), vec![reviewer.clone()]),
        ]
        .into(),
    );
    h.enqueue_in("adaptive", "a reviewed change", plan)
        .await
        .unwrap();
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    let sent = h.backend.requests()[0].clone();
    let bounds = sent.delegation_policy.expect("a delegating lead");
    assert!(bounds.exempt_models.contains(&reviewer.model), "{bounds:?}");
    let catalog = common::catalog::default_models();
    let listed = catalog.models().iter().map(|m| m.model.clone());
    let without_reviewer: Vec<_> = listed.filter(|model| *model != reviewer.model).collect();
    h.set_catalog(common::catalog::untiered(without_reviewer))
        .await;

    stop_at_deadline(&h, &lead, true).await;
    let agent = lead.aether_agent.clone().expect("an agent");
    assert_eq!(h.backend.woken(), [agent], "the listed lead is woken");
}

async fn sweep(h: &Harness) {
    dispatcher::dispatch_once(&h.ctx)
        .await
        .expect("dispatch pass");
}

fn warnings(h: &Harness, stage: &StageRun) -> Vec<String> {
    let key = format!("{}:deadline-warning", stage.id);
    assert!(
        h.backend
            .relayed()
            .iter()
            .all(|(_, text)| !text.contains("deadline")),
        "a warning is Archon's note, never labelled the operator's"
    );
    let calls = h.backend.message_calls();
    calls.into_iter().filter(|k| *k == key).collect()
}

/// The sweep warns a stage's agent once, with a fifth of its time left.
#[tokio::test]
async fn a_running_stage_is_warned_once_as_its_deadline_nears() {
    let h = Harness::new().await;
    h.enqueue("long work").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let agent = stage.aether_agent.clone().expect("an agent");
    common::set_deadline(&h, &stage, archon_core::now() + chrono::Duration::days(1)).await;
    sweep(&h).await;
    assert!(warnings(&h, &stage).is_empty(), "not yet");

    common::set_deadline(
        &h,
        &stage,
        archon_core::now() + chrono::Duration::minutes(1),
    )
    .await;
    sweep(&h).await;
    sweep(&h).await;
    assert_eq!(warnings(&h, &stage).len(), 1, "warned once");
    let messages = h.backend.messages();
    let (to, text) = messages
        .iter()
        .find(|(_, text)| text.contains("stage deadline"))
        .expect("a warning");
    assert_eq!(to, &agent);
    assert!(text.contains("commit what works"), "{text}");
}

/// A warning Aether did not answer is sent again by the next sweep.
#[tokio::test]
async fn an_unanswered_deadline_warning_is_sent_again() {
    let h = Harness::new().await;
    h.enqueue("long work, flaky link").await;
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    common::set_deadline(
        &h,
        &stage,
        archon_core::now() + chrono::Duration::minutes(1),
    )
    .await;
    h.backend
        .fail_next_message(ArchonError::Unavailable("aether: link down".into()));
    sweep(&h).await;
    sweep(&h).await;
    sweep(&h).await;

    assert_eq!(warnings(&h, &stage).len(), 2, "tried, then sent once");
    let delivered = h.backend.messages();
    let warned = delivered
        .iter()
        .filter(|(_, t)| t.contains("stage deadline"));
    assert_eq!(warned.count(), 1);
}

/// Aether's `agent.created` for `child`, delegated by `stage`'s lead.
fn child_created(stage: &StageRun, child: &archon_core::aether_ids::AetherAgentId) -> AetherEvent {
    AetherEvent {
        seq: 2,
        at: archon_core::now(),
        agent: Some(child.clone()),
        task: None,
        parent: stage.aether_agent.clone(),
        run: None,
        kind: EventKind::AgentCreated {
            model: common::REVIEW_MODEL.parse().expect("model"),
            name: "reviewer".into(),
        },
    }
}

/// Run one item with a deadline to its first stage and move the stage's
/// deadline later, as a held stage's is: the stage, the deadline it had and
/// the one it has now. Only an item's deadline gives a stage one.
async fn extended(h: &Harness) -> (StageRun, Timestamp, Timestamp) {
    let mut request = common::enqueue_request(
        common::REPO_NAME,
        common::PIPELINE,
        "needs more time",
        common::plan(),
    );
    request.deadline = Some(archon_core::now() + chrono::Duration::days(1));
    h.cli(archon_core::protocol::Request::Enqueue(request))
        .await
        .expect("enqueued");
    h.dispatch().await;
    let stage = h.running().await.remove(0);
    let item = common::stored_deadline(h, &stage)
        .await
        .expect("a deadline");
    let old = item - chrono::Duration::hours(2);
    let later = item - chrono::Duration::hours(1);
    assert!(archon_core::now() < old && old < later && later < item);
    common::set_deadline(h, &stage, old).await;
    common::set_deadline(h, &stage, later).await;
    (stage, old, later)
}

#[tokio::test]
async fn a_child_created_after_an_extension_gets_the_new_deadline() {
    let h = Harness::new().await;
    let _aether = common::connect_aether_for_delegations(&h).await;
    let (stage, old, later) = extended(&h).await;
    let lead = stage.aether_agent.clone().expect("a lead");
    let child = h.backend.delegate(&lead, common::REVIEW_MODEL);
    // Aether copied the lead's row as it stood before the move landed.
    h.backend.limit_delegated(&child, old);
    pump::handle_fleet_event(&h.ctx, &child_created(&stage, &child))
        .await
        .expect("handled");
    let raised: Vec<_> = h
        .backend
        .updates()
        .into_iter()
        .filter(|(agent, _)| *agent == child)
        .map(|(_, update)| update.deadline)
        .collect();
    assert_eq!(raised, [Some(later)], "the child gets the stage's deadline");
}

/// A child that delegated before its creation was handled passed the old
/// deadline on; handling the child raises the grandchild too.
#[tokio::test]
async fn a_grandchild_delegated_before_its_parent_was_handled_gets_the_new_deadline() {
    let h = Harness::new().await;
    let _aether = common::connect_aether_for_delegations(&h).await;
    let (stage, old, later) = extended(&h).await;
    let lead = stage.aether_agent.clone().expect("a lead");
    let child = h.backend.delegate(&lead, common::REVIEW_MODEL);
    h.backend.limit_delegated(&child, old);
    let grandchild = h.backend.delegate(&child, common::REVIEW_MODEL);
    h.backend.limit_delegated(&grandchild, old);
    pump::handle_fleet_event(&h.ctx, &child_created(&stage, &child))
        .await
        .expect("handled");
    let updates = h.backend.updates();
    for agent in [&child, &grandchild] {
        let raised: Vec<_> = (updates.iter())
            .filter(|(to, _)| to == agent)
            .map(|(_, update)| update.deadline)
            .collect();
        assert_eq!(raised, [Some(later)], "{agent} gets the stage's deadline");
    }
}

#[tokio::test]
async fn a_child_created_with_the_stage_deadline_or_none_is_left_alone() {
    let h = Harness::new().await;
    let _aether = common::connect_aether_for_delegations(&h).await;
    let (stage, _, later) = extended(&h).await;
    let lead = stage.aether_agent.clone().expect("a lead");
    let current = h.backend.delegate(&lead, common::REVIEW_MODEL);
    h.backend.limit_delegated(&current, later);
    let unlimited = h.backend.delegate(&lead, common::REVIEW_MODEL);
    for child in [&current, &unlimited] {
        pump::handle_fleet_event(&h.ctx, &child_created(&stage, child))
            .await
            .expect("handled");
    }
    let touched = h
        .backend
        .updates()
        .into_iter()
        .filter(|(agent, _)| *agent == current || *agent == unlimited);
    assert_eq!(touched.count(), 0, "no child's deadline is changed");
}

/// Aether's `agent.created` for `agent`, delegated by `parent`.
pub(crate) fn delegated_by(
    parent: &archon_core::aether_ids::AetherAgentId,
    agent: &archon_core::aether_ids::AetherAgentId,
) -> AetherEvent {
    AetherEvent {
        seq: 3,
        at: archon_core::now(),
        agent: Some(agent.clone()),
        task: None,
        parent: Some(parent.clone()),
        run: None,
        kind: EventKind::AgentCreated {
            model: common::REVIEW_MODEL.parse().expect("model"),
            name: "worker".into(),
        },
    }
}

/// The deadlines sent to `agent`, in order.
fn deadlines_sent(h: &Harness, agent: &archon_core::aether_ids::AetherAgentId) -> Vec<Timestamp> {
    let updates = h.backend.updates().into_iter();
    updates
        .filter(|(to, _)| to == agent)
        .filter_map(|(_, update)| update.deadline)
        .collect()
}

/// A grandchild created from its parent's row before that parent was raised
/// is raised on its own event, whose parent is no stage lead.
#[tokio::test]
async fn a_nested_child_created_after_an_extension_gets_the_new_deadline() {
    let h = Harness::new().await;
    let _aether = common::connect_aether_for_delegations(&h).await;
    let (stage, old, later) = extended(&h).await;
    let lead = stage.aether_agent.clone().expect("a lead");
    let child = h.backend.delegate(&lead, common::REVIEW_MODEL);
    h.backend.limit_delegated(&child, old);
    pump::handle_fleet_event(&h.ctx, &child_created(&stage, &child))
        .await
        .expect("handled");
    assert_eq!(deadlines_sent(&h, &child), [later]);
    // Delegated from the child's row as it stood before its raise landed.
    let grandchild = h.backend.delegate(&child, common::REVIEW_MODEL);
    h.backend.limit_delegated(&grandchild, old);
    pump::handle_fleet_event(&h.ctx, &delegated_by(&child, &grandchild))
        .await
        .expect("handled");
    assert_eq!(
        deadlines_sent(&h, &grandchild),
        [later],
        "the nested child is raised"
    );
}

#[tokio::test]
async fn a_sweep_retries_a_refused_child_cap_and_extends_its_held_lead() {
    let h = Harness::new().await;
    let _aether = common::connect_aether_for_delegations(&h).await;
    let (stage, _, later) = extended(&h).await;
    let item = later + chrono::Duration::hours(1);
    let lead = stage.aether_agent.as_ref().expect("a lead");
    let child = h.backend.delegate(lead, common::REVIEW_MODEL);
    h.backend.keep_live(&child);
    h.backend
        .limit_delegated(&child, item + chrono::Duration::minutes(5));
    h.backend
        .fail_next_update(ArchonError::Invalid("deadline update refused once".into()));
    let refusal = pump::handle_fleet_event(&h.ctx, &child_created(&stage, &child))
        .await
        .expect_err("the refusal remains visible");
    assert!(refusal.to_string().contains("refused once"), "{refusal}");
    assert!(h.kv(&format!("link_child_{child}")).await.is_some());
    assert!(h.kv(&format!("link_unchecked_{child}")).await.is_none());

    let key = format!("spawn_request:{}", stage.id);
    let raw = h.kv(&key).await.expect("a stored spawn");
    let pending: serde_json::Value = serde_json::from_str(&raw).expect("spawn JSON");
    assert_eq!(pending["deadline_cap_pending"], true);

    let soon = archon_core::now() + chrono::Duration::minutes(5);
    common::set_deadline(&h, &stage, soon).await;
    h.backend.set_pulse(
        lead,
        TreePulse {
            held: true,
            ..Default::default()
        },
    );
    sweep(&h).await;

    assert_eq!(deadlines_sent(&h, &child), [item]);
    let moved = common::stored_deadline(&h, &stage)
        .await
        .expect("a deadline");
    assert!(
        soon < moved && moved < item,
        "{soon} -> {moved}, cap {item}"
    );
    assert_eq!(deadlines_sent(&h, lead), [moved]);
    let raw = h.kv(&key).await.expect("a stored spawn");
    let repaired: serde_json::Value = serde_json::from_str(&raw).expect("spawn JSON");
    assert!(repaired["deadline_cap_pending"].is_null());
}

/// A refused wake's timed-out stage records the effort it ran at, and its
/// failure reaches the orchestrator as structural, naming that effort.
#[tokio::test]
async fn a_refused_deadline_wake_reports_the_effort_it_ran_at() {
    use archon_daemon::triggers::{self, TriggerEvent};

    let h = Harness::new().await;
    let item = h.enqueue("ran out of time, advised").await;
    h.dispatch().await;
    let first = h.running().await.remove(0);
    stop_at_deadline(&h, &first, false).await;

    let ran = h.backend.requests()[0].choice.clone();
    let stages = h.stages(&item.id).await;
    assert!(!stages.is_empty());
    for stage in &stages {
        assert_eq!(stage.state, StageState::TimedOut, "{stage:?}");
        assert_eq!(stage.choice, ran, "the record holds what ran: {stage:?}");
    }
    let held = triggers::held(&h.ctx).await.unwrap();
    let summary = held
        .iter()
        .find_map(|event| match event {
            TriggerEvent::ItemFinished {
                item: id, summary, ..
            } if id == &item.id => Some(summary.clone()),
            _ => None,
        })
        .expect("the failure is reported");
    assert!(summary.contains("Failure class: structural"), "{summary}");
    let step = format!("one effort step up from {} on {}", ran.effort, ran.model);
    assert!(summary.contains(&step), "{summary}");
}

/// An agent that fails on its engine's login at its deadline waits on that
/// engine like any refused login: no timeout, and none of the engine's words shown.
#[tokio::test]
async fn a_login_failure_at_the_deadline_holds_its_engine_instead_of_timing_out() {
    let h = Harness::new().await;
    h.enqueue("logged out at its deadline").await;
    h.dispatch().await;
    let first = h.running().await.remove(0);
    let deadline = archon_core::now();
    common::set_deadline(&h, &first, deadline).await;
    let engine = first.current_choice().model.provider.clone();
    h.backend.log_out(&engine, "not logged in");
    let error = "model error from claude-code/opus: Failed to authenticate. token=sk-ant-x9";
    let event = AetherEvent {
        kind: EventKind::AgentFailed {
            error: error.into(),
        },
        ..agent_failed(&first, deadline)
    };
    pump::handle_fleet_event(&h.ctx, &event)
        .await
        .expect("handled");
    h.dispatch().await;

    assert!(h.ctx.engines.is_held(&engine), "the engine is held");
    let stages = h.ctx.store.lock().await.stage_runs(&first.run).unwrap();
    let ended = stages.iter().find(|s| s.id == first.id).unwrap();
    assert_ne!(ended.state, StageState::TimedOut, "no timeout");
    let notices = h.notices(NotificationKind::Progress).await;
    assert!(
        notices.iter().any(|n| n.contains("no retry spent")),
        "{notices:?}"
    );
    let blockers = h.notices(NotificationKind::Blocker).await;
    let shown = notices.iter().chain(&blockers);
    assert!(
        shown.into_iter().all(|n| !n.contains("sk-ant")),
        "{notices:?}"
    );
}

/// An agent's own words about a login, at its deadline, are no engine's
/// refused login: the stage times out and no engine is held.
#[tokio::test]
async fn an_agents_own_login_words_at_the_deadline_still_time_it_out() {
    for error in [
        "tests: Failed to authenticate",
        "credentials fixture missing",
    ] {
        let h = Harness::new().await;
        h.enqueue("its tests fail to authenticate").await;
        h.dispatch().await;
        let first = h.running().await.remove(0);
        let deadline = archon_core::now();
        common::set_deadline(&h, &first, deadline).await;
        let event = AetherEvent {
            kind: EventKind::AgentFailed {
                error: error.into(),
            },
            ..agent_failed(&first, deadline)
        };
        pump::handle_fleet_event(&h.ctx, &event)
            .await
            .expect("handled");
        h.dispatch().await;

        let engine = &first.current_choice().model.provider;
        assert!(!h.ctx.engines.is_held(engine), "{error}: no engine held");
        let ended = h.ctx.store.lock().await.stage_run(&first.id).unwrap();
        assert_eq!(ended.state, StageState::TimedOut, "{error}");
    }
}
