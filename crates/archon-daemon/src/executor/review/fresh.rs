//! One replacement for an unreachable reviewer, on the same commit and in the same round.

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::{Descendant, DescendantState};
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
    #[serde(default)]
    base: Option<String>,
    seen: usize,
    reader: Option<String>,
    #[serde(default)]
    exhausted: bool,
}

struct WholeBases {
    workspace: std::path::PathBuf,
    forks: Vec<String>,
}

impl WholeBases {
    async fn load(ctx: &DaemonContext, stage: &StageRun, head: &str) -> Result<Self, ArchonError> {
        assert!(!head.is_empty());
        let run = ctx.store.lock().await.run(&stage.run)?;
        let resolved = super::base_of(ctx, &run).await?;
        let forks = match crate::worktree::commit_id(&run.workspace, head)? {
            Some(resolved_head) => {
                let starts = super::coverage::Base {
                    branch: &resolved.branch,
                    onto_head: resolved.onto_head.as_deref(),
                    merged_from: resolved.merged_from.as_deref(),
                };
                super::coverage::fork_points(&run.workspace, starts, &resolved_head)?
            }
            None => Vec::new(),
        };
        assert!(
            forks.iter().all(|fork| !fork.is_empty()),
            "fork points are commit ids"
        );
        Ok(Self {
            workspace: run.workspace,
            forks,
        })
    }

    fn is_whole(&self, base: Option<&str>) -> Result<bool, ArchonError> {
        let Some(sha) = base else {
            return Ok(true);
        };
        let Some(commit) = crate::worktree::commit_id(&self.workspace, sha)? else {
            return Ok(false);
        };
        let mut history = super::History::new(&self.workspace);
        for fork in &self.forks {
            if history.holds(&commit, fork)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Replacement {
    /// Whether a read of `head` from `base` is this diff: the same head and
    /// either the same base commit or two whole-change bases (none or at/behind a fork).
    fn covers(
        &self,
        head: &str,
        base: Option<&str>,
        whole: &WholeBases,
    ) -> Result<bool, ArchonError> {
        assert!(!self.head.is_empty() && !head.is_empty());
        if !same_commit(&self.head, head) {
            return Ok(false);
        }
        if let (Some(expected), Some(actual)) = (self.base.as_deref(), base)
            && same_commit(expected, actual)
        {
            return Ok(true);
        }
        Ok(whole.is_whole(self.base.as_deref())? && whole.is_whole(base)?)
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

fn replacement_slot<'a>(
    list: &'a mut [Replacement],
    at: usize,
    head: &str,
    base: Option<&str>,
    whole: &WholeBases,
) -> Result<Option<&'a mut Replacement>, ArchonError> {
    let eligible = |r: &Replacement| r.reader.is_none() && at >= r.seen;
    let mut matched = None;
    for (index, r) in list.iter().enumerate() {
        if eligible(r) && r.covers(head, base, whole)? {
            matched = Some(index);
            break;
        }
    }
    let index = matched.or_else(|| list.iter().position(eligible));
    Ok(index.map(|i| &mut list[i]))
}

pub(super) async fn readable(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    head: &str,
    base: Option<&str>,
) -> Result<bool, ArchonError> {
    assert!(!head.is_empty());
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
    let whole = WholeBases::load(ctx, stage, head).await?;
    let mut store = ctx.store.lock().await;
    let mut list = read(&store, stage)?;
    if let Some(r) = list.iter_mut().find(|r| {
        r.reader.as_deref() == Some(child.agent.as_str()) || r.original == child.agent.as_str()
    }) {
        if r.reader
            .as_deref()
            .is_some_and(|id| id != child.agent.as_str())
        {
            return Ok(false);
        }
        if !r.covers(head, base, &whole)? {
            if r.reader.is_some() && !r.exhausted {
                r.exhausted = true;
                save(&mut store, stage, &list)?;
            }
            return Ok(false);
        }
        if r.exhausted || r.reader.is_none() {
            r.reader = Some(child.agent.to_string());
            r.exhausted = false;
            save(&mut store, stage, &list)?;
        }
        return Ok(true);
    }
    if list.iter().any(|r| r.exhausted && at >= r.seen) {
        return Ok(false);
    }
    if let Some(r) = replacement_slot(&mut list, at, head, base, &whole)? {
        let covers = r.covers(head, base, &whole)?;
        r.reader = Some(child.agent.to_string());
        r.exhausted = !covers;
        save(&mut store, stage, &list)?;
        return Ok(covers);
    }
    Ok(true)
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

pub(super) async fn failed_assignment(
    ctx: &DaemonContext,
    stage: &StageRun,
    (child, beneath): (&Descendant, &[Descendant]),
    (at, seen): (usize, usize),
    stop: bool,
) -> Result<String, ArchonError> {
    let task = child.task.as_ref().expect("a failed reviewer had a task");
    let assignment = ctx.backend.review_assignment(task).await?;
    let range = repair_range(ctx, stage, &assignment).await?;
    let note = replacement_note(ctx, stage, (child, beneath), (at, seen), range).await?;
    if stop && note != EXHAUSTED {
        let mut store = ctx.store.lock().await;
        let mut list = read(&store, stage)?;
        let original = list.iter_mut().find(|r| r.original == child.agent.as_str());
        // None: the slot it would fill waits on a reviewer still running.
        let Some(original) = original else {
            return Ok(note);
        };
        original.exhausted = true;
        save(&mut store, stage, &list)?;
        return Ok(EXHAUSTED.to_owned());
    }
    Ok(note)
}

/// The slot for this diff that a readable replacement answered before the spare reviewer at
/// `at` settled unreadable: it was admitted for the same request and owes nothing more.
fn answered_slot(
    list: &[Replacement],
    at: usize,
    (head, base): (&str, Option<&str>),
    whole: &WholeBases,
) -> Result<bool, ArchonError> {
    for r in list {
        let answered = r.reader.is_some() && !r.exhausted && at >= r.seen;
        if answered && r.covers(head, base, whole)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What the lead is told of a spare replacement's unreadable read; the same on every read.
fn spare_note(child: &Descendant) -> String {
    format!(
        "Reviewer {} has no readable verdict and is not counted: another replacement covers its diff.",
        child.agent
    )
}

/// Whether a child of `child`'s lead other than `child`, created `from`-th or later, still runs.
fn another_live(beneath: &[Descendant], child: &Descendant, from: usize) -> bool {
    let children = own_children(&child.parent, beneath);
    assert!(
        children.contains(&&child.agent),
        "the reviewer is among its lead's children"
    );
    let live = |id: &AetherAgentId| {
        beneath
            .iter()
            .any(|d| d.agent == *id && d.state == DescendantState::Live)
    };
    children
        .into_iter()
        .skip(from)
        .any(|id| *id != child.agent && live(id))
}

async fn replacement_note(
    ctx: &DaemonContext,
    stage: &StageRun,
    (child, beneath): (&Descendant, &[Descendant]),
    (at, seen): (usize, usize),
    (head, base): (String, Option<String>),
) -> Result<String, ArchonError> {
    let whole = WholeBases::load(ctx, stage, &head).await?;
    let instruction = {
        let mut store = ctx.store.lock().await;
        let mut list = read(&store, stage)?;
        if list.iter().any(|r| r.exhausted) {
            return Ok(EXHAUSTED.to_owned());
        }
        if let Some(r) = list.iter().find(|r| r.original == child.agent.as_str()) {
            r.instruction()
        } else if let Some(r) = list
            .iter_mut()
            .find(|r| r.reader.as_deref() == Some(child.agent.as_str()))
        {
            r.exhausted = true;
            save(&mut store, stage, &list)?;
            return Ok(EXHAUSTED.to_owned());
        } else if let Some(r) = replacement_slot(&mut list, at, &head, base.as_deref(), &whole)? {
            // A requested replacement still running keeps the slot: this read spends nothing.
            if another_live(beneath, child, r.seen) {
                return Ok(spare_note(child));
            }
            r.reader = Some(child.agent.to_string());
            r.exhausted = true;
            save(&mut store, stage, &list)?;
            return Ok(EXHAUSTED.to_owned());
        } else if answered_slot(&list, at, (&head, base.as_deref()), &whole)? {
            return Ok(spare_note(child));
        } else {
            let request = Replacement {
                original: child.agent.to_string(),
                head,
                base,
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
