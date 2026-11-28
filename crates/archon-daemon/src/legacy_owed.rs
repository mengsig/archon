//! Deliveries an archond before 1.6.8 left owed record no author. None is taken
//! for the operator's words: each goes as Archon's note, marked as such.

use archon_core::error::ArchonError;
use serde_json::{Map, Value};

/// Heads the text of a delivery owed before its author was recorded.
pub(crate) const UNKNOWN_PROVENANCE: &str = "(queued before upgrade; provenance unknown)";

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
        assert!(!fields.contains_key("absent"));
        fields.insert("lead".into(), Value::Bool(true));
        assert!(matches!(
            mark_text(&mut fields, "lead"),
            Err(ArchonError::Corrupt(_))
        ));
    }
}
