//! `steer_item`: change a queued or running item without cancelling it
//! (ARCHITECTURE §6.6). A running item is steered through its live run; one
//! that waits has what it runs next changed; a failed one a shape steer
//! revives on its branch.

use archon_core::catalog::StageKind;
use archon_core::cost::format_usd;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use std::collections::{BTreeMap, BTreeSet};

use archon_core::model::{ModelPlan, ModelPlanDraft, ModelReasons, REVIEWERS_KEY_SUFFIX};
use archon_core::protocol::{Adoption, ItemPatch, PlanAdoption, Reply};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::steer::{RunEdit, Steer, SteerRecord, SteeredBy};
use archon_pipeline::PipelineSpec;

use super::items;
use super::revise::{self, Ceiling};
use crate::context::DaemonContext;
use crate::executor::steer::{self as live, Asked, Current, Erased, Sources, Steered};
use crate::executor::{frozen, revived};
use crate::handlers::{ItemDetailView, check_amended_detail};
use crate::knobs;
use crate::resolve::RepoEnv;
use crate::sizing;

/// An item can start or end between reading its state and taking the run
/// table; a steer follows it this often before it gives up.
const STATE_CHANGES: usize = 3;

/// Replies `Reply::Item` with the item as steered (`ItemBudgetsOff` when
/// it set a budget while budgets are off). Its `autonomy` is checked first
/// and applied after the rest, as `update_item` would.
pub(super) async fn steer(
    ctx: &DaemonContext,
    by: SteeredBy,
    id: &QueueItemId,
    mut steer: Steer,
) -> Result<Reply, ArchonError> {
    steer.check()?;
    let Some(knobs) = steer.autonomy.take() else {
        return steer_run_or_waiting(ctx, by, id, steer).await;
    };
    let patch = ItemPatch {
        autonomy: Some(knobs),
        ..ItemPatch::default()
    };
    if steer == Steer::default() {
        return items::update(ctx, id, patch, by.into()).await;
    }
    let item = ctx.store.lock().await.item(id)?;
    revise::prepare(ctx, &item, &knobs, Ceiling::Enforced).await?;
    // With sizing off, the steer is delivered before the update is stored, as in 1.6.3.
    if ctx.config.models.effort_sizing() && matches!(item.state, QueueState::Running { .. }) {
        // Boxed: the handlers' dispatch future holds this one inline.
        let both = Box::pin(steer_running_then_update(
            ctx,
            by,
            id,
            &steer,
            patch.clone(),
        ))
        .await?;
        if let Some(reply) = both {
            return Ok(reply);
        }
    }
    let budget = steer.budget_usd.is_some();
    let steered = steer_by(ctx, by, id, steer).await?;
    let revised = items::update(ctx, id, patch, by.into()).await?;
    let adoption = after_update(steered.clone(), &revised);
    let steered = items::item_reply(ctx, steered.item, budget).await;
    Ok(with_adoption(budgets_off_of(steered, revised), adoption))
}

/// The reply to a steer and the update after it: the update's item, said
/// to be set while budgets are off when the steer's was.
fn budgets_off_of(steered: Reply, revised: Reply) -> Reply {
    let budgets_off = match &steered {
        Reply::ItemBudgetsOff(_) => true,
        Reply::ItemSteered { budgets_off, .. } => *budgets_off,
        _ => false,
    };
    match (budgets_off, revised) {
        (true, Reply::Item(item)) => Reply::ItemBudgetsOff(item),
        (true, Reply::ItemSteered { item, adoption, .. }) => Reply::ItemSteered {
            item,
            adoption,
            budgets_off,
        },
        (_, revised) => revised,
    }
}

/// Steer the live run of item `id` with `steer` and update it with `patch`
/// in one hold of the run table; `None` when it has no live run (any more).
async fn steer_running_then_update(
    ctx: &DaemonContext,
    by: SteeredBy,
    id: &QueueItemId,
    steer: &Steer,
    patch: ItemPatch,
) -> Result<Option<Reply>, ArchonError> {
    let mut steer = steer.clone();
    let catalog = steer_catalog(ctx, &mut steer).await?;
    let item = ctx.store.lock().await.item(id)?;
    let env = RepoEnv::load(ctx, item.repo.as_ref()).await?;
    let sources = Sources::read(&env, &item, &steer)?;
    let detail_view = ItemDetailView::for_amendment(ctx, id, steer.note.as_deref()).await?;
    let asked = Asked {
        by,
        env: &env,
        sources: &sources,
        steer: &steer,
        plan: None,
        catalog: catalog.as_ref(),
        detail_view: detail_view.as_ref(),
        reply_patch: None,
    };
    let Some((steered, revised)) = steer_and_update(ctx, &asked, id, patch).await? else {
        return Ok(None);
    };
    let adoption = after_update(steered.clone(), &revised);
    let steered = items::item_reply(ctx, steered.item, steer.budget_usd.is_some()).await;
    Ok(Some(with_adoption(
        budgets_off_of(steered, revised),
        adoption,
    )))
}

/// When each key the whole request changed takes effect: the steer's adoption,
/// held to the plans it found and wrote, and the update's after it.
fn after_update(steered: Steered, reply: &Reply) -> Vec<PlanAdoption> {
    let Some(updated) = replied_item(reply) else {
        return steered.adoption;
    };
    assert_eq!(
        updated.id, steered.item.id,
        "the update of the steered item"
    );
    let steer = (steered.adoption, (&steered.original, &steered.wrote));
    combined(steer, reply_adoption(reply), updated.model_plan.plan())
}

/// The steer's adoption with the update's after it, the plan ending as `after`.
/// A key back as the steer `found` it is none. One the steer adopted `Now` stays
/// so only while `after` holds it as the steer `wrote` it: a later writer may not.
fn combined(
    (steer, (found, wrote)): (Vec<PlanAdoption>, (&ModelPlan, &ModelPlan)),
    update: Vec<PlanAdoption>,
    after: &ModelPlan,
) -> Vec<PlanAdoption> {
    assert!(
        update.iter().all(|a| a.adoption == Adoption::NextAttempt),
        "an update retunes no live agent"
    );
    let holds = |plan: &ModelPlan, key: &str| plan.choices_for(key) == after.choices_for(key);
    let mut by_key: BTreeMap<String, Adoption> =
        update.into_iter().map(|a| (a.key, a.adoption)).collect();
    for asked in steer {
        if holds(found, &asked.key) {
            by_key.remove(&asked.key);
            continue;
        }
        let now = asked.adoption == Adoption::Now && holds(wrote, &asked.key);
        let adoption = if now {
            Adoption::Now
        } else {
            Adoption::NextAttempt
        };
        by_key.insert(asked.key, adoption);
    }
    let adoption: Vec<PlanAdoption> = by_key
        .into_iter()
        .map(|(key, adoption)| PlanAdoption { key, adoption })
        .collect();
    assert!(
        adoption.iter().all(|a| !a.key.is_empty()),
        "each names its key"
    );
    adoption
}

/// The item an item reply carries.
fn replied_item(reply: &Reply) -> Option<&QueueItem> {
    match reply {
        Reply::Item(item) | Reply::ItemBudgetsOff(item) => Some(item),
        Reply::ItemSteered { item, .. } | Reply::EnqueueAdvised { item, .. } => Some(&**item),
        _ => None,
    }
}

/// The adoption an item reply already carries.
fn reply_adoption(reply: &Reply) -> Vec<PlanAdoption> {
    match reply {
        Reply::ItemSteered { adoption, .. } => adoption.clone(),
        _ => Vec::new(),
    }
}

/// `reply`, an item's, saying when each plan key the request changed takes
/// effect, in place of any it said; an item reply alone when it changed none.
pub(super) fn with_adoption(reply: Reply, adoption: Vec<PlanAdoption>) -> Reply {
    assert!(
        adoption.iter().all(|a| !a.key.is_empty()),
        "each adoption names its plan key"
    );
    let (item, budgets_off) = match reply {
        Reply::Item(item) => (item, false),
        Reply::ItemBudgetsOff(item) => (item, true),
        Reply::ItemSteered {
            item, budgets_off, ..
        } => (*item, budgets_off),
        other => return other,
    };
    match (adoption.is_empty(), budgets_off) {
        (true, false) => Reply::Item(item),
        (true, true) => Reply::ItemBudgetsOff(item),
        (false, _) => Reply::ItemSteered {
            item: Box::new(item),
            adoption,
            budgets_off,
        },
    }
}

/// Steer the live run of item `id` as `asked` says and store `patch` of it
/// under one hold of the run table, so no stage of the run starts between
/// the two and the stages it has not started are sized once, for both. The
/// Aether work both owe follows after; `None` when the item has no live run.
async fn steer_and_update(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    id: &QueueItemId,
    patch: ItemPatch,
) -> Result<Option<(Steered, Reply)>, ArchonError> {
    let (follow, steered, stored) = {
        let mut table = ctx.runs.lock().await;
        let full = Asked {
            reply_patch: Some(&patch),
            ..asked.clone()
        };
        let steering: Erased<'_, _> = Box::pin(live::steer_stored(ctx, &mut table, &full, id));
        let Some((follow, steered)) = steering.await? else {
            return Ok(None);
        };
        let by = asked.by.into();
        let storing: Erased<'_, _> =
            Box::pin(items::update_steered(ctx, &mut table, id, (patch, by)));
        let stored = storing.await;
        (follow, steered, stored)
    };
    assert_eq!(&steered.item.id, id, "the item that was steered");
    // The steer is stored whether or not the update was, so its work is owed.
    live::follow_steer(ctx, id, follow).await;
    let mut steered = steered;
    live::confirm_adoption(ctx, &mut steered, asked.by).await?;
    ctx.dispatch.notify_one();
    let revised = match stored? {
        items::SteeredUpdate::Stored(stored) => items::finish_update(ctx, id, *stored).await,
        items::SteeredUpdate::RunEnded(patch) => {
            let updating: Erased<'_, _> = Box::pin(items::update(ctx, id, *patch, asked.by.into()));
            updating.await?
        }
    };
    Ok(Some((steered, revised)))
}

/// The catalog a steer that changes the plan is checked in, its named model
/// put by its canonical id once the catalog is ready; `None` for any other steer.
/// An effort-only steer counts: its agent update waits on the catalog too.
async fn steer_catalog(
    ctx: &DaemonContext,
    steer: &mut Steer,
) -> Result<Option<archon_core::model_tier::ModelCatalog>, ArchonError> {
    let changes_plan = steer.model.is_some()
        || steer.effort.is_some()
        || steer.switch_pipeline.is_some()
        || steer.insert_stage.is_some();
    if !changes_plan {
        return Ok(None);
    }
    let catalog = crate::learned::request_catalog(ctx).await?;
    if let Some(model) = &mut steer.model
        && catalog.not_ready_reason().is_none()
    {
        *model = catalog.check(model)?;
        assert_eq!(
            model,
            catalog.canonical_alias(model),
            "a checked model is canonical"
        );
    }
    Ok(Some(catalog))
}

async fn steer_run_or_waiting(
    ctx: &DaemonContext,
    by: SteeredBy,
    id: &QueueItemId,
    steer: Steer,
) -> Result<Reply, ArchonError> {
    let budget = steer.budget_usd.is_some();
    let steered = steer_by(ctx, by, id, steer).await?;
    let reply = super::items::item_reply(ctx, steered.item, budget).await;
    Ok(with_adoption(reply, steered.adoption))
}

/// Steer item `id` as `by` asks: through its live run, or as it waits.
async fn steer_by(
    ctx: &DaemonContext,
    by: SteeredBy,
    id: &QueueItemId,
    mut steer: Steer,
) -> Result<Steered, ArchonError> {
    let catalog = steer_catalog(ctx, &mut steer).await?;
    let item = ctx.store.lock().await.item(id)?;
    assert_eq!(&item.id, id, "the store returns the item asked for");
    let env = RepoEnv::load(ctx, item.repo.as_ref()).await?;
    let sources = Sources::read(&env, &item, &steer)?;
    let detail_view = ItemDetailView::for_amendment(ctx, id, steer.note.as_deref()).await?;
    let asked = Asked {
        by,
        env: &env,
        sources: &sources,
        steer: &steer,
        plan: None,
        catalog: catalog.as_ref(),
        detail_view: detail_view.as_ref(),
        reply_patch: None,
    };
    steer_as(ctx, &asked, id).await
}

/// Steer the item through its live run or as it waits, whichever it is by
/// the time the run table is held.
async fn steer_as(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    id: &QueueItemId,
) -> Result<Steered, ArchonError> {
    for _ in 0..STATE_CHANGES {
        let state = ctx.store.lock().await.item(id)?.state;
        let steered = match state {
            QueueState::Running { .. } => live::steer_run(ctx, asked, id).await?,
            _ => steer_waiting(ctx, asked, id).await?.map(Steered::waiting),
        };
        if let Some(steered) = steered {
            assert_eq!(&steered.item.id, id, "the item that was steered");
            ctx.dispatch.notify_one();
            return Ok(steered);
        }
    }
    Err(ArchonError::Unavailable(format!(
        "item {id} kept changing state while it was steered; steer it again"
    )))
}

/// `update_item`: a running item's `brief_append` and `model_plan` are
/// steered into its run; everything else is patched as on any item.
pub(super) async fn update(
    ctx: &DaemonContext,
    by: SteeredBy,
    id: &QueueItemId,
    mut patch: ItemPatch,
) -> Result<Reply, ArchonError> {
    let item = ctx.store.lock().await.item(id)?;
    let steers = patch.brief_append.is_some() || patch.model_plan.is_some();
    let QueueState::Running { run } = &item.state else {
        return items::update(ctx, id, patch, by.into()).await;
    };
    if !steers {
        return items::update(ctx, id, patch, by.into()).await;
    }
    if let Some(knobs) = &patch.autonomy {
        revise::prepare(ctx, &item, knobs, Ceiling::Enforced).await?;
    }
    let env = RepoEnv::load(ctx, item.repo.as_ref()).await?;
    let steer = Steer {
        note: patch.brief_append.take(),
        ..Steer::default()
    };
    if steer.note.as_deref().is_some_and(|n| n.trim().is_empty()) {
        return Err(ArchonError::Invalid(
            "brief_append is empty; give the text to add to the brief".into(),
        ));
    }
    let detail_view = ItemDetailView::for_amendment(ctx, id, steer.note.as_deref()).await?;
    let asked = Asked {
        by,
        env: &env,
        sources: &Sources::default(),
        steer: &steer,
        catalog: None,
        plan: running_plan(ctx, (&env, by), run, &mut patch).await?,
        detail_view: detail_view.as_ref(),
        reply_patch: None,
    };
    assert!(patch.brief_append.is_none() && patch.model_plan.is_none());
    let ended = || {
        ArchonError::Unavailable(format!(
            "item {id} ended its run while it was updated; send the update again"
        ))
    };
    if !ctx.config.models.effort_sizing() {
        // As 1.6.3: the note is delivered before the rest of the patch is stored.
        let full = Asked {
            reply_patch: Some(&patch),
            ..asked
        };
        let steered = live::steer_run(ctx, &full, id).await?.ok_or_else(ended)?;
        let reply = items::update(ctx, id, patch, by.into()).await?;
        let adoption = after_update(steered, &reply);
        return Ok(with_adoption(reply, adoption));
    }
    // Boxed: the handlers' dispatch future holds this one inline.
    let both = Box::pin(steer_and_update(ctx, &asked, id, patch)).await?;
    let (steered, reply) = both.ok_or_else(ended)?;
    let adoption = after_update(steered, &reply);
    Ok(with_adoption(reply, adoption))
}

/// The model plan `patch` gives a running item, taken out of the patch with
/// its reasons, and filled and checked for the stages its run has now.
async fn running_plan(
    ctx: &DaemonContext,
    (env, by): (&RepoEnv, SteeredBy),
    run: &archon_core::id::PipelineRunId,
    patch: &mut ItemPatch,
) -> Result<Option<(crate::learned::FilledPlan, Option<ModelReasons>)>, ArchonError> {
    let Some(plan) = patch.model_plan.take() else {
        return Ok(None);
    };
    let (run, item) = {
        let store = ctx.store.lock().await;
        let run = store.run(run)?;
        let item = store.item(&run.item)?;
        (run, item)
    };
    let spec = frozen::thaw(ctx, &run.id, &run.pipeline).await?;
    refuse_removed_reviewers(&plan, &live::removed_stages(ctx, &run).await?)?;
    let reasons = patch.model_reasons.take();
    let route = crate::knobs::ItemRoute::new(&item);
    let asked = (plan, reasons.as_ref());
    // A steer that removed the review holder lowered the item's review, not the frozen spec's.
    let reviewed = items::at_review_level(spec.clone(), item.autonomy.review);
    let given =
        items::resolve_draft(ctx, (env, route), &reviewed, asked, (by.into(), None)).await?;
    let plan = items::filled_plan(ctx, route, env, &spec, &spec, given, None).await?;
    items::check_plan(ctx, env, &spec, &plan.plan)?;
    items::check_reasons(&spec, reasons.as_ref())?;
    assert!(
        plan.plan.0.len() >= spec.file.stages.len(),
        "a choice per stage"
    );
    Ok(Some((plan, reasons)))
}

/// Refuse a `<stage>.review` key of `plan` whose stage a steer removed from
/// the run: that stage never runs, so it delegates no reviewers.
fn refuse_removed_reviewers(
    plan: &ModelPlanDraft,
    removed: &BTreeSet<String>,
) -> Result<(), ArchonError> {
    assert!(
        removed.iter().all(|id| !id.is_empty()),
        "removed stages are named"
    );
    for key in plan.0.keys() {
        // A key naming no stage is refused by the holder check that follows.
        let Some(stage) = key.strip_suffix(REVIEWERS_KEY_SUFFIX) else {
            continue;
        };
        if removed.contains(stage) {
            return Err(ArchonError::Invalid(format!(
                "model_plan {key:?}: a steer removed stage {stage:?} from the run, so it \
                 delegates no reviewers; drop {key:?}"
            )));
        }
    }
    Ok(())
}

/// Steer an item with no live run. `None` when it is running after all.
async fn steer_waiting(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    id: &QueueItemId,
) -> Result<Option<QueueItem>, ArchonError> {
    assert!(asked.plan.is_none(), "only a live run is replanned whole");
    // Under the run table, so the dispatcher cannot start the item meanwhile.
    let _table = ctx.runs.lock().await;
    let loaded = ctx.store.lock().await.item(id)?;
    if matches!(loaded.state, QueueState::Running { .. }) {
        return Ok(None);
    }
    check_steerable(&loaded, asked.steer)?;
    let (_, spec) = knobs::item_specs(asked.env, &loaded)?;
    let spec = live::shaped(ctx, &loaded, spec).await?;
    let changed = changed_item(ctx, asked, &loaded, &spec).await?;
    let stored = store_steer(ctx, asked, &loaded, changed).await?;
    assert_eq!(stored.id, loaded.id, "the item that was steered");
    Ok(Some(stored))
}

/// Refuse what an item with no live run cannot take.
fn check_steerable(item: &QueueItem, steer: &Steer) -> Result<(), ArchonError> {
    let running = matches!(item.state, QueueState::Running { .. });
    assert!(!running, "a running item is steered through its run");
    let id = &item.id;
    let refuse = |why: &str| Err(ArchonError::InvalidTransition(format!("item {id} {why}")));
    match &item.state {
        QueueState::Dispatching => return refuse("is starting; steer it again in a moment"),
        QueueState::Succeeded { .. } => {
            return refuse("already succeeded; retry it, then steer it");
        }
        QueueState::Cancelled { .. } => {
            return refuse(
                "was cancelled, so nothing was steered; `archon queue retry` brings it back",
            );
        }
        _ => {}
    }
    if steer.abort.is_some() {
        return refuse(
            "has no running stage to abort or remove yet; stages can be steered once it runs",
        );
    }
    Ok(())
}

/// A waiting item as a steer leaves it, with nothing stored yet.
struct Changed {
    item: QueueItem,
    /// What changed, for the item's history.
    what: Vec<String>,
    /// The shape edit and the stage list it yields.
    shape: Option<(RunEdit, PipelineSpec)>,
}

/// Work out the steer against what the item runs next: its brief, budget,
/// stages and plan. `spec` is the stage list it has now.
async fn changed_item(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    loaded: &QueueItem,
    spec: &PipelineSpec,
) -> Result<Changed, ArchonError> {
    let steer = asked.steer;
    let mut item = loaded.clone();
    let mut what = Vec::new();
    if let Some(note) = &steer.note {
        item.amend_brief(note, archon_core::now())?;
        what.push("amended the brief".to_owned());
    }
    if let Some(budget) = steer.budget_usd {
        item.budget_usd = Some(budget);
        what.push(format!("set the budget to {}", format_usd(budget)));
    }
    let current = Current {
        spec,
        prefix: 0,
        removed: Default::default(),
    };
    let reshaped = {
        let store = ctx.store.lock().await;
        let ran = !store.runs_for_item(&item.id)?.is_empty();
        let reshaped = live::reshape(ctx, asked.env, &store, &item, current, asked)?;
        if let Some(reshaped) = reshaped.as_ref().filter(|_| ran) {
            check_same_layout(&item, spec, &reshaped.spec)?;
        }
        reshaped
    };
    let shape = match reshaped {
        Some(reshaped) => {
            items::check_runs_here(ctx, asked.env, &reshaped.spec).await?;
            item.model_plan = reshaped.plan;
            item.autonomy = reshaped.autonomy;
            what.push(reshaped.what);
            Some((reshaped.edit, reshaped.spec))
        }
        None => None,
    };
    let stages = shape.as_ref().map_or(spec, |(_, stages)| stages);
    items::check_stage_timeouts(ctx, stages, &steer.stage_timeouts)?;
    if !steer.stage_timeouts.is_empty() {
        item.stage_timeouts.extend(steer.stage_timeouts.clone());
        what.push("updated stage timeouts for future spawns".to_owned());
    }
    if let Some(effort) = steer.effort {
        asked.env.resolved_policy(ctx).check_effort(effort)?;
    }
    what.extend(retune(steer, stages, (&mut item, asked.by))?);
    if let Some(catalog) = asked.catalog {
        item.model_plan = item
            .model_plan
            .checked_request_catalog(catalog, Some(loaded.model_plan.plan()))?;
    }
    // Nothing of a waiting item has started: every sized stage follows its new class.
    let policy = asked.env.resolved_policy(ctx);
    let before = sizing::Inputs::of(loaded);
    if sizing::resize(
        (&ctx.config, &policy),
        &mut item,
        &Default::default(),
        &before,
    ) {
        what.push(sizing::RESIZED.to_owned());
    }
    items::check_plan(ctx, asked.env, stages, &item.model_plan)?;
    assert!(!what.is_empty(), "a checked steer changes something");
    Ok(Changed { item, what, shape })
}

/// An item that already ran has its worktree laid out for a team or for a
/// single agent; its stages cannot change which of the two it needs.
fn check_same_layout(
    item: &QueueItem,
    had: &PipelineSpec,
    has: &PipelineSpec,
) -> Result<(), ArchonError> {
    let team = |spec: &PipelineSpec| spec.file.stages.iter().any(|s| s.kind == StageKind::Team);
    if team(had) == team(has) {
        return Ok(());
    }
    Err(ArchonError::Invalid(format!(
        "item {} already ran, and a team stage needs a worktree laid out differently from the \
         one it has; enqueue a new item for these stages",
        item.id
    )))
}

/// Store the steer and its record, and queue a failed item whose stages
/// changed again on its branch. The caller holds the run table.
async fn store_steer(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    loaded: &QueueItem,
    changed: Changed,
) -> Result<QueueItem, ArchonError> {
    let Changed {
        mut item,
        mut what,
        shape,
    } = changed;
    assert_eq!(loaded.state, item.state, "the state changes by transition");
    assert_eq!(
        loaded.id, item.id,
        "a steer changes the item it was asked for"
    );
    let scope_version = asked.steer.note.as_ref().map(|_| item.scope.version());
    let now = archon_core::now();
    let mut store = ctx.store.lock().await;
    if let Some((edit, _)) = &shape
        && let QueueState::Failed { run, .. } = &loaded.state
    {
        if let Some(run) = run {
            item = prepare_revival(ctx, asked, &store.run(run)?, edit, item, &mut what)?;
        }
        what.push("queued it again on its branch".to_owned());
    }
    item.updated_at = item.updated_at.max(now).max(loaded.updated_at);
    let what = what.join("; ");
    let record = SteerRecord {
        at: now,
        by: asked.by,
        what: what.clone(),
        note: asked.steer.note.clone(),
        scope_version,
    };
    if let Some(view) = asked.detail_view {
        let mut detail = view.project_amendment(ctx, &store, item.clone(), None)?;
        live::append_record(&mut detail.steers, record.clone());
        check_amended_detail(detail)?;
    }
    let (key, value) = live::history_update(&store, &item.id, record)?;
    let item = if let Some((edit, stages)) = &shape {
        let shape = waiting_shape(&store, asked, &item, edit, stages)?;
        store.apply_shape_steer(&item, shape.as_ref(), (&key, &value), now)?
    } else {
        store.update_item_with_kv(&item, &[(&key, &value)])?;
        item
    };
    drop(store);
    let text = live::history_line(&item.id, asked.by, &what, asked.steer.note.as_deref());
    items::post_note(ctx, &item.id, &text).await;
    Ok(item)
}

fn prepare_revival(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    run: &archon_core::run::PipelineRun,
    edit: &RunEdit,
    item: QueueItem,
    what: &mut Vec<String>,
) -> Result<QueueItem, ArchonError> {
    assert_eq!(item.id, run.item);
    let before = sizing::Inputs::of(&item);
    let mut item = revived(run, edit, item)?;
    let policy = asked.env.resolved_policy(ctx);
    let resized = sizing::resize(
        (&ctx.config, &policy),
        &mut item,
        &Default::default(),
        &before,
    );
    if resized && !what.iter().any(|done| done == sizing::RESIZED) {
        what.push(sizing::RESIZED.to_owned());
    }
    assert!(matches!(item.state, QueueState::Failed { .. }));
    Ok(item)
}

fn waiting_shape(
    store: &archon_queue::Store,
    asked: &Asked<'_>,
    item: &QueueItem,
    edit: &RunEdit,
    stages: &PipelineSpec,
) -> Result<Option<RunEdit>, ArchonError> {
    assert_eq!(
        stages.name(),
        &item.pipeline,
        "the shape keeps the queued name"
    );
    if asked.sources.switches_to(&item.pipeline) {
        assert!(
            matches!(edit, RunEdit::SwitchPipeline { pipeline, .. } if pipeline == &item.pipeline)
        );
        return Ok(None);
    }
    let switched = match edit {
        RunEdit::SwitchPipeline { pipeline, .. } => Some(pipeline.as_str()),
        _ => None,
    };
    live::kept_shape(store, &item.id, stages, switched).map(Some)
}

/// A new model or effort for one stage of a waiting item, which names the
/// stage: none is running.
fn retune(
    steer: &Steer,
    spec: &PipelineSpec,
    (item, by): (&mut QueueItem, SteeredBy),
) -> Result<Option<String>, ArchonError> {
    if steer.model.is_none() && steer.effort.is_none() {
        return Ok(None);
    }
    let Some(stage) = steer.stage.as_deref() else {
        return Err(ArchonError::Invalid(format!(
            "item {} has no running stage; name the stage whose model or effort changes",
            item.id
        )));
    };
    let known = spec.stage(stage).is_some();
    if let (Some(effort), Some(default)) = (steer.effort, spec.default_effort(stage)) {
        knobs::check_effort_reason(stage, effort, default, item.model_reasons.as_ref())?;
    }
    let named = (steer.model.as_ref(), steer.effort);
    let steered = match known {
        true => item
            .model_plan
            .steer(&item.id, stage, named, (by.into(), archon_core::now())),
        false => None,
    };
    let Some(choices) = steered else {
        let ids: Vec<&str> = spec.file.stages.iter().map(|s| s.id.as_str()).collect();
        return Err(ArchonError::Invalid(format!(
            "item {} has no stage {stage:?}; its stages are {}",
            item.id,
            ids.join(", ")
        )));
    };
    assert!(!choices.is_empty(), "a plan gives every stage a choice");
    Ok(Some(format!(
        "stage `{stage}` now runs on {} at effort {}",
        choices[0].model, choices[0].effort
    )))
}
