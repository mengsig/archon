//! Starting an item: pipeline, workspace, run, driver, first spawns.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use archon_core::autonomy::MergeMode;
use archon_core::catalog::{StageKind, WorkspaceMode, is_snapshot_of};
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId};
use archon_core::model::ModelPlan;
use archon_core::notify::NotificationKind;
use archon_core::pull_request::OntoPullRequest;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::repo::{Repo, ShipMode};
use archon_core::run::{PipelineRun, RunState};
use archon_pipeline::autonomy::OperatorGates;
use archon_pipeline::reviewer_plan::{PolicyReach, ReviewerCheck};
use archon_pipeline::{ApprovedProposal, PipelineSpec, RunDriver, RunVars};
use archon_queue::store::stacks::{StackFix, StackFork, StackParent};

use super::onto::ReviewedPr;
use super::restack::{Forked, MergedParent};
use super::{Cleanup, FollowUp, RunTable, finish, frozen, recover, settle};
use crate::context::DaemonContext;
use crate::knobs::{self, ItemRoute};
use crate::resolve::RepoEnv;
use crate::worktree::WorktreeManager;
use crate::worktree::shadow::Shadow;
use crate::worktree::stack;

/// How a failed removal names the worktree of an abandoned start.
const ABANDONED: &str = "of a start that was abandoned";

/// A run ready to be inserted, with its driver.
struct Prepared {
    run: PipelineRun,
    driver: RunDriver,
    base_vars: BTreeMap<String, String>,
    /// The worktree this start added; no run row names it yet.
    added: Option<AddedWorktree>,
    /// The branch this start created with it.
    created: Option<CreatedBranch>,
    /// The fork of a branch no run started on before, recorded with the run.
    fork: Option<NewFork>,
}

/// A branch this start created with its worktree, at the commit it made it
/// at or its own merges moved it to since, never one read back from the
/// branch: an abandoned start deletes it only while it is still there.
#[derive(Debug, Clone)]
struct CreatedBranch {
    name: String,
    tip: String,
}

#[derive(Clone)]
struct AddedWorktree {
    cleanup: Cleanup,
    /// The owner's retry count when this start chose the checkout.
    fresh_retries: u32,
}

/// A new branch's fork and the parents it stacks on, none included: recorded
/// only once a run starts on the branch, so a start that fails leaves none.
struct NewFork {
    record: StackFork,
    parents: Vec<StackParent>,
}

/// Where a run works.
struct Workspace {
    path: PathBuf,
    /// The directory of a team run's worktrees; `path` is its `main`.
    team_root: Option<PathBuf>,
    branch: String,
    base: String,
    added: Option<AddedWorktree>,
    created: Option<CreatedBranch>,
    fork: Option<NewFork>,
}

pub(super) async fn start_item(
    ctx: &DaemonContext,
    id: &QueueItemId,
) -> Result<FollowUp, ArchonError> {
    let catalog = crate::learned::catalog(ctx).await?;
    let Some(item) = claim_item(ctx, id).await? else {
        return Ok(FollowUp::default());
    };
    let run_id = PipelineRunId::new();
    let subject = format!("starting item {}", item.id);
    let preparing =
        super::coordination::guarded(&subject, prepare(ctx, &item, run_id.clone(), &catalog));
    let prepared = match preparing.await {
        Ok(Some(prepared)) => prepared,
        Ok(None) => return Ok(FollowUp::default()),
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            frozen::discard(&ctx.paths.data_dir, &run_id);
            return fail_unstarted(ctx, &item.id, &error.to_string()).await;
        }
    };
    let mut table = ctx.runs.lock().await;
    launch(ctx, &mut table, prepared).await
}

/// `queued → dispatching` (a direct start), or an admitted `dispatching`
/// item without a run. Anything else is not ours to start, nor a queued
/// item whose worktree gc is collecting: a later dispatch starts it.
async fn claim_item(
    ctx: &DaemonContext,
    id: &QueueItemId,
) -> Result<Option<QueueItem>, ArchonError> {
    let _table = ctx.runs.lock().await;
    let mut store = ctx.store.lock().await;
    let item = store.item(id)?;
    let owner = store.stack_fix(id)?.map(|t| t.owner);
    let collecting =
        ctx.collecting.contains(id) || owner.as_ref().is_some_and(|id| ctx.collecting.contains(id));
    match item.state {
        QueueState::Queued if collecting || held_by_stack(&store, id)?.is_some() => Ok(None),
        QueueState::Queued => {
            let item = store.transition_item(id, QueueState::Dispatching, archon_core::now())?;
            Ok(Some(item))
        }
        QueueState::Dispatching => {
            let live = store
                .runs_for_item(id)?
                .iter()
                .any(|r| !r.state.is_terminal());
            Ok((!live).then_some(item))
        }
        _ => Ok(None),
    }
}

/// Why `id` may not start now: its restack fix is still to finish, or it is
/// the fix of an item that is running, which would share its branch.
pub(crate) fn held_by_stack(
    store: &archon_queue::Store,
    id: &QueueItemId,
) -> Result<Option<String>, ArchonError> {
    if store.has_pending_stack_fix(id)? {
        return Ok(Some(format!(
            "item {id} waits for its restack fix to finish"
        )));
    }
    let Some(fix) = store.stack_fix(id)? else {
        return Ok(None);
    };
    assert_ne!(&fix.owner, id, "a fix repairs another item");
    let live = store.item(&fix.owner)?.state.is_active()
        || store
            .runs_for_item(&fix.owner)?
            .iter()
            .any(|r| !r.state.is_terminal());
    Ok(live.then(|| {
        format!(
            "restack fix {id} waits for item {} to stop running",
            fix.owner
        )
    }))
}

/// A claimed item as dispatch goes on with it, and the plan a stored catalog
/// repair replaced: dispatch's model notice still compares with that one.
struct Claimed {
    item: QueueItem,
    replaced: Option<ModelPlan>,
}

async fn repair_claimed(
    ctx: &DaemonContext,
    id: &QueueItemId,
    catalog: &archon_core::model_tier::ModelCatalog,
    env: &RepoEnv,
    spec: &PipelineSpec,
) -> Result<Option<Claimed>, ArchonError> {
    let _table = ctx.runs.lock().await;
    let mut store = ctx.store.lock().await;
    let item = store.item(id)?;
    if item.state != QueueState::Dispatching {
        return Ok(None);
    }
    if crate::learned::cached_catalog(ctx, &store)?.as_ref() != Some(catalog) {
        store.release_dispatching(id, archon_core::now())?;
        return Ok(None);
    }
    let item = without_retired_ship(&item, spec);
    match super::model_catalog::repair_item(ctx, &store, &item, catalog, env, spec) {
        Ok(mut repaired) => {
            fill_legacy_live_judge(ctx, env, catalog, spec, &mut repaired)?;
            let mut replaced = None;
            if repaired.model_plan != item.model_plan {
                repaired.updated_at = archon_core::now().max(item.updated_at);
                store.update_item(&repaired)?;
                let mut before = item.model_plan.clone();
                before.canonicalize_aliases(catalog);
                replaced = Some(before.plan().clone());
            }
            let item = repaired;
            Ok(Some(Claimed { item, replaced }))
        }
        Err(error @ ArchonError::Policy(_))
            if item
                .model_plan
                .0
                .values()
                .flatten()
                .all(|choice| catalog.check(&choice.model).is_ok()) =>
        {
            Err(error)
        }
        Err(error) if error.is_store() => Err(error),
        Err(error) => {
            tracing::info!(item = %id, %error, "item waits for a usable model");
            store.release_dispatching(id, archon_core::now())?;
            let when = archon_core::plan_origin::TierMove::Dispatch;
            if let Some(reason) = crate::dispatcher::invalid_pin(&item, catalog, when, Some(spec)) {
                let blocked =
                    QueueState::model_pin_block(&format!("{reason}; re-plan this item and retry"));
                store.transition_item(id, blocked, archon_core::now())?;
            }
            Ok(None)
        }
    }
}

/// Earlier live items can predate the plan entry for their required acceptance stage.
fn fill_legacy_live_judge(
    ctx: &DaemonContext,
    env: &RepoEnv,
    catalog: &archon_core::model_tier::ModelCatalog,
    spec: &PipelineSpec,
    item: &mut QueueItem,
) -> Result<(), ArchonError> {
    use archon_core::plan_origin::{PlanSource, PlanWriter, Sizing};
    use archon_pipeline::acceptance::STAGE;
    if item.autonomy.proposal != archon_core::autonomy::ProposalMode::Live
        || item.model_plan.choices_for(STAGE).is_some()
        || spec.stage(STAGE).is_none()
    {
        return Ok(());
    }
    let policy = env.policy_in(&ctx.config, &catalog.aliases());
    let tiers = knobs::TierScope::new(&ctx.config, &policy, catalog);
    let max_tier = env.max_default_tier(&ctx.config);
    let mut tiered = knobs::fill_stage_tiers(tiers, max_tier, spec, item.model_plan.plan().clone());
    let candidate = tiered
        .0
        .remove(STAGE)
        .or_else(|| {
            knobs::default_choice(&ctx.config, tiers, max_tier, spec).map(|choice| vec![choice])
        })
        .ok_or_else(|| {
            ArchonError::Invalid("no permitted model for this live item's acceptance stage".into())
        })?;
    let mut writer = PlanWriter::new(&item.id, archon_core::now());
    writer.carry(&item.model_plan, &item.id, None, |_| Some(usize::MAX));
    let mut filled = writer.plan().clone();
    filled.0.insert(STAGE.into(), candidate);
    writer.filled(filled, (PlanSource::Fallback, PlanSource::Fallback));
    item.model_plan = writer.finish(Sizing::Off {
        policy_cap: policy.max_effort,
    });
    Ok(())
}

/// Everything that can fail before the run exists. Slow parts (git) run
/// without any lock. The run uses a snapshot of its pipeline.
async fn prepare(
    ctx: &DaemonContext,
    item: &QueueItem,
    run_id: PipelineRunId,
    catalog: &archon_core::model_tier::ModelCatalog,
) -> Result<Option<Prepared>, ArchonError> {
    assert_eq!(item.state, QueueState::Dispatching, "prepare follows claim");
    // A refresh with nothing to merge ends before its pipeline or models are read.
    if let Some(reason) = super::refresh::nothing_to_merge(ctx, item).await? {
        finish_unstarted(ctx, &item.id, reason).await?;
        return Ok(None);
    }
    let env = RepoEnv::load(ctx, item.repo.as_ref()).await?;
    let (base, current) = knobs::item_specs(&env, item)?;
    // A steer may have given the item a stage list of its own (§6.6).
    let current = super::steer::shaped(ctx, item, current).await?;
    knobs::check_design_mode(&current, item.autonomy.proposal)?;
    // The ceiling may have been lowered since the item was enqueued.
    let policy = env.autonomy(ctx);
    let checked = crate::authority::item_grants::for_ceiling_check(
        &*ctx.store.lock().await,
        item,
        policy.ceiling,
    )?;
    knobs::check_ceiling(&policy, &env, &base, checked)?;
    let Some(claimed) = repair_claimed(ctx, &item.id, catalog, &env, &current).await? else {
        return Ok(None);
    };
    let item = &tiers_at_dispatch(ctx, &env, &claimed, &current, catalog).await?;
    let item = &sized_within_policy(ctx, &env, item).await?;
    let item = &without_retired_ship(item, &current);
    let spec = Arc::new(frozen::freeze(&ctx.paths.data_dir, &run_id, &current).await?);
    crate::learned::freeze_context(ctx, &run_id, item, &spec).await?;
    let header = &spec.file.pipeline;
    if header.requires_repo && env.repo.is_none() {
        return Err(ArchonError::Invalid(format!(
            "pipeline {:?} needs a repository",
            item.pipeline
        )));
    }
    check_dispatch_plan(ctx, &env, catalog, (&spec, item))?;
    let team = spec.file.stages.iter().any(|s| s.kind == StageKind::Team);
    let workspace = workspace(ctx, &env, item, header.workspace, team).await?;
    let made = (workspace.added.clone(), workspace.created.clone());
    let experiments = crate::experiments::item_dir(&ctx.paths, &item.id);
    let approved =
        super::proposal::approved_before(&*ctx.store.lock().await, item, &workspace.branch);
    let in_git = env.repo.is_some() && header.workspace != WorkspaceMode::Scratch;
    let fork = change_base(ctx, item, env.repo.as_ref(), &workspace, in_git).await;
    let assembled = approved.and_then(|approved| {
        let fork = fork?;
        let workspace = (workspace, fork.as_str());
        assemble(item, &env, spec, run_id, workspace, (experiments, approved))
    });
    match assembled {
        Ok(prepared) => Ok(Some(prepared)),
        Err(error) => Err(give_up(ctx, made, error).await),
    }
}

/// Hold the plan `item` runs on `spec` to the model policy as it is now, which
/// may have narrowed since the item was enqueued: its reviewer plan first.
fn check_dispatch_plan(
    ctx: &DaemonContext,
    env: &RepoEnv,
    catalog: &archon_core::model_tier::ModelCatalog,
    (spec, item): (&PipelineSpec, &QueueItem),
) -> Result<(), ArchonError> {
    assert!(!spec.file.stages.is_empty(), "a run has stages");
    let policy = env.policy_in(&ctx.config, &catalog.aliases());
    let used = spec.used_plan(&item.model_plan);
    assert!(
        used.0.len() <= item.model_plan.0.len(),
        "only keys are dropped"
    );
    let stored = |_: &str| ReviewerCheck::Stored;
    spec.check_reviewer_plan(&used, (&policy, PolicyReach::Full), stored)?;
    policy.check_plan(&used)
}

/// Note on `stored`, and in its feed, each model that moved since the plan a
/// catalog repair `replaced`, or else since the `repaired` plan dispatch read:
/// a slot that repair changed moved for the catalog's reason, never a tier's.
fn note_moves(
    ctx: &DaemonContext,
    store: &mut archon_queue::Store,
    stored: &mut QueueItem,
    (replaced, repaired): (Option<&ModelPlan>, &ModelPlan),
    (catalog, quota): (
        &archon_core::model_tier::ModelCatalog,
        Option<&archon_core::quota::QuotaView>,
    ),
) -> Result<(), ArchonError> {
    let before = crate::quota::notice_baseline(replaced, repaired);
    let now = stored.model_plan.plan();
    let dropped = crate::quota::catalog_moves((before, repaired), now, catalog);
    assert!(
        replaced.is_some() || dropped.is_empty(),
        "only a catalog repair gives a move the catalog's reason"
    );
    crate::quota::record_moves(ctx, store, stored, (&dropped, before), quota)
}

/// `item`, whose plan names no tier for dispatch to resolve, with the moves
/// the catalog repair made from the plan it `replaced` noted and stored.
async fn note_untiered_repair(
    ctx: &DaemonContext,
    item: &QueueItem,
    replaced: &ModelPlan,
    catalog: &archon_core::model_tier::ModelCatalog,
) -> Result<QueueItem, ArchonError> {
    let mut store = ctx.store.lock().await;
    let mut stored = store.item(&item.id)?;
    assert_eq!(stored.id, item.id, "the dispatched item's own record");
    let repaired = stored.model_plan.plan().clone();
    let noted = stored.provider_switch.clone();
    let plans = (Some(replaced), &repaired);
    note_moves(ctx, &mut store, &mut stored, plans, (catalog, None))?;
    assert_eq!(stored.model_plan.plan(), &repaired, "a note moves no model");
    if stored.provider_switch != noted {
        stored.updated_at = archon_core::now();
        store.update_item(&stored)?;
    }
    Ok(QueueItem {
        provider_switch: stored.provider_switch,
        ..item.clone()
    })
}

/// `item` with each tiered choice resolved again from Aether's catalog as it
/// is now, for `spec`'s floors and routed to the provider the item holds, and
/// stored so a recovered run keeps it. A model that moved, since the plan a
/// catalog repair `replaced` too, is noted on the item and in its feed: a
/// move that repair made as the catalog's, never as a tier's.
async fn tiers_at_dispatch(
    ctx: &DaemonContext,
    env: &RepoEnv,
    Claimed { item, replaced }: &Claimed,
    spec: &PipelineSpec,
    catalog: &archon_core::model_tier::ModelCatalog,
) -> Result<QueueItem, ArchonError> {
    let tiered = item
        .model_plan
        .0
        .values()
        .flatten()
        .any(|c| c.tier.is_some());
    if let Some(reason) = catalog.not_ready_reason() {
        return Err(ArchonError::Unavailable(reason.to_owned()));
    }
    if !tiered {
        return match replaced {
            Some(replaced) => note_untiered_repair(ctx, item, replaced, catalog).await,
            None => Ok(item.clone()),
        };
    }
    let policy = env.policy_in(&ctx.config, &catalog.aliases());
    let weights = env.provider_weights(&ctx.config);
    let quota = crate::quota::current(ctx, weights.as_ref()).await;
    let routing = (weights.as_ref(), quota.as_ref());
    let mut store = ctx.store.lock().await;
    let mut stored = store.item(&item.id)?;
    let unchanged = stored.clone();
    let held = knobs::item_provider(routing, catalog, &policy, ItemRoute::new(&stored));
    let route = ItemRoute {
        id: &item.id,
        held: held.as_deref(),
    };
    let tiers =
        knobs::TierScope::new(&ctx.config, &policy, catalog).routed(route.by(routing.0, routing.1));
    let resolve = |key: &str, asked: &archon_core::model_tier::TierChoice| {
        if spec.ignores_plan_key(key) {
            return Ok(None);
        }
        let floor = spec.tier_floor(key, asked.requested);
        let provider = asked.provider.as_deref();
        tiers.resolve((asked.requested, floor), provider).map(Some)
    };
    let id = stored.id.clone();
    stored.model_plan.retier(
        &id,
        (
            archon_core::now(),
            None,
            archon_core::plan_origin::TierMove::Dispatch,
        ),
        resolve,
    )?;
    stored.routed_provider = held.clone();
    let moved = (unchanged.routed_provider.as_deref(), held.as_deref());
    if let Some(note) = crate::quota::switch_note(moved, quota.as_ref(), "its run") {
        stored.provider_switch = Some(note);
    }
    let plans = (replaced.as_ref(), unchanged.model_plan.plan());
    note_moves(
        ctx,
        &mut store,
        &mut stored,
        plans,
        (catalog, quota.as_ref()),
    )?;
    if stored != unchanged {
        tracing::info!(item = %item.id, provider = ?held, "re-resolved tiered model choices at dispatch");
        stored.updated_at = archon_core::now();
        store.update_item(&stored)?;
    }
    assert_eq!(stored.id, item.id, "the dispatched item's own record");
    Ok(QueueItem {
        model_plan: stored.model_plan,
        routed_provider: stored.routed_provider,
        provider_switch: stored.provider_switch,
        ..item.clone()
    })
}

/// `item` with every effort the daemon sized held to the policy's cap as it
/// is now, stored with the reason so a recovered run reads the same plan. A
/// pinned effort over the cap is left for the policy check to refuse.
async fn sized_within_policy(
    ctx: &DaemonContext,
    env: &RepoEnv,
    item: &QueueItem,
) -> Result<QueueItem, ArchonError> {
    let policy = env.resolved_policy(ctx);
    let mut clipped = item.clone();
    if !crate::sizing::clip_to_policy(&policy, &mut clipped) {
        return Ok(clipped);
    }
    let mut store = ctx.store.lock().await;
    let mut stored = store.item(&item.id)?;
    assert_eq!(stored.id, item.id, "the dispatched item's own record");
    if crate::sizing::clip_to_policy(&policy, &mut stored) {
        tracing::info!(item = %item.id, cap = ?policy.max_effort, "clipped sized efforts to the policy cap at dispatch");
        stored.updated_at = archon_core::now();
        store.update_item(&stored)?;
    }
    clipped.model_plan = stored.model_plan;
    Ok(clipped)
}

/// `item` as its run reads it: a 1.0 item queued for a built-in keeps no
/// choice for the ship agent archond replaced. The stored item is unchanged.
fn without_retired_ship(item: &QueueItem, spec: &PipelineSpec) -> QueueItem {
    let mut read = item.clone();
    if spec.drop_retired_ship(&mut read.model_plan, read.model_reasons.as_mut()) {
        tracing::info!(item = %item.id, pipeline = %item.pipeline, "dropped the retired ship stage from a 1.0 model plan");
    }
    read
}

/// The variables every stage of `item`'s run starts with.
fn run_vars(
    item: &QueueItem,
    env: &RepoEnv,
    run_id: &PipelineRunId,
    (workspace, base_commit): (&Workspace, &str),
) -> BTreeMap<String, String> {
    assert!(
        workspace.base.is_empty() || !base_commit.is_empty(),
        "a run with a base knows where it forked"
    );
    let repo = env.repo.as_ref();
    RunVars {
        task_title: &item.title,
        task_brief: &item.brief,
        repo_name: env.repo_name(),
        repo_path: repo.map(|r| r.path.as_path()),
        workspace: &workspace.path,
        branch: &workspace.branch,
        base_branch: &workspace.base,
        base_commit,
        ship_mode: repo.map_or(ShipMode::Local, |r| r.ship),
        auto_merge: item.autonomy.merge == MergeMode::Auto,
        run_id,
        item_id: &item.id,
    }
    .to_map()
}

/// The run in `workspace` and its driver, which may still refuse the
/// pipeline's plan, prompts or gates. Its reviewers experiment in `experiments`;
/// it starts past the `approved` proposal of an earlier run, if any.
fn assemble(
    item: &QueueItem,
    env: &RepoEnv,
    spec: Arc<PipelineSpec>,
    run_id: PipelineRunId,
    (workspace, base_commit): (Workspace, &str),
    (experiments, approved): (PathBuf, Option<ApprovedProposal>),
) -> Result<Prepared, ArchonError> {
    assert!(!spec.file.stages.is_empty(), "pipelines have a first stage");
    assert!(workspace.path.is_absolute(), "run workspaces are absolute");
    let base_vars = run_vars(item, env, &run_id, (&workspace, base_commit));
    let gates = OperatorGates::for_run(&spec, &item.autonomy);
    let driver = RunDriver::new(
        spec.clone(),
        item.model_plan
            .dispatched(&item.id, archon_core::plan_origin::TierMove::InRun),
        base_vars.clone(),
    )?
    .with_gates(gates)?
    .with_experiments(experiments);
    let driver = super::proposal::start_past(driver, approved)?;
    if let Some(approved) = driver.approved_proposal() {
        tracing::info!(item = %item.id, stage = %approved.stage_id, "starting past the proposal approved in an earlier run");
    }
    let run = PipelineRun {
        id: run_id,
        item: item.id.clone(),
        pipeline: item.pipeline.clone(),
        shipped: false,
        aether_run: None,
        workspace: workspace.path,
        team_root: workspace.team_root,
        branch: workspace.branch,
        state: RunState::Running {
            stage_id: driver.first_stage().to_owned(),
            attempt: 1,
        },
        cost_usd: 0.0,
        started_at: archon_core::now(),
        finished_at: None,
    };
    Ok(Prepared {
        run,
        driver,
        base_vars,
        added: workspace.added,
        created: workspace.created,
        fork: workspace.fork,
    })
}

/// Where the run's change starts. A refresh's starts at the base commit it
/// merges, so once merged its diff holds the change and the resolutions, not
/// the upstream commits between the old fork and that base. One stacked on a
/// reviewed pull request starts at its reviewed head; an `onto` item's, where
/// its head left the pull request's base as `origin` holds it now.
async fn change_base(
    ctx: &DaemonContext,
    item: &QueueItem,
    repo: Option<&Repo>,
    workspace: &Workspace,
    in_git: bool,
) -> Result<String, ArchonError> {
    let (fix, reviewed) = {
        let store = ctx.store.lock().await;
        let reviewed = match (&workspace.fork, workspace.branch.as_str()) {
            // A new branch starts on what its fork records with this run.
            (Some(new), _) => {
                let direct = new.record.review.clone().filter(|r| r.direct);
                direct.map(|r| r.pr)
            }
            (None, "") => super::onto::reviewed_dependency(&store, item)?,
            (None, branch) => super::onto::branch_start_review(&store, item, branch)?.map(|r| r.pr),
        };
        (store.stack_fix(&item.id)?, reviewed)
    };
    let Some(refresh) = fix.and_then(|fix| fix.refresh) else {
        if let Some(onto) = item.onto.as_deref().filter(|_| in_git) {
            let repo = repo.expect("an onto item has a repository");
            return onto_change_base(ctx, repo, onto, &workspace.path).await;
        }
        // Stacked on a reviewed pull request, the change starts at its head.
        return match reviewed.filter(|_| in_git) {
            Some(reviewed) => Ok(reviewed.head_sha),
            None => fork_commit(workspace, in_git).await,
        };
    };
    assert!(in_git, "a refresh works in its owner's git worktree");
    assert!(
        matches!(refresh.sha.len(), 40 | 64),
        "a refresh records the full commit it merges"
    );
    Ok(refresh.sha)
}

/// Where the head of `workspace` left `onto`'s base, as `origin` holds it,
/// fetched now: GitHub's diff. No local or stale ref stands in when it fails.
async fn onto_change_base(
    ctx: &DaemonContext,
    repo: &Repo,
    onto: &OntoPullRequest,
    workspace: &std::path::Path,
) -> Result<String, ArchonError> {
    assert!(workspace.is_absolute(), "run workspaces are absolute");
    assert!(!onto.base_ref.is_empty(), "frozen at enqueue");
    let (data_dir, path) = (ctx.paths.data_dir.clone(), repo.path.clone());
    let (dir, branch) = (workspace.to_owned(), onto.base_ref.clone());
    let fork = tokio::task::spawn_blocking(move || -> Result<_, ArchonError> {
        let shadow = Shadow::of(&data_dir, &path)?;
        let base = stack::fetch_head(&shadow, &path, &branch)?.ok_or_else(|| {
            ArchonError::Invalid("the repository has no `origin` to fetch the base from".into())
        })?;
        crate::worktree::merge_base(&dir, "HEAD", std::slice::from_ref(&base))?.ok_or_else(|| {
            ArchonError::Invalid(format!("its head shares no history with the base {base}"))
        })
    })
    .await
    .map_err(|e| ArchonError::io("onto base fetch task", std::io::Error::other(e)))?
    .map_err(|error| {
        error.with_detail(&format!(
            "the base `{}` of {} could not be read from `origin`",
            onto.base_ref,
            onto.pr.url()
        ))
    })?;
    assert!(
        stack::is_commit_id(&fork),
        "merge-base prints a full commit id"
    );
    Ok(fork)
}

/// Where the run's change starts: the newest commit of its base, local or
/// fetched from `origin`, that the branch holds, so a stale local base adds
/// no commits to its diff. The base's name outside git or with no fork found.
async fn fork_commit(workspace: &Workspace, in_git: bool) -> Result<String, ArchonError> {
    assert!(workspace.path.is_absolute(), "run workspaces are absolute");
    if !in_git || workspace.base.is_empty() {
        return Ok(workspace.base.clone());
    }
    let (dir, base) = (workspace.path.clone(), workspace.base.clone());
    let fork =
        tokio::task::spawn_blocking(move || crate::worktree::branch_fork(&dir, &base, "HEAD"))
            .await
            .map_err(|e| ArchonError::io("fork point task", std::io::Error::other(e)))??;
    assert!(
        fork.as_ref()
            .is_none_or(|fork| matches!(fork.len(), 40 | 64)),
        "merge-base prints a full commit id"
    );
    Ok(fork.unwrap_or_else(|| workspace.base.clone()))
}

async fn workspace(
    ctx: &DaemonContext,
    env: &RepoEnv,
    item: &QueueItem,
    mode: WorkspaceMode,
    team: bool,
) -> Result<Workspace, ArchonError> {
    assert!(
        !team || mode == WorkspaceMode::Worktree,
        "validated: team pipelines use worktrees"
    );
    let tiers = env.tiers()?;
    let reviewed = start_review(ctx, env, item, mode).await?;
    // An `onto` item's change, or one stacked on a reviewed pull request, is
    // for that pull request's base.
    let onto_base = item.onto.as_deref().or(reviewed.as_ref().map(|r| &r.pr));
    let onto_base = onto_base.map(|onto| onto.base_ref.clone());
    let base = onto_base.or_else(|| env.fork_base(&tiers));
    // Only an integration branch is created when it is missing.
    let release = tiers
        .integration_branch
        .as_ref()
        .map(|_| tiers.release_branch().to_owned());
    if let Some(repo) = &env.repo {
        let mode = env.config.build_cache(&ctx.config.worktrees);
        let lean = env.config.lean_builds(&ctx.config.worktrees);
        crate::build_cache::prepare(&ctx.paths, &repo.name, &item.id, mode, lean)?;
    }
    match (mode, &env.repo) {
        (WorkspaceMode::Worktree, Some(repo)) => {
            super::repo_identity::ensure_current(ctx, repo).await?;
            let from = Start {
                base,
                release,
                reviewed,
            };
            add_worktree(ctx, repo, item, from, team).await
        }
        (WorkspaceMode::Worktree, None) => Err(ArchonError::Invalid(
            "a worktree pipeline needs a repository".into(),
        )),
        (WorkspaceMode::RepoReadonly, Some(repo)) => add_snapshot(ctx, repo, item, base).await,
        (WorkspaceMode::RepoReadonly, None) | (WorkspaceMode::Scratch, _) => {
            let path = ctx.paths.scratch.join(item.id.as_str());
            tokio::fs::create_dir_all(&path)
                .await
                .map_err(|e| ArchonError::io(format!("creating {}", path.display()), e))?;
            Ok(Workspace {
                path,
                team_root: None,
                branch: String::new(),
                base: base.unwrap_or_default(),
                added: None,
                created: None,
                fork: None,
            })
        }
    }
}

/// The reviewed pull request `item`'s start begins on: in a worktree, as the
/// fork of the branch it starts on recorded it, else as a dependency passed now.
async fn start_review(
    ctx: &DaemonContext,
    env: &RepoEnv,
    item: &QueueItem,
    mode: WorkspaceMode,
) -> Result<Option<ReviewedPr>, ArchonError> {
    let store = ctx.store.lock().await;
    if mode != WorkspaceMode::Worktree || env.repo.is_none() {
        return super::onto::reviewed_dependency_pass(&store, item);
    }
    let target = store.stack_fix(&item.id)?;
    let branch = worktree_branch(&manager(ctx), item, target.as_ref());
    super::onto::branch_start_review(&store, item, &branch)
}

/// The branch a worktree start of `item` works on: a stack fix `target`'s
/// owner's, else the item's own for its count of fresh retries.
fn worktree_branch(
    manager: &WorktreeManager,
    item: &QueueItem,
    target: Option<&StackFix>,
) -> String {
    let branch = match target {
        Some(fix) => fix.branch.clone(),
        None => manager.branch_name(&item.id, &item.title, item.fresh_retries),
    };
    assert!(!branch.is_empty(), "a worktree branch has a name");
    branch
}

fn manager(ctx: &DaemonContext) -> WorktreeManager {
    WorktreeManager::new(
        ctx.paths.worktrees.clone(),
        ctx.config.worktrees.branch_prefix.clone(),
    )
}

/// Where a new worktree's branch starts.
struct Start {
    base: Option<String>,
    /// The release branch an integration `base` is created from.
    release: Option<String>,
    /// The reviewed pull request a dependency passed, which the branch
    /// starts from instead of stacking on any parent.
    reviewed: Option<ReviewedPr>,
}

/// Where a new branch starts.
struct Fork {
    /// The commit it forks from, when not its base branch's tip.
    fork: Option<String>,
    /// The branch its change is for.
    base: Option<String>,
    /// The unmerged parents it stacks on.
    parents: Vec<StackParent>,
    /// What to record once a run starts on a branch none started on before.
    record: Option<StackFork>,
    /// The merged dependencies a new local branch's start must hold.
    merged: Vec<MergedParent>,
}

/// Where `branch` of `item` starts: an `onto` item's frozen head, the head a
/// reviewed dependency passed, an open parent's branch, or its base's fork
/// point. A stack fix reuses its owner's branch, so it forks from nothing.
async fn fork_of(
    ctx: &DaemonContext,
    repo: &Repo,
    item: &QueueItem,
    (from, target): (Start, Option<&StackFix>),
    branch: &str,
) -> Result<Fork, ArchonError> {
    let Start {
        base,
        release,
        reviewed,
    } = from;
    assert!(
        item.onto.is_none() || reviewed.is_none(),
        "an onto item stacks on nothing"
    );
    let forked = parents(ctx, repo, item, target, branch).await?;
    let (Forked::Recorded(listed) | Forked::New(listed, _)) = &forked;
    if target.is_none() {
        refuse_stacked_review(item, reviewed.as_ref(), listed.first())?;
    }
    let (parents, record, merged) = match forked {
        Forked::Recorded(parents) => (parents, None, Vec::new()),
        Forked::New(parents, merged) => {
            let new = (base.as_deref(), branch);
            let (parents, record) =
                new_fork(ctx, repo, item, new, reviewed.as_ref(), parents).await?;
            (parents, Some(record), merged)
        }
    };
    let starts_at = item.onto.as_deref().or(reviewed.as_ref().map(|r| &r.pr));
    let stacked_on = parents.iter().find(|p| p.is_open());
    let fork = match (target, starts_at, stacked_on, base.as_deref()) {
        (None, Some(onto), ..) => onto_fork(ctx, repo, onto, branch).await?,
        (None, None, None, Some(base)) => {
            fork_point(ctx, repo, item, (base, release.as_deref()), branch).await?
        }
        _ => None,
    };
    assert!(
        fork.is_none() || target.is_none(),
        "a stack fix reuses its owner's branch"
    );
    let base = stacked_on.map(|p| p.parent_branch.clone()).or(base);
    Ok(Fork {
        fork,
        base,
        parents,
        record,
        merged,
    })
}

/// Refuse `item` a start on the head `reviewed` passed while it also stacks
/// on an unmerged `parent`: its branch can begin on one of them only.
fn refuse_stacked_review(
    item: &QueueItem,
    reviewed: Option<&ReviewedPr>,
    parent: Option<&StackParent>,
) -> Result<(), ArchonError> {
    let (Some(reviewed), Some(parent)) = (reviewed, parent) else {
        return Ok(());
    };
    assert_eq!(parent.item, item.id, "one of the item's own parents");
    assert!(reviewed.pr.review_only, "a passed review's pull request");
    Err(ArchonError::Invalid(format!(
        "{} starts from the head of {} a review passed, so it cannot also stack on the \
         unmerged {}: queue it once that merged, or queue the two changes as one",
        item.id,
        reviewed.pr.pr.url(),
        parent.parent_item
    )))
}

/// The record of `item`'s new `branch`: its `parents`, each naming the base
/// the item's change is for once they all settle, and the review the
/// branch carries, `reviewed` when it starts on that pull request's head.
async fn new_fork(
    ctx: &DaemonContext,
    repo: &Repo,
    item: &QueueItem,
    (base, branch): (Option<&str>, &str),
    reviewed: Option<&ReviewedPr>,
    mut parents: Vec<StackParent>,
) -> Result<(Vec<StackParent>, StackFork), ArchonError> {
    assert!(!branch.is_empty(), "a worktree branch");
    super::restack::with_repository_base(repo, item, base, &mut parents).await?;
    let review = super::onto::carried_review(&*ctx.store.lock().await, reviewed, &parents)?;
    assert!(
        review
            .as_ref()
            .is_none_or(|r| r.direct == reviewed.is_some()),
        "a branch starts on a review only when it depends on it"
    );
    let record = StackFork {
        branch: branch.to_owned(),
        review,
    };
    Ok((parents, record))
}

/// Insert `run`, with the fork of its branch when none started on it before,
/// in one transaction: from then on every run on that branch keeps the fork.
fn insert_run(
    store: &mut archon_queue::Store,
    run: &PipelineRun,
    fork: Option<&NewFork>,
) -> Result<(), ArchonError> {
    let Some(NewFork { record, parents }) = fork else {
        return store.insert_run(run);
    };
    assert_eq!(
        record.branch, run.branch,
        "recorded for the branch it runs on"
    );
    assert!(
        parents.iter().all(|p| p.item == run.item),
        "the run's item's"
    );
    store.insert_run_forked(run, record, parents)
}

/// The item's worktree, added now or reused from an earlier run; a team
/// run's is `main` under the item's directory. Each fresh retry of the
/// item gives it a new branch. With a `release` branch, `base` is the
/// integration branch, created from it when missing. An `onto` item's
/// branch starts from its pull request's frozen head, for that pull
/// request's base; one stacked on a reviewed pull request, from its
/// reviewed head.
async fn add_worktree(
    ctx: &DaemonContext,
    repo: &Repo,
    item: &QueueItem,
    from: Start,
    team: bool,
) -> Result<Workspace, ArchonError> {
    let (target, fresh_retries) = {
        let store = ctx.store.lock().await;
        let target = store.stack_fix(&item.id)?;
        let fresh_retries = match &target {
            Some(fix) => store.item(&fix.owner)?.fresh_retries,
            None => item.fresh_retries,
        };
        (target, fresh_retries)
    };
    let branch = worktree_branch(&manager(ctx), item, target.as_ref());
    let Fork {
        fork,
        base,
        mut parents,
        record,
        merged,
    } = fork_of(ctx, repo, item, (from, target.as_ref()), &branch).await?;
    let start = fork.clone().or_else(|| base.clone());
    let owner = target
        .as_ref()
        .map_or_else(|| item.id.clone(), |t| t.owner.clone());
    let team = target.as_ref().map_or(team, |t| t.team);
    let mut tree = create_tree(ctx, repo, (&owner, &branch), start, team).await?;
    // Forked from `origin`'s commit, the change is still for the base branch by name.
    if let (Some(_), Some(base)) = (&fork, base) {
        tree.base = base;
    }
    let forked = tree.forked.take();
    let workspace = worktree_workspace(tree, repo.path.clone(), (owner, fresh_retries), team);
    let Some(record) = record else {
        if target.is_none() {
            merge_stack(ctx, repo, &workspace, &mut parents).await?;
        }
        return Ok(workspace);
    };
    assert!(target.is_none(), "a fix works on a branch a run started on");
    let new = NewFork { record, parents };
    start_new_branch(ctx, (repo, item), workspace, (new, merged), forked).await
}

/// Add, or reuse from an earlier run, `owner`'s worktree on `branch`, which
/// starts at `start` when this makes it.
async fn create_tree(
    ctx: &DaemonContext,
    repo: &Repo,
    (owner, branch): (&QueueItemId, &str),
    start: Option<String>,
    team: bool,
) -> Result<crate::worktree::Worktree, ArchonError> {
    assert!(!branch.is_empty(), "a worktree branch has a name");
    let manager = manager(ctx);
    let (repo, owner, branch) = (repo.clone(), owner.clone(), branch.to_owned());
    let tree = tokio::task::spawn_blocking(move || match team {
        true => manager.create_team_run(&repo.path, &repo.name, &owner, &branch, start.as_deref()),
        false => manager.create(&repo.path, &repo.name, &owner, &branch, start.as_deref()),
    })
    .await
    .map_err(|e| ArchonError::io("worktree creation task", std::io::Error::other(e)))??;
    assert!(
        tree.path.starts_with(&ctx.paths.worktrees),
        "worktrees are added under the worktree root"
    );
    Ok(tree)
}

/// Finish `workspace` on a branch no run started on, to record `new` with its
/// run: refused unless this start made the branch, at `forked`, then merged
/// with the parents it did not fork from and checked to hold each `merged`
/// dependency. A refusal or failure takes the worktree back, and the branch
/// while it is where this start's own writes left it.
async fn start_new_branch(
    ctx: &DaemonContext,
    (repo, item): (&Repo, &QueueItem),
    mut workspace: Workspace,
    (mut new, merged): (NewFork, Vec<MergedParent>),
    forked: Option<String>,
) -> Result<Workspace, ArchonError> {
    assert_eq!(new.record.branch, workspace.branch, "this branch's fork");
    assert!(workspace.created.is_none(), "known to be created only here");
    if forked.is_none() {
        let error = unowned_branch(&item.id, &workspace.branch);
        return Err(give_up(ctx, (workspace.added, workspace.created), error).await);
    }
    let (tree, branch) = (workspace.path.clone(), workspace.branch.clone());
    let mut owned = forked;
    let at = (tree.as_path(), branch.as_str());
    let stacked = super::restack::merge_others(ctx, repo, at, &mut new.parents, &mut owned).await;
    // `None` once a merge found another writer's commit there: that branch is kept.
    workspace.created = owned.map(|tip| CreatedBranch {
        name: branch.clone(),
        tip,
    });
    let checked = match stacked {
        Ok(_) => {
            let at = (&item.id, tree.as_path());
            super::restack::require_landed(ctx, (repo, &workspace.base), at, &merged).await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = checked {
        return Err(give_up(ctx, (workspace.added, workspace.created), error).await);
    }
    workspace.fork = Some(new);
    Ok(workspace)
}

/// Why a start on `branch`, which exists though no run of `item` started on
/// it, is refused: nothing records what it forked from, or that Archon made it.
fn unowned_branch(item: &QueueItemId, branch: &str) -> ArchonError {
    assert!(!branch.is_empty(), "a worktree branch has a name");
    ArchonError::Invalid(format!(
        "branch `{branch}` exists, but no run of {item} started on it, so nothing records what \
         it was forked from (an interrupted start may have left it). Delete or rename the \
         branch, with its worktree if one is left, or retry {item} with `--fresh` for a new one"
    ))
}

/// `error`, once the start that hit it took back what it made;
/// a cleanup that failed too is added to it, never shown in its place.
async fn give_up(
    ctx: &DaemonContext,
    (added, created): (Option<AddedWorktree>, Option<CreatedBranch>),
    error: ArchonError,
) -> ArchonError {
    match abandon_worktree(ctx, added, created).await {
        Ok(()) => error,
        Err(cleanup) => error.with_detail(&format!("worktree cleanup also failed: {cleanup}")),
    }
}

/// The parents `item`'s `branch` stacks on: the stack owner's for a stack fix
/// `target`, kept under the checks a start of the owner gets
/// ([`restack::fix_parents`](super::restack::fix_parents)), else as
/// [`restack::parents`](super::restack::parents) finds or keeps them.
async fn parents(
    ctx: &DaemonContext,
    repo: &Repo,
    item: &QueueItem,
    target: Option<&StackFix>,
    branch: &str,
) -> Result<Forked, ArchonError> {
    assert!(
        item.onto.is_none() || item.dependencies.is_empty(),
        "refused at enqueue: an `onto` item has no dependency"
    );
    let Some(target) = target else {
        return super::restack::parents(ctx, item, repo, branch).await;
    };
    assert_eq!(target.branch, branch, "a fix works on its owner's branch");
    assert_ne!(target.owner, item.id, "a fix works for another item");
    let owner = ctx.store.lock().await.item(&target.owner)?;
    // Where the owner's next start goes, by its count of fresh retries: a run
    // need not have started there yet for the owner to have left `branch`.
    let now = worktree_branch(&manager(ctx), &owner, None);
    if now != branch {
        return Err(super::provenance::left_branch(&owner.id, branch, &now));
    }
    super::restack::fix_parents(ctx, &owner, repo, branch).await
}

/// The frozen head of `onto`, fetched when missing, where a new branch of an
/// `onto` item starts; `None` when `branch` exists already.
async fn onto_fork(
    ctx: &DaemonContext,
    repo: &Repo,
    onto: &OntoPullRequest,
    branch: &str,
) -> Result<Option<String>, ArchonError> {
    assert!(!branch.is_empty(), "a worktree run has a branch");
    let (data_dir, path) = (ctx.paths.data_dir.clone(), repo.path.clone());
    let (onto, branch) = (onto.clone(), branch.to_owned());
    let head = tokio::task::spawn_blocking(move || -> Result<_, ArchonError> {
        if crate::worktree::branch_exists(&path, &branch)? {
            return Ok(None);
        }
        super::onto::fetch_head(&data_dir, &path, &onto).map(Some)
    })
    .await
    .map_err(|e| ArchonError::io("onto head fetch task", std::io::Error::other(e)))??;
    assert!(head.as_deref().is_none_or(stack::is_commit_id));
    Ok(head)
}

/// Where a new, unstacked branch of `item` starts: `origin`'s head of `base` in
/// `pr` mode, else the local `base` (`None`). With `release`, `base` is the
/// integration branch, created from `release` where it is missing.
async fn fork_point(
    ctx: &DaemonContext,
    repo: &Repo,
    item: &QueueItem,
    (base, release): (&str, Option<&str>),
    branch: &str,
) -> Result<Option<String>, ArchonError> {
    let fork = match repo.ship {
        ShipMode::Pr => remote_fork(ctx, repo, item, (base, release), branch).await?,
        ShipMode::Local => None,
    };
    if let (None, Some(release)) = (&fork, release) {
        let (path, base, release) = (repo.path.clone(), base.to_owned(), release.to_owned());
        let created = tokio::task::spawn_blocking(move || local_branch(&path, &base, &release))
            .await
            .map_err(|e| ArchonError::io("integration branch task", std::io::Error::other(e)))??;
        if let Some(text) = created {
            tracing::info!(item = %item.id, repo = %repo.name, "{text}");
        }
    }
    Ok(fork)
}

/// Create the local `branch` at `from` when it is missing; what was done, if anything.
fn local_branch(
    repo: &std::path::Path,
    branch: &str,
    from: &str,
) -> Result<Option<String>, ArchonError> {
    if crate::worktree::branch_exists(repo, branch)? {
        return Ok(None);
    }
    let Some(sha) = crate::worktree::commit_id(repo, from)? else {
        return Err(ArchonError::Invalid(format!(
            "neither the integration branch `{branch}` nor the release branch `{from}` exists \
             in {}",
            repo.display()
        )));
    };
    assert!(stack::is_commit_id(&sha), "commit_id names a full commit");
    let reference = format!("refs/heads/{branch}");
    // The empty old value refuses to move a branch made meanwhile.
    let args = [
        "update-ref",
        "-m",
        "archon: integration branch",
        &reference,
        &sha,
        "",
    ];
    crate::worktree::git(repo, &args)?;
    Ok(Some(format!(
        "created the integration branch `{branch}` from `{from}`"
    )))
}

/// The commit a new branch of `item` forks from in `pr` mode: `origin`'s head of
/// `base`, fetched now, as the local `base` may be behind what GitHub merged, which
/// is then fast-forwarded to it where it safely can be; with
/// `release`, an integration `base` missing on `origin` is first pushed there from
/// it. `None` keeps the local `base`: the branch exists already, the repository has
/// no `origin`, or the fetch failed, which the item's feed says.
async fn remote_fork(
    ctx: &DaemonContext,
    repo: &Repo,
    item: &QueueItem,
    (base, release): (&str, Option<&str>),
    branch: &str,
) -> Result<Option<String>, ArchonError> {
    assert_eq!(
        repo.ship,
        ShipMode::Pr,
        "only a pr repository forks from `origin`"
    );
    let (data_dir, path) = (ctx.paths.data_dir.clone(), repo.path.clone());
    let (base_name, branch) = (base.to_owned(), branch.to_owned());
    let from = release.map(str::to_owned);
    // Only an integration branch made on `origin` is pushed, as the repository's login.
    let token = match from {
        Some(_) => super::gh::token(&ctx.config.github.binary, repo).await,
        None => Ok(None),
    };
    let fetched = tokio::task::spawn_blocking(move || -> Result<_, ArchonError> {
        if crate::worktree::branch_exists(&path, &branch)? {
            return Ok(Ok((false, None)));
        }
        let shadow = Shadow::of(&data_dir, &path)?;
        let created = match &from {
            Some(from) => token.and_then(|token| {
                stack::ensure_remote_branch(&shadow, &path, (&base_name, from), token.as_ref())
            }),
            None => Ok(false),
        };
        Ok(created.and_then(|created| {
            stack::fetch_head(&shadow, &path, &base_name).map(|fork| (created, fork))
        }))
    })
    .await
    .map_err(|e| ArchonError::io("base fetch task", std::io::Error::other(e)))??;
    let error = match fetched {
        Ok((created, fork)) => {
            if created {
                created_notice(ctx, item, base, release).await?;
            }
            if fork.is_some() && super::local_base::follow_origin(ctx, repo, base).await? {
                ctx.mirrors.request_repo(&repo.id);
            }
            return Ok(fork);
        }
        Err(error) => error,
    };
    tracing::warn!(item = %item.id, %base, %error, "base not fetched; forking from the local branch");
    let text = format!(
        "Could not fetch `origin/{base}` before forking {}: {error}. It forks from the local \
         `{base}`, which may be behind GitHub; `refresh_item` merges the newer base in later.",
        item.id
    );
    super::finish::notify(ctx, NotificationKind::Decision, &text, Some(&item.id), None).await?;
    Ok(None)
}

/// The operator hears that Archon made the integration branch `base` on `origin`.
async fn created_notice(
    ctx: &DaemonContext,
    item: &QueueItem,
    base: &str,
    release: Option<&str>,
) -> Result<(), ArchonError> {
    let release = release.expect("only an integration branch is created");
    assert_ne!(base, release, "validated: distinct branches");
    let text = format!(
        "Created the integration branch `origin/{base}` from `origin/{release}` for {}: \
         items fork from it and their pull requests target it.",
        item.id
    );
    super::finish::notify(ctx, NotificationKind::Decision, &text, Some(&item.id), None).await
}

/// Merge the parents `workspace`, on a branch a run started on before, did
/// not fork from; a conflict is saved on its row now.
async fn merge_stack(
    ctx: &DaemonContext,
    repo: &Repo,
    workspace: &Workspace,
    parents: &mut [StackParent],
) -> Result<(), ArchonError> {
    assert!(workspace.path.starts_with(&ctx.paths.worktrees));
    assert!(!workspace.branch.is_empty());
    assert!(workspace.created.is_none(), "a branch with a run is kept");
    let at = (workspace.path.as_path(), workspace.branch.as_str());
    let merged = super::restack::merge_others(ctx, repo, at, parents, &mut None).await;
    let result = match merged {
        Ok(Some(conflict)) => {
            assert!(parents[conflict].conflict.is_some(), "marked by the merge");
            let row = &parents[conflict];
            match ctx.store.lock().await.update_stack_parent(at.1, row) {
                Ok(true) => Ok(()),
                Ok(false) => Err(ArchonError::InvalidTransition(format!(
                    "{}'s stack on `{}` changed while its run started; ask again",
                    row.item, at.1
                ))),
                Err(error) => Err(error),
            }
        }
        Ok(None) => Ok(()),
        Err(error) => Err(error),
    };
    if let Err(error) = result {
        let made = (workspace.added.clone(), workspace.created.clone());
        return Err(give_up(ctx, made, error).await);
    }
    Ok(())
}

fn worktree_workspace(
    tree: crate::worktree::Worktree,
    repo_path: PathBuf,
    (item, fresh_retries): (QueueItemId, u32),
    team: bool,
) -> Workspace {
    assert!(tree.path.is_absolute());
    assert!(!tree.branch.is_empty());
    let added = tree.added.then(|| AddedWorktree {
        cleanup: Cleanup {
            item,
            repo_path,
            worktree: tree.path.clone(),
            snapshot: false,
        },
        fresh_retries,
    });
    let team_root = team.then(|| {
        let root = archon_pipeline::team::team_root(&tree.path);
        root.expect("create_team_run adds <item>/main").to_owned()
    });
    Workspace {
        path: tree.path,
        team_root,
        branch: tree.branch,
        base: tree.base,
        added,
        created: None,
        fork: None,
    }
}

/// A detached snapshot of the repository's `HEAD` commit for a
/// `repo-readonly` run, so its agent never works in the operator's checkout.
async fn add_snapshot(
    ctx: &DaemonContext,
    repo: &Repo,
    item: &QueueItem,
    base: Option<String>,
) -> Result<Workspace, ArchonError> {
    // Adding one replaces a leftover snapshot, which a live run would still be
    // working in. `claim_item` already refuses that; this guards later callers.
    let runs = ctx.store.lock().await.runs_for_item(&item.id)?;
    if runs.iter().any(|r| !r.state.is_terminal()) {
        return Err(ArchonError::Invalid(format!(
            "item {} has a live run, whose snapshot is not replaced",
            item.id
        )));
    }
    let manager = manager(ctx);
    let (repo_path, name, item_id) = (repo.path.clone(), repo.name.clone(), item.id.clone());
    let snapshot =
        tokio::task::spawn_blocking(move || manager.create_snapshot(&repo_path, &name, &item_id))
            .await
            .map_err(|e| ArchonError::io("snapshot creation task", std::io::Error::other(e)))??;
    assert!(
        snapshot.path.starts_with(&ctx.paths.worktrees),
        "snapshots are added under the worktree root"
    );
    assert!(
        is_snapshot_of(&snapshot.path, &item.id),
        "a snapshot is named for its item, so run end and gc know it"
    );
    tracing::info!(item = %item.id, snapshot = %snapshot.path.display(), commit = %snapshot.commit, "added a snapshot");
    let added = AddedWorktree {
        cleanup: Cleanup {
            item: item.id.clone(),
            repo_path: repo.path.clone(),
            worktree: snapshot.path.clone(),
            snapshot: true,
        },
        fresh_retries: item.fresh_retries,
    };
    Ok(Workspace {
        path: snapshot.path,
        team_root: None,
        branch: String::new(),
        base: base.unwrap_or_default(),
        added: Some(added),
        created: None,
        fork: None,
    })
}

/// Insert the run and move the item to `running` under the run table, so a
/// cancel in between is seen: a cancelled item is left alone.
async fn launch(
    ctx: &DaemonContext,
    table: &mut RunTable,
    prepared: Prepared,
) -> Result<FollowUp, ArchonError> {
    let Prepared {
        run,
        mut driver,
        base_vars,
        added,
        created,
        fork,
    } = prepared;
    let inserted = {
        let mut store = ctx.store.lock().await;
        let item = store.item(&run.item)?;
        let live = store
            .runs_for_item(&run.item)?
            .iter()
            .any(|r| !r.state.is_terminal());
        if item.state != QueueState::Dispatching || live {
            tracing::info!(item = %run.item, state = item.state.kind(), "item changed while starting; not starting it");
            drop(store);
            frozen::discard(&ctx.paths.data_dir, &run.id);
            // A live run of the item works in the item's worktree.
            if !live {
                abandon_worktree(ctx, added, created).await?;
            }
            return Ok(FollowUp::default());
        }
        recover::save_run_vars(&mut store, &run.id, &base_vars)?;
        super::proposal::save_start(&mut store, &run.id, &driver, &base_vars["task.brief"])?;
        if let Err(error) = insert_run(&mut store, &run, fork.as_ref()) {
            drop(store);
            frozen::discard(&ctx.paths.data_dir, &run.id);
            let error = give_up(ctx, (added, created), error).await;
            let message = format!("inserting its run failed: {error}");
            return fail_unstarted_locked(ctx, &run.item, &message).await;
        }
        let running = QueueState::Running {
            run: run.id.clone(),
        };
        let started = store.transition_item(&run.item, running, archon_core::now());
        started.and_then(|item| super::steer::correct_shaped(&store, &run).map(|()| item))
    };
    // The run exists now, so only finish_run can settle the item.
    if let Err(error) = inserted {
        let stage = first_stage(&run);
        let message = format!("could not start the run: {error}");
        return finish::fail_run(ctx, table, run, stage, message, true).await;
    }
    let actions = driver.start();
    table.drivers.insert(run.id.clone(), driver);
    settle::apply(ctx, table, run, actions).await
}

/// Remove the worktree a start added before it gave up, since no run row
/// leads `archon gc` to it, and then the branch it `created` there, so the
/// next start forks anew. A reused worktree belongs to an earlier run of the
/// item and is left alone. No agent ran in an added one, so it starts no
/// stack, and no Docker call is made under the run table the start holds.
async fn abandon_worktree(
    ctx: &DaemonContext,
    added: Option<AddedWorktree>,
    created: Option<CreatedBranch>,
) -> Result<(), ArchonError> {
    let Some(AddedWorktree {
        cleanup: tree,
        fresh_retries,
    }) = added
    else {
        assert!(created.is_none(), "a branch is created with its worktree");
        return Ok(());
    };
    assert!(
        tree.worktree.starts_with(&ctx.paths.worktrees),
        "only Archon's own worktrees are abandoned"
    );
    let mark = {
        let store = ctx.store.lock().await;
        if store.item(&tree.item)?.fresh_retries != fresh_retries {
            return Ok(());
        }
        // Fresh retry takes the same mark under the store lock before moving a worktree.
        let Some(mark) = ctx.collecting.mark(tree.item.clone()) else {
            return Ok(());
        };
        mark
    };
    let branch = created.map(|branch| (branch.name, branch.tip));
    tracing::info!(worktree = %tree.worktree.display(), "removing the worktree of an abandoned start");
    finish::remove_worktree(ctx, tree, ABANDONED, mark, branch).await
}

fn first_stage(run: &PipelineRun) -> String {
    let stage = run.state.live_stage().expect("a starting run is live");
    stage.to_owned()
}

/// `dispatching → cancelled` before any run exists, for work left with nothing
/// to do: the feed says why, and no blocker is raised.
async fn finish_unstarted(
    ctx: &DaemonContext,
    id: &QueueItemId,
    reason: String,
) -> Result<(), ArchonError> {
    assert!(!reason.is_empty(), "a finish says why");
    let _table = ctx.runs.lock().await;
    let item = {
        let mut store = ctx.store.lock().await;
        if store.item(id)?.state != QueueState::Dispatching {
            return Ok(());
        }
        let done = QueueState::Cancelled {
            reason: Some(reason.clone()),
        };
        store.transition_item(id, done, archon_core::now())?
    };
    assert!(item.state.is_terminal(), "finished before it started");
    tracing::info!(item = %id, %reason, "item finished before it started");
    finish::announce(ctx, &item, None, finish::Told::default(), None).await?;
    ctx.dispatch.notify_one();
    Ok(())
}

/// `dispatching → failed` before any run exists, with a `Blocker`.
pub(super) async fn fail_unstarted(
    ctx: &DaemonContext,
    id: &QueueItemId,
    error: &str,
) -> Result<FollowUp, ArchonError> {
    let _table = ctx.runs.lock().await;
    fail_unstarted_locked(ctx, id, error).await
}

/// [`fail_unstarted`] for a caller that holds the run table.
async fn fail_unstarted_locked(
    ctx: &DaemonContext,
    id: &QueueItemId,
    error: &str,
) -> Result<FollowUp, ArchonError> {
    let item = {
        let mut store = ctx.store.lock().await;
        if store.item(id)?.state != QueueState::Dispatching {
            return Ok(FollowUp::default());
        }
        let failed = QueueState::Failed {
            run: None,
            error: format!(
                "could not start: {error}. `archon queue retry {id}` queues it again once fixed"
            ),
        };
        store.transition_item(id, failed, archon_core::now())?
    };
    tracing::warn!(item = %id, %error, "item failed to start");
    let told = finish::Told {
        blocker: true,
        owed: None,
    };
    finish::announce(ctx, &item, None, told, None).await?;
    Ok(FollowUp::poke())
}
