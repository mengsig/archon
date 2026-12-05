//! A light profile for reviewers without an explicit model plan.

use archon_core::config::ReviewConfig;
use archon_core::model::{Effort, ModelChoice, ModelRef};
use archon_core::model_tier::ModelCatalog;
use archon_core::policy::ModelPolicy;

/// [`governed_reviewer_rules`] with no item budget and no effort sizing.
pub fn reviewer_profile_rules(
    named: Option<&[ModelChoice]>,
    own: &ModelRef,
    policy: &ModelPolicy,
    profile: &ReviewConfig,
    catalog: &ModelCatalog,
) -> String {
    governed_reviewer_rules(named, own, policy, (profile, catalog), false, false)
}

/// Whether Aether can enforce a dollar budget on `provider`. Mirrors the
/// protocol rule of the Aether backend for connections named by their
/// protocol: only claude-code reports a dollar cost; codex reports tokens.
pub fn provider_reports_cost(provider: &str) -> bool {
    provider == "claude-code"
}

/// The reviewers' models for the stage's `own` model. Explicit `<stage>.review`
/// plans pin the reviewer model so the orchestrator can override; otherwise the
/// lead chooses the initial reviewer's model and effort from the allowed models,
/// sized to the change's risk and importance, and states one line of why. Under
/// an item budget (`governed`) only providers that report a dollar cost qualify.
pub fn governed_reviewer_rules(
    named: Option<&[ModelChoice]>,
    own: &ModelRef,
    policy: &ModelPolicy,
    (profile, catalog): (&ReviewConfig, &ModelCatalog),
    governed: bool,
    effort_sizing: bool,
) -> String {
    if let Some(choices) = named.filter(|choices| !choices.is_empty()) {
        return super::named_reviewer_rules(choices, policy.max_effort, effort_sizing);
    }
    let models = allowed_reviewer_models(own, policy, catalog, governed);
    if models.is_empty() {
        return format!(
            "- Delegate no reviewer: the model policy ({}) allows no model{}.\n",
            policy.describe(),
            if governed {
                " whose provider reports a dollar cost"
            } else {
                ""
            }
        );
    }
    let (effort, sizing) = profile_effort(profile.default_effort, policy.max_effort, effort_sizing);
    let listed: Vec<String> = models.iter().map(ToString::to_string).collect();
    let effort_rule = if effort_sizing {
        format!(" Default effort {effort}.{sizing}")
    } else {
        format!(" Give it effort {effort}.")
    };
    let preference = if profile.prefer_other_provider {
        format!(" (prefer another provider than `{own}` when available)")
    } else {
        String::new()
    };
    format!(
        "- Delegate every reviewer with role `reviewer`. Choose the initial reviewer's model \
         and effort from the allowed models ({}), sized to the change's risk and importance{preference}, and state one line of why in \
         your result.{effort_rule}\n",
        listed.join(", ")
    )
}

/// The unnamed reviewers' effort from `[review] default_effort`, within `cap`,
/// and the rule that sizes it, never below [`super::REVIEWER_EFFORT_FLOOR`] unless
/// `cap` is: with the rubric it is the default, in 1.6.3's floors a floor.
fn profile_effort(
    configured: Effort,
    cap: Option<Effort>,
    effort_sizing: bool,
) -> (String, String) {
    let effort = super::floored_reviewer_effort(configured, cap);
    if effort_sizing {
        assert!(
            cap.is_none_or(|cap| effort <= cap),
            "the default respects the cap"
        );
        let rule = super::reviewer_effort_rule(cap);
        let least = super::named_effort_least(effort);
        return (effort.to_string(), format!(" {rule}{least}"));
    }
    assert!(
        effort >= Effort::Medium || cap.is_some(),
        "only a cap lowers the floor"
    );
    (super::unnamed_reviewer_effort(effort, cap), String::new())
}

/// The models [`governed_reviewer_rules`] allows for reviewers, so the
/// lead's delegation policy bounds them alike; empty when none are allowed.
pub fn reviewer_models(
    named: Option<&[ModelChoice]>,
    own: &ModelRef,
    policy: &ModelPolicy,
    (_profile, catalog): (&ReviewConfig, &ModelCatalog),
    governed: bool,
) -> Vec<ModelRef> {
    if let Some(choices) = named.filter(|choices| !choices.is_empty()) {
        return choices.iter().map(|c| c.model.clone()).collect();
    }
    let models = allowed_reviewer_models(own, policy, catalog, governed);
    assert!(
        models.iter().all(|m| policy.permits_model(m)),
        "every allowed reviewer model is permitted by policy"
    );
    models
}

/// Every non-retired catalog model permitted by `policy` (and cost-reporting when
/// `governed`), falling back to an allowlisted/untiered model when none are placed.
fn allowed_reviewer_models(
    own: &ModelRef,
    policy: &ModelPolicy,
    catalog: &ModelCatalog,
    governed: bool,
) -> Vec<ModelRef> {
    let mut models: Vec<ModelRef> = catalog
        .models()
        .iter()
        .filter(|entry| !catalog.is_retired(&entry.model))
        .filter(|entry| policy.permits_model(&entry.model))
        .filter(|entry| catalog.picks_unasked(&entry.model, policy))
        .filter(|entry| !governed || provider_reports_cost(&entry.model.provider))
        .map(|entry| entry.model.clone())
        .collect();
    if models.is_empty()
        && let Some(placed) = unplaced_model(own, policy, catalog, governed)
    {
        models.push(placed);
    }
    models.sort();
    models.dedup();
    models
}

/// Why the reviewers owed cannot run under an item budget, `None` when they
/// can. Checked before any work, so the run does not fail after its commit.
pub fn governed_review_refusal(
    named: Option<&[ModelChoice]>,
    own: &ModelRef,
    policy: &ModelPolicy,
    (_profile, catalog): (&ReviewConfig, &ModelCatalog),
) -> Option<String> {
    let because = "an item budget is a dollar cap, and Aether refuses to delegate to a provider \
                   that reports no dollar cost";
    if let Some(choices) = named.filter(|choices| !choices.is_empty()) {
        let blind = choices
            .iter()
            .find(|choice| !provider_reports_cost(&choice.model.provider))?;
        return Some(format!(
            "required review cannot run: its reviewer model {} reports no dollar cost; \
             {because}; name a claude-code reviewer or drop the item budget",
            blind.model
        ));
    }
    if !allowed_reviewer_models(own, policy, catalog, true).is_empty() {
        return None;
    }
    Some(format!(
        "required review cannot run: no allowed model reports a \
         dollar cost; {because}; allow a claude-code model or drop the item budget"
    ))
}

/// The model to name when neither the catalog nor the policy places one:
/// the lead's own, else the first the allowlist permits. `governed` also
/// requires its provider to report a dollar cost.
fn unplaced_model(
    own: &ModelRef,
    policy: &ModelPolicy,
    catalog: &ModelCatalog,
    governed: bool,
) -> Option<ModelRef> {
    std::iter::once(own)
        .chain(policy.allow.iter().flatten())
        .chain(
            catalog
                .models()
                .iter()
                .filter(|m| m.tier.is_none())
                .map(|m| &m.model),
        )
        .find_map(|model| {
            let canonical = catalog.check(model).ok()?;
            (policy.permits_model(&canonical)
                && catalog.picks_unasked(&canonical, policy)
                && (!governed || provider_reports_cost(&canonical.provider)))
            .then_some(canonical)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::model::Effort;
    use archon_core::model_tier::{CatalogModel, Tier};

    fn catalog() -> ModelCatalog {
        ModelCatalog::new(
            [
                ("claude-code/sonnet", Tier::Balanced),
                ("codex/balanced", Tier::Balanced),
                ("codex/strong", Tier::Strong),
                ("third/fast", Tier::Fast),
            ]
            .into_iter()
            .map(|(name, tier)| CatalogModel {
                model: name.parse().unwrap(),
                tier: Some(tier),
                is_default: false,
            })
            .collect(),
        )
    }

    #[test]
    fn an_item_budget_keeps_reviewers_on_a_provider_that_reports_cost() {
        let own: ModelRef = "claude-code/sonnet".parse().unwrap();
        let config = ReviewConfig::default();
        let args = (&config, &catalog());
        let free = governed_reviewer_rules(None, &own, &ModelPolicy::default(), args, false, false);
        assert!(free.contains("codex/balanced"), "{free}");
        let governed =
            governed_reviewer_rules(None, &own, &ModelPolicy::default(), args, true, false);
        assert!(governed.contains("claude-code/sonnet"), "{governed}");
        assert!(!governed.contains("codex"), "{governed}");
    }

    #[test]
    fn a_codex_lead_may_fall_back_to_an_allowed_unplaced_claude_reviewer() {
        let own: ModelRef = "codex/balanced".parse().unwrap();
        let both = ModelPolicy::from_lists(
            &[
                "codex/balanced".parse().unwrap(),
                "claude-code/opus".parse().unwrap(),
            ],
            &[],
            None,
        );
        let config = ReviewConfig::default();
        let none = ModelCatalog::new(vec![CatalogModel {
            model: "claude-code/opus".parse().unwrap(),
            tier: None,
            is_default: false,
        }]);
        assert!(governed_review_refusal(None, &own, &both, (&config, &none)).is_none());
        let rules = governed_reviewer_rules(None, &own, &both, (&config, &none), true, false);
        assert!(rules.contains("claude-code/opus"), "{rules}");
    }

    #[test]
    fn a_budget_keeps_a_superseded_reviewer_whose_successor_cannot_serve() {
        let own: ModelRef = "codex/balanced".parse().unwrap();
        let config = ReviewConfig::default();
        for successor in ["codex/strong", "claude-code/denied"] {
            let denied = CatalogModel {
                model: "claude-code/denied".parse().unwrap(),
                tier: Some(Tier::Balanced),
                is_default: false,
            };
            let models = catalog().models().iter().cloned().chain([denied]).collect();
            let mut listed = ModelCatalog::new(models);
            listed.add_superseded(
                "claude-code/sonnet".parse().unwrap(),
                successor.parse().unwrap(),
            );
            let policy =
                ModelPolicy::from_lists(&[], &["claude-code/denied".parse().unwrap()], None);
            let args = (&config, &listed);
            assert!(
                governed_review_refusal(None, &own, &policy, args).is_none(),
                "{successor}"
            );
            let rules = governed_reviewer_rules(None, &own, &policy, args, true, false);
            assert!(rules.contains("claude-code/sonnet"), "{successor}: {rules}");
        }
    }

    #[test]
    fn a_budget_falls_back_to_a_superseded_lead_the_tier_cannot_place() {
        let own: ModelRef = "claude-code/old".parse().unwrap();
        let entry = |model: &str, tier| CatalogModel {
            model: model.parse().unwrap(),
            tier: Some(tier),
            is_default: false,
        };
        let mut listed = ModelCatalog::new(vec![
            entry("claude-code/old", Tier::Strong),
            entry("claude-code/new", Tier::Frontier),
        ]);
        listed.add_superseded(own.clone(), "claude-code/new".parse().unwrap());
        let config = ReviewConfig::default();
        let open = ModelPolicy::default();
        let args = (&config, &listed);
        assert!(governed_review_refusal(None, &own, &open, args).is_none());
        let models = reviewer_models(None, &own, &open, args, true);
        assert!(models.contains(&own), "{models:?}");
        let rules = governed_reviewer_rules(None, &own, &open, args, true, false);
        assert!(rules.contains("claude-code/old"), "{rules}");
    }

    #[test]
    fn review_is_refused_up_front_when_no_reviewer_reports_cost() {
        let own: ModelRef = "codex/balanced".parse().unwrap();
        let config = ReviewConfig::default();
        let only_codex = ModelPolicy::from_lists(&["codex/balanced".parse().unwrap()], &[], None);
        let args = (&config, &catalog());
        let why = governed_review_refusal(None, &own, &only_codex, args).expect("refused");
        assert!(why.contains("reports a dollar cost"), "{why}");
        assert!(governed_review_refusal(None, &own, &ModelPolicy::default(), args).is_none());
        let named = [ModelChoice {
            model: own.clone(),
            effort: Effort::Low,
            tier: None,
        }];
        let why = governed_review_refusal(Some(&named), &own, &ModelPolicy::default(), args)
            .expect("a named codex reviewer is refused");
        assert!(
            why.contains("codex/balanced reports no dollar cost"),
            "{why}"
        );
    }

    #[test]
    fn unnamed_reviewers_let_the_lead_choose_from_allowed_models() {
        let own: ModelRef = "claude-code/sonnet".parse().unwrap();
        let config = ReviewConfig {
            default_tier: Tier::Strong,
            default_effort: Effort::Medium,
            ..ReviewConfig::default()
        };
        for named in [None, Some(&[][..])] {
            let rules =
                reviewer_profile_rules(named, &own, &ModelPolicy::default(), &config, &catalog());
            assert!(
                rules.contains("Choose the initial reviewer's model and effort"),
                "{rules}"
            );
            assert!(rules.contains("state one line of why"), "{rules}");
            assert!(rules.contains("codex/balanced") && rules.contains("codex/strong"));
            assert!(rules.contains("role `reviewer`"));
        }
    }

    #[test]
    fn policy_always_bounds_allowed_reviewer_models_and_effort() {
        let own: ModelRef = "claude-code/sonnet".parse().unwrap();
        let mut config = ReviewConfig::default();
        let rules =
            reviewer_profile_rules(None, &own, &ModelPolicy::default(), &config, &catalog());
        assert!(rules.contains("Give it effort medium up to x_high"));
        assert!(
            rules.contains("high up to x_high when you rate the change's risk medium or high"),
            "a configured low effort is raised to the floor: {rules}"
        );
        config.default_effort = Effort::High;
        let policy =
            ModelPolicy::from_lists(&[], &["codex/balanced".parse().unwrap()], Some(Effort::Low));
        let rules = reviewer_profile_rules(None, &own, &policy, &config, &catalog());
        assert!(rules.contains("claude-code/sonnet"), "{rules}");
        assert!(!rules.contains("codex/balanced"), "{rules}");
        assert!(rules.contains("Give it effort low"), "{rules}");
    }

    #[test]
    fn explicit_review_plans_are_unchanged() {
        let own: ModelRef = "claude-code/sonnet".parse().unwrap();
        let named = [ModelChoice {
            model: own.clone(),
            effort: Effort::High,
            tier: None,
        }];
        let policy = ModelPolicy::default();
        let rules = reviewer_profile_rules(
            Some(&named),
            &own,
            &policy,
            &ReviewConfig::default(),
            &catalog(),
        );
        assert_eq!(
            rules,
            super::super::reviewer_model_rules(Some(&named), &own, &policy, false)
        );
        assert!(rules.contains("claude-code/sonnet at effort high"));
    }

    /// Off by default, a reviewer's effort is 1.4.12's floor; the opt-in makes
    /// it a default the rubric moves, for a named reviewer as for the profile.
    #[test]
    fn effort_sizing_turns_the_reviewer_floor_into_a_rubric_default() {
        let own: ModelRef = "claude-code/sonnet".parse().unwrap();
        let config = ReviewConfig::default();
        let policy = ModelPolicy::default();
        let rules = |sizing| {
            governed_reviewer_rules(None, &own, &policy, (&config, &catalog()), false, sizing)
        };
        let floored = rules(false);
        assert!(floored.contains("effort medium up to x_high, and high up to x_high when"));
        assert!(!floored.contains("rubric"), "{floored}");
        let sized = rules(true);
        assert!(
            sized.contains("security analysis; never above x_high, the model policy's cap"),
            "{sized}"
        );
        assert!(
            sized.contains("Default effort medium. That effort is"),
            "{sized}"
        );
        assert!(
            sized.contains("`medium` for an ordinary, small or trivial diff")
                && sized.contains("never below `medium`")
                && sized.contains(super::super::REASON_RULE)
        );
        assert!(
            !sized.contains("`low`"),
            "no reviewer below medium: {sized}"
        );
        assert!(
            !sized.contains("medium or higher"),
            "no floor under the opt-in: {sized}"
        );
        let named = [ModelChoice {
            model: own.clone(),
            effort: Effort::High,
            tier: None,
        }];
        let at = |sizing| {
            governed_reviewer_rules(
                Some(&named),
                &own,
                &policy,
                (&config, &catalog()),
                false,
                sizing,
            )
        };
        assert!(at(false).contains("claude-code/sonnet at effort high up to x_high"));
        assert!(at(false).contains("Each effort is a floor, never a ceiling"));
        assert!(at(true).contains("claude-code/sonnet at effort high. That effort is the default"));
        assert!(at(true).contains("An effort above `medium` named here is that reviewer's least"));
    }

    /// Every form of the profile's reviewer rule tells the effort rule it was
    /// rendered with, placed or not and capped or not, as 1.6.3 rendered it.
    #[test]
    fn a_profile_reviewer_rule_states_the_effort_rule_it_was_rendered_with() {
        use archon_core::model::EffortContract;
        let own: ModelRef = "claude-code/sonnet".parse().unwrap();
        let profile = ReviewConfig::default();
        let only_fast = ModelPolicy::from_lists(&["third/fast".parse().unwrap()], &[], None);
        let capped = ModelPolicy::from_lists(&[], &[], Some(Effort::Medium));
        // A rule names only a model the catalog lists: the lead's own, untiered.
        let untiered = ModelCatalog::new(vec![CatalogModel {
            model: own.clone(),
            tier: None,
            is_default: false,
        }]);
        let forms = [
            (ModelPolicy::default(), catalog(), "allowed models ("),
            (only_fast, catalog(), "allowed models (third/fast)"),
            (capped, catalog(), "effort medium."),
            (
                ModelPolicy::default(),
                untiered,
                "allowed models (claude-code/sonnet)",
            ),
        ];
        for (policy, catalog, form) in &forms {
            for sizing in [false, true] {
                let rules =
                    governed_reviewer_rules(None, &own, policy, (&profile, catalog), false, sizing);
                assert!(rules.contains(form), "{form:?} in {rules}");
                let stated = super::super::stated_effort_contract(&rules);
                assert_eq!(stated, Some(EffortContract::of(sizing)), "{rules}");
            }
        }
    }

    /// `[review] default_effort = "low"` is raised to medium, the reviewer
    /// floor, under the rubric and 1.6.3's floors alike; only a cap below the
    /// configured effort lowers it.
    #[test]
    fn a_low_review_default_is_raised_to_the_reviewer_floor() {
        let own: ModelRef = "claude-code/sonnet".parse().unwrap();
        let config = ReviewConfig {
            default_effort: Effort::Low,
            ..ReviewConfig::default()
        };
        let rules = |policy: &ModelPolicy, sizing| {
            governed_reviewer_rules(None, &own, policy, (&config, &catalog()), false, sizing)
        };
        let open = ModelPolicy::default();
        let sized = rules(&open, true);
        assert!(
            sized.contains("Default effort medium. That effort is the default"),
            "{sized}"
        );
        let low_cap = ModelPolicy::from_lists(&[], &[], Some(Effort::Low));
        let capped_low = rules(&low_cap, true);
        assert!(
            capped_low.contains("effort low. That effort is")
                && capped_low.contains("`low` only where the model policy caps efforts at low"),
            "a cap below the floor lowers it: {capped_low}"
        );
        let floored = rules(&open, false);
        assert!(
            floored.contains("effort medium up to x_high, and high up to x_high"),
            "{floored}"
        );
        assert!(!floored.contains("effort low"), "{floored}");
        let high = ReviewConfig {
            default_effort: Effort::High,
            ..ReviewConfig::default()
        };
        let capped = ModelPolicy::from_lists(&[], &[], Some(Effort::Medium));
        let sized = governed_reviewer_rules(None, &own, &capped, (&high, &catalog()), false, true);
        assert!(sized.contains("effort medium. That effort is"), "{sized}");
        let least = "An effort above `medium` named here is that reviewer's least";
        assert!(
            !sized.contains(least),
            "a cap at medium leaves no higher least: {sized}"
        );
        let open_high =
            governed_reviewer_rules(None, &own, &open, (&high, &catalog()), false, true);
        assert!(
            open_high.contains("effort high. That effort is"),
            "{open_high}"
        );
        assert!(
            open_high.contains(least),
            "an explicit high wins: {open_high}"
        );
    }

    fn assert_no_lookup_instruction(rules: &str) {
        assert!(!rules.contains("list_models"), "{rules}");
        assert!(!rules.contains("Prefer a provider other than"), "{rules}");
    }

    fn policy_allowing(models: &[&str]) -> ModelPolicy {
        let allow: Vec<ModelRef> = models.iter().map(|m| m.parse().unwrap()).collect();
        ModelPolicy::from_lists(&allow, &[], None)
    }

    fn single_fast_catalog() -> ModelCatalog {
        ModelCatalog::new(
            [
                ("codex/luna", Tier::Fast),
                ("claude-code/sonnet", Tier::Balanced),
                ("codex/sol", Tier::Balanced),
            ]
            .into_iter()
            .map(|(name, tier)| CatalogModel {
                model: name.parse().unwrap(),
                tier: Some(tier),
                is_default: false,
            })
            .collect(),
        )
    }

    #[test]
    fn single_fast_model_policy_resolves_to_that_model_without_lookup() {
        let own: ModelRef = "codex/luna".parse().unwrap();
        let policy = policy_allowing(&["codex/luna"]);
        let rules = reviewer_profile_rules(
            None,
            &own,
            &policy,
            &ReviewConfig::default(),
            &single_fast_catalog(),
        );
        assert!(rules.contains("allowed models (codex/luna)"), "{rules}");
        assert!(rules.contains("Give it effort medium up to x_high"));
        assert_no_lookup_instruction(&rules);
        assert!(!rules.contains("sonnet") && !rules.contains("sol"));
    }

    #[test]
    fn reviewer_defaults_never_pick_an_unnamed_antigravity_model() {
        let entry = |model: &str| CatalogModel {
            model: model.parse().unwrap(),
            tier: None,
            is_default: false,
        };
        let catalog = ModelCatalog::new(vec![
            entry("antigravity/gpt-oss-120b"),
            entry("antigravity/gemini-4-neon"),
        ]);
        let own: ModelRef = "antigravity/gemini-4-neon".parse().unwrap();
        let (open, config) = (ModelPolicy::default(), ReviewConfig::default());
        let models = reviewer_models(None, &own, &open, (&config, &catalog), false);
        assert_eq!(
            models,
            vec!["antigravity/gpt-oss-120b".parse().unwrap()],
            "only the secondary route serves unasked, never Neon"
        );
        let gemini_only = catalog.restricted(|m| m.model.model.starts_with("gemini"));
        assert_eq!(unplaced_model(&own, &open, &gemini_only, false), None);
        let named = policy_allowing(&["antigravity/gemini-4-neon"]);
        assert_eq!(unplaced_model(&own, &named, &gemini_only, false), Some(own));
    }

    #[test]
    fn unplaced_models_fall_back_to_a_permitted_one_never_a_lookup() {
        let own: ModelRef = "codex/luna".parse().unwrap();
        let config = ReviewConfig::default();
        for catalog in [ModelCatalog::default(), catalog()] {
            let policy = policy_allowing(&["codex/luna"]);
            let rules = reviewer_profile_rules(None, &own, &policy, &config, &catalog);
            assert!(rules.contains("Delegate no reviewer"), "{rules}");
            assert!(reviewer_models(None, &own, &policy, (&config, &catalog), false).is_empty());
        }
        let untiered = ModelCatalog::new(vec![CatalogModel {
            model: "third/other".parse().unwrap(),
            tier: None,
            is_default: false,
        }]);
        let rules = reviewer_profile_rules(
            None,
            &own,
            &policy_allowing(&["third/other"]),
            &config,
            &untiered,
        );
        assert!(rules.contains("allowed models (third/other)"), "{rules}");
        assert!(rules.contains("Give it effort medium up to x_high"));
        assert_no_lookup_instruction(&rules);
        let none = ModelPolicy {
            allow: Some(Default::default()),
            ..ModelPolicy::default()
        };
        let rules = reviewer_profile_rules(None, &own, &none, &config, &catalog());
        assert!(rules.contains("Delegate no reviewer"), "{rules}");
    }

    #[test]
    fn balanced_models_of_both_providers_are_offered_for_agent_choice() {
        let own: ModelRef = "claude-code/sonnet".parse().unwrap();
        let policy = policy_allowing(&["claude-code/sonnet", "codex/sol", "codex/luna"]);
        let rules = reviewer_profile_rules(
            None,
            &own,
            &policy,
            &ReviewConfig::default(),
            &single_fast_catalog(),
        );
        assert!(
            rules.contains("codex/sol") && rules.contains("claude-code/sonnet"),
            "{rules}"
        );
        assert!(rules.contains("prefer another provider than `claude-code/sonnet`"));
        let config = ReviewConfig {
            prefer_other_provider: false,
            ..ReviewConfig::default()
        };
        let rules = reviewer_profile_rules(None, &own, &policy, &config, &single_fast_catalog());
        assert!(!rules.contains("prefer another provider"));
        assert!(rules.contains("codex/sol") && rules.contains("claude-code/sonnet"));
    }

    #[test]
    fn repository_policy_narrows_the_global_one() {
        let own: ModelRef = "codex/luna".parse().unwrap();
        let global = policy_allowing(&["codex/luna", "codex/sol", "claude-code/sonnet"]);
        let config = ReviewConfig::default();
        let wide = reviewer_profile_rules(None, &own, &global, &config, &single_fast_catalog());
        assert!(wide.contains("claude-code/sonnet"), "{wide}");
        let narrowed = global.narrowed_by(&policy_allowing(&["codex/luna"]));
        let rules = reviewer_profile_rules(None, &own, &narrowed, &config, &single_fast_catalog());
        assert!(rules.contains("allowed models (codex/luna)"), "{rules}");
        assert_no_lookup_instruction(&rules);
        assert!(!rules.contains("sonnet") && !rules.contains("sol"));
    }

    #[test]
    fn all_permitted_models_in_catalog_are_available_to_the_lead() {
        let own: ModelRef = "claude-code/sonnet".parse().unwrap();
        let config = ReviewConfig {
            default_tier: Tier::Frontier,
            ..ReviewConfig::default()
        };
        let rules =
            reviewer_profile_rules(None, &own, &ModelPolicy::default(), &config, &catalog());
        assert!(rules.contains("codex/strong"), "{rules}");
        assert!(rules.contains("codex/balanced"), "{rules}");
        assert_no_lookup_instruction(&rules);
    }
}
