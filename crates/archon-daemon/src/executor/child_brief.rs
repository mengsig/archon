//! Every child delegated beneath a running stage's lead gets the item's
//! request verbatim, so no requirement depends on the lead's summary of it.
//! An Aether that advertises `child_preamble` prepends it to every child's
//! instructions from the lead's creation on; a reviewer is then sent only its
//! order. Against an older Aether the request follows each child's start as an
//! Archon note. A child is briefed only once the policy admits it, and its
//! brief stays pending in the store until it is settled, so neither the event
//! that announced it nor a failing sibling loses it. A child's note is frozen
//! at its first attempt, before the file it points at is written, and every
//! retry repeats it under one key, kept when its lead is resumed warm under a
//! new stage run. Archon records each child a note reached, per stage run that
//! froze its note, and sends a recorded child nothing more.

mod create;
mod plain;

pub(super) use create::settle_frozen;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use archon_aether::wire::Command;
use archon_core::aether_ids::AetherAgentId;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId, StageRunId};
use archon_core::notify::NotificationKind;
use archon_core::queue::QueueItem;
use archon_core::run::{StageRun, StageState};
use archon_pipeline::child_brief;
use archon_queue::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{resume, review, stage_note};
use crate::context::DaemonContext;
use crate::feed;
use crate::pump::BriefAdmission;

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

/// Holds the connection `lead` was marked on: only while Archon still holds
/// that connection is a child of the lead known to carry its preamble.
fn preamble_aether_key(run: &PipelineRunId, lead: &AetherAgentId) -> String {
    format!("{}preamble_aether/{lead}", delivered_prefix(run))
}

/// Holds the connection stage run `stage`'s create with its preamble first went
/// out on, written before it leaves Archon; a later connection never replaces it.
fn sent_on_key(run: &PipelineRunId, stage: &StageRunId) -> String {
    format!("{}sent_on/{stage}", delivered_prefix(run))
}

/// Holds the [`FrozenNote`] `child` of stage run `stage` is sent, frozen at its
/// first attempt so a retry or a concurrent attempt sends exactly the same text.
fn note_store_key(run: &PipelineRunId, stage: &StageRunId, child: &AetherAgentId) -> String {
    format!("{}note/{stage}/{child}", delivered_prefix(run))
}

/// A child's note as first composed, with the request it was composed from
/// exactly when it points at that request's file, which every retry writes
/// again; a note frozen without one points at no file.
#[derive(Debug, Serialize, Deserialize)]
struct FrozenNote {
    note: String,
    source: Option<String>,
    /// Set when an earlier build froze the note as plain text: only then is
    /// its framing read to learn whether it points at a file.
    #[serde(skip)]
    plain: bool,
}

/// Link connection `generation` of this archond, named so that no other
/// connection, after any reconnect or restart of Aether or Archon, has it.
/// Aether restarting, perhaps into a build without the feature, drops the
/// connection, so a value still current proves the same Aether process.
pub(super) fn connection_identity(generation: u64) -> String {
    static INCARNATION: OnceLock<String> = OnceLock::new();
    let incarnation = INCARNATION.get_or_init(|| ulid::Ulid::generate().to_string());
    assert!(!incarnation.is_empty(), "this archond names itself");
    format!("{incarnation}:{generation}")
}

/// The identity of the connection Archon holds now, `None` when its Aether
/// lacks the feature; `Unavailable` while the link is down.
pub(super) fn current_connection(ctx: &DaemonContext) -> Result<Option<String>, ArchonError> {
    let client = ctx.aether.client()?;
    let generation = ctx.aether.generation()?;
    let supported = client.welcome().supports_child_preamble();
    Ok(supported.then(|| connection_identity(generation)))
}

/// Record that stage run `stage`'s create with its preamble is about to go out
/// on connection `generation`, only when its unsent mark proves this the first
/// send; the first connection recorded is kept.
pub(super) fn record_sent_on(
    store: &mut Store,
    stage: &StageRun,
    generation: u64,
) -> Result<(), ArchonError> {
    assert_eq!(stage.state, StageState::Spawning, "only a create is sent");
    let (sent_on, unsent) = (
        sent_on_key(&stage.run, &stage.id),
        unsent_key(&stage.run, &stage.id),
    );
    if store.kv_get(&sent_on)?.is_some() {
        return Ok(());
    }
    if store.kv_get(&unsent)?.is_none() {
        // An earlier build may have sent it on any connection: none is recorded,
        // so the lead is never marked and its children get the note.
        tracing::warn!(stage = %stage.id, "preamble create may have gone out before its connection was recorded");
        return Ok(());
    }
    let connection = connection_identity(generation);
    store.kv_update(&[(&sent_on, &connection)], &[&unsent])?;
    assert!(
        store.kv_get(&unsent)?.is_none(),
        "no longer unsent once recorded"
    );
    Ok(())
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

/// Set once stage run `stage`'s create dropped its frozen preamble, in the
/// write that saved it so, before it first goes out: only replayed unchanged.
fn stripped_key(run: &PipelineRunId, stage: &StageRunId) -> String {
    format!("{}stripped/{stage}", delivered_prefix(run))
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
/// `child_preamble` before any child of it is briefed, if `current`, the
/// connection whose reply bound the lead, is the one its create first went
/// out on. Otherwise Aether may have restarted between, so it is left
/// unmarked and every child gets the note. Idempotent across replays.
pub(super) fn mark_preamble(
    store: &mut Store,
    stage: &StageRun,
    lead: &AetherAgentId,
    current: Option<&str>,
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
    let sent_on = store.kv_get(&sent_on_key(&stage.run, &stage.id))?;
    let Some(connection) = sent_on.filter(|sent_on| Some(sent_on.as_str()) == current) else {
        // Children may predate this connection, so none is known to carry it.
        tracing::warn!(stage = %stage.id, %lead, "lead bound on another connection than its create; children get the note");
        return Ok(());
    };
    let process = preamble_aether_key(&stage.run, lead);
    let carried = preamble_key(&stage.run, lead);
    store.kv_update(&[(&carried, &brief), (&process, &connection)], &[])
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
    let Some((key, stage)) = placement(store, child, parent, max_depth)? else {
        return Ok(None);
    };
    store.kv_set(&key, &archon_core::now().to_string())?;
    if stage.is_none() {
        tracing::info!(%child, %parent, "child created before its stage runs; briefed once it does");
    }
    Ok(stage.filter(|stage| stage.state == StageState::Running))
}

/// The `kv` key that holds `child`'s brief pending, written with the record
/// that the policy admitted it, so a stop between the two never loses it.
/// `None` when `parent` is under no stage lead.
pub(crate) fn pending_brief_key(
    store: &Store,
    child: &AetherAgentId,
    parent: &AetherAgentId,
    max_depth: u32,
) -> Result<Option<String>, ArchonError> {
    let placed = placement(store, child, parent, max_depth)?;
    Ok(placed.map(|(key, _)| key))
}

/// Where `child`, just delegated by `parent`, is pending: its key beneath the
/// stage lead it is under, by the delegations Archon recorded, and that lead's
/// stage once Archon recorded its spawn reply.
fn placement(
    store: &Store,
    child: &AetherAgentId,
    parent: &AetherAgentId,
    max_depth: u32,
) -> Result<Option<(String, Option<StageRun>)>, ArchonError> {
    assert_ne!(child, parent, "an agent is not its own parent");
    let key = |run: &PipelineRunId, lead: &AetherAgentId| {
        assert_ne!(lead, child, "a child is not its lead");
        format!("{}{child}", pending_prefix(run, lead))
    };
    let mut at = parent.clone();
    // One hop per delegation level, and one more for a corrupted cycle.
    for _ in 0..=max_depth {
        if let Some(stage) = store.stage_run_by_agent(&at)? {
            assert_eq!(stage.aether_agent.as_ref(), Some(&at), "the stage's lead");
            return Ok(Some((key(&stage.run, &at), Some(stage))));
        }
        let Some(up) = store.delegated_parent(&at)? else {
            // A stage agent Aether created before Archon recorded its spawn reply.
            let run = store.agent_run(&at)?;
            return Ok(run.map(|run| (key(&run, &at), None)));
        };
        at = up;
    }
    tracing::warn!(%parent, "no stage lead found within the delegation depth");
    Ok(None)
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
    let mut first_error = match deliver_owed_warnings(ctx).await {
        Err(error) if error.is_store() => return Err(error),
        Err(error) => Some(error),
        Ok(()) => None,
    };
    let leads = pending_leads(&*ctx.store.lock().await)?;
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
    let admission = {
        let mut store = ctx.store.lock().await;
        if delivered_to(&store, stage, child)? {
            // Its receipt settles it, whatever record of its admission remains.
            return store.kv_delete(&key);
        }
        // An entry an earlier build queued before the policy's check proves nothing.
        crate::pump::brief_admission(&store, child)?
    };
    match admission {
        BriefAdmission::Admitted => {}
        BriefAdmission::Refused => {
            tracing::info!(%child, "a refused child's pending request dropped unsent");
            return ctx.store.lock().await.kv_delete(&key);
        }
        BriefAdmission::Unchecked => {
            tracing::info!(%child, "child not admitted yet; its request waits for its check");
            return Ok(());
        }
        BriefAdmission::Unproven => return drop_unproven(ctx, stage, child, &key).await,
    }
    deliver(ctx, child, stage).await?;
    ctx.store.lock().await.kv_delete(&key)
}

/// Whether a note reached `child` of `stage`, by a receipt under any stage run
/// of its lead: a note frozen under an earlier one never masks a later receipt.
fn delivered_to(
    store: &Store,
    stage: &StageRun,
    child: &AetherAgentId,
) -> Result<bool, ArchonError> {
    let lead = stage.aether_agent.as_ref().expect("a running stage's lead");
    // Strict: a stage run left unreadable may hold the receipt, so the child waits.
    let runs = store.stage_runs_strict(&stage.run)?;
    assert!(
        runs.iter().any(|other| other.id == stage.id),
        "the stage is one of its run's"
    );
    for other in runs
        .iter()
        .filter(|other| other.aether_agent.as_ref() == Some(lead))
    {
        if store
            .kv_get(&delivered_key(&stage.run, &other.id, child))?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Drop `child`'s pending entry `key` unsent: no record shows the policy
/// admitted it, so it is not sent the request, and `stage` shows why.
async fn drop_unproven(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &AetherAgentId,
    key: &str,
) -> Result<(), ArchonError> {
    assert!(key.ends_with(child.as_str()), "the child's own entry");
    let text = format!(
        "Archon did not send child {child} its item's request: an earlier archond recorded \
         it without the record of a passed delegation-policy check, which an interrupted \
         adoption also leaves. Give it the request yourself if the policy admits it."
    );
    tracing::warn!(%child, stage = %stage.id, "no proof the policy admitted the child; its request dropped unsent");
    let mut store = ctx.store.lock().await;
    stage_note::warn(&mut store, &stage.id, &format!("unproven:{child}"), &text)?;
    store.kv_delete(key)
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
    let (item, workspace, keyed, note) = {
        let store = ctx.store.lock().await;
        let keyed = note_stage(&store, stage, child)?;
        if store
            .kv_get(&delivered_key(&stage.run, &keyed, child))?
            .is_some()
        {
            return Ok(());
        }
        let run = store.run(&stage.run)?;
        let frozen = note_store_key(&stage.run, &keyed, child);
        let note = match store.kv_get(&frozen)? {
            Some(raw) => Some(thaw(&frozen, &raw)?),
            None => None,
        };
        (store.item(&run.item)?, run.workspace, keyed, note)
    };
    let (keyed, note) = match note {
        Some(note) => (keyed, note),
        None => {
            let Some(composed) = compose(ctx, child, stage, (&item, &workspace)).await? else {
                return Ok(());
            };
            freeze(ctx, stage, child, composed).await?
        }
    };
    if let Some(source) = &note.source {
        // Written after the note is frozen, and again on every retry, as the
        // file may be gone since: a failed write keeps the child pending.
        let original = QueueItem {
            brief: source.clone(),
            ..item.clone()
        };
        let whole = whole_request_at(ctx, stage, &original, &workspace).await?;
        assert!(note.note.contains(&whole), "the note names its file");
    } else if note.plain {
        plain::check_pointer(ctx, child, stage, (&item, &workspace), &note.note).await?;
    }
    send(ctx, child, (&item, stage), &keyed, &note.note).await
}

/// The stage run whose keys `child`'s note goes under: the earliest stage run
/// of `stage`'s lead that froze or delivered one for it, else `stage` itself.
/// A lead resumed warm runs under a new stage run and keeps its first note.
fn note_stage(
    store: &Store,
    stage: &StageRun,
    child: &AetherAgentId,
) -> Result<StageRunId, ArchonError> {
    let lead = stage.aether_agent.as_ref().expect("a running stage's lead");
    // Strict: a stage run left unreadable may hold the key, so the child waits.
    let mut same_lead: Vec<StageRun> = store.stage_runs_strict(&stage.run)?;
    same_lead.retain(|other| other.aether_agent.as_ref() == Some(lead));
    assert!(
        same_lead.iter().any(|other| other.id == stage.id),
        "the stage is one of its lead's"
    );
    same_lead.sort_by(|a, b| (a.started_at, &a.id).cmp(&(b.started_at, &b.id)));
    for earlier in same_lead {
        let noted = note_store_key(&stage.run, &earlier.id, child);
        let delivered = delivered_key(&stage.run, &earlier.id, child);
        if store.kv_get(&noted)?.is_some() || store.kv_get(&delivered)?.is_some() {
            return Ok(earlier.id);
        }
    }
    Ok(stage.id.clone())
}

/// Freeze `composed` for `child` unless an earlier or concurrent attempt,
/// under this or an earlier stage run of its lead, froze its own, which wins;
/// the stage run its keys name and the note to send either way.
async fn freeze(
    ctx: &DaemonContext,
    stage: &StageRun,
    child: &AetherAgentId,
    composed: FrozenNote,
) -> Result<(StageRunId, FrozenNote), ArchonError> {
    assert!(!composed.note.trim().is_empty(), "a note says something");
    let mut store = ctx.store.lock().await;
    let keyed = note_stage(&store, stage, child)?;
    let key = note_store_key(&stage.run, &keyed, child);
    if let Some(first) = store.kv_get(&key)? {
        return Ok((keyed, thaw(&key, &first)?));
    }
    store.kv_set(&key, &serde_json::to_string(&composed)?)?;
    assert!(store.kv_get(&key)?.is_some(), "frozen before it is sent");
    Ok((keyed, composed))
}

/// The note frozen under `key`. A plain note, as a build of this change before
/// the request was frozen with it wrote, points at no file to write again.
fn thaw(key: &str, raw: &str) -> Result<FrozenNote, ArchonError> {
    if !raw.starts_with('{') && !raw.trim().is_empty() {
        return Ok(FrozenNote {
            note: raw.to_owned(),
            source: None,
            plain: true,
        });
    }
    let note: FrozenNote =
        serde_json::from_str(raw).map_err(|e| ArchonError::Corrupt(format!("kv {key}: {e}")))?;
    if note.note.trim().is_empty() || note.source.as_ref().is_some_and(|s| s.trim().is_empty()) {
        return Err(ArchonError::Corrupt(format!("kv {key}: an empty note")));
    }
    Ok(note)
}

/// The note `child` of running `stage` is owed, or `None` when it needs none:
/// an empty request, a child gone, or one whose lead's preamble it carries.
async fn compose(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    stage: &StageRun,
    (item, workspace): (&QueueItem, &Path),
) -> Result<Option<FrozenNote>, ArchonError> {
    if item.brief.trim().is_empty() {
        return Ok(None);
    }
    let preamble = carries_preamble(ctx, stage, item).await?;
    let Some((role, instructions)) = child_role(ctx, child).await? else {
        tracing::info!(%child, "child ended before its request could be sent");
        return Ok(None);
    };
    let order = if role.eq_ignore_ascii_case(REVIEWER_ROLE) {
        let store = ctx.store.lock().await;
        Some(review::reviewer_order(&store, stage)?.for_instructions(&instructions))
    } else {
        None
    };
    let id = item.id.as_str();
    let (note, source) = match (preamble, order) {
        (true, None) => return Ok(None),
        (true, Some(order)) => (child_brief::reviewer_order_note(id, order), None),
        (false, order) => {
            // Only named here: the file is written once the note is frozen.
            let whole = request_pointer(workspace, item);
            let note = child_brief::child_brief_note(id, &item.brief, order, &whole);
            (note, (!whole.is_empty()).then(|| item.brief.clone()))
        }
    };
    assert!(note.contains(id), "the note names its item");
    assert!(
        order.is_none_or(|order| note.contains(&order.text())),
        "a reviewer's note states its order"
    );
    assert_eq!(
        source.is_some(),
        child_brief::pointer(&note).is_some(),
        "the request is kept exactly when the note points at its file"
    );
    Ok(Some(FrozenNote {
        note,
        source,
        plain: false,
    }))
}

/// Whether a child of `stage`'s lead is known to start with `item`'s request
/// as its lead's preamble: one carrying the current request, marked on the
/// connection Archon still holds, to an Aether with the feature. Anything else,
/// such as a child seen after any reconnect or restart, gets the note.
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
    let current = current_connection(ctx)?;
    Ok(marked_on.is_some() && marked_on == current)
}

/// Send `child` `note`, its frozen note, under the one key every attempt for
/// it has used, earlier builds' included, so Aether takes a retry for the
/// first: that of `keyed`, the stage run that froze it.
async fn send(
    ctx: &DaemonContext,
    child: &AetherAgentId,
    (item, stage): (&QueueItem, &StageRun),
    keyed: &StageRunId,
    note: &str,
) -> Result<(), ArchonError> {
    assert!(!note.trim().is_empty(), "a note says something");
    let key = note_key(keyed, child);
    match ctx.backend.send_note(child, note, &key).await {
        Ok(()) => {
            let now = archon_core::now().to_string();
            let delivered = delivered_key(&stage.run, keyed, child);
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

/// How many hex digits a [`digest`] has.
const DIGEST_HEX: usize = 16;

/// The first 16 hex digits of `text`'s SHA-256, enough to tell apart every
/// version of one item's request or note.
pub(in crate::executor) fn digest(text: &str) -> String {
    let hex: String = Sha256::digest(text.as_bytes())
        .iter()
        .take(DIGEST_HEX / 2)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(hex.len(), DIGEST_HEX, "eight bytes, two digits each");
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
    let named = digest(&item.brief);
    let name = request_file_name(&item.id, &named);
    review::write_report(workspace, &name, &item.brief)?;
    let path = request_path(workspace, &item.id, &named);
    Ok(child_brief::one_line(&path.display().to_string()))
}

/// What a note cut from `item`'s request names as its whole request's file,
/// on one line, without writing it; empty when the note is not cut.
fn request_pointer(workspace: &Path, item: &QueueItem) -> String {
    if !child_brief::is_cut(&item.brief) {
        return String::new();
    }
    let path = request_path(workspace, &item.id, &digest(&item.brief));
    let pointer = child_brief::one_line(&path.display().to_string());
    assert!(!pointer.contains('\n'), "a pointer is one line");
    pointer
}

/// The report file name of `item`'s whole request whose [`digest`] is `named`.
fn request_file_name(item: &QueueItemId, named: &str) -> String {
    assert_eq!(named.len(), DIGEST_HEX, "a request's digest names it");
    format!("request-{item}-{named}.txt")
}

/// Where `workspace`'s reports hold `item`'s whole request whose [`digest`]
/// is `named`.
fn request_path(workspace: &Path, item: &QueueItemId, named: &str) -> PathBuf {
    let name = request_file_name(item, named);
    let path = workspace.join(".archon/reports").join(name);
    assert!(path.is_absolute(), "a child in any workspace can read it");
    path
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

/// Record `text` on `stage` for `get_stage`, owed to its lead, then tell the
/// lead as an Archon note; the operator is told instead when the lead refuses
/// it. Owed before the lead is asked, so every pass retries it until settled.
async fn warn(
    ctx: &DaemonContext,
    (item, stage): (&QueueItem, &StageRun),
    purpose: &str,
    text: &str,
) -> Result<(), ArchonError> {
    assert!(stage.aether_agent.is_some(), "a running stage's lead");
    assert!(!text.trim().is_empty(), "a warning says what went wrong");
    stage_note::warn_owed(&mut *ctx.store.lock().await, &stage.id, purpose, text)?;
    deliver_warning(ctx, (&item.id, stage), purpose, text).await
}

/// Deliver `stage`'s owed warning `text` about `purpose`: to its lead, else,
/// once the lead refuses it, to the operator; settled only once delivered.
async fn deliver_warning(
    ctx: &DaemonContext,
    (item, stage): (&QueueItemId, &StageRun),
    purpose: &str,
    text: &str,
) -> Result<(), ArchonError> {
    let Some(lead) = stage.aether_agent.as_ref() else {
        return Err(ArchonError::Corrupt(format!(
            "stage run {} owes a warning but has no lead",
            stage.id
        )));
    };
    let key = format!(
        "child-brief-warning:{}:{purpose}:{}",
        stage.id,
        digest(text)
    );
    let refusal = match ctx.backend.send_note(lead, text, &key).await {
        Ok(()) => {
            let mut store = ctx.store.lock().await;
            return stage_note::settle_warning(&mut store, &stage.id, (purpose, text), false);
        }
        Err(error) if resume::unanswered(&error) || error.is_store() => return Err(error),
        Err(refusal) => refusal,
    };
    tracing::warn!(%lead, %refusal, "the lead's request warning was refused");
    if !stage_note::is_told(&*ctx.store.lock().await, &stage.id, (purpose, text))? {
        let notice = format!("{text} The stage's lead {lead} refused this warning ({refusal}).");
        let (item, run) = (Some(item.clone()), Some(stage.run.clone()));
        feed::notify(ctx, NotificationKind::Decision, notice, item, run).await?;
    }
    // After the notice: a failure between the two posts it again, never loses it.
    let mut store = ctx.store.lock().await;
    stage_note::settle_warning(&mut store, &stage.id, (purpose, text), true)
}

/// Deliver every warning still owed, as each dispatch pass does, so one an
/// earlier pass or archond left undelivered reaches the lead or the operator.
/// One that fails stays owed; the first such error is returned after the rest.
async fn deliver_owed_warnings(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let (legacy, owed) = {
        let mut store = ctx.store.lock().await;
        let replayed = stage_note::replay_legacy_warnings(&mut store)?;
        if replayed > 0 {
            tracing::info!(
                replayed,
                "lead warnings an earlier build recorded are due again"
            );
        }
        (
            stage_note::legacy_notices(&store)?,
            stage_note::owed_warnings(&store)?,
        )
    };
    let mut first_error = None;
    for (stage, purpose, notice) in legacy {
        let Some((stage, item)) = stage_and_item(ctx, &stage).await? else {
            continue;
        };
        tracing::info!(stage = %stage.id, %purpose, "posting an operator notice an earlier build owed");
        let outcome = post_legacy_notice(ctx, (&item, &stage), &purpose, notice).await;
        keep_first_error(&mut first_error, outcome)?;
    }
    for (stage, purpose, text) in owed {
        let Some((stage, item)) = stage_and_item(ctx, &stage).await? else {
            continue;
        };
        tracing::info!(stage = %stage.id, %purpose, "delivering an owed stage warning");
        let outcome = deliver_warning(ctx, (&item, &stage), &purpose, &text).await;
        keep_first_error(&mut first_error, outcome)?;
    }
    first_error.map_or(Ok(()), Err)
}

/// Stage run `stage` and its item, or `None` once it was pruned with its run,
/// when `stage_note::prune_orphans` drops its records.
async fn stage_and_item(
    ctx: &DaemonContext,
    stage: &StageRunId,
) -> Result<Option<(StageRun, QueueItemId)>, ArchonError> {
    let store = ctx.store.lock().await;
    let stage = match store.stage_run(stage) {
        Ok(stage) => stage,
        Err(ArchonError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let item = store.run(&stage.run)?.item;
    Ok(Some((stage, item)))
}

/// Keep `outcome`'s error in `first` unless one is kept; a store error, which
/// later deliveries would meet too, is returned at once.
fn keep_first_error(
    first: &mut Option<ArchonError>,
    outcome: Result<(), ArchonError>,
) -> Result<(), ArchonError> {
    match outcome {
        Err(error) if error.is_store() => Err(error),
        Err(error) => {
            first.get_or_insert(error);
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

/// Post `notice`, owed to the operator by an earlier build once `stage`'s lead
/// refused its warning about `purpose`, then settle it; never to the lead.
async fn post_legacy_notice(
    ctx: &DaemonContext,
    (item, stage): (&QueueItemId, &StageRun),
    purpose: &str,
    notice: String,
) -> Result<(), ArchonError> {
    assert!(!notice.trim().is_empty(), "a notice says something");
    let told = (purpose, notice.as_str());
    if !stage_note::is_told(&*ctx.store.lock().await, &stage.id, told)? {
        let (item, run) = (Some(item.clone()), Some(stage.run.clone()));
        feed::notify(ctx, NotificationKind::Decision, notice.clone(), item, run).await?;
    }
    stage_note::settle_legacy_notice(&mut *ctx.store.lock().await, &stage.id, told)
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
        let sent_on = connection_identity(1);
        store
            .kv_set(&sent_on_key(&stage.run, &stage.id), &sent_on)
            .unwrap();
        for _ in 0..2 {
            mark_preamble(&mut store, &stage, &lead, Some(&sent_on)).expect("a replay marks again");
        }
        // A replay bound on a later connection leaves the first mark alone.
        let later = connection_identity(2);
        mark_preamble(&mut store, &stage, &lead, Some(&later)).expect("no error");
        let marked = store.kv_get(&preamble_key(&stage.run, &lead)).unwrap();
        assert_eq!(marked.as_deref(), Some("Fix the parser."));
        let process = store.kv_get(&preamble_aether_key(&stage.run, &lead));
        assert_eq!(
            process.unwrap(),
            Some(sent_on),
            "the connection it went out on"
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
        let sent_on = connection_identity(1);
        store
            .kv_set(&sent_on_key(&stage.run, &stage.id), &sent_on)
            .unwrap();
        mark_preamble(&mut store, &stage, &lead, Some(&sent_on))
            .expect("no error to strand the stage");
        let marked = store.kv_get(&preamble_key(&stage.run, &lead)).unwrap();
        assert_eq!(marked, None, "unmarked: deliver sends the full note");
    }

    #[test]
    fn a_lead_bound_on_another_connection_than_its_create_leaves_children_the_note() {
        let mut store = Store::open_in_memory().unwrap();
        let lead = AetherAgentId::parse(&format!("agt_{:026}", 9)).unwrap();
        let stage = stage(&lead);
        store
            .kv_set(&frozen_key(&stage.run, &stage.id), "Fix the parser.")
            .unwrap();
        let sent_on = sent_on_key(&stage.run, &stage.id);
        // A create no record says went out, then one recovered after a reconnect.
        mark_preamble(&mut store, &stage, &lead, Some(&connection_identity(3))).unwrap();
        store.kv_set(&sent_on, &connection_identity(1)).unwrap();
        for current in [None, Some(connection_identity(3))] {
            mark_preamble(&mut store, &stage, &lead, current.as_deref())
                .expect("no error to strand the stage");
        }
        let marked = store.kv_get(&preamble_key(&stage.run, &lead)).unwrap();
        assert_eq!(marked, None, "unmarked: deliver sends the full note");
    }

    #[test]
    fn a_connection_is_named_apart_from_every_other() {
        let (first, again) = (connection_identity(1), connection_identity(1));
        assert_eq!(first, again, "one connection, one name");
        assert_ne!(first, connection_identity(2), "a reconnect is another");
        // Another archond, even on the same Aether, names its connection 1 apart.
        let incarnation = first.strip_suffix(":1").expect("its generation last");
        assert_eq!(ulid::Ulid::from_string(incarnation).map(|_| ()), Ok(()));
    }

    #[test]
    fn a_plain_note_an_earlier_build_froze_thaws_without_a_source() {
        let thawed = thaw("k", "Read the request.").expect("a plain note");
        assert_eq!(
            (thawed.note.as_str(), thawed.source, thawed.plain),
            ("Read the request.", None, true)
        );
        let frozen = thaw("k", r#"{"note":"n","source":"s"}"#).unwrap();
        assert_eq!((frozen.source.as_deref(), frozen.plain), (Some("s"), false));
        // A note this build froze says itself whether it points at a file.
        let whole = thaw("k", r#"{"note":"n","source":null}"#).unwrap();
        assert_eq!((whole.source, whole.plain), (None, false));
        assert!(matches!(thaw("k", " "), Err(ArchonError::Corrupt(_))));
    }
}
