//! Queue items: enqueue, inspect, update, cancel and retry (§6.1, §7.4).

use std::collections::{BTreeMap, BTreeSet};

use archon_core::catalog::{StageKind, WorkspaceMode};
use archon_core::delegation::WorkerPolicy;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::initiative::InitiativeState;
use archon_core::intent::IntentBinding;
use archon_core::model::{
    Effort, ModelPlan, ModelPlanDraft, ModelReasons, REVIEWERS_KEY_SUFFIX, check_reason_lengths,
};
use archon_core::notify::NotificationKind;
use archon_core::plan_origin::{Authority, CatalogCheck, PlanSource, PlanWriter, PlannedPlan};
use archon_core::protocol::{
    EnqueueRequest, ItemDetail, ItemPatch, ItemQuery, Reply, ServerFrame, StageWarning,
    check_amendment_reply,
};
use archon_core::pull_request::{OntoPullRequest, OntoTarget};
use archon_core::queue::{
    QueueItem, QueueState, check_enqueue, check_item_budget, check_tags, check_title,
};
use archon_core::repo::{Repo, ShipMode};
use archon_core::run::PipelineRun;
use archon_pipeline::PipelineSpec;
use archon_pipeline::reviewer_plan::{PolicyReach, ReviewerCheck};
use archon_pipeline::spec::MIN_ROLES;
use archon_queue::store::{Asked, EnqueueReplay};

use super::budget_cost::{Budgeted, check_budget_models};
use super::revise::{self, Ceiling};
use crate::context::DaemonContext;
use crate::executor::operator_merge;
use crate::knobs::ItemRoute;
use crate::readers::ReadOn;
use crate::resolve::{self, RepoEnv};
use crate::worktree::WorktreeManager;
use crate::{executor, knobs, learned, sizing};
use archon_core::autonomy::MergeMode;

mod advice;

pub(super) async fn enqueue(
    ctx: &DaemonContext,
    req: EnqueueRequest,
    by: Authority,
) -> Result<Reply, ArchonError> {
    let set_budget = req.budget_usd.is_some();
    let item = enqueue_item(ctx, req, by).await?;
    let notices = advice::notices(&item);
    if notices.is_empty() {
        return Ok(item_reply(ctx, item, set_budget).await);
    }
    let budgets_off = budget_unenforced(ctx, &item, set_budget);
    Ok(Reply::EnqueueAdvised {
        item: Box::new(item),
        notices,
        budgets_off,
    })
}

pub(super) async fn enqueue_item(
    ctx: &DaemonContext,
    mut req: EnqueueRequest,
    by: Authority,
) -> Result<QueueItem, ArchonError> {
    check_enqueue_request(&req)?;
    let (env, mut resolved) = enqueue_context(ctx, &req).await?;
    let key = req
        .idempotency_key
        .as_deref()
        .filter(|k| !k.trim().is_empty());
    let target = (req.onto.as_ref(), !req.depends_on.is_empty());
    let replay = match key {
        Some(key) => ctx
            .store
            .lock()
            .await
            .enqueue_replay(key, target.0)?
            .map(|r| (key, r)),
        None => None,
    };
    let named_intent = req.intent.is_some();
    let (intent, onto) = enqueue_destination(
        ctx,
        (&env, &resolved.spec),
        &req,
        replay.as_ref().map(|(_, r)| r),
    )
    .await?;
    req.intent = intent;
    if req.intent.is_some()
        || matches!(
            resolved.autonomy.proposal,
            archon_core::autonomy::ProposalMode::Lavish | archon_core::autonomy::ProposalMode::Live
        )
    {
        resolved.spec = archon_pipeline::acceptance::augment(&resolved.spec)?;
    }
    let asked = Asked {
        autonomy: req.autonomy,
        model_plan: req.model_plan.clone(),
        inherited_intent: !named_intent && req.intent.is_some(),
    };
    let mut item = unplanned_item(&req, (&env, &resolved), onto);
    let legacy = replay.as_ref().and_then(|(_, r)| r.legacy_plan.as_ref());
    if replay.is_none() || legacy.is_some() {
        plan_enqueued(ctx, &req, (&env, &resolved), &mut item, by, legacy).await?;
    }
    if let Some((key, replay)) = replay {
        return required_replay(ctx, target.0, &item, (key, &asked), &replay.item).await;
    }
    require_scope_source(by, req.request_excerpt.is_some() || req.intent.is_some())?;
    let stored = store_enqueued(ctx, (&env, &resolved.spec), target, &item, (key, &asked)).await?;
    assert!(
        stored.id == item.id || key.is_some(),
        "only a key returns an older item"
    );
    ctx.dispatch.notify_one();
    Ok(stored)
}

fn check_enqueue_request(req: &EnqueueRequest) -> Result<(), ArchonError> {
    check_enqueue(&req.title, &req.brief, &req.tags, req.budget_usd)?;
    if let Some(excerpt) = &req.request_excerpt {
        archon_core::queue::check_scope_text("request_excerpt", excerpt)?;
    }
    Ok(())
}

pub(super) fn require_scope_source(by: Authority, retained: bool) -> Result<(), ArchonError> {
    if by == Authority::Orchestrator && !retained {
        return Err(ArchonError::Invalid(
            "an orchestrator enqueue needs request_excerpt with the exact relevant request text, or a bound approved intent".into(),
        ));
    }
    Ok(())
}

/// Only a fresh enqueue consults the destination for an inherited intent.
async fn enqueue_destination(
    ctx: &DaemonContext,
    (env, spec): (&RepoEnv, &PipelineSpec),
    req: &EnqueueRequest,
    replay: Option<&EnqueueReplay>,
) -> Result<(Option<IntentBinding>, Option<OntoPullRequest>), ArchonError> {
    let (requested, target) = (req.intent.as_ref(), req.onto.as_ref());
    if let Some(replay) = replay {
        let intent = if requested.is_none() && target.is_some() {
            replay.intent.clone()
        } else {
            resolve_intent(ctx, requested, None).await?
        };
        return Ok((intent, None));
    }
    let intent = resolve_intent(ctx, requested, target).await?;
    let onto = if local_onto(env, target).is_some() {
        None
    } else {
        freeze_onto(ctx, env, spec, target, !req.depends_on.is_empty()).await?
    };
    let intent = resolve_pull_request_intent(ctx, intent.as_ref(), onto.as_ref()).await?;
    Ok((intent, onto))
}

/// The item `req` asks for, before routing and the model plan: what a
/// replay of its idempotency key is compared by.
fn unplanned_item(
    req: &EnqueueRequest,
    (env, resolved): (&RepoEnv, &knobs::Resolved),
    onto: Option<OntoPullRequest>,
) -> QueueItem {
    assert!(
        !req.title.trim().is_empty(),
        "check_enqueue refused a blank title"
    );
    let now = archon_core::now();
    QueueItem {
        scope: Box::new(archon_core::brief::BriefScope::submitted(
            req.request_excerpt.clone(),
        )),
        intent: req.intent.clone().map(Box::new),
        onto: onto.map(Box::new),
        id: QueueItemId::new(),
        repo: env.repo.as_ref().map(|r| r.id.clone()),
        pipeline: resolved.pipeline.clone(),
        title: req.title.trim().to_owned(),
        brief: req.brief.clone(),
        priority: req.priority,
        dependencies: req.depends_on.clone(),
        tags: req.tags.clone(),
        model_plan: PlannedPlan::default(),
        model_reasons: req.model_reasons.clone(),
        budget_usd: req.budget_usd,
        stage_timeouts: req.stage_timeouts.clone(),
        deadline: req.deadline,
        autonomy: resolved.autonomy,
        origin: req.origin.clone(),
        supersedes: None,
        fresh_retries: 0,
        routed_provider: None,
        provider_switch: None,
        initiative: None,
        risk: None,
        state: QueueState::Queued,
        created_at: now,
        updated_at: now,
    }
}

/// The plan `req` asks for, filled and checked. A model `legacy`, the plan a
/// fingerprint from before `asked_plan` keeps, holds at the same place is not
/// checked against the catalog again: that plan is only replayed, never stored.
async fn enqueue_plan(
    ctx: &DaemonContext,
    req: &EnqueueRequest,
    (env, resolved): (&RepoEnv, &knobs::Resolved),
    (route, by): (ItemRoute<'_>, Authority),
    legacy: Option<&ModelPlan>,
) -> Result<PlannedPlan, ArchonError> {
    let draft = req.model_plan.clone();
    let reasons = req.model_reasons.as_ref();
    let spec = &resolved.spec;
    let given = resolve_draft(ctx, (env, route), spec, (draft, reasons), (by, legacy)).await?;
    check_stage_timeouts(ctx, &resolved.spec, &req.stage_timeouts)?;
    check_item_deadline(req.deadline, archon_core::now())?;
    let plan = filled_new_plan(ctx, route, env, &resolved.base, spec, given, legacy).await?;
    check_plan(ctx, env, &resolved.spec, &plan)?;
    let budgeted = Budgeted {
        budget_usd: req.budget_usd,
        review: resolved.autonomy.review,
        repo: env.repo.as_ref(),
    };
    check_budget_models(ctx, env, route.id, &resolved.spec, (&plan, &budgeted))?;
    check_reasons(&resolved.spec, req.model_reasons.as_ref())?;
    Ok(plan)
}

pub(super) async fn resolve_intent(
    ctx: &DaemonContext,
    requested: Option<&archon_core::intent::IntentBinding>,
    onto: Option<&OntoTarget>,
) -> Result<Option<archon_core::intent::IntentBinding>, ArchonError> {
    let store = ctx.store.lock().await;
    let inherited = match onto {
        Some(OntoTarget::Item(id)) => store.item(id)?.intent.map(|binding| *binding),
        _ => None,
    };
    let requested = requested.map(|b| explicit(&store, b)).transpose()?;
    let inherited = inherited.map(|b| explicit(&store, &b)).transpose()?;
    if requested.is_some() && inherited.is_some() && requested != inherited {
        return Err(ArchonError::Invalid(
            "onto item has a different approved intent".into(),
        ));
    }
    Ok(requested.or(inherited))
}

/// `binding` checked against its stored ledger, with its selection spelled out.
fn explicit(
    store: &archon_queue::Store,
    binding: &archon_core::intent::IntentBinding,
) -> Result<archon_core::intent::IntentBinding, ArchonError> {
    let record = store.approved_intent(binding)?.ok_or_else(|| {
        ArchonError::NotFound(format!(
            "approved intent {} version {}",
            binding.id, binding.version
        ))
    })?;
    let explicit = record.explicit_binding(binding)?;
    assert!(!explicit.requirements.is_empty());
    assert_eq!(
        (&explicit.id, explicit.version),
        (&binding.id, binding.version)
    );
    Ok(explicit)
}

pub(super) async fn resolve_pull_request_intent(
    ctx: &DaemonContext,
    requested: Option<&archon_core::intent::IntentBinding>,
    onto: Option<&archon_core::pull_request::OntoPullRequest>,
) -> Result<Option<archon_core::intent::IntentBinding>, ArchonError> {
    let Some(onto) = onto else {
        return Ok(requested.cloned());
    };
    let reference = archon_core::protocol::GithubRef {
        host: onto.pr.host.clone(),
        repo: onto.pr.repository.clone(),
        number: onto.pr.number,
        kind: archon_core::protocol::GithubKind::PullRequest,
    };
    let store = ctx.store.lock().await;
    let mut inherited = requested.map(|b| explicit(&store, b)).transpose()?;
    for link in store.issue_items(&reference)? {
        let Some(binding) = store.item(&link.item)?.intent.map(|binding| *binding) else {
            continue;
        };
        let binding = explicit(&store, &binding)?;
        if inherited.as_ref().is_some_and(|known| known != &binding) {
            return Err(ArchonError::Invalid(
                "pull request has conflicting approved intents".into(),
            ));
        }
        inherited = Some(binding);
    }
    Ok(inherited)
}

/// `Reply::Item`, or `ItemBudgetsOff` when the change set a budget that
/// is not enforced while budgets are off for the item's repository.
pub(super) async fn item_reply(ctx: &DaemonContext, item: QueueItem, set_budget: bool) -> Reply {
    match budget_unenforced(ctx, &item, set_budget) {
        true => Reply::ItemBudgetsOff(item),
        false => Reply::Item(item),
    }
}

fn budget_unenforced(ctx: &DaemonContext, item: &QueueItem, set_budget: bool) -> bool {
    set_budget && !resolve::item_caps(ctx, item.repo.as_ref()).budgets_enabled
}

async fn enqueue_context(
    ctx: &DaemonContext,
    req: &EnqueueRequest,
) -> Result<(RepoEnv, knobs::Resolved), ArchonError> {
    let repo = match &req.repo {
        Some(reference) => Some(ctx.store.lock().await.repo(reference)?),
        None => None,
    };
    let env = RepoEnv::new(repo)?;
    if env.repo.is_none() && req.pipeline.is_none() {
        return Err(ArchonError::Invalid(
            "name a pipeline; only repositories have a default one".into(),
        ));
    }
    let resolved = knobs::resolve(ctx, &env, req.pipeline.clone(), &req.autonomy)?;
    check_runs_here(ctx, &env, &resolved.spec).await?;
    assert_eq!(resolved.spec.name(), resolved.pipeline);
    assert!(!resolved.spec.file.stages.is_empty());
    Ok((env, resolved))
}

/// The `onto` target of an enqueue into a `ship = local` repository: with no
/// pull request to deliver into, the item works on the target item's branch.
fn local_onto<'a>(env: &RepoEnv, target: Option<&'a OntoTarget>) -> Option<&'a OntoTarget> {
    let local = env.repo.as_ref().is_some_and(|r| r.ship == ShipMode::Local);
    target.filter(|_| local)
}

/// Store the new `item`, as a fix of the item its local `onto` target names
/// when it has one; a replay of idempotency `key` returns the first item.
async fn store_enqueued(
    ctx: &DaemonContext,
    (env, spec): (&RepoEnv, &PipelineSpec),
    (target, has_dependencies): (Option<&OntoTarget>, bool),
    item: &QueueItem,
    (key, asked): (Option<&str>, &Asked),
) -> Result<QueueItem, ArchonError> {
    let Some(target) = local_onto(env, target) else {
        return ctx.store.lock().await.insert_enqueued(item, key, asked);
    };
    let repo = check_onto(env, spec, has_dependencies)?;
    if spec.file.stages.iter().any(|s| s.kind == StageKind::Team) {
        return Err(ArchonError::Invalid(format!(
            "pipeline {:?} runs a team, whose roles work on branches of their own, so it \
             cannot work on another item's branch; pick a pipeline without a team stage",
            spec.name()
        )));
    }
    assert!(
        item.onto.is_none(),
        "a local repository freezes no pull request"
    );
    executor::onto::local::enqueue(ctx, repo, item, target, (key, asked)).await
}

/// Route and fill a new item, or compare a legacy fingerprint using its original filled plan.
async fn plan_enqueued(
    ctx: &DaemonContext,
    req: &EnqueueRequest,
    (env, resolved): (&RepoEnv, &knobs::Resolved),
    item: &mut QueueItem,
    by: Authority,
    legacy: Option<&ModelPlan>,
) -> Result<(), ArchonError> {
    assert!(
        item.model_plan.plan().0.is_empty(),
        "planning an unfilled item"
    );
    assert!(item.routed_provider.is_none(), "routing a new item");
    crate::learned::prepare_routing(ctx, &item.id, resolved, &req.tags).await?;
    let unrouted = ItemRoute {
        id: &item.id,
        held: None,
    };
    item.routed_provider = routed_provider(ctx, env, unrouted).await?;
    let route = ItemRoute {
        held: item.routed_provider.as_deref(),
        ..unrouted
    };
    let scope = (env, resolved);
    let mut plan = enqueue_plan(ctx, req, scope, (route, by), legacy).await?;
    if let Some(stored) = legacy
        && !same_plan(ctx, plan.plan(), stored).await?
    {
        plan = enqueue_plan(ctx, req, scope, (route, by), None).await?;
    }
    item.model_plan = plan;
    Ok(())
}

/// Whether `filled` is the plan a fingerprint from before `asked_plan` stored,
/// each model read as its canonical id on both sides.
async fn same_plan(
    ctx: &DaemonContext,
    filled: &ModelPlan,
    stored: &ModelPlan,
) -> Result<bool, ArchonError> {
    assert!(!filled.0.is_empty(), "compared once filled");
    assert!(!stored.0.is_empty(), "a legacy fingerprint filled its plan");
    let catalog = learned::catalog(ctx).await?;
    let canonical = |plan: &ModelPlan| {
        let mut plan = plan.clone();
        for choice in plan.0.values_mut().flatten() {
            choice.model = catalog.canonical_alias(&choice.model).clone();
        }
        plan
    };
    Ok(canonical(filled) == canonical(stored))
}

/// Compare the full enqueue fingerprint and return the item with its current destination.
async fn required_replay(
    ctx: &DaemonContext,
    target: Option<&OntoTarget>,
    item: &QueueItem,
    (key, asked): (&str, &Asked),
    first: &QueueItemId,
) -> Result<QueueItem, ArchonError> {
    let target = target.filter(|_| item.onto.is_none());
    let stored = ctx
        .store
        .lock()
        .await
        .replayed_enqueue(item, key, (asked, target))?;
    let stored = stored.filter(|stored| &stored.id == first).ok_or_else(|| {
        ArchonError::Unavailable(format!(
            "idempotency key {key:?} was released while its request was checked; send it again"
        ))
    })?;
    assert_ne!(stored.id, item.id, "a replay returns the earlier item");
    Ok(stored)
}

/// The pull request `target` names, frozen; `None` without a target. An
/// item that delivers into one is stacked on nothing else, and its pipeline
/// works in a worktree, which starts from the frozen head.
pub(super) async fn freeze_onto(
    ctx: &DaemonContext,
    env: &RepoEnv,
    spec: &PipelineSpec,
    target: Option<&OntoTarget>,
    has_dependencies: bool,
) -> Result<Option<OntoPullRequest>, ArchonError> {
    let Some(target) = target else {
        return Ok(None);
    };
    let repo = check_onto(env, spec, has_dependencies)?;
    let review_only = !spec.delivers();
    let frozen = executor::onto::freeze(ctx, repo, target, review_only).await?;
    assert_eq!(&frozen.target, target, "frozen as asked");
    assert_eq!(
        frozen.review_only, review_only,
        "frozen as the pipeline works"
    );
    Ok(Some(frozen))
}

/// The repository of an item queued `onto` existing work, which starts in a
/// worktree from that work's head and so stacks on nothing else.
fn check_onto<'a>(
    env: &'a RepoEnv,
    spec: &PipelineSpec,
    has_dependencies: bool,
) -> Result<&'a Repo, ArchonError> {
    if has_dependencies {
        return Err(onto_with_dependencies());
    }
    if spec.file.pipeline.workspace != WorkspaceMode::Worktree {
        return Err(ArchonError::Invalid(format!(
            "pipeline {:?} does not work in a worktree, so it cannot start from the head of \
             the work `onto` names; pick a pipeline that does",
            spec.name()
        )));
    }
    env.repo.as_ref().ok_or_else(|| {
        ArchonError::Invalid("`onto` needs a repository whose work it continues".into())
    })
}

fn onto_with_dependencies() -> ArchonError {
    ArchonError::Invalid(
        "an item queued `onto` a pull request or branch starts from its head, so it cannot also \
         stack on dependencies; queue it once they have succeeded"
            .into(),
    )
}

pub(super) async fn list(ctx: &DaemonContext, query: &ItemQuery) -> Result<Reply, ArchonError> {
    Ok(Reply::Items(ctx.read_store().await?.items(query)?))
}

/// Viewing an item reads its outcome: what the notification center holds for
/// it, or is yet to be posted for it, is resolved in feed order, so the center
/// counts only what needs action. Only a settled item asks, so a blocker still
/// awaiting its answer stays; it asks once per feed head.
async fn mark_viewed(ctx: &DaemonContext, id: &QueueItemId) -> Result<(), ArchonError> {
    let key = format!(
        "{}{id}",
        archon_queue::store::keys::NOTIFICATION_CENTER_VIEWED
    );
    let asked = {
        let store = ctx.read_store().await?;
        let head = store.last_feed_seq()?.to_string();
        let settled = store.item(id)?.state.is_terminal();
        let unasked = store.kv_get(&key)?.as_deref() != Some(head.as_str());
        settled && unasked
    };
    if !asked {
        return Ok(());
    }
    // A read never waits on a busy writer: a later view at this head asks again.
    let Ok(mut store) = ctx.store.try_lock() else {
        return Ok(());
    };
    let cleared = store.append_feed(
        super::operator::clearing(Some(id.clone())),
        archon_core::now(),
    )?;
    let head = store.last_feed_seq()?;
    assert_eq!(head, cleared.seq, "the clearing line is the feed head");
    store.kv_set(&key, &head.to_string())?;
    drop(store);
    crate::feed::publish(ctx, vec![cleared]);
    Ok(())
}

pub(super) async fn get(ctx: &DaemonContext, id: &QueueItemId) -> Result<Reply, ArchonError> {
    mark_viewed(ctx, id).await?;
    let view = ItemDetailView::read(ctx, id).await?;
    let store = ctx.read_store().await?;
    let detail = view.build(ctx, &store, store.item(id)?)?;
    Ok(Reply::ItemDetail(Box::new(detail)))
}

/// Gather the parts of item detail that need async reads before holding the store.
#[derive(Debug)]
pub(crate) struct ItemDetailView {
    waiting: super::waiting::WaitingView,
    defaults: PlanDefaults,
    stage_warnings: Vec<StageWarning>,
    acceptance: archon_core::acceptance::AcceptanceReadiness,
}

impl ItemDetailView {
    async fn read(ctx: &DaemonContext, id: &QueueItemId) -> Result<Self, ArchonError> {
        let waiting = super::waiting::WaitingView::read(ctx).await?;
        let defaults = plan_defaults(ctx, id).await?;
        let stage_warnings =
            crate::inbox_health::warnings(ctx, archon_core::now(), Some(id)).await?;
        assert!(stage_warnings.iter().all(|warning| &warning.item == id));
        let item = ctx.read_store().await?.item(id)?;
        assert_eq!(&item.id, id);
        let acceptance = executor::acceptance::readiness(ctx, &item, ReadOn::Reader).await?;
        Ok(Self {
            waiting,
            defaults,
            stage_warnings,
            acceptance,
        })
    }

    pub(crate) async fn for_amendment(
        ctx: &DaemonContext,
        id: &QueueItemId,
        text: Option<&str>,
    ) -> Result<Option<Self>, ArchonError> {
        if text.is_some() {
            return Self::read(ctx, id).await.map(Some);
        }
        Ok(None)
    }

    pub(crate) fn project_amendment(
        &self,
        ctx: &DaemonContext,
        store: &archon_queue::Store,
        mut item: QueueItem,
        patch: Option<&ItemPatch>,
    ) -> Result<ItemDetail, ArchonError> {
        assert!(item.scope.version() >= 2);
        if let Some(patch) = patch {
            assert!(patch.brief_append.is_none() && patch.model_plan.is_none());
            apply_patch(&mut item, patch.clone(), None)?;
        }
        self.build(ctx, store, item)
    }

    /// Read the stored detail while substituting an item that is still being planned.
    fn build(
        &self,
        ctx: &DaemonContext,
        store: &archon_queue::Store,
        item: QueueItem,
    ) -> Result<ItemDetail, ArchonError> {
        let id = &item.id;
        let estimates = ctx.config.limits.count_estimated_cost;
        let mut runs = store.runs_for_item(id)?;
        let mut stages = Vec::new();
        let mut delegations = BTreeMap::new();
        // Ledger costs include stage descendants, even after the run has settled.
        for run in &mut runs {
            let mut run_stages = store.stage_runs(&run.id)?;
            for stage in &mut run_stages {
                if let Some(delegation) = super::stages::charge(store, stage, estimates)? {
                    delegations.insert(stage.id.clone(), delegation);
                }
            }
            run.cost_usd = store.spend_for_run(&run.id, estimates)?;
            stages.extend(run_stages);
        }
        let gates = store.gates_for_item(id)?;
        assert!(runs.iter().all(|run| &run.item == id));
        assert!(gates.iter().all(|gate| &gate.item == id));
        let waiting_on = super::item_views::waiting_on(store, &item, &runs, &stages)?;
        let (default_efforts, worker_policies, workspace) = &self.defaults;
        let branch = run_branch(ctx, store, &item, runs.last())?;
        Ok(ItemDetail {
            dependencies: executor::dependency_kind::links(store, &item, (&branch, *workspace))?,
            acceptance: self.acceptance.clone(),
            plan_origins: item.model_plan.origins(id),
            default_efforts: default_efforts.clone(),
            worker_policies: worker_policies.clone(),
            stage_notes: executor::stage_note::read(store, &stages)?,
            switched_to: executor::steer::switched_to(store, &item)?,
            steers: executor::steer::records(store, id)?,
            waiting_reason: self.waiting.reason(store, &item, waiting_on.as_ref())?,
            waiting_on,
            spent_usd: store.spend_for_item(id, estimates)?,
            merges: store.merges_for_item(id)?,
            stage_warnings: self.stage_warnings.clone(),
            clarifications: crate::clarifications::records(store, Some(id), false)?,
            message_caps: crate::agent_messages::caps(store, Some(id))?,
            item,
            runs,
            stages,
            gates,
            delegations,
        })
    }
}

pub(crate) fn check_amended_detail(detail: ItemDetail) -> Result<(), ArchonError> {
    assert!(detail.item.scope.version() >= 2);
    check_amendment_reply(&ServerFrame::Reply {
        id: u64::MAX,
        result: Ok(Reply::ItemDetail(Box::new(detail))),
    })
}

type PlanDefaults = (
    BTreeMap<String, Effort>,
    BTreeMap<String, WorkerPolicy>,
    Option<WorkspaceMode>,
);

/// The branch a live or finished run checked out, or a new start would use.
fn run_branch(
    ctx: &DaemonContext,
    store: &archon_queue::Store,
    item: &QueueItem,
    newest: Option<&PipelineRun>,
) -> Result<String, ArchonError> {
    if let Some(run) = newest.filter(|run| {
        (!run.state.is_terminal() || item.state.is_terminal()) && !run.branch.is_empty()
    }) {
        assert_eq!(run.item, item.id, "the item's own run");
        return Ok(run.branch.clone());
    }
    if let Some(fix) = store.stack_fix(&item.id)? {
        assert!(!fix.branch.is_empty(), "a fix names its owner's branch");
        return Ok(fix.branch);
    }
    let manager = WorktreeManager::new(
        ctx.paths.worktrees.clone(),
        ctx.config.worktrees.branch_prefix.clone(),
    );
    Ok(manager.branch_name(&item.id, &item.title, item.fresh_retries))
}

/// The default effort of every key the item's plan names, the worker policy
/// of each stage whose lead may delegate, within the model policy in force,
/// and the pipeline's workspace; empty and `None` when its pipeline can no
/// longer be loaded, which the plan alone already shows.
async fn plan_defaults(ctx: &DaemonContext, id: &QueueItemId) -> Result<PlanDefaults, ArchonError> {
    let (item, catalog) = {
        let store = ctx.read_store().await?;
        (store.item(id)?, store.model_catalog())
    };
    let (env, spec) = match item_pipeline(ctx, &item).await {
        Ok((env, _, spec)) => (env, spec),
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            tracing::warn!(%id, %error, "plan defaults not shown: pipeline unavailable");
            return Ok(Default::default());
        }
    };
    let keys = item.model_plan.0.keys();
    let efforts = keys
        .filter_map(|key| Some((key.clone(), spec.default_effort(key)?)))
        .collect();
    let yolo = item.autonomy.tools == archon_core::autonomy::ToolsMode::Yolo;
    // As a spawn now would send it: narrowed to the model policy in force.
    let models = env.resolved_policy(ctx);
    let delegating = spec
        .file
        .stages
        .iter()
        .filter(|stage| yolo || stage.allow_delegation || spec.holds_review(stage));
    let policies = delegating
        .filter_map(|stage| {
            let planned = spec.worker_policy(stage, &item.model_plan)?;
            let lead = item
                .model_plan
                .choices_for(&stage.id)
                .and_then(|c| c.first());
            let narrowed = planned.within(&models, &catalog, lead.map(|c| &c.model));
            Some((stage.id.clone(), narrowed.policy))
        })
        .collect();
    Ok((efforts, policies, Some(spec.file.pipeline.workspace)))
}

/// Priority, tags, budget and dependencies change any time before success;
/// the model plan and the brief here only while no run is starting or running.
/// Autonomy knobs change within the ceiling ([`revise`]); after success only
/// they may change.
pub(super) async fn update(
    ctx: &DaemonContext,
    id: &QueueItemId,
    patch: ItemPatch,
    by: Authority,
) -> Result<Reply, ArchonError> {
    update_within(ctx, id, patch, (Ceiling::Enforced, by)).await
}

/// [`update`] with the ceiling `ceiling` says bounds the autonomy knobs.
pub(super) async fn update_within(
    ctx: &DaemonContext,
    id: &QueueItemId,
    patch: ItemPatch,
    (ceiling, by): (Ceiling, Authority),
) -> Result<Reply, ArchonError> {
    check_patch_values(&patch)?;
    let current = ctx.store.lock().await.item(id)?;
    if matches!(current.state, QueueState::Succeeded { .. }) && patch.autonomy.is_some() {
        return after_success(ctx, current, patch, ceiling).await;
    }
    let prepared = prepare_update(ctx, current, patch, (ceiling, by)).await?;
    let stored = {
        let mut table = ctx.runs.lock().await;
        let storing: executor::steer::Erased<'_, _> =
            Box::pin(store_prepared(ctx, &mut table, id, prepared));
        storing.await?
    };
    Ok(finish_update(ctx, id, stored).await)
}

/// What became of an update made in the same hold of the run table as a steer.
pub(super) enum SteeredUpdate {
    Stored(Box<Stored>),
    /// The steer ended the run (a skipped stage can leave the next one
    /// nothing to run), so the patch is applied by [`update`] afterwards.
    RunEnded(Box<ItemPatch>),
}

/// [`update`] of an item whose live run the caller just steered, with the
/// run table it still holds: no stage of the run starts between the two.
pub(super) async fn update_steered(
    ctx: &DaemonContext,
    table: &mut executor::RunTable,
    id: &QueueItemId,
    (patch, by): (ItemPatch, Authority),
) -> Result<SteeredUpdate, ArchonError> {
    check_patch_values(&patch)?;
    let current = ctx.store.lock().await.item(id)?;
    assert_eq!(&current.id, id, "the store returns the item asked for");
    if !matches!(current.state, QueueState::Running { .. }) {
        return Ok(SteeredUpdate::RunEnded(Box::new(patch)));
    }
    let prepared = prepare_update(ctx, current, patch, (Ceiling::Enforced, by)).await?;
    let stored = Box::pin(store_prepared(ctx, table, id, prepared)).await?;
    Ok(SteeredUpdate::Stored(Box::new(stored)))
}

fn check_patch_values(patch: &ItemPatch) -> Result<(), ArchonError> {
    check_item_budget(patch.budget_usd)?;
    check_item_deadline(patch.deadline, archon_core::now())?;
    if let Some(tags) = &patch.tags {
        check_tags(tags)?;
    }
    if let Some(title) = &patch.title {
        check_title(title)?;
    }
    Ok(())
}

/// A checked update of an item, owning what it was checked with.
struct Prepared {
    patch: ItemPatch,
    detail_view: Option<ItemDetailView>,
    plan: Option<learned::FilledPlan>,
    revision: Option<revise::Revision>,
    resizing: Option<RepoEnv>,
    replaces_plan: bool,
    by: Authority,
}

/// Check `patch` of `current` and resolve what it changes; nothing is stored.
async fn prepare_update(
    ctx: &DaemonContext,
    current: QueueItem,
    mut patch: ItemPatch,
    (ceiling, by): (Ceiling, Authority),
) -> Result<Prepared, ArchonError> {
    let revision = match patch.autonomy.take() {
        Some(knobs) => Some(revise::prepare(ctx, &current, &knobs, ceiling).await?),
        None => None,
    };
    if revision.as_ref().is_some_and(|r| r.restages()) && patch.model_plan.is_some() {
        return Err(ArchonError::Invalid(
            "autonomy that changes the stages and model_plan are sent apart: the plan is for \
             the stages the item has when it arrives"
                .into(),
        ));
    }
    let replaces_plan = patch.model_plan.is_some();
    let review = revision
        .as_ref()
        .map_or(current.autonomy.review, |r| r.after.review);
    let plan = check_update_plan(ctx, &current, &mut patch, (review, by)).await?;
    assert!(
        patch.model_plan.is_none(),
        "the plan is taken out to be filled"
    );
    assert_eq!(plan.is_some(), replaces_plan, "a given plan is filled");
    let resizing = resizing_env(ctx, &current, &patch, review).await?;
    let detail_view =
        ItemDetailView::for_amendment(ctx, &current.id, patch.brief_append.as_deref()).await?;
    Ok(Prepared {
        patch,
        detail_view,
        plan,
        revision,
        resizing,
        replaces_plan,
        by,
    })
}

/// Fill and check the model plan `patch` gives `current`, and check its
/// budget, reasons and stage timeouts against the plan it leaves.
async fn check_update_plan(
    ctx: &DaemonContext,
    current: &QueueItem,
    patch: &mut ItemPatch,
    (review, by): (archon_core::autonomy::ReviewLevel, Authority),
) -> Result<Option<learned::FilledPlan>, ArchonError> {
    let replaces_plan = patch.model_plan.is_some();
    let budget_changes =
        patch.budget_usd.is_some() || replaces_plan || review != current.autonomy.review;
    if !replaces_plan {
        check_kept_reviewers(ctx, current).await?;
    }
    if !budget_changes && patch.model_reasons.is_none() && patch.stage_timeouts.is_empty() {
        return Ok(None);
    }
    let mut plan = None;
    let (env, base, spec) = item_pipeline(ctx, current).await?;
    // The patch may set the review level its reviewer plan is checked at.
    let spec = at_review_level(spec, review);
    if let Some(draft) = patch.model_plan.take() {
        let route = ItemRoute::new(current);
        let reasons = patch.model_reasons.as_ref();
        let given = resolve_draft(ctx, (&env, route), &spec, (draft, reasons), (by, None)).await?;
        let filled = filled_plan(ctx, route, &env, &base, &spec, given, None).await?;
        check_plan(ctx, &env, &spec, &filled.plan)?;
        plan = Some(filled);
    }
    if budget_changes {
        let budgeted = Budgeted {
            budget_usd: patch.budget_usd.or(current.budget_usd),
            review,
            repo: env.repo.as_ref(),
        };
        let checked = plan
            .as_ref()
            .map_or(&current.model_plan, |filled| &filled.plan);
        check_budget_models(ctx, &env, &current.id, &spec, (checked, &budgeted))?;
    }
    check_reasons(&spec, patch.model_reasons.as_ref())?;
    check_stage_timeouts(ctx, &spec, &patch.stage_timeouts)?;
    Ok(plan)
}

/// The reviewers an update keeps are still within the item's model policy,
/// which may have narrowed since they were planned; a new plan replaces them.
async fn check_kept_reviewers(ctx: &DaemonContext, current: &QueueItem) -> Result<(), ArchonError> {
    let plan = &current.model_plan;
    let reviewers = plan.0.keys().any(|key| key.ends_with(REVIEWERS_KEY_SUFFIX));
    if !reviewers {
        return Ok(());
    }
    let env = RepoEnv::load(ctx, current.repo.as_ref()).await?;
    let policy = env.resolved_policy(ctx);
    let reach = match plan.catalog_check.as_deref() {
        Some(CatalogCheck::Deferred { .. }) => PolicyReach::Pending,
        _ => PolicyReach::Full,
    };
    archon_pipeline::reviewer_plan::check_reviewer_policy(plan, (&policy, reach))
}

/// An update as stored, with what is owed after the run table is let go.
pub(super) struct Stored {
    item: QueueItem,
    /// Its model plan before the update, read in the lock that stored it.
    before: ModelPlan,
    follow: Option<executor::FollowUp>,
    revision: Option<revise::Revision>,
    amendment: Option<String>,
    set_budget: bool,
}

async fn store_prepared(
    ctx: &DaemonContext,
    table: &mut executor::RunTable,
    id: &QueueItemId,
    prepared: Prepared,
) -> Result<Stored, ArchonError> {
    let amendment = prepared.patch.brief_append.clone();
    let set_budget = prepared.patch.budget_usd.is_some();
    let update = Update {
        patch: prepared.patch,
        detail_view: prepared.detail_view.as_ref(),
        plan: prepared.plan,
        revision: prepared.revision.as_ref(),
        resizing: prepared.resizing.as_ref(),
        replaces_plan: prepared.replaces_plan,
        by: steered_by(prepared.by),
    };
    let (item, before, follow) = store_update(ctx, table, id, update).await?;
    assert_eq!(&item.id, id, "the item updated");
    Ok(Stored {
        item,
        before,
        follow,
        revision: prepared.revision,
        amendment,
        set_budget,
    })
}

/// Tell what `stored` changed and do the Aether work it owes, with the run
/// table let go; the reply to the update.
pub(super) async fn finish_update(ctx: &DaemonContext, id: &QueueItemId, stored: Stored) -> Reply {
    assert_eq!(&stored.item.id, id, "the item updated");
    if let Some(text) = stored.amendment {
        note_amendment(ctx, id, &text, "update_item").await;
    }
    if let Some(revision) = stored.revision.filter(|r| r.changes()) {
        let text = format!("Autonomy of {id} changed: {}.", revision.describe());
        post_note(ctx, id, &text).await;
    }
    if let Some(follow) = stored.follow {
        executor::steer::follow_resized(ctx, id, follow).await;
    }
    ctx.dispatch.notify_one();
    let running = matches!(stored.item.state, QueueState::Running { .. });
    let adoption = match running {
        // A running attempt keeps what an update changed; its next attempt takes it.
        true => executor::steer::adoptions(&stored.before, stored.item.model_plan.plan(), &[]),
        false => Vec::new(),
    };
    let reply = item_reply(ctx, stored.item, stored.set_budget).await;
    super::steer::with_adoption(reply, adoption)
}

/// A checked update of an item, ready to store.
struct Update<'a> {
    patch: ItemPatch,
    detail_view: Option<&'a ItemDetailView>,
    /// The patch's `model_plan`, resolved and filled.
    plan: Option<learned::FilledPlan>,
    revision: Option<&'a revise::Revision>,
    /// Set when the patch changes what the sizer reads of the item.
    resizing: Option<&'a RepoEnv>,
    replaces_plan: bool,
    by: archon_core::steer::SteeredBy,
}

/// Store `update` of item `id` in one write, the efforts of the stages it
/// has not started sized again with it, and rebuild the driver of its live
/// run from that. All under the caller's run table: no stage starts in
/// between, and a run merging its roles refuses a re-sizing before anything
/// changes. A plan never sized is not sized by an update, so needs neither.
async fn store_update(
    ctx: &DaemonContext,
    table: &mut executor::RunTable,
    id: &QueueItemId,
    update: Update<'_>,
) -> Result<(QueueItem, ModelPlan, Option<executor::FollowUp>), ArchonError> {
    let sized = ctx
        .store
        .lock()
        .await
        .item(id)?
        .model_plan
        .sizing()
        .is_some();
    let live = match update.resizing.filter(|_| sized) {
        Some(_) => executor::steer::resizable_run(ctx, table, id).await?,
        None => None,
    };
    let by = update.by;
    let (item, before, resized) = {
        let mut store = ctx.store.lock().await;
        let before = store.item(id)?.model_plan.plan().clone();
        let (item, resized) = write_update(ctx, (&mut store, table), id, update)?;
        assert!(!resized || sized, "only a sized plan is sized again");
        let live = live.as_ref().filter(|_| resized);
        if let Some(run) = live {
            let plans = (&before, item.model_plan.plan());
            executor::steer::record_resized(&mut store, run, by, plans)?;
        }
        (item, before, resized)
    };
    let running = |run: &archon_core::run::PipelineRun| {
        item.state
            == QueueState::Running {
                run: run.id.clone(),
            }
    };
    let Some(run) = live.filter(|run| resized && running(run)) else {
        return Ok((item, before, None));
    };
    let follow = executor::steer::rebuild_resized(ctx, table, run, by).await?;
    Ok((item, before, Some(follow)))
}

/// Patch item `id` as `update` says and store it, with the caller's locks.
/// `true` when the efforts of the stages it has not started were sized again.
fn write_update(
    ctx: &DaemonContext,
    (store, table): (&mut archon_queue::Store, &executor::RunTable),
    id: &QueueItemId,
    update: Update<'_>,
) -> Result<(QueueItem, bool), ArchonError> {
    let mut item = store.item(id)?;
    let ran = !store.runs_for_item(id)?.is_empty();
    check_patchable(&item, &update.patch, (update.replaces_plan, ran))?;
    let sizer = update.resizing.map(|env| env.resolved_policy(ctx));
    if let Some(policy) = &sizer {
        let tags = update.patch.tags.as_deref();
        check_sized_while_starting((&ctx.config, policy), &item, tags)?;
    }
    let before = sizing::Inputs::of(&item);
    if let Some(revision) = update.revision {
        revise::apply(store, table, &mut item, revision)?;
    }
    let (plan, routing) = update
        .plan
        .map(|filled| (Some(filled.plan), filled.routing))
        .unwrap_or_default();
    apply_patch(&mut item, update.patch, plan)?;
    item.settle_sizing(archon_core::now());
    // The run starting a dispatching item has read its plan: it is sized as it stands.
    let started = match &item.state {
        QueueState::Running { run } => {
            Some(executor::steer::started_stages(&store.stage_runs(run)?))
        }
        state if state.is_active() => None,
        _ => Some(Default::default()),
    };
    let resized = match (&sizer, &started) {
        (Some(policy), Some(started)) => {
            sizing::resize((&ctx.config, policy), &mut item, started, &before)
        }
        _ => false,
    };
    item.updated_at = archon_core::now().max(item.updated_at);
    if let Some(view) = update.detail_view {
        check_amended_detail(view.project_amendment(ctx, store, item.clone(), None)?)?;
    }
    match update.revision {
        Some(revision) => revision.save(store, &item, &routing)?,
        None => store.update_item_with_kv(&item, &routing.entries())?,
    }
    assert!(!item.model_plan.has_unsized(), "a stored plan is sized");
    Ok((item, resized))
}

/// Who an item's history names for an update by `by`.
fn steered_by(by: Authority) -> archon_core::steer::SteeredBy {
    use archon_core::steer::SteeredBy;
    assert!(
        matches!(by, Authority::Operator | Authority::Orchestrator),
        "only a request updates an item"
    );
    match by {
        Authority::Orchestrator => SteeredBy::Orchestrator,
        _ => SteeredBy::Operator,
    }
}

/// The repository `current` is sized again under when `patch` changes what
/// the sizer reads of it: its title, tags, brief or review level (`review`
/// is the level the patch leaves it with). `None` when nothing does.
async fn resizing_env(
    ctx: &DaemonContext,
    current: &QueueItem,
    patch: &ItemPatch,
    review: archon_core::autonomy::ReviewLevel,
) -> Result<Option<RepoEnv>, ArchonError> {
    let words = patch.title.is_some() || patch.tags.is_some() || patch.brief_append.is_some();
    if !words && review == current.autonomy.review {
        return Ok(None);
    }
    // Not on `current`'s plan: a plan sized meanwhile is re-read under the run table.
    if !ctx.config.models.effort_sizing() {
        return Ok(None);
    }
    let env = RepoEnv::load(ctx, current.repo.as_ref()).await?;
    assert_eq!(
        env.repo.as_ref().map(|repo| &repo.id),
        current.repo.as_ref()
    );
    Ok(Some(env))
}

/// The run starting a dispatching item has read its plan already, so new
/// `tags` that would size its efforts otherwise are refused until it runs.
fn check_sized_while_starting(
    sizer: (
        &archon_core::config::Config,
        &archon_core::policy::ModelPolicy,
    ),
    item: &QueueItem,
    tags: Option<&[String]>,
) -> Result<(), ArchonError> {
    let Some(tags) = tags.filter(|_| item.state == QueueState::Dispatching) else {
        return Ok(());
    };
    let mut probe = item.clone();
    probe.tags = tags.to_vec();
    let before = sizing::Inputs::of(item);
    if !sizing::resize(sizer, &mut probe, &Default::default(), &before) {
        return Ok(());
    }
    assert_ne!(probe.model_plan.sizing(), item.model_plan.sizing());
    Err(ArchonError::InvalidTransition(format!(
        "the run of item {} is just starting; send its new tags again in a moment, and the \
         stages it has not started are sized for them",
        item.id
    )))
}

/// Whether the update would take the succeeded item's no-change path.
pub(crate) async fn autonomy_in_force(
    ctx: &DaemonContext,
    id: &QueueItemId,
    patch: &archon_core::autonomy::AutonomyPatch,
) -> Result<bool, ArchonError> {
    let item = ctx.store.lock().await.item(id)?;
    let unchanged = revise::unchanged(ctx, &item, patch).await?;
    // Other items can record a new grant even with identical autonomy.
    Ok(matches!(item.state, QueueState::Succeeded { .. }) && unchanged)
}

/// A succeeded item takes an autonomy-only patch. `merge = auto` turns on
/// GitHub's auto-merge of its open pull request, at the reviewed commit
/// only; `merge = manual` withdraws one still owed.
async fn after_success(
    ctx: &DaemonContext,
    current: QueueItem,
    patch: ItemPatch,
    ceiling: Ceiling,
) -> Result<Reply, ArchonError> {
    let id = &current.id;
    let QueueState::Succeeded { run, .. } = &current.state else {
        unreachable!("the caller checked the state");
    };
    let autonomy_only = ItemPatch {
        autonomy: patch.autonomy,
        ..ItemPatch::default()
    };
    if patch != autonomy_only {
        return Err(ArchonError::InvalidTransition(format!(
            "item {id} already succeeded; only its autonomy can change"
        )));
    }
    let knobs = patch.autonomy.expect("the caller checked the patch");
    let revision = revise::prepare(ctx, &current, &knobs, ceiling).await?;
    if !revision.changes() {
        return Ok(Reply::Item(current));
    }
    let mut note = format!("Autonomy of {id} changed: {}.", revision.describe());
    if revision.after.merge == MergeMode::Auto {
        let (_, enabled) = operator_merge::enable_auto_merge(ctx, id).await?;
        note = format!("{note} {enabled}.");
    }
    let item = {
        let _table = ctx.runs.lock().await;
        let mut store = ctx.store.lock().await;
        let mut item = store.item(id)?;
        if item.autonomy != revision.before || item.state != current.state {
            return Err(ArchonError::Unavailable(format!(
                "item {id} changed while its autonomy was updated; send the update again"
            )));
        }
        if revision.after.merge == MergeMode::Manual
            && executor::withdraw_owed_merge(&mut store, run)?
        {
            note.push_str(" Its owed auto-merge was withdrawn.");
        }
        item.autonomy = revision.after;
        item.updated_at = archon_core::now().max(item.updated_at);
        revision.save(&mut store, &item, &Default::default())?;
        item
    };
    post_note(ctx, id, &note).await;
    Ok(Reply::Item(item))
}

/// Refuse a patch `item`'s state does not allow: nothing after success, and
/// no plan or brief while a run is starting, before a steer can reach it.
fn check_patchable(
    item: &QueueItem,
    patch: &ItemPatch,
    (replaces_plan, ran): (bool, bool),
) -> Result<(), ArchonError> {
    let id = &item.id;
    if matches!(item.state, QueueState::Succeeded { .. }) {
        return Err(ArchonError::InvalidTransition(format!(
            "item {id} already succeeded"
        )));
    }
    if patch.title.is_some() && (ran || item.state.is_active()) {
        return Err(ArchonError::InvalidTransition(format!(
            "item {id} has started a run, on a branch named after its title; the title \
             changes only before the first run"
        )));
    }
    let steered = replaces_plan || patch.brief_append.is_some();
    if item.state.is_active() && steered {
        return Err(ArchonError::InvalidTransition(format!(
            "the run of item {id} is just starting; send its new model_plan or brief_append \
             again in a moment, and it is steered into the run"
        )));
    }
    Ok(())
}

/// `plan` is the patch's `model_plan` resolved and filled for the item's pipeline.
fn apply_patch(
    item: &mut QueueItem,
    patch: ItemPatch,
    plan: Option<PlannedPlan>,
) -> Result<(), ArchonError> {
    // First: an empty amendment is refused before anything changes.
    if item.onto.is_some() && !patch.add_depends_on.is_empty() {
        return Err(onto_with_dependencies());
    }
    if let Some(text) = &patch.brief_append {
        item.amend_brief(text, archon_core::now())?;
    }
    if let Some(title) = patch.title {
        item.title = title.trim().to_owned();
    }
    if let Some(priority) = patch.priority {
        item.priority = priority;
    }
    if let Some(plan) = plan {
        item.model_plan = plan;
        item.model_reasons = patch.model_reasons;
    } else if let Some(reasons) = patch.model_reasons {
        item.model_reasons = Some(reasons);
    }
    if let Some(tags) = patch.tags {
        item.tags = tags;
    }
    if let Some(budget) = patch.budget_usd {
        item.budget_usd = Some(budget);
    }
    item.stage_timeouts.extend(patch.stage_timeouts);
    if let Some(deadline) = patch.deadline {
        item.deadline = Some(deadline);
    }
    for dep in patch.add_depends_on {
        if !item.dependencies.contains(&dep) {
            item.dependencies.push(dep);
        }
    }
    Ok(())
}

pub(super) async fn cancel(
    ctx: &DaemonContext,
    id: &QueueItemId,
    reason: Option<String>,
) -> Result<Reply, ArchonError> {
    let item = executor::cancel_item(ctx, id, reason.as_deref().unwrap_or_default()).await?;
    Ok(Reply::Item(item))
}

/// Queue the item that merges `id`'s base branch into its branch.
pub(super) async fn refresh(
    ctx: &DaemonContext,
    id: &QueueItemId,
    asked: executor::refresh::Asked,
    by: Authority,
) -> Result<Reply, ArchonError> {
    let refresh = executor::refresh::refresh_item(ctx, id, asked, by).await?;
    Ok(Reply::Item(refresh))
}

/// What a retry changes besides the item's state.
pub(super) struct Retry {
    pub model_plan: Option<ModelPlanDraft>,
    pub model_reasons: Option<ModelReasons>,
    /// Start from the base branch on a new branch, not in the old worktree.
    pub fresh: bool,
    pub brief_append: Option<String>,
    /// Merged into the item's own, within the configured maximum.
    pub stage_timeouts: BTreeMap<String, u32>,
}

/// `failed | cancelled → queued` (a new run), optionally with a new plan
/// and an amended brief; items it blocked and nothing else blocks are
/// queued again. A fresh retry first sets the item's run worktree aside,
/// so the new run forks a new branch from the base branch.
pub(super) async fn retry(
    ctx: &DaemonContext,
    id: &QueueItemId,
    retry: Retry,
    by: Authority,
) -> Result<Reply, ArchonError> {
    let kept_catalog = match retry.model_plan {
        None => {
            let catalog = learned::request_catalog(ctx).await?;
            Some(if catalog.not_ready_reason().is_some() {
                learned::catalog(ctx).await?
            } else {
                catalog
            })
        }
        Some(_) => None,
    };
    let current = ctx.store.lock().await.item(id)?;
    let replaces_plan = retry.model_plan.is_some();
    let (env, base, spec) = item_pipeline(ctx, &current).await?;
    let provider = routed_provider(ctx, &env, ItemRoute::new(&current)).await?;
    let route = ItemRoute {
        id,
        held: provider.as_deref(),
    };
    let (plan, repaired) = match retry.model_plan {
        Some(draft) => {
            let reasons = retry.model_reasons.as_ref();
            let resolved =
                resolve_draft(ctx, (&env, route), &spec, (draft, reasons), (by, None)).await?;
            (resolved, Vec::new())
        }
        None => {
            let catalog = kept_catalog
                .as_ref()
                .expect("read before loading the kept plan");
            kept_plan_writer(ctx, &current, catalog, (&env, &spec)).await?
        }
    };
    let learned::FilledPlan { plan, routing } =
        filled_plan(ctx, route, &env, &base, &spec, plan, None).await?;
    check_plan(ctx, &env, &spec, &plan)?;
    if replaces_plan {
        let budgeted = Budgeted {
            budget_usd: current.budget_usd,
            review: current.autonomy.review,
            repo: env.repo.as_ref(),
        };
        check_budget_models(ctx, &env, id, &spec, (&plan, &budgeted))?;
    }
    check_reasons(&spec, retry.model_reasons.as_ref())?;
    check_stage_timeouts(ctx, &spec, &retry.stage_timeouts)?;
    check_runs_here(ctx, &env, &spec).await?;
    let detail_view = ItemDetailView::for_amendment(ctx, id, retry.brief_append.as_deref()).await?;
    let review_plan = executor::review_post::plan_retry(ctx, &current, retry.fresh).await?;
    let reserved = match retry.fresh {
        true => {
            let repo = fresh_repo(&env, &spec)?;
            Some(reserve_fresh(ctx, repo, id, review_plan.as_ref()).await?)
        }
        false => None,
    };
    let (item, fresh_note) = {
        let _table = ctx.runs.lock().await;
        let store = ctx.store.lock().await;
        let loaded = store.item(id)?;
        check_retryable(&store, &loaded, retry.fresh)?;
        // Before anything moves: a pass a finish kept since the plan was made refuses the retry.
        executor::review_post::confirm_retry(&store, &loaded, review_plan.as_ref())?;
        if !replaces_plan {
            let mut read = current.model_plan;
            if let Some(catalog) = store.fresh_model_catalog() {
                read.canonicalize_aliases(&catalog);
            }
            check_plan_unchanged(id, &read, &loaded.model_plan)?;
        }
        let mut item = loaded.clone();
        item.model_plan = plan;
        item.routed_provider = provider;
        item.stage_timeouts.extend(retry.stage_timeouts);
        if replaces_plan || retry.model_reasons.is_some() {
            item.model_reasons = retry.model_reasons;
        }
        spec.drop_retired_ship(&mut item.model_plan, item.model_reasons.as_mut());
        if let Some(text) = &retry.brief_append {
            item.amend_brief(text, archon_core::now())?;
        }
        if let Some(view) = detail_view {
            check_amended_detail(view.project_amendment(ctx, &store, item.clone(), None)?)?;
        }
        drop(store);
        // Git runs under the run table on purpose, so run starts and gc passes wait for this one
        // move; without it a gc pass could remove the worktree mid-move, or a second retry move it.
        let fresh = match &reserved {
            Some(reserved) => Some(start_fresh(ctx, &reserved.repo, &mut item).await?),
            None => None,
        };
        let kept = fresh.as_ref().and_then(|f| f.kept.as_deref());
        let mut store = ctx.store.lock().await;
        let now = archon_core::now();
        if item != loaded {
            item.updated_at = now.max(item.updated_at);
        }
        // Decided and dropped under the lock that queues it, so no fresh retry is ever told
        // to deliver a pass, the one planned for or one a finish kept meanwhile.
        let dropped = executor::review_post::confirm_retry(&store, &item, review_plan.as_ref())?;
        let mut queued = store
            .requeue_item_with_kv(&item, now, &dropped, &routing.entries())
            .map_err(|error| match kept {
                Some(kept) => error.with_detail(&format!("the retry was not queued, but: {kept}")),
                None => error,
            })?;
        note_kept_repair(ctx, &mut store, &mut queued, &repaired)?;
        (queued, fresh.map(|f| f.note))
    };
    // Queued under the table: dispatch starts it once the mark goes.
    drop(reserved);
    let review_note = review_plan.map(|plan| plan.note);
    for note in fresh_note.iter().chain(&review_note) {
        post_note(ctx, id, note).await;
    }
    if let Some(text) = &retry.brief_append {
        note_amendment(ctx, id, text, "retry_item").await;
    }
    ctx.dispatch.notify_one();
    Ok(Reply::Item(item))
}

/// The plan a retry of `current` keeps, repaired in `catalog` when it is
/// ready, and the moves that repair made, read before new stages are filled.
async fn kept_plan_writer(
    ctx: &DaemonContext,
    current: &QueueItem,
    catalog: &archon_core::model_tier::ModelCatalog,
    (env, spec): (&RepoEnv, &PipelineSpec),
) -> Result<(PlanWriter, Vec<crate::quota::Moved>), ArchonError> {
    let mut kept = current.clone();
    // A 1.0 item names the ship agent its built-in no longer has; the retry stores the repair.
    spec.drop_retired_ship(&mut kept.model_plan, None);
    let policy = env.resolved_policy(ctx);
    let limits =
        learned::RoutingLimits::new(&ctx.config, &policy, env.max_default_tier(&ctx.config));
    limits.release_below_minima(catalog, spec, &kept.id, &mut kept.model_plan)?;
    let mut moves = Vec::new();
    let plan = if catalog.not_ready_reason().is_some() {
        kept.model_plan.checked_request_catalog(catalog, None)?
    } else {
        let store = ctx.store.lock().await;
        let repaired =
            executor::model_catalog::repair_item(ctx, &store, &kept, catalog, env, spec)?;
        assert_eq!(repaired.id, kept.id, "the kept item's own plan");
        if repaired.model_plan != kept.model_plan {
            let mut before = kept.model_plan.clone();
            before.canonicalize_aliases(catalog);
            let now = repaired.model_plan.plan();
            let before = crate::quota::notice_baseline(Some(before.plan()), now);
            moves = crate::quota::catalog_moves((before, now), now, catalog);
        }
        repaired.model_plan
    };
    let mut writer = PlanWriter::new(&kept.id, archon_core::now());
    let cap = sizing::carried_cap(&ctx.config, &policy);
    writer.carry(&plan, &kept.id, cap, |_| Some(usize::MAX));
    Ok((writer, moves))
}

/// Note on the `queued` retry, and in its feed, the `moves` its kept plan's
/// catalog repair made; dispatch reads the repaired plan and tells nothing.
fn note_kept_repair(
    ctx: &DaemonContext,
    store: &mut archon_queue::Store,
    queued: &mut QueueItem,
    moves: &[crate::quota::Moved],
) -> Result<(), ArchonError> {
    if moves.is_empty() {
        return Ok(());
    }
    assert_eq!(queued.state.kind(), "queued", "noted once queued again");
    let now = queued.model_plan.plan().clone();
    crate::quota::record_moves(ctx, store, queued, (moves, &now), None)?;
    assert!(queued.provider_switch.is_some(), "a move is noted");
    queued.updated_at = archon_core::now().max(queued.updated_at);
    store.update_item(queued)
}

/// A finished item whose restack fix, which works on its branch, is not
/// still to run.
fn check_retryable(
    store: &archon_queue::Store,
    item: &QueueItem,
    fresh: bool,
) -> Result<(), ArchonError> {
    if !item.state.is_terminal() && !item.state.is_model_pin_block() {
        return Err(ArchonError::InvalidTransition(format!(
            "only finished or model-blocked items are retried; {} is {}",
            item.id,
            item.state.kind()
        )));
    }
    if let Some(id) = &item.initiative
        && store.initiative(id)?.initiative.state == InitiativeState::Cancelled
    {
        return Err(ArchonError::InvalidTransition(format!(
            "{} belongs to initiative {id}, which was cancelled, so maintenance would cancel \
             the retry again; run `archon initiatives retry {id}` to retry the whole initiative",
            item.id
        )));
    }
    if store.has_pending_stack_fix(&item.id)? {
        return Err(ArchonError::InvalidTransition(format!(
            "{} has a restack fix still to finish, which works on its branch; retry it once \
             the fix is done, or cancel the fix first",
            item.id
        )));
    }
    check_review_unstacked(store, item, fresh)
}

/// A `review` item whose pass stands, settled or kept for its post, keeps it
/// while another item depends on it: a stack on it ships the contributor's
/// commits on the strength of that pass. Only a retry that delivers its kept
/// post runs again; that pass stands for the dependents meanwhile.
fn check_review_unstacked(
    store: &archon_queue::Store,
    item: &QueueItem,
    fresh: bool,
) -> Result<(), ArchonError> {
    let reviewed = item.onto.as_deref().is_some_and(|onto| onto.review_only);
    if !reviewed {
        return Ok(());
    }
    // A review that succeeded with no pass of its own holds none to keep.
    let stands = executor::onto::holds_pass(store, item)?;
    if !stands && executor::review_post::kept(store, item)?.is_none() {
        return Ok(());
    }
    let dependents = store.dependents(&item.id)?;
    let Some(dependent) = dependents.first() else {
        return Ok(());
    };
    assert_ne!(dependent, &item.id, "no item depends on itself");
    if executor::review_post::delivers_only(store, item, fresh)? {
        return Ok(());
    }
    Err(ArchonError::InvalidTransition(format!(
        "{} passed a review that {dependent} depends on, and a stack on it ships those \
         commits on the strength of that pass; queue a new `review` item onto the pull \
         request to review it again",
        item.id
    )))
}

/// The repository a fresh retry starts again in: only a pipeline that works
/// in a worktree has a branch to start again from the base.
fn fresh_repo(env: &RepoEnv, spec: &PipelineSpec) -> Result<Repo, ArchonError> {
    let workspace = spec.file.pipeline.workspace;
    match (&env.repo, workspace) {
        (Some(repo), WorkspaceMode::Worktree) => Ok(repo.clone()),
        _ => Err(ArchonError::Invalid(format!(
            "pipeline {:?} does not work in a worktree of a repository, so a fresh retry has \
             no base branch to start from; retry it without fresh",
            spec.name()
        ))),
    }
}

/// A fresh retry's repository, and the item's mark that holds dispatch and
/// gc off its worktree from the stack teardown until the item is queued.
struct Reserved {
    repo: Repo,
    _mark: crate::gc::Mark,
}

/// Before a fresh retry touches anything of `item`: it may be retried, and
/// the kept review is still the one `plan` weighed.
fn check_fresh_retry(
    store: &archon_queue::Store,
    item: &QueueItem,
    plan: Option<&executor::review_post::RetryPlan>,
) -> Result<(), ArchonError> {
    assert!(
        plan.is_none_or(|plan| plan.drop),
        "a fresh retry drops the review it weighed"
    );
    check_retryable(store, item, true)?;
    let dropped = executor::review_post::confirm_retry(store, item, plan)?;
    assert_eq!(dropped.is_empty(), plan.is_none(), "dropped as planned");
    Ok(())
}

/// Mark the item, still finished and its review `plan` still fitting, then
/// tear down the Compose stacks in its worktree outside the run table, as
/// Docker may take minutes; before the move, as a stack's labels name the
/// directory it ran in.
async fn reserve_fresh(
    ctx: &DaemonContext,
    repo: Repo,
    id: &QueueItemId,
    plan: Option<&executor::review_post::RetryPlan>,
) -> Result<Reserved, ArchonError> {
    let mark = {
        let _table = ctx.runs.lock().await;
        let store = ctx.store.lock().await;
        // A plan a finish outdated refuses the retry here, with nothing torn down.
        check_fresh_retry(&store, &store.item(id)?, plan)?;
        ctx.collecting.mark(id.clone()).ok_or_else(|| {
            ArchonError::Unavailable(format!(
                "worktree gc or a stack teardown is working in the worktree of {id} right now; \
                 retry it fresh once it is done"
            ))
        })?
    };
    assert!(
        ctx.collecting.contains(id),
        "the fresh retry holds its item"
    );
    let tree = WorktreeManager::new(
        ctx.paths.worktrees.clone(),
        ctx.config.worktrees.branch_prefix.clone(),
    )
    .path_for(&repo.name, id);
    assert!(tree.starts_with(&ctx.paths.worktrees), "an item worktree");
    crate::compose::tear_down(ctx, id, &tree, "before its fresh retry").await?;
    Ok(Reserved { repo, _mark: mark })
}

/// What a fresh retry did before its item is queued again.
struct FreshStart {
    /// The progress note, posted once the item is queued.
    note: String,
    /// Where the old worktree went, when there was one to set aside.
    kept: Option<String>,
}

/// Move the item's run worktree aside and the item onto its next fresh
/// branch, which its next run forks from the base branch. The caller holds
/// the run table and the item's mark, so no run of the item starts nor gc
/// pass collects it.
async fn start_fresh(
    ctx: &DaemonContext,
    repo: &Repo,
    item: &mut QueueItem,
) -> Result<FreshStart, ArchonError> {
    assert!(!item.state.is_active(), "only a stopped item starts fresh");
    assert!(ctx.collecting.contains(&item.id), "reserve_fresh marked it");
    let manager = WorktreeManager::new(
        ctx.paths.worktrees.clone(),
        ctx.config.worktrees.branch_prefix.clone(),
    );
    let old = manager.branch_name(&item.id, &item.title, item.fresh_retries);
    let next = item.fresh_retries.checked_add(1).ok_or_else(|| {
        ArchonError::Invalid(format!("item {} was retried fresh too often", item.id))
    })?;
    let branch = manager.branch_name(&item.id, &item.title, next);
    assert_ne!(old, branch, "a fresh retry names a new branch");
    let (path, name, id, new) = (
        repo.path.clone(),
        repo.name.clone(),
        item.id.clone(),
        branch.clone(),
    );
    let aside = tokio::task::spawn_blocking(move || manager.start_fresh(&path, &name, &id, &new))
        .await
        .map_err(|e| ArchonError::io("fresh retry task", std::io::Error::other(e)))??;
    item.fresh_retries = next;
    let kept = aside.map(|a| a.describe());
    let aside_note = match &kept {
        Some(kept) => format!(
            "{kept}. Worktree gc deletes the set-aside worktree and its git directory, \
             uncommitted work included, `worktrees.gc_after` ({}) after the item's last run.",
            ctx.config.worktrees.gc_after
        ),
        None => String::new(),
    };
    let note = format!(
        "Retrying {} fresh: its next run forks `{branch}` from the base branch. `{old}` and any \
         open pull request from it are left as they are. {aside_note}",
        item.id
    );
    Ok(FreshStart {
        note: note.trim_end().to_owned(),
        kept,
    })
}

/// Record an amendment of the item's brief in its feed history.
async fn note_amendment(ctx: &DaemonContext, id: &QueueItemId, text: &str, via: &str) {
    let text = format!("Amended the brief of {id} ({via}): {}", text.trim());
    post_note(ctx, id, &text).await;
}

/// Post `text` to the item's progress. What it reports is done and stored
/// already, and repeating the request would do it twice, so a note that
/// cannot be posted goes to the daemon's log instead of failing it.
pub(super) async fn post_note(ctx: &DaemonContext, id: &QueueItemId, text: &str) {
    assert!(!text.trim().is_empty(), "a note says what was done");
    let posted = executor::notify(ctx, NotificationKind::Progress, text, Some(id), None).await;
    if let Err(error) = posted {
        tracing::error!(item = %id, %error, note = %text, "item note not posted");
    }
}

/// The item's repository environment and the pipeline it would run now: as
/// the catalog has it, and with its knobs' stages and any steered stage list.
async fn item_pipeline(
    ctx: &DaemonContext,
    item: &QueueItem,
) -> Result<(RepoEnv, PipelineSpec, PipelineSpec), ArchonError> {
    let env = RepoEnv::load(ctx, item.repo.as_ref()).await?;
    let (base, spec) = knobs::item_specs(&env, item)?;
    let spec = executor::steer::shaped(ctx, item, spec).await?;
    Ok((env, base, spec))
}

/// The provider `item` holds under `env`'s provider weights; see
/// [`knobs::item_provider`].
pub(crate) async fn routed_provider(
    ctx: &DaemonContext,
    env: &RepoEnv,
    item: ItemRoute<'_>,
) -> Result<Option<String>, ArchonError> {
    let Some(weights) = env.provider_weights(&ctx.config) else {
        return Ok(item.held.map(str::to_owned));
    };
    let catalog = learned::catalog(ctx).await?;
    let quota = crate::quota::current(ctx, Some(&weights)).await;
    let policy = env.resolved_policy(ctx);
    Ok(knobs::item_provider(
        (Some(&weights), quota.as_ref()),
        &catalog,
        &policy,
        item,
    ))
}

/// `draft` as [`knobs::resolve_plan`] gives it, its tiers resolved from
/// Aether's catalog within `env`'s model policy and routed for `item`, and
/// what it names written as chosen `by` the request.
pub(super) async fn resolve_draft(
    ctx: &DaemonContext,
    (env, item): (&RepoEnv, ItemRoute<'_>),
    spec: &PipelineSpec,
    (draft, reasons): (ModelPlanDraft, Option<&ModelReasons>),
    (by, carried): (Authority, Option<&ModelPlan>),
) -> Result<PlanWriter, ArchonError> {
    let plan = resolve_tiers(ctx, (env, item), spec, draft.clone(), carried).await?;
    knobs::check_plan_reasons(spec, &plan, reasons)?;
    let mut writer = PlanWriter::new(item.id, archon_core::now());
    if !draft.0.is_empty() {
        writer.request(&draft, plan, by);
    }
    Ok(writer)
}

/// Resolve tiers without checking the plan cap or effort reasons, for a request
/// that gives no `model_reasons`.
pub(super) async fn resolve_tiers(
    ctx: &DaemonContext,
    (env, item): (&RepoEnv, ItemRoute<'_>),
    spec: &PipelineSpec,
    draft: ModelPlanDraft,
    carried: Option<&ModelPlan>,
) -> Result<ModelPlan, ArchonError> {
    let catalog = learned::request_catalog(ctx).await?;
    let policy = env.resolved_policy(ctx);
    let weights = env.provider_weights(&ctx.config);
    let quota = crate::quota::current(ctx, weights.as_ref()).await;
    let route = item.by(weights.as_ref(), quota.as_ref());
    let tiers = knobs::TierScope::new(&ctx.config, &policy, &catalog).routed(route);
    let named: BTreeSet<String> = draft.0.keys().cloned().collect();
    let plan = knobs::resolve_tiers(spec, draft, tiers, carried)?;
    let reach = match catalog.not_ready_reason() {
        Some(_) => PolicyReach::Pending,
        None => PolicyReach::Full,
    };
    let check = |key: &str| match named.contains(key) {
        true => ReviewerCheck::Named,
        false => ReviewerCheck::Stored,
    };
    spec.check_reviewer_plan(&plan, (&policy, reach), check)?;
    let used = spec.used_plan(&plan);
    if catalog.not_ready_reason().is_some() {
        for choice in used.0.values().flatten() {
            policy.check_pending_model(choice)?;
        }
    } else {
        policy.check_plan(&used)?;
    }
    Ok(plan)
}

/// Fill a fresh item's plan and keep its routing evidence under its new ID.
pub(super) async fn filled_new_plan(
    ctx: &DaemonContext,
    item: ItemRoute<'_>,
    env: &RepoEnv,
    base: &PipelineSpec,
    spec: &PipelineSpec,
    writer: PlanWriter,
    carried: Option<&ModelPlan>,
) -> Result<PlannedPlan, ArchonError> {
    let learned::FilledPlan { plan, routing } =
        filled_plan(ctx, item, env, base, spec, writer, carried).await?;
    routing.save_new(&*ctx.store.lock().await)?;
    Ok(plan)
}

/// Fill the missing slots and prepare the evidence for the accepting write.
pub(super) async fn filled_plan(
    ctx: &DaemonContext,
    item: ItemRoute<'_>,
    env: &RepoEnv,
    base: &PipelineSpec,
    spec: &PipelineSpec,
    mut writer: PlanWriter,
    carried: Option<&ModelPlan>,
) -> Result<learned::FilledPlan, ArchonError> {
    let id = item.id;
    let policy = env.resolved_policy(ctx);
    let catalog = learned::catalog(ctx).await?;
    let weights = env.provider_weights(&ctx.config);
    let quota = crate::quota::current(ctx, weights.as_ref()).await;
    let route = item.by(weights.as_ref(), quota.as_ref());
    let tiers = knobs::TierScope::new(&ctx.config, &policy, &catalog).routed(route);
    let max_tier = env.max_default_tier(&ctx.config);
    let fallback = knobs::default_choice(&ctx.config, tiers, max_tier, spec);
    let fallback = (
        fallback.as_ref(),
        knobs::EffortFill::of(&ctx.config, &policy),
    );
    let store = ctx.store.lock().await;
    store.configure_learning(&ctx.config.learning)?;
    let repo = env.repo.as_ref().map(|repo| &repo.id);
    // What an enqueue naming no model runs with nothing learned: savings are measured against it.
    let unnamed = knobs::fill_stage_tiers(tiers, max_tier, spec, ModelPlan::default());
    let baseline = knobs::fill_static_stages(base, spec, unnamed, fallback)?;
    store.record_static_plan(repo, spec.name(), &baseline)?;
    let asked = writer.plan();
    let limits = learned::RoutingLimits::new(&ctx.config, &policy, max_tier);
    let kept_learned = |key: &str| writer.model_source(key, 0) == Some(PlanSource::Learned);
    let (learned, routing) =
        learned::plan_for_item(&store, id, repo, spec, limits, (asked, kept_learned))?;
    let mut plan = asked.clone();
    plan.0.extend(learned.0);
    writer.filled(plan, (PlanSource::Learned, PlanSource::Learned));
    let tiered = knobs::fill_stage_tiers(tiers, max_tier, spec, writer.plan().clone());
    writer.filled(tiered, (PlanSource::Tier, PlanSource::Fallback));
    let fallen = knobs::fill_static_stages(base, spec, writer.plan().clone(), fallback)?;
    writer.filled(fallen, (PlanSource::Fallback, PlanSource::Fallback));
    let measured = || learned::measured_size(&store, id);
    let plan = sizing::finish((&ctx.config, &policy), spec, measured, writer)?
        .checked_request_catalog(&catalog, carried)?;
    Ok(learned::FilledPlan { plan, routing })
}

/// `spec` as it runs at review `level`, as [`archon_pipeline::autonomy::augment`]
/// sets it from an item's knobs.
pub(crate) fn at_review_level(
    mut spec: PipelineSpec,
    level: archon_core::autonomy::ReviewLevel,
) -> PipelineSpec {
    if let Some(declared) = &mut spec.file.pipeline.review {
        declared.level = level;
    }
    debug_assert!(
        spec.file
            .pipeline
            .review
            .as_ref()
            .is_none_or(|r| r.level == level)
    );
    spec
}

/// Every stage has 1 to `choice_limit` choices, no unknown stage is named, and
/// every choice passes the effective model policy.
pub(crate) fn check_plan(
    ctx: &DaemonContext,
    env: &RepoEnv,
    spec: &PipelineSpec,
    plan: &PlannedPlan,
) -> Result<(), ArchonError> {
    for stage in &spec.file.stages {
        let choices = plan.choices_for(&stage.id).unwrap_or_default();
        if choices.is_empty() || choices.len() > stage.choice_limit() as usize {
            return Err(ArchonError::Invalid(format!(
                "model_plan must give stage {:?} of {:?} 1 to {} model choice(s), not {}",
                stage.id,
                spec.name(),
                stage.choice_limit(),
                choices.len()
            )));
        }
    }
    let policy = env.resolved_policy(ctx);
    let reach = match plan.catalog_check.as_deref() {
        Some(CatalogCheck::Deferred { .. }) => PolicyReach::Pending,
        _ => PolicyReach::Full,
    };
    spec.check_reviewer_plan(plan, (&policy, reach), |_| ReviewerCheck::Stored)?;
    spec.check_plan_keys(plan)?;
    plan.check_used_policy(&policy, |key| spec.ignores_plan_key(key))
}

/// Each stage timeout names a stage of `spec` and stays within
/// `[limits] max_stage_timeout_minutes`.
pub(crate) fn check_stage_timeouts(
    ctx: &DaemonContext,
    spec: &PipelineSpec,
    timeouts: &BTreeMap<String, u32>,
) -> Result<(), ArchonError> {
    let most = ctx.config.limits.max_stage_timeout_minutes;
    for (stage, minutes) in timeouts {
        if spec.stage(stage).is_none() {
            return Err(ArchonError::Invalid(format!(
                "stage_timeouts names stage {stage:?}, which pipeline {:?} does not have",
                spec.name()
            )));
        }
        if !(1..=most).contains(minutes) {
            return Err(ArchonError::Invalid(format!(
                "stage_timeouts for {stage:?} is {minutes} minutes; \
                 it must be 1 to {most} (`[limits] max_stage_timeout_minutes`)"
            )));
        }
    }
    Ok(())
}

/// An item deadline, when given, lies ahead of `now`: one already passed
/// could only fail the item at its first stage.
pub(crate) fn check_item_deadline(
    deadline: Option<archon_core::Timestamp>,
    now: archon_core::Timestamp,
) -> Result<(), ArchonError> {
    match deadline {
        Some(at) if at <= now => Err(ArchonError::Invalid(format!(
            "deadline {} has already passed; give a time ahead (RFC 3339)",
            at.to_rfc3339()
        ))),
        _ => Ok(()),
    }
}

pub(crate) fn check_reasons(
    spec: &PipelineSpec,
    reasons: Option<&ModelReasons>,
) -> Result<(), ArchonError> {
    let Some(reasons) = reasons else {
        return Ok(());
    };
    check_reason_lengths(reasons)?;
    if let Some(extra) = reasons.keys().find(|key| !spec.is_plan_key(key)) {
        return Err(ArchonError::Invalid(format!(
            "model_reasons key {extra:?} is not a stage id: keys are the stage ids of pipeline \
             {:?}, not the pipeline name; valid ids: {}, or `<stage>.workers`",
            spec.name(),
            spec.plan_keys()
        )));
    }
    Ok(())
}

/// The pipeline can run in `env`: on a repository when it needs one, and
/// with every team stage within the agent caps. A team stage is admitted
/// whole (ARCHITECTURE §7.3), so a bigger one would wait forever.
pub(super) async fn check_runs_here(
    ctx: &DaemonContext,
    env: &RepoEnv,
    spec: &PipelineSpec,
) -> Result<(), ArchonError> {
    if spec.file.pipeline.requires_repo && env.repo.is_none() {
        return Err(ArchonError::Invalid(format!(
            "pipeline {:?} works on a repository; pass repo",
            spec.name()
        )));
    }
    let cap = env.agent_cap(ctx, spec.name());
    let teams = spec
        .file
        .stages
        .iter()
        .filter(|s| s.kind == StageKind::Team);
    for stage in teams {
        // A plan gives a waiting team its roles at run time: at least two.
        let roles = match stage.awaits_roles() {
            true => MIN_ROLES,
            false => stage.roles.len(),
        };
        assert!(roles >= MIN_ROLES, "a validated team stage has roles");
        let roles = u32::try_from(roles).expect("a team has few roles");
        if cap != 0 && roles > cap && stage.awaits_roles() {
            return Err(ArchonError::Invalid(format!(
                "{:?} plans its team at run time and needs at least {MIN_ROLES} parallel agents, \
                 but the agent caps allow at most {cap} here; raise max_parallel_agents to \
                 {MIN_ROLES} or more (and max_per_repo and max_per_pipeline if they are lower)",
                spec.name()
            )));
        }
        if cap != 0 && roles > cap {
            return Err(ArchonError::Invalid(format!(
                "team stage {:?} of {:?} runs its {roles} roles at once, but the agent caps \
                 allow at most {cap} here; raise max_parallel_agents, max_per_repo or \
                 max_per_pipeline, or use fewer roles",
                stage.id,
                spec.name()
            )));
        }
    }
    Ok(())
}

/// A retry that keeps the plan carried `read`, and `now` is the plan as it
/// is stored. A steer between the two, even one that kept every value but
/// pinned a field, refuses the retry rather than dropping that pin.
fn check_plan_unchanged(
    id: &QueueItemId,
    read: &PlannedPlan,
    now: &PlannedPlan,
) -> Result<(), ArchonError> {
    if read == now {
        return Ok(());
    }
    Err(ArchonError::InvalidTransition(format!(
        "{id}'s plan changed while it was being retried; retry it again"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::model::{Effort, ModelChoice, ModelPlan};
    use archon_core::plan_origin::Sizing;
    use archon_pipeline::Catalog;

    #[test]
    fn a_retry_refuses_a_plan_pinned_meanwhile_even_with_the_same_values() {
        let id = QueueItemId::new();
        let mut writer = PlanWriter::new(&id, archon_core::now());
        let choice = ModelChoice::pinned("a/opus".parse().unwrap(), Effort::Medium);
        let plan = ModelPlan([("implement".to_owned(), vec![choice])].into());
        writer.filled(plan, (PlanSource::Fallback, PlanSource::Fallback));
        let read = writer.finish(Sizing::Off { policy_cap: None });
        let mut steered = read.clone();
        let named = (None, Some(Effort::Medium));
        let by = (Authority::Operator, archon_core::now());
        assert!(steered.steer(&id, "implement", named, by).is_some());
        assert_eq!(steered.plan(), read.plan(), "same values");
        assert!(check_plan_unchanged(&id, &read, &read.clone()).is_ok());
        let refused = check_plan_unchanged(&id, &read, &steered).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("changed while it was being retried")
        );
    }

    /// A cancelled `review` item of pull request #7, frozen at `head`, in `store`.
    fn cancelled_review(store: &mut archon_queue::Store, head: &str) -> QueueItem {
        let pr = "https://github.com/o/r/pull/7";
        let onto = archon_core::pull_request::OntoPullRequest {
            target: archon_core::pull_request::OntoTarget::Pr(7),
            pr: archon_core::pull_request::PullRequestRef::from_url(pr).expect("a pull request"),
            node_id: None,
            head_repository: "o/r".to_owned(),
            head_ref: "patch".to_owned(),
            base_ref: "main".to_owned(),
            head_sha: head.to_owned(),
            review_only: true,
        };
        let item = QueueItem {
            scope: Default::default(),
            intent: None,
            onto: Some(Box::new(onto)),
            id: QueueItemId::new(),
            repo: None,
            pipeline: "review".to_owned(),
            title: "review #7".to_owned(),
            brief: "b".to_owned(),
            priority: Default::default(),
            dependencies: Vec::new(),
            tags: Vec::new(),
            model_plan: Default::default(),
            model_reasons: None,
            budget_usd: None,
            stage_timeouts: Default::default(),
            deadline: None,
            autonomy: Default::default(),
            origin: None,
            supersedes: None,
            fresh_retries: 0,
            routed_provider: None,
            provider_switch: None,
            initiative: None,
            risk: None,
            state: QueueState::Queued,
            created_at: archon_core::now(),
            updated_at: archon_core::now(),
        };
        store.insert_item(&item, None).expect("a queued item");
        let cancelled = QueueState::Cancelled { reason: None };
        store
            .transition_item(&item.id, cancelled, archon_core::now())
            .expect("a queued item is cancelled")
    }

    #[test]
    fn a_fresh_retry_whose_plan_went_stale_is_refused_before_it_reserves_anything() {
        let mut store = archon_queue::Store::open_in_memory().unwrap();
        let head = "a".repeat(40);
        let item = cancelled_review(&mut store, &head);
        assert!(store.dependents(&item.id).unwrap().is_empty(), "persisted");
        check_fresh_retry(&store, &item, None).expect("nothing kept, nothing planned");

        // A finish keeps a pass after the retry planned for none.
        let kept = executor::review_post::KeptPost {
            run: archon_core::id::PipelineRunId::new(),
            stage: "review".to_owned(),
            head: head.clone(),
            fork: None,
            reviewers: vec!["agt_reviewer".to_owned()],
            body: format!("PASS at {head}"),
            state: executor::review_post::PostState::Refused,
            reason: None,
        };
        let key = executor::review_post::key(&item.id);
        let raw = serde_json::to_string(&kept).unwrap();
        store.kv_set(&key, &raw).unwrap();
        let stale = check_fresh_retry(&store, &item, None).unwrap_err();

        assert!(matches!(stale, ArchonError::Unavailable(_)), "{stale:?}");
        assert!(stale.to_string().contains("nothing was queued"), "{stale}");
        assert_eq!(store.kv_get(&key).unwrap(), Some(raw), "untouched");
    }

    fn reasons(key: &str) -> ModelReasons {
        [(key.to_owned(), "why".to_owned())].into()
    }

    #[test]
    fn a_pipeline_name_as_a_reasons_key_is_refused_with_the_stage_ids() {
        let direct = Catalog::builtin().get("direct").expect("built-in").clone();
        let message = check_reasons(&direct, Some(&reasons("direct")))
            .unwrap_err()
            .to_string();
        assert!(message.contains("not the pipeline name"), "{message}");
        assert!(message.contains("valid ids: implement"), "{message}");
        assert!(message.contains("\"direct\""), "{message}");
    }

    #[test]
    fn stage_ids_and_no_reasons_are_accepted() {
        let direct = Catalog::builtin().get("direct").expect("built-in").clone();
        assert!(check_reasons(&direct, Some(&reasons("implement"))).is_ok());
        assert!(check_reasons(&direct, None).is_ok());
    }
}
