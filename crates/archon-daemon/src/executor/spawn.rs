//! Freeze stage requests before creation and replay them under the same key.
//! Unsupported lean context may fall back to full before an agent is recorded.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;
use std::time::Instant;

use archon_aether::wire;
use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherRunId};
use archon_core::autonomy::ToolsMode;
use archon_core::catalog::{StageKind, WorkspaceMode};
use archon_core::config::{BuildCache, Config};
use archon_core::cost::ItemBudget;
use archon_core::deadline;
use archon_core::delegation::Narrowed;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId, StageRunId};
use archon_core::lesson::CONTRACT_LESSONS;
use archon_core::model::{EffortContract, ModelChoice, ModelPlan, ModelRef};
use archon_core::policy::ModelPolicy;
use archon_core::ports::{CheckedOn, SpawnRequest, SpawnedAgent};
use archon_core::queue::QueueItem;
use archon_core::reference::ReferenceKind;
use archon_core::repo::affected::{Affected, selects};
use archon_core::repo::{Repo, RepoTiers};
use archon_core::run::{PipelineRun, StageOutcome, StageRun, StageState};
use archon_core::steer::SteeredBy;
use archon_pipeline::contract;
use archon_pipeline::spec::MAX_TIMEOUT_MINUTES;
use archon_pipeline::{PipelineSpec, SpawnPlan};
use archon_queue::Store;
use archon_queue::store::keys::{STAGE_DEFERRED_UNTIL_PREFIX, STAGE_SPAWN_PREFIX};
use serde::{Deserialize, Serialize};

use super::resume::Takeover;
use super::stage_timing::{self, StageTiming};
use super::{
    FollowUp, RunTable, archive, dependencies, descendants, fast_check, finish, naming, resume,
    run_node, settle, team,
};
use crate::context::DaemonContext;
use crate::disk::{self, FullDisk};
use crate::experiments;
use crate::learned;
use crate::resolve::{self, RepoEnv};

/// `Protocol`, `Io` or Aether `internal` failures of one `create_agent`
/// before the stage fails.
const MAX_TRANSPORT_ERRORS: u32 = 5;
/// Failures of one `create_agent` on a full disk before the stage and its
/// run fail. Each waits out a disk-full hold, so they are minutes apart;
/// the cap ends the loop when the full disk is one Archon cannot see.
const MAX_DISK_FULL_SPAWNS: u32 = 5;

/// How a stage fails that would start at or after its item's deadline.
pub(super) const ITEM_DEADLINE_PASSED: &str = "item deadline passed";

/// How a stage whose workspace is gone fails, before the path.
pub(super) const WORKSPACE_MISSING: &str = StageOutcome::WORKSPACE_MISSING;

/// The persisted spawn of one stage run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct StoredSpawn {
    pub request: SpawnRequest,
    pub timeout_minutes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) timing: Option<StageTiming>,
    #[serde(default)]
    pub parent: ParentBinding,
    /// A team slot's worker; its worktree is `request.workspace`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<StoredWorker>,
    /// The agent to resume instead of sending `request`; cleared once only
    /// a fresh agent will do (§6.7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<KeptAgent>,
    /// The slot's kept agent that cannot take this stage run: stopped before
    /// `request` is sent, then cleared (§6.7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<AetherAgentId>,
    /// This infrastructure replacement wakes its slot's failed agent in place
    /// (`resume` holds it until a refusal clears it); a slot wakes one once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub woken: bool,
    /// Aether was asked to wake it; one asked again refuses, as it is awake.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wake_asked: bool,
    /// It replaces a failure on the engine's login and waits on the engine:
    /// it spends no infrastructure retry and is not the slot's one wake.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub login_wake: bool,
    /// Not issued before this: an infrastructure retry waits out a cause
    /// that clears with time, such as an engine or login that is down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<Timestamp>,
    /// The wake is of an agent Aether stopped at its stage deadline, given a
    /// short one of its own: refused, the stage times out, with no fresh agent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deadline_wake: bool,
    /// The wake replaces a timeout, at a stage deadline old or new, so it is
    /// not the slot's one infrastructure wake.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timeout_wake: bool,
    /// The agent was told its stage deadline nears; it is told once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deadline_warned: bool,
    /// The wake resumes, still live, a lead that ended its task without its
    /// stage result: it is the slot's one warm resume, and spends no retry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub premature_resume: bool,
    /// `request.keep` only so an early end can be resumed warm
    /// (`SpawnPlan::outlives_task`): otherwise the agent ends with its attempt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outlives_task: bool,
    /// The effort rule `request.instructions` were rendered with, decided as
    /// the spawn was reserved. `None` on a spawn stored by 1.6.3, which its
    /// instructions tell instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_contract: Option<EffortContract>,
    /// The reviewers `request.instructions` named (`SpawnPlan::reviewers`):
    /// empty when bounded by policy, `None` when the agent owed none or 1.6.3
    /// stored the spawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_reviewers: Option<Vec<ModelChoice>>,
    /// What a woken agent is retuned to before its findings: its slot held to
    /// the stored plan and the policy's cap, where that differs from what it
    /// ran. `None` when it runs on as it is, or 1.6.3 stored the spawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_retune: Option<ModelChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review_findings: Option<super::review::FindingsFile>,
    /// The item's deadline as the spawn was reserved: no move of
    /// `request.deadline` (a wake, a hold, a steer, a delayed retry) passes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_deadline: Option<Timestamp>,
    /// Reserved by an archond with the hang guard, whose `request.deadline`
    /// only an item's deadline sets; an older one's stage deadline is lifted.
    #[serde(default)]
    pub hang_guarded: bool,
    /// A late helper inherited a deadline after its item's. The sweep
    /// reconciles the tree even if the creation event has advanced.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) deadline_cap_pending: bool,
}

impl StoredSpawn {
    /// Whether its agent is kept past its attempt for a later one (§6.7); one
    /// that only [`Self::outlives_task`] for a warm resume is not.
    pub(crate) fn keeps_agent(&self) -> bool {
        assert!(
            !self.outlives_task || self.request.keep,
            "an agent outlives its task only as Aether keeps it"
        );
        self.request.keep && !self.outlives_task
    }

    /// The effort rule `request` was rendered with; `None` when nothing
    /// recorded tells, which the watchdog reads as permissive. Only the
    /// [`issuing_spawn`] of an agent tells the rule that agent holds.
    pub(crate) fn issued_effort_contract(&self) -> Option<EffortContract> {
        // What was recorded wins: a brief may quote a rule's words.
        self.effort_contract
            .or_else(|| contract::stated_effort_contract(&self.request.instructions))
    }

    /// The reviewers `request` named, each at the effort it stated; `None`
    /// when it left them to the model policy or nothing recorded tells.
    pub(crate) fn named_reviewers(&self) -> Option<Vec<ModelChoice>> {
        let named = match &self.issued_reviewers {
            Some(recorded) => recorded.clone(),
            None => contract::stated_reviewers(&self.request.instructions)?,
        };
        Some(named).filter(|named| !named.is_empty())
    }
}

/// The spawn whose request created the agent stage run `id` holds: its own,
/// or for a resumed or woken agent that of the earlier stage run of the same
/// run that bound it first. `None` when a spawn on the way is gone.
pub(crate) fn issuing_spawn(
    store: &Store,
    id: &StageRunId,
) -> Result<Option<StoredSpawn>, ArchonError> {
    let spawn = match load_spawn(store, id) {
        Ok(spawn) => spawn,
        Err(ArchonError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    if spawn.resume.is_none() {
        return Ok(Some(spawn));
    }
    first_issuing(store, store.stage_run(id)?, spawn)
}

/// [`issuing_spawn`] for `spawn`, the request of `stage`, which need not be stored yet.
fn first_issuing(
    store: &Store,
    mut stage: StageRun,
    mut spawn: StoredSpawn,
) -> Result<Option<StoredSpawn>, ArchonError> {
    let stages = store.stage_runs(&stage.run)?;
    // Each step goes strictly earlier, so the walk ends within the run.
    for _ in 0..stages.len() {
        let Some(kept) = &spawn.resume else {
            return Ok(Some(spawn));
        };
        let holder = stages
            .iter()
            .filter(|s| s.started_at < stage.started_at)
            .filter(|s| s.aether_agent.as_ref() == Some(&kept.agent))
            .max_by_key(|s| s.started_at);
        let Some(holder) = holder else {
            return Ok(None);
        };
        assert_eq!(holder.run, stage.run, "a kept agent stays in its run");
        spawn = match load_spawn(store, &holder.id) {
            Ok(spawn) => spawn,
            Err(ArchonError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        stage = holder.clone();
    }
    Ok(spawn.resume.is_none().then_some(spawn))
}

/// The agent kept from the slot's previous attempt, and what it is told to
/// make it fix its own work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeptAgent {
    pub agent: AetherAgentId,
    pub message: String,
    /// The summary of a final message that left out the ship record, kept
    /// once the agent was asked for the record (§6.7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_record: Option<String>,
    /// Notes steered in while it was parked, told after `message`, oldest first.
    /// A hand-over stored before they were kept apart has them in `message`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<ParkedNote>,
}

/// A steer's note a kept agent missed while parked, with who wrote it: only the
/// operator's goes as their relayed words, any other as Archon's note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ParkedNote {
    pub by: SteeredBy,
    pub text: String,
}

/// The branch a team slot's worker worktree must have checked out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredWorker {
    pub role: String,
    pub branch: String,
}

/// Whether `request.parent` is final. Aether fingerprints the whole
/// `create_agent` frame under its key, so once a request may have reached
/// Aether its parent can never change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ParentBinding {
    /// The parent in the request is what Aether was, or will be, sent. A
    /// record from before run nodes existed has no field and is bound to
    /// no parent: Aether may already hold that stage agent as a root.
    #[default]
    Bound,
    /// Reserved and never issued: bound to the run's node at first issue.
    Pending,
}

pub(super) fn request_key(id: &StageRunId) -> String {
    format!("{STAGE_SPAWN_PREFIX}{id}")
}

pub(crate) fn load_spawn(store: &Store, id: &StageRunId) -> Result<StoredSpawn, ArchonError> {
    let raw = store
        .kv_get(&request_key(id))?
        .ok_or_else(|| ArchonError::NotFound(format!("spawn request of stage run {id}")))?;
    let stored: StoredSpawn = serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("spawn request of stage run {id}: {e}")))?;
    assert_eq!(
        stored.request.idempotency_key,
        id.as_str(),
        "spawn request stored under another stage run"
    );
    Ok(stored)
}

pub(super) fn save_spawn(
    store: &mut Store,
    id: &StageRunId,
    spawn: &StoredSpawn,
) -> Result<(), ArchonError> {
    let (key, value) = spawn_entry(id, spawn)?;
    store.kv_set(&key, &value)
}

/// The `kv` key and value `spawn` is stored under for stage run `id`, for a
/// caller that saves it in one write with other keys.
pub(super) fn spawn_entry(
    id: &StageRunId,
    spawn: &StoredSpawn,
) -> Result<(String, String), ArchonError> {
    assert_eq!(spawn.request.idempotency_key, id.as_str());
    Ok((request_key(id), serde_json::to_string(spawn)?))
}

/// Which retry of its slot a replacement is, the time before which it is
/// not issued (a passing cause it waits out), the failed agent it wakes, and
/// the short deadline of a wake at the stage deadline.
/// All are stored with its request, before the stage run exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Retry {
    pub nth: usize,
    pub not_before: Option<Timestamp>,
    pub wake: Option<KeptAgent>,
    /// A deadline wake's own deadline, this long after the replacement starts.
    pub extension: Option<chrono::Duration>,
    /// It replaces a failure on its engine's login (`StoredSpawn::login_wake`).
    pub engine_login: bool,
    /// It resumes a live lead that ended early (`StoredSpawn::premature_resume`).
    pub premature: bool,
    /// It replaces a timeout (`StoredSpawn::timeout_wake`).
    pub timeout: bool,
}

/// Move the deadline in stage run `id`'s stored request to `until`, as
/// Aether now has it for an agent it holds, unless it is already later;
/// returns the deadline it keeps.
pub(super) fn move_deadline(
    store: &mut Store,
    id: &StageRunId,
    until: Timestamp,
) -> Result<Timestamp, ArchonError> {
    let mut spawn = load_spawn(store, id)?;
    assert!(spawn.item_deadline.is_none_or(|item| until <= item));
    let kept = spawn
        .request
        .deadline
        .map_or(until, |stored| stored.max(until));
    assert!(kept >= until, "a held deadline only moves later");
    spawn.request.deadline = Some(kept);
    save_spawn(store, id, &spawn)?;
    Ok(kept)
}

/// Whether stage run `id` may be issued at `now`; one without a stored
/// request is, so that issuing settles it, as is one past its item's
/// deadline, which its claim fails.
pub(super) fn due(store: &Store, id: &StageRunId, now: Timestamp) -> Result<bool, ArchonError> {
    match load_spawn(store, id) {
        Ok(spawn) => Ok(spawn.not_before.is_none_or(|until| until <= now)
            || spawn.item_deadline.is_some_and(|at| at <= now)),
        Err(ArchonError::NotFound(_)) => Ok(true),
        Err(error) => Err(error),
    }
}

fn record_host_context(
    store: &mut Store,
    id: &StageRunId,
    host_context: archon_core::config::HostContext,
) -> Result<(), ArchonError> {
    let mut stage = store.stage_run(id)?;
    assert_eq!(&stage.id, id, "the stored stage matches its key");
    if stage.host_context == host_context {
        return Ok(());
    }
    if stage.aether_agent.is_some() {
        return Err(ArchonError::Invalid(format!(
            "stage run {id} cannot change its agent's host context"
        )));
    }
    stage.host_context = host_context;
    store.upsert_stage_run(&stage)
}

/// Delete the stored requests nothing reads any more: of settled stage runs
/// (a kept agent's once its run's node retired) and of ones never recorded.
pub(crate) fn prune_settled_requests(store: &mut Store) -> Result<usize, ArchonError> {
    let mut pruned = 0;
    for (key, _) in store.kv_prefix(STAGE_SPAWN_PREFIX)? {
        let raw = key
            .strip_prefix(STAGE_SPAWN_PREFIX)
            .expect("ranged by prefix");
        let id = StageRunId::parse(raw)
            .map_err(|e| ArchonError::Corrupt(format!("spawn request key {key}: {e}")))?;
        let settled = match store.stage_run(&id) {
            Ok(stage) => stage.state.is_terminal() && !resume::request_in_use(store, &stage)?,
            Err(ArchonError::NotFound(_)) => true,
            Err(error) => return Err(error),
        };
        if settled {
            store.kv_delete(&key)?;
            pruned += 1;
        }
    }
    Ok(pruned)
}

/// Whether no `create_agent` was ever sent for stage run `id`: its spawn is
/// not bound yet, or missing, which `claim` settles without Aether.
pub(super) fn never_sent(store: &Store, id: &StageRunId) -> Result<bool, ArchonError> {
    match load_spawn(store, id) {
        Ok(spawn) => {
            let pending = spawn.parent == ParentBinding::Pending;
            assert!(
                !pending || spawn.request.parent.is_none(),
                "an unbound spawn names no node"
            );
            Ok(pending)
        }
        Err(ArchonError::NotFound(_)) => Ok(true),
        Err(error) => Err(error),
    }
}

/// The Aether run each `spawning` stage's agent joins, for the stages
/// whose create may have reached Aether already; `None` where that run is
/// not known yet. A stage not yet bound to its node was never sent.
pub(crate) fn runs_awaiting_spawn(store: &Store) -> Result<Vec<Option<AetherRunId>>, ArchonError> {
    let mut runs = Vec::new();
    for stage in store.live_stage_runs()? {
        if stage.state != StageState::Spawning {
            continue;
        }
        let spawn = match load_spawn(store, &stage.id) {
            Ok(spawn) => spawn,
            // `claim` fails such a stage before anything is sent.
            Err(ArchonError::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        if spawn.parent == ParentBinding::Pending {
            assert!(spawn.request.parent.is_none(), "unbound yet names a node");
            continue;
        }
        let joins = match &spawn.request.parent {
            // Its node's run, recorded with the node before it was bound.
            Some(_) => store.run(&stage.run)?.aether_run,
            // A root from before run nodes: the run it attached to, if any.
            None => spawn.request.attach_run.clone(),
        };
        runs.push(joins);
    }
    Ok(runs)
}

/// The item's budget (its own, else the per-item cap) and its spend;
/// `None` when neither is set or budgets are switched off.
pub(crate) fn item_budget(
    ctx: &DaemonContext,
    store: &Store,
    item: &QueueItem,
    estimates: bool,
) -> Result<Option<ItemBudget>, ArchonError> {
    let caps = resolve::item_caps(ctx, item.repo.as_ref());
    if !caps.budgets_enabled {
        return Ok(None);
    }
    let budget = item.budget_usd.unwrap_or(caps.budget_usd_per_item);
    assert!(budget.is_finite() && budget >= 0.0, "budgets are validated");
    if budget == 0.0 {
        return Ok(None);
    }
    let spent = store.spend_for_item(&item.id, estimates)?;
    Ok(Some(ItemBudget {
        cap_usd: budget,
        spent_usd: spent,
    }))
}

/// Why the run cannot take more agents.
struct Exhausted {
    stage: String,
    error: String,
}

/// What became of a run's pending spawns.
enum Reserved {
    Spawned(Vec<StageRunId>),
    /// Every provider a stage may use is out of quota: they stay pending.
    Waiting(Vec<SpawnPlan>),
    Blocked(Exhausted),
}

/// Move up to `slots` pending spawns of `run` into `spawning` stage runs.
pub(super) async fn reserve(
    ctx: &DaemonContext,
    table: &mut RunTable,
    run: &PipelineRunId,
    slots: u32,
    catalog: &archon_core::model_tier::ModelCatalog,
) -> Result<FollowUp, ArchonError> {
    assert!(slots > 0, "the planner grants at least one slot");
    let Some(queue) = table.pending.get_mut(run) else {
        return Ok(FollowUp::default());
    };
    let take = queue.len().min(slots as usize);
    let plans: Vec<SpawnPlan> = queue.drain(..take).collect();
    if queue.is_empty() {
        table.pending.remove(run);
    }
    let spec = table.drivers.get(run).map(|driver| driver.spec().clone());
    let (reserved, before, after) = {
        let mut store = ctx.store.lock().await;
        let item_id = store.run(run)?.item;
        let before = store.item(&item_id)?.model_plan.into_plan();
        let reserved = reserve_plans(ctx, &mut store, (run, spec.as_deref()), plans, catalog)?;
        let after = store.item(&item_id)?.model_plan.into_plan();
        (reserved, before, after)
    };
    // A repair or quota move that left the plan as it was has nothing to follow.
    if before != after {
        super::model_catalog::follow_models(table, run, (&before, &after), catalog);
    }
    match reserved {
        Reserved::Spawned(ids) => Ok(FollowUp {
            issue: ids,
            ..FollowUp::default()
        }),
        Reserved::Waiting(plans) => {
            let queue = table.pending.entry(run.clone()).or_default();
            queue.splice(0..0, plans);
            Ok(FollowUp::default())
        }
        Reserved::Blocked(exhausted) => {
            let run = ctx.store.lock().await.run(run)?;
            finish::fail_run(ctx, table, run, exhausted.stage, exhausted.error, true).await
        }
    }
}

/// `spec` is the run's pipeline, `None` once its driver is gone; with it,
/// stages are routed by quota first (`quota::reroute_spawns`).
fn reserve_plans(
    ctx: &DaemonContext,
    store: &mut Store,
    (run_id, spec): (&PipelineRunId, Option<&PipelineSpec>),
    mut plans: Vec<SpawnPlan>,
    catalog: &archon_core::model_tier::ModelCatalog,
) -> Result<Reserved, ArchonError> {
    if crate::learned::cached_catalog(ctx, store)?.as_ref() != Some(catalog)
        || catalog.not_ready_reason().is_some()
    {
        return Ok(Reserved::Waiting(plans));
    }
    let run = store.run(run_id)?;
    if run.state.is_terminal() || plans.is_empty() {
        return Ok(Reserved::Spawned(Vec::new()));
    }
    let mut item = store.item(&run.item)?;
    let Some(spec) = spec else {
        return Ok(Reserved::Waiting(plans));
    };
    let repo = item
        .repo
        .as_ref()
        .map(|id| store.repo(&resolve::repo_ref(id)))
        .transpose()?;
    let env = RepoEnv::new(repo.clone())?;
    let read = (&env, spec, catalog);
    let Some(repaired) = repair_reserved(ctx, store, &mut item, &plans, read)? else {
        return Ok(Reserved::Waiting(plans));
    };
    plans = repaired.pending;
    // Before quota reads them: a kept agent's resume waits for its own provider.
    for plan in &mut plans {
        if let Some(kept) = super::resume::kept_model(store, (&run, &item), plan, catalog)? {
            plan.choice = kept;
        }
    }
    let replaced = repaired.replaced;
    let stored = item.model_plan.plan().clone();
    {
        let target = (&mut item, spec);
        let read = (repo.as_ref(), replaced.as_ref());
        let routed = crate::quota::reroute_spawns(ctx, store, target, &mut plans, read)?;
        if routed == crate::quota::Reserve::Wait {
            return Ok(Reserved::Waiting(plans));
        }
    }
    // A reroute that followed the stored plan moves the drained plans with it.
    let followed = (&stored, item.model_plan.plan());
    if let Err(error) = super::model_catalog::follow_stored(&mut plans, followed, catalog, &item) {
        if error.is_store() {
            return Err(error);
        }
        tracing::info!(item = %item.id, %error, "pending stages wait for a usable model");
        return Ok(Reserved::Waiting(plans));
    }
    reserve_checked(ctx, store, &run, spec, item, plans, (&env, catalog))
}

/// Pending plans repaired in the catalog, and the stored plan the repair
/// `replaced` when it changed one.
struct RepairedPending {
    pending: Vec<SpawnPlan>,
    replaced: Option<ModelPlan>,
}

/// `item`'s pending `plans` repaired in the catalog, storing the item when its
/// plan changed; `None` while they wait.
fn repair_reserved(
    ctx: &DaemonContext,
    store: &mut Store,
    item: &mut QueueItem,
    plans: &[SpawnPlan],
    (env, spec, catalog): (
        &RepoEnv,
        &PipelineSpec,
        &archon_core::model_tier::ModelCatalog,
    ),
) -> Result<Option<RepairedPending>, ArchonError> {
    assert!(!plans.is_empty(), "only pending stages are repaired");
    let (repaired, pending) =
        match super::model_catalog::repair_pending(ctx, store, item, plans, catalog, env, spec) {
            Ok(repaired) => repaired,
            Err(error) if error.is_store() => return Err(error),
            Err(error) => {
                tracing::info!(item = %item.id, %error, "pending stages wait for a usable model");
                return Ok(None);
            }
        };
    assert_eq!(pending.len(), plans.len(), "every pending stage is kept");
    if repaired.model_plan == item.model_plan {
        let replaced = None;
        return Ok(Some(RepairedPending { pending, replaced }));
    }
    // The plan the repair replaced: its moves are noted with the reroute's.
    let replaced = item.model_plan.plan().clone();
    *item = repaired;
    item.updated_at = archon_core::now().max(item.updated_at);
    store.update_item(item)?;
    let replaced = Some(replaced);
    Ok(Some(RepairedPending { pending, replaced }))
}

fn reserve_checked(
    ctx: &DaemonContext,
    store: &mut Store,
    run: &PipelineRun,
    spec: &PipelineSpec,
    item: QueueItem,
    mut plans: Vec<SpawnPlan>,
    (env, catalog): (&RepoEnv, &archon_core::model_tier::ModelCatalog),
) -> Result<Reserved, ArchonError> {
    if plans[0].kind == StageKind::Design
        && let Err(error) = crate::knobs::require_design_enabled(ctx)
    {
        return Ok(Reserved::Blocked(Exhausted {
            stage: plans[0].stage_id.clone(),
            error: error.to_string(),
        }));
    }
    if let Err(error) =
        super::acceptance::select_model(ctx, store, &item, run, &mut plans, (None, None))
    {
        if error.is_store() {
            return Err(error);
        }
        return Ok(Reserved::Blocked(Exhausted {
            stage: archon_pipeline::acceptance::STAGE.into(),
            error: error.to_string(),
        }));
    }
    let estimates = ctx.config.limits.count_estimated_cost;
    let budget = item_budget(ctx, store, &item, estimates)?;
    if let Some(used_up) = budget.filter(|budget| budget.left() <= 0.0) {
        let error = used_up.used_up(&item.id);
        let stage = plans[0].stage_id.clone();
        return Ok(Reserved::Blocked(Exhausted { stage, error }));
    }
    if budget.is_some()
        && let Some(error) = review_refusal(ctx, store, &item, env.repo.as_ref(), &plans)
    {
        let stage = plans[0].stage_id.clone();
        return Ok(Reserved::Blocked(Exhausted { stage, error }));
    }
    {
        let cap = env.agent_cap(ctx, &run.pipeline);
        for plan in &mut plans {
            super::swarm::brief(plan, spec, cap, None);
        }
    }
    plans =
        match super::model_catalog::repair_pending(ctx, store, &item, &plans, catalog, env, spec) {
            Ok((_, pending)) => pending,
            Err(error) if error.is_store() => return Err(error),
            Err(error) => {
                tracing::info!(item = %item.id, %error, "pending stages wait for a usable model");
                return Ok(Reserved::Waiting(plans));
            }
        };
    let left = budget.map(|budget| budget.left());
    let ids = reserve_each(ctx, store, (run, &item, env.repo.as_ref()), plans, left)?;
    Ok(Reserved::Spawned(ids))
}

/// Why a stage in `plans` owes reviewers that an item budget forbids, found
/// before any agent starts rather than after the work is committed.
fn review_refusal(
    ctx: &DaemonContext,
    store: &Store,
    item: &QueueItem,
    repo: Option<&Repo>,
    plans: &[SpawnPlan],
) -> Option<String> {
    let policy = RepoEnv::new(repo.cloned()).ok()?.resolved_policy(ctx);
    let catalog = store.model_catalog();
    plans.iter().find_map(|plan| {
        let named = plan.reviewers.as_deref()?;
        let why = contract::governed_review_refusal(
            Some(named),
            &plan.choice.model,
            &policy,
            (&ctx.config.review, &catalog),
        )?;
        Some(format!(
            "BLOCKED: item {} has review {} and a budget: {why}",
            item.id, item.autonomy.review
        ))
    })
}

/// Reserve each of `plans` of `run` as a `spawning` stage run with its
/// share of `budget`; a slot already filled is skipped.
fn reserve_each(
    ctx: &DaemonContext,
    store: &mut Store,
    (run, item, repo): (&PipelineRun, &QueueItem, Option<&Repo>),
    plans: Vec<SpawnPlan>,
    budget: Option<f64>,
) -> Result<Vec<StageRunId>, ArchonError> {
    assert_eq!(run.item, item.id, "the run is the item's");
    assert!(!plans.is_empty(), "a reservation has plans");
    let onto = onto_section(store, item, run, plans[0].workspace)?;
    let sections = run_sections(ctx, store, run, item, repo, plans[0].workspace)?;
    let experiments = experiments::item_dir(&ctx.paths, &item.id);
    let existing = store.stage_runs(&run.id)?;
    let catalog = store.model_catalog();
    let mut ids = Vec::new();
    for plan in plans {
        // The driver only emits empty slots; a filled one means a bug upstream.
        if existing.iter().any(|s| same_slot(s, &plan)) {
            tracing::error!(run = %run.id, stage = plan.stage_id, fan = plan.fan_index, "slot already has a stage run; not spawning it twice");
            continue;
        }
        let told = lead_told(store, run, &plan)?;
        let target = Target {
            run,
            item,
            repo,
            config: &ctx.config,
            references: sends_references(ctx, item)?,
            catalog: &catalog,
            governed: budget.is_some(),
            onto: &onto,
            sections: &sections,
            told: &told,
            experiments: &experiments,
            replacing: None,
        };
        let share = slot_budget(budget, &plan);
        let now = archon_core::now();
        ids.push(reserve_one(store, &target, &plan, share, now, None)?);
    }
    Ok(ids)
}

/// Whether `item`'s agents are sent its approved intent as references: it has
/// one and the engine takes them.
fn sends_references(ctx: &DaemonContext, item: &QueueItem) -> Result<bool, ArchonError> {
    if item.intent.is_none() {
        return Ok(false);
    }
    let client = ctx.aether.client()?;
    Ok(client.welcome().features.iter().any(|f| f == "references"))
}

/// What a `review` item's post asks of the agent of `plan`: told only to the
/// lead that holds the review of a pipeline that only reviews.
fn lead_told(
    store: &Store,
    run: &PipelineRun,
    plan: &SpawnPlan,
) -> Result<super::review_post::Told, ArchonError> {
    if !plan.only_reviews || plan.reviewers.is_none() {
        return Ok(super::review_post::Told::default());
    }
    let told = super::review_post::told(store, run, &plan.stage_id)?;
    assert!(
        told.delivery.is_none() || !told.section.is_empty(),
        "a delivery names the comment it posts"
    );
    Ok(told)
}

/// What the contract of every agent of `item`'s run says of the pull request
/// or other item's branch it delivers into, or reviews.
fn onto_section(
    store: &Store,
    item: &QueueItem,
    run: &PipelineRun,
    mode: WorkspaceMode,
) -> Result<String, ArchonError> {
    if mode != WorkspaceMode::Worktree {
        return Ok(String::new());
    }
    if item.onto.is_some() {
        return Ok(super::onto::section(item.onto.as_deref()));
    }
    let reviewed = super::onto::run_start_review(store, item, run)?;
    let stacked = super::onto::stacked_section(reviewed.as_ref());
    Ok(stacked + &super::onto::local::section(store, &item.id)?)
}

/// What the store adds to the contract of every agent of `run` after its
/// [`onto_section`]: where the item's dependencies left their work, its
/// initiative, and the run's lessons, then the repository's checks, the
/// build cache and the artifact store.
fn run_sections(
    ctx: &DaemonContext,
    store: &Store,
    run: &PipelineRun,
    item: &QueueItem,
    repo: Option<&Repo>,
    mode: WorkspaceMode,
) -> Result<String, ArchonError> {
    assert_eq!(run.item, item.id, "the run is the item's");
    let artifacts = ctx.paths.artifacts();
    let dependencies = dependencies::section(store, run, item, mode, &artifacts)?;
    let initiative = dependencies::initiative_brief(store, item)?;
    let lessons = learned::lessons_for_run(store, run, item)?;
    assert!(
        lessons.len() <= CONTRACT_LESSONS,
        "a contract carries at most {CONTRACT_LESSONS} lessons"
    );
    let initiative = contract::initiative_rules(initiative.as_ref());
    let lessons = contract::lesson_rules(&lessons)?;
    let env = RepoEnv::new(repo.cloned())?;
    let tiers = env.tiers()?;
    let (affected, gated) = fast_check_now(store, run, &env, &tiers, mode)?;
    let integration = integration_now(store, run, &env, &tiers, mode)?;
    let fast = contract::FastCheck {
        affected: affected.as_ref(),
        gated,
        integration: integration.as_deref(),
    };
    let checks = contract::check_rules(&tiers.checks, fast);
    let cache = build_cache_section(ctx, &env, &item.id);
    let storage = contract::artifact_rules(&ctx.config.artifacts);
    let intent = super::acceptance::section(store, run, item)?;
    Ok([
        dependencies,
        initiative,
        lessons,
        checks,
        cache,
        storage,
        intent,
        crate::clarifications::stage_section(store, &item.id)?,
    ]
    .concat())
}

/// What the run's change as committed affects, where its fast check selects
/// units and the run has a worktree, and whether ship runs that check again.
/// The selection only informs the agent: when git cannot read it, the
/// contract states the rule without it.
fn fast_check_now(
    store: &Store,
    run: &PipelineRun,
    env: &RepoEnv,
    tiers: &RepoTiers,
    mode: WorkspaceMode,
) -> Result<(Option<Affected>, bool), ArchonError> {
    let (Some(repo), Some(template)) = (&env.repo, tiers.checks.fast.as_deref()) else {
        return Ok((None, false));
    };
    assert!(run.workspace.is_absolute(), "run workspaces are absolute");
    let gated = fast_check::trusted(repo)?.is_some();
    if mode != WorkspaceMode::Worktree || !selects(template) {
        return Ok((None, gated));
    }
    let vars = super::recover::load_run_vars(store, &run.id)?;
    let base = super::ship::base_of(store, run, &vars)?;
    match fast_check::affected_by(&run.workspace, &base) {
        Ok(affected) => Ok((Some(affected), gated)),
        Err(error) => {
            tracing::warn!(run = %run.id, %error, "the change's packages are unknown; the contract omits them");
            Ok((None, gated))
        }
    }
}

/// The integration branch the run's pull request is for, when it is one
/// (see [`fast_check::integration_target`]). Unknown reads as none, so the
/// contract keeps its default checks.
fn integration_now(
    store: &Store,
    run: &PipelineRun,
    env: &RepoEnv,
    tiers: &RepoTiers,
    mode: WorkspaceMode,
) -> Result<Option<String>, ArchonError> {
    if mode != WorkspaceMode::Worktree || env.repo.is_none() {
        return Ok(None);
    }
    assert!(run.workspace.is_absolute(), "run workspaces are absolute");
    let vars = super::recover::load_run_vars(store, &run.id)?;
    let target = super::ship::base_of(store, run, &vars)?;
    let fork_base = env.fork_base(tiers);
    match fast_check::integration_target(&run.workspace, &target, tiers, fork_base.as_deref()) {
        Ok(found) => Ok(found),
        Err(error) => {
            tracing::warn!(run = %run.id, %error, "the release branch is unread; the contract keeps its default checks");
            Ok(None)
        }
    }
}

/// The Build cache section, unless the repository (or none) builds into
/// its worktrees.
fn build_cache_section(ctx: &DaemonContext, env: &RepoEnv, item: &QueueItemId) -> String {
    let Some(repo) = &env.repo else {
        return String::new();
    };
    let mode = env.config.build_cache(&ctx.config.worktrees);
    let target = crate::build_cache::target_dir(&ctx.paths, &repo.name, item, mode);
    contract::build_cache_rules(target.as_deref(), mode == BuildCache::Shared)
}

fn same_slot(stage: &StageRun, plan: &SpawnPlan) -> bool {
    stage.stage_id == plan.stage_id
        && stage.attempt == plan.attempt
        && stage.fan_index == plan.fan_index
}

pub(super) fn same_slot_as(a: &StageRun, b: &StageRun) -> bool {
    a.run == b.run
        && a.stage_id == b.stage_id
        && a.attempt == b.attempt
        && a.fan_index == b.fan_index
}

/// The run a spawn belongs to.
struct Target<'a> {
    run: &'a PipelineRun,
    item: &'a QueueItem,
    repo: Option<&'a Repo>,
    /// The global `[models]` policy, which the repository's narrows.
    config: &'a Config,
    references: bool,
    catalog: &'a archon_core::model_tier::ModelCatalog,
    /// Whether a dollar budget bounds the item, so reviewers must report cost.
    governed: bool,
    /// The contract's section on what the run delivers into ([`onto_section`]).
    onto: &'a str,
    /// The contract's other sections on the run itself ([`run_sections`]).
    sections: &'a str,
    /// What this agent is told of a `review` item's required post, and, for a
    /// lead that only delivers a kept pass, what replaces its review.
    told: &'a super::review_post::Told,
    /// The item's directory for reviewers' experiment copies.
    experiments: &'a Path,
    replacing: Option<&'a StageRun>,
}

impl Target<'_> {
    /// Whether the agent of `plan` gets Aether's `delegate`: its stage
    /// allows it, or the item's `tools = yolo` withholds nothing.
    fn delegates(&self, plan: &SpawnPlan) -> bool {
        super::model_catalog::delegates(plan, self.item)
    }

    /// What the contract says of the item's deadline `window` and the hang guard.
    fn deadline_rules(&self, plan: &SpawnPlan, window: Option<deadline::Effective>) -> String {
        assert!(
            window.is_none_or(|window| window.minutes >= plan.timeout_minutes),
            "the plan's minutes never exceed its window"
        );
        let mut deadline = window
            .map(|window| contract::deadline_rule(plan.kind, plan.workspace, window))
            .unwrap_or_default();
        let hang_minutes = self.config.limits.hang_minutes;
        if hang_minutes > 0 {
            deadline.push_str(&contract::hang_rule(hang_minutes));
        }
        deadline
    }

    /// The stage contract, with its reviewers' models, its item's deadline `window`, the hang guard, the
    /// run's own sections and, when the agent can delegate, the rules and model policy for that.
    fn instructions(
        &self,
        plan: &SpawnPlan,
        window: Option<deadline::Effective>,
        (workers, effort): (Option<&Narrowed>, EffortContract),
    ) -> String {
        assert!(!plan.instructions.is_empty(), "every stage has a contract");
        // An unreadable policy refuses this spawn when it is issued (`claim`).
        let policy = RepoEnv::new(self.repo.cloned())
            .map(|env| env.policy_in(self.config, &self.catalog.aliases()));
        // A lead that only delivers a kept pass is told of no review to run.
        let delivery = self.told.delivery.as_ref();
        let unreviewed = delivery.and_then(|_| contract::without_review_rules(&plan.instructions));
        let (own, reviewers) = match &unreviewed {
            Some(own) => (own.as_str(), String::new()),
            None => (
                plan.instructions.as_str(),
                reviewer_rules(plan, &policy, self, effort),
            ),
        };
        let onto = delivery.map_or(self.onto, |delivery| delivery.onto.as_str());
        let deadline = self.deadline_rules(plan, window);
        let post = self.told.section.as_str();
        let contract = format!("{own}{reviewers}{deadline}{onto}{}{post}", self.sections);
        // A lead that only delivers delegates no one, so it is given no rules for it.
        if delivery.is_some() || !self.delegates(plan) {
            return contract;
        }
        let models = match &policy {
            Ok(policy) => policy.describe(),
            Err(error) => format!("none: the repository's model policy cannot be read ({error})"),
        };
        let experiments = Some(self.experiments);
        let rules = match workers.is_some_and(|narrowed| narrowed.policy.workers.is_empty()) {
            true => contract::reviewer_delegation_rules(
                plan.workspace,
                &models,
                experiments,
                effort.sized(),
            ),
            false => contract::delegation_rules(
                plan.workspace,
                &models,
                self.config.limits.max_delegation_depth,
                experiments,
                effort.sized(),
            ),
        };
        let builders = self.builder_rules(plan, workers);
        let workers = workers.map(contract::worker_rule).unwrap_or_default();
        format!("{contract}{rules}{workers}{builders}")
    }

    /// The Builders section, for a work lead in a worktree whose pipeline
    /// declares builders; empty for any other agent, a `direct` one included.
    fn builder_rules(&self, plan: &SpawnPlan, workers: Option<&Narrowed>) -> String {
        if !plan.offers_builders || plan.workspace != WorkspaceMode::Worktree {
            return String::new();
        }
        assert_eq!(plan.kind, StageKind::Work, "only a work lead builds");
        let staffed = workers.is_some_and(|narrowed| !narrowed.policy.workers.is_empty());
        let tier = self.catalog.tier_of(&plan.choice.model);
        let peer_messaging = staffed && self.config.limits.peer_messaging;
        contract::builder_rules(&plan.choice, tier, staffed, peer_messaging)
    }
}

/// The models `plan`'s agent may delegate the reviewers it owes to, within
/// `policy` as it stands at this spawn rather than when the run began.
fn reviewer_rules(
    plan: &SpawnPlan,
    policy: &Result<ModelPolicy, ArchonError>,
    target: &Target<'_>,
    effort: EffortContract,
) -> String {
    let Some(named) = plan.reviewers.as_deref() else {
        return String::new();
    };
    assert!(
        plan.allow_delegation,
        "an agent owing reviewers delegates them"
    );
    let rules = match policy {
        Ok(policy) => contract::governed_reviewer_rules(
            Some(named),
            &plan.choice.model,
            policy,
            (&target.config.review, target.catalog),
            target.governed,
            effort.sized(),
        ),
        Err(error) => format!(
            "- Delegate no reviewer: the repository's model policy cannot be read ({error}).\n"
        ),
    };
    assert!(
        rules.ends_with('\n'),
        "contract sections end with a newline"
    );
    rules
}

/// Hold a new agent's effort, fresh or a replacement, to its item's stored
/// plan as it is now and, ruling (a), to the policy's cap if the daemon sized it.
fn hold_new_agent(target: &Target<'_>, plan: &mut SpawnPlan) {
    crate::sizing::hold_to_plan(target.item, plan);
    // An unreadable repository policy is refused when the spawn is claimed.
    if let Ok(env) = RepoEnv::new(target.repo.cloned()) {
        // The cap is no model id, so no alias changes it.
        let cap = env.policy_in(target.config, &Default::default()).max_effort;
        crate::sizing::hold_to_policy(target.item, cap, plan);
    }
}

/// A woken agent of a slot the daemon sized starts from what its latest
/// attempt on `kept`'s agent runs now, its model included; that choice is
/// returned. Any other slot keeps the driver's plan, as in 1.6.3.
fn hold_woken(
    store: &Store,
    target: &Target<'_>,
    kept: &KeptAgent,
    plan: &mut SpawnPlan,
) -> Result<Option<ModelChoice>, ArchonError> {
    let runs = store.stage_runs(&target.run.id)?;
    let woken = runs
        .iter()
        .filter(|s| s.stage_id == plan.stage_id && s.fan_index == plan.fan_index)
        .filter(|s| s.aether_agent.as_ref() == Some(&kept.agent))
        .max_by_key(|s| s.started_at);
    let Some(woken) = woken else {
        return Err(ArchonError::Invalid(format!(
            "agent {} to wake ran no attempt of {}",
            kept.agent, plan.stage_id
        )));
    };
    assert_eq!(woken.run, target.run.id, "the woken agent is of this run");
    let ran = woken.current_choice();
    let taken = crate::sizing::hold_to_woken(target.item, ran, plan);
    Ok(taken.then(|| ran.clone()))
}

fn omit_oversized_references(request: &mut SpawnRequest) -> Result<(), ArchonError> {
    const MIB: u64 = 1024 * 1024;
    let references = std::mem::take(&mut request.references);
    for reference in references {
        // Aether's file and image reference caps differ.
        let limit = match reference.kind {
            ReferenceKind::File => 16 * MIB,
            ReferenceKind::Image => 6 * MIB,
        };
        let path = &reference.path;
        let metadata = path.metadata().map_err(|e| {
            ArchonError::io(format!("inspect stage reference {}", path.display()), e)
        })?;
        assert!(path.is_absolute(), "stage references name workspace files");
        assert!(metadata.is_file(), "stage references are files");
        let bytes = metadata.len();
        if bytes <= limit {
            request.references.push(reference);
            continue;
        }
        tracing::warn!(stage = %request.idempotency_key, path = %path.display(), bytes, limit,
            "oversized stage reference delivered by path");
        writeln!(
            &mut request.instructions,
            "\nOpen oversized reference from disk: {} ({bytes} bytes, attachment limit {limit} bytes). Pass its path to delegates.",
            path.display(),
        ).expect("writing to a String is infallible");
    }
    Ok(())
}

/// The deadline of `plan`'s agent starting at `now`: its item's `item`
/// deadline, the only one a stage gets; the stage's own minutes stop
/// nothing (the hang guard does). One already passed is kept, so the spawn
/// is refused when claimed ([`ITEM_DEADLINE_PASSED`]).
fn bound_by_item(
    plan: &mut SpawnPlan,
    item: Option<Timestamp>,
    now: Timestamp,
) -> Option<deadline::Effective> {
    assert!(
        (1..=MAX_TIMEOUT_MINUTES).contains(&plan.timeout_minutes),
        "pipeline validation bounds timeout_minutes, got {}",
        plan.timeout_minutes
    );
    let window = deadline::of_item(now, item)?;
    assert_eq!(Some(window.at), item, "only the item's deadline binds");
    // The forewarning's reserve is a share of the window the agent is told.
    plan.timeout_minutes = window.minutes.min(MAX_TIMEOUT_MINUTES);
    Some(window)
}

fn resolve_stage_timing(
    store: &Store,
    target: &Target<'_>,
    plan: &mut SpawnPlan,
    retry: Option<&Retry>,
) -> Option<StageTiming> {
    assert!(plan.timeout_minutes > 0, "validated pipeline stage");
    let configured = target
        .item
        .stage_timeouts
        .get(&plan.stage_id)
        .copied()
        .unwrap_or(plan.timeout_minutes);
    plan.timeout_minutes = configured;
    let p90 = match store.stage_p90_seconds(
        &target.run.pipeline,
        &plan.stage_id,
        plan.choice.effort,
    ) {
        Ok(p90) => p90,
        Err(error) => {
            tracing::warn!(%error, run = %target.run.id, stage = %plan.stage_id, "stage timing unavailable; using configured timeout");
            return None;
        }
    };
    let deadline_wake = retry.is_some_and(|retry| retry.extension.is_some());
    if target.config.limits.learned_stage_timeouts()
        && !deadline_wake
        && let Some(minutes) = p90.and_then(|p90| stage_timing::learned_minutes(configured, p90))
    {
        plan.timeout_minutes = minutes;
    }
    assert!(
        plan.timeout_minutes <= configured,
        "history only caps a timeout"
    );
    Some(StageTiming::new(p90))
}

/// Persist the exact request, then the `spawning` stage run that owns it,
/// with the slot's `budget`. `retry` numbers an infrastructure replacement
/// of the slot.
fn reserve_one(
    store: &mut Store,
    target: &Target<'_>,
    plan: &SpawnPlan,
    budget: Option<f64>,
    now: Timestamp,
    retry: Option<Retry>,
) -> Result<StageRunId, ArchonError> {
    let mut held = plan.clone();
    let ran = if retry.as_ref().is_some_and(|r| r.timeout) {
        assert!(retry.as_ref().is_some_and(|r| r.wake.is_some()));
        assert_eq!(
            Some(&held.choice),
            target.replacing.map(StageRun::current_choice)
        );
        None
    } else {
        let ran = match retry.as_ref().and_then(|r| r.wake.as_ref()) {
            Some(kept) => hold_woken(store, target, kept, &mut held)?,
            None => None,
        };
        hold_new_agent(target, &mut held);
        ran
    };
    let timing = resolve_stage_timing(store, target, &mut held, retry.as_ref());
    // A delayed retry's window starts when it may be issued: it loses no working time.
    let start = retry.as_ref().and_then(|r| r.not_before).unwrap_or(now);
    let window = bound_by_item(&mut held, target.item.deadline, start);
    let wake_retune = ran
        .filter(|ran| *ran != held.choice)
        .map(|_| held.choice.clone());
    let plan = &held;
    let id = StageRunId::new();
    let nth = retry.as_ref().map(|r| r.nth);
    let workers = delegation_policy(target, plan);
    if let Some(narrowed) = workers.as_ref().filter(|n| !n.policy.workers.is_empty())
        && plan.kind == StageKind::Work
        && target.item.intent.is_some()
    {
        super::acceptance::record_builders(store, &id, &narrowed.policy, target.catalog)?;
    }
    // Decided once, here: the request's words and the record of them agree.
    let effort = EffortContract::of(target.config.models.effort_sizing());
    let issued = (&id, workers.as_ref(), effort);
    let mut request = build_request(target, plan, issued, budget, window, nth);
    let observes = super::acceptance::observes_requirements(store, target.run, &plan.stage_id)?;
    let intent = (target.references, plan.reports_requirements || observes);
    super::acceptance::attach(store, target.item, &mut request, intent)?;
    omit_oversized_references(&mut request)?;
    let mut spawn = stored_request(target, plan, request, timing, effort, wake_retune);
    bind_takeover(store, &target.run.id, plan, &mut spawn, now, retry)?;
    let note = workers.and_then(|narrowed| narrowed.note);
    record_reserved_stage(store, target, plan, &id, now, note.as_deref(), &mut spawn)?;
    Ok(id)
}

fn stored_request(
    target: &Target<'_>,
    plan: &SpawnPlan,
    request: SpawnRequest,
    timing: Option<StageTiming>,
    effort: EffortContract,
    wake_retune: Option<ModelChoice>,
) -> StoredSpawn {
    assert!(plan.timeout_minutes > 0, "a stage has an expected duration");
    assert_eq!(
        request.choice, plan.choice,
        "the stored choice matches the request"
    );
    StoredSpawn {
        request,
        timeout_minutes: plan.timeout_minutes,
        timing,
        parent: ParentBinding::Pending,
        team: plan.team.as_ref().map(|slot| StoredWorker {
            role: slot.role.clone(),
            branch: slot.branch.clone(),
        }),
        resume: None,
        replaces: None,
        woken: false,
        wake_asked: false,
        login_wake: false,
        not_before: None,
        deadline_wake: false,
        timeout_wake: false,
        deadline_warned: false,
        premature_resume: false,
        outlives_task: plan.outlives_task,
        effort_contract: Some(effort),
        issued_reviewers: plan.reviewers.clone(),
        wake_retune,
        review_findings: None,
        item_deadline: target.item.deadline,
        hang_guarded: true,
        deadline_cap_pending: false,
    }
}

fn bind_takeover(
    store: &Store,
    run: &PipelineRunId,
    plan: &SpawnPlan,
    spawn: &mut StoredSpawn,
    now: Timestamp,
    retry: Option<Retry>,
) -> Result<(), ArchonError> {
    let not_before = retry.as_ref().and_then(|r| r.not_before);
    // Held as it is reserved, so no sweep issues it early; its window starts then.
    assert!(
        not_before.is_none_or(|until| until > now),
        "a retry waits until later"
    );
    // An infrastructure replacement is a fresh agent: the kept one was lost.
    let (resume, replaces) = match resume::takeover(store, run, (plan, spawn), retry.is_some())? {
        Takeover::Fresh => (None, None),
        Takeover::Resume(kept) => (
            Some(resume::with_deadline(kept, spawn.request.deadline)),
            None,
        ),
        Takeover::Replace(agent) => (None, Some(agent)),
    };
    let extension = retry.as_ref().and_then(|r| r.extension);
    let retry_login = retry.as_ref().is_some_and(|r| r.engine_login);
    assert!(
        !retry_login || not_before.is_none(),
        "a login retry waits on its engine, not a clock"
    );
    extend(spawn, extension, not_before, now);
    let premature = retry.as_ref().is_some_and(|r| r.premature);
    let timeout = retry.as_ref().is_some_and(|r| r.timeout);
    let wake = retry.and_then(|r| r.wake);
    assert!(!premature || wake.is_some(), "a warm resume keeps its lead");
    // A lead that ended early is live and parked: it is told to go on, not woken.
    let woken = wake.is_some() && !premature;
    assert!(
        wake.is_some() || extension.is_none(),
        "only a wake is extended"
    );
    let (resume, replaces) = match wake {
        Some(kept) => {
            let woken = resume::wake_in(resume, replaces, kept);
            (
                Some(resume::with_deadline(woken, spawn.request.deadline)),
                None,
            )
        }
        None => (resume, replaces),
    };
    spawn.resume = resume;
    spawn.replaces = replaces;
    spawn.woken = woken;
    spawn.premature_resume = premature;
    spawn.login_wake = retry_login;
    spawn.not_before = not_before;
    spawn.deadline_wake = extension.is_some();
    spawn.timeout_wake = timeout && woken;
    Ok(())
}

/// Give a deadline wake's `spawn` its own deadline, `extension` from `now`,
/// never past its item's; any other spawn keeps its own.
fn extend(
    spawn: &mut StoredSpawn,
    extension: Option<chrono::Duration>,
    not_before: Option<Timestamp>,
    now: Timestamp,
) {
    let Some(extension) = extension else {
        return;
    };
    assert!(not_before.is_none(), "a deadline wake waits for nothing");
    assert!(
        extension > chrono::Duration::zero(),
        "an extension lies ahead"
    );
    spawn.request.deadline = Some(deadline::bounded(now + extension, spawn.item_deadline));
}

fn record_reserved_stage(
    store: &mut Store,
    target: &Target<'_>,
    plan: &SpawnPlan,
    id: &StageRunId,
    now: Timestamp,
    note: Option<&str>,
    spawn: &mut StoredSpawn,
) -> Result<(), ArchonError> {
    let not_before = spawn.not_before;
    assert!(plan.fan_index < plan.fan_count);
    assert!(plan.attempt > 0, "attempts are counted from one");
    assert!(
        not_before.is_none_or(|until| until > now),
        "a deferred stage starts later"
    );
    let sizing = crate::sizing::attempt(target.item, plan);
    let stage = StageRun {
        id: id.clone(),
        run: target.run.id.clone(),
        stage_id: plan.stage_id.clone(),
        kind: Some(plan.kind),
        only_reviews: Some(plan.only_reviews),
        attempt: plan.attempt,
        fan_index: plan.fan_index,
        model_segments: Vec::new(),
        infrastructure_failure: false,
        host_context: Default::default(),
        record_repair: Some(plan.record_repair),
        choice: plan.choice.clone(),
        aether_agent: None,
        aether_task: None,
        state: StageState::Spawning,
        verdict: None,
        verdict_note: None,
        sizing,
        restatement: None,
        summary: None,
        structured: None,
        cost_usd: 0.0,
        started_at: now,
        finished_at: None,
    };
    save_review_spawn(
        store,
        &stage,
        spawn,
        plan.reviewers.is_some(),
        target.replacing,
    )?;
    let note_key = note.map(|_| super::stage_note::key(id));
    let deferred = not_before.map(|until| {
        (
            format!("{STAGE_DEFERRED_UNTIL_PREFIX}{id}"),
            until.to_rfc3339(),
        )
    });
    let updates: Vec<_> = [
        note_key.as_deref().zip(note),
        deferred
            .as_ref()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    ]
    .into_iter()
    .flatten()
    .collect();
    store.upsert_stage_run_with_kv(&stage, &updates)
}

fn save_review_spawn(
    store: &mut Store,
    stage: &StageRun,
    spawn: &mut StoredSpawn,
    reviews: bool,
    replacing: Option<&StageRun>,
) -> Result<(), ArchonError> {
    // A resumed agent keeps the contract first issued to it, not the one rendered now.
    let held = match spawn.resume {
        None => Some(spawn.request.instructions.clone()),
        Some(_) => first_issuing(store, stage.clone(), spawn.clone())?
            .map(|issuing| issuing.request.instructions),
    };
    let handed = (reviews, held.as_deref());
    if let Some(handoff) = super::review::prior_handoff(store, stage, handed, replacing)? {
        assert!(!spawn.request.objective.is_empty());
        spawn.request.objective.push_str(&handoff.text);
        if let Some(resume) = &mut spawn.resume {
            resume.message.push_str(&handoff.text);
        }
        spawn.review_findings = handoff.file;
    }
    save_spawn(store, &stage.id, spawn)
}

/// A team slot's share of what is left: the remainder split evenly across
/// the slots this attempt runs, so the roles together cannot overspend it.
fn slot_budget(budget: Option<f64>, plan: &SpawnPlan) -> Option<f64> {
    assert!(plan.fan_count >= 1, "a stage has at least one slot");
    assert!(
        budget.is_none_or(f64::is_finite),
        "budgets are finite amounts"
    );
    match plan.team {
        Some(_) => {
            let carried = u32::try_from(plan.carried_slots.len()).expect("few slots per team");
            assert!(
                carried < plan.fan_count,
                "the team attempts at least one slot"
            );
            budget.map(|left| left / f64::from(plan.fan_count - carried))
        }
        None => budget,
    }
}

/// Headless stage agents use ungated approvals; delegation follows the stage
/// flag or yolo tools. Labels carry identity independently of the display name.
fn build_request(
    target: &Target<'_>,
    plan: &SpawnPlan,
    (id, workers, effort): (&StageRunId, Option<&Narrowed>, EffortContract),
    budget: Option<f64>,
    window: Option<deadline::Effective>,
    retry: Option<usize>,
) -> SpawnRequest {
    let (run, item) = (target.run, target.item);
    assert!(run.workspace.is_absolute(), "run workspaces are absolute");
    let workspace = match &plan.team {
        Some(slot) => slot.workspace.clone(),
        None => run.workspace.clone(),
    };
    assert!(
        run.team_root
            .as_ref()
            .is_none_or(|root| workspace.starts_with(root)),
        "a team run's agents work under its team directory"
    );
    let until = window.map(|window| window.at);
    assert!(
        until == item.deadline || until.is_none(),
        "only an item deadline binds"
    );
    SpawnRequest {
        references: Vec::new(),
        host_context: Default::default(),
        idempotency_key: id.as_str().to_owned(),
        role: format!("archon-stage:{}/{}", run.pipeline, plan.stage_id),
        // Every reserved spawn is bound to the run's node before it is sent.
        name: naming::stage_agent_name(naming::Placement::UnderRunNode, plan, retry),
        objective: objective(target, plan),
        instructions: target.instructions(plan, window, (workers, effort)),
        choice: plan.choice.clone(),
        workspace,
        repository: target.repo.map(|repo| repo.name.clone()),
        repository_root: None,
        labels: labels(target, plan, id),
        hidden_tools: hidden_tools(item.autonomy.tools, plan.workspace, plan.kind),
        leaf: !target.delegates(plan),
        cost_budget_usd: budget,
        aether_cost_budget: None,
        cost_billing: None,
        deadline: until,
        attach_run: run.aether_run.clone(),
        parent: None,
        network: None,
        keep: plan.keep || plan.outlives_task,
        delegation_policy: workers.map(|narrowed| narrowed.policy.clone()),
        child_preamble: None,
    }
}

/// What the agent of `plan` is asked: its stage's prompt, or, for a lead that
/// only delivers a kept review, that delivery and no review.
fn objective(target: &Target<'_>, plan: &SpawnPlan) -> String {
    let Some(delivery) = &target.told.delivery else {
        return plan.prompt.clone();
    };
    assert!(plan.only_reviews, "only a review item's lead delivers");
    assert!(
        !delivery.objective.is_empty(),
        "a delivery says what to post"
    );
    delivery.objective.clone()
}

/// The worker policy `plan`'s lead is sent: its workers within the model
/// policy as it stands now, failing closed to the narrowest one when none is
/// permitted, and the reviewers it owes bounded to the models its contract
/// names. `None` for a leaf or a stage with no worker policy.
fn delegation_policy(target: &Target<'_>, plan: &SpawnPlan) -> Option<Narrowed> {
    if !target.delegates(plan) {
        return None;
    }
    let planned = plan.workers.as_ref()?;
    // An unreadable policy refuses this spawn when it is issued (`claim`);
    // until then nothing is permitted, as the reviewer rule says too.
    let policy = match RepoEnv::new(target.repo.cloned())
        .map(|env| env.policy_in(target.config, &target.catalog.aliases()))
    {
        Ok(policy) => policy,
        Err(error) => {
            let none = ModelPolicy {
                allow: Some(Default::default()),
                deny: Default::default(),
                max_effort: Some(archon_core::model::Effort::Low),
            };
            let cause = format!("the repository's model policy cannot be read: {error}");
            let lead = Some(&plan.choice.model);
            return Some(planned.fallback(&none, (target.catalog, lead), &cause));
        }
    };
    let mut narrowed = planned.within(&policy, target.catalog, Some(&plan.choice.model));
    let Some(named) = plan.reviewers.as_deref() else {
        return Some(narrowed);
    };
    let mut models = contract::reviewer_models(
        Some(named),
        &plan.choice.model,
        &policy,
        (&target.config.review, target.catalog),
        target.governed,
    );
    // A planned reviewer the policy has since denied is exempt from nothing;
    // the watchdog cancels a reviewer on it, as for any denied model.
    models.retain(|model| policy.permits_model(model));
    narrowed.policy = narrowed.policy.with_reviewers(models);
    assert!(
        narrowed
            .policy
            .workers
            .iter()
            .all(|w| w.model.as_ref().is_none_or(|m| policy.permits_model(m))),
        "a lead is never sent a worker the policy denies"
    );
    Some(narrowed)
}

/// What ties the agent, and through Aether its children, to this stage run.
fn labels(target: &Target<'_>, plan: &SpawnPlan, id: &StageRunId) -> BTreeMap<String, String> {
    [
        ("archon.item", target.item.id.to_string()),
        ("archon.run", target.run.id.to_string()),
        ("archon.stage", plan.stage_id.clone()),
        ("archon.stage_run", id.to_string()),
        ("archon.attempt", plan.attempt.to_string()),
        ("archon.fan", plan.fan_index.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect()
}

/// Aether tools no stage agent gets: a stage is bounded work, and a
/// schedule would outlive it (ARCHITECTURE §18.4). It reports through Archon,
/// never Aether's `notify`, and leaves quota probes to the orchestrator.
const HIDDEN_NATIVE_TOOLS: [&str; 5] = [
    "create_schedule",
    "update_schedule",
    "list_schedules",
    "notify",
    "refresh_provider_usage",
];
/// Hidden too where the workspace is read-only: nothing is integrated into it.
const INTEGRATE_TOOL: &str = "integrate_workspace";

/// What a stage agent does not see: Archon's tools that act for the
/// orchestrator (but for [`STAGE_TOOLS`](archon_core::mcp_tools::STAGE_TOOLS),
/// and on a design stage [`DESIGN_STAGE_TOOLS`](archon_core::mcp_tools::DESIGN_STAGE_TOOLS)),
/// and the Aether tools above. A child inherits the list.
fn hidden_tools(
    tools: ToolsMode,
    workspace: WorkspaceMode,
    kind: archon_core::catalog::StageKind,
) -> Vec<String> {
    let hidden = match tools {
        ToolsMode::Guarded => archon_core::mcp_tools::qualified_names(),
        ToolsMode::Yolo => archon_core::mcp_tools::mutating_names(),
    };
    assert!(
        !hidden.is_empty(),
        "stage agents never act for the orchestrator"
    );
    let read_only = workspace == WorkspaceMode::RepoReadonly;
    let native = HIDDEN_NATIVE_TOOLS
        .into_iter()
        .chain(read_only.then_some(INTEGRATE_TOOL));
    let design = match kind {
        archon_core::catalog::StageKind::Design => {
            archon_core::mcp_tools::DESIGN_STAGE_TOOLS.as_slice()
        }
        _ => &[],
    };
    hidden
        .into_iter()
        .filter(|name| {
            !archon_core::mcp_tools::STAGE_TOOLS
                .iter()
                .chain(design)
                .any(|tool| name == &archon_core::mcp_tools::qualified(tool))
        })
        .chain(native.map(str::to_owned))
        .collect()
}

pub(super) fn reserve_replacement(
    ctx: &DaemonContext,
    store: &mut Store,
    failed: &StageRun,
    plan: &SpawnPlan,
    retry: Retry,
) -> Result<Option<StageRunId>, ArchonError> {
    assert!(
        same_slot(failed, plan),
        "a replacement fills the failed slot"
    );
    assert!(retry.nth >= 1, "retries are counted from one");
    let run = store.run(&failed.run)?;
    assert!(!run.state.is_terminal(), "replacements join live runs only");
    let item = store.item(&run.item)?;
    let estimates = ctx.config.limits.count_estimated_cost;
    let budget = item_budget(ctx, store, &item, estimates)?.map(ItemBudget::left);
    if budget.is_some_and(|left| left <= 0.0) {
        return Ok(None);
    }
    let repo = item
        .repo
        .as_ref()
        .map(|id| store.repo(&resolve::repo_ref(id)))
        .transpose()?;
    let onto = onto_section(store, &item, &run, plan.workspace)?;
    let sections = run_sections(ctx, store, &run, &item, repo.as_ref(), plan.workspace)?;
    let told = lead_told(store, &run, plan)?;
    let experiments = experiments::item_dir(&ctx.paths, &item.id);
    let target = Target {
        run: &run,
        item: &item,
        repo: repo.as_ref(),
        config: &ctx.config,
        references: sends_references(ctx, &item)?,
        catalog: &store.model_catalog(),
        governed: false,
        onto: &onto,
        sections: &sections,
        told: &told,
        experiments: &experiments,
        replacing: Some(failed),
    };
    // An earlier grant is not enforced once budgets are off.
    let budget = match resolve::item_caps(ctx, item.repo.as_ref()).budgets_enabled {
        true => replacement_budget(store, failed, plan, budget, estimates)?,
        false => Some(None),
    };
    let Some(budget) = budget else {
        return Ok(None);
    };
    let target = Target {
        governed: budget.is_some(),
        ..target
    };
    let started = archon_core::now().max(failed.started_at + chrono::Duration::microseconds(1));
    let id = reserve_one(store, &target, plan, budget, started, Some(retry))?;
    Ok(Some(id))
}

/// A replacement's budget, from what is `left` of the item's: a team slot
/// keeps what its failed agent left of its share, since its siblings hold
/// theirs. `None` when that share is used up.
fn replacement_budget(
    store: &Store,
    failed: &StageRun,
    plan: &SpawnPlan,
    left: Option<f64>,
    estimates: bool,
) -> Result<Option<Option<f64>>, ArchonError> {
    assert!(
        left.is_none_or(|left| left > 0.0),
        "only a live budget is split"
    );
    if plan.team.is_none() {
        return Ok(Some(left));
    }
    let Some(granted) = load_spawn(store, &failed.id)?.request.cost_budget_usd else {
        return Ok(Some(slot_budget(left, plan)));
    };
    assert!(granted.is_finite(), "budgets are finite amounts");
    let spent = match &failed.aether_agent {
        Some(agent) => spent_on_run(store, failed, agent, estimates)?,
        None => 0.0,
    };
    let unspent = granted - spent.max(failed.cost_usd);
    if unspent <= 0.0 {
        return Ok(None);
    }
    let share = left.map_or(unspent, |left| left.min(unspent));
    debug_assert!(share > 0.0 && share <= granted);
    Ok(Some(Some(share)))
}

/// What `agent` spent on stage run `run` itself: since it was handed `run`,
/// resumed or woken for it, as its grant counts only from there.
fn spent_on_run(
    store: &Store,
    run: &StageRun,
    agent: &AetherAgentId,
    estimates: bool,
) -> Result<f64, ArchonError> {
    assert_eq!(
        run.aether_agent.as_ref(),
        Some(agent),
        "the run's own agent"
    );
    let at = (run.attempt, store.wakes_before(run)?);
    let handoffs = store.agent_handoffs(agent, estimates)?;
    let before = handoffs
        .iter()
        .find(|h| h.at() == at)
        .map_or(0.0, |h| h.spent_by(agent));
    let spent = store.spend_for_agent(agent, estimates)? - before;
    // A provider's settled total may land below an interim charge.
    Ok(spent.max(0.0))
}

/// A stage run claimed for one `create_agent`.
struct Claim {
    stage: StageRun,
    spawn: StoredSpawn,
    /// The effective model policy's verdict on the request, taken now.
    allowed: Result<(), ArchonError>,
    run_finished: bool,
    /// A team slot's worktree, made ready before its agent is created.
    worker: Option<team::Worker>,
    /// The run's item, whose experiments directory a reviewing agent uses.
    item: QueueItemId,
}

impl Claim {
    /// Nothing was ever sent for it and its run is over: settle it without
    /// Aether instead of creating an agent only to cancel it.
    fn unsent_for_finished_run(&self) -> bool {
        self.run_finished && self.spawn.parent == ParentBinding::Pending
    }
}

/// How a claim attempt ended.
enum Claimed {
    /// Another task is issuing it, or it is no longer `spawning`.
    Skip,
    Issue(Box<Claim>),
    /// It could not be issued and was settled as failed instead.
    Settled(Box<FollowUp>),
}

/// Issue `create_agent` for one `spawning` stage run unless another task
/// already is. Safe to repeat: the stage run id is the idempotency key.
pub(super) async fn issue(ctx: &DaemonContext, id: &StageRunId) -> Result<FollowUp, ArchonError> {
    let issued = issue_claimed(ctx, id).await;
    // The new agent's first events can arrive before its record does.
    ctx.spawn_recorded.notify_waiters();
    issued
}

async fn issue_claimed(ctx: &DaemonContext, id: &StageRunId) -> Result<FollowUp, ArchonError> {
    let claim = match claim(ctx, id).await? {
        Claimed::Skip => return Ok(FollowUp::default()),
        Claimed::Settled(follow) => return Ok(*follow),
        Claimed::Issue(claim) => claim,
    };
    let unsent = claim.unsent_for_finished_run();
    let Claim {
        stage,
        spawn,
        allowed,
        worker,
        item,
        ..
    } = *claim;
    // Only a spawn never sent prepares its worktree: once its request may
    // have reached Aether, a live agent may be working in it.
    let prepare = allowed.is_ok() && !unsent && spawn.parent == ParentBinding::Pending;
    let reviews = allowed.is_ok() && !unsent && can_review(&stage, &spawn);
    let workspace = prepare.then_some(spawn.request.workspace.as_path());
    let worker = worker.filter(|_| prepare);
    let ready = ready_to_spawn(ctx, id, (worker, workspace), reviews, &item)
        .await
        .and_then(|()| {
            if let (Some(file), Some(workspace)) = (&spawn.review_findings, workspace) {
                file.install(workspace).map_err(|e| e.to_string())?;
            }
            Ok(())
        });
    if let Err(error) = ready {
        let mut table = ctx.runs.lock().await;
        let was_claimed = table.in_flight.remove(id);
        assert!(was_claimed, "stage run {id} was prepared without a claim");
        return refuse(ctx, &mut table, &stage, error).await;
    }
    let result = match allowed {
        Ok(()) if unsent => None,
        Ok(()) => Some(resume_or_spawn(ctx, &stage, spawn).await),
        Err(refusal) => Some(Err(refusal)),
    };
    let started = matches!(result, Some(Ok(Issued::Spawned(_) | Issued::Resumed(_))));
    let follow = {
        let mut table = ctx.runs.lock().await;
        let was_claimed = table.in_flight.remove(id);
        assert!(was_claimed, "stage run {id} was issued without a claim");
        match result {
            Some(result) => record(ctx, &mut table, &stage, result).await,
            None => cancel_unsent(ctx, &mut table, &stage).await,
        }
    };
    // Outside the run table: each child's brief may wait on Aether.
    if started && follow.is_ok() {
        super::child_brief::brief_early_children(ctx, &stage.id).await;
    }
    follow
}

/// Whether the agent reviews, or is told how its reviewers work: a review
/// stage's, or one that can delegate.
fn can_review(stage: &StageRun, spawn: &StoredSpawn) -> bool {
    stage.kind == Some(StageKind::Review) || !spawn.request.leaf
}

/// What must be on disk before claimed stage run `id`'s agent is created: a team
/// slot's worktree, the `workspace` the agent works in, and the item's
/// experiments directory when the agent `reviews`.
async fn ready_to_spawn(
    ctx: &DaemonContext,
    id: &StageRunId,
    (worker, workspace): (Option<team::Worker>, Option<&Path>),
    reviews: bool,
    item: &QueueItemId,
) -> Result<(), String> {
    if let Some(worker) = worker {
        assert_eq!(&worker.item, item, "a team slot works for its run's item");
        team::ready_worker(ctx, worker)
            .await
            .map_err(|e| format!("{} {e}", archon_core::run::ROLE_WORKTREE_FAILED))?;
    }
    // An engine started in a directory that is gone says something else.
    if let Some(workspace) = workspace.filter(|path| !path.is_dir()) {
        assert!(workspace.is_absolute(), "run workspaces are absolute");
        return Err(format!("{WORKSPACE_MISSING} {}", workspace.display()));
    }
    if !reviews {
        return Ok(());
    }
    // Made under the table while the claim keeps the item from being
    // discarded, so a discard never comes between the check and the create.
    let table = ctx.runs.lock().await;
    assert!(table.in_flight.contains(id), "prepared under its claim");
    experiments::prepare(&ctx.paths, item)
        .map_err(|e| format!("preparing the experiments directory failed: {e}"))
}

/// What issuing a stage run gave it: a new agent with its task, or the
/// agent kept from the slot's previous attempt, which has no new task.
pub(super) enum Issued {
    Spawned(SpawnedAgent),
    Resumed(AetherAgentId),
    /// The agent stopped at its stage deadline could not be woken.
    NotWoken,
    CatalogRefused(settle::ModelRefusal),
    /// The kept agent cannot go on, and a fresh one runs another model: a
    /// replacement attempt is reserved for it instead.
    Rerouted,
    /// The lead that ended early cannot be told to go on: its early end
    /// settles as sent, so the record repair follows with a fresh agent.
    NotResumed,
}

/// Resume the slot's kept agent when there is one and it takes the message;
/// otherwise the stored request creates a fresh agent, and stays that way.
async fn resume_or_spawn(
    ctx: &DaemonContext,
    stage: &StageRun,
    mut spawn: StoredSpawn,
) -> Result<Issued, ArchonError> {
    // A resume sends no delegation policy: only its agent's own model is checked.
    let named = if spawn.resume.is_some() {
        1
    } else {
        usize::MAX
    };
    let timeout_wake = spawn.deadline_wake || spawn.timeout_wake;
    let checked = match check_frozen_request(ctx, &spawn.request, stage, named).await {
        Ok(catalog) => catalog,
        // A wake goes on in its own agent or not at all: no other model takes it.
        Err(ArchonError::Invalid(_)) if timeout_wake => return Ok(Issued::NotWoken),
        // So does a lead that ended early: its end settles, and the record repair follows.
        Err(ArchonError::Invalid(why) | ArchonError::Policy(why)) if spawn.premature_resume => {
            return Ok(unresumed_by_catalog(stage, &spawn, &why));
        }
        Err(ArchonError::Invalid(reason)) => return landed_or_refused(ctx, &spawn, reason).await,
        Err(error) => return Err(error),
    };
    if spawn.deadline_wake && !spawn.wake_asked {
        restart_wake_clock(ctx, stage, &mut spawn).await?;
    }
    // A grant reserved while budgets were on is dropped once they are off.
    let granted = spawn.request.cost_budget_usd.is_some();
    let repo = {
        let store = ctx.store.lock().await;
        let run = store.run(&stage.run)?;
        store.item(&run.item)?.repo
    };
    if granted
        && spawn.parent == ParentBinding::Pending
        && !resolve::item_caps(ctx, repo.as_ref()).budgets_enabled
    {
        spawn.request.cost_budget_usd = None;
        spawn.request.aether_cost_budget = None;
        save_spawn(&mut *ctx.store.lock().await, &stage.id, &spawn)?;
    }
    if let Some(kept) = spawn.resume.take()
        && let Some(issued) = try_handover(ctx, stage, &spawn, kept).await?
    {
        return Ok(issued);
    }
    if let Some(agent) = spawn.replaces.take() {
        // Takeover found the kept agent unfit to resume (an effort steer or cap):
        // its replacement is a fresh attempt, routed as one (I2).
        let rerouted = resume::moves_unkept(ctx, stage, &spawn.request).await?;
        resume::replace(ctx, &agent).await?;
        save_spawn(&mut *ctx.store.lock().await, &stage.id, &spawn)?;
        if rerouted {
            return Ok(Issued::Rerouted);
        }
    }
    spawn_bound(ctx, stage, spawn, &checked).await
}

/// Try the reserved lead. `None` leaves a fresh request ready to send.
async fn try_handover(
    ctx: &DaemonContext,
    stage: &StageRun,
    spawn: &StoredSpawn,
    kept: KeptAgent,
) -> Result<Option<Issued>, ArchonError> {
    assert_eq!(
        spawn.parent,
        ParentBinding::Pending,
        "a resume sends no create"
    );
    assert!(
        spawn.resume.is_none(),
        "a fallback must persist the cleared resume"
    );
    let retune = spawn.wake_retune.clone().filter(|_| spawn.woken);
    if resume::hand_over(ctx, stage, &kept, (spawn, retune)).await? {
        return Ok(Some(Issued::Resumed(kept.agent)));
    }
    if spawn.premature_resume {
        return Ok(Some(Issued::NotResumed));
    }
    if spawn.deadline_wake || spawn.timeout_wake {
        return Ok(Some(Issued::NotWoken));
    }
    // A fresh agent on another model is a fresh attempt, routed as one (I2).
    if resume::moves_unkept(ctx, stage, &spawn.request).await? {
        return Ok(Some(Issued::Rerouted));
    }
    save_spawn(&mut *ctx.store.lock().await, &stage.id, spawn)?;
    match check_frozen_request(ctx, &spawn.request, stage, usize::MAX).await {
        Ok(_) => Ok(None),
        Err(ArchonError::Invalid(reason)) => landed_or_refused(ctx, spawn, reason).await.map(Some),
        Err(error) => Err(error),
    }
}

/// A warm resume whose lead's model the catalog or policy now refuses for
/// `why`: no other model may take over its context, so it is not resumed.
fn unresumed_by_catalog(stage: &StageRun, spawn: &StoredSpawn, why: &str) -> Issued {
    assert!(spawn.premature_resume, "only a warm resume is unresumed");
    assert!(
        spawn.resume.is_some() && stage.aether_agent.is_none(),
        "a warm resume holds its lead, not yet bound to the stage"
    );
    tracing::info!(stage = %stage.id, %why,
        "the lead that ended early runs a model now refused; its end settles as sent");
    Issued::NotResumed
}

/// What becomes of a frozen create the catalog refuses for `reason`: the agent
/// it left if it was sent and landed, else the refusal its replacement follows.
async fn landed_or_refused(
    ctx: &DaemonContext,
    spawn: &StoredSpawn,
    reason: String,
) -> Result<Issued, ArchonError> {
    assert!(!reason.trim().is_empty(), "a refusal names its reason");
    assert!(!spawn.deadline_wake, "a wake sends no create");
    if spawn.parent == ParentBinding::Bound
        && let Some(agent) = ctx.backend.find_spawn(&spawn.request).await?
    {
        return Ok(Issued::Spawned(agent));
    }
    Ok(Issued::CatalogRefused(settle::ModelRefusal::Frozen(reason)))
}

/// Count a deadline wake's minutes from now when it waited to be asked, as for
/// a catalog that lists its model: its agent is told the deadline it gets.
async fn restart_wake_clock(
    ctx: &DaemonContext,
    stage: &StageRun,
    spawn: &mut StoredSpawn,
) -> Result<(), ArchonError> {
    assert!(
        spawn.deadline_wake && !spawn.wake_asked,
        "a wake not yet asked"
    );
    let wake = archon_core::now() + chrono::Duration::minutes(settle::DEADLINE_WAKE_MINUTES);
    let fresh = deadline::bounded(wake, spawn.item_deadline);
    // The told deadline is exact to the minute: a shorter wait moves nothing.
    let waited = |told: &Timestamp| fresh - *told >= chrono::Duration::minutes(1);
    let Some(told) = spawn.request.deadline.filter(waited) else {
        return Ok(());
    };
    assert!(fresh > told, "a waiting wake's deadline only moves later");
    spawn.request.deadline = Some(fresh);
    spawn.resume = spawn
        .resume
        .take()
        .map(|kept| resume::with_moved_deadline(kept, fresh));
    save_spawn(&mut *ctx.store.lock().await, &stage.id, spawn)
}

async fn check_frozen_request(
    ctx: &DaemonContext,
    request: &SpawnRequest,
    stage: &StageRun,
    named: usize,
) -> Result<archon_core::model_tier::ModelCatalog, ArchonError> {
    assert!(named >= 1, "the request's own model is always checked");
    let catalog = learned::catalog(ctx).await?;
    let repo = {
        let store = ctx.store.lock().await;
        let run = store.run(&stage.run)?;
        store.item(&run.item)?.repo
    };
    let env = RepoEnv::load(ctx, repo.as_ref()).await?;
    // Both sides of the policy read one catalog: the model's id and the lists'.
    let policy = env.policy_in(&ctx.config, &catalog.aliases());
    for model in frozen_models(request).take(named) {
        let canonical = catalog.check(model)?;
        if !policy.permits_model(&canonical) {
            return Err(ArchonError::Policy(format!(
                "frozen stage model {canonical} is outside the current policy"
            )));
        }
    }
    Ok(catalog)
}

/// Every model a frozen request names: its own, its workers' and the
/// reviewers its worker allowlist exempts.
fn frozen_models(request: &SpawnRequest) -> impl Iterator<Item = &archon_core::model::ModelRef> {
    std::iter::once(&request.choice.model).chain(request.delegation_policy.iter().flat_map(
        |bounds| {
            bounds
                .workers
                .iter()
                .filter_map(|w| w.model.as_ref())
                .chain(&bounds.exempt_models)
        },
    ))
}

/// Every model the frozen request of reserved stage run `id` names.
pub(crate) fn reserved_models(
    store: &Store,
    id: &StageRunId,
) -> Result<Vec<archon_core::model::ModelRef>, ArchonError> {
    let spawn = load_spawn(store, id)?;
    Ok(frozen_models(&spawn.request).cloned().collect())
}

/// The network a request frozen before networks were states: Aether's default
/// of the moment, read before the check on the connection it returns, so only
/// the create awaits after it. A stated network is returned with no connection.
async fn legacy_network_default(
    ctx: &DaemonContext,
    request: &SpawnRequest,
) -> Result<(archon_core::ports::NetworkPolicy, Option<u64>), ArchonError> {
    if let Some(stated) = request.network {
        return Ok((stated, None));
    }
    let (default, read_on) = network_default_on(ctx).await?;
    Ok((default, Some(read_on)))
}

/// Aether's network default with the connection it was read on. A reconnect
/// during the read is refused: the default would be nobody's.
async fn network_default_on(
    ctx: &DaemonContext,
) -> Result<(archon_core::ports::NetworkPolicy, u64), ArchonError> {
    let before = ctx.aether.generation()?;
    let default = ctx.backend.network_default().await?;
    if ctx.aether.generation()? != before {
        return Err(ArchonError::Unavailable(
            "aether reconnected while the stage's network default was read; it is read again"
                .into(),
        ));
    }
    Ok((default, before))
}

/// The connection the create may go out on: the one whose cached catalog is
/// still `checked`. A reconnect or catalog change waits for the next issue.
fn still_checked(
    ctx: &DaemonContext,
    store: &archon_queue::Store,
    checked: &archon_core::model_tier::ModelCatalog,
) -> Result<u64, ArchonError> {
    assert!(
        checked.not_ready_reason().is_none(),
        "only a ready catalog checks a create"
    );
    match learned::cached_catalog(ctx, store)? {
        Some(current) if current == *checked => {
            let connection = store.catalog_generation();
            Ok(connection.expect("a cached catalog names its connection"))
        }
        _ => Err(ArchonError::Unavailable(
            "the model catalog changed before the stage's create was sent; it is checked again"
                .into(),
        )),
    }
}

/// Bind a new stage to its run node and freeze its parent, network and context.
/// Replays preserve these inputs except for a fallback from unsupported lean.
async fn spawn_bound(
    ctx: &DaemonContext,
    stage: &StageRun,
    mut spawn: StoredSpawn,
    checked: &archon_core::model_tier::ModelCatalog,
) -> Result<Issued, ArchonError> {
    if spawn.request.cost_budget_usd.is_some() {
        let unresolved = spawn.request.aether_cost_budget.is_none();
        ctx.backend
            .prepare_spawn(&mut spawn.request, ctx.config.limits.count_estimated_cost)
            .await?;
        if unresolved {
            save_spawn(&mut *ctx.store.lock().await, &stage.id, &spawn)?;
        }
    }
    if spawn.parent == ParentBinding::Pending
        && let Some(refused) = bind_pending(ctx, stage, &mut spawn, checked).await?
    {
        return Ok(refused);
    }
    let (network_default, default_on) = legacy_network_default(ctx, &spawn.request).await?;
    let (effective, connection) = host_context_on(ctx, &spawn, checked).await?;
    if default_on.is_some_and(|read_on| read_on != connection) {
        return Err(ArchonError::Unavailable(
            "aether reconnected after the stage's network default was read; it is read again"
                .into(),
        ));
    }
    // Held or recovered against the create as frozen: a fallback saved first
    // would record the wrong context, or resend it changed under its key.
    if let Some(landed) =
        super::child_brief::settle_frozen(ctx, stage, &mut spawn, (connection, effective)).await?
    {
        let created_with = spawn.request.host_context;
        record_host_context(&mut *ctx.store.lock().await, &stage.id, created_with)?;
        return Ok(Issued::Spawned(landed));
    }
    settle_host_context(ctx, stage, &mut spawn, effective).await?;
    let checked = CheckedOn {
        connection,
        network_default,
        aliases: checked.aliases(),
    };
    match ctx.backend.spawn_on(spawn.request, checked).await {
        Ok(agent) => Ok(Issued::Spawned(agent)),
        Err(error) if create_refused_model(&error, &stage.choice.model) => {
            refresh_create_refusal(ctx, error).await
        }
        Err(error) => Err(error),
    }
}

async fn refresh_create_refusal(
    ctx: &DaemonContext,
    error: ArchonError,
) -> Result<Issued, ArchonError> {
    let reason = error.to_string();
    ctx.store
        .lock()
        .await
        .invalidate_model_catalog(reason.clone());
    let catalog = learned::catalog(ctx).await?;
    let refresh_error = catalog.not_ready_reason().map(str::to_owned);
    Ok(Issued::CatalogRefused(settle::ModelRefusal::Create {
        reason,
        refresh_error,
    }))
}

pub(super) fn create_refused_model(error: &ArchonError, model: &ModelRef) -> bool {
    let message = match error {
        ArchonError::Aether(message) => message.strip_prefix("unavailable: "),
        ArchonError::Invalid(message) => message.strip_prefix("aether: "),
        _ => None,
    };
    message.is_some_and(|message| {
        message == "unknown model"
            || message.starts_with("unknown model ")
            || message
                .strip_prefix(&model.to_string())
                .is_some_and(|tail| tail.starts_with(" was retired; use "))
    })
}

/// Bind a new stage to its run node and freeze its parent, network and
/// context, only while `checked` is still the catalog of the connection the
/// network default was read on: a reconnect or catalog change freezes nothing.
async fn bind_pending(
    ctx: &DaemonContext,
    stage: &StageRun,
    spawn: &mut StoredSpawn,
    checked: &archon_core::model_tier::ModelCatalog,
) -> Result<Option<Issued>, ArchonError> {
    assert_eq!(spawn.parent, ParentBinding::Pending, "bound only once");
    assert!(
        spawn.request.parent.is_none() && spawn.request.network.is_none(),
        "a pending binding names no parent and no network"
    );
    let (default, read_on) = network_default_on(ctx).await?;
    let model = &spawn.request.choice.model;
    let node = match run_node::ensure(ctx, &stage.run, model, default).await {
        Ok(node) => node,
        Err(error) if create_refused_model(&error, model) => {
            let stored = run_node::load_node(&*ctx.store.lock().await, &stage.run)?;
            // The node may be retrying a frozen create on an earlier slot's model.
            if stored.agent.is_none()
                && stored
                    .request
                    .is_some_and(|request| request.model == *model)
            {
                return refresh_create_refusal(ctx, error).await.map(Some);
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    let host_context = ctx
        .backend
        .host_context(ctx.config.aether.host_context.for_model(model))
        .await?;
    let preamble =
        match !spawn.request.leaf && ctx.aether.client()?.welcome().supports_child_preamble() {
            true => super::child_brief::preamble_for(ctx, stage).await?,
            false => None,
        };
    let mut store = ctx.store.lock().await;
    if still_checked(ctx, &store, checked)? != read_on || ctx.aether.generation()? != read_on {
        return Err(ArchonError::Unavailable(
            "aether reconnected while the stage was bound to its run; it is bound again".into(),
        ));
    }
    spawn.request.host_context = host_context;
    if let Some((_, brief)) = &preamble {
        super::child_brief::freeze_preamble(&mut store, stage, brief)?;
    }
    spawn.request.child_preamble = preamble.map(|(text, _)| text);
    (spawn.request.repository, spawn.request.repository_root) = node.repository.parts();
    spawn.request.parent = Some(node.agent);
    spawn.request.network = Some(node.network.narrower(default));
    spawn.parent = ParentBinding::Bound;
    save_spawn(&mut store, &stage.id, spawn)?;
    Ok(None)
}

/// The host context Aether gives the create, nothing saved yet, and the
/// connection it may go out on: the one whose catalog `checked` still is.
async fn host_context_on(
    ctx: &DaemonContext,
    spawn: &StoredSpawn,
    checked: &archon_core::model_tier::ModelCatalog,
) -> Result<(archon_core::config::HostContext, u64), ArchonError> {
    assert_eq!(
        spawn.parent,
        ParentBinding::Bound,
        "bound before its context"
    );
    let requested = spawn.request.host_context;
    let model = &spawn.request.choice.model;
    let effective = ctx.backend.host_context(requested.for_model(model)).await?;
    let connection = still_checked(ctx, &*ctx.store.lock().await, checked)?;
    Ok((effective, connection))
}

/// Record `effective`, the host context the create goes out with, on `stage`,
/// saving its frozen request's fallback from an unsupported lean.
async fn settle_host_context(
    ctx: &DaemonContext,
    stage: &StageRun,
    spawn: &mut StoredSpawn,
    effective: archon_core::config::HostContext,
) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    record_host_context(&mut store, &stage.id, effective)?;
    if effective != spawn.request.host_context {
        spawn.request.host_context = effective;
        save_spawn(&mut store, &stage.id, spawn)?;
        tracing::warn!(stage = %stage.id, "lean host context unavailable for this engine or Aether; frozen stage request falls back to full");
    }
    assert_eq!(spawn.request.host_context, effective, "sent as recorded");
    Ok(())
}

/// A `spawning` stage of a finished run with no agent: its create was
/// never sent, or Aether refused it.
async fn cancel_unsent(
    ctx: &DaemonContext,
    table: &mut RunTable,
    stage: &StageRun,
) -> Result<FollowUp, ArchonError> {
    assert_eq!(
        stage.state,
        StageState::Spawning,
        "only a spawn is cancelled unsent"
    );
    tracing::info!(stage = %stage.id, "run finished before its stage agent was created; not creating it");
    let outcome = StageOutcome::Cancelled {
        reason: Some(format!("pipeline run {} finished", stage.run)),
    };
    let mut follow = settle::settle_locked(ctx, table, &stage.id, outcome).await?;
    // It may have been the run's last live stage: let `stop_run` retire the node.
    follow.stop.push(stage.run.clone());
    Ok(follow)
}

async fn claim(ctx: &DaemonContext, id: &StageRunId) -> Result<Claimed, ArchonError> {
    let mut table = ctx.runs.lock().await;
    if ctx.ops.draining() || table.in_flight.contains(id) {
        return Ok(Claimed::Skip);
    }
    let (stage, spawn, repo, run, ready) = {
        let store = ctx.store.lock().await;
        let stage = store.stage_run(id)?;
        if stage.state != StageState::Spawning {
            return Ok(Claimed::Skip);
        }
        let ready = learned::cached_catalog(ctx, &store)?;
        let run = store.run(&stage.run)?;
        // What an earlier stage agent of the run delegated is stopped first.
        if !run.state.is_terminal() && descendants::holds(&store, &run.id)? {
            return Ok(Claimed::Skip);
        }
        let repo = store.item(&run.item)?.repo;
        let repo = repo
            .map(|r| store.repo(&resolve::repo_ref(&r)))
            .transpose()?;
        (stage, load_spawn(&store, id), repo, run, ready)
    };
    let spawn = match spawn {
        Ok(spawn) => spawn,
        Err(ArchonError::NotFound(what)) => {
            let error = format!("cannot spawn: {what} is missing from the store");
            return refuse_claim(ctx, &mut table, id, error).await;
        }
        Err(e) => return Err(e),
    };
    if let Some(at) = passed_item_deadline(&spawn, &run, archon_core::now()) {
        let error = format!("{ITEM_DEADLINE_PASSED} at {at}; no stage starts after it");
        return refuse_claim(ctx, &mut table, id, error).await;
    }
    let worker = spawn.team.as_ref().map(|slot| team::Worker {
        item: run.item.clone(),
        run: run.id.clone(),
        repo_path: repo.as_ref().map(|r| r.path.clone()),
        run_tree: run.workspace.clone(),
        path: spawn.request.workspace.clone(),
        branch: slot.branch.clone(),
        start: run.branch.clone(),
    });
    let allowed = RepoEnv::new(repo)
        .map_err(|e| ArchonError::Policy(format!("repository model policy unreadable: {e}")))
        .and_then(|env| {
            claim_policy_check(&ctx.config, &env, ready.as_ref(), &spawn.request.choice)
        });
    assert_eq!(stage.run, run.id, "the claim uses its own run");
    assert!(table.in_flight.insert(id.clone()), "a spawn has one claim");
    Ok(Claimed::Issue(Box::new(Claim {
        stage,
        spawn,
        allowed,
        run_finished: run.state.is_terminal(),
        worker,
        item: run.item,
    })))
}

async fn refuse_claim(
    ctx: &DaemonContext,
    table: &mut RunTable,
    id: &StageRunId,
    error: String,
) -> Result<Claimed, ArchonError> {
    assert!(
        !table.in_flight.contains(id),
        "the refused spawn never issued"
    );
    assert!(!error.is_empty(), "a refused spawn says why");
    let refused = StageOutcome::Failed {
        error,
        infra: false,
    };
    let follow = settle::settle_locked(ctx, table, id, refused).await?;
    Ok(Claimed::Settled(Box::new(follow)))
}

/// The item deadline `spawn` would start at or after at `now`, while its
/// run goes on; a finished run's spawn is settled as such instead.
fn passed_item_deadline(
    spawn: &StoredSpawn,
    run: &PipelineRun,
    now: Timestamp,
) -> Option<Timestamp> {
    let at = spawn.item_deadline.filter(|at| *at <= now)?;
    assert!(
        spawn.request.deadline.is_none_or(|stage| stage <= at),
        "a stage deadline never lies past its item's"
    );
    (!run.state.is_terminal()).then_some(at)
}

/// The policy decision a claim can make: the effort always, the model only
/// when a `ready` catalog lists it, as canonical ids on both sides. Any other
/// model is `check_frozen_request`'s: it recovers, holds or replaces it.
fn claim_policy_check(
    config: &Config,
    env: &RepoEnv,
    ready: Option<&archon_core::model_tier::ModelCatalog>,
    choice: &archon_core::model::ModelChoice,
) -> Result<(), ArchonError> {
    let listed = ready.and_then(|catalog| Some((catalog, catalog.check(&choice.model).ok()?)));
    let Some((catalog, model)) = listed else {
        let unresolved = BTreeMap::new();
        return env
            .policy_in(config, &unresolved)
            .check_effort(choice.effort);
    };
    assert!(
        catalog.not_ready_reason().is_none(),
        "only a ready catalog decides a model's policy"
    );
    let canonical = archon_core::model::ModelChoice {
        model,
        ..choice.clone()
    };
    assert_eq!(
        canonical.effort, choice.effort,
        "only the model is canonicalized"
    );
    env.policy_in(config, &catalog.aliases()).check(&canonical)
}

async fn record(
    ctx: &DaemonContext,
    table: &mut RunTable,
    stage: &StageRun,
    result: Result<Issued, ArchonError>,
) -> Result<FollowUp, ArchonError> {
    let error = match result {
        Ok(Issued::Spawned(spawned)) => {
            table.spawn_errors.remove(&stage.id);
            ctx.disk.agent_created();
            let agent = spawned.agent.clone();
            let follow = spawned_ok(ctx, stage, spawned).await?;
            design_started(ctx, stage, &agent).await;
            return Ok(follow);
        }
        Ok(Issued::Resumed(agent)) => {
            table.spawn_errors.remove(&stage.id);
            let follow = resume::resumed_ok(ctx, stage, agent.clone()).await?;
            design_started(ctx, stage, &agent).await;
            return Ok(follow);
        }
        Ok(Issued::CatalogRefused(refusal)) => {
            return settle::replace_refused_model(ctx, table, stage, refusal).await;
        }
        Ok(Issued::Rerouted) => {
            table.spawn_errors.remove(&stage.id);
            let reason = "its kept agent cannot go on, and quota routes a fresh one elsewhere";
            return settle::replace_refused_model(
                ctx,
                table,
                stage,
                settle::ModelRefusal::Frozen(reason.to_owned()),
            )
            .await;
        }
        Ok(Issued::NotResumed) => {
            table.spawn_errors.remove(&stage.id);
            return settle::settle_unresumed(ctx, table, &stage.id).await;
        }
        Ok(Issued::NotWoken) => {
            table.spawn_errors.remove(&stage.id);
            tracing::info!(stage = %stage.id, "agent stopped at its deadline not woken; the stage timed out");
            return settle::settle_locked(ctx, table, &stage.id, StageOutcome::TimedOut).await;
        }
        Err(error) => error,
    };
    match error {
        ArchonError::Unavailable(why) => {
            tracing::info!(stage = %stage.id, %why, "create_agent unanswered; retrying under the same key");
            Ok(FollowUp::default())
        }
        error if error.is_store() => Err(error),
        error if disk::is_disk_full(&error.to_string()) => {
            disk_full(ctx, table, stage, error).await
        }
        ArchonError::Protocol(_) | ArchonError::Io { .. } => {
            retry_or_fail(ctx, table, stage, error).await
        }
        error if wire::is_internal(&error) => retry_or_fail(ctx, table, stage, error).await,
        ArchonError::Policy(_) => policy_refusal(ctx, table, stage, error).await,
        other => refuse(ctx, table, stage, format!("cannot create agent: {other}")).await,
    }
}

/// A Design stage attempt's agent is running: open its live design session
/// over the run's worktree. A session that cannot start is logged; the stage
/// then ends at its own deadline or the operator's cancel.
pub(crate) async fn design_started(ctx: &DaemonContext, stage: &StageRun, agent: &AetherAgentId) {
    if stage.kind != Some(StageKind::Design) {
        return;
    }
    let found = {
        let store = ctx.store.lock().await;
        let current = store.stage_run(&stage.id);
        let run = store.run(&stage.run);
        let repo = run.as_ref().ok().and_then(|run| {
            let item = store.item(&run.item).ok()?;
            let id = item.repo?;
            store.repo(&resolve::repo_ref(&id)).ok().map(|r| r.path)
        });
        (current, run, repo)
    };
    let (Ok(current), Ok(run), Some(repo)) = found else {
        tracing::warn!(stage = %stage.id, "design stage without a run or repository; no session");
        return;
    };
    if current.state != StageState::Running {
        return;
    }
    let worktree = crate::design::WorktreeRef {
        repo,
        worktree: run.workspace.clone(),
        branch: run.branch.clone(),
    };
    let lock = ctx.design.item_lock(&run.item);
    let ctx = ctx.arc();
    let agent = agent.clone();
    let bind = async move |held| {
        if let Err(error) = ctx
            .design
            .stage_started_locked(
                &ctx,
                &run.item,
                &run.id,
                &current.stage_id,
                current.attempt,
                &agent,
                worktree,
                held,
            )
            .await
        {
            tracing::warn!(%error, stage = %current.id, "design session did not start");
        }
    };
    // Record holds the run table. A busy item must release its lock off that path.
    match lock.clone().try_lock_owned() {
        Ok(held) => bind(held).await,
        Err(_) => {
            tokio::spawn(async move {
                bind(lock.lock_owned().await).await;
            });
        }
    }
}

/// A transport failure, or a failure inside Aether (`internal`): retried
/// under the same key up to [`MAX_TRANSPORT_ERRORS`] times, then the stage
/// fails on infrastructure.
async fn retry_or_fail(
    ctx: &DaemonContext,
    table: &mut RunTable,
    stage: &StageRun,
    error: ArchonError,
) -> Result<FollowUp, ArchonError> {
    assert!(!error.is_store(), "a store failure is never retried here");
    assert_eq!(stage.state, StageState::Spawning, "only a spawn is retried");
    let errors = table.spawn_errors.entry(stage.id.clone()).or_default();
    errors.transport += 1;
    if errors.transport < MAX_TRANSPORT_ERRORS {
        tracing::warn!(stage = %stage.id, %error, "create_agent failed; retrying under the same key");
        return Ok(FollowUp::default());
    }
    table.spawn_errors.remove(&stage.id);
    let error = format!("{}{error}", StageOutcome::SPAWN_KEPT_FAILING);
    tracing::warn!(stage = %stage.id, %error, "stage spawn gave up");
    // Aether or the way to it failed, not the model: the slot's retries are infrastructure's.
    let outcome = StageOutcome::Failed { error, infra: true };
    settle::settle_locked(ctx, table, &stage.id, outcome).await
}

/// `create_agent` failed on a full disk: dispatch holds until space is
/// free, and the sweep then issues it again under the same key, up to
/// [`MAX_DISK_FULL_SPAWNS`] times before the stage fails with a `Blocker`.
/// A finished run needs no agent: its stage is settled `cancelled` at once,
/// which is safe as Aether refused the create and it is never sent again.
async fn disk_full(
    ctx: &DaemonContext,
    table: &mut RunTable,
    stage: &StageRun,
    error: ArchonError,
) -> Result<FollowUp, ArchonError> {
    assert!(!error.is_store(), "a store failure is never retried here");
    assert_eq!(stage.state, StageState::Spawning, "only a spawn is retried");
    let error = error.to_string();
    ctx.disk
        .report_full(&error, FullDisk::Aether, Instant::now());
    if ctx.store.lock().await.run(&stage.run)?.state.is_terminal() {
        tracing::info!(stage = %stage.id, %error, "create_agent of a finished run hit a full disk; not retrying it");
        table.spawn_errors.remove(&stage.id);
        return cancel_unsent(ctx, table, stage).await;
    }
    let errors = table.spawn_errors.entry(stage.id.clone()).or_default();
    errors.disk_full += 1;
    let failures = errors.disk_full;
    if failures < MAX_DISK_FULL_SPAWNS {
        tracing::warn!(stage = %stage.id, %error, failures, "create_agent hit a full disk; it waits for space");
        return Ok(FollowUp::poke());
    }
    table.spawn_errors.remove(&stage.id);
    let message = format!(
        "create_agent failed on a full disk {failures} times ({error}). Archon's own disk \
         had room each time it retried, so the full disk is likely Aether's: free space \
         there, then retry the item"
    );
    assert!(message.starts_with(StageOutcome::DISK_FULL_SPAWN));
    fail_stage_and_run(ctx, table, stage, message, true).await
}

/// A refused spawn fails the stage; the driver decides what that means.
async fn refuse(
    ctx: &DaemonContext,
    table: &mut RunTable,
    stage: &StageRun,
    error: String,
) -> Result<FollowUp, ArchonError> {
    tracing::warn!(stage = %stage.id, %error, "stage spawn refused");
    let infra = error.starts_with("cannot create agent:") && {
        let message = error.to_ascii_lowercase();
        message.contains("unknown model") || message.contains(" was retired; use ")
    };
    if infra {
        ctx.store
            .lock()
            .await
            .invalidate_model_catalog(error.clone());
    }
    let outcome = StageOutcome::Failed { error, infra };
    settle::settle_locked(ctx, table, &stage.id, outcome).await
}

/// A model outside the policy never reaches Aether: the stage and its run
/// fail with a `Blocker`, since only the operator can resolve it.
async fn policy_refusal(
    ctx: &DaemonContext,
    table: &mut RunTable,
    stage: &StageRun,
    error: ArchonError,
) -> Result<FollowUp, ArchonError> {
    assert!(matches!(error, ArchonError::Policy(_)));
    let message = format!("stage {} refused at spawn: {error}", stage.stage_id);
    // The failure class reads a budget refusal by this opening.
    assert_eq!(
        message,
        archon_core::run::refused_at_spawn(&stage.stage_id, &error)
    );
    fail_stage_and_run(ctx, table, stage, message, false).await
}

/// Fail a spawning stage and its run with a `Blocker`, as only the operator
/// can resolve why its agent cannot be created; `infra` marks the machine,
/// not the model, as the cause. A finished run is stopped instead.
pub(super) async fn fail_stage_and_run(
    ctx: &DaemonContext,
    table: &mut RunTable,
    stage: &StageRun,
    message: String,
    infra: bool,
) -> Result<FollowUp, ArchonError> {
    assert!(!message.trim().is_empty(), "a failed stage says why");
    let run = {
        let mut store = ctx.store.lock().await;
        let mut failed = store.stage_run(&stage.id)?;
        if failed.state.is_terminal() {
            return Ok(FollowUp::default());
        }
        failed.state = StageState::Failed {
            error: message.clone(),
        };
        failed.infrastructure_failure = infra;
        failed.finished_at = Some(archon_core::now());
        // A replacement that cannot spawn ends the attempt a restatement was asked in.
        let failed = super::restatement::bound(&store, failed)?;
        store.upsert_stage_run(&failed)?;
        super::restatement::forget(&mut store, &failed)?;
        store.run(&stage.run)?
    };
    assert_eq!(run.id, stage.run, "the stage run belongs to its run");
    if run.state.is_terminal() {
        return Ok(FollowUp {
            stop: vec![run.id],
            poke: true,
            ..FollowUp::default()
        });
    }
    finish::fail_run(ctx, table, run, stage.stage_id.clone(), message, true).await
}

/// Record the agent and task; a finished run stops the new agent at once.
async fn spawned_ok(
    ctx: &DaemonContext,
    stage: &StageRun,
    spawned: SpawnedAgent,
) -> Result<FollowUp, ArchonError> {
    // A lead bound on another connection than its create went out on, or
    // while the link is down, is left unmarked: its children get the note.
    let connection = super::child_brief::current_connection(ctx).ok().flatten();
    let mut store = ctx.store.lock().await;
    let mut current = store.stage_run(&stage.id)?;
    if current.state != StageState::Spawning {
        tracing::error!(stage = %stage.id, agent = %spawned.agent, "spawned agent for a settled stage run; cancelling it");
        store.bind_spawned_spend(&stage.id, &spawned.agent)?;
        let reason = "stage run already settled".to_owned();
        return Ok(FollowUp {
            cancel_agents: vec![(spawned.agent, reason)],
            ..FollowUp::default()
        });
    }
    current.aether_agent = Some(spawned.agent);
    current.aether_task = Some(spawned.task.clone());
    current.state = StageState::Running;
    if load_spawn(&store, &stage.id)?
        .request
        .child_preamble
        .is_some()
    {
        let lead = current.aether_agent.as_ref().expect("just bound");
        super::child_brief::mark_preamble(&mut store, &current, lead, connection.as_deref())?;
    }
    let mut run = store.run(&stage.run)?;
    if run.state.is_terminal() {
        // Its node's retirement owes the archives once every agent stopped.
        store.upsert_stage_run(&current)?;
        return Ok(FollowUp {
            stop: vec![run.id],
            ..FollowUp::default()
        });
    }
    // The caller holds the run table, as `save_spawned` needs.
    let owed = archive::save_spawned(&mut store, &current)?;
    archive::announce(ctx, &owed);
    if run.aether_run.is_none() {
        run.aether_run = Some(spawned.run);
        store.update_run(&run)?;
    }
    Ok(FollowUp {
        check: vec![(current.id, spawned.task)],
        roster: vec![run.id],
        ..FollowUp::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::model::{Effort, ModelChoice, ModelRef};
    use archon_core::model_tier::{CatalogModel, ModelCatalog};

    const HAIKU: &str = "claude-code/claude-haiku-5-5";
    const OTHER: &str = "claude-code/claude-sonnet-5-5";

    /// Only a design stage's agent sees the design tools; the stage tools stay
    /// visible to every agent, whatever its tools mode.
    #[test]
    fn design_tools_are_visible_only_to_a_design_stage() {
        use archon_core::catalog::StageKind;
        use archon_core::mcp_tools::{DESIGN_STAGE_TOOLS, STAGE_TOOLS, qualified};
        for tools in [ToolsMode::Guarded, ToolsMode::Yolo] {
            let design = hidden_tools(tools, WorkspaceMode::Worktree, StageKind::Design);
            let work = hidden_tools(tools, WorkspaceMode::Worktree, StageKind::Work);
            for tool in DESIGN_STAGE_TOOLS {
                assert!(!design.contains(&qualified(tool)), "{tool} on design");
                assert!(work.contains(&qualified(tool)), "{tool} hidden from work");
            }
            for tool in STAGE_TOOLS {
                assert!(!design.contains(&qualified(tool)) && !work.contains(&qualified(tool)));
            }
        }
    }

    fn model(id: &str) -> ModelRef {
        id.parse().expect("a model id")
    }

    /// An allowlist naming `claude-code/haiku`, and a catalog resolving it.
    fn alias_allowlist() -> (Config, ModelCatalog) {
        let mut config = Config::default();
        config.models.allow = vec![model("claude-code/haiku")];
        config.models.max_effort = Some(Effort::High);
        let listed = [HAIKU, OTHER].map(|id| CatalogModel {
            model: model(id),
            tier: None,
            is_default: false,
        });
        let mut catalog = ModelCatalog::new(listed.into());
        catalog.add_alias(model("claude-code/haiku"), model(HAIKU));
        (config, catalog)
    }

    #[test]
    fn a_claim_without_a_ready_catalog_decides_the_effort_only() {
        let (config, _) = alias_allowlist();
        let env = RepoEnv::new(None).unwrap();
        for id in [HAIKU, OTHER, "claude-code/haiku"] {
            let choice = ModelChoice::pinned(model(id), Effort::Medium);
            claim_policy_check(&config, &env, None, &choice)
                .expect("no model is refused before the catalog names it");
        }
        let over = ModelChoice::pinned(model(HAIKU), Effort::Max);
        let refused = claim_policy_check(&config, &env, None, &over).unwrap_err();
        assert!(matches!(refused, ArchonError::Policy(_)), "{refused}");
    }

    #[test]
    fn a_claim_with_a_ready_catalog_compares_canonical_ids() {
        let (config, catalog) = alias_allowlist();
        let env = RepoEnv::new(None).unwrap();
        for id in [HAIKU, "claude-code/haiku"] {
            let choice = ModelChoice::pinned(model(id), Effort::Medium);
            claim_policy_check(&config, &env, Some(&catalog), &choice)
                .expect("the alias and its target are one allowed model");
        }
        let other = ModelChoice::pinned(model(OTHER), Effort::Medium);
        let refused = claim_policy_check(&config, &env, Some(&catalog), &other).unwrap_err();
        assert!(matches!(refused, ArchonError::Policy(_)), "{refused}");
    }

    /// A reserved model the catalog retired, its allowed alias moved on, is
    /// no policy refusal: the frozen request's check recovers or replaces it.
    #[test]
    fn a_claim_leaves_a_retired_or_unlisted_model_to_the_catalog_check() {
        let (config, mut catalog) = alias_allowlist();
        let env = RepoEnv::new(None).unwrap();
        catalog.add_retired(model(HAIKU), Some(model(OTHER)));
        catalog.add_alias(model("claude-code/haiku"), model(OTHER));
        for id in [HAIKU, "claude-code/gone"] {
            assert!(catalog.check(&model(id)).is_err(), "{id} is not listed");
            let choice = ModelChoice::pinned(model(id), Effort::Medium);
            claim_policy_check(&config, &env, Some(&catalog), &choice)
                .expect("a model the catalog refuses is not the policy's to refuse");
            let over = ModelChoice::pinned(model(id), Effort::Max);
            let refused = claim_policy_check(&config, &env, Some(&catalog), &over).unwrap_err();
            assert!(matches!(refused, ArchonError::Policy(_)), "{refused}");
        }
    }
}

#[cfg(test)]
mod effort_contract_tests {
    use super::*;
    use serde_json::{Value, json};

    const FLOORED: &str = "- Delegate every reviewer with role `reviewer`, each on one of \
        these models, taken in turn: m at effort medium. Each effort is a floor, never a \
        ceiling: Archon cancels a child labelled `reviewer` on any other model.\n";
    const SIZED: &str = "- Delegate every reviewer with role `reviewer`, on m at effort \
        medium. That effort is the default, for a diff the rubric leaves open; otherwise the \
        rubric decides: `low` for a trivial diff.\n";

    /// A spawn as 1.6.3 stored it: no recorded rule, its contract `instructions`.
    fn stored_by_1_6_3(instructions: &str) -> Value {
        let request = json!({
            "idempotency_key": "stage", "role": "archon-stage:adaptive/build", "name": "build",
            "objective": "do it", "instructions": instructions,
            "choice": {"model": "claude-code/claude-opus-5-5", "effort": "medium"},
            "workspace": "/w", "repository": null, "labels": {}, "hidden_tools": [],
            "leaf": false, "cost_budget_usd": null, "deadline": null, "attach_run": null,
        });
        json!({"request": request, "timeout_minutes": 30, "parent": "bound"})
    }

    fn issued(spawn: Value) -> Option<EffortContract> {
        let spawn: StoredSpawn = serde_json::from_value(spawn).expect("a stored spawn");
        spawn.issued_effort_contract()
    }

    /// 1.6.3 recorded no rule: its contract's words tell, and a spawn read
    /// back unchanged is written as 1.6.3 wrote it.
    #[test]
    fn a_1_6_3_spawn_states_its_rule_in_its_words() {
        assert_eq!(
            issued(stored_by_1_6_3(FLOORED)),
            Some(EffortContract::Floor)
        );
        assert_eq!(issued(stored_by_1_6_3(SIZED)), Some(EffortContract::Rubric));
        assert_eq!(issued(stored_by_1_6_3("contract")), None, "nothing tells");
        let both = format!("{FLOORED}{SIZED}");
        assert_eq!(
            issued(stored_by_1_6_3(&both)),
            None,
            "words that contradict"
        );
        let old = stored_by_1_6_3(FLOORED);
        let read: StoredSpawn = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&read).unwrap()["effort_contract"],
            Value::Null
        );
        assert!(read.effort_contract.is_none());
    }

    /// The contracts 1.6.3's own code rendered with sizing off (the rollback
    /// test's golden files) read as floors, the profile's as the plan's.
    #[test]
    fn contracts_1_6_3_rendered_read_as_the_floors_they_issued() {
        for contract in [
            include_str!("../../tests/it/effort_rollback/contract-named.txt"),
            include_str!("../../tests/it/effort_rollback/contract-profile.txt"),
        ] {
            assert!(contract.contains("- Delegate every reviewer with role `reviewer`"));
            let issued = issued(stored_by_1_6_3(contract));
            assert_eq!(issued, Some(EffortContract::Floor), "{contract}");
        }
    }

    /// The rule recorded as the spawn was reserved wins over any words.
    #[test]
    fn a_recorded_rule_wins_over_the_words() {
        let mut spawn = stored_by_1_6_3(FLOORED);
        spawn["effort_contract"] = json!("rubric");
        assert_eq!(issued(spawn.clone()), Some(EffortContract::Rubric));
        spawn["request"]["instructions"] = json!("contract");
        spawn["effort_contract"] = json!("floor");
        assert_eq!(issued(spawn), Some(EffortContract::Floor));
    }

    /// 1.6.3 stored no reviewers; a recorded list reads back as written.
    #[test]
    fn issued_reviewers_are_optional_on_a_stored_spawn() {
        let mut spawn = stored_by_1_6_3(FLOORED);
        let read: StoredSpawn = serde_json::from_value(spawn.clone()).unwrap();
        assert_eq!(read.issued_reviewers, None);
        assert!(
            serde_json::to_value(&read)
                .unwrap()
                .get("issued_reviewers")
                .is_none()
        );
        spawn["issued_reviewers"] = json!([]);
        let read: StoredSpawn = serde_json::from_value(spawn).unwrap();
        assert_eq!(read.issued_reviewers, Some(Vec::new()), "bounded by policy");
    }
}
