//! The finding IDs a reviewer confirms fixed in `resolved_findings`. The
//! documented entry is the ID string; an object with that `id` beside notes
//! (`summary`, `resolution`, `disposition`, ...) counts too, unless it says the
//! finding is still open.

use serde_json::{Map, Value};

use super::{finding_id, one_line};

/// How many unreadable entries a refusal quotes.
const SHOWN_ENTRIES: usize = 3;

/// Keys whose short word may say an entry's finding is not fixed.
const STATE_KEYS: [&str; 4] = ["status", "disposition", "resolution", "state"];

/// Words that say a finding is not fixed, compared lowercased with `_` and `-` as spaces.
const STILL_OPEN: [&str; 10] = [
    "open",
    "still open",
    "reopened",
    "unresolved",
    "not resolved",
    "unfixed",
    "not fixed",
    "partial",
    "partially fixed",
    "partially resolved",
];

/// What one `resolved_findings` entry says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry<'a> {
    /// It confirms the finding with this ID fixed.
    Confirmed(&'a str),
    /// An object naming this ID whose own fields say it is not fixed.
    StillOpen(&'a str),
    /// No finding ID Archon can read.
    Unread,
}

/// The IDs `value`, a `resolved_findings` list, confirms fixed, in order.
pub(super) fn confirmed(value: Option<&Value>) -> Vec<String> {
    let entries = value
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let ids: Vec<String> = entries
        .iter()
        .filter_map(|value| match entry(value) {
            Entry::Confirmed(id) => Some(id.to_owned()),
            Entry::StillOpen(_) | Entry::Unread => None,
        })
        .collect();
    assert!(ids.len() <= entries.len(), "one ID per entry at most");
    assert!(
        ids.iter()
            .all(|id| id.starts_with("agt_") && id.contains(':')),
        "only finding IDs are confirmed"
    );
    ids
}

/// Why `structured`'s `resolved_findings` confirms less than it lists, for a
/// reviewer to correct; `None` when every entry confirms a finding ID.
pub(super) fn unread(structured: &Value) -> Option<String> {
    let listed = structured
        .get("resolved_findings")
        .filter(|v| !v.is_null())?;
    let Some(entries) = listed.as_array() else {
        return Some(format!(
            "`resolved_findings` is {}, not a list: give `[\"<finding id>\"]`, one ID per \
             finding you confirm fixed",
            one_line(&listed.to_string())
        ));
    };
    let read: Vec<(&Value, Entry)> = entries.iter().map(|e| (e, entry(e))).collect();
    let unread: Vec<String> = read
        .iter()
        .filter(|(_, said)| *said == Entry::Unread)
        .map(|(value, _)| format!("`{}`", one_line(&value.to_string())))
        .collect();
    if !unread.is_empty() {
        let shown = unread[..unread.len().min(SHOWN_ENTRIES)].join(", ");
        let count = match unread.len() {
            1 => "1 `resolved_findings` entry names".to_owned(),
            n => format!("{n} `resolved_findings` entries name"),
        };
        return Some(format!(
            "{count} no finding ID ({shown}): give each as the ID string, such as \
             `agt_<reviewer>:1`, or an object with that `id`"
        ));
    }
    let open: Vec<&str> = read
        .iter()
        .filter_map(|(_, said)| match said {
            Entry::StillOpen(id) => Some(*id),
            _ => None,
        })
        .collect();
    assert!(
        open.iter()
            .all(|id| finding_id(&Value::from(*id)).is_some())
    );
    (!open.is_empty()).then(|| {
        format!(
            "`resolved_findings` lists {} as not fixed: list there only findings you \
             confirm fixed, and keep each still open in `findings` with its `id`",
            open.join(", ")
        )
    })
}

fn entry(value: &Value) -> Entry<'_> {
    if let Some(id) = finding_id(value) {
        return Entry::Confirmed(id);
    }
    let Some(fields) = value.as_object() else {
        return Entry::Unread;
    };
    match fields.get("id").and_then(finding_id) {
        None => Entry::Unread,
        Some(id) if says_open(fields) => Entry::StillOpen(id),
        Some(id) => Entry::Confirmed(id),
    }
}

/// Whether an entry's own fields say its finding is not fixed: `"resolved": false`,
/// `"fixed": false`, or a [`STILL_OPEN`] word under one of the [`STATE_KEYS`].
fn says_open(fields: &Map<String, Value>) -> bool {
    let denied = ["resolved", "fixed"]
        .iter()
        .any(|key| fields.get(*key) == Some(&Value::Bool(false)));
    let worded = STATE_KEYS
        .iter()
        .filter_map(|key| fields.get(*key).and_then(Value::as_str))
        .map(|word| word.trim().to_ascii_lowercase().replace(['_', '-'], " "))
        .any(|word| STILL_OPEN.contains(&word.as_str()));
    denied || worded
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ONE: &str = "agt_01M8S7CF58VJJFZ3H6APQMFTCM:1";
    const TWO: &str = "agt_01M8S7CF58VJJFZ3H6APQMFTCM:2";

    fn ids(list: Value) -> Vec<String> {
        confirmed(Some(&list))
    }

    #[test]
    fn every_shape_reviewers_give_confirms_its_id() {
        let shapes = [
            json!([ONE, TWO]),
            json!([{"id": ONE, "summary": "null check added"}, {"id": TWO, "summary": "lock dropped"}]),
            json!([{"id": ONE, "resolution": "fixed in c3", "risk": "low"}, {"id": TWO, "resolution": "test added"}]),
            json!([{"id": ONE, "disposition": "resolved"}, {"id": TWO, "status": "fixed"}]),
            json!([ONE, {"id": TWO, "resolved": true}]),
        ];
        for shape in shapes {
            assert_eq!(ids(shape.clone()), [ONE, TWO], "{shape}");
            assert_eq!(unread(&json!({"resolved_findings": shape})), None);
        }
    }

    #[test]
    fn an_entry_that_says_its_finding_is_open_confirms_nothing() {
        for open in [
            json!({"id": ONE, "status": "open"}),
            json!({"id": ONE, "disposition": "Still-Open"}),
            json!({"id": ONE, "resolution": "not_fixed"}),
            json!({"id": ONE, "state": "partially fixed"}),
            json!({"id": ONE, "resolved": false}),
            json!({"id": ONE, "fixed": false, "summary": "fixed later"}),
        ] {
            assert_eq!(ids(json!([open.clone(), TWO])), [TWO], "{open}");
            let why = unread(&json!({"resolved_findings": [open.clone()]})).expect("refused");
            assert!(why.contains(ONE) && why.contains("`findings`"), "{why}");
        }
    }

    #[test]
    fn an_entry_naming_no_finding_id_is_dropped_and_named_for_the_reviewer() {
        let list = json!([ONE, "invalid", null, {"summary": "no id"}, {"id": "A:1"}, 7]);
        assert_eq!(ids(list.clone()), [ONE]);
        let why = unread(&json!({"resolved_findings": list})).expect("refused");
        assert!(
            why.starts_with("5 `resolved_findings` entries name"),
            "{why}"
        );
        assert!(
            why.contains("`\"invalid\"`") && why.contains("`null`"),
            "{why}"
        );
        assert!(
            !why.contains("{\"id\":\"A:1\"}"),
            "only three are quoted: {why}"
        );
        let single = json!({"resolved_findings": ONE});
        assert!(unread(&single).is_some_and(|why| why.contains("not a list")));
        assert!(ids(json!(ONE)).is_empty(), "a bare string is no list");
        assert_eq!(unread(&json!({"verdict": "pass"})), None);
        assert_eq!(unread(&json!({"resolved_findings": null})), None);
    }
}
