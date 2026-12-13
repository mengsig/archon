//! Closing confirmations whose answer could no longer do anything. Closing
//! never applies the change: a closed confirmation's state forbids it.

use archon_core::error::ArchonError;
use archon_core::notify::Question;
use serde_json::Value;

use super::{Confirmation, State, load, save};
use crate::{context::DaemonContext, feed};

mod effect;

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
        State::Waiting => waiting(ctx, pending).await?,
    })
}

pub(super) async fn proved_stale(
    ctx: &DaemonContext,
    pending: &Confirmation,
) -> Result<bool, ArchonError> {
    assert_eq!(
        pending.state,
        State::Waiting,
        "ended confirmations have their own route"
    );
    match waiting(ctx, pending).await {
        Ok(settled) => Ok(settled.is_some()),
        Err(error) if error.is_store() => Err(error),
        Err(error) => {
            tracing::warn!(%error, "late bare rejection could not be matched to a stale confirmation");
            Ok(false)
        }
    }
}

async fn waiting(
    ctx: &DaemonContext,
    pending: &Confirmation,
) -> Result<Option<Settled>, ArchonError> {
    let checked = match effect::check(ctx, &pending.action).await {
        Ok(true) => return Ok(Some(Settled::InForce)),
        Err(error @ (ArchonError::Invalid(_) | ArchonError::NotFound(_))) => {
            return Ok(Some(Settled::Unappliable(error.to_string())));
        }
        Err(error) if error.is_store() => return Err(error),
        checked => checked,
    };
    match refusal(ctx, pending).await? {
        Some(reason) => Ok(Some(Settled::Unappliable(reason))),
        None => checked.map(|_| None),
    }
}

/// Why a "yes" would be refused from now on; `None` while it would be taken.
async fn refusal(
    ctx: &DaemonContext,
    pending: &Confirmation,
) -> Result<Option<String>, ArchonError> {
    assert_eq!(pending.state, State::Waiting, "only a waiting one applies");
    match pending.check_channel(ctx).await {
        Ok(()) => {}
        Err(
            error
            @ (ArchonError::Forbidden(_) | ArchonError::NotFound(_) | ArchonError::Invalid(_)),
        ) => {
            return Ok(Some(error.to_string()));
        }
        Err(error) => return Err(error),
    }
    match pending.snapshot_matches(ctx).await {
        Ok(true) => Ok(None),
        Ok(false) => Ok(Some("the settings changed since it was asked".into())),
        Err(error @ ArchonError::NotFound(_)) => Ok(Some(error.to_string())),
        Err(error) => Err(error),
    }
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
