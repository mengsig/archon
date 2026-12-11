//! `steer_item`: change a queued or running item without cancelling it
//! (ARCHITECTURE §6.6). A running item is steered through its live run; one
//! that waits has what it runs next changed; a failed one a shape steer
//! revives on its branch.

use archon_core::catalog::StageKind;
use archon_core::cost::format_usd;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::model::ModelReasons;
use archon_core::plan_origin::PlannedPlan;
use archon_core::protocol::{ItemPatch, Reply};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::steer::{RunEdit, Steer, SteerRecord, SteeredBy};
use archon_pipeline::PipelineSpec;

use super::items;
use super::revise::{self, Ceiling};
use crate::context::DaemonContext;
use crate::executor::steer::{self as live, Asked, Current, Erased, Sources};
use crate::executor::{frozen, revived};
use crate::knobs;
use crate::resolve::RepoEnv;
use crate::sizing;

mod unstarted;

/// An item can start or end between reading its state and taking the run
/// table; a steer follows it this often before it gives up.
const STATE_CHANGES: usize = 3;

/// Replies `Reply::Item` with the item as steered (`ItemBudgetsOff` when
/// it set a budget while budgets are off). Its `autonomy` is checked first
/// and applied after the rest, as `update_item` would. A steer that reshapes
/// a waiting direct item clears an accepted risk in the same write, saying so.
pub(super) async fn steer(
    ctx: &DaemonContext,
    by: SteeredBy,
    id: &QueueItemId,
    steer: Steer,
) -> Result<Reply, ArchonError> {
    let escalate = steer.autonomy.as_ref().and_then(|knobs| knobs.escalate);
    if let Some(why) = reshape_of(&steer)
        && escalate.is_some()
    {
        return Err(ArchonError::Invalid(format!(
            "this steer reshapes item {id} ({why}): set autonomy.escalate in a steer of its own"
        )));
    }
    steer_knobs(ctx, by, id, steer).await
}

/// Why `steer` gives an item a stage list of its own, if it does: any
/// switch, to direct too, or an inserted stage.
fn reshape_of(steer: &Steer) -> Option<String> {
    if let Some(target) = &steer.switch_pipeline {
        return Some(format!("it was switched to the {target} pipeline"));
    }
    steer
        .insert_stage
        .as_ref()
        .map(|_| "a stage was inserted into its pipeline".to_owned())
}

/// Refuse reshaping a running build that holds an accepted risk: its prompt
/// cannot change, and a live switch would carry or drop it.
fn check_live_reshape(item: &QueueItem, steer: &Steer) -> Result<(), ArchonError> {
    assert!(
        item.state.is_active(),
        "only a started build is steered live"
    );
    let Some(why) = reshape_of(steer) else {
        return Ok(());
    };
    if !item.risk_accepted {
        return Ok(());
    }
    Err(ArchonError::InvalidTransition(format!(
        "item {} is {} with its risk accepted, so it cannot be reshaped ({why}): cancel it and \
         retry it with escalate=on first",
        item.id,
        item.state.kind()
    )))
}

/// Refuse an `autonomy.escalate` change `knobs` asks of `item` before any
/// live effect of the same request reaches its run.
async fn check_risk_first(
    ctx: &DaemonContext,
    item: &QueueItem,
    knobs: &archon_core::autonomy::AutonomyPatch,
    by: SteeredBy,
) -> Result<(), ArchonError> {
    use super::risk_accept::{Provenance, check_unstarted, decide_for};
    let provenance = Provenance::of(by.into());
    let change = decide_for(ctx, item, knobs.escalate, &provenance).await?;
    check_unstarted(item, &change)
}

async fn steer_knobs(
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
    check_risk_first(ctx, &item, &knobs, by).await?;
    if item.state.is_active() {
        check_live_reshape(&item, &steer)?;
    }
    // The update runs after the switch, so its knobs are read on the target.
    if let Some(target) = &steer.switch_pipeline {
        revise::check_switch(ctx, &item, &knobs, target).await?;
    } else {
        revise::prepare(ctx, &item, &knobs, Ceiling::Enforced).await?;
    }
    let mut running = matches!(item.state, QueueState::Running { .. });
    // An escalate change can be refused by what lands before the run table
    // is held, so it is checked again there, before the steer is stored.
    if knobs.escalate.is_some() {
        // Boxed: the handlers' dispatch future holds this one inline.
        let held = Box::pin(unstarted::steer_then_update(
            ctx,
            (by, id),
            &steer,
            patch.clone(),
        ));
        match held.await? {
            Some(reply) => return Ok(reply),
            // It was running by then, whatever it was when read above.
            None => running = true,
        }
    }
    // With sizing off, the steer is delivered before the update is stored, as in 1.6.3.
    if ctx.config.models.effort_sizing() && running {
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
    let steered = steer_run_or_waiting(ctx, by, id, steer).await?;
    let revised = items::update(ctx, id, patch, by.into()).await?;
    Ok(budgets_off_of(steered, revised))
}

/// The reply to a steer and the update after it: the update's item, said
/// to be set while budgets are off when the steer's was.
fn budgets_off_of(steered: Reply, revised: Reply) -> Reply {
    match (steered, revised) {
        (Reply::ItemBudgetsOff(_), Reply::Item(item)) => Reply::ItemBudgetsOff(item),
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
    let asked = Asked {
        by,
        env: &env,
        sources: &sources,
        steer: &steer,
        plan: None,
        catalog: catalog.as_ref(),
    };
    let Some((steered, revised)) = steer_and_update(ctx, &asked, id, patch).await? else {
        return Ok(None);
    };
    let steered = items::item_reply(ctx, steered, steer.budget_usd.is_some()).await;
    Ok(Some(budgets_off_of(steered, revised)))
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
) -> Result<Option<(QueueItem, Reply)>, ArchonError> {
    let (follow, steered, stored) = {
        let mut table = ctx.runs.lock().await;
        let steering: Erased<'_, _> = Box::pin(live::steer_stored(ctx, &mut table, asked, id));
        let Some((follow, steered)) = steering.await? else {
            return Ok(None);
        };
        let by = asked.by.into();
        let storing: Erased<'_, _> =
            Box::pin(items::update_steered(ctx, &mut table, id, (patch, by)));
        let stored = storing.await;
        (follow, steered, stored)
    };
    assert_eq!(&steered.id, id, "the item that was steered");
    // The steer is stored whether or not the update was, so its work is owed.
    live::follow_steer(ctx, id, follow).await;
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
    mut steer: Steer,
) -> Result<Reply, ArchonError> {
    let catalog = steer_catalog(ctx, &mut steer).await?;
    let item = ctx.store.lock().await.item(id)?;
    let env = RepoEnv::load(ctx, item.repo.as_ref()).await?;
    let sources = Sources::read(&env, &item, &steer)?;
    let asked = Asked {
        by,
        env: &env,
        sources: &sources,
        steer: &steer,
        plan: None,
        catalog: catalog.as_ref(),
    };
    let item = steer_as(ctx, &asked, id).await?;
    Ok(super::items::item_reply(ctx, item, steer.budget_usd.is_some()).await)
}

/// Steer the item through its live run or as it waits, whichever it is by
/// the time the run table is held.
async fn steer_as(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    id: &QueueItemId,
) -> Result<QueueItem, ArchonError> {
    for _ in 0..STATE_CHANGES {
        let item = ctx.store.lock().await.item(id)?;
        let steered = match item.state {
            QueueState::Running { .. } => {
                check_live_reshape(&item, asked.steer)?;
                live::steer_run(ctx, asked, id).await?
            }
            _ => steer_waiting(ctx, asked, id).await?,
        };
        if let Some(item) = steered {
            assert_eq!(&item.id, id, "the item that was steered");
            ctx.dispatch.notify_one();
            return Ok(item);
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
        check_risk_first(ctx, &item, knobs, by).await?;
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
    let asked = Asked {
        by,
        env: &env,
        sources: &Sources::default(),
        steer: &steer,
        catalog: None,
        plan: running_plan(ctx, (&env, by), run, &mut patch).await?,
    };
    assert!(patch.brief_append.is_none() && patch.model_plan.is_none());
    let ended = || {
        ArchonError::Unavailable(format!(
            "item {id} ended its run while it was updated; send the update again"
        ))
    };
    if !ctx.config.models.effort_sizing() {
        // As 1.6.3: the note is delivered before the rest of the patch is stored.
        live::steer_run(ctx, &asked, id).await?.ok_or_else(ended)?;
        return items::update(ctx, id, patch, by.into()).await;
    }
    // Boxed: the handlers' dispatch future holds this one inline.
    let both = Box::pin(steer_and_update(ctx, &asked, id, patch)).await?;
    Ok(both.ok_or_else(ended)?.1)
}

/// The model plan `patch` gives a running item, taken out of the patch with
/// its reasons, and filled and checked for the stages its run has now.
async fn running_plan(
    ctx: &DaemonContext,
    (env, by): (&RepoEnv, SteeredBy),
    run: &archon_core::id::PipelineRunId,
    patch: &mut ItemPatch,
) -> Result<Option<(PlannedPlan, Option<ModelReasons>)>, ArchonError> {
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
    let reasons = patch.model_reasons.take();
    let route = crate::knobs::ItemRoute::new(&item);
    let asked = (plan, reasons.as_ref());
    let given = items::resolve_draft(ctx, (env, route), &spec, asked, (by.into(), None)).await?;
    let plan = items::filled_plan(ctx, route, env, &spec, &spec, given, None).await?;
    items::check_plan(ctx, env, &spec, &plan)?;
    items::check_reasons(&spec, reasons.as_ref())?;
    assert!(plan.0.len() >= spec.file.stages.len(), "a choice per stage");
    Ok(Some((plan, reasons)))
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
    steer_loaded(ctx, asked, &loaded).await.map(Some)
}

/// Steer `loaded`, an item with no live run as read under the run table the
/// caller holds; the item as stored.
async fn steer_loaded(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    loaded: &QueueItem,
) -> Result<QueueItem, ArchonError> {
    let changed = changed_loaded(ctx, asked, loaded).await?;
    let stored = store_steer(ctx, asked, loaded, changed).await?;
    assert_eq!(stored.id, loaded.id, "the item that was steered");
    Ok(stored)
}

/// What steering `loaded`, an item with no live run, would make of it;
/// nothing is stored.
async fn changed_loaded(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    loaded: &QueueItem,
) -> Result<Changed, ArchonError> {
    assert!(asked.plan.is_none(), "only a live run is replanned whole");
    check_steerable(loaded, asked.steer)?;
    let (_, spec) = knobs::item_specs(asked.env, loaded)?;
    let spec = live::shaped(ctx, loaded, spec).await?;
    let changed = changed_item(ctx, asked, loaded, &spec).await?;
    assert_eq!(changed.item.id, loaded.id, "the item that was steered");
    Ok(changed)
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
    if steer.extend_minutes.is_some() {
        return refuse("has no running stage to give more time");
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
    let cleared = shape
        .as_ref()
        .and_then(|_| reshape_of(asked.steer))
        .and_then(|why| super::risk_accept::clear_on_reshape(&mut item, &why));
    if cleared.is_some() {
        what.push("cleared its accepted risk".to_owned());
    }
    item.updated_at = item.updated_at.max(now).max(loaded.updated_at);
    let what = what.join("; ");
    let record = SteerRecord {
        at: now,
        by: asked.by,
        what: what.clone(),
        note: asked.steer.note.as_ref().map(|note| note.trim().to_owned()),
    };
    let (key, value) = live::history_update(&store, &item.id, record)?;
    let item = if let Some((edit, stages)) = &shape {
        let shape = waiting_shape(&store, asked, &item, edit, stages)?;
        store.apply_shape_steer(&item, shape.as_ref(), (&key, &value), now)?
    } else {
        store.update_item_with_kv(&item, &[(&key, &value)])?;
        item
    };
    drop(store);
    assert!(
        cleared.is_none() || !item.risk_accepted,
        "a reshaped item escalates again"
    );
    let text = live::history_line(&item.id, asked.by, &what, asked.steer.note.as_deref());
    items::post_note(ctx, &item.id, &text).await;
    if let Some(note) = &cleared {
        super::risk_accept::announce(ctx, &item.id, note).await;
    }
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
