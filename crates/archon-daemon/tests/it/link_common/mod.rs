//! A `DaemonContext` wired to the fake aetherd, plus store fixtures, for the
//! daemon-link tests.

#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::common::fake_ops;
use archon_aether::client::Endpoint;
use archon_aether::fake::FakeAether;
use archon_aether::{AetherBackend, AetherClient, AetherLink};
use archon_core::aether_ids::{AetherAgentId, AetherRunId, AetherTaskId};
use archon_core::config::Config;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId, RepoId, StageRunId};
use archon_core::model::{Effort, ModelChoice, ModelPlan};
use archon_core::notify::{FeedEntry, NotificationKind};
use archon_core::ports::{NetworkPolicy, SpawnRequest};
use archon_core::protocol::{ClientKind, Reply, Request};
use archon_core::queue::{Priority, QueueItem, QueueState};
use archon_core::repo::{Repo, ShipMode};
use archon_core::run::{PipelineRun, RunState, StageRun, StageState};
use archon_daemon::WorkerPolicy;
use archon_daemon::context::{DaemonContext, DaemonPaths};
use archon_daemon::disk::DiskWatch;
use archon_daemon::executor::RunTable;
use archon_daemon::feed::SeenEvents;
use archon_daemon::handlers;
use archon_daemon::pump::AetherStarter;
use archon_daemon::supervisor::{Backoff, Supervisor};
use archon_daemon::triggers::{self, TriggerEvent, TriggerQueue};
use archon_lavish::Lavish;
use archon_queue::Store;
use tempfile::TempDir;
use tokio::sync::{Mutex, Notify, broadcast};
use tokio::task::JoinHandle;

pub mod turn;

pub const WAIT: Duration = Duration::from_secs(5);

/// The daemon's worker policy with restarts quick enough for a test to see.
pub const WORKERS: WorkerPolicy = WorkerPolicy {
    first: Duration::from_millis(50),
    longest: Duration::from_millis(400),
    healthy_for: Duration::from_secs(300),
    give_up_after: 12,
    tell_at: 3,
};

/// The link workers as archond supervises them, following `endpoint`.
pub fn spawn_link(
    harness: &Harness,
    endpoint: Endpoint,
    starter: Option<Arc<dyn AetherStarter>>,
) -> JoinHandle<Result<(), ArchonError>> {
    let ctx = harness.ctx.clone();
    tokio::spawn(archon_daemon::run_link_workers(
        ctx, endpoint, starter, WORKERS,
    ))
}

pub struct Harness {
    pub dir: TempDir,
    pub fake: FakeAether,
    pub ctx: Arc<DaemonContext>,
    /// Held trigger events already returned by `drain_triggers`.
    drained: usize,
}

impl Drop for Harness {
    fn drop(&mut self) {
        crate::common::open_mirrors_for_removal(&self.ctx);
    }
}

impl Harness {
    pub async fn new() -> Self {
        Self::with(Config::default(), None).await
    }

    /// A fresh in-memory store and a fake aetherd, not yet connected.
    pub async fn with(config: Config, lavish: Option<Lavish>) -> Self {
        let config = crate::common::without_host_docker(config);
        let dir = tempfile::tempdir().expect("temp dir");
        let fake = FakeAether::start(&dir.path().join("aetherd.sock"))
            .await
            .expect("fake aetherd binds");
        crate::common::catalog::answer(&fake, &crate::common::catalog::default_models());
        fake.set_default("trigger", archon_aether::fake::Scripted::ok());
        let link = Arc::new(AetherLink::new());
        let backend = Arc::new(AetherBackend::new(link.clone(), config.models.policy()));
        let dispatch = Arc::new(Notify::new());
        let design = Arc::new(archon_daemon::design::DesignService::new(
            &config.design,
            dir.path().join("data"),
        ));
        let ctx = DaemonContext {
            design,
            storage: Default::default(),
            status_probes: Default::default(),
            quota: Default::default(),
            push: Default::default(),
            activity: Default::default(),
            paths: paths(dir.path()),
            config,
            store: Mutex::new(Store::open_in_memory().expect("in-memory store")),
            readers: Default::default(),
            tracked: Default::default(),
            aether: link,
            backend,
            feed: broadcast::channel(256).0,
            changes: Default::default(),
            dispatch: dispatch.clone(),
            coordination: Default::default(),
            runs: Mutex::new(RunTable::default()),
            seen: Mutex::new(SeenEvents::default()),
            conversation: tokio::sync::watch::Sender::new(0),
            answering: Mutex::new(()),
            authority_changes: Mutex::new(()),
            learning_memory: Mutex::new(()),
            memory_curation: Mutex::new(()),
            memory_feedback_ready: Notify::new(),
            report_files: Arc::new(Mutex::new(())),
            supervisor: Supervisor::default(),
            github: archon_daemon::github::GithubState::default(),
            triggers: TriggerQueue::default(),
            mirrors: archon_daemon::mirror::MirrorQueue::default(),
            spawn_recorded: Notify::new(),
            operator_settings: Default::default(),
            lavish,
            started_at: archon_core::now(),
            disk: DiskWatch::new(Arc::new(|_: &Path| Ok(u64::MAX)), Duration::ZERO),
            host: archon_daemon::host_load::HostWatch::system(),
            engines: archon_daemon::engine_login::EngineLoginWatch::system(),
            standby: OnceLock::new(),
            recovery: Default::default(),
            gc: Mutex::new(None),
            collecting: archon_daemon::gc::Collecting::new(dispatch),
            ops: Arc::new(fake_ops::FakeOps::default()).ops_state(),
            remote: archon_remote::Remote::open(Default::default(), dir.path(), "test")
                .expect("remote state"),
        };
        Self {
            dir,
            fake,
            ctx: crate::common::bound(ctx),
            drained: 0,
        }
    }

    /// Connect to the fake and install the client, as the pump does.
    pub async fn connect(&self) -> Arc<AetherClient> {
        let client = AetherClient::connect(&self.fake.endpoint())
            .await
            .expect("connects to the fake");
        let client = Arc::new(client);
        self.ctx.aether.replace(Some(client.clone())).unwrap();
        client
    }

    pub async fn feed(&self) -> Vec<FeedEntry> {
        let store = self.ctx.store.lock().await;
        let items = store.feed_after(0, 10_000).unwrap();
        items.into_iter().map(|item| item.entry).collect()
    }

    pub async fn system_notes(&self) -> Vec<String> {
        let feed = self.feed().await;
        feed.into_iter()
            .filter_map(|entry| match entry {
                FeedEntry::System { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    pub async fn notifications(&self, kind: NotificationKind) -> Vec<String> {
        let feed = self.feed().await;
        feed.into_iter()
            .filter_map(|entry| match entry {
                FeedEntry::Notification(n) if n.kind == kind => Some(n.text),
                _ => None,
            })
            .collect()
    }

    pub async fn orchestrator_replies(&self) -> Vec<String> {
        let feed = self.feed().await;
        feed.into_iter()
            .filter_map(|entry| match entry {
                FeedEntry::Orchestrator { text } => Some(text),
                _ => None,
            })
            .collect()
    }

    pub async fn kv(&self, key: &str) -> Option<String> {
        let store = self.ctx.store.lock().await;
        store.kv_get(key).unwrap().filter(|v| !v.is_empty())
    }

    pub async fn set_kv(&self, key: &str, value: &str) {
        self.ctx.store.lock().await.kv_set(key, value).unwrap();
    }

    /// `request` as `archon mcp` forwards it for `caller`, the agent Aether
    /// names as the one making the call.
    pub async fn mcp_as(&self, caller: &str, request: Request) -> Result<Reply, ArchonError> {
        let request = Request::ForAgent {
            caller: agent_id(caller),
            request: Box::new(request),
        };
        handlers::handle(&self.ctx, ClientKind::ArchonMcp, request).await
    }

    /// Move the orchestrator's last revival `secs` into the past, as if that
    /// much time had passed.
    pub async fn rewind_backoff(&self, secs: f64) {
        const BACKOFF_KEY: &str = "orchestrator_backoff";
        let raw = self.kv(BACKOFF_KEY).await.expect("a revival was recorded");
        let mut backoff: Backoff = serde_json::from_str(&raw).unwrap();
        let last = backoff.last.expect("a revival time");
        let millis = (secs * 1000.0) as i64;
        backoff.last = Some(last - chrono::TimeDelta::milliseconds(millis));
        let raw = serde_json::to_string(&backoff).unwrap();
        self.set_kv(BACKOFF_KEY, &raw).await;
    }

    /// News held for the orchestrator since the last drain, for a test that
    /// runs no delivery.
    pub async fn drain_triggers(&mut self) -> Vec<TriggerEvent> {
        let held = triggers::held(&self.ctx).await.unwrap();
        assert!(held.len() >= self.drained, "nothing delivers held news");
        let fresh = held[self.drained..].to_vec();
        self.drained = held.len();
        fresh
    }

    /// The next news event held for the orchestrator, waiting up to [`WAIT`].
    pub async fn next_trigger(&mut self) -> TriggerEvent {
        let drained = self.drained;
        self.eventually("a trigger is held", || async {
            triggers::held(&self.ctx).await.unwrap().len() > drained
        })
        .await;
        let event = triggers::held(&self.ctx).await.unwrap().remove(drained);
        self.drained += 1;
        event
    }

    /// Poll `check` until it holds or [`WAIT`] passes.
    pub async fn eventually<F, Fut>(&self, what: &str, mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = bool>,
    {
        let deadline = tokio::time::Instant::now() + WAIT;
        while !check().await {
            assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn paths(root: &Path) -> DaemonPaths {
    let data = root.join("data");
    DaemonPaths {
        socket: root.join("archond.sock"),
        store: data.join("archon.db"),
        worktrees: data.join("worktrees"),
        orchestrator_workspace: data.join("orchestrator"),
        scratch: data.join("scratch"),
        reports: data.join("reports"),
        logs: data.join("logs"),
        archon_bin: PathBuf::from("/usr/bin/archon"),
        data_dir: data,
    }
}

pub fn agent_id(raw: &str) -> AetherAgentId {
    AetherAgentId::parse(raw).expect("valid agent id")
}

/// A repository at `path` with one running item, its run and a running
/// stage for `agent`/`task`.
pub async fn running_stage(ctx: &DaemonContext, path: &Path, agent: &str, task: &str) -> StageRun {
    let mut store = ctx.store.lock().await;
    let run = running_run(&mut store, path);
    let mut stage = stage_run(&run.id, StageState::Running);
    stage.aether_agent = Some(agent_id(agent));
    stage.aether_task = Some(AetherTaskId::parse(task).expect("valid task id"));
    store.upsert_stage_run(&stage).unwrap();
    stage
}

/// Like `running_stage`, but still `spawning`: its pipeline run joined
/// Aether run `aether_run`, and its stored create is bound under `node`
/// (so it may be in Aether already), or unbound and never sent (`None`).
pub async fn spawning_stage(
    ctx: &DaemonContext,
    path: &Path,
    aether_run: &str,
    node: Option<&str>,
) -> StageRun {
    let mut store = ctx.store.lock().await;
    let mut run = running_run(&mut store, path);
    run.aether_run = Some(AetherRunId::parse(aether_run).expect("valid run id"));
    store.update_run(&run).unwrap();
    let stage = stage_run(&run.id, StageState::Spawning);
    let request = spawn_request(&stage, &run.workspace, node);
    let binding = if node.is_some() { "bound" } else { "pending" };
    let spawn = serde_json::json!({"request": request, "timeout_minutes": 30, "parent": binding});
    let key = format!("spawn_request:{}", stage.id);
    store.kv_set(&key, &spawn.to_string()).unwrap();
    store.upsert_stage_run(&stage).unwrap();
    stage
}

/// The create a test stage was sent, under `node` when it is bound.
fn spawn_request(stage: &StageRun, workspace: &Path, node: Option<&str>) -> SpawnRequest {
    SpawnRequest {
        references: Vec::new(),
        host_context: Default::default(),
        idempotency_key: stage.id.to_string(),
        role: "archon-stage:direct/implement".into(),
        name: "implement · link test item".into(),
        objective: "do it".into(),
        instructions: "contract".into(),
        choice: choice(),
        workspace: workspace.to_path_buf(),
        repository: Some("alpha".into()),
        repository_root: None,
        labels: Default::default(),
        hidden_tools: vec![],
        leaf: true,
        cost_budget_usd: None,
        aether_cost_budget: None,
        cost_billing: None,
        deadline: None,
        attach_run: None,
        parent: node.map(agent_id),
        network: node.map(|_| NetworkPolicy::Allowed),
        keep: false,
        delegation_policy: None,
        child_preamble: None,
    }
}

/// Store the create running stage `stage` was sent, under its `policy`.
pub async fn sent_policy(
    ctx: &DaemonContext,
    stage: &StageRun,
    policy: archon_core::delegation::WorkerPolicy,
) {
    let mut store = ctx.store.lock().await;
    let run = store.run(&stage.run).unwrap();
    let mut request = spawn_request(stage, &run.workspace, None);
    request.leaf = false;
    request.delegation_policy = Some(policy);
    let spawn = serde_json::json!({"request": request, "timeout_minutes": 30, "parent": "bound"});
    store
        .kv_set(&format!("spawn_request:{}", stage.id), &spawn.to_string())
        .unwrap();
}

/// `stage`'s spawn as it was stored: its contract `instructions` and the
/// effort contract recorded with it, absent as 1.6.3 stored none. One that
/// records a mode records the reviewers the item plans now, as 1.6.4 does.
pub async fn issued_spawn(
    ctx: &DaemonContext,
    stage: &StageRun,
    instructions: &str,
    mode: Option<&str>,
) {
    let mut store = ctx.store.lock().await;
    let run = store.run(&stage.run).unwrap();
    let mut request = spawn_request(stage, &run.workspace, None);
    request.instructions = instructions.to_owned();
    let mut spawn =
        serde_json::json!({"request": request, "timeout_minutes": 30, "parent": "bound"});
    if let Some(mode) = mode {
        let plan = store.item(&run.item).unwrap().model_plan;
        let named = plan.reviewer_choices().unwrap_or_default();
        spawn["effort_contract"] = serde_json::json!(mode);
        spawn["issued_reviewers"] = serde_json::json!(named);
    }
    store
        .kv_set(&format!("spawn_request:{}", stage.id), &spawn.to_string())
        .unwrap();
}

/// `stage`'s stored spawn with `field` set to `value`, as a later Archon wrote it.
pub async fn amend_spawn(
    ctx: &DaemonContext,
    stage: &StageRun,
    field: &str,
    value: serde_json::Value,
) {
    let mut store = ctx.store.lock().await;
    let key = format!("spawn_request:{}", stage.id);
    let raw = store.kv_get(&key).unwrap().expect("a stored spawn");
    let mut spawn: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(
        spawn.get("request").is_some(),
        "a stored spawn holds its request"
    );
    spawn[field] = value;
    store.kv_set(&key, &spawn.to_string()).unwrap();
}

/// `stage`'s stored spawn with its request's `field` set to `value`.
pub async fn amend_spawn_request(
    ctx: &DaemonContext,
    stage: &StageRun,
    field: &str,
    value: serde_json::Value,
) {
    let mut store = ctx.store.lock().await;
    let key = format!("spawn_request:{}", stage.id);
    let raw = store.kv_get(&key).unwrap().expect("a stored spawn");
    let mut spawn: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let request = spawn
        .get_mut("request")
        .expect("a stored spawn holds its request");
    assert!(request.is_object(), "a request is an object");
    request[field] = value;
    store.kv_set(&key, &spawn.to_string()).unwrap();
}

/// `earlier`'s agent kept for its next attempt: `earlier` failed, and the
/// running attempt that resumes the agent stored a spawn whose `resume`
/// holds it, rendered with `instructions` and recording no rule, as 1.6.3 did.
pub async fn resumed_stage(
    ctx: &DaemonContext,
    earlier: &StageRun,
    instructions: &str,
) -> StageRun {
    let agent = earlier
        .aether_agent
        .clone()
        .expect("a running stage holds its agent");
    let mut store = ctx.store.lock().await;
    let mut failed = earlier.clone();
    failed.state = StageState::Failed {
        error: "review asked for changes".into(),
    };
    failed.finished_at = Some(earlier.started_at + chrono::Duration::milliseconds(500));
    store.upsert_stage_run(&failed).unwrap();
    let mut later = stage_run(&earlier.run, StageState::Running);
    later.attempt = earlier.attempt + 1;
    later.started_at = earlier.started_at + chrono::Duration::seconds(1);
    later.aether_agent = Some(agent.clone());
    later.aether_task = earlier.aether_task.clone();
    store.upsert_stage_run(&later).unwrap();
    let held = store
        .stage_run_by_agent(&agent)
        .unwrap()
        .expect("handed over");
    assert_eq!(held.id, later.id, "the later attempt holds the agent");
    let run = store.run(&later.run).unwrap();
    let mut request = spawn_request(&later, &run.workspace, None);
    request.instructions = instructions.to_owned();
    let resume = serde_json::json!({"agent": agent, "message": "fix it"});
    let spawn = serde_json::json!({
        "request": request, "timeout_minutes": 30, "parent": "bound", "resume": resume,
    });
    store
        .kv_set(&format!("spawn_request:{}", later.id), &spawn.to_string())
        .unwrap();
    later
}

/// A queued item of the repository at `path`, registered unless it is.
pub async fn queued_item(ctx: &DaemonContext, path: &Path) -> QueueItemId {
    queued_item_on(ctx, path, "direct").await
}

/// A queued item on `pipeline` of the repository at `path`, registered unless it is.
pub async fn queued_item_on(ctx: &DaemonContext, path: &Path, pipeline: &str) -> QueueItemId {
    let mut store = ctx.store.lock().await;
    let known = store.repos().unwrap().into_iter().find(|r| r.path == path);
    let repo = known.unwrap_or_else(|| {
        let repo = repo_at(path);
        store.insert_repo(&repo).unwrap();
        repo
    });
    let item = QueueItem {
        pipeline: pipeline.into(),
        ..queue_item(&repo)
    };
    store.insert_item(&item, None).unwrap().id
}

/// A repository at `path` with one item the operator cancelled.
pub async fn cancelled_item(ctx: &DaemonContext, path: &Path) -> QueueItemId {
    let item = queued_item(ctx, path).await;
    let cancelled = QueueState::Cancelled { reason: None };
    let mut store = ctx.store.lock().await;
    store
        .transition_item(&item, cancelled, archon_core::now())
        .unwrap();
    item
}

fn repo_at(path: &Path) -> Repo {
    Repo {
        id: RepoId::new(),
        name: "alpha".into(),
        path: path.to_path_buf(),
        ship: ShipMode::Local,
        base_branch: Some("main".into()),
        default_pipeline: Some("direct".into()),
        autonomy_max: Default::default(),
        grant_merge: false,
        merge_waive_checks: Vec::new(),
        attribution: Default::default(),
        gh_user: None,
        tiers: Default::default(),
        confirmed_fast_check: None,
        confirmed_full_check: None,
        confirmed_release_check: None,
        added_at: archon_core::now(),
    }
}

/// A repository at `path` with one running item and its run.
fn running_run(store: &mut Store, path: &Path) -> PipelineRun {
    let repo = repo_at(path);
    store.insert_repo(&repo).unwrap();
    run_in_repo(store, &repo)
}

/// Another running item of the one registered repository, and its run.
pub async fn another_running_run(ctx: &DaemonContext) -> PipelineRun {
    let mut store = ctx.store.lock().await;
    let repos = store.repos().unwrap();
    assert_eq!(repos.len(), 1, "one repository is registered");
    run_in_repo(&mut store, &repos[0])
}

fn run_in_repo(store: &mut Store, repo: &Repo) -> PipelineRun {
    let item = store.insert_item(&queue_item(repo), None).unwrap();
    let now = archon_core::now();
    store
        .transition_item(&item.id, QueueState::Dispatching, now)
        .unwrap();
    let run = pipeline_run(&item.id);
    store.insert_run(&run).unwrap();
    let running = QueueState::Running {
        run: run.id.clone(),
    };
    store.transition_item(&item.id, running, now).unwrap();
    run
}

fn stage_run(run: &PipelineRunId, state: StageState) -> StageRun {
    StageRun {
        only_reviews: None,
        id: StageRunId::new(),
        run: run.clone(),
        stage_id: "implement".into(),
        kind: None,
        attempt: 1,
        fan_index: 0,
        model_segments: Vec::new(),
        infrastructure_failure: false,
        record_repair: None,
        host_context: Default::default(),
        choice: choice(),
        aether_agent: None,
        aether_task: None,
        state,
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

pub fn choice() -> ModelChoice {
    ModelChoice {
        model: "claude-code/claude-opus-5-5".parse().unwrap(),
        effort: Effort::High,
        tier: None,
    }
}

fn queue_item(repo: &Repo) -> QueueItem {
    let mut plan = ModelPlan::default();
    plan.0.insert("implement".into(), vec![choice()]);
    QueueItem {
        scope: Default::default(),
        intent: None,
        onto: None,
        id: QueueItemId::new(),
        repo: Some(repo.id.clone()),
        pipeline: "direct".into(),
        title: "link test item".into(),
        brief: "exercise the daemon link".into(),
        priority: Priority::Normal,
        dependencies: vec![],
        tags: vec![],
        model_plan: archon_core::plan_origin::PlannedPlan::legacy(plan),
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
        created_at: archon_core::now(),
        updated_at: archon_core::now(),
    }
}

fn pipeline_run(item: &QueueItemId) -> PipelineRun {
    PipelineRun {
        id: PipelineRunId::new(),
        item: item.clone(),
        pipeline: "direct".into(),
        shipped: false,
        aether_run: None,
        workspace: "/wt/alpha/x".into(),
        team_root: None,
        branch: "archon/x".into(),
        state: RunState::Running {
            stage_id: "implement".into(),
            attempt: 1,
        },
        cost_usd: 0.0,
        started_at: archon_core::now(),
        finished_at: None,
    }
}
