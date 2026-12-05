//! Every child delegated beneath a running stage's lead gets the item's
//! request verbatim, so no requirement depends on the lead's summary of it.
//! An Aether that advertises `child_preamble` prepends it to every child's
//! instructions from the lead's creation on; a reviewer is then sent only its
//! order. Against an older Aether the request follows each child's start as an
//! Archon note. Archon records each child a note reached, per stage run, and
//! sends a recorded child nothing more.

use archon_aether::wire::Command;
use archon_core::aether_ids::AetherAgentId;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, StageRunId};
use archon_core::notify::NotificationKind;
use archon_core::queue::QueueItem;
use archon_core::run::{StageRun, StageState};
use archon_pipeline::child_brief::{self, ReviewerOrder};
use archon_queue::Store;
use serde_json::Value;

use super::{resume, review};
use crate::context::DaemonContext;
use crate::feed;

/// `kv` prefix of the children run `run`'s request reached.
pub(super) fn delivered_prefix(run: &PipelineRunId) -> String {
    format!("child_brief/{run}/")
}

/// `kv` prefix of children seen before their stage was bound to its lead.
const PENDING_PREFIX: &str = "child_brief_pending/";

/// `kv` prefix of run `run`'s children seen before their stage ran.
pub(super) fn pending_run_prefix(run: &PipelineRunId) -> String {
    format!("{PENDING_PREFIX}{run}/")
}

fn delivered_key(run: &PipelineRunId, stage: &StageRunId, child: &AetherAgentId) -> String {
    format!("{}{stage}/{child}", delivered_prefix(run))
}

/// Holds the request `lead` was created with as its `child_preamble`; under
/// [`delivered_prefix`], so it goes with the run.
fn preamble_key(run: &PipelineRunId, lead: &AetherAgentId) -> String {
    format!("{}preamble/{lead}", delivered_prefix(run))
}

/// Holds the request stage run `stage`'s frozen preamble carries, until its
/// lead exists to be marked.
fn frozen_key(run: &PipelineRunId, stage: &StageRunId) -> String {
    format!("{}frozen/{stage}", delivered_prefix(run))
}

/// Record that `stage`'s create carries `brief` as its preamble.
pub(super) fn freeze_preamble(
    store: &mut Store,
    stage: &StageRun,
    brief: &str,
) -> Result<(), ArchonError> {
    assert!(!brief.trim().is_empty(), "an empty request is no preamble");
    assert!(
        stage.aether_agent.is_none(),
        "frozen before the lead exists"
    );
    store.kv_set(&frozen_key(&stage.run, &stage.id), brief)
}

/// The `child_preamble` stage `stage`'s lead is created with and the request it
/// carries, or `None` for an empty one. A cut request's whole text is written
/// to its own file first; failing that, children are told the command.
pub(super) async fn preamble_for(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<Option<(String, String)>, ArchonError> {
    assert_eq!(
        stage.state,
        StageState::Spawning,
        "frozen before the lead exists"
    );
    let (item, workspace) = {
        let store = ctx.store.lock().await;
        let run = store.run(&stage.run)?;
        (store.item(&run.item)?, run.workspace)
    };
    if item.brief.trim().is_empty() {
        return Ok(None);
    }
    let id = item.id.as_str();
    let whole = match child_brief::preamble_is_cut(id, &item.brief) {
        false => String::new(),
        // The stage run's own snapshot: no later stage or note rewrites it.
        true => write_whole_request(&workspace, &item, stage.id.as_str()).unwrap_or_else(|error| {
            tracing::warn!(item = %item.id, %error, "whole request not written; children read it by command");
            queue_show(&item)
        }),
    };
    let preamble = child_brief::child_preamble(id, &item.brief, &whole);
    Ok(Some((preamble, item.brief)))
}

/// Record the request `stage`'s lead `lead` was created with as its
/// `child_preamble`, before any child of it is briefed. Idempotent: the frozen
/// request stays until the run ends, so a replayed spawn reply marks it again.
pub(super) fn mark_preamble(
    store: &mut Store,
    stage: &StageRun,
    lead: &AetherAgentId,
) -> Result<(), ArchonError> {
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(lead),
        "the stage's own lead"
    );
    let frozen = frozen_key(&stage.run, &stage.id);
    let Some(brief) = store.kv_get(&frozen)? else {
        // The carried request is unknown, so its children get the full note.
        tracing::warn!(stage = %stage.id, %lead, "preamble's request not recorded; children get the note");
        return Ok(());
    };
    assert!(!brief.trim().is_empty(), "an empty request is no preamble");
    store.kv_set(&preamble_key(&stage.run, lead), &brief)
}

fn pending_prefix(run: &PipelineRunId, lead: &AetherAgentId) -> String {
    format!("{}{lead}/", pending_run_prefix(run))
}

/// Send `child`, just delegated by `parent`, its item's request, once per
/// stage run; a child created before its stage is bound to its lead is sent it
/// once the stage runs. `Err` only while Aether does not answer or the store
/// fails, so the event is handled again.
pub(crate) async fn brief_new_child(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    parent: &AetherAgentId,
) -> Result<(), ArchonError> {
    assert_ne!(child, parent, "an agent is not its own parent");
    let depth = ctx.config.limits.max_delegation_depth;
    let placed = place(&mut *ctx.store.lock().await, child, parent, depth)?;
    let Some(stage) = placed else {
        return Ok(());
    };
    deliver(ctx, child, &stage).await
}

/// The running stage `parent`'s new `child` is beneath, by the delegations
/// Archon recorded. `None` outside every stage, or with the child deferred: it
/// is recorded under the store lock the stage's binding takes, so either the
/// child sees the stage running or the binding sees the child.
fn place(
    store: &mut Store,
    child: &AetherAgentId,
    parent: &AetherAgentId,
    max_depth: u32,
) -> Result<Option<StageRun>, ArchonError> {
    let mut at = parent.clone();
    // One hop per delegation level, and one more for a corrupted cycle.
    for _ in 0..=max_depth {
        if let Some(stage) = store.stage_run_by_agent(&at)? {
            assert_eq!(stage.aether_agent.as_ref(), Some(&at), "the stage's lead");
            if stage.state == StageState::Running {
                return Ok(Some(stage));
            }
            return defer(store, &stage.run, &at, child);
        }
        let Some(up) = store.delegated_parent(&at)? else {
            // A stage agent Aether created before Archon recorded its spawn reply.
            return match store.agent_run(&at)? {
                Some(run) => defer(store, &run, &at, child),
                None => Ok(None),
            };
        };
        at = up;
    }
    tracing::warn!(%parent, "no stage lead found within the delegation depth");
    Ok(None)
}

fn defer(
    store: &mut Store,
    run: &PipelineRunId,
    lead: &AetherAgentId,
    child: &AetherAgentId,
) -> Result<Option<StageRun>, ArchonError> {
    assert_ne!(lead, child, "a child is not its lead");
    let key = format!("{}{child}", pending_prefix(run, lead));
    store.kv_set(&key, &archon_core::now().to_string())?;
    tracing::info!(%child, %lead, "child created before its stage runs; briefed once it does");
    Ok(None)
}

/// Brief every child deferred beneath `stage`'s lead, now that it runs. A
/// failure keeps them deferred for the next dispatch pass to retry.
pub(crate) async fn brief_early_children(ctx: &DaemonContext, stage: &StageRunId) {
    let stage = match ctx.store.lock().await.stage_run(stage) {
        Ok(stage) => stage,
        Err(error) => {
            tracing::warn!(%stage, %error, "stage not read; its early children wait");
            return;
        }
    };
    if let Err(error) = brief_deferred(ctx, &stage).await {
        tracing::warn!(stage = %stage.id, %error, "early children not briefed yet; retried next dispatch pass");
    }
}

/// Brief the deferred children of every stage that now runs, as each dispatch
/// pass does, after a restart too; a stage not running yet keeps its own.
pub(crate) async fn brief_deferred_children(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let leads: std::collections::BTreeSet<AetherAgentId> = {
        let store = ctx.store.lock().await;
        let mut leads = std::collections::BTreeSet::new();
        for (key, _) in store.kv_prefix(PENDING_PREFIX)? {
            let fields: Vec<&str> = key[PENDING_PREFIX.len()..].split('/').collect();
            let [_run, lead, _child] = fields[..] else {
                return Err(ArchonError::Corrupt(format!(
                    "kv {key}: not run/lead/child"
                )));
            };
            let lead = AetherAgentId::parse(lead)
                .map_err(|e| ArchonError::Corrupt(format!("kv {key}: {e}")))?;
            leads.insert(lead);
        }
        leads
    };
    for lead in leads {
        let stage = ctx.store.lock().await.stage_run_by_agent(&lead)?;
        if let Some(stage) = stage.filter(|s| s.state == StageState::Running) {
            brief_deferred(ctx, &stage).await?;
        }
    }
    Ok(())
}

async fn brief_deferred(ctx: &DaemonContext, stage: &StageRun) -> Result<(), ArchonError> {
    let Some(lead) = stage.aether_agent.as_ref() else {
        return Ok(());
    };
    if stage.state != StageState::Running {
        return Ok(());
    }
    let prefix = pending_prefix(&stage.run, lead);
    let deferred = ctx.store.lock().await.kv_prefix(&prefix)?;
    for (key, _) in deferred {
        let raw = key.strip_prefix(&prefix).expect("a key under its prefix");
        let child = AetherAgentId::parse(raw)
            .map_err(|e| ArchonError::Corrupt(format!("kv {key}: {e}")))?;
        deliver(ctx, &child, stage).await?;
        ctx.store.lock().await.kv_delete(&key)?;
    }
    Ok(())
}

/// Send `child` of the running `stage` its item's request unless it was sent.
async fn deliver(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    stage: &StageRun,
) -> Result<(), ArchonError> {
    assert_eq!(
        stage.state,
        StageState::Running,
        "only a running stage briefs"
    );
    assert_ne!(
        stage.aether_agent.as_ref(),
        Some(child),
        "a child is not its lead"
    );
    let lead = stage.aether_agent.as_ref().expect("a running stage's lead");
    let key = delivered_key(&stage.run, &stage.id, child);
    let (item, workspace, preamble, order) = {
        let store = ctx.store.lock().await;
        if store.kv_get(&key)?.is_some() {
            return Ok(());
        }
        let run = store.run(&stage.run)?;
        let item = store.item(&run.item)?;
        // An amended request is not the one the preamble carries: sent whole.
        let preamble = store
            .kv_get(&preamble_key(&run.id, lead))?
            .is_some_and(|carried| carried == item.brief);
        // A reviewer is told the blocking rule its lead's review is read by.
        let order = review::reviewer_order(&store, stage)?;
        (item, run.workspace, preamble, order)
    };
    if item.brief.trim().is_empty() {
        return Ok(());
    }
    let Some((role, instructions)) = child_role(ctx, child).await? else {
        tracing::info!(%child, "child ended before its request could be sent");
        return Ok(());
    };
    let reviewer = role.eq_ignore_ascii_case(REVIEWER_ROLE);
    let order = order.for_instructions(&instructions);
    let told = (preamble, reviewer.then_some(order));
    let Some(note) = note_for(ctx, stage, (&item, &workspace), told).await? else {
        return Ok(());
    };
    let note_key = format!("child-brief:{}:{child}", stage.id);
    match ctx.backend.send_note(child, &note, &note_key).await {
        Ok(()) => {
            let now = archon_core::now().to_string();
            ctx.store.lock().await.kv_set(&key, &now)?;
            tracing::info!(%child, item = %item.id, reviewer, "child sent its item's request");
            Ok(())
        }
        Err(error) if resume::unanswered(&error) || error.is_store() => Err(error),
        Err(refusal) => refused(ctx, child, (&item, stage), &refusal).await,
    }
}

/// The note a child of `stage` is sent: nothing for a worker its lead's `preamble` told,
/// a reviewer's `order` alone beside one, else the request with that order beneath.
async fn note_for(
    ctx: &DaemonContext,
    stage: &StageRun,
    (item, workspace): (&QueueItem, &std::path::Path),
    (preamble, order): (bool, Option<ReviewerOrder>),
) -> Result<Option<String>, ArchonError> {
    let id = item.id.as_str();
    let note = match (preamble, order) {
        (true, None) => return Ok(None),
        (true, Some(order)) => child_brief::reviewer_order_note(id, order),
        (false, order) => {
            let whole = whole_request_at(ctx, stage, item, workspace).await?;
            child_brief::child_brief_note(id, &item.brief, order, &whole)
        }
    };
    assert!(note.contains(id), "the note names its item");
    assert!(
        order.is_none_or(|order| note.contains(&order.text())),
        "a reviewer's note states its order"
    );
    Ok(Some(note))
}

/// Where a child reads `item`'s whole request when its note is cut: a file
/// Archon writes in the run's `workspace`, or, when that write fails, the
/// command that prints it, with the lead warned.
async fn whole_request_at(
    ctx: &DaemonContext,
    stage: &StageRun,
    item: &QueueItem,
    workspace: &std::path::Path,
) -> Result<String, ArchonError> {
    let command = queue_show(item);
    if !child_brief::is_cut(&item.brief) {
        return Ok(command);
    }
    match write_whole_request(workspace, item, "txt") {
        Ok(path) => Ok(path),
        Err(error) => {
            let text = format!(
                "Archon could not write item {}'s whole request to {} ({error}); children \
                 read it with `archon queue show {}`.",
                item.id,
                workspace.display(),
                item.id
            );
            warn_lead(
                ctx,
                stage,
                item,
                &text,
                &format!("request-file:{}", stage.id),
            )
            .await?;
            Ok(command)
        }
    }
}

/// Write `item`'s whole request into `workspace`'s reports, as
/// `request-<item>.<suffix>`; its absolute path.
fn write_whole_request(
    workspace: &std::path::Path,
    item: &QueueItem,
    suffix: &str,
) -> std::io::Result<String> {
    let name = match suffix {
        "txt" => format!("request-{}.txt", item.id),
        _ => format!("request-{}.{suffix}.txt", item.id),
    };
    review::write_report(workspace, &name, &item.brief)?;
    let path = workspace.join(".archon/reports").join(&name);
    assert!(path.is_absolute(), "a child in any workspace can read it");
    Ok(path.display().to_string())
}

/// The command that prints `item`'s whole request.
fn queue_show(item: &QueueItem) -> String {
    format!("the output of `archon queue show {}`", item.id)
}

/// A refused note: a safe skip only for a child Aether confirms ended or no
/// longer knows; for any other, the stage's lead is warned to pass the request on.
async fn refused(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    (item, stage): (&QueueItem, &StageRun),
    refusal: &ArchonError,
) -> Result<(), ArchonError> {
    assert!(
        !resume::unanswered(refusal),
        "an unanswered call is retried"
    );
    if ctx.backend.is_stopped(child).await? {
        tracing::info!(%child, %refusal, "child ended before its request was sent");
        return Ok(());
    }
    tracing::warn!(%child, %refusal, "a child's request was refused");
    let text = format!(
        "Archon could not send {child} item {}'s original request ({refusal}). Give it the \
         request verbatim yourself: it works from your brief alone.",
        item.id
    );
    warn_lead(
        ctx,
        stage,
        item,
        &text,
        &format!("refused:{}:{child}", stage.id),
    )
    .await
}

/// Tell `stage`'s lead `text` as an Archon note; the operator is told
/// instead when the lead cannot take it.
async fn warn_lead(
    ctx: &DaemonContext,
    stage: &StageRun,
    item: &QueueItem,
    text: &str,
    purpose: &str,
) -> Result<(), ArchonError> {
    let lead = stage.aether_agent.as_ref().expect("a running stage's lead");
    assert!(!text.trim().is_empty(), "a warning says what went wrong");
    let key = format!("child-brief-warning:{purpose}");
    let refusal = match ctx.backend.send_note(lead, text, &key).await {
        Ok(()) => return Ok(()),
        Err(error) if resume::unanswered(&error) || error.is_store() => return Err(error),
        Err(refusal) => refusal,
    };
    tracing::warn!(%lead, %refusal, "the lead's request warning was refused");
    let text = format!("{text} The stage's lead {lead} refused this warning ({refusal}).");
    let (item, run) = (Some(item.id.clone()), Some(stage.run.clone()));
    feed::notify(ctx, NotificationKind::Decision, text, item, run).await?;
    Ok(())
}

/// `child`'s role and instructions, or `None` once Aether no longer knows it.
async fn child_role(
    ctx: &DaemonContext,
    child: &AetherAgentId,
) -> Result<Option<(String, String)>, ArchonError> {
    let client = ctx.aether.client()?;
    let agent = match client
        .request(Command::GetAgent { id: child.clone() }, "agent")
        .await
    {
        Ok(agent) => agent,
        Err(ArchonError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    assert!(agent.is_object(), "Aether answers an agent");
    let role = agent
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let instructions = agent
        .pointer("/config/instructions")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(Some((role.to_owned(), instructions.to_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::model::{Effort, ModelChoice};

    fn stage(lead: &AetherAgentId) -> StageRun {
        StageRun {
            only_reviews: None,
            id: StageRunId::new(),
            run: PipelineRunId::new(),
            stage_id: "implement".into(),
            kind: None,
            attempt: 1,
            fan_index: 0,
            choice: ModelChoice::pinned("claude-code/opus".parse().unwrap(), Effort::High),
            model_segments: Vec::new(),
            infrastructure_failure: false,
            record_repair: None,
            host_context: Default::default(),
            aether_agent: Some(lead.clone()),
            aether_task: None,
            finished_at: None,
            state: StageState::Running,
            verdict: None,
            verdict_note: None,
            sizing: Default::default(),
            restatement: None,
            summary: None,
            structured: None,
            cost_usd: 0.0,
            started_at: archon_core::now(),
        }
    }

    #[test]
    fn marking_a_preamble_is_idempotent_and_keeps_its_frozen_request() {
        let mut store = Store::open_in_memory().unwrap();
        let lead = AetherAgentId::parse(&format!("agt_{:026}", 7)).unwrap();
        let stage = stage(&lead);
        let frozen = frozen_key(&stage.run, &stage.id);
        store.kv_set(&frozen, "Fix the parser.").unwrap();
        for _ in 0..2 {
            mark_preamble(&mut store, &stage, &lead).expect("a replay marks again");
        }
        let marked = store.kv_get(&preamble_key(&stage.run, &lead)).unwrap();
        assert_eq!(marked.as_deref(), Some("Fix the parser."));
        assert!(
            store.kv_get(&frozen).unwrap().is_some(),
            "kept for a replay"
        );
    }

    #[test]
    fn a_preamble_without_its_frozen_request_leaves_children_the_note() {
        let mut store = Store::open_in_memory().unwrap();
        let lead = AetherAgentId::parse(&format!("agt_{:026}", 8)).unwrap();
        let stage = stage(&lead);
        mark_preamble(&mut store, &stage, &lead).expect("no error to strand the stage");
        let marked = store.kv_get(&preamble_key(&stage.run, &lead)).unwrap();
        assert_eq!(marked, None, "unmarked: deliver sends the full note");
    }
}
