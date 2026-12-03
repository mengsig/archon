use archon_core::autonomy::{Autonomy, ReviewLevel};
use archon_core::model::{Effort, ModelChoice, ModelPlan};
use archon_core::policy::ModelPolicy;

use super::{PolicyReach, ReviewerCheck};
use crate::PipelineSpec;

fn spec(name: &str, review: ReviewLevel) -> PipelineSpec {
    let base = crate::Catalog::builtin().get(name).unwrap().clone();
    let autonomy = Autonomy {
        review,
        ..Autonomy::default()
    };
    crate::autonomy::augment(&base, &autonomy).unwrap()
}

fn plan(key: &str, model: &str, effort: Effort) -> ModelPlan {
    let choice = ModelChoice::pinned(model.parse().unwrap(), effort);
    ModelPlan([(key.to_owned(), vec![choice])].into())
}

fn check(spec: &PipelineSpec, plan: &ModelPlan, policy: &ModelPolicy) -> Result<(), String> {
    let named = |_: &str| ReviewerCheck::Named;
    spec.check_reviewer_plan(plan, (policy, PolicyReach::Full), named)
        .map_err(|error| error.to_string())
}

#[test]
fn a_reviewer_plan_the_stage_runs_within_the_policy_passes() {
    let standard = spec("direct", ReviewLevel::Standard);
    let named = plan("implement.review", "codex/astra", Effort::High);
    assert_eq!(check(&standard, &named, &ModelPolicy::default()), Ok(()));
    let stage_only = plan("implement", "codex/astra", Effort::Max);
    let open = ModelPolicy::default();
    assert_eq!(
        check(&standard, &stage_only, &open),
        Ok(()),
        "not a reviewers key"
    );
}

#[test]
fn a_reviewers_key_of_a_stage_that_delegates_none_is_refused_only_when_named() {
    let none = spec("direct", ReviewLevel::None);
    let named = plan("implement.review", "codex/astra", Effort::High);
    let error = check(&none, &named, &ModelPolicy::default()).unwrap_err();
    assert!(error.contains("\"implement.review\""), "{error}");
    assert!(
        error.contains("delegates no reviewers at review level none"),
        "{error}"
    );
    let stored = |_: &str| ReviewerCheck::Stored;
    let policy = ModelPolicy::default();
    let kept = none.check_reviewer_plan(&named, (&policy, PolicyReach::Full), stored);
    assert!(
        kept.is_ok(),
        "a stored key the level no longer uses is harmless"
    );
}

#[test]
fn a_reviewers_key_of_a_stage_without_the_review_names_the_holder() {
    let adaptive = spec("adaptive", ReviewLevel::Standard);
    let named = plan("plan.review", "codex/astra", Effort::High);
    let error = check(&adaptive, &named, &ModelPolicy::default()).unwrap_err();
    assert!(
        error.contains("stage \"plan\" does not hold the review"),
        "{error}"
    );
    assert!(error.contains("\"build.review\""), "{error}");
}

#[test]
fn a_reviewer_outside_the_policy_names_the_key_the_value_and_the_rule() {
    let standard = spec("direct", ReviewLevel::Standard);
    let denied: ModelPolicy = ModelPolicy::from_lists(&[], &["codex/astra".parse().unwrap()], None);
    let named = plan("implement.review", "codex/astra", Effort::High);
    let error = check(&standard, &named, &denied).unwrap_err();
    assert!(
        error.contains("\"implement.review\": reviewer 1 (codex/astra at effort high)"),
        "{error}"
    );
    assert!(
        error.contains("model codex/astra is not allowed"),
        "{error}"
    );

    let capped = ModelPolicy::from_lists(&[], &[], Some(Effort::Medium));
    let error = check(&standard, &named, &capped).unwrap_err();
    assert!(
        error.contains("reviewer 1 (codex/astra at effort high)"),
        "{error}"
    );
    assert!(
        error.contains("exceeds the configured maximum medium"),
        "{error}"
    );
    let stored = |_: &str| ReviewerCheck::Stored;
    let held = standard.check_reviewer_plan(&named, (&capped, PolicyReach::Full), stored);
    assert!(
        held.is_err(),
        "a stored reviewer is still held to the policy"
    );
}
