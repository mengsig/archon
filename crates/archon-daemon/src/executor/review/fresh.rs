//! One replacement for an unreachable reviewer, on the same commit and in the same round.

use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::StageRun;
use archon_pipeline::review::Verdict;
use archon_queue::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{own_children, rounds::same_commit, seen_when_settled};
use crate::context::DaemonContext;

#[derive(Serialize, Deserialize)]
struct Replacement {
    original: String,
    head: String,
    #[serde(default)]
    base: Option<String>,
    seen: usize,
    reader: Option<String>,
    #[serde(default)]
    exhausted: bool,
    #[serde(default)]
    pass_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    present_at_settle: Option<Vec<String>>,
}

impl Replacement {
    fn follows_settle(&self, (agent, at): (&str, usize)) -> bool {
        self.present_at_settle
            .as_ref()
            .map_or(at >= self.seen, |present| {
                !present.iter().any(|id| id == agent)
            })
    }

    fn covers(&self, head: &str, base: Option<&str>) -> bool {
        same_commit(&self.head, head)
            && match (self.base.as_deref(), base) {
                (Some(expected), Some(actual)) => same_commit(expected, actual),
                (None, None) => true,
                _ => false,
            }
    }

    fn instruction(&self) -> String {
        format!(
            "Reviewer {} has no readable verdict and cannot clarify. Delegate one fresh reviewer for the same diff at {} in this round (diff base: {}). Name the fresh reviewer in the review record. If the replacement cannot supply a record, report reviewer infrastructure failure.",
            self.original,
            self.head,
            self.base.as_deref().unwrap_or("whole change")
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
    let list = read(store, stage)?;
    if list.iter().any(|r| r.exhausted) {
        return Ok(Some(EXHAUSTED.to_owned()));
    }
    Ok(list
        .iter()
        .find(|r| r.reader.is_none())
        .map(Replacement::instruction))
}

pub(super) fn policy_pending(store: &Store, stage: &StageRun) -> Result<bool, ArchonError> {
    Ok(read(store, stage)?
        .iter()
        .any(|r| r.pass_only && (r.reader.is_none() || r.exhausted)))
}

fn replacement_slot<'a>(
    list: &'a mut [Replacement],
    candidate: (&str, usize),
    head: &str,
    base: Option<&str>,
    pass_only: bool,
) -> Option<&'a mut Replacement> {
    let eligible = |r: &Replacement| {
        r.pass_only == pass_only && r.reader.is_none() && r.follows_settle(candidate)
    };
    let index = list
        .iter()
        .position(|r| eligible(r) && r.covers(head, base))
        .or_else(|| list.iter().position(eligible))?;
    Some(&mut list[index])
}

pub(super) async fn readable(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    verdict: &Verdict,
    refused_pass: bool,
    ordered: bool,
) -> Result<bool, ArchonError> {
    assert!(!verdict.head.is_empty());
    assert!(!refused_pass || verdict.pass);
    if read(&*ctx.store.lock().await, stage)?.is_empty() {
        return Ok(true);
    }
    let beneath = ctx.backend.descendants(&child.parent).await?;
    let at = own_children(&child.parent, &beneath)
        .iter()
        .position(|id| **id == child.agent);
    let at = at.ok_or_else(|| {
        ArchonError::Unavailable(format!("reviewer {} is no longer listed", child.agent))
    })?;
    let mut store = ctx.store.lock().await;
    let mut list = read(&store, stage)?;
    let range = (verdict.head.as_str(), verdict.base.as_deref());
    let (mut covers, mut changed) = bind_reader(&mut list, (child, at), range, false);
    if covers && verdict.pass && !refused_pass {
        let (bound, updated) = bind_reader(&mut list, (child, at), range, true);
        covers = bound;
        changed |= updated;
    }
    if covers && !verdict.pass && ordered {
        // A readable FAIL starts the fix path without a refused PASS's range.
        for r in list
            .iter_mut()
            .filter(|r| r.pass_only && r.follows_settle((child.agent.as_str(), at)))
        {
            if r.reader.is_none() || r.exhausted {
                r.reader = Some(child.agent.to_string());
                r.exhausted = false;
                changed = true;
            }
        }
    }
    if changed {
        save(&mut store, stage, &list)?;
    }
    Ok(covers)
}

fn bind_reader(
    list: &mut [Replacement],
    (child, at): (&Descendant, usize),
    (head, base): (&str, Option<&str>),
    pass_only: bool,
) -> (bool, bool) {
    assert!(!head.is_empty());
    assert_ne!(child.agent, child.parent);
    if let Some(r) = list.iter_mut().find(|r| {
        r.pass_only == pass_only
            && (r.reader.as_deref() == Some(child.agent.as_str())
                || r.original == child.agent.as_str())
    }) {
        if r.reader
            .as_deref()
            .is_some_and(|id| id != child.agent.as_str())
        {
            return (false, false);
        }
        if !r.covers(head, base) {
            if r.reader.is_some() && !r.exhausted {
                r.exhausted = true;
                return (false, true);
            }
            return (false, false);
        }
        if r.exhausted || r.reader.is_none() {
            r.reader = Some(child.agent.to_string());
            r.exhausted = false;
            return (true, true);
        }
        return (true, false);
    }
    if list.iter().any(|r| {
        r.pass_only == pass_only && r.exhausted && r.follows_settle((child.agent.as_str(), at))
    }) {
        return (false, false);
    }
    if let Some(r) = replacement_slot(list, (child.agent.as_str(), at), head, base, pass_only) {
        let covers = r.covers(head, base);
        r.reader = Some(child.agent.to_string());
        r.exhausted = !covers;
        return (covers, true);
    }
    (true, false)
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

pub(super) async fn unreachable(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    range: Value,
    pass_only: bool,
) -> Result<String, ArchonError> {
    let beneath = ctx.backend.descendants(&child.parent).await?;
    let children = own_children(&child.parent, &beneath);
    let at = children
        .iter()
        .position(|id| **id == child.agent)
        .ok_or_else(|| {
            ArchonError::Unavailable(format!("reviewer {} is no longer listed", child.agent))
        })?;
    let seen = match seen_when_settled(ctx, child, &beneath).await {
        Ok(seen) => seen,
        Err(ArchonError::NotFound(_)) => children.len(),
        Err(error) => return Err(error),
    };
    assert!(at < seen, "the original reader existed when it settled");
    let range = repair_range(ctx, stage, &range).await?;
    let present = pass_only.then(|| children[..seen].iter().map(|id| id.to_string()).collect());
    let instruction = replacement_note(ctx, stage, child, at, seen, range, present).await?;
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
    Ok(instruction)
}

pub(super) async fn failed_assignment(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    at: usize,
    seen: usize,
    stop: bool,
) -> Result<String, ArchonError> {
    let task = child.task.as_ref().expect("a failed reviewer had a task");
    let assignment = ctx.backend.review_assignment(task).await?;
    let range = repair_range(ctx, stage, &assignment).await?;
    let note = replacement_note(ctx, stage, child, at, seen, range, None).await?;
    if stop && note != EXHAUSTED {
        let mut store = ctx.store.lock().await;
        let mut list = read(&store, stage)?;
        let original = list
            .iter_mut()
            .find(|r| !r.pass_only && r.original == child.agent.as_str())
            .expect("the failed assignment was recorded");
        original.exhausted = true;
        save(&mut store, stage, &list)?;
        return Ok(EXHAUSTED.to_owned());
    }
    Ok(note)
}

async fn replacement_note(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    at: usize,
    seen: usize,
    (head, base): (String, Option<String>),
    present_at_settle: Option<Vec<String>>,
) -> Result<String, ArchonError> {
    assert!(at < seen, "the original reader existed when it settled");
    assert!(!head.is_empty());
    let pass_only = present_at_settle.is_some();
    let instruction = {
        let mut store = ctx.store.lock().await;
        let mut list = read(&store, stage)?;
        if list.iter().any(|r| r.pass_only == pass_only && r.exhausted) {
            return Ok(EXHAUSTED.to_owned());
        }
        if let Some(r) = list
            .iter()
            .find(|r| r.pass_only == pass_only && r.original == child.agent.as_str())
        {
            r.instruction()
        } else if let Some(r) = list
            .iter_mut()
            .find(|r| r.pass_only == pass_only && r.reader.as_deref() == Some(child.agent.as_str()))
        {
            r.exhausted = true;
            save(&mut store, stage, &list)?;
            return Ok(EXHAUSTED.to_owned());
        } else if let Some(r) = replacement_slot(
            &mut list,
            (child.agent.as_str(), at),
            &head,
            base.as_deref(),
            pass_only,
        ) {
            r.reader = Some(child.agent.to_string());
            r.exhausted = true;
            save(&mut store, stage, &list)?;
            return Ok(EXHAUSTED.to_owned());
        } else {
            let request = Replacement {
                original: child.agent.to_string(),
                head,
                base,
                seen,
                reader: None,
                exhausted: false,
                pass_only,
                present_at_settle,
            };
            let note = request.instruction();
            list.push(request);
            save(&mut store, stage, &list)?;
            note
        }
    };
    Ok(instruction)
}
