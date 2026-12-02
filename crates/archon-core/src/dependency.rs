//! How an item relates to one of the items it was queued after
//! (`depends_on`): whether it builds on that item's code or only waits for it.

use serde::{Deserialize, Serialize};

use crate::id::QueueItemId;
use crate::pull_request::PullRequestRef;

/// One dependency of an item, as `queue show` and `get_item` show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DependencyLink {
    /// The item builds on its code: its branch stacked on `branch`, the
    /// dependency's, and on its pull request in `pr` mode.
    Stacks {
        item: QueueItemId,
        branch: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pull_request: Option<PullRequestRef>,
        /// Merged or closed unmerged since: the item is for the base then.
        #[serde(default)]
        merged: bool,
        #[serde(default)]
        closed: bool,
    },
    /// The item only waits for its result and starts from the base: it
    /// delivered no branch of its own, is in another repository, or had
    /// merged by the time the item started.
    Waits { item: QueueItemId },
    /// Decided when the item starts, from what the dependency delivered.
    Undecided { item: QueueItemId },
}

impl DependencyLink {
    /// The dependency's id.
    pub fn item(&self) -> &QueueItemId {
        match self {
            Self::Stacks { item, .. } | Self::Waits { item } | Self::Undecided { item } => item,
        }
    }

    /// One line for an operator: "stacks on PR #12 …" or "waits for qi_… …".
    pub fn describe(&self) -> String {
        match self {
            Self::Stacks {
                item,
                branch,
                pull_request,
                merged,
                closed,
            } => {
                let on = match pull_request {
                    Some(pr) => format!("PR #{} ({item}, `{branch}`)", pr.number),
                    None => format!("{item}'s branch `{branch}`"),
                };
                let settled = match (merged, closed) {
                    (true, _) => "; merged, so it is for the base now",
                    (false, true) => "; closed unmerged, so it is for the base now",
                    (false, false) => "",
                };
                format!("stacks on {on}{settled}")
            }
            Self::Waits { item } => {
                format!("waits for {item}: starts from the base, builds on none of its code")
            }
            Self::Undecided { item } => format!(
                "waits for {item}; whether it stacks on its code is decided when this item starts"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_reads_as_stacking_or_waiting() {
        let item = QueueItemId::parse("qi_01M8VAA8YF1GKZT3M7S40HXG7S").unwrap();
        let pr = PullRequestRef::from_url("https://github.com/o/r/pull/12");
        let stacks = DependencyLink::Stacks {
            item: item.clone(),
            branch: "archon/x".into(),
            pull_request: pr,
            merged: false,
            closed: false,
        };
        assert!(stacks.describe().starts_with("stacks on PR #12 (qi_"));
        let waits = DependencyLink::Waits { item: item.clone() };
        assert!(waits.describe().starts_with("waits for qi_"));
        assert_eq!(waits.item(), &item);
        let json = serde_json::to_value(&stacks).unwrap();
        assert_eq!(json["kind"], "stacks");
        assert_eq!(
            serde_json::from_value::<DependencyLink>(json).unwrap(),
            stacks
        );
    }
}
