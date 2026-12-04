//! The source and successive scope amendments retained with a queue item.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::ArchonError;
use crate::protocol::MAX_FRAME_BYTES;
use crate::queue::MAX_BRIEF_BYTES;

// Leave room in an item reply for the envelope, plan, and run metadata.
const MAX_SCOPE_WIRE_BYTES: usize = MAX_FRAME_BYTES - 2 * MAX_BRIEF_BYTES;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BriefSource {
    #[default]
    Legacy,
    SubmittedBrief,
    RequestExcerpt {
        text: String,
    },
}

impl BriefSource {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Legacy => "legacy provenance (original request unavailable)",
            Self::SubmittedBrief => "submitted brief (no separate request excerpt)",
            Self::RequestExcerpt { .. } => "request excerpt supplied at enqueue",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BriefScope {
    pub source: BriefSource,
    /// The original brief before its first amendment, when no excerpt was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    baseline: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    amendments: Vec<String>,
}

impl BriefScope {
    pub fn submitted(excerpt: Option<String>) -> Self {
        let source = match excerpt {
            Some(text) => BriefSource::RequestExcerpt { text },
            None => BriefSource::SubmittedBrief,
        };
        Self {
            source,
            ..Self::default()
        }
    }

    pub fn version(&self) -> usize {
        self.amendments.len() + 1
    }

    pub fn original<'a>(&'a self, current_brief: &'a str) -> &'a str {
        match &self.source {
            BriefSource::RequestExcerpt { text } => text,
            _ => self.baseline.as_deref().unwrap_or(current_brief),
        }
    }

    pub fn amendments(&self) -> impl Iterator<Item = (usize, &str)> {
        self.amendments
            .iter()
            .enumerate()
            .map(|(i, text)| (i + 2, text.as_str()))
    }

    pub fn keeps_history(&self, previous: &Self) -> bool {
        self.source == previous.source
            && self.amendments.starts_with(&previous.amendments)
            && previous
                .baseline
                .as_ref()
                .is_none_or(|text| self.baseline.as_ref() == Some(text))
    }

    pub(crate) fn append(&mut self, current_brief: &str, text: &str) {
        assert!(!text.trim().is_empty());
        if self.amendments.is_empty() && !matches!(self.source, BriefSource::RequestExcerpt { .. })
        {
            assert!(self.baseline.is_none(), "capture the original brief once");
            self.baseline = Some(current_brief.to_owned());
        }
        self.amendments.push(text.to_owned());
        assert_eq!(self.amendments.last().map(String::as_str), Some(text));
    }

    pub(crate) fn check_amended_size(&self, brief: &str) -> Result<(), ArchonError> {
        assert!(!brief.is_empty());
        assert!(!self.amendments.is_empty());
        // Item detail can also echo steer text in its audit records.
        let mut size = JsonBytes::default();
        serde_json::to_writer(&mut size, &(brief, self, &self.amendments))?;
        if size.0 > MAX_SCOPE_WIRE_BYTES {
            return Err(ArchonError::Invalid(format!(
                "amendment would make the item scope exceed {MAX_SCOPE_WIRE_BYTES} encoded bytes"
            )));
        }
        Ok(())
    }
}

#[derive(Default)]
struct JsonBytes(usize);

impl std::io::Write for JsonBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
