//! A steer that also sets an item's accepted risk (`autonomy.escalate`).
//! That change lands only before the build starts, so the whole update is
//! checked on the item as the steer would leave it, read under the run
//! table, before the steer is stored in the same hold: a refused update
//! leaves nothing of the steer.

use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::protocol::{ItemPatch, Reply};
use archon_core::queue::QueueState;
use archon_core::steer::{Steer, SteeredBy};

use super::super::items;
use super::super::revise::{self, Ceiling};
use crate::context::DaemonContext;
use crate::executor::steer::{Asked, Erased, Sources};
use crate::resolve::RepoEnv;

/// Steer item `id` as it waits and store `patch`, which sets its escalate
/// knob, both under one hold of the run table. `None` when the item is
/// running by then and its accepted risk stays as it is, so the caller
/// steers its live run instead.
pub(super) async fn steer_then_update(
    ctx: &DaemonContext,
    (by, id): (SteeredBy, &QueueItemId),
    steer: &Steer,
    patch: ItemPatch,
) -> Result<Option<Reply>, ArchonError> {
    let knobs = patch
        .autonomy
        .expect("the update carries the escalate knob");
    assert!(knobs.escalate.is_some(), "only an escalate change is held");
    let mut steer = steer.clone();
    let catalog = super::steer_catalog(ctx, &mut steer).await?;
    let item = ctx.store.lock().await.item(id)?;
    let env = RepoEnv::load(ctx, item.repo.as_ref()).await?;
    let sources = Sources::read(&env, &item, &steer)?;
    let asked = Asked {
        by,
        env: &env,
        sources: &sources,
        steer: &steer,
        plan: None,
        catalog: catalog.as_ref(),
    };
    let (steered, stored) = {
        let mut table = ctx.runs.lock().await;
        // The dispatcher starts nothing while the table is held, so what is
        // checked here, on the item as read here, still holds once stored.
        let loaded = ctx.store.lock().await.item(id)?;
        if matches!(loaded.state, QueueState::Running { .. }) {
            // A running build's accepted risk stays as it is while it runs;
            // its knobs are checked on its run before its live steer.
            super::check_risk_first(ctx, &loaded, &knobs, by).await?;
            revise::prepare(ctx, &loaded, &knobs, Ceiling::Enforced).await?;
            return Ok(None);
        }
        // The update is checked on the item as the steer leaves it, so its
        // knobs are read on the retuned plan the steer stores.
        let changed = super::changed_loaded(ctx, &asked, &loaded).await?;
        let prepared = items::prepare_held(ctx, &changed.item, (patch, by.into())).await?;
        let steered = super::store_steer(ctx, &asked, &loaded, changed).await?;
        let storing: Erased<'_, _> = Box::pin(items::store_prepared(ctx, &mut table, id, prepared));
        (steered, storing.await)
    };
    assert_eq!(&steered.id, id, "the item that was steered");
    // The steer is stored whether or not the update was.
    ctx.dispatch.notify_one();
    let stored = stored?;
    let steered = items::item_reply(ctx, steered, steer.budget_usd.is_some()).await;
    let revised = items::finish_update(ctx, id, stored).await;
    Ok(Some(super::budgets_off_of(steered, revised)))
}
