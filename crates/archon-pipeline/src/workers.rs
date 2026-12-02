//! What a delegating stage lead's workers run on: the item's `<stage>.workers`
//! plan key, else the pipeline's `[pipeline.workers]` default, or none in a
//! pipeline whose leads work alone. The daemon sends it to Aether as the
//! lead's delegation policy.

use archon_core::delegation::{
    MAX_PARALLEL_WORKERS, MAX_WORKER_CHOICES, WorkerChoice, WorkerPolicy,
};
use archon_core::error::ArchonError;
use archon_core::model::{Effort, ModelPlan, WORKERS_KEY_SUFFIX};
use archon_core::model_tier::Tier;
use serde::{Deserialize, Serialize};

use crate::spec::{PipelineSpec, StageSpec};

/// `[pipeline.workers]`: any model of `tier` at `effort` or below, and at
/// most `max_parallel` at once when set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkersDefault {
    pub tier: Tier,
    #[serde(default = "medium")]
    pub effort: Effort,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<u32>,
}

fn medium() -> Effort {
    Effort::Medium
}

impl PipelineSpec {
    /// The stage whose workers plan key `key` is; `None` for any other key.
    pub fn workers_stage(&self, key: &str) -> Option<&StageSpec> {
        let stage = key.strip_suffix(WORKERS_KEY_SUFFIX)?;
        self.stage(stage)
    }

    /// Whether `key` is a workers key this pipeline never uses: its leads
    /// work alone, so the choice is kept as stored and never resolved.
    pub fn ignores_plan_key(&self, key: &str) -> bool {
        self.file.pipeline.alone && self.workers_stage(key).is_some()
    }

    /// `plan` without the keys this pipeline never uses, for the checks of what
    /// its run uses: an ignored key is kept as stored, never resolved or held for.
    pub fn used_plan(&self, plan: &ModelPlan) -> ModelPlan {
        let used = ModelPlan(
            plan.0
                .iter()
                .filter(|(key, _)| !self.ignores_plan_key(key))
                .map(|(key, choices)| (key.clone(), choices.clone()))
                .collect(),
        );
        assert!(used.0.len() <= plan.0.len(), "only keys are dropped");
        assert!(
            self.file.pipeline.alone || used.0.len() == plan.0.len(),
            "only an alone pipeline ignores a key"
        );
        used
    }

    /// The effort a workers key gets when its choice names none: the
    /// pipeline's worker default, else medium. `None`: not a workers key.
    pub(crate) fn workers_default_effort(&self, key: &str) -> Option<Effort> {
        self.workers_stage(key)?;
        let default = self.file.pipeline.workers.as_ref();
        Some(default.map_or(Effort::Medium, |d| d.effort))
    }

    pub(crate) fn validate_workers(&self) -> Result<(), ArchonError> {
        let header = &self.file.pipeline;
        if header.alone && header.workers.is_some() {
            return Err(ArchonError::Pipeline(format!(
                "pipeline {:?}: `alone = true` leads start no worker, so it takes no \
                 [pipeline.workers]",
                self.name()
            )));
        }
        let Some(default) = &header.workers else {
            return Ok(());
        };
        let parallel = default.max_parallel;
        if parallel.is_some_and(|n| !(1..=MAX_PARALLEL_WORKERS).contains(&n)) {
            return Err(ArchonError::Pipeline(format!(
                "pipeline {:?}: [pipeline.workers] max_parallel must be 1 to \
                 {MAX_PARALLEL_WORKERS}, not {}",
                self.name(),
                parallel.unwrap_or_default()
            )));
        }
        Ok(())
    }

    /// What `stage`'s lead may delegate workers to under `plan`: the plan's
    /// `<stage>.workers` choices, else the pipeline default; `None` when
    /// neither names any, and Aether's own rule for unbounded leads stands.
    /// An empty `<stage>.workers` list forbids workers: the lead works alone,
    /// as every lead of an `alone` pipeline does whatever its plan names.
    pub fn worker_policy(&self, stage: &StageSpec, plan: &ModelPlan) -> Option<WorkerPolicy> {
        assert!(self.stage(&stage.id).is_some(), "a stage of this pipeline");
        let default = self.file.pipeline.workers.as_ref();
        let parallel = default.and_then(|d| d.max_parallel);
        let key = archon_core::model::workers_key(&stage.id);
        let named = plan.choices_for(&key);
        if self.file.pipeline.alone {
            assert!(
                default.is_none(),
                "validated: an alone pipeline has no workers"
            );
            if named.is_some_and(|choices| !choices.is_empty()) {
                tracing::info!(
                    pipeline = self.name(),
                    key,
                    "model_plan key ignored: this pipeline's lead works alone"
                );
            }
            return Some(WorkerPolicy::alone());
        }
        if named.is_some_and(<[_]>::is_empty) {
            return Some(WorkerPolicy::alone());
        }
        let (workers, tier) = match (named, default) {
            (Some(choices), _) => {
                let tier = choices
                    .iter()
                    .find_map(|c| c.tier.as_ref().map(|t| t.requested))
                    .or(default.map(|d| d.tier));
                (choices.iter().map(WorkerChoice::from_plan).collect(), tier)
            }
            (None, Some(d)) => (vec![WorkerChoice::of_tier(d.tier, d.effort)], Some(d.tier)),
            (None, None) => return None,
        };
        let policy = WorkerPolicy::new(workers, tier, parallel)
            .expect("plan keys and [pipeline.workers] were validated");
        Some(policy)
    }
}

/// Refuse a workers key listing more choices than a lead is given.
pub(crate) fn check_worker_counts(plan: &ModelPlan) -> Result<(), ArchonError> {
    let crowded = plan
        .0
        .iter()
        .filter(|(key, _)| key.ends_with(WORKERS_KEY_SUFFIX))
        .find(|(_, choices)| choices.len() > MAX_WORKER_CHOICES);
    if let Some((key, choices)) = crowded {
        return Err(ArchonError::Invalid(format!(
            "model_plan {key:?} lists {} worker choices; a lead takes at most \
             {MAX_WORKER_CHOICES}",
            choices.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::model::{ModelChoice, workers_key};

    fn builtin(name: &str) -> PipelineSpec {
        crate::Catalog::builtin()
            .get(name)
            .expect("built-in")
            .clone()
    }

    #[test]
    fn review_leads_default_to_two_balanced_workers_at_medium() {
        let spec = builtin("review");
        let review = spec.stage("review").unwrap();
        let policy = spec.worker_policy(review, &ModelPlan::default()).unwrap();
        assert_eq!(
            policy.workers,
            [WorkerChoice::of_tier(Tier::Balanced, Effort::Medium)]
        );
        assert_eq!(policy.default_tier, Some(Tier::Balanced));
        assert_eq!(policy.max_effort, Some(Effort::Medium));
        assert_eq!(policy.max_parallel, Some(2));
    }

    /// Adaptive with `alone = true`, as a user pipeline may declare it.
    fn alone_adaptive() -> PipelineSpec {
        let mut spec = builtin("adaptive");
        spec.file.pipeline.alone = true;
        spec.file.pipeline.workers = None;
        spec.validate("adaptive")
            .expect("an alone pipeline without workers");
        spec
    }

    /// An `alone` lead builds alone, and a plan's `build.workers` still loads
    /// but grants no worker.
    #[test]
    fn an_alone_lead_works_alone_whatever_its_plan_names() {
        let spec = alone_adaptive();
        let build = spec.stage("build").unwrap();
        let alone = spec.worker_policy(build, &ModelPlan::default()).unwrap();
        assert_eq!(alone, WorkerPolicy::alone());
        let mut plan = ModelPlan::default();
        let named = ModelChoice::pinned("codex/terra".parse().unwrap(), Effort::Low);
        plan.0.insert(workers_key("build"), vec![named]);
        assert!(spec.check_plan_keys(&plan).is_ok(), "an old plan loads");
        assert_eq!(
            spec.worker_policy(build, &plan),
            Some(WorkerPolicy::alone())
        );
        assert_eq!(spec.default_effort("build.workers"), Some(Effort::Medium));
        assert!(spec.ignores_plan_key("build.workers"));
        assert!(!spec.ignores_plan_key("build") && !spec.ignores_plan_key("build.review"));
        let review = builtin("review");
        assert!(
            !review.ignores_plan_key("review.workers"),
            "its workers run"
        );
    }

    #[test]
    fn an_alone_pipeline_with_a_worker_default_fails_validation() {
        let mut spec = alone_adaptive();
        spec.file.pipeline.workers = builtin("review").file.pipeline.workers;
        let error = spec.validate("adaptive").unwrap_err().to_string();
        assert!(error.contains("takes no [pipeline.workers]"), "{error}");
    }

    /// The adaptive lead may split: its builders default to four balanced at
    /// medium, and a plan's `build.workers` replaces that rather than being ignored.
    #[test]
    fn adaptive_builders_default_to_four_balanced_at_medium() {
        let spec = builtin("adaptive");
        assert!(!spec.file.pipeline.alone);
        let build = spec.stage("build").unwrap();
        let policy = spec.worker_policy(build, &ModelPlan::default()).unwrap();
        assert_eq!(
            policy.workers,
            [WorkerChoice::of_tier(Tier::Balanced, Effort::Medium)]
        );
        assert_eq!(policy.max_parallel, Some(4));
        let mut plan = ModelPlan::default();
        let named = ModelChoice::pinned("codex/terra".parse().unwrap(), Effort::Low);
        plan.0.insert(workers_key("build"), vec![named.clone()]);
        let planned = spec.worker_policy(build, &plan).unwrap();
        assert_eq!(planned.workers, [WorkerChoice::from_plan(&named)]);
        assert!(
            !spec.ignores_plan_key("build.workers"),
            "the plan's builders run"
        );
    }

    #[test]
    fn a_plan_s_workers_key_replaces_the_default_and_keeps_its_parallel_cap() {
        let spec = builtin("review");
        let review = spec.stage("review").unwrap();
        let mut plan = ModelPlan::default();
        let named = ModelChoice::pinned("codex/terra".parse().unwrap(), Effort::Low);
        plan.0.insert(workers_key("review"), vec![named.clone()]);
        let policy = spec.worker_policy(review, &plan).unwrap();
        assert_eq!(policy.workers, [WorkerChoice::from_plan(&named)]);
        assert_eq!(policy.max_effort, Some(Effort::Low));
        assert_eq!(policy.max_parallel, Some(2));
        assert_eq!(spec.default_effort("review.workers"), Some(Effort::Medium));
    }

    #[test]
    fn an_empty_workers_key_forbids_workers() {
        let spec = builtin("review");
        let build = spec.stage("review").unwrap();
        let mut plan = ModelPlan::default();
        plan.0.insert(workers_key("review"), Vec::new());
        assert!(spec.check_plan_keys(&plan).is_ok());
        let policy = spec.worker_policy(build, &plan).unwrap();
        assert!(policy.workers.is_empty());
        assert_eq!(policy.default_tier, Some(Tier::Fast));
        assert_eq!(policy.max_effort, Some(Effort::Low));
        assert_eq!(policy.max_parallel, Some(1));
        let json = serde_json::to_string(&plan).unwrap();
        assert_eq!(serde_json::from_str::<ModelPlan>(&json).unwrap(), plan);
        let absent = spec.worker_policy(build, &ModelPlan::default()).unwrap();
        assert!(
            !absent.workers.is_empty(),
            "an absent key keeps the default"
        );
    }

    #[test]
    fn workers_keys_name_a_stage_and_a_few_choices() {
        let spec = builtin("adaptive");
        assert!(spec.is_plan_key("build.workers"));
        assert!(!spec.is_plan_key("plan.workers"), "no such stage");
        let choice = ModelChoice::pinned("codex/terra".parse().unwrap(), Effort::Low);
        let mut plan = ModelPlan::default();
        plan.0.insert("build".into(), vec![choice.clone()]);
        plan.0.insert(
            workers_key("build"),
            vec![choice.clone(); MAX_WORKER_CHOICES],
        );
        assert!(spec.check_plan_keys(&plan).is_ok());
        plan.0.insert(
            workers_key("build"),
            vec![choice.clone(); MAX_WORKER_CHOICES + 1],
        );
        let crowded = spec.check_plan_keys(&plan).unwrap_err().to_string();
        assert!(crowded.contains("at most 4"), "{crowded}");
        plan.0.remove(&workers_key("build"));
        plan.0.insert(workers_key("ship"), vec![choice]);
        let unknown = spec.check_plan_keys(&plan).unwrap_err().to_string();
        assert!(unknown.contains("\"ship.workers\""), "{unknown}");
    }

    #[test]
    fn a_pipeline_without_a_worker_default_leaves_its_leads_unbounded() {
        let spec = builtin("direct");
        let stage = &spec.file.stages[0];
        assert_eq!(spec.worker_policy(stage, &ModelPlan::default()), None);
    }

    #[test]
    fn a_parallel_cap_out_of_range_fails_validation() {
        let mut spec = builtin("review");
        spec.file.pipeline.workers.as_mut().unwrap().max_parallel = Some(0);
        assert!(spec.validate("review").is_err());
        spec.file.pipeline.workers.as_mut().unwrap().max_parallel = Some(MAX_PARALLEL_WORKERS);
        assert!(spec.validate("review").is_ok());
    }
}
