//! The item's review budget under the roles strategy: the heads its reviews
//! read and the reviewers its leads delegated, kept in the store per item so
//! stage retries, new runs, replacement reviewers and restarts all share it.

use std::collections::BTreeSet;

use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_pipeline::contract::REVIEW_ROUND_CAP;
use archon_pipeline::review::roles::MAX_ROLES;
use archon_queue::Store;
use serde::{Deserialize, Serialize};

/// Reviewer agents an item may spend: three roles for each reviewed head,
/// and one more round of replacements for infrastructure losses.
pub(super) const SPAWN_CAP: usize = MAX_ROLES * (REVIEW_ROUND_CAP + 1);

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Budget {
    /// Full commit ids a readable review read, over every run of the item.
    #[serde(default)]
    pub heads: BTreeSet<String>,
    /// Reviewer agents delegated, over every run of the item.
    #[serde(default)]
    pub spawns: BTreeSet<String>,
}

impl Budget {
    /// Whether no head beyond those reviewed may be reviewed.
    pub fn heads_spent(&self) -> bool {
        self.heads.len() >= REVIEW_ROUND_CAP
    }

    /// Whether no further reviewer may be delegated.
    pub fn spent(&self) -> bool {
        self.heads_spent() || self.spawns.len() >= SPAWN_CAP
    }

    /// Why the budget is spent, for the lead and the draft.
    pub fn why_spent(&self) -> String {
        assert!(self.spent(), "only a spent budget is explained");
        format!(
            "The item's review budget is spent ({} reviewed heads, {} reviewers, across its \
             attempts and runs)",
            self.heads.len(),
            self.spawns.len()
        )
    }
}

fn key(item: &QueueItemId) -> String {
    format!("review_budget:{item}")
}

pub(super) fn load(store: &Store, item: &QueueItemId) -> Result<Budget, ArchonError> {
    let key = key(item);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(Budget::default());
    };
    serde_json::from_str(&raw).map_err(|error| ArchonError::Corrupt(format!("kv {key}: {error}")))
}

/// Add `heads` and `spawn` to `item`'s budget and return it. Holding the
/// store for the whole read-modify-write keeps concurrent stages from losing one.
pub(super) fn record(
    store: &mut Store,
    item: &QueueItemId,
    heads: impl IntoIterator<Item = String>,
    spawn: Option<&str>,
) -> Result<Budget, ArchonError> {
    let mut budget = load(store, item)?;
    let before = budget.clone();
    budget.heads.extend(heads);
    budget.spawns.extend(spawn.map(str::to_owned));
    assert!(
        budget.heads.iter().all(|head| !head.is_empty()),
        "heads are commit ids"
    );
    assert!(
        budget.heads.len() >= before.heads.len(),
        "a budget only grows"
    );
    if budget != before {
        store.kv_set(&key(item), &serde_json::to_string(&budget)?)?;
    }
    Ok(budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

    #[test]
    fn the_budget_survives_retries_new_runs_and_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archon.db");
        let item = QueueItemId::new();
        let other = QueueItemId::new();
        {
            let mut store = Store::open(&path).unwrap();
            // The first attempt reviews A and B with two reviewers.
            record(&mut store, &item, [A.to_owned()], Some("agt_1")).unwrap();
            let after = record(&mut store, &item, [A.into(), B.into()], Some("agt_2")).unwrap();
            assert_eq!((after.heads.len(), after.spawns.len()), (2, 2));
            assert!(!after.spent());
        }
        // A restarted daemon, a retried stage or a new run reads the same budget.
        let mut store = Store::open(&path).unwrap();
        let resumed = load(&store, &item).unwrap();
        assert_eq!(resumed.heads.len(), 2, "a restart keeps what was spent");
        assert!(
            load(&store, &other).unwrap().heads.is_empty(),
            "budgets are per item"
        );
        let replayed = record(&mut store, &item, [B.to_owned()], Some("agt_2")).unwrap();
        assert_eq!(
            replayed, resumed,
            "re-recording the same reads spends nothing"
        );
        let spent = record(&mut store, &item, [C.to_owned()], Some("agt_9")).unwrap();
        assert!(spent.heads_spent() && spent.spent());
        assert!(spent.why_spent().contains("3 reviewed heads"));
    }

    #[test]
    fn replacement_reviewers_draw_on_the_same_budget() {
        let mut store = Store::open_in_memory().unwrap();
        let item = QueueItemId::new();
        for n in 0..SPAWN_CAP - 1 {
            let budget = record(&mut store, &item, [], Some(&format!("agt_{n}"))).unwrap();
            assert!(!budget.spent(), "{n}");
        }
        let last = record(&mut store, &item, [A.to_owned()], Some("agt_last")).unwrap();
        assert!(last.spent() && !last.heads_spent());
        let raw = store.kv_get(&key(&item)).unwrap().unwrap();
        store.kv_set(&key(&item), &raw.replace('{', "[")).unwrap();
        assert!(matches!(load(&store, &item), Err(ArchonError::Corrupt(_))));
    }
}
