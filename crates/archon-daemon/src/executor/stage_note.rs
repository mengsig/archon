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
/// Receipts of the operator notices sent for stage warnings, by purpose, each
/// holding the text the operator was told.
const TOLD_PREFIX: &str = "stage_warning_told/";
/// Operator notices an earlier build owed for stage warnings, each its text.
const OWED_PREFIX: &str = "stage_warning_owed/";
/// Stage warnings due to their lead, or else the operator, each holding its text.
const DUE_PREFIX: &str = "stage_warning_due/";
/// Set once the lead warnings an earlier build recorded are made due again.
const LEGACY_REPLAYED: &str = "stage_warning_legacy_replayed";
/// Purposes of the warnings an earlier build sent a lead, by prefix.
const LEAD_PURPOSES: [&str; 2] = ["refused:", "request-file:"];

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

fn due_key(stage: &StageRunId, purpose: &str) -> String {
    let warning = warning_key(stage, purpose);
    let rest = warning.strip_prefix(WARNING_PREFIX).expect("a warning key");
    format!("{DUE_PREFIX}{rest}")
}

/// Whether the operator was told `text`, stage run `stage`'s warning about
/// `purpose`: a receipt of another text for that purpose is not this one's.
pub(crate) fn is_told(
    store: &Store,
    stage: &StageRunId,
    (purpose, text): (&str, &str),
) -> Result<bool, ArchonError> {
    assert!(!text.trim().is_empty(), "a told text says something");
    let receipt = store.kv_get(&told_key(stage, purpose))?;
    Ok(receipt.as_deref() == Some(text))
}

/// Record `text` as stage run `stage`'s warning about `purpose` and as owed
/// to its lead, in one write: until [`settle_warning`], every dispatch pass
/// delivers it again, to the lead or else the operator, so none is lost.
pub(crate) fn warn_owed(
    store: &mut Store,
    stage: &StageRunId,
    purpose: &str,
    text: &str,
) -> Result<(), ArchonError> {
    assert!(!text.trim().is_empty(), "a warning says what went wrong");
    let (warning, due) = (warning_key(stage, purpose), due_key(stage, purpose));
    store.kv_update(&[(warning.as_str(), text), (due.as_str(), text)], &[])?;
    assert!(store.kv_get(&due)?.is_some(), "owed until settled");
    Ok(())
}

/// Every warning still owed, as `(stage, purpose, text)`.
pub(crate) fn owed_warnings(
    store: &Store,
) -> Result<Vec<(StageRunId, String, String)>, ArchonError> {
    rows_under(store, DUE_PREFIX)
}

/// Every operator notice an earlier build owed and never posted, as
/// `(stage, purpose, notice)`: each goes to the operator, never the lead.
pub(crate) fn legacy_notices(
    store: &Store,
) -> Result<Vec<(StageRunId, String, String)>, ArchonError> {
    rows_under(store, OWED_PREFIX)
}

/// Record that the operator was told `notice`, about stage run `stage`'s
/// warning about `purpose`, in one write with the legacy owed notice's
/// removal. Idempotent.
pub(crate) fn settle_legacy_notice(
    store: &mut Store,
    stage: &StageRunId,
    (purpose, notice): (&str, &str),
) -> Result<(), ArchonError> {
    assert!(!notice.trim().is_empty(), "a told notice says something");
    let (told, owed) = (told_key(stage, purpose), owed_key(stage, purpose));
    store.kv_update(&[(told.as_str(), notice)], &[owed.as_str()])?;
    assert!(store.kv_get(&owed)?.is_none(), "settled");
    Ok(())
}

/// Make due again, once, each lead warning an earlier build recorded with
/// no receipt or owed notice: it may have stopped before its lead answered.
/// The lead's note goes under the key that build used, so a repeat is one.
pub(crate) fn replay_legacy_warnings(store: &mut Store) -> Result<usize, ArchonError> {
    if store.kv_get(LEGACY_REPLAYED)?.is_some() {
        return Ok(0);
    }
    let mut due = Vec::new();
    for (stage, purpose, text) in rows_under(store, WARNING_PREFIX)? {
        if !LEAD_PURPOSES.iter().any(|lead| purpose.starts_with(lead)) {
            continue;
        }
        let due_now = due_key(&stage, &purpose);
        let tracked = [
            told_key(&stage, &purpose),
            owed_key(&stage, &purpose),
            due_now.clone(),
        ];
        let mut untracked = true;
        for key in &tracked {
            untracked &= store.kv_get(key)?.is_none();
        }
        if untracked {
            due.push((due_now, text));
        }
    }
    let now = archon_core::now().to_string();
    let mut set: Vec<(&str, &str)> = due.iter().map(|(k, t)| (k.as_str(), t.as_str())).collect();
    set.push((LEGACY_REPLAYED, now.as_str()));
    store.kv_update(&set, &[])?;
    assert!(store.kv_get(LEGACY_REPLAYED)?.is_some(), "replayed once");
    Ok(due.len())
}

/// Each `stage/purpose` row under `prefix`, as `(stage, purpose, text)`.
fn rows_under(
    store: &Store,
    prefix: &str,
) -> Result<Vec<(StageRunId, String, String)>, ArchonError> {
    let mut rows = Vec::new();
    for (key, text) in store.kv_prefix(prefix)? {
        let rest = key.strip_prefix(prefix).expect("ranged by prefix");
        let Some((stage, purpose)) = rest.split_once('/') else {
            return Err(ArchonError::Corrupt(format!("kv {key}: not stage/purpose")));
        };
        let stage =
            StageRunId::parse(stage).map_err(|e| ArchonError::Corrupt(format!("kv {key}: {e}")))?;
        if purpose.is_empty() || text.trim().is_empty() {
            return Err(ArchonError::Corrupt(format!("kv {key}: an empty warning")));
        }
        rows.push((stage, purpose.to_owned(), text));
    }
    Ok(rows)
}

/// Settle stage run `stage`'s owed warning `text` about `purpose`, delivered
/// to its lead or, with `told`, to the operator. Idempotent; a newer text
/// owed for the purpose meanwhile stays owed, as it was not delivered.
pub(crate) fn settle_warning(
    store: &mut Store,
    stage: &StageRunId,
    (purpose, text): (&str, &str),
    told: bool,
) -> Result<(), ArchonError> {
    assert!(
        !text.trim().is_empty(),
        "a delivered warning says something"
    );
    let (receipt, owed) = (told_key(stage, purpose), due_key(stage, purpose));
    let still_owed = store.kv_get(&owed)?;
    let delete: &[&str] = match still_owed.as_deref() {
        Some(other) if other != text => &[],
        _ => &[owed.as_str()],
    };
    let set: &[(&str, &str)] = match told {
        true => &[(receipt.as_str(), text)],
        false => &[],
    };
    store.kv_update(set, delete)?;
    let left = store.kv_get(&owed)?;
    assert!(
        left.as_deref() != Some(text),
        "the delivered text is settled"
    );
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
    let due = prune_prefix(store, DUE_PREFIX, first_segment)?;
    Ok(notes + warnings + receipts + owed + due)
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
    fn an_owed_warning_settles_once_however_often_it_is_settled() {
        let mut store = Store::open_in_memory().unwrap();
        let stage = StageRunId::new();
        let warning = ("refused:a", "Child a refused.");
        warn_owed(&mut store, &stage, warning.0, warning.1).unwrap();
        assert_eq!(owed_warnings(&store).unwrap().len(), 1);
        // Two posters of one notice, as a pass and an event handler racing.
        for _ in 0..2 {
            settle_warning(&mut store, &stage, warning, true).expect("no panic");
        }
        assert!(owed_warnings(&store).unwrap().is_empty(), "settled");
        assert!(is_told(&store, &stage, warning).unwrap(), "receipted");
        // Another text for the purpose was never told, so its receipt is not this.
        let changed = ("refused:a", "Child a refused once more.");
        assert!(!is_told(&store, &stage, changed).unwrap(), "not this text");
        assert_eq!(warnings(&store, &stage).unwrap(), vec!["Child a refused."]);
    }

    #[test]
    fn settling_an_older_text_leaves_a_newer_one_owed() {
        let mut store = Store::open_in_memory().unwrap();
        let stage = StageRunId::new();
        warn_owed(&mut store, &stage, "refused:a", "Child a refused.").unwrap();
        warn_owed(&mut store, &stage, "refused:a", "Child a refused again.").unwrap();
        settle_warning(&mut store, &stage, ("refused:a", "Child a refused."), false).unwrap();
        let [(_, _, text)] = owed_warnings(&store).unwrap().try_into().expect("one owed");
        assert_eq!(text, "Child a refused again.");
    }

    #[test]
    fn lead_warnings_an_earlier_build_left_untracked_are_due_again_once() {
        let mut store = Store::open_in_memory().unwrap();
        let stage = StageRunId::new();
        for purpose in ["refused:a", "refused:b", "request-file:x", "unproven:c"] {
            warn(&mut store, &stage, purpose, "Something went wrong.").unwrap();
        }
        store
            .kv_set(&owed_key(&stage, "refused:b"), "Notice b.")
            .unwrap();
        // Due: a and the request file; b is owed the operator, c never a lead.
        assert_eq!(replay_legacy_warnings(&mut store).unwrap(), 2);
        let due: Vec<String> = owed_warnings(&store)
            .unwrap()
            .into_iter()
            .map(|r| r.1)
            .collect();
        assert_eq!(due, vec!["refused:a", "request-file:x"]);
        assert_eq!(legacy_notices(&store).unwrap().len(), 1);
        settle_warning(
            &mut store,
            &stage,
            ("refused:a", "Something went wrong."),
            false,
        )
        .unwrap();
        assert_eq!(replay_legacy_warnings(&mut store).unwrap(), 0, "only once");
        assert_eq!(owed_warnings(&store).unwrap().len(), 1);
    }
}
