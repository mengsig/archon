//! `pipeline.toml` as parsed (ARCHITECTURE §8.2). Parsing is serde; the
//! cross-field rules live in [`PipelineSpec::validate`].

use std::collections::BTreeMap;
use std::path::PathBuf;

use archon_core::autonomy::ReviewLevel;
use archon_core::catalog::{
    Gate, Nudges, PipelineSource, PipelineSummary, StageKind, StageSummary, Tier, WorkspaceMode,
};
use archon_core::config::ReviewStrategy;
use archon_core::error::ArchonError;
use archon_core::model::{Effort, ModelPlan, ModelReasons};
use archon_core::run::{BUDGET_STAGE, RECOVERY_STAGE, SHIP_STEP};
use serde::{Deserialize, Serialize};

use crate::template;

pub const SCHEMA_VERSION: u32 = 1;
/// The stage the 1.0 built-ins ran their ship agent as; archond ships them now.
pub const RETIRED_SHIP_STAGE: &str = "ship";
/// Stage ids archond fails runs under for its own stops, which no stage may take.
pub const RESERVED_STAGE_IDS: [&str; 3] = [BUDGET_STAGE, SHIP_STEP, RECOVERY_STAGE];
pub const MAX_FAN_OUT: u32 = 16;
pub const MAX_LOOPS: u32 = 10;
/// 30 days. Stage agents get exactly the configured timeout; a larger one
/// is refused at load, never clamped.
pub const MAX_TIMEOUT_MINUTES: u32 = 30 * 24 * 60;
/// Bounds what one pipeline directory can make the daemon read per enqueue.
pub const MAX_STAGES: usize = 32;
pub const MIN_ROLES: usize = 2;
pub const MAX_ROLES: usize = 8;
/// Role names end up in branch and directory names; keep them short.
pub const MAX_ROLE_LEN: usize = 32;

/// Serialize writes a run's frozen snapshot, stages inserted by the
/// autonomy knobs included.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineFile {
    pub pipeline: PipelineHeader,
    #[serde(default)]
    pub nudges: Nudges,
    /// Missing entirely is a validation error, not a parse error, so the
    /// message can say what is wrong.
    #[serde(rename = "stage", default)]
    pub stages: Vec<StageSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineHeader {
    pub name: String,
    pub description: String,
    pub version: u32,
    #[serde(default)]
    pub workspace: WorkspaceMode,
    #[serde(default = "default_true")]
    pub requires_repo: bool,
    /// The review strategy archond froze into the run; `None` on a manifest
    /// from before strategies, which runs the legacy gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_strategy: Option<ReviewStrategy>,
    /// The review one of the pipeline's own stages holds, when its gates
    /// do not show it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<InStageReview>,
    /// Set when archond ships the run itself, with no ship agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ship: Option<DaemonShip>,
    /// `[pipeline.workers]`: what a delegating lead's workers run on when the
    /// item's plan names no `<stage>.workers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workers: Option<crate::workers::WorkersDefault>,
}

fn default_true() -> bool {
    true
}

/// `[pipeline.review]`: `stage` passes only with its review on record (§8.2),
/// at `level` unless the item's own level replaces it in the frozen manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InStageReview {
    pub level: ReviewLevel,
    pub stage: String,
}

/// `[pipeline.ship]`: once every stage passed, archond delivers the commits
/// `stage` described in its ship record (ARCHITECTURE §8.7). No agent ships.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonShip {
    pub stage: String,
}

/// Independent reviewers a `strict` in-stage review needs; `standard` needs one.
pub const STRICT_REVIEWERS: u32 = 3;

/// How many independent reviewers an in-stage review at `level` needs.
pub fn reviewers(level: ReviewLevel) -> u32 {
    match level {
        ReviewLevel::None => 0,
        ReviewLevel::Standard => 1,
        ReviewLevel::Strict => STRICT_REVIEWERS,
    }
}

/// What the stage holding a run's review must put on record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewDuty {
    /// Adaptive reviewers state their verdict in the final text.
    pub explicit_verdict: bool,
    /// The review runs verification roles under the item's review budget
    /// (`[review] strategy = "roles"`); always with `explicit_verdict`.
    pub role_based: bool,
    /// Independent reviewers that must pass the change; none at level `none`.
    pub reviewers: u32,
    /// Whether a reasoned `skipped` stands in for the one reviewer: only where
    /// a ship agent still judges it, as pipelines with a ship stage have.
    pub may_skip: bool,
    /// Whether the review is all its run does (a review-only run's lead, with
    /// reviewers): its result records the verdict, a fail included, through `complete_task`.
    pub records_verdict: bool,
}

/// What a stage owes on its result besides passing its gate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Owed {
    /// The review it holds for its run.
    pub review: Option<ReviewDuty>,
    /// Whether archond ships what its result's ship record describes.
    pub ship_record: bool,
    /// Its stage explicitly forbids reviewer children and a `review` record.
    pub refuses_review: bool,
}

impl Owed {
    pub(crate) fn has_record_gate(self) -> bool {
        self.ship_record || self.review.is_some()
    }

    /// Whether a stage must hand in a ship record or account for reviewers.
    pub fn requires_records(self) -> bool {
        self.ship_record || self.review.is_some_and(|duty| duty.reviewers > 0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "StageToml")]
pub struct StageSpec {
    pub id: String,
    pub kind: StageKind,
    pub prompt: String,
    pub fan_out: u32,
    pub gate: Gate,
    pub timeout_minutes: u32,
    /// The effort a plan gets for this stage when it names none; a higher one
    /// needs a stated reason.
    pub effort: Effort,
    /// The lowest tier a tier-only choice for this stage may be routed to;
    /// unset, the tier the choice asks for is the floor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_tier: Option<Tier>,
    /// The tier a stage the model plan leaves out is given, within policy;
    /// unset, it gets the pipeline's default choice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
    /// Allows child delegation even with guarded tools; Archon tool exposure
    /// still follows the item’s tools mode.
    pub allow_delegation: bool,
    /// Whether this stage forbids reviewers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewers: Option<ReviewerPolicy>,
    /// The worker default carried from the stage's source, else the header's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workers: Option<crate::workers::StageWorkers>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nudge: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_fail: Option<OnFail>,
    /// A team stage's role names, one worker each, in merge order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    /// Extra prompt text for a team role, appended verbatim to its prompt.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub role_prompts: BTreeMap<String, String>,
    /// The earlier work stage whose swarm plan gives this team stage its
    /// roles at run time; until then it has none and [`MAX_ROLES`] slots.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roles_from: Option<String>,
    /// How a test stage's gate reads the scenarios its result lists.
    #[serde(skip_serializing_if = "Scenarios::is_lenient")]
    pub scenarios: Scenarios,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewerPolicy {
    Never,
}

/// `scenarios` on a test stage: whether archond fails its gate on the
/// scenario list itself, or leaves product defects to the report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scenarios {
    /// The agent's verdict alone decides; failed scenarios land in the report.
    #[default]
    Lenient,
    /// Every listed scenario must pass, and none the manifest names be missing.
    Strict,
}

impl Scenarios {
    fn is_lenient(&self) -> bool {
        *self == Self::Lenient
    }
}

/// A `[[stage]]` table as written: an omitted `fan_out` is one agent, or
/// one per role on a team stage.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StageToml {
    id: String,
    kind: StageKind,
    prompt: String,
    #[serde(default)]
    fan_out: Option<u32>,
    #[serde(default)]
    gate: Gate,
    #[serde(default = "default_timeout")]
    timeout_minutes: u32,
    #[serde(default = "default_effort")]
    effort: Effort,
    #[serde(default)]
    min_tier: Option<Tier>,
    #[serde(default)]
    tier: Option<Tier>,
    #[serde(default)]
    allow_delegation: bool,
    #[serde(default)]
    reviewers: Option<ReviewerPolicy>,
    #[serde(default)]
    workers: Option<crate::workers::StageWorkers>,
    #[serde(default)]
    nudge: Option<String>,
    #[serde(default)]
    on_fail: Option<OnFail>,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    role_prompts: BTreeMap<String, String>,
    #[serde(default)]
    roles_from: Option<String>,
    #[serde(default)]
    scenarios: Scenarios,
}

impl From<StageToml> for StageSpec {
    fn from(raw: StageToml) -> Self {
        let implied = match raw.kind {
            StageKind::Team if raw.roles.is_empty() && raw.roles_from.is_some() => MAX_ROLES as u32,
            StageKind::Team => u32::try_from(raw.roles.len()).unwrap_or(u32::MAX),
            _ => 1,
        };
        Self {
            id: raw.id,
            kind: raw.kind,
            prompt: raw.prompt,
            fan_out: raw.fan_out.unwrap_or(implied),
            gate: raw.gate,
            timeout_minutes: raw.timeout_minutes,
            effort: raw.effort,
            min_tier: raw.min_tier,
            tier: raw.tier,
            allow_delegation: raw.allow_delegation,
            reviewers: raw.reviewers,
            workers: raw.workers,
            nudge: raw.nudge,
            on_fail: raw.on_fail,
            roles: raw.roles,
            role_prompts: raw.role_prompts,
            roles_from: raw.roles_from,
            scenarios: raw.scenarios,
        }
    }
}

impl StageSpec {
    /// Whether the manifest forbids reviewer children and a review record.
    pub fn refuses_review(&self) -> bool {
        self.reviewers == Some(ReviewerPolicy::Never)
    }

    /// A team stage whose roles a planner has not assigned yet.
    pub fn awaits_roles(&self) -> bool {
        self.kind == StageKind::Team && self.roles_from.is_some() && self.roles.is_empty()
    }

    /// How many model choices a plan may list for this stage: one per agent,
    /// or up to [`MAX_ROLES`] for a team whose roles a plan assigns.
    pub fn choice_limit(&self) -> u32 {
        match self.roles_from {
            Some(_) => MAX_ROLES as u32,
            None => self.fan_out,
        }
    }
}

fn default_timeout() -> u32 {
    120
}

fn default_effort() -> Effort {
    Effort::Medium
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnFail {
    /// An earlier stage to re-enter with `{{feedback}}`.
    pub goto: String,
    pub max_loops: u32,
    /// Which failures loop; unset, every one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<LoopWhen>,
}

/// The failures of a stage that take its `on_fail` loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopWhen {
    /// Only one where a failing agent's result lists a finding with
    /// `"fault": "environment"`: any other fails the run at the stage.
    EnvironmentFinding,
}

impl LoopWhen {
    /// Whether the failed group `failing` takes the loop: one of its members
    /// settled a readable `fail` whose findings name the environment. A
    /// verdict that reads as neither pass nor fail takes none, whatever it lists.
    pub(crate) fn applies(self, failing: &[&archon_core::run::StageRun]) -> bool {
        use archon_core::run::{StageState, Verdict};
        match self {
            Self::EnvironmentFinding => failing.iter().any(|member| {
                member.state == StageState::Completed
                    && crate::gate::verdict_of(member) == Verdict::Fail
                    && member.verdict_names_environment()
            }),
        }
    }
}

/// A loaded, validated pipeline with its prompt templates in memory.
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineSpec {
    pub file: PipelineFile,
    pub source: PipelineSource,
    /// `None` for built-ins.
    pub dir: Option<PathBuf>,
    /// Prompt file name to its template text.
    pub prompts: BTreeMap<String, String>,
}

/// Built-in pipelines whose reviews use the evidence and distinct-head round rules;
/// a run keeps its original name when steered onto a reviewed build stage.
pub fn uses_explicit_reviews(pipeline: &str) -> bool {
    matches!(pipeline, "adaptive" | "direct")
}

/// The built-in quick build: its lead builds, alone or with workers, and
/// Archon ships its commits. It holds no review; reviewed work runs on `adaptive`.
pub const BUILD_ONLY_PIPELINE: &str = "direct";

impl PipelineSpec {
    pub fn name(&self) -> &str {
        &self.file.pipeline.name
    }

    pub fn stage(&self, id: &str) -> Option<&StageSpec> {
        self.file.stages.iter().find(|s| s.id == id)
    }

    pub fn stage_index(&self, id: &str) -> Option<usize> {
        self.file.stages.iter().position(|s| s.id == id)
    }

    /// `pipeline.toml` text for this spec, stages inserted by autonomy
    /// knobs included; loading it yields the same [`PipelineFile`].
    pub fn manifest(&self) -> Result<String, ArchonError> {
        let text = toml::to_string(&self.file).map_err(|e| {
            ArchonError::Pipeline(format!(
                "pipeline {:?} does not serialize: {e}",
                self.name()
            ))
        })?;
        debug_assert!(toml::from_str::<PipelineFile>(&text).is_ok_and(|f| f == self.file));
        Ok(text)
    }

    /// Enforce every load-time rule of ARCHITECTURE §8.2, given the
    /// directory name it was found under. Errors name the stage and field.
    pub fn validate(&self, dir_name: &str) -> Result<(), ArchonError> {
        let stages = &self.file.stages;
        match (
            self.validate_header(dir_name),
            check_stage_count(stages.len()),
        ) {
            (Err(header), Err(count)) => return Err(invalid(format!("{header}; {count}"))),
            (Err(header), Ok(())) => return Err(header),
            (Ok(()), Err(count)) => return Err(count),
            (Ok(()), Ok(())) => {}
        }
        for (index, stage) in stages.iter().enumerate() {
            self.validate_stage(index, stage)
                .map_err(|e| invalid(format!("stage {:?}: {e}", stage.id)))?;
        }
        validate_propose_placement(stages)?;
        validate_ship_placement(stages, self.file.pipeline.workspace)?;
        validate_team_names(stages)?;
        self.validate_review()?;
        self.validate_workers()?;
        self.validate_daemon_ship()
    }

    /// Whether a run writes anywhere but its own worktree: archond ships it,
    /// a ship agent pushes, or a team merges role branches.
    pub fn delivers(&self) -> bool {
        self.file.pipeline.ship.is_some()
            || self
                .file
                .stages
                .iter()
                .any(|s| matches!(s.kind, StageKind::Ship | StageKind::Team))
    }

    /// Whether a stage forbids reviewers and the run has neither a declared
    /// review nor a gated review stage of its own.
    pub fn forbids_item_review(&self) -> bool {
        let stages = &self.file.stages;
        self.file.pipeline.review.is_none()
            && stages.iter().any(StageSpec::refuses_review)
            && !stages
                .iter()
                .any(|s| s.kind == StageKind::Review && s.gate != Gate::None)
    }

    /// Whether a run only reviews: one of its stages holds the review, and
    /// nothing is delivered (a `review` item of an existing pull request).
    pub fn reviews_only(&self) -> bool {
        self.file.pipeline.review.is_some() && !self.delivers()
    }

    /// Whether `stage` holds the review the pipeline declares.
    pub fn holds_review(&self, stage: &StageSpec) -> bool {
        self.review_duty(stage).is_some()
    }

    /// What `stage` owes as the run's review; `None` when another stage
    /// holds it or the pipeline declares none.
    pub fn review_duty(&self, stage: &StageSpec) -> Option<ReviewDuty> {
        let review = self.file.pipeline.review.as_ref()?;
        if review.stage != stage.id {
            return None;
        }
        let explicit_verdict = uses_explicit_reviews(self.name());
        let roles = explicit_verdict
            && self.file.pipeline.review_strategy == Some(ReviewStrategy::Roles)
            && review.level != ReviewLevel::None;
        let reviewers = if roles {
            crate::review::roles::min_roles(review.level) as u32
        } else {
            reviewers(review.level)
        };
        let ship_agent = self.file.stages.iter().any(|s| s.kind == StageKind::Ship);
        let duty = ReviewDuty {
            explicit_verdict,
            role_based: roles,
            reviewers,
            may_skip: ship_agent && reviewers == 1,
            // At level `none` nothing is reviewed, so there is no verdict to record.
            records_verdict: !self.delivers() && reviewers > 0,
        };
        assert!(
            !(duty.may_skip && duty.records_verdict),
            "a ship agent delivers"
        );
        assert!(
            !duty.role_based || duty.reviewers > 0,
            "roles run only when review is owed"
        );
        Some(duty)
    }

    /// Whether this run's review runs verification roles under the item's
    /// review budget: a delivered draft then ends the stage, never re-enters it.
    pub fn verifies_with_roles(&self) -> bool {
        self.file.pipeline.review.is_some()
            && uses_explicit_reviews(self.name())
            && self.file.pipeline.review_strategy == Some(ReviewStrategy::Roles)
    }

    /// Freeze `strategy` into a run's manifest where its pipeline's review
    /// takes one (adaptive and direct); other pipelines keep their own gate.
    pub fn freeze_review_strategy(&mut self, strategy: ReviewStrategy) {
        if uses_explicit_reviews(self.name()) {
            self.file.pipeline.review_strategy.get_or_insert(strategy);
        }
    }

    /// The effort a plan key gets when it names none: a stage's, or, for the
    /// reviewers key, that of the stage holding the review. `None`: no such key.
    pub fn default_effort(&self, key: &str) -> Option<Effort> {
        if let Some(stage) = self.stage(key) {
            return Some(stage.effort);
        }
        if let Some(effort) = self.workers_default_effort(key) {
            return Some(effort);
        }
        let holder = key.strip_suffix(archon_core::model::REVIEWERS_KEY_SUFFIX)?;
        let declared = self.file.pipeline.review.as_ref()?;
        (declared.stage == holder).then(|| self.stage(holder).map(|s| s.effort))?
    }

    /// The lowest tier a tier-only choice for plan key `key` asking for
    /// `requested` may be routed to: the stage's `min_tier`, never above
    /// `requested`. A reviewers key and an unknown one get `requested`.
    pub fn tier_floor(&self, key: &str, requested: Tier) -> Tier {
        let floor = self
            .stage(key)
            .and_then(|stage| stage.min_tier)
            .map_or(requested, |min| min.min(requested));
        debug_assert!(
            floor <= requested,
            "a floor never exceeds the tier asked for"
        );
        floor
    }

    /// Whether `key` may stand in a plan or its reasons: a stage, the
    /// reviewers key or a stage's workers key.
    pub fn is_plan_key(&self, key: &str) -> bool {
        self.stage(key).is_some()
            || self.reviewers_key().as_deref() == Some(key)
            || self.workers_stage(key).is_some()
    }

    /// The stage and reviewers keys this pipeline takes, for an error that
    /// names them; each stage's `<stage>.workers` key is also taken.
    pub fn plan_keys(&self) -> String {
        let mut keys: Vec<String> = self.file.stages.iter().map(|s| s.id.clone()).collect();
        keys.extend(self.reviewers_key());
        keys.join(", ")
    }

    /// Refuse a `plan` key that is neither a stage, the reviewers key nor a
    /// workers key, more reviewer choices than the strictest review runs, and
    /// more worker choices than a lead is given.
    pub fn check_plan_keys(&self, plan: &ModelPlan) -> Result<(), ArchonError> {
        let reviewers = self.reviewers_key();
        if let Some(extra) = plan.0.keys().find(|key| !self.is_plan_key(key)) {
            if self.forbids_item_review()
                && extra.ends_with(archon_core::model::REVIEWERS_KEY_SUFFIX)
            {
                return Err(ArchonError::Invalid(format!(
                    "model_plan names {extra:?}, but pipeline {:?} only builds and takes no \
                     reviewers; use `adaptive` for reviewed work",
                    self.name()
                )));
            }
            return Err(ArchonError::Invalid(format!(
                "model_plan names stage {extra:?}, which pipeline {:?} does not have \
                 (stages: {}); a stage's workers take `<stage>.workers`",
                self.name(),
                self.plan_keys()
            )));
        }
        crate::workers::check_worker_counts(plan)?;
        let listed = reviewers
            .as_ref()
            .and_then(|key| plan.choices_for(key))
            .map_or(0, <[_]>::len);
        if listed > STRICT_REVIEWERS as usize {
            return Err(ArchonError::Invalid(format!(
                "model_plan lists {listed} reviewer choices; a review has at most {STRICT_REVIEWERS}"
            )));
        }
        Ok(())
    }

    /// The `model_plan` key naming the reviewers the declared review delegates.
    pub fn reviewers_key(&self) -> Option<String> {
        let review = self.file.pipeline.review.as_ref()?;
        Some(archon_core::model::reviewers_key(&review.stage))
    }

    /// What `stage` owes on its result besides passing its gate.
    pub fn owed(&self, stage: &StageSpec) -> Owed {
        let records = self.ship_record_stage();
        let ship_record = records.is_some_and(|records| records.id == stage.id);
        Owed {
            review: self.review_duty(stage),
            ship_record,
            refuses_review: stage.refuses_review(),
        }
    }

    /// The stage whose result carries the ship record archond delivers.
    pub fn ship_record_stage(&self) -> Option<&StageSpec> {
        let ship = self.file.pipeline.ship.as_ref()?;
        let stage = self.stage(&ship.stage);
        debug_assert!(stage.is_some(), "validated: [pipeline.ship] names a stage");
        stage
    }

    /// Drop a 1.0 item's model choice and reason for the ship agent this built-in no
    /// longer has; `true` when any went. User pipelines and run snapshots keep theirs.
    pub fn drop_retired_ship(
        &self,
        plan: &mut archon_core::plan_origin::PlannedPlan,
        reasons: Option<&mut ModelReasons>,
    ) -> bool {
        let shipped_by_daemon = self.file.pipeline.ship.is_some();
        if self.source != PipelineSource::Builtin
            || !shipped_by_daemon
            || self.stage(RETIRED_SHIP_STAGE).is_some()
        {
            return false;
        }
        let choice = plan.remove_key(RETIRED_SHIP_STAGE);
        let reason = reasons.is_some_and(|r| r.remove(RETIRED_SHIP_STAGE).is_some());
        assert!(!plan.0.contains_key(RETIRED_SHIP_STAGE), "removed above");
        assert!(
            self.ship_record_stage().is_some(),
            "validated: archond ships a record"
        );
        choice || reason
    }

    /// Drop old reviewer choices, origins and reasons when the run forbids
    /// item review. Returns whether anything was removed.
    pub fn drop_unheld_reviewers(
        &self,
        plan: &mut archon_core::plan_origin::PlannedPlan,
        reasons: Option<&mut ModelReasons>,
    ) -> bool {
        if !self.forbids_item_review() {
            return false;
        }
        let suffix = archon_core::model::REVIEWERS_KEY_SUFFIX;
        let dropped = plan.remove_keys_ending_with(suffix);
        let dropped_reasons = reasons.is_some_and(|reasons| {
            let before = reasons.len();
            reasons.retain(|key, _| !key.ends_with(suffix));
            debug_assert!(!reasons.keys().any(|key| key.ends_with(suffix)));
            reasons.len() != before
        });
        debug_assert!(!plan.0.keys().any(|key| key.ends_with(suffix)));
        dropped || dropped_reasons
    }

    /// A declared review is held by one work stage, at any level: the item's
    /// own level decides how many reviewers that stage delegates to.
    fn validate_review(&self) -> Result<(), ArchonError> {
        let Some(review) = &self.file.pipeline.review else {
            return Ok(());
        };
        let refuse = |why: &str| Err(invalid(format!("[pipeline.review] {why}")));
        let Some(index) = self.stage_index(&review.stage) else {
            return refuse(&format!("stage {:?} names no stage", review.stage));
        };
        let stage = &self.file.stages[index];
        if stage.refuses_review() {
            return refuse(&format!(
                "stage {:?} declares reviewers = \"never\"",
                stage.id
            ));
        }
        // A work stage is one agent: `validate_stage` refuses its fan-out.
        if stage.kind != StageKind::Work {
            return refuse(&format!("stage {:?} must be a work stage", stage.id));
        }
        debug_assert_eq!(stage.fan_out, 1, "validated: one agent per work stage");
        Ok(())
    }

    /// archond ships a worktree's commits as one agent's result describes
    /// them, and only where no ship agent does.
    fn validate_daemon_ship(&self) -> Result<(), ArchonError> {
        let Some(ship) = &self.file.pipeline.ship else {
            return Ok(());
        };
        let refuse = |why: &str| Err(invalid(format!("[pipeline.ship] {why}")));
        if self.file.pipeline.workspace != WorkspaceMode::Worktree {
            return refuse("needs workspace = \"worktree\": archond ships a branch's commits");
        }
        if let Some(agent) = self.file.stages.iter().find(|s| s.kind == StageKind::Ship) {
            return refuse(&format!(
                "cannot be combined with ship stage {:?}: either archond ships or an agent does",
                agent.id
            ));
        }
        let Some(index) = self.stage_index(&ship.stage) else {
            return refuse(&format!("stage {:?} names no stage", ship.stage));
        };
        let stage = &self.file.stages[index];
        let one_agent = matches!(
            stage.kind,
            StageKind::Work | StageKind::Review | StageKind::Test
        ) && stage.fan_out == 1;
        if !one_agent {
            return refuse(&format!(
                "stage {:?} must be a work, review or test stage with one agent: its result is the ship record",
                stage.id
            ));
        }
        let commits = |s: &&StageSpec| matches!(s.kind, StageKind::Work | StageKind::Team);
        if let Some(later) = self.file.stages[index + 1..].iter().find(commits) {
            return refuse(&format!(
                "stage {:?} must come after stage {:?}, which can still commit: the record names the commits that ship",
                stage.id, later.id
            ));
        }
        Ok(())
    }

    fn validate_header(&self, dir_name: &str) -> Result<(), ArchonError> {
        let header = &self.file.pipeline;
        if header.name != dir_name {
            return Err(invalid(format!(
                "[pipeline] name {:?} must equal its directory name {dir_name:?}",
                header.name
            )));
        }
        if !valid_id(&header.name) {
            return Err(invalid(format!(
                "[pipeline] name {:?} must match [a-z0-9-]+",
                header.name
            )));
        }
        if header.version != SCHEMA_VERSION {
            return Err(invalid(format!(
                "[pipeline] version {} is not supported (only {SCHEMA_VERSION} exists)",
                header.version
            )));
        }
        if header.workspace == WorkspaceMode::Worktree && !header.requires_repo {
            return Err(invalid(
                "[pipeline] workspace = \"worktree\" needs requires_repo = true",
            ));
        }
        Ok(())
    }

    /// Rules for one stage; `index` is its position, for `goto` and
    /// `previous.*` ordering. Errors omit the stage id; the caller adds it.
    fn validate_stage(&self, index: usize, stage: &StageSpec) -> Result<(), String> {
        if !valid_id(&stage.id) {
            return Err("id must match [a-z0-9-]+".into());
        }
        if self.stage_index(&stage.id) != Some(index) {
            return Err("id is used by more than one stage".into());
        }
        if takes_reserved_id(stage) {
            return Err(reserved_stage_id(&stage.id));
        }
        validate_roles(stage)?;
        self.validate_roles_from(index, stage)?;
        if let (Some(tier), Some(min)) = (stage.tier, stage.min_tier)
            && tier < min
        {
            return Err(format!("tier {tier} is below min_tier {min}"));
        }
        if !(1..=MAX_FAN_OUT).contains(&stage.fan_out) {
            return Err(format!("fan_out must be between 1 and {MAX_FAN_OUT}"));
        }
        self.validate_kind(stage)?;
        if !(1..=MAX_TIMEOUT_MINUTES).contains(&stage.timeout_minutes) {
            return Err(format!(
                "timeout_minutes must be between 1 and {MAX_TIMEOUT_MINUTES} (30 days), got {}",
                stage.timeout_minutes
            ));
        }
        if let Some(on_fail) = &stage.on_fail {
            self.validate_on_fail(index, on_fail)?;
        }
        self.validate_prompt(index, stage)
    }

    /// `roles_from` names an earlier single-agent `work` stage, the planner,
    /// and no other team stage takes its roles from the same one.
    fn validate_roles_from(&self, index: usize, stage: &StageSpec) -> Result<(), String> {
        let Some(planner) = &stage.roles_from else {
            return Ok(());
        };
        let Some(at) = self.stage_index(planner).filter(|at| *at < index) else {
            return Err(format!(
                "roles_from = {planner:?} must name an earlier stage"
            ));
        };
        let planner_stage = &self.file.stages[at];
        if planner_stage.kind != StageKind::Work || planner_stage.fan_out != 1 {
            return Err(format!(
                "roles_from = {planner:?} must name a work stage with one agent"
            ));
        }
        let shared = self.file.stages[..index]
            .iter()
            .any(|s| s.roles_from.as_ref() == Some(planner));
        if shared {
            return Err(format!(
                "another team stage already takes its roles from {planner:?}"
            ));
        }
        Ok(())
    }

    /// The team stage whose roles stage `planner_id` assigns with its plan.
    pub fn assigned_by(&self, planner_id: &str) -> Option<&StageSpec> {
        let mut teams = self.file.stages.iter();
        teams.find(|s| s.kind == StageKind::Team && s.roles_from.as_deref() == Some(planner_id))
    }

    /// What the stage's kind allows: fan-out, a gate, and the workspace.
    fn validate_kind(&self, stage: &StageSpec) -> Result<(), String> {
        let team = stage.kind == StageKind::Team;
        if stage.fan_out > 1 && !team && !stage.kind.allows_fan_out() {
            return Err(format!(
                "fan_out > 1 is refused for {:?} stages: parallel agents would write one worktree",
                stage.kind
            ));
        }
        if stage.gate != Gate::None && !stage.kind.allows_gate() {
            return Err("a gate is only allowed on review, test or report stages".into());
        }
        if team && self.file.pipeline.workspace != WorkspaceMode::Worktree {
            return Err(
                "a team stage gives each role its own git worktree, so it needs workspace = \"worktree\""
                    .into(),
            );
        }
        let judges = matches!(stage.kind, StageKind::Review | StageKind::Test);
        if judges && stage.gate == Gate::None {
            return Err(
                "a review or test stage needs gate = \"all_pass\", \"majority\" or \"any\": with no gate its verdict is ignored"
                    .into(),
            );
        }
        if stage.scenarios == Scenarios::Strict
            && (stage.kind != StageKind::Test || stage.fan_out != 1)
        {
            return Err(
                "scenarios = \"strict\" needs a test stage with one agent, which lists every scenario it ran"
                    .into(),
            );
        }
        if stage.kind == StageKind::Design
            && self.file.pipeline.workspace != WorkspaceMode::Worktree
        {
            return Err(
                "a design stage edits and commits code, so it needs workspace = \"worktree\""
                    .into(),
            );
        }
        let writes_reports = matches!(stage.kind, StageKind::Propose | StageKind::Report);
        if writes_reports && self.file.pipeline.workspace == WorkspaceMode::RepoReadonly {
            return Err(
                "propose and report stages write .archon/reports/ into the workspace, so they need workspace = \"worktree\" or \"scratch\""
                    .into(),
            );
        }
        Ok(())
    }

    fn validate_on_fail(&self, index: usize, on_fail: &OnFail) -> Result<(), String> {
        match self.stage_index(&on_fail.goto) {
            Some(target) if target < index => {}
            Some(_) => {
                return Err(format!(
                    "on_fail.goto {:?} must name an earlier stage",
                    on_fail.goto
                ));
            }
            None => return Err(format!("on_fail.goto {:?} names no stage", on_fail.goto)),
        }
        if on_fail.max_loops > MAX_LOOPS {
            return Err(format!("on_fail.max_loops must be at most {MAX_LOOPS}"));
        }
        if on_fail.when.is_none() {
            return Ok(());
        }
        // Only a gated verdict lists findings; a team also fails on its merge.
        let stage = &self.file.stages[index];
        if stage.gate == Gate::None || stage.kind == StageKind::Team {
            return Err(
                "on_fail.when reads a failing verdict's findings, so it needs a gated stage \
                 that is no team"
                    .into(),
            );
        }
        Ok(())
    }

    fn validate_prompt(&self, index: usize, stage: &StageSpec) -> Result<(), String> {
        if !valid_file_name(&stage.prompt) {
            return Err(format!(
                "prompt {:?} must be a plain file name in the pipeline directory",
                stage.prompt
            ));
        }
        let Some(text) = self.prompts.get(&stage.prompt) else {
            return Err(format!("prompt file {:?} does not exist", stage.prompt));
        };
        if text.trim().is_empty() {
            return Err(format!("prompt file {:?} is empty", stage.prompt));
        }
        let names =
            template::placeholders(text).map_err(|e| format!("prompt {:?}: {e}", stage.prompt))?;
        for name in names {
            let team_only = template::TEAM_VARIABLES.contains(&name.as_str());
            if team_only && stage.kind != StageKind::Team {
                return Err(format!(
                    "prompt {:?} uses {{{{{name}}}}}, which only a team stage's prompt may use",
                    stage.prompt
                ));
            }
            if !team_only && !self.placeholder_known_at(&name, index) {
                return Err(format!(
                    "prompt {:?} uses unknown placeholder {{{{{name}}}}}; known: {}, previous.<earlier-stage>.summary, and in team stages {}",
                    stage.prompt,
                    template::KNOWN_VARIABLES.join(", "),
                    template::TEAM_VARIABLES.join(", ")
                ));
            }
        }
        Ok(())
    }

    /// A fixed variable, or `previous.<id>.summary` of a stage before `index`.
    fn placeholder_known_at(&self, name: &str, index: usize) -> bool {
        if template::KNOWN_VARIABLES.contains(&name) {
            return true;
        }
        template::previous_stage(name)
            .and_then(|id| self.stage_index(id))
            .is_some_and(|earlier| earlier < index)
    }

    pub fn summary(&self) -> PipelineSummary {
        let header = &self.file.pipeline;
        PipelineSummary {
            name: header.name.clone(),
            description: header.description.clone(),
            source: self.source,
            path: self.dir.clone(),
            workspace: header.workspace,
            requires_repo: header.requires_repo,
            nudges: self.file.nudges.clone(),
            stages: self
                .file
                .stages
                .iter()
                .map(|s| StageSummary {
                    id: s.id.clone(),
                    kind: s.kind,
                    fan_out: s.fan_out,
                    gate: s.gate,
                    timeout_minutes: s.timeout_minutes,
                    effort: s.effort,
                    nudge: s.nudge.clone(),
                    loops_to: s.on_fail.as_ref().map(|f| f.goto.clone()),
                    max_loops: s.on_fail.as_ref().map_or(0, |f| f.max_loops),
                    roles: s.roles.clone(),
                    roles_from: s.roles_from.clone(),
                    tier: s.tier,
                    delegates_reviewers: header
                        .review
                        .as_ref()
                        .is_some_and(|review| review.stage == s.id),
                })
                .collect(),
        }
    }
}

/// One to [`MAX_STAGES`] stages.
pub(crate) fn check_stage_count(count: usize) -> Result<(), ArchonError> {
    match count {
        0 => Err(invalid("at least one [[stage]] is required")),
        n if n > MAX_STAGES => Err(invalid(format!(
            "{n} stages is too many; a pipeline has at most {MAX_STAGES}"
        ))),
        _ => Ok(()),
    }
}

fn invalid(message: impl Into<String>) -> ArchonError {
    ArchonError::Pipeline(message.into())
}

/// Whether `stage` takes an id archond fails runs under for its own stops. A
/// `ship` stage is the pipeline's own ship agent: `validate_daemon_ship` keeps
/// it from sharing a run with the daemon's ship step, so the id is its own.
fn takes_reserved_id(stage: &StageSpec) -> bool {
    let ship_agent = stage.id == SHIP_STEP && stage.kind == StageKind::Ship;
    RESERVED_STAGE_IDS.contains(&stage.id.as_str()) && !ship_agent
}

fn reserved_stage_id(id: &str) -> String {
    format!(
        "id {id:?} is reserved for archond's own stops ({}); rename the stage, for example to {:?}",
        RESERVED_STAGE_IDS.join(", "),
        format!("{id}-stage"),
    )
}

/// Stage ids and pipeline names: `[a-z0-9-]+`, safe in roles, labels and
/// template variable names.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Role names: 1 to [`MAX_ROLE_LEN`] of `[a-z0-9-]`, starting and ending
/// alphanumeric with no `--`, so a worker branch
/// `<run branch>--<role>-<run8>-a<n>` parses back.
pub fn valid_role(role: &str) -> bool {
    let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let (Some(first), Some(last)) = (role.chars().next(), role.chars().last()) else {
        return false;
    };
    role.len() <= MAX_ROLE_LEN
        && alnum(first)
        && alnum(last)
        && role.chars().all(|c| alnum(c) || c == '-')
        && !role.contains("--")
}

/// `roles` and `role_prompts` belong to team stages only; a team stage
/// has [`MIN_ROLES`] to [`MAX_ROLES`] unique roles and one agent per role.
fn validate_roles(stage: &StageSpec) -> Result<(), String> {
    if stage.kind != StageKind::Team {
        if !stage.roles.is_empty() || !stage.role_prompts.is_empty() || stage.roles_from.is_some() {
            return Err(
                "roles, role_prompts and roles_from are only allowed on team stages".into(),
            );
        }
        return Ok(());
    }
    if stage.awaits_roles() {
        return validate_unassigned(stage);
    }
    if !(MIN_ROLES..=MAX_ROLES).contains(&stage.roles.len()) {
        return Err(format!(
            "a team stage needs {MIN_ROLES} to {MAX_ROLES} roles, found {}",
            stage.roles.len()
        ));
    }
    for (at, role) in stage.roles.iter().enumerate() {
        if !valid_role(role) {
            return Err(format!(
                "role {role:?} must be 1 to {MAX_ROLE_LEN} of [a-z0-9-], start and end with a letter or digit, and not contain \"--\""
            ));
        }
        if stage.roles[..at].contains(role) {
            return Err(format!("role {role:?} is listed more than once"));
        }
    }
    if usize::try_from(stage.fan_out).ok() != Some(stage.roles.len()) {
        return Err(format!(
            "fan_out = {} must equal the number of roles ({}); omit it to imply one agent per role",
            stage.fan_out,
            stage.roles.len()
        ));
    }
    match stage.role_prompts.keys().find(|r| !stage.roles.contains(r)) {
        Some(stray) => Err(format!(
            "role_prompts names {stray:?}, which is not in roles"
        )),
        None => Ok(()),
    }
}

/// A team stage waiting for a plan's roles: none listed, no prompts for
/// them, and the implied [`MAX_ROLES`] slots.
fn validate_unassigned(stage: &StageSpec) -> Result<(), String> {
    assert!(stage.awaits_roles(), "only an unassigned team stage");
    if !stage.role_prompts.is_empty() {
        return Err("role_prompts need roles; with roles_from the plan writes them".into());
    }
    if usize::try_from(stage.fan_out).ok() != Some(MAX_ROLES) {
        return Err(format!(
            "fan_out = {} is set by the plan roles_from names; omit it",
            stage.fan_out
        ));
    }
    Ok(())
}

/// Worker branches omit the stage and worker directories join stage and
/// role, so both must be unique across every team stage of a pipeline.
fn validate_team_names(stages: &[StageSpec]) -> Result<(), ArchonError> {
    let mut roles = BTreeMap::new();
    let mut dirs = BTreeMap::new();
    for stage in stages.iter().filter(|s| s.kind == StageKind::Team) {
        for role in &stage.roles {
            if let Some(other) = roles.insert(role.as_str(), stage.id.as_str()) {
                return Err(invalid(format!(
                    "role {role:?} is used by team stages {other:?} and {:?}; roles must be unique across a pipeline",
                    stage.id
                )));
            }
            let dir = crate::team::worker_dir(&stage.id, role);
            if let Some(other) = dirs.insert(dir.clone(), stage.id.as_str()) {
                return Err(invalid(format!(
                    "team stages {other:?} and {:?} would both put a worker in directory {dir:?}",
                    stage.id
                )));
            }
        }
    }
    debug_assert_eq!(roles.len(), dirs.len(), "one directory per role");
    Ok(())
}

/// A prompt must live directly in the pipeline directory: no separators and
/// no `..`, so a repository pipeline cannot read files outside its folder.
pub(crate) fn valid_file_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
        && name != "pipeline.toml"
}

/// At most one propose stage, and it must come first: it proposes what
/// every later stage does.
fn validate_propose_placement(stages: &[StageSpec]) -> Result<(), ArchonError> {
    let proposes: Vec<usize> = stages
        .iter()
        .enumerate()
        .filter(|(_, s)| matches!(s.kind, StageKind::Propose | StageKind::Design))
        .map(|(i, _)| i)
        .collect();
    match proposes.as_slice() {
        [] | [0] => Ok(()),
        [only] => Err(invalid(format!(
            "propose stage {:?} must be the first stage",
            stages[*only].id
        ))),
        _ => Err(invalid("at most one propose or design stage is allowed")),
    }
}

/// At most one ship stage, it must be last, and it needs a worktree to
/// commit in.
fn validate_ship_placement(
    stages: &[StageSpec],
    workspace: WorkspaceMode,
) -> Result<(), ArchonError> {
    let ships: Vec<usize> = stages
        .iter()
        .enumerate()
        .filter(|(_, s)| s.kind == StageKind::Ship)
        .map(|(i, _)| i)
        .collect();
    match ships.as_slice() {
        [] => Ok(()),
        [only] if *only + 1 == stages.len() && workspace == WorkspaceMode::Worktree => Ok(()),
        [only] if *only + 1 == stages.len() => {
            Err(invalid("a ship stage needs workspace = \"worktree\""))
        }
        [only] => Err(invalid(format!(
            "ship stage {:?} must be the last stage",
            stages[*only].id
        ))),
        _ => Err(invalid("at most one ship stage is allowed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_pipeline_file_parses() {
        for builtin in crate::builtin::BUILTINS {
            let text = builtin
                .file("pipeline.toml")
                .expect("pipeline.toml present");
            let parsed: PipelineFile =
                toml::from_str(text).unwrap_or_else(|e| panic!("{}: {e}", builtin.name));
            assert_eq!(parsed.pipeline.name, builtin.name);
            assert_eq!(parsed.pipeline.version, SCHEMA_VERSION);
            for stage in &parsed.stages {
                assert!(
                    builtin.file(&stage.prompt).is_some(),
                    "{}: missing prompt {}",
                    builtin.name,
                    stage.prompt
                );
            }
        }
    }

    fn frozen(
        name: &str,
        level: ReviewLevel,
        strategy: ReviewStrategy,
    ) -> (PipelineSpec, ReviewDuty) {
        let mut spec = crate::Catalog::builtin()
            .get(name)
            .expect("built-in")
            .clone();
        spec.file
            .pipeline
            .review
            .as_mut()
            .expect("declares review")
            .level = level;
        spec.freeze_review_strategy(strategy);
        spec.freeze_review_strategy(ReviewStrategy::Legacy);
        let stage = spec.file.stages[0].clone();
        let duty = spec
            .review_duty(&stage)
            .expect("the first stage holds the review");
        (spec, duty)
    }

    #[test]
    fn the_roles_strategy_sets_role_minimums_and_legacy_keeps_the_old_gate() {
        for (level, least) in [(ReviewLevel::Standard, 1), (ReviewLevel::Strict, 2)] {
            let (spec, roles) = frozen("adaptive", level, ReviewStrategy::Roles);
            assert!(roles.role_based && roles.explicit_verdict && spec.verifies_with_roles());
            assert_eq!(roles.reviewers, least, "{level:?}");
            let (spec, legacy) = frozen("adaptive", level, ReviewStrategy::Legacy);
            assert!(
                !legacy.role_based && !spec.verifies_with_roles(),
                "the first freeze holds"
            );
            assert_eq!(legacy.reviewers, reviewers(level));
        }
        let (_, none) = frozen("adaptive", ReviewLevel::None, ReviewStrategy::Roles);
        assert!(!none.role_based && none.reviewers == 0);
        let mut unfrozen = crate::Catalog::builtin().get("adaptive").unwrap().clone();
        unfrozen.file.pipeline.review.as_mut().unwrap().level = ReviewLevel::Standard;
        let stage = unfrozen.file.stages[0].clone();
        assert!(
            !unfrozen.review_duty(&stage).unwrap().role_based,
            "an old manifest runs legacy"
        );
    }

    #[test]
    fn a_stage_s_min_tier_lowers_its_floor_but_never_raises_it() {
        let stage: StageSpec = toml::from_str(
            "id = \"review\"\nkind = \"review\"\nprompt = \"review.md\"\nmin_tier = \"balanced\"",
        )
        .unwrap();
        assert_eq!(stage.min_tier, Some(Tier::Balanced));
        let mut spec = crate::Catalog::builtin().get("direct").unwrap().clone();
        let id = spec.file.stages[0].id.clone();
        assert_eq!(
            spec.tier_floor(&id, Tier::Frontier),
            Tier::Frontier,
            "unset: the tier asked for"
        );
        spec.file.stages[0].min_tier = Some(Tier::Balanced);
        assert_eq!(spec.tier_floor(&id, Tier::Frontier), Tier::Balanced);
        assert_eq!(
            spec.tier_floor(&id, Tier::Fast),
            Tier::Fast,
            "never above the request"
        );
        let reviewers = archon_core::model::reviewers_key(&id);
        assert_eq!(spec.tier_floor(&reviewers, Tier::Strong), Tier::Strong);
        assert!(toml::from_str::<PipelineFile>(&spec.manifest().unwrap()).is_ok());
    }
}
