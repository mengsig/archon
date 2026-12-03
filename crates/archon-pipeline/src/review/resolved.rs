//! The finding IDs a reviewer confirms fixed in `resolved_findings`. An entry
//! is the ID string, or an object with that `id` and an optional `status`:
//! absent or `"resolved"` confirms the finding, `"withdrawn"` settles a finding
//! the lead disputed and the reviewer no longer upholds, `"open"` does neither. Any
//! other field is a note the gate never reads. An ID the same review lists again in
//! `findings`, or gives `"open"` or an unknown status in any entry, stays open.

use serde_json::Value;

use super::{ReviewFinding, finding_id, one_line};

/// How many unreadable entries a refusal quotes.
const SHOWN_ENTRIES: usize = 3;

/// The `status` that confirms an entry's finding fixed; omitting it does too.
const RESOLVED: &str = "resolved";
/// The `status` that settles a disputed finding its reviewer cannot uphold with a citation.
const WITHDRAWN: &str = "withdrawn";
/// The `status` that withholds confirmation: the finding is not fixed.
const OPEN: &str = "open";

/// What one `resolved_findings` entry says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry<'a> {
    /// It confirms the finding with this ID fixed, or withdraws it.
    Confirmed(&'a str),
    /// An object naming this ID with `"status": "open"`.
    Open(&'a str),
    /// An object naming this ID whose `status` is not [`RESOLVED`], [`WITHDRAWN`] or [`OPEN`].
    UnknownStatus(&'a str, &'a Value),
    /// No finding ID Archon can read.
    Unread,
}

/// The IDs `value`, a `resolved_findings` list, confirms fixed, in order, less any
/// ID another entry leaves open and any among the `listed` findings: both hold it open.
pub(super) fn confirmed(value: Option<&Value>, listed: &[ReviewFinding]) -> Vec<String> {
    let entries: Vec<Entry> = value
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(entry)
        .collect();
    let held_open = |id: &str| {
        listed.iter().any(|f| f.id.as_deref() == Some(id))
            || entries.iter().any(|said| match said {
                Entry::Open(open) | Entry::UnknownStatus(open, _) => *open == id,
                Entry::Confirmed(_) | Entry::Unread => false,
            })
    };
    let mut ids: Vec<String> = Vec::new();
    for said in &entries {
        if let Entry::Confirmed(id) = said
            && !held_open(id)
            && !ids.iter().any(|known| known == id)
        {
            ids.push((*id).to_owned());
        }
    }
    assert!(ids.len() <= entries.len(), "one ID per entry at most");
    assert!(
        ids.iter()
            .all(|id| finding_id(&Value::from(id.as_str())).is_some()),
        "only finding IDs are confirmed"
    );
    ids
}

/// Why `structured`'s `resolved_findings` cannot be read as the contract says,
/// for a reviewer to correct; `None` when every entry is readable.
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
    let unknown: Vec<String> = read
        .iter()
        .filter_map(|(_, said)| match said {
            Entry::UnknownStatus(id, status) => {
                Some(format!("{id} (`{}`)", one_line(&status.to_string())))
            }
            _ => None,
        })
        .collect();
    (!unknown.is_empty()).then(|| {
        format!(
            "the `status` of `resolved_findings` entries {} is not `\"{RESOLVED}\"`, \
             `\"{WITHDRAWN}\"` or `\"{OPEN}\"`: omit it or give `\"{RESOLVED}\"` for a finding you \
             confirm fixed, `\"{WITHDRAWN}\"` for a disputed finding you do not uphold, and list a \
             finding still open in `findings` with its `id`",
            unknown.join(", ")
        )
    })
}

fn entry(value: &Value) -> Entry<'_> {
    if let Some(id) = finding_id(value) {
        return Entry::Confirmed(id);
    }
    let Some(id) = value.get("id").and_then(finding_id) else {
        return Entry::Unread;
    };
    match value.get("status") {
        None => Entry::Confirmed(id),
        Some(Value::String(status)) if status == RESOLVED || status == WITHDRAWN => {
            Entry::Confirmed(id)
        }
        Some(Value::String(status)) if status == OPEN => Entry::Open(id),
        Some(status) => Entry::UnknownStatus(id, status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ONE: &str = "agt_01M8S7CF58VJJFZ3H6APQMFTCM:1";
    const TWO: &str = "agt_01M8S7CF58VJJFZ3H6APQMFTCM:2";

    fn ids(list: Value) -> Vec<String> {
        confirmed(Some(&list), &[])
    }

    /// Notes beside the `id` are never read: only `status` withholds a confirmation.
    #[test]
    fn every_shape_reviewers_give_confirms_its_id() {
        let shapes = [
            json!([ONE, TWO]),
            json!([{"id": ONE, "summary": "null check added"}, {"id": TWO, "summary": "lock dropped"}]),
            json!([{"id": ONE, "resolution": "fixed in c3", "risk": "low"}, {"id": TWO, "resolution": "test added"}]),
            json!([{"id": ONE, "status": "resolved"}, {"id": TWO, "disposition": "still open"}]),
        ];
        for shape in shapes {
            assert_eq!(ids(shape.clone()), [ONE, TWO], "{shape}");
            assert_eq!(unread(&json!({"resolved_findings": shape})), None);
        }
    }

    /// A disputed finding the reviewer withdraws settles as a fixed one does, unless held open.
    #[test]
    fn a_withdrawn_finding_settles_unless_another_entry_holds_it_open() {
        let withdrawn =
            json!([{"id": ONE, "status": "withdrawn", "why": "the brief asks for it"}, TWO]);
        assert_eq!(ids(withdrawn.clone()), [ONE, TWO]);
        assert_eq!(unread(&json!({"resolved_findings": withdrawn})), None);
        let held = json!([{"id": ONE, "status": "withdrawn"}, {"id": ONE, "status": "open"}]);
        assert!(ids(held).is_empty(), "an open entry still holds it open");
    }

    #[test]
    fn an_open_status_or_a_relisted_id_confirms_nothing() {
        let open = json!([{"id": ONE, "status": "open", "summary": "fixed"}, TWO]);
        assert_eq!(ids(open.clone()), [TWO]);
        assert_eq!(unread(&json!({"resolved_findings": open})), None);
        let relisted = ReviewFinding {
            description: "still deadlocks".into(),
            blocking: true,
            id: Some(TWO.into()),
            path: None,
            category: None,
            cited: false,
        };
        let both = json!([ONE, {"id": TWO, "status": "resolved"}]);
        assert_eq!(confirmed(Some(&both), &[relisted]), [ONE]);
        let duplicated = json!([ONE, TWO, {"id": ONE, "status": "open"}, {"id": TWO, "status": 1}]);
        assert!(
            ids(duplicated).is_empty(),
            "any entry leaving an ID open holds it open"
        );
        assert_eq!(
            ids(json!([ONE, {"id": ONE}])),
            [ONE],
            "an ID is confirmed once"
        );
    }

    #[test]
    fn an_unknown_status_confirms_nothing_and_is_named_for_the_reviewer() {
        for status in [json!("fixed"), json!("Resolved"), json!(true), json!(null)] {
            let list = json!([{"id": ONE, "status": status}, TWO]);
            assert_eq!(ids(list.clone()), [TWO], "{status}");
            let why = unread(&json!({"resolved_findings": list})).expect("refused");
            assert!(why.contains(ONE) && why.contains("`status`"), "{why}");
            assert!(!why.contains(TWO), "{why}");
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
