//! Which reviewer replaces which one that could not run. Aether does not say
//! what a new reviewer replaces, so a reviewer the lead delegated after a
//! failure settled stands for its replacement: one that could not run either
//! ends the stage, and one with a readable verdict closes it. A reviewer
//! delegated before that read is a parallel one, with its own replacement.

use serde::{Deserialize, Serialize};

use super::super::SettlementBoundary;

/// How many unavailable reviewers get a replacement opportunity.
pub(super) const MAX_UNABLE: usize = 8;

pub(super) fn exhausted(list: &[Unable]) -> bool {
    exhausted_by(list).is_some()
}

pub(super) fn exhausted_by(list: &[Unable]) -> Option<&str> {
    list.iter()
        .find(|entry| entry.ends)
        .map(|entry| entry.agent.as_str())
}

/// A reviewer of one stage attempt that could not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Stored")]
pub(super) struct Unable {
    agent: String,
    /// How many children its lead had when it settled; one created later replaces it.
    seen: usize,
    /// Reviewers present at that boundary, whose identities survive changes in position.
    #[serde(skip_serializing_if = "Option::is_none")]
    before_settlement: Option<Vec<String>>,
    /// Whether it was itself a replacement, so the stage ends.
    ends: bool,
    /// The later reviewer, readable or not, that replaced it.
    replaced_by: Option<String>,
}

/// An entry as stored: this record, or an earlier archond's agent, or agent and model.
#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Chain {
        agent: String,
        seen: usize,
        #[serde(default)]
        before_settlement: Option<Vec<String>>,
        ends: bool,
        replaced_by: Option<String>,
    },
    Agent(String),
    AgentOnModel(String, serde::de::IgnoredAny),
}

impl From<Stored> for Unable {
    /// An earlier archond kept no `seen`: any later failure replaces its entry and stops the stage.
    fn from(stored: Stored) -> Self {
        let (agent, seen, before_settlement, ends, replaced_by) = match stored {
            Stored::Chain {
                agent,
                seen,
                before_settlement,
                ends,
                replaced_by,
            } => (agent, seen, before_settlement, ends, replaced_by),
            Stored::Agent(agent) | Stored::AgentOnModel(agent, _) => (agent, 0, None, false, None),
        };
        Self {
            agent,
            seen,
            before_settlement,
            ends,
            replaced_by,
        }
    }
}

impl Unable {
    fn can_be_replaced_by(&self, agent: &str, at: usize) -> bool {
        self.replaced_by.is_none()
            && self
                .before_settlement
                .as_ref()
                .map_or(at >= self.seen, |before| {
                    !before.iter().any(|known| known == agent)
                })
    }
}

/// What a lead is told about a reviewer that could not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Told {
    /// Replace it once.
    Retry,
    /// Its replacement, or one past [`MAX_UNABLE`], could not run either: stop as reviewer infrastructure.
    Stop,
    /// The lead was told to stop already: nothing more.
    Gate,
}

/// Record `agent`, created `at`-th among the `seen` children its lead had when
/// it settled, as unable to run in `list`; what its lead is told. A replay reads as first told.
pub(super) fn record_unable(
    list: &mut Vec<Unable>,
    agent: &str,
    (at, seen): (usize, usize),
    before_settlement: Option<Vec<String>>,
) -> Told {
    assert!(at < seen, "the reviewer is among its lead's children");
    assert!(!agent.is_empty(), "a reviewer's agent id");
    assert!(
        before_settlement
            .as_ref()
            .is_none_or(|before| before.iter().any(|id| id == agent))
    );
    if let Some(told) = list.iter().find(|u| u.agent == agent) {
        return if told.ends {
            Told::Stop
        } else if exhausted(list) {
            Told::Gate
        } else {
            Told::Retry
        };
    }
    if exhausted(list) {
        return Told::Gate;
    }
    let full = list.len() >= MAX_UNABLE;
    let replaced = list.iter_mut().find(|u| u.can_be_replaced_by(agent, at));
    let ends = full || replaced.is_some();
    if let Some(earlier) = replaced {
        earlier.replaced_by = Some(agent.to_owned());
    }
    list.push(Unable {
        agent: agent.to_owned(),
        seen,
        before_settlement,
        ends,
        replaced_by: None,
    });
    assert!(
        list.len() <= MAX_UNABLE + 1,
        "the record includes at most one stop"
    );
    if ends { Told::Stop } else { Told::Retry }
}

pub(super) struct Observation<'a> {
    pub agent: &'a str,
    pub at: usize,
    pub unavailable_at: Option<SettlementBoundary>,
}

pub(super) fn reviewers_before(order: &[(usize, &str)], seen: usize) -> Vec<String> {
    assert!(order.windows(2).all(|pair| pair[0].0 < pair[1].0));
    order
        .iter()
        .take_while(|(at, _)| *at < seen)
        .map(|(_, id)| (*id).to_owned())
        .collect()
}

/// Reclassify visible failures with all available predecessors, preserving earlier
/// entries for children Aether can no longer show and any terminal decision.
pub(super) fn reconcile(
    list: &mut Vec<Unable>,
    observed: &[Observation<'_>],
    order: &[(usize, &str)],
) -> bool {
    assert!(observed.windows(2).all(|pair| pair[0].at < pair[1].at));
    if observed.is_empty() || exhausted(list) {
        return false;
    }
    let prior = list.clone();
    let showed = |agent: &str| observed.iter().any(|o| agent == o.agent);
    list.retain(|entry| !showed(&entry.agent));
    for case in observed {
        assert!(!case.agent.is_empty());
        if let Some(boundary) = case.unavailable_at {
            let earlier = prior.iter().find(|entry| entry.agent == case.agent);
            let seen = match boundary {
                SettlementBoundary::Measured(seen) => seen,
                SettlementBoundary::Snapshot(seen) => {
                    earlier.map_or(seen, |entry| seen.min(entry.seen).max(case.at + 1))
                }
            };
            let measured = matches!(boundary, SettlementBoundary::Measured(_));
            let before = earlier
                .filter(|_| !measured)
                .and_then(|entry| entry.before_settlement.clone())
                .unwrap_or_else(|| reviewers_before(order, seen));
            if record_unable(list, case.agent, (case.at, seen), Some(before)) == Told::Stop {
                break;
            }
            preserve_closure(list, (case.agent, measured), earlier, observed);
        } else {
            record_readable(list, case.agent, case.at);
        }
    }
    prior != *list
}

fn preserve_closure(
    list: &mut [Unable],
    (agent, measured): (&str, bool),
    earlier: Option<&Unable>,
    observed: &[Observation<'_>],
) {
    let Some(earlier) = earlier else {
        return;
    };
    let Some(by) = &earlier.replaced_by else {
        return;
    };
    let legacy_snapshot = !measured && earlier.before_settlement.is_none();
    if !legacy_snapshot && observed.iter().any(|case| case.agent == by) {
        return;
    }
    let current = list.last_mut().expect("the failure was replayed");
    assert_eq!(current.agent, agent);
    assert_ne!(current.agent, *by);
    if measured
        && current
            .before_settlement
            .as_ref()
            .is_some_and(|before| before.contains(by))
    {
        return;
    }
    if legacy_snapshot {
        // Pruning can shift snapshot positions. Carry the original boundary until measured.
        current.seen = earlier.seen;
        current.before_settlement = None;
    }
    current.replaced_by = Some(by.clone());
}

/// Record that `agent`, created `at`-th, gave a readable verdict: it replaced
/// the earliest failure read before it was created. Whether `list` changed.
pub(super) fn record_readable(list: &mut [Unable], agent: &str, at: usize) -> bool {
    assert!(!agent.is_empty(), "a reviewer's agent id");
    let by = Some(agent.to_owned());
    // A replayed verdict closes nothing more, and after a stop nothing is replaced.
    let replay = list.iter().any(|u| u.replaced_by == by || u.agent == agent);
    if replay || exhausted(list) {
        return false;
    }
    let Some(earlier) = list.iter_mut().find(|u| u.can_be_replaced_by(agent, at)) else {
        return false;
    };
    earlier.replaced_by = by;
    assert!(
        list.iter()
            .filter(|u| u.replaced_by.as_deref() == Some(agent))
            .count()
            == 1,
        "a readable verdict closes one failure"
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_legacy(list: &mut Vec<Unable>, agent: &str, boundary: (usize, usize)) -> Told {
        record_unable(list, agent, boundary, None)
    }

    /// A lone reviewer's replacement that cannot run ends the stage, once.
    #[test]
    fn a_failed_replacement_ends_the_stage() {
        let mut list = Vec::new();
        assert_eq!(record_legacy(&mut list, "agt_a", (0, 1)), Told::Retry);
        assert_eq!(record_legacy(&mut list, "agt_a2", (1, 2)), Told::Stop);
        assert_eq!(
            record_legacy(&mut list, "agt_a", (0, 2)),
            Told::Gate,
            "an earlier retry no longer applies"
        );
        assert_eq!(
            record_legacy(&mut list, "agt_a2", (1, 2)),
            Told::Stop,
            "a replay"
        );
        assert_eq!(record_legacy(&mut list, "agt_x", (2, 3)), Told::Gate);
    }

    /// Parallel reads that cannot run each get a replacement, and the first
    /// replacement that cannot run ends the stage whatever else was read.
    #[test]
    fn parallel_reads_each_get_one_replacement() {
        let mut list = Vec::new();
        assert_eq!(record_legacy(&mut list, "agt_a", (0, 2)), Told::Retry);
        assert_eq!(
            record_legacy(&mut list, "agt_b", (1, 2)),
            Told::Retry,
            "a peer"
        );
        assert!(record_readable(&mut list, "agt_b2", 3), "it replaced one");
        assert!(
            !record_readable(&mut list, "agt_b2", 3),
            "a replay closes no other"
        );
        assert_eq!(record_legacy(&mut list, "agt_a2", (2, 4)), Told::Stop);
    }

    /// A full record lets no failure escape: each one past it stops the stage.
    #[test]
    fn a_failure_past_a_full_record_stops_the_stage() {
        let mut list = Vec::new();
        for at in 0..MAX_UNABLE {
            let agent = format!("agt_{at}");
            let told = record_legacy(&mut list, &agent, (at, MAX_UNABLE));
            assert_eq!(told, Told::Retry, "parallel reads");
        }
        let told = record_legacy(&mut list, "agt_r", (MAX_UNABLE, MAX_UNABLE + 1));
        assert_eq!(told, Told::Stop, "a replacement that failed");
        assert_eq!(list.len(), MAX_UNABLE + 1, "the record keeps the stop");
        assert!(exhausted(&list));
    }

    /// A reviewer read after the lead was told to stop closes nothing.
    #[test]
    fn a_readable_verdict_after_a_stop_changes_nothing() {
        let mut list = Vec::new();
        assert_eq!(record_legacy(&mut list, "agt_a", (0, 1)), Told::Retry);
        assert_eq!(record_legacy(&mut list, "agt_a2", (1, 2)), Told::Stop);
        assert!(!record_readable(&mut list, "agt_c", 2));
        assert_eq!(record_legacy(&mut list, "agt_d", (3, 4)), Told::Gate);
    }

    /// An earlier archond's record reads as failures any later one replaces.
    #[test]
    fn an_earlier_record_reads_as_failures_a_later_one_replaces() {
        for raw in [r#"["agt_a"]"#, r#"[["agt_a","codex/gpt-5"]]"#] {
            let mut list: Vec<Unable> = serde_json::from_str(raw).unwrap();
            assert_eq!(list.len(), 1, "{raw}");
            assert_eq!(
                record_legacy(&mut list, "agt_b", (1, 2)),
                Told::Stop,
                "{raw}"
            );
        }
        let kept = serde_json::to_string(&[Unable::from(Stored::Agent("agt_a".into()))]).unwrap();
        let read: Vec<Unable> = serde_json::from_str(&kept).unwrap();
        assert_eq!(read[0].agent, "agt_a", "the new form reads back");
    }

    /// A readable verdict closes one failure, never the record: a later
    /// round's failure is replaced once, and its replacement's failure ends it.
    #[test]
    fn a_readable_verdict_closes_only_the_failure_it_replaced() {
        let mut list = Vec::new();
        assert_eq!(record_legacy(&mut list, "agt_a", (0, 1)), Told::Retry);
        assert!(
            !record_readable(&mut list, "agt_peer", 0),
            "read before it failed"
        );
        assert!(record_readable(&mut list, "agt_a2", 1));
        assert_eq!(record_legacy(&mut list, "agt_r", (2, 3)), Told::Retry);
        assert_eq!(record_legacy(&mut list, "agt_r2", (3, 4)), Told::Stop);
    }

    #[test]
    fn measured_replay_counts_a_missed_failure_before_a_legacy_reader() {
        let mut list = Vec::new();
        assert_eq!(record_legacy(&mut list, "agt_a", (0, 1)), Told::Retry);
        assert!(record_readable(&mut list, "agt_c", 2));
        let order = [(0, "agt_a"), (1, "agt_b"), (2, "agt_c")];
        let observed = [
            Observation {
                agent: "agt_a",
                at: 0,
                unavailable_at: Some(SettlementBoundary::Measured(1)),
            },
            Observation {
                agent: "agt_b",
                at: 1,
                unavailable_at: Some(SettlementBoundary::Measured(2)),
            },
            Observation {
                agent: "agt_c",
                at: 2,
                unavailable_at: None,
            },
        ];
        assert!(reconcile(&mut list, &observed, &order));
        assert_eq!(exhausted_by(&list), Some("agt_b"));
    }
}
