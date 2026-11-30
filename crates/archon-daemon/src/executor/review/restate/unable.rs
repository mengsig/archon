//! Which reviewer replaces which one that could not run. Aether does not say
//! what a new reviewer replaces, so a reviewer the lead delegated after a
//! failure was read stands for its replacement: one that could not run either
//! ends the stage, and one with a readable verdict closes it. A reviewer
//! delegated before that read is a parallel one, with its own replacement.

use serde::{Deserialize, Serialize};

/// The reviewers that could not run one stage attempt records; later ones are left to the gate.
pub(super) const MAX_UNABLE: usize = 8;

/// A reviewer of one stage attempt that could not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Unable {
    agent: String,
    /// How many children its lead had when it was read; one created later replaces it.
    seen: usize,
    /// Whether it was itself a replacement, so the stage ends.
    ends: bool,
    /// The later reviewer, readable or not, that replaced it.
    replaced_by: Option<String>,
}

/// What a lead is told about a reviewer that could not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Told {
    /// Replace it once.
    Retry,
    /// Its replacement could not run either: stop as reviewer infrastructure.
    Stop,
    /// The lead was told to stop already, or too many could not run: nothing more.
    Gate,
}

/// Record `agent`, created `at`-th among the `seen` children its lead has
/// now, as unable to run in `list`; what its lead is told. A replay reads as first told.
pub(super) fn record_unable(
    list: &mut Vec<Unable>,
    agent: &str,
    (at, seen): (usize, usize),
) -> Told {
    assert!(at < seen, "the reviewer is among its lead's children");
    assert!(list.len() <= MAX_UNABLE, "the record is bounded");
    if let Some(told) = list.iter().find(|u| u.agent == agent) {
        return if told.ends { Told::Stop } else { Told::Retry };
    }
    if list.len() == MAX_UNABLE || list.iter().any(|u| u.ends) {
        return Told::Gate;
    }
    let replaced = list
        .iter_mut()
        .find(|u| u.replaced_by.is_none() && at >= u.seen);
    let ends = replaced.is_some();
    if let Some(earlier) = replaced {
        earlier.replaced_by = Some(agent.to_owned());
    }
    list.push(Unable {
        agent: agent.to_owned(),
        seen,
        ends,
        replaced_by: None,
    });
    if ends { Told::Stop } else { Told::Retry }
}

/// Record that `agent`, created `at`-th, gave a readable verdict: it replaced
/// the earliest failure read before it was created. Whether `list` changed.
pub(super) fn record_readable(list: &mut [Unable], agent: &str, at: usize) -> bool {
    assert!(list.len() <= MAX_UNABLE, "the record is bounded");
    let by = Some(agent.to_owned());
    // A replayed verdict closes nothing more.
    if list.iter().any(|u| u.replaced_by == by || u.agent == agent) {
        return false;
    }
    let Some(earlier) = list
        .iter_mut()
        .find(|u| u.replaced_by.is_none() && at >= u.seen)
    else {
        return false;
    };
    earlier.replaced_by = by;
    assert!(
        !earlier.ends,
        "the lead was told to stop, not to replace it"
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lone reviewer's replacement that cannot run ends the stage, once.
    #[test]
    fn a_failed_replacement_ends_the_stage() {
        let mut list = Vec::new();
        assert_eq!(record_unable(&mut list, "agt_a", (0, 1)), Told::Retry);
        assert_eq!(record_unable(&mut list, "agt_a2", (1, 2)), Told::Stop);
        assert_eq!(
            record_unable(&mut list, "agt_a", (0, 2)),
            Told::Retry,
            "a replay"
        );
        assert_eq!(
            record_unable(&mut list, "agt_a2", (1, 2)),
            Told::Stop,
            "a replay"
        );
        assert_eq!(record_unable(&mut list, "agt_x", (2, 3)), Told::Gate);
    }

    /// Parallel reads that cannot run each get a replacement, and the first
    /// replacement that cannot run ends the stage whatever else was read.
    #[test]
    fn parallel_reads_each_get_one_replacement() {
        let mut list = Vec::new();
        assert_eq!(record_unable(&mut list, "agt_a", (0, 2)), Told::Retry);
        assert_eq!(
            record_unable(&mut list, "agt_b", (1, 2)),
            Told::Retry,
            "a peer"
        );
        assert!(record_readable(&mut list, "agt_b2", 3), "it replaced one");
        assert!(
            !record_readable(&mut list, "agt_b2", 3),
            "a replay closes no other"
        );
        assert_eq!(record_unable(&mut list, "agt_a2", (2, 4)), Told::Stop);
    }

    /// A readable verdict closes one failure, never the record: a later
    /// round's failure is replaced once, and its replacement's failure ends it.
    #[test]
    fn a_readable_verdict_closes_only_the_failure_it_replaced() {
        let mut list = Vec::new();
        assert_eq!(record_unable(&mut list, "agt_a", (0, 1)), Told::Retry);
        assert!(
            !record_readable(&mut list, "agt_peer", 0),
            "read before it failed"
        );
        assert!(record_readable(&mut list, "agt_a2", 1));
        assert_eq!(record_unable(&mut list, "agt_r", (2, 3)), Told::Retry);
        assert_eq!(record_unable(&mut list, "agt_r2", (3, 4)), Told::Stop);
    }
}
