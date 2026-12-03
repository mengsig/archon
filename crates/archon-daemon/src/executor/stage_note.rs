//! A note Archon records on a stage run as it spawns, shown by `get_item`:
//! such as a lead whose planned workers the model policy left it none of.
//! Warnings Archon records on a stage run while it runs, such as a child its
//! item's request could not reach, are shown by `get_stage`.

use std::collections::BTreeMap;

use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::run::StageRun;
use archon_queue::Store;

const KEY_PREFIX: &str = "stage_note:";
const WARNING_PREFIX: &str = "stage_warning/";
/// Receipts of the operator notices sent for stage warnings, by purpose.
const TOLD_PREFIX: &str = "stage_warning_told/";
/// Operator notices owed for stage warnings, each holding its text, until told.
const OWED_PREFIX: &str = "stage_warning_owed/";

pub(crate) fn key(stage: &StageRunId) -> String {
    format!("{KEY_PREFIX}{stage}")
}

/// The note of each of `stages` that has one.
pub(crate) fn read(
    store: &Store,
    stages: &[StageRun],
) -> Result<BTreeMap<StageRunId, String>, ArchonError> {
    let mut notes = BTreeMap::new();
    for stage in stages {
        if let Some(note) = store.kv_get(&key(&stage.id))? {
            assert!(!note.is_empty(), "an empty note is never recorded");
            notes.insert(stage.id.clone(), note);
        }
    }
    assert!(notes.len() <= stages.len());
    Ok(notes)
}

fn warning_prefix(stage: &StageRunId) -> String {
    format!("{WARNING_PREFIX}{stage}/")
}

fn warning_key(stage: &StageRunId, purpose: &str) -> String {
    assert!(
        !purpose.is_empty() && !purpose.contains('/'),
        "a purpose is one key segment: {purpose:?}"
    );
    format!("{}{purpose}", warning_prefix(stage))
}

fn told_key(stage: &StageRunId, purpose: &str) -> String {
    let warning = warning_key(stage, purpose);
    let rest = warning.strip_prefix(WARNING_PREFIX).expect("a warning key");
    format!("{TOLD_PREFIX}{rest}")
}

fn owed_key(stage: &StageRunId, purpose: &str) -> String {
    let warning = warning_key(stage, purpose);
    let rest = warning.strip_prefix(WARNING_PREFIX).expect("a warning key");
    format!("{OWED_PREFIX}{rest}")
}

/// Whether the operator was told of stage run `stage`'s warning about `purpose`.
pub(crate) fn is_told(
    store: &Store,
    stage: &StageRunId,
    purpose: &str,
) -> Result<bool, ArchonError> {
    Ok(store.kv_get(&told_key(stage, purpose))?.is_some())
}

/// Record that the operator is owed `notice` of stage run `stage`'s recorded
/// warning about `purpose`, kept until [`settle_notice`] so none is lost.
pub(crate) fn owe_notice(
    store: &mut Store,
    stage: &StageRunId,
    purpose: &str,
    notice: &str,
) -> Result<(), ArchonError> {
    assert!(!notice.trim().is_empty(), "a notice says something");
    assert!(
        store.kv_get(&warning_key(stage, purpose))?.is_some(),
        "the operator is told of a recorded warning"
    );
    store.kv_set(&owed_key(stage, purpose), notice)
}

/// Every operator notice owed, as `(stage, purpose, notice)`.
pub(crate) fn owed_notices(
    store: &Store,
) -> Result<Vec<(StageRunId, String, String)>, ArchonError> {
    let mut owed = Vec::new();
    for (key, notice) in store.kv_prefix(OWED_PREFIX)? {
        let rest = key.strip_prefix(OWED_PREFIX).expect("ranged by prefix");
        let Some((stage, purpose)) = rest.split_once('/') else {
            return Err(ArchonError::Corrupt(format!("kv {key}: not stage/purpose")));
        };
        let stage =
            StageRunId::parse(stage).map_err(|e| ArchonError::Corrupt(format!("kv {key}: {e}")))?;
        assert!(!purpose.is_empty(), "a notice names its warning");
        owed.push((stage, purpose.to_owned(), notice));
    }
    Ok(owed)
}

/// Record that the operator was told of stage run `stage`'s warning about
/// `purpose`, in one write with the owed notice's removal. Idempotent: a
/// concurrent or repeated settlement of the same notice finds it settled.
pub(crate) fn settle_notice(
    store: &mut Store,
    stage: &StageRunId,
    purpose: &str,
) -> Result<(), ArchonError> {
    let (told, owed) = (told_key(stage, purpose), owed_key(stage, purpose));
    let now = archon_core::now().to_string();
    store.kv_update(&[(told.as_str(), now.as_str())], &[owed.as_str()])?;
    assert!(store.kv_get(&owed)?.is_none(), "settled");
    Ok(())
}

/// Record `text` as stage run `stage`'s warning about `purpose`, replacing an
/// earlier one about it; whether none was recorded before.
pub(crate) fn warn(
    store: &mut Store,
    stage: &StageRunId,
    purpose: &str,
    text: &str,
) -> Result<bool, ArchonError> {
    assert!(!text.trim().is_empty(), "a warning says what went wrong");
    let key = warning_key(stage, purpose);
    let first = store.kv_get(&key)?.is_none();
    store.kv_set(&key, text)?;
    Ok(first)
}

/// Stage run `stage`'s warnings, ordered by purpose.
pub(crate) fn warnings(store: &Store, stage: &StageRunId) -> Result<Vec<String>, ArchonError> {
    let prefix = warning_prefix(stage);
    let found = store.kv_prefix(&prefix)?;
    assert!(
        found.iter().all(|(key, _)| key.len() > prefix.len()),
        "each warning names its purpose"
    );
    Ok(found.into_iter().map(|(_, text)| text).collect())
}

/// Delete the notes, warnings and their receipts of stage runs the store no
/// longer holds; returns how many.
pub(crate) fn prune_orphans(store: &mut Store) -> Result<usize, ArchonError> {
    let notes = prune_prefix(store, KEY_PREFIX, |raw| raw)?;
    let warnings = prune_prefix(store, WARNING_PREFIX, first_segment)?;
    let receipts = prune_prefix(store, TOLD_PREFIX, first_segment)?;
    let owed = prune_prefix(store, OWED_PREFIX, first_segment)?;
    Ok(notes + warnings + receipts + owed)
}

/// The stage run a warning's key names before its purpose.
fn first_segment(raw: &str) -> &str {
    raw.split('/').next().unwrap_or(raw)
}

/// Delete each key under `prefix` whose stage run, read from the rest of the
/// key by `stage_of`, the store no longer holds.
fn prune_prefix(
    store: &mut Store,
    prefix: &str,
    stage_of: impl Fn(&str) -> &str,
) -> Result<usize, ArchonError> {
    let mut pruned = 0;
    for (key, _) in store.kv_prefix(prefix)? {
        let rest = key.strip_prefix(prefix).expect("ranged by prefix");
        let id = StageRunId::parse(stage_of(rest))
            .map_err(|e| ArchonError::Corrupt(format!("stage note key {key}: {e}")))?;
        match store.stage_run(&id) {
            Ok(_) => continue,
            Err(ArchonError::NotFound(_)) => {
                store.kv_delete(&key)?;
                pruned += 1;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(pruned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_owed_notice_settles_once_however_often_it_is_settled() {
        let mut store = Store::open_in_memory().unwrap();
        let stage = StageRunId::new();
        warn(&mut store, &stage, "refused:a", "Child a refused.").unwrap();
        owe_notice(&mut store, &stage, "refused:a", "Child a refused. Told.").unwrap();
        assert_eq!(owed_notices(&store).unwrap().len(), 1);
        // Two posters of one notice, as a pass and an event handler racing.
        for _ in 0..2 {
            settle_notice(&mut store, &stage, "refused:a").expect("no panic");
        }
        assert!(owed_notices(&store).unwrap().is_empty(), "settled");
        assert!(is_told(&store, &stage, "refused:a").unwrap(), "receipted");
    }
}
