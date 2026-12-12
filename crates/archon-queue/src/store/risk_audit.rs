//! The Authority feed entries of `autonomy.escalate` grants, appended by the
//! same transaction as the item write that sets or clears one.

use archon_core::authority::OperatorMessage;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::notify::{FeedEntry, FeedItem};
use archon_core::queue::QueueItem;
use archon_core::risk_acceptance::RiskAcceptance;
use rusqlite::{Connection, OptionalExtension};
use serde_json::json;

use super::codec::{SqlContext, to_json, write_tx};
use super::{Store, feed, settings};

/// The kv key marking which grant of item `id` has its `escalate=off` entry.
fn marker_key(id: &QueueItemId) -> String {
    format!("risk_audit:{id}")
}

/// The kv key of the entries written for `id` and not yet published.
fn unpublished_key(id: &QueueItemId) -> String {
    format!("risk_audit_new:{id}")
}

/// Append what writing `item` changes about its grant; call before the row is
/// written, inside the writing transaction.
pub(super) fn record(conn: &Connection, item: &QueueItem) -> Result<(), ArchonError> {
    let stored: Option<Option<String>> = conn
        .query_row(
            "SELECT json_extract(data, '$.risk_acceptance') FROM items WHERE id = ?1",
            [item.id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .ctx("read an item's stored grant")?;
    let old: Option<RiskAcceptance> = stored
        .flatten()
        .map(|data| serde_json::from_str(&data))
        .transpose()
        .map_err(|error| ArchonError::Invalid(format!("stored grant of {}: {error}", item.id)))?;
    let new = item.risk_acceptance.as_deref();
    if old.as_ref() == new {
        return Ok(());
    }
    if let Some(old) = &old {
        // A grant stored without its entry gets it before it is cleared.
        record_set(conn, &item.id, old)?;
        append(conn, &item.id, clear_entry(&item.id, old))?;
    }
    if let Some(new) = new {
        record_set(conn, &item.id, new)?;
    }
    Ok(())
}

/// Append the `escalate=off` entry of `set` unless its marker says it is there.
fn record_set(
    conn: &Connection,
    id: &QueueItemId,
    set: &RiskAcceptance,
) -> Result<(), ArchonError> {
    let key = marker_key(id);
    let marker = set
        .set_at
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    if settings::kv_get(conn, &key)?.as_deref() == Some(marker.as_str()) {
        return Ok(());
    }
    append(conn, id, set_entry(id, set))?;
    settings::kv_set(conn, &key, &marker)
}

fn append(conn: &Connection, id: &QueueItemId, entry: FeedEntry) -> Result<(), ArchonError> {
    assert!(
        matches!(entry, FeedEntry::Authority { .. }),
        "an Authority entry"
    );
    let written = feed::append_in(conn, entry, archon_core::now())?;
    let key = unpublished_key(id);
    let mut items = unpublished(conn, &key)?;
    items.push(written);
    settings::kv_set(conn, &key, &to_json(&items, "unpublished risk audits")?)
}

fn unpublished(conn: &Connection, key: &str) -> Result<Vec<FeedItem>, ArchonError> {
    let Some(data) = settings::kv_get(conn, key)? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&data)
        .map_err(|error| ArchonError::Invalid(format!("unpublished risk audits {key}: {error}")))
}

/// The operator message `grant` cites, as the Authority feed shows it.
fn evidence(grant: &RiskAcceptance) -> OperatorMessage {
    OperatorMessage {
        agent: None,
        seq: grant.inbox.unwrap_or(0),
        channel: grant.channel.clone(),
        text: grant.quote.clone(),
        at: grant.said_at,
    }
}

fn set_entry(id: &QueueItemId, set: &RiskAcceptance) -> FeedEntry {
    assert!(
        !set.quote.trim().is_empty(),
        "a set cites the operator's words"
    );
    FeedEntry::Authority {
        evidence: evidence(set),
        action: "escalate=off".into(),
        result: format!("applied to {id}: {}", set.line()),
        before: json!({"item": id, "risk_acceptance": null}),
        after: json!({"item": id, "risk_acceptance": set}),
    }
}

fn clear_entry(id: &QueueItemId, cleared: &RiskAcceptance) -> FeedEntry {
    FeedEntry::Authority {
        evidence: evidence(cleared),
        action: "escalate=on".into(),
        result: format!("applied to {id}: {} cleared", cleared.line()),
        before: json!({"item": id, "risk_acceptance": cleared}),
        after: json!({"item": id, "risk_acceptance": null}),
    }
}

impl Store {
    /// Append the entry of the grant `item` holds when it has none, as a grant
    /// stored before entries were written with the item may.
    pub fn ensure_risk_audit(&mut self, item: &QueueItem) -> Result<(), ArchonError> {
        let Some(set) = item.risk_acceptance.as_deref() else {
            return Ok(());
        };
        let tx = write_tx(&mut self.conn)?;
        record_set(&tx, &item.id, set)?;
        tx.commit().ctx("commit a restored risk audit")
    }

    /// The entries written for item `id` that are still to be published.
    pub fn take_risk_audits(&mut self, id: &QueueItemId) -> Result<Vec<FeedItem>, ArchonError> {
        let key = unpublished_key(id);
        let tx = write_tx(&mut self.conn)?;
        let items = unpublished(&tx, &key)?;
        settings::kv_delete(&tx, &key)?;
        tx.commit().ctx("commit published risk audits")?;
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(store: &mut Store, grant: Option<RiskAcceptance>) -> QueueItem {
        let mut item: QueueItem = serde_json::from_value(json!({
            "id": QueueItemId::new(), "title": "t", "brief": "b", "pipeline": "direct",
            "state": {"state": "queued"}, "priority": "normal", "dependencies": [], "tags": [],
            "model_plan": {},
            "created_at": archon_core::now(), "updated_at": archon_core::now(),
        }))
        .unwrap();
        item.set_risk_acceptance(grant);
        store.insert_item(&item, None).unwrap()
    }

    fn actions(store: &Store) -> Vec<String> {
        let rows = store.feed_after(0, 100).unwrap();
        let actions = rows.into_iter().filter_map(|row| match row.entry {
            FeedEntry::Authority { action, .. } => Some(action),
            _ => None,
        });
        actions.collect()
    }

    #[test]
    fn the_item_write_appends_each_change_of_its_grant_once() {
        let mut store = Store::open_in_memory().unwrap();
        let grant = RiskAcceptance::from_cli(archon_core::now());
        let mut item = stored(&mut store, Some(grant));
        store.update_item(&item).unwrap();
        store.ensure_risk_audit(&item).unwrap();
        assert_eq!(actions(&store), ["escalate=off"]);
        item.set_risk_acceptance(None);
        store.update_item(&item).unwrap();
        assert_eq!(actions(&store), ["escalate=off", "escalate=on"]);
        assert_eq!(store.take_risk_audits(&item.id).unwrap().len(), 2);
        assert!(store.take_risk_audits(&item.id).unwrap().is_empty());
    }

    #[test]
    fn clearing_a_grant_stored_without_its_entry_writes_both() {
        let mut store = Store::open_in_memory().unwrap();
        let mut item = stored(&mut store, None);
        let grant = RiskAcceptance::from_cli(archon_core::now());
        store
            .conn
            .execute(
                "UPDATE items SET data = json_set(data, '$.risk_accepted', json('true'), \
                 '$.risk_acceptance', json(?2)) WHERE id = ?1",
                [item.id.as_str(), &serde_json::to_string(&grant).unwrap()],
            )
            .unwrap();
        item.set_risk_acceptance(None);
        store.update_item(&item).unwrap();
        assert_eq!(actions(&store), ["escalate=off", "escalate=on"]);
    }

    #[test]
    fn one_bad_id_does_not_hide_the_other_grants() {
        let mut store = Store::open_in_memory().unwrap();
        let grant = RiskAcceptance::from_cli(archon_core::now());
        let bad = stored(&mut store, Some(grant.clone()));
        let good = stored(&mut store, Some(grant));
        store
            .conn
            .execute_batch("PRAGMA foreign_keys = OFF")
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE items SET id = 'bad' WHERE id = ?1",
                [bad.id.as_str()],
            )
            .unwrap();
        let ids = store.risk_accepted_items().unwrap();
        assert!(ids[0].is_err(), "{ids:?}");
        assert_eq!(ids[1].as_ref().unwrap(), &good.id);
    }
}
