//! Telling Archon the trial's real time limit: the item `deadline` that
//! protocol 27 added (`update_item`). The bench kills a trial at its own
//! wall limit; without this the stage agents plan against their stage window.

use std::time::Duration;

use archon_core::Timestamp;
use archon_core::protocol::{ItemPatch, Request};
use archon_core::queue::QueueItem;
use serde::{Deserialize, Serialize};

/// First daemon protocol whose items carry a `deadline`; an older archond
/// drops the field silently, so support is read from the protocol, not a refusal.
pub const DEADLINE_PROTOCOL: u32 = 27;

/// How long before the kill the item deadline falls. Hand-off (Aether
/// stopping agents, archond recording state) must finish before the bench
/// cancels the fleet; the stage contract already keeps its own reserve
/// (a fifth of the window, at least 10 minutes) inside the deadline.
pub const HANDOFF_MARGIN: Duration = Duration::from_secs(120);

/// What the trial told Archon about its limit, kept in the results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchonLimit {
    /// Whether the item deadline was passed to the daemon.
    pub passed: bool,
    /// Seconds from the trial start to the passed deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_secs: Option<u64>,
    /// Items first seen live after the deadline passed, so never bounded by it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unbounded_items: u32,
    /// The daemon's protocol; below [`DEADLINE_PROTOCOL`] nothing is passed.
    pub protocol: u32,
}

impl ArchonLimit {
    pub fn for_daemon(protocol: u32, timeout: Duration) -> Self {
        let supported = supports_deadline(protocol);
        Self {
            passed: supported,
            deadline_secs: supported.then(|| deadline_offset(timeout).as_secs()),
            unbounded_items: 0,
            protocol,
        }
    }
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

pub fn supports_deadline(protocol: u32) -> bool {
    protocol >= DEADLINE_PROTOCOL
}

/// The margin, never more than a quarter of the limit so a short trial
/// still gets a deadline ahead of its start.
pub fn handoff_margin(timeout: Duration) -> Duration {
    HANDOFF_MARGIN.min(timeout / 4)
}

/// The deadline's distance from the trial start.
pub fn deadline_offset(timeout: Duration) -> Duration {
    assert!(!timeout.is_zero(), "a trial has a time limit");
    let offset = timeout - handoff_margin(timeout);
    assert!(offset < timeout, "the deadline falls before the kill");
    offset
}

pub fn deadline_at(start: Timestamp, timeout: Duration) -> Timestamp {
    let offset = chrono::Duration::from_std(deadline_offset(timeout)).expect("a sane limit");
    start + offset
}

/// The update to send for `item`, if it is not yet bounded by `deadline`.
/// An earlier deadline the orchestrator set itself stays.
pub fn limit_request(item: &QueueItem, deadline: Timestamp) -> Option<Request> {
    if item.state.is_terminal() || item.deadline.is_some_and(|set| set <= deadline) {
        return None;
    }
    Some(Request::UpdateItem {
        item: item.id.clone(),
        patch: ItemPatch {
            deadline: Some(deadline),
            ..ItemPatch::default()
        },
    })
}
