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
    /// The item only waits for its result and builds on none of its code: it
    /// delivered no branch of its own, is in another repository, had merged
    /// by the time the item started, or the item checks no branch out.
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
                let on = stacked_on(item, branch, pull_request.as_ref());
                let settled = match (merged, closed) {
                    (true, _) => "; merged, so it is for the base now",
                    (false, true) => "; closed unmerged, so it is for the base now",
                    (false, false) => "",
                };
                format!("stacks on {on}{settled}")
            }
            Self::Waits { item } => format!("waits for {item}: builds on none of its code"),
            Self::Undecided { item } => format!(
                "waits for {item}; whether it stacks on its code is decided when this item starts"
            ),
        }
    }

    /// Where an item with these `links` starts, said once for all of them:
    /// the first open branch it stacks on, as its own branch does, else the
    /// base. `None` with no dependency.
    pub fn starts_from(links: &[Self]) -> Option<String> {
        if links.is_empty() {
            return None;
        }
        if let Some(on) = links.iter().find_map(Self::open_stack) {
            return Some(format!("starts from {on}"));
        }
        let undecided = links.iter().any(|l| matches!(l, Self::Undecided { .. }));
        let settled = links.iter().any(|l| matches!(l, Self::Stacks { .. }));
        Some(
            match (undecided, settled) {
                (true, _) => "starts from the base unless it stacks on a dependency when it starts",
                (false, true) => "is for the base: each branch it stacked on has settled",
                (false, false) => "starts from the base",
            }
            .to_owned(),
        )
    }

    /// What an open stack parent's link names, `None` for any other link.
    fn open_stack(&self) -> Option<String> {
        match self {
            Self::Stacks {
                item,
                branch,
                pull_request,
                merged: false,
                closed: false,
            } => Some(stacked_on(item, branch, pull_request.as_ref())),
            _ => None,
        }
    }
}

fn stacked_on(item: &QueueItemId, branch: &str, pull_request: Option<&PullRequestRef>) -> String {
    match pull_request {
        Some(pr) => format!("PR #{} ({item}, `{branch}`)", pr.number),
        None => format!("{item}'s branch `{branch}`"),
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
        assert!(!waits.describe().contains("base"), "the base is said once");
        assert_eq!(waits.item(), &item);
        let json = serde_json::to_value(&stacks).unwrap();
        assert_eq!(json["kind"], "stacks");
        assert_eq!(
            serde_json::from_value::<DependencyLink>(json).unwrap(),
            stacks
        );
    }

    #[test]
    fn mixed_links_say_where_the_item_starts_once() {
        let (stacked, waited) = (QueueItemId::new(), QueueItemId::new());
        let local = DependencyLink::Stacks {
            item: stacked.clone(),
            branch: "archon/local".into(),
            pull_request: None,
            merged: false,
            closed: false,
        };
        let waits = DependencyLink::Waits { item: waited };
        let mixed = DependencyLink::starts_from(&[waits.clone(), local.clone()]);
        let on = format!("starts from {stacked}'s branch `archon/local`");
        assert_eq!(mixed.as_deref(), Some(on.as_str()));
        assert_eq!(
            local.describe(),
            format!("stacks on {stacked}'s branch `archon/local`")
        );
        let closed = DependencyLink::Stacks {
            item: stacked.clone(),
            branch: "archon/local".into(),
            pull_request: None,
            merged: false,
            closed: true,
        };
        assert!(
            closed
                .describe()
                .ends_with("; closed unmerged, so it is for the base now")
        );
        let settled = DependencyLink::starts_from(&[closed, waits.clone()]).unwrap();
        assert!(settled.starts_with("is for the base"), "{settled}");
        let only_waits = DependencyLink::starts_from(std::slice::from_ref(&waits));
        assert_eq!(only_waits.as_deref(), Some("starts from the base"));
        assert_eq!(DependencyLink::starts_from(&[]), None);
    }
}
