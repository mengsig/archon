//! Steering a live run without cancelling it (ARCHITECTURE §6.6). A steer is
//! worked out against the run as stored and checked by building the driver
//! it would leave; then it is stored together with what it owes the live
//! agents, and the run's driver is rebuilt from the store. That is the path
//! a restart takes, so a steered run replays the same after one.

mod audit;
mod notice;
mod owed;
mod plan;
mod shape;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use archon_core::Timestamp;
use archon_core::error::ArchonError;
use archon_core::id::{NotificationId, QueueItemId, StageRunId};
use archon_core::model::{ModelPlan, ModelReasons};
use archon_core::protocol::{Adoption, ItemPatch, MAX_FRAME_BYTES, PlanAdoption};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{PipelineRun, StageOutcome, StageRun};
use archon_core::steer::{RunEdit, Steer, SteerRecord, SteeredBy};
use archon_queue::Store;

use super::spawn::{ParentBinding, StoredSpawn};
use super::{FollowUp, RunTable, load_spawn, recover, run_follow_up, settle, siblings, spawn};
use crate::context::DaemonContext;
use crate::handlers::{ItemDetailView, check_amended_detail};
use crate::learned::{FilledPlan, RoutingUpdate};
use crate::resolve::RepoEnv;

pub(crate) use audit::{append_record, history_update, notes_since, records};
pub(super) use notice::note_message;
pub(super) use owed::{Locks, tell};
pub(crate) use owed::{deliver, owed};
pub(crate) use plan::started_stages;
pub(crate) use shape::{Current, Sources, kept_shape};
pub(crate) use shape::{correct_shaped, reshape, shaped, shaped_in, switched_to};

use owed::Delivery;
pub(crate) use plan::adoptions;
use plan::{Change, Tune};

/// The least Aether is told an agent may still spend: zero would lift its cap.
pub(super) const MIN_GRANT_USD: f64 = 0.01;
/// How much of a note the item's feed repeats.
const NOTE_PREVIEW_CHARS: usize = 240;

/// A steer with who asked and what was read for it before any lock.
#[derive(Debug, Clone)]
pub(crate) struct Asked<'a> {
    pub by: SteeredBy,
    pub env: &'a RepoEnv,
    pub sources: &'a Sources,
    pub steer: &'a Steer,
    pub catalog: Option<&'a archon_core::model_tier::ModelCatalog>,
    /// A whole new, checked model plan (`update_item` on a running item).
    pub plan: Option<(FilledPlan, Option<ModelReasons>)>,
    pub detail_view: Option<&'a ItemDetailView>,
    /// The rest of an update whose brief change is applied as a live steer.
    pub reply_patch: Option<&'a ItemPatch>,
}

/// An item as a steer left it, with when each plan key the steer changed
/// takes effect on its live run; empty for an item that waits.
#[derive(Debug, Clone)]
pub(crate) struct Steered {
    pub item: QueueItem,
    pub adoption: Vec<PlanAdoption>,
    /// The live retunes a `Now` adoption rests on, until delivery confirms them.
    pub retuned: Vec<plan::Retuned>,
    /// The model plan the steer found, read under the run table it changed it under.
    pub original: ModelPlan,
    /// The model plan the steer stored, which a later writer may have changed since.
    pub wrote: ModelPlan,
}

impl Steered {
    /// An item steered with no live run: nothing is adopted now.
    pub(crate) fn waiting(item: QueueItem) -> Self {
        Self {
            original: item.model_plan.plan().clone(),
            wrote: item.model_plan.plan().clone(),
            item,
            adoption: Vec::new(),
            retuned: Vec::new(),
        }
    }
}

/// Steer the live run of item `id`. `None` when the item has no live run
/// (any more), so nothing changed.
pub(crate) async fn steer_run(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    id: &QueueItemId,
) -> Result<Option<Steered>, ArchonError> {
    let stored = {
        let mut table = ctx.runs.lock().await;
        steer_stored(ctx, &mut table, asked, id).await?
    };
    let Some((follow, mut steered)) = stored else {
        return Ok(None);
    };
    follow_steer(ctx, id, follow).await;
    confirm_adoption(ctx, &mut steered, asked.by).await?;
    Ok(Some(steered))
}

/// The stages of `run` a steer removed before they started.
pub(crate) async fn removed_stages(
    ctx: &DaemonContext,
    run: &PipelineRun,
) -> Result<BTreeSet<String>, ArchonError> {
    let blueprint = recover::blueprint(ctx, run).await?;
    let removed = plan::removed(&blueprint);
    assert!(
        removed.iter().all(|id| blueprint.spec.stage(id).is_some()),
        "only stages of the run's pipeline are removed"
    );
    Ok(removed)
}

/// After delivery, turn each `Now` adoption whose every live retune Aether
/// refused for good (the old choice kept, nothing owed) to the next attempt,
/// and say so in the item's history. A retune still owed is retried, so stays.
pub(crate) async fn confirm_adoption(
    ctx: &DaemonContext,
    steered: &mut Steered,
    by: SteeredBy,
) -> Result<(), ArchonError> {
    if steered.retuned.is_empty() {
        return Ok(());
    }
    let mut store = ctx.store.lock().await;
    let mut took = BTreeSet::new();
    for retune in &steered.retuned {
        let stage = store.stage_run(&retune.stage)?;
        assert_eq!(stage.stage_id, retune.key, "a retune of its own key");
        let now = stage.current_choice();
        let adopted = (&now.model, now.effort) == (&retune.choice.model, retune.choice.effort);
        if adopted || owed::owes_choice(&store, &retune.stage, &retune.choice)? {
            took.insert(retune.key.clone());
        }
    }
    let refused = steered
        .adoption
        .iter_mut()
        .filter(|a| a.adoption == Adoption::Now && !took.contains(&a.key));
    let mut what = Vec::new();
    for adopted in refused {
        adopted.adoption = Adoption::NextAttempt;
        what.push(format!(
            "Aether refused the live retune; {}",
            adopted.text()
        ));
    }
    if what.is_empty() {
        return Ok(());
    }
    let QueueState::Running { run } = &steered.item.state else {
        return Ok(());
    };
    let record = SteerRecord {
        at: archon_core::now(),
        by,
        what: what.join("; "),
        note: None,
        scope_version: None,
    };
    audit::record(&mut store, &steered.item.id, Some(run), record)
}

/// Store the steer of item `id`'s live run with the caller's run table, and
/// return the Aether work it owes; `None` when the item has no live run.
pub(crate) async fn steer_stored(
    ctx: &DaemonContext,
    table: &mut RunTable,
    asked: &Asked<'_>,
    id: &QueueItemId,
) -> Result<Option<(FollowUp, Steered)>, ArchonError> {
    let repo = ctx.store.lock().await.item(id)?.repo;
    let per_item_cap = crate::resolve::item_caps(ctx, repo.as_ref()).budget_usd_per_item;
    let Some((run, stages)) = live_run(ctx, id).await? else {
        return Ok(None);
    };
    if table.merging.contains(&run.id) {
        return Err(ArchonError::Unavailable(format!(
            "the roles of {id} are being merged right now; steer it again in a moment"
        )));
    }
    let delivering = super::ship::delivering(table, &*ctx.store.lock().await, &run.id)?;
    let change = plan::plan(ctx, asked, &run, &stages, per_item_cap, delivering).await?;
    let adoption = change.adoption.clone();
    let retuned = change.retuned.clone();
    let original = change.original.clone();
    let wrote = change.blueprint.item.model_plan.plan().clone();
    let follow = apply(ctx, table, run, change, asked).await?;
    let item = ctx.store.lock().await.item(id)?;
    assert_eq!(&item.id, id, "the store returns the item asked for");
    let steered = Steered {
        item,
        adoption,
        retuned,
        original,
        wrote,
    };
    Ok(Some((follow, steered)))
}

/// A boxed future whose type nests too deep for the compiler to check it
/// inline in the handlers' dispatch future.
pub(crate) type Erased<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Do the Aether work a stored steer of item `id` owes.
pub(crate) async fn follow_steer(ctx: &DaemonContext, id: &QueueItemId, follow: FollowUp) {
    let work: Erased<'_, _> = Box::pin(run_follow_up(ctx, follow));
    // Everything owed is stored, so the sweep repeats what fails here.
    if let Err(error) = work.await {
        tracing::warn!(item = %id, %error, "steer stored; the sweep repeats its follow-up work");
    }
}

/// The live run of item `id` whose later stages an update may size again,
/// checked before the update stores anything; `None` when no run is live.
/// Refused while its roles merge or when its driver cannot be rebuilt.
pub(crate) async fn resizable_run(
    ctx: &DaemonContext,
    table: &RunTable,
    id: &QueueItemId,
) -> Result<Option<PipelineRun>, ArchonError> {
    let Some((run, _)) = live_run(ctx, id).await? else {
        return Ok(None);
    };
    assert_eq!(&run.item, id, "the item's own run");
    if table.merging.contains(&run.id) {
        return Err(ArchonError::Unavailable(format!(
            "the roles of {id} are being merged right now, so nothing of it was updated; send \
             the update again in a moment"
        )));
    }
    let blueprint = recover::blueprint(ctx, &run).await?;
    let dry = recover::driver_of(ctx, &run, blueprint).await;
    dry.map_err(plan::not_runnable)?;
    Ok(Some(run))
}

/// Say in the history of `run`'s item that an update sized its later stages
/// again, each key it changed from `before` to `after` applying from its next
/// attempt; stored with the item, before [`rebuild_resized`].
pub(crate) fn record_resized(
    store: &mut Store,
    run: &PipelineRun,
    by: SteeredBy,
    (before, after): (&ModelPlan, &ModelPlan),
) -> Result<(), ArchonError> {
    assert!(!run.state.is_terminal(), "only a live run is sized again");
    let adoption = plan::adoptions(before, after, &[]);
    assert!(adoption.iter().all(|a| a.adoption == Adoption::NextAttempt));
    let what = std::iter::once(crate::sizing::RESIZED.to_owned())
        .chain(adoption.iter().map(PlanAdoption::text))
        .collect::<Vec<_>>()
        .join("; ");
    let (at, note) = (archon_core::now(), None);
    let record = SteerRecord {
        at,
        by,
        what,
        note,
        scope_version: None,
    };
    audit::record(store, &run.item, Some(&run.id), record)
}

/// Rebuild the driver of `run` from its item as an update just stored it,
/// the stages it has not started sized again. The caller has held the run
/// table since before it stored the item, so no stage started in between.
pub(crate) async fn rebuild_resized(
    ctx: &DaemonContext,
    table: &mut RunTable,
    run: PipelineRun,
    by: SteeredBy,
) -> Result<FollowUp, ArchonError> {
    assert!(!run.state.is_terminal(), "only a live run is rebuilt");
    let stages = ctx.store.lock().await.stage_runs(&run.id)?;
    assert!(stages.iter().all(|stage| stage.run == run.id));
    let text = history_line(&run.item, by, crate::sizing::RESIZED, None);
    let mut follow = FollowUp::poke();
    follow.merge(recover::resume_run(ctx, table, run.clone(), &stages).await?);
    settle::progress(ctx, &run, text).await?;
    Ok(follow)
}

/// Do the Aether work a stored re-sizing of item `id` owes.
pub(crate) async fn follow_resized(ctx: &DaemonContext, id: &QueueItemId, follow: FollowUp) {
    let work: Erased<'_, _> = Box::pin(run_follow_up(ctx, follow));
    // Everything owed is stored, so the sweep repeats what fails here.
    if let Err(error) = work.await {
        tracing::warn!(item = %id, %error, "sizing stored; the sweep repeats its follow-up work");
    }
}

/// The item's live run with its stage runs.
async fn live_run(
    ctx: &DaemonContext,
    id: &QueueItemId,
) -> Result<Option<(PipelineRun, Vec<StageRun>)>, ArchonError> {
    let store = ctx.store.lock().await;
    let QueueState::Running { run } = store.item(id)?.state else {
        return Ok(None);
    };
    let run = store.run(&run)?;
    if run.state.is_terminal() {
        return Ok(None);
    }
    assert_eq!(&run.item, id, "an item runs its own run");
    let stages = store.stage_runs(&run.id)?;
    Ok(Some((run, stages)))
}

/// Store `change`, rebuild the run's driver from the store, and return the
/// Aether work owed. The caller holds the run table.
async fn apply(
    ctx: &DaemonContext,
    table: &mut RunTable,
    run: PipelineRun,
    change: Change,
    asked: &Asked<'_>,
) -> Result<FollowUp, ArchonError> {
    assert!(!run.state.is_terminal(), "only a live run is steered");
    assert!(!change.what.is_empty(), "a steer changes something");
    let now = archon_core::now();
    let by = asked.by;
    let what = change.what.join("; ");
    let record = SteerRecord {
        at: now,
        by,
        what: what.clone(),
        note: change.note.clone(),
        scope_version: change
            .note
            .as_ref()
            .map(|_| change.blueprint.item.scope.version()),
    };
    let mut follow = FollowUp::poke();
    {
        let mut store = ctx.store.lock().await;
        let workspaces = notice_workspaces(&store, &change)?;
        if record.note.is_some() {
            check_live_amendment(
                ctx,
                &store,
                asked,
                &change.blueprint.item,
                &record,
                &workspaces,
            )?;
        }
        let notices = scope_notices(&change, by, workspaces)?;
        let routing = asked.plan.as_ref().map(|(filled, _)| &filled.routing);
        let updates = live_updates(&store, &change, by)?;
        store_blueprint(&mut store, &run, &change, now, routing, &updates)?;
        follow.merge(cancel_group(&mut store, table, &change, by, now)?);
        for (id, text) in notices {
            let note = change.note.as_deref().expect("the notice has an amendment");
            owe_note(&mut store, &id, note, by, text)?;
        }
        follow.steers = stage_tunes(&change).map(|(id, _)| id.clone()).collect();
        audit::record(&mut store, &run.item, Some(&run.id), record)?;
    }
    let text = history_line(&run.item, by, &what, change.note.as_deref());
    let noted = run.clone();
    if change.rebuild {
        let stages = ctx.store.lock().await.stage_runs(&run.id)?;
        follow.merge(recover::resume_run(ctx, table, run, &stages).await?);
    }
    settle::progress(ctx, &noted, text).await?;
    Ok(follow)
}

/// Whether `text` is a line [`history_line`] wrote.
pub(crate) fn is_history_line(text: &str) -> bool {
    text.starts_with(HISTORY_PREFIX)
}

const HISTORY_PREFIX: &str = "Steered ";

/// The line a steer leaves in the item's feed.
pub(crate) fn history_line(
    item: &QueueItemId,
    by: SteeredBy,
    what: &str,
    note: Option<&str>,
) -> String {
    assert!(!what.trim().is_empty(), "a steer changed something");
    match note {
        Some(note) => {
            let preview = super::clip(note.trim(), NOTE_PREVIEW_CHARS);
            format!("{HISTORY_PREFIX}{item} ({by}): {what}. Note: {preview}")
        }
        None => format!("{HISTORY_PREFIX}{item} ({by}): {what}."),
    }
}

/// The item, the run's variables and its edits, as the steer leaves them.
fn store_blueprint(
    store: &mut Store,
    run: &PipelineRun,
    change: &Change,
    now: Timestamp,
    routing: Option<&RoutingUpdate>,
    updates: &[(String, String)],
) -> Result<(), ArchonError> {
    let stored = store.item(&run.item)?;
    let mut item = change.blueprint.item.clone();
    assert_eq!(stored.id, item.id, "a steer changes its own item");
    assert_eq!(stored.state, item.state, "a steer leaves the item's state");
    if item != stored || routing.is_some() || !updates.is_empty() {
        item.updated_at = now.max(stored.updated_at);
        let mut entries = routing.map_or_else(Vec::new, RoutingUpdate::entries);
        entries.extend(
            updates
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
        store.update_item_with_kv(&item, &entries)?;
    }
    recover::save_run_vars(store, &run.id, &change.blueprint.vars)?;
    for edit in &change.edits {
        store.append_run_edit(&run.id, edit, now)?;
    }
    if change.reshaped {
        let switched = change.edits.iter().find_map(|edit| match edit {
            RunEdit::SwitchPipeline { pipeline, .. } => Some(pipeline.as_str()),
            _ => None,
        });
        shape::keep(store, &run.item, &change.blueprint.spec, switched)?;
    }
    Ok(())
}

/// Settle the aborted group's live stage runs as cancelled, each with the
/// stop its agent is owed: the driver then acts on the abort.
fn cancel_group(
    store: &mut Store,
    table: &mut RunTable,
    change: &Change,
    by: SteeredBy,
    now: Timestamp,
) -> Result<FollowUp, ArchonError> {
    let reason = format!("aborted by a steer ({by})");
    let mut follow = FollowUp::default();
    for id in &change.cancel {
        let stage = store.stage_run(id)?;
        assert!(!stage.state.is_terminal(), "planned under the run table");
        // A spawn still in flight has its agent stopped once it is recorded.
        if let Some(agent) = &stage.aether_agent {
            siblings::owe(store, id, agent, &reason)?;
            follow.sibling_stops.push(id.clone());
        }
        let outcome = StageOutcome::Cancelled {
            reason: Some(reason.clone()),
        };
        let settled = settle::settled_stage(stage, outcome, now);
        let settled = super::restatement::bound(store, settled)?;
        store.upsert_stage_run(&settled)?;
        super::restatement::forget(store, &settled)?;
        table.spawn_errors.remove(id);
    }
    let mut stops = follow.sibling_stops.iter();
    assert!(
        stops.all(|id| change.cancel.contains(id)),
        "only the aborted group is stopped"
    );
    Ok(follow)
}

/// Commit the item budget, stage grants, and their lead patches together.
fn live_updates(
    store: &Store,
    change: &Change,
    by: SteeredBy,
) -> Result<Vec<(String, String)>, ArchonError> {
    let mut updates = Vec::new();
    for (id, tune) in stage_tunes(change) {
        let mut stored = load_spawn(store, id)?;
        let before = stored.granted_budget();
        let lead = Delivery {
            key: NotificationId::new().as_str().to_owned(),
            choice: tune.choice.clone(),
            cost_budget_usd: regranted(&mut stored, tune),
            // Steers no longer extend deadlines; a step stored before still carries its own.
            deadline: None,
            interrupt: tune.choice.is_some(),
            lead: retuned_message(tune, by),
            // The note is a step of its own, so a refused model tells the lead nothing here.
            note: owed::RefusedNote::Note(None),
            helpers: None,
            relay: false,
        };
        if stored.granted_budget() != before {
            updates.push((spawn::request_key(id), serde_json::to_string(&stored)?));
        }
        if !lead.is_empty() {
            updates.push(owed::appended(store, id, lead)?);
        }
    }
    assert!(
        updates.len() <= 2 * change.live.len(),
        "one grant and one patch per stage"
    );
    Ok(updates)
}

fn stage_tunes(change: &Change) -> impl Iterator<Item = (&StageRunId, &Tune)> {
    change
        .live
        .iter()
        .filter(|(id, _)| !change.cancel.contains(*id))
}

type ScopeNotice = (String, Option<notice::AmendmentNotice>);

fn notice_workspaces(
    store: &Store,
    change: &Change,
) -> Result<BTreeMap<StageRunId, PathBuf>, ArchonError> {
    if change.note.is_none() {
        return Ok(BTreeMap::new());
    }
    let mut workspaces = BTreeMap::new();
    for (id, _) in stage_tunes(change) {
        let spawn = load_spawn(store, id)?;
        if !spawn.scope_in_create() {
            assert!(spawn.request.workspace.is_absolute());
            workspaces.insert(id.clone(), spawn.request.workspace);
        }
    }
    assert!(workspaces.len() <= change.live.len());
    Ok(workspaces)
}

fn check_live_amendment(
    ctx: &DaemonContext,
    store: &Store,
    asked: &Asked<'_>,
    item: &QueueItem,
    record: &SteerRecord,
    workspaces: &BTreeMap<StageRunId, PathBuf>,
) -> Result<(), ArchonError> {
    assert_eq!(record.scope_version, Some(item.scope.version()));
    let view = asked
        .detail_view
        .expect("the reply view was read before the steer");
    let text = record
        .note
        .as_deref()
        .expect("a scope amendment carries a note");
    let mut recipients = Vec::new();
    if text.contains("[clarification:") {
        for id in workspaces.keys() {
            if let Some(agent) = store.stage_run(id)?.aether_agent {
                recipients.push(agent);
            }
        }
    }
    // A combined update stores the steer before applying the rest of the patch.
    let patch_after = asked
        .reply_patch
        .filter(|patch| **patch != ItemPatch::default());
    for patch in std::iter::once(None).chain(patch_after.map(Some)) {
        let mut detail = view.project_amendment(ctx, store, item.clone(), patch)?;
        let mut answer_bytes = 0;
        for agent in &recipients {
            for question in &mut detail.clarifications {
                if crate::clarifications::apply_answer(question, agent, text, record.at) {
                    answer_bytes += text.len();
                    if answer_bytes > MAX_FRAME_BYTES {
                        return Err(ArchonError::Invalid(
                            "amendment answers would exceed the item scope reply limit".into(),
                        ));
                    }
                }
            }
        }
        append_record(&mut detail.steers, record.clone());
        check_amended_detail(detail)?;
    }
    Ok(())
}

fn scope_notices(
    change: &Change,
    by: SteeredBy,
    workspaces: BTreeMap<StageRunId, PathBuf>,
) -> Result<BTreeMap<StageRunId, ScopeNotice>, ArchonError> {
    let Some(note) = &change.note else {
        return Ok(BTreeMap::new());
    };
    let item = &change.blueprint.item;
    assert!(item.scope.version() >= 2);
    assert_eq!(
        item.scope.amendments().last(),
        Some((item.scope.version(), note.as_str()))
    );
    let mut notices = BTreeMap::new();
    for (id, workspace) in workspaces {
        let location = (&item.id, workspace.as_path());
        let delivery = notice::prepare(note, by, Some(item.scope.version()), location)?;
        notices.insert(id, delivery);
    }
    Ok(notices)
}

/// Owe stage run `id` the steer's `note`, apart from Archon's own text: a step
/// for its lead, then one for the agents beneath it, each under its own key.
fn owe_note(
    store: &mut Store,
    id: &StageRunId,
    note: &str,
    by: SteeredBy,
    (text, attachment): ScopeNotice,
) -> Result<(), ArchonError> {
    assert!(!note.trim().is_empty(), "a steer's note says something");
    assert!(!text.trim().is_empty(), "a steer has a delivery to owe");
    if let Some(agent) = store.stage_run(id)?.aether_agent {
        crate::agent_messages::grant_reply(store, &agent, None)?;
        crate::clarifications::answer(store, &agent, note)?;
    }
    let helpers = match attachment {
        Some(attachment) => notice::HelperNotice::Attached(attachment),
        None => notice::HelperNotice::Text(text.clone()),
    };
    let to_lead = Delivery {
        key: NotificationId::new().as_str().to_owned(),
        lead: Some(text),
        relay: relays(by),
        ..Delivery::default()
    };
    let to_helpers = Delivery {
        key: NotificationId::new().as_str().to_owned(),
        helpers: Some(helpers),
        relay: relays(by),
        ..Delivery::default()
    };
    assert_ne!(to_lead.key, to_helpers.key, "each step is keyed apart");
    owed::owe(store, id, to_lead)?;
    owed::owe(store, id, to_helpers)
}

/// What the stage run's agent may spend after the item's budget changed;
/// `Some` when Aether enforces the cap and must be told.
fn regranted(stored: &mut StoredSpawn, tune: &Tune) -> Option<f64> {
    let delta = tune.budget_delta?;
    let granted = stored.granted_budget()?;
    assert!(
        delta.is_finite() && granted.is_finite(),
        "budgets are amounts"
    );
    let now = (granted + delta).max(MIN_GRANT_USD);
    if stored.parent == ParentBinding::Pending {
        stored.request.cost_budget_usd = Some(now);
    } else {
        stored.steered_cost_budget_usd = Some(now);
    }
    (stored.request.aether_cost_budget == Some(true)).then_some(now)
}

/// Whether a steer's note is the operator's own words, relayed as theirs;
/// anything else reaches an agent as Archon's note.
pub(super) fn relays(by: SteeredBy) -> bool {
    by == SteeredBy::Operator
}

/// Archon's word to the stage's own agent that it now runs on its new model.
fn retuned_message(tune: &Tune, by: SteeredBy) -> Option<String> {
    let choice = tune.choice.as_ref()?;
    Some(format!(
        "Archon steer ({by}): you now run on {} at effort {}. Go on with your task where you \
         left off; nothing you did is lost.",
        choice.model, choice.effort
    ))
}
