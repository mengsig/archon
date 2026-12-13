//! Daemon control: status, pause and resume, caps, the catalog, the model
//! policy and the orchestrator.

use std::collections::BTreeSet;

use archon_aether::wire::Agent;
use archon_core::aether_ids::AetherAgentId;
use archon_core::autonomy::Directive;
use archon_core::config::{AetherMode, RepoConfig};
use archon_core::error::ArchonError;
use archon_core::github::GithubWatch;
use archon_core::protocol::{
    AetherLinkStatus, DaemonStatus, DiskStatus, ItemQuery, ItemSummary, MAX_WAITING_PAGE,
    McpHealth, McpStatus, OrchestratorInfo, PauseTarget, Reply, RepoRef, StatusHealth, StatusQuery,
    WAITING_PAGE,
};
use archon_core::queue::{Caps, PauseState};
use archon_core::settings::OperatorSettings;
use archon_queue::{Store, store::keys};

use crate::context::DaemonContext;
use crate::executor::agent_hold::{self, Scope};
use crate::resolve::{self, RepoEnv};
use crate::status_health::{Probe, STATUS_WAIT, Targets};
use crate::{dispatcher, github, ops, supervisor, triggers};

/// Store reads take what they take; Aether and the disk probes share one
/// deadline of [`STATUS_WAIT`], past which their last readings stand.
pub(super) async fn status(ctx: &DaemonContext, query: StatusQuery) -> Result<Reply, ArchonError> {
    let deadline = tokio::time::Instant::now() + STATUS_WAIT;
    let waiting = waiting_page(ctx, query).await?;
    let caps = resolve::caps(ctx).await;
    let autonomy = RepoEnv::new(None)?.autonomy(ctx);
    let counts = StoreCounts::read(ctx).await?;
    let (aether, disk) = tokio::try_join!(
        AetherSections::read(ctx, deadline),
        disk_status(ctx, deadline)
    )?;
    let snapshot = counts.snapshot;
    let integration = crate::integration::status(ctx).await?;
    let stage_warnings = crate::inbox_health::warnings(ctx, archon_core::now(), None).await?;
    let message_caps = crate::agent_messages::caps(&*ctx.read_store().await?, None)?;
    let (held_news, held_news_due) = triggers::held_news_status(ctx).await?;
    let (github_outbox, github_outbox_pending) = crate::github::outbox::pending(ctx).await?;
    let (paused_agents, agent_pauses) = agent_hold::status(&*ctx.read_store().await?)?;
    let status = DaemonStatus {
        work_units: Some(counts.work_units),
        waiting_items: waiting.items,
        waiting_total: count(waiting.total),
        waiting_next_offset: waiting.next_offset.map(count),
        daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: std::process::id(),
        started_at: ctx.started_at,
        aether: link_status(ctx),
        orchestrator_refresh_delayed: match &aether.orchestrator {
            Some(info) if info.freshness.is_some() => None,
            _ => supervisor::unrecorded_refresh_delay(ctx).await?,
        },
        orchestrator: aether.orchestrator,
        caps,
        pause: snapshot.pause,
        running_agents: snapshot.running_total,
        active_runs: snapshot.active_runs,
        queued_items: count(snapshot.queued.len()),
        blocked_items: count(counts.blocked),
        open_questions: count(counts.open_questions),
        spend_today_usd: snapshot.spend_today_usd,
        spend_total_usd: snapshot.spend_total_usd,
        lavish_available: ctx.lavish.is_some(),
        autonomy,
        directives: counts.directives,
        open_gates: count(counts.open_gates),
        held_news: count(held_news),
        held_news_due,
        mcp: Some(aether.mcp),
        github: aether.github,
        disk: Some(disk),
        host_load: ctx.host.status(ctx.config.limits.host_limits()),
        versions: Some(ops::versions(ctx).await),
        upgrade: ops::phase(ctx).await,
        merges_waiting: counts.merges.waiting,
        merge_granted: counts.merges.granted,
        health: Some(aether.health),
        quota: crate::quota::status(ctx),
        unattributed_plan_fields: count(counts.plan_fields.unattributed),
        legacy_plan_fields: count(counts.plan_fields.legacy),
        unreadable_plan_items: count(counts.plan_fields.unreadable),
        recovery: ctx.recovery.progress(),
        integration,
        stage_warnings,
        clarifications: crate::clarifications::records(&*ctx.read_store().await?, None, true)?,
        message_caps,
        github_outbox,
        github_outbox_pending,
        engine_holds: engine_holds(ctx),
        paused_agents,
        agent_pauses,
    };
    assert!(
        status.spend_today_usd <= status.spend_total_usd + 1e-9,
        "today is part of the total"
    );
    Ok(Reply::Status(Box::new(status)))
}

/// The engines paused on a refused login, as `status` shows them.
fn engine_holds(ctx: &DaemonContext) -> Vec<archon_core::protocol::EngineHoldStatus> {
    let now = std::time::Instant::now();
    let holds = ctx.engines.holds();
    let shown: Vec<_> = holds
        .iter()
        .map(|hold| archon_core::protocol::EngineHoldStatus {
            engine: hold.engine.clone(),
            since: hold.held_at,
            error: hold.cause.text().to_owned(),
            next_probe_secs: hold.next_probe.saturating_duration_since(now).as_secs(),
        })
        .collect();
    assert_eq!(shown.len(), holds.len(), "every hold is shown");
    shown
}

/// What `status` counts in the store, under one lock.
struct StoreCounts {
    work_units: archon_core::protocol::WorkUnitCounts,
    snapshot: archon_queue::dispatch::DispatchSnapshot,
    blocked: usize,
    open_questions: usize,
    directives: Vec<Directive>,
    open_gates: usize,
    merges: super::autonomy::MergesNow,
    plan_fields: archon_queue::store::PlanFieldCount,
}

impl StoreCounts {
    async fn read(ctx: &DaemonContext) -> Result<Self, ArchonError> {
        let store = ctx.read_store().await?;
        let now = archon_core::now();
        let mut snapshot = store.dispatch_snapshot(now)?;
        if !ctx.config.limits.count_estimated_cost {
            (snapshot.spend_today_usd, snapshot.spend_total_usd) =
                store.spend_totals(now, false)?;
        }
        let blocked = store.items(&ItemQuery {
            states: vec!["blocked".into()],
            limit: Some(usize::MAX),
            ..ItemQuery::default()
        })?;
        Ok(Self {
            work_units: store.work_unit_counts()?,
            snapshot,
            blocked: blocked.len(),
            open_questions: store.questions(true)?.len(),
            directives: store.directives(now)?,
            open_gates: store.open_gates()?.len(),
            merges: super::autonomy::merges_now(&store)?,
            plan_fields: store.plan_field_count()?,
        })
    }
}

/// One page of the items with a waiting reason.
struct WaitingPage {
    items: Vec<ItemSummary>,
    total: usize,
    next_offset: Option<usize>,
}

async fn waiting_page(ctx: &DaemonContext, query: StatusQuery) -> Result<WaitingPage, ArchonError> {
    let limit = query.waiting_limit.unwrap_or(WAITING_PAGE);
    if !(1..=MAX_WAITING_PAGE).contains(&limit) {
        return Err(ArchonError::Invalid(format!(
            "waiting_limit must be 1 to {MAX_WAITING_PAGE}, not {limit}"
        )));
    }
    let candidates = ItemQuery {
        states: vec!["queued".into(), "blocked".into(), "running".into()],
        limit: Some(usize::MAX),
        ..ItemQuery::default()
    };
    let waiting: Vec<ItemSummary> = super::item_views::read_summaries(ctx, &candidates)
        .await?
        .into_iter()
        .filter(|row| row.waiting_reason.is_some())
        .collect();
    let total = waiting.len();
    let items: Vec<ItemSummary> = waiting
        .into_iter()
        .skip(query.waiting_offset)
        .take(limit)
        .collect();
    let end = query.waiting_offset.saturating_add(items.len());
    assert!(items.len() <= limit, "a page holds at most its limit");
    assert!(
        items.is_empty() || end <= total,
        "a page ends within the list"
    );
    Ok(WaitingPage {
        items,
        total,
        next_offset: (end < total).then_some(end),
    })
}

/// The sections `status` reads from Aether's latest answers, never live.
struct AetherSections {
    orchestrator: Option<OrchestratorInfo>,
    mcp: McpStatus,
    github: Option<GithubWatch>,
    health: StatusHealth,
}

impl AetherSections {
    async fn read(
        ctx: &DaemonContext,
        deadline: tokio::time::Instant,
    ) -> Result<Self, ArchonError> {
        let recorded = recorded_orchestrator(ctx).await?;
        let targets = Targets {
            orchestrator: recorded.as_ref().map(|(agent, _)| agent.clone()),
            github: ctx.config.aether.mode == AetherMode::Dedicated,
        };
        let answers = ctx
            .status_probes
            .read(ctx.aether.client(), targets.clone(), deadline)
            .await;
        let orchestrator = recorded.map(|(agent, generation)| {
            let found = cached_agent(&answers.aether, &agent);
            orchestrator_view(ctx, agent, generation, found)
        });
        let orchestrator = match orchestrator {
            Some(info) => Some(with_freshness(ctx, info).await?),
            None => None,
        };
        let mcp_health = match (&answers.mcp.last_error, &answers.mcp.value) {
            (Some(error), _) => McpHealth::Unreachable {
                error: error.clone(),
            },
            (None, Some(health)) => health.clone(),
            (None, None) => McpHealth::Unreachable {
                error: NOT_ANSWERED.to_owned(),
            },
        };
        Ok(Self {
            orchestrator,
            mcp: supervisor::heal_status(ctx, mcp_health).await,
            github: github::status(ctx, &answers.github).await?,
            health: answers.health(targets.github),
        })
    }
}

/// Said for a section before Aether ever answered for it.
const NOT_ANSWERED: &str = "Aether has not answered yet";

/// The orchestrator's record as Aether last gave it, or why it is unknown.
fn cached_agent(reading: &Probe<Option<Agent>>, agent: &AetherAgentId) -> Result<Agent, String> {
    if let Some(error) = &reading.last_error {
        return Err(error.clone());
    }
    match &reading.value {
        Some(Some(found)) if found.id == *agent => Ok(found.clone()),
        _ => Err(NOT_ANSWERED.to_owned()),
    }
}

/// Free space where archond writes, read now, with the disk hold; a check
/// still running at `deadline` is reported unread.
async fn disk_status(
    ctx: &DaemonContext,
    deadline: tokio::time::Instant,
) -> Result<DiskStatus, ArchonError> {
    let reading = tokio::time::timeout_at(deadline, dispatcher::read_disk(ctx))
        .await
        .unwrap_or_else(|_| {
            Err(ArchonError::Unavailable(format!(
                "the free space check did not finish within {}s",
                STATUS_WAIT.as_secs()
            )))
        });
    let (path, free_bytes, error) = match reading {
        Ok(reading) => (reading.path, Some(reading.free_bytes), None),
        Err(error) => (ctx.paths.data_dir.clone(), None, Some(error.to_string())),
    };
    let status = DiskStatus {
        path,
        free_bytes,
        error,
        min_free_bytes: ctx.config.limits.min_free_bytes(),
        held: ctx.disk.holding(),
        disk_full: ctx.disk.disk_full(),
        standby: ctx.standby.get().cloned(),
        gc: crate::gc::last_pass(&*ctx.read_store().await?)?,
        storage: ctx.storage.usage(&ctx.paths, deadline).await?,
    };
    assert_ne!(status.free_bytes.is_some(), status.error.is_some());
    assert!(
        !status.path.as_os_str().is_empty(),
        "the status names a path"
    );
    Ok(status)
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn link_status(ctx: &DaemonContext) -> AetherLinkStatus {
    match ctx.aether.client() {
        Ok(client) => {
            let welcome = client.welcome();
            AetherLinkStatus::Connected {
                daemon_version: welcome.daemon_version.clone(),
                protocol_version: welcome.protocol_version,
                instance_id: welcome.instance_id.clone(),
            }
        }
        Err(error) => AetherLinkStatus::Disconnected {
            error: error.to_string(),
            retry_at: None,
        },
    }
}

/// The recorded orchestrator and its generation; `None` before it was
/// ever created.
pub(super) async fn recorded_orchestrator(
    ctx: &DaemonContext,
) -> Result<Option<(AetherAgentId, u64)>, ArchonError> {
    let (agent, generation) = {
        let store = ctx.read_store().await?;
        let agent = store.kv_get(keys::ORCHESTRATOR_AGENT)?;
        let generation = store.kv_get(keys::ORCHESTRATOR_GENERATION)?;
        (agent, generation)
    };
    let Some(agent) = agent.filter(|a| !a.is_empty()) else {
        return Ok(None);
    };
    let agent = AetherAgentId::parse(&agent)
        .map_err(|e| ArchonError::Corrupt(format!("stored orchestrator id {agent:?}: {e}")))?;
    let generation: u64 = generation
        .as_deref()
        .unwrap_or("0")
        .parse()
        .map_err(|e| ArchonError::Corrupt(format!("stored orchestrator generation: {e}")))?;
    Ok(Some((agent, generation)))
}

/// The recorded orchestrator with Aether's view of it, asked now; `None`
/// before it was ever created.
async fn orchestrator_info(ctx: &DaemonContext) -> Result<Option<OrchestratorInfo>, ArchonError> {
    let Some((agent, generation)) = recorded_orchestrator(ctx).await? else {
        return Ok(None);
    };
    let found = match ctx.aether.client() {
        Ok(client) => client.get_agent(&agent).await.map_err(|e| e.to_string()),
        Err(_) => Err("aether disconnected".to_owned()),
    };
    let info = orchestrator_view(ctx, agent, generation, found);
    with_freshness(ctx, info).await.map(Some)
}

async fn with_freshness(
    ctx: &DaemonContext,
    mut info: OrchestratorInfo,
) -> Result<OrchestratorInfo, ArchonError> {
    assert!(info.freshness.is_none(), "freshness is read once");
    info.freshness = supervisor::freshness(ctx, info.generation).await?;
    Ok(info)
}

/// `agent` as `found` in Aether, or with the configured model and why its
/// status is unknown. `restarts` counts generations after the first.
fn orchestrator_view(
    ctx: &DaemonContext,
    agent: AetherAgentId,
    generation: u64,
    found: Result<Agent, String>,
) -> OrchestratorInfo {
    let (model, status) = match found {
        Ok(found) => {
            assert_eq!(found.id, agent, "Aether's record is the orchestrator's");
            (found.model, status_kind(&found.status))
        }
        Err(why) => (
            ctx.config.orchestrator.model.clone(),
            format!("unknown ({why})"),
        ),
    };
    OrchestratorInfo {
        agent,
        model,
        effort: ctx.config.orchestrator.effort,
        status,
        restarts: u32::try_from(generation.saturating_sub(1)).unwrap_or(u32::MAX),
        generation,
        freshness: None,
    }
}

/// Aether's status kind (`{"state":"ready"}` → `ready`).
fn status_kind(status: &serde_json::Value) -> String {
    let kind = status
        .get("state")
        .and_then(|s| s.as_str())
        .or_else(|| status.as_str())
        .unwrap_or("unknown");
    kind.to_owned()
}

pub(super) async fn orchestrator_status(ctx: &DaemonContext) -> Result<Reply, ArchonError> {
    let info = orchestrator_info(ctx)
        .await?
        .ok_or_else(|| ArchonError::NotFound("the orchestrator has not been created yet".into()))?;
    Ok(Reply::Orchestrator(info))
}

/// Cancel the current orchestrator and start a fresh generation; the reply
/// describes the agent now in charge. This must go through the
/// supervisor, which also ends a streak of failed revivals.
pub(super) async fn orchestrator_restart(ctx: &DaemonContext) -> Result<Reply, ArchonError> {
    let agent = supervisor::restart_orchestrator(ctx).await?;
    let info = orchestrator_info(ctx).await?;
    assert!(
        info.as_ref().is_some_and(|i| i.agent == agent),
        "restart_orchestrator records its agent"
    );
    Ok(Reply::Orchestrator(info.expect("checked above")))
}

/// `SetCaps`: persisted in the global settings overlay, so it outlives a
/// restart; `archon settings reset` returns to `[limits]`.
pub(super) async fn set_caps(ctx: &DaemonContext, caps: Caps) -> Result<Reply, ArchonError> {
    let (_, after) = caps_change(ctx, &caps).await?;
    crate::settings::write(ctx, None, after).await?;
    Ok(Reply::Ok)
}

pub(crate) async fn caps_change(
    ctx: &DaemonContext,
    caps: &Caps,
) -> Result<(OperatorSettings, OperatorSettings), ArchonError> {
    let budgets = [
        ("budget_usd_total", caps.budget_usd_total),
        ("budget_usd_daily", caps.budget_usd_daily),
        ("budget_usd_per_item", caps.budget_usd_per_item),
    ];
    for (name, usd) in budgets {
        if !usd.is_finite() || usd < 0.0 {
            return Err(ArchonError::Invalid(format!(
                "{name} must be a finite amount of at least 0 (0 = none), not {usd}"
            )));
        }
    }
    if let Some(name) = caps.max_per_pipeline.keys().find(|n| n.trim().is_empty()) {
        return Err(ArchonError::Invalid(format!(
            "max_per_pipeline has an empty name {name:?}"
        )));
    }
    let before = crate::settings::read(ctx, None).await?;
    let mut after = before.clone();
    after.set_caps(caps);
    Ok((before, after))
}

/// The catalog, or only `pipeline` in it when one is named.
pub(super) async fn list_pipelines(
    ctx: &DaemonContext,
    repo: Option<&RepoRef>,
    pipeline: Option<&str>,
) -> Result<Reply, ArchonError> {
    let env = repo_env(ctx, repo).await?;
    let mut listing = env.catalog()?.listing();
    if ctx.config.models.effort_sizing() {
        archon_pipeline::sized_nudges::sized_nudges(&mut listing);
    }
    let Some(name) = pipeline else {
        return Ok(Reply::Catalog(listing));
    };
    let known: Vec<String> = listing.pipelines.iter().map(|p| p.name.clone()).collect();
    listing.pipelines.retain(|p| p.name == name);
    listing.problems.retain(|p| p.name == name);
    if listing.pipelines.is_empty() && listing.problems.is_empty() {
        return Err(ArchonError::NotFound(format!(
            "no pipeline {name:?}; known: {}",
            known.join(", ")
        )));
    }
    assert!(listing.pipelines.len() <= 1, "pipeline names are unique");
    Ok(Reply::Catalog(listing))
}

pub(super) async fn model_policy(
    ctx: &DaemonContext,
    repo: Option<&RepoRef>,
) -> Result<Reply, ArchonError> {
    let env = repo_env(ctx, repo).await?;
    Ok(Reply::ModelPolicy(env.resolved_policy(ctx)))
}

async fn repo_env(ctx: &DaemonContext, repo: Option<&RepoRef>) -> Result<RepoEnv, ArchonError> {
    let repo = match repo {
        Some(reference) => Some(ctx.read_store().await?.repo(reference)?),
        None => None,
    };
    RepoEnv::new(repo)
}

/// Pause or resume a scope, and the stage agents it holds (see `agent_hold`):
/// the dispatch flag and the scope's record are one write, before Aether is asked.
pub(super) async fn pause(
    ctx: &DaemonContext,
    operator_at_host: bool,
    target: PauseTarget,
    paused: bool,
) -> Result<Reply, ArchonError> {
    check_pause_target(ctx, &target, paused).await?;
    let change = {
        let mut store = ctx.store.lock().await;
        // Before the change is read: a lift must find the agents an older pause holds.
        agent_hold::adopt_legacy(&mut store)?;
        let change = pause_change(&store, &target, paused)?;
        if change.hard && !operator_at_host {
            return Err(ArchonError::Forbidden(
                "the operator's hard pause is set and lifted only from the archon CLI on \
                 archond's host"
                    .into(),
            ));
        }
        let scope = change.scope.as_ref().map(|scope| (scope, paused));
        agent_hold::record(&mut store, &change.after, scope)?;
        change
    };
    if !paused {
        ctx.dispatch.notify_one();
    }
    let Some(scope) = &change.scope else {
        return Ok(Reply::Ok);
    };
    let tally = agent_hold::reconcile_scope(ctx, scope, paused).await?;
    agents_settled(scope, &target, paused, &tally)
}

/// What a pause or resume of `target` changes.
struct PauseChange {
    before: PauseState,
    after: PauseState,
    /// The scope holding agents that it puts in force or lifts, if any.
    scope: Option<Scope>,
    /// It sets or lifts a hard pause, which only the operator's CLI may.
    hard: bool,
}

pub(crate) async fn resume_in_force(
    ctx: &DaemonContext,
    target: &PauseTarget,
) -> Result<bool, ArchonError> {
    check_pause_target(ctx, target, false).await?;
    let change = pause_change(&*ctx.store.lock().await, target, false)?;
    Ok(change.before == change.after && change.scope.is_none())
}

async fn check_pause_target(
    ctx: &DaemonContext,
    target: &PauseTarget,
    paused: bool,
) -> Result<(), ArchonError> {
    if let PauseTarget::Pipeline { name } = target {
        // A pipeline removed since it was paused, or whose lift is still owed,
        // must still be resumable.
        let resumable = {
            let store = ctx.store.lock().await;
            let scope = Scope::Pipeline(name.clone());
            store.pause_state()?.pipelines.contains(name) || agent_hold::lifting(&store, &scope)?
        };
        if paused || !resumable {
            check_pipeline_known(ctx, name).await?;
        }
    }
    Ok(())
}

fn pause_change(
    store: &Store,
    target: &PauseTarget,
    paused: bool,
) -> Result<PauseChange, ArchonError> {
    let before = store.pause_state()?;
    let mut after = before.clone();
    let (held, hard) = match target {
        PauseTarget::Global { hard } => {
            after.global = paused;
            (Scope::Global, *hard)
        }
        PauseTarget::Repo { name, hard } => {
            let id = store.repo(name)?.id;
            toggle(&mut after.repos, id.clone(), paused);
            (Scope::Repo(id), *hard)
        }
        PauseTarget::Pipeline { name } => {
            if name.trim().is_empty() {
                return Err(ArchonError::Invalid("name the pipeline to pause".into()));
            }
            toggle(&mut after.pipelines, name.clone(), paused);
            (Scope::Pipeline(name.clone()), false)
        }
        PauseTarget::Item { item } => {
            check_item_pausable(store, item, paused)?;
            (Scope::Item(item.clone()), false)
        }
    };
    let hard_scope = matches!(held, Scope::Global | Scope::Repo(_));
    // A resume lifts what is in force, and asks again what its earlier lift still owes.
    let lifts =
        !paused && (agent_hold::in_force(store, &held)? || agent_hold::lifting(store, &held)?);
    // A soft pause holds no agent.
    let scope = match paused {
        true => (hard || !hard_scope).then_some(held),
        false => lifts.then_some(held),
    };
    assert!(scope.is_some() || before != after || !paused || hard_scope);
    Ok(PauseChange {
        hard: hard_scope && scope.is_some(),
        before,
        after,
        scope,
    })
}

/// An item pause holds the agents of an item that runs: one that has not
/// started has none, and one that ended has none left.
fn check_item_pausable(
    store: &Store,
    item: &archon_core::id::QueueItemId,
    paused: bool,
) -> Result<(), ArchonError> {
    // A lift names what is in force, whatever became of the item since.
    if !paused {
        return Ok(());
    }
    let found = store.item(item)?;
    assert_eq!(found.id, *item, "the store answers for the item asked");
    use archon_core::queue::QueueState;
    let why = match &found.state {
        state if state.is_terminal() => "has ended, so it has no agents to pause",
        QueueState::Queued | QueueState::Dispatching => {
            "has not started, so it has no agents to pause; pause its pipeline or repository \
             to keep it from starting"
        }
        QueueState::Blocked { .. } if !has_live_run(store, item)? => {
            "is blocked with no run, so it has no agents to pause"
        }
        _ => return Ok(()),
    };
    Err(ArchonError::Invalid(format!("item {item} {why}")))
}

fn has_live_run(store: &Store, item: &archon_core::id::QueueItemId) -> Result<bool, ArchonError> {
    let runs = store.runs_for_item(item)?;
    Ok(runs.iter().any(|run| !run.state.is_terminal()))
}

/// The reply to a pause or resume that holds agents: `Ok` when Aether
/// followed for every one, else what is paused and which agents are not yet.
fn agents_settled(
    scope: &Scope,
    target: &PauseTarget,
    paused: bool,
    tally: &agent_hold::Tally,
) -> Result<Reply, ArchonError> {
    assert!(tally.failures.len() <= tally.agents, "{tally:?}");
    if tally.failures.is_empty() {
        return Ok(Reply::Ok);
    }
    let what = match target {
        PauseTarget::Global { .. } => "dispatch".to_owned(),
        _ => scope.label(),
    };
    let verb = if paused { "paused" } else { "resumed" };
    Err(ArchonError::Unavailable(format!(
        "{what} is {verb}, but {} of {} held stage agent(s) did not follow in Aether yet: {}. \
         The pause ledger keeps track of what remains to be settled.",
        tally.failures.len(),
        tally.agents,
        tally.failures.join("; ")
    )))
}

/// Built-in, user and every registered repository's pipelines count,
/// including disabled and broken ones: pausing those is harmless.
async fn check_pipeline_known(ctx: &DaemonContext, name: &str) -> Result<(), ArchonError> {
    let repos = ctx.store.lock().await.repos()?;
    let envs = std::iter::once(None)
        .chain(repos.into_iter().map(Some))
        .map(|repo| RepoEnv {
            repo,
            config: RepoConfig::default(),
        });
    let mut known = BTreeSet::new();
    for env in envs {
        let catalog = env.catalog()?;
        known.extend(catalog.names().map(str::to_owned));
        known.extend(catalog.problems().iter().map(|p| p.name.clone()));
    }
    assert!(!known.is_empty(), "the built-in pipelines are always known");
    if known.contains(name) {
        return Ok(());
    }
    let known: Vec<String> = known.into_iter().collect();
    Err(ArchonError::Invalid(format!(
        "no pipeline is named {name:?}; known pipelines: {}",
        known.join(", ")
    )))
}

fn toggle<T: PartialEq>(list: &mut Vec<T>, value: T, present: bool) {
    let before = list.len();
    list.retain(|v| *v != value);
    assert!(
        before - list.len() <= 1,
        "pause lists never repeat an entry"
    );
    if present {
        list.push(value);
    }
}
