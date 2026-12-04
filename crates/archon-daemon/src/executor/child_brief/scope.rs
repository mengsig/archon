use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use archon_core::brief::BriefSource;
use archon_core::error::ArchonError;
use archon_core::queue::QueueItem;
use archon_pipeline::child_brief::{CHILD_PREAMBLE_LIMIT, ScopeNote};
use archon_queue::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::executor::review;
use crate::worktree::{self, team};

pub(super) fn render(
    store: &Store,
    item: &QueueItem,
    workspace: &Path,
    recipient: Option<&Value>,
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
    let attachment = if scope.attachment_needed() {
        let destination = recipient
            .map(|agent| recipient_workspace(workspace, agent))
            .transpose()?;
        Some(write_attachment(
            destination.as_deref().unwrap_or(workspace),
            scope.item,
            scope.version,
            "request",
            scope.text,
        )?)
    } else {
        None
    };
    let note = scope.render(attachment.as_deref());
    if note.len() > CHILD_PREAMBLE_LIMIT {
        return Err(ArchonError::Invalid(
            "scope attachment path is too long".into(),
        ));
    }
    assert!(note.contains(item.id.as_str()));
    Ok(note)
}

pub(in crate::executor) fn recipient_workspace(
    lead: &Path,
    agent: &Value,
) -> Result<PathBuf, ArchonError> {
    assert!(lead.is_absolute());
    assert!(agent.get("id").and_then(Value::as_str).is_some());
    let root = agent
        .pointer("/scope/workspace_root")
        .and_then(Value::as_str)
        .map(Path::new)
        .filter(|root| root.is_absolute())
        .ok_or_else(|| ArchonError::Invalid("recipient has no absolute workspace scope".into()))?;
    let resolve = |path: &Path| {
        path.canonicalize()
            .map_err(|error| ArchonError::io(format!("resolving workspace {path:?}"), error))
    };
    let resolved = resolve(root)?;
    let lead_root = resolve(lead)?;
    let expected = match root.strip_prefix(lead) {
        Ok(relative) => lead_root.join(relative),
        Err(_) => root.to_owned(),
    };
    if resolved != expected || !resolved.is_dir() {
        return Err(ArchonError::Invalid(format!(
            "recipient workspace {root:?} is not a plain directory in its resolved scope"
        )));
    }
    if !resolved.starts_with(&lead_root) {
        let top = worktree::toplevel(&resolved)?;
        if !resolved.starts_with(&top) {
            return Err(ArchonError::Invalid(format!(
                "recipient workspace {root:?} is outside its reported worktree {top:?}"
            )));
        }
        team::check_worktree(&top, &team::common_dir(&lead_root)?)?;
    }
    Ok(root.to_owned())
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

pub(in crate::executor) fn write_attachment(
    workspace: &Path,
    item: &str,
    version: usize,
    kind: &str,
    text: &str,
) -> Result<String, ArchonError> {
    let name = attachment_name(item, version, kind, text);
    let path = install_attachment(workspace, &name, text)?;
    Ok(format!("{path:?}"))
}

fn attachment_name(item: &str, version: usize, kind: &str, text: &str) -> String {
    assert!(!text.trim().is_empty());
    assert!(version > 0);
    let digest = review::report_digest(text);
    format!("{kind}-{item}.v{version}-{digest}.txt")
}

fn attachment_path(workspace: &Path, name: &str) -> PathBuf {
    workspace.join(".archon/reports").join(name)
}

fn install_attachment(workspace: &Path, name: &str, text: &str) -> Result<PathBuf, ArchonError> {
    let path = attachment_path(workspace, name);
    review::write_report(workspace, name, text).map_err(|error| {
        ArchonError::io(format!("write scope attachment {}", path.display()), error)
    })?;
    Ok(path)
}

/// A work order can be reserved before the agent's workspace exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::executor) struct WorkOrderFile {
    name: String,
    text: String,
}

impl WorkOrderFile {
    pub(super) fn new(item: &QueueItem, text: &str) -> Self {
        Self {
            name: attachment_name(item.id.as_str(), item.scope.version(), "work-order", text),
            text: text.to_owned(),
        }
    }

    pub(super) fn prompt(&self, workspace: &Path) -> String {
        let path = attachment_path(workspace, &self.name);
        format!("Read the work order in {path:?}.")
    }

    pub(in crate::executor) fn install(&self, workspace: &Path) -> Result<(), ArchonError> {
        install_attachment(workspace, &self.name, &self.text).map(drop)
    }
}
