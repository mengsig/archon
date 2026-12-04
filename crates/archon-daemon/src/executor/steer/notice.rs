use std::path::{Path, PathBuf};

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::steer::SteeredBy;
use archon_pipeline::child_brief::CHILD_PREAMBLE_LIMIT;
use serde::{Deserialize, Serialize};

use crate::context::DaemonContext;
use crate::executor::child_brief;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum HelperNotice {
    Text(String),
    Attached(AmendmentNotice),
}

impl HelperNotice {
    pub(super) async fn text(&self, ctx: &DaemonContext) -> Result<String, ArchonError> {
        let notice = match self {
            Self::Text(text) => return Ok(text.clone()),
            Self::Attached(notice) => notice,
        };
        let item = ctx.store.lock().await.item(&notice.item)?;
        assert_eq!(item.id, notice.item);
        let (_, amendment) = item
            .scope
            .amendments()
            .find(|(version, _)| *version == notice.version)
            .ok_or_else(|| {
                ArchonError::Corrupt(format!(
                    "missing scope version {} of item {}",
                    notice.version, notice.item
                ))
            })?;
        assert!(!amendment.trim().is_empty());
        Ok(amendment.to_owned())
    }

    pub(super) async fn for_recipient(
        &self,
        ctx: &DaemonContext,
        recipient: &AetherAgentId,
        text: &str,
    ) -> Result<Option<String>, ArchonError> {
        let Self::Attached(notice) = self else {
            return Ok(Some(text.to_owned()));
        };
        let Some(agent) = child_brief::recipient(ctx, recipient).await? else {
            return Ok(None);
        };
        let workspace = child_brief::recipient_workspace(&notice.lead_workspace, &agent)?;
        notice.render(text, &workspace).map(Some)
    }
}

/// The immutable scope version to install in each recipient's workspace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct AmendmentNotice {
    item: QueueItemId,
    version: usize,
    lead_workspace: PathBuf,
    heading: String,
}

impl AmendmentNotice {
    fn render(&self, note: &str, workspace: &Path) -> Result<String, ArchonError> {
        assert!(self.version >= 2);
        assert!(self.heading.len() + note.len() > CHILD_PREAMBLE_LIMIT);
        let path = child_brief::write_attachment(
            workspace,
            self.item.as_str(),
            self.version,
            "amendment",
            note,
        )?;
        Ok(format!("{}Read the amendment in {path}.", self.heading))
    }
}

pub(in crate::executor) fn note_message(
    note: &str,
    by: SteeredBy,
    version: Option<usize>,
    location: (&QueueItemId, &Path),
) -> Result<String, ArchonError> {
    prepare(note, by, version, location).map(|(text, _)| text)
}

/// Prepare the lead's notice and retain the attachment identity for helpers.
pub(super) fn prepare(
    note: &str,
    by: SteeredBy,
    version: Option<usize>,
    (item, workspace): (&QueueItemId, &Path),
) -> Result<(String, Option<AmendmentNotice>), ArchonError> {
    assert!(!note.trim().is_empty(), "a note says something");
    assert!(version.is_none_or(|version| version >= 2));
    let source = match by {
        SteeredBy::Operator => "Archon relays the operator's steer",
        SteeredBy::Orchestrator => "Archon steer from the orchestrator",
    };
    let amendment = match version {
        Some(version) => format!("amended to scope version {version}"),
        None => "amended".into(),
    };
    let mut heading = format!(
        "{source}: the brief of your task was {amendment}. Take the amendment into account and \
         go on with your work; it does not restart your task.\n\n"
    );
    if let Some(version) = version
        && heading.len() + note.len() > CHILD_PREAMBLE_LIMIT
    {
        let attachment = AmendmentNotice {
            item: item.clone(),
            version,
            lead_workspace: workspace.to_owned(),
            heading,
        };
        let text = attachment.render(note, workspace)?;
        return Ok((text, Some(attachment)));
    }
    heading.push_str(note);
    Ok((heading, None))
}
