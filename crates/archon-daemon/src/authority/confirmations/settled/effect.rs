//! Ask the apply paths what can be established without writing anything.

use archon_core::error::ArchonError;
use archon_core::protocol::Request;

use crate::{context::DaemonContext, github, handlers};

/// `true` means the change is in force. `false` includes effects we cannot
/// prove from a read, such as confirming a lesson or creating feedback.
pub(super) async fn check(ctx: &DaemonContext, action: &Request) -> Result<bool, ArchonError> {
    let escalate_off = crate::authority::actions::turns_escalate_off(action);
    assert!(
        action.changes_authority_state() || escalate_off,
        "only confirmable actions"
    );
    match action {
        // A new item or run is never in force before the "yes" makes it.
        Request::Enqueue(_) | Request::RetryItem { .. } => Ok(false),
        Request::SetSettings {
            repo,
            settings,
            legacy_proposals,
        } => {
            let (_, before, after) =
                handlers::settings_change(ctx, repo.as_ref(), settings.clone(), *legacy_proposals)
                    .await?;
            Ok(before == after)
        }
        Request::ResetSettings { repo } => {
            Ok(handlers::overlay(ctx, repo.as_ref()).await?.1.is_empty())
        }
        Request::SetCaps { caps } => {
            let (before, after) = handlers::caps_change(ctx, caps).await?;
            Ok(before == after)
        }
        Request::RepoUpdate { repo, patch } => {
            handlers::repo_update_in_force(ctx, repo, patch.clone()).await
        }
        Request::RepoRemove { repo } => match ctx.store.lock().await.repo(repo) {
            Ok(_) => Ok(false),
            Err(ArchonError::NotFound(_)) => Ok(true),
            Err(error) => Err(error),
        },
        Request::RepoAdd(add) => handlers::check_registration(ctx, add).await.map(|_| false),
        Request::UpdateItem { item, patch } => match &patch.autonomy {
            Some(autonomy) => handlers::autonomy_in_force(ctx, item, autonomy).await,
            None => Ok(false),
        },
        Request::Resume(target) => handlers::resume_in_force(ctx, target).await,
        Request::ClearDirective { directive } => Ok(!ctx
            .store
            .lock()
            .await
            .clear_directives_needed(directive.as_ref())?),
        Request::ConfigureGithubWatcher { change } => {
            github::change_in_force(ctx, change.clone()).await
        }
        action => check_learning(ctx, action).await,
    }
}

async fn check_learning(ctx: &DaemonContext, action: &Request) -> Result<bool, ArchonError> {
    match action {
        Request::UpdateLesson { lesson, patch } => ctx
            .store
            .lock()
            .await
            .prepare_lesson_edit(lesson, patch)
            .map(|_| false),
        Request::LearningCorrect(request) => handlers::check_correction(ctx, request)
            .await
            .map(|()| false),
        Request::LearningUndo { feedback } => handlers::undo_in_force(ctx, feedback).await,
        Request::LearningRestoreMemory { feedback } => {
            handlers::restore_target(ctx, feedback).await.map(|_| false)
        }
        Request::LearningRetryMemory { feedback } => {
            handlers::check_retry(ctx, feedback).await.map(|()| false)
        }
        _ => Ok(false),
    }
}
