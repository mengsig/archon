//! Which models the orchestrator may assign. The orchestrator chooses; this
//! decides whether the choice is allowed. Enforced by the daemon at enqueue,
//! at spawn and by the fleet watchdog (ARCHITECTURE §7.4).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::error::ArchonError;
use crate::model::{Effort, ModelChoice, ModelPlan, ModelRef, WORKERS_KEY_SUFFIX};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ModelPolicy {
    /// `None` allows any model; `Some(empty)` allows none (an empty
    /// intersection of global and repository allowlists).
    pub allow: Option<BTreeSet<ModelRef>>,
    pub deny: BTreeSet<ModelRef>,
    pub max_effort: Option<Effort>,
}

impl Default for ModelPolicy {
    fn default() -> Self {
        Self::from_lists(&[], &[], None)
    }
}

impl ModelPolicy {
    /// Build from config lists, where an empty `allow` means "any model".
    pub fn from_lists(allow: &[ModelRef], deny: &[ModelRef], max_effort: Option<Effort>) -> Self {
        let allow = (!allow.is_empty()).then(|| allow.iter().cloned().collect());
        Self {
            allow,
            deny: deny.iter().cloned().collect(),
            max_effort: Some(max_effort.unwrap_or(Effort::XHigh)),
        }
    }

    /// A repository may only narrow: its allowlist is intersected with this
    /// one, its deny list is added, and the lower effort cap wins.
    pub fn narrowed_by(&self, repo: &ModelPolicy) -> ModelPolicy {
        let allow = match (&self.allow, &repo.allow) {
            (None, other) | (other, None) => other.clone(),
            (Some(global), Some(local)) => Some(global.intersection(local).cloned().collect()),
        };
        let max_effort = match (self.max_effort, repo.max_effort) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let narrowed = ModelPolicy {
            allow,
            deny: self.deny.union(&repo.deny).cloned().collect(),
            max_effort,
        };
        debug_assert!(self.deny.is_subset(&narrowed.deny));
        narrowed
    }

    /// The same policy with every listed alias replaced by its canonical ID,
    /// so allow and deny compare against catalog-resolved choices.
    pub fn canonicalized(&self, aliases: &BTreeMap<ModelRef, ModelRef>) -> Self {
        let canon = |model: &ModelRef| aliases.get(model).unwrap_or(model).clone();
        let canonical = Self {
            allow: self
                .allow
                .as_ref()
                .map(|set| set.iter().map(canon).collect()),
            deny: self.deny.iter().map(canon).collect(),
            max_effort: self.max_effort,
        };
        debug_assert!(canonical.deny.len() <= self.deny.len());
        canonical
    }

    /// Whether the allowlist names `model` itself, which opts it in
    /// ([`crate::opt_in`]); an open policy names nothing.
    pub fn names_model(&self, model: &ModelRef) -> bool {
        self.allow.as_ref().is_some_and(|set| set.contains(model))
    }

    pub fn permits_model(&self, model: &ModelRef) -> bool {
        let allowed = self.allow.as_ref().is_none_or(|set| set.contains(model));
        allowed && !self.deny.contains(model)
    }

    /// What can be enforced before a catalog resolves provider-local aliases.
    pub fn check_pending_model(&self, choice: &ModelChoice) -> Result<(), ArchonError> {
        if self.deny.contains(&choice.model)
            || self
                .allow
                .as_ref()
                .is_some_and(|allowed| !allowed.iter().any(|m| m.provider == choice.model.provider))
        {
            return self.check(choice);
        }
        self.check_effort(choice.effort)
    }

    /// Refuse a choice outside the policy with an error that names what is
    /// allowed, so the orchestrator can correct itself.
    pub fn check(&self, choice: &ModelChoice) -> Result<(), ArchonError> {
        if !self.permits_model(&choice.model) {
            return Err(ArchonError::Policy(format!(
                "model {} is not allowed; allowed: {}",
                choice.model,
                self.describe_allowed()
            )));
        }
        self.check_effort(choice.effort)
    }

    /// Refuse an effort above the cap with the setting that can raise it.
    pub fn check_effort(&self, effort: Effort) -> Result<(), ArchonError> {
        if let Some(cap) = self.max_effort
            && effort > cap
        {
            return Err(ArchonError::Policy(format!(
                "effort {effort} exceeds the configured maximum {cap}; raise [models] max_effort to allow it"
            )));
        }
        Ok(())
    }

    pub fn check_plan(&self, plan: &ModelPlan) -> Result<(), ArchonError> {
        for (stage, choices) in &plan.0 {
            if choices.is_empty() && !stage.ends_with(WORKERS_KEY_SUFFIX) {
                return Err(ArchonError::Invalid(format!(
                    "model_plan stage {stage:?} lists no model"
                )));
            }
            for choice in choices {
                self.check(choice)
                    .map_err(|e| ArchonError::Policy(format!("stage {stage:?}: {e}")))?;
            }
        }
        Ok(())
    }

    pub fn describe_allowed(&self) -> String {
        let listed = match &self.allow {
            None => return "any model Aether lists".to_owned(),
            Some(set) if set.is_empty() => return "none (allowlists do not overlap)".to_owned(),
            Some(set) => set,
        };
        let permitted: Vec<String> = listed
            .iter()
            .filter(|m| !self.deny.contains(m))
            .map(ToString::to_string)
            .collect();
        if permitted.is_empty() {
            return "none (every allowed model is denied)".to_owned();
        }
        permitted.join(", ")
    }

    /// The whole policy in a phrase, for an agent that must choose within
    /// it: the models, the denied ones an open allowlist hides, the effort cap.
    pub fn describe(&self) -> String {
        let mut text = self.describe_allowed();
        if self.allow.is_none() && !self.deny.is_empty() {
            let denied: Vec<String> = self.deny.iter().map(ToString::to_string).collect();
            text.push_str(&format!(" except {}", denied.join(", ")));
        }
        if let Some(cap) = self.max_effort {
            text.push_str(&format!("; effort at most {cap}"));
        }
        assert!(!text.is_empty(), "a policy always says what it allows");
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_worker_list_is_not_a_missing_stage_model() {
        let policy = ModelPolicy::default();
        let mut plan = ModelPlan(BTreeMap::from([("build.workers".into(), Vec::new())]));
        assert!(policy.check_plan(&plan).is_ok());

        plan.0.insert("build".into(), Vec::new());
        let error = policy.check_plan(&plan).unwrap_err().to_string();
        assert!(error.contains("stage \"build\" lists no model"), "{error}");
    }

    fn m(s: &str) -> ModelRef {
        s.parse().unwrap()
    }

    fn choice(model: &str, effort: Effort) -> ModelChoice {
        ModelChoice {
            model: m(model),
            effort,
            tier: None,
        }
    }

    #[test]
    fn a_deferred_alias_must_pass_the_policy_after_canonicalization() {
        use crate::model_tier::{CatalogModel, ModelCatalog};
        let canonical = m("claude-code/claude-opus-5-5");
        let mut requested = choice("claude-code/opus", Effort::Medium);
        let policy = ModelPolicy::from_lists(&[], std::slice::from_ref(&canonical), None);
        let mut catalog = ModelCatalog::new(vec![CatalogModel {
            model: canonical.clone(),
            tier: None,
            is_default: false,
        }]);
        catalog.add_alias(requested.model.clone(), canonical);
        assert!(policy.check_pending_model(&requested).is_ok());
        requested.model = catalog.check(&requested.model).unwrap();
        assert!(policy.check(&requested).is_err());
    }

    #[test]
    fn a_configured_alias_deny_blocks_the_canonical_id() {
        let aliases = BTreeMap::from([(m("p/old"), m("p/new"))]);
        let policy = ModelPolicy::from_lists(&[], &[m("p/old")], None).canonicalized(&aliases);
        assert!(!policy.permits_model(&m("p/new")));
        assert!(policy.permits_model(&m("p/other")));
        assert!(policy.deny.contains(&m("p/new")));
    }

    #[test]
    fn allowlists_naming_an_alias_and_its_canonical_id_intersect() {
        let aliases = BTreeMap::from([(m("p/old"), m("p/new"))]);
        let global = ModelPolicy::from_lists(&[m("p/old")], &[], None).canonicalized(&aliases);
        let repo =
            ModelPolicy::from_lists(&[m("p/new"), m("p/x")], &[], None).canonicalized(&aliases);
        let effective = global.narrowed_by(&repo);
        assert!(effective.permits_model(&m("p/new")));
        assert!(!effective.permits_model(&m("p/x")));
        assert_eq!(effective.allow.as_ref().map(BTreeSet::len), Some(1));
    }

    #[test]
    fn empty_allowlist_permits_anything_not_denied() {
        let policy = ModelPolicy::from_lists(&[], &[m("codex/x")], None);
        assert!(
            policy
                .check(&choice("claude-code/opus", Effort::XHigh))
                .is_ok()
        );
        assert!(policy.check(&choice("codex/x", Effort::Low)).is_err());
    }

    #[test]
    fn allowlist_errors_name_the_allowed_models() {
        let policy = ModelPolicy::from_lists(&[m("claude-code/claude-opus-5-5")], &[], None);
        let err = policy
            .check(&choice("codex/x", Effort::High))
            .unwrap_err()
            .to_string();
        assert!(err.contains("claude-code/claude-opus-5-5"), "{err}");
    }

    #[test]
    fn repository_policy_only_narrows() {
        let global = ModelPolicy::from_lists(&[m("a/1"), m("b/2")], &[], Some(Effort::Max));
        let repo = ModelPolicy::from_lists(&[m("b/2"), m("c/3")], &[], Some(Effort::High));
        let eff = global.narrowed_by(&repo);
        assert!(eff.permits_model(&m("b/2")));
        assert!(!eff.permits_model(&m("a/1")));
        assert!(!eff.permits_model(&m("c/3")));
        assert_eq!(eff.max_effort, Some(Effort::High));

        let disjoint = ModelPolicy::from_lists(&[m("z/9")], &[], None);
        assert!(!global.narrowed_by(&disjoint).permits_model(&m("a/1")));
    }

    #[test]
    fn default_cap_refuses_max_and_explicit_max_allows_it() {
        let default = ModelPolicy::default();
        assert_eq!(default.max_effort, Some(Effort::XHigh));
        assert!(default.check(&choice("a/1", Effort::XHigh)).is_ok());
        let error = default
            .check(&choice("a/1", Effort::Max))
            .unwrap_err()
            .to_string();
        assert!(error.contains("maximum x_high"), "{error}");
        assert!(error.contains("[models] max_effort"), "{error}");
        let raised = ModelPolicy::from_lists(&[], &[], Some(Effort::Max));
        assert!(raised.check(&choice("a/1", Effort::Max)).is_ok());
    }

    #[test]
    fn effort_cap_is_enforced() {
        let policy = ModelPolicy::from_lists(&[], &[], Some(Effort::High));
        assert!(policy.check(&choice("a/1", Effort::High)).is_ok());
        assert!(policy.check(&choice("a/1", Effort::Max)).is_err());
    }

    #[test]
    fn a_description_names_every_limit_an_agent_must_choose_within() {
        let open = ModelPolicy::from_lists(&[], &[], None);
        assert_eq!(
            open.describe(),
            "any model Aether lists; effort at most x_high"
        );
        let denied = ModelPolicy::from_lists(&[], &[m("codex/x")], Some(Effort::High));
        assert_eq!(
            denied.describe(),
            "any model Aether lists except codex/x; effort at most high"
        );
        let listed = ModelPolicy::from_lists(&[m("a/1"), m("b/2")], &[m("b/2")], None);
        assert_eq!(listed.describe(), "a/1; effort at most x_high");
        let none = ModelPolicy::from_lists(&[m("b/2")], &[m("b/2")], None);
        assert_eq!(
            none.describe(),
            "none (every allowed model is denied); effort at most x_high"
        );
        assert_eq!(
            none.describe_allowed(),
            "none (every allowed model is denied)"
        );
    }
}
