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
    /// Reviewers spawned while this request was open, and those of them that settled unreadable.
    #[serde(default)]
    admitted: Vec<String>,
    #[serde(default)]
    unread: Vec<String>,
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

pub(super) async fn readable(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
    head: &str,
    base: Option<&str>,
) -> Result<bool, ArchonError> {
    assert!(!head.is_empty());
    let list = read(&*ctx.store.lock().await, stage)?;
    if list.is_empty() {
        return Ok(true);
    }
    // A replay after a failed note finds the request this reviewer's answer spent.
    let agent = child.agent.as_str();
    if list
        .iter()
        .any(|r| r.exhausted && r.admitted.iter().any(|id| id == agent))
    {
        tell_spent(ctx, stage, &child.parent).await?;
    }
    let beneath = ctx.backend.descendants(&child.parent).await?;
    let at = position(child, &beneath)?;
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
        admit_spawned(&mut list, (child, at), &beneath);
        let spent = spend_settled(&mut list);
        save(&mut store, stage, &list)?;
        drop(store);
        if spent {
            tell_spent(ctx, stage, &child.parent).await?;
        }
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
    if stop && note != EXHAUSTED && !is_spare(&note) {
        let mut store = ctx.store.lock().await;
        let mut list = read(&store, stage)?;
        let original = list
            .iter_mut()
            .find(|r| r.original == child.agent.as_str())
            .expect("the failed assignment was recorded");
        original.exhausted = true;
        save(&mut store, stage, &list)?;
        return Ok(EXHAUSTED.to_owned());
    }
    Ok(note)
}

const SPARE: &str = "has no readable verdict and is not counted: another reviewer admitted for its replacement can still answer it.";

/// What the lead is told of a spare replacement's unreadable read; the same on every read.
fn spare_note(child: &Descendant) -> String {
    format!("Reviewer {} {SPARE}", child.agent)
}

pub(super) fn is_spare(note: &str) -> bool {
    note.ends_with(SPARE)
}

/// Admit `agent`, spawned while a replacement is requested, to every open request but its own.
pub(super) fn admit(
    store: &mut Store,
    stage: &StageRun,
    agent: &AetherAgentId,
) -> Result<(), ArchonError> {
    let mut list = read(store, stage)?;
    let mut changed = false;
    let open =
        |r: &&mut Replacement| r.reader.is_none() && !r.exhausted && r.original != agent.as_str();
    for r in list.iter_mut().filter(open) {
        if !r.admitted.iter().any(|id| id == agent.as_str()) {
            r.admitted.push(agent.to_string());
            changed = true;
        }
    }
    assert!(
        list.iter()
            .all(|r| r.admitted.iter().all(|id| *id != r.original)),
        "an original reviewer never waits on its own replacement"
    );
    if changed {
        save(store, stage, &list)?;
    }
    Ok(())
}

/// Record admitted `agent` unreadable in every request it was admitted to; whether that spent one.
fn settle_unread(list: &mut [Replacement], agent: &str) -> bool {
    assert!(
        !list.iter().any(|r| r.exhausted),
        "a spent request ends the stage first"
    );
    let mut member = false;
    for r in list
        .iter_mut()
        .filter(|r| r.admitted.iter().any(|id| id == agent))
    {
        member = true;
        if !r.unread.iter().any(|id| id == agent) {
            r.unread.push(agent.to_owned());
        }
    }
    assert!(member, "only an admitted reviewer settles as one");
    spend_settled(list)
}

/// Spend each open request whose admitted reviewers all settled unreadable or answered another
/// request: none of them can still answer it. Whether any request is spent.
fn spend_settled(list: &mut [Replacement]) -> bool {
    let readers: Vec<String> = list.iter().filter_map(|r| r.reader.clone()).collect();
    let open = |r: &&mut Replacement| r.reader.is_none() && !r.exhausted && !r.admitted.is_empty();
    for r in list.iter_mut().filter(open) {
        assert!(
            r.unread.iter().all(|id| r.admitted.contains(id)),
            "only admitted reviewers settle unread"
        );
        let settled = |id: &String| r.unread.contains(id) || readers.contains(id);
        if r.admitted.iter().all(settled) {
            r.exhausted = true;
        }
    }
    list.iter().any(|r| r.exhausted)
}

/// Withdraw `child`, stopped on purpose, from the requests it was admitted to: it will not answer.
/// When that leaves only unreadable siblings, the slot is spent and the lead is told so.
pub(super) async fn withdrawn(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &Descendant,
) -> Result<(), ArchonError> {
    let beneath = ctx.backend.descendants(&child.parent).await?;
    let (changed, spent) = withdraw(&mut read(&*ctx.store.lock().await, stage)?, child, &beneath);
    if !changed {
        return Ok(());
    }
    // Told before it is saved: a replay after a failed note withdraws, and tells, again.
    if spent {
        tell_spent(ctx, stage, &child.parent).await?;
    }
    let mut store = ctx.store.lock().await;
    let mut list = read(&store, stage)?;
    if withdraw(&mut list, child, &beneath).0 {
        save(&mut store, stage, &list)?;
    }
    Ok(())
}

/// Withdraw `child` from the open requests it was admitted to; whether that changed any, and
/// whether it spent one.
fn withdraw(list: &mut [Replacement], child: &Descendant, beneath: &[Descendant]) -> (bool, bool) {
    if list.iter().any(|r| r.exhausted) {
        return (false, true);
    }
    admit_spawned(list, (child, usize::MAX), beneath);
    let agent = child.agent.as_str();
    let mut changed = false;
    for r in list.iter_mut().filter(|r| r.reader.is_none()) {
        let before = r.admitted.len();
        r.admitted.retain(|id| id != agent);
        r.unread.retain(|id| id != agent);
        changed |= r.admitted.len() != before;
    }
    assert!(
        list.iter()
            .all(|r| !r.admitted.iter().any(|id| id == agent) || r.reader.is_some()),
        "a withdrawn reviewer waits on no open request"
    );
    (changed, changed && spend_settled(list))
}

/// Tell `lead` its replacement slot is spent, under the one key every such note shares.
async fn tell_spent(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
) -> Result<(), ArchonError> {
    let key = format!("archon:fresh-review-exhausted:{}", stage.id);
    match ctx.backend.send_note(lead, EXHAUSTED, &key).await {
        Ok(()) | Err(ArchonError::InvalidTransition(_) | ArchonError::NotFound(_)) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Admit to each open request the reviewers its lead spawned since it opened that may still
/// answer, and `child`, settling `at`-th, when it is one: a queued creation check must not
/// leave a request spent while such a reviewer runs. Whether any was admitted.
fn admit_spawned(
    list: &mut [Replacement],
    (child, at): (&Descendant, usize),
    beneath: &[Descendant],
) -> bool {
    let children: Vec<&Descendant> = beneath
        .iter()
        .filter(|d| d.parent == child.parent)
        .collect();
    assert!(
        at == usize::MAX || children.get(at).is_some_and(|d| d.agent == child.agent),
        "the settling reviewer is its lead's `at`-th child"
    );
    let mut changed = false;
    for r in list
        .iter_mut()
        .filter(|r| r.reader.is_none() && !r.exhausted)
    {
        let may_answer = |(i, d): &(usize, &&Descendant)| {
            let running = d.state != DescendantState::Stopped || *i == at;
            running && d.role.eq_ignore_ascii_case("reviewer") && d.agent.as_str() != r.original
        };
        for (_, d) in children.iter().enumerate().skip(r.seen).filter(may_answer) {
            if !r.admitted.iter().any(|id| id == d.agent.as_str()) {
                r.admitted.push(d.agent.to_string());
                changed = true;
            }
        }
        assert!(
            r.admitted.iter().all(|id| *id != r.original),
            "an original reviewer never waits on its own replacement"
        );
    }
    changed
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
        admit_spawned(&mut list, (child, at), beneath);
        if let Some(r) = list.iter().find(|r| r.original == child.agent.as_str()) {
            r.instruction()
        } else if let Some(r) = list
            .iter_mut()
            .find(|r| r.reader.as_deref() == Some(child.agent.as_str()))
        {
            r.exhausted = true;
            save(&mut store, stage, &list)?;
            return Ok(EXHAUSTED.to_owned());
        } else if list
            .iter()
            .any(|r| r.admitted.iter().any(|id| id == child.agent.as_str()))
        {
            let spent = settle_unread(&mut list, child.agent.as_str());
            save(&mut store, stage, &list)?;
            return Ok(match spent {
                true => EXHAUSTED.to_owned(),
                false => spare_note(child),
            });
        } else if let Some(r) = replacement_slot(&mut list, at, &head, base.as_deref(), &whole)? {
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
                admitted: Vec::new(),
                unread: Vec::new(),
            };
            let note = request.instruction();
            list.push(request);
            save(&mut store, stage, &list)?;
            note
        }
    };
    Ok(instruction)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(original: &str, admitted: &[&str]) -> Replacement {
        Replacement {
            original: original.into(),
            head: "1234567890abcdef".into(),
            base: None,
            seen: 1,
            reader: None,
            exhausted: false,
            admitted: admitted.iter().map(|id| (*id).to_owned()).collect(),
            unread: Vec::new(),
        }
    }

    #[test]
    fn an_unreadable_sibling_is_a_spare_until_the_last_one_settles() {
        let mut list = vec![request("agt_o", &["agt_a", "agt_b"])];
        assert!(!settle_unread(&mut list, "agt_b"), "agt_a can still answer");
        assert!(
            settle_unread(&mut list, "agt_a"),
            "no admitted reviewer is left"
        );
    }

    #[test]
    fn a_reviewer_that_answered_one_request_cannot_answer_another() {
        let mut list = vec![
            request("agt_o1", &["agt_a", "agt_b"]),
            request("agt_o2", &["agt_a", "agt_b"]),
        ];
        list[0].reader = Some("agt_a".into());
        assert!(
            settle_unread(&mut list, "agt_b"),
            "agt_a filled the first request, so the second is spent"
        );
        assert!(list[1].exhausted && !list[0].exhausted);
    }

    #[test]
    fn answering_one_request_spends_another_whose_other_members_were_unreadable() {
        let mut list = vec![
            request("agt_o1", &["agt_a", "agt_b"]),
            request("agt_o2", &["agt_a", "agt_b"]),
        ];
        assert!(!settle_unread(&mut list, "agt_b"));
        list[0].reader = Some("agt_a".into());
        assert!(
            spend_settled(&mut list),
            "the second request has no candidate left"
        );
        assert!(list[1].exhausted);
    }

    #[test]
    fn a_request_nobody_was_admitted_to_stays_open() {
        let mut list = vec![request("agt_o", &[])];
        assert!(!spend_settled(&mut list));
        assert!(!list[0].exhausted && list[0].reader.is_none());
    }
}
