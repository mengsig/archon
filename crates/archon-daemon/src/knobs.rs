//! An item's autonomy knobs (ARCHITECTURE §18.1): which pipeline an
//! enqueue runs, the knobs it gets, the ceiling check, and the stages the
//! knobs add to its pipeline.

use archon_core::autonomy::{
    Autonomy, AutonomyPatch, AutonomyPolicy, MergeMode, ProposalMode, ReportMode, ReviewLevel,
};
use archon_core::catalog::Tier;
use archon_core::config::Config;
use archon_core::error::ArchonError;
use archon_core::id::{QueueItemId, RepoId};
use archon_core::model::{Effort, ModelChoice, ModelPlan, ModelPlanDraft, ModelReasons, ModelRef};
use archon_core::model_tier::{ModelCatalog, TierChoice};
use archon_core::plan_origin::{PlanSource, PlanWriter};
use archon_core::policy::ModelPolicy;
use archon_core::provider_route::{ProviderRoute, ProviderWeights, Routed};
use archon_core::queue::QueueItem;
use archon_core::quota::{QuotaHold, QuotaView};
use archon_pipeline::PipelineSpec;
use archon_pipeline::autonomy::{augment, chosen_review, review_is_chosen, review_level, ships};
use archon_pipeline::builtin::{DEFAULT_PIPELINE, REVIEWED_PIPELINE};
use archon_queue::Store;

use crate::context::DaemonContext;
use crate::learned;
use crate::resolve::RepoEnv;

/// What an enqueue resolved to.
#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    pub pipeline: String,
    pub autonomy: Autonomy,
    /// The pipeline with the stages the knobs insert; what the item runs.
    pub spec: PipelineSpec,
    /// The pipeline as the catalog has it.
    pub base: PipelineSpec,
}

/// Resolve an enqueue's pipeline and knobs within the ceiling.
pub(crate) fn resolve(
    ctx: &DaemonContext,
    env: &RepoEnv,
    pipeline: Option<String>,
    patch: &AutonomyPatch,
) -> Result<Resolved, ArchonError> {
    let policy = env.autonomy(ctx);
    let name = pipeline_name(ctx, env, pipeline, patch).unwrap_or_else(|| unnamed_pipeline(patch));
    let base = env.catalog()?.get(&name)?.clone();
    let autonomy = knobs(&base, patch, &policy)?;
    check_ceiling(&policy, env, &base, autonomy)?;
    let spec = augment(&base, &autonomy)?;
    check_design_mode(&spec, autonomy.proposal)?;
    if autonomy.proposal == ProposalMode::Live {
        require_design_enabled(ctx)?;
    }
    assert_eq!(spec.name(), name, "augmenting keeps the pipeline's name");
    Ok(Resolved {
        pipeline: name,
        autonomy,
        spec,
        base,
    })
}

/// Validate the effective stage list, including frozen or steered pipelines.
pub(crate) fn check_design_mode(
    spec: &PipelineSpec,
    proposal: ProposalMode,
) -> Result<(), ArchonError> {
    match (proposal, archon_pipeline::autonomy::design_stage(spec)) {
        (ProposalMode::Live, Some(_)) => Ok(()),
        (ProposalMode::Live, None) => Err(ArchonError::Invalid(
            "proposal = live requires a design stage".into(),
        )),
        (_, Some(_)) => Err(ArchonError::Invalid(
            "a design stage requires proposal = live".into(),
        )),
        (_, None) => Ok(()),
    }
}

pub(crate) fn require_design_enabled(ctx: &DaemonContext) -> Result<(), ArchonError> {
    if ctx.design.enabled() {
        return Ok(());
    }
    Err(ArchonError::Invalid(
        "design sessions are turned off; set [design] enabled = true".into(),
    ))
}

/// An explicit pipeline wins, then a default one (`Layers::default_pipeline`);
/// `None` when the enqueue asks for a review level instead, or nothing names one.
fn pipeline_name(
    ctx: &DaemonContext,
    env: &RepoEnv,
    pipeline: Option<String>,
    patch: &AutonomyPatch,
) -> Option<String> {
    if pipeline.is_some() || patch.review.is_some() {
        return pipeline;
    }
    env.default_pipeline(ctx)
}

/// The pipeline an enqueue that names none runs: review above none needs
/// [`REVIEWED_PIPELINE`]; else the quick [`DEFAULT_PIPELINE`], which no
/// default review level ever applies to.
fn unnamed_pipeline(patch: &AutonomyPatch) -> String {
    let reviewed = patch
        .review
        .is_some_and(|review| review != ReviewLevel::None);
    let name = if reviewed {
        REVIEWED_PIPELINE
    } else {
        DEFAULT_PIPELINE
    };
    assert_ne!(
        DEFAULT_PIPELINE, REVIEWED_PIPELINE,
        "two distinct build modes"
    );
    name.to_owned()
}

/// An item's review level on `base`: where a stage holds the review, the one
/// asked for, else `base`'s raised to the ceiling's; gated stages fix it.
fn review_of(
    base: &PipelineSpec,
    patch: &AutonomyPatch,
    policy: &AutonomyPolicy,
) -> Result<ReviewLevel, ArchonError> {
    if review_is_chosen(base) {
        return Ok(chosen_review(base, patch.review, policy.ceiling.review));
    }
    let review = review_level(base);
    let Some(asked) = patch.review.filter(|asked| *asked != review) else {
        return Ok(review);
    };
    // A shipping pipeline whose gated test stage fixes its level is not refused as the quick build.
    if base.builds_only() && review == ReviewLevel::None {
        return Err(ArchonError::Invalid(build_only_refusal(base.name(), asked)));
    }
    Err(ArchonError::Invalid(format!(
        "pipeline {:?} runs review={review} in its own stages, not review={asked}; name \
         one that takes a review level (`adaptive`, `swarm`) instead, or leave \
         `--review` / `review` out: this pipeline's review is fixed and cannot be set per item",
        base.name(),
    )))
}

/// Why `review=asked` cannot run on the build-only pipeline `name`.
pub(crate) fn build_only_refusal(name: &str, asked: ReviewLevel) -> String {
    format!(
        "pipeline {name:?} only builds and holds no review, so review={asked} cannot \
         apply; use `adaptive` for reviewed work (`--pipeline adaptive --review {asked}`), or \
         leave `--review` / `review` out (or set it to none) to build on {name:?}"
    )
}

/// What [`drop_unheld_review`] took from an item whose run only builds:
/// reviewer choices, and the review level it asked for when that went too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unheld {
    pub level: Option<ReviewLevel>,
}

/// An item queued before its run's shape (`run`, of the item's `base`) only
/// built: drop the reviewer choices nothing holds and a review level above
/// none, noting a level drop in the brief. `None` when nothing changed.
pub(crate) fn drop_unheld_review(
    (base, run): (&PipelineSpec, &PipelineSpec),
    item: &mut QueueItem,
    at: archon_core::Timestamp,
) -> Result<Option<Unheld>, ArchonError> {
    assert_eq!(base.name(), item.pipeline, "the item's own pipeline");
    assert_eq!(run.name(), base.name(), "a run keeps its snapshot's name");
    if !run.builds_only() {
        return Ok(None);
    }
    let keys = run.drop_unheld_reviewers(&mut item.model_plan, item.model_reasons.as_mut());
    // A build-only base whose gated stages fix a level keeps it.
    let fixed = base.builds_only() && review_level(base) != ReviewLevel::None;
    let asked = item.autonomy.review;
    if asked == ReviewLevel::None || fixed {
        return Ok(keys.then_some(Unheld { level: None }));
    }
    item.autonomy.review = ReviewLevel::None;
    item.amend_brief(
        &format!(
            "Archon: this item asked for review level {asked} on `{}`, which now only builds \
             and holds no review; its review level was dropped to none. Re-queue it on \
             `adaptive` for reviewed work.",
            base.name()
        ),
        at,
    )?;
    assert!(
        run.reviewers_key().is_none(),
        "a build-only run holds no reviewer choice"
    );
    Ok(Some(Unheld { level: Some(asked) }))
}

/// The patch over the defaults, with the review [`review_of`] gives. A
/// pipeline that does not ship takes no proposal, report or merge.
fn knobs(
    base: &PipelineSpec,
    patch: &AutonomyPatch,
    policy: &AutonomyPolicy,
) -> Result<Autonomy, ArchonError> {
    assert!(
        policy.default.excess(policy.ceiling).is_empty(),
        "an item that asks for nothing stays within the ceiling"
    );
    let review = review_of(base, patch, policy)?;
    if ships(base) {
        return Ok(Autonomy {
            review,
            ..patch.over(policy.default)
        });
    }
    refuse_shipping_only(base, patch)?;
    Ok(Autonomy {
        review,
        proposal: ProposalMode::Off,
        report: ReportMode::Off,
        merge: MergeMode::Manual,
        tools: patch.tools.unwrap_or(policy.default.tools),
    })
}

/// A pipeline that does not ship takes no proposal, report or merge.
fn refuse_shipping_only(base: &PipelineSpec, patch: &AutonomyPatch) -> Result<(), ArchonError> {
    let shipping_only = [
        patch
            .proposal
            .filter(|v| *v != ProposalMode::Off)
            .map(|_| "proposal"),
        patch
            .report
            .filter(|v| *v != ReportMode::Off)
            .map(|_| "report"),
        patch
            .merge
            .filter(|v| *v != MergeMode::Manual)
            .map(|_| "merge"),
    ];
    match shipping_only.into_iter().flatten().next() {
        Some(knob) if !ships(base) => Err(ArchonError::Invalid(format!(
            "{knob} applies only to pipelines that ship; {:?} ships nothing",
            base.name()
        ))),
        _ => Ok(()),
    }
}

/// `current` with `patch` over it, for an item that exists already: the
/// review level only where the pipeline's stage holds it.
pub(crate) fn revise(
    base: &PipelineSpec,
    current: Autonomy,
    patch: &AutonomyPatch,
    policy: &AutonomyPolicy,
) -> Result<Autonomy, ArchonError> {
    refuse_shipping_only(base, patch)?;
    let review = match patch.review {
        Some(_) => review_of(base, patch, policy)?,
        None => current.review,
    };
    let revised = Autonomy {
        review,
        ..patch.over(current)
    };
    // The design stage and the intent acceptance stage are added at enqueue.
    if (current.proposal == ProposalMode::Live) != (revised.proposal == ProposalMode::Live) {
        return Err(ArchonError::Invalid(
            "proposal live cannot be changed on an existing item; choose live when creating \
             the item"
                .into(),
        ));
    }
    assert!(
        ships(base)
            || (revised.proposal, revised.report, revised.merge)
                == (current.proposal, current.report, current.merge),
        "a pipeline that ships nothing keeps its shipping knobs"
    );
    Ok(revised)
}

/// Refuse the knobs `after` changed from `before` that sit above the
/// ceiling; a knob already above it (the ceiling was lowered) may stay.
pub(crate) fn check_raised(
    policy: &AutonomyPolicy,
    env: &RepoEnv,
    base: &PipelineSpec,
    before: Autonomy,
    after: Autonomy,
) -> Result<(), ArchonError> {
    let kept = before.narrowed(policy.ceiling);
    let changed = AutonomyPatch {
        review: (after.review != before.review).then_some(after.review),
        proposal: (after.proposal != before.proposal).then_some(after.proposal),
        report: (after.report != before.report).then_some(after.report),
        merge: (after.merge != before.merge).then_some(after.merge),
        tools: (after.tools != before.tools).then_some(after.tools),
    };
    check_ceiling(policy, env, base, changed.over(kept))
}

/// Refuse knobs above the ceiling. Only `tools` means anything for a
/// pipeline that does not ship.
pub(crate) fn check_ceiling(
    policy: &AutonomyPolicy,
    env: &RepoEnv,
    base: &PipelineSpec,
    autonomy: Autonomy,
) -> Result<(), ArchonError> {
    let shipping = ships(base);
    policy.check(autonomy, |knob| shipping || knob == "tools", &env.scope())
}

/// The item's pipeline as the catalog has it now, and with its knobs'
/// stages; errors when a knob no longer fits the pipeline.
pub(crate) fn item_specs(
    env: &RepoEnv,
    item: &QueueItem,
) -> Result<(PipelineSpec, PipelineSpec), ArchonError> {
    let base = env.catalog()?.get(&item.pipeline)?.clone();
    let spec = augment(&base, &item.autonomy)?;
    let spec = if item.autonomy.proposal == ProposalMode::Live
        || item.intent.is_some()
        || item
            .model_plan
            .0
            .contains_key(archon_pipeline::acceptance::STAGE)
    {
        archon_pipeline::acceptance::augment(&spec)?
    } else {
        spec
    };
    assert_eq!(
        base.name(),
        item.pipeline,
        "the catalog returns the named pipeline"
    );
    Ok((base, spec))
}

/// What a tier resolves against: Aether's catalog within the item's model
/// policy, on the provider the item's route picks, else the orchestrator's.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TierScope<'a> {
    pub catalog: &'a ModelCatalog,
    pub policy: &'a ModelPolicy,
    pub prefer: &'a str,
    /// Set while `[models] provider_weights` routes tier-only choices.
    pub route: Option<ProviderRoute<'a>>,
    /// `[models] effort_sizing`: an effort a request leaves out starts
    /// within the policy's cap, where the sizer then decides it.
    sized: bool,
}

impl<'a> TierScope<'a> {
    pub fn new(config: &'a Config, policy: &'a ModelPolicy, catalog: &'a ModelCatalog) -> Self {
        Self {
            catalog,
            policy,
            // The provider the orchestrator runs on: an alias may name another one.
            prefer: &catalog.canonical_alias(&config.orchestrator.model).provider,
            route: None,
            sized: config.models.effort_sizing(),
        }
    }

    /// The effort a request that names none starts `key` of `spec` at: the
    /// stage's default, within the policy's cap while the sizer decides it.
    /// With sizing off it is the default alone, refused over the cap (1.6.3).
    fn unnamed_effort(&self, spec: &PipelineSpec, key: &str) -> Option<Effort> {
        let default = spec.default_effort(key)?;
        let cap = self.policy.max_effort.filter(|_| self.sized);
        let effort = cap.map_or(default, |cap| default.min(cap));
        assert!(effort <= default, "a cap only lowers the default");
        assert!(self.sized || effort == default, "1.6.3 keeps the default");
        Some(effort)
    }

    /// This scope with tier-only choices routed by `route`, when there is one.
    pub fn routed(self, route: Option<ProviderRoute<'a>>) -> Self {
        Self { route, ..self }
    }

    /// `tier` on `provider` when given; else on the routed provider that
    /// meets `floor`, or the orchestrator's provider when weights are off.
    pub fn resolve(
        &self,
        (tier, floor): (Tier, Tier),
        provider: Option<&str>,
    ) -> Result<(ModelRef, TierChoice), ArchonError> {
        assert!(floor <= tier, "a floor never exceeds the tier asked for");
        let routed = match (provider, self.route) {
            (None, Some(route)) => Some(self.weighted_provider(tier, floor, route)?),
            _ => None,
        };
        let resolved = self.catalog.resolve_above(
            (tier, if routed.is_some() { floor } else { Tier::Fast }),
            provider,
            Some(routed.unwrap_or(self.prefer)),
            self.policy,
        )?;
        debug_assert!(
            routed.is_none_or(|p| resolved.0.provider == p && resolved.1.resolved >= floor),
            "a routed choice stays on its provider, at or above the floor"
        );
        Ok(resolved)
    }

    /// The weighted provider whose best allowed model reaches `floor`;
    /// refused when none does, so a weight of 0 or the floor is never bypassed.
    fn weighted_provider(
        &self,
        tier: Tier,
        floor: Tier,
        route: ProviderRoute<'a>,
    ) -> Result<&'a str, ArchonError> {
        if let Some(provider) = self
            .catalog
            .routed_provider((tier, floor), route, self.policy)
        {
            return Ok(provider);
        }
        let best = self.catalog.best_tiers(tier, self.policy);
        let offered: Vec<String> = best
            .iter()
            .map(|(p, t)| format!("{p}: {t} (weight {})", route.weights.weight(p)))
            .collect();
        debug_assert!(
            best.iter()
                .all(|(p, t)| *t < floor || route.weights.weight(p) == 0)
        );
        Err(ArchonError::Invalid(format!(
            "no provider with a positive weight in [models] provider_weights has an allowed \
             model at or above tier {floor} (asked for {tier}); best allowed per provider: {}",
            if offered.is_empty() {
                "none".into()
            } else {
                offered.join("; ")
            }
        )))
    }
}

/// The item a plan's tier-only choices are routed for, and the provider it
/// holds already, if any.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ItemRoute<'a> {
    pub id: &'a QueueItemId,
    pub held: Option<&'a str>,
}

impl<'a> ItemRoute<'a> {
    pub fn new(item: &'a QueueItem) -> Self {
        Self {
            id: &item.id,
            held: item.routed_provider.as_deref(),
        }
    }

    /// How a [`TierScope`] routes for this item under `weights`, if any,
    /// scaled by `quota` headroom when Aether reports it.
    pub fn by(
        self,
        weights: Option<&'a ProviderWeights>,
        quota: Option<&'a QuotaView>,
    ) -> Option<ProviderRoute<'a>> {
        Some(ProviderRoute {
            weights: weights?,
            key: self.id.as_str(),
            held: self.held,
            quota,
        })
    }
}

/// The provider `item` holds: the one it held while allowed and with quota,
/// else its pick by weight × headroom; without weights or catalog, it stands.
pub(crate) fn item_provider(
    (weights, quota): (Option<&ProviderWeights>, Option<&QuotaView>),
    catalog: &ModelCatalog,
    policy: &ModelPolicy,
    item: ItemRoute<'_>,
) -> Option<String> {
    let held = item.held.map(str::to_owned);
    let Some(route) = item.by(weights, quota) else {
        return held;
    };
    if catalog.is_empty() {
        return held;
    }
    let picked = catalog.item_provider(route, policy).map(str::to_owned);
    debug_assert!(
        picked
            .as_deref()
            .is_none_or(|p| catalog.models().iter().any(|m| m.model.provider == p)),
        "an item is routed to a provider of the catalog"
    );
    picked.or(held)
}

/// The first tier-only choice of `plan` whose every provider meeting its
/// floor in `spec` is out of quota; `None` while each has somewhere to run.
pub(crate) fn quota_hold(
    plan: &ModelPlan,
    spec: &PipelineSpec,
    (catalog, policy): (&ModelCatalog, &ModelPolicy),
    route: ProviderRoute<'_>,
) -> Option<QuotaHold> {
    assert!(route.quota.is_some(), "a quota hold needs a quota reading");
    let tiered = plan.0.iter().flat_map(|(key, choices)| {
        choices
            .iter()
            .filter_map(move |c| c.tier.as_ref().map(|tier| (key, tier)))
    });
    for (key, tier) in tiered.filter(|(_, tier)| tier.provider.is_none()) {
        let floor = spec.tier_floor(key, tier.requested);
        if let Routed::Exhausted { until } = catalog.route((tier.requested, floor), route, policy) {
            return Some(QuotaHold {
                stage: key.clone(),
                until,
            });
        }
    }
    None
}

/// A stage's choice when nothing names one, at the pipeline tier's effort
/// within the policy's cap: a model of the pipeline's tier (at most
/// `max_tier`); else the orchestrator's model; else one of the balanced
/// tier, or the policy's first. Pins above `max_tier` are skipped; an
/// untiered model (no catalog tier) still qualifies. `None` if none.
pub(crate) fn default_choice(
    config: &Config,
    scope: TierScope<'_>,
    max_tier: Tier,
    spec: &PipelineSpec,
) -> Option<ModelChoice> {
    let policy = scope.policy;
    let nudged = spec.file.nudges.tier;
    let suggested = match nudged {
        Some(Tier::Fast) => Effort::Low,
        Some(Tier::Balanced) | None => Effort::Medium,
        Some(Tier::Strong | Tier::Frontier) => Effort::High,
    };
    let effort = policy
        .max_effort
        .map_or(suggested, |cap| suggested.min(cap));
    let tiered = |tier: Tier| {
        let tier = tier.min(max_tier);
        let (model, tier) = scope.resolve((tier, tier), None).ok()?;
        Some(ModelChoice {
            model,
            effort,
            tier: Some(tier),
        })
    };
    let pinned = |model: &ModelRef| {
        let catalog = scope.catalog;
        let canonical = if catalog.not_ready_reason().is_some() {
            model.clone()
        } else {
            match catalog.check(model) {
                Ok(id) => id,
                result => {
                    tracing::info!(%model, ?result, "skipping catalog-ineligible model default");
                    return None;
                }
            }
        };
        let eligible = policy.permits_model(&canonical)
            && catalog.picks_unasked(&canonical, policy)
            && catalog
                .tier_of(&canonical)
                .is_none_or(|tier| tier <= max_tier);
        eligible.then(|| ModelChoice::pinned(canonical, effort))
    };
    let choice = nudged
        .and_then(tiered)
        .or_else(|| pinned(&config.orchestrator.model))
        .or_else(|| tiered(Tier::Balanced))
        .or_else(|| policy.allow.iter().flatten().find_map(pinned))
        .or_else(|| {
            scope
                .catalog
                .models()
                .iter()
                .find_map(|row| pinned(&row.model))
        })?;
    debug_assert!(
        policy.check(&choice).is_ok(),
        "a default is within the policy"
    );
    debug_assert!(
        scope
            .catalog
            .tier_of(&choice.model)
            .is_none_or(|t| t <= max_tier),
        "a default is within the tier ceiling"
    );
    Some(choice)
}

/// How a stage nothing names takes its effort from the choice it falls back
/// to: that choice's (1.6.3), or under the effort rubric the stage's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EffortFill {
    /// The choice's effort: the pipeline tier's, a kept choice's, or the first stage's.
    Nudged,
    /// The stage's own effort within `cap`, the model policy's.
    Sized { cap: Option<Effort> },
}

impl EffortFill {
    /// The fill `[models] effort_sizing` asks for, within `policy`'s cap.
    pub(crate) fn of(config: &Config, policy: &ModelPolicy) -> Self {
        match config.models.effort_sizing() {
            true => Self::Sized {
                cap: policy.max_effort,
            },
            false => Self::Nudged,
        }
    }

    /// `choice` as stage `stage`, which names none, runs it.
    fn for_stage(
        self,
        choice: &ModelChoice,
        stage: &archon_pipeline::spec::StageSpec,
    ) -> ModelChoice {
        let Self::Sized { cap } = self else {
            return choice.clone();
        };
        let effort = cap.map_or(stage.effort, |cap| stage.effort.min(cap));
        assert!(
            effort <= stage.effort,
            "a sized fill never thinks more than its stage asks"
        );
        assert!(
            cap.is_none_or(|cap| effort <= cap),
            "a sized fill stays within the cap"
        );
        ModelChoice {
            effort,
            ..choice.clone()
        }
    }
}

/// `plan` with each stage it leaves out that names a `tier` given the best
/// permitted model up to that tier (and `max_tier`), at the stage's effort
/// within the policy's cap. A stage whose tier resolves to nothing is left out.
pub(crate) fn fill_stage_tiers(
    scope: TierScope<'_>,
    max_tier: Tier,
    spec: &PipelineSpec,
    mut plan: ModelPlan,
) -> ModelPlan {
    let cap = scope.policy.max_effort;
    for stage in &spec.file.stages {
        let Some(tier) = stage.tier.map(|tier| tier.min(max_tier)) else {
            continue;
        };
        if plan.choices_for(&stage.id).is_some() {
            continue;
        }
        let floor = spec.tier_floor(&stage.id, tier);
        let Ok((model, tier)) = scope.resolve((tier, floor), None) else {
            continue;
        };
        assert!(
            tier.resolved <= max_tier,
            "a stage default is within the ceiling"
        );
        let effort = cap.map_or(stage.effort, |cap| stage.effort.min(cap));
        let choice = ModelChoice {
            model,
            effort,
            tier: Some(tier),
        };
        debug_assert!(
            scope.policy.check(&choice).is_ok(),
            "a default is within the policy"
        );
        plan.0.insert(stage.id.clone(), vec![choice]);
    }
    plan
}

/// `plan` with the stages it leaves out: first what was learned for `repo`
/// within `policy`, then the static choices of [`fill_static_stages`].
pub(crate) fn fill_plan(
    store: &Store,
    repo: Option<&RepoId>,
    (base, spec): (&PipelineSpec, &PipelineSpec),
    writer: &mut PlanWriter,
    (policy, max_tier): (&ModelPolicy, Tier),
    (fallback, fill): (Option<&ModelChoice>, EffortFill),
) -> Result<(), ArchonError> {
    let mut plan = writer.plan().clone();
    let sizing = matches!(fill, EffortFill::Sized { .. });
    let advice = learned::advice_policy(policy, sizing);
    let learned = learned::default_plan(store, repo, spec, &advice, max_tier)?;
    let learned = learned::held_to(learned, policy.max_effort);
    for (stage, choices) in learned.0 {
        // A default learned on an earlier version of the pipeline may name a stage it dropped.
        if spec.stage(&stage).is_none() || choices.is_empty() {
            tracing::debug!(stage = %stage, "a learned default does not fit the pipeline and is skipped");
            continue;
        }
        plan.0.entry(stage).or_insert(choices);
    }
    writer.filled(plan, (PlanSource::Learned, PlanSource::Learned));
    let fallen = fill_static_stages(base, spec, writer.plan().clone(), (fallback, fill))?;
    writer.filled(fallen, (PlanSource::Fallback, PlanSource::Fallback));
    Ok(())
}

/// `plan` completed without learning: `fallback` for the pipeline's own
/// stages, its first stage's first choice for those the knobs inserted, each
/// at the effort `fill` gives the stage.
pub(crate) fn fill_static_stages(
    base: &PipelineSpec,
    spec: &PipelineSpec,
    mut plan: ModelPlan,
    (fallback, fill): (Option<&ModelChoice>, EffortFill),
) -> Result<ModelPlan, ArchonError> {
    for stage in base
        .file
        .stages
        .iter()
        .filter(|s| spec.stage(&s.id).is_some())
    {
        if let (None, Some(choice)) = (plan.choices_for(&stage.id), fallback) {
            plan.0
                .insert(stage.id.clone(), vec![fill.for_stage(choice, stage)]);
        }
    }
    let Some(first) = base.file.stages.first() else {
        return Ok(plan);
    };
    let Some(choice) = plan.choices_for(&first.id).and_then(|c| c.first()).cloned() else {
        return Ok(plan);
    };
    for stage in &spec.file.stages {
        if base.stage(&stage.id).is_none() && plan.choices_for(&stage.id).is_none() {
            plan.0
                .insert(stage.id.clone(), vec![fill.for_stage(&choice, stage)]);
        }
    }
    Ok(plan)
}

/// A request's plan with each missing effort set to its stage's default and
/// each tier resolved in `tiers`. An effort above that default needs a
/// `reasons` entry for the stage.
pub(crate) fn resolve_plan(
    spec: &PipelineSpec,
    draft: ModelPlanDraft,
    reasons: Option<&ModelReasons>,
    tiers: TierScope<'_>,
) -> Result<ModelPlan, ArchonError> {
    let plan = resolve_tiers(spec, draft, tiers, None)?;
    check_plan_reasons(spec, &plan, reasons)?;
    Ok(plan)
}

/// [`resolve_plan`] without its effort check, for a caller that checks the
/// reasons itself. A slot whose model `carried` holds at the same place is
/// not checked against the catalog again.
pub(crate) fn resolve_tiers(
    spec: &PipelineSpec,
    draft: ModelPlanDraft,
    tiers: TierScope<'_>,
    carried: Option<&ModelPlan>,
) -> Result<ModelPlan, ArchonError> {
    let stages = draft.0.len();
    let mut plan = draft.resolve(
        |key| tiers.unnamed_effort(spec, key),
        |key, tier, provider| tiers.resolve((tier, spec.tier_floor(key, tier)), provider),
    )?;
    if tiers.catalog.not_ready_reason().is_none() {
        for (key, choices) in &mut plan.0 {
            let kept = carried.and_then(|plan| plan.choices_for(key));
            for (slot, choice) in choices.iter_mut().enumerate() {
                // An alias is judged as its canonical id, as the policy lists it.
                let canonical = tiers.catalog.canonical_alias(&choice.model).clone();
                let untouched = kept
                    .and_then(|kept| kept.get(slot))
                    .is_some_and(|old| tiers.catalog.canonical_alias(&old.model) == &canonical);
                choice.model = match untouched {
                    true => canonical,
                    false => tiers.catalog.check(&choice.model)?,
                };
            }
        }
    }
    assert_eq!(plan.0.len(), stages, "every drafted key is resolved");
    Ok(plan)
}

/// Each key of `plan` whose top effort is above its stage default has a
/// `reasons` entry.
pub(crate) fn check_plan_reasons(
    spec: &PipelineSpec,
    plan: &ModelPlan,
    reasons: Option<&ModelReasons>,
) -> Result<(), ArchonError> {
    for (key, choices) in &plan.0 {
        let top = choices.iter().map(|c| c.effort).max();
        if let (Some(top), Some(default)) = (top, spec.default_effort(key)) {
            check_effort_reason(key, top, default, reasons)?;
        }
    }
    Ok(())
}

/// Effort `effort` for plan key `key`, whose default is `default`, is
/// refused unless `reasons` says why when it is higher.
pub(crate) fn check_effort_reason(
    key: &str,
    effort: Effort,
    default: Effort,
    reasons: Option<&ModelReasons>,
) -> Result<(), ArchonError> {
    let reasoned = reasons
        .and_then(|reasons| reasons.get(key))
        .is_some_and(|reason| !reason.trim().is_empty());
    if effort <= default || reasoned {
        return Ok(());
    }
    Err(ArchonError::Invalid(format!(
        "effort {effort} for {key:?} is above its default {default}: add a model_reasons entry for \
         {key:?} saying why (a stronger tier at {default} often beats a weaker one at {effort}), \
         or use {default} or lower"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::autonomy::{ReviewLevel, ToolsMode};
    use archon_pipeline::Catalog;

    fn builtin(name: &str) -> PipelineSpec {
        Catalog::builtin().get(name).expect("built-in").clone()
    }

    fn policy() -> AutonomyPolicy {
        AutonomyPolicy::resolve(&Default::default(), None, None)
    }

    /// Tier-only choices prefer the provider the orchestrator runs on, which a
    /// catalog alias may name differently from its configured spelling.
    #[test]
    fn tiers_prefer_the_orchestrator_s_canonical_provider() {
        use archon_core::model_tier::CatalogModel;
        let canonical: archon_core::model::ModelRef = "claude-code/canonical".parse().unwrap();
        let mut catalog = ModelCatalog::new(vec![CatalogModel {
            model: canonical.clone(),
            tier: None,
            is_default: false,
        }]);
        catalog.add_alias("codex/opus".parse().unwrap(), canonical);
        let mut config = Config::default();
        config.orchestrator.model = "codex/opus".parse().unwrap();
        let policy = ModelPolicy::default();
        assert_eq!(
            TierScope::new(&config, &policy, &catalog).prefer,
            "claude-code"
        );
        let unlisted = ModelCatalog::new(Vec::new());
        assert_eq!(TierScope::new(&config, &policy, &unlisted).prefer, "codex");
    }

    #[test]
    fn the_pipeline_fixes_review_and_a_conflict_is_refused() {
        let strict = builtin("refactor");
        let chosen = knobs(&strict, &AutonomyPatch::default(), &policy()).unwrap();
        assert_eq!(chosen.review, ReviewLevel::Strict);
        let conflict = AutonomyPatch {
            review: Some(ReviewLevel::None),
            ..AutonomyPatch::default()
        };
        let err = knobs(&strict, &conflict, &policy())
            .unwrap_err()
            .to_string();
        assert!(err.contains("(`adaptive`, `swarm`)"), "{err}");
    }

    #[test]
    fn pipelines_that_do_not_ship_take_only_tools() {
        let ask = builtin("ask");
        let yolo = AutonomyPatch::parse_list("tools=yolo").unwrap();
        let chosen = knobs(&ask, &yolo, &policy()).unwrap();
        assert_eq!(chosen.tools, ToolsMode::Yolo);
        assert_eq!(chosen.merge, MergeMode::Manual);
        let merge = AutonomyPatch::parse_list("merge=auto").unwrap();
        let err = knobs(&ask, &merge, &policy()).unwrap_err().to_string();
        assert!(
            err.contains("merge applies only to pipelines that ship"),
            "{err}"
        );
    }

    #[test]
    fn inserted_stages_borrow_the_first_stage_choice() {
        let base = builtin("refactor");
        let knobs = Autonomy {
            proposal: ProposalMode::Lavish,
            report: ReportMode::WithPr,
            ..Autonomy::default()
        };
        let spec = augment(&base, &knobs).unwrap();
        let choice = archon_core::model::ModelChoice {
            model: "claude-code/claude-opus-5-5".parse().unwrap(),
            effort: archon_core::model::Effort::High,
            tier: None,
        };
        let mut plan = ModelPlan::default();
        for stage in &base.file.stages {
            plan.0.insert(stage.id.clone(), vec![choice.clone()]);
        }
        let store = Store::open_in_memory().unwrap();
        let policy = ModelPolicy::default();
        let mut writer = PlanWriter::new(&QueueItemId::new(), archon_core::now());
        writer.filled(plan.clone(), (PlanSource::Learned, PlanSource::Learned));
        let bounds = (&policy, Tier::Strong);
        let nudged = (None, EffortFill::Nudged);
        fill_plan(&store, None, (&base, &spec), &mut writer, bounds, nudged).unwrap();
        let filled = writer.finish(archon_core::plan_origin::Sizing::Off { policy_cap: None });
        assert_eq!(filled.choices_for("propose"), Some(&[choice.clone()][..]));
        assert_eq!(filled.choices_for("report"), Some(&[choice][..]));
        assert_eq!(filled.0.len(), plan.0.len() + 2);
    }

    /// Under the effort rubric a stage the knobs inserted borrows the first
    /// stage's model at its own effort, within the policy's cap.
    #[test]
    fn a_sized_inserted_stage_takes_its_own_effort() {
        let base = builtin("refactor");
        let knobs = Autonomy {
            proposal: ProposalMode::Lavish,
            report: ReportMode::WithPr,
            ..Autonomy::default()
        };
        let spec = augment(&base, &knobs).unwrap();
        let choice = archon_core::model::ModelChoice {
            model: "claude-code/claude-opus-5-5".parse().unwrap(),
            effort: Effort::XHigh,
            tier: None,
        };
        let mut plan = ModelPlan::default();
        for stage in &base.file.stages {
            plan.0.insert(stage.id.clone(), vec![choice.clone()]);
        }
        let inserted = |cap: Option<Effort>| {
            let fill = EffortFill::Sized { cap };
            let filled = fill_static_stages(&base, &spec, plan.clone(), (None, fill)).unwrap();
            ["propose", "report"].map(|id| {
                let held = &filled.choices_for(id).unwrap()[0];
                assert_eq!(held.model, choice.model, "the first stage's model");
                (held.effort, spec.stage(id).unwrap().effort)
            })
        };
        for (effort, own) in inserted(None) {
            assert_eq!(effort, own, "its own effort, not the first stage's");
            assert!(effort < Effort::XHigh);
        }
        for (effort, own) in inserted(Some(Effort::Low)) {
            assert_eq!(effort, own.min(Effort::Low), "within the cap");
        }
    }

    /// An enqueue may leave the whole plan out: every stage gets the default.
    #[test]
    fn stages_an_enqueue_leaves_out_get_the_default_choice() {
        let base = builtin("refactor");
        let knobs = Autonomy {
            report: ReportMode::WithPr,
            ..Autonomy::default()
        };
        let spec = augment(&base, &knobs).unwrap();
        let mut config = Config::default();
        config.models.effort_sizing = Some(false);
        let (open, none) = (ModelPolicy::default(), ModelCatalog::default());
        let tiers = TierScope::new(&config, &open, &none);
        let default = default_choice(&config, tiers, Tier::Strong, &spec).unwrap();
        assert_eq!(default.model, config.orchestrator.model);
        let named = archon_core::model::ModelChoice {
            model: "codex/gpt-5.5".parse().unwrap(),
            effort: Effort::High,
            tier: None,
        };
        let mut plan = ModelPlan::default();
        plan.0.insert("review".into(), vec![named.clone()]);
        let store = Store::open_in_memory().unwrap();
        let policy = ModelPolicy::default();
        let id = QueueItemId::new();
        let mut writer = PlanWriter::new(&id, archon_core::now());
        writer.filled(plan, (PlanSource::Learned, PlanSource::Learned));
        let bounds = (&policy, Tier::Strong);
        fill_plan(
            &store,
            None,
            (&base, &spec),
            &mut writer,
            bounds,
            (Some(&default), EffortFill::of(&config, &policy)),
        )
        .unwrap();
        let filled = writer.finish(archon_core::plan_origin::Sizing::Off { policy_cap: None });
        let origin = filled.origin(&id, "verify", 0);
        assert_eq!(origin.effort.source, PlanSource::Fallback, "{origin:?}");
        assert_eq!(filled.choices_for("review"), Some(&[named][..]), "kept");
        for stage in ["baseline", "refactor", "verify", "report"] {
            assert_eq!(filled.choices_for(stage), Some(&[default.clone()][..]));
        }
        assert_eq!(filled.0.len(), spec.file.stages.len());
    }

    /// Under the effort rubric a stage nothing names keeps the fallback's
    /// model at its own effort, within the policy's cap; off, the tier's.
    #[test]
    fn a_sized_fallback_takes_each_stage_s_effort() {
        let none = ModelCatalog::default();
        let filled = |sizing: bool, policy: &ModelPolicy, pipeline: &str| {
            let spec = builtin(pipeline);
            let mut config = Config::default();
            config.models.effort_sizing = Some(sizing);
            let tiers = TierScope::new(&config, policy, &none);
            let choice = default_choice(&config, tiers, Tier::Strong, &spec).unwrap();
            let fill = EffortFill::of(&config, policy);
            let plan =
                fill_static_stages(&spec, &spec, ModelPlan::default(), (Some(&choice), fill));
            let plan = plan.unwrap();
            let effort = |stage: &str| plan.choices_for(stage).unwrap()[0].effort;
            let models = plan.0.values().map(|c| c[0].model.clone());
            assert!(models.into_iter().all(|m| m == choice.model), "one model");
            spec.file
                .stages
                .iter()
                .map(|s| effort(&s.id))
                .collect::<Vec<_>>()
        };
        let open = ModelPolicy::default();
        use Effort::{High, Low, Medium};
        assert_eq!(filled(true, &open, "refactor"), [High, High, High, Medium]);
        assert_eq!(filled(false, &open, "refactor"), [Medium; 4], "the tier's");
        assert_eq!(filled(true, &open, "code-audit"), [Medium, High, Medium]);
        assert_eq!(filled(false, &open, "code-audit"), [High; 3], "the tier's");
        let capped = ModelPolicy::from_lists(&[], &[], Some(Low));
        assert_eq!(filled(true, &capped, "refactor"), [Low; 4], "the cap");
    }

    #[test]
    fn the_default_choice_follows_the_policy_and_the_pipeline_s_tier() {
        let config = Config::default();
        let own = config.orchestrator.model.clone();
        let other: archon_core::model::ModelRef = "codex/gpt-5.5".parse().unwrap();
        let direct = builtin("direct");
        let strict = builtin("performance");
        let none = ModelCatalog::default();
        let pick = |policy: &ModelPolicy, spec| {
            default_choice(
                &config,
                TierScope::new(&config, policy, &none),
                Tier::Strong,
                spec,
            )
        };
        let open = ModelPolicy::default();
        let effort = |spec| pick(&open, spec).unwrap().effort;
        assert!(
            effort(&direct) < effort(&strict),
            "a fast pipeline thinks less"
        );
        let capped = ModelPolicy::from_lists(&[], &[], Some(Effort::Low));
        let low = pick(&capped, &strict).unwrap();
        assert_eq!(low.effort, Effort::Low, "never above the policy's cap");
        let elsewhere = ModelPolicy::from_lists(std::slice::from_ref(&other), &[], None);
        let picked = pick(&elsewhere, &strict).unwrap();
        assert_eq!(
            picked.model, other,
            "the orchestrator's model is not allowed"
        );
        let nothing = ModelPolicy::from_lists(&[], &[own], None);
        assert_eq!(pick(&nothing, &strict), None);
    }

    fn tiered_catalog() -> ModelCatalog {
        use archon_core::model_tier::CatalogModel;
        let entry = |model: &str, tier| CatalogModel {
            model: model.parse().unwrap(),
            tier: Some(tier),
            is_default: false,
        };
        ModelCatalog::new(vec![
            entry("claude-code/one-fast", Tier::Fast),
            entry("claude-code/one-balanced", Tier::Balanced),
            entry("claude-code/one-strong", Tier::Strong),
            entry("claude-code/one-frontier", Tier::Frontier),
            entry("codex/two-strong", Tier::Strong),
        ])
    }

    #[test]
    fn a_default_never_pins_an_unnamed_antigravity_model() {
        use archon_core::model_tier::CatalogModel;
        let entry = |model: &str| CatalogModel {
            model: model.parse().unwrap(),
            tier: None,
            is_default: false,
        };
        let catalog = ModelCatalog::new(vec![
            entry("antigravity/gemini-3.8-flash"),
            entry("antigravity/gemini-4-neon"),
        ]);
        let spec = builtin("performance");
        let open = ModelPolicy::default();
        let mut config = Config::default();
        for orchestrator in ["claude-code/unlisted", "antigravity/gemini-4-neon"] {
            config.orchestrator.model = orchestrator.parse().unwrap();
            let tiers = TierScope::new(&config, &open, &catalog);
            let choice = default_choice(&config, tiers, Tier::Strong, &spec);
            assert_eq!(choice, None, "{orchestrator}: nothing opted in");
        }
        let flash: ModelRef = "antigravity/gemini-3.8-flash".parse().unwrap();
        let named = ModelPolicy::from_lists(std::slice::from_ref(&flash), &[], None);
        let tiers = TierScope::new(&config, &named, &catalog);
        let choice = default_choice(&config, tiers, Tier::Strong, &spec).unwrap();
        assert_eq!(choice.model, flash, "the allowlist opts it in");
    }

    /// The pipeline's tier picks a model of that tier, never above the
    /// default ceiling; frontier only when the operator raises it.
    #[test]
    fn the_nudged_tier_selects_a_model_of_that_tier_within_the_ceiling() {
        let mut config = Config::default();
        config.orchestrator.model = "claude-code/own".parse().unwrap();
        let catalog = tiered_catalog();
        let open = ModelPolicy::default();
        let tiers = TierScope::new(&config, &open, &catalog);
        let mut spec = builtin("performance");
        let strong = default_choice(&config, tiers, Tier::Strong, &spec).unwrap();
        assert_eq!(strong.model.to_string(), "claude-code/one-strong");
        assert_eq!(strong.tier.as_ref().unwrap().requested, Tier::Strong);
        spec.file.nudges.tier = Some(Tier::Frontier);
        let capped = default_choice(&config, tiers, Tier::Strong, &spec).unwrap();
        assert_eq!(
            capped.model.to_string(),
            "claude-code/one-strong",
            "never frontier on its own"
        );
        let raised = default_choice(&config, tiers, Tier::Frontier, &spec).unwrap();
        assert_eq!(raised.model.to_string(), "claude-code/one-frontier");
        let balanced = default_choice(&config, tiers, Tier::Strong, &builtin("direct")).unwrap();
        assert_eq!(balanced.model.to_string(), "claude-code/one-balanced");
        spec.file.nudges.tier = None;
        let fallback = default_choice(&config, tiers, Tier::Strong, &spec).unwrap();
        assert_eq!(fallback.model.to_string(), "claude-code/one-balanced");
        assert_ne!(
            fallback.model, config.orchestrator.model,
            "unlisted default"
        );
    }

    /// A swarm's planner and integrator default strong and its workers fast,
    /// each falling back to the best permitted model below its tier.
    #[test]
    fn a_stage_tier_picks_that_stage_s_default_within_policy() {
        let mut config = Config::default();
        config.orchestrator.model = "claude-code/own".parse().unwrap();
        let catalog = tiered_catalog();
        let open = ModelPolicy::default();
        let spec = builtin("swarm");
        let tiers = TierScope::new(&config, &open, &catalog);
        let pinned = ModelChoice::pinned("codex/two-strong".parse().unwrap(), Effort::High);
        let mut plan = ModelPlan::default();
        plan.0.insert("integrate".into(), vec![pinned.clone()]);
        let filled = fill_stage_tiers(tiers, Tier::Strong, &spec, plan);
        let model = |stage: &str| filled.choices_for(stage).unwrap()[0].model.to_string();
        assert_eq!(model("plan"), "claude-code/one-strong");
        assert_eq!(model("build"), "claude-code/one-fast");
        assert_eq!(filled.choices_for("integrate"), Some(&[pinned][..]), "kept");
        let worker = &filled.choices_for("build").unwrap()[0];
        assert_eq!(worker.effort, spec.stage("build").unwrap().effort);

        let no_fast =
            ModelPolicy::from_lists(&[], &["claude-code/one-fast".parse().unwrap()], None);
        let tiers = TierScope::new(&config, &no_fast, &catalog);
        let filled = fill_stage_tiers(tiers, Tier::Balanced, &spec, ModelPlan::default());
        let model = |stage: &str| filled.choices_for(stage).map(|c| c[0].model.to_string());
        assert_eq!(
            model("plan").as_deref(),
            Some("claude-code/one-balanced"),
            "the ceiling"
        );
        assert_eq!(
            model("build"),
            None,
            "no fast model: the pipeline default fills it"
        );
    }

    /// A pinned fallback keeps the model named: a superseded but listed
    /// orchestrator pin stays the default, whether or not its successor serves.
    #[test]
    fn a_superseded_pin_is_still_a_default() {
        let mut config = Config::default();
        config.orchestrator.model = "codex/old".parse().unwrap();
        let entry = |model: &str| archon_core::model_tier::CatalogModel {
            model: model.parse().unwrap(),
            tier: Some(Tier::Strong),
            is_default: false,
        };
        let mut catalog = ModelCatalog::new(vec![entry("codex/old"), entry("codex/new")]);
        catalog.add_superseded("codex/old".parse().unwrap(), "codex/new".parse().unwrap());
        let policy = ModelPolicy::from_lists(&["codex/old".parse().unwrap()], &[], None);
        let tiers = TierScope::new(&config, &policy, &catalog);
        let choice = default_choice(&config, tiers, Tier::Strong, &builtin("direct")).unwrap();
        assert_eq!(choice.model.to_string(), "codex/old");
        let open = ModelPolicy::default();
        let tiers = TierScope::new(&config, &open, &catalog);
        let choice = default_choice(&config, tiers, Tier::Strong, &builtin("direct")).unwrap();
        assert_eq!(
            choice.model.to_string(),
            "codex/old",
            "a pin keeps the model named"
        );
    }

    /// The pinned fallbacks keep to the ceiling too: an orchestrator or
    /// allowlisted model the catalog places above it is skipped.
    #[test]
    fn a_pinned_fallback_above_the_ceiling_is_not_a_default() {
        use archon_core::model_tier::CatalogModel;
        let mut config = Config::default();
        config.orchestrator.model = "p/top".parse().unwrap();
        let entry = |model: &str, tier| CatalogModel {
            model: model.parse().unwrap(),
            tier: Some(tier),
            is_default: false,
        };
        let only_frontier = ModelCatalog::new(vec![entry("p/top", Tier::Frontier)]);
        let open = ModelPolicy::default();
        let spec = builtin("direct");
        let tiers = TierScope::new(&config, &open, &only_frontier);
        assert_eq!(default_choice(&config, tiers, Tier::Strong, &spec), None);
        let raised = default_choice(&config, tiers, Tier::Frontier, &spec).unwrap();
        assert_eq!(raised.model.to_string(), "p/top", "the operator raised it");

        let strong = ModelCatalog::new(vec![
            entry("p/top", Tier::Strong),
            CatalogModel {
                model: "q/untiered".parse().unwrap(),
                tier: None,
                is_default: false,
            },
        ]);
        let allowed: Vec<ModelRef> = vec!["p/top".parse().unwrap(), "q/untiered".parse().unwrap()];
        let listed = ModelPolicy::from_lists(&allowed, &[], None);
        let tiers = TierScope::new(&config, &listed, &strong);
        let lowered = default_choice(&config, tiers, Tier::Balanced, &spec).unwrap();
        assert_eq!(
            (lowered.model.to_string(), lowered.tier),
            ("q/untiered".to_owned(), None),
            "a repository-lowered ceiling skips the strong pins"
        );
    }

    #[test]
    fn a_tiered_plan_entry_resolves_and_a_pin_is_kept() {
        let config = Config::default();
        let catalog = tiered_catalog();
        let open = ModelPolicy::default();
        let tiers = TierScope::new(&config, &open, &catalog);
        let spec = builtin("direct");
        let draft: ModelPlanDraft = serde_json::from_value(serde_json::json!({
            "implement": [{"tier": "frontier", "provider": "codex", "effort": "low"}],
        }))
        .unwrap();
        let plan = resolve_plan(&spec, draft, None, tiers).unwrap();
        let choice = &plan.choices_for("implement").unwrap()[0];
        assert_eq!(choice.model.to_string(), "codex/two-strong");
        assert!(choice.tier.as_ref().unwrap().fell_back(), "{choice:?}");
        let draft: ModelPlanDraft = serde_json::from_value(serde_json::json!({
            "implement": [{"tier": "fast", "provider": "codex"}],
        }))
        .unwrap();
        let error = resolve_plan(&spec, draft, None, tiers)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "available tiers: claude-code: fast, balanced, strong, frontier; codex: strong"
            ),
            "{error}"
        );
    }

    /// The review level is the item's on a pipeline whose stage holds it.
    #[test]
    fn a_pipeline_that_holds_its_review_takes_the_level_an_item_asks_for() {
        let spec = builtin("adaptive");
        for level in [
            ReviewLevel::None,
            ReviewLevel::Standard,
            ReviewLevel::Strict,
        ] {
            let chosen = knobs(&spec, &asked(level), &policy()).unwrap();
            assert_eq!(chosen.review, level, "adaptive at {level}");
        }
        let own = |name| knobs(&builtin(name), &AutonomyPatch::default(), &policy()).unwrap();
        assert_eq!(own("adaptive").review, ReviewLevel::Standard);
        let mut reviewed = policy();
        reviewed.ceiling.review = ReviewLevel::Strict;
        reviewed.default.review = ReviewLevel::Strict;
        let raised = knobs(&spec, &AutonomyPatch::default(), &reviewed).unwrap();
        assert_eq!(raised.review, ReviewLevel::Strict, "raised to the ceiling");
    }

    fn asked(level: ReviewLevel) -> AutonomyPatch {
        AutonomyPatch {
            review: Some(level),
            ..AutonomyPatch::default()
        }
    }

    /// `direct`, the quick build, runs at none whatever the default or the
    /// ceiling says, and refuses a level above none, naming `adaptive`.
    #[test]
    fn the_quick_build_takes_no_review_level() {
        let direct = builtin("direct");
        assert!(direct.builds_only());
        let mut reviewed = policy();
        reviewed.default.review = ReviewLevel::Strict;
        reviewed.ceiling.review = ReviewLevel::Standard;
        for policy in [policy(), reviewed] {
            let own = knobs(&direct, &AutonomyPatch::default(), &policy).unwrap();
            assert_eq!(own.review, ReviewLevel::None, "no default applies");
            let none = knobs(&direct, &asked(ReviewLevel::None), &policy).unwrap();
            assert_eq!(none.review, ReviewLevel::None);
        }
        for level in [ReviewLevel::Standard, ReviewLevel::Strict] {
            let err = knobs(&direct, &asked(level), &policy())
                .unwrap_err()
                .to_string();
            assert!(err.contains("only builds and holds no review"), "{err}");
            assert!(
                err.contains(&format!("--pipeline adaptive --review {level}")),
                "{err}"
            );
            let current = Autonomy::default();
            let err = revise(&direct, current, &asked(level), &policy()).unwrap_err();
            assert!(err.to_string().contains("use `adaptive`"), "{err}");
        }
    }

    /// An enqueue naming no pipeline builds on `direct` unless it asks for a
    /// review, which only `adaptive` runs.
    #[test]
    fn an_unnamed_pipeline_is_the_quick_build_unless_review_is_asked() {
        assert_eq!(
            unnamed_pipeline(&AutonomyPatch::default()),
            DEFAULT_PIPELINE
        );
        assert_eq!(unnamed_pipeline(&asked(ReviewLevel::None)), "direct");
        for level in [ReviewLevel::Standard, ReviewLevel::Strict] {
            assert_eq!(unnamed_pipeline(&asked(level)), REVIEWED_PIPELINE);
        }
        assert_eq!(REVIEWED_PIPELINE, "adaptive");
    }

    fn queued_on(pipeline: &str, review: ReviewLevel) -> QueueItem {
        let at = archon_core::now();
        QueueItem {
            intent: None,
            onto: None,
            id: QueueItemId::new(),
            repo: None,
            pipeline: pipeline.into(),
            title: "Add a button".into(),
            brief: "brief".into(),
            priority: archon_core::queue::Priority::Normal,
            dependencies: vec![],
            tags: vec![],
            model_plan: Default::default(),
            model_reasons: None,
            budget_usd: None,
            autonomy: Autonomy {
                review,
                ..Autonomy::default()
            },
            origin: None,
            stage_timeouts: Default::default(),
            deadline: None,
            supersedes: None,
            fresh_retries: 0,
            routed_provider: None,
            provider_switch: None,
            initiative: None,
            risk: None,
            state: archon_core::queue::QueueState::Queued,
            created_at: at,
            updated_at: at,
        }
    }

    /// A `direct` item queued with a review before direct became the quick
    /// build runs at none, without its reviewer choices, saying so in its
    /// brief; any other item is left as it is.
    #[test]
    fn a_legacy_direct_item_drops_its_review_and_says_so() {
        let direct = builtin("direct");
        let mut item = queued_on("direct", ReviewLevel::Strict);
        let reviewer = ModelChoice::pinned("a/reviewer".parse().unwrap(), Effort::Low);
        let lead = ModelChoice::pinned("a/lead".parse().unwrap(), Effort::Medium);
        let plan = &mut item.model_plan.legacy_mut().0;
        plan.insert("implement".into(), vec![lead]);
        plan.insert("implement.review".into(), vec![reviewer]);
        item.model_reasons = Some([("implement.review".into(), "a careful one".into())].into());
        let pair = (&direct, &direct);
        let dropped = drop_unheld_review(pair, &mut item, archon_core::now()).unwrap();
        let strict = Some(ReviewLevel::Strict);
        assert_eq!(dropped, Some(Unheld { level: strict }));
        assert_eq!(item.autonomy.review, ReviewLevel::None);
        assert!(!item.model_plan.0.contains_key("implement.review"));
        assert!(
            item.model_plan.0.contains_key("implement"),
            "the lead's choice stays"
        );
        assert!(item.model_reasons.as_ref().unwrap().is_empty());
        assert!(
            item.brief.contains("review level strict on `direct`"),
            "{}",
            item.brief
        );
        assert!(direct.check_plan_keys(&item.model_plan).is_ok());
        let again = drop_unheld_review(pair, &mut item, archon_core::now()).unwrap();
        assert_eq!(again, None, "dropped once");

        let adaptive = builtin("adaptive");
        let mut reviewed = queued_on("adaptive", ReviewLevel::Standard);
        let pair = (&adaptive, &adaptive);
        let kept = drop_unheld_review(pair, &mut reviewed, archon_core::now()).unwrap();
        assert_eq!(kept, None);
        assert_eq!(reviewed.autonomy.review, ReviewLevel::Standard);
    }

    /// An item already at none still loses the reviewer choices and reasons
    /// nothing holds, and its brief says nothing about a level.
    #[test]
    fn a_direct_item_at_none_still_drops_unheld_reviewer_choices() {
        let direct = builtin("direct");
        let mut item = queued_on("direct", ReviewLevel::None);
        let reviewer = ModelChoice::pinned("a/reviewer".parse().unwrap(), Effort::Low);
        let plan = &mut item.model_plan.legacy_mut().0;
        plan.insert("implement.review".into(), vec![reviewer]);
        let reasons = [
            ("implement.review".into(), "kept".into()),
            ("x.review".into(), "orphan".into()),
        ];
        item.model_reasons = Some(reasons.into());
        let brief = item.brief.clone();
        let pair = (&direct, &direct);
        let dropped = drop_unheld_review(pair, &mut item, archon_core::now()).unwrap();
        assert_eq!(dropped, Some(Unheld { level: None }));
        assert_eq!(item.autonomy.review, ReviewLevel::None);
        assert!(item.model_plan.0.is_empty(), "{:?}", item.model_plan.0);
        assert!(
            item.model_reasons.as_ref().unwrap().is_empty(),
            "an orphan reason goes too"
        );
        assert_eq!(item.brief, brief, "no level was dropped");
    }
}
