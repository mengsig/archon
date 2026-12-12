//! A confirmation carries its exact action, observed state and reply binding.

use archon_core::authority::OperatorMessage;
use archon_core::error::ArchonError;
use archon_core::id::QuestionId;
use archon_core::notify::{AnswerVia, FeedEntry, Question};
use archon_core::protocol::{Reply, Request};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{actions, apply_audited};
use crate::{context::DaemonContext, feed, handlers};

mod settled;
pub(crate) use settled::close as close_settled;

const PREFIX: &str = "authority_confirmation:";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Confirmation {
    action: Request,
    before: Value,
    evidence: OperatorMessage,
    /// The verified words of `evidence` that authorize it; the whole text when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quote: Option<String>,
    asked_at: archon_core::Timestamp,
    first_reply: Option<u64>,
    state: State,
}

impl Confirmation {
    async fn check_channel(&self, ctx: &DaemonContext) -> Result<(), ArchonError> {
        actions::check_channel(ctx, &self.evidence, &self.action).await?;
        if self.evidence.channel.is_github() && !ctx.config.authority.github_may_loosen {
            return Err(ArchonError::Forbidden(
                "GitHub loosening is disabled by authority.github_may_loosen".into(),
            ));
        }
        Ok(())
    }

    async fn snapshot_matches(&self, ctx: &DaemonContext) -> Result<bool, ArchonError> {
        Ok(actions::snapshot(ctx, &self.action).await? == self.before)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Waiting,
    Executing,
    Applied,
    Declined,
}

fn key(id: &QuestionId) -> String {
    format!("{PREFIX}{id}")
}

async fn load(ctx: &DaemonContext, id: &QuestionId) -> Result<Option<Confirmation>, ArchonError> {
    ctx.store
        .lock()
        .await
        .kv_get(&key(id))?
        .map(|s| serde_json::from_str(&s).map_err(Into::into))
        .transpose()
}

pub(super) async fn is_confirmation(
    ctx: &DaemonContext,
    id: &QuestionId,
) -> Result<bool, ArchonError> {
    Ok(load(ctx, id).await?.is_some())
}

async fn save(
    ctx: &DaemonContext,
    id: &QuestionId,
    confirmation: &Confirmation,
) -> Result<(), ArchonError> {
    ctx.store
        .lock()
        .await
        .kv_set(&key(id), &serde_json::to_string(confirmation)?)
}

pub(super) async fn ask(
    ctx: &DaemonContext,
    (evidence, quote): (&OperatorMessage, &str),
    action: Request,
    before: Value,
) -> Result<Reply, ArchonError> {
    let now = archon_core::now();
    let text = super::describe::question(&action, &before, &evidence.channel)?;
    let question = Question {
        id: QuestionId::new(),
        number: 0,
        text,
        options: vec!["yes".into(), "no".into()],
        item: None,
        aether: None,
        asked_by: None,
        asked_at: now,
        answer: None,
        answered_at: None,
    };
    let confirmation = Confirmation {
        action,
        before,
        evidence: evidence.clone(),
        quote: Some(quote.trim().to_owned()),
        asked_at: now,
        first_reply: None,
        state: State::Waiting,
    };
    // Persist the restricted route first. A crash may leave an invisible
    // record; it cannot turn a confirmation into an orchestrator question.
    save(ctx, &question.id, &confirmation).await?;
    let question = ctx.store.lock().await.insert_question(&question)?;
    feed::append(ctx, FeedEntry::Question(question.clone())).await?;
    super::audit(
        ctx,
        evidence,
        "confirmation",
        "awaiting operator",
        confirmation.before,
        serde_json::to_value(&confirmation.action)?,
    )
    .await?;
    Ok(Reply::Question(question))
}

pub(super) async fn check_answer(
    ctx: &DaemonContext,
    id: &QuestionId,
    evidence: &OperatorMessage,
    answer: &str,
) -> Result<(), ArchonError> {
    let Some(pending) = load(ctx, id).await? else {
        return Ok(());
    };
    match yes_no(answer) {
        Some(false) => actions::check_answerer(ctx, evidence).await?,
        _ => actions::check_channel(ctx, evidence, &pending.action).await?,
    }
    use archon_core::authority::OperatorChannel;
    if !matches!(
        evidence.channel,
        OperatorChannel::Cli | OperatorChannel::ArchonChat
    ) && evidence.channel != pending.evidence.channel
    {
        return Err(ArchonError::Forbidden(
            "answer this confirmation in its original channel and GitHub thread".into(),
        ));
    }
    if evidence.channel.is_github()
        && !ctx.config.authority.github_may_loosen
        && yes_no(answer) == Some(true)
    {
        return Err(ArchonError::Forbidden(
            "GitHub loosening is disabled by authority.github_may_loosen".into(),
        ));
    }

    if evidence.at < pending.asked_at {
        return Err(ArchonError::Forbidden(
            "the operator answer predates the confirmation".into(),
        ));
    }
    Ok(())
}

pub(super) async fn decide(
    ctx: &DaemonContext,
    question: &Question,
    text: &str,
) -> Result<bool, ArchonError> {
    let _changes = ctx.authority_changes.lock().await;
    let Some(mut pending) = load(ctx, &question.id).await? else {
        return Ok(false);
    };
    let Some(yes) = yes_no(text) else {
        return Err(ArchonError::Invalid(
            "answer this authority confirmation with yes or no".into(),
        ));
    };
    if !yes {
        decline(ctx, &question.id, pending).await?;
        return Ok(true);
    }
    if pending.state != State::Waiting {
        return Err(ArchonError::InvalidTransition("this authority confirmation already ended or began execution; inspect settings before requesting another".into()));
    }
    pending.check_channel(ctx).await?;
    if !pending.snapshot_matches(ctx).await? {
        return Err(ArchonError::InvalidTransition(
            "settings changed since this question; reject it and request a fresh confirmation"
                .into(),
        ));
    }
    // Persist before effects: a crash or ambiguous external failure must not
    // replay an approved operation just because its question is still open.
    pending.state = State::Executing;
    save(ctx, &question.id, &pending).await?;
    let quote = pending.quote.as_deref().unwrap_or(&pending.evidence.text);
    assert!(
        pending.evidence.text.contains(quote),
        "a confirmation cites its own message"
    );
    apply_audited(
        ctx,
        (&pending.evidence, quote),
        pending.action.clone(),
        pending.before.clone(),
    )
    .await?;
    pending.state = State::Applied;
    save(ctx, &question.id, &pending).await?;
    Ok(true)
}

/// A "no" closes a confirmation however stale it is; it applies nothing.
async fn decline(
    ctx: &DaemonContext,
    id: &QuestionId,
    mut pending: Confirmation,
) -> Result<(), ArchonError> {
    let outcome = match pending.state {
        State::Waiting => "declined",
        State::Executing => {
            "closed after an interrupted operation; inspect settings, no effects were undone"
        }
        State::Applied => "closed after it was applied; no effects were undone",
        State::Declined => "closed; it was already declined",
    };
    if pending.state != State::Applied {
        pending.state = State::Declined;
    }
    save(ctx, id, &pending).await?;
    super::audit(
        ctx,
        &pending.evidence,
        "confirmation",
        outcome,
        pending.before,
        Value::Null,
    )
    .await
}

fn yes_no(text: &str) -> Option<bool> {
    match text
        .trim()
        .trim_end_matches(['.', '!'])
        .to_ascii_lowercase()
        .as_str()
    {
        "yes" | "y" | "approve" | "approved" | "go ahead" | "please go ahead" => Some(true),
        "no" | "n" | "reject" | "cancel" | "decline" => Some(false),
        _ => None,
    }
}

type Open = Vec<(Question, Confirmation)>;

/// The open authority confirmations still waiting, those no longer waiting,
/// and how many merge confirmations are open beside them.
async fn open_confirmations(ctx: &DaemonContext) -> Result<(Open, Open, usize), ArchonError> {
    let open = ctx.store.lock().await.questions(true)?;
    debug_assert!(open.iter().all(Question::is_open), "asked for open ones");
    let (mut waiting, mut stale, mut merges) = (Vec::new(), Vec::new(), 0);
    for question in open {
        if ctx
            .store
            .lock()
            .await
            .merge_by_question(&question.id)?
            .is_some()
        {
            merges += 1;
        }
        match load(ctx, &question.id).await? {
            Some(pending) if pending.state == State::Waiting => waiting.push((question, pending)),
            Some(pending) => stale.push((question, pending)),
            None => {}
        }
    }
    Ok((waiting, stale, merges))
}

fn may_reply(pending: &Confirmation, evidence: &OperatorMessage) -> bool {
    pending.evidence.agent == evidence.agent && evidence.at >= pending.asked_at
}

fn lone_stale(stale: Open, evidence: &OperatorMessage) -> Option<Question> {
    assert!(
        stale.iter().all(|(_, p)| p.state != State::Waiting),
        "a waiting confirmation takes only its first reply"
    );
    let mut theirs = stale.into_iter().filter(|(_, pending)| {
        may_reply(pending, evidence) && pending.evidence.channel == evidence.channel
    });
    let first = theirs.next();
    first.filter(|_| theirs.next().is_none()).map(|(q, _)| q)
}

pub(super) async fn bare_reply(
    ctx: &DaemonContext,
    evidence: &OperatorMessage,
) -> Result<bool, ArchonError> {
    let changes = ctx.authority_changes.lock().await;
    let (confirmations, stale, other_confirmations) = open_confirmations(ctx).await?;
    let nothing_waits = confirmations.is_empty() && other_confirmations == 0;
    let only_one = confirmations.len() + other_confirmations == 1;
    let reply = yes_no(crate::operator_commands::command_text(
        &evidence.text,
        evidence.channel.is_github(),
    ));
    let mut target = None;
    for (question, mut pending) in confirmations {
        if !may_reply(&pending, evidence) {
            continue;
        }
        let first = pending.first_reply.is_none();
        if first {
            pending.first_reply = Some(evidence.seq);
            save(ctx, &question.id, &pending).await?;
        }
        if !only_one || pending.evidence.channel != evidence.channel {
            continue;
        }
        if first || (reply == Some(false) && Box::pin(settled::proved_stale(ctx, &pending)).await?)
        {
            target = Some(question);
        }
    }
    // A "no" grants nothing, so it also closes one that no longer waits.
    if nothing_waits && reply == Some(false) {
        target = lone_stale(stale, evidence);
    }
    let Some(question) = target else {
        return Ok(false);
    };
    let Some(yes) = reply else {
        return Ok(false);
    };
    drop(changes);
    check_answer(ctx, &question.id, evidence, if yes { "yes" } else { "no" }).await?;
    super::audit(
        ctx,
        evidence,
        "answer confirmation",
        "received",
        serde_json::to_value(&question)?,
        serde_json::json!({"answer": yes}),
    )
    .await?;
    handlers::answer_question(
        ctx,
        &question.id,
        if yes { "yes" } else { "no" },
        AnswerVia::ChatCommand,
    )
    .await?;
    Ok(true)
}
