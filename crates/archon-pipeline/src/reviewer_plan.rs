//! Whether an item's reviewer plan (`<stage>.review`) can run as planned:
//! the stage holds the pipeline's review, the item's review level has it
//! delegate reviewers, and every reviewer choice is within the model policy.
//! Checked as a request names it and again at dispatch, so a plan no stage
//! can use is refused before a run is spent on it.

use archon_core::error::ArchonError;
use archon_core::model::{ModelChoice, ModelPlan, REVIEWERS_KEY_SUFFIX};
use archon_core::policy::ModelPolicy;

use crate::spec::PipelineSpec;

/// How far a reviewer plan is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewerCheck {
    /// A request names the key: its stage must also delegate reviewers now.
    Named,
    /// The key is stored, and the item's review level may have dropped since
    /// it was named; an unused key is harmless, so only the policy is held.
    Stored,
}

/// How a reviewer choice is held to the policy: in full, or only as far as a
/// catalog that is not ready yet lets it be (aliases unresolved).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyReach {
    Full,
    Pending,
}

impl PipelineSpec {
    /// Refuse a reviewer key of `plan` this pipeline cannot use, naming the
    /// key, the value and the rule. `check` says, per key, whether a request
    /// names it; [`ReviewerCheck::Stored`] keys are held to the policy alone.
    pub fn check_reviewer_plan(
        &self,
        plan: &ModelPlan,
        (policy, reach): (&ModelPolicy, PolicyReach),
        check: impl Fn(&str) -> ReviewerCheck,
    ) -> Result<(), ArchonError> {
        let keys = plan
            .0
            .iter()
            .filter(|(key, _)| key.ends_with(REVIEWERS_KEY_SUFFIX));
        for (key, choices) in keys {
            let stage = key
                .strip_suffix(REVIEWERS_KEY_SUFFIX)
                .expect("filtered on the suffix");
            if check(key) == ReviewerCheck::Named {
                self.check_reviewer_holder(key, stage)?;
            }
            for (index, choice) in choices.iter().enumerate() {
                check_reviewer_choice(key, index, choice, (policy, reach))?;
            }
        }
        Ok(())
    }

    /// `key`, the reviewers key of `stage`, names the stage holding the
    /// declared review, and the review level has that stage delegate reviewers.
    fn check_reviewer_holder(&self, key: &str, stage: &str) -> Result<(), ArchonError> {
        assert!(key.ends_with(REVIEWERS_KEY_SUFFIX), "a reviewers key");
        assert!(key.starts_with(stage), "the key names its stage");
        let Some(review) = self.file.pipeline.review.as_ref() else {
            return Err(ArchonError::Invalid(format!(
                "model_plan {key:?}: pipeline {:?} declares no review, so no stage delegates \
                 reviewers; drop {key:?}",
                self.name()
            )));
        };
        if review.stage != stage {
            return Err(ArchonError::Invalid(format!(
                "model_plan {key:?}: stage {stage:?} does not hold the review of pipeline {:?}; \
                 only stage {:?} delegates reviewers, under key \"{}{REVIEWERS_KEY_SUFFIX}\"",
                self.name(),
                review.stage,
                review.stage
            )));
        }
        let holder = self
            .stage(stage)
            .expect("validated: the review names a stage");
        let duty = self
            .review_duty(holder)
            .expect("the stage holds the review");
        if duty.reviewers == 0 {
            return Err(ArchonError::Invalid(format!(
                "model_plan {key:?}: stage {stage:?} delegates no reviewers at review level {}; \
                 drop {key:?} or raise the item's review level",
                review.level
            )));
        }
        Ok(())
    }
}

/// Refuse a reviewer of `plan` the policy denies or puts over its maximum
/// effort, as [`PipelineSpec::check_reviewer_plan`] does for a stored key;
/// for a caller that holds no pipeline, such as an update of other fields.
pub fn check_reviewer_policy(
    plan: &ModelPlan,
    (policy, reach): (&ModelPolicy, PolicyReach),
) -> Result<(), ArchonError> {
    let keys = plan
        .0
        .iter()
        .filter(|(key, _)| key.ends_with(REVIEWERS_KEY_SUFFIX));
    for (key, choices) in keys {
        assert!(!key.is_empty(), "a plan key names its stage");
        for (index, choice) in choices.iter().enumerate() {
            check_reviewer_choice(key, index, choice, (policy, reach))?;
        }
    }
    Ok(())
}

/// Reviewer `index` of `key` is a model the policy allows, at an effort
/// within its maximum, which a reviewer must be delegated at.
fn check_reviewer_choice(
    key: &str,
    index: usize,
    choice: &ModelChoice,
    (policy, reach): (&ModelPolicy, PolicyReach),
) -> Result<(), ArchonError> {
    let checked = match reach {
        PolicyReach::Full => policy.check(choice),
        PolicyReach::Pending => policy.check_pending_model(choice),
    };
    checked.map_err(|refusal| {
        let rule = match refusal {
            ArchonError::Policy(rule) => rule,
            other => other.to_string(),
        };
        ArchonError::Policy(format!(
            "model_plan {key:?}: reviewer {} ({} at effort {}) cannot be delegated: {rule}",
            index + 1,
            choice.model,
            choice.effort
        ))
    })
}

#[cfg(test)]
mod tests;
