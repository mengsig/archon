//! Which stage runs a lead's review carries from, read from stored rows.

use archon_core::id::QueueItemId;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{RunState, StageState};
use archon_queue::Store;

use super::tests::attempt;
use super::*;

/// A store holding one item and its live run.
fn running_run() -> (Store, PipelineRun) {
    let mut store = Store::open_in_memory().unwrap();
    let now = archon_core::now();
    let item = QueueItem {
        scope: Default::default(),
        intent: None,
        onto: None,
        id: QueueItemId::new(),
        repo: None,
        pipeline: "strict".into(),
        title: "a change".into(),
        brief: "brief".into(),
        priority: Default::default(),
        dependencies: vec![],
        tags: vec![],
        model_plan: Default::default(),
        model_reasons: None,
        budget_usd: None,
        autonomy: Default::default(),
        origin: None,
        stage_timeouts: Default::default(),
        deadline: None,
        supersedes: None,
        fresh_retries: 0,
        routed_provider: None,
        provider_switch: None,
        initiative: None,
        risk: None,
        state: QueueState::Queued,
        created_at: now,
        updated_at: now,
    };
    let item = store.insert_item(&item, None).unwrap();
    let dispatching = QueueState::Dispatching;
    store.transition_item(&item.id, dispatching, now).unwrap();
    let run = PipelineRun {
        id: archon_core::id::PipelineRunId::new(),
        item: item.id.clone(),
        pipeline: item.pipeline.clone(),
        shipped: false,
        aether_run: None,
        workspace: "/wt/x".into(),
        team_root: None,
        branch: "archon/x".into(),
        state: RunState::Running {
            stage_id: "build".into(),
            attempt: 1,
        },
        cost_usd: 0.0,
        started_at: now,
        finished_at: None,
    };
    store.insert_run(&run).unwrap();
    (store, run)
}

/// Stage runs of one run that all started at the same instant: a cold lead carries from
/// the settled runs before its own, oldest first, and from neither itself nor a later one.
#[test]
fn predecessors_tied_on_their_start_are_selected_in_order() {
    let (mut store, run) = running_run();
    let at = run.started_at;
    let ended = |n: u32, agent: &str| {
        let mut stage = attempt(&run.id, n, agent);
        stage.started_at = at;
        stage.finished_at = Some(at);
        stage.state = StageState::Failed {
            error: "ended early".into(),
        };
        stage
    };
    // Created out of order: only attempt, then creation, says which came first.
    let later = ended(3, "agt_d");
    let first = ended(1, "agt_a");
    let replaced = ended(1, "agt_f");
    let before = ended(2, "agt_b");
    let mut current = attempt(&run.id, 2, "agt_c");
    current.started_at = at;
    let after = ended(2, "agt_e");
    assert!(before.id < current.id && current.id < after.id);
    for stage in [&later, &after, &current, &replaced, &before, &first] {
        store.upsert_stage_run(stage).unwrap();
    }

    let lead = current.aether_agent.clone().expect("the cold lead");
    let carried_from = earlier_stages(&store, &run, &current, &lead).unwrap();
    let ids: Vec<_> = carried_from.iter().map(|stage| &stage.id).collect();
    assert_eq!(
        ids,
        [&first.id, &replaced.id, &before.id],
        "every tied predecessor, oldest first"
    );
    let excluded = [&current.id, &after.id, &later.id];
    assert!(
        ids.iter().all(|id| !excluded.contains(id)),
        "neither itself nor a later run"
    );
}
