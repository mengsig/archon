//! What the present state says about a confirmation's action: whether it is
//! already in effect, or names something it could no longer be applied to.

use archon_aether::github::WatcherConfig;
use archon_core::error::ArchonError;
use archon_core::feedback::CurationState;
use archon_core::github::WatcherChange;
use archon_core::id::FeedbackId;
use archon_core::protocol::{PauseTarget, RepoAdd, Request};
use serde_json::Value;

use crate::{context::DaemonContext, knobs, resolve::RepoEnv};

/// Whether applying `action` now would change nothing. Actions whose effect
/// cannot be read back are never reported as in force.
pub(super) async fn in_force(ctx: &DaemonContext, action: &Request) -> Result<bool, ArchonError> {
    match read_in_force(ctx, action).await {
        // A subject that is gone is reported by `refused`.
        Err(ArchonError::NotFound(_) | ArchonError::Invalid(_)) => Ok(false),
        result => result,
    }
}

/// The read-only checks applying `action` makes before it writes.
async fn preconditions(ctx: &DaemonContext, action: &Request) -> Result<(), ArchonError> {
    assert!(action.changes_authority_state(), "only confirmable actions");
    match action {
        Request::ConfigureGithubWatcher { change } => watcher_after(ctx, change).await.map(drop),
        Request::RepoAdd(add) => unregistered(ctx, add).await,
        Request::UpdateLesson { lesson, .. } => {
            learning_enabled(ctx).await?;
            ctx.store.lock().await.lesson(lesson).map(drop)
        }
        Request::LearningCorrect(correction) => {
            learning_enabled(ctx).await?;
            correction.check()
        }
        Request::LearningUndo { feedback } => {
            learning_enabled(ctx).await?;
            revoked(ctx, feedback).await.map(drop)
        }
        Request::LearningRetryMemory { feedback } => {
            crate::handlers::check_retry(ctx, feedback).await
        }
        Request::LearningRestoreMemory { feedback } => {
            crate::handlers::restore_target(ctx, feedback)
                .await
                .map(drop)
        }
        _ => Ok(()),
    }
}

/// Why applying `action` would fail although its snapshot still matches.
pub(super) async fn refused(
    ctx: &DaemonContext,
    action: &Request,
) -> Result<Option<String>, ArchonError> {
    match preconditions(ctx, action).await {
        Ok(()) => Ok(None),
        Err(error @ (ArchonError::NotFound(_) | ArchonError::Invalid(_))) => {
            Ok(Some(error.to_string()))
        }
        Err(error) => Err(error),
    }
}

async fn read_in_force(ctx: &DaemonContext, action: &Request) -> Result<bool, ArchonError> {
    match action {
        Request::SetSettings { repo, settings, .. } => {
            Ok(scoped_settings(ctx, repo).await? == serde_json::to_value(settings)?)
        }
        Request::ResetSettings { repo } => {
            let default = archon_core::settings::OperatorSettings::default();
            Ok(scoped_settings(ctx, repo).await? == serde_json::to_value(default)?)
        }
        Request::SetCaps { caps } => {
            let global = crate::settings::read(ctx, None).await?;
            let mut after = global.clone();
            after.set_caps(caps);
            Ok(after == global)
        }
        Request::UpdateItem { item, patch } => {
            let Some(autonomy) = &patch.autonomy else {
                return Ok(false);
            };
            let item = ctx.store.lock().await.item(item)?;
            let env = RepoEnv::load(ctx, item.repo.as_ref()).await?;
            let (base, _) = knobs::item_specs(&env, &item)?;
            let after = knobs::revise(&base, item.autonomy, autonomy, &env.autonomy(ctx))?;
            Ok(after == item.autonomy)
        }
        Request::RepoUpdate { repo, patch } => {
            let current = ctx.store.lock().await.repo(repo)?;
            let after = crate::handlers::patched_repo(current.clone(), patch.clone())?;
            Ok(after == current)
        }
        Request::RepoRemove { repo } => match ctx.store.lock().await.repo(repo) {
            Ok(_) => Ok(false),
            Err(ArchonError::NotFound(_)) => Ok(true),
            Err(error) => Err(error),
        },
        Request::Resume(target) => resumed(ctx, target).await,
        action => read_other_in_force(ctx, action).await,
    }
}

async fn scoped_settings(
    ctx: &DaemonContext,
    repo: &Option<archon_core::protocol::RepoRef>,
) -> Result<Value, ArchonError> {
    let id = match repo {
        Some(repo) => Some(ctx.store.lock().await.repo(repo)?.id),
        None => None,
    };
    let scoped = crate::settings::read(ctx, id.as_ref()).await?;
    Ok(serde_json::to_value(scoped)?)
}

async fn resumed(ctx: &DaemonContext, target: &PauseTarget) -> Result<bool, ArchonError> {
    let store = ctx.store.lock().await;
    let paused = store.pause_state()?;
    Ok(match target {
        // A hard resume also wakes paused agents, which no state here shows.
        PauseTarget::Global { hard } => !hard && !paused.global,
        PauseTarget::Repo { name } => !paused.repos.contains(&store.repo(name)?.id),
        PauseTarget::Pipeline { name } => !paused.pipelines.contains(name),
    })
}

async fn read_other_in_force(ctx: &DaemonContext, action: &Request) -> Result<bool, ArchonError> {
    assert!(action.changes_authority_state(), "only confirmable actions");
    match action {
        Request::ClearDirective { directive } => {
            let active = ctx.store.lock().await.directives(archon_core::now())?;
            Ok(match directive {
                Some(id) => !active.iter().any(|d| &d.id == id),
                None => active.is_empty(),
            })
        }
        Request::ConfigureGithubWatcher { change } => watcher_in_force(ctx, change).await,
        Request::LearningUndo { feedback } => revoked(ctx, feedback).await,
        Request::LearningRestoreMemory { feedback } => {
            let stored = ctx.store.lock().await.operator_feedback(feedback)?;
            Ok(stored
                .curation
                .is_some_and(|c| c.state == CurationState::Restored))
        }
        _ => Ok(false),
    }
}

/// The watcher config as it is, and as `change` would leave it.
async fn watcher_after(
    ctx: &DaemonContext,
    change: &WatcherChange,
) -> Result<(WatcherConfig, WatcherConfig), ArchonError> {
    let orchestrator = crate::supervisor::current_orchestrator(ctx).await?;
    let current = ctx.aether.client()?.github_watcher().await?.config;
    let mut after = current.clone();
    crate::github::apply_change(&mut after, change.clone(), orchestrator.as_ref())?;
    Ok((current, after))
}

async fn watcher_in_force(
    ctx: &DaemonContext,
    change: &WatcherChange,
) -> Result<bool, ArchonError> {
    match watcher_after(ctx, change).await {
        Ok((current, after)) => Ok(current == after),
        // Removing what is not watched would change nothing.
        Err(ArchonError::NotFound(_)) if matches!(change, WatcherChange::Remove { .. }) => Ok(true),
        Err(error) => Err(error),
    }
}

async fn revoked(ctx: &DaemonContext, id: &FeedbackId) -> Result<bool, ArchonError> {
    let feedback = ctx.store.lock().await.operator_feedback(id)?;
    Ok(feedback.revoked_at.is_some())
}

async fn learning_enabled(ctx: &DaemonContext) -> Result<(), ArchonError> {
    match ctx.store.lock().await.learning_config()?.enabled {
        true => Ok(()),
        false => Err(ArchonError::Invalid("learning is disabled".into())),
    }
}

/// A registered path cannot be registered again.
async fn unregistered(ctx: &DaemonContext, add: &RepoAdd) -> Result<(), ArchonError> {
    let repos = ctx.store.lock().await.repos()?;
    let path = add.path.clone();
    let real = tokio::task::spawn_blocking(move || std::fs::canonicalize(&path).unwrap_or(path))
        .await
        .map_err(|e| ArchonError::io("repository path", std::io::Error::other(e)))?;
    match repos.iter().find(|r| r.path == real) {
        Some(repo) => Err(ArchonError::Invalid(format!(
            "{} is already registered as {}",
            real.display(),
            repo.name
        ))),
        None => Ok(()),
    }
}
