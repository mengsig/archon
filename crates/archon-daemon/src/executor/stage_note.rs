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

/// Whether the operator was told of stage run `stage`'s warning about `purpose`.
pub(crate) fn is_told(
    store: &Store,
    stage: &StageRunId,
    purpose: &str,
) -> Result<bool, ArchonError> {
    Ok(store.kv_get(&told_key(stage, purpose))?.is_some())
}

/// Record that the operator was told of stage run `stage`'s warning about
/// `purpose`, which must be recorded first.
pub(crate) fn mark_told(
    store: &mut Store,
    stage: &StageRunId,
    purpose: &str,
) -> Result<(), ArchonError> {
    assert!(
        store.kv_get(&warning_key(stage, purpose))?.is_some(),
        "the operator is told of a recorded warning"
    );
    store.kv_set(&told_key(stage, purpose), &archon_core::now().to_string())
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
    Ok(notes + warnings + receipts)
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
