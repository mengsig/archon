//! Deliver a stage's item scope to delegated children. Freeze each note
//! before sending so retries under its key keep the same text.

mod scope;

use std::ops::Range;
use std::path::Path;

use archon_aether::wire::Command;
use archon_core::aether_ids::AetherAgentId;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, StageRunId};
use archon_core::notify::NotificationKind;
use archon_core::ports::SpawnRequest;
use archon_core::queue::QueueItem;
use archon_core::run::{StageRun, StageState};
use archon_pipeline::child_brief::{self, ScopeNote};
use archon_queue::Store;
use serde_json::Value;

use super::{resume, review};
use crate::context::DaemonContext;
use crate::feed;

pub(super) use scope::{WorkOrderFile, recipient_workspace, write_attachment};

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

/// The current item scope for a fresh stage create, before the create is stored.
pub(super) fn for_spawn(
    store: &Store,
    stage: &StageRun,
    workspace: &Path,
) -> Result<String, ArchonError> {
    assert_eq!(
        stage.state,
        StageState::Spawning,
        "scope is bound before create"
    );
    let run = store.run(&stage.run)?;
    let item = store.item(&run.item)?;
    assert_eq!(item.id, run.item);
    assert!(
        workspace == run.workspace
            || run
                .team_root
                .as_ref()
                .is_some_and(|root| workspace.starts_with(root))
    );
    scope::render(store, &item, workspace, None)
}

/// Freeze the referenced work order while reserving the request.
pub(super) fn prepare_work_order(
    item: &QueueItem,
    request: &mut SpawnRequest,
    spans: &[Range<usize>],
) -> Option<WorkOrderFile> {
    let first = spans.first()?;
    let brief = request
        .objective
        .get(first.clone())
        .expect("a rendered brief span");
    let scope = ScopeNote {
        item: item.id.as_str(),
        version: item.scope.version(),
        provenance: item.scope.source.label(),
        text: brief,
    };
    if !scope.attachment_needed() || brief.trim().is_empty() {
        return None;
    }
    assert!(request.workspace.is_absolute());
    assert!(
        spans
            .iter()
            .all(|span| request.objective.get(span.clone()) == Some(brief))
    );
    let file = WorkOrderFile::new(item, brief);
    let pointer = file.prompt(&request.workspace);
    for span in spans.iter().rev() {
        request.objective.replace_range(span.clone(), &pointer);
    }
    Some(file)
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
    let key = delivered_key(&stage.run, &stage.id, child);
    if ctx.store.lock().await.kv_get(&key)?.is_some() {
        return Ok(());
    }
    let Some(agent) = recipient(ctx, child).await? else {
        tracing::info!(%child, "child ended before its request could be sent");
        return Ok(());
    };
    let reviewer = agent
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|role| role.eq_ignore_ascii_case(REVIEWER_ROLE));
    let (item, note) = frozen_note(ctx, stage, child, &agent, reviewer).await?;
    let note = match note {
        FrozenNote::Ready(note) => note,
        FrozenNote::Refused(error) => return refused(ctx, child, (&item, stage), &error).await,
    };
    if note.is_empty() {
        return Ok(());
    }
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

enum FrozenNote {
    Ready(String),
    Refused(ArchonError),
}

/// Reserve the delivery before calling Aether. An empty record means the
/// inherited preamble already covered this child and it needed no note.
async fn frozen_note(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &AetherAgentId,
    agent: &Value,
    reviewer: bool,
) -> Result<(QueueItem, FrozenNote), ArchonError> {
    let key = format!(
        "{}issued/{}/{child}",
        delivered_prefix(&stage.run),
        stage.id
    );
    let mut store = ctx.store.lock().await;
    let run = store.run(&stage.run)?;
    let item = store.item(&run.item)?;
    assert_eq!(item.id, run.item);
    if let Some(note) = store.kv_get(&key)? {
        return Ok((item, FrozenNote::Ready(note)));
    }
    let lead = stage.aether_agent.as_ref().expect("a running stage's lead");
    assert_ne!(lead, child);
    let workspace = super::issuing_spawn(&store, &stage.id)?
        .map_or(run.workspace, |spawn| spawn.request.workspace);
    let scope = match scope::render(&store, &item, &workspace, Some(agent)) {
        Ok(scope) => scope,
        Err(error @ ArchonError::Invalid(_)) => return Ok((item, FrozenNote::Refused(error))),
        Err(error) => return Err(error),
    };
    let inherited = store.kv_get(&preamble_key(&stage.run, lead))?.as_deref() == Some(&scope);
    let order = if reviewer {
        let instructions = agent
            .pointer("/config/instructions")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Some(review::reviewer_order(&store, stage)?.for_instructions(instructions))
    } else {
        None
    };
    let note = match (inherited, order) {
        (true, None) => String::new(),
        (true, Some(order)) => child_brief::reviewer_order_note(item.id.as_str(), order),
        (false, None) => scope,
        (false, Some(order)) => format!("{scope}\n{}\n", order.text()),
    };
    store.kv_set(&key, &note)?;
    Ok((item, FrozenNote::Ready(note)))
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

/// The recipient as Aether holds it, or `None` once Aether no longer knows it.
pub(super) async fn recipient(
    ctx: &DaemonContext,
    child: &AetherAgentId,
) -> Result<Option<Value>, ArchonError> {
    let client = ctx.aether.client()?;
    let agent = match client
        .request(Command::GetAgent { id: child.clone() }, "agent")
        .await
    {
        Ok(agent) => agent,
        Err(ArchonError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    if agent.get("id").and_then(Value::as_str) != Some(child.as_str()) {
        return Err(ArchonError::Protocol(format!(
            "Aether did not return recipient {child}"
        )));
    }
    assert!(agent.is_object(), "a reply with an agent id is an object");
    Ok(Some(agent))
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
