//! Working out what a steer does to a live run, with nothing stored: the
//! blueprint its driver is rebuilt from, the edits to record, the stage runs
//! to end, and what each live stage run's agents are owed.

use std::collections::{BTreeMap, BTreeSet};

use archon_core::catalog::StageKind;
use archon_core::cost::format_usd;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::model::{ModelChoice, ModelPlan};
use archon_core::plan_origin::CatalogCheck;
use archon_core::policy::ModelPolicy;
use archon_core::protocol::{Adoption, PlanAdoption};
use archon_core::run::{PipelineRun, RunState, StageRun};
use archon_core::steer::{RunEdit, Steer, Then};
use archon_pipeline::reviewer_plan::PolicyReach;
use archon_pipeline::spec::StageSpec;
use archon_pipeline::{PipelineSpec, reshape};

use super::{Asked, shape};
use crate::context::DaemonContext;
use crate::executor::recover::{self, Blueprint};
use crate::knobs;

/// The template variable every stage prompt reads the brief from.
const BRIEF_VARIABLE: &str = "task.brief";

/// What a steer puts on one live stage run: its stored request and agent.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Tune {
    pub choice: Option<ModelChoice>,
    /// Dollars added to (or taken from) what the agent may still spend.
    pub budget_delta: Option<f64>,
}

/// One steer of a live run, worked out and checked.
#[derive(Debug, Clone)]
pub(super) struct Change {
    /// What the run's driver is built from once the steer is stored.
    pub blueprint: Blueprint,
    pub edits: Vec<RunEdit>,
    /// The stages changed, so the item keeps them for its later runs.
    pub reshaped: bool,
    /// Live stage runs of an aborted group.
    pub cancel: Vec<StageRunId>,
    /// Every live stage run whose agents the steer reaches.
    pub live: BTreeMap<StageRunId, Tune>,
    pub note: Option<String>,
    /// For the item's history, one entry per thing changed.
    pub what: Vec<String>,
    /// When each plan key the steer changed takes effect.
    pub adoption: Vec<PlanAdoption>,
    /// The live retunes a `Now` adoption rests on, confirmed after delivery.
    pub retuned: Vec<Retuned>,
    /// The item's model plan as the steer found it, under the run table.
    pub original: ModelPlan,
    /// The driver reads something the steer changed.
    pub rebuild: bool,
}

impl Change {
    /// Nothing changed yet of the run `blueprint` describes.
    fn of(blueprint: Blueprint) -> Self {
        Self {
            blueprint,
            edits: Vec::new(),
            reshaped: false,
            cancel: Vec::new(),
            live: BTreeMap::new(),
            note: None,
            what: Vec::new(),
            adoption: Vec::new(),
            retuned: Vec::new(),
            original: ModelPlan::default(),
            rebuild: false,
        }
    }
}

/// Where the run is while it is steered.
struct At<'a> {
    run: &'a PipelineRun,
    stages: &'a [StageRun],
    /// The stage `model`, `effort` and `abort` are about.
    target: &'a str,
    /// A delivery of the run is queued, running or recorded.
    delivering: bool,
}

impl At<'_> {
    fn live(&self) -> impl Iterator<Item = &StageRun> {
        self.stages
            .iter()
            .filter(|stage| !stage.state.is_terminal())
    }
}

/// A live stage run of plan key `key` the steer moves to `choice` now.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Retuned {
    pub key: String,
    pub stage: StageRunId,
    pub choice: ModelChoice,
}

/// The live retunes `change` owes: stage runs it gives a new choice and
/// does not stop. Reviewers and workers are fixed in a running lead's contract.
fn retunes(change: &Change, at: &At<'_>) -> Vec<Retuned> {
    let retuned: Vec<Retuned> = at
        .live()
        .filter(|stage| !change.cancel.contains(&stage.id))
        .filter_map(|stage| {
            let choice = change.live.get(&stage.id)?.choice.clone()?;
            Some(Retuned {
                key: stage.stage_id.clone(),
                stage: stage.id.clone(),
                choice,
            })
        })
        .collect();
    assert!(
        retuned.len() <= change.live.len(),
        "one per tuned stage run"
    );
    retuned
}

/// The keys `before` and `after` hold apart: `Now` when a live stage run of
/// the key is `retuned`, else from the stage's next attempt.
pub(crate) fn adoptions(
    before: &ModelPlan,
    after: &ModelPlan,
    retuned: &[Retuned],
) -> Vec<PlanAdoption> {
    let keys: BTreeSet<&String> = before.0.keys().chain(after.0.keys()).collect();
    let changed = keys
        .into_iter()
        .filter(|key| before.choices_for(key) != after.choices_for(key));
    let adoption: Vec<PlanAdoption> = changed
        .map(|key| PlanAdoption {
            key: key.clone(),
            adoption: match retuned.iter().any(|r| &r.key == key) {
                true => Adoption::Now,
                false => Adoption::NextAttempt,
            },
        })
        .collect();
    assert!(
        adoption.len() <= before.0.len() + after.0.len(),
        "one entry per key"
    );
    adoption
}

/// Record when each key the whole steer changed from `original` takes
/// effect, for its reply and the item's history.
fn adopt(change: &mut Change, original: &ModelPlan, at: &At<'_>) {
    assert!(change.adoption.is_empty(), "adoption is settled once");
    change.retuned = retunes(change, at);
    let after = change.blueprint.item.model_plan.plan();
    change.adoption = adoptions(original, after, &change.retuned);
    let texts: Vec<String> = change.adoption.iter().map(PlanAdoption::text).collect();
    change.what.extend(texts);
    change.original = original.clone();
    debug_assert!(change.adoption.len() <= change.what.len());
}

/// Refuse a steer that leaves the item a reviewer its model policy, as it
/// stands now, denies or puts over its maximum effort.
fn check_reviewers(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    change: &Change,
) -> Result<(), ArchonError> {
    let plan = &change.blueprint.item.model_plan;
    let reach = match plan.catalog_check.as_deref() {
        Some(CatalogCheck::Deferred { .. }) => PolicyReach::Pending,
        _ => PolicyReach::Full,
    };
    let policy = asked.env.resolved_policy(ctx);
    assert!(
        !change.blueprint.spec.file.stages.is_empty(),
        "a run has stages"
    );
    archon_pipeline::reviewer_plan::check_reviewer_policy(plan, (&policy, reach))
}

fn no_stage(spec: &PipelineSpec, stage: &str) -> ArchonError {
    let ids: Vec<&str> = spec.file.stages.iter().map(|s| s.id.as_str()).collect();
    ArchonError::Invalid(format!(
        "the run has no stage {stage:?}; its stages are {}",
        ids.join(", ")
    ))
}

/// A steer whose result no driver can run is the steer's mistake.
pub(super) fn not_runnable(error: ArchonError) -> ArchonError {
    match error {
        ArchonError::Pipeline(why) | ArchonError::Invalid(why) => {
            ArchonError::Invalid(format!("the run could not continue with this steer: {why}"))
        }
        other => other,
    }
}

/// Work out `asked` for `run`, whose stage runs are `stages`, and check it
/// by building the driver it would leave. `delivering`: see [`At`].
pub(super) async fn plan(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    run: &PipelineRun,
    stages: &[StageRun],
    per_item_cap: f64,
    delivering: bool,
) -> Result<Change, ArchonError> {
    assert!(stages.iter().all(|stage| stage.run == run.id));
    let Some(live_stage) = run.state.live_stage() else {
        return Err(ArchonError::InvalidTransition(format!(
            "run {} is no longer at a stage, so it cannot be steered; `archon queue show {}` shows where it ended",
            run.id, run.item
        )));
    };
    let target = asked.steer.stage.as_deref().unwrap_or(live_stage);
    let at = At {
        run,
        stages,
        target,
        delivering,
    };
    let mut change = Change::of(recover::blueprint(ctx, run).await?);
    let original = change.blueprint.item.model_plan.plan().clone();
    let before = crate::sizing::Inputs::of(&change.blueprint.item);
    let carried = asked
        .catalog
        .map(|_| change.blueprint.item.model_plan.plan().clone());
    amend(&mut change, asked.steer, &at)?;
    replan(&mut change, asked, &at, &before);
    reshape_run(ctx, asked, &mut change, &at).await?;
    retime(ctx, asked, &mut change)?;
    check_reviewers(ctx, asked, &change)?;
    retune(ctx, asked, &mut change, &at)?;
    if let Some(catalog) = asked.catalog {
        let plan = change.blueprint.item.model_plan;
        change.blueprint.item.model_plan =
            plan.checked_request_catalog(catalog, carried.as_ref())?;
    }
    rebudget(&mut change, asked.steer, &at, per_item_cap);
    abort(ctx, asked, &mut change, &at)?;
    resize(
        ctx,
        &asked.env.resolved_policy(ctx),
        &mut change,
        (&at, &before),
    );
    check_reviewers(ctx, asked, &change)?;
    adopt(&mut change, &original, &at);
    let dry = recover::driver_of(ctx, run, change.blueprint.clone()).await;
    dry.map_err(not_runnable)?;
    assert!(!change.what.is_empty(), "a checked steer changes something");
    Ok(change)
}

/// The steer's stage timeouts, checked against the run's stages, for the
/// agents spawned from now.
fn retime(ctx: &DaemonContext, asked: &Asked<'_>, change: &mut Change) -> Result<(), ArchonError> {
    let timeouts = &asked.steer.stage_timeouts;
    crate::handlers::check_stage_timeouts(ctx, &change.blueprint.spec, timeouts)?;
    if timeouts.is_empty() {
        return Ok(());
    }
    let item = &mut change.blueprint.item;
    item.stage_timeouts.extend(timeouts.clone());
    assert!(
        timeouts
            .keys()
            .all(|stage| item.stage_timeouts.contains_key(stage)),
        "every timeout asked is stored"
    );
    change
        .what
        .push("updated stage timeouts for future spawns".to_owned());
    change.rebuild = true;
    Ok(())
}

/// The steer may have changed what the sizer reads of the item from
/// `before` (a note amends its brief; a removed review changes its level):
/// the stages not yet started are sized again, the started ones keep theirs.
fn resize(
    ctx: &DaemonContext,
    policy: &ModelPolicy,
    change: &mut Change,
    (at, before): (&At<'_>, &crate::sizing::Inputs),
) {
    let started = started_stages(at.stages);
    let item = &mut change.blueprint.item;
    if crate::sizing::resize((&ctx.config, policy), item, &started, before) {
        change.what.push(crate::sizing::RESIZED.to_owned());
        change.rebuild = true;
    }
}

/// The stages of a run that have started: those with a stage run. A stage
/// whose spawn still awaits a slot has none, and is issued as it is sized now.
pub(crate) fn started_stages(stages: &[StageRun]) -> BTreeSet<String> {
    let started: BTreeSet<String> = stages.iter().map(|s| s.stage_id.clone()).collect();
    debug_assert!(started.len() <= stages.len());
    started
}

/// The note amends the brief every later prompt reads, and reaches the
/// agents working now.
fn amend(change: &mut Change, steer: &Steer, at: &At<'_>) -> Result<(), ArchonError> {
    let Some(note) = &steer.note else {
        return Ok(());
    };
    let blueprint = &mut change.blueprint;
    blueprint.item.amend_brief(note, archon_core::now())?;
    let Some(brief) = blueprint.vars.get_mut(BRIEF_VARIABLE) else {
        return Err(ArchonError::Corrupt(format!(
            "the variables of run {} hold no brief; `archon queue cancel {}` gives the item up",
            at.run.id, at.run.item
        )));
    };
    *brief = blueprint.item.brief.clone();
    for stage in at.live() {
        change.live.entry(stage.id.clone()).or_default();
    }
    change.note = Some(note.trim().to_owned());
    change.what.push("amended the brief".to_owned());
    change.rebuild = true;
    Ok(())
}

/// A whole new model plan (`update_item`): for the agents started from now,
/// and on each live agent whose slot it gives another model or effort. It is
/// sized as the item stood `before` the steer; `resize` then gives the steer's
/// own note or tags to the stages not yet started.
fn replan(change: &mut Change, asked: &Asked<'_>, at: &At<'_>, before: &crate::sizing::Inputs) {
    let Some((filled, reasons)) = &asked.plan else {
        return;
    };
    let item = &mut change.blueprint.item;
    item.model_plan = filled.plan.clone();
    item.model_reasons = reasons.clone();
    // Sized before a live agent is retuned: it gets the effort the plan is stored with.
    crate::sizing::settle_as(item, before, archon_core::now());
    let plan = &item.model_plan;
    assert!(
        !plan.has_unsized(),
        "a live agent is retuned to a sized plan"
    );
    for stage in at.live() {
        // A plan that leaves a stage out is refused when the driver is built.
        let Some(choices) = plan.choices_for(&stage.stage_id).filter(|c| !c.is_empty()) else {
            continue;
        };
        let choice = &choices[stage.fan_index as usize % choices.len()];
        if choice != stage.current_choice() {
            change.live.entry(stage.id.clone()).or_default().choice = Some(choice.clone());
        }
    }
    change.what.push("replaced the model plan".to_owned());
    change.rebuild = true;
}

/// The stages a steer removed before they started: the run passes them over.
pub(super) fn removed(blueprint: &Blueprint) -> BTreeSet<String> {
    let standing = blueprint
        .aborts
        .iter()
        .filter(|(_, attempt, _)| *attempt == 0);
    standing.map(|(stage, _, _)| stage.clone()).collect()
}

/// Whether the first `prefix` stages of `had` and `has` are the same ones.
fn same_start(had: &PipelineSpec, has: &PipelineSpec, prefix: usize) -> bool {
    let ids = |spec: &PipelineSpec| -> Option<Vec<String>> {
        let started = spec.file.stages.get(..prefix)?;
        Some(started.iter().map(|stage| stage.id.clone()).collect())
    };
    ids(had).is_some() && ids(had) == ids(has)
}

/// An inserted stage or a switched pipeline, for the stages not yet started.
async fn reshape_run(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    change: &mut Change,
    at: &At<'_>,
) -> Result<(), ArchonError> {
    let blueprint = &change.blueprint;
    let ran = at.stages.iter().map(|stage| stage.stage_id.as_str());
    let started = ran.chain(at.run.state.live_stage());
    let prefix = reshape::started_prefix(&blueprint.spec, started);
    let current = shape::Current {
        spec: &blueprint.spec,
        prefix,
        removed: removed(blueprint),
    };
    let reshaped = {
        let store = ctx.store.lock().await;
        shape::reshape(ctx, asked.env, &store, &blueprint.item, current, asked)?
    };
    let Some(reshaped) = reshaped else {
        return Ok(());
    };
    assert!(
        same_start(&blueprint.spec, &reshaped.spec, prefix),
        "the stages that started keep their place"
    );
    refuse_while_delivering(at)?;
    let gone = match reshaped.edit {
        RunEdit::SwitchPipeline { .. } => BTreeSet::new(),
        _ => removed(blueprint),
    };
    refuse_unshipped(&blueprint.spec, &reshaped.spec, &gone)?;
    let planned = |stage: &StageSpec| reshaped.plan.choices_for(&stage.id).is_some();
    assert!(
        reshaped.spec.file.stages.iter().all(planned),
        "the plan has a choice for every stage of the new shape"
    );
    let mut stages = reshaped.spec.file.stages.iter();
    if let Some(stage) = stages.find(|stage| stage.kind == StageKind::Team)
        && at.run.team_root.is_none()
    {
        return Err(ArchonError::Invalid(format!(
            "stage {:?} is a team stage, and this run was started without team worktrees; \
             cancel the item and retry it on that pipeline instead",
            stage.id
        )));
    }
    let blueprint = &mut change.blueprint;
    if matches!(reshaped.edit, RunEdit::SwitchPipeline { .. }) {
        blueprint.aborts.retain(|(_, attempt, _)| *attempt != 0);
    }
    blueprint.spec = reshaped.spec;
    blueprint.item.model_plan = reshaped.plan;
    blueprint.item.autonomy = reshaped.autonomy;
    change.edits.push(reshaped.edit);
    change.reshaped = true;
    change.what.push(reshaped.what);
    change.rebuild = true;
    Ok(())
}

/// Refuse to change the stages of a run whose delivery is queued, running or
/// recorded: it would ship the commit the stages it replaces left.
fn refuse_while_delivering(at: &At<'_>) -> Result<(), ArchonError> {
    if !at.delivering {
        return Ok(());
    }
    assert!(!at.run.state.is_terminal(), "only a live run is steered");
    Err(ArchonError::InvalidTransition(format!(
        "run {} is delivering its change already, so its stages can no longer change; steer it \
         with a note, or retry the item with the new stages once it finished",
        at.run.id
    )))
}

/// Refuse a steer that leaves a run of `had`, which archond delivers, with
/// no stage that ships in `left` but those in `gone`: it would ship nothing.
fn refuse_unshipped(
    had: &PipelineSpec,
    left: &PipelineSpec,
    gone: &BTreeSet<String>,
) -> Result<(), ArchonError> {
    let Some(record) = had.ship_record_stage() else {
        return Ok(());
    };
    assert!(
        had.stage_index(&record.id).is_some(),
        "validated: a stage of the run"
    );
    assert!(
        !left.file.stages.is_empty(),
        "a run keeps at least one stage"
    );
    let stays = |id: &str| left.stage_index(id).is_some() && !gone.contains(id);
    let recorded = left
        .ship_record_stage()
        .is_some_and(|stage| stays(&stage.id));
    let mut shippers = left
        .file
        .stages
        .iter()
        .filter(|s| s.kind == StageKind::Ship);
    if recorded || shippers.any(|stage| stays(&stage.id)) {
        return Ok(());
    }
    Err(ArchonError::Invalid(format!(
        "stage `{0}` writes the ship record this run is delivered from, and the steer leaves \
         no stage that writes one or ships, so the run would deliver nothing; keep `{0}`, or \
         bring a stage that writes a ship record",
        record.id
    )))
}

/// `choice` with the model and the effort the steer names.
fn retuned(choice: &ModelChoice, steer: &Steer) -> ModelChoice {
    choice.steered(steer.model.as_ref(), steer.effort)
}

/// A new model or effort for the target stage: in the plan for its later
/// agents, and on the agents it runs now.
fn retune(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    change: &mut Change,
    at: &At<'_>,
) -> Result<(), ArchonError> {
    let steer = asked.steer;
    if steer.model.is_none() && steer.effort.is_none() {
        return Ok(());
    }
    let blueprint = &mut change.blueprint;
    if blueprint.spec.stage(at.target).is_none() {
        return Err(no_stage(&blueprint.spec, at.target));
    }
    if let Some(effort) = steer.effort {
        asked.env.resolved_policy(ctx).check_effort(effort)?;
    }
    if let (Some(effort), Some(default)) = (steer.effort, blueprint.spec.default_effort(at.target))
    {
        let reasons = blueprint.item.model_reasons.as_ref();
        knobs::check_effort_reason(at.target, effort, default, reasons)?;
    }
    let item = &mut blueprint.item;
    let named = (steer.model.as_ref(), steer.effort);
    let by = (asked.by.into(), archon_core::now());
    let choices = item.model_plan.steer(&item.id, at.target, named, by);
    let Some(now) = choices.and_then(|c| c.first()).cloned() else {
        return Err(ArchonError::Invalid(format!(
            "the item's model plan has no choice for stage {:?} to change",
            at.target
        )));
    };
    let model_named = steer.model.as_ref().is_none_or(|model| *model == now.model);
    assert!(
        model_named && steer.effort.is_none_or(|e| e == now.effort),
        "the plan runs the steer"
    );
    if let Some(catalog) = asked.catalog {
        item.model_plan.record_catalog(catalog);
    }
    item.model_plan
        .check_used_policy(&asked.env.resolved_policy(ctx), |key| {
            blueprint.spec.ignores_plan_key(key)
        })?;
    for stage in at.live().filter(|stage| stage.stage_id == at.target) {
        let mut choice = retuned(stage.current_choice(), steer);
        // A model moved under an effort the daemon sized: the new engine may run no x_high.
        let slot = (at.target, stage.fan_index);
        choice.effort = crate::sizing::engine_effort(item, slot, &choice);
        if &choice != stage.current_choice() {
            change.live.entry(stage.id.clone()).or_default().choice = Some(choice);
        }
    }
    retuned_to(change, at, &now);
    Ok(())
}

/// Record that the target stage now runs on `now`, and when it takes effect.
fn retuned_to(change: &mut Change, at: &At<'_>, now: &ModelChoice) {
    change.what.push(format!(
        "stage `{}` now runs on {} at effort {}",
        at.target, now.model, now.effort
    ));
    change.rebuild = true;
}

/// The item's new dollar cap; live agents with a cap of their own get the
/// difference, a team's roles each their share.
fn rebudget(change: &mut Change, steer: &Steer, at: &At<'_>, per_item_cap: f64) {
    let Some(budget) = steer.budget_usd else {
        return;
    };
    assert!(budget.is_finite() && budget > 0.0, "checked by Steer");
    let blueprint = &mut change.blueprint;
    let before = blueprint.item.budget_usd.unwrap_or(per_item_cap);
    blueprint.item.budget_usd = Some(budget);
    change
        .what
        .push(format!("set the budget to {}", format_usd(budget)));
    // An item that ran uncapped has agents with no cap to move.
    if before <= 0.0 {
        return;
    }
    for stage in at.live() {
        let spec = blueprint.spec.stage(&stage.stage_id);
        let sharing = match spec.filter(|spec| spec.kind == StageKind::Team) {
            Some(team) => f64::from(team.fan_out),
            None => 1.0,
        };
        let tune = change.live.entry(stage.id.clone()).or_default();
        tune.budget_delta = Some((budget - before) / sharing);
    }
}

/// The attempt of the target stage an abort ends: the running one, or 0 for
/// a stage that never started, which can only be removed.
fn aborted_attempt(at: &At<'_>) -> Result<u32, ArchonError> {
    let target = at.target;
    match &at.run.state {
        RunState::Running { stage_id, attempt } if stage_id == target => return Ok(*attempt),
        RunState::AwaitingOperator { stage_id, .. } if stage_id == target => {
            return Err(ArchonError::InvalidTransition(format!(
                "stage {target:?} passed and waits for the operator's decision; decide its \
                 gate instead of aborting it"
            )));
        }
        _ => {}
    }
    if at.stages.iter().any(|stage| stage.stage_id == target) {
        let live = at.run.state.live_stage().expect("a live run is at a stage");
        return Err(ArchonError::InvalidTransition(format!(
            "stage {target:?} already ran and is not running now, so it cannot be aborted or \
             removed; to run it again, abort the running stage {live:?} with goto {target:?}"
        )));
    }
    Ok(0)
}

/// The stages the run passes over when the stage at `index` is aborted.
fn passed_over(spec: &PipelineSpec, index: usize, then: &Then) -> Vec<String> {
    let stages = &spec.file.stages;
    let until = match then {
        Then::Retry => index,
        Then::Skip => index + 1,
        Then::Goto { to } => spec.stage_index(to).unwrap_or(index),
    };
    let passed = stages.get(index..until.max(index)).unwrap_or_default();
    passed.iter().map(|stage| stage.id.clone()).collect()
}

/// End the target stage's running attempt, or remove a stage that has not
/// started; the run then does what the steer says instead of judging it.
fn abort(
    ctx: &DaemonContext,
    asked: &Asked<'_>,
    change: &mut Change,
    at: &At<'_>,
) -> Result<(), ArchonError> {
    let Some(then) = asked.steer.abort.clone() else {
        return Ok(());
    };
    assert!(change.cancel.is_empty(), "a steer aborts one group");
    refuse_while_delivering(at)?;
    let blueprint = &mut change.blueprint;
    let Some(index) = blueprint.spec.stage_index(at.target) else {
        return Err(no_stage(&blueprint.spec, at.target));
    };
    let attempt = aborted_attempt(at)?;
    if attempt == 0 && then != Then::Skip {
        return Err(ArchonError::InvalidTransition(format!(
            "stage {:?} has not started, so there is nothing to abort; it can only be removed \
             (abort with skip)",
            at.target
        )));
    }
    let mut gone = removed(blueprint);
    gone.extend(passed_over(&blueprint.spec, index, &then));
    if archon_pipeline::autonomy::design_stage(&blueprint.spec)
        .is_some_and(|stage| gone.contains(&stage.id))
    {
        return Err(ArchonError::InvalidTransition(
            "a live design proposal must be reviewed before continuing".into(),
        ));
    }
    refuse_unshipped(&blueprint.spec, &blueprint.spec, &gone)?;
    let knobs = blueprint.item.autonomy;
    blueprint.item.autonomy =
        shape::within_ceiling(ctx, asked.env, &blueprint.spec, &gone, knobs, knobs)?;
    blueprint
        .aborts
        .push((at.target.to_owned(), attempt, then.clone()));
    change.edits.push(RunEdit::AbortStage {
        stage: at.target.to_owned(),
        attempt,
        then: then.clone(),
    });
    let group = at
        .live()
        .filter(|s| s.stage_id == at.target && s.attempt == attempt);
    change.cancel = group.map(|stage| stage.id.clone()).collect();
    assert!(
        attempt > 0 || change.cancel.is_empty(),
        "a stage that never started has no agents to stop"
    );
    let what = aborted(at.target, attempt, &then);
    let now = blueprint.item.autonomy.review;
    change
        .what
        .push(shape::noting_review(what, knobs.review, now));
    change.rebuild = true;
    Ok(())
}

/// For the item's history: what aborting `attempt` of stage `target` did.
fn aborted(target: &str, attempt: u32, then: &Then) -> String {
    if attempt == 0 {
        return format!("removed stage `{target}`");
    }
    let next = match then {
        Then::Retry => "retries it".to_owned(),
        Then::Skip => "skips it".to_owned(),
        Then::Goto { to } => format!("goes to stage `{to}`"),
    };
    format!("aborted stage `{target}` (attempt {attempt}); the run {next}")
}
