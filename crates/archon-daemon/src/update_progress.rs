//! Publish update checkpoints even when archond was down while they were written.

use std::sync::Arc;
use std::time::Duration;

use archon_core::error::ArchonError;
use archon_core::notify::FeedEntry;
use archon_core::update_progress::{self, Snapshot};
use serde::{Deserialize, Serialize};

use crate::context::DaemonContext;
use crate::feed;

const CURSOR_KEY: &str = "update_feed_cursor";
const POLL: Duration = Duration::from_secs(1);

#[derive(Debug, Deserialize, Serialize)]
struct Cursor {
    id: String,
    published: usize,
}

pub(crate) async fn run(ctx: Arc<DaemonContext>) -> Result<(), ArchonError> {
    let saved = ctx.store.lock().await.kv_get(CURSOR_KEY)?;
    let mut cursor: Option<Cursor> = saved.as_deref().map(serde_json::from_str).transpose()?;
    let mut poll = tokio::time::interval(POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        poll.tick().await;
        let snapshot = update_progress::read(&ctx.paths.data_dir)
            .map_err(|error| ArchonError::io("reading update progress for the feed", error))?;
        if let Some(snapshot) = snapshot {
            publish(&ctx, snapshot, &mut cursor).await?;
        }
    }
}

async fn publish(
    ctx: &DaemonContext,
    snapshot: Snapshot,
    cursor: &mut Option<Cursor>,
) -> Result<(), ArchonError> {
    let published = cursor
        .as_ref()
        .filter(|cursor| cursor.id == snapshot.id)
        .map_or(0, |cursor| cursor.published);
    if published > snapshot.lines.len() {
        return Err(ArchonError::Invalid(
            "the active update's feed went backwards".into(),
        ));
    }
    for (index, text) in snapshot.lines.into_iter().enumerate().skip(published) {
        let next = Cursor {
            id: snapshot.id.clone(),
            published: index + 1,
        };
        let value = serde_json::to_string(&next)?;
        let entry = FeedEntry::System {
            text,
            command_id: None,
            command_result: None,
        };
        let item = ctx.store.lock().await.append_feed_with_kv(
            entry,
            archon_core::now(),
            &[(CURSOR_KEY, &value)],
        )?;
        *cursor = Some(next);
        feed::publish(ctx, vec![item]);
    }
    Ok(())
}
