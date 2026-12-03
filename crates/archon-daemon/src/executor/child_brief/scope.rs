use std::fmt::Write as _;
use std::path::Path;

use archon_core::brief::BriefSource;
use archon_core::error::ArchonError;
use archon_core::queue::QueueItem;
use archon_pipeline::child_brief::{CHILD_PREAMBLE_LIMIT, ScopeNote};
use archon_queue::Store;

use crate::executor::review;

pub(super) fn render(
    store: &Store,
    item: &QueueItem,
    workspace: &Path,
    objective: Option<&mut String>,
) -> Result<String, ArchonError> {
    assert!(workspace.is_absolute());
    let (provenance, mut text) = source(store, item)?;
    for (version, amendment) in item.scope.amendments() {
        write!(
            text,
            "\n\n## Scope amendment (version {version})\n\n{amendment}"
        )
        .expect("writing to a String");
    }
    let scope = ScopeNote {
        item: item.id.as_str(),
        version: item.scope.version(),
        provenance: &provenance,
        text: &text,
    };
    let attachment = scope
        .attachment_needed()
        .then(|| attach(workspace, scope))
        .transpose()?;
    if let (Some(path), Some(objective)) = (&attachment, objective) {
        reference_long_source(item, scope, objective, path);
    }
    let note = scope.render(attachment.as_deref());
    if note.len() > CHILD_PREAMBLE_LIMIT {
        return Err(ArchonError::Invalid(
            "scope attachment path is too long".into(),
        ));
    }
    assert!(note.contains(item.id.as_str()));
    Ok(note)
}

fn reference_long_source(
    item: &QueueItem,
    scope: ScopeNote<'_>,
    objective: &mut String,
    path: &str,
) {
    assert!(!path.is_empty());
    assert_eq!(scope.version, item.scope.version());
    if item.intent.is_some() && !matches!(item.scope.source, BriefSource::RequestExcerpt { .. }) {
        return;
    }
    // A work order may already include the source via task.brief.
    let original = item.scope.original(&item.brief).trim_end();
    let original_scope = ScopeNote {
        text: original,
        ..scope
    };
    if original_scope.attachment_needed() && objective.contains(original) {
        *objective = objective.replace(original, &format!("See the scope attachment at {path}."));
    }
}

fn source(store: &Store, item: &QueueItem) -> Result<(String, String), ArchonError> {
    let source = &item.scope.source;
    let Some(binding) = &item.intent else {
        return Ok((
            source.label().into(),
            item.scope.original(&item.brief).to_owned(),
        ));
    };
    let intent = store.approved_intent(binding)?.ok_or_else(|| {
        ArchonError::Corrupt(format!(
            "item {} binds missing approved intent {} v{}",
            item.id, binding.id, binding.version
        ))
    })?;
    let mut provenance = format!("approved intent {} v{}", intent.id, intent.version);
    let mut text = String::new();
    if let BriefSource::RequestExcerpt { text: excerpt } = source {
        provenance.push_str(" and request excerpt supplied at enqueue");
        text.push_str(excerpt);
        text.push_str("\n\n");
    } else if *source == BriefSource::Legacy {
        provenance.push_str(" (item has legacy request provenance)");
    }
    let selected = intent.selected_requirements(binding)?;
    if selected.is_empty() {
        return Err(ArchonError::Corrupt(format!(
            "approved intent {} v{} has no requirements for item {}",
            intent.id, intent.version, item.id
        )));
    }
    assert_eq!((&intent.id, intent.version), (&binding.id, binding.version));
    assert!(binding.requirements.is_empty() || selected.len() == binding.requirements.len());
    text.push_str("## Approved requirements for this item\n");
    for requirement in selected {
        write!(text, "\n### {}\n\n{}\n", requirement.id, requirement.text)
            .expect("writing to a String");
    }
    Ok((provenance, text))
}

fn attach(workspace: &Path, scope: ScopeNote<'_>) -> Result<String, ArchonError> {
    assert!(!scope.text.trim().is_empty());
    assert!(scope.attachment_needed());
    let digest = review::report_digest(scope.text);
    let name = format!("request-{}.v{}-{digest}.txt", scope.item, scope.version);
    let path = workspace.join(".archon/reports").join(&name);
    review::write_report(workspace, &name, scope.text).map_err(|error| {
        ArchonError::io(format!("write scope attachment {}", path.display()), error)
    })?;
    Ok(format!("{path:?}"))
}
