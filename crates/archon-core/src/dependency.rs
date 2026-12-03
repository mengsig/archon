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
        /// Merged or closed unmerged since: a parent open no more.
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
    /// Not known: the item's branch forked before Archon recorded what a
    /// branch builds on. A fresh retry forks a new branch and decides it.
    Unrecorded { item: QueueItemId },
}

impl DependencyLink {
    /// The dependency's id.
    pub fn item(&self) -> &QueueItemId {
        match self {
            Self::Stacks { item, .. }
            | Self::Waits { item }
            | Self::Undecided { item }
            | Self::Unrecorded { item } => item,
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
                // Where the item is for now is said once, by `starts_from`.
                let settled = match (merged, closed) {
                    (true, _) => "; merged since",
                    (false, true) => "; closed unmerged since",
                    (false, false) => "",
                };
                format!("stacks on {on}{settled}")
            }
            Self::Waits { item } => format!("waits for {item}: builds on none of its code"),
            Self::Undecided { item } => format!(
                "waits for {item}; whether it stacks on its code is decided when this item starts"
            ),
            Self::Unrecorded { item } => format!(
                "waited for {item}; whether its branch builds on that code was never recorded"
            ),
        }
    }

    /// Where an item with these `links` starts, said once for all of them:
    /// that nothing recorded says, when one is unrecorded; else the first open
    /// branch it stacks on, as its own branch does, else the base. `None` with
    /// no dependency.
    pub fn starts_from(links: &[Self]) -> Option<String> {
        if links.is_empty() {
            return None;
        }
        if links.iter().any(|l| matches!(l, Self::Unrecorded { .. })) {
            let text = "forked before Archon recorded what a branch builds on: retry it fresh \
                        to fork a new branch that records it";
            return Some(text.to_owned());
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
        assert!(closed.describe().ends_with("; closed unmerged since"));
        assert!(!closed.describe().contains("base"), "the base is said once");
        let settled = DependencyLink::starts_from(&[closed.clone(), waits.clone()]).unwrap();
        assert!(settled.starts_with("is for the base"), "{settled}");
        // One parent settled, one open: the item is still for the open one, not the base.
        let partly = [closed, local.clone()];
        assert!(partly.iter().all(|l| !l.describe().contains("base")));
        assert_eq!(
            DependencyLink::starts_from(&partly).as_deref(),
            Some(on.as_str())
        );
        let only_waits = DependencyLink::starts_from(std::slice::from_ref(&waits));
        assert_eq!(only_waits.as_deref(), Some("starts from the base"));
        assert_eq!(DependencyLink::starts_from(&[]), None);
    }

    #[test]
    fn an_unrecorded_branch_claims_no_stack_and_no_base() {
        let (stacked, other) = (QueueItemId::new(), QueueItemId::new());
        let row = DependencyLink::Stacks {
            item: stacked,
            branch: "archon/old".into(),
            pull_request: None,
            merged: true,
            closed: false,
        };
        let unknown = DependencyLink::Unrecorded {
            item: other.clone(),
        };
        assert_eq!(unknown.item(), &other);
        let said = unknown.describe();
        assert!(said.contains("never recorded"), "{said}");
        assert!(
            !said.contains("stacks on") && !said.contains("base"),
            "{said}"
        );
        let json = serde_json::to_value(&unknown).unwrap();
        assert_eq!(json["kind"], "unrecorded");
        let from = DependencyLink::starts_from(&[row.clone(), unknown.clone()]).unwrap();
        assert!(from.contains("retry it fresh"), "{from}");
        assert!(!from.contains("is for the base"), "{from}");
        // An open row beside it claims no start either: the other is unknown.
        let DependencyLink::Stacks { item, branch, .. } = row else {
            panic!("a stack row");
        };
        let open = DependencyLink::Stacks {
            item,
            branch,
            pull_request: None,
            merged: false,
            closed: false,
        };
        let beside = DependencyLink::starts_from(&[unknown, open]).unwrap();
        assert_eq!(beside, from, "no start is claimed from the open row");
    }
}
