//! Policy for agents Archon did not create itself: children delegated by a
//! stage agent, the orchestrator, or another such child. A child outside the
//! model policy, delegated too deep, or (a helper of the orchestrator) placed
//! in a repository or worktree is cancelled and reported (ARCHITECTURE §7.4).
//! A child is owned before it is checked, so its spend, and its subtree's,
//! never depends on the check succeeding. A watched child is forgotten once
//! none of its events can still arrive.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use archon_aether::AetherClient;
use archon_aether::AetherEvent;
use archon_aether::wire::{AgentPatch, Command};
use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::config::RepoConfig;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId, StageRunId};
use archon_core::model::{Effort, EffortContract, ModelChoice, ModelRef};
use archon_core::notify::NotificationKind;
use archon_core::policy::ModelPolicy;
use archon_core::protocol::RepoRef;
use archon_queue::Store;
use serde_json::Value;

use super::fleet;
use crate::context::DaemonContext;
use crate::executor::StoredSpawn;
use crate::mirror::{self, Reach};
use crate::triggers::{self, TriggerEvent};
use crate::{executor, feed};

mod contract_reviewers;

use contract_reviewers::StageRead;

const CHILD_KEY_PREFIX: &str = "link_child_";
const STAGE_AGENT_KEY_PREFIX: &str = "link_stage_agent_";
/// Aether calls one pruning pass may make about the orchestrator's children.
const MAX_LIVENESS_CHECKS: usize = 32;

/// `kv`: a child Archon watches, holding its item as JSON.
pub(super) fn child_key(agent: &AetherAgentId) -> String {
    format!("{CHILD_KEY_PREFIX}{agent}")
}

/// `kv`: when a pruning pass first found an orchestrator's child ended.
fn ended_key(agent: &AetherAgentId) -> String {
    format!("link_ended_{agent}")
}

/// `kv`: set with `child_key` and cleared once the child's verdict is
/// reached, so a retried `agent.created` checks it again.
fn unchecked_key(agent: &AetherAgentId) -> String {
    format!("link_unchecked_{agent}")
}

/// `kv`: set once a child was cancelled for its model, so a replay does not
/// report it twice.
fn cancelled_key(agent: &AetherAgentId) -> String {
    format!("link_cancelled_{agent}")
}

/// `kv`: pending effort clamp (`"<from>:<cap>:patch"` or `"<from>:<cap>:resume"`),
/// set before `update_agent` and cleared once the clamp finishes so an
/// `agent.created` replay after a disconnect finishes `interrupt` and resume.
fn clamp_key(agent: &AetherAgentId) -> String {
    format!("link_clamp_{agent}")
}

/// `kv`: the task a clamp interrupted, saved with its clamp so a replay resumes only that
/// task (CR-23).
fn clamp_task_key(agent: &AetherAgentId) -> String {
    format!("link_clamp_task_{agent}")
}

/// The clamp record of a reviewer whose clamp was refused: every replay cancels it (CR-40).
const REFUSED_CLAMP: &str = "refused";

/// `kv`: how many delegations a watched child is below a stage agent or the
/// orchestrator, neither of which has an entry.
fn depth_key(agent: &AetherAgentId) -> String {
    format!("link_depth_{agent}")
}

/// `kv`: an agent Aether created under a run node, which is a stage agent,
/// holding its item. Its children are placed through it before the spawn
/// reply that records the stage agent has been handled.
pub(super) fn stage_agent_key(agent: &AetherAgentId) -> String {
    format!("{STAGE_AGENT_KEY_PREFIX}{agent}")
}

pub(super) async fn agent_created(
    ctx: &DaemonContext,
    event: &AetherEvent,
    agent: &AetherAgentId,
    model: &ModelRef,
) -> Result<(), ArchonError> {
    let Some(parent) = &event.parent else {
        return Ok(());
    };
    assert_eq!(event.agent.as_ref(), Some(agent), "the event's own agent");
    assert_ne!(parent, agent, "an agent is not its own parent");
    let node_run = executor::node_run(&*ctx.store.lock().await, parent)?;
    if let Some(run) = node_run {
        // Archon's own stage agent: its model was checked at spawn.
        return record_stage_agent(ctx, agent, &run).await;
    }
    let Some(item) = parent_item(ctx, parent).await? else {
        return Ok(());
    };
    // One read of the aliases: the model and every policy it meets use the same ids.
    let aliases = current_aliases(ctx).await?;
    let model = aliases.get(model).unwrap_or(model);
    let belongs_to_run = {
        let mut store = ctx.store.lock().await;
        let run = store.agent_run(parent)?;
        store.record_delegation_event(agent, parent, model, event.seq)?;
        run.is_some()
    };
    if belongs_to_run {
        // A clamp in progress (readable or not) records its effort once it holds.
        let clamping = ctx.store.lock().await.kv_get(&clamp_key(agent))?.is_some();
        if !clamping {
            record_effort(ctx, agent, parent, model).await?;
        }
        executor::lift_new_child(ctx, agent, parent).await?;
    }
    if already_checked(ctx, agent).await? {
        return Ok(());
    }
    let depth = adopt(ctx, agent, parent, item.as_ref()).await?;
    let most = ctx.config.limits.max_delegation_depth;
    let refusal = match depth_refusal(depth, most, item.is_none()) {
        Some(refusal) => Some(refusal),
        None => violation(ctx, (agent, parent), (model, &aliases), item.as_ref()).await?,
    };
    match refusal {
        Some(refusal) => cancel_child(ctx, agent, model, item, &refusal).await,
        None => ctx.store.lock().await.kv_delete(&unchecked_key(agent)),
    }
}

/// The catalog's aliases, each to its canonical id, as one read of them holds them.
pub(super) type Aliases = std::collections::BTreeMap<ModelRef, ModelRef>;

/// The aliases of a catalog read in the last few minutes: the link has none
/// before a start's first read. While Aether gives no usable catalog, the link's last ones.
async fn current_aliases(ctx: &DaemonContext) -> Result<std::sync::Arc<Aliases>, ArchonError> {
    let catalog = crate::learned::catalog(ctx).await?;
    if let Some(reason) = catalog.not_ready_reason() {
        tracing::debug!(reason, "child checked with the link's aliases");
        return Ok(ctx.aether.aliases());
    }
    let aliases = catalog.aliases();
    debug_assert!(
        aliases
            .values()
            .all(|canonical| !aliases.contains_key(canonical)),
        "an alias names a canonical id"
    );
    Ok(std::sync::Arc::new(aliases))
}

/// Record the effort Aether created the delegated `agent` with, so a stage
/// still running shows it. Unread, it stays unknown until the stage ends and
/// Archon reads its whole subtree from Aether (ARCHITECTURE §6.3).
async fn record_effort(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    parent: &AetherAgentId,
    model: &ModelRef,
) -> Result<(), ArchonError> {
    assert_ne!(agent, parent, "an agent is not its own parent");
    let effort = match ctx.backend.agent_effort(agent).await {
        Ok(Some(effort)) => effort,
        Ok(None) => return Ok(()),
        Err(error) => {
            tracing::info!(%agent, %error, "delegated effort not read; read when its stage ends");
            return Ok(());
        }
    };
    let mut store = ctx.store.lock().await;
    store.record_delegated(agent, parent, model, Some(effort))
}

/// Every stage agent's `agent.created` precedes its children's in the
/// stream, so recording it here places them even when they are created
/// before `spawned_ok` records the stage.
async fn record_stage_agent(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    run: &PipelineRunId,
) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    let item = store.run(run)?.item;
    store.link_agent_run(agent, run)?;
    let key = stage_agent_key(agent);
    if let Some(recorded) = store.kv_get(&key)? {
        assert_eq!(recorded, item.as_str(), "a stage agent works for one item");
        return Ok(());
    }
    store.kv_set(&key, item.as_str())
}

/// The item a new child works for, when its parent is Archon's: a stage agent,
/// a watched child, or an orchestrator (no item), also one since replaced.
async fn parent_item(
    ctx: &DaemonContext,
    parent: &AetherAgentId,
) -> Result<Option<Option<QueueItemId>>, ArchonError> {
    if let Some(owner) = fleet::owner(ctx, parent).await? {
        return Ok(Some(fleet::item_of(ctx, &owner).await?));
    }
    let orchestrator = crate::supervisor::is_own_orchestrator(ctx, parent).await?;
    Ok(orchestrator.then_some(None))
}

/// Stage agents were checked when Archon spawned them; a replayed
/// `agent.created` finds its first verdict. A child still `unchecked` has
/// none yet: its check failed with Aether unreachable and is retried.
async fn already_checked(ctx: &DaemonContext, agent: &AetherAgentId) -> Result<bool, ArchonError> {
    let store = ctx.store.lock().await;
    if store.stage_run_by_agent(agent)?.is_some() || store.kv_get(&cancelled_key(agent))?.is_some()
    {
        return Ok(true);
    }
    let owned = store.kv_get(&child_key(agent))?.is_some();
    Ok(owned && store.kv_get(&unchecked_key(agent))?.is_none())
}

/// Record the child of `parent` as Archon's, pending its verdict. Returns how
/// many delegations it is below a stage agent or the orchestrator.
async fn adopt(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    parent: &AetherAgentId,
    item: Option<&QueueItemId>,
) -> Result<u32, ArchonError> {
    let raw = serde_json::to_string(&item)?;
    let mut store = ctx.store.lock().await;
    if let Some(owned) = store.kv_get(&child_key(agent))? {
        assert_eq!(owned, raw, "a child works for one item");
    }
    let depth = depth_of(&store, parent)?.saturating_add(1);
    assert!(depth >= 1, "a delegated child is below its parent");
    store.kv_set(&child_key(agent), &raw)?;
    store.kv_set(&depth_key(agent), &depth.to_string())?;
    store.kv_set(&unchecked_key(agent), "1")?;
    Ok(depth)
}

/// 0 for a stage agent or an orchestrator: neither is a watched child.
fn depth_of(store: &Store, agent: &AetherAgentId) -> Result<u32, ArchonError> {
    let key = depth_key(agent);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(0);
    };
    raw.parse()
        .map_err(|e| ArchonError::Corrupt(format!("kv {key} = {raw:?}: {e}")))
}

/// Why a child `depth` delegations down may not run, if it is too deep.
fn depth_refusal(depth: u32, most: u32, helper: bool) -> Option<String> {
    assert!(depth >= 1, "a watched child is below its top agent");
    assert!(most >= 1, "validated with the config");
    if depth <= most {
        return None;
    }
    let top = if helper {
        "the orchestrator"
    } else {
        "its stage agent"
    };
    Some(format!(
        "it is {depth} delegations below {top}; `[limits] max_delegation_depth` allows {most} \
         (an agent {most} down is delegated with `leaf: true`)"
    ))
}

/// Why the child may not run: it breaks its model policy or the reviewer
/// models its lead was given, or it is the orchestrator's helper (no `item`)
/// placed inside a repository. An over-cap reviewer's effort is clamped down
/// to the policy maximum instead of cancelling the reviewer.
async fn violation(
    ctx: &DaemonContext,
    (agent, parent): (&AetherAgentId, &AetherAgentId),
    (model, aliases): (&ModelRef, &Aliases),
    item: Option<&QueueItemId>,
) -> Result<Option<String>, ArchonError> {
    assert_ne!(agent, parent, "an agent is not its own parent");
    assert!(
        aliases
            .get(model)
            .is_none_or(|canonical| canonical == model),
        "the child's model is read under these aliases"
    );
    let Some(item) = item else {
        return helper_child_violation(ctx, (agent, parent), (model, aliases)).await;
    };
    // A replayed clamp is judged again under the policy in force, as base judged every replay.
    let pending = match pending_clamp(&*ctx.store.lock().await, agent) {
        Ok(pending) => pending,
        // Only an over-cap reviewer has a clamp saved: base cancelled it.
        Err(err) => return Ok(Some(format!("its saved effort clamp cannot resume: {err}"))),
    };
    let (policy, unnarrowed) = item_policy(ctx, item, aliases).await?;
    if let Some(refusal) = model_refusal(&policy, model) {
        return Ok(Some(refusal.to_string()));
    }
    let mut held = match held_by_aether(ctx, agent).await? {
        Held::Agent(held) => held,
        Held::Malformed(refusal) => return Ok(Some(refusal)),
        Held::Gone => {
            if let Some(pending) = pending {
                end_clamp(ctx, agent, pending.from, pending.cap).await?;
            }
            return Ok(None);
        }
    };
    let clamp = match judged_clamp(&policy, model, &mut held, pending) {
        Ok(Some(clamp)) => clamp,
        Ok(None) => {
            let read = StageRead::Lookup;
            return stage_child_violation(ctx, (agent, parent), (model, aliases), &held, read)
                .await;
        }
        Err(refusal) => return refuse_clamp(ctx, agent, pending.is_some(), refusal).await,
    };
    let task = match decided_task(ctx, agent, &held, clamp, unnarrowed).await? {
        Ok(task) => task,
        Err(refusal) => return refuse_clamp(ctx, agent, true, refusal).await,
    };
    let decision = Decision {
        agent,
        parent,
        item,
        model,
        aliases,
        held: &held,
        task: &task,
    };
    decide_clamp(ctx, &decision, clamp).await
}

/// Clamp the judged reviewer, or cancel it and save that refusal.
async fn decide_clamp(
    ctx: &DaemonContext,
    decision: &Decision<'_>,
    clamp: Clamp,
) -> Result<Option<String>, ArchonError> {
    assert!(clamp.from > clamp.cap, "only an over-cap effort is clamped");
    assert!(decision.held.is_object(), "Aether returns an agent object");
    // Fail closed: a clamp resumes a reviewer only on facts read in one decision that still hold
    // at the resume; any failed, missing, inconsistent or changed read cancels it, as base did.
    match clamp_reviewer_effort(ctx, decision, clamp).await? {
        Some(refusal) => refuse_clamp(ctx, decision.agent, true, refusal).await,
        None => Ok(None),
    }
}

/// Cancel a reviewer whose clamp was refused, saving that refusal when a clamp record
/// `exists` so every replay cancels it too, even once its effort reads at the cap (CR-40).
async fn refuse_clamp(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    exists: bool,
    refusal: String,
) -> Result<Option<String>, ArchonError> {
    assert!(!refusal.is_empty(), "a refusal says why");
    if exists {
        let mut store = ctx.store.lock().await;
        store.kv_set(&clamp_key(agent), REFUSED_CLAMP)?;
        assert!(
            pending_clamp(&store, agent).is_err(),
            "a refused clamp never resumes"
        );
    }
    Ok(Some(refusal))
}

/// The task the clamped reviewer works on: the one Aether shows it on, and for a replay the
/// one its clamp saved. `Ok(Err(refusal))` when a fact is missing or changed.
async fn decided_task(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    held: &Value,
    clamp: Clamp,
    unnarrowed: Option<ArchonError>,
) -> Result<Result<AetherTaskId, String>, ArchonError> {
    assert!(clamp.from > clamp.cap, "only an over-cap effort is clamped");
    if let Some(err) = unnarrowed {
        return Ok(Err(unchecked_clamp(clamp.from, clamp.cap, &err)));
    }
    let raw = held.get("current_task").and_then(Value::as_str);
    let Some(task) = raw.and_then(|raw| AetherTaskId::parse(raw).ok()) else {
        return Ok(Err(drifted_clamp(
            agent,
            clamp,
            "Aether shows it on no task",
        )));
    };
    if clamp.step == ClampStep::Initial {
        return Ok(Ok(task));
    }
    let saved = ctx.store.lock().await.kv_get(&clamp_task_key(agent))?;
    if saved.as_deref() != Some(task.as_str()) {
        let why = format!("it is on task {task}, not the task {saved:?} it saved");
        return Ok(Err(drifted_clamp(agent, clamp, &why)));
    }
    Ok(Ok(task))
}

/// The clamp due for `held` under `policy`, a replay judged at the effort its saved clamp
/// lowered; `Err` is a refusal that cancels the child.
fn judged_clamp(
    policy: &ModelPolicy,
    model: &ModelRef,
    held: &mut Value,
    pending: Option<PendingClamp>,
) -> Result<Option<Clamp>, String> {
    let live = child_effort(held);
    if let Some(pending) = pending {
        // Judge the reviewer at the effort it was created with, whatever a patch applied.
        judge_at(held, pending.from);
    }
    let clamp = check_or_clamp_reviewer(policy, model, held).map_err(|e| e.to_string())?;
    let step = clamp_step(clamp, pending, &live)?;
    if let Some(step) = step {
        assert_eq!(
            child_effort(held),
            ChildEffort::Known(step.cap),
            "judged at the cap"
        );
    }
    Ok(step)
}

/// What one clamp decision read of an over-cap reviewer: each fact must still hold at its
/// resume note.
struct Decision<'a> {
    agent: &'a AetherAgentId,
    parent: &'a AetherAgentId,
    item: &'a QueueItemId,
    model: &'a ModelRef,
    aliases: &'a Aliases,
    /// The reviewer as read, judged at its clamped effort.
    held: &'a Value,
    /// The task it was read on, the one its clamp interrupts and resumes.
    task: &'a AetherTaskId,
}

/// Set `held`'s effort to `effort` for judging, replacing a `config` that is no object.
fn judge_at(held: &mut Value, effort: Effort) {
    let fields = held
        .as_object_mut()
        .expect("Aether returns an agent object");
    let config = fields
        .entry("config")
        .or_insert_with(|| serde_json::json!({}));
    if !config.is_object() {
        *config = serde_json::json!({});
    }
    config["effort"] = effort.to_string().into();
    assert_eq!(child_effort(held), ChildEffort::Known(effort));
}

/// The refusal of an orchestrator's helper (no `item`), whose effort is recorded when known.
async fn helper_child_violation(
    ctx: &DaemonContext,
    (agent, parent): (&AetherAgentId, &AetherAgentId),
    (model, aliases): (&ModelRef, &Aliases),
) -> Result<Option<String>, ArchonError> {
    assert_ne!(agent, parent, "an agent is not its own parent");
    let held = match held_by_aether(ctx, agent).await? {
        Held::Agent(held) => Some(held),
        Held::Malformed(refusal) => return Ok(Some(refusal)),
        Held::Gone => None,
    };
    assert!(
        held.as_ref().is_none_or(Value::is_object),
        "an agent is an object"
    );
    let refusal = helper_violation(ctx, (model, aliases), held.as_ref()).await?;
    if let Some(ChildEffort::Known(effort)) = held.as_ref().map(child_effort) {
        let mut store = ctx.store.lock().await;
        store.record_delegated(agent, parent, model, Some(effort))?;
    }
    Ok(refusal)
}

/// Why an over-cap reviewer whose stage checks failed with `err` is cancelled unclamped.
fn unchecked_clamp(from: Effort, cap: Effort, err: &ArchonError) -> String {
    assert!(from > cap, "only an over-cap effort is clamped");
    tracing::warn!(%from, %cap, %err, "over-cap reviewer's stage checks failed; cancelling it");
    format!(
        "reviewer effort {from} is above the policy cap {cap} and could not be checked \
         for its stage: {err}"
    )
}

/// The clamp to run: a fresh one, or a saved one replayed at its own round. A replay runs
/// only while the policy still clamps `from` to its saved cap and Aether shows the effort
/// its step left (`live`); anything else is `Err`, a refusal that cancels the reviewer.
fn clamp_step(
    clamp: Option<(Effort, Effort)>,
    pending: Option<PendingClamp>,
    live: &ChildEffort,
) -> Result<Option<Clamp>, String> {
    let Some(saved) = pending else {
        let Some((from, cap)) = clamp else {
            return Ok(None);
        };
        let (step, round) = (ClampStep::Initial, FIRST_ROUND);
        return Ok(Some(Clamp {
            from,
            cap,
            step,
            round,
        }));
    };
    let PendingClamp { from, cap, .. } = saved;
    assert!(from > cap, "a saved clamp lowered the effort");
    if clamp != Some((from, cap)) {
        return Err(format!(
            "reviewer effort {from} is above its saved clamp's cap {cap}, and the policy \
             changed during that clamp"
        ));
    }
    let step = match (saved.resume_only, live) {
        (true, ChildEffort::Known(now)) if *now == cap => ClampStep::ReplayResume,
        (false, ChildEffort::Known(now)) if *now == cap || *now == from => ClampStep::ReplayPatch,
        _ => {
            return Err(format!(
                "reviewer effort {from} is above the policy cap {cap}, and during its clamp \
                 Aether came to show effort {live:?}"
            ));
        }
    };
    assert_eq!(
        saved.resume_only,
        step == ClampStep::ReplayResume,
        "a replay keeps its phase"
    );
    Ok(Some(Clamp {
        from,
        cap,
        step,
        round: saved.round,
    }))
}

/// Check `model` and `held` against `policy`: an over-cap reviewer is clamped
/// in place (`Ok(Some((from, cap)))`), while any other violation returns `Err`.
fn check_or_clamp_reviewer(
    policy: &ModelPolicy,
    model: &ModelRef,
    held: &mut Value,
) -> Result<Option<(Effort, Effort)>, ArchonError> {
    if let Some(refusal) = model_refusal(policy, model) {
        return Err(refusal);
    }
    if let Some((from, cap)) = reviewer_over_cap(policy, held) {
        assert!(from > cap, "only an over-cap effort is clamped");
        held["config"]["effort"] = cap.to_string().into();
        assert_eq!(child_effort(held), ChildEffort::Known(cap));
        return Ok(Some((from, cap)));
    }
    if let Some(refusal) = policy_refusal(policy, model, held) {
        return Err(refusal);
    }
    Ok(None)
}

/// Checks stage-level reviewer and worker rules on `held` (after any effort clamp), each
/// reading its stage run as `read` says.
async fn stage_child_violation(
    ctx: &DaemonContext,
    (agent, parent): (&AetherAgentId, &AetherAgentId),
    (model, aliases): (&ModelRef, &Aliases),
    held: &Value,
    read: StageRead<'_>,
) -> Result<Option<String>, ArchonError> {
    assert_ne!(agent, parent, "an agent is not its own parent");
    assert!(held.is_object(), "Aether returns an agent object");
    let build_only = contract_reviewers::build_only_violation(ctx, parent, held, read).await?;
    if let Some(refusal) = build_only {
        return Ok(Some(refusal));
    }
    let lead = contract_reviewers::lead_spawn(ctx, parent, read).await?;
    let role_strategy = lead.as_ref().is_some_and(|s| {
        s.effective_review_strategy() == archon_core::config::ReviewStrategy::Roles
    });
    // The reviewers the lead's contract named, never the plan's now (A10).
    let named = (!role_strategy)
        .then(|| lead.as_ref().and_then(StoredSpawn::named_reviewers))
        .flatten();
    let refusal = if let Some(named) = named {
        let named = canonical_reviewers(named, aliases);
        let issued = match lead.as_ref().and_then(StoredSpawn::issued_effort_contract) {
            Some(issued) => Some(issued),
            // A clamp is never judged under a rule nothing recorded (CR-35).
            None => read.unanswered(None, "the effort rule its lead was issued")?,
        };
        reviewer_refusal(&named, model, held, issued)
    } else {
        contract_reviewers::violation(ctx, parent, (model, aliases), held, read).await?
    };
    if refusal.is_some() {
        return Ok(refusal);
    }
    let round = contract_reviewers::round_violation(ctx, (parent, agent), held, read).await?;
    if let Some(refusal) = round {
        return Ok(Some(refusal));
    }
    contract_reviewers::alone_violation(ctx, parent, held, read).await
}

/// When `held` is a reviewer whose configured effort exceeds `policy.max_effort`,
/// returns `(configured, cap)` so the watchdog clamps it instead of cancelling.
fn reviewer_over_cap(policy: &ModelPolicy, held: &Value) -> Option<(Effort, Effort)> {
    let role = held.get("role").and_then(Value::as_str).unwrap_or_default();
    match child_effort(held) {
        ChildEffort::Known(effort) => effort_over_cap(policy, role, effort),
        _ => None,
    }
}

/// `(effort, cap)` when a `role` agent at `effort` is a reviewer above `policy`'s effort cap.
fn effort_over_cap(policy: &ModelPolicy, role: &str, effort: Effort) -> Option<(Effort, Effort)> {
    if !role.eq_ignore_ascii_case("reviewer") {
        return None;
    }
    let cap = policy.max_effort?;
    (effort > cap).then_some((effort, cap))
}

/// Progress of a durable effort clamp across `agent.created` replays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClampStep {
    /// First attempt: persist `patch`, patch + interrupt, then resume if running.
    Initial,
    /// Replayed before `resume` was persisted: re-run patch + interrupt, then resume only
    /// a turn that interrupt stopped.
    ReplayPatch,
    /// Replayed after `interrupt` finished: only send the keyed resume note.
    ReplayResume,
}

/// The round of a clamp's first interrupt. Round 0 is a clamp saved before rounds were
/// numbered, whose resume note had the unnumbered trigger key.
const FIRST_ROUND: u32 = 1;

/// A clamp saved in `kv` before its Aether steps: `"<from>:<cap>:<patch|resume>:<round>"`,
/// or `"<from>:<cap>:<patch|resume>"` for round 0, which keeps its unnumbered key (CR-20).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingClamp {
    from: Effort,
    cap: Effort,
    /// `interrupt` finished: only the resume note is left.
    resume_only: bool,
    /// The interrupt the resume note answers; its trigger key names it.
    round: u32,
}

impl PendingClamp {
    fn encode(self) -> String {
        assert!(self.from > self.cap, "only an over-cap effort is clamped");
        let phase = if self.resume_only { "resume" } else { "patch" };
        let encoded = match self.round {
            0 => format!("{}:{}:{phase}", self.from, self.cap),
            round => format!("{}:{}:{phase}:{round}", self.from, self.cap),
        };
        assert_eq!(parse_pending_clamp(&encoded).ok(), Some(self), "{encoded}");
        encoded
    }
}

/// The clamp `violation` runs: its efforts, step and resume round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Clamp {
    from: Effort,
    cap: Effort,
    step: ClampStep,
    round: u32,
}

impl Clamp {
    /// The `kv` record of this clamp, `resume_only` once its interrupt finished.
    fn saved(self, resume_only: bool) -> String {
        let (from, cap, round) = (self.from, self.cap, self.round);
        let pending = PendingClamp {
            from,
            cap,
            resume_only,
            round,
        };
        pending.encode()
    }
}

fn parse_pending_clamp(raw: &str) -> Result<PendingClamp, ArchonError> {
    if raw == REFUSED_CLAMP {
        return Err(ArchonError::Policy("it was refused before".into()));
    }
    let corrupt = |what: String| ArchonError::Corrupt(format!("kv clamp {raw:?}: {what}"));
    let parts: Vec<&str> = raw.split(':').collect();
    // A clamp saved before rounds were numbered is round 0.
    let (from, cap, phase, round) = match parts[..] {
        [from, cap, phase] => (from, cap, phase, "0"),
        [from, cap, phase, round] => (from, cap, phase, round),
        _ => return Err(corrupt("not from:cap:phase:round".into())),
    };
    let from = Effort::from_str(from).map_err(|e| corrupt(format!("from {from:?}: {e}")))?;
    let cap = Effort::from_str(cap).map_err(|e| corrupt(format!("cap {cap:?}: {e}")))?;
    let round: u32 = round
        .parse()
        .map_err(|e| corrupt(format!("round {round:?}: {e}")))?;
    let resume_only = match phase {
        "patch" => false,
        "resume" => true,
        _ => return Err(corrupt(format!("phase {phase:?}"))),
    };
    // A numbered round 0 was sent under `:0` by one earlier Archon and unnumbered by the next:
    // its key is unknown, so it is never resumed under either (CR-20).
    if round == 0 && parts.len() == 4 {
        return Err(corrupt(
            "a numbered round 0 has no single resume key".into(),
        ));
    }
    if from <= cap {
        return Err(corrupt("the saved effort is not above its cap".into()));
    }
    Ok(PendingClamp {
        from,
        cap,
        resume_only,
        round,
    })
}

fn pending_clamp(
    store: &Store,
    agent: &AetherAgentId,
) -> Result<Option<PendingClamp>, ArchonError> {
    match store.kv_get(&clamp_key(agent))? {
        Some(raw) => parse_pending_clamp(&raw).map(Some),
        None => Ok(None),
    }
}

/// Lower an over-cap reviewer's effort in Aether to `cap` and update the recorded effort.
/// Persists progress in `kv` before `update_agent` and before `trigger` so an `agent.created`
/// replay finishes `interrupt` and the keyed resume note (ARCHITECTURE §7.1).
/// `Ok(Some(refusal))` when a step or check failed: the reviewer is cancelled, as base did.
async fn clamp_reviewer_effort(
    ctx: &DaemonContext,
    decision: &Decision<'_>,
    clamp: Clamp,
) -> Result<Option<String>, ArchonError> {
    let (agent, parent) = (decision.agent, decision.parent);
    let (from, cap) = (clamp.from, clamp.cap);
    assert!(from > cap, "a clamped effort exceeded the policy cap");
    assert_ne!(agent, parent, "an agent is not its own parent");
    assert_eq!(
        child_effort(decision.held),
        ChildEffort::Known(cap),
        "judged at the cap"
    );
    if let Hold::Drifted(read) = raw_hold(decision) {
        return Ok(Some(drifted_clamp(agent, clamp, &read)));
    }
    let client = ctx.aether.client()?;
    // The over-cap turn stops before any slower check runs (CR-33).
    let need_resume = match stop_over_cap_turn(ctx, &client, decision, clamp).await? {
        ControlFlow::Continue(need_resume) => need_resume,
        ControlFlow::Break(end) => return Ok(end),
    };
    let stage = match clamp_stage_checks(ctx, decision, clamp).await {
        ControlFlow::Continue(stage) => stage,
        ControlFlow::Break(refusal) => return Ok(Some(refusal)),
    };
    match clamp_hold(ctx, &client, decision, cap).await {
        // A review that settled before the clamp held needs no resume note.
        Ok(Hold::Settled) => return end_clamp(ctx, agent, from, cap).await.map(|()| None),
        Ok(Hold::Holds) => {}
        Ok(Hold::Drifted(read)) => return Ok(Some(drifted_clamp(agent, clamp, &read))),
        Err(err) => return clamp_refused(agent, clamp, err),
    }
    if need_resume {
        let resumed = resume_clamped(ctx, &client, decision, clamp, &stage).await?;
        if let ControlFlow::Break(end) = resumed {
            return Ok(end);
        }
    }
    let mut store = ctx.store.lock().await;
    store.record_delegated(agent, parent, decision.model, Some(cap))?;
    store.kv_delete(&clamp_key(agent))?;
    store.kv_delete(&clamp_task_key(agent))?;
    let round = clamp.round;
    tracing::info!(%agent, %from, to = %cap, need_resume, round, "clamped over-cap reviewer effort");
    Ok(None)
}

/// Save the clamp, patch the effort and interrupt the over-cap turn. Continues with whether
/// a resume note is due; breaks with how the reviewer ends: a refusal, or none once it ended.
async fn stop_over_cap_turn(
    ctx: &DaemonContext,
    client: &AetherClient,
    decision: &Decision<'_>,
    clamp: Clamp,
) -> Result<ControlFlow<Option<String>, bool>, ArchonError> {
    let agent = decision.agent;
    assert!(clamp.from > clamp.cap, "only an over-cap effort is clamped");
    if clamp.step == ClampStep::ReplayResume {
        return Ok(ControlFlow::Continue(true));
    }
    let key = clamp_key(agent);
    {
        let mut store = ctx.store.lock().await;
        store.kv_set(&clamp_task_key(agent), decision.task.as_str())?;
        store.kv_set(&key, &clamp.saved(false))?;
    }
    let was_running = match patch_and_interrupt(client, agent, clamp.from, clamp.cap).await {
        Ok(Some(was_running)) => was_running,
        Ok(None) => {
            return refused_as_ended(ctx, agent, clamp)
                .await
                .map(ControlFlow::Break);
        }
        Err(err) => return clamp_refused(agent, clamp, err).map(ControlFlow::Break),
    };
    if !was_running && clamp.step == ClampStep::ReplayPatch {
        // An earlier interrupt may have stopped the turn: whether one is owed is unknown (CR-31).
        let why = "no turn was running to resume after its replayed interrupt";
        return Ok(ControlFlow::Break(Some(drifted_clamp(agent, clamp, why))));
    }
    if was_running {
        ctx.store.lock().await.kv_set(&key, &clamp.saved(true))?;
    }
    assert!(was_running || clamp.step == ClampStep::Initial);
    Ok(ControlFlow::Continue(was_running))
}

/// The stage checks of a clamped reviewer, held to the stage run bound to its lead, resolved
/// once and pinned for every check. Continues with that stage run; breaks with a refusal.
async fn clamp_stage_checks(
    ctx: &DaemonContext,
    decision: &Decision<'_>,
    clamp: Clamp,
) -> ControlFlow<String, StageRunId> {
    let Decision {
        agent,
        parent,
        item,
        model,
        aliases,
        held,
        ..
    } = *decision;
    assert!(clamp.from > clamp.cap, "only an over-cap effort is clamped");
    let stage = match contract_reviewers::clamp_stage(ctx, parent, item).await {
        Ok(stage) => stage,
        Err(err) => return ControlFlow::Break(unchecked_clamp(clamp.from, clamp.cap, &err)),
    };
    let read = StageRead::Pinned(&stage);
    match stage_child_violation(ctx, (agent, parent), (model, aliases), held, read).await {
        Ok(None) => ControlFlow::Continue(stage),
        Ok(Some(refusal)) => ControlFlow::Break(refusal),
        Err(err) => ControlFlow::Break(unchecked_clamp(clamp.from, clamp.cap, &err)),
    }
}

/// Send the resume note once every check holds again right before it, then read the reviewer
/// again: the resumed turn must run at the cap, on its task.
async fn resume_clamped(
    ctx: &DaemonContext,
    client: &AetherClient,
    decision: &Decision<'_>,
    clamp: Clamp,
    pinned: &StageRunId,
) -> Result<ControlFlow<Option<String>>, ArchonError> {
    let agent = decision.agent;
    assert!(clamp.from > clamp.cap, "only an over-cap effort is clamped");
    if let ControlFlow::Break(refusal) = still_authorized(ctx, decision, clamp, pinned).await? {
        return Ok(ControlFlow::Break(Some(refusal)));
    }
    match send_clamp_resume(client, agent, clamp).await {
        Ok(true) => {}
        Ok(false) => {
            return refused_as_ended(ctx, agent, clamp)
                .await
                .map(ControlFlow::Break);
        }
        Err(err) => return clamp_refused(agent, clamp, err).map(ControlFlow::Break),
    }
    // The effort may have changed since the last read: the resumed turn must be at the cap.
    match hold_after_resume(client, decision, clamp.cap).await {
        Ok(Hold::Holds | Hold::Settled) => Ok(ControlFlow::Continue(())),
        Ok(Hold::Drifted(read)) => Ok(ControlFlow::Break(Some(drifted_clamp(agent, clamp, &read)))),
        Err(err) => clamp_refused(agent, clamp, err).map(ControlFlow::Break),
    }
}

/// Whether the policy and every pinned stage check still allow the clamp right before its
/// resume note, on the stage run the first checks pinned (CR-27). Breaks with a refusal.
async fn still_authorized(
    ctx: &DaemonContext,
    decision: &Decision<'_>,
    clamp: Clamp,
    pinned: &StageRunId,
) -> Result<ControlFlow<String>, ArchonError> {
    let (from, cap) = (clamp.from, clamp.cap);
    assert!(from > cap, "only an over-cap effort is clamped");
    let (policy, unnarrowed) = item_policy(ctx, decision.item, decision.aliases).await?;
    let changed = match (unnarrowed, model_refusal(&policy, decision.model)) {
        (Some(err), _) => Some(err),
        (None, Some(refusal)) => Some(refusal),
        (None, None) if policy.max_effort != Some(cap) => Some(ArchonError::Policy(format!(
            "the policy cap is now {:?}",
            policy.max_effort
        ))),
        (None, None) => None,
    };
    if let Some(err) = changed {
        return Ok(ControlFlow::Break(unchecked_clamp(from, cap, &err)));
    }
    let stage = match clamp_stage_checks(ctx, decision, clamp).await {
        ControlFlow::Continue(stage) => stage,
        ControlFlow::Break(refusal) => return Ok(ControlFlow::Break(refusal)),
    };
    if stage != *pinned {
        let moved = ArchonError::Policy(format!("stage run {pinned} became {stage}"));
        return Ok(ControlFlow::Break(unchecked_clamp(from, cap, &moved)));
    }
    Ok(ControlFlow::Continue(()))
}

/// A clamp step Aether failed. A lost connection replays `agent.created`, which resumes the
/// saved clamp; any other error cancels the reviewer, as base did, so none runs above the cap.
fn clamp_refused(
    agent: &AetherAgentId,
    clamp: Clamp,
    err: ArchonError,
) -> Result<Option<String>, ArchonError> {
    let Clamp { from, cap, .. } = clamp;
    assert!(from > cap, "only an over-cap effort is clamped");
    if matches!(err, ArchonError::Unavailable(_) | ArchonError::Io { .. }) {
        return Err(err);
    }
    tracing::warn!(%agent, %from, %cap, %err, "effort clamp failed; cancelling the reviewer");
    Ok(Some(format!(
        "reviewer effort {from} is above the policy cap {cap} and could not be clamped: {err}"
    )))
}

/// A clamp step Aether refused as for an ended agent: the clamp ends only if Aether shows
/// the agent stopped, else the refusal was no end and the reviewer is cancelled, as on base.
async fn refused_as_ended(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    clamp: Clamp,
) -> Result<Option<String>, ArchonError> {
    let Clamp { from, cap, .. } = clamp;
    assert!(from > cap, "only an over-cap effort is clamped");
    let stopped = match ctx.backend.is_stopped(agent).await {
        Ok(stopped) => stopped,
        Err(err) => return clamp_refused(agent, clamp, err),
    };
    if stopped {
        return end_clamp(ctx, agent, from, cap).await.map(|()| None);
    }
    let why = ArchonError::InvalidTransition("refused as ended, yet Aether shows it live".into());
    clamp_refused(agent, clamp, why)
}

/// The refusal of a reviewer whose clamp no longer holds after its patch: Aether shows it at
/// an effort other than `clamp.cap`, or its task changed while the clamp read it (`read`).
fn drifted_clamp(agent: &AetherAgentId, clamp: Clamp, read: &str) -> String {
    let Clamp { from, cap, .. } = clamp;
    assert!(from > cap, "only an over-cap effort is clamped");
    assert!(!read.is_empty(), "a drift says what was read");
    tracing::warn!(%agent, %from, %cap, read, "clamped effort changed; cancelling the reviewer");
    format!("reviewer effort {from} is above the policy cap {cap}, and after its clamp {read}")
}

/// Whether an effort clamp holds once its patch and interrupt are done.
#[derive(Debug, PartialEq)]
enum Hold {
    /// The review ended, or its task already holds a result at the cap: nothing to resume.
    Settled,
    /// The reviewer is live at the cap.
    Holds,
    /// The reviewer is live at another effort, or one Archon cannot read, or its task changed
    /// between two reads: what was read.
    Drifted(String),
}

/// Whether `agent`'s clamp holds right before its resume note: Aether shows the decision's
/// reviewer at `cap` on its task, owned and still open, on reads before and after that task.
async fn clamp_hold(
    ctx: &DaemonContext,
    client: &AetherClient,
    decision: &Decision<'_>,
    cap: Effort,
) -> Result<Hold, ArchonError> {
    let (agent, task) = (decision.agent, decision.task);
    if ctx.backend.is_stopped(agent).await? {
        return Ok(Hold::Settled);
    }
    let Some(first) = live_agent(client, agent).await? else {
        return Ok(Hold::Settled);
    };
    if let Hold::Drifted(read) = reviewer_hold(decision, &first, cap) {
        return Ok(Hold::Drifted(read));
    }
    let held_task = match client.get_task(task).await {
        Ok(held_task) => held_task,
        Err(ArchonError::NotFound(_)) => {
            return Ok(Hold::Drifted(format!("Aether no longer knows task {task}")));
        }
        Err(err) => return Err(err),
    };
    assert_eq!(
        &held_task.id, task,
        "Aether answers for the task asked about"
    );
    if held_task.owner.as_ref() != Some(agent) || first.run.as_ref() != Some(&held_task.run) {
        let (owner, run) = (&held_task.owner, &held_task.run);
        return Ok(Hold::Drifted(format!(
            "its task {task} is {owner:?}'s in {run}"
        )));
    }
    let settled = archon_aether::backend::task_outcome(&held_task).is_some();
    let Some(last) = live_agent(client, agent).await? else {
        return Ok(Hold::Settled);
    };
    if let Hold::Drifted(read) = reviewer_hold(decision, &last, cap) {
        return Ok(Hold::Drifted(read));
    }
    Ok(if settled { Hold::Settled } else { Hold::Holds })
}

/// `agent` as Aether holds it now; `None` once it ended.
async fn live_agent(
    client: &AetherClient,
    agent: &AetherAgentId,
) -> Result<Option<archon_aether::wire::Agent>, ArchonError> {
    let held = match client.get_agent(agent).await {
        Ok(held) => held,
        Err(ArchonError::NotFound(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    assert_eq!(&held.id, agent, "Aether answers for the agent asked about");
    Ok(Some(held))
}

/// Whether the reviewer, read again after its resume note, is still the decision's at `cap`.
/// An ended reviewer is `Settled`.
async fn hold_after_resume(
    client: &AetherClient,
    decision: &Decision<'_>,
    cap: Effort,
) -> Result<Hold, ArchonError> {
    let Some(held) = live_agent(client, decision.agent).await? else {
        return Ok(Hold::Settled);
    };
    Ok(reviewer_hold(decision, &held, cap))
}

/// `Holds` when the decision's own read shows the reviewer it judged: that agent, on its model
/// and under its parent (CR-24). Anything else is `Drifted`.
fn raw_hold(decision: &Decision<'_>) -> Hold {
    let held = decision.held;
    assert!(held.is_object(), "Aether returns an agent object");
    let read = |field: &str| held.get(field).cloned().unwrap_or(Value::Null);
    let model = serde_json::from_value::<ModelRef>(read("model")).ok();
    let model = model.map(|model| decision.aliases.get(&model).cloned().unwrap_or(model));
    let parent = read("parent");
    if read("id") != decision.agent.as_str() || parent != decision.parent.as_str() {
        return Hold::Drifted(format!(
            "its own read shows parent {parent}, not {}",
            decision.parent
        ));
    }
    if model.as_ref() != Some(decision.model) {
        return Hold::Drifted(format!(
            "its own read shows model {model:?}, not {}",
            decision.model
        ));
    }
    Hold::Holds
}

/// `Holds` when Aether shows (`read`) the reviewer the decision judged: live, on its model and
/// task, under its parent, in the reviewer role, at `cap`. Anything else is `Drifted`.
fn reviewer_hold(decision: &Decision<'_>, read: &archon_aether::wire::Agent, cap: Effort) -> Hold {
    assert_eq!(
        &read.id, decision.agent,
        "the reviewer the clamp decided on"
    );
    if !archon_aether::backend::agent_is_live(read) {
        let state = archon_aether::backend::agent_state(read);
        return Hold::Drifted(format!("Aether shows it {state}, not live (CR-37)"));
    }
    if read.current_task.as_ref() != Some(decision.task) {
        let now = &read.current_task;
        return Hold::Drifted(format!("it is on task {now:?}, not {}", decision.task));
    }
    let model = decision.aliases.get(&read.model).unwrap_or(&read.model);
    if model != decision.model {
        return Hold::Drifted(format!("it runs on {model}, not {}", decision.model));
    }
    if read.parent.as_ref() != Some(decision.parent) {
        let parent = &read.parent;
        return Hold::Drifted(format!("its parent is {parent:?}, not {}", decision.parent));
    }
    if !read.role.eq_ignore_ascii_case(REVIEWER_ROLE) {
        return Hold::Drifted(format!("its role is {:?}, not a reviewer", read.role));
    }
    let effort = read.config.effort.as_deref();
    if effort.and_then(|raw| Effort::from_str(raw).ok()) != Some(cap) {
        return Hold::Drifted(format!("Aether shows effort {effort:?}, not {cap}"));
    }
    Hold::Holds
}

/// The reviewer settled before its clamp took hold: nothing is left to clamp. Its review
/// is read as base read one that settled before the watchdog cancelled it.
async fn end_clamp(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    from: Effort,
    cap: Effort,
) -> Result<(), ArchonError> {
    assert!(from > cap, "only an over-cap effort is clamped");
    let mut store = ctx.store.lock().await;
    store.kv_delete(&clamp_key(agent))?;
    store.kv_delete(&clamp_task_key(agent))?;
    assert!(
        pending_clamp(&store, agent)?.is_none(),
        "the clamp is settled"
    );
    tracing::warn!(%agent, %from, %cap, "reviewer settled before its effort clamp held");
    Ok(())
}

fn agent_ended(err: &ArchonError) -> bool {
    matches!(
        err,
        ArchonError::NotFound(_) | ArchonError::InvalidTransition(_)
    )
}

/// Patch `agent`'s effort to `cap` and interrupt any running turn. Returns `Ok(None)`
/// if the agent already ended, or `Ok(Some(was_running))`.
async fn patch_and_interrupt(
    client: &AetherClient,
    agent: &AetherAgentId,
    from: Effort,
    cap: Effort,
) -> Result<Option<bool>, ArchonError> {
    assert!(from > cap, "a clamped effort exceeded the policy cap");
    let patch = AgentPatch {
        effort: Some(cap),
        ..Default::default()
    };
    match client.update_agent(agent, patch).await {
        Ok(_) => {}
        Err(err) if agent_ended(&err) => {
            tracing::info!(%agent, %from, to = %cap, "reviewer ended before effort clamp applied");
            return Ok(None);
        }
        Err(err) => return Err(err),
    }
    match client.interrupt(agent).await {
        Ok(was_running) => Ok(Some(was_running)),
        Err(err) if agent_ended(&err) => {
            tracing::info!(%agent, %from, to = %cap, "reviewer ended before effort clamp interrupt");
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// Send the resume note after interrupting a clamped reviewer, keyed by its round so a
/// later interrupt is resumed anew. Returns `Ok(false)` if the agent already ended.
async fn send_clamp_resume(
    client: &AetherClient,
    agent: &AetherAgentId,
    clamp: Clamp,
) -> Result<bool, ArchonError> {
    let Clamp {
        from, cap, round, ..
    } = clamp;
    assert!(from > cap, "a clamped effort exceeded the policy cap");
    let note = format!(
        "Policy effort cap applied: effort clamped from {from} to {cap}. Continue your review."
    );
    // Round 0 keeps the unnumbered key of a clamp saved before rounds were numbered.
    let key = match round {
        0 => format!("archon:effort-clamp:{agent}"),
        round => format!("archon:effort-clamp:{agent}:{round}"),
    };
    let payload = serde_json::json!({ "note": note });
    match client.trigger(agent, payload, &key).await {
        Ok(()) => Ok(true),
        Err(err) if agent_ended(&err) => {
            tracing::info!(%agent, %from, to = %cap, "reviewer ended before effort clamp resume note");
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

/// `named` under the ids the catalog gives them, as the child's model is read:
/// a contract issued before aliases were resolved may name one.
fn canonical_reviewers(mut named: Vec<ModelChoice>, aliases: &Aliases) -> Vec<ModelChoice> {
    assert!(
        !named.is_empty(),
        "a contract that names reviewers names one"
    );
    let count = named.len();
    for choice in &mut named {
        if let Some(canonical) = aliases.get(&choice.model) {
            choice.model = canonical.clone();
        }
    }
    assert_eq!(named.len(), count, "each reviewer keeps its place");
    named
}

/// Why a reviewer child breaks the plan's reviewers under the effort rule
/// its lead was `issued`: under floors it runs on no model the plan names,
/// or below that model's effort. Under the rubric, or a rule nothing
/// recorded, only the model is held; the lead sizes the effort, the model
/// policy's `max_effort` alone bounding it. Any other role is not held.
fn reviewer_refusal(
    named: &[ModelChoice],
    model: &ModelRef,
    held: &Value,
    issued: Option<EffortContract>,
) -> Option<String> {
    let role = held.get("role").and_then(Value::as_str).unwrap_or_default();
    if !role.eq_ignore_ascii_case("reviewer") {
        return None;
    }
    if issued == Some(EffortContract::Floor) {
        return floored_reviewer_refusal(named, model, held);
    }
    if named.iter().any(|c| c.model == *model) {
        return None;
    }
    let listed: Vec<String> = named
        .iter()
        .map(|c| format!("{} (default effort {})", c.model, c.effort))
        .collect();
    Some(format!(
        "reviewer on {model} breaks the item's reviewer plan; reviewers run on: {}; \
         delegate it again on one of them",
        listed.join(", ")
    ))
}

/// 1.4.12's rule: a reviewer runs on a planned model at that model's effort or
/// higher; one whose effort cannot be read cannot be compared, so it is refused.
fn floored_reviewer_refusal(
    named: &[ModelChoice],
    model: &ModelRef,
    held: &Value,
) -> Option<String> {
    let effort = match child_effort(held) {
        ChildEffort::Known(effort) => effort,
        ChildEffort::Unknown => {
            return Some(
                "reviewer effort is missing; cannot compare with its reviewer plan".into(),
            );
        }
        ChildEffort::Unrecognised(raw) => {
            return Some(format!(
                "reviewer effort {raw:?} cannot be compared with its reviewer plan"
            ));
        }
    };
    let on_model: Vec<&ModelChoice> = named.iter().filter(|c| c.model == *model).collect();
    if on_model.iter().any(|c| effort >= c.effort) {
        return None;
    }
    let listed: Vec<String> = named
        .iter()
        .map(|c| format!("{} at effort {} or higher", c.model, c.effort))
        .collect();
    let why = match on_model.is_empty() {
        true => format!("reviewer on {model} breaks the item's reviewer plan"),
        false => {
            format!("reviewer on {model} at effort {effort} is below the item's reviewer plan")
        }
    };
    Some(format!(
        "{why}; reviewers run on: {}; delegate it again at the planned effort or higher",
        listed.join(", ")
    ))
}

/// Global policy narrowed by the item's repository, as for its stages, with the error that
/// left it unnarrowed when the repository's config is unreadable.
async fn item_policy(
    ctx: &DaemonContext,
    item: &QueueItemId,
    aliases: &Aliases,
) -> Result<(ModelPolicy, Option<ArchonError>), ArchonError> {
    let repo = {
        let store = ctx.store.lock().await;
        match store.item(item)?.repo {
            Some(id) => Some(store.repo(&RepoRef(id.as_str().to_owned()))?),
            None => None,
        }
    };
    let global = ctx.config.models.policy().canonicalized(aliases);
    let Some(repo) = repo else {
        return Ok((global, None));
    };
    match RepoConfig::load(&repo.path) {
        Ok(config) => {
            let overlay = config.models.policy_overlay().canonicalized(aliases);
            Ok((global.narrowed_by(&overlay), None))
        }
        // The dispatcher refuses such a repo's new work; keep watching without its
        // narrowing rather than stop watching, but never clamp on it (CR-28).
        Err(error) => {
            tracing::warn!(repo = %repo.name, %error, "repo config unreadable; its policy is not applied");
            Ok((global, Some(error)))
        }
    }
}

/// Why an orchestrator's helper may not run: its scope leads into a repository
/// or worktree, or it breaks the policy as the repositories it reads narrow it.
async fn helper_violation(
    ctx: &DaemonContext,
    (model, aliases): (&ModelRef, &Aliases),
    held: Option<&Value>,
) -> Result<Option<String>, ArchonError> {
    let roots = held.map(scope_roots).unwrap_or_default();
    let reach = mirror_reach(ctx, roots.clone()).await?;
    let policy = mirror::helper_policy(ctx, &reach, aliases).await?;
    let refusal = match held {
        Some(held) => policy_refusal(&policy, model, held),
        None => model_refusal(&policy, model),
    };
    if let Some(refusal) = refusal {
        return Ok(Some(format!(
            "{refusal}. A helper follows the policy of each repository whose mirror its \
             workspace holds, here {}; `workspace_root` of one mirror, or of `scratch`, \
             narrows that",
            reach.describe()
        )));
    }
    placed_in_a_repository(ctx, roots).await
}

/// Which mirrors the scope `roots` read. No root (the agent is gone, or
/// Aether names none) reads every mirror, as far as Archon can tell.
async fn mirror_reach(ctx: &DaemonContext, roots: Vec<PathBuf>) -> Result<Reach, ArchonError> {
    let workspace = ctx.paths.orchestrator_workspace.clone();
    let git_dirs = mirror::git_dirs_root(&ctx.paths.data_dir);
    tokio::task::spawn_blocking(move || mirror::reach(&workspace, &git_dirs, &roots))
        .await
        .map_err(|e| ArchonError::io("the mirror reach check", std::io::Error::other(e)))
}

/// Why the child's model or effort breaks `policy`, if either does.
fn policy_refusal(policy: &ModelPolicy, model: &ModelRef, held: &Value) -> Option<ArchonError> {
    let Some(cap) = policy.max_effort else {
        return model_refusal(policy, model);
    };
    let effort = match child_effort(held) {
        ChildEffort::Known(effort) => effort,
        ChildEffort::Unknown => return model_refusal(policy, model),
        // A cap the effort cannot be compared with is not met.
        ChildEffort::Unrecognised(raw) => {
            let refusal = ArchonError::Policy(format!(
                "effort {raw:?} is not one Archon can compare with the configured maximum {cap}"
            ));
            return model_refusal(policy, model).or(Some(refusal));
        }
    };
    let choice = ModelChoice {
        model: model.clone(),
        effort,
        tier: None,
    };
    policy.check(&choice).err()
}

fn model_refusal(policy: &ModelPolicy, model: &ModelRef) -> Option<ArchonError> {
    if policy.permits_model(model) {
        return None;
    }
    Some(ArchonError::Policy(format!(
        "model {model} is not allowed; allowed: {}",
        policy.describe_allowed()
    )))
}

/// What the child's config says about its effort.
#[derive(Debug, PartialEq)]
enum ChildEffort {
    Known(Effort),
    /// No effort in its config: only its model is checked.
    Unknown,
    Unrecognised(String),
}

/// How many times a `get_agent` reply that is no object is read before the child is refused.
const MALFORMED_READS: u32 = 3;
const MALFORMED_RETRY: std::time::Duration = std::time::Duration::from_millis(200);

/// The agent as Aether holds it, as `held_by_aether` read it.
#[derive(Debug)]
enum Held {
    /// Aether's agent object.
    Agent(Value),
    /// Gone already (it ended, or this is a replay after it was reaped): only its model is checked.
    Gone,
    /// Every bounded read answered with no agent object: the refusal that cancels the child.
    Malformed(String),
}

/// The agent as Aether holds it. A reply that is no object is read again, a few
/// times, then refuses the child: its check is never skipped.
async fn held_by_aether(ctx: &DaemonContext, agent: &AetherAgentId) -> Result<Held, ArchonError> {
    let client = ctx.aether.client()?;
    let mut attempt = 1;
    loop {
        let command = Command::GetAgent { id: agent.clone() };
        let held = match client.request(command, "agent").await {
            Ok(held) => held,
            Err(ArchonError::NotFound(why)) => {
                tracing::info!(%agent, %why, "child gone before Aether was asked about it; checking its model only");
                return Ok(Held::Gone);
            }
            Err(error) => return Err(error),
        };
        if held.is_object() {
            return Ok(Held::Agent(held));
        }
        tracing::warn!(%agent, attempt, %held, "Aether's agent reply is not an object");
        if attempt == MALFORMED_READS {
            return Ok(Held::Malformed(format!(
                "Aether's agent reply for {agent} is not an object after {attempt} reads: {held}"
            )));
        }
        tokio::time::sleep(MALFORMED_RETRY * attempt).await;
        attempt += 1;
        assert!(attempt <= MALFORMED_READS, "reads are bounded");
    }
}

fn child_effort(held: &Value) -> ChildEffort {
    let Some(raw) = held.pointer("/config/effort").and_then(Value::as_str) else {
        return ChildEffort::Unknown;
    };
    match Effort::from_str(raw) {
        Ok(effort) => ChildEffort::Known(effort),
        Err(_) => ChildEffort::Unrecognised(raw.to_owned()),
    }
}

/// The refusal of an orchestrator's helper (§4.4) whose workspace or allowed
/// paths lead into a repository or worktree: about its place, not its model.
/// Its mirrors are inside the orchestrator's workspace, which is its.
async fn placed_in_a_repository(
    ctx: &DaemonContext,
    roots: Vec<PathBuf>,
) -> Result<Option<String>, ArchonError> {
    if roots.is_empty() {
        return Ok(None);
    }
    let mut closed = vec![(
        "the items' worktrees".to_owned(),
        ctx.paths.worktrees.clone(),
    )];
    for repo in ctx.store.lock().await.repos()? {
        closed.push((format!("repository `{}`", repo.name), repo.path));
    }
    let own = ctx.paths.orchestrator_workspace.clone();
    let found = tokio::task::spawn_blocking(move || closed_place_holding(&roots, &own, &closed))
        .await
        .map_err(|e| ArchonError::io("the workspace check", std::io::Error::other(e)))?;
    Ok(found.map(|(root, place)| {
        format!(
            "it was given {}, which is inside {place}; only a queued item's agents work \
             there. A helper reads a repository in its mirror under `repos/`",
            root.display()
        )
    }))
}

/// Every directory the agent's scope lets its tools act in.
fn scope_roots(held: &Value) -> Vec<PathBuf> {
    let path = |value: &Value| value.as_str().map(PathBuf::from);
    let root = held.pointer("/scope/workspace_root").and_then(path);
    let allowed = held.pointer("/scope/allowed_paths");
    let allowed = allowed.and_then(Value::as_array).into_iter().flatten();
    root.into_iter().chain(allowed.filter_map(path)).collect()
}

/// The first of `roots` that leads into a `closed` place, with its name. Links
/// are followed; what stays inside `own`, the orchestrator's workspace, is its.
fn closed_place_holding(
    roots: &[PathBuf],
    own: &Path,
    closed: &[(String, PathBuf)],
) -> Option<(PathBuf, String)> {
    // A path that does not exist leads nowhere else: compared as written.
    let resolved = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let own = resolved(own);
    let closed: Vec<(&String, PathBuf)> = closed.iter().map(|(n, p)| (n, resolved(p))).collect();
    for root in roots {
        assert!(root.is_absolute(), "Aether scopes are absolute: {root:?}");
        let at = resolved(root);
        if at.starts_with(&own) {
            continue;
        }
        if let Some((name, _)) = closed.iter().find(|(_, place)| at.starts_with(place)) {
            return Some((root.clone(), (*name).clone()));
        }
    }
    None
}

async fn cancel_child(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    model: &ModelRef,
    item: Option<QueueItemId>,
    refusal: &str,
) -> Result<(), ArchonError> {
    let client = ctx.aether.client()?;
    match client
        .cancel(agent, &format!("archon policy: {refusal}"))
        .await
    {
        Ok(()) | Err(ArchonError::NotFound(_) | ArchonError::InvalidTransition(_)) => {}
        Err(error) => return Err(error),
    }
    let text = format!("Cancelled agent {agent}: {refusal}");
    feed::notify(ctx, NotificationKind::Blocker, text, item, None).await?;
    let violation = TriggerEvent::PolicyViolation {
        agent: agent.to_string(),
        model: model.to_string(),
        action: "cancelled".into(),
    };
    triggers::push(ctx, violation).await?;
    // Still Archon's (`adopt`): its spend so far, and its subtree's, counts.
    let mut store = ctx.store.lock().await;
    store.kv_set(&cancelled_key(agent), "1")?;
    store.kv_delete(&clamp_key(agent))?;
    store.kv_delete(&clamp_task_key(agent))?;
    store.kv_delete(&unchecked_key(agent))
}

/// Forget watched children whose events can no longer arrive: those of an
/// item that finished before `cutoff`, and the orchestrator's once Aether
/// reported them ended before `cutoff`. A child's entry attributes its
/// spend and questions and lets its own children be checked, so it is kept
/// through the retention window. Returns how many were forgotten.
pub(crate) async fn prune_children(
    ctx: &DaemonContext,
    now: Timestamp,
    cutoff: Timestamp,
) -> Result<usize, ArchonError> {
    assert!(cutoff <= now, "the cutoff lies in the past");
    let mut checks_left = MAX_LIVENESS_CHECKS;
    let mut pruned = 0;
    for (agent, item) in watched_children(ctx).await? {
        let done = match &item {
            Some(item) => item_finished_before(ctx, item, cutoff).await?,
            None => ended_before(ctx, &agent, now, cutoff, &mut checks_left).await?,
        };
        if done {
            forget_child(ctx, &agent).await?;
            pruned += 1;
        }
    }
    Ok(pruned)
}

async fn watched_children(
    ctx: &DaemonContext,
) -> Result<Vec<(AetherAgentId, Option<QueueItemId>)>, ArchonError> {
    let store = ctx.store.lock().await;
    let mut children = Vec::new();
    for (key, raw) in store.kv_prefix(CHILD_KEY_PREFIX)? {
        let id = key
            .strip_prefix(CHILD_KEY_PREFIX)
            .expect("ranged by prefix");
        let agent = AetherAgentId::parse(id)
            .map_err(|e| ArchonError::Corrupt(format!("kv key {key}: {e}")))?;
        let item = serde_json::from_str(&raw)
            .map_err(|e| ArchonError::Corrupt(format!("kv {key} = {raw:?}: {e}")))?;
        children.push((agent, item));
    }
    Ok(children)
}

/// The item finished before `cutoff`, or no longer exists.
async fn item_finished_before(
    ctx: &DaemonContext,
    item: &QueueItemId,
    cutoff: Timestamp,
) -> Result<bool, ArchonError> {
    match ctx.store.lock().await.item(item) {
        Ok(found) => Ok(found.state.is_terminal() && found.updated_at < cutoff),
        Err(ArchonError::NotFound(_)) => Ok(true),
        Err(error) => Err(error),
    }
}

/// Whether Aether reported the orchestrator's child ended before `cutoff`.
/// The first pass to find it ended records `now`; an unanswered question
/// is asked again by a later pass.
async fn ended_before(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    now: Timestamp,
    cutoff: Timestamp,
    checks_left: &mut usize,
) -> Result<bool, ArchonError> {
    let key = ended_key(agent);
    if let Some(raw) = ctx.store.lock().await.kv_get(&key)? {
        let ended: Timestamp = raw
            .parse()
            .map_err(|e| ArchonError::Corrupt(format!("kv {key} = {raw:?}: {e}")))?;
        return Ok(ended < cutoff);
    }
    if *checks_left == 0 {
        return Ok(false);
    }
    *checks_left -= 1;
    match ctx.backend.is_live(agent).await {
        Ok(true) => {}
        Ok(false) => ctx.store.lock().await.kv_set(&key, &now.to_rfc3339())?,
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            tracing::info!(%agent, %error, "cannot ask Aether about a watched child; asking next pass");
            *checks_left = 0;
        }
    }
    Ok(false)
}

async fn forget_child(ctx: &DaemonContext, agent: &AetherAgentId) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    store.kv_delete(&child_key(agent))?;
    store.kv_delete(&unchecked_key(agent))?;
    store.kv_delete(&cancelled_key(agent))?;
    store.kv_delete(&clamp_key(agent))?;
    store.kv_delete(&clamp_task_key(agent))?;
    store.kv_delete(&depth_key(agent))?;
    store.kv_delete(&ended_key(agent))
}

/// Forget stage agents recorded at `agent.created` whose item finished
/// before `cutoff`. A recorded stage agent is also found through its stage
/// run, so the entry only matters while the item's events may still arrive.
/// Returns how many were forgotten.
pub(crate) async fn prune_stage_agents(
    ctx: &DaemonContext,
    cutoff: Timestamp,
) -> Result<usize, ArchonError> {
    let entries = ctx.store.lock().await.kv_prefix(STAGE_AGENT_KEY_PREFIX)?;
    let mut pruned = 0;
    for (key, raw) in entries {
        let id = key
            .strip_prefix(STAGE_AGENT_KEY_PREFIX)
            .expect("ranged by prefix");
        AetherAgentId::parse(id).map_err(|e| ArchonError::Corrupt(format!("kv key {key}: {e}")))?;
        let item = QueueItemId::parse(&raw)
            .map_err(|e| ArchonError::Corrupt(format!("kv {key} = {raw:?}: {e}")))?;
        if item_finished_before(ctx, &item, cutoff).await? {
            ctx.store.lock().await.kv_delete(&key)?;
            pruned += 1;
        }
    }
    Ok(pruned)
}

#[cfg(test)]
mod reviewer_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn named_reviewers_are_held_to_their_model_and_at_least_their_effort() {
        let model: ModelRef = "claude-code/claude-haiku-5-5".parse().unwrap();
        let named = [ModelChoice {
            model: model.clone(),
            effort: Effort::Medium,
            tier: None,
        }];
        let reviewer = |effort| json!({"role": "reviewer", "config": {"effort": effort}});
        let refusal = |model: &ModelRef, held: &Value| {
            reviewer_refusal(&named, model, held, Some(EffortContract::Floor))
        };
        assert!(refusal(&model, &reviewer("medium")).is_none());
        assert!(refusal(&model, &reviewer("high")).is_none());
        assert!(refusal(&model, &reviewer("max")).is_none());
        let below = refusal(&model, &reviewer("low")).expect("below the floor");
        assert!(
            below.contains("at effort low is below the item's reviewer plan")
                && below.contains("at effort medium or higher"),
            "{below}"
        );
        assert!(refusal(&model, &reviewer("invalid")).is_some());
        assert!(refusal(&model, &json!({"role":"reviewer"})).is_some());
        let other = "codex/gpt-6-luna".parse().unwrap();
        assert!(refusal(&other, &reviewer("low")).is_some());
        for role in ["worker", "preview-builder", "review-assistant"] {
            assert!(refusal(&other, &json!({"role":role})).is_none());
        }
    }

    /// `"<stage>.review": []` parses; as in 1.4.12 a reviewer under it is
    /// refused, never a panic, whichever effort rule applies.
    #[test]
    fn an_empty_reviewer_plan_refuses_its_reviewers_without_panicking() {
        let model: ModelRef = "claude-code/claude-haiku-5-5".parse().unwrap();
        let reviewer = json!({"role": "reviewer", "config": {"effort": "high"}});
        for issued in [
            None,
            Some(EffortContract::Floor),
            Some(EffortContract::Rubric),
        ] {
            let refusal = reviewer_refusal(&[], &model, &reviewer, issued).expect("no plan");
            assert!(
                refusal.contains("breaks the item's reviewer plan"),
                "{refusal}"
            );
        }
        assert!(reviewer_refusal(&[], &model, &json!({"role": "worker"}), None).is_none());
    }

    /// `[models] effort_sizing` lets the lead size a reviewer's effort: only
    /// its model is held to the plan.
    #[test]
    fn sized_reviewers_are_held_to_their_model_at_any_effort() {
        let model: ModelRef = "claude-code/claude-haiku-5-5".parse().unwrap();
        let named = [ModelChoice {
            model: model.clone(),
            effort: Effort::Medium,
            tier: None,
        }];
        let reviewer = |effort| json!({"role": "reviewer", "config": {"effort": effort}});
        // A lead issued no recorded rule is held to no stricter one than the rubric.
        for issued in [Some(EffortContract::Rubric), None] {
            let refusal =
                |model: &ModelRef, held: &Value| reviewer_refusal(&named, model, held, issued);
            for effort in ["low", "medium", "high", "x_high", "max"] {
                assert!(
                    refusal(&model, &reviewer(effort)).is_none(),
                    "a {effort} reviewer on the plan's model runs under {issued:?}"
                );
            }
            assert!(refusal(&model, &json!({"role":"reviewer"})).is_none());
            let other = "codex/gpt-6-luna".parse().unwrap();
            let off_plan = refusal(&other, &reviewer("high")).expect("off the plan");
            assert!(
                off_plan.contains("reviewer on codex/gpt-6-luna breaks the item's reviewer plan")
                    && off_plan.contains("claude-code/claude-haiku-5-5 (default effort medium)"),
                "{off_plan}"
            );
            for role in ["worker", "preview-builder", "review-assistant"] {
                assert!(refusal(&other, &json!({"role":role})).is_none());
            }
        }
    }

    #[test]
    fn over_cap_reviewer_is_clamped_while_workers_and_denied_models_stay_refused() {
        let allowed: ModelRef = "codex/gpt-6-luna".parse().unwrap();
        let denied: ModelRef = "codex/denied".parse().unwrap();
        let policy =
            ModelPolicy::from_lists(&[], std::slice::from_ref(&denied), Some(Effort::High));
        let mut rev = json!({"role": "reviewer", "config": {"effort": "x_high"}});
        assert_eq!(
            check_or_clamp_reviewer(&policy, &allowed, &mut rev).unwrap(),
            Some((Effort::XHigh, Effort::High))
        );
        assert_eq!(rev["config"]["effort"], "high");
        let mut at_cap = json!({"role": "reviewer", "config": {"effort": "high"}});
        assert_eq!(
            check_or_clamp_reviewer(&policy, &allowed, &mut at_cap).unwrap(),
            None
        );
        let mut worker = json!({"role": "worker", "config": {"effort": "max"}});
        assert!(check_or_clamp_reviewer(&policy, &allowed, &mut worker).is_err());
        let mut bad_model = json!({"role": "reviewer", "config": {"effort": "max"}});
        assert!(check_or_clamp_reviewer(&policy, &denied, &mut bad_model).is_err());
        let mut bad_effort = json!({"role": "reviewer", "config": {"effort": "bogus"}});
        assert!(check_or_clamp_reviewer(&policy, &allowed, &mut bad_effort).is_err());
    }

    fn saved(from: Effort, cap: Effort, resume_only: bool, round: u32) -> Option<PendingClamp> {
        Some(PendingClamp {
            from,
            cap,
            resume_only,
            round,
        })
    }

    fn planned(
        from: Effort,
        cap: Effort,
        step: ClampStep,
        round: u32,
    ) -> Result<Option<Clamp>, String> {
        Ok(Some(Clamp {
            from,
            cap,
            step,
            round,
        }))
    }

    /// A replayed clamp runs at its own round only while the policy still clamps its saved
    /// efforts: a changed cap cancels the reviewer (CR-27, CR-30, CR-32).
    #[test]
    fn a_replayed_clamp_runs_only_under_its_saved_cap() {
        use ClampStep::{Initial, ReplayPatch, ReplayResume};
        use Effort::{High, Medium, XHigh};
        let at_cap = ChildEffort::Known(High);
        assert_eq!(
            clamp_step(Some((XHigh, High)), None, &ChildEffort::Known(XHigh)),
            planned(XHigh, High, Initial, FIRST_ROUND)
        );
        assert_eq!(clamp_step(None, None, &at_cap), Ok(None));
        let resume = saved(XHigh, High, true, 2);
        assert_eq!(
            clamp_step(Some((XHigh, High)), resume, &at_cap),
            planned(XHigh, High, ReplayResume, 2),
            "a resume answers the interrupt it was saved for"
        );
        for policy_now in [Some((XHigh, Medium)), None] {
            let refusal = clamp_step(policy_now, resume, &at_cap).unwrap_err();
            assert!(refusal.contains("policy changed"), "{refusal}");
        }
        let patch = saved(XHigh, High, false, u32::MAX);
        for live in [ChildEffort::Known(High), ChildEffort::Known(XHigh)] {
            assert_eq!(
                clamp_step(Some((XHigh, High)), patch, &live),
                planned(XHigh, High, ReplayPatch, u32::MAX),
                "a patch replay keeps its round: {live:?}"
            );
        }
    }

    /// CR-29: a replay whose live effort is not one its step left cancels the reviewer, never
    /// overwritten and resumed.
    #[test]
    fn a_replay_whose_live_effort_changed_cancels_the_reviewer() {
        use Effort::{High, Max, Medium, XHigh};
        let changed = [
            ChildEffort::Known(Max),
            ChildEffort::Known(Medium),
            ChildEffort::Unknown,
            ChildEffort::Unrecognised("bogus".into()),
        ];
        for phase in [true, false] {
            for live in changed.iter().chain([&ChildEffort::Known(XHigh)]) {
                if !phase && *live == ChildEffort::Known(XHigh) {
                    continue;
                }
                let step = clamp_step(Some((XHigh, High)), saved(XHigh, High, phase, 1), live);
                let refusal = step.unwrap_err();
                assert!(refusal.contains("came to show effort"), "{phase} {live:?}");
            }
        }
    }

    /// CR-20: a round-0 clamp keeps the three-field record of the unnumbered key it was sent
    /// with; a numbered round 0, whose key is unknown, is unreadable and cancels the reviewer.
    #[test]
    fn a_round_zero_clamp_keeps_its_record_and_key_across_retries() {
        use Effort::{High, XHigh};
        let at_cap = ChildEffort::Known(High);
        let legacy = parse_pending_clamp("x_high:high:resume").unwrap();
        assert_eq!(legacy, saved(XHigh, High, true, 0).unwrap());
        assert_eq!(legacy.encode(), "x_high:high:resume", "re-saved as it was");
        assert_eq!(
            clamp_step(Some((XHigh, High)), Some(legacy), &at_cap),
            planned(XHigh, High, ClampStep::ReplayResume, 0)
        );
        for numbered in ["x_high:high:resume:0", "x_high:high:patch:0"] {
            assert!(parse_pending_clamp(numbered).is_err(), "{numbered}");
        }
        let later = saved(XHigh, High, true, 2).unwrap();
        assert_eq!(later.encode(), "x_high:high:resume:2");
        // CR-40: a refusal saved until the cancel lands never parses as a clamp to resume.
        assert!(parse_pending_clamp(REFUSED_CLAMP).is_err());
    }

    /// CR-12: a replay judges an agent whose `config` is no object without panicking.
    #[test]
    fn judging_a_replay_replaces_a_config_that_is_no_object() {
        for config in [json!("high"), json!(["max"]), json!(7), Value::Null] {
            let mut held = json!({"role": "reviewer", "config": config});
            assert_eq!(child_effort(&held), ChildEffort::Unknown);
            judge_at(&mut held, Effort::XHigh);
            assert_eq!(child_effort(&held), ChildEffort::Known(Effort::XHigh));
        }
        let mut bare = json!({"role": "reviewer"});
        judge_at(&mut bare, Effort::Max);
        assert_eq!(bare["config"]["effort"], "max");
    }

    #[tokio::test]
    async fn patch_interrupt_and_resume_clamp_without_cancelling() {
        use archon_aether::fake::{self, FakeAether, Scripted};
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let fake = FakeAether::start(&dir.path().join("a.sock")).await.unwrap();
        let (running, ready) = (
            AetherAgentId::parse("agt_run").unwrap(),
            AetherAgentId::parse("agt_rdy").unwrap(),
        );
        let mut a_run = fake::agent(running.as_str(), None);
        a_run["config"] = json!({"effort": "x_high"});
        let mut a_rdy = fake::agent(ready.as_str(), None);
        a_rdy["config"] = json!({"effort": "x_high"});
        let agents = Arc::new(Mutex::new(vec![a_run, a_rdy]));
        let upd = Arc::clone(&agents);
        fake.set_responder(
            "update_agent",
            Arc::new(move |c| fake::update_agent(&mut upd.lock().unwrap(), c)),
        );
        fake.set_responder(
            "interrupt",
            Arc::new(move |c| {
                let was_running = c["agent"] == "agt_run";
                Scripted::reply("interrupted", json!({"was_running": was_running}))
            }),
        );
        fake.set_default("trigger", Scripted::ok());
        fake.set_default("cancel", Scripted::ok());
        let client = AetherClient::connect(&fake.endpoint()).await.unwrap();
        assert_eq!(
            patch_and_interrupt(&client, &running, Effort::XHigh, Effort::Medium)
                .await
                .unwrap(),
            Some(true)
        );
        assert!(
            send_clamp_resume(
                &client,
                &running,
                Clamp {
                    from: Effort::XHigh,
                    cap: Effort::Medium,
                    step: ClampStep::Initial,
                    round: 0
                }
            )
            .await
            .unwrap()
        );
        assert_eq!(
            patch_and_interrupt(&client, &ready, Effort::XHigh, Effort::Medium)
                .await
                .unwrap(),
            Some(false)
        );
        assert!(fake.received_named("cancel").is_empty(), "never cancelled");
        assert_eq!(fake.received_named("update_agent").len(), 2);
        assert_eq!(fake.received_named("interrupt").len(), 2);
        let triggers = fake.received_named("trigger");
        assert_eq!(triggers.len(), 1, "only the already-running turn resumes");
        assert_eq!(triggers[0]["agent"], "agt_run");
        assert_eq!(
            triggers[0]["idempotency_key"],
            "archon:effort-clamp:agt_run"
        );
        let gone = AetherAgentId::parse("agt_gone").unwrap();
        assert_eq!(
            patch_and_interrupt(&client, &gone, Effort::XHigh, Effort::Medium)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            parse_pending_clamp("x_high:medium:patch").unwrap(),
            PendingClamp {
                from: Effort::XHigh,
                cap: Effort::Medium,
                resume_only: false,
                round: 0
            }
        );
        let resume = PendingClamp {
            from: Effort::XHigh,
            cap: Effort::Medium,
            resume_only: true,
            round: 4,
        };
        assert_eq!(parse_pending_clamp(&resume.encode()).unwrap(), resume);
        for corrupt in [
            "x_high:medium",
            "x_high:medium:resume:x",
            "medium:high:patch:0",
            "x_high:medium:wait:0",
        ] {
            assert!(parse_pending_clamp(corrupt).is_err(), "{corrupt}");
        }
    }
}
