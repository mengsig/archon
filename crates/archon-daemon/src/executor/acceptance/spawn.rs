use std::collections::BTreeSet;

use crate::context::DaemonContext;
use crate::resolve::RepoEnv;
use archon_core::autonomy::ProposalMode;
use archon_core::catalog::StageKind;
use archon_core::delegation::WorkerPolicy;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::intent::{ApprovedIntent, IntentBinding, IntentSource, ReferenceImage};
use archon_core::model::ModelRef;
use archon_core::model_tier::ModelCatalog;
use archon_core::plan_origin::{Authority, PlanSource};
use archon_core::ports::SpawnRequest;
use archon_core::queue::QueueItem;
use archon_core::reference::{Reference, ReferenceKind};
use archon_core::run::{PipelineRun, StageRun, StageState};
use archon_pipeline::child_brief::CHILD_PREAMBLE_LIMIT;
use archon_pipeline::{SpawnPlan, acceptance::STAGE};
use archon_queue::Store;

pub(in crate::executor) fn section(
    store: &Store,
    run: &PipelineRun,
    item: &QueueItem,
) -> Result<String, ArchonError> {
    let Some(record) = super::intent(store, item)? else {
        return Ok(String::new());
    };
    let binding = item.intent.as_deref().expect("intent found");
    let record = materialize(&run.workspace, scope_to_binding(record, binding)?)?;
    let ledger = ledger_text(item, run, &record)?;
    let mut text = format!(
        "\n## Approved intent (binding acceptance)\n\nBinding: {}\nLedger: {}\nReference images (open every image): {}\n",
        serde_json::to_string(binding)?,
        ledger,
        serde_json::to_string_pretty(&record.images)?
    );
    text.push_str(&format!(
        "\nApproved artifacts: {}\n",
        serde_json::to_string_pretty(&record.artifacts)?
    ));
    text.push_str(RULES);
    if let Some(raw) = store.kv_get(&format!("intent_build:{}", run.id))? {
        text.push_str(&format!("\nBuild evidence on record:\n{raw}\n"));
    }
    text.push_str(&super::deviations::section(store, run)?);
    assert!(!record.requirements.is_empty());
    assert!(text.contains(&ledger));
    Ok(text)
}

fn ledger_text(
    item: &QueueItem,
    run: &PipelineRun,
    record: &ApprovedIntent,
) -> Result<String, ArchonError> {
    assert_eq!(run.item, item.id);
    let text = serde_json::to_string_pretty(&record.requirements)?;
    assert!(record.requirements.iter().all(|r| text.contains(&r.id)));
    if text.len() <= CHILD_PREAMBLE_LIMIT {
        return Ok(text);
    }
    let path = crate::executor::child_brief::write_attachment(
        &run.workspace,
        item.id.as_str(),
        item.scope.version(),
        "approved-ledger",
        &text,
    )?;
    Ok(format!("Read the complete selected ledger in {path}."))
}

/// Whether `stage_id` is the acceptance stage of a run no stage recorded build
/// evidence for, as in a validation-only pipeline: it reports the results itself.
pub(in crate::executor) fn observes_requirements(
    store: &Store,
    run: &PipelineRun,
    stage_id: &str,
) -> Result<bool, ArchonError> {
    if stage_id != STAGE {
        return Ok(false);
    }
    let evidence = store.kv_get(&format!("intent_build:{}", run.id))?;
    Ok(evidence.is_none())
}

/// Attach the approved references to a stage's request and, to the stage that
/// reports the requirement results (`reports`), the exact shape it owes.
pub(in crate::executor) fn attach(
    store: &Store,
    item: &QueueItem,
    request: &mut SpawnRequest,
    (supports, reports): (bool, bool),
) -> Result<(), ArchonError> {
    let Some(record) = super::intent(store, item)? else {
        return Ok(());
    };
    let binding = item.intent.as_deref().expect("intent found");
    let record = scope_to_binding(record, binding)?;
    if reports {
        let images =
            (item.autonomy.proposal == ProposalMode::Live).then_some(record.images.as_slice());
        let owed = results_owed(&record.selected_requirements(binding)?, images)?;
        request.instructions.push_str(&owed);
    }
    let record = materialize(&request.workspace, record)?;
    if !supports {
        request
            .instructions
            .push_str("\nAether lacks references support: images are listed by path above. ");
        request.instructions.push_str(PATH_REFERENCES);
        return Ok(());
    }
    attach_references(&record, request)?;
    assert!(request.references.iter().all(|r| r.path.is_file()));
    assert!(request.references.iter().all(|r| r.label.is_some()));
    Ok(())
}

fn scope_to_binding(
    mut record: ApprovedIntent,
    binding: &IntentBinding,
) -> Result<ApprovedIntent, ArchonError> {
    let selected = record.selected_requirements(binding)?;
    if selected.len() == record.requirements.len() {
        return Ok(record);
    }
    let requirements: Vec<_> = selected.into_iter().cloned().collect();
    let images: BTreeSet<_> = requirements.iter().flat_map(|r| &r.images).collect();
    record.images.retain(|image| images.contains(&image.id));
    assert_eq!(record.images.len(), images.len());
    assert_eq!(requirements.len(), binding.requirements.len());
    record.requirements = requirements;
    // Ledger-wide artifacts have no requirement association in a split binding.
    record.artifacts.clear();
    Ok(record)
}

// Aether v1.4.0 aether-core/src/reference.rs: MAX_REFERENCES and MAX_REFERENCE_IMAGES.
const MAX_REFERENCES: usize = 16;
const MAX_REFERENCE_IMAGES: usize = 8;
const PATH_REFERENCES: &str = "Open them, and explicitly pass these paths and the unchanged ledger to every worker and reviewer.\n";

fn attach_references(
    record: &ApprovedIntent,
    request: &mut SpawnRequest,
) -> Result<(), ArchonError> {
    let files = record
        .artifacts
        .len()
        .min(MAX_REFERENCES.saturating_sub(request.references.len()));
    request
        .references
        .extend(record.artifacts[..files].iter().map(|artifact| Reference {
            path: artifact.path.clone(),
            kind: ReferenceKind::File,
            label: Some("Approved artifact".into()),
        }));
    let existing_images = request
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Image)
        .count();
    let images = record
        .images
        .len()
        .min(MAX_REFERENCES.saturating_sub(request.references.len()))
        .min(MAX_REFERENCE_IMAGES.saturating_sub(existing_images));
    request
        .references
        .extend(record.images.iter().take(images).map(|image| Reference {
            path: image.path.clone(),
            kind: ReferenceKind::Image,
            label: Some(image.id.clone()),
        }));
    if files < record.artifacts.len() || images < record.images.len() {
        request.instructions.push_str(&format!(
            "\nAether reference limits reached: remaining approved artifacts and images are listed by path below. {}\nApproved artifacts (path only): {}\nReference images (path only): {}\n",
            PATH_REFERENCES,
            serde_json::to_string_pretty(&record.artifacts[files..])?,
            serde_json::to_string_pretty(&record.images[images..])?,
        ));
    }
    assert!(request.references.len() <= MAX_REFERENCES);
    assert!(existing_images + images <= MAX_REFERENCE_IMAGES);
    Ok(())
}

/// Place the acceptance stage of `plans` on the model that judges the ledger.
/// A model the item's plan pins for it (named by the operator or the
/// orchestrator) judges as given while policy permits it, the catalog lists it
/// and it can see the images; unless `[review] independent_acceptance` holds,
/// sharing a builder's model or vendor only labels the record. Without a pin:
/// independent of every builder where one is permitted and connected, else,
/// unless that knob holds, the strongest one, labelled. Either way a judge
/// whose provider is out of quota is skipped. A `woken` judge the catalog and
/// policy still accept keeps judging. `failed` is the attempt being replaced,
/// not yet stored.
pub(in crate::executor) fn select_model(
    ctx: &DaemonContext,
    store: &mut Store,
    item: &QueueItem,
    run: &PipelineRun,
    plans: &mut [SpawnPlan],
    (woken, failed): (Option<&ModelRef>, Option<&StageRun>),
) -> Result<(), ArchonError> {
    let Some(first) = plans.iter().find(|p| p.stage_id == STAGE) else {
        return Ok(());
    };
    let live = item.autonomy.proposal == ProposalMode::Live;
    let pin = live.then(|| pinned(item, first)).flatten();
    super::records::invalidate(store, &item.id)?;
    let visual = super::intent(store, item)?.is_some_and(|r| !r.images.is_empty());
    let mut stages = store.stage_runs(&run.id)?;
    if let Some(failed) = failed.filter(|_| live) {
        stages.retain(|s| s.id != failed.id);
        stages.push(failed.clone());
    }
    let builders = builder_models(store, &stages)?;
    let repo = item
        .repo
        .as_ref()
        .map(|id| store.repo(&crate::resolve::repo_ref(id)))
        .transpose()?;
    let policy = RepoEnv::new(repo)?.resolved_policy(ctx);
    let vision = vision_models(store)?;
    let catalog = store.model_catalog();
    let pin_id = pin.as_ref().and_then(|m| catalog.check(m).ok());
    let judges = |m: &ModelRef| {
        may_judge(&catalog, &policy, pin_id.as_ref(), m) && (!visual || vision.contains(m))
    };
    let permitted = judge_pool(&catalog, judges, &builders);
    let strict = ctx.config.review.independent_acceptance;
    let model = if live {
        let quota = Quota::of(crate::quota::standing(ctx), &stages);
        live_judge(
            &catalog,
            &permitted,
            &builders,
            (visual, strict),
            (&quota, woken, pin.as_ref()),
        )?
    } else {
        let still_judges = |judge: &&ModelRef| {
            catalog.check(judge).is_ok_and(|listed| listed == **judge) && judges(judge)
        };
        match woken.filter(still_judges) {
            Some(judge) => judge.clone(),
            None => judge_model(&permitted, &builders, visual, strict)?,
        }
    };
    assert!(!visual || vision.contains(&model));
    assert!(policy.permits_model(&model));
    set_judge(plans, &model, policy.max_effort);
    Ok(())
}

/// Whether `model` may judge under `policy`: an opt-in provider's model
/// only when the policy names it or the item's plan pins it (`pin`).
fn may_judge(
    catalog: &archon_core::model_tier::ModelCatalog,
    policy: &archon_core::policy::ModelPolicy,
    pin: Option<&ModelRef>,
    model: &ModelRef,
) -> bool {
    debug_assert!(pin.is_none_or(|p| catalog.check(p).is_ok_and(|id| id == *p)));
    policy.permits_model(model) && (pin == Some(model) || catalog.picks_unasked(model, policy))
}

fn set_judge(plans: &mut [SpawnPlan], model: &ModelRef, cap: Option<archon_core::model::Effort>) {
    for plan in plans.iter_mut().filter(|p| p.stage_id == STAGE) {
        plan.choice.model = model.clone();
        if let Some(cap) = cap {
            plan.choice.effort = plan.choice.effort.min(cap);
        }
        plan.choice.tier = None;
        plan.allow_delegation = false;
        plan.keep = false;
        assert_eq!(&plan.choice.model, model);
        assert!(cap.is_none_or(|cap| plan.choice.effort <= cap));
    }
}

fn live_judge(
    catalog: &archon_core::model_tier::ModelCatalog,
    permitted: &[&archon_core::model_tier::CatalogModel],
    builders: &[ModelRef],
    (visual, strict): (bool, bool),
    (out_of_quota, woken, pin): (&Quota, Option<&ModelRef>, Option<&ModelRef>),
) -> Result<ModelRef, ArchonError> {
    // A provider the reading shows spent is never used. One the latest attempt
    // failed on, with no reading to say otherwise, is only passed over while
    // another judge can run: a lone provider is retried, as it always was.
    let usable: Vec<_> = permitted
        .iter()
        .copied()
        .filter(|m| !out_of_quota.spent(&m.model))
        .collect();
    if usable.is_empty() && !permitted.is_empty() {
        return Err(ArchonError::Invalid(format!(
            "no eligible acceptance judge: every permitted, connected model's provider is out of quota ({})",
            out_of_quota.names(permitted.iter().map(|m| &m.model))
        )));
    }
    let checked_pin = pin.and_then(|model| catalog.check(model).ok());
    if let Some(model) = &checked_pin
        && strict
        && usable.iter().any(|m| m.model == *model)
        && !independent(model, builders, ProposalMode::Live)
    {
        return Err(ArchonError::Invalid(format!(
            "independent acceptance needs a model different from every builder in model and vendor, but the plan pins `{model}` for {STAGE} ([review] independent_acceptance = true)"
        )));
    }
    let usable: Vec<_> = usable
        .into_iter()
        .filter(|m| !strict || independent(&m.model, builders, ProposalMode::Live))
        .collect();
    let moved: Vec<_> = usable
        .iter()
        .copied()
        .filter(|m| !out_of_quota.failed_on(&m.model))
        .collect();
    let eligible = if moved.is_empty() { usable } else { moved };
    let still_judges = |judge: &&ModelRef| {
        catalog.check(judge).is_ok_and(|listed| listed == **judge)
            && eligible.iter().any(|m| m.model == **judge)
    };
    let pinned_judge = checked_pin.as_ref().filter(still_judges);
    if let (Some(pin), None) = (pin, pinned_judge) {
        tracing::info!(model = %pin, "the pinned acceptance model cannot judge now; another is selected");
    }
    match woken.filter(still_judges).or(pinned_judge) {
        Some(judge) => Ok(judge.clone()),
        None => judge_model(&eligible, builders, visual, strict),
    }
}

/// The model the item's plan pins for the acceptance stage `plan`: one the
/// operator or the orchestrator named, not one the daemon filled in.
fn pinned(item: &QueueItem, plan: &SpawnPlan) -> Option<ModelRef> {
    let slots = item.model_plan.choices_for(STAGE)?;
    let slot = plan.fan_index as usize % slots.len().max(1);
    let origin = item.model_plan.origin(&item.id, STAGE, slot);
    let named = origin.model.source == PlanSource::Explicit
        && matches!(
            origin.model.by,
            Authority::Operator | Authority::Orchestrator
        );
    named.then(|| slots[slot].model.clone())
}

/// Providers a judge should not run on now. `spent` is what Aether's trusted
/// reading shows has no usage left, and holds whatever else is known; `failed`
/// is the provider the run's latest acceptance attempt ended on for a usage
/// limit, which only steers the choice while another judge is eligible and a
/// reading that shows the provider with usage left overrides.
struct Quota {
    reading: Option<std::collections::BTreeMap<String, bool>>,
    failed: Option<String>,
}

impl Quota {
    fn of(reading: Option<std::collections::BTreeMap<String, bool>>, stages: &[StageRun]) -> Self {
        let failed = stages
            .iter()
            .filter(|s| s.stage_id == STAGE)
            .max_by_key(|s| (s.started_at, s.attempt))
            .filter(|s| match &s.state {
                StageState::Failed { error } => crate::executor::failure_class::is_quota(error),
                _ => false,
            })
            .map(|s| s.current_choice().model.provider.clone());
        Self { reading, failed }
    }

    /// The reading shows `model`'s provider with no usage left.
    fn spent(&self, model: &ModelRef) -> bool {
        let known = self.reading.as_ref().and_then(|r| r.get(&model.provider));
        known.copied().unwrap_or(false)
    }

    /// The latest acceptance attempt failed on `model`'s provider's usage
    /// limit, and no trusted reading says the provider has usage left.
    fn failed_on(&self, model: &ModelRef) -> bool {
        let known = self
            .reading
            .as_ref()
            .is_some_and(|r| r.contains_key(&model.provider));
        !known && self.failed.as_deref() == Some(model.provider.as_str())
    }

    fn names<'m>(&self, models: impl Iterator<Item = &'m ModelRef>) -> String {
        let mut names: Vec<&str> = models
            .filter(|m| self.spent(m))
            .map(|m| m.provider.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        names.join(", ")
    }
}

/// Whether `model` is a builder's or of a builder's vendor.
pub(super) fn shares_builder(model: &ModelRef, builders: &[ModelRef]) -> bool {
    builders
        .iter()
        .any(|b| b == model || vendor(&b.provider) == vendor(&model.provider))
}

/// The model apart from every builder that prefers another vendor and then
/// the strongest tier; with none, the strongest permitted one unless `strict`.
/// Listed models `judges` accepts. A superseded one is dropped only for a
/// same-provider successor that judges too, and as independently of every builder.
fn judge_pool<'c>(
    catalog: &'c archon_core::model_tier::ModelCatalog,
    judges: impl Fn(&ModelRef) -> bool,
    builders: &[ModelRef],
) -> Vec<&'c archon_core::model_tier::CatalogModel> {
    let pool: Vec<_> = catalog
        .models()
        .iter()
        .filter(|m| !catalog.is_retired(&m.model) && judges(&m.model))
        .filter(|m| {
            let independent = !builders.contains(&m.model);
            !catalog.replaced_for(&m.model, |s| {
                s.model.provider == m.model.provider
                    && judges(&s.model)
                    && (!independent || !builders.contains(&s.model))
            })
        })
        .collect();
    debug_assert!(pool.iter().all(|m| judges(&m.model)));
    pool
}

fn judge_model(
    permitted: &[&archon_core::model_tier::CatalogModel],
    builders: &[ModelRef],
    visual: bool,
    strict: bool,
) -> Result<ModelRef, ArchonError> {
    let shares_vendor = |m: &ModelRef| {
        builders
            .iter()
            .any(|b| vendor(&b.provider) == vendor(&m.provider))
    };
    let independent = permitted
        .iter()
        .filter(|m| !builders.contains(&m.model))
        .min_by_key(|m| (shares_vendor(&m.model), std::cmp::Reverse(m.tier)));
    if let Some(found) = independent {
        return Ok(found.model.clone());
    }
    let judged = if visual {
        "approved reference images"
    } else {
        "the approved ledger"
    };
    if strict {
        return Err(ArchonError::Invalid(format!(
            "independent acceptance of {judged} needs a permitted, connected {}model different \
             from every builder ([review] independent_acceptance = true)",
            if visual { "vision " } else { "" }
        )));
    }
    let strongest = permitted.iter().max_by_key(|m| m.tier).ok_or_else(|| {
        ArchonError::Invalid(format!(
            "acceptance of {judged} needs a permitted, connected {}model",
            if visual { "vision " } else { "" }
        ))
    })?;
    assert!(
        builders.contains(&strongest.model),
        "only a builder's model is a fallback"
    );
    Ok(strongest.model.clone())
}

fn vision_models(store: &Store) -> Result<Vec<ModelRef>, ArchonError> {
    store
        .kv_get("acceptance_vision_models")?
        .map(|raw| {
            serde_json::from_str(&raw)
                .map_err(|e| ArchonError::Corrupt(format!("vision model catalog: {e}")))
        })
        .transpose()
        .map(Option::unwrap_or_default)
}

fn vendor(provider: &str) -> &str {
    match provider {
        "codex" | "openai" => "openai",
        "claude-code" | "anthropic" => "anthropic",
        other => other,
    }
}

/// Every model that built in `stages`: each work or team stage's own, and each
/// one its lead's builders were permitted ([`record_builders`]).
pub(super) fn builder_models(
    store: &Store,
    stages: &[StageRun],
) -> Result<Vec<ModelRef>, ArchonError> {
    let mut models: Vec<ModelRef> = Vec::new();
    let builds = stages
        .iter()
        .filter(|s| matches!(s.kind, Some(StageKind::Work | StageKind::Team)));
    for stage in builds {
        let delegated = recorded_builders(store, &stage.id)?;
        for model in std::iter::once(&stage.choice.model).chain(&delegated) {
            if !models.contains(model) {
                models.push(model.clone());
            }
        }
    }
    assert!(
        stages
            .iter()
            .all(|s| s.kind != Some(StageKind::Work) || models.contains(&s.choice.model)),
        "every work stage's own model built"
    );
    Ok(models)
}

/// `kv`: `acceptance_builders:<stage run>` → the JSON models its lead's builders
/// were permitted; kept past the spawn request, which is pruned once it settles.
const BUILDERS_KEY_PREFIX: &str = "acceptance_builders:";

/// Keep every model the lead of work stage run `id` may start a builder on, a
/// whole tier standing for its catalog models, so no builder's model judges.
pub(in crate::executor) fn record_builders(
    store: &mut Store,
    id: &StageRunId,
    workers: &WorkerPolicy,
    catalog: &ModelCatalog,
) -> Result<(), ArchonError> {
    assert!(!workers.workers.is_empty(), "only a lead with builders");
    let mut models: Vec<ModelRef> = Vec::new();
    for worker in &workers.workers {
        let placed: Vec<&ModelRef> = match (&worker.model, worker.tier) {
            (Some(model), _) => vec![model],
            (None, Some(tier)) => catalog
                .candidates()
                .filter(|m| m.tier == Some(tier))
                .map(|m| &m.model)
                .collect(),
            (None, None) => unreachable!("a worker names a model or a tier"),
        };
        for model in placed {
            if !models.contains(model) {
                models.push(model.clone());
            }
        }
    }
    assert!(
        workers
            .workers
            .iter()
            .filter_map(|w| w.model.as_ref())
            .all(|m| models.contains(m)),
        "every named builder model is kept"
    );
    store.kv_set(
        &format!("{BUILDERS_KEY_PREFIX}{id}"),
        &serde_json::to_string(&models)?,
    )
}

fn recorded_builders(store: &Store, id: &StageRunId) -> Result<Vec<ModelRef>, ArchonError> {
    let Some(raw) = store.kv_get(&format!("{BUILDERS_KEY_PREFIX}{id}"))? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("builder models of stage run {id}: {e}")))
}

pub(super) fn independent(model: &ModelRef, builders: &[ModelRef], proposal: ProposalMode) -> bool {
    if proposal == ProposalMode::Live {
        return !shares_builder(model, builders);
    }
    !builders.contains(model)
}

/// Whether the acceptance `stage` judged apart from every builder, in model
/// and vendor. Refused when it could not see the approved images, or under
/// the strict knob when it ran on a builder's model.
pub(super) async fn check_judge(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    (visual, proposal): (bool, ProposalMode),
) -> Result<bool, ArchonError> {
    let (builders, vision) = {
        let store = ctx.store.lock().await;
        let stages = store.stage_runs(&run.id)?;
        (builder_models(&store, &stages)?, vision_models(&store)?)
    };
    let independent = independent(&stage.choice.model, &builders, proposal);
    if !independent && ctx.config.review.independent_acceptance {
        return Err(ArchonError::Invalid(
            "acceptance must use a different model from the builder".into(),
        ));
    }
    if visual && !vision.contains(&stage.choice.model) {
        return Err(ArchonError::Invalid(
            "acceptance model has no confirmed vision capability".into(),
        ));
    }
    assert_eq!(stage.stage_id, STAGE);
    assert!(stage.aether_agent.is_some());
    Ok(independent)
}

const RULES: &str = r#"
Keep the complete selected ledger in every worker and reviewer brief. Never shrink
acceptance to match what you built. Set inherit_references=true when delegating on
an Aether that supports references, and pass all path-only references in text.
Inherited references count toward Aether's limits: 16 total, including at most 8
images. Do not reattach inherited references; list any additional references that
do not fit by path. Require every worker and reviewer to open all listed images
and pass these paths and the unchanged ledger to their own delegates.
Otherwise pass all image paths in text and require children to open them.

The stage that finishes the build returns `requirement_results`, one entry per
selected requirement: {id, status: implemented|blocked|deviation, evidence,
visual_pairs: []}; its contract shows the exact shape. Every visual requirement needs
one pair per reference: {reference: <image id>, built: <workspace image path>,
viewport: {width,height}, theme, state}. Match the approved viewport, theme and
state. Where a reference records its `capture`, take the built image the same way
and copy that `capture` into the pair unchanged: emulate the page at the recorded
`viewport`, `device_scale_factor` and `mobile`, with touch emulation on exactly when
`mobile` is (Emulation.setTouchEmulationEnabled, Playwright hasTouch), then take Chromium's
Page.captureScreenshot of the recorded `area` at clip scale `screenshot_scale`, with
no overlay. A larger page device scale factor in place of the clip scale can change
the layout. Archon refuses a pair declaring another capture, or a built image of
another pixel size, but it cannot see how an image was taken: a judge who sees that
a pair was still taken differently (another crop, zoom, viewport, text scale,
overlay or browser chrome) fails it with a reason beginning `capture mismatch:`
that names what differs, not as a gap in the build. Evidence must exist, and images
must remain unchanged through acceptance.
Blocked requirements fail the build.

A deviation needs a reason and the reference | proposed pair. Ask using
message_orchestrator kind=question when it matters. The default asks the operator
with pictures. An active operator directive authorizing proceeding without asking
permits a recorded deviation (optionally name proceed_directive); never wait under
such a directive. All decisions appear on the deviations to review page.

Code review and CI do not establish acceptance. Only the independent acceptance
stage can pass intent on the current head, tree and intent version. A new head
needs acceptance again, even when its tree is unchanged.
"#;

/// The section telling the stage that finishes the build exactly which
/// `requirement_results` its result must carry, one skeleton entry per id.
/// The skeleton names each reference's recorded viewport, theme and state
/// exactly, which the gate compares with the built image's: the builder
/// takes its picture in those conditions and copies them. Where a reference
/// records none, the skeleton keeps a placeholder (`null` for a theme or
/// state, which the gate then accepts).
pub(in crate::executor) fn results_owed(
    selected: &[&archon_core::intent::Requirement],
    images: Option<&[ReferenceImage]>,
) -> Result<String, ArchonError> {
    assert!(
        !selected.is_empty(),
        "a binding selects at least one requirement"
    );
    let entries: Vec<_> = selected
        .iter()
        .map(|r| {
            let pairs: Vec<_> = r
                .images
                .iter()
                .map(|id| {
                    result_pair(
                        id,
                        images.and_then(|images| images.iter().find(|i| &i.id == id)),
                    )
                })
                .collect();
            serde_json::json!({"id": r.id, "status": "implemented",
                "evidence": "<the test, file or check that shows it>", "visual_pairs": pairs})
        })
        .collect();
    let shape = serde_json::to_string_pretty(&serde_json::json!({"requirement_results": entries}))?;
    let context = match images {
        Some(images) => format!(
            " Take each built image at the `viewport`, `theme` and `state` shown \
             (its reference's) and keep those values as they are: the gate refuses a pair taken \
             in other conditions. A `null` theme or state means the reference records none.{}",
            captures_owed(selected, images)
        ),
        None => String::new(),
    };
    let text = format!(
        "\n## Requirement results this stage owes\n\nThis stage reports the requirement results \
         of an approved intent. Archon refuses your result unless `complete_task`'s `structured` holds \
         `requirement_results` beside any other keys it asks for: exactly one entry per \
         requirement below, no more and no fewer. `status` is exactly one of `implemented`, \
         `deviation` (give the reason in `evidence`) or `blocked` (fails the build), never \
         `pass` or `fail`. `evidence` is never empty. A \
         visual requirement keeps one `visual_pairs` entry per reference image; every other \
         keeps `[]`.{context}\n\n```json\n{shape}\n```\n"
    );
    assert!(selected.iter().all(|r| text.contains(&r.id)));
    assert!(text.contains("\"requirement_results\""));
    Ok(text)
}

/// How each selected reference was taken, for the builder to take its picture
/// the same way; empty when none records it.
fn captures_owed(
    selected: &[&archon_core::intent::Requirement],
    images: &[ReferenceImage],
) -> String {
    let lines: Vec<String> = selected
        .iter()
        .flat_map(|r| r.images.iter())
        .filter_map(|id| images.iter().find(|i| &i.id == id))
        .filter_map(|image| {
            let capture = image.capture.as_ref()?;
            Some(format!("\n- `{}`: {}.", image.id, capture.describe()))
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!(
        " Take each built image below exactly as its reference was taken, with nothing of \
         Archon's design preview drawn over it, and keep the pair's `capture` as shown; the gate \
         refuses another capture, or a built image of another pixel size:{}",
        lines.concat()
    )
}

fn result_pair(id: &str, image: Option<&ReferenceImage>) -> serde_json::Value {
    let viewport = match image.and_then(|i| i.viewport.as_ref()) {
        Some(v) => serde_json::json!({"width": v.width, "height": v.height}),
        None => serde_json::json!({"width": "<px>", "height": "<px>"}),
    };
    let (theme, state) = match image {
        Some(image) => {
            assert_eq!(image.id, id);
            assert!(!image.path.as_os_str().is_empty());
            (
                serde_json::json!(image.theme),
                serde_json::json!(image.state),
            )
        }
        None => (serde_json::json!("<theme>"), serde_json::json!("<state>")),
    };
    let mut pair = serde_json::json!({
        "reference": id, "built": "<workspace path of the built image>",
        "viewport": viewport, "theme": theme, "state": state,
    });
    if let Some(capture) = image.and_then(|i| i.capture.as_ref()) {
        pair["capture"] = serde_json::json!(capture);
    }
    pair
}

fn materialize(
    workspace: &std::path::Path,
    mut record: archon_core::intent::ApprovedIntent,
) -> Result<archon_core::intent::ApprovedIntent, ArchonError> {
    record.validate()?;
    let root = workspace
        .join(".archon/intent")
        .join(&record.id)
        .join(record.version.to_string());
    super::pages::directory_in_workspace(workspace, &root)?;
    let canonical_root = root
        .canonicalize()
        .map_err(|e| ArchonError::io("resolve stage intent directory", e))?;
    if !canonical_root.starts_with(
        workspace
            .canonicalize()
            .map_err(|e| ArchonError::io("resolve stage workspace", e))?,
    ) {
        return Err(ArchonError::Invalid(
            "intent image directory resolves outside the workspace".into(),
        ));
    }
    for artifact in &mut record.artifacts {
        artifact.path = crate::handlers::intent::preserve(&root, &artifact.path, &artifact.sha256)?;
    }
    for image in &mut record.images {
        image.path = materialize_image(&root, image, &record.source)?;
    }
    assert!(record.images.iter().all(|i| i.path.starts_with(&root)));
    assert!(record.images.iter().all(|i| i.path.is_file()));
    Ok(record)
}

fn materialize_image(
    root: &std::path::Path,
    image: &ReferenceImage,
    source: &IntentSource,
) -> Result<std::path::PathBuf, ArchonError> {
    let bytes = super::images::read_reference(&image.path)?;
    if super::images::digest(&bytes) != image.sha256 {
        return Err(ArchonError::Invalid(format!(
            "approved image {} changed",
            image.id
        )));
    }
    if matches!(source, IntentSource::Gate { .. }) {
        // The frozen gate page uses the same content-addressed names.
        let name = crate::handlers::intent::preserved_filename(&image.path, &image.sha256);
        let path = root.join(name);
        crate::handlers::intent::save_bytes(&path, &bytes)?;
        assert!(path.is_file());
        assert!(path.starts_with(root));
        return Ok(path);
    }
    let ext = image
        .path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png");
    let target = root.join(format!("{}.{ext}", image.id));
    if target
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(ArchonError::Invalid(
            "intent image target is a symlink".into(),
        ));
    }
    std::fs::write(&target, bytes)
        .map_err(|e| ArchonError::io("write stage reference image", e))?;
    assert!(target.is_file());
    assert!(target.starts_with(root));
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::model_tier::{CatalogModel, ModelCatalog, Tier};

    fn listed(models: &[&str]) -> ModelCatalog {
        ModelCatalog::new(
            models
                .iter()
                .map(|m| CatalogModel {
                    model: m.parse().unwrap(),
                    tier: Some(Tier::Strong),
                    is_default: false,
                })
                .collect(),
        )
    }

    fn names(pool: &[&CatalogModel]) -> Vec<String> {
        pool.iter().map(|m| m.model.to_string()).collect()
    }

    /// The builder is told how each reference was taken, so it takes its own
    /// picture alike: S4's builder read "1440x900" as the image's pixels.
    #[test]
    fn the_results_owed_name_each_reference_s_capture() {
        use archon_core::intent::{
            CaptureArea, CaptureMethod, ImageCapture, Requirement, RequirementKind, Viewport,
        };
        let size = Viewport {
            width: 1440,
            height: 900,
        };
        let image = ReferenceImage {
            id: "D3-final".into(),
            path: "D3-final.jpg".into(),
            sha256: "a".repeat(64),
            viewport: Some(size),
            theme: None,
            state: None,
            capture: Some(ImageCapture {
                method: CaptureMethod::PageScreenshot,
                viewport: size,
                device_scale_factor: 1.0,
                mobile: false,
                area: CaptureArea {
                    x: 0,
                    y: 0,
                    width: 1440,
                    height: 900,
                },
                screenshot_scale: 2.0,
                pixels: Viewport {
                    width: 2880,
                    height: 1800,
                },
            }),
        };
        let requirement = Requirement {
            id: "D3".into(),
            text: "Change the heading".into(),
            kind: RequirementKind::Visual,
            images: vec!["D3-final".into()],
            owner: "operator".into(),
        };
        let owed = results_owed(&[&requirement], Some(std::slice::from_ref(&image))).unwrap();
        assert!(
            owed.contains("`D3-final`: a Chromium page screenshot"),
            "{owed}"
        );
        assert!(
            owed.contains("deviceScaleFactor 1 and mobile false"),
            "{owed}"
        );
        assert!(owed.contains("scale: 2}"), "{owed}");
        assert!(owed.contains("so the image is 2880x1800 pixels"), "{owed}");
        let (_, shape) = owed.split_once("```json\n").unwrap();
        let shape: serde_json::Value =
            serde_json::from_str(shape.trim_end().trim_end_matches("```")).unwrap();
        let pair = &shape["requirement_results"][0]["visual_pairs"][0];
        assert_eq!(pair["capture"], serde_json::json!(image.capture));
        let unrecorded = ReferenceImage {
            capture: None,
            ..image
        };
        let owed = results_owed(&[&requirement], Some(&[unrecorded])).unwrap();
        assert!(!owed.contains("deviceScaleFactor"), "{owed}");
        assert!(!owed.contains("\"capture\""), "{owed}");
    }

    #[test]
    fn an_antigravity_judge_needs_a_pin_or_the_allowlist() {
        let catalog = listed(&["codex/build", "antigravity/gemini-4-neon"]);
        let neon: ModelRef = "antigravity/gemini-4-neon".parse().unwrap();
        let open = archon_core::policy::ModelPolicy::default();
        assert!(!may_judge(&catalog, &open, None, &neon), "never unasked");
        assert!(
            may_judge(&catalog, &open, Some(&neon), &neon),
            "the plan pins it"
        );
        let codex: ModelRef = "codex/build".parse().unwrap();
        assert!(may_judge(&catalog, &open, Some(&neon), &codex));
        let named =
            archon_core::policy::ModelPolicy::from_lists(std::slice::from_ref(&neon), &[], None);
        assert!(
            may_judge(&catalog, &named, None, &neon),
            "the allowlist opts it in"
        );
        let denied =
            archon_core::policy::ModelPolicy::from_lists(&[], std::slice::from_ref(&neon), None);
        assert!(
            !may_judge(&catalog, &denied, Some(&neon), &neon),
            "deny wins over a pin"
        );
    }

    #[test]
    fn strict_live_judges_must_differ_in_vendor_for_wake_and_fallback() {
        let catalog = listed(&["codex/build", "openai/other", "anthropic/judge"]);
        let builder: ModelRef = "codex/build".parse().unwrap();
        let builders = [builder];
        let woken: ModelRef = "openai/other".parse().unwrap();
        let pool = judge_pool(&catalog, |_| true, &builders);
        let quota = Quota::of(None, &[]);
        for wake in [None, Some(&woken)] {
            let pick = |pool: &[&CatalogModel]| {
                live_judge(
                    &catalog,
                    pool,
                    &builders,
                    (false, true),
                    (&quota, wake, None),
                )
            };
            assert_eq!(pick(&pool).unwrap().to_string(), "anthropic/judge");
            let only_builder_vendor: Vec<_> = pool
                .iter()
                .copied()
                .filter(|m| m.model.provider != "anthropic")
                .collect();
            assert!(pick(&only_builder_vendor).is_err());
            assert!(!independent(&woken, &builders, ProposalMode::Live));
        }
    }

    #[test]
    fn a_superseded_judge_stays_while_its_successor_cannot_judge() {
        let mut catalog = listed(&["codex/build", "claude-code/old", "claude-code/blind"]);
        catalog.add_superseded(
            "claude-code/old".parse().unwrap(),
            "claude-code/blind".parse().unwrap(),
        );
        let vision: Vec<ModelRef> = [
            "codex/build".parse().unwrap(),
            "claude-code/old".parse().unwrap(),
        ]
        .into();
        let builders: Vec<ModelRef> = vec!["codex/build".parse().unwrap()];
        let pool = judge_pool(&catalog, |m| vision.contains(m), &builders);
        assert_eq!(names(&pool), ["codex/build", "claude-code/old"]);
        let model = judge_model(&pool, &builders, true, true).unwrap();
        assert_eq!(model.to_string(), "claude-code/old");
    }

    #[test]
    fn an_independent_judge_is_not_replaced_by_a_builder_s_model() {
        let mut catalog = listed(&["codex/build", "claude-code/old"]);
        catalog.add_superseded(
            "claude-code/old".parse().unwrap(),
            "codex/build".parse().unwrap(),
        );
        let builders: Vec<ModelRef> = vec!["codex/build".parse().unwrap()];
        let pool = judge_pool(&catalog, |_| true, &builders);
        assert_eq!(
            judge_model(&pool, &builders, false, true)
                .unwrap()
                .to_string(),
            "claude-code/old"
        );
        let mut plain = listed(&["claude-code/old", "claude-code/new"]);
        plain.add_superseded(
            "claude-code/old".parse().unwrap(),
            "claude-code/new".parse().unwrap(),
        );
        let pool = judge_pool(&plain, |_| true, &builders);
        assert_eq!(
            names(&pool),
            ["claude-code/new"],
            "a judging successor replaces it"
        );
    }

    #[test]
    fn an_other_vendor_judge_is_not_replaced_by_a_cross_provider_successor() {
        let mut catalog = listed(&["codex/build", "claude-code/old", "codex/new"]);
        catalog.add_superseded(
            "claude-code/old".parse().unwrap(),
            "codex/new".parse().unwrap(),
        );
        let builders: Vec<ModelRef> = vec!["codex/build".parse().unwrap()];
        let pool = judge_pool(&catalog, |_| true, &builders);
        assert!(names(&pool).contains(&"claude-code/old".to_owned()));
        let model = judge_model(&pool, &builders, false, true).unwrap();
        assert_eq!(
            model.to_string(),
            "claude-code/old",
            "the other vendor judges"
        );
    }

    /// A lead's delegated builders' models are kept past its spawn request, a
    /// whole tier standing for its catalog models, so none of them judges: with
    /// only the lead's and a builder's model permitted, strict acceptance refuses.
    #[test]
    fn a_delegated_builder_s_model_never_judges() {
        use archon_core::delegation::WorkerChoice;
        use archon_core::model::{Effort, ModelChoice};
        let mut store = Store::open_in_memory().unwrap();
        let catalog = listed(&["claude-code/lead", "codex/builder", "gemini/judge"]);
        let mut work =
            crate::executor::failure_class::tests::stage(StageState::Completed, Effort::Medium);
        work.kind = Some(StageKind::Work);
        work.choice.model = "claude-code/lead".parse().unwrap();
        let builder = ModelChoice::pinned("codex/builder".parse().unwrap(), Effort::Medium);
        let pinned = WorkerPolicy::new(vec![WorkerChoice::from_plan(&builder)], None, None);
        record_builders(&mut store, &work.id, &pinned.unwrap(), &catalog).unwrap();
        let builders = builder_models(&store, std::slice::from_ref(&work)).unwrap();
        assert_eq!(builders, [work.choice.model.clone(), builder.model.clone()]);
        let pool = judge_pool(&catalog, |m| m.provider != "gemini", &builders);
        assert!(
            judge_model(&pool, &builders, false, true).is_err(),
            "{builders:?}"
        );
        assert!(!independent(&builder.model, &builders, ProposalMode::Off));

        let tier = WorkerChoice::of_tier(Tier::Strong, Effort::Medium);
        let whole = WorkerPolicy::new(vec![tier], None, None).unwrap();
        record_builders(&mut store, &work.id, &whole, &catalog).unwrap();
        let builders = builder_models(&store, &[work]).unwrap();
        assert_eq!(
            builders.len(),
            3,
            "every strong model may build: {builders:?}"
        );
    }
}
