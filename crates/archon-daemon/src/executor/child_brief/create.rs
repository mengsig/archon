//! A lead's create carrying its frozen preamble, about to go out to an Aether
//! that lacks `child_preamble`. That Aether would drop the preamble, and a
//! create changed to fit it either conflicts with the original under its key
//! or lands beside it. So a lead the original create left is recovered with
//! its frozen request; a create without the preamble goes out only when the
//! original provably never did; and otherwise the stage waits, warned. A
//! create that may have gone out lean is held alike while Aether lacks lean,
//! the one sent without its preamble too: it is only ever replayed unchanged.

use archon_core::config::HostContext;
use archon_core::error::ArchonError;
use archon_core::ports::SpawnedAgent;
use archon_core::run::{StageRun, StageState};

use super::{frozen_key, record_sent_on, stripped_key, unsent_key};
use crate::context::DaemonContext;
use crate::executor::spawn::{self, ParentBinding, StoredSpawn};
use crate::executor::stage_note;

/// Settle stage `stage`'s create before it goes out on Aether connection
/// `connection`, which gives it host context `effective`: `Some` lead the
/// frozen create left, or `None` with `spawn` as it may be sent. A create that
/// carries or dropped its frozen preamble is never sent changed once it may
/// have reached Aether; any other create is left to the caller.
pub(in crate::executor) async fn settle_frozen(
    ctx: &DaemonContext,
    stage: &StageRun,
    spawn: &mut StoredSpawn,
    (connection, effective): (u64, HostContext),
) -> Result<Option<SpawnedAgent>, ArchonError> {
    if spawn.request.child_preamble.is_some() {
        return settle_preamble(ctx, stage, spawn, (connection, effective)).await;
    }
    let stripped = stripped_key(&stage.run, &stage.id);
    if ctx.store.lock().await.kv_get(&stripped)?.is_none() {
        return Ok(None);
    }
    settle_stripped(ctx, stage, spawn, effective).await
}

/// Settle the create a downgrade saved without its preamble, which may have
/// gone out: sent again only as saved, else recovered from the lead it left
/// with the host context it was saved with, else held until either can be.
async fn settle_stripped(
    ctx: &DaemonContext,
    stage: &StageRun,
    spawn: &StoredSpawn,
    effective: HostContext,
) -> Result<Option<SpawnedAgent>, ArchonError> {
    assert!(
        spawn.request.child_preamble.is_none(),
        "its preamble was dropped"
    );
    assert_eq!(
        spawn.parent,
        ParentBinding::Bound,
        "bound before it is sent"
    );
    if effective == spawn.request.host_context {
        return Ok(None);
    }
    if let Some(landed) = ctx.backend.find_spawn(&spawn.request).await? {
        tracing::info!(stage = %stage.id, agent = %landed.agent, "the lead's create without its preamble landed; recovered");
        return Ok(Some(landed));
    }
    hold(ctx, stage).await
}

/// Settle stage `stage`'s create carrying its frozen preamble: see
/// [`settle_frozen`].
async fn settle_preamble(
    ctx: &DaemonContext,
    stage: &StageRun,
    spawn: &mut StoredSpawn,
    (connection, effective): (u64, HostContext),
) -> Result<Option<SpawnedAgent>, ArchonError> {
    assert!(
        spawn.request.child_preamble.is_some(),
        "only a create with a preamble"
    );
    assert_eq!(
        spawn.parent,
        ParentBinding::Bound,
        "bound before it is sent"
    );
    let unsent = unsent_key(&stage.run, &stage.id);
    let client = ctx.aether.client_on(connection)?;
    let never_sent = ctx.store.lock().await.kv_get(&unsent)?.is_some();
    let replayable = never_sent || effective == spawn.request.host_context;
    if client.welcome().supports_child_preamble() && replayable {
        let mut store = ctx.store.lock().await;
        if never_sent && effective != spawn.request.host_context {
            // Saved while still unsent: once sent, only the saved create is replayed.
            spawn.request.host_context = effective;
            spawn::save_spawn(&mut store, &stage.id, spawn)?;
        }
        // From here on the create may reach Aether, on this connection first.
        record_sent_on(&mut store, stage, connection)?;
        assert_eq!(spawn.request.host_context, effective, "sent as saved");
        return Ok(None);
    }
    if never_sent {
        downgrade(ctx, stage, spawn, effective).await?;
        return Ok(None);
    }
    if let Some(landed) = ctx.backend.find_spawn(&spawn.request).await? {
        tracing::info!(stage = %stage.id, agent = %landed.agent, "the lead's create with its preamble landed; recovered");
        return Ok(Some(landed));
    }
    hold(ctx, stage).await
}

/// Drop the preamble from a create Aether never saw, so it goes out under its
/// key, with host context `effective`, on an Aether without the feature; each
/// child then gets a note instead. Both are saved before the unsent mark goes.
async fn downgrade(
    ctx: &DaemonContext,
    stage: &StageRun,
    spawn: &mut StoredSpawn,
    effective: HostContext,
) -> Result<(), ArchonError> {
    assert_eq!(
        stage.state,
        StageState::Spawning,
        "only a create downgrades"
    );
    assert!(
        spawn.request.child_preamble.is_some(),
        "only a preamble drops"
    );
    spawn.request.child_preamble = None;
    spawn.request.host_context = effective;
    let (request, saved) = spawn::spawn_entry(&stage.id, spawn)?;
    let stripped = stripped_key(&stage.run, &stage.id);
    let now = archon_core::now().to_string();
    // No lead carries the frozen request, so none is marked with it.
    let (frozen, unsent) = (
        frozen_key(&stage.run, &stage.id),
        unsent_key(&stage.run, &stage.id),
    );
    let mut store = ctx.store.lock().await;
    store.kv_update(
        &[(&request, &saved), (&stripped, &now)],
        &[&frozen, &unsent],
    )?;
    let text = "Aether lacks child_preamble, so this stage's lead was created without the \
                item's request as its children's preamble; Archon sends each child the request \
                as a note instead.";
    stage_note::warn(&mut store, &stage.id, "created-without-preamble", text)?;
    tracing::warn!(stage = %stage.id, "Aether lacks child_preamble; the unsent create goes out without it");
    Ok(())
}

/// The create as saved may have reached an Aether that had what it needs and
/// may still land: no other is sent. Recorded on the stage, then
/// retried under its key.
async fn hold(ctx: &DaemonContext, stage: &StageRun) -> Result<Option<SpawnedAgent>, ArchonError> {
    assert_eq!(stage.state, StageState::Spawning, "only a create waits");
    let text = "Archon held this stage's create: Aether lacked child_preamble or the lean host \
                context it was frozen with, and the create as saved may already have reached \
                an Aether that had them. No other lead is created until that one lands or an \
                Aether with them takes the create again unchanged.";
    let first = stage_note::warn(&mut *ctx.store.lock().await, &stage.id, "create-held", text)?;
    if first {
        tracing::warn!(stage = %stage.id, "create with a preamble held: Aether lacks a feature it was frozen with");
    }
    Err(ArchonError::Unavailable(
        "Aether lacks child_preamble or lean host context, and the lead's create as saved may \
         still land; it is retried under its key"
            .into(),
    ))
}
