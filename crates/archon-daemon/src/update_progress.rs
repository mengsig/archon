//! Publish update checkpoints even when archond was down while they were written.

use std::sync::Arc;
use std::time::Duration;

use archon_core::error::ArchonError;
use archon_core::notify::{FeedEntry, FeedItem};
use archon_core::update_progress::{self, Snapshot};
use archon_queue::store::Store;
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
    let mut cursor = {
        let store = ctx.store.lock().await;
        read_cursor(&store)?
    };
    let mut poll = tokio::time::interval(POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        poll.tick().await;
        let snapshot = update_progress::read(&ctx.paths.data_dir)
            .map_err(|error| ArchonError::io("reading update progress for the feed", error))?;
        if let Some(snapshot) = snapshot {
            if cursor.as_ref().is_some_and(|cursor| {
                cursor.id == snapshot.id && cursor.published == snapshot.lines.len()
            }) {
                continue;
            }
            let mut store = ctx.store.lock().await;
            publish(&mut store, snapshot, &mut cursor, |item| {
                feed::publish(&ctx, vec![item])
            })?;
        }
    }
}

fn read_cursor(store: &Store) -> Result<Option<Cursor>, ArchonError> {
    let saved = store.kv_get(CURSOR_KEY)?;
    Ok(saved.as_deref().map(serde_json::from_str).transpose()?)
}

fn publish(
    store: &mut Store,
    snapshot: Snapshot,
    cursor: &mut Option<Cursor>,
    mut emit: impl FnMut(FeedItem),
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
        let item = store.append_feed_with_kv(entry, archon_core::now(), &[(CURSOR_KEY, &value)])?;
        *cursor = Some(next);
        emit(item);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restarted_publisher_replays_only_the_steps_written_during_downtime() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snapshot = Snapshot::new();
        snapshot.lines.push("Stopping archond".into());
        let mut emitted = Vec::new();
        publish(&mut store, snapshot.clone(), &mut None, |item| {
            emitted.push(item.seq)
        })
        .unwrap();
        assert_eq!(emitted, [1, 2]);

        snapshot.lines.push("Starting Archon's aetherd".into());
        snapshot.lines.push("Starting archond".into());
        let mut cursor = read_cursor(&store).unwrap();
        publish(&mut store, snapshot.clone(), &mut cursor, |item| {
            emitted.push(item.seq)
        })
        .unwrap();
        publish(&mut store, snapshot.clone(), &mut cursor, |_| {
            panic!("duplicate feed item")
        })
        .unwrap();
        assert_eq!(emitted, [1, 2, 3, 4]);
        let stored = read_cursor(&store).unwrap().unwrap();
        assert_eq!(stored.id, snapshot.id);
        assert_eq!(stored.published, snapshot.lines.len());
        let recorded = store
            .feed_after(0, 10)
            .unwrap()
            .into_iter()
            .map(|item| match item.entry {
                FeedEntry::System { text, .. } => text,
                other => panic!("unexpected feed entry {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(recorded, snapshot.lines);
    }
}
