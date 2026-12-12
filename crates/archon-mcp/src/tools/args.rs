//! Tool arguments to daemon requests. Each field is decoded on its own so an
//! error names the argument at fault; undeclared arguments are refused with
//! the list of accepted ones, taken from the tool's schema.

use std::num::NonZeroU64;
use std::path::PathBuf;

use archon_core::autonomy::AutonomyPatch;
use archon_core::cost::{CostGroup, CostQuery, DayBound};
use archon_core::error::ArchonError;
use archon_core::github::{GithubRepo, GithubThread};
use archon_core::id::QueueItemId;
use archon_core::model::{ModelPlanDraft, ModelReasons, check_reason_lengths};
use archon_core::model_evidence::ModelEvidenceQuery;
use archon_core::protocol::{
    EnqueueRequest, ItemPatch, ItemQuery, PauseTarget, RepoAdd, RepoRef, Request, StageQuery,
};
use archon_core::queue::QueueState;
use archon_core::repo::Repo;
use archon_core::tracked::{KEYED_TOOLS, check_key};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use super::{ToolDefinition, ToolError, definition};

mod initiatives;
mod lessons;
mod steer;

/// The request for `tool`, and the `idempotency_key` a keyed tool was given.
pub(super) fn to_request(
    tool: &str,
    arguments: Value,
) -> Result<(Request, Option<String>), ToolError> {
    let Some(definition) = definition(tool) else {
        return Err(ToolError(format!("unknown tool `{tool}`")));
    };
    let mut args = Args::new(definition, arguments)?;
    let key = idempotency_key(&mut args)?;
    let request = match query_request(tool, &mut args)? {
        Some(request) => request,
        None => action_request(tool, &mut args)?,
    };
    args.finish()?;
    Ok((request, key))
}

/// Only a keyed tool declares `idempotency_key`, so `Args` refuses it elsewhere.
fn idempotency_key(args: &mut Args) -> Result<Option<String>, ToolError> {
    if !KEYED_TOOLS.contains(&args.tool) {
        return Ok(None);
    }
    let Some(key) = args.optional::<String>("idempotency_key")? else {
        return Ok(None);
    };
    check_key(&key).map_err(|e| args.refusal(e))?;
    Ok(Some(key))
}

/// The tools that only read state.
fn query_request(tool: &str, args: &mut Args) -> Result<Option<Request>, ToolError> {
    let request = match tool {
        "message_orchestrator" => message_orchestrator(args)?,
        "publish_artifact" => Request::PublishArtifact {
            path: args.required_text("path")?,
            name: args.optional_text("name")?,
            caller: None,
        },
        "design_preview" => design_preview(args)?,
        "design_recipe" => Request::DesignRecipe { caller: None },
        "design_note" => design_note(args)?,
        "design_history" => {
            let id = args.optional_text("id")?;
            if id
                .as_deref()
                .is_some_and(|id| !archon_core::design::valid_note_id(id))
            {
                return Err(args.error("id", "must be a note ID such as D3"));
            }
            Request::DesignHistory { id, caller: None }
        }
        "submit_verdict" => Request::SubmitVerdict {
            summary: args.required_text("summary")?,
            structured: args.optional("structured")?,
            restating: args.optional("restating")?.unwrap_or(false),
            caller: None,
        },
        "list_artifacts" => Request::ListArtifacts {
            item: args.required("item")?,
        },
        "read_artifact" => Request::ReadArtifact {
            item: args.required("item")?,
            name: args.required_text("name")?,
            offset: args.optional("offset")?.unwrap_or(0),
            limit: args.optional("limit")?,
        },
        "list_pipelines" => Request::ListPipelines {
            repo: args.optional("repo")?,
            pipeline: args.optional_text("pipeline")?,
        },
        "list_repos" => Request::RepoList,
        "model_policy" => Request::ModelPolicy {
            repo: args.optional("repo")?,
        },
        "list_queue" => list_queue(args)?,
        "get_item" => Request::GetItem {
            item: args.required("item")?,
        },
        "get_stage" => get_stage(args)?,
        "queue_status" => Request::Status(Default::default()),
        "cost_report" => cost_report(args)?,
        "timing_report" => Request::TimingReport(archon_core::timing_report::TimingQuery {
            since: day_bound(args, "since")?,
            until: day_bound(args, "until")?,
        }),
        "model_evidence" => model_evidence(args)?,
        "request_status" => Request::RequestStatus {
            request: args.required("request")?,
        },
        _ => return Ok(None),
    };
    Ok(Some(request))
}

/// The tools that change state or talk to the operator.
fn action_request(tool: &str, args: &mut Args) -> Result<Request, ToolError> {
    let request = match tool {
        "register_repo" => register_repo(args)?,
        "enqueue" => Request::Enqueue(enqueue(args)?),
        "approve_intent" => Request::ApproveIntent(args.required("record")?),
        "update_item" => update_item(args)?,
        "cancel_item" => Request::CancelItem {
            item: args.required("item")?,
            reason: args.optional_text("reason")?,
        },
        "retry_item" => retry_item(args)?,
        "refresh_item" => Request::RefreshItem {
            item: args.required("item")?,
            model_plan: args.optional_plan("model_plan")?,
            model_reasons: args.optional_reasons()?,
            stage_timeouts: args.optional("stage_timeouts")?.unwrap_or_default(),
        },
        "pause" => Request::Pause(pause_target(args)?),
        "resume" => Request::Resume(pause_target(args)?),
        "resume_agent" => Request::ResumeAgent {
            agent: args.required("agent")?,
            message: args.required_text("message")?,
        },
        "fail_stage" => Request::FailStage {
            agent: args.required("agent")?,
            reason: args.required_text("reason")?,
        },
        "notify" => Request::Notify {
            kind: args.required("kind")?,
            text: args.required_text("text")?,
            item: args.optional("item")?,
        },
        "clear_notifications" => clear_notifications(args)?,
        "ask_operator" => ask_operator(args)?,
        "record_chat_answer" => Request::RecordChatAnswer {
            question: args.required("question")?,
            answer: args.required_text("answer")?,
            caller: None,
        },
        "withdraw_question" => Request::WithdrawQuestion {
            question: args.required("question")?,
            reason: args.required_text("reason")?,
            caller: None,
        },
        "publish_report" => publish_report(args)?,
        "autonomy_policy" => Request::Autonomy {
            repo: args.optional("repo")?,
        },
        "set_directive" => set_directive(args)?,
        "clear_directive" => clear_directive(args)?,
        "github_reply" => github_reply(args)?,
        "watch_repo" => Request::WatchRepo {
            repo: RepoRef(args.required_text("repo")?),
            interval_minutes: args.optional("interval_minutes")?,
            remove: args.optional("remove")?.unwrap_or(false),
        },
        "enqueue_initiative" => initiatives::enqueue_initiative(args)?,
        "update_initiative" => initiatives::update_initiative(args)?,
        "steer_item" => steer::steer_item(args)?,
        "record_lesson" => lessons::record_lesson(args)?,
        "settings" => Request::Settings {
            repo: args.optional("repo")?,
        },
        "guide" => Request::Guide {
            topic: args.required_text("topic")?,
        },
        "request_authority" => Request::RequestAuthority {
            action: args.required("action")?,
            utterance: args.required("utterance")?,
            quote: args.required_text("quote")?,
            reason: args.required_text("reason")?,
            caller: None,
        },
        "promote" => Request::Promote {
            repo: RepoRef(args.required_text("repo")?),
        },
        "request_merge" => Request::RequestMerge {
            item: args.required("item")?,
            reason: args.optional_text("reason")?,
        },
        other => unreachable!("`{other}` has a definition but no mapping"),
    };
    Ok(request)
}

/// The arguments of one call, consumed field by field.
struct Args {
    tool: &'static str,
    fields: Map<String, Value>,
}

impl Args {
    /// Refuses anything but an object and any undeclared argument, so a
    /// misspelt optional field is reported rather than silently ignored.
    fn new(definition: &'static ToolDefinition, arguments: Value) -> Result<Self, ToolError> {
        let tool = definition.name;
        let fields = match arguments {
            Value::Null => Map::new(),
            Value::Object(fields) => fields,
            other => {
                return Err(ToolError(format!(
                    "{tool}: arguments must be a JSON object, got {}",
                    json_type(&other)
                )));
            }
        };
        let accepted: Vec<&str> = definition.properties().collect();
        let unknown: Vec<&str> = fields
            .keys()
            .map(String::as_str)
            .filter(|key| !accepted.contains(key))
            .collect();
        if !unknown.is_empty() {
            let accepted = match accepted.is_empty() {
                true => "none".to_owned(),
                false => accepted.join(", "),
            };
            return Err(ToolError(format!(
                "{tool}: unknown argument(s) {}; accepted: {accepted}",
                quoted(&unknown)
            )));
        }
        let missing: Vec<&str> = definition
            .required()
            .filter(|key| fields.get(*key).is_none_or(Value::is_null))
            .collect();
        if !missing.is_empty() {
            return Err(ToolError(format!(
                "{tool}: missing required argument(s) {}",
                quoted(&missing)
            )));
        }
        Ok(Self { tool, fields })
    }

    fn error(&self, key: &str, why: impl std::fmt::Display) -> ToolError {
        ToolError(format!("{}: `{key}` {why}", self.tool))
    }

    /// A refusal of the arguments together, not of one of them.
    fn refusal(&self, why: impl std::fmt::Display) -> ToolError {
        ToolError(format!("{}: {why}", self.tool))
    }

    /// Absent and `null` are both "not given".
    fn optional<T: DeserializeOwned>(&mut self, key: &str) -> Result<Option<T>, ToolError> {
        match self.fields.remove(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => serde_json::from_value(value)
                .map(Some)
                .map_err(|e| self.error(key, format_args!("is invalid: {e}"))),
        }
    }

    fn required<T: DeserializeOwned>(&mut self, key: &str) -> Result<T, ToolError> {
        self.optional(key)?
            .ok_or_else(|| self.error(key, "is required"))
    }

    fn optional_text(&mut self, key: &str) -> Result<Option<String>, ToolError> {
        let Some(text) = self.optional::<String>(key)? else {
            return Ok(None);
        };
        match text.trim().is_empty() {
            true => Err(self.error(key, "must not be empty; omit it instead")),
            false => Ok(Some(text)),
        }
    }

    /// The knobs `autonomy` names; it names at least one.
    fn optional_autonomy(&mut self) -> Result<Option<AutonomyPatch>, ToolError> {
        let knobs = self.optional::<AutonomyPatch>("autonomy")?;
        match knobs {
            Some(knobs) if knobs.is_empty() => {
                Err(self.error("autonomy", "names no knob; omit it instead"))
            }
            knobs => Ok(knobs),
        }
    }

    fn required_text(&mut self, key: &str) -> Result<String, ToolError> {
        self.optional_text(key)?
            .ok_or_else(|| self.error(key, "is required and must not be empty"))
    }

    /// A plan naming at least one stage, each with at least one choice.
    fn optional_plan(&mut self, key: &str) -> Result<Option<ModelPlanDraft>, ToolError> {
        if let Some(field) = self.fields.get(key).and_then(undeclared_plan_field) {
            return Err(self.error(key, format_args!("has an unknown field {field}")));
        }
        let Some(plan) = self.optional::<ModelPlanDraft>(key)? else {
            return Ok(None);
        };
        if plan.0.is_empty() {
            return Err(self.error(key, "must name every stage of the pipeline; it is empty"));
        }
        if let Some((stage, _)) = plan.0.iter().find(|(_, choices)| choices.is_empty()) {
            return Err(self.error(key, format_args!("lists no model for stage {stage:?}")));
        }
        Ok(Some(plan))
    }

    fn optional_reasons(&mut self) -> Result<Option<ModelReasons>, ToolError> {
        let reasons = self.optional::<ModelReasons>("model_reasons")?;
        if let Some(reasons) = &reasons {
            check_reason_lengths(reasons).map_err(|e| self.error("model_reasons", e))?;
        }
        Ok(reasons)
    }

    fn optional_budget(&mut self, key: &str) -> Result<Option<f64>, ToolError> {
        let budget = self.optional::<f64>(key)?;
        match budget {
            Some(usd) if !(usd.is_finite() && usd > 0.0) => Err(self.error(
                key,
                format_args!("must be a positive dollar amount, got {usd}"),
            )),
            _ => Ok(budget),
        }
    }

    fn optional_path(&mut self, key: &str) -> Result<Option<PathBuf>, ToolError> {
        let path = self.optional::<PathBuf>(key)?;
        match &path {
            Some(p) if !p.is_absolute() => Err(self.error(
                key,
                format_args!(
                    "must be an absolute path, got {:?}",
                    p.display().to_string()
                ),
            )),
            _ => Ok(path),
        }
    }

    /// A list of non-empty strings; `[]` when absent.
    fn text_list(&mut self, key: &str) -> Result<Vec<String>, ToolError> {
        let list = self.optional::<Vec<String>>(key)?.unwrap_or_default();
        match list.iter().any(|entry| entry.trim().is_empty()) {
            true => Err(self.error(key, "must not contain empty strings")),
            false => Ok(list),
        }
    }

    /// Every argument was declared (checked in `new`), so one left over is a
    /// schema property this module forgot to map: a bug, reported loudly.
    fn finish(self) -> Result<(), ToolError> {
        let Some(key) = self.fields.keys().next() else {
            return Ok(());
        };
        debug_assert!(false, "`{}` declares `{key}` but never reads it", self.tool);
        Err(ToolError(format!(
            "{}: internal error: argument `{key}` is declared but not handled",
            self.tool
        )))
    }
}

/// The first field of a model choice, or of its `{provider, model}` object,
/// that the schema does not declare; serde alone would ignore it.
fn undeclared_plan_field(plan: &Value) -> Option<String> {
    let stages = plan.as_object()?.values().filter_map(Value::as_array);
    for choice in stages.flatten().filter_map(Value::as_object) {
        if let Some(key) = choice
            .keys()
            .find(|k| !matches!(k.as_str(), "model" | "tier" | "provider" | "effort"))
        {
            return Some(format!(
                "`{key}`; a choice is {{model or tier, provider, effort}}"
            ));
        }
        let model = choice.get("model").and_then(Value::as_object);
        let mut keys = model.into_iter().flat_map(Map::keys);
        if let Some(key) = keys.find(|k| !matches!(k.as_str(), "provider" | "model")) {
            return Some(format!("`{key}`; a model object is {{provider, model}}"));
        }
    }
    None
}

fn register_repo(args: &mut Args) -> Result<Request, ToolError> {
    let path = args.optional_path("path")?;
    let path = path.ok_or_else(|| args.error("path", "is required"))?;
    let name = args.optional_text("name")?;
    if let Some(name) = name.as_deref().filter(|n| !Repo::valid_name(n)) {
        return Err(args.error(
            "name",
            format_args!(
                "{name:?} is not a valid repository name: use letters, digits, `-`, `_` and `.`, \
                 at most 64 characters, not starting with `.`"
            ),
        ));
    }
    Ok(Request::RepoAdd(RepoAdd {
        path,
        name,
        ship: args.optional("ship")?,
        base_branch: args.optional_text("base_branch")?,
        default_pipeline: args.optional_text("default_pipeline")?,
        auto_merge: false,
        github_watch: false,
    }))
}

fn enqueue(args: &mut Args) -> Result<EnqueueRequest, ToolError> {
    let title = args.required_text("title")?;
    if title.contains('\n') {
        return Err(args.error("title", "must be a single line; put the details in `brief`"));
    }
    let model_plan = args.optional_plan("model_plan")?.unwrap_or_default();
    let mut request = EnqueueRequest {
        intent: args.optional("intent")?,
        onto: args.optional("onto")?,
        repo: args.optional("repo")?,
        pipeline: args.optional_text("pipeline")?,
        title,
        brief: args.required_text("brief")?,
        priority: args.optional("priority")?.unwrap_or_default(),
        depends_on: args.optional("depends_on")?.unwrap_or_default(),
        tags: args.text_list("tags")?,
        model_plan,
        model_reasons: args.optional_reasons()?,
        budget_usd: args.optional_budget("budget_usd")?,
        stage_timeouts: args.optional("stage_timeouts")?.unwrap_or_default(),
        deadline: args.optional("deadline")?,
        idempotency_key: args.optional_text("idempotency_key")?,
        autonomy: args.optional("autonomy")?.unwrap_or_default(),
        origin: args.optional("origin")?,
    };
    if args.optional::<bool>("direction_open")?.unwrap_or(false) {
        request.autonomy.proposal = Some(archon_core::autonomy::ProposalMode::Lavish);
    }
    assert!(!request.title.trim().is_empty() && !request.brief.trim().is_empty());
    Ok(request)
}

fn github_reply(args: &mut Args) -> Result<Request, ToolError> {
    let repository = args.required_text("repository")?;
    let repository = GithubRepo::parse(&repository).map_err(|e| args.error("repository", e))?;
    let number: NonZeroU64 = args.required("number")?;
    let body = args.required_text("body")?;
    assert!(!body.trim().is_empty(), "required_text refuses blank text");
    Ok(Request::GithubReply {
        thread: GithubThread { repository, number },
        body,
    })
}

fn set_directive(args: &mut Args) -> Result<Request, ToolError> {
    let text = args.required_text("text")?;
    let clarifications = args.optional("clarifications")?.unwrap_or_default();
    if clarifications != archon_core::autonomy::ClarificationPolicy::Ask {
        return Err(args.error(
            "clarifications",
            "Proceed authorization requires the authenticated operator CLI/app",
        ));
    }
    let expires_in_hours = args.optional::<u32>("expires_in_hours")?;
    if expires_in_hours.is_some_and(|hours| !(1..=720).contains(&hours)) {
        return Err(args.error("expires_in_hours", "must be between 1 and 720"));
    }
    assert!(!text.trim().is_empty(), "required_text refuses blank text");
    Ok(Request::SetDirective {
        clarifications,
        text,
        expires_in_hours,
    })
}

/// One item's notifications, or every open blocker and outcome with `all`;
/// never both or neither, so a forgotten id cannot clear them all.
fn clear_notifications(args: &mut Args) -> Result<Request, ToolError> {
    let item = args.optional("item")?;
    let all = args.optional::<bool>("all")?.unwrap_or(false);
    match (item, all) {
        (Some(_), true) => Err(args.error("all", "must be omitted when `item` names one")),
        (None, false) => Err(ToolError(
            "clear_notifications: pass `item` (a `qi_…` id) or `all: true`".into(),
        )),
        (item, _) => Ok(Request::ClearNotifications { item }),
    }
}

/// One directive by id, or every one with `all`; never both or neither, so
/// a forgotten id cannot wipe them all.
fn clear_directive(args: &mut Args) -> Result<Request, ToolError> {
    let directive = args.optional("directive")?;
    let all = args.optional::<bool>("all")?.unwrap_or(false);
    match (directive, all) {
        (Some(_), true) => Err(args.error("all", "must be omitted when `directive` names one")),
        (None, false) => Err(ToolError(
            "clear_directive: pass `directive` (a `dir_…` id) or `all: true`".into(),
        )),
        (directive, _) => Ok(Request::ClearDirective { directive }),
    }
}

fn cost_report(args: &mut Args) -> Result<Request, ToolError> {
    let since = day_bound(args, "since")?;
    let until = day_bound(args, "until")?;
    let by = args.optional::<CostGroup>("by")?.unwrap_or_default();
    Ok(Request::CostReport(CostQuery { since, until, by }))
}

fn day_bound(args: &mut Args, key: &str) -> Result<Option<DayBound>, ToolError> {
    let Some(text) = args.optional_text(key)? else {
        return Ok(None);
    };
    match DayBound::parse(&text) {
        Ok(bound) => Ok(Some(bound)),
        Err(ArchonError::Invalid(why)) => Err(args.error(key, format_args!("is invalid: {why}"))),
        Err(other) => Err(args.error(key, other)),
    }
}

fn message_orchestrator(args: &mut Args) -> Result<Request, ToolError> {
    let text = args.required_text("text")?;
    let kind = args.optional("kind")?.unwrap_or_default();
    let validation = if kind == archon_core::agent_message::MessageKind::Question {
        archon_core::agent_message::check_question(&text)
    } else {
        archon_core::agent_message::check_text(&text)
    };
    validation.map_err(|e| args.error("text", e))?;
    Ok(Request::MessageOrchestrator {
        clarification: args.optional("clarification")?,
        text,
        kind,
        caller: None,
    })
}

fn model_evidence(args: &mut Args) -> Result<Request, ToolError> {
    Ok(Request::ModelEvidence(ModelEvidenceQuery {
        repo: args.optional("repo")?,
        pipeline: args.optional_text("pipeline")?,
        stage: args.optional_text("stage")?,
        since: day_bound(args, "since")?,
    }))
}

fn retry_item(args: &mut Args) -> Result<Request, ToolError> {
    Ok(Request::RetryItem {
        item: args.required("item")?,
        autonomy: args.optional("autonomy")?,
        model_plan: args.optional_plan("model_plan")?,
        model_reasons: args.optional_reasons()?,
        fresh: args.optional("fresh")?.unwrap_or(false),
        brief_append: args.optional_text("brief_append")?,
        stage_timeouts: args.optional("stage_timeouts")?.unwrap_or_default(),
    })
}

fn list_queue(args: &mut Args) -> Result<Request, ToolError> {
    let states = args.text_list("states")?;
    if let Some(bad) = states
        .iter()
        .find(|s| !QueueState::KINDS.contains(&s.as_str()))
    {
        return Err(args.error(
            "states",
            format_args!(
                "contains {bad:?}; expected any of {}",
                QueueState::KINDS.join(", ")
            ),
        ));
    }
    let limit = args.optional::<usize>("limit")?;
    if limit == Some(0) {
        return Err(args.error("limit", "must be at least 1; omit it for no limit"));
    }
    Ok(Request::ListItemSummaries(ItemQuery {
        states,
        repo: args.optional("repo")?,
        pipeline: args.optional_text("pipeline")?,
        tag: args.optional_text("tag")?,
        limit,
        ..ItemQuery::default()
    }))
}

fn get_stage(args: &mut Args) -> Result<Request, ToolError> {
    let query = StageQuery {
        item: args.required("item")?,
        run: args.optional("run")?,
        stage: args.optional_text("stage")?,
        attempt: args.optional("attempt")?,
        slot: args.optional("slot")?,
        offset: args.optional("offset")?.unwrap_or(0),
        limit: args.optional("limit")?,
    };
    query
        .check()
        .map_err(|why| ToolError(format!("{}: {why}", args.tool)))?;
    assert!(
        query.stage.is_some() || query.offset == 0,
        "check refused it"
    );
    Ok(Request::GetStage(query))
}

fn update_item(args: &mut Args) -> Result<Request, ToolError> {
    let item: QueueItemId = args.required("item")?;
    let tags = args.optional::<Vec<String>>("tags")?;
    if tags.iter().flatten().any(|tag| tag.trim().is_empty()) {
        return Err(args.error("tags", "must not contain empty strings"));
    }
    let title = args.optional_text("title")?;
    if title.as_deref().is_some_and(|t| t.contains('\n')) {
        return Err(args.error("title", "must be a single line; put the details in `brief`"));
    }
    let patch = ItemPatch {
        title,
        priority: args.optional("priority")?,
        model_plan: args.optional_plan("model_plan")?,
        model_reasons: args.optional_reasons()?,
        tags,
        add_depends_on: args.optional("add_depends_on")?.unwrap_or_default(),
        budget_usd: args.optional_budget("budget_usd")?,
        stage_timeouts: args.optional("stage_timeouts")?.unwrap_or_default(),
        deadline: args.optional("deadline")?,
        brief_append: args.optional_text("brief_append")?,
        autonomy: args.optional_autonomy()?,
    };
    if patch == ItemPatch::default() {
        return Err(ToolError(
            "update_item: nothing to change; pass at least one of title, priority, model_plan, \
             model_reasons, tags, add_depends_on, budget_usd, stage_timeouts, deadline, brief_append, \
             autonomy"
                .into(),
        ));
    }
    Ok(Request::UpdateItem { item, patch })
}

fn pause_target(args: &mut Args) -> Result<PauseTarget, ToolError> {
    let scope: String = args.required("scope")?;
    let name = args.optional_text("name")?;
    match (scope.as_str(), name) {
        ("global", None) => Ok(PauseTarget::Global { hard: false }),
        ("global", Some(_)) => Err(args.error("name", "must be omitted when scope is `global`")),
        ("repo", Some(name)) => Ok(PauseTarget::Repo {
            name: RepoRef(name),
            hard: false,
        }),
        ("pipeline", Some(name)) => Ok(PauseTarget::Pipeline { name }),
        ("item", Some(name)) => match QueueItemId::parse(&name) {
            Ok(item) => Ok(PauseTarget::Item { item }),
            Err(error) => Err(args.error("name", format_args!("is not an item id: {error}"))),
        },
        ("repo" | "pipeline" | "item", None) => {
            Err(args.error("name", format_args!("is required when scope is `{scope}`")))
        }
        (other, _) => Err(args.error(
            "scope",
            format_args!("is {other:?}; expected one of global, repo, pipeline, item"),
        )),
    }
}

fn ask_operator(args: &mut Args) -> Result<Request, ToolError> {
    Ok(Request::AskOperator {
        text: args.required_text("text")?,
        item: args.optional("item")?,
        options: args.text_list("options")?,
        caller: None,
    })
}

fn publish_report(args: &mut Args) -> Result<Request, ToolError> {
    let title = args.required_text("title")?;
    let path = args.optional_path("path")?;
    let path = path.ok_or_else(|| args.error("path", "is required"))?;
    Ok(Request::PublishReport {
        title,
        path,
        item: args.optional("item")?,
    })
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn quoted(keys: &[&str]) -> String {
    keys.iter()
        .map(|k| format!("`{k}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `design_preview`: a loopback URL and, once the stack is up, its recipe.
fn design_preview(args: &mut Args) -> Result<Request, ToolError> {
    let url = archon_core::design::validate_preview_url(&args.required_text("url")?)
        .map_err(|error| args.error("url", error))?;
    let recipe = args.optional::<archon_core::design::recipe::PreviewRecipe>("recipe")?;
    if let Some(Err(why)) = recipe.as_ref().map(|r| r.check_reported()) {
        return Err(args.error("recipe", why));
    }
    Ok(Request::DesignPreview {
        url,
        recipe: recipe.map(Box::new),
        caller: None,
    })
}

/// `design_note`: a note id, a status, and for `done` an exact commit id.
fn design_note(args: &mut Args) -> Result<Request, ToolError> {
    let id = args.required_text("id")?;
    if !archon_core::design::valid_note_id(&id) {
        return Err(args.error("id", format_args!("must look like D3, got {id:?}")));
    }
    let status = args.required("status")?;
    let commit = args.optional_text("commit")?;
    if let Some(commit) = &commit {
        let hex = commit
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !(hex && matches!(commit.len(), 40 | 64)) {
            return Err(args.error(
                "commit",
                "must be the full 40 or 64 character lowercase hex commit id",
            ));
        }
    }
    let path = args.optional_text("path")?;
    if let Some(path) = &path
        && let Err(why) = archon_core::design::check_app_path(path)
    {
        return Err(args.error("path", why));
    }
    let steps = args
        .optional::<Vec<archon_core::design::UiStep>>("steps")?
        .unwrap_or_default();
    if let Err(why) = archon_core::design::check_steps(&steps) {
        return Err(args.error("steps", why));
    }
    Ok(Request::DesignNoteReport {
        id,
        status,
        reply: args.optional_text("reply")?,
        commit,
        no_change: args.optional("no_change")?.unwrap_or(false),
        path,
        steps,
        caller: None,
    })
}
