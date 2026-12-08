use archon_core::autonomy::ToolsMode;
use archon_core::delegation::WorkerPolicy;
use archon_core::error::ArchonError;
use archon_core::model::{ModelPlan, workers_key};
use archon_core::model_tier::ModelCatalog;
use archon_core::plan_origin::TierMove;
use archon_core::queue::QueueItem;
use archon_pipeline::SpawnPlan;

use crate::knobs::ItemRoute;

/// Repair an item's plan using its current pipeline, policy and learned
/// defaults, as dispatch reads it: a pinned tier's model resolves again, on
/// the weighted provider that meets its floor.
pub(crate) fn repair_item(
    ctx: &crate::context::DaemonContext,
    store: &archon_queue::Store,
    item: &QueueItem,
    catalog: &ModelCatalog,
    env: &crate::resolve::RepoEnv,
    spec: &archon_pipeline::PipelineSpec,
) -> Result<QueueItem, ArchonError> {
    let whole = RepairScope {
        spec,
        when: TierMove::Dispatch,
        in_scope: &|key, _| key != archon_pipeline::acceptance::STAGE,
    };
    repair_item_in(ctx, store, item, catalog, env, whole)
}

/// What a repair covers: its pipeline, when it runs, and the slots of each
/// plan key it reads; the others are kept as stored.
struct RepairScope<'a> {
    spec: &'a archon_pipeline::PipelineSpec,
    when: TierMove,
    in_scope: &'a dyn Fn(&str, usize) -> bool,
}

/// [`repair_item`] within `scope`.
fn repair_item_in(
    ctx: &crate::context::DaemonContext,
    store: &archon_queue::Store,
    item: &QueueItem,
    catalog: &ModelCatalog,
    env: &crate::resolve::RepoEnv,
    RepairScope {
        spec,
        when,
        in_scope,
    }: RepairScope<'_>,
) -> Result<QueueItem, ArchonError> {
    // Both sides of the policy read `catalog`: the plan's ids and the lists'.
    let policy = env.policy_in(&ctx.config, &catalog.aliases());
    let max_tier = env.max_default_tier(&ctx.config);
    let unrouted = crate::knobs::TierScope::new(&ctx.config, &policy, catalog);
    if !item.model_plan.needs_catalog_repair(&item.id, catalog) {
        let mut repaired = item.clone();
        repaired
            .model_plan
            .repair_catalog(&item.id, catalog, archon_core::now())?;
        return Ok(repaired);
    }
    // A tier resolves as dispatch routes it: on the item's held provider while
    // that meets its floor, else on another weighted one; a bound provider stays.
    let weights = env.provider_weights(&ctx.config);
    let quota = weights.as_ref().and_then(|_| crate::quota::view(ctx));
    let route = ItemRoute::new(item).by(weights.as_ref(), quota.as_ref());
    let tiers = unrouted.routed(route);
    let learned = if catalog.not_ready_reason().is_none() {
        crate::learned::default_plan(store, item.repo.as_ref(), spec, &policy, max_tier)?
    } else {
        ModelPlan::default()
    };
    let fallback = crate::knobs::default_choice(&ctx.config, unrouted, max_tier, spec);
    let selection = Replacement {
        tiers,
        spec,
        learned: &learned,
        fallback: fallback.as_ref(),
        max_tier,
    };
    let mut repaired = item.clone();
    repaired.model_plan.repair_catalog_in(
        &item.id,
        catalog,
        (archon_core::now(), when, in_scope),
        |key, slot, choice, _| selection.choose(key, slot, choice),
    )?;
    assert_eq!(repaired.id, item.id);
    Ok(repaired)
}

struct Replacement<'a> {
    tiers: crate::knobs::TierScope<'a>,
    spec: &'a archon_pipeline::PipelineSpec,
    learned: &'a ModelPlan,
    fallback: Option<&'a archon_core::model::ModelChoice>,
    max_tier: archon_core::model_tier::Tier,
}

impl Replacement<'_> {
    fn choose(
        &self,
        key: &str,
        slot: usize,
        choice: &archon_core::model::ModelChoice,
    ) -> Result<Option<archon_core::plan_origin::CatalogReplacement>, ArchonError> {
        if let Some(tier) = &choice.tier {
            let floor = self.spec.tier_floor(key, tier.requested);
            let (model, resolved) = self
                .tiers
                .resolve((tier.requested, floor), tier.provider.as_deref())?;
            return Ok((resolved.resolved >= floor).then_some((model, Some(resolved))));
        }
        let catalog = self.tiers.catalog;
        let successor = catalog
            .successor(&choice.model)
            .or_else(|| catalog.superseded_by(&choice.model));
        let learned = self
            .learned
            .choices_for(key)
            .and_then(|choices| choices.get(slot % choices.len().max(1)))
            .map(|choice| &choice.model);
        let fallback = self.fallback.map(|choice| &choice.model);
        let model = [successor, learned, fallback]
            .into_iter()
            .flatten()
            .find_map(|model| self.eligible(model));
        Ok(model.map(|model| (model, None)))
    }

    /// The canonical id of a listed, unretired candidate the policy and the
    /// tier cap allow: an alias is judged as the model it stores.
    fn eligible(
        &self,
        model: &archon_core::model::ModelRef,
    ) -> Option<archon_core::model::ModelRef> {
        let catalog = self.tiers.catalog;
        let canonical = catalog.check(model).ok()?;
        let allowed = self.tiers.policy.permits_model(&canonical)
            && catalog
                .tier_of(&canonical)
                .is_none_or(|tier| tier <= self.max_tier);
        allowed.then_some(canonical)
    }
}

/// Repair the stored choices and their already-emitted pending counterparts.
pub(crate) fn repair_pending(
    ctx: &crate::context::DaemonContext,
    store: &archon_queue::Store,
    item: &QueueItem,
    plans: &[SpawnPlan],
    catalog: &ModelCatalog,
    env: &crate::resolve::RepoEnv,
    spec: &archon_pipeline::PipelineSpec,
) -> Result<(QueueItem, Vec<SpawnPlan>), ArchonError> {
    let stored = item.model_plan.plan();
    // A finished slot's pin no longer runs: of a stage's own choices only the
    // pending plans' slots are repaired, beside the worker choices they use.
    // The acceptance stage's stored choice is a placeholder its judge selection replaces.
    let own: std::collections::BTreeSet<(&str, usize)> = plans
        .iter()
        .filter(|plan| plan.stage_id != archon_pipeline::acceptance::STAGE)
        .filter_map(|plan| {
            let choices = stored.choices_for(&plan.stage_id)?.len().max(1);
            Some((plan.stage_id.as_str(), plan.fan_index as usize % choices))
        })
        .collect();
    // Worker and reviewer choices bind only a stage whose agent can delegate.
    let delegating: Vec<&SpawnPlan> = plans.iter().filter(|plan| delegates(plan, item)).collect();
    let workers: std::collections::BTreeSet<String> = delegating
        .iter()
        .map(|plan| archon_core::model::workers_key(&plan.stage_id))
        .collect();
    // The review key is repaired only while a pending stage names reviewers.
    let reviews = delegating.iter().any(|plan| names_reviewers(plan));
    let in_scope = |key: &str, slot: usize| {
        own.contains(&(key, slot))
            || workers.contains(key)
            || (reviews && key.ends_with(archon_core::model::REVIEWERS_KEY_SUFFIX))
    };
    let pending = RepairScope {
        spec,
        when: TierMove::InRun,
        in_scope: &in_scope,
    };
    let repaired = repair_item_in(ctx, store, item, catalog, env, pending)?;
    let before = item.model_plan.plan();
    let after = repaired.model_plan.plan();
    let mut pending = plans.to_vec();
    for plan in &mut pending {
        let delegates = delegates(plan, item);
        repair_spawn(plan, (before, after), catalog, delegates)?;
    }
    assert_eq!(pending.len(), plans.len());
    assert_eq!(repaired.id, item.id);
    Ok((repaired, pending))
}

/// Move each of `plans` still on a stored choice the plan moved from `before`
/// to `after` onto its new model, as a reroute that followed the item moves them.
pub(crate) fn follow_stored(
    plans: &mut [SpawnPlan],
    (before, after): (&ModelPlan, &ModelPlan),
    catalog: &ModelCatalog,
    item: &QueueItem,
) -> Result<(), ArchonError> {
    if before == after {
        return Ok(());
    }
    assert!(
        before.0.keys().eq(after.0.keys()),
        "following a provider changes only models"
    );
    // A kept agent's resume keeps its model, as quota routing leaves it.
    for plan in plans.iter_mut().filter(|plan| plan.resume.is_none()) {
        let delegates = delegates(plan, item);
        repair_spawn(plan, (before, after), catalog, delegates)?;
    }
    Ok(())
}

pub(super) const RETRY_WAIT: &str = "model catalog holds stage replacement";

pub(super) fn retry_plan(
    ctx: &crate::context::DaemonContext,
    store: &mut archon_queue::Store,
    table: &mut super::RunTable,
    run: &archon_core::run::PipelineRun,
    plan: SpawnPlan,
    catalog: &ModelCatalog,
    spec: &archon_pipeline::PipelineSpec,
) -> Result<SpawnPlan, ArchonError> {
    if crate::learned::cached_catalog(ctx, store)?.as_ref() != Some(catalog) {
        return Err(ArchonError::Unavailable(format!(
            "{RETRY_WAIT}: the catalog changed"
        )));
    }
    let item = store.item(&run.item)?;
    let repo = item
        .repo
        .as_ref()
        .map(|id| store.repo(&crate::resolve::repo_ref(id)))
        .transpose()?;
    let env = crate::resolve::RepoEnv::new(repo)?;
    let (mut repaired, mut plans) = repair_pending(
        ctx,
        store,
        &item,
        std::slice::from_ref(&plan),
        catalog,
        &env,
        spec,
    )
    .map_err(|error| {
        if error.is_store() {
            error
        } else {
            ArchonError::Unavailable(format!("{RETRY_WAIT}: {error}"))
        }
    })?;
    if repaired.model_plan != item.model_plan {
        // Noted as admission notes a catalog repair: the moved slots and why.
        let (before, after) = (item.model_plan.plan(), repaired.model_plan.plan().clone());
        let moved = crate::quota::catalog_moves((before, &after), &after, catalog);
        crate::quota::record_moves(ctx, store, &mut repaired, (&moved, before), None)?;
        assert_eq!(repaired.model_plan.plan(), &after, "a note moves no model");
        repaired.updated_at = archon_core::now().max(item.updated_at);
        store.update_item(&repaired)?;
        let followed = (item.model_plan.plan(), repaired.model_plan.plan());
        follow_models(table, &run.id, followed, catalog);
    }
    assert_eq!(plans.len(), 1, "one retry plan");
    let mut plan = plans.pop().expect("checked above");
    onto_stored_slot(&mut plan, repaired.model_plan.plan(), catalog);
    Ok(plan)
}

/// Move a retry still on an unknown or retired model onto the model the
/// stored plan names for its slot instead; a listed superseded model is kept.
fn onto_stored_slot(plan: &mut SpawnPlan, stored: &ModelPlan, catalog: &ModelCatalog) {
    if plan.stage_id == archon_pipeline::acceptance::STAGE
        || catalog.check(&plan.choice.model).is_ok()
    {
        return;
    }
    let Some(choices) = stored.choices_for(&plan.stage_id).filter(|c| !c.is_empty()) else {
        return;
    };
    let slot = &choices[plan.fan_index as usize % choices.len()];
    if slot.model == plan.choice.model || catalog.check(&slot.model).is_err() {
        return;
    }
    let was = plan.choice.clone();
    plan.choice.follow(&was, slot);
    assert_eq!(
        plan.choice.model, slot.model,
        "the retry runs the stored slot's model"
    );
    assert_eq!(plan.choice.effort, was.effort, "a move keeps the effort");
}

pub(super) fn follow_models(
    table: &mut super::RunTable,
    run: &archon_core::id::PipelineRunId,
    (before, after): (&ModelPlan, &ModelPlan),
    catalog: &ModelCatalog,
) {
    // The stored plan is read with aliases resolved: a driver's deferred alias is too.
    let canonical = |model: &archon_core::model::ModelRef| catalog.canonical_alias(model).clone();
    if let Some(driver) = table.drivers.get_mut(run) {
        driver.follow_models((before, after), canonical);
    }
    if let Some(pending) = table.pending.get_mut(run) {
        for plan in pending {
            repair_stage(plan, before, after);
        }
    }
}

pub(super) fn repair_stage(plan: &mut SpawnPlan, before: &ModelPlan, after: &ModelPlan) {
    if let (Some(old), Some(new)) = (
        before.choices_for(&plan.stage_id),
        after.choices_for(&plan.stage_id),
    ) && !old.is_empty()
        && old.len() == new.len()
    {
        let slot = plan.fan_index as usize % old.len();
        plan.choice.follow(&old[slot], &new[slot]);
    }
    if let (Some(named), Some(old), Some(new)) = (
        plan.reviewers.as_mut(),
        before.reviewer_choices(),
        after.reviewer_choices(),
    ) && named.len() == old.len()
        && old.len() == new.len()
    {
        for ((choice, was), now) in named.iter_mut().zip(old).zip(new) {
            choice.follow(was, now);
        }
    }
    if let (Some(policy), Some(old), Some(new)) = (
        plan.workers.as_mut(),
        before.reviewer_choices(),
        after.reviewer_choices(),
    ) && old.len() == new.len()
    {
        for model in &mut policy.exempt_models {
            let mut matches = old.iter().zip(new).filter(|(was, _)| &was.model == model);
            if let Some((_, now)) = matches.next()
                && matches.all(|(_, other)| other.model == now.model)
            {
                *model = now.model.clone();
            }
        }
    }
    let key = archon_core::model::workers_key(&plan.stage_id);
    if let (Some(policy), Some(old), Some(new)) = (
        plan.workers.as_mut(),
        before.choices_for(&key),
        after.choices_for(&key),
    ) && policy.workers.len() == old.len()
        && old.len() == new.len()
    {
        for ((choice, was), now) in policy.workers.iter_mut().zip(old).zip(new) {
            if choice.model.as_ref() == Some(&was.model) {
                choice.model = Some(now.model.clone());
            }
        }
    }
}

/// `plan` delegates to the reviewers the review key names, directly or as
/// workers exempt from its worker allowlist.
fn names_reviewers(plan: &SpawnPlan) -> bool {
    plan.reviewers.is_some()
        || plan
            .workers
            .as_ref()
            .is_some_and(|workers| !workers.exempt_models.is_empty())
}

/// Whether the agent of `plan` gets Aether's `delegate`: its stage allows it,
/// or the item's `tools = yolo` withholds nothing.
pub(crate) fn delegates(plan: &SpawnPlan, item: &QueueItem) -> bool {
    plan.allow_delegation || item.autonomy.tools == ToolsMode::Yolo
}

/// Before narrowing, an empty policy means either review-only delegation or an explicit ban.
/// Yolo bypasses the former and honors the latter.
pub(crate) fn applies_worker_policy(policy: &WorkerPolicy, item: &QueueItem, stage: &str) -> bool {
    item.autonomy.tools != ToolsMode::Yolo
        || !policy.workers.is_empty()
        || item
            .model_plan
            .choices_for(&workers_key(stage))
            .is_some_and(<[_]>::is_empty)
}

/// Move one emitted plan with its stored entries, matched by canonical id, and
/// refuse it if a model it names is still not listed.
fn repair_spawn(
    plan: &mut SpawnPlan,
    (before, after): (&ModelPlan, &ModelPlan),
    catalog: &ModelCatalog,
    delegates: bool,
) -> Result<(), ArchonError> {
    canonicalize_spawn(plan, catalog);
    // An agent that cannot delegate never uses its reviewer or worker models.
    let named = if delegates { usize::MAX } else { 1 };
    if plan.stage_id == archon_pipeline::acceptance::STAGE {
        return validate_judge(plan, catalog, named);
    }
    repair_stage(plan, before, after);
    validate_spawn(plan, catalog, named)
}

/// Refuse an acceptance plan's unlisted reviewers or workers among its first
/// `named` models. Its own choice is a placeholder the judge selection replaces.
fn validate_judge(
    plan: &mut SpawnPlan,
    catalog: &ModelCatalog,
    named: usize,
) -> Result<(), ArchonError> {
    assert_eq!(plan.stage_id, archon_pipeline::acceptance::STAGE);
    assert!(named >= 1, "a plan names its own model first");
    for model in spawn_models(plan).take(named).skip(1) {
        let canonical = catalog.check(model)?;
        assert_eq!(&canonical, catalog.canonical_alias(&canonical));
        *model = canonical;
    }
    Ok(())
}

/// Each model `plan` names, mutably: its choice, reviewers and workers.
fn spawn_models(plan: &mut SpawnPlan) -> impl Iterator<Item = &mut archon_core::model::ModelRef> {
    let choices = std::iter::once(&mut plan.choice.model).chain(
        plan.reviewers
            .iter_mut()
            .flatten()
            .map(|choice| &mut choice.model),
    );
    let workers = plan.workers.iter_mut().flat_map(|policy| {
        policy
            .workers
            .iter_mut()
            .filter_map(|choice| choice.model.as_mut())
            .chain(policy.exempt_models.iter_mut())
    });
    choices.chain(workers)
}

/// Name each alias by its canonical id, as the stored plan it is matched with does.
fn canonicalize_spawn(plan: &mut SpawnPlan, catalog: &ModelCatalog) {
    assert!(
        catalog.not_ready_reason().is_none(),
        "aliases come from a ready catalog"
    );
    for model in spawn_models(plan) {
        let canonical = catalog.canonical_alias(model).clone();
        *model = canonical;
    }
}

/// Refuse a model among the first `named` of `plan` the catalog does not
/// list, keeping each canonical id it returns.
fn validate_spawn(
    plan: &mut SpawnPlan,
    catalog: &ModelCatalog,
    named: usize,
) -> Result<(), ArchonError> {
    assert!(named >= 1, "the plan's own model is always checked");
    for model in spawn_models(plan).take(named) {
        let canonical = catalog.check(model)?;
        assert_eq!(
            &canonical,
            catalog.canonical_alias(&canonical),
            "a checked id is canonical"
        );
        *model = canonical;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::catalog::{StageKind, WorkspaceMode};
    use archon_core::delegation::{WorkerChoice, WorkerPolicy};
    use archon_core::model::{Effort, ModelChoice, ModelRef};
    use archon_core::model_tier::Tier;
    use std::collections::BTreeMap;

    fn choice(model: &str) -> ModelChoice {
        ModelChoice::pinned(model.parse().unwrap(), Effort::Medium)
    }

    #[test]
    fn repairs_each_emitted_choice_and_preserves_unrelated_models() {
        let old = choice("p/old");
        let new = choice("p/new");
        let other = choice("p/other");
        let before = ModelPlan(BTreeMap::from([
            ("build".into(), vec![other.clone(), old.clone()]),
            ("build.review".into(), vec![old.clone()]),
            ("build.workers".into(), vec![old.clone()]),
        ]));
        let after = ModelPlan(BTreeMap::from([
            ("build".into(), vec![other.clone(), new.clone()]),
            ("build.review".into(), vec![new.clone()]),
            ("build.workers".into(), vec![new.clone()]),
        ]));
        let mut spawn = SpawnPlan {
            stage_id: "build".into(),
            kind: StageKind::Work,
            attempt: 1,
            fan_index: 1,
            fan_count: 2,
            carried_slots: Default::default(),
            choice: old.clone(),
            prompt: "task".into(),
            instructions: "contract".into(),
            timeout_minutes: 1,
            allow_delegation: true,
            workspace: WorkspaceMode::Scratch,
            team: None,
            keep: false,
            resume: None,
            reviewers: Some(vec![old.clone()]),
            workers: Some(
                WorkerPolicy::new(vec![WorkerChoice::from_plan(&old)], None, None)
                    .unwrap()
                    .with_reviewers(vec![old.model.clone()]),
            ),
            reports_requirements: false,
            record_repair: archon_core::run::RecordRepair::Open,
            only_reviews: false,
        };
        repair_stage(&mut spawn, &before, &after);
        let expected: ModelRef = "p/new".parse().unwrap();
        assert_eq!(spawn.choice.model, expected);
        assert_eq!(spawn.reviewers.unwrap()[0].model, expected);
        let workers = spawn.workers.unwrap();
        assert_eq!(workers.workers[0].model.as_ref(), Some(&expected));
        assert_eq!(workers.exempt_models, vec![expected]);
        assert_eq!(before.0["build"][0], other);
    }

    fn spawn(choice: ModelChoice) -> SpawnPlan {
        SpawnPlan {
            stage_id: "build".into(),
            kind: StageKind::Work,
            attempt: 1,
            fan_index: 0,
            fan_count: 1,
            carried_slots: Default::default(),
            choice,
            prompt: "task".into(),
            instructions: "contract".into(),
            timeout_minutes: 1,
            allow_delegation: false,
            workspace: WorkspaceMode::Scratch,
            team: None,
            keep: false,
            resume: None,
            reviewers: None,
            workers: None,
            reports_requirements: false,
            record_repair: archon_core::run::RecordRepair::Open,
            only_reviews: false,
        }
    }

    fn plan(choice: &ModelChoice) -> ModelPlan {
        ModelPlan(BTreeMap::from([("build".into(), vec![choice.clone()])]))
    }

    fn tiered(model: &str, requested: Tier, resolved: Tier) -> ModelChoice {
        let tier = archon_core::model_tier::TierChoice {
            requested,
            provider: None,
            resolved,
        };
        ModelChoice {
            tier: Some(tier),
            ..choice(model)
        }
    }

    #[test]
    fn a_replacement_carries_its_tier_unless_the_copy_set_its_own() {
        let old = tiered("p/old", Tier::Strong, Tier::Strong);
        let new = tiered("p/new", Tier::Strong, Tier::Balanced);
        let mut follows = spawn(old.clone());
        repair_stage(&mut follows, &plan(&old), &plan(&new));
        assert_eq!(
            follows.choice, new,
            "the copy follows its entry, tier and all"
        );
        let override_tier = tiered("p/old", Tier::Fast, Tier::Fast);
        let mut own = spawn(override_tier.clone());
        repair_stage(&mut own, &plan(&old), &plan(&new));
        assert_eq!(own.choice.model, new.model, "the retired model is replaced");
        assert_eq!(
            own.choice.tier, override_tier.tier,
            "an override keeps its tier"
        );
    }

    #[test]
    fn a_pending_alias_is_repaired_as_its_canonical_id() {
        let (old, new) = (choice("p/old"), choice("p/new"));
        let mut catalog = ModelCatalog::new(
            ["p/new", "p/old"]
                .map(|id| archon_core::model_tier::CatalogModel {
                    model: id.parse().unwrap(),
                    tier: None,
                    is_default: false,
                })
                .to_vec(),
        );
        catalog.add_alias("p/alias".parse().unwrap(), old.model.clone());
        let mut pending = spawn(choice("p/alias"));
        repair_spawn(&mut pending, (&plan(&old), &plan(&new)), &catalog, true).unwrap();
        assert_eq!(
            pending.choice.model, new.model,
            "the alias follows its entry"
        );
        let mut kept = spawn(choice("p/alias"));
        repair_spawn(&mut kept, (&plan(&new), &plan(&new)), &catalog, true).unwrap();
        assert_eq!(
            kept.choice.model, old.model,
            "a kept alias is sent canonical"
        );
    }

    /// A retired untiered choice moves to its listed successor even when the
    /// catalog marks that successor superseded by a model the policy denies.
    #[test]
    fn an_untiered_repair_takes_a_listed_superseded_successor() {
        let mut catalog = ModelCatalog::new(
            ["p/old", "p/middle", "p/new"]
                .map(|id| archon_core::model_tier::CatalogModel {
                    model: id.parse().unwrap(),
                    tier: None,
                    is_default: false,
                })
                .to_vec(),
        );
        catalog.add_retired("p/old".parse().unwrap(), Some("p/middle".parse().unwrap()));
        catalog.add_superseded("p/middle".parse().unwrap(), "p/new".parse().unwrap());
        let config = archon_core::config::Config::default();
        let policy =
            archon_core::policy::ModelPolicy::from_lists(&[], &["p/new".parse().unwrap()], None);
        let spec = archon_pipeline::Catalog::builtin()
            .get("direct")
            .expect("built-in")
            .clone();
        let learned = ModelPlan::default();
        let selection = Replacement {
            tiers: crate::knobs::TierScope::new(&config, &policy, &catalog),
            spec: &spec,
            learned: &learned,
            fallback: None,
            max_tier: Tier::Frontier,
        };
        let (model, tier) = selection
            .choose("implement", 0, &choice("p/old"))
            .unwrap()
            .expect("the listed successor replaces it");
        assert_eq!(model.to_string(), "p/middle");
        assert!(tier.is_none(), "an untiered choice stays untiered");
    }

    /// A successor named by an alias is judged as its canonical model: a
    /// denied one gives way to the permitted fallback.
    #[test]
    fn an_untiered_repair_judges_a_successor_alias_as_its_canonical_model() {
        let mut catalog = ModelCatalog::new(
            ["p/old", "p/middle", "p/fallback"]
                .map(|id| archon_core::model_tier::CatalogModel {
                    model: id.parse().unwrap(),
                    tier: None,
                    is_default: false,
                })
                .to_vec(),
        );
        catalog.add_alias("p/alias".parse().unwrap(), "p/middle".parse().unwrap());
        catalog.add_retired("p/old".parse().unwrap(), Some("p/alias".parse().unwrap()));
        let config = archon_core::config::Config::default();
        let policy =
            archon_core::policy::ModelPolicy::from_lists(&[], &["p/middle".parse().unwrap()], None);
        let spec = archon_pipeline::Catalog::builtin()
            .get("direct")
            .expect("built-in")
            .clone();
        let learned = ModelPlan::default();
        let fallback = choice("p/fallback");
        let selection = Replacement {
            tiers: crate::knobs::TierScope::new(&config, &policy, &catalog),
            spec: &spec,
            learned: &learned,
            fallback: Some(&fallback),
            max_tier: Tier::Frontier,
        };
        let (model, _) = selection
            .choose("implement", 0, &choice("p/old"))
            .unwrap()
            .expect("the fallback replaces it");
        assert_eq!(
            model.to_string(),
            "p/fallback",
            "the denied target is skipped"
        );
        let open = archon_core::policy::ModelPolicy::default();
        let selection = Replacement {
            tiers: crate::knobs::TierScope::new(&config, &open, &catalog),
            ..selection
        };
        let (model, _) = selection
            .choose("implement", 0, &choice("p/old"))
            .unwrap()
            .expect("the successor replaces it");
        assert_eq!(model.to_string(), "p/middle", "stored as its canonical id");
    }
}
