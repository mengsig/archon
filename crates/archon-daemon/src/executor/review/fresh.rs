//! One replacement for each reviewer whose result has no readable verdict.
//!
//! A reviewer that completed with a readable verdict always counts, whoever it
//! replaced: these records never refuse one. They only decide what the lead is told.
//! A reviewer that settles unreadable opens a request for one fresh reviewer, unless
//! it was itself delegated while an earlier request stood unanswered: then it was
//! that request's replacement. Once no other replacement of it still reads, the request
//! is spent and the lead is told to ship; Archon delivers a draft with the review open.

use archon_core::aether_ids::AetherAgentId;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::StageRun;
use archon_queue::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ReviewResult, own_children, reask, seen_when_settled};
use crate::context::DaemonContext;

#[derive(Serialize, Deserialize)]
struct Replacement {
    original: String,
    head: String,
    #[serde(default)]
    base: Option<String>,
    /// How many of the lead's children existed when the original settled: later ones replace it.
    seen: usize,
    /// The first reviewer delegated after the request that returned a readable verdict.
    reader: Option<String>,
    /// How many of the lead's children existed when `reader` answered: later ones are no spares.
    #[serde(default)]
    answered_at: Option<usize>,
    #[serde(default)]
    exhausted: bool,
    /// Replacements that settled with no readable verdict either.
    #[serde(default)]
    unread: Vec<String>,
}

impl Replacement {
    fn instruction(&self) -> String {
        format!(
            "Reviewer {} has no readable verdict and cannot clarify. Delegate one fresh reviewer for the same diff at {} (diff base: {}). Its readable verdict counts as soon as it completes.",
            self.original,
            self.head,
            self.base.as_deref().unwrap_or("whole change")
        )
    }

    /// Whether a reviewer `at` its lead's children was delegated while this request stood open.
    fn replaced_by(&self, at: usize) -> bool {
        self.reader.is_none() && at >= self.seen
    }

    /// Whether a reviewer `at` its lead's children was delegated while this request stood
    /// open but was answered by another: its own failure leaves nothing missing.
    fn spared_by(&self, at: usize) -> bool {
        self.reader.is_some() && at >= self.seen && self.answered_at.is_none_or(|end| at < end)
    }

    /// Whether a reviewer of `lead`'s other than `settled`, delegated while this request stood
    /// open, may still answer it: one not stopped and not recorded unreadable.
    fn still_answerable(
        &self,
        lead: &AetherAgentId,
        settled: &str,
        beneath: &[Descendant],
    ) -> bool {
        let mut later = beneath.iter().filter(|d| d.parent == *lead).skip(self.seen);
        later.any(|d| {
            let agent = d.agent.as_str();
            d.role.eq_ignore_ascii_case(REVIEWER_ROLE)
                && d.state != DescendantState::Stopped
                && agent != settled
                && agent != self.original
                && !self.unread.iter().any(|id| id == agent)
        })
    }
}

/// What a replacement that settled unreadable leaves of the requests it was delegated for.
#[derive(Debug, PartialEq)]
enum Unread {
    /// It replaced no open request.
    Nothing,
    /// Another replacement of each request it replaced still reads.
    Waiting,
    /// A request it replaced has no replacement left to answer it.
    Spent,
}

/// Record `agent`, `at`-th among `lead`'s children, as unreadable on each open request it
/// replaced; a request with no other replacement still reading is spent.
fn settle_unread(
    list: &mut [Replacement],
    (lead, agent, at): (&AetherAgentId, &str, usize),
    beneath: &[Descendant],
) -> Unread {
    let mut outcome = Unread::Nothing;
    for r in list.iter_mut().filter(|r| r.replaced_by(at)) {
        if !r.unread.iter().any(|id| id == agent) {
            r.unread.push(agent.to_owned());
        }
        r.exhausted = r.exhausted || !r.still_answerable(lead, agent, beneath);
        outcome = match (r.exhausted, outcome) {
            (true, _) | (false, Unread::Spent) => Unread::Spent,
            (false, _) => Unread::Waiting,
        };
    }
    assert!(
        outcome == Unread::Nothing || list.iter().any(|r| r.unread.iter().any(|id| id == agent)),
        "a replacement that settled unreadable is recorded"
    );
    outcome
}

pub(super) const EXHAUSTED: &str = "REVIEWER INFRASTRUCTURE: a replacement reviewer returned no readable verdict either, so this review cannot complete. Do not call `fail_task` for it. Once no reviewer of yours still reads, complete the stage with your ship record: Archon ships the committed change as a draft pull request that lists the open review state.";

const SPARE: &str = "has no readable verdict and is not counted: the reviewer it replaced was already answered by another.";

const WAITING: &str = "has no readable verdict and is not counted: another replacement of the same reviewer still reads, and its readable verdict counts.";

fn key(stage: &StageRun) -> String {
    format!("review_replacements:{}", stage.id)
}

fn read(store: &Store, stage: &StageRun) -> Result<Vec<Replacement>, ArchonError> {
    let key = key(stage);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("{key}: {e}")))
}

fn save(store: &mut Store, stage: &StageRun, list: &[Replacement]) -> Result<(), ArchonError> {
    assert!(!list.is_empty(), "only a stage with a request saves one");
    let raw = serde_json::to_string(list).map_err(|e| ArchonError::Store(e.to_string()))?;
    store.kv_set(&key(stage), &raw)
}

/// Why `stage`'s review cannot complete: each request whose replacements were all spent
/// without a readable verdict. A request still open is the lead's to answer.
pub(super) fn spent(store: &Store, stage: &StageRun) -> Result<Option<String>, ArchonError> {
    let list = read(store, stage)?;
    let missing: Vec<String> = list
        .iter()
        .filter(|r| r.reader.is_none() && r.exhausted)
        .map(|r| {
            let replacements = match r.unread.is_empty() {
                true => "and its replacement could not run".to_owned(),
                false => format!("nor did its replacement(s) {}", r.unread.join(", ")),
            };
            format!(
                "reviewer {} returned no readable verdict on {}, {replacements}",
                r.original, r.head
            )
        })
        .collect();
    assert!(missing.len() <= list.len());
    Ok((!missing.is_empty()).then(|| missing.join("; ")))
}

/// Whether the reviewer `at` its lead's children was delegated while a request of `stage`
/// stood open: it is that request's replacement, which always runs.
pub(super) fn replaces_open(
    store: &Store,
    stage: &StageRun,
    at: usize,
) -> Result<bool, ArchonError> {
    let list = read(store, stage)?;
    Ok(list.iter().any(|r| !r.exhausted && r.replaced_by(at)))
}

/// The instruction of `stage`'s first request still open to a replacement: the lead can still
/// delegate it, so the stage may not complete before it does.
pub(super) fn open_request(store: &Store, stage: &StageRun) -> Result<Option<String>, ArchonError> {
    let list = read(store, stage)?;
    let open = list.iter().find(|r| r.reader.is_none() && !r.exhausted);
    let note = open.map(Replacement::instruction);
    assert!(
        note.as_ref()
            .is_none_or(|n| n.contains("Delegate one fresh reviewer"))
    );
    Ok(note)
}

/// Whether `note` tells of a replacement whose failure leaves its request answered or answerable.
pub(super) fn is_spare(note: &str) -> bool {
    note.ends_with(SPARE) || note.ends_with(WAITING)
}

/// Where `child` stands among its lead's own children, oldest first.
fn position(child: &Descendant, beneath: &[Descendant]) -> Result<usize, ArchonError> {
    let children = own_children(&child.parent, beneath);
    let at = children.iter().position(|id| **id == child.agent);
    let at = at.ok_or_else(|| {
        ArchonError::Unavailable(format!("reviewer {} is no longer listed", child.agent))
    })?;
    assert!(at < children.len(), "a listed child has a place");
    Ok(at)
}

/// Record that `child` returned a readable verdict: it answers each request it was
/// delegated for. The verdict counts whatever this records.
pub(super) async fn answered(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
) -> Result<(), ArchonError> {
    let open = |r: &Replacement| r.reader.is_none();
    if !read(&*ctx.store.lock().await, stage)?.iter().any(open) {
        return Ok(());
    }
    let beneath = ctx.backend.descendants(&child.parent).await?;
    let at = position(child, &beneath)?;
    // Those delegated before it completed, not before this read: a queued completion is late.
    let children = match seen_when_settled(ctx, child, &beneath).await {
        Ok(seen) => seen,
        Err(ArchonError::NotFound(_)) => own_children(&child.parent, &beneath).len(),
        Err(error) => return Err(error),
    };
    assert!(at < children, "the reader existed when it answered");
    let mut store = ctx.store.lock().await;
    let mut list = read(&store, stage)?;
    let agent = child.agent.as_str();
    let mut changed = false;
    for r in list.iter_mut().filter(|r| r.replaced_by(at)) {
        r.reader = Some(agent.to_owned());
        r.answered_at = Some(children);
        changed = true;
    }
    if changed {
        save(&mut store, stage, &list)?;
    }
    Ok(())
}

async fn repair_range(
    ctx: &DaemonContext,
    stage: &StageRun,
    range: &Value,
) -> Result<(String, Option<String>), ArchonError> {
    let run = ctx.store.lock().await.run(&stage.run)?;
    let resolve = |value: &Value| -> Result<Option<String>, ArchonError> {
        let Some(sha) = value
            .as_str()
            .filter(|s| (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            return Ok(None);
        };
        crate::worktree::commit_id(&run.workspace, sha)
    };
    let head = match resolve(&range["head"])? {
        Some(head) => head,
        None => crate::executor::restatement::corrections::head_of(&run.workspace).await?,
    };
    let mut history = super::History::new(&run.workspace);
    if let Some(base) = resolve(&range["base"])?
        && base != head
        && history.holds(&base, &head)?
    {
        return Ok((head, Some(base)));
    }
    if !range["base"].is_null() {
        let tally = super::rounds::load_from(&*ctx.store.lock().await, &stage.id)?;
        for report in tally.reports.iter().rev() {
            if let Some(previous) = report.verdict()
                && let Some(base) = crate::worktree::commit_id(&run.workspace, &previous.head)?
                && base != head
                && history.holds(&base, &head)?
            {
                return Ok((head, Some(base)));
            }
        }
    }
    Ok((head, None))
}

/// A reviewer stopped before it answered (cancelled, out of budget) answers nothing. When it
/// was delegated while a request stood open, that request is spent and the lead is told so;
/// one Archon cancelled for its model or effort spends nothing, as the lead may delegate again.
pub(super) async fn cancelled(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
) -> Result<(), ArchonError> {
    {
        let store = ctx.store.lock().await;
        let open = |r: &Replacement| r.reader.is_none();
        if !read(&store, stage)?.iter().any(open)
            || crate::pump::cancelled_by_policy(&store, &child.agent)?
        {
            return Ok(());
        }
    }
    let beneath = ctx.backend.descendants(&child.parent).await?;
    let at = position(child, &beneath)?;
    let agent = child.agent.as_str();
    let unread = {
        let mut store = ctx.store.lock().await;
        let mut list = read(&store, stage)?;
        let unread = settle_unread(&mut list, (&child.parent, agent, at), &beneath);
        if unread != Unread::Nothing {
            save(&mut store, stage, &list)?;
        }
        unread
    };
    // A replay finds it recorded and tells the lead again.
    if unread != Unread::Spent {
        return Ok(());
    }
    let key = format!("archon:fresh-review-exhausted:{}", stage.id);
    match ctx.backend.send_note(&child.parent, EXHAUSTED, &key).await {
        Ok(()) | Err(ArchonError::InvalidTransition(_) | ArchonError::NotFound(_)) => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) async fn unreachable(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    range: Value,
) -> Result<ReviewResult, ArchonError> {
    let beneath = ctx.backend.descendants(&child.parent).await?;
    let at = position(child, &beneath)?;
    let seen = match seen_when_settled(ctx, child, &beneath).await {
        Ok(seen) => seen,
        Err(ArchonError::NotFound(_)) => own_children(&child.parent, &beneath).len(),
        Err(error) => return Err(error),
    };
    assert!(at < seen, "the original reader existed when it settled");
    let range = repair_range(ctx, stage, &range).await?;
    let instruction = replacement_note(ctx, stage, (child, &beneath), (at, seen), range).await?;
    let key = if instruction == EXHAUSTED {
        format!("archon:fresh-review-exhausted:{}", stage.id)
    } else {
        format!("archon:fresh-review:{}:{}", stage.id, child.agent)
    };
    match ctx
        .backend
        .send_note(&child.parent, &instruction, &key)
        .await
    {
        Ok(()) | Err(ArchonError::InvalidTransition(_) | ArchonError::NotFound(_)) => {}
        Err(error) => return Err(error),
    }
    Ok(reask::unreadable(&instruction))
}

/// The note on a reviewer whose task failed; with `stop`, its own request is spent at once.
pub(super) async fn failed_assignment(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    (at, seen): (usize, usize),
    stop: bool,
) -> Result<String, ArchonError> {
    let task = child.task.as_ref().expect("a failed reviewer had a task");
    let assignment = ctx.backend.review_assignment(task).await?;
    let range = repair_range(ctx, stage, &assignment).await?;
    let beneath = ctx.backend.descendants(&child.parent).await?;
    let note = replacement_note(ctx, stage, (child, &beneath), (at, seen), range).await?;
    if !stop || note == EXHAUSTED || is_spare(&note) {
        return Ok(note);
    }
    let mut store = ctx.store.lock().await;
    let mut list = read(&store, stage)?;
    let original = list
        .iter_mut()
        .find(|r| r.original == child.agent.as_str())
        .expect("the failed assignment was recorded");
    original.exhausted = true;
    save(&mut store, stage, &list)?;
    Ok(EXHAUSTED.to_owned())
}

/// What the lead is told of `child`, `at`-th among its children, which settled with no
/// readable verdict when `seen` children existed. Recorded first; a replay reads the same note.
async fn replacement_note(
    ctx: &DaemonContext,
    stage: &StageRun,
    (child, beneath): (&Descendant, &[Descendant]),
    (at, seen): (usize, usize),
    (head, base): (String, Option<String>),
) -> Result<String, ArchonError> {
    assert!(at < seen, "a reviewer existed when it settled");
    let agent = child.agent.as_str();
    let mut store = ctx.store.lock().await;
    let mut list = read(&store, stage)?;
    if let Some(own) = list.iter().find(|r| r.original == agent) {
        return Ok(match own.exhausted {
            true => EXHAUSTED.to_owned(),
            false => own.instruction(),
        });
    }
    // A replay repeats the note it was given; a spent request stays spent.
    if let Some(r) = list.iter().find(|r| r.unread.iter().any(|id| id == agent)) {
        return Ok(match r.exhausted {
            true => EXHAUSTED.to_owned(),
            false => format!("Reviewer {agent} {WAITING}"),
        });
    }
    match settle_unread(&mut list, (&child.parent, agent, at), beneath) {
        Unread::Spent => {
            save(&mut store, stage, &list)?;
            return Ok(EXHAUSTED.to_owned());
        }
        Unread::Waiting => {
            save(&mut store, stage, &list)?;
            return Ok(format!("Reviewer {agent} {WAITING}"));
        }
        Unread::Nothing => {}
    }
    // A spare of an answered request replaces nothing that is still missing.
    if list.iter().any(|r| r.spared_by(at)) {
        return Ok(format!("Reviewer {agent} {SPARE}"));
    }
    let request = Replacement {
        original: agent.to_owned(),
        head,
        base,
        seen,
        reader: None,
        answered_at: None,
        exhausted: false,
        unread: Vec::new(),
    };
    let note = request.instruction();
    list.push(request);
    save(&mut store, stage, &list)?;
    Ok(note)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(original: &str, seen: usize) -> Replacement {
        Replacement {
            original: original.into(),
            head: "1234567890abcdef".into(),
            base: None,
            seen,
            reader: None,
            answered_at: None,
            exhausted: false,
            unread: Vec::new(),
        }
    }

    #[test]
    fn only_a_reviewer_delegated_after_an_open_request_replaces_it() {
        let mut open = request("agt_o", 2);
        assert!(
            !open.replaced_by(1),
            "delegated before the original settled"
        );
        assert!(open.replaced_by(2) && open.replaced_by(5));
        open.reader = Some("agt_r".into());
        open.answered_at = Some(4);
        assert!(
            !open.replaced_by(3),
            "an answered request is replaced by nobody"
        );
        assert!(open.spared_by(3) && !open.spared_by(1));
        assert!(!open.spared_by(4), "delegated after the answer: no spare");
    }

    #[test]
    fn the_instruction_names_the_original_and_its_diff() {
        let mut r = request("agt_o", 1);
        assert!(r.instruction().contains("agt_o") && r.instruction().contains("whole change"));
        r.base = Some("abcdef1".into());
        assert!(r.instruction().contains("diff base: abcdef1"));
        assert!(!EXHAUSTED.contains("fail the stage") && EXHAUSTED.contains("draft"));
    }
}
