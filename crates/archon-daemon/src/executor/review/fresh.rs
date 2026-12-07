//! One replacement for an unreachable reviewer, on the same commit and in the same round.

use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::StageRun;
use archon_queue::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ReviewResult, own_children, reask, rounds::same_commit, seen_when_settled};
use crate::context::DaemonContext;

#[derive(Serialize, Deserialize)]
struct Replacement {
    original: String,
    head: String,
    seen: usize,
    reader: Option<String>,
    #[serde(default)]
    exhausted: bool,
}

impl Replacement {
    fn instruction(&self) -> String {
        format!(
            "Reviewer {} has no readable verdict and cannot clarify. Delegate one fresh reviewer for the same diff at {} in this round. Name the fresh reviewer in the review record. If the replacement cannot supply a record, report reviewer infrastructure failure.",
            self.original, self.head
        )
    }
}

pub(super) const EXHAUSTED: &str = "REVIEWER INFRASTRUCTURE: the replacement could not supply a review record. End the stage without counting this review.";

fn read(store: &Store, stage: &StageRun) -> Result<Vec<Replacement>, ArchonError> {
    let key = format!("review_replacements:{}", stage.id);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("{key}: {e}")))
}

fn save(store: &mut Store, stage: &StageRun, list: &[Replacement]) -> Result<(), ArchonError> {
    let raw = serde_json::to_string(list).map_err(|e| ArchonError::Store(e.to_string()))?;
    store.kv_set(&format!("review_replacements:{}", stage.id), &raw)
}

pub(super) fn pending(store: &Store, stage: &StageRun) -> Result<Option<String>, ArchonError> {
    Ok(read(store, stage)?
        .iter()
        .find(|r| r.reader.is_none() || r.exhausted)
        .map(|r| {
            if r.exhausted {
                EXHAUSTED.to_owned()
            } else {
                r.instruction()
            }
        }))
}

fn requested<'a>(
    list: &'a mut [Replacement],
    child: &Descendant,
    at: usize,
    head: &str,
) -> Option<&'a mut Replacement> {
    list.iter_mut().find(|r| {
        r.reader.is_none()
            && at >= r.seen
            && same_commit(&r.head, head)
            && r.original != child.agent.as_str()
    })
}

pub(super) async fn readable(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    head: &str,
) -> Result<(), ArchonError> {
    if pending(&*ctx.store.lock().await, stage)?.is_none() {
        return Ok(());
    }
    assert!(!head.is_empty());
    let beneath = ctx.backend.descendants(&child.parent).await?;
    let at = own_children(&child.parent, &beneath)
        .iter()
        .position(|id| **id == child.agent);
    let Some(at) = at else { return Ok(()) };
    let mut store = ctx.store.lock().await;
    let mut list = read(&store, stage)?;
    if let Some(request) = list.iter_mut().find(|r| {
        (r.original == child.agent.as_str() || r.reader.as_deref() == Some(child.agent.as_str()))
            && same_commit(&r.head, head)
    }) {
        request.reader = Some(child.agent.to_string());
        request.exhausted = false;
        return save(&mut store, stage, &list);
    }
    if let Some(r) = requested(&mut list, child, at, head) {
        r.reader = Some(child.agent.to_string());
        save(&mut store, stage, &list)?;
    }
    Ok(())
}

async fn requested_head(
    ctx: &DaemonContext,
    stage: &StageRun,
    range: &Value,
) -> Result<String, ArchonError> {
    if let Some(head) = range["head"]
        .as_str()
        .filter(|s| (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Ok(head.to_owned());
    }
    // A new assignment can target the current head even when the old review has no attribution.
    let run = ctx.store.lock().await.run(&stage.run)?;
    crate::executor::restatement::corrections::head_of(&run.workspace).await
}

pub(super) async fn unreachable(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    range: Value,
) -> Result<ReviewResult, ArchonError> {
    let beneath = ctx.backend.descendants(&child.parent).await?;
    let at = own_children(&child.parent, &beneath)
        .iter()
        .position(|id| **id == child.agent)
        .ok_or_else(|| {
            ArchonError::Unavailable(format!("reviewer {} is no longer listed", child.agent))
        })?;
    let seen = match seen_when_settled(ctx, child, &beneath).await {
        Ok(seen) => seen,
        Err(ArchonError::NotFound(_)) => own_children(&child.parent, &beneath).len(),
        Err(error) => return Err(error),
    };
    assert!(at < seen, "the original reader existed when it settled");
    let head = requested_head(ctx, stage, &range).await?;
    let instruction = replacement_note(ctx, stage, child, at, seen, head).await?;
    let key = format!("archon:fresh-review:{}:{}", stage.id, child.agent);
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

async fn replacement_note(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    at: usize,
    seen: usize,
    head: String,
) -> Result<String, ArchonError> {
    let instruction = {
        let mut store = ctx.store.lock().await;
        let mut list = read(&store, stage)?;
        if let Some(r) = list.iter().find(|r| r.original == child.agent.as_str()) {
            r.instruction()
        } else if let Some(r) = list
            .iter_mut()
            .find(|r| r.reader.as_deref() == Some(child.agent.as_str()))
        {
            r.exhausted = true;
            save(&mut store, stage, &list)?;
            return Ok(EXHAUSTED.to_owned());
        } else if let Some(r) = requested(&mut list, child, at, &head) {
            r.reader = Some(child.agent.to_string());
            r.exhausted = true;
            save(&mut store, stage, &list)?;
            return Ok(EXHAUSTED.to_owned());
        } else {
            let request = Replacement {
                original: child.agent.to_string(),
                head,
                seen,
                reader: None,
                exhausted: false,
            };
            let note = request.instruction();
            list.push(request);
            save(&mut store, stage, &list)?;
            note
        }
    };
    Ok(instruction)
}
