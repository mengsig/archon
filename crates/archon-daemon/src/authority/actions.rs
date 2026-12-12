//! The finite set of commands delegated operator authority can reach.

use archon_core::authority::OperatorMessage;
use archon_core::autonomy::EscalateMode;
use archon_core::error::ArchonError;
use archon_core::protocol::{ClientKind, PauseTarget, Reply, RepoPatch, Request};
use archon_core::queue::{Caps, QueueItem};
use archon_core::repo::{Repo, ShipMode};
use archon_core::risk_acceptance::RiskAcceptance;
use serde_json::{Value, json};

use crate::{context::DaemonContext, handlers, resolve::RepoEnv};

/// Who may say "no": the checks on the sender alone, none on the action.
pub(super) async fn check_answerer(
    ctx: &DaemonContext,
    message: &OperatorMessage,
) -> Result<(), ArchonError> {
    refuse_shared_aether_chat(ctx, message)?;
    super::scope::check_login(ctx, message).await
}

fn refuse_shared_aether_chat(
    ctx: &DaemonContext,
    message: &OperatorMessage,
) -> Result<(), ArchonError> {
    if matches!(
        message.channel,
        archon_core::authority::OperatorChannel::AetherChat
    ) && ctx.config.aether.mode != archon_core::config::AetherMode::Dedicated
    {
        return Err(ArchonError::Forbidden(
            "operator authority from Aether chat is disabled in shared mode".into(),
        ));
    }
    Ok(())
}

pub(super) async fn check_channel(
    ctx: &DaemonContext,
    message: &OperatorMessage,
    action: &Request,
) -> Result<(), ArchonError> {
    refuse_shared_aether_chat(ctx, message)?;
    if message.channel.is_github()
        && (matches!(
            action,
            Request::ConfigureGithubWatcher { .. } | Request::WatchRepo { .. }
        ) || matches!(action, Request::RepoAdd(add) if add.github_watch))
    {
        return Err(ArchonError::Forbidden(
            "GitHub cannot change watcher repositories, allowlists or operators; use operator chat"
                .into(),
        ));
    }
    super::scope::check_action(ctx, message, action).await?;
    if matches!(action, Request::UpdateLesson { patch, .. } if patch.is_empty()) {
        return Err(ArchonError::Invalid("lesson patch is empty".into()));
    }
    let allowed = match action {
        // Only an item's autonomy, which `apply` raises above its ceiling.
        Request::UpdateItem { patch, .. } => {
            let mut rest = patch.clone();
            rest.autonomy.take().is_some() && rest == Default::default()
        }
        // The operator's citation turns `autonomy.escalate` off as the item is made or retried.
        Request::Enqueue(_) | Request::RetryItem { .. } => turns_escalate_off(action),
        Request::SteerItem { .. } => false,
        action => action.changes_authority_state(),
    };
    if !allowed {
        return Err(ArchonError::Forbidden("this action is not available through operator authority; host lifecycle, destructive GC and nested requests stay excluded".into()));
    }
    Ok(())
}

/// Whether `action` is an enqueue or retry asking for `escalate = off`, the
/// one reason either goes through operator authority.
pub(super) fn turns_escalate_off(action: &Request) -> bool {
    let autonomy = match action {
        Request::Enqueue(enqueue) => Some(&enqueue.autonomy),
        Request::RetryItem { autonomy, .. } => autonomy.as_ref(),
        _ => None,
    };
    autonomy.is_some_and(|knobs| knobs.escalate == Some(EscalateMode::Off))
}

pub(super) async fn snapshot(ctx: &DaemonContext, action: &Request) -> Result<Value, ArchonError> {
    match action {
        Request::SetSettings { repo, .. } | Request::ResetSettings { repo } => {
            super::settings::snapshot(ctx, repo).await
        }
        Request::UpdateItem { item, .. } => {
            let item = ctx.store.lock().await.item(item)?;
            let policy = RepoEnv::load(ctx, item.repo.as_ref()).await?.autonomy(ctx);
            let mut snapshot = json!({
                "item": item.id,
                "autonomy": item.autonomy,
                "state": item.state,
                "ceiling": policy.ceiling,
            });
            // Only when held, so a snapshot of an item that never had one reads as before 1.7.2.
            if let Some(accepted) = &item.risk_acceptance {
                snapshot["risk_acceptance"] = serde_json::to_value(accepted)?;
            }
            Ok(snapshot)
        }
        Request::RepoUpdate { repo, .. } | Request::RepoRemove { repo } => {
            match ctx.store.lock().await.repo(repo) {
                Ok(repo) => {
                    let policy = RepoEnv::new(Some(repo.clone()))?.autonomy(ctx);
                    let mut value = serde_json::to_value(repo)?;
                    value["effective_autonomy"] = serde_json::to_value(policy)?;
                    Ok(value)
                }
                Err(ArchonError::NotFound(_)) => Ok(Value::Null),
                Err(error) => Err(error),
            }
        }
        Request::SetCaps { .. } => super::settings::snapshot(ctx, &None).await,
        // With the scopes holding agents: a pause made hard changes what a resume lifts.
        Request::Pause(_) | Request::Resume(_) => {
            let store = ctx.store.lock().await;
            let (_, agent_pauses) = crate::executor::agent_hold::status(&store)?;
            Ok(json!({"dispatch": store.pause_state()?, "agent_pauses": agent_pauses}))
        }
        Request::SetDirective { .. } | Request::ClearDirective { .. } => Ok(serde_json::to_value(
            ctx.store.lock().await.directives(archon_core::now())?,
        )?),
        Request::ConfigureGithubWatcher { .. } => {
            let status = ctx.aether.client()?.github_watcher().await?;
            Ok(json!({"revision":status.revision,"config":status.config}))
        }
        // These operations validate their domain invariants again at apply time.
        _ => Ok(json!({"request": action})),
    }
}

/// Refuse escalate=off for `item` before the operator is asked to confirm
/// what would be refused anyway: another pipeline, an external request, a started build.
async fn refuse_before_asking(ctx: &DaemonContext, item: &QueueItem) -> Result<(), ArchonError> {
    use crate::handlers::risk_accept::{Provenance, check_unstarted, decide_for};
    let operator = Provenance::Operator(RiskAcceptance::from_cli(archon_core::now()));
    let change = decide_for(ctx, item, Some(EscalateMode::Off), &operator).await?;
    check_unstarted(item, &change)
}

/// [`refuse_before_asking`] for an enqueue or retry: what the request itself
/// shows would be refused; the rest is checked again as it applies.
async fn refuse_new_before_asking(
    ctx: &DaemonContext,
    action: &Request,
) -> Result<(), ArchonError> {
    use crate::handlers::risk_accept::DIRECT_ONLY;
    assert!(turns_escalate_off(action), "only an escalate=off request");
    match action {
        Request::Enqueue(enqueue) if enqueue.origin.is_some() => Err(ArchonError::Forbidden(
            "an item queued for an external request never gets escalate=off; enqueue the work \
             without that origin"
                .into(),
        )),
        Request::Enqueue(enqueue) => match enqueue.pipeline.as_deref() {
            Some(pipeline) if pipeline != archon_pipeline::builtin::DEFAULT_PIPELINE => Err(
                ArchonError::Invalid(format!("{DIRECT_ONLY}; this request names {pipeline:?}")),
            ),
            _ => Ok(()),
        },
        // A retry starts a new run, so the item's own state is no refusal.
        Request::RetryItem { item, .. } => {
            use crate::handlers::risk_accept::{Provenance, decide_for};
            let item = ctx.store.lock().await.item(item)?;
            let operator = Provenance::Operator(RiskAcceptance::from_cli(archon_core::now()));
            decide_for(ctx, &item, Some(EscalateMode::Off), &operator)
                .await
                .map(|_| ())
        }
        other => unreachable!("not an enqueue or retry: {}", handlers::command_name(other)),
    }
}

pub(super) async fn needs_confirmation(
    ctx: &DaemonContext,
    action: &Request,
    before: &Value,
) -> Result<bool, ArchonError> {
    match action {
        Request::Pause(_) | Request::SetDirective { .. } => Ok(false),
        // Accepting risk loosens: it is confirmed, and refused where GitHub may not loosen.
        Request::Enqueue(_) | Request::RetryItem { .. } => {
            if !turns_escalate_off(action) {
                return Ok(false);
            }
            refuse_new_before_asking(ctx, action).await?;
            Ok(true)
        }
        Request::SetSettings { repo, settings, .. } => {
            super::settings::loosens(ctx, repo, settings, before).await
        }
        Request::ResetSettings { repo } => {
            super::settings::loosens(ctx, repo, &Default::default(), before).await
        }
        Request::UpdateItem { item, patch } => {
            let item = ctx.store.lock().await.item(item)?;
            let env = RepoEnv::load(ctx, item.repo.as_ref()).await?;
            let (base, _) = crate::knobs::item_specs(&env, &item)?;
            let policy = env.autonomy(ctx);
            let autonomy = patch.autonomy.as_ref().expect("allowlisted autonomy patch");
            if autonomy.escalate == Some(EscalateMode::Off) {
                refuse_before_asking(ctx, &item).await?;
                return Ok(true);
            }
            let after = crate::knobs::revise(&base, item.autonomy, autonomy, &policy)?;
            Ok(crate::knobs::check_raised(&policy, &env, &base, item.autonomy, after).is_err())
        }
        Request::SetCaps { caps } => {
            let old: archon_core::settings::SettingsView = serde_json::from_value(before.clone())?;
            Ok(caps_loosen(&old.effective.caps, caps))
        }
        Request::RepoUpdate { patch, .. } => {
            let repo: Repo = serde_json::from_value(before.clone())?;
            // Destructured so that a new field cannot skip this decision.
            let RepoPatch {
                ship,
                base_branch,
                default_pipeline,
                autonomy_max,
                grant_merge,
                merge_waive_checks,
                attribution,
                gh_user,
                tiers,
            } = patch;
            // The operator alone decides what a repository's pull requests attribute,
            // and which GitHub login publishes them.
            let waived_more = merge_waive_checks
                .as_ref()
                .is_some_and(|bases| bases.iter().any(|b| !repo.merge_waive_checks.contains(b)));
            if *grant_merge == Some(true) && !repo.grant_merge
                || waived_more
                || attribution.is_some_and(|a| a != repo.attribution)
                || gh_user.clone().apply(repo.gh_user.clone()) != repo.gh_user
                || *ship == Some(ShipMode::Pr) && repo.ship == ShipMode::Local
                || *base_branch != Default::default()
                || *default_pipeline != Default::default()
                || !tiers.is_keep()
            {
                return Ok(true);
            }
            if let Some(max) = autonomy_max {
                let old = RepoEnv::new(Some(repo.clone()))?.autonomy(ctx);
                let global = crate::settings::mirror(ctx).global.autonomy_max.over(
                    ctx.config
                        .autonomy
                        .max
                        .over(archon_core::autonomy::Autonomy::default_ceiling()),
                );
                let old_raw = repo.autonomy_max.over(global);
                let new_raw = max.over(global);
                let mut after = repo;
                after.autonomy_max = *max;
                let new = RepoEnv::new(Some(after))?.autonomy(ctx);
                return Ok(!new.ceiling.excess(old.ceiling).is_empty()
                    || !new_raw.excess(old_raw).is_empty());
            }
            Ok(false)
        }
        Request::Resume(
            PauseTarget::Global { hard: true } | PauseTarget::Repo { hard: true, .. },
        ) => Ok(true),
        // Conservative for actions whose direction cannot be ordered safely.
        _ => Ok(true),
    }
}

pub(super) fn caps_loosen(old: &Caps, new: &Caps) -> bool {
    (old.budgets_enabled && !new.budgets_enabled)
        || higher(old.budget_usd_total, new.budget_usd_total)
        || higher(old.budget_usd_daily, new.budget_usd_daily)
        || higher(old.budget_usd_per_item, new.budget_usd_per_item)
        || higher(
            old.max_parallel_agents.into(),
            new.max_parallel_agents.into(),
        )
        || higher(old.max_per_repo.into(), new.max_per_repo.into())
        || higher(old.max_active_runs.into(), new.max_active_runs.into())
        || old.max_per_pipeline.iter().any(|(key, old)| {
            higher(
                (*old).into(),
                (*new.max_per_pipeline.get(key).unwrap_or(&0)).into(),
            )
        })
}

fn higher(old: f64, new: f64) -> bool {
    old != 0.0 && (new == 0.0 || new > old)
}

/// Apply `action`; `cited`, the operator message behind it, decides any
/// `autonomy.escalate` it carries.
pub(super) async fn apply(
    ctx: &DaemonContext,
    action: Request,
    cited: RiskAcceptance,
) -> Result<Reply, ArchonError> {
    if let Request::UpdateItem { item, patch } = action {
        return handlers::update_item_autonomy_above_ceiling(
            ctx,
            &item,
            patch.autonomy.expect("allowlisted autonomy patch"),
            cited,
        )
        .await;
    }
    if turns_escalate_off(&action) {
        return Box::pin(handlers::route_cited(ctx, action, cited)).await;
    }
    // Only callers that checked the finite allowlist and verified authority
    // reach this internal router. No socket identity is fabricated.
    // The operator granted the authority this action runs under.
    let by = archon_core::steer::SteeredBy::Operator;
    Box::pin(handlers::route(ctx, ClientKind::ArchonCli, by, action)).await
}
