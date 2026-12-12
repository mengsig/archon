//! Shared fixtures: a daemon context over temp directories, a scripted
//! agent backend, and a temp git repository carrying a test pipeline.
#![allow(dead_code)]

pub mod catalog;
pub mod delivery;
pub mod design;
pub mod fake_ops;
pub mod team;
pub mod team_worktree;

pub mod initiative;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use archon_aether::AetherLink;
use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherRunId, AetherTaskId};
use archon_core::config::Config;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId, StageRunId};
use archon_core::model::{Effort, ModelChoice, ModelPlan};
use archon_core::notify::{FeedEntry, NotificationKind};
use archon_core::ports::{
    AgentBackend, AgentTurn, AgentTurnState, AgentUpdate, CreatedNode, Descendant, DescendantState,
    NetworkPolicy, OpenToolCall, RunNodeRequest, SpawnRequest, SpawnedAgent, TreePulse,
};
use archon_core::protocol::{ClientKind, EnqueueRequest, Reply, RepoAdd, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::repo::{Repo, ShipMode};
use archon_core::run::{PipelineRun, StageOutcome, StageRun, StageState};
use archon_daemon::context::{DaemonContext, DaemonPaths};
use archon_daemon::disk::DiskWatch;
use archon_daemon::executor::RunTable;
use archon_daemon::feed::SeenEvents;
use archon_daemon::triggers::TriggerQueue;
use archon_daemon::{dispatcher, executor, handlers};
use archon_lavish::Lavish;
use archon_queue::Store;
use archon_queue::store::keys;
use async_trait::async_trait;
use tokio::sync::{Mutex, Notify, broadcast};

/// The test pipeline, kept in the repository so no user pipeline shadows it:
/// `implement` → `review` (two agents, all must pass, loops once) → `ship`.
pub const PIPELINE: &str = "wp5-review";
pub const REPO_NAME: &str = "demo";
/// The orchestrator [`Harness::orchestrator`] makes its calls as.
pub const ORCHESTRATOR: &str = "agt_orchestrator";
pub const MODEL: &str = "claude-code/claude-sonnet-5";
pub const REVIEW_MODEL: &str = "codex/gpt-5";

const PIPELINE_TOML: &str = r#"[pipeline]
name = "wp5-review"
description = "test pipeline"
version = 1
workspace = "worktree"
requires_repo = true

[[stage]]
id = "implement"
kind = "work"
prompt = "implement.md"
timeout_minutes = 30

[[stage]]
id = "review"
kind = "review"
prompt = "review.md"
fan_out = 2
gate = "all_pass"
timeout_minutes = 30
on_fail = { goto = "implement", max_loops = 1 }

[[stage]]
id = "ship"
kind = "ship"
prompt = "ship.md"
timeout_minutes = 90
"#;

/// A repository pipeline shaped like 1.0's `default-pr-review`: one reviewer
/// with up to two fix loops, then archond ships what `implement` records.
pub const REVIEWED: &str = "reviewed";
pub const REVIEWED_TOML: &str = r#"[pipeline]
name = "reviewed"
description = "implement, one review, then ship"
version = 1
workspace = "worktree"
requires_repo = true

[pipeline.ship]
stage = "implement"

[[stage]]
id = "implement"
kind = "work"
prompt = "implement.md"
timeout_minutes = 120

[[stage]]
id = "review"
kind = "review"
prompt = "review.md"
gate = "all_pass"
timeout_minutes = 60
on_fail = { goto = "implement", max_loops = 2 }
"#;

const PROMPTS: [(&str, &str); 3] = [
    (
        "implement.md",
        // 1.0's `default-pr-review` prompts, which these tests were written for.
        include_str!("implement.md"),
    ),
    ("review.md", include_str!("review.md")),
    (
        "ship.md",
        // A pipeline of the user's own may still end in a ship agent.
        include_str!("ship.md"),
    ),
];

pub async fn connect_aether_for_delegations(h: &Harness) -> archon_aether::fake::FakeAether {
    let fake = archon_aether::fake::FakeAether::start(&h.dir.path().join("aetherd.sock"))
        .await
        .expect("fake aetherd binds");
    let catalog = h.ctx.store.lock().await.model_catalog();
    let catalog = if catalog.unavailable_reason().is_some() {
        catalog::default_models()
    } else {
        catalog
    };
    catalog::answer(&fake, &catalog);
    fake.set_default(
        "get_agent",
        archon_aether::fake::Scripted::refuse("not_found", "agent already ended"),
    );
    let client = archon_aether::AetherClient::connect(&fake.endpoint())
        .await
        .expect("connect to fake aetherd");
    h.ctx
        .aether
        .replace(Some(std::sync::Arc::new(client)))
        .unwrap();
    fake
}

/// A daemon context over a temp directory with a registered repository.
pub struct Harness {
    pub ctx: Arc<DaemonContext>,
    pub catalog_server: archon_aether::fake::FakeAether,
    pub backend: Arc<FakeBackend>,
    pub repo: PathBuf,
    pub dir: tempfile::TempDir,
    /// What the context's disk probe reads as free, on every path; plenty
    /// unless a test fills the fake disk.
    pub free_bytes: Arc<AtomicU64>,
    /// The installer and restart helper an upgrade uses.
    pub ops: Arc<fake_ops::FakeOps>,
}

/// Give the owner write access under `path` again, as `chmod -R u+w` does:
/// what an agent set on writing into a read-only mirror could do.
pub fn writable_again(path: &Path) {
    let opened = Command::new("chmod")
        .arg("-R")
        .arg("u+w")
        .arg(path)
        .status()
        .expect("chmod runs");
    assert!(opened.success(), "chmod -R u+w {}", path.display());
}

/// archond leaves the orchestrator's mirrors read-only, and a temporary
/// directory's removal cannot enter them: open them before it runs.
pub fn open_mirrors_for_removal(ctx: &DaemonContext) {
    let mirrors = archon_daemon::mirror::mirrors_root(&ctx.paths.orchestrator_workspace);
    if mirrors.exists() && !std::thread::panicking() {
        writable_again(&mirrors);
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        open_mirrors_for_removal(&self.ctx);
    }
}

impl Harness {
    /// Default config with the scripted backend. A refused review fails the
    /// item at once: the automatic repair retry is off unless a test asks.
    /// Existing integration tests pin the legacy review gate; tests for the
    /// default `roles` strategy construct `Harness::with_config(Config::default())`.
    pub async fn new() -> Self {
        let mut config = Config::default();
        config.review.auto_repair = false;
        config.review.strategy = archon_core::config::ReviewStrategy::Legacy;
        config.learning.explore_rate = 0.0;
        Self::with_config(config).await
    }

    pub async fn with_config(config: Config) -> Self {
        let backend = Arc::new(FakeBackend::default());
        let used = backend.clone();
        Self::build(config, backend, move |_| used).await
    }

    /// The scripted backend with Lavish, e.g. the fake `lavish-axi`.
    pub async fn with_lavish(config: Config, lavish: Lavish) -> Self {
        let backend = Arc::new(FakeBackend::default());
        let used = backend.clone();
        Self::assemble(config, backend, move |_| used, Some(lavish)).await
    }

    /// `make` receives the context's Aether link (for `AetherBackend`);
    /// `fake` is the handle tests inspect when `make` returns it.
    pub async fn build(
        config: Config,
        fake: Arc<FakeBackend>,
        make: impl FnOnce(Arc<AetherLink>) -> Arc<dyn AgentBackend>,
    ) -> Self {
        Self::assemble(config, fake, make, None).await
    }

    async fn assemble(
        mut config: Config,
        fake: Arc<FakeBackend>,
        make: impl FnOnce(Arc<AetherLink>) -> Arc<dyn AgentBackend>,
        lavish: Option<Lavish>,
    ) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical tempdir");
        if config.github.binary == Path::new("gh") {
            config.github.binary = root.join("fake-gh");
            std::fs::write(
                &config.github.binary,
                r#"#!/bin/sh
if [ "$1 $2" = "pr edit" ]; then exit 0; fi
# GitHub shows the pull request a URL names as open.
if [ "$1 $2 $4" = "pr view --json" ]; then
  printf '{"url":"%s","number":%s,"headRefName":"shown","state":"OPEN","baseRefName":"main"}' "$3" "${3##*/}"
  exit 0
fi
[ "$1 $2" = "pr list" ] || exit 2
# GitHub lists a repository's open pull requests as none, a branch's as one.
if [ "$3 $4 $5 $6 $7" = "--state open --limit 1000 --json" ]; then printf '[]'; exit 0; fi
[ "$3 $5 $7 $8 $9" = "--head --state --limit 20 --json" ] || exit 2
printf '[{"url":"https://github.com/o/r/pull/1","number":1,"headRefName":"%s","state":"OPEN","baseRefName":"main"}]' "$4"
"#,
            )
            .unwrap();
            std::fs::set_permissions(
                &config.github.binary,
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let repo = init_repo(&root.join("repo"));
        let aether = Arc::new(AetherLink::new());
        let catalog_server = archon_aether::fake::FakeAether::start(&root.join("catalog.sock"))
            .await
            .expect("fake catalog");
        catalog::answer(&catalog_server, &catalog::default_models());
        let client = archon_aether::AetherClient::connect(&catalog_server.endpoint())
            .await
            .expect("catalog connection");
        aether.replace(Some(Arc::new(client))).unwrap();
        let backend = make(aether.clone());
        let free_bytes = Arc::new(AtomicU64::new(u64::MAX));
        let disk = fake_disk(&free_bytes);
        let ops = Arc::new(fake_ops::FakeOps::default());
        let ctx = context(&root, config, aether, backend, lavish, disk, &ops);
        let ctx = bound(ctx);
        let harness = Self {
            ctx,
            backend: fake,
            catalog_server,
            repo,
            dir,
            free_bytes,
            ops,
        };
        harness.add_repo().await;
        harness
    }

    async fn add_repo(&self) -> Repo {
        let add = RepoAdd {
            path: self.repo.clone(),
            name: Some(REPO_NAME.into()),
            ship: Some(ShipMode::Local),
            base_branch: Some("main".into()),
            default_pipeline: Some(PIPELINE.into()),
            auto_merge: false,
            github_watch: false,
        };
        let Ok(Reply::Repo(mut repo)) = self.cli(Request::RepoAdd(add)).await else {
            panic!("repo add failed");
        };
        // Registration refuses a pr repository without an origin, which most tests lack.
        repo.ship = ShipMode::Pr;
        self.ctx
            .store
            .lock()
            .await
            .update_repo(&repo)
            .expect("ship = pr");
        repo
    }

    /// Boxed, as a socket connection's task holds it: a debug build's deepest
    /// request would otherwise sit inside every test's own future.
    pub async fn cli(&self, request: Request) -> Result<Reply, ArchonError> {
        Box::pin(handlers::handle(&self.ctx, ClientKind::ArchonCli, request)).await
    }

    /// `request` as `archon mcp` forwards it for the orchestrator, which is
    /// [`ORCHESTRATOR`] unless the store already names another.
    pub async fn orchestrator(&self, request: Request) -> Result<Reply, ArchonError> {
        let caller = {
            let mut store = self.ctx.store.lock().await;
            if store.kv_get(keys::ORCHESTRATOR_AGENT)?.is_none() {
                store.kv_set(keys::ORCHESTRATOR_AGENT, ORCHESTRATOR)?;
            }
            store
                .kv_get(keys::ORCHESTRATOR_AGENT)?
                .expect("just stored")
        };
        let request = Request::ForAgent {
            caller: AetherAgentId::parse(&caller)?,
            request: Box::new(request),
        };
        Box::pin(handlers::handle(&self.ctx, ClientKind::ArchonMcp, request)).await
    }

    /// Enqueue `title` on the test pipeline with [`plan`].
    pub async fn enqueue(&self, title: &str) -> QueueItem {
        self.enqueue_with(title, plan()).await.expect("enqueue")
    }

    pub async fn enqueue_with(
        &self,
        title: &str,
        model_plan: ModelPlan,
    ) -> Result<QueueItem, ArchonError> {
        self.enqueue_in(PIPELINE, title, model_plan).await
    }

    /// Enqueue into `pipeline`, one of the repository's.
    pub async fn enqueue_in(
        &self,
        pipeline: &str,
        title: &str,
        model_plan: ModelPlan,
    ) -> Result<QueueItem, ArchonError> {
        self.enqueue_in_repo(REPO_NAME, pipeline, title, model_plan)
            .await
    }

    /// Enqueue into `pipeline` of the registered repository `repo`.
    pub async fn enqueue_in_repo(
        &self,
        repo: &str,
        pipeline: &str,
        title: &str,
        model_plan: ModelPlan,
    ) -> Result<QueueItem, ArchonError> {
        let request = enqueue_request(repo, pipeline, title, model_plan);
        match self.cli(Request::Enqueue(request)).await? {
            Reply::Item(item) => Ok(item),
            other => panic!("enqueue replied {other:?}"),
        }
    }

    pub async fn item(&self, id: &QueueItemId) -> QueueItem {
        self.ctx.store.lock().await.item(id).expect("item")
    }

    pub async fn state(&self, id: &QueueItemId) -> QueueState {
        self.item(id).await.state
    }

    /// Every stage run of the item's runs, oldest run first.
    pub async fn stages(&self, id: &QueueItemId) -> Vec<StageRun> {
        let store = self.ctx.store.lock().await;
        let mut stages = Vec::new();
        for run in store.runs_for_item(id).expect("runs") {
            stages.extend(store.stage_runs(&run.id).expect("stage runs"));
        }
        stages
    }

    pub async fn live_stages(&self) -> Vec<StageRun> {
        self.ctx
            .store
            .lock()
            .await
            .live_stage_runs()
            .expect("live stages")
    }

    /// Running stage agents, oldest first.
    pub async fn running(&self) -> Vec<StageRun> {
        let mut running: Vec<StageRun> = self
            .live_stages()
            .await
            .into_iter()
            .filter(|s| s.state == StageState::Running)
            .collect();
        running.sort_by_key(|s| (s.started_at, s.fan_index));
        running
    }

    /// Settle every running stage agent with the outcome `answer` picks;
    /// returns the stage runs settled.
    pub async fn settle_running(
        &self,
        answer: impl Fn(&StageRun) -> StageOutcome,
    ) -> Vec<StageRun> {
        let running = self.running().await;
        for stage in &running {
            let agent = stage
                .aether_agent
                .clone()
                .expect("running stages have an agent");
            executor::stage_settled(&self.ctx, &agent, answer(stage))
                .await
                .expect("stage settles");
        }
        running
    }

    pub async fn dispatch(&self) {
        executor::coordination::reconcile(&self.ctx)
            .await
            .expect("coordination pass");
        dispatcher::dispatch_once(&self.ctx)
            .await
            .expect("dispatch pass");
    }

    /// One pass of the archive worker, which a daemon runs beside dispatch,
    /// with nothing carried over from an earlier pass.
    pub async fn archive(&self) {
        let mut fresh = executor::archive::Progress::default();
        executor::archive::pass(&self.ctx, &mut fresh)
            .await
            .expect("archive pass");
    }

    /// The item's only run.
    pub async fn run(&self, id: &QueueItemId) -> PipelineRun {
        let mut runs = self.ctx.store.lock().await.runs_for_item(id).expect("runs");
        assert_eq!(runs.len(), 1, "one run for {id}");
        runs.remove(0)
    }

    /// Simulate a crash and restart: a fresh context (empty run table) over
    /// the same store and directories, sharing the backend.
    pub fn restart(&mut self) {
        let config = self.ctx.config.clone();
        self.restart_with(config);
    }

    /// [`Self::restart`] with `config` edited, as an operator restarts on.
    pub fn restart_with(&mut self, config: Config) {
        let root = self.dir.path().canonicalize().expect("canonical tempdir");
        let backend = self.ctx.backend.clone();
        assert_eq!(
            Arc::strong_count(&self.ctx),
            1,
            "nothing else holds the old daemon"
        );
        let lavish = self.ctx.lavish.clone();
        let disk = fake_disk(&self.free_bytes);
        let link = Arc::new(AetherLink::new());
        if let Ok(client) = self.ctx.aether.client() {
            link.replace(Some(client)).unwrap();
        }
        let ctx = context(&root, config, link, backend, lavish, disk, &self.ops);
        self.ctx = bound(ctx);
    }

    /// The effort rule `request`'s stored spawn records as issued.
    pub async fn issued_effort_contract(
        &self,
        request: &archon_core::ports::SpawnRequest,
    ) -> serde_json::Value {
        self.stored_spawn(request).await["effort_contract"].clone()
    }

    /// `request`'s spawn as Archon stored it.
    pub async fn stored_spawn(
        &self,
        request: &archon_core::ports::SpawnRequest,
    ) -> serde_json::Value {
        let store = self.ctx.store.lock().await;
        let key = format!("spawn_request:{}", request.idempotency_key);
        let raw = store.kv_get(&key).expect("kv").expect("a stored spawn");
        let spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(
            spawn["request"]["idempotency_key"],
            request.idempotency_key.as_str()
        );
        spawn
    }

    /// Set what the fake disk has free.
    pub fn set_free_bytes(&self, bytes: u64) {
        self.free_bytes.store(bytes, Ordering::SeqCst);
    }

    /// Notification texts of `kind` in the feed, oldest first.
    pub async fn notices(&self, kind: NotificationKind) -> Vec<String> {
        let feed = self
            .ctx
            .store
            .lock()
            .await
            .feed_after(0, 10_000)
            .expect("feed");
        feed.into_iter()
            .filter_map(|item| match item.entry {
                FeedEntry::Notification(n) if n.kind == kind => Some(n.text),
                _ => None,
            })
            .collect()
    }

    /// A `kv` value of the store.
    pub async fn kv(&self, key: &str) -> Option<String> {
        self.ctx.store.lock().await.kv_get(key).expect("kv")
    }

    /// Write `<repo>/.archon/config.toml`.
    pub fn repo_config(&self, toml: &str) {
        std::fs::write(self.repo.join(".archon/config.toml"), toml).expect("repo config");
    }

    /// Add a repository pipeline `name` whose stages use the test prompts.
    pub fn add_pipeline(&self, name: &str, toml: &str) {
        assert!(
            toml.contains(&format!("name = \"{name}\"")),
            "the TOML names {name}"
        );
        write_pipeline(&self.repo, name, toml);
    }
}

/// Free bytes that make the fake disk's probe hang for [`STALL`] first,
/// like a filesystem that stopped answering.
pub const STALLED_DISK: u64 = u64::MAX - 1;
pub const STALL: std::time::Duration = std::time::Duration::from_secs(3);

/// A disk watch whose every path has `free` bytes free; a disk-full hold
/// ends as soon as space is back.
pub fn fake_disk(free: &Arc<AtomicU64>) -> DiskWatch {
    let free = free.clone();
    let probe = Arc::new(move |_: &Path| {
        let bytes = free.load(Ordering::SeqCst);
        if bytes == STALLED_DISK {
            std::thread::sleep(STALL);
        }
        Ok(bytes)
    });
    DiskWatch::new(probe, std::time::Duration::ZERO)
}

/// A test never reaches the host's Docker; one that tests teardowns names
/// its fake `docker`.
pub fn without_host_docker(mut config: Config) -> Config {
    if config.worktrees.docker == Path::new("docker") {
        config.worktrees.docker = "/nonexistent/archon-test/docker".into();
    }
    config
}

/// The context in an `Arc`, with the design service bound to it when design
/// sessions are on. Unbound, the context has no weak reference, so tests that
/// edit it in place through `Arc::get_mut` keep working; only design stages
/// reach `DaemonContext::arc`.
pub fn bound(ctx: DaemonContext) -> Arc<DaemonContext> {
    let ctx = Arc::new(ctx);
    if ctx.design.enabled() {
        ctx.design.bind(&ctx);
    }
    ctx
}

/// Build a context like `archon_daemon::run` does, rooted at `root`.
pub fn context(
    root: &Path,
    config: Config,
    aether: Arc<AetherLink>,
    backend: Arc<dyn AgentBackend>,
    lavish: Option<Lavish>,
    disk: DiskWatch,
    ops: &Arc<fake_ops::FakeOps>,
) -> DaemonContext {
    let config = without_host_docker(config);
    let data_dir = root.join("data");
    let paths = DaemonPaths {
        socket: root.join("archond.sock"),
        store: data_dir.join("archon.db"),
        worktrees: root.join("worktrees"),
        orchestrator_workspace: data_dir.join("orchestrator"),
        scratch: data_dir.join("scratch"),
        reports: data_dir.join("reports"),
        logs: data_dir.join("logs"),
        archon_bin: PathBuf::from("/usr/bin/false"),
        data_dir,
    };
    create_context_dirs(&paths);
    let mut store = Store::open(&paths.store).expect("store");
    // Probed at once, so a test need not wait out the first probe.
    let engines = archon_daemon::engine_login::EngineLoginWatch::new(std::time::Duration::ZERO);
    engines
        .restore(&mut store, std::time::Instant::now())
        .expect("engine holds");
    let readers = archon_daemon::readers::Readers::open(&store, &paths.store, 2).expect("readers");
    let operator_settings = archon_daemon::settings::SettingsBook::load(&store).expect("settings");
    let (feed, _) = broadcast::channel(1024);
    let dispatch = Arc::new(Notify::new());
    let remote =
        archon_remote::Remote::open(Default::default(), &paths.data_dir, "test").expect("remote");
    let design = Arc::new(archon_daemon::design::DesignService::new(
        &config.design,
        paths.data_dir.clone(),
    ));
    DaemonContext {
        design,
        storage: Default::default(),
        status_probes: Default::default(),
        quota: Default::default(),
        push: Default::default(),
        activity: Default::default(),
        config,
        paths,
        store: Mutex::new(store),
        readers,
        tracked: Default::default(),
        aether,
        backend,
        feed,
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
        triggers: TriggerQueue::default(),
        mirrors: archon_daemon::mirror::MirrorQueue::default(),
        spawn_recorded: Notify::new(),
        operator_settings: std::sync::Mutex::new(operator_settings),
        lavish,
        supervisor: archon_daemon::supervisor::Supervisor::default(),
        github: archon_daemon::github::GithubState::default(),
        started_at: archon_core::now(),
        disk,
        engines,
        host: archon_daemon::host_load::HostWatch::system(),
        standby: OnceLock::new(),
        recovery: Default::default(),
        gc: Mutex::new(None),
        collecting: archon_daemon::gc::Collecting::new(dispatch),
        ops: ops.ops_state(),
        remote,
    }
}

fn create_context_dirs(paths: &DaemonPaths) {
    assert!(paths.store.starts_with(&paths.data_dir));
    assert!(paths.reports.starts_with(&paths.data_dir));
    for dir in [
        &paths.data_dir,
        &paths.worktrees,
        &paths.scratch,
        &paths.reports,
    ] {
        std::fs::create_dir_all(dir).expect("create dir");
    }
    assert!(paths.scratch.is_dir() && paths.worktrees.is_dir());
}

/// A git repository on `main` with one commit and the test pipeline.
pub fn init_repo(path: &Path) -> PathBuf {
    write_pipeline(path, PIPELINE, PIPELINE_TOML);
    std::fs::write(path.join("README.md"), "demo\n").expect("readme");
    git(path, &["init", "--quiet", "--initial-branch=main"]);
    // The daemon's own git (team merges) runs with the repository's config.
    git(path, &["config", "user.name", "Archon Test"]);
    git(path, &["config", "user.email", "test@archon.invalid"]);
    git(path, &["config", "commit.gpgsign", "false"]);
    git(path, &["add", "."]);
    git(path, &["commit", "--quiet", "-m", "initial"]);
    path.to_owned()
}

/// What `ensure_worker` committed for a role, which it must have.
pub fn committed(
    kept: Option<archon_daemon::worktree::team::KeptWork>,
) -> archon_daemon::worktree::team::SavedWork {
    match kept {
        Some(archon_daemon::worktree::team::KeptWork::Committed(saved)) => saved,
        other => panic!("expected leftovers committed, got {other:?}"),
    }
}

/// `<repo>/.archon/pipelines/<name>/` with `toml` and the test prompts.
fn write_pipeline(repo: &Path, name: &str, toml: &str) {
    let pipeline = repo.join(".archon/pipelines").join(name);
    std::fs::create_dir_all(&pipeline).expect("pipeline dir");
    std::fs::write(pipeline.join("pipeline.toml"), toml).expect("pipeline.toml");
    for (file, text) in PROMPTS {
        std::fs::write(pipeline.join(file), text).expect("prompt");
    }
}

/// `git` with a throwaway identity, isolated from the user's config.
/// A repository that can be registered as `ship = pr`, which needs an origin.
pub fn init_repo_with_origin(path: &Path) -> PathBuf {
    let repo = init_repo(path);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/demo.git",
        ],
    );
    repo
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Archon Test",
            "-c",
            "user.email=test@archon.invalid",
        ])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

pub fn choice(model: &str, effort: Effort) -> ModelChoice {
    ModelChoice {
        model: model.parse().expect("model ref"),
        effort,
        tier: None,
    }
}

/// One implementer, two different reviewers, one shipper.
pub fn plan() -> ModelPlan {
    let mut stages = BTreeMap::new();
    stages.insert("implement".into(), vec![choice(MODEL, Effort::Medium)]);
    stages.insert(
        "review".into(),
        vec![
            choice(REVIEW_MODEL, Effort::Medium),
            choice(MODEL, Effort::Low),
        ],
    );
    stages.insert("ship".into(), vec![choice(MODEL, Effort::Low)]);
    ModelPlan(stages)
}

fn reviewer_summary(structured: &serde_json::Value) -> String {
    match structured["verdict"].as_str() {
        Some("pass") => "VERDICT: PASS",
        Some("fail") => "VERDICT: FAIL",
        _ => "reviewed",
    }
    .to_owned()
}

pub fn completed(summary: &str) -> StageOutcome {
    StageOutcome::Completed {
        summary: summary.into(),
        structured: None,
    }
}

pub fn verdict(pass: bool) -> StageOutcome {
    let word = if pass { "pass" } else { "fail" };
    StageOutcome::Completed {
        summary: format!("reviewed\nVERDICT: {word}"),
        structured: Some(serde_json::json!({"verdict": word, "findings": []})),
    }
}

/// An `AgentBackend` that records requests and answers from a script.
/// Like Aether, a repeated idempotency key returns the same agent only for
/// the same request (Aether fingerprints the frame) and refuses a different
/// one, a child may not state a wider network than its parent, and a
/// cancelled agent is no longer live. A stage agent ends with its task as
/// far as the fake knows: `is_live` reports one live only while a test
/// holds it in its turn (`hold_turn`, until `end_turn`), while a node is
/// live until cancelled or killed.
/// A delegated agent's creation, or its task's settlement, as Aether orders events.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Created(AetherAgentId),
    Settled(AetherTaskId),
}

#[derive(Default)]
pub struct FakeBackend {
    state: StdMutex<FakeState>,
}

impl FakeState {
    /// `task` settled with `outcome`, as Aether's latest event on it.
    fn settle(&mut self, task: AetherTaskId, outcome: StageOutcome) {
        self.event_order
            .retain(|event| *event != Event::Settled(task.clone()));
        self.event_order.push(Event::Settled(task.clone()));
        self.outcomes.insert(task, outcome);
    }

    /// How many of `children` were created before `task` settled; `None` when the
    /// order of either is unknown.
    fn created_before_settled(
        &self,
        task: &AetherTaskId,
        children: &[AetherAgentId],
    ) -> Option<usize> {
        let at = |wanted: &Event| self.event_order.iter().position(|event| event == wanted);
        let settled = at(&Event::Settled(task.clone()))?;
        let created: Option<Vec<usize>> = children
            .iter()
            .map(|child| at(&Event::Created(child.clone())))
            .collect();
        Some(created?.into_iter().filter(|at| *at < settled).count())
    }
}

#[derive(Default)]
struct FakeState {
    host_context_supported: bool,
    /// The last Aether event sequence a kept agent's spend window opens after.
    event_watermark: Option<u64>,
    /// Aether's `[network] default` is `denied`; `allowed`, as Aether
    /// ships, until a test says otherwise.
    network_denied: bool,
    /// Stage agents a test holds in their turn after their task settled.
    in_turn: BTreeSet<AetherAgentId>,
    requests: Vec<SpawnRequest>,
    /// What each checked create was checked on, in order.
    checked: Vec<archon_core::ports::CheckedOn>,
    by_key: BTreeMap<String, SpawnedAgent>,
    failures: VecDeque<ArchonError>,
    cancel_failures: VecDeque<ArchonError>,
    /// Every accepted `archive`, in order, repeats included.
    archived: Vec<AetherAgentId>,
    /// Every `archive` call, refused ones included, in order.
    archive_calls: Vec<AetherAgentId>,
    archive_failures: VecDeque<ArchonError>,
    /// The error the next `archive` of each of these agents fails with.
    archive_refusals: BTreeMap<AetherAgentId, ArchonError>,
    /// Agents whose `archive` waits for its gate, once recorded.
    archive_holds: BTreeMap<AetherAgentId, Arc<tokio::sync::Semaphore>>,
    /// How long every `archive` takes to answer.
    archive_delay: std::time::Duration,
    /// Agents whose accepted cancel leaves them live until `kill`.
    slow_cancels: BTreeSet<AetherAgentId>,
    outcome_failures: VecDeque<ArchonError>,
    /// Tasks whose `task_outcome` always fails with this Aether error.
    unreadable: BTreeMap<AetherTaskId, String>,
    lost_replies: u32,
    outcomes: BTreeMap<AetherTaskId, StageOutcome>,
    review_models: BTreeMap<AetherTaskId, archon_core::model::ModelRef>,
    cancelled: Vec<AetherAgentId>,
    /// The reason each cancel call gave, refused ones included, in order.
    cancel_reasons: Vec<(AetherAgentId, String)>,
    /// Every agent whose own quota block was read, in order.
    quota_reads: Vec<AetherAgentId>,
    /// Agents about or to which every request (pulse, quota block,
    /// descendants, cancel, message) is answered only after this long.
    slow_answers: BTreeMap<AetherAgentId, std::time::Duration>,
    /// Every accepted `update_agent`, in order.
    updates: Vec<(AetherAgentId, AgentUpdate)>,
    update_failures: VecDeque<ArchonError>,
    update_calls: Vec<String>,
    /// The key of every accepted keyed update: Aether makes a repeat once.
    update_keys: BTreeSet<String>,
    /// Every `interrupt` call, in order.
    interrupts: Vec<AetherAgentId>,
    next: u32,
    /// The request each key was created with; a replay must repeat it.
    recorded: BTreeMap<String, SpawnRequest>,
    /// Every `create_run_node` call, including repeats.
    node_requests: Vec<RunNodeRequest>,
    /// The earlier nodes each run-node lookup was told to leave out.
    node_lookups: Vec<Vec<AetherAgentId>>,
    node_by_key: BTreeMap<String, CreatedNode>,
    node_recorded: BTreeMap<String, RunNodeRequest>,
    node_failures: VecDeque<ArchonError>,
    lost_node_replies: u32,
    /// Agents `is_live` reports dead: cancelled ones and those `kill` took.
    dead: BTreeSet<AetherAgentId>,
    /// Orchestrators Aether runs, live until killed.
    orchestrators: BTreeSet<AetherAgentId>,
    /// Agents whose pulse Aether no longer has, though `is_live` says live.
    forgotten_pulses: BTreeSet<AetherAgentId>,
    /// The next `is_live` calls fail with these errors, in order.
    live_failures: VecDeque<ArchonError>,
    /// Agents Aether holds as failed, which `wake` revives; it refuses others.
    failed: BTreeSet<AetherAgentId>,
    /// Agents whose state Aether names as one Archon does not know: neither
    /// live nor stopped.
    unknown_state: BTreeSet<AetherAgentId>,
    /// Agents `wake` revived, in order; live until cancelled or killed.
    woken: Vec<AetherAgentId>,
    /// What `review_assignment` reads off a task's objective; Null otherwise.
    assignments: BTreeMap<AetherTaskId, serde_json::Value>,
    /// Tasks whose agent ended its turn in text (`ended_without_completion`).
    text_ends: BTreeSet<AetherTaskId>,
    text_end_failures: VecDeque<ArchonError>,
    /// What `agent_turn` reports of an agent, over what its tasks show.
    turn_status: BTreeMap<AetherAgentId, AgentTurn>,
    turn_failures: VecDeque<ArchonError>,
    /// Every `reopen` that reached Aether, replays included: its key.
    reopen_keys: Vec<String>,
    /// The next `reopen` calls fail with these errors, applying nothing.
    reopen_failures: VecDeque<ArchonError>,
    /// Every accepted `reopen`: the agent, its message and its key.
    reopens: Vec<(AetherAgentId, String, String)>,
    /// The task each reopen key opened: a repeat returns it.
    reopened_by_key: BTreeMap<String, AetherTaskId>,
    /// `reopen` reports a restart from the checkpoint.
    reopen_from_checkpoint: bool,
    /// Whether Aether shows every agent with no engine session.
    sessionless: bool,
    /// Agents `agent_turn` shows on no task.
    on_no_task: BTreeSet<AetherAgentId>,
    /// `reopen` refuses as an Aether older than 1.5.4 does.
    reopen_unsupported: bool,
    /// The next `reopen` is applied but its answer is lost.
    reopen_reply_lost: bool,
    /// The next `reopen` waits for its gate, and how many calls reached one.
    reopen_hold: Option<Arc<tokio::sync::Semaphore>>,
    calls_held: u32,
    /// Engines whose login fails, with what `engine_login` says of each.
    logged_out: BTreeMap<String, String>,
    /// Every `engine_login` probe, in order.
    login_probes: Vec<String>,
    /// Every `is_live` and `is_stopped` call, in order.
    live_checks: Vec<AetherAgentId>,
    /// Agents whose `is_live` or `is_stopped` waits for its gate, once recorded.
    live_holds: BTreeMap<AetherAgentId, Arc<tokio::sync::Semaphore>>,
    /// Agents whose next `send_message` waits for its gate, and the calls held.
    message_holds: BTreeMap<AetherAgentId, Arc<tokio::sync::Semaphore>>,
    messages_held: u32,
    next_node: u32,
    /// Messages delivered, once per key, in order: key, recipient, content.
    delivered: Vec<(String, AetherAgentId, String)>,
    /// Every `send_message` call's key, including repeats and refused ones.
    message_calls: Vec<String>,
    /// The keys of deliveries sent as Archon's notes, not as messages.
    note_keys: BTreeSet<String>,
    /// The images each keyed message carried (the latest call's).
    attachments: BTreeMap<String, Vec<archon_core::attachment::ImageAttachment>>,
    message_failures: VecDeque<ArchonError>,
    next_delegated: usize,
    /// Agents a stage agent delegated to, as Aether holds them.
    delegated: Vec<Descendant>,
    /// Their creations and task settlements in Aether's event order.
    event_order: Vec<Event>,
    descendant_failures: VecDeque<ArchonError>,
    pulse_failures: VecDeque<ArchonError>,
    /// Every `descendants` call, in order.
    descendant_checks: Vec<AetherAgentId>,
    /// The `descendants` call after this many more waits for the gate to open.
    descendant_hold: Option<(usize, Arc<tokio::sync::Semaphore>)>,
    /// What a kept agent said to end the turn it was resumed in.
    answers: BTreeMap<AetherAgentId, StageOutcome>,
    /// Spawns whose objective holds the text wait for the gate to open.
    stalls: Vec<(String, Arc<tokio::sync::Semaphore>)>,
    /// What `pulse` reports of an agent's tree; an empty pulse otherwise.
    pulses: BTreeMap<AetherAgentId, TreePulse>,
    /// The pulse an agent reports once it was read this many more times.
    pulses_after_reads: BTreeMap<AetherAgentId, (usize, TreePulse)>,
    /// What `open_tool_call` reports of an agent until its turn is interrupted.
    open_calls: BTreeMap<AetherAgentId, OpenToolCall>,
    /// Every `clear_inspection` that resumed a tree: its lead and the note.
    inspections_cleared: Vec<(AetherAgentId, String)>,
    /// The key of every `clear_inspection` call, refused ones included.
    inspection_keys: Vec<String>,
    /// The agents Aether holds paused, each with the root of the subtree
    /// pause holding it: `None` under a pause of it alone.
    paused: BTreeMap<AetherAgentId, Option<AetherAgentId>>,
    /// The helpers beneath a lead: a tree pause and resume reach them too.
    helpers: BTreeMap<AetherAgentId, Vec<AetherAgentId>>,
    /// Every pause (`true`) and resume call: the agent it names and its key.
    pause_calls: Vec<(bool, AetherAgentId, String)>,
    /// The pauses and resumes Aether applied, by key, with the agents each
    /// pause moved: a repeat replays.
    pause_receipts: BTreeMap<String, Vec<AetherAgentId>>,
    /// The next `clear_inspection` waits for its gate.
    inspection_hold: Option<Arc<tokio::sync::Semaphore>>,
    /// The next `pause_tree` and `resume_tree` calls fail with these, unapplied.
    pause_failures: VecDeque<ArchonError>,
    resume_failures: VecDeque<ArchonError>,
    /// The next pause or resume is applied but its answer is lost.
    pause_reply_lost: bool,
    resume_reply_lost: bool,
    /// The next `pause_tree` waits for its gate.
    pause_hold: Option<Arc<tokio::sync::Semaphore>>,
    /// The next `open_tool_call` waits for its gate.
    open_call_hold: Option<Arc<tokio::sync::Semaphore>>,
    /// Agents a spent provider suspends: a resume of one not paused lifts it.
    suspended: BTreeSet<AetherAgentId>,
    suspensions_lifted: Vec<AetherAgentId>,
    /// Agents whose turn ends just before their next `resume_paused` arrives.
    ends_at_resume: BTreeSet<AetherAgentId>,
    /// A lead and the helper it delegates as its next `resume_paused` lands:
    /// born under the subtree pause still rooted at the lead.
    born_at_resume: Option<(AetherAgentId, AetherAgentId)>,
    /// The next `tree_pause` reads fail with these.
    tree_read_failures: VecDeque<ArchonError>,
    /// The next pause is applied but its answer does not decode.
    pause_reply_garbled: bool,
    garbled_pause_keys: BTreeSet<String>,
    /// Each failure, and whether another client resumed the agent just before.
    inspection_failures: VecDeque<(ArchonError, bool)>,
    /// Runs once, after the next `update_agent` is recorded: what else
    /// happened while that update was in flight.
    update_hook: Option<Box<dyn FnOnce() + Send>>,
    /// Runs once, as the next `interrupt` is made.
    interrupt_hook: Option<Box<dyn FnOnce() + Send>>,
    /// Runs once, as the next `network_default` is read.
    host_context_hook: Option<(usize, Box<dyn FnOnce() + Send>)>,
    network_hook: Option<Box<dyn FnOnce() + Send>>,
}

impl FakeState {
    /// Where `agent`'s turn stands: as a test set it, else running while
    /// its latest task, reopened or first, is open and did not end in text.
    /// The task Aether holds `agent` on: the latest a wake opened, else its first.
    fn current_task(&self, agent: &AetherAgentId) -> Option<AetherTaskId> {
        let reopened = self.reopens.iter().rev().find(|(a, _, _)| a == agent);
        match reopened {
            Some((_, _, key)) => self.reopened_by_key.get(key).cloned(),
            None => self
                .by_key
                .values()
                .find(|s| s.agent == *agent)
                .map(|s| s.task.clone()),
        }
    }

    /// `root` and the helpers beneath it, root first.
    fn tree(&self, root: &AetherAgentId) -> Vec<AetherAgentId> {
        let helpers = self.helpers.get(root).cloned().unwrap_or_default();
        std::iter::once(root.clone()).chain(helpers).collect()
    }

    /// The root of the tree `agent` is in: its lead, or itself.
    fn root_of(&self, agent: &AetherAgentId) -> AetherAgentId {
        let leads = |(lead, helpers): (&AetherAgentId, &Vec<AetherAgentId>)| {
            helpers.contains(agent).then(|| lead.clone())
        };
        (self.helpers.iter().find_map(leads)).unwrap_or_else(|| agent.clone())
    }

    /// Aether's resume of `agent`: its pause, else its provider suspension.
    fn lift(&mut self, agent: &AetherAgentId) {
        if self.paused.remove(agent).is_none() && self.suspended.remove(agent) {
            self.suspensions_lifted.push(agent.clone());
        }
    }

    /// Where a member of a tree stands for a pause: a helper runs unless a
    /// test said otherwise, a lead is where its turn is.
    fn member_turn(&self, agent: &AetherAgentId) -> AgentTurn {
        let helper = self.helpers.values().any(|helpers| helpers.contains(agent));
        let told = self.turn_status.contains_key(agent) || self.dead.contains(agent);
        match helper && !told {
            true => AgentTurn::Running,
            false => self.agent_turn(agent),
        }
    }

    /// Whether `agent` can still act: Aether pauses and resumes only such a one.
    fn can_act(&self, agent: &AetherAgentId) -> bool {
        matches!(
            self.member_turn(agent),
            AgentTurn::Running | AgentTurn::Idle
        )
    }

    fn agent_turn(&self, agent: &AetherAgentId) -> AgentTurn {
        if let Some(turn) = self.turn_status.get(agent) {
            return *turn;
        }
        if self.dead.contains(agent) {
            return AgentTurn::Gone;
        }
        if self.in_turn.contains(agent) {
            return AgentTurn::Running;
        }
        let task = self.current_task(agent);
        let open = |task: &AetherTaskId| {
            !self.outcomes.contains_key(task) && !self.text_ends.contains(task)
        };
        match task {
            Some(task) if open(&task) => AgentTurn::Running,
            _ => AgentTurn::Ended,
        }
    }

    fn knows(&self, agent: &AetherAgentId) -> bool {
        self.is_stage_agent(agent) || self.is_node(agent) || self.orchestrators.contains(agent)
    }

    fn network_default(&self) -> NetworkPolicy {
        match self.network_denied {
            true => NetworkPolicy::Denied,
            false => NetworkPolicy::Allowed,
        }
    }

    fn is_stage_agent(&self, agent: &AetherAgentId) -> bool {
        self.by_key.values().any(|s| s.agent == *agent)
    }

    fn is_node(&self, agent: &AetherAgentId) -> bool {
        self.node_by_key.values().any(|n| n.agent == *agent)
    }

    /// Created long-lived: it outlives its task until it or its run node
    /// is cancelled, as Aether's cancel takes the node's subtree with it.
    fn is_kept(&self, agent: &AetherAgentId) -> bool {
        let kept = |key: &String| {
            let request = &self.recorded[key];
            request.keep
                && !request
                    .parent
                    .as_ref()
                    .is_some_and(|p| self.dead.contains(p))
        };
        self.by_key
            .iter()
            .any(|(key, s)| s.agent == *agent && kept(key))
    }

    /// Whether `is_live` holds `agent` live.
    fn holds_live(&self, agent: &AetherAgentId) -> bool {
        // A failed agent is finished work until `wake` revives it.
        let ended = self.dead.contains(agent) || self.failed.contains(agent);
        if ended || self.unknown_state.contains(agent) {
            return false;
        }
        let woken = self.woken.contains(agent);
        let orchestrator = self.orchestrators.contains(agent);
        self.is_node(agent)
            || self.in_turn.contains(agent)
            || self.is_kept(agent)
            || woken
            || orchestrator
    }

    /// The network a node's request stated.
    fn node_network(&self, node: &AetherAgentId) -> Option<NetworkPolicy> {
        let (key, _) = self.node_by_key.iter().find(|(_, n)| n.agent == *node)?;
        Some(self.node_recorded[key].network)
    }

    /// The Aether run of a node, which its children join.
    fn node_run(&self, node: &AetherAgentId) -> Option<AetherRunId> {
        let created = self.node_by_key.values().find(|n| n.agent == *node)?;
        Some(created.run.clone())
    }
}

/// Aether's `invalid_argument` for a key replayed with another frame.
fn conflict(key: &str) -> ArchonError {
    ArchonError::Invalid(format!(
        "aether: idempotency_key `{key}` already created an agent; a different request needs a new key"
    ))
}

/// Aether's `invalid_argument` for a child scope wider than its parent's.
fn widens(parent: &AetherAgentId) -> ArchonError {
    ArchonError::Invalid(format!(
        "aether: child scope must narrow its parent's: {parent} denies the network"
    ))
}

impl FakeBackend {
    pub fn set_host_context_supported(&self, supported: bool) {
        self.state().host_context_supported = supported;
    }

    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Record a state check of `agent`, then wait out any hold on it.
    async fn check_state(&self, agent: &AetherAgentId) {
        let hold = {
            let mut state = self.state();
            state.live_checks.push(agent.clone());
            state.live_holds.get(agent).cloned()
        };
        if let Some(gate) = hold {
            let _open = gate.acquire().await.expect("the hold's gate stays open");
        }
    }

    /// The next `spawn` calls fail with these errors, in order.
    pub fn fail_next(&self, error: ArchonError) {
        self.state().failures.push_back(error);
    }

    /// The next `cancel` calls fail with these errors, in order.
    pub fn fail_next_cancel(&self, error: ArchonError) {
        self.state().cancel_failures.push_back(error);
    }

    /// A cancel of `agent` is accepted but, being cooperative, leaves it
    /// live (`is_live`) until `kill`.
    pub fn cancel_slowly(&self, agent: &AetherAgentId) {
        self.state().slow_cancels.insert(agent.clone());
    }

    /// The next `task_outcome` calls fail with these errors, in order.
    pub fn fail_next_outcome(&self, error: ArchonError) {
        self.state().outcome_failures.push_back(error);
    }

    /// The next `spawn` creates its agent but the reply is lost
    /// (`Unavailable`), like Aether acting before the daemon crashed.
    pub fn lose_next_reply(&self) {
        self.state().lost_replies += 1;
    }

    /// Every `spawn` call, including repeats and refused ones.
    pub fn requests(&self) -> Vec<SpawnRequest> {
        self.state().requests.clone()
    }

    /// What each checked create was checked on (`AgentBackend::spawn_on`).
    pub fn checked(&self) -> Vec<archon_core::ports::CheckedOn> {
        self.state().checked.clone()
    }

    /// Distinct agents created (one per idempotency key).
    pub fn created(&self) -> usize {
        self.state().by_key.len()
    }

    /// The agent created under idempotency key `key`, whether or not its
    /// reply reached Archon.
    pub fn created_for(&self, key: &str) -> Option<AetherAgentId> {
        let state = self.state();
        state.by_key.get(key).map(|spawned| spawned.agent.clone())
    }

    pub fn cancelled(&self) -> Vec<AetherAgentId> {
        self.state().cancelled.clone()
    }

    pub fn cancel_reasons(&self) -> Vec<(AetherAgentId, String)> {
        self.state().cancel_reasons.clone()
    }

    /// Every request about or to `agent` (its pulse, quota block or
    /// descendants, its cancel, a message to it) answers only after `delay`.
    pub fn slow_answers(&self, agent: &AetherAgentId, delay: std::time::Duration) {
        self.state().slow_answers.insert(agent.clone(), delay);
    }

    pub fn quota_reads(&self) -> Vec<AetherAgentId> {
        self.state().quota_reads.clone()
    }

    /// Every agent `archive` cleared from the view, in order, repeats included.
    pub fn archived(&self) -> Vec<AetherAgentId> {
        self.state().archived.clone()
    }

    /// The next `archive` calls fail with these errors, in order.
    pub fn fail_next_archive(&self, error: ArchonError) {
        self.state().archive_failures.push_back(error);
    }

    /// The next `archive` of `agent` fails with `error`, whenever it comes.
    pub fn fail_next_archive_of(&self, agent: &AetherAgentId, error: ArchonError) {
        let earlier = (self.state().archive_refusals).insert(agent.clone(), error);
        assert!(earlier.is_none(), "one refusal per agent");
    }

    /// Every agent `archive` was asked about, refused ones included.
    pub fn archive_calls(&self) -> Vec<AetherAgentId> {
        self.state().archive_calls.clone()
    }

    /// Hold every `archive` of `agent`, once recorded, until the returned
    /// gate gets a permit.
    pub fn hold_archive(&self, agent: &AetherAgentId) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let earlier = (self.state().archive_holds).insert(agent.clone(), gate.clone());
        assert!(earlier.is_none(), "one hold per agent");
        gate
    }

    /// Hold every `is_live` of `agent`, once recorded, until the returned
    /// gate gets a permit.
    pub fn hold_live_check(&self, agent: &AetherAgentId) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let earlier = (self.state().live_holds).insert(agent.clone(), gate.clone());
        assert!(earlier.is_none(), "one hold per agent");
        gate
    }

    /// Every `archive` answers only after `each`.
    pub fn slow_archives(&self, each: std::time::Duration) {
        self.state().archive_delay = each;
    }

    /// The next `update_agent` calls fail with these errors, in order.
    pub fn fail_next_update(&self, error: ArchonError) {
        self.state().update_failures.push_back(error);
    }

    /// Every update a live agent took, oldest first.
    pub fn updates(&self) -> Vec<(AetherAgentId, AgentUpdate)> {
        self.state().updates.clone()
    }

    pub fn keyed_update_calls(&self) -> Vec<String> {
        self.state().update_calls.clone()
    }

    /// Every agent `interrupt` was asked to stop, in order.
    pub fn interrupts(&self) -> Vec<AetherAgentId> {
        self.state().interrupts.clone()
    }

    /// `task`'s objective assigns `assignment` (`role`, `head`, `base`).
    pub fn set_review_assignment(&self, task: &AetherTaskId, assignment: serde_json::Value) {
        assert!(assignment.is_object(), "an assignment maps its labels");
        self.state().assignments.insert(task.clone(), assignment);
    }

    /// `task`'s agent ended its turn in text, without `complete_task`.
    pub fn end_in_text(&self, task: &AetherTaskId) {
        self.state().text_ends.insert(task.clone());
    }

    /// The next `ended_in_text` read fails with `error`.
    pub fn fail_next_text_end_read(&self, error: ArchonError) {
        self.state().text_end_failures.push_back(error);
    }

    /// `agent_turn` reports `turn` for `agent` from now on.
    pub fn set_turn(&self, agent: &AetherAgentId, turn: AgentTurn) {
        self.state().turn_status.insert(agent.clone(), turn);
    }

    /// The next `agent_turn` fails with `error`.
    pub fn fail_next_turn_read(&self, error: ArchonError) {
        self.state().turn_failures.push_back(error);
    }

    /// The next `reopen` fails with `error` and wakes nothing.
    pub fn fail_next_reopen(&self, error: ArchonError) {
        self.state().reopen_failures.push_back(error);
    }

    /// The key of every `reopen` that reached Aether, replays included.
    pub fn reopen_keys(&self) -> Vec<String> {
        self.state().reopen_keys.clone()
    }

    /// Every accepted `reopen`: agent, message and key.
    pub fn reopens(&self) -> Vec<(AetherAgentId, String, String)> {
        self.state().reopens.clone()
    }

    /// `reopen` restarts from the checkpoint (past the resume window), or
    /// refuses as an Aether older than 1.5.4.
    pub fn reopen_as(&self, from_checkpoint: bool, unsupported: bool) {
        let mut state = self.state();
        state.reopen_from_checkpoint = from_checkpoint;
        state.reopen_unsupported = unsupported;
    }

    /// `agent_turn` shows `agent` on no task, as a kept agent between attempts.
    pub fn on_no_task(&self, agent: &AetherAgentId) {
        self.state().on_no_task.insert(agent.clone());
    }

    /// Aether shows every agent with no engine session, as past its resume window.
    pub fn sessionless(&self) {
        self.state().sessionless = true;
    }

    /// The next `reopen` wakes the agent, but the caller hears only an error.
    pub fn lose_next_reopen_reply(&self) {
        self.state().reopen_reply_lost = true;
    }

    /// Hold the next `reopen` until the returned gate gets a permit.
    pub fn hold_next_reopen(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let earlier = self.state().reopen_hold.replace(gate.clone());
        assert!(earlier.is_none(), "one reopen hold at a time");
        gate
    }

    /// How many `reopen` calls have reached a hold's gate.
    pub fn calls_held(&self) -> u32 {
        self.state().calls_held
    }

    /// `task_outcome` reports this for `task` from now on.
    pub fn settle_task(&self, task: &AetherTaskId, outcome: StageOutcome) {
        self.state().outcomes.insert(task.clone(), outcome);
    }

    /// The kept `agent` ended the turn it was resumed in with `outcome`;
    /// `resumed_outcome` reports it until the agent is resumed again.
    pub fn answer(&self, agent: &AetherAgentId, outcome: StageOutcome) {
        self.state().answers.insert(agent.clone(), outcome);
    }

    /// The next `create_run_node` calls fail with these errors, in order.
    pub fn fail_next_node(&self, error: ArchonError) {
        self.state().node_failures.push_back(error);
    }

    /// The next `create_run_node` creates its node but the reply is lost
    /// (`Unavailable`).
    pub fn lose_next_node_reply(&self) {
        self.state().lost_node_replies += 1;
    }

    /// Aether recorded `key` from a daemon that created stage agents as
    /// roots: the frame it holds names no parent and no network, so only a
    /// replay without them is the same request, and the agent sits in a
    /// run of its own. That daemon created no run node either.
    pub fn recorded_as_root(&self, key: &str) {
        let mut state = self.state();
        let recorded = state.recorded.get_mut(key).expect("a created key");
        recorded.parent = None;
        recorded.network = None;
        let root = AetherRunId::parse("run_root").expect("run id");
        state.by_key.get_mut(key).expect("a created key").run = root;
        state.node_by_key.clear();
        state.node_recorded.clear();
        state.node_requests.clear();
    }

    /// Every `create_run_node` call, including repeats.
    pub fn node_requests(&self) -> Vec<RunNodeRequest> {
        self.state().node_requests.clone()
    }

    /// The earlier nodes each run-node lookup left out, oldest lookup first.
    pub fn node_lookups(&self) -> Vec<Vec<AetherAgentId>> {
        self.state().node_lookups.clone()
    }

    /// Distinct run nodes created (one per idempotency key).
    pub fn nodes_created(&self) -> usize {
        self.state().node_by_key.len()
    }

    /// Run node ids in creation order.
    pub fn node_ids(&self) -> Vec<AetherAgentId> {
        let state = self.state();
        let mut ids: Vec<&AetherAgentId> = state.node_by_key.values().map(|n| &n.agent).collect();
        ids.sort();
        ids.into_iter().cloned().collect()
    }

    /// Every agent `is_live` was asked about, in order, since the last
    /// `take_live_checks`.
    pub fn take_live_checks(&self) -> Vec<AetherAgentId> {
        std::mem::take(&mut self.state().live_checks)
    }

    /// Aether names `agent`'s state as one Archon does not know, or none:
    /// `is_live` and `is_stopped` both say no.
    pub fn report_unknown_state(&self, agent: &AetherAgentId) {
        let mut state = self.state();
        assert!(state.knows(agent), "only a created agent has a state");
        state.unknown_state.insert(agent.clone());
    }

    /// Aether names `agent`'s state again as its own.
    pub fn report_known_state(&self, agent: &AetherAgentId) {
        let removed = self.state().unknown_state.remove(agent);
        assert!(removed, "only an unknown state becomes known");
    }

    /// Aether holds `agent` as failed, so `wake` revives it once.
    pub fn fail_agent(&self, agent: &AetherAgentId) {
        let mut state = self.state();
        assert!(state.knows(agent), "only a created agent fails");
        state.failed.insert(agent.clone());
        state.in_turn.remove(agent);
    }

    /// Every agent `wake` revived, in order.
    pub fn woken(&self) -> Vec<AetherAgentId> {
        self.state().woken.clone()
    }

    /// `provider`'s engine login fails, as `engine_login` says, until `log_in`.
    pub fn log_out(&self, provider: &str, why: &str) {
        let mut state = self.state();
        state.logged_out.insert(provider.to_owned(), why.to_owned());
    }

    /// `provider`'s engine login works again.
    pub fn log_in(&self, provider: &str) {
        self.state().logged_out.remove(provider);
    }

    /// Every engine `engine_login` probed, in order.
    pub fn login_probes(&self) -> Vec<String> {
        self.state().login_probes.clone()
    }

    /// Aether runs `agent` as the orchestrator: live until `kill` takes it.
    pub fn run_orchestrator(&self, agent: &AetherAgentId) {
        let mut state = self.state();
        assert!(!state.dead.contains(agent), "a killed agent stays dead");
        state.orchestrators.insert(agent.clone());
    }

    /// Aether forgot `agent`: `is_live` reports it dead from now on.
    pub fn kill(&self, agent: &AetherAgentId) {
        let mut state = self.state();
        assert!(state.knows(agent), "kill knows only created agents");
        state.dead.insert(agent.clone());
        state.in_turn.remove(agent);
    }

    /// Run `hook` once, right after the next `update_agent` is recorded.
    pub fn on_next_update(&self, hook: impl FnOnce() + Send + 'static) {
        self.state().update_hook = Some(Box::new(hook));
    }

    /// Run `hook` once, as Aether's network default is next read.
    pub fn on_next_network_default(&self, hook: impl FnOnce() + Send + 'static) {
        self.state().network_hook = Some(Box::new(hook));
    }

    /// Run `hook` once, as the host context is resolved after `skip` more
    /// lookups: the last lookup comes after the run node, before the create.
    pub fn on_host_context(&self, skip: usize, hook: impl FnOnce() + Send + 'static) {
        self.state().host_context_hook = Some((skip, Box::new(hook)));
    }

    /// Run `hook` once, as the next `interrupt` is made.
    pub fn on_next_interrupt(&self, hook: impl FnOnce() + Send + 'static) {
        self.state().interrupt_hook = Some(Box::new(hook));
    }

    /// `pulse` reports `pulse` for `agent`'s tree from now on.
    pub fn set_pulse(&self, agent: &AetherAgentId, pulse: TreePulse) {
        self.state().pulses.insert(agent.clone(), pulse);
    }

    /// `agent` reports `pulse` once its current pulse was read `reads` more
    /// times, as when Aether changes its state between two reads.
    pub fn set_pulse_after_reads(&self, agent: &AetherAgentId, reads: usize, pulse: TreePulse) {
        assert!(reads >= 1, "the current pulse is read at least once");
        let mut state = self.state();
        state
            .pulses_after_reads
            .insert(agent.clone(), (reads, pulse));
    }

    /// `network_default` reports `network` from now on: Aether's
    /// `[network] default` changed, as after a restart with a new config.
    pub fn set_network_default(&self, network: NetworkPolicy) {
        self.state().network_denied = network == NetworkPolicy::Denied;
    }

    /// The stage agent keeps running after its task settles, as an engine
    /// agent does while it ends its turn: `is_live` reports it live until
    /// `end_turn`, `cancel` or `kill`.
    pub fn hold_turn(&self, agent: &AetherAgentId) {
        let mut state = self.state();
        assert!(state.is_stage_agent(agent), "only stage agents take turns");
        state.in_turn.insert(agent.clone());
    }

    /// `open_tool_call` reports `call` for `agent` until its turn is
    /// interrupted.
    pub fn set_open_call(&self, agent: &AetherAgentId, call: OpenToolCall) {
        self.state().open_calls.insert(agent.clone(), call);
    }

    /// The next `send_message` calls fail with these errors, in order.
    pub fn fail_next_message(&self, error: ArchonError) {
        self.state().message_failures.push_back(error);
    }

    /// Hold the next `send_message` to `agent` until the returned gate gets a
    /// permit, later ones not; [`Self::messages_held`] counts the calls held.
    pub fn hold_next_message(&self, agent: &AetherAgentId) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let earlier = (self.state().message_holds).insert(agent.clone(), gate.clone());
        assert!(earlier.is_none(), "one hold per agent");
        gate
    }

    /// How many `send_message` calls have reached a hold's gate.
    pub fn messages_held(&self) -> u32 {
        self.state().messages_held
    }

    /// Messages delivered, once per idempotency key, oldest first.
    pub fn messages(&self) -> Vec<(AetherAgentId, String)> {
        let state = self.state();
        state
            .delivered
            .iter()
            .map(|(_, to, content)| (to.clone(), content.clone()))
            .collect()
    }

    /// What the kept agent of stage run `stage` was resumed with.
    pub fn resumed_with(&self, stage: &StageRun) -> String {
        let state = self.state();
        let told = |(key, _, _): &&(String, AetherAgentId, String)| key == stage.id.as_str();
        let (_, to, content) = state.delivered.iter().find(told).expect("a resume message");
        assert_eq!(Some(to), stage.aether_agent.as_ref(), "sent to its agent");
        content.clone()
    }

    /// The images the message under `key` carried.
    pub fn message_attachments(&self, key: &str) -> Vec<archon_core::attachment::ImageAttachment> {
        self.state()
            .attachments
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    /// Every `send_message` call's idempotency key, including repeats.
    pub fn message_calls(&self) -> Vec<String> {
        self.state().message_calls.clone()
    }

    /// Deliveries sent with `send_note`, as Archon's triggers: recipient, text.
    pub fn notes(&self) -> Vec<(AetherAgentId, String)> {
        let state = self.state();
        state
            .delivered
            .iter()
            .filter(|(key, ..)| state.note_keys.contains(key))
            .map(|(_, to, content)| (to.clone(), content.clone()))
            .collect()
    }

    /// Deliveries sent with `send_message`, which Aether labels an
    /// authenticated operator instruction: recipient, text.
    pub fn relayed(&self) -> Vec<(AetherAgentId, String)> {
        let state = self.state();
        state
            .delivered
            .iter()
            .filter(|(key, ..)| !state.note_keys.contains(key))
            .map(|(_, to, content)| (to.clone(), content.clone()))
            .collect()
    }

    /// The held stage agent's turn ended: it is `completed` in Aether.
    pub fn end_turn(&self, agent: &AetherAgentId) {
        let held = self.state().in_turn.remove(agent);
        assert!(held, "end_turn ends a held turn: {agent}");
    }

    /// `parent` delegated to a new reviewer running `model`, live until
    /// `end_delegated`: like Aether, a cancel of its parent only asks it to end.
    pub fn delegate(&self, parent: &AetherAgentId, model: &str) -> AetherAgentId {
        self.delegate_as(parent, model, "reviewer")
    }

    pub fn set_delegated_effort(&self, agent: &AetherAgentId, effort: Option<Effort>) {
        let mut state = self.state();
        let child = state
            .delegated
            .iter_mut()
            .find(|d| &d.agent == agent)
            .unwrap();
        assert_eq!(child.state, DescendantState::Live);
        child.effort = effort;
    }

    pub fn set_delegated_model(&self, agent: &AetherAgentId, model: &str) {
        let mut state = self.state();
        let child = state
            .delegated
            .iter_mut()
            .find(|d| &d.agent == agent)
            .unwrap();
        assert_eq!(child.state, DescendantState::Live);
        child.model = model.parse().expect("model");
    }

    /// [`Self::delegate`] with the child's `role`.
    pub fn delegate_as(&self, parent: &AetherAgentId, model: &str, role: &str) -> AetherAgentId {
        let mut state = self.state();
        let known = state.knows(parent) || state.delegated.iter().any(|d| d.agent == *parent);
        assert!(known, "only a created agent delegates: {parent}");
        state.next_delegated += 1;
        let n = state.next_delegated;
        // As Aether names an agent: `agt_` and the 26 characters of a ULID.
        let agent = AetherAgentId::parse(&format!("agt_{n:026}")).expect("agent id");
        let task = AetherTaskId::parse(&format!("tsk_child{n:04}")).expect("task id");
        assert!(state.delegated.iter().all(|d| d.agent != agent));
        state.event_order.push(Event::Created(agent.clone()));
        state.delegated.push(Descendant {
            agent: agent.clone(),
            parent: parent.clone(),
            model: model.parse().expect("model"),
            role: role.to_owned(),
            effort: Some(Effort::Medium),
            state: DescendantState::Live,
            task: Some(task),
            deadline: None,
            cost_budget_usd: None,
        });
        agent
    }

    /// The delegated `agent` completed its task with `structured` as its
    /// result, as a reviewer returns its verdict.
    pub fn complete_delegated(&self, agent: &AetherAgentId, structured: serde_json::Value) {
        self.complete_delegated_with(
            agent,
            StageOutcome::Completed {
                summary: reviewer_summary(&structured),
                structured: Some(structured),
            },
        );
    }

    /// The delegated `agent`'s task completed with `structured`, while Aether
    /// still lists the agent live, as it does until its `agent.completed`.
    pub fn settle_delegated_task(&self, agent: &AetherAgentId, structured: serde_json::Value) {
        let mut state = self.state();
        let delegated = state.delegated.iter().find(|d| d.agent == *agent);
        let delegated = delegated.expect("a delegated agent");
        assert_eq!(
            delegated.state,
            DescendantState::Live,
            "its agent has not ended"
        );
        let task = delegated
            .task
            .clone()
            .expect("a delegated agent has a task");
        let outcome = StageOutcome::Completed {
            summary: reviewer_summary(&structured),
            structured: Some(structured),
        };
        state.settle(task, outcome);
    }

    /// The model of an in-flight turn may differ from the agent's current model.
    pub fn record_review_model(&self, task: &AetherTaskId, model: &str) {
        self.state()
            .review_models
            .insert(task.clone(), model.parse().expect("a review model"));
    }

    /// The delegated `agent` completed with Aether's recorded outcome.
    pub fn complete_delegated_with(&self, agent: &AetherAgentId, outcome: StageOutcome) {
        assert!(matches!(outcome, StageOutcome::Completed { .. }));
        let mut state = self.state();
        let delegated = state.delegated.iter_mut().find(|d| d.agent == *agent);
        let delegated = delegated.expect("a delegated agent");
        delegated.state = DescendantState::Completed;
        let task = delegated
            .task
            .clone()
            .expect("a delegated agent has a task");
        state.settle(task, outcome);
    }

    /// The delegated `agent`'s task ended with `outcome`, failed or cancelled,
    /// and Aether lists it stopped.
    pub fn stop_delegated(&self, agent: &AetherAgentId, outcome: StageOutcome) {
        assert!(
            !matches!(outcome, StageOutcome::Completed { .. }),
            "a stopped task did not complete"
        );
        let mut state = self.state();
        let delegated = state.delegated.iter_mut().find(|d| d.agent == *agent);
        let delegated = delegated.expect("a delegated agent");
        delegated.state = DescendantState::Stopped;
        let task = delegated
            .task
            .clone()
            .expect("a delegated agent has a task");
        state.settle(task, outcome);
    }

    /// Aether lists the delegated `agent` completed with no settled task.
    pub fn unsettle_delegated(&self, agent: &AetherAgentId) {
        let mut state = self.state();
        let delegated = state.delegated.iter_mut().find(|d| d.agent == *agent);
        let delegated = delegated.expect("a delegated agent");
        delegated.state = DescendantState::Completed;
        let task = delegated.task.clone();
        let task = task.expect("only a task can stay unsettled");
        state.outcomes.remove(&task);
    }

    /// Aether answers every read of the delegated `agent`'s result with `error`.
    pub fn unreadable_delegated(&self, agent: &AetherAgentId, error: &str) {
        let mut state = self.state();
        let delegated = state.delegated.iter().find(|d| d.agent == *agent);
        let task = delegated.and_then(|d| d.task.clone());
        let task = task.expect("a delegated agent has a task");
        state.unreadable.insert(task, error.to_owned());
    }

    /// The delegated agent's own deadline is `at`, as copied at its spawn.
    pub fn limit_delegated(&self, agent: &AetherAgentId, at: Timestamp) {
        let mut state = self.state();
        let delegated = state.delegated.iter_mut().find(|d| d.agent == *agent);
        delegated.expect("a delegated agent").deadline = Some(at);
    }

    /// The delegated agent ended as `ended`.
    pub fn end_delegated(&self, agent: &AetherAgentId, ended: DescendantState) {
        assert_ne!(ended, DescendantState::Live, "an ended agent is not live");
        let mut state = self.state();
        let delegated = state.delegated.iter_mut().find(|d| d.agent == *agent);
        delegated.expect("a delegated agent").state = ended;
    }

    /// Aether no longer lists the delegated `agent` among any descendants.
    pub fn forget_delegated(&self, agent: &AetherAgentId) {
        let mut state = self.state();
        let before = state.delegated.len();
        state.delegated.retain(|d| d.agent != *agent);
        assert_eq!(state.delegated.len() + 1, before, "a delegated agent");
    }

    /// The next `descendants` calls fail with these errors, in order.
    pub fn fail_next_descendants(&self, error: ArchonError) {
        self.state().descendant_failures.push_back(error);
    }

    /// The next `pulse` calls fail with these errors, in order.
    pub fn fail_next_pulse(&self, error: ArchonError) {
        self.state().pulse_failures.push_back(error);
    }

    /// The next `is_live` call fails with `error`.
    pub fn fail_next_live_check(&self, error: ArchonError) {
        self.state().live_failures.push_back(error);
    }

    /// Aether answers `agent`'s pulse with nothing, as for an agent it forgot
    /// between two reads, while `is_live` still says live.
    pub fn forget_pulse(&self, agent: &AetherAgentId) {
        self.state().forgotten_pulses.insert(agent.clone());
    }

    /// The next `clear_inspection` calls fail with these errors, in order.
    pub fn fail_next_inspection(&self, error: ArchonError) {
        self.state().inspection_failures.push_back((error, false));
    }

    /// The next `clear_inspection` finds the agent resumed by another client
    /// since the tree was read, and is refused with `error`.
    pub fn resume_elsewhere_before_next_inspection(&self, error: ArchonError) {
        self.state().inspection_failures.push_back((error, true));
    }

    /// The leads whose trees `clear_inspection` resumed, with the note each got.
    pub fn inspections_cleared(&self) -> Vec<(AetherAgentId, String)> {
        self.state().inspections_cleared.clone()
    }

    /// The key of every `clear_inspection` call, in order.
    pub fn inspection_keys(&self) -> Vec<String> {
        self.state().inspection_keys.clone()
    }

    /// The agents Aether holds paused now.
    pub fn paused(&self) -> Vec<AetherAgentId> {
        self.state().paused.keys().cloned().collect()
    }

    /// Someone other than Archon holds `agent` under a subtree pause of its
    /// tree's root, as an archond before 1.7.2 did (`true`), or resumes it alone.
    pub fn pause_outside(&self, agent: &AetherAgentId, paused: bool) {
        let mut state = self.state();
        let root = state.root_of(agent);
        if paused {
            state.paused.insert(agent.clone(), Some(root));
        } else {
            state.paused.remove(agent);
        }
    }

    /// Someone other than Archon pauses `agent` alone (`via` is `None`) or
    /// under a subtree pause rooted at `via`, an agent above its tree.
    pub fn pause_outside_via(&self, agent: &AetherAgentId, via: Option<&AetherAgentId>) {
        let mut state = self.state();
        assert_ne!(via, Some(&state.root_of(agent)), "`pause_outside` is that");
        state.paused.insert(agent.clone(), via.cloned());
    }

    /// `helper` runs beneath `lead`: a pause or resume of its tree reaches it.
    pub fn add_helper(&self, lead: &AetherAgentId, helper: &AetherAgentId) {
        let mut state = self.state();
        let helpers = state.helpers.entry(lead.clone()).or_default();
        helpers.push(helper.clone());
    }

    /// Hold the next `clear_inspection` until the gate opens; `calls_held` counts it.
    pub fn hold_next_inspection_clear(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.state().inspection_hold = Some(gate.clone());
        gate
    }

    /// The key of every `pause_tree` call for `agent`, repeats included.
    pub fn pause_keys(&self, agent: &AetherAgentId) -> Vec<String> {
        self.pause_calls_of(agent, true)
    }

    /// The key of every `resume_tree` call for `agent`, repeats included.
    pub fn resume_keys(&self, agent: &AetherAgentId) -> Vec<String> {
        self.pause_calls_of(agent, false)
    }

    fn pause_calls_of(&self, agent: &AetherAgentId, pause: bool) -> Vec<String> {
        let state = self.state();
        let of = |(is_pause, root, _): &&(bool, AetherAgentId, String)| {
            *is_pause == pause && root == agent
        };
        (state.pause_calls.iter().filter(of))
            .map(|(_, _, key)| key.clone())
            .collect()
    }

    /// The next `pause_tree` calls fail with these errors, pausing nothing.
    pub fn fail_next_pause(&self, error: ArchonError) {
        self.state().pause_failures.push_back(error);
    }

    /// The next `resume_tree` calls fail with these errors, resuming nothing.
    pub fn fail_next_tree_resume(&self, error: ArchonError) {
        self.state().resume_failures.push_back(error);
    }

    /// The next `pause_tree` pauses the tree, and its answer is lost.
    pub fn lose_next_pause_reply(&self) {
        self.state().pause_reply_lost = true;
    }

    /// The next `resume_tree` resumes the tree, and its answer is lost.
    pub fn lose_next_tree_resume_reply(&self) {
        self.state().resume_reply_lost = true;
    }

    /// Hold the next `pause_tree` until the gate opens; `calls_held` counts it.
    pub fn hold_next_pause(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.state().pause_hold = Some(gate.clone());
        gate
    }

    /// Hold the next `open_tool_call` until the gate opens; `calls_held` counts it.
    pub fn hold_next_open_call(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.state().open_call_hold = Some(gate.clone());
        gate
    }

    /// A spent provider suspends `agent`, as Aether holds it until a resume.
    pub fn suspend(&self, agent: &AetherAgentId) {
        self.state().suspended.insert(agent.clone());
    }

    /// `agent`'s turn ends between Archon's read of its tree and the resume
    /// of it alone that follows.
    pub fn end_at_resume(&self, agent: &AetherAgentId) {
        self.state().ends_at_resume.insert(agent.clone());
    }

    /// `lead` delegates `helper` just as its next resume of it alone lands:
    /// the helper is born under the subtree pause still rooted at the lead.
    pub fn delegate_at_resume(&self, lead: &AetherAgentId, helper: &AetherAgentId) {
        self.state().born_at_resume = Some((lead.clone(), helper.clone()));
    }

    /// The next `tree_pause` reads fail with these errors.
    pub fn fail_next_tree_read(&self, error: ArchonError) {
        self.state().tree_read_failures.push_back(error);
    }

    /// The next `pause_tree` pauses the tree, and its keyed answer does not decode.
    pub fn garble_next_pause_reply(&self) {
        self.state().pause_reply_garbled = true;
    }

    /// The agents whose provider suspension a resume lifted.
    pub fn suspensions_lifted(&self) -> Vec<AetherAgentId> {
        self.state().suspensions_lifted.clone()
    }

    /// Hold every spawn whose objective contains `text` until the returned
    /// gate gets a permit.
    pub fn stall_spawns(&self, text: &str) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.state().stalls.push((text.to_owned(), gate.clone()));
        gate
    }

    /// Hold the `descendants` call after the next `skip` ones, once
    /// recorded, until the gate opens.
    pub fn hold_descendants_after(&self, skip: usize) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.state().descendant_hold = Some((skip, gate.clone()));
        gate
    }

    /// Every agent `descendants` was asked about, in order.
    pub fn descendant_checks(&self) -> Vec<AetherAgentId> {
        self.state().descendant_checks.clone()
    }

    /// Aether's event head is `seq`, as a kept agent's resume reads it.
    pub fn set_event_watermark(&self, seq: u64) {
        assert!(seq > 0, "Aether event sequences are one-based");
        self.state().event_watermark = Some(seq);
    }
}

/// A plain enqueue of `title` into `pipeline` of the repository `repo`.
pub fn enqueue_request(
    repo: &str,
    pipeline: &str,
    title: &str,
    model_plan: ModelPlan,
) -> EnqueueRequest {
    EnqueueRequest {
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(repo.into())),
        pipeline: Some(pipeline.into()),
        title: title.into(),
        brief: format!("brief for {title}"),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: model_plan.into(),
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: Default::default(),
        origin: None,
    }
}

fn garbled_pause_reply() -> ArchonError {
    ArchonError::Protocol("`pause_tree` reply did not decode: missing field `paused`".into())
}

#[async_trait]
impl AgentBackend for FakeBackend {
    async fn event_watermark(&self) -> Result<Option<u64>, ArchonError> {
        Ok(self.state().event_watermark)
    }
    async fn find_spawn(
        &self,
        request: &SpawnRequest,
    ) -> Result<Option<SpawnedAgent>, ArchonError> {
        Ok(self.state().by_key.get(&request.idempotency_key).cloned())
    }
    async fn find_run_node(
        &self,
        request: &RunNodeRequest,
        earlier: &[AetherAgentId],
    ) -> Result<Option<CreatedNode>, ArchonError> {
        let mut state = self.state();
        state.node_lookups.push(earlier.to_vec());
        Ok(state.node_by_key.get(&request.idempotency_key).cloned())
    }

    async fn host_context(
        &self,
        requested: archon_core::config::HostContext,
    ) -> Result<archon_core::config::HostContext, ArchonError> {
        let hook = {
            let mut state = self.state();
            match state.host_context_hook.take() {
                Some((0, hook)) => Some(hook),
                Some((skip, hook)) => {
                    state.host_context_hook = Some((skip - 1, hook));
                    None
                }
                None => None,
            }
        };
        if let Some(hook) = hook {
            hook();
        }
        Ok(if self.state().host_context_supported {
            requested
        } else {
            archon_core::config::HostContext::Full
        })
    }

    async fn spawn_on(
        &self,
        request: SpawnRequest,
        checked: archon_core::ports::CheckedOn,
    ) -> Result<SpawnedAgent, ArchonError> {
        self.state().checked.push(checked);
        self.spawn(request).await
    }

    async fn spawn(&self, request: SpawnRequest) -> Result<SpawnedAgent, ArchonError> {
        let stalled = self.state().stalls.iter().find_map(|(text, gate)| {
            request
                .objective
                .contains(text.as_str())
                .then(|| gate.clone())
        });
        if let Some(gate) = stalled {
            let _open = gate.acquire().await.expect("a stall gate is never closed");
        }
        let mut state = self.state();
        state.requests.push(request.clone());
        if let Some(error) = state.failures.pop_front() {
            return Err(error);
        }
        if let Some(existing) = state.by_key.get(&request.idempotency_key) {
            if state.recorded[&request.idempotency_key] != request {
                return Err(conflict(&request.idempotency_key));
            }
            return Ok(existing.clone());
        }
        let network = request.network.unwrap_or(state.network_default());
        if let Some(parent) = &request.parent
            && state.node_network(parent) == Some(NetworkPolicy::Denied)
            && network == NetworkPolicy::Allowed
        {
            return Err(widens(parent));
        }
        state.next += 1;
        let n = state.next;
        let run = request
            .attach_run
            .clone()
            .or_else(|| state.node_run(request.parent.as_ref()?))
            .unwrap_or_else(|| AetherRunId::parse(&format!("run_{n:04}")).expect("run id"));
        let spawned = SpawnedAgent {
            agent: AetherAgentId::parse(&format!("agt_{n:04}")).expect("agent id"),
            task: AetherTaskId::parse(&format!("tsk_{n:04}")).expect("task id"),
            run,
        };
        state
            .by_key
            .insert(request.idempotency_key.clone(), spawned.clone());
        state
            .recorded
            .insert(request.idempotency_key.clone(), request);
        if state.lost_replies > 0 {
            state.lost_replies -= 1;
            return Err(ArchonError::Unavailable("reply lost".into()));
        }
        Ok(spawned)
    }

    async fn create_run_node(&self, request: RunNodeRequest) -> Result<CreatedNode, ArchonError> {
        let mut state = self.state();
        state.node_requests.push(request.clone());
        if let Some(error) = state.node_failures.pop_front() {
            return Err(error);
        }
        if let Some(existing) = state.node_by_key.get(&request.idempotency_key) {
            if state.node_recorded[&request.idempotency_key] != request {
                return Err(conflict(&request.idempotency_key));
            }
            return Ok(existing.clone());
        }
        state.next_node += 1;
        let n = state.next_node;
        let run = request
            .attach_run
            .clone()
            .unwrap_or_else(|| AetherRunId::parse(&format!("run_node{n:04}")).expect("run id"));
        let agent = CreatedNode {
            agent: AetherAgentId::parse(&format!("agt_node{n:04}")).expect("id"),
            run,
        };
        state
            .node_by_key
            .insert(request.idempotency_key.clone(), agent.clone());
        state
            .node_recorded
            .insert(request.idempotency_key.clone(), request);
        if state.lost_node_replies > 0 {
            state.lost_node_replies -= 1;
            return Err(ArchonError::Unavailable("node reply lost".into()));
        }
        Ok(agent)
    }

    async fn network_default(&self) -> Result<NetworkPolicy, ArchonError> {
        let hook = self.state().network_hook.take();
        if let Some(hook) = hook {
            hook();
        }
        Ok(self.state().network_default())
    }

    async fn is_live(&self, agent: &AetherAgentId) -> Result<bool, ArchonError> {
        self.check_state(agent).await;
        if let Some(error) = self.state().live_failures.pop_front() {
            return Err(error);
        }
        Ok(self.state().holds_live(agent))
    }

    async fn is_stopped(&self, agent: &AetherAgentId) -> Result<bool, ArchonError> {
        self.check_state(agent).await;
        let state = self.state();
        Ok(!state.unknown_state.contains(agent) && !state.holds_live(agent))
    }

    async fn wake(&self, agent: &AetherAgentId) -> Result<(), ArchonError> {
        let mut state = self.state();
        if state.dead.contains(agent) || !state.failed.remove(agent) {
            return Err(ArchonError::Invalid(format!(
                "aether: agent {agent} did not fail; only a failed agent is woken"
            )));
        }
        state.woken.push(agent.clone());
        Ok(())
    }

    async fn reopen(
        &self,
        agent: &AetherAgentId,
        message: &str,
        key: &str,
    ) -> Result<archon_core::ports::Reopened, ArchonError> {
        let hold = {
            let mut state = self.state();
            let hold = state.reopen_hold.take();
            state.calls_held += u32::from(hold.is_some());
            hold
        };
        if let Some(gate) = hold {
            let _open = gate.acquire().await.expect("the hold's gate stays open");
        }
        let mut state = self.state();
        if state.reopen_unsupported {
            return Err(ArchonError::Aether(
                "resuming an agent needs Aether 1.5.4 or later; aetherd 1.5.3 does not serve a \
                 wake with a message"
                    .into(),
            ));
        }
        if let Some(error) = state.reopen_failures.pop_front() {
            return Err(error);
        }
        assert!(
            !message.is_empty() && !key.is_empty(),
            "a reopen is keyed and says something"
        );
        state.reopen_keys.push(key.to_owned());
        let task = match state.reopened_by_key.get(key) {
            Some(task) => task.clone(),
            None => {
                state.next += 1;
                let task =
                    AetherTaskId::parse(&format!("tsk_reopen{:04}", state.next)).expect("task id");
                state.reopened_by_key.insert(key.to_owned(), task.clone());
                state
                    .reopens
                    .push((agent.clone(), message.to_owned(), key.to_owned()));
                // A finished child reopens live on the new task, as Aether lists it.
                if let Some(child) = state.delegated.iter_mut().find(|d| d.agent == *agent) {
                    child.state = DescendantState::Live;
                    child.task = Some(task.clone());
                }
                task
            }
        };
        if std::mem::take(&mut state.reopen_reply_lost) {
            return Err(ArchonError::Unavailable(
                "aetherd closed the connection".into(),
            ));
        }
        Ok(archon_core::ports::Reopened {
            task,
            session: !state.reopen_from_checkpoint && !state.sessionless,
        })
    }

    async fn ended_in_text(&self, task: &AetherTaskId) -> Result<bool, ArchonError> {
        let mut state = self.state();
        if let Some(error) = state.text_end_failures.pop_front() {
            return Err(error);
        }
        Ok(state.text_ends.contains(task))
    }

    async fn review_assignment(
        &self,
        task: &AetherTaskId,
    ) -> Result<serde_json::Value, ArchonError> {
        let assigned = self.state().assignments.get(task).cloned();
        Ok(assigned.unwrap_or_default())
    }

    async fn archive(&self, agent: &AetherAgentId) -> Result<(), ArchonError> {
        let (hold, delay) = {
            let mut state = self.state();
            state.archive_calls.push(agent.clone());
            (state.archive_holds.get(agent).cloned(), state.archive_delay)
        };
        if let Some(gate) = hold {
            let _open = gate.acquire().await.expect("the hold's gate stays open");
        }
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let mut state = self.state();
        if let Some(error) = state.archive_failures.pop_front() {
            return Err(error);
        }
        if let Some(error) = state.archive_refusals.remove(agent) {
            return Err(error);
        }
        let delegated_live =
            (state.delegated.iter()).any(|d| d.agent == *agent && d.state == DescendantState::Live);
        let stage_live = state.is_node(agent)
            || state.in_turn.contains(agent)
            || state.is_kept(agent)
            || state.woken.contains(agent);
        // A failed agent is finished work until `wake` revives it.
        let ended = state.dead.contains(agent) || state.failed.contains(agent);
        if delegated_live || (stage_live && !ended) {
            return Err(ArchonError::Invalid(format!(
                "aether: agent {agent} is live; only finished work can be cleared from the view"
            )));
        }
        state.archived.push(agent.clone());
        Ok(())
    }

    async fn engine_login(&self, provider: &str) -> Result<Option<String>, ArchonError> {
        let mut state = self.state();
        state.login_probes.push(provider.to_owned());
        Ok(state.logged_out.get(provider).cloned())
    }

    async fn cancel(&self, agent: &AetherAgentId, reason: &str) -> Result<(), ArchonError> {
        let delay = self.state().slow_answers.get(agent).copied();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let mut state = self.state();
        state
            .cancel_reasons
            .push((agent.clone(), reason.to_owned()));
        if let Some(error) = state.cancel_failures.pop_front() {
            return Err(error);
        }
        state.cancelled.push(agent.clone());
        if state.slow_cancels.contains(agent) {
            state.in_turn.insert(agent.clone());
            return Ok(());
        }
        state.dead.insert(agent.clone());
        state.in_turn.remove(agent);
        if state.is_node(agent) {
            let children: Vec<_> = state
                .by_key
                .iter()
                .filter_map(|(key, child)| {
                    (state.recorded[key].parent.as_ref() == Some(agent))
                        .then_some(child.agent.clone())
                })
                .collect();
            for child in children {
                if !state.slow_cancels.contains(&child) {
                    state.dead.insert(child.clone());
                    state.in_turn.remove(&child);
                }
            }
        }
        Ok(())
    }

    async fn update_agent(
        &self,
        agent: &AetherAgentId,
        update: AgentUpdate,
    ) -> Result<(), ArchonError> {
        assert!(!update.is_empty(), "an update changes something");
        let mut state = self.state();
        if let Some(error) = state.update_failures.pop_front() {
            return Err(error);
        }
        let helper = state
            .delegated
            .iter()
            .any(|d| d.agent == *agent && d.state == DescendantState::Live);
        if !(state.knows(agent) || helper) || state.dead.contains(agent) {
            return Err(ArchonError::NotFound(format!(
                "aether: no live agent {agent}"
            )));
        }
        if let Some(choice) = &update.choice
            && let Some(child) = state.delegated.iter_mut().find(|d| d.agent == *agent)
        {
            child.model = choice.model.clone();
            child.effort = Some(choice.effort);
        }
        state.updates.push((agent.clone(), update));
        let hook = state.update_hook.take();
        drop(state);
        if let Some(hook) = hook {
            hook();
        }
        Ok(())
    }

    async fn update_agent_keyed(
        &self,
        agent: &AetherAgentId,
        update: AgentUpdate,
        key: &str,
    ) -> Result<(), ArchonError> {
        assert!(!key.is_empty(), "a keyed update has a key");
        let seen = {
            let mut state = self.state();
            state.update_calls.push(key.to_owned());
            state.update_keys.contains(key)
        };
        if seen {
            return Ok(());
        }
        self.update_agent(agent, update).await?;
        self.state().update_keys.insert(key.to_owned());
        Ok(())
    }

    /// Ends a held turn, as Aether's interrupt does.
    async fn interrupt(&self, agent: &AetherAgentId) -> Result<bool, ArchonError> {
        let hook = {
            let mut state = self.state();
            state.interrupts.push(agent.clone());
            state.interrupt_hook.take()
        };
        if let Some(hook) = hook {
            hook();
        }
        let mut state = self.state();
        if !state.knows(agent) {
            return Err(ArchonError::NotFound(format!("aether: no agent {agent}")));
        }
        state.open_calls.remove(agent);
        Ok(state.in_turn.remove(agent))
    }

    async fn descendants(&self, agent: &AetherAgentId) -> Result<Vec<Descendant>, ArchonError> {
        let delay = self.state().slow_answers.get(agent).copied();
        if let Some(delay) = delay {
            // Two requests, as Aether answers them: the agent, then its run's.
            tokio::time::sleep(delay * 2).await;
        }
        let hold = {
            let mut state = self.state();
            state.descendant_checks.push(agent.clone());
            match state.descendant_hold.take() {
                Some((0, gate)) => Some(gate),
                Some((skip, gate)) => {
                    state.descendant_hold = Some((skip - 1, gate));
                    None
                }
                None => None,
            }
        };
        if let Some(gate) = hold {
            let _open = gate.acquire().await.expect("the hold's gate stays open");
        }
        let mut state = self.state();
        if let Some(error) = state.descendant_failures.pop_front() {
            return Err(error);
        }
        let mut found: Vec<Descendant> = Vec::new();
        let mut parents = vec![agent.clone()];
        while let Some(parent) = parents.pop() {
            for child in state.delegated.iter().filter(|d| d.parent == parent) {
                parents.push(child.agent.clone());
                found.push(child.clone());
            }
        }
        Ok(found)
    }

    async fn agent_effort(&self, agent: &AetherAgentId) -> Result<Option<Effort>, ArchonError> {
        let state = self.state();
        let delegated = state.delegated.iter().find(|d| d.agent == *agent);
        Ok(delegated.and_then(|d| d.effort))
    }

    async fn pulse(&self, agent: &AetherAgentId) -> Result<Option<TreePulse>, ArchonError> {
        let delay = self.state().slow_answers.get(agent).copied();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let mut state = self.state();
        if let Some(error) = state.pulse_failures.pop_front() {
            return Err(error);
        }
        let delegated = state.delegated.iter().any(|d| d.agent == *agent);
        if (!state.knows(agent) && !delegated) || state.forgotten_pulses.contains(agent) {
            return Ok(None);
        }
        let read = state.pulses.get(agent).copied().unwrap_or_default();
        if let Some((reads, next)) = state.pulses_after_reads.remove(agent) {
            match reads {
                0 | 1 => drop(state.pulses.insert(agent.clone(), next)),
                more => drop(
                    state
                        .pulses_after_reads
                        .insert(agent.clone(), (more - 1, next)),
                ),
            }
        }
        Ok(Some(read))
    }

    async fn quota_blocked(&self, agent: &AetherAgentId) -> Result<Option<bool>, ArchonError> {
        self.state().quota_reads.push(agent.clone());
        Ok(self.pulse(agent).await?.map(|pulse| pulse.quota_blocked))
    }

    async fn open_tool_call(
        &self,
        agent: &AetherAgentId,
    ) -> Result<Option<OpenToolCall>, ArchonError> {
        let hold = {
            let mut state = self.state();
            let hold = state.open_call_hold.take();
            state.calls_held += u32::from(hold.is_some());
            hold
        };
        if let Some(gate) = hold {
            let _open = gate.acquire().await.expect("the hold's gate stays open");
        }
        Ok(self.state().open_calls.get(agent).cloned())
    }

    /// The lead is the blocked agent; its pulse no longer reports one.
    async fn clear_inspection(
        &self,
        lead: &AetherAgentId,
        note: &str,
        idempotency_key: &str,
    ) -> Result<Vec<AetherAgentId>, ArchonError> {
        let hold = {
            let mut state = self.state();
            let hold = state.inspection_hold.take();
            state.calls_held += u32::from(hold.is_some());
            hold
        };
        if let Some(gate) = hold {
            let _open = gate.acquire().await.expect("the hold's gate stays open");
        }
        let mut state = self.state();
        state.inspection_keys.push(idempotency_key.to_owned());
        if let Some((error, resumed_elsewhere)) = state.inspection_failures.pop_front() {
            if let Some(pulse) = state.pulses.get_mut(lead).filter(|_| resumed_elsewhere) {
                pulse.inspection = false;
                pulse.running = true;
            }
            return Err(error);
        }
        let blocked = state.pulses.get_mut(lead).filter(|pulse| pulse.inspection);
        let Some(pulse) = blocked else {
            return Ok(Vec::new());
        };
        pulse.inspection = false;
        // As Aether: the resume that clears a block unpauses a paused agent.
        state.paused.remove(lead);
        state
            .inspections_cleared
            .push((lead.clone(), note.to_owned()));
        Ok(vec![lead.clone()])
    }

    /// As Aether lists a tree: who can act, paused or not, and who ended
    /// under a subtree pause, whose stamp a wake brings back.
    async fn tree_pause(
        &self,
        root: &AetherAgentId,
    ) -> Result<archon_core::ports::TreePause, ArchonError> {
        use archon_core::ports::PausedMember;
        let mut state = self.state();
        assert!(
            state.knows(root),
            "read the tree of an agent Aether never made"
        );
        if let Some(error) = state.tree_read_failures.pop_front() {
            return Err(error);
        }
        let mut found = archon_core::ports::TreePause::default();
        for agent in state.tree(root) {
            let via = state.paused.get(&agent).cloned();
            match (state.member_turn(&agent), via) {
                (AgentTurn::Running | AgentTurn::Idle, Some(via)) => {
                    found.paused.push(PausedMember { agent, via });
                }
                (AgentTurn::Running | AgentTurn::Idle, None) => found.unpaused.push(agent),
                (AgentTurn::Ended, Some(via @ Some(_))) => {
                    found.stamped.push(PausedMember { agent, via });
                }
                (AgentTurn::Ended | AgentTurn::Gone, _) => {}
            }
        }
        Ok(found)
    }

    /// As Aether: keyed, a repeat replays, only a live root is paused, and
    /// the answer names each agent it paused or stamped over another's pause.
    async fn pause_tree(
        &self,
        agent: &AetherAgentId,
        key: &str,
    ) -> Result<Vec<AetherAgentId>, ArchonError> {
        let hold = {
            let mut state = self.state();
            let hold = state.pause_hold.take();
            state.calls_held += u32::from(hold.is_some());
            hold
        };
        if let Some(gate) = hold {
            let _open = gate.acquire().await.expect("the hold's gate stays open");
        }
        let mut state = self.state();
        assert!(!key.is_empty(), "a pause is keyed");
        state
            .pause_calls
            .push((true, agent.clone(), key.to_owned()));
        if let Some(error) = state.pause_failures.pop_front() {
            return Err(error);
        }
        if let Some(moved) = state.pause_receipts.get(key) {
            return if state.garbled_pause_keys.contains(key) {
                Err(garbled_pause_reply())
            } else {
                Ok(moved.clone())
            };
        }
        if state.agent_turn(agent) != AgentTurn::Running {
            return Err(ArchonError::Invalid(format!(
                "aether: agent {agent} is not live; only a live agent's subtree is paused"
            )));
        }
        let mut moved = Vec::new();
        for member in state.tree(agent) {
            let live = state.can_act(&member);
            // Only a member this root's subtree pause holds already is passed over.
            let via = Some(agent.clone());
            // An ended member is stamped too, and not named in the answer.
            if state.paused.insert(member.clone(), via.clone()) != Some(via) && live {
                moved.push(member);
            }
        }
        state.pause_receipts.insert(key.to_owned(), moved.clone());
        if std::mem::take(&mut state.pause_reply_garbled) {
            state.garbled_pause_keys.insert(key.to_owned());
            return Err(garbled_pause_reply());
        }
        match std::mem::take(&mut state.pause_reply_lost) {
            true => Err(ArchonError::Unavailable(
                "aetherd closed the connection".into(),
            )),
            false => Ok(moved),
        }
    }

    /// As Aether: a paused tree is unpaused, and the stamp of a member that
    /// ended, the root included, is cleared; a member not paused has its
    /// provider suspension lifted instead, which is why Archon must not ask.
    async fn resume_tree(&self, agent: &AetherAgentId, key: &str) -> Result<(), ArchonError> {
        let mut state = self.state();
        assert!(!key.is_empty(), "a resume is keyed");
        state
            .pause_calls
            .push((false, agent.clone(), key.to_owned()));
        if let Some(error) = state.resume_failures.pop_front() {
            return Err(error);
        }
        if state.pause_receipts.contains_key(key) {
            return Ok(());
        }
        for member in state.tree(agent) {
            match state.can_act(&member) {
                true => state.lift(&member),
                false => drop(state.paused.remove(&member)),
            }
        }
        state.pause_receipts.insert(key.to_owned(), Vec::new());
        match std::mem::take(&mut state.resume_reply_lost) {
            true => Err(ArchonError::Unavailable(
                "aetherd closed the connection".into(),
            )),
            false => Ok(()),
        }
    }

    /// As Aether's resume of one agent: keyed, and it lifts what holds it.
    /// An agent that ended is refused: only a subtree resume clears its stamp.
    async fn resume_paused(&self, agent: &AetherAgentId, key: &str) -> Result<(), ArchonError> {
        let mut state = self.state();
        assert!(key.ends_with(&agent.to_string()), "keyed by its agent");
        state
            .pause_calls
            .push((false, agent.clone(), key.to_owned()));
        if state.pause_receipts.contains_key(key) {
            return Ok(());
        }
        if state.ends_at_resume.remove(agent) {
            state.turn_status.insert(agent.clone(), AgentTurn::Ended);
        }
        if !state.can_act(agent) {
            return Err(ArchonError::Invalid(format!(
                "aether: agent {agent} is completed and cannot be a resume target"
            )));
        }
        state.lift(agent);
        state.pause_receipts.insert(key.to_owned(), Vec::new());
        let born = state.born_at_resume.take_if(|(lead, _)| lead == agent);
        if let Some((lead, helper)) = born {
            state
                .helpers
                .entry(lead.clone())
                .or_default()
                .push(helper.clone());
            state.paused.insert(helper, Some(lead));
        }
        Ok(())
    }

    async fn agent_turn(&self, agent: &AetherAgentId) -> Result<AgentTurnState, ArchonError> {
        let mut state = self.state();
        if let Some(error) = state.turn_failures.pop_front() {
            return Err(error);
        }
        assert!(state.knows(agent), "read an agent Aether never made");
        let turn = state.agent_turn(agent);
        Ok(AgentTurnState {
            turn,
            session: !state.sessionless,
            task: (!state.on_no_task.contains(agent))
                .then(|| state.current_task(agent))
                .flatten(),
        })
    }

    async fn task_outcome(&self, task: &AetherTaskId) -> Result<Option<StageOutcome>, ArchonError> {
        let mut state = self.state();
        if let Some(error) = state.outcome_failures.pop_front() {
            return Err(error);
        }
        if let Some(text) = state.unreadable.get(task) {
            return Err(ArchonError::Aether(text.clone()));
        }
        Ok(state.outcomes.get(task).cloned())
    }

    async fn resumed_outcome(
        &self,
        agent: &AetherAgentId,
        message: &str,
    ) -> Result<Option<StageOutcome>, ArchonError> {
        let mut state = self.state();
        if let Some(error) = state.outcome_failures.pop_front() {
            return Err(error);
        }
        let told = |(_, to, text): &(String, AetherAgentId, String)| {
            to == agent && archon_core::ports::is_told(text, message)
        };
        assert!(
            state.delivered.iter().any(told),
            "asked about a message never sent"
        );
        if state.dead.contains(agent) {
            return Ok(Some(StageOutcome::Failed {
                error:
                    "the agent kept for this stage could not answer: Aether holds it as cancelled"
                        .into(),
                infra: true,
            }));
        }
        Ok(state.answers.get(agent).cloned())
    }

    async fn review_model(
        &self,
        _agent: &AetherAgentId,
        task: &AetherTaskId,
    ) -> Result<Option<archon_core::model::ModelRef>, ArchonError> {
        Ok(self.state().review_models.get(task).cloned())
    }

    async fn send_message(
        &self,
        to: &AetherAgentId,
        content: &str,
        idempotency_key: &str,
    ) -> Result<(), ArchonError> {
        self.send_message_with_attachments(to, content, idempotency_key, &[])
            .await
    }

    async fn created_before_settled(
        &self,
        _agent: &AetherAgentId,
        task: &AetherTaskId,
        children: &[AetherAgentId],
    ) -> Result<Option<usize>, ArchonError> {
        Ok(self.state().created_before_settled(task, children))
    }

    /// Delivered like a message, so `messages()` lists it, and marked a note. A key
    /// a message already took counts as sent, as the Aether backend takes it.
    async fn send_note(
        &self,
        to: &AetherAgentId,
        note: &str,
        idempotency_key: &str,
    ) -> Result<(), ArchonError> {
        self.send_note_unless_message(to, note, idempotency_key)
            .await
            .map(drop)
    }

    async fn send_note_unless_message(
        &self,
        to: &AetherAgentId,
        note: &str,
        idempotency_key: &str,
    ) -> Result<bool, ArchonError> {
        let as_message = {
            let state = self.state();
            let mut delivered = state.delivered.iter();
            !state.note_keys.contains(idempotency_key)
                && delivered.any(|(key, at, _)| key == idempotency_key && at == to)
        };
        if as_message {
            return Ok(false);
        }
        self.send_message(to, note, idempotency_key).await?;
        self.state().note_keys.insert(idempotency_key.to_owned());
        Ok(true)
    }

    async fn send_message_with_attachments(
        &self,
        to: &AetherAgentId,
        content: &str,
        idempotency_key: &str,
        attachments: &[archon_core::attachment::ImageAttachment],
    ) -> Result<(), ArchonError> {
        // A real call leaves the task, so deliveries to one stage interleave.
        tokio::task::yield_now().await;
        let hold = {
            let mut state = self.state();
            let hold = state.message_holds.remove(to);
            state.messages_held += u32::from(hold.is_some());
            hold
        };
        if let Some(gate) = hold {
            let _open = gate.acquire().await.expect("the hold's gate stays open");
        }
        let delay = self.state().slow_answers.get(to).copied();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let mut state = self.state();
        state.message_calls.push(idempotency_key.to_owned());
        state
            .attachments
            .insert(idempotency_key.to_owned(), attachments.to_vec());
        if let Some(error) = state.message_failures.pop_front() {
            return Err(error);
        }
        let delegated = state.delegated.iter().any(|d| d.agent == *to);
        if !state.knows(to) && !delegated {
            return Err(ArchonError::NotFound(format!("aether: no agent {to}")));
        }
        let seen = state
            .delivered
            .iter()
            .find(|(key, ..)| key == idempotency_key);
        match seen {
            Some((_, first_to, first)) if first_to == to && first == content => Ok(()),
            Some(_) => Err(ArchonError::Invalid(format!(
                "aether: idempotency_key `{idempotency_key}` already sent another message"
            ))),
            None => {
                let delivery = (idempotency_key.to_owned(), to.clone(), content.to_owned());
                state.delivered.push(delivery);
                if let Some(pulse) = state.pulses.get_mut(to).filter(|pulse| pulse.quota_blocked) {
                    pulse.quota_blocked = false;
                    pulse.held = false;
                    pulse.held_for_cause = false;
                    pulse.running = true;
                }
                // A new message starts a new turn: the last answer is history.
                state.answers.remove(to);
                Ok(())
            }
        }
    }
}

/// Move every settled stage of `run` `minutes` into the past, as if the
/// run had finished that long ago.
pub async fn age_settlements(h: &Harness, run: &PipelineRunId, minutes: i64) {
    age_settlements_except(h, run, minutes, &[]).await;
}

/// Age every settled stage of `run` except those of the stages named in
/// `keep`, as when they settled long before the run's last stage did.
pub async fn age_settlements_except(h: &Harness, run: &PipelineRunId, minutes: i64, keep: &[&str]) {
    let mut store = h.ctx.store.lock().await;
    let stages = store.stage_runs(run).expect("stage runs");
    assert!(!stages.is_empty(), "a run with stages");
    let mut aged = 0;
    for mut settled in stages {
        assert!(settled.state.is_terminal(), "only settled stages age");
        if keep.contains(&settled.stage_id.as_str()) {
            continue;
        }
        let finished = settled.finished_at.expect("settled stages have finished");
        settled.finished_at = Some(finished - chrono::Duration::minutes(minutes));
        store.upsert_stage_run(&settled).expect("aged stage run");
        aged += 1;
    }
    assert!(aged > 0, "some stage aged");
}

/// Move `stage`'s persisted deadline two hours into the past, as if its
/// agent had outlived it; returns the new deadline.
pub async fn expire_deadline(h: &Harness, stage: &StageRun) -> Timestamp {
    let past = archon_core::now() - chrono::Duration::hours(2);
    set_deadline(h, stage, past).await;
    past
}

/// Set `stage`'s persisted deadline to `at`.
pub async fn set_deadline(h: &Harness, stage: &StageRun, at: Timestamp) {
    write_deadline(&mut *h.ctx.store.lock().await, &stage.id, at);
}

/// Set the deadline in stage run `id`'s stored request to `at`, as a steer does.
pub fn write_deadline(store: &mut Store, id: &StageRunId, at: Timestamp) {
    let key = format!("spawn_request:{id}");
    let raw = store.kv_get(&key).expect("kv").expect("stored spawn");
    let mut spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
    spawn["request"]["deadline"] = serde_json::to_value(at).expect("timestamp");
    store.kv_set(&key, &spawn.to_string()).expect("kv set");
}

/// `stage`'s persisted deadline.
pub async fn stored_deadline(h: &Harness, stage: &StageRun) -> Option<Timestamp> {
    let key = format!("spawn_request:{}", stage.id);
    let raw = h
        .ctx
        .store
        .lock()
        .await
        .kv_get(&key)
        .expect("kv")
        .expect("stored spawn");
    let spawn: serde_json::Value = serde_json::from_str(&raw).expect("json");
    serde_json::from_value(spawn["request"]["deadline"].clone()).expect("a deadline or null")
}

/// The `--exact` filter for test `name` in the module at `module_path`
/// (pass `module_path!()`): libtest names omit the binary's crate segment.
pub fn exact_test_name(module_path: &str, name: &str) -> String {
    let (krate, module) = module_path
        .split_once("::")
        .expect("tests live in a module of the test binary");
    assert!(!krate.is_empty() && !module.is_empty(), "{module_path}");
    format!("{module}::{name}")
}

/// Reproduce a persisted pre-intent item for the existing gate lifecycle tests.
pub async fn legacy_gate_item(h: &Harness, mut item: QueueItem) -> QueueItem {
    assert!(item.intent.is_none());
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .runs_for_item(&item.id)
            .unwrap()
            .is_empty()
    );
    item.model_plan.remove_key("intent-acceptance");
    h.ctx.store.lock().await.update_item(&item).unwrap();
    item
}
