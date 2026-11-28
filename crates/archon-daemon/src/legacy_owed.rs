//! Deliveries an archond before 1.6.8 left owed record no author. None is taken
//! for the operator's words: each goes as Archon's note, marked as such.

use archon_core::error::ArchonError;
use serde_json::{Map, Value};

pub(crate) use archon_core::ports::UNKNOWN_PROVENANCE;

/// Mark the string `field` of a legacy delivery's `fields`, when it has one.
pub(crate) fn mark_text(fields: &mut Map<String, Value>, field: &str) -> Result<(), ArchonError> {
    let said = match fields.get_mut(field) {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::String(said)) => said,
        Some(other) => {
            return Err(ArchonError::Corrupt(format!(
                "an owed delivery's `{field}` is not text: {other}"
            )));
        }
    };
    assert!(
        !said.starts_with(UNKNOWN_PROVENANCE),
        "a legacy delivery is marked once"
    );
    *said = format!("{UNKNOWN_PROVENANCE} {said}");
    assert!(said.starts_with(UNKNOWN_PROVENANCE));
    Ok(())
}

/// The text an earlier archond sent for a delivery [`mark_text`] marked: the
/// same text unmarked. Text never marked is returned as it is.
pub(crate) fn unmarked(said: &str) -> &str {
    let unmarked = said
        .strip_prefix(UNKNOWN_PROVENANCE)
        .and_then(|rest| rest.strip_prefix(' '));
    unmarked.unwrap_or(said)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_legacy_text_is_marked_and_a_missing_one_left_alone() {
        let mut fields = serde_json::json!({"lead": "Use the helper.", "helpers": null})
            .as_object()
            .cloned()
            .unwrap();
        for field in ["lead", "helpers", "absent"] {
            mark_text(&mut fields, field).unwrap();
        }
        assert_eq!(
            fields["lead"],
            format!("{UNKNOWN_PROVENANCE} Use the helper.")
        );
        assert_eq!(fields["helpers"], Value::Null);
        let marked = fields["lead"].as_str().unwrap();
        assert_eq!(unmarked(marked), "Use the helper.");
        assert_eq!(unmarked("Use the helper."), "Use the helper.");
        assert!(!fields.contains_key("absent"));
        fields.insert("lead".into(), Value::Bool(true));
        assert!(matches!(
            mark_text(&mut fields, "lead"),
            Err(ArchonError::Corrupt(_))
        ));
    }
}
