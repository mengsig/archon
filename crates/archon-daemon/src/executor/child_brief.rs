//! Every child delegated beneath a running stage's lead gets the item's
//! request verbatim, so no requirement depends on the lead's summary of it.
//! An Aether that advertises `child_preamble` prepends it to every child's
//! instructions from the lead's creation on; a reviewer is then sent only its
//! order. Against an older Aether the request follows each child's start as an
//! Archon note. A child is briefed only once the policy admits it, and its
//! brief stays pending in the store until it is settled, so neither the event
//! that announced it nor a failing sibling loses it. A child's note is frozen
//! at its first attempt and every retry repeats it under one key. Archon
//! records each child a note reached, per stage run, and sends a recorded
//! child nothing more.

mod create;

pub(super) use create::settle_preamble;

use std::collections::BTreeSet;
use std::path::Path;

use archon_aether::wire::{Command, Welcome};
use archon_core::aether_ids::AetherAgentId;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, StageRunId};
use archon_core::notify::NotificationKind;
use archon_core::queue::QueueItem;
use archon_core::run::{StageRun, StageState};
use archon_pipeline::child_brief;
use archon_queue::Store;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{resume, review, stage_note};
use crate::context::DaemonContext;
use crate::feed;

/// `kv` prefix of the children run `run`'s request reached.
pub(super) fn delivered_prefix(run: &PipelineRunId) -> String {
    format!("child_brief/{run}/")
}

/// `kv` prefix of admitted children whose brief is not settled yet.
const PENDING_PREFIX: &str = "child_brief_pending/";

/// `kv` prefix of run `run`'s children whose brief is not settled yet.
pub(super) fn pending_run_prefix(run: &PipelineRunId) -> String {
    format!("{PENDING_PREFIX}{run}/")
}

fn pending_prefix(run: &PipelineRunId, lead: &AetherAgentId) -> String {
    format!("{}{lead}/", pending_run_prefix(run))
}

fn delivered_key(run: &PipelineRunId, stage: &StageRunId, child: &AetherAgentId) -> String {
    format!("{}{stage}/{child}", delivered_prefix(run))
}

/// Holds the request `lead` was created with as its `child_preamble`; under
/// [`delivered_prefix`], so it goes with the run.
fn preamble_key(run: &PipelineRunId, lead: &AetherAgentId) -> String {
    format!("{}preamble/{lead}", delivered_prefix(run))
}

/// Holds the Aether process `lead` was marked on: only while Archon still
/// reaches that process is a child of the lead known to carry its preamble.
fn preamble_aether_key(run: &PipelineRunId, lead: &AetherAgentId) -> String {
    format!("{}preamble_aether/{lead}", delivered_prefix(run))
}

/// Holds the note `child` of stage run `stage` is sent, frozen at its first
/// attempt so a retry or a concurrent attempt sends exactly the same text.
fn note_store_key(run: &PipelineRunId, stage: &StageRunId, child: &AetherAgentId) -> String {
    format!("{}note/{stage}/{child}", delivered_prefix(run))
}

/// The Aether process a connection reaches, as its welcome names it. Another
/// value means Aether restarted, perhaps through a build lacking the feature.
pub(super) fn aether_identity(welcome: &Welcome) -> String {
    assert!(!welcome.instance_id.is_empty(), "Aether names its store");
    assert!(welcome.pid > 0, "Aether names its process");
    format!(
        "{}:{}:{}:{}",
        welcome.instance_id,
        welcome.pid,
        welcome.daemon_version,
        welcome.supports_child_preamble()
    )
}

/// Holds the request stage run `stage`'s frozen preamble carries, until its
/// lead exists to be marked.
fn frozen_key(run: &PipelineRunId, stage: &StageRunId) -> String {
    format!("{}frozen/{stage}", delivered_prefix(run))
}

/// Set while stage run `stage`'s create, carrying its frozen preamble, was
/// never sent: it is cleared before the create first goes out.
fn unsent_key(run: &PipelineRunId, stage: &StageRunId) -> String {
    format!("{}unsent/{stage}", delivered_prefix(run))
}

/// Record that `stage`'s create carries `brief` as its preamble and was not sent.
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
    store.kv_set(&frozen_key(&stage.run, &stage.id), brief)?;
    let now = archon_core::now().to_string();
    store.kv_set(&unsent_key(&stage.run, &stage.id), &now)
}

/// The `child_preamble` stage `stage`'s lead is created with and the request it
/// carries, or `None` for an empty one. A cut request's whole text is written
/// to a file named by its content first; a failed write fails the bind, so no
/// child is pointed at the item's request as a later amendment leaves it.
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
        true => write_whole_request(&workspace, &item).map_err(|error| {
            ArchonError::io("writing the whole request a lead's preamble names", error)
        })?,
    };
    if !child_brief::preamble_fits(id, &item.brief, &whole) {
        let text = format!(
            "The path of item {id}'s whole request is too long for the preamble of this \
             stage's lead, so the lead was created without one; Archon sends each child the \
             request as a note instead."
        );
        let mut store = ctx.store.lock().await;
        stage_note::warn(&mut store, &stage.id, "preamble-too-long", &text)?;
        tracing::warn!(stage = %stage.id, "request pointer too long for a preamble; children get the note");
        return Ok(None);
    }
    let preamble = child_brief::child_preamble(id, &item.brief, &whole);
    assert!(preamble.len() <= child_brief::CHILD_PREAMBLE_LIMIT);
    Ok(Some((preamble, item.brief)))
}

/// Record the request `stage`'s lead `lead` was created with as its
/// `child_preamble`, and `aether`, the process it was marked on, before any
/// child of it is briefed. Idempotent: the frozen request stays until the run
/// ends, and a replayed spawn reply keeps the process first marked.
pub(super) fn mark_preamble(
    store: &mut Store,
    stage: &StageRun,
    lead: &AetherAgentId,
    aether: Option<&str>,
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
    let Some(aether) = aether else {
        // No process to vouch for, so no child is known to carry it.
        tracing::warn!(stage = %stage.id, %lead, "Aether unknown as the lead was marked; children get the note");
        return Ok(());
    };
    let process = preamble_aether_key(&stage.run, lead);
    let aether = store.kv_get(&process)?.unwrap_or_else(|| aether.to_owned());
    let carried = preamble_key(&stage.run, lead);
    store.kv_update(&[(&carried, &brief), (&process, &aether)], &[])
}

/// Queue `child`, just delegated by `parent` and admitted by the policy, for
/// its item's request, then send it while its stage runs. The pending entry
/// outlives the event: a failed send is retried by every dispatch pass, so
/// `Err` is a store failure only.
pub(crate) async fn brief_new_child(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    parent: &AetherAgentId,
) -> Result<(), ArchonError> {
    assert_ne!(child, parent, "an agent is not its own parent");
    let depth = ctx.config.limits.max_delegation_depth;
    let placed = queue(&mut *ctx.store.lock().await, child, parent, depth)?;
    let Some(stage) = placed else {
        return Ok(());
    };
    assert_eq!(
        stage.state,
        StageState::Running,
        "only a running stage briefs"
    );
    match brief_pending(ctx, &stage, child).await {
        Err(error) if error.is_store() => Err(error),
        Err(error) => {
            tracing::warn!(%child, %error, "child's request not sent yet; retried next dispatch pass");
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

/// Record `child` pending beneath the stage lead `parent` is under, by the
/// delegations Archon recorded, and return that stage while it runs. It is
/// recorded under the store lock the stage's binding takes, so either the
/// child sees the stage running or the stage's start sees the child.
fn queue(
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
            record_pending(store, &stage.run, &at, child)?;
            return Ok((stage.state == StageState::Running).then_some(stage));
        }
        let Some(up) = store.delegated_parent(&at)? else {
            // A stage agent Aether created before Archon recorded its spawn reply.
            if let Some(run) = store.agent_run(&at)? {
                record_pending(store, &run, &at, child)?;
                tracing::info!(%child, lead = %at, "child created before its stage runs; briefed once it does");
            }
            return Ok(None);
        };
        at = up;
    }
    tracing::warn!(%parent, "no stage lead found within the delegation depth");
    Ok(None)
}

fn record_pending(
    store: &mut Store,
    run: &PipelineRunId,
    lead: &AetherAgentId,
    child: &AetherAgentId,
) -> Result<(), ArchonError> {
    assert_ne!(lead, child, "a child is not its lead");
    let key = format!("{}{child}", pending_prefix(run, lead));
    store.kv_set(&key, &archon_core::now().to_string())
}

/// Brief every child pending beneath `stage`'s lead, now that it runs. A
/// failure keeps them pending for the next dispatch pass to retry.
pub(crate) async fn brief_early_children(ctx: &DaemonContext, stage: &StageRunId) {
    let stage = match ctx.store.lock().await.stage_run(stage) {
        Ok(stage) => stage,
        Err(error) => {
            tracing::warn!(%stage, %error, "stage not read; its early children wait");
            return;
        }
    };
    if let Err(error) = brief_deferred(ctx, &stage).await {
        tracing::warn!(stage = %stage.id, %error, "early children not all briefed yet; retried next dispatch pass");
    }
}

/// Brief the pending children of every stage that now runs, as each dispatch
/// pass does, after a restart too; a stage not running yet keeps its own. A
/// child that fails is kept and reported; the others are briefed meanwhile.
pub(crate) async fn brief_deferred_children(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let leads = pending_leads(&*ctx.store.lock().await)?;
    let mut first_error = None;
    for lead in leads {
        let stage = ctx.store.lock().await.stage_run_by_agent(&lead)?;
        let Some(stage) = stage.filter(|s| s.state == StageState::Running) else {
            continue;
        };
        match brief_deferred(ctx, &stage).await {
            Err(error) if error.is_store() => return Err(error),
            Err(error) => {
                first_error.get_or_insert(error);
            }
            Ok(()) => {}
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Every lead some child is pending beneath.
fn pending_leads(store: &Store) -> Result<BTreeSet<AetherAgentId>, ArchonError> {
    let mut leads = BTreeSet::new();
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
    Ok(leads)
}

/// Brief each child pending beneath running `stage`'s lead. One that fails
/// keeps its entry and its first error is returned once the rest are briefed.
async fn brief_deferred(ctx: &DaemonContext, stage: &StageRun) -> Result<(), ArchonError> {
    let Some(lead) = stage.aether_agent.as_ref() else {
        return Ok(());
    };
    if stage.state != StageState::Running {
        return Ok(());
    }
    let prefix = pending_prefix(&stage.run, lead);
    let pending = ctx.store.lock().await.kv_prefix(&prefix)?;
    let mut first_error = None;
    for (key, _) in pending {
        let raw = key.strip_prefix(&prefix).expect("a key under its prefix");
        let child = AetherAgentId::parse(raw)
            .map_err(|e| ArchonError::Corrupt(format!("kv {key}: {e}")))?;
        match brief_pending(ctx, stage, &child).await {
            Err(error) if error.is_store() => return Err(error),
            Err(error) => {
                tracing::warn!(%child, stage = %stage.id, %error, "child's request kept for the next dispatch pass");
                first_error.get_or_insert(error);
            }
            Ok(()) => {}
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Send `child` of the running `stage` its pending request; the entry is
/// dropped once its brief is settled and kept while it fails, to be retried.
async fn brief_pending(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &AetherAgentId,
) -> Result<(), ArchonError> {
    let lead = stage.aether_agent.as_ref().expect("a running stage's lead");
    assert_ne!(lead, child, "a child is not its lead");
    let key = format!("{}{child}", pending_prefix(&stage.run, lead));
    // An entry an earlier build queued before the policy's check proves nothing.
    let admitted = crate::pump::admission(&*ctx.store.lock().await, child)?;
    match admitted {
        Some(true) => {}
        Some(false) => {
            tracing::info!(%child, "a refused child's pending request dropped unsent");
            return ctx.store.lock().await.kv_delete(&key);
        }
        None => {
            tracing::info!(%child, "child not admitted yet; its request waits for its check");
            return Ok(());
        }
    }
    deliver(ctx, child, stage).await?;
    ctx.store.lock().await.kv_delete(&key)
}

/// Send `child` of the running `stage` its item's request unless it was sent.
/// `Ok` once settled: sent, not needed, or refused with its lead warned.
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
    let frozen = note_store_key(&stage.run, &stage.id, child);
    let (item, workspace, note) = {
        let store = ctx.store.lock().await;
        if store
            .kv_get(&delivered_key(&stage.run, &stage.id, child))?
            .is_some()
        {
            return Ok(());
        }
        let run = store.run(&stage.run)?;
        (
            store.item(&run.item)?,
            run.workspace,
            store.kv_get(&frozen)?,
        )
    };
    let note = match note {
        Some(note) => note,
        None => {
            let Some(composed) = compose(ctx, child, stage, (&item, &workspace)).await? else {
                return Ok(());
            };
            // The first attempt's note wins: a concurrent one sends the same.
            let mut store = ctx.store.lock().await;
            match store.kv_get(&frozen)? {
                Some(first) => first,
                None => {
                    store.kv_set(&frozen, &composed)?;
                    composed
                }
            }
        }
    };
    send(ctx, child, (&item, stage), &note).await
}

/// The note `child` of running `stage` is owed, or `None` when it needs none:
/// an empty request, a child gone, or one whose lead's preamble it carries.
async fn compose(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    stage: &StageRun,
    (item, workspace): (&QueueItem, &Path),
) -> Result<Option<String>, ArchonError> {
    if item.brief.trim().is_empty() {
        return Ok(None);
    }
    let preamble = carries_preamble(ctx, stage, item).await?;
    let Some(role) = child_role(ctx, child).await? else {
        tracing::info!(%child, "child ended before its request could be sent");
        return Ok(None);
    };
    let reviewer = role.eq_ignore_ascii_case(REVIEWER_ROLE);
    let note = match (preamble, reviewer) {
        (true, false) => return Ok(None),
        (true, true) => child_brief::reviewer_order_note(item.id.as_str()),
        (false, _) => {
            let whole = whole_request_at(ctx, stage, item, workspace).await?;
            child_brief::child_brief_note(item.id.as_str(), &item.brief, reviewer, &whole)
        }
    };
    assert!(!note.trim().is_empty(), "a note says something");
    Ok(Some(note))
}

/// Whether a child of `stage`'s lead is known to start with `item`'s request
/// as its lead's preamble: one carrying the current request, marked on the
/// Aether process Archon still reaches, which has the feature. Anything else,
/// such as an Aether restarted since, perhaps on an older build, gets the note.
async fn carries_preamble(
    ctx: &DaemonContext,
    stage: &StageRun,
    item: &QueueItem,
) -> Result<bool, ArchonError> {
    let lead = stage.aether_agent.as_ref().expect("a running stage's lead");
    let (carried, marked_on) = {
        let store = ctx.store.lock().await;
        let carried = store.kv_get(&preamble_key(&stage.run, lead))?;
        (
            carried,
            store.kv_get(&preamble_aether_key(&stage.run, lead))?,
        )
    };
    // An amended request is not the one the preamble carries: sent whole.
    if carried.as_deref() != Some(item.brief.as_str()) {
        return Ok(false);
    }
    let client = ctx.aether.client()?;
    let welcome = client.welcome();
    let same = marked_on.as_deref() == Some(aether_identity(welcome).as_str());
    Ok(same && welcome.supports_child_preamble())
}

/// Send `child` `note`, its frozen note, under the one key every attempt for
/// it has used, earlier builds' included, so Aether takes a retry for the first.
async fn send(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    (item, stage): (&QueueItem, &StageRun),
    note: &str,
) -> Result<(), ArchonError> {
    assert!(!note.trim().is_empty(), "a note says something");
    let key = note_key(&stage.id, child);
    match ctx.backend.send_note(child, note, &key).await {
        Ok(()) => {
            let now = archon_core::now().to_string();
            let delivered = delivered_key(&stage.run, &stage.id, child);
            ctx.store.lock().await.kv_set(&delivered, &now)?;
            tracing::info!(%child, item = %item.id, "child sent its item's request");
            Ok(())
        }
        Err(error) if resume::unanswered(&error) || error.is_store() => Err(error),
        Err(refusal) => refused(ctx, child, (item, stage), &refusal).await,
    }
}

/// The idempotency key of the note to `child` in stage run `stage`.
fn note_key(stage: &StageRunId, child: &AetherAgentId) -> String {
    format!("child-brief:{stage}:{child}")
}

/// The first 16 hex digits of `text`'s SHA-256, enough to tell apart every
/// version of one item's request or note.
fn digest(text: &str) -> String {
    let hex: String = Sha256::digest(text.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(hex.len(), 16, "eight bytes, two digits each");
    hex
}

/// Where a child reads `item`'s whole request when its note is cut: a file
/// named by the request's content, which no amendment rewrites. A failed
/// write warns the lead and fails the brief, which the next pass retries.
async fn whole_request_at(
    ctx: &DaemonContext,
    stage: &StageRun,
    item: &QueueItem,
    workspace: &Path,
) -> Result<String, ArchonError> {
    if !child_brief::is_cut(&item.brief) {
        return Ok(String::new());
    }
    let error = match write_whole_request(workspace, item) {
        Ok(path) => return Ok(path),
        Err(error) => error,
    };
    let text = format!(
        "Archon could not write item {}'s whole request to {} ({error}), so the children \
         whose note must point at it are not sent the request yet; Archon retries each \
         dispatch pass. Meanwhile give them the request verbatim yourself.",
        item.id,
        child_brief::one_line(&workspace.display().to_string())
    );
    let purpose = format!("request-file:{}", digest(&item.brief));
    warn(ctx, (item, stage), &purpose, &text).await?;
    Err(ArchonError::io("writing a child's whole request", error))
}

/// Write `item`'s whole request into `workspace`'s reports as
/// `request-<item>-<digest>.txt`, named by its content so no later write
/// changes it; its absolute path, on one line.
fn write_whole_request(workspace: &Path, item: &QueueItem) -> std::io::Result<String> {
    assert!(
        !item.brief.trim().is_empty(),
        "an empty request is not written"
    );
    let name = format!("request-{}-{}.txt", item.id, digest(&item.brief));
    review::write_report(workspace, &name, &item.brief)?;
    let path = workspace.join(".archon/reports").join(&name);
    assert!(path.is_absolute(), "a child in any workspace can read it");
    Ok(child_brief::one_line(&path.display().to_string()))
}

/// A note Aether refused, which no retry changes: a child still live is left
/// to its lead, warned, with the warning recorded on the stage.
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
    warn(ctx, (item, stage), &format!("refused:{child}"), &text).await
}

/// Record `text` on `stage` for `get_stage`, then tell its lead as an Archon
/// note; the operator is told instead when the lead refuses it, at least once.
async fn warn(
    ctx: &DaemonContext,
    (item, stage): (&QueueItem, &StageRun),
    purpose: &str,
    text: &str,
) -> Result<(), ArchonError> {
    let lead = stage.aether_agent.as_ref().expect("a running stage's lead");
    assert!(!text.trim().is_empty(), "a warning says what went wrong");
    // First, so get_stage shows it whatever becomes of the lead's note.
    stage_note::warn(&mut *ctx.store.lock().await, &stage.id, purpose, text)?;
    let key = format!(
        "child-brief-warning:{}:{purpose}:{}",
        stage.id,
        digest(text)
    );
    let refusal = match ctx.backend.send_note(lead, text, &key).await {
        Ok(()) => return Ok(()),
        Err(error) if resume::unanswered(&error) || error.is_store() => return Err(error),
        Err(refusal) => refusal,
    };
    if stage_note::is_told(&*ctx.store.lock().await, &stage.id, purpose)? {
        return Ok(());
    }
    tracing::warn!(%lead, %refusal, "the lead's request warning was refused");
    let notice = format!("{text} The stage's lead {lead} refused this warning ({refusal}).");
    let (item, run) = (Some(item.id.clone()), Some(stage.run.clone()));
    feed::notify(ctx, NotificationKind::Decision, notice, item, run).await?;
    // After the notice: a failure between the two repeats it, never loses it.
    stage_note::mark_told(&mut *ctx.store.lock().await, &stage.id, purpose)
}

/// `child`'s role, or `None` once Aether no longer knows it.
async fn child_role(
    ctx: &DaemonContext,
    child: &AetherAgentId,
) -> Result<Option<String>, ArchonError> {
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
    Ok(Some(role.to_owned()))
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
        for aether in ["fake:1:1.0:true", "fake:2:1.0:true"] {
            mark_preamble(&mut store, &stage, &lead, Some(aether)).expect("a replay marks again");
        }
        let marked = store.kv_get(&preamble_key(&stage.run, &lead)).unwrap();
        assert_eq!(marked.as_deref(), Some("Fix the parser."));
        let process = store.kv_get(&preamble_aether_key(&stage.run, &lead));
        assert_eq!(
            process.unwrap().as_deref(),
            Some("fake:1:1.0:true"),
            "the process first marked"
        );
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
        mark_preamble(&mut store, &stage, &lead, Some("fake:1:1.0:true"))
            .expect("no error to strand the stage");
        let marked = store.kv_get(&preamble_key(&stage.run, &lead)).unwrap();
        assert_eq!(marked, None, "unmarked: deliver sends the full note");
    }

    #[test]
    fn a_preamble_marked_on_no_known_aether_leaves_children_the_note() {
        let mut store = Store::open_in_memory().unwrap();
        let lead = AetherAgentId::parse(&format!("agt_{:026}", 9)).unwrap();
        let stage = stage(&lead);
        store
            .kv_set(&frozen_key(&stage.run, &stage.id), "Fix the parser.")
            .unwrap();
        mark_preamble(&mut store, &stage, &lead, None).expect("no error to strand the stage");
        let marked = store.kv_get(&preamble_key(&stage.run, &lead)).unwrap();
        assert_eq!(marked, None, "unmarked: deliver sends the full note");
    }
}
