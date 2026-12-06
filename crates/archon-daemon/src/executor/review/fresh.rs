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
}

impl Replacement {
    fn instruction(&self) -> String {
        format!(
            "Reviewer {} has no readable verdict and cannot clarify. Delegate one fresh reviewer for the same diff at {} in this round. Name the fresh reviewer in the review record. A second unreadable verdict fails the round.",
            self.original, self.head
        )
    }
}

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
        .find(|r| r.reader.is_none())
        .map(Replacement::instruction))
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
    summary: &str,
    data: Option<&Value>,
) -> Result<(), ArchonError> {
    if pending(&*ctx.store.lock().await, stage)?.is_none() {
        return Ok(());
    }
    let range = archon_pipeline::review::stated_range(summary, data);
    let head = match range["head"].as_str() {
        Some(head) => head.to_owned(),
        None if archon_pipeline::review::explicit_verdict(summary) == Ok(false) => {
            requested_head(ctx, stage, &range).await?
        }
        None => return Ok(()),
    };
    let beneath = ctx.backend.descendants(&child.parent).await?;
    let at = own_children(&child.parent, &beneath)
        .iter()
        .position(|id| **id == child.agent);
    let Some(at) = at else { return Ok(()) };
    let mut store = ctx.store.lock().await;
    let mut list = read(&store, stage)?;
    if list
        .iter()
        .any(|r| r.reader.as_deref() == Some(child.agent.as_str()))
    {
        return Ok(());
    }
    if let Some(r) = requested(&mut list, child, at, &head) {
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
    mut range: Value,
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
    let instruction = {
        let mut store = ctx.store.lock().await;
        let mut list = read(&store, stage)?;
        if let Some(r) = list.iter().find(|r| r.original == child.agent.as_str()) {
            r.instruction()
        } else if let Some(r) = list
            .iter()
            .find(|r| r.reader.as_deref() == Some(child.agent.as_str()))
        {
            range["head"] = r.head.clone().into();
            return Ok(ReviewResult::Adaptive(reask::failed(&range)));
        } else if let Some(r) = requested(&mut list, child, at, &head) {
            r.reader = Some(child.agent.to_string());
            range["head"] = r.head.clone().into();
            save(&mut store, stage, &list)?;
            return Ok(ReviewResult::Adaptive(reask::failed(&range)));
        } else {
            let request = Replacement {
                original: child.agent.to_string(),
                head,
                seen,
                reader: None,
            };
            let note = request.instruction();
            list.push(request);
            save(&mut store, stage, &list)?;
            note
        }
    };
    let key = format!("archon:fresh-review:{}:{}", stage.id, child.agent);
    match ctx
        .backend
        .send_note(&child.parent, &instruction, &key)
        .await
    {
        Ok(()) | Err(ArchonError::InvalidTransition(_) | ArchonError::NotFound(_)) => {}
        Err(error) => return Err(error),
    }
    Ok(ReviewResult::Fresh(reask::failed(&range), instruction))
}
