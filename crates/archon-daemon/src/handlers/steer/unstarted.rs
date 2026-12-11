//! A steer that also changes an item's accepted risk (`autonomy.escalate`).
//! That change lands only before the build starts, so the steer and the
//! update are checked against the item and stored in one hold of the run
//! table: a build the dispatcher started meanwhile gets neither.

use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::protocol::{ItemPatch, Reply};
use archon_core::steer::{Steer, SteeredBy};

use super::super::items;
use super::super::risk_accept::{self, RiskChange};
use crate::context::DaemonContext;
use crate::executor::steer::{Asked, Erased, Sources};
use crate::resolve::RepoEnv;

/// Steer item `id` as it waits and store `patch`, whose escalate change
/// `risk` needs its build unstarted, both under one hold of the run table.
pub(super) async fn steer_then_update(
    ctx: &DaemonContext,
    (by, id): (SteeredBy, &QueueItemId),
    mut steer: Steer,
    patch: ItemPatch,
    risk: &RiskChange,
) -> Result<Reply, ArchonError> {
    assert_ne!(
        *risk,
        RiskChange::Keep,
        "only a risk change needs it unstarted"
    );
    assert!(
        patch.autonomy.is_some(),
        "the update carries the escalate knob"
    );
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
        // The dispatcher starts nothing while the table is held: checked on
        // the item as read here, the change cannot be refused once stored.
        let loaded = ctx.store.lock().await.item(id)?;
        risk_accept::check_unstarted(&loaded, risk)?;
        let steered = super::steer_loaded(ctx, &asked, &loaded).await?;
        let storing: Erased<'_, _> =
            Box::pin(items::update_held(ctx, &mut table, id, (patch, by.into())));
        (steered, storing.await?)
    };
    assert_eq!(&steered.id, id, "the item that was steered");
    ctx.dispatch.notify_one();
    let steered = items::item_reply(ctx, steered, steer.budget_usd.is_some()).await;
    let revised = items::finish_update(ctx, id, stored).await;
    Ok(super::budgets_off_of(steered, revised))
}
