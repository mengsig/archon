//! A child's admission and its owed brief are one write: archond stopping
//! after the policy admitted a child, once its event expired, loses neither.

use archon_core::id::{PipelineRunId, QueueItemId, StageRunId};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{PipelineRun, RunState, StageRun, StageState};

use super::*;

fn agent(n: u32) -> AetherAgentId {
    AetherAgentId::parse(&format!("agt_{n:026}")).unwrap()
}

/// A store holding a running run whose running stage's lead is `lead`.
fn running_lead(lead: &AetherAgentId) -> (Store, PipelineRunId) {
    let mut store = Store::open_in_memory().unwrap();
    let now = archon_core::now();
    let item = QueueItem {
        intent: None,
        onto: None,
        id: QueueItemId::new(),
        repo: None,
        pipeline: "ask".into(),
        title: "admitted".into(),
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
    let item = store
        .transition_item(&item.id, QueueState::Dispatching, now)
        .unwrap();
    let run = PipelineRun {
        id: PipelineRunId::new(),
        item: item.id.clone(),
        pipeline: item.pipeline.clone(),
        shipped: false,
        aether_run: None,
        workspace: "/wt/x".into(),
        team_root: None,
        branch: "archon/x".into(),
        state: RunState::Running {
            stage_id: "implement".into(),
            attempt: 1,
        },
        cost_usd: 0.0,
        started_at: now,
        finished_at: None,
    };
    store.insert_run(&run).unwrap();
    store.upsert_stage_run(&stage_of(&run.id, lead)).unwrap();
    (store, run.id)
}

fn stage_of(run: &PipelineRunId, lead: &AetherAgentId) -> StageRun {
    StageRun {
        only_reviews: None,
        id: StageRunId::new(),
        run: run.clone(),
        stage_id: "implement".into(),
        kind: None,
        attempt: 1,
        fan_index: 0,
        choice: ModelChoice {
            model: "claude-code/opus".parse().unwrap(),
            effort: Effort::High,
            tier: None,
        },
        model_segments: Vec::new(),
        infrastructure_failure: false,
        record_repair: None,
        host_context: Default::default(),
        aether_agent: Some(lead.clone()),
        aether_task: None,
        state: StageState::Running,
        verdict: None,
        verdict_note: None,
        sizing: Default::default(),
        restatement: None,
        summary: None,
        structured: None,
        cost_usd: 0.0,
        started_at: archon_core::now(),
        finished_at: None,
    }
}

#[test]
fn an_admitted_childs_brief_is_owed_in_the_admission_write() {
    let lead = agent(1);
    let (mut store, run) = running_lead(&lead);
    let (child, stray, outside) = (agent(2), agent(3), agent(4));
    for watched in [&child, &stray] {
        store.kv_set(&child_key(watched), "null").unwrap();
        store.kv_set(&unchecked_key(watched), "1").unwrap();
    }
    commit_admission(&mut store, (&child, &lead), 3).unwrap();
    // archond stops here, before the child's event is handled any further.
    assert_eq!(
        brief_admission(&store, &child).unwrap(),
        BriefAdmission::Admitted
    );
    let pending = store
        .kv_prefix(&format!("child_brief_pending/{run}/{lead}/"))
        .unwrap();
    let keys: Vec<String> = pending.into_iter().map(|(key, _)| key).collect();
    assert_eq!(
        keys,
        vec![format!("child_brief_pending/{run}/{lead}/{child}")]
    );
    // A child of an agent in no run is admitted with no brief owed.
    commit_admission(&mut store, (&stray, &outside), 3).unwrap();
    assert_eq!(
        brief_admission(&store, &stray).unwrap(),
        BriefAdmission::Admitted
    );
    let all = store.kv_prefix("child_brief_pending/").unwrap();
    assert_eq!(all.len(), 1, "only the run's child is owed its brief");
}
