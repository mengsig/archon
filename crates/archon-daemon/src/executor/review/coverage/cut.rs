//! Find a bounded proof when dropping one lowest-ranked name at a time gets stuck.

use std::collections::BTreeMap;

use archon_core::error::ArchonError;

use super::{
    Ancestry, FindingClaim, Placed, anchored, counted, covers, holding_passes, open_blockers,
    reads_past, whole_reads,
};

pub(super) fn standalone(
    history: &mut impl Ancestry,
    placed: &[Placed],
    (head, owed): (&str, u32),
    preferred: impl Iterator<Item = usize>,
    limit: usize,
) -> Result<Option<Vec<bool>>, ArchonError> {
    assert!(limit > 0 && owed > 0);
    assert!(placed.iter().all(|read| read.named && !read.carried));
    let search = Search {
        placed,
        head,
        owed,
        limit,
        candidates: candidates(placed, preferred, owed as usize),
    };
    let mut decisions = vec![Decision::Available; search.candidates.len()];
    if !search.find(history, &mut decisions)? {
        return Ok(None);
    }
    let mut kept = vec![false; placed.len()];
    for (candidate, decision) in search.candidates.iter().zip(decisions) {
        kept[candidate.at] = decision == Decision::Chosen;
    }
    assert!(kept.iter().filter(|keep| **keep).count() <= limit);
    Ok(Some(kept))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Decision {
    Available,
    Chosen,
    Excluded,
}

struct Candidate {
    at: usize,
    previous_equivalent: Option<usize>,
}

fn candidates(
    placed: &[Placed],
    preferred: impl Iterator<Item = usize>,
    owed: usize,
) -> Vec<Candidate> {
    assert!(owed > 0);
    let mut candidates = Vec::new();
    let mut groups = BTreeMap::new();
    for at in preferred {
        let read = &placed[at];
        // A superseded read supplies no evidence and can introduce another fail to answer.
        if read.superseded {
            continue;
        }
        let mut previous_equivalent = None;
        // Listing IDs are reviewer-specific. Other matching reads need only one ranked prefix.
        if read.claims.listed.is_empty() {
            let key = (
                &read.head,
                &read.base,
                read.scope_known,
                read.pass,
                &read.claims.resolved,
                &read.claims.open,
            );
            let (count, previous) = groups.entry(key).or_insert((0, None));
            let cap = if read.reads_whole() { owed } else { 1 };
            if *count == cap {
                continue;
            }
            previous_equivalent = *previous;
            *previous = Some(candidates.len());
            *count += 1;
        }
        candidates.push(Candidate {
            at,
            previous_equivalent,
        });
    }
    assert!(candidates.len() <= placed.len());
    candidates
}

struct Search<'a> {
    placed: &'a [Placed],
    head: &'a str,
    owed: u32,
    limit: usize,
    candidates: Vec<Candidate>,
}

impl Search<'_> {
    fn find(
        &self,
        history: &mut impl Ancestry,
        decisions: &mut [Decision],
    ) -> Result<bool, ArchonError> {
        assert_eq!(decisions.len(), self.candidates.len());
        let reads = self.selected(decisions);
        assert!(reads.len() <= self.limit);
        let Some(choices) = self.choices(history, &reads, decisions)? else {
            return Ok(true);
        };
        // Each extension must use a choice. Try it under its first chosen witness only.
        for &choice in &choices {
            assert!(decisions[choice] == Decision::Available);
            decisions[choice] = Decision::Chosen;
            if self.find(history, decisions)? {
                return Ok(true);
            }
            decisions[choice] = Decision::Excluded;
        }
        for choice in choices {
            decisions[choice] = Decision::Available;
        }
        Ok(false)
    }

    fn selected(&self, decisions: &[Decision]) -> Vec<Placed> {
        assert_eq!(decisions.len(), self.candidates.len());
        let mut selected: Vec<usize> = self
            .candidates
            .iter()
            .zip(decisions)
            .filter(|(_, decision)| **decision == Decision::Chosen)
            .map(|(candidate, _)| candidate.at)
            .collect();
        selected.sort_unstable();
        assert!(selected.windows(2).all(|pair| pair[0] < pair[1]));
        selected
            .into_iter()
            .map(|at| self.placed[at].clone())
            .collect()
    }

    // None means counted accepted the selection. An empty witness list ends the branch.
    fn choices(
        &self,
        history: &mut impl Ancestry,
        reads: &[Placed],
        decisions: &[Decision],
    ) -> Result<Option<Vec<usize>>, ArchonError> {
        let room = self.limit - reads.len();
        let raw_whole = reads.iter().filter(|read| read.reads_whole()).count();
        let missing_whole = (self.owed as usize).saturating_sub(raw_whole);
        if room < missing_whole {
            return Ok(Some(Vec::new()));
        }
        if room == 0 {
            return Ok(counted(history, reads, self.head, self.owed)?
                .is_err()
                .then(Vec::new));
        }
        let available = self.available(decisions, room == missing_whole);
        if reads.is_empty() {
            return Ok(Some(
                available
                    .into_iter()
                    .filter(|&at| {
                        let read = self.read(at);
                        read.pass && read.head == self.head
                    })
                    .collect(),
            ));
        }
        assert!(reads.iter().any(|read| read.pass && read.head == self.head));
        let anchors = anchored(history, reads)?;
        if anchors.contains(&false) {
            return self
                .anchor_choices(history, reads, &anchors, available)
                .map(Some);
        }
        let current = holding_passes(history, reads, self.head)?;
        if whole_reads(reads, &current).len() < self.owed as usize {
            return self
                .whole_choices(history, reads, &current, available)
                .map(Some);
        }
        if counted(history, reads, self.head, self.owed)?.is_ok() {
            return Ok(None);
        }
        self.failure_choices(history, reads, &current, available)
            .map(Some)
    }

    fn available(&self, decisions: &[Decision], only_whole: bool) -> Vec<usize> {
        assert_eq!(decisions.len(), self.candidates.len());
        let mut available = Vec::new();
        for (at, candidate) in self.candidates.iter().enumerate() {
            if decisions[at] != Decision::Available || (only_whole && !self.read(at).reads_whole())
            {
                continue;
            }
            if let Some(previous) = candidate.previous_equivalent {
                assert!(previous < at, "equivalent readers keep a ranked prefix");
                if decisions[previous] != Decision::Chosen {
                    continue;
                }
            }
            available.push(at);
        }
        available
    }

    fn read(&self, candidate: usize) -> &Placed {
        &self.placed[self.candidates[candidate].at]
    }

    fn anchor_choices(
        &self,
        history: &mut impl Ancestry,
        reads: &[Placed],
        anchored: &[bool],
        available: Vec<usize>,
    ) -> Result<Vec<usize>, ArchonError> {
        assert_eq!(reads.len(), anchored.len());
        assert!(anchored.contains(&false));
        // A path anchoring a selected delta must enter the unanchored selection from outside.
        let bases = reads
            .iter()
            .zip(anchored)
            .filter(|(_, held)| !**held)
            .map(|(read, _)| read.base.as_deref().expect("an unanchored read has a base"))
            .collect::<Vec<_>>();
        let mut choices = Vec::new();
        for at in available {
            for &base in &bases {
                if history.holds(base, &self.read(at).head)? {
                    choices.push(at);
                    break;
                }
            }
        }
        Ok(choices)
    }

    fn whole_choices(
        &self,
        history: &mut impl Ancestry,
        reads: &[Placed],
        current: &[bool],
        available: Vec<usize>,
    ) -> Result<Vec<usize>, ArchonError> {
        assert_eq!(reads.len(), current.len());
        assert!(whole_reads(reads, current).len() < self.owed as usize);
        let mut choices = Vec::new();
        for at in available {
            let read = self.read(at);
            if read.reads_whole() || connects_pass(history, read, reads, current)? {
                choices.push(at);
            }
        }
        Ok(choices)
    }

    fn failure_choices(
        &self,
        history: &mut impl Ancestry,
        reads: &[Placed],
        current: &[bool],
        available: Vec<usize>,
    ) -> Result<Vec<usize>, ArchonError> {
        assert_eq!(reads.len(), current.len());
        assert!(reads.iter().all(|read| !read.superseded));
        let mut best = available.clone();
        for blocker in open_blockers(history, reads, current, self.head)? {
            let fail = reads
                .iter()
                .find(|read| read.agent == blocker.agent)
                .expect("an open blocker belongs to one of the selected fails");
            // A continuation can acquire a different ID as the selection grows.
            let Some(finding) = fail
                .claims
                .listed
                .iter()
                .find(|finding| finding.id == blocker.id && finding.continued.is_none())
            else {
                continue;
            };
            let mut choices = Vec::new();
            // An existing resolver or listing can become usable when another pass holds it.
            let mut may_hold_resolver = false;
            for (read, held) in reads.iter().zip(current) {
                if read.pass && !held && helps_blocker(history, read, fail, finding)? {
                    may_hold_resolver = true;
                    break;
                }
            }
            for &at in &available {
                let read = self.read(at);
                if helps_blocker(history, read, fail, finding)?
                    || (may_hold_resolver && connects_pass(history, read, reads, current)?)
                {
                    choices.push(at);
                }
            }
            if choices.len() < best.len() {
                best = choices;
                if best.is_empty() {
                    break;
                }
            }
        }
        Ok(best)
    }
}

fn connects_pass(
    history: &mut impl Ancestry,
    read: &Placed,
    selected: &[Placed],
    current: &[bool],
) -> Result<bool, ArchonError> {
    assert_eq!(selected.len(), current.len());
    assert!(!read.superseded);
    if read.pass {
        for (other, held) in selected.iter().zip(current) {
            if other.pass && !held && covers(history, read, &other.head)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn helps_blocker(
    history: &mut impl Ancestry,
    read: &Placed,
    fail: &Placed,
    finding: &FindingClaim,
) -> Result<bool, ArchonError> {
    assert!(!fail.pass && !fail.superseded);
    assert!(finding.continued.is_none() && finding.blocking);
    Ok(read.claims.resolved.contains(&finding.id)
        || read.claims.lists(&finding.id)
        || read.claims.explicitly_open(&finding.id)
        || (read.pass && finding.path.is_some() && reads_past(history, read, fail)?))
}
