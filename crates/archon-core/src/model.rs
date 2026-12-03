//! Model selection vocabulary shared with Aether: a provider-qualified model
//! and a reasoning effort. Serialized exactly as Aether's protocol does, so
//! the same value can be handed to `create_agent` unchanged.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::ArchonError;
use crate::model_tier::{Tier, TierChoice};

/// `provider/model`, e.g. `claude-code/opus` or `codex/astra`. Serializes as
/// Aether's `{provider, model}` object; also deserializes from the string form
/// so config files and MCP arguments can write `"claude-code/opus"`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

impl ModelRef {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        let this = Self {
            provider: provider.into(),
            model: model.into(),
        };
        debug_assert!(!this.provider.is_empty() && !this.model.is_empty());
        this
    }
}

impl fmt::Display for ModelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

impl FromStr for ModelRef {
    type Err = ArchonError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some((provider, model)) = s.split_once('/') else {
            return Err(ArchonError::Invalid(format!(
                "model {s:?} must be written provider/model"
            )));
        };
        if provider.is_empty() || model.is_empty() {
            return Err(ArchonError::Invalid(format!(
                "model {s:?} has an empty provider or model"
            )));
        }
        Ok(Self::new(provider, model))
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ModelRefWire {
    Text(String),
    Object { provider: String, model: String },
}

impl<'de> Deserialize<'de> for ModelRef {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        match ModelRefWire::deserialize(de)? {
            ModelRefWire::Text(text) => text.parse().map_err(serde::de::Error::custom),
            ModelRefWire::Object { provider, model } => format!("{provider}/{model}")
                .parse()
                .map_err(serde::de::Error::custom),
        }
    }
}

/// Not derived: the schema names both shapes `Deserialize` accepts, the
/// `provider/model` string and the `{provider, model}` object it writes.
impl schemars::JsonSchema for ModelRef {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ModelRef".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "`provider/model`, e.g. `claude-code/opus`. Written as Aether's \
                `{provider, model}` object; read from that object or from the string.",
            "anyOf": [
                {"type": "string", "pattern": "^[^/]+/.+$"},
                {
                    "type": "object",
                    "properties": {
                        "provider": {"type": "string", "minLength": 1},
                        "model": {"type": "string", "minLength": 1}
                    },
                    "required": ["provider", "model"]
                }
            ]
        })
    }
}

/// Aether's effort scale; the wire spelling is snake_case (`x_high`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(transform = crate::protocol::schema::AlsoReads("xhigh"))]
pub enum Effort {
    Low,
    Medium,
    High,
    #[serde(alias = "xhigh")]
    XHigh,
    Max,
}

impl FromStr for Effort {
    type Err = ArchonError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "x_high" | "xhigh" => Ok(Self::XHigh),
            "max" => Ok(Self::Max),
            other => Err(ArchonError::Invalid(format!(
                "effort {other:?} is not one of low, medium, high, x_high, max"
            ))),
        }
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "x_high",
            Self::Max => "max",
        };
        f.write_str(s)
    }
}

/// How every agent Archon prompts sizes an effort, from the cheapest up. The
/// orchestrator prompt and every stage contract carry it word for word.
pub const EFFORT_RUBRIC: &str = "`low` for lookups, listing, formatting, mechanical edits \
and reviews of trivial or small low-risk diffs; `medium` for routine changes and reviews of \
ordinary diffs; `high` for non-trivial design, risky diffs and reviews of shared code; `x_high` \
for hard reasoning, such as root-causing a regression, concurrency or security analysis, or \
a fix that failed twice. Take the cheapest that fits.";

/// How a lead's contract states efforts. Decided as its spawn is reserved,
/// from `[models] effort_sizing`, and stored with the request it shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortContract {
    /// 1.6.3's default: a planned reviewer effort is a floor; no rubric.
    Floor,
    /// The effort rubric: efforts are defaults the lead sizes to the task,
    /// so only a planned reviewer's model is held.
    Rubric,
}

impl EffortContract {
    /// The contract `[models] effort_sizing` asks for.
    pub fn of(effort_sizing: bool) -> Self {
        match effort_sizing {
            true => Self::Rubric,
            false => Self::Floor,
        }
    }

    /// Whether the contract carries the rubric.
    pub fn sized(self) -> bool {
        self == Self::Rubric
    }
}

/// What the orchestrator chose for one agent: model and effort are
/// mandatory, mirroring Aether's `delegate`, which inherits neither.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelChoice {
    pub model: ModelRef,
    pub effort: Effort,
    /// Set when the choice asked for a tier; `model` is its resolution and
    /// is resolved again at dispatch. `None` is an exact pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<TierChoice>,
}

impl ModelChoice {
    /// An exact pin of `model`.
    pub fn pinned(model: ModelRef, effort: Effort) -> Self {
        Self {
            model,
            effort,
            tier: None,
        }
    }

    /// Follow a plan entry moved from `was` to `now`: a copy still on `was`'s
    /// model takes `now`'s, and its tier too unless the copy set its own.
    pub fn follow(&mut self, was: &ModelChoice, now: &ModelChoice) {
        if self.model != was.model {
            return;
        }
        if self.tier == was.tier {
            self.tier = now.tier.clone();
        }
        self.model = now.model.clone();
    }

    /// The model and effort alone, as evidence and Aether compare them.
    pub fn without_tier(&self) -> Self {
        Self::pinned(self.model.clone(), self.effort)
    }

    /// This choice with the `model` and `effort` a steer names. A named model
    /// is an exact pin, which no tier resolves to another model later.
    pub fn steered(&self, model: Option<&ModelRef>, effort: Option<Effort>) -> Self {
        let steered = match model {
            Some(model) => Self::pinned(model.clone(), effort.unwrap_or(self.effort)),
            None => Self {
                effort: effort.unwrap_or(self.effort),
                ..self.clone()
            },
        };
        debug_assert!(model.is_none_or(|m| *m == steered.model && steered.tier.is_none()));
        debug_assert!(model.is_some() || steered.model == self.model);
        steered
    }
}

impl fmt::Display for ModelChoice {
    /// `model effort`, and the tier it resolved when it asked for one.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.model, self.effort)?;
        match &self.tier {
            Some(tier) => write!(f, " ({tier})"),
            None => Ok(()),
        }
    }
}

/// A [`ModelChoice`] as a request gives it: an exact `model`, or a `tier`
/// (optionally on `provider`) that Archon resolves from Aether's catalog.
/// `effort` may be left out, and the stage's default effort stands in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelChoiceDraft {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

impl From<ModelChoice> for ModelChoiceDraft {
    /// A tiered choice drafts its tier again, so it is resolved anew.
    fn from(choice: ModelChoice) -> Self {
        let effort = Some(choice.effort);
        match choice.tier {
            Some(tier) => Self {
                tier: Some(tier.requested),
                provider: tier.provider,
                effort,
                ..Self::default()
            },
            None => Self {
                model: Some(choice.model),
                effort,
                ..Self::default()
            },
        }
    }
}

/// What a draft names: exactly one of a model or a tier.
enum Pick {
    Model(ModelRef),
    Tier(Tier, Option<String>),
}

impl ModelChoiceDraft {
    fn pick(self, stage: &str) -> Result<(Pick, Option<Effort>), ArchonError> {
        let pick = match (self.model, self.tier, self.provider) {
            (Some(model), None, None) => Pick::Model(model),
            (None, Some(tier), provider) => Pick::Tier(tier, provider),
            (Some(_), None, Some(_)) => {
                return Err(ArchonError::Invalid(format!(
                    "model_plan {stage:?}: `provider` goes with `tier`; a `model` names its own"
                )));
            }
            (Some(_), Some(_), _) => {
                return Err(ArchonError::Invalid(format!(
                    "model_plan {stage:?}: give `model` or `tier`, not both"
                )));
            }
            (None, None, _) => {
                return Err(ArchonError::Invalid(format!(
                    "model_plan {stage:?}: each choice needs a `model` or a `tier`"
                )));
            }
        };
        Ok((pick, self.effort))
    }
}

/// A [`ModelPlan`] as a request gives it, keyed like it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct ModelPlanDraft(pub std::collections::BTreeMap<String, Vec<ModelChoiceDraft>>);

impl From<ModelPlan> for ModelPlanDraft {
    fn from(plan: ModelPlan) -> Self {
        Self(
            plan.0
                .into_iter()
                .map(|(stage, choices)| (stage, choices.into_iter().map(Into::into).collect()))
                .collect(),
        )
    }
}

impl ModelPlanDraft {
    /// The plan with each missing effort set to `default_for(key)` and each
    /// tier resolved by `tier_model(key, slot, tier, provider)`, `slot` the
    /// choice's 0-based place under its key; `None` from `default_for` names a
    /// key the caller already found to be no stage.
    pub fn resolve(
        self,
        default_for: impl Fn(&str) -> Option<Effort>,
        mut tier_model: impl FnMut(
            &str,
            usize,
            Tier,
            Option<&str>,
        ) -> Result<(ModelRef, TierChoice), ArchonError>,
    ) -> Result<ModelPlan, ArchonError> {
        let mut plan = ModelPlan::default();
        for (stage, drafts) in self.0 {
            let mut choices = Vec::with_capacity(drafts.len());
            for (slot, draft) in drafts.into_iter().enumerate() {
                let (pick, effort) = draft.pick(&stage)?;
                let effort = effort
                    .or_else(|| default_for(&stage))
                    .unwrap_or(Effort::Medium);
                choices.push(match pick {
                    Pick::Model(model) => ModelChoice::pinned(model, effort),
                    Pick::Tier(tier, provider) => {
                        let (model, tier) = tier_model(&stage, slot, tier, provider.as_deref())?;
                        ModelChoice {
                            model,
                            effort,
                            tier: Some(tier),
                        }
                    }
                });
            }
            plan.0.insert(stage, choices);
        }
        Ok(plan)
    }
}

/// Optional explanations of the orchestrator's per-stage choices.
pub type ModelReasons = std::collections::BTreeMap<String, String>;

pub const MAX_MODEL_REASON_CHARS: usize = 300;

/// Length is checked at both the MCP and daemon boundaries.
pub fn check_reason_lengths(reasons: &ModelReasons) -> Result<(), crate::ArchonError> {
    for (stage, reason) in reasons {
        if reason.chars().count() > MAX_MODEL_REASON_CHARS || reason.contains(['\n', '\r']) {
            return Err(crate::ArchonError::Invalid(format!(
                "model_reasons stage {stage:?} must be one line of at most {MAX_MODEL_REASON_CHARS} characters"
            )));
        }
    }
    Ok(())
}

/// Per-stage choices for one pipeline run, keyed by stage id. A fan-out
/// stage lists one choice per parallel agent; every other stage lists one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct ModelPlan(pub std::collections::BTreeMap<String, Vec<ModelChoice>>);

/// Ends the `model_plan` and `model_reasons` key (`<stage>.review`) naming the
/// reviewers a stage delegates; stage ids hold no `.`.
pub const REVIEWERS_KEY_SUFFIX: &str = ".review";

/// `error` naming reviewer `slot` of `key` when `key` is a reviewer plan, so
/// a tier no model serves says which reviewer asked for it.
pub fn in_reviewer_slot(
    key: &str,
    slot: usize,
    error: crate::error::ArchonError,
) -> crate::error::ArchonError {
    if !key.ends_with(REVIEWERS_KEY_SUFFIX) {
        return error;
    }
    error.with_detail(&format!("in model_plan {key:?}, reviewer {}", slot + 1))
}

/// The key naming the reviewers `stage` delegates.
pub fn reviewers_key(stage: &str) -> String {
    format!("{stage}{REVIEWERS_KEY_SUFFIX}")
}

/// Ends the `model_plan` and `model_reasons` key (`<stage>.workers`) naming the
/// workers a stage lead may delegate to; stage ids hold no `.`.
pub const WORKERS_KEY_SUFFIX: &str = ".workers";

/// The key naming the workers `stage` may delegate to.
pub fn workers_key(stage: &str) -> String {
    format!("{stage}{WORKERS_KEY_SUFFIX}")
}

impl ModelPlan {
    /// The models the plan lets delegated reviewers run on; `None` leaves them free.
    pub fn reviewer_choices(&self) -> Option<&[ModelChoice]> {
        self.0
            .iter()
            .find(|(key, _)| key.ends_with(REVIEWERS_KEY_SUFFIX))
            .map(|(_, choices)| choices.as_slice())
    }

    pub fn choices_for(&self, stage_id: &str) -> Option<&[ModelChoice]> {
        self.0.get(stage_id).map(Vec::as_slice)
    }

    /// Each tiered choice resolved again by `tier_model(key, tier, provider)`,
    /// as at dispatch; exact pins stay as they are.
    pub fn resolve_tiers(
        &mut self,
        mut tier_model: impl FnMut(
            &str,
            Tier,
            Option<&str>,
        ) -> Result<(ModelRef, TierChoice), ArchonError>,
    ) -> Result<(), ArchonError> {
        let choices = self
            .0
            .iter_mut()
            .flat_map(|(key, c)| c.iter_mut().map(move |c| (key, c)));
        for (key, choice) in choices {
            let Some(asked) = &choice.tier else {
                continue;
            };
            let (model, tier) = tier_model(key, asked.requested, asked.provider.as_deref())?;
            debug_assert_eq!(tier.requested, asked.requested);
            choice.model = model;
            choice.tier = Some(tier);
        }
        Ok(())
    }

    /// Distinct providers named anywhere in the plan; a strict pipeline's
    /// cross-vendor nudge is checked against this.
    pub fn providers(&self) -> std::collections::BTreeSet<&str> {
        self.0
            .values()
            .flatten()
            .map(|c| c.model.provider.as_str())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_choices_reject_unknown_keys_with_the_key_named() {
        let error = serde_json::from_value::<ModelChoice>(serde_json::json!({
            "model": "codex/test", "effort": "high", "effrot": "low"
        }))
        .unwrap_err();
        assert!(error.to_string().contains("effrot"), "{error}");
    }

    #[test]
    fn parses_and_prints_model_refs() {
        let m: ModelRef = "claude-code/opus".parse().unwrap();
        assert_eq!(m.provider, "claude-code");
        assert_eq!(m.to_string(), "claude-code/opus");
        assert!("opus".parse::<ModelRef>().is_err());
        assert!("/opus".parse::<ModelRef>().is_err());
    }

    #[test]
    fn model_refs_deserialize_from_string_or_object() {
        let from_text: ModelRef = serde_json::from_str("\"codex/astra\"").unwrap();
        let from_object: ModelRef =
            serde_json::from_str(r#"{"provider":"codex","model":"astra"}"#).unwrap();
        assert_eq!(from_text, from_object);
        assert_eq!(
            serde_json::to_value(&from_text).unwrap(),
            serde_json::json!({"provider": "codex", "model": "astra"})
        );
        assert!(serde_json::from_str::<ModelRef>("\"astra\"").is_err());
    }

    #[test]
    fn a_plan_finds_the_reviewers_it_names() {
        let choice = |model: &str| ModelChoice {
            model: model.parse().unwrap(),
            effort: Effort::Low,
            tier: None,
        };
        let mut plan = ModelPlan::default();
        plan.0.insert("implement".into(), vec![choice("a/one")]);
        assert_eq!(plan.reviewer_choices(), None);
        plan.0
            .insert(reviewers_key("implement"), vec![choice("b/two")]);
        assert_eq!(plan.reviewer_choices(), Some(&[choice("b/two")][..]));
    }

    #[test]
    fn a_draft_names_a_model_or_a_tier_and_a_pin_stays_as_it_was() {
        let draft: ModelPlanDraft = serde_json::from_value(serde_json::json!({
            "build": [{"model": "a/one", "effort": "high"}],
            "review": [{"tier": "strongest", "provider": "b"}, {"tier": "fast"}],
        }))
        .unwrap();
        let mut asked = Vec::new();
        let plan = draft
            .resolve(
                |_| Some(Effort::Low),
                |_, _, tier, provider| {
                    asked.push((tier, provider.map(str::to_owned)));
                    let tier = TierChoice {
                        requested: tier,
                        provider: provider.map(str::to_owned),
                        resolved: tier,
                    };
                    Ok(("b/resolved".parse().unwrap(), tier))
                },
            )
            .unwrap();
        assert_eq!(
            asked,
            [(Tier::Strong, Some("b".into())), (Tier::Fast, None)]
        );
        let pin = &plan.choices_for("build").unwrap()[0];
        assert_eq!(
            pin,
            &ModelChoice::pinned("a/one".parse().unwrap(), Effort::High)
        );
        assert_eq!(
            serde_json::to_value(pin).unwrap(),
            serde_json::json!({"model": {"provider": "a", "model": "one"}, "effort": "high"}),
            "a pin serializes as before"
        );
        let reviewer = &plan.choices_for("review").unwrap()[0];
        assert_eq!(reviewer.effort, Effort::Low, "the stage default");
        assert_eq!(reviewer.tier.as_ref().unwrap().requested, Tier::Strong);
        for bad in [
            serde_json::json!({"s": [{"effort": "low"}]}),
            serde_json::json!({"s": [{"model": "a/one", "tier": "fast"}]}),
            serde_json::json!({"s": [{"model": "a/one", "provider": "a"}]}),
        ] {
            let draft: ModelPlanDraft = serde_json::from_value(bad).unwrap();
            let refused = draft.resolve(|_| None, |_, _, _, _| unreachable!());
            assert!(refused.is_err());
        }
    }

    #[test]
    fn a_choice_shows_the_tier_it_asked_for_beside_the_model_it_resolved() {
        let pinned = ModelChoice::pinned("p/m".parse().unwrap(), Effort::High);
        assert_eq!(pinned.to_string(), "p/m high");
        let tiered = ModelChoice {
            tier: Some(TierChoice {
                requested: Tier::Frontier,
                provider: None,
                resolved: Tier::Strong,
            }),
            ..pinned
        };
        assert_eq!(
            tiered.to_string(),
            "p/m high (tier frontier, fell back to strong)"
        );
    }

    #[test]
    fn a_steered_model_is_a_pin_no_tier_resolves_away_and_an_effort_keeps_the_tier() {
        let tiered = ModelChoice {
            model: "p/balanced".parse().unwrap(),
            effort: Effort::Medium,
            tier: Some(TierChoice {
                requested: Tier::Balanced,
                provider: None,
                resolved: Tier::Balanced,
            }),
        };
        let fast: ModelRef = "p/fast".parse().unwrap();
        let mut plan = ModelPlan::default();
        plan.0.insert(
            "answer".into(),
            vec![tiered.steered(Some(&fast), Some(Effort::Low))],
        );
        plan.resolve_tiers(|_, _, _| unreachable!("a steered model is not resolved again"))
            .unwrap();
        assert_eq!(
            plan.0["answer"],
            [ModelChoice::pinned(fast, Effort::Low)],
            "the steered model runs"
        );
        let retuned = tiered.steered(None, Some(Effort::High));
        assert_eq!(retuned.tier, tiered.tier, "an effort alone keeps the tier");
        assert_eq!(
            (retuned.model, retuned.effort),
            (tiered.model, Effort::High)
        );
    }

    #[test]
    fn a_stored_pinned_plan_reads_back_unchanged() {
        let stored = serde_json::json!({"build": [{"model": {"provider": "a", "model": "one"}, "effort": "low"}]});
        let mut plan: ModelPlan = serde_json::from_value(stored.clone()).unwrap();
        plan.resolve_tiers(|_, _, _| unreachable!("a pin is not resolved"))
            .unwrap();
        assert_eq!(serde_json::to_value(&plan).unwrap(), stored);
    }

    #[test]
    fn effort_matches_aether_wire_spelling() {
        assert_eq!(serde_json::to_string(&Effort::XHigh).unwrap(), "\"x_high\"");
        assert_eq!("xhigh".parse::<Effort>().unwrap(), Effort::XHigh);
        assert!("extreme".parse::<Effort>().is_err());
    }
}
