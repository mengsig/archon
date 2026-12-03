use archon_core::Timestamp;
use archon_core::error::ArchonError;
use archon_core::feedback::ChoiceStanding;
use archon_core::id::{QueueItemId, RepoId};
use archon_core::model::{Effort, ModelChoice, ModelPlan, ModelRef};
use archon_core::model_tier::{ModelCatalog, Tier};
use archon_core::outcome::DiffSize;
use archon_core::policy::ModelPolicy;
use archon_pipeline::PipelineSpec;
use archon_pipeline::spec::StageSpec;
use archon_queue::Store;
use archon_queue::store::{CohortEvidence, RouteEvidence, RouteQuery};
use std::collections::BTreeMap;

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

    fn effective_effort(self, choice: &ModelChoice) -> Effort {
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
        let effort = self.effective_effort(choice);
        let listed = eligible_model(catalog, &choice.model, self.max_tier);
        if listed.as_ref() != Some(&choice.model)
            || !self.policy.permits_model(&choice.model)
            || !catalog.picks_unasked(&choice.model, self.policy)
            || self.policy.check_effort(effort).is_err()
        {
            return false;
        }
        let Some(stage) = stage else {
            return true;
        };
        let min_tier = stage.min_tier.map(|floor| floor.min(self.max_tier));
        let cap = self.sizing_cap.or(self.policy.max_effort);
        let min_effort = stage
            .min_effort
            .map(|floor| cap.map_or(floor, |cap| floor.min(cap)));
        assert!(effort <= choice.effort);
        assert!(cap.is_none_or(|cap| effort <= cap));
        min_tier.is_none_or(|floor| {
            catalog
                .tier_of(&choice.model)
                .is_some_and(|tier| tier >= floor)
        }) && min_effort.is_none_or(|floor| effort >= floor)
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

/// What the evidence of `repo` picks for the stages of `spec` within
/// `policy`, pooled over every diff size; empty when nothing is learned.
pub(crate) fn default_plan(
    store: &Store,
    repo: Option<&RepoId>,
    spec: &PipelineSpec,
    limits: Limits<'_>,
) -> Result<ModelPlan, ArchonError> {
    let (plan, _) = select_plan(store, repo, spec, limits, None, None)?;
    assert!(
        plan.0.keys().all(|stage| spec.stage(stage).is_some()),
        "evidence is read per stage of the pipeline"
    );
    limits.cap_plan(plan)
}

/// The learned choices for the stages `explicit` leaves out, kept for the
/// item with the evidence behind each so `lessons why` can show it.
pub(crate) fn plan_for_item(
    store: &Store,
    item: &QueueItemId,
    repo: Option<&RepoId>,
    spec: &PipelineSpec,
    limits: Limits<'_>,
    explicit: &ModelPlan,
) -> Result<ModelPlan, ArchonError> {
    if !store.learning_config()?.enabled {
        return Ok(ModelPlan::default());
    }
    let key = format!("learning/routing/{item}");
    let saved_key = format!("learning/choices/{item}");
    let saved = saved_selection(store, &saved_key, spec, limits)?;
    let (plan, mut reasons) = match saved {
        Some(saved) => saved,
        _ => select_plan(
            store,
            repo,
            spec,
            limits,
            Some(item),
            item_size(store, item)?,
        )?,
    };
    reasons.retain(|stage, _| plan.0.contains_key(stage));
    store.save_learning_value(
        &saved_key,
        &serde_json::to_string(&(&plan, &reasons))
            .map_err(|e| ArchonError::Corrupt(format!("encode learned plan: {e}")))?,
    )?;
    let mut plan = limits.cap_plan(plan)?;
    reasons.retain(|stage, reason| {
        let choice = &plan.0[stage][0];
        if explicit
            .0
            .get(stage)
            .is_some_and(|choices| choices != &plan.0[stage])
        {
            return false;
        }
        let effective = format!("{} {}", choice.model, choice.effort);
        if !reason.starts_with(&format!("{effective}:")) {
            *reason =
                format!("{effective}: effective choice within current caps. Evidence: {reason}");
        }
        true
    });
    plan.0.retain(|stage, _| !explicit.0.contains_key(stage));
    assert!(plan.0.keys().all(|stage| !explicit.0.contains_key(stage)));
    store.save_learning_value(
        &key,
        &serde_json::to_string(&reasons)
            .map_err(|e| ArchonError::Corrupt(format!("encode routing evidence: {e}")))?,
    )?;
    Ok(plan)
}

fn saved_selection(
    store: &Store,
    key: &str,
    spec: &PipelineSpec,
    limits: Limits<'_>,
) -> Result<Option<Selection>, ArchonError> {
    let Some(raw) = store.kv_get(key)? else {
        return Ok(None);
    };
    let mut saved: Selection = serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("stored model defaults: {e}")))?;
    let (plan, reasons) = &mut saved;
    plan.0.retain(|stage, _| spec.stage(stage).is_some());
    reasons.retain(|stage, _| plan.0.contains_key(stage));
    let catalog = store.model_catalog();
    let eligible = plan.0.iter().all(|(stage, choices)| {
        choices.len() == 1 && limits.allows(&catalog, spec.stage(stage), &choices[0])
    });
    Ok(eligible.then_some(saved))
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
) -> Result<Selection, ArchonError> {
    let config = store.learning_config()?;
    let mut plan = ModelPlan::default();
    let mut reasons = BTreeMap::new();
    if !config.enabled {
        return Ok((plan, reasons));
    }
    let as_of = archon_core::now();
    let context = route_context(store, item)?;
    for stage in &spec.file.stages {
        let query = RouteQuery {
            repo,
            pipeline: spec.name(),
            stage: &stage.id,
            size,
            context: context.as_ref(),
        };
        let mut cohort = stage_evidence(store, &query, limits, Some(stage), as_of)?;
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
    stage: Option<&StageSpec>,
    as_of: Timestamp,
) -> Result<CohortEvidence, ArchonError> {
    let mut cohort = store.cohort_evidence(query, as_of)?;
    let catalog = store.model_catalog();
    let eligible = |e: &RouteEvidence| limits.allows(&catalog, stage, &e.route.choice);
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

/// The corrected choice's samples in its cohort, read past the policy, and
/// what a new default of the cohort selects now.
pub(crate) fn standings(
    store: &Store,
    query: &RouteQuery<'_>,
    (policy, max_tier): (&ModelPolicy, Tier),
    corrected: Option<&ModelChoice>,
    as_of: Timestamp,
) -> Result<(Option<ChoiceStanding>, Option<ChoiceStanding>), ArchonError> {
    let standing = |e: &RouteEvidence| ChoiceStanding {
        choice: e.route.choice.clone(),
        runs: e.route.runs,
        passed: e.route.passed,
    };
    let corrected = match corrected {
        Some(choice) => {
            let routes = store.cohort_evidence(query, as_of)?.routes;
            routes
                .iter()
                .find(|e| &e.route.choice == choice)
                .map(standing)
        }
        None => None,
    };
    let limits = Limits {
        policy,
        max_tier,
        sizing_cap: None,
    };
    let cohort = stage_evidence(store, query, limits, None, as_of)?;
    let selected = archon_queue::store::preferred_route(&cohort.routes).map(standing);
    assert!(corrected.as_ref().is_none_or(|c| c.passed <= c.runs));
    assert!(selected.as_ref().is_none_or(|s| s.runs >= 5));
    Ok((corrected, selected))
}

fn seed(
    catalog: &ModelCatalog,
    evidence: &mut Vec<RouteEvidence>,
    query: &RouteQuery<'_>,
    limits: Limits<'_>,
    stage: Option<&StageSpec>,
) {
    use archon_core::outcome::LearnedRoute;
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
        if !limits.allows(catalog, stage, &choice)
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
            "conservative quality bound among unpriced routes"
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
    fn exploration_and_cached_choices_use_the_same_stage_floors() {
        use archon_core::model_tier::CatalogModel;

        let store = Store::open_in_memory().unwrap();
        store.configure_learning(&Default::default()).unwrap();
        let choice =
            |name| ModelChoice::pinned(format!("codex/{name}").parse().unwrap(), Effort::Medium);
        let fast = choice("fast");
        let strong = choice("strong");
        let models = [(&fast, Tier::Fast), (&strong, Tier::Strong)];
        store.set_model_catalog(ModelCatalog::new(
            models
                .map(|(choice, tier)| CatalogModel {
                    model: choice.model.clone(),
                    tier: Some(tier),
                    is_default: false,
                })
                .into(),
        ));
        let mut spec = archon_pipeline::Catalog::builtin()
            .get("ask")
            .unwrap()
            .clone();
        let stage = &mut spec.file.stages[0];
        stage.min_tier = Some(Tier::Frontier);
        stage.min_effort = Some(Effort::High);
        let stage = stage.id.clone();
        let policy = ModelPolicy {
            max_effort: Some(Effort::Medium),
            ..Default::default()
        };
        let limits = Limits {
            max_tier: Tier::Strong,
            ..limits(&policy)
        };
        let query = RouteQuery {
            repo: None,
            pipeline: spec.name(),
            stage: &stage,
            size: None,
            context: None,
        };
        let seed_choices = |limits| {
            stage_evidence(
                &store,
                &query,
                limits,
                spec.stage(&stage),
                archon_core::now(),
            )
            .unwrap()
            .routes
            .into_iter()
            .map(|e| e.route.choice)
            .collect::<Vec<_>>()
        };
        assert_eq!(
            seed_choices(limits),
            [strong.clone()],
            "tier floor limits seeds"
        );
        assert!(
            seed_choices(Limits {
                policy: &ModelPolicy::default(),
                ..limits
            })
            .is_empty(),
            "medium seeds cannot meet a high floor"
        );
        let item = (0..1000)
            .map(|n| QueueItemId::parse(&format!("qi_{n:026}")).unwrap())
            .find(|id| exploration(id, 0.1))
            .unwrap();
        let mut low = strong.clone();
        low.effort = Effort::Low;
        for rejected in [fast, low] {
            let cached = ModelPlan(BTreeMap::from([(stage.clone(), vec![rejected])]));
            let raw =
                serde_json::to_string(&(cached, BTreeMap::from([(&stage, "stale")]))).unwrap();
            store
                .save_learning_value(&format!("learning/choices/{item}"), &raw)
                .unwrap();
            let learned =
                plan_for_item(&store, &item, None, &spec, limits, &ModelPlan::default()).unwrap();
            assert_eq!(learned.0[&stage], [strong.clone()]);
            let why = store
                .kv_get(&format!("learning/routing/{item}"))
                .unwrap()
                .unwrap();
            assert!(why.contains("codex/strong medium") && why.contains("cost unknown"));
            assert!(!why.contains("stale"));
        }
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
