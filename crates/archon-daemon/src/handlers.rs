//! One function per `Request` (ARCHITECTURE §10, §11). The
//! operator-channel requests call into `supervisor`, `feed` and `reports`.

mod autonomy;
mod budget_cost;
pub mod changes;
mod control;
mod conversation;
mod cost;
mod github_links;
mod graph;
mod initiatives;
pub(crate) mod intent;
mod item_agents;
mod item_views;
mod items;
pub(crate) use items::{check_plan, check_reasons, check_stage_timeouts};
mod learning;

pub use learning::memory_feedback::{
    resume as resume_memory_feedback, run as deliver_memory_feedback,
};
mod lessons;
mod model_evidence;
mod operator;
mod repo_watch;
mod repos;
pub(crate) use control::{caps_change, resume_in_force};
pub(crate) use items::autonomy_in_force;
pub(crate) use learning::{check_correction, check_retry, restore_target, undo_in_force};
pub(crate) use repos::{check_registration, repo_update_in_force};
pub(crate) use settings::{overlay, settings_change};
mod retry_autonomy;
mod revise;
pub(crate) mod risk_accept;
mod settings;
mod stage_agents;
mod stages;
mod steer;
mod timing_report;
mod waiting;

use archon_core::aether_ids::AetherAgentId;
use archon_core::autonomy::{AutonomyPatch, MergeMode, ToolsMode};
use archon_core::error::ArchonError;
use archon_core::id::{QuestionId, QueueItemId};
use archon_core::merge::MergeAuthority;
use archon_core::notify::{AnswerVia, Question};
use archon_core::protocol::{
    ClientKind, DeviceRole, ItemPatch, Reply, RepoRef, Request, TransitionActor, WelcomeDevice,
};
use archon_core::steer::SteeredBy;
use tokio::sync::RwLockReadGuard;

use crate::context::DaemonContext;
use crate::executor::operator_merge;
use crate::{github, integration, ops, recovery, reports, standby, supervisor, tracked};

/// The features this archond serves, for `welcome`.
pub(crate) fn features() -> Vec<&'static str> {
    let served: Vec<&'static str> = [
        changes::FEATURES,
        graph::FEATURES,
        github_links::FEATURES,
        crate::remote::FEATURES,
        &[
            archon_core::protocol::feature::ENQUEUE_ADVICE,
            archon_core::protocol::feature::UPDATE_HANDOVER,
            archon_core::protocol::feature::RESTART_CONTROL,
            archon_core::protocol::feature::ITEM_STATUS,
        ],
    ]
    .concat();
    let mut unique = served.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique.len(),
        served.len(),
        "a feature is served once: {served:?}"
    );
    served
}

/// `update_item` with only `autonomy`, above the item's ceiling. Only the
/// operator's confirmed request calls this; no request field reaches it.
pub async fn update_item_autonomy_above_ceiling(
    ctx: &DaemonContext,
    item: &QueueItemId,
    autonomy: AutonomyPatch,
    cited: archon_core::risk_acceptance::RiskAcceptance,
) -> Result<Reply, ArchonError> {
    let patch = ItemPatch {
        autonomy: Some(autonomy),
        ..ItemPatch::default()
    };
    let by = archon_core::plan_origin::Authority::Operator;
    let provenance = risk_accept::Provenance::Operator(cited);
    items::update_within(ctx, item, patch, (revise::Ceiling::Waived, by, provenance)).await
}

/// `enqueue` or `retry_item` that an operator message archond verified
/// backs; `cited` decides `autonomy.escalate`. Only the authority path calls it.
pub(crate) async fn route_cited(
    ctx: &DaemonContext,
    request: Request,
    cited: archon_core::risk_acceptance::RiskAcceptance,
) -> Result<Reply, ArchonError> {
    let by = archon_core::plan_origin::Authority::Operator;
    let provenance = risk_accept::Provenance::Operator(cited);
    match request {
        Request::Enqueue(enqueue) => items::enqueue_as(ctx, enqueue, (by, provenance)).await,
        Request::RetryItem {
            item,
            autonomy,
            model_plan,
            model_reasons,
            fresh,
            brief_append,
            stage_timeouts,
        } => {
            let retry = items::Retry {
                autonomy,
                model_plan,
                model_reasons,
                fresh,
                brief_append,
                stage_timeouts,
                provenance,
            };
            items::retry(ctx, &item, retry, by, None).await
        }
        other => unreachable!("only enqueue and retry are cited: {}", command_name(&other)),
    }
}

/// Validate and execute one request. Operator-only requests are refused
/// with `ErrorCode::Forbidden` over MCP and for any agent, whatever the
/// client; a request that changes Archon for an agent is made only for the
/// orchestrator archond has now (ARCHITECTURE §11). In standby and while
/// start-up recovery runs only reads are served. The steps run in this order.
///
/// A `tracked` change is known as pending before anything can refuse it; a
/// repeat under its idempotency key answers with the first outcome. One
/// function: a debug build's deepest request already nears a test's stack.
/// The item transitions a request makes are recorded as by its client.
pub async fn handle(
    ctx: &DaemonContext,
    client: ClientKind,
    request: Request,
) -> Result<Reply, ArchonError> {
    changes::attributed(client, handle_unattributed(ctx, client, request)).await
}

/// A paired device's request (docs/remote.md). An operator-role device has
/// the operator CLI's standing, and a host command typed in the app's chat
/// runs as the TUI runs it; an observer keeps `archon-web` standing. The
/// item transitions either makes are recorded as the web app's.
pub async fn handle_device(
    ctx: &DaemonContext,
    device: &WelcomeDevice,
    request: Request,
) -> Result<Reply, ArchonError> {
    assert!(!device.id.is_empty(), "the listener names the device");
    assert!(
        !matches!(request, Request::ForAgent { .. } | Request::Tracked { .. }),
        "a device's request is its own, never forwarded"
    );
    let (client, (request, command_id)) = match device.role {
        DeviceRole::Operator => (ClientKind::ArchonCli, as_tui_command(request)?),
        DeviceRole::Observer => (ClientKind::ArchonWeb, (request, None)),
    };
    let request =
        crate::design::with_device(device.clone(), handle_unattributed(ctx, client, request));
    let request = changes::attributed_as(TransitionActor::Web, request);
    match command_id {
        Some(id) => crate::feed::COMMAND_ID.scope(id, request).await,
        None => request.await,
    }
}

/// The TUI sends a host command (`/archon …`, `/answer …`) as an operator
/// command, never as a chat line to the orchestrator; so does a device.
fn as_tui_command(request: Request) -> Result<(Request, Option<String>), ArchonError> {
    match request {
        Request::Say {
            text,
            images,
            command_id,
        } if images.is_empty() && crate::operator_commands::names_host_command(&text) => {
            if let Some(id) = &command_id
                && (id.is_empty()
                    || id.len() > 64
                    || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
            {
                return Err(ArchonError::Invalid(
                    "command_id must contain 1 to 64 ASCII letters, digits or hyphens".into(),
                ));
            }
            Ok((
                Request::OperatorCommand {
                    text: text.trim().to_owned(),
                },
                command_id,
            ))
        }
        request => Ok((request, None)),
    }
}

async fn handle_unattributed(
    ctx: &DaemonContext,
    client: ClientKind,
    request: Request,
) -> Result<Reply, ArchonError> {
    let (caller, request) = unwrap_for_agent(request)?;
    let (tracking, request) = tracked::unwrap(request)?;
    let ticket = tracking
        .map(|tracking| tracked::enter(ctx, caller.as_ref(), tracking, &request))
        .transpose()?;
    let caller = caller.as_ref();
    refuse_early(ctx, client, caller, &request).await?;
    let ticket = match ticket {
        Some(ticket) => match tracked::claim(ticket).await? {
            tracked::Begun::Run(ticket) => Some(ticket),
            tracked::Begun::Replay(reply) => return Ok(*reply),
        },
        None => None,
    };
    let result = 'handled: {
        match prepare_watcher(ctx, &request).await {
            Ok(None) => {}
            answered => break 'handled answered.map(|reply| reply.expect("answered")),
        }
        // Held to the end of the call: the orchestrator is not replaced under it.
        let (_authority, by) = match take_authority(ctx, client, caller, &request).await {
            Ok(authorized) => authorized,
            Err(error) => break 'handled Err(error),
        };
        // Serialize the state whose before/after authority confirmations observe.
        // Lifecycle and chat delivery can replace the orchestrator, so they must
        // never hold this mutex while waiting for its authority write lock.
        // Retry takes the mutex in its handler so it can release it around Docker.
        let _changes = match request.changes_authority_state()
            && !matches!(request, Request::RetryItem { .. })
        {
            true => Some(ctx.authority_changes.lock().await),
            false => None,
        };
        special_routes(ctx, (client, by), caller, request).await
    };
    if let Some(ticket) = ticket {
        tracked::finish(ticket, &result).await?;
    }
    result
}

/// The agent a request is forwarded for, and the request it carries.
fn unwrap_for_agent(request: Request) -> Result<(Option<AetherAgentId>, Request), ArchonError> {
    let (caller, request) = match request {
        Request::ForAgent { caller, request } => (Some(caller), *request),
        request => (None, request),
    };
    if matches!(request, Request::ForAgent { .. }) {
        return Err(ArchonError::Invalid(
            "for_agent carries one request, not another for_agent".into(),
        ));
    }
    Ok((caller, request))
}

/// The refusals that precede any lock: operator-only for an agent, then
/// recovery, standby and a mismatched caller.
async fn refuse_early(
    ctx: &DaemonContext,
    client: ClientKind,
    caller: Option<&AetherAgentId>,
    request: &Request,
) -> Result<(), ArchonError> {
    if client == ClientKind::ArchonWeb
        && matches!(
            request,
            Request::SetDirective {
                clarifications: archon_core::autonomy::ClarificationPolicy::Proceed,
                ..
            }
        )
    {
        return Err(ArchonError::Forbidden(
            "An observer cannot authorize proceeding without approval".into(),
        ));
    }
    if client == ClientKind::ArchonWeb {
        let autonomy = match request {
            Request::UpdateItem { patch, .. } => patch.autonomy.as_ref(),
            Request::SteerItem { steer, .. } => steer.autonomy.as_ref(),
            Request::Enqueue(enqueue) => Some(&enqueue.autonomy),
            Request::RetryItem { autonomy, .. } => autonomy.as_ref(),
            _ => None,
        };
        if autonomy.is_some_and(|patch| {
            patch.merge == Some(MergeMode::Auto)
                || patch.tools == Some(ToolsMode::Yolo)
                || patch.escalate == Some(archon_core::autonomy::EscalateMode::Off)
        }) {
            return Err(ArchonError::Forbidden(
                "an observer device cannot set merge=auto, tools=yolo or escalate=off; pair it \
                 as an operator"
                    .into(),
            ));
        }
    }
    if for_an_agent(client, caller) && request.is_operator_only() {
        let shell = match (client, caller) {
            (ClientKind::ArchonCli, Some(agent)) => {
                format!(", and this archon CLI runs in a shell of Aether agent {agent}")
            }
            _ => String::new(),
        };
        return Err(ArchonError::Forbidden(format!(
            "{} is reserved for the operator's archon CLI{shell}",
            command_name(request)
        )));
    }
    if matches!(
        request,
        Request::MessageOrchestrator {
            kind: archon_core::agent_message::MessageKind::Question,
            ..
        }
    ) {
        return check_named_caller(caller, request);
    }
    // Recovery first: a change it held is then checked against the standby
    // a failed recovery may have entered meanwhile.
    if let Some(refusal) = recovery::refusal(ctx, request).await {
        return Err(refusal);
    }
    if let Some(refusal) = standby::refusal(ctx, request) {
        return Err(refusal);
    }
    check_named_caller(caller, request)
}

/// Watcher lifecycle work, which must precede authority lock acquisition.
/// A watched `RepoAdd` is answered here: registration validates and stores
/// the repo before enabling its watcher.
async fn prepare_watcher(
    ctx: &DaemonContext,
    request: &Request,
) -> Result<Option<Reply>, ArchonError> {
    if let Request::RepoAdd(add) = request
        && add.github_watch
    {
        return repos::add_from_operator(ctx, add.clone()).await.map(Some);
    }
    if let Request::ConfigureGithubWatcher { change } = request {
        github::require_dedicated(ctx)?;
        if github::enables(change) {
            github::prepare_enable(ctx).await?;
        }
    }
    Ok(None)
}

/// The orchestrator's authority for a call only it may make, with the
/// principal the call is let through as; any other call is only seen. A call
/// made for an agent is the orchestrator's or an agent's, never the operator's.
async fn take_authority<'a>(
    ctx: &'a DaemonContext,
    client: ClientKind,
    caller: Option<&AetherAgentId>,
    request: &Request,
) -> Result<(Option<RwLockReadGuard<'a, ()>>, SteeredBy), ArchonError> {
    // A CLI forwards for the agent its environment names, which says nothing
    // of whether Aether names the callers of Archon's tools.
    let named_by_aether = client == ClientKind::ArchonMcp;
    let by = match for_an_agent(client, caller) {
        true => SteeredBy::Orchestrator,
        false => SteeredBy::Operator,
    };
    if orchestrators_alone(client, caller, request) {
        assert_eq!(by, SteeredBy::Orchestrator, "only an agent's call needs it");
        let held = supervisor::authorize(ctx, caller, named_by_aether).await?;
        return Ok((Some(held), by));
    }
    supervisor::saw_call(ctx, caller, named_by_aether).await?;
    Ok((None, by))
}

/// The operator's own settings changes and `Promote` go their own way;
/// every other request goes to [`route`], chosen by the principal `by`
/// that [`take_authority`] let it through as.
async fn special_routes(
    ctx: &DaemonContext,
    (client, by): (ClientKind, SteeredBy),
    caller: Option<&AetherAgentId>,
    request: Request,
) -> Result<Reply, ArchonError> {
    if client == ClientKind::ArchonCli
        && caller.is_none()
        && matches!(
            request,
            Request::SetSettings { .. }
                | Request::ResetSettings { .. }
                | Request::SetCaps { .. }
                | Request::RepoUpdate { .. }
        )
    {
        return crate::authority::socket_settings(ctx, request).await;
    }
    if let Request::RequestStatus { request } = &request {
        return tracked::status(ctx, caller, request).await;
    }
    if let Request::Promote { repo } = &request {
        let by = match for_an_agent(client, caller) {
            true => integration::Promoter::Agent,
            false => integration::Promoter::Operator,
        };
        return promote(ctx, repo, by).await;
    }
    route(ctx, client, by, request).await
}

async fn promote(
    ctx: &DaemonContext,
    repo: &RepoRef,
    by: integration::Promoter,
) -> Result<Reply, ArchonError> {
    let promotion = integration::promote(ctx, repo, by).await?;
    Ok(Reply::Promotion(Box::new(promotion)))
}

/// Whether only the orchestrator may make this call: any change to Archon for
/// an agent but a stage agent's message, which checks its own caller (§5.5).
fn orchestrators_alone(
    client: ClientKind,
    caller: Option<&AetherAgentId>,
    request: &Request,
) -> bool {
    let stage_message = matches!(
        request,
        Request::MessageOrchestrator { .. }
            | Request::PublishArtifact { .. }
            | Request::SubmitVerdict { .. }
            | Request::DesignPreview { .. }
            | Request::DesignNoteReport { .. }
            | Request::DesignHistory { .. }
            | Request::DesignRecipe { .. }
    );
    for_an_agent(client, caller) && !request.is_read_only() && !stage_message
}

/// Whether the operator's own `archon` CLI or TUI on this host makes the call:
/// not an agent's forwarded one, an MCP client or a paired device of any role.
fn operator_at_host(client: ClientKind, by: SteeredBy) -> bool {
    let own = client == ClientKind::ArchonCli && by == SteeredBy::Operator;
    own && crate::design::current_device().is_none()
}

/// Whether a request is made for an agent: over MCP, or forwarded for one
/// by any client.
fn for_an_agent(client: ClientKind, caller: Option<&AetherAgentId>) -> bool {
    client == ClientKind::ArchonMcp || caller.is_some()
}

/// A request that names its caller itself names the agent it is forwarded for.
fn check_named_caller(
    forwarded_for: Option<&AetherAgentId>,
    request: &Request,
) -> Result<(), ArchonError> {
    let named = match request {
        Request::MessageOrchestrator { caller, .. }
        | Request::PublishArtifact { caller, .. }
        | Request::DesignPreview { caller, .. }
        | Request::DesignNoteReport { caller, .. }
        | Request::DesignHistory { caller, .. }
        | Request::DesignRecipe { caller }
        | Request::SubmitVerdict { caller, .. }
        | Request::AskOperator { caller, .. }
        | Request::RecordChatAnswer { caller, .. }
        | Request::WithdrawQuestion { caller, .. }
        | Request::RequestAuthority { caller, .. } => caller.as_ref(),
        _ => None,
    };
    match (forwarded_for, named) {
        (Some(outer), Some(inner)) if outer != inner => Err(ArchonError::Invalid(format!(
            "{} names caller {inner} but was forwarded for {outer}",
            command_name(request)
        ))),
        _ => Ok(()),
    }
}

/// One function per request. Enqueue validates the pipeline, the model plan in
/// the effective policy and the dependencies, then pokes the dispatcher.
pub(crate) async fn route(
    ctx: &DaemonContext,
    client: ClientKind,
    by: SteeredBy,
    request: Request,
) -> Result<Reply, ArchonError> {
    match request {
        Request::MessageOrchestrator {
            text,
            kind,
            caller,
            clarification,
        } => crate::agent_messages::send(ctx, caller.as_ref(), kind, text, clarification).await,
        Request::PublishArtifact { path, name, caller } => {
            crate::artifacts::publish_for(ctx, caller.as_ref(), path, name).await
        }
        Request::SubmitVerdict {
            summary,
            structured,
            restating,
            caller,
        } => {
            let sent = crate::executor::restatement::Submitted {
                summary: &summary,
                structured: structured.as_ref(),
                restating,
            };
            crate::executor::restatement::submit(ctx, caller.as_ref(), sent).await
        }
        request @ (Request::DesignGet { .. }
        | Request::SubscribeDesign { .. }
        | Request::DesignAsset { .. }
        | Request::DesignUnsubscribe { .. }
        | Request::DesignFrameAck { .. }
        | Request::DesignInput { .. }
        | Request::DesignResolve { .. }
        | Request::DesignRegion { .. }
        | Request::DesignUpload { .. }
        | Request::DesignViewport { .. }
        | Request::DesignReload { .. }
        | Request::DesignTellAgent { .. }
        | Request::DesignDialogAnswer { .. }
        | Request::DesignFilePart { .. }
        | Request::DesignFileSet { .. }
        | Request::DesignFileDrop { .. }
        | Request::DesignDownload { .. }
        | Request::DesignPickerAnswer { .. }
        | Request::DesignGoBack { .. }
        | Request::DesignNoteAdd { .. }
        | Request::DesignNoteEdit { .. }
        | Request::DesignNoteCancel { .. }
        | Request::DesignNoteReply { .. }
        | Request::DesignNoteDrop { .. }
        | Request::DesignNoteUndo { .. }
        | Request::DesignNoteContinueFrom { .. }
        | Request::DesignNoteResend { .. }
        | Request::DesignFinishCapture { .. }
        | Request::DesignFinalCapture { .. }
        | Request::DesignFinishConfirm { .. }
        | Request::DesignFinishCancel { .. }
        | Request::DesignPreview { .. }
        | Request::DesignNoteReport { .. }
        | Request::DesignHistory { .. }
        | Request::DesignRecipe { .. }) => crate::design::handle(ctx, client, request).await,
        Request::ListArtifacts { item } => crate::artifacts::list_for(ctx, &item).await,
        Request::ReadArtifact {
            item,
            name,
            offset,
            limit,
        } => crate::artifacts::read_for(ctx, &item, name, offset, limit).await,
        Request::Hello { .. } => Err(ArchonError::Invalid(
            "hello is only valid as a connection's first frame".into(),
        )),
        Request::SubscribeFeed { .. } => Err(ArchonError::Invalid(
            "subscribe_feed is served by the connection, not as a plain request".into(),
        )),
        // The server stops once this reply is sent.
        Request::Shutdown => Ok(Reply::Ok),
        Request::RepoAdd(add) => repos::add(ctx, add).await,
        Request::OperatorCommand { text } => {
            crate::operator_commands::from_socket(ctx, &text).await
        }
        Request::UndoAuthority { .. } => Err(ArchonError::Invalid(
            "use /archon undo N in verified operator chat, or cite it through request_authority"
                .into(),
        )),
        Request::Guide { topic } => crate::authority::guide(&topic),
        Request::RepoList => repos::list(ctx).await,
        Request::RepoRemove { repo } => repos::remove(ctx, &repo).await,
        Request::RepoUpdate { repo, patch } => repos::update(ctx, &repo, patch).await,
        // Boxed: a pause's pass over the agents would grow every request's future.
        Request::Pause(target) => {
            Box::pin(control::pause(
                ctx,
                operator_at_host(client, by),
                target,
                true,
            ))
            .await
        }
        Request::Resume(target) => {
            Box::pin(control::pause(
                ctx,
                operator_at_host(client, by),
                target,
                false,
            ))
            .await
        }
        // Boxed: settling a stage would otherwise grow every request's future.
        Request::ResumeAgent { agent, message } => {
            let by_orchestrator = by == SteeredBy::Orchestrator;
            Box::pin(stage_agents::resume_agent(
                ctx,
                &agent,
                &message,
                by_orchestrator,
            ))
            .await
        }
        Request::FailStage { agent, reason } => {
            Box::pin(stage_agents::fail_stage(ctx, &agent, &reason)).await
        }
        Request::Autonomy { repo } => autonomy::view(ctx, repo.as_ref()).await,
        Request::SetDirective {
            text,
            clarifications,
            expires_in_hours,
        } => autonomy::set_directive(ctx, client, &text, expires_in_hours, clarifications).await,
        Request::ClearDirective { directive } => {
            autonomy::clear_directive(ctx, directive.as_ref()).await
        }
        Request::MergeItem {
            item,
            ignore_checks,
            chat,
        } => {
            let authority = match chat {
                true => MergeAuthority::ArchonChat,
                false => MergeAuthority::Cli,
            };
            let merge = operator_merge::merge_now(ctx, &item, authority, ignore_checks).await?;
            Ok(Reply::Merge(Box::new(merge)))
        }
        Request::ItemDiff { item, full } => {
            let review = operator_merge::local_review(ctx, &item, full).await?;
            Ok(Reply::LocalReview(Box::new(review)))
        }
        Request::RequestAuthority {
            action,
            utterance,
            quote,
            reason,
            caller,
        } => {
            crate::authority::request(ctx, caller.as_ref(), utterance, &quote, &reason, *action)
                .await
        }
        // `handle` names the operator; any other way in is an agent's.
        Request::Promote { repo } => promote(ctx, &repo, integration::Promoter::Agent).await,
        Request::RequestMerge { item, reason } => {
            let merge = operator_merge::request(ctx, &item, reason.as_deref()).await?;
            Ok(Reply::Merge(Box::new(merge)))
        }
        // Who said it decides whether the line may carry operator authority.
        Request::Say { text, images, .. } => operator::say(ctx, client, &text, &images).await,
        Request::Answer {
            question,
            text,
            chat,
        } if client == ClientKind::ArchonWeb => {
            let via = if chat {
                AnswerVia::ChatCommand
            } else {
                AnswerVia::Archon
            };
            let answered =
                Box::pin(operator::answer_from(ctx, client, &question, &text, via)).await?;
            chat_answered(ctx, answered, &text, chat).await
        }
        request => handle_adaptive(ctx, client, by, request).await,
    }
}

/// Initiatives, steering, lessons and operator corrections.
async fn handle_adaptive(
    ctx: &DaemonContext,
    client: ClientKind,
    by: SteeredBy,
    request: Request,
) -> Result<Reply, ArchonError> {
    match request {
        Request::EnqueueInitiative(enqueue) => initiatives::enqueue(ctx, enqueue, by.into()).await,
        Request::ListInitiatives => initiatives::list(ctx).await,
        Request::CancelInitiative { initiative } => initiatives::cancel(ctx, &initiative).await,
        Request::RetryInitiative { initiative } => initiatives::retry(ctx, &initiative).await,
        Request::GetInitiative { initiative } => initiatives::get(ctx, &initiative).await,
        Request::UpdateInitiative { initiative, change } => {
            initiatives::update(ctx, &initiative, &change).await
        }
        // Boxed: this dispatch frame would otherwise hold both large futures inline.
        Request::SteerItem { item, steer } => Box::pin(steer::steer(ctx, by, &item, steer)).await,
        Request::UpdateItem { item, patch } => Box::pin(steer::update(ctx, by, &item, patch)).await,
        Request::RecordLesson(draft) => lessons::record(ctx, client, draft).await,
        Request::Lessons(query) => lessons::list(ctx, &query).await,
        Request::UpdateLesson { lesson, patch } => lessons::update(ctx, &lesson, patch).await,
        Request::LessonsWhy { item } => lessons::why(ctx, &item).await,
        Request::LessonStats { repo } => lessons::stats(ctx, repo.as_ref()).await,
        Request::PruneLessons(prune) => lessons::prune(ctx, &prune).await,
        Request::LearningCorrect(correction) => learning::correct(ctx, correction).await,
        Request::LearningWhy { item } => learning::why(ctx, &item).await,
        Request::LearningUndo { feedback } => learning::undo(ctx, &feedback).await,
        Request::LearningRestoreMemory { feedback } => {
            learning::restore_memory(ctx, &feedback).await
        }
        Request::LearningRetryMemory { feedback } => learning::retry_memory(ctx, &feedback).await,
        request => handle_queue(ctx, by, request).await,
    }
}

/// The one answer path: `archon answer` and the operator's `/answer` chat
/// command both end here, differing only in the surface recorded.
pub(crate) async fn answer_question(
    ctx: &DaemonContext,
    question: &QuestionId,
    text: &str,
    via: AnswerVia,
) -> Result<Question, ArchonError> {
    operator::answer(ctx, question, text, via).await
}

/// The reply to an answer; one typed in `archon chat` also gets the result
/// line the phone's `/answer` gets.
async fn chat_answered(
    ctx: &DaemonContext,
    answered: Question,
    text: &str,
    chat: bool,
) -> Result<Reply, ArchonError> {
    if chat {
        crate::chat_answer::show_applied(ctx, &answered, text).await?;
    }
    Ok(Reply::Question(answered))
}

/// Watch a registered repository on GitHub; the `/watch` chat command.
pub(crate) async fn watch_repo(ctx: &DaemonContext, repo: &RepoRef) -> Result<String, ArchonError> {
    repos::watch(ctx, repo).await
}

/// Enqueue an item archond itself asks for, such as an integration fix,
/// validated as any enqueue is.
pub(crate) async fn enqueue_for_archond(
    ctx: &DaemonContext,
    request: archon_core::protocol::EnqueueRequest,
) -> Result<archon_core::queue::QueueItem, ArchonError> {
    let by = archon_core::plan_origin::Authority::Daemon;
    items::enqueue_item(ctx, request, by).await
}

/// The one item whose id starts with `prefix`, as `archon` resolves it.
pub(crate) async fn resolve_item(
    ctx: &DaemonContext,
    prefix: &str,
) -> Result<QueueItemId, ArchonError> {
    match item_views::resolve(ctx, prefix).await? {
        Reply::Item(item) => Ok(item.id),
        other => unreachable!("an item lookup answers with an item, not {other:?}"),
    }
}

/// `by` chooses the plan fields its request names.
async fn handle_queue(
    ctx: &DaemonContext,
    by: SteeredBy,
    request: Request,
) -> Result<Reply, ArchonError> {
    match request {
        Request::Enqueue(enqueue) => items::enqueue(ctx, enqueue, by.into()).await,
        Request::ApproveIntent(record) => Box::pin(intent::approve(ctx, record)).await,
        Request::ListItems(query) => items::list(ctx, &query).await,
        Request::GetItem { item } => items::get(ctx, &item).await,
        Request::GetItemStatus { item } => item_views::status(ctx, &item).await,
        Request::GetStage(query) => stages::get(ctx, &query).await,
        Request::ListItemSummaries(query) => match query.with_as_of {
            true => changes::summaries_at(ctx, &query).await,
            false => item_views::summaries(ctx, &query).await,
        },
        Request::ResolveItem { prefix } => item_views::resolve(ctx, &prefix).await,
        Request::CancelItem { item, reason } => items::cancel(ctx, &item, reason).await,
        Request::RetryItem {
            item,
            autonomy,
            model_plan,
            model_reasons,
            fresh,
            brief_append,
            stage_timeouts,
        } => {
            let retry = items::Retry {
                autonomy,
                model_plan,
                model_reasons,
                fresh,
                brief_append,
                stage_timeouts,
                provenance: risk_accept::Provenance::of(by.into()),
            };
            let changes = ctx.authority_changes.lock().await;
            items::retry(ctx, &item, retry, by.into(), Some(changes)).await
        }
        Request::RefreshItem {
            item,
            model_plan,
            model_reasons,
            stage_timeouts,
        } => {
            let asked = crate::executor::refresh::Asked {
                model_plan,
                model_reasons,
                stage_timeouts,
            };
            items::refresh(ctx, &item, asked, by.into()).await
        }
        request => handle_configuration(ctx, request).await,
    }
}

async fn handle_configuration(ctx: &DaemonContext, request: Request) -> Result<Reply, ArchonError> {
    match request {
        Request::Status(query) => control::status(ctx, query).await,
        Request::SetCaps { caps } => control::set_caps(ctx, caps).await,
        Request::Settings { repo } => settings::view(ctx, repo.as_ref()).await,
        Request::SetSettings {
            repo,
            settings,
            legacy_proposals,
        } => settings::set(ctx, repo.as_ref(), settings, legacy_proposals).await,
        Request::ResetSettings { repo } => settings::reset(ctx, repo.as_ref()).await,
        Request::ClearDesignRecipe { repo } => settings::clear_design_recipe(ctx, &repo).await,
        Request::ListPipelines { repo, pipeline } => {
            control::list_pipelines(ctx, repo.as_ref(), pipeline.as_deref()).await
        }
        Request::ModelPolicy { repo } => control::model_policy(ctx, repo.as_ref()).await,
        Request::TimingReport(query) => timing_report::report(ctx, &query).await,
        Request::CostReport(query) => cost::report(ctx, &query).await,
        Request::ModelEvidence(query) => model_evidence::report(ctx, &query).await,
        request => handle_daemon_control(ctx, request).await,
    }
}

async fn handle_daemon_control(
    ctx: &DaemonContext,
    request: Request,
) -> Result<Reply, ArchonError> {
    match request {
        Request::OrchestratorStatus => control::orchestrator_status(ctx).await,
        Request::OrchestratorAttach => Ok(Reply::Orchestrator(
            supervisor::attach_orchestrator(ctx).await?,
        )),
        Request::OrchestratorRestart => control::orchestrator_restart(ctx).await,
        Request::Upgrade(request) => Ok(Reply::UpgradeStarted {
            text: ops::start(ctx, request).await?,
        }),
        Request::PrepareUpdate {
            id,
            drain_secs,
            requeue,
        } => Ok(Reply::UpgradeStarted {
            text: ops::prepare_update(ctx, id, drain_secs, requeue).await?,
        }),
        Request::SteerRestart { control } => Ok(Reply::UpgradeStarted {
            text: ops::steer(ctx, control).await?,
        }),
        Request::CheckUpdates => Ok(Reply::Versions(Box::new(ops::check_updates(ctx).await?))),
        Request::RemoteStatus => Ok(Reply::Remote(Box::new(ctx.remote.view()))),
        Request::ConfigureRemote { change } => {
            let view = ctx.remote.configure(change).await?;
            Ok(Reply::Remote(Box::new(view)))
        }
        Request::RemotePair { role } => Ok(Reply::RemotePairing(
            ctx.remote.pair(role.unwrap_or_default())?,
        )),
        Request::RemoteRevoke { device } => {
            Ok(Reply::Remote(Box::new(ctx.remote.revoke(&device)?)))
        }
        Request::Gc {
            older_than_secs,
            force,
            preview,
        } => {
            let older_than = older_than_secs.map(archon_core::age::Age::from_secs);
            let report = if preview {
                crate::gc::preview(ctx, older_than, force).await?
            } else {
                crate::gc::collect(ctx, older_than, force).await?
            };
            Ok(Reply::Gc(Box::new(report)))
        }
        request => handle_protocol_24(ctx, request).await,
    }
}

/// The requests protocol 24 added, each served from its owner's file.
async fn handle_protocol_24(ctx: &DaemonContext, request: Request) -> Result<Reply, ArchonError> {
    match request {
        Request::ItemAgentStates { item } => item_agents::get(ctx, &item).await,
        Request::SubscribeChanges { after } => changes::subscribe(ctx, after).await,
        Request::ChangesPage { after, limit } => changes::page(ctx, after, limit).await,
        Request::ItemHistory { item, limit } => changes::item_history(ctx, &item, limit).await,
        Request::TaskGraph { filter, limit } => graph::task_graph(ctx, filter, limit).await,
        Request::RunPlan { run } => graph::run_plan(ctx, &run).await,
        Request::ItemLinks { item } => github_links::item_links(ctx, &item).await,
        Request::IssueItems { reference } => github_links::issue_items(ctx, &reference).await,
        Request::LinkIssue {
            item,
            reference,
            relation,
        } => github_links::set_link(ctx, &item, &reference, relation, true).await,
        Request::UnlinkIssue {
            item,
            reference,
            relation,
        } => github_links::set_link(ctx, &item, &reference, relation, false).await,
        Request::ListGithubObjects {
            repo,
            kind,
            state,
            limit,
        } => github_links::list_objects(ctx, &repo, kind, state, limit).await,
        Request::ImportIssue {
            reference,
            pipeline,
            priority,
        } => github_links::import_issue(ctx, &reference, pipeline, priority).await,
        Request::WatchRepo {
            repo,
            interval_minutes,
            remove,
        } => repo_watch::set(ctx, &repo, interval_minutes, remove).await,
        Request::RepoWatches => repo_watch::list(ctx).await,
        request => handle_operator(ctx, request).await,
    }
}

async fn handle_operator(ctx: &DaemonContext, request: Request) -> Result<Reply, ArchonError> {
    match request {
        Request::Notify { kind, text, item } => operator::notify(ctx, kind, &text, item).await,
        Request::ClearNotifications { item } => operator::clear_notifications(ctx, item).await,
        Request::AskOperator {
            text,
            item,
            options,
            caller,
        } => operator::ask(ctx, &text, item, options, caller).await,
        Request::Answer {
            question,
            text,
            chat,
        } => {
            let via = if chat {
                AnswerVia::ChatCommand
            } else {
                AnswerVia::Archon
            };
            let answered = answer_question(ctx, &question, &text, via).await?;
            chat_answered(ctx, answered, &text, chat).await
        }
        Request::RecordChatAnswer {
            question,
            answer,
            caller,
        } => operator::record_chat_answer(ctx, &question, &answer, caller.as_ref()).await,
        Request::WithdrawQuestion {
            question,
            reason,
            caller,
        } => operator::withdraw_question(ctx, &question, &reason, caller.as_ref()).await,
        Request::ListQuestions { open_only } => operator::questions(ctx, open_only).await,
        Request::FeedHistory {
            before,
            limit,
            verbose,
        } => operator::history(ctx, before, limit, verbose).await,
        Request::Conversation {
            after,
            before,
            limit,
            wait,
        } => conversation::conversation(ctx, after, before, limit, wait).await,
        Request::PublishReport { title, path, item } => {
            operator::publish_report(ctx, &title, &path, item.as_ref()).await
        }
        Request::ListReports => Ok(Reply::Reports(reports::list(ctx).await?)),
        Request::ReopenReport { report } => Ok(Reply::Report(reports::reopen(ctx, &report).await?)),
        Request::GithubWatcher => Ok(Reply::GithubWatcher(Box::new(github::watcher(ctx).await?))),
        Request::ConfigureGithubWatcher { change } => {
            let view = github::configure_existing(ctx, change).await?;
            Ok(Reply::GithubWatcher(Box::new(view)))
        }
        Request::GithubReply { thread, body } => {
            let url = github::post_reply(ctx, &thread, &body).await?;
            Ok(Reply::GithubComment { url })
        }
        Request::Tracked { .. } | Request::RequestStatus { .. } | Request::ForAgent { .. } => {
            Err(ArchonError::Invalid(format!(
                "{} is only valid as a request of its own",
                command_name(&request)
            )))
        }
        other => unreachable!("{} is routed above", command_name(&other)),
    }
}

/// The wire name of a request (`cmd`), for error messages.
pub(crate) fn command_name(request: &Request) -> String {
    let value = serde_json::to_value(request).expect("requests always serialize");
    let name = value["cmd"].as_str().expect("requests are tagged by cmd");
    assert!(!name.is_empty(), "a command has a name");
    name.to_owned()
}
