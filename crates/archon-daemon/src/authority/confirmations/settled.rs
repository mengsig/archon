//! Closing confirmations whose answer could no longer do anything. Closing
//! never applies the change: a closed confirmation's state forbids it.

use archon_core::error::ArchonError;
use archon_core::notify::Question;
use archon_core::protocol::{PauseTarget, Request};
use serde_json::Value;

use super::{Confirmation, State, actions, load, save};
use crate::{context::DaemonContext, feed, knobs, resolve::RepoEnv};

/// Why a confirmation's question closes without an answer.
#[derive(Debug)]
enum Settled {
    AlreadyEnded,
    InForce,
    /// Execution began and did not finish; nothing tells how far it got.
    Interrupted,
    Unappliable(String),
}

impl Settled {
    fn reason(&self) -> String {
        match self {
            Self::AlreadyEnded => "this confirmation already ended".into(),
            Self::InForce => "the change is already in force".into(),
            Self::Interrupted => {
                "applying it was interrupted; inspect settings, nothing was undone".into()
            }
            Self::Unappliable(why) => format!("it can no longer be applied: {why}"),
        }
    }

    /// The operator is told when the change may not be what they expect.
    fn tells_operator(&self) -> bool {
        matches!(self, Self::Interrupted | Self::Unappliable(_))
    }
}

/// Close every open authority confirmation that is settled.
pub(crate) async fn close(ctx: &DaemonContext) -> Result<(), ArchonError> {
    // An answer is routed and recorded under `answering`, so none is in flight.
    let _answering = ctx.answering.lock().await;
    let _changes = ctx.authority_changes.lock().await;
    let open = ctx.store.lock().await.questions(true)?;
    debug_assert!(open.iter().all(Question::is_open), "asked for open ones");
    for question in open {
        let Some(pending) = load(ctx, &question.id).await? else {
            continue;
        };
        match verdict(ctx, &pending).await {
            Ok(Some(settled)) => withdraw(ctx, &question, pending, settled).await?,
            Ok(None) => {}
            Err(error) if error.is_store() => return Err(error),
            // Unreadable now (Aether, a broken repository file): asked again next pass.
            Err(error) => {
                tracing::warn!(%error, question = question.number, "a confirmation was not checked");
            }
        }
    }
    Ok(())
}

async fn verdict(
    ctx: &DaemonContext,
    pending: &Confirmation,
) -> Result<Option<Settled>, ArchonError> {
    Ok(match pending.state {
        State::Applied | State::Declined => Some(Settled::AlreadyEnded),
        State::Executing => Some(Settled::Interrupted),
        State::Waiting if in_force(ctx, &pending.action).await? => Some(Settled::InForce),
        State::Waiting => refusal(ctx, pending).await?.map(Settled::Unappliable),
    })
}

/// Why a "yes" would be refused from now on; `None` while it would be taken.
async fn refusal(
    ctx: &DaemonContext,
    pending: &Confirmation,
) -> Result<Option<String>, ArchonError> {
    assert_eq!(pending.state, State::Waiting, "only a waiting one applies");
    if pending.evidence.channel.is_github() && !ctx.config.authority.github_may_loosen {
        return Ok(Some(
            "GitHub loosening is disabled by authority.github_may_loosen".into(),
        ));
    }
    match actions::check_channel(ctx, &pending.evidence, &pending.action).await {
        Ok(()) => {}
        Err(error @ (ArchonError::Forbidden(_) | ArchonError::NotFound(_))) => {
            return Ok(Some(error.to_string()));
        }
        Err(error) => return Err(error),
    }
    match actions::snapshot(ctx, &pending.action).await {
        Ok(current) if current == pending.before => Ok(None),
        Ok(_) => Ok(Some("the settings changed since it was asked".into())),
        Err(error @ ArchonError::NotFound(_)) => Ok(Some(error.to_string())),
        Err(error) => Err(error),
    }
}

/// Whether applying `action` now would change nothing. Actions whose effect
/// cannot be read back are never reported as in force.
async fn in_force(ctx: &DaemonContext, action: &Request) -> Result<bool, ArchonError> {
    match read_in_force(ctx, action).await {
        // A subject that is gone is reported by `refusal`.
        Err(ArchonError::NotFound(_) | ArchonError::Invalid(_)) => Ok(false),
        result => result,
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
        _ => Ok(false),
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

async fn withdraw(
    ctx: &DaemonContext,
    question: &Question,
    mut pending: Confirmation,
    settled: Settled,
) -> Result<(), ArchonError> {
    assert!(question.is_open(), "only an open question is withdrawn");
    assert!(
        pending.state != State::Waiting || !matches!(settled, Settled::AlreadyEnded),
        "a waiting confirmation has not ended"
    );
    let reason = settled.reason();
    // Recorded first, so a crash leaves a question that can never apply.
    if pending.state != State::Applied {
        pending.state = State::Declined;
    }
    save(ctx, &question.id, &pending).await?;
    let closed =
        ctx.store
            .lock()
            .await
            .withdraw_question(&question.id, &reason, archon_core::now())?;
    crate::authority::audit(
        ctx,
        &pending.evidence,
        "confirmation",
        &format!("withdrawn: {reason}"),
        pending.before,
        Value::Null,
    )
    .await?;
    feed::publish(ctx, closed.into_iter().collect());
    if settled.tells_operator() {
        let text = format!(
            "Q{} is closed: {reason}. Ask for the change again if you still want it.",
            question.number
        );
        feed::system(ctx, text).await?;
    }
    Ok(())
}
