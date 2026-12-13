//! A completed reviewer whose result holds no verdict record at all is asked
//! once more, in its own conversation, for the record in the exact shape;
//! only when that answer is unreadable too is its lead told to replace it.

use archon_core::aether_ids::AetherTaskId;
use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::StageRun;
use archon_pipeline::review::assignment_lines;
use archon_pipeline::review::roles::VerificationRole;

use super::{RecordAction, SHAPE};
use crate::context::DaemonContext;
use crate::executor::{agent_hold, resume};

/// The record a reviewer is asked again for: a verdict, a standalone explicit
/// review's final `VERDICT:` line, or under the role strategy its role's record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
    Verdict,
    Explicit,
    Role(VerificationRole),
}

/// What a standalone explicit review returns: the gate reads its final line.
const EXPLICIT_SHAPE: &str = "End by calling `complete_task` with `structured` set to \
{\"head\": \"<full commit you read>\", \"base\": \"<commit the diff starts at>\", \"findings\": [...]}, \
each finding marked \"blocking\": true or false, and end your summary with the line VERDICT: PASS \
or VERDICT: FAIL. If you cannot call it, your final message is exactly two lines: \
Review result: <that JSON> then VERDICT: PASS or VERDICT: FAIL.";

impl Shape {
    /// The exact record to return, as the reviewer is told it.
    pub(super) fn text(self) -> String {
        let role = match self {
            Self::Verdict => return SHAPE.to_owned(),
            Self::Explicit => return EXPLICIT_SHAPE.to_owned(),
            Self::Role(role) => role,
        };
        let text = format!(
            "End by calling `complete_task` with `structured` set to {{\"role\": \"{role}\", \
             \"outcome\": \"ACCEPTED\", \"ACCEPTED_WITH_RECOMMENDATIONS\" or \"BLOCKED\", \
             \"head\": \"<full commit you read>\", \"base\": \"<commit the diff starts at>\", \
             \"findings\": [...]}}, each finding with a \"summary\" and \"blocking\": true or false, \
             and end your summary with the line VERDICT: <that outcome>. If you cannot call it, \
             your final message is exactly two lines: Review result: <that JSON> then VERDICT: <that outcome>."
        );
        assert!(text.contains(role.as_str()), "the shape names the role");
        text
    }
}

/// Ask `reviewer`, whose result held no record, once more for it in `shape`, saying
/// `why`, with its task's assignment, and tell its lead to wait. The lead
/// replaces it when it was already asked or Aether will not wake it. The ask
/// is stored first, so one whose answer was lost is asked again, or its lead
/// told once the reviewer is seen live.
pub(super) async fn ask(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
    why: &str,
    shape: Shape,
) -> Result<RecordAction, ArchonError> {
    assert!(!why.is_empty(), "the reviewer is told why");
    let task = reviewer
        .task
        .as_ref()
        .expect("a settled reviewer has a task");
    let assigned = assignment_lines(&ctx.backend.review_assignment(task).await?);
    let key = key(stage, reviewer);
    let retried = {
        let mut store = ctx.store.lock().await;
        let current = store.stage_run(&stage.id)?;
        if current.state.is_terminal() || current.aether_task != stage.aether_task {
            return Ok(RecordAction::Handled);
        }
        if agent_hold::held_by(&store, &current)?.is_some() {
            return Ok(RecordAction::Deferred);
        }
        let state = store.kv_get(&key)?;
        if state.as_deref().is_some_and(|state| state != ASKING) {
            return Ok(RecordAction::Continue);
        }
        store.kv_set(&key, ASKING)?;
        state.is_some()
    };
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = format!(
        "{assigned}Archon could not read a review record in your result: {why}. Give it again for \
         the same review; do not review anew. {}",
        shape.text()
    );
    reopen(ctx, stage, reviewer, &key, &text, retried).await
}

async fn reopen(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
    key: &str,
    text: &str,
    retried: bool,
) -> Result<RecordAction, ArchonError> {
    assert!(reviewer.task.is_some(), "the reviewer has a finished task");
    assert_eq!(stage.aether_agent.as_ref(), Some(&reviewer.parent));
    let delivery = format!("archon:review-again:{}:{}", stage.id, reviewer.agent);
    let woken = match ctx.backend.reopen(&reviewer.agent, text, &delivery).await {
        Ok(woken) => woken,
        Err(error) if resume::unanswered(&error) || error.is_store() => return Err(error),
        Err(refusal) => {
            tracing::warn!(stage = %stage.id, reviewer = %reviewer.agent, %refusal, "reviewer not asked again for its record");
            ctx.store.lock().await.kv_set(key, "refused")?;
            return Ok(RecordAction::Continue);
        }
    };
    if retried && Some(&woken.task) == reviewer.task.as_ref() {
        // The lost ask was answered already, and unreadably: replace it.
        ctx.store.lock().await.kv_set(key, ANSWERED)?;
        return Ok(RecordAction::Continue);
    }
    if Some(&woken.task) == reviewer.task.as_ref() {
        return Err(ArchonError::Protocol(format!(
            "Aether reopened reviewer {} on its finished task {}",
            reviewer.agent, woken.task
        )));
    }
    ctx.store
        .lock()
        .await
        .kv_set(key, &format!("{ASKED}{}", woken.task))?;
    tell_lead(ctx, stage, reviewer, &woken.task).await?;
    Ok(RecordAction::Handled)
}

/// Whether `reviewer` of `stage` was already asked again, or the wake refused.
pub(super) async fn was_asked(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
) -> Result<bool, ArchonError> {
    let state = ctx.store.lock().await.kv_get(&key(stage, reviewer))?;
    assert!(
        state.as_deref().is_none_or(|s| !s.is_empty()),
        "a re-ask state says something"
    );
    Ok(state.is_some_and(|state| state != ASKING))
}

/// Tell the lead of the live `reviewer` asked again on its current task, if
/// that note did not go out yet: Aether's answer to the ask or the note was lost.
pub(super) async fn told_late(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
) -> Result<(), ArchonError> {
    let Some(task) = reviewer.task.as_ref() else {
        return Ok(());
    };
    let state = ctx.store.lock().await.kv_get(&key(stage, reviewer))?;
    let asked_on = state.as_deref().and_then(|s| s.strip_prefix(ASKED));
    if state.as_deref() != Some(ASKING) && asked_on != Some(task.as_str()) {
        return Ok(());
    }
    tell_lead(ctx, stage, reviewer, task).await
}

/// The note that `reviewer` was asked again on `task`, then marked told.
async fn tell_lead(
    ctx: &DaemonContext,
    stage: &StageRun,
    reviewer: &Descendant,
    task: &AetherTaskId,
) -> Result<(), ArchonError> {
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(&reviewer.parent),
        "the reviewer's lead holds the stage"
    );
    let note = format!(
        "Archon asked reviewer {} once more for its review record, as its result held \
         none it could read. Wait for its task {task} before you complete, and keep it in \
         `review.reviewers`; if that answer is unreadable too, you will be told.",
        reviewer.agent
    );
    let to = (&reviewer.parent, &reviewer.agent);
    super::send(ctx, stage, to, &note, "review-asked").await?;
    let told = format!("{TOLD}{task}");
    ctx.store.lock().await.kv_set(&key(stage, reviewer), &told)
}

/// The states of a reviewer's re-ask: being asked, asked on a task, its
/// lead told of it, or answered before Archon heard it was asked.
const ASKING: &str = "asking";
const ANSWERED: &str = "answered";
const ASKED: &str = "asked:";
const TOLD: &str = "told:";

fn key(stage: &StageRun, reviewer: &Descendant) -> String {
    format!("review_again:{}:{}", stage.id, reviewer.agent)
}
