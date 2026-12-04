use archon_core::Timestamp;
use archon_core::error::ArchonError;
use archon_core::feedback::ChoiceStanding;
use archon_core::id::{QueueItemId, RepoId};
use archon_core::model::{Effort, ModelChoice, ModelPlan, ModelRef};
use archon_core::model_tier::{ModelCatalog, Tier};
use archon_core::outcome::{DiffSize, LearnedRoute};
use archon_core::plan_origin::{PlanSource, PlannedPlan};
use archon_core::policy::ModelPolicy;
use archon_pipeline::PipelineSpec;
use archon_pipeline::spec::StageSpec;
use archon_queue::Store;
use archon_queue::store::{CohortEvidence, RouteEvidence, RouteQuery};
use std::collections::{BTreeMap, BTreeSet};

/// The caps on learned choices. With sizing enabled, evidence above the
/// effort cap may still supply a model, whose effort is held to the cap.
#[derive(Clone, Copy)]
pub(crate) struct Limits<'a> {
    pub policy: &'a ModelPolicy,
    pub max_tier: Tier,
    pub sizing_cap: Option<Effort>,
}

impl<'a> Limits<'a> {
    pub(crate) fn new(
        config: &archon_core::config::Config,
        policy: &'a ModelPolicy,
        max_tier: Tier,
    ) -> Self {
        let sizing = config.models.effort_sizing();
        let sizing_cap = if sizing {
            crate::sizing::carried_cap(config, policy)
        } else {
            None
        };
        assert_eq!(sizing_cap.is_some(), sizing);
        assert!(sizing_cap.is_none_or(|cap| policy.max_effort.is_none_or(|max| cap <= max)));
        Self {
            policy,
            max_tier,
            sizing_cap,
        }
    }

    pub(crate) fn effective_effort(self, choice: &ModelChoice) -> Effort {
        let Some(cap) = self.sizing_cap else {
            return choice.effort;
        };
        let effort = choice.effort.min(cap);
        if effort == Effort::XHigh && !archon_core::effort_sizing::supports_x_high(&choice.model) {
            return Effort::High;
        }
        effort
    }

    fn allows(
        self,
        catalog: &ModelCatalog,
        stage: Option<&StageSpec>,
        choice: &ModelChoice,
    ) -> bool {
        let listed = eligible_model(catalog, &choice.model, self.max_tier);
        if listed.as_ref() != Some(&choice.model)
            || !self.policy.permits_model(&choice.model)
            || !catalog.picks_unasked(&choice.model, self.policy)
            || self
                .policy
                .check_effort(self.effective_effort(choice))
                .is_err()
        {
            return false;
        }
        stage.is_none_or(|stage| self.meets_minima(catalog, stage, choice))
    }

    fn meets_minima(self, catalog: &ModelCatalog, stage: &StageSpec, choice: &ModelChoice) -> bool {
        let effort = self.effective_effort(choice);
        let min_tier = stage.min_tier.map(|floor| floor.min(self.max_tier));
        let cap = self.sizing_cap.or(self.policy.max_effort);
        let min_effort = stage
            .min_effort
            .map(|floor| cap.map_or(floor, |cap| floor.min(cap)));
        assert!(effort <= choice.effort);
        assert!(self.sizing_cap.is_none_or(|cap| effort <= cap));
        min_tier.is_none_or(|floor| {
            catalog
                .tier_of(&choice.model)
                .is_some_and(|tier| tier >= floor)
        }) && min_effort.is_none_or(|floor| effort >= floor)
    }

    /// Retry can fill a learned slot again if its current stage requires more.
    pub(crate) fn release_below_minima(
        self,
        catalog: &ModelCatalog,
        spec: &PipelineSpec,
        item: &QueueItemId,
        plan: &mut PlannedPlan,
    ) -> Result<(), ArchonError> {
        for (key, origins) in plan.origins(item) {
            let ([origin], Some(stage)) = (origins.as_slice(), spec.stage(&key)) else {
                continue;
            };
            let choices = &plan.0[&key];
            assert_eq!(choices.len(), 1, "the origins describe the carried plan");
            if origin.model.source != PlanSource::Learned
                || !origin.model.is_movable()
                || !origin.effort.is_movable()
            {
                continue;
            }
            if let Some(tier) = stage.min_tier
                && let Some(reason) = catalog.not_ready_reason()
            {
                return Err(ArchonError::Unavailable(format!(
                    "check the minimum tier {tier} for stage {key:?} of {item} on retry: {reason}"
                )));
            }
            if !self.meets_minima(catalog, stage, &choices[0]) {
                let removed = plan.remove_key(&key);
                assert!(removed, "the rejected slot is released for filling");
            }
        }
        Ok(())
    }

    fn cap_plan(self, mut plan: ModelPlan) -> Result<ModelPlan, ArchonError> {
        for choice in plan.0.values_mut().flatten() {
            choice.effort = self.effective_effort(choice);
        }
        self.policy.check_plan(&plan)?;
        Ok(plan)
    }
}

type Selection = (ModelPlan, BTreeMap<String, String>);

/// Store these values with the item plan they describe.
#[derive(Debug, Clone, Default)]
pub(crate) struct RoutingUpdate(Vec<(String, String)>);

impl RoutingUpdate {
    pub(crate) fn entries(&self) -> Vec<(&str, &str)> {
        self.0
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect()
    }

    pub(crate) fn save_new(&self, store: &Store) -> Result<(), ArchonError> {
        for (key, value) in &self.0 {
            store.save_learning_value(key, value)?;
        }
        Ok(())
    }
}

/// What the evidence of `repo` picks for the stages of `spec` within
/// `policy`, pooled over every diff size; empty when nothing is learned.
pub(crate) fn default_plan(
    store: &Store,
    repo: Option<&RepoId>,
    spec: &PipelineSpec,
    limits: Limits<'_>,
) -> Result<ModelPlan, ArchonError> {
    let (plan, _) = select_plan(store, repo, spec, limits, None, None, |_| true)?;
    assert!(
        plan.0.keys().all(|stage| spec.stage(stage).is_some()),
        "evidence is read per stage of the pipeline"
    );
    limits.cap_plan(plan)
}

/// The learned choices for the stages `prefilled` leaves out, kept for the
/// item with the evidence behind each so `lessons why` can show it.
pub(crate) fn plan_for_item(
    store: &Store,
    item: &QueueItemId,
    repo: Option<&RepoId>,
    spec: &PipelineSpec,
    limits: Limits<'_>,
    (prefilled, kept_learned): (&ModelPlan, impl Fn(&str) -> bool),
) -> Result<(ModelPlan, RoutingUpdate), ArchonError> {
    if !store.learning_config()?.enabled {
        return Ok(Default::default());
    }
    let key = format!("learning/routing/{item}");
    let saved_key = format!("learning/choices/{item}");
    let saved = saved_selection(store, &saved_key, (repo, spec), limits, item)?;
    let (plan, reasons) = match saved {
        Some(saved) => saved,
        _ => select_plan(
            store,
            repo,
            spec,
            limits,
            Some(item),
            item_size(store, item)?,
            |_| true,
        )?,
    };
    let mut effective = limits.cap_plan(plan.clone())?;
    let reported = effective_reasons(&effective, &reasons, prefilled, kept_learned);
    effective
        .0
        .retain(|stage, _| !prefilled.0.contains_key(stage));
    assert!(
        effective
            .0
            .keys()
            .all(|stage| !prefilled.0.contains_key(stage))
    );
    let saved = serde_json::to_string(&(plan, reasons))
        .map_err(|e| ArchonError::Corrupt(format!("encode learned plan: {e}")))?;
    let report = serde_json::to_string(&reported)
        .map_err(|e| ArchonError::Corrupt(format!("encode routing evidence: {e}")))?;
    Ok((
        effective,
        RoutingUpdate(vec![(saved_key, saved), (key, report)]),
    ))
}

fn effective_reasons(
    effective: &ModelPlan,
    reasons: &BTreeMap<String, String>,
    prefilled: &ModelPlan,
    kept_learned: impl Fn(&str) -> bool,
) -> BTreeMap<String, String> {
    assert!(reasons.keys().all(|stage| effective.0.contains_key(stage)));
    let mut reported = BTreeMap::new();
    for (stage, choices) in &effective.0 {
        assert_eq!(choices.len(), 1, "one learned choice per stage");
        if let Some(asked) = prefilled.0.get(stage)
            && (asked != choices || !kept_learned(stage))
        {
            continue;
        }
        let prefix = format!("{} {}:", choices[0].model, choices[0].effort);
        let detail = match reasons.get(stage) {
            Some(reason) if reason.starts_with(&prefix) => reason.clone(),
            Some(reason) => {
                format!(
                    "{prefix} effective choice within current caps. Historical route was {reason}"
                )
            }
            None => format!(
                "{prefix} reused the saved learned choice. Historical explanation unavailable."
            ),
        };
        reported.insert(stage.clone(), detail);
    }
    reported
}

fn saved_selection(
    store: &Store,
    key: &str,
    (repo, spec): (Option<&RepoId>, &PipelineSpec),
    limits: Limits<'_>,
    item: &QueueItemId,
) -> Result<Option<Selection>, ArchonError> {
    let Some(raw) = store.kv_get(key)? else {
        return Ok(None);
    };
    let mut saved: Selection = serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("stored model defaults: {e}")))?;
    let (plan, reasons) = &mut saved;
    let catalog = store.model_catalog();
    let mut invalid = BTreeSet::new();
    plan.0.retain(|id, choices| {
        let Some(stage) = spec.stage(id) else {
            return false;
        };
        let eligible = choices.len() == 1 && limits.allows(&catalog, Some(stage), &choices[0]);
        if !eligible {
            invalid.insert(id.clone());
        }
        eligible
    });
    reasons.retain(|stage, _| plan.0.contains_key(stage));
    if !invalid.is_empty() {
        let (replacements, explanations) = select_plan(
            store,
            repo,
            spec,
            limits,
            Some(item),
            item_size(store, item)?,
            |stage| invalid.contains(&stage.id),
        )?;
        assert!(replacements.0.keys().all(|id| invalid.contains(id)));
        assert!(replacements.0.keys().all(|id| !plan.0.contains_key(id)));
        plan.0.extend(replacements.0);
        reasons.extend(explanations);
    }
    Ok(Some(saved))
}

pub(crate) fn item_size(
    store: &Store,
    item: &QueueItemId,
) -> Result<Option<DiffSize>, ArchonError> {
    if let Some(raw) = store.kv_get(&format!("learning/size/{item}"))? {
        return serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| ArchonError::Corrupt(format!("diff-size hint: {e}")));
    }
    let item = match store.item(item) {
        Ok(item) => item,
        Err(ArchonError::NotFound(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    for tag in &item.tags {
        match tag.as_str() {
            "diff:small" => return Ok(Some(DiffSize::Small)),
            "diff:medium" => return Ok(Some(DiffSize::Medium)),
            "diff:large" => return Ok(Some(DiffSize::Large)),
            _ => {}
        }
    }
    measured_size(store, &item.id)
}

/// The diff size `item`'s last run measured: what the effort sizer freezes
/// with a plan's first sizing. The item's `diff:` tag is the sizer's to read.
/// An item being enqueued is not stored yet and has run nothing.
pub(crate) fn measured_size(
    store: &Store,
    item: &QueueItemId,
) -> Result<Option<DiffSize>, ArchonError> {
    let runs = match store.runs_for_item(item) {
        Ok(runs) => runs,
        Err(ArchonError::NotFound(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    debug_assert!(runs.iter().all(|run| run.item == *item));
    runs.last()
        .map(|r| store.outcome(&r.id))
        .transpose()
        .map(|o| o.flatten().and_then(|o| o.size()))
}

fn select_plan(
    store: &Store,
    repo: Option<&RepoId>,
    spec: &PipelineSpec,
    limits: Limits<'_>,
    item: Option<&QueueItemId>,
    size: Option<DiffSize>,
    include: impl Fn(&StageSpec) -> bool,
) -> Result<Selection, ArchonError> {
    let config = store.learning_config()?;
    let mut plan = ModelPlan::default();
    let mut reasons = BTreeMap::new();
    if !config.enabled {
        return Ok((plan, reasons));
    }
    let as_of = archon_core::now();
    let context = route_context(store, item)?;
    for stage in spec.file.stages.iter().filter(|stage| include(stage)) {
        let query = RouteQuery {
            repo,
            pipeline: spec.name(),
            stage: &stage.id,
            size,
            context: context.as_ref(),
        };
        let mut cohort = stage_evidence(store, &query, limits, stage, as_of)?;
        if let Some(item) = item {
            cohort.routes.sort_by_key(|e| {
                super::routing_context::fingerprint(&format!(
                    "{item}/{}/{}",
                    stage.id, e.route.choice.model
                ))
            });
        }
        // A cohort under an active operator correction gets no exploration.
        let exploring =
            !cohort.corrected && item.is_some_and(|id| exploration(id, config.explore_rate));
        let Some((chosen, explored)) = choose(&cohort.routes, exploring) else {
            continue;
        };
        assert!(chosen.route.passed <= chosen.route.runs);
        assert!(!explored || !cohort.corrected);
        reasons.insert(
            stage.id.clone(),
            explanation(chosen, explored, &query, &cohort),
        );
        plan.0
            .insert(stage.id.clone(), vec![chosen.route.choice.clone()]);
    }
    Ok((plan, reasons))
}

fn route_context(
    store: &Store,
    item: Option<&QueueItemId>,
) -> Result<Option<archon_core::outcome::RouteContext>, ArchonError> {
    item.map(|id| store.kv_get(&format!("learning/context/{id}")))
        .transpose()?
        .flatten()
        .map(|raw| serde_json::from_str(&raw))
        .transpose()
        .map_err(|e| ArchonError::Corrupt(format!("routing context: {e}")))
}

/// A stage's permitted evidence, on models no higher than `max_tier` in
/// Aether's catalog. A thin repository cohort pools global evidence only
/// while it has no typed operator feedback.
fn stage_evidence(
    store: &Store,
    query: &RouteQuery<'_>,
    limits: Limits<'_>,
    stage: &StageSpec,
    as_of: Timestamp,
) -> Result<CohortEvidence, ArchonError> {
    let mut cohort = store.cohort_evidence(query, as_of)?;
    let catalog = store.model_catalog();
    let eligible = |e: &RouteEvidence| limits.allows(&catalog, Some(stage), &e.route.choice);
    cohort.routes.retain(eligible);
    let thin = !cohort.routes.iter().any(|e| e.route.runs >= 5);
    if thin && query.repo.is_some() && !cohort.feedback_history {
        let global = RouteQuery {
            repo: None,
            ..*query
        };
        cohort.routes = store.cohort_evidence(&global, as_of)?.routes;
        cohort.routes.retain(eligible);
    }
    seed(&catalog, &mut cohort.routes, query, limits, stage);
    assert_eq!(stage.id, query.stage);
    assert!(cohort.routes.iter().all(|e| e.route.stage == query.stage));
    assert!(cohort.routes.iter().all(|e| e.route.passed <= e.route.runs));
    let local = cohort.routes.iter().all(|e| e.route.repo.is_some());
    assert!(!cohort.feedback_history || local, "corrections never pool");
    Ok(cohort)
}

fn eligible_model(catalog: &ModelCatalog, model: &ModelRef, max_tier: Tier) -> Option<ModelRef> {
    // Listed and not retired: supersession steers only Archon's own tier picks.
    match catalog.check(model) {
        Ok(canonical)
            if catalog
                .tier_of(&canonical)
                .is_none_or(|tier| tier <= max_tier) =>
        {
            Some(canonical)
        }
        result => {
            tracing::info!(%model, ?result, "skipping ineligible learned model");
            None
        }
    }
}

/// The pooled defaults of the pipeline, including the effective efforts.
pub(crate) fn pooled_routes(
    store: &Store,
    repo: Option<&RepoId>,
    spec: &PipelineSpec,
    limits: Limits<'_>,
) -> Result<Vec<LearnedRoute>, ArchonError> {
    let as_of = archon_core::now();
    let mut routes = Vec::new();
    for stage in &spec.file.stages {
        let query = RouteQuery {
            repo,
            pipeline: spec.name(),
            stage: &stage.id,
            size: None,
            context: None,
        };
        let cohort = stage_evidence(store, &query, limits, stage, as_of)?;
        if let Some(chosen) = archon_queue::store::preferred_route(&cohort.routes) {
            let mut route = effective_route(chosen, &cohort, limits);
            route.repo = repo.cloned();
            routes.push(route);
        }
    }
    assert!(routes.iter().all(|r| r.passed <= r.runs));
    assert!(
        routes
            .iter()
            .all(|r| r.pipeline == spec.name() && spec.stage(&r.stage).is_some())
    );
    Ok(routes)
}

fn effective_route(
    chosen: &RouteEvidence,
    cohort: &CohortEvidence,
    limits: Limits<'_>,
) -> LearnedRoute {
    let mut route = chosen.route.clone();
    route.choice.effort = limits.effective_effort(&route.choice);
    assert!(route.choice.effort <= chosen.route.choice.effort);
    if route.choice.effort != chosen.route.choice.effort {
        (route.runs, route.passed) = cohort
            .routes
            .iter()
            .find(|observed| observed.route.choice == route.choice)
            .map_or((0, 0), |observed| {
                (observed.route.runs, observed.route.passed)
            });
    }
    assert!(route.passed <= route.runs);
    route
}

/// The corrected choice's samples in its cohort, read past the policy, and
/// what a new default of the cohort selects now.
pub(crate) fn standings(
    store: &Store,
    query: &RouteQuery<'_>,
    (limits, stage): (Limits<'_>, Option<&StageSpec>),
    corrected: Option<&ModelChoice>,
    as_of: Timestamp,
) -> Result<(Option<ChoiceStanding>, Option<ChoiceStanding>), ArchonError> {
    let standing = |route: &LearnedRoute| ChoiceStanding {
        choice: route.choice.clone(),
        runs: route.runs,
        passed: route.passed,
    };
    let corrected = match corrected {
        Some(choice) => {
            let routes = store.cohort_evidence(query, as_of)?.routes;
            routes
                .iter()
                .find(|e| &e.route.choice == choice)
                .map(|e| standing(&e.route))
        }
        None => None,
    };
    let selected = if let Some(stage) = stage {
        let cohort = stage_evidence(store, query, limits, stage, as_of)?;
        archon_queue::store::preferred_route(&cohort.routes)
            .map(|e| standing(&effective_route(e, &cohort, limits)))
    } else {
        None
    };
    assert!(corrected.as_ref().is_none_or(|c| c.passed <= c.runs));
    assert!(selected.as_ref().is_none_or(|s| s.passed <= s.runs));
    Ok((corrected, selected))
}

fn seed(
    catalog: &ModelCatalog,
    evidence: &mut Vec<RouteEvidence>,
    query: &RouteQuery<'_>,
    limits: Limits<'_>,
    stage: &StageSpec,
) {
    let mut models: Vec<_> = catalog.models().iter().map(|row| &row.model).collect();
    models.sort();
    for model in models {
        let choice = ModelChoice {
            model: model.clone(),
            effort: limits
                .policy
                .max_effort
                .unwrap_or(Effort::Medium)
                .min(Effort::Medium),
            tier: None,
        };
        if !limits.allows(catalog, Some(stage), &choice)
            || evidence
                .iter()
                .any(|e| e.route.choice.model == choice.model)
        {
            continue;
        }
        evidence.push(RouteEvidence {
            median_cost_usd: None,
            route: LearnedRoute {
                repo: query.repo.cloned(),
                pipeline: query.pipeline.into(),
                stage: query.stage.into(),
                size: query.size,
                choice,
                runs: 0,
                passed: 0,
            },
        });
    }
}

fn explanation(
    e: &RouteEvidence,
    explored: bool,
    query: &RouteQuery<'_>,
    cohort: &CohortEvidence,
) -> String {
    let (lower, upper) = wilson(e);
    let cost = e.median_cost_usd.map_or_else(
        || "median cost unknown".into(),
        |cost| format!("median ${cost:.4}"),
    );
    let context = query.context;
    let feedback = if !cohort.penalties.is_empty() {
        let ids: Vec<_> = cohort.penalties.iter().map(|id| id.as_str()).collect();
        format!(
            "; after operator corrections {} (no exploration)",
            ids.join(", ")
        )
    } else if cohort.corrected {
        "; under an active operator correction (no exploration)".to_owned()
    } else if cohort.feedback_history {
        "; runs of the last 90 days (operator feedback history)".to_owned()
    } else {
        String::new()
    };
    format!(
        "{} {}: {}/{} passed (n={}), Wilson 95% [{lower:.2}, {upper:.2}], {cost}; {} evidence; {}; diff-size={}; review={}; revision={}; task={}{feedback}",
        e.route.choice.model,
        e.route.choice.effort,
        e.route.passed,
        e.route.runs,
        e.route.runs,
        if e.route.runs == 0 {
            "catalog seed"
        } else if e.route.repo.is_some() {
            "repository"
        } else {
            "global"
        },
        if explored {
            "bounded uncertainty exploration"
        } else if e.median_cost_usd.is_none() {
            "conservative quality bound with unknown cost"
        } else {
            "conservative quality bound with cost"
        },
        query.size.map_or("unknown (pooled)", |s| s.as_str()),
        context.map_or("unknown", |c| &c.review),
        context.map_or("unknown", |c| &c.revision),
        context.map_or("general", |c| &c.task_class)
    )
}

fn choose(evidence: &[RouteEvidence], explore: bool) -> Option<(&RouteEvidence, bool)> {
    let selected = archon_queue::store::preferred_route(evidence);
    if !explore {
        return selected.map(|e| (e, false));
    }
    let floor = selected.map_or(0.3, |e| wilson(e).0.max(0.3));
    let trial = evidence
        .iter()
        .filter(|e| e.route.runs < 5 || wilson(e).1 >= floor)
        .max_by(|a, b| {
            exploration_value(a)
                .total_cmp(&exploration_value(b))
                .then_with(|| b.cmp_cost(a))
        });
    let chosen = trial.or(selected)?;
    assert!(chosen.route.passed <= chosen.route.runs);
    assert!(chosen.route.runs < 5 || wilson(chosen).1 >= floor || selected.is_some());
    Some((
        chosen,
        selected.is_none_or(|s| s.route.choice != chosen.route.choice),
    ))
}

fn exploration_value(e: &RouteEvidence) -> f64 {
    let (_, upper) = wilson(e);
    upper + 1.0 / (f64::from(e.route.runs) + 1.0)
}

fn wilson(e: &RouteEvidence) -> (f64, f64) {
    e.quality_interval()
}

fn exploration(item: &QueueItemId, rate: f64) -> bool {
    assert!((0.0..=0.1).contains(&rate));
    assert!(!item.as_str().is_empty());
    let hash = item
        .as_str()
        .bytes()
        .fold(14695981039346656037u64, |hash, b| {
            (hash ^ u64::from(b)).wrapping_mul(1099511628211)
        });
    hash % 10_000 < (rate * 10_000.0) as u64
}

pub(crate) fn hint_size(
    store: &Store,
    item: &QueueItemId,
    tags: &[String],
) -> Result<(), ArchonError> {
    if !store.learning_config()?.enabled {
        return Ok(());
    }
    let mut size = None;
    for tag in tags {
        let next = match tag.as_str() {
            "diff:small" => Some(DiffSize::Small),
            "diff:medium" => Some(DiffSize::Medium),
            "diff:large" => Some(DiffSize::Large),
            _ => None,
        };
        if next.is_some() && size.is_some() && size != next {
            return Err(ArchonError::Invalid("conflicting diff-size tags".into()));
        }
        size = next.or(size);
    }
    if let Some(size) = size {
        store.save_learning_value(
            &format!("learning/size/{item}"),
            &serde_json::to_string(&size)
                .map_err(|e| ArchonError::Corrupt(format!("diff-size hint: {e}")))?,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::model::{Effort, ModelChoice};
    use archon_core::outcome::LearnedRoute;
    fn limits(policy: &ModelPolicy) -> Limits<'_> {
        Limits {
            policy,
            max_tier: Tier::Frontier,
            sizing_cap: None,
        }
    }

    pub(super) fn evidence(name: &str, cost: f64, runs: u32, passed: u32) -> RouteEvidence {
        RouteEvidence {
            route: LearnedRoute {
                repo: None,
                pipeline: "p".into(),
                stage: "s".into(),
                size: None,
                choice: ModelChoice {
                    model: format!("codex/{name}").parse().unwrap(),
                    effort: Effort::Low,
                    tier: None,
                },
                runs,
                passed,
            },
            median_cost_usd: Some(cost),
        }
    }
    #[test]
    fn routing_uses_quality_bounds_and_explores_uncertain_candidates() {
        let options = vec![
            evidence("tiny", 0.01, 4, 4),
            evidence("cheaper", 0.1, 5, 3),
            evidence("balanced", 0.2, 20, 19),
            evidence("best", 1.0, 20, 20),
        ];
        let (normal, explored) = choose(&options, false).unwrap();
        assert_eq!(normal.route.choice.model.model, "best");
        assert!(!explored);
        let (trial, explored) = choose(&options, true).unwrap();
        assert_eq!(trial.route.choice.model.model, "tiny");
        assert!(explored);
        assert!(choose(&options[..1], false).is_none());
    }

    #[test]
    fn unknown_cost_never_wins_a_cost_comparison() {
        let priced = evidence("priced", 0.5, 5, 5);
        let mut unknown = evidence("unknown", 0.0, 5, 5);
        unknown.median_cost_usd = None;
        let options = [priced, unknown];
        for explore in [false, true] {
            assert_eq!(choose(&options, explore).unwrap().0.route, options[0].route);
        }
        assert_eq!(
            choose(&options[1..], false).unwrap().0.route,
            options[1].route
        );
    }

    #[test]
    fn unknown_cost_keeps_quality_comparable() {
        let failed = evidence("failed", 1.0, 5, 0);
        let reliable = RouteEvidence {
            median_cost_usd: None,
            ..evidence("reliable", 0.0, 100, 100)
        };
        let options = [failed, reliable];
        assert!(options[0].quality_interval().1 >= 0.3);
        assert_eq!(choose(&options, false).unwrap().0.route, options[1].route);
    }

    fn seed_fixture() -> (Store, PipelineSpec) {
        use archon_core::model_tier::CatalogModel;
        let store = Store::open_in_memory().unwrap();
        store.configure_learning(&Default::default()).unwrap();
        store.set_model_catalog(ModelCatalog::new(
            [("codex/fast", Tier::Fast), ("codex/strong", Tier::Strong)]
                .into_iter()
                .map(|(model, tier)| CatalogModel {
                    model: model.parse().unwrap(),
                    tier: Some(tier),
                    is_default: false,
                })
                .collect(),
        ));
        let mut spec = archon_pipeline::Catalog::builtin()
            .get("refactor")
            .unwrap()
            .clone();
        spec.file.stages[0].min_tier = Some(Tier::Frontier);
        spec.file.stages[0].min_effort = Some(Effort::High);
        (store, spec)
    }

    #[test]
    fn exploration_seeds_must_meet_both_floors_within_the_caps() {
        let (store, spec) = seed_fixture();
        let stage = &spec.file.stages[0];
        let query = RouteQuery {
            repo: None,
            pipeline: spec.name(),
            stage: &stage.id,
            size: None,
            context: None,
        };
        let seed_choices = |policy| {
            let limits = Limits {
                max_tier: Tier::Strong,
                ..limits(policy)
            };
            stage_evidence(&store, &query, limits, stage, archon_core::now())
                .unwrap()
                .routes
                .into_iter()
                .map(|e| e.route.choice)
                .collect::<Vec<_>>()
        };
        let capped = ModelPolicy {
            max_effort: Some(Effort::Medium),
            ..Default::default()
        };
        let strong = ModelChoice::pinned("codex/strong".parse().unwrap(), Effort::Medium);
        assert_eq!(seed_choices(&capped), [strong], "tier floor limits seeds");
        let uncapped = ModelPolicy::default();
        assert!(
            seed_choices(&uncapped).is_empty(),
            "medium seeds cannot meet a high floor"
        );
    }

    #[test]
    fn replay_replaces_only_ineligible_choices_and_explains_legacy_choices() {
        let (store, spec) = seed_fixture();
        let stage = &spec.file.stages[0].id;
        let second = &spec.file.stages[1].id;
        let policy = ModelPolicy {
            max_effort: Some(Effort::Medium),
            ..Default::default()
        };
        let limits = Limits {
            max_tier: Tier::Strong,
            ..limits(&policy)
        };
        let item = (0..1000)
            .map(|n| QueueItemId::parse(&format!("qi_{n:026}")).unwrap())
            .find(|id| exploration(id, 0.1))
            .unwrap();
        let choice = |name: &str, effort| {
            ModelChoice::pinned(format!("codex/{name}").parse().unwrap(), effort)
        };
        let fast = choice("fast", Effort::Medium);
        let low = choice("strong", Effort::Low);
        let strong = choice("strong", Effort::Medium);
        let asked = ModelPlan(BTreeMap::from([(second.clone(), vec![fast.clone()])]));
        let why = || item_explanation(&store, &item);
        for (rejected, saved_reason) in [
            (fast, Some("codex/strong low: frozen evidence")),
            (low.clone(), None),
        ] {
            let saved = ModelPlan(BTreeMap::from([
                (stage.clone(), vec![rejected]),
                (second.clone(), vec![low.clone()]),
            ]));
            let reasons: BTreeMap<_, _> = saved_reason.map(|r| (second, r)).into_iter().collect();
            let raw = serde_json::to_string(&(saved, reasons)).unwrap();
            store
                .save_learning_value(&format!("learning/choices/{item}"), &raw)
                .unwrap();
            let (pinned, routing) =
                plan_for_item(&store, &item, None, &spec, limits, (&asked, |_| false)).unwrap();
            routing.save_new(&store).unwrap();
            assert_eq!(pinned.0.len(), 1);
            assert_eq!(pinned.0[stage].as_slice(), std::slice::from_ref(&strong));
            assert!(!why().contains_key(second));
            let (learned, routing) = plan_for_item(
                &store,
                &item,
                None,
                &spec,
                limits,
                (&ModelPlan::default(), |_| false),
            )
            .unwrap();
            routing.save_new(&store).unwrap();
            assert_eq!(learned.0[second].as_slice(), std::slice::from_ref(&low));
            let why = why();
            assert!(
                why[stage].starts_with("codex/strong medium:")
                    && why[stage].contains("cost unknown")
            );
            assert!(why[second].starts_with(
                saved_reason.unwrap_or("codex/strong low: reused the saved learned choice")
            ));
        }
    }

    fn item_explanation(store: &Store, item: &QueueItemId) -> BTreeMap<String, String> {
        let explanation = store
            .kv_get(&format!("learning/routing/{item}"))
            .unwrap()
            .unwrap();
        serde_json::from_str(&explanation).unwrap()
    }

    #[test]
    fn evidence_under_an_alias_counts_for_neither_the_alias_nor_its_target() {
        use archon_core::model_tier::{CatalogModel, ModelCatalog};
        let current: ModelRef = "claude-code/claude-opus-5-5".parse().unwrap();
        let alias: ModelRef = "claude-code/opus".parse().unwrap();
        let mut catalog = ModelCatalog::new(vec![CatalogModel {
            model: current.clone(),
            tier: Some(Tier::Frontier),
            is_default: false,
        }]);
        catalog.add_alias(alias.clone(), current.clone());
        let policy = ModelPolicy::default();
        let read = limits(&policy);
        let ran = |model: &ModelRef| ModelChoice::pinned(model.clone(), Effort::Low);
        assert!(read.allows(&catalog, None, &ran(&current)));
        assert!(
            !read.allows(&catalog, None, &ran(&alias)),
            "it ran an older model"
        );
    }
    #[test]
    fn evidence_on_a_superseded_model_counts_and_on_a_retired_one_does_not() {
        use archon_core::model_tier::{CatalogModel, ModelCatalog};
        let [old, new, gone]: [ModelRef; 3] =
            ["p/old", "p/new", "p/gone"].map(|m| m.parse().unwrap());
        let listed = |model: &ModelRef| CatalogModel {
            model: model.clone(),
            tier: Some(Tier::Balanced),
            is_default: false,
        };
        let mut catalog = ModelCatalog::new(vec![listed(&old), listed(&new), listed(&gone)]);
        catalog.add_superseded(old.clone(), new.clone());
        catalog.add_retired(gone.clone(), None);
        let policy = ModelPolicy::default();
        let read = limits(&policy);
        let ran = |model: &ModelRef| ModelChoice::pinned(model.clone(), Effort::Low);
        assert!(
            read.allows(&catalog, None, &ran(&old)),
            "superseded, still listed"
        );
        assert!(!read.allows(&catalog, None, &ran(&gone)), "retired");
    }
    #[test]
    fn learned_routing_never_picks_antigravity_until_the_policy_names_it() {
        use archon_core::model_tier::{CatalogModel, ModelCatalog};
        let [flash, sonnet]: [ModelRef; 2] =
            ["antigravity/gemini-3.8-flash", "claude-code/sonnet"].map(|m| m.parse().unwrap());
        let listed = |model: &ModelRef| CatalogModel {
            model: model.clone(),
            tier: None,
            is_default: false,
        };
        let catalog = ModelCatalog::new(vec![listed(&flash), listed(&sonnet)]);
        let ran = |model: &ModelRef| ModelChoice::pinned(model.clone(), Effort::Low);
        let open = ModelPolicy::default();
        assert!(limits(&open).allows(&catalog, None, &ran(&sonnet)));
        assert!(
            !limits(&open).allows(&catalog, None, &ran(&flash)),
            "evidence from an explicit plan never routes another item there"
        );
        let named = ModelPolicy::from_lists(&[flash.clone(), sonnet.clone()], &[], None);
        assert!(limits(&named).allows(&catalog, None, &ran(&flash)));
        let denied = ModelPolicy::from_lists(&[], std::slice::from_ref(&flash), None);
        assert!(!limits(&denied).allows(&catalog, None, &ran(&flash)));
    }
    #[test]
    fn exploration_is_stable_and_ten_percent_is_a_hard_configuration_ceiling() {
        let ids: Vec<_> = (0..10_000)
            .map(|n| QueueItemId::parse(&format!("qi_{n:026}")).unwrap())
            .collect();
        let count = ids.iter().filter(|id| exploration(id, 0.1)).count();
        assert!((850..1150).contains(&count), "{count}");
        for id in &ids {
            assert_eq!(exploration(id, 0.1), exploration(id, 0.1));
            assert!(!exploration(id, 0.0));
        }
        assert!(
            archon_core::config::LearningConfig {
                explore_rate: 0.11,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    #[test]
    fn an_observed_zero_for_hundred_is_never_explored_again() {
        let options = vec![
            super::tests::evidence("failed", 0.01, 100, 0),
            super::tests::evidence("reliable", 1.0, 100, 100),
        ];
        assert_eq!(
            choose(&options, true).unwrap().0.route.choice.model.model,
            "reliable"
        );
    }
}
