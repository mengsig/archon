//! Ask the coverage gate which new passes would settle a repair's carried evidence.

use std::collections::BTreeSet;
use std::sync::Arc;

use archon_core::error::ArchonError;
use archon_pipeline::Refusal;

use super::{Ancestry, FindingClaims, OpenBlocker, Placed, counted, passing_probe};

pub(in crate::executor::review) enum Missing {
    Whole(u32, Vec<OpenBlocker>),
    Delta(String, Vec<OpenBlocker>),
    Blocked(Refusal),
}

pub(in crate::executor::review) fn outstanding(
    history: &mut impl Ancestry,
    placed: &[Placed],
    head: &str,
    owed: u32,
) -> Result<Missing, ArchonError> {
    assert!(owed > 0, "a repair asks only for required review");
    assert!(
        placed.iter().all(|read| !read.named),
        "the repair starts with carried reads"
    );
    if let Some((base, blockers)) = shortest_delta(history, placed, head, owed)? {
        return Ok(Missing::Delta(base, blockers));
    }
    let mut with_new = placed.to_vec();
    for count in 1..=owed {
        let agent = format!("archon-repair-read-{count}");
        assert!(!placed.iter().any(|read| read.agent == agent));
        with_new.insert(0, passing_probe(&agent, head, None));
        match if_review_passes(history, &mut with_new, head, owed)? {
            Ok(blockers) => return Ok(Missing::Whole(count, blockers)),
            Err(refusal) if count == owed => return Ok(Missing::Blocked(refusal)),
            Err(_) => {}
        }
    }
    unreachable!("the review requires at least one read")
}

fn shortest_delta(
    history: &mut impl Ancestry,
    placed: &[Placed],
    head: &str,
    owed: u32,
) -> Result<Option<(String, Vec<OpenBlocker>)>, ArchonError> {
    assert!(owed > 0);
    let bases: BTreeSet<&str> = placed
        .iter()
        .filter(|read| read.carried && read.scope_known && !read.superseded && read.head != head)
        .map(|read| read.head.as_str())
        .collect();
    if bases.is_empty() {
        return Ok(None);
    }
    let agent = "archon-repair-delta";
    assert!(!placed.iter().any(|read| read.agent == agent));
    let mut with_new = placed.to_vec();
    with_new.insert(0, passing_probe(agent, head, None));
    let mut latest: Option<(&str, Vec<OpenBlocker>)> = None;
    for base in bases {
        if let Some((best, _)) = &latest
            && !history.holds(best, base)?
        {
            continue;
        }
        with_new[0].base = Some(base.to_owned());
        if let Ok(blockers) = if_review_passes(history, &mut with_new, head, owed)? {
            latest = Some((base, blockers));
        }
    }
    Ok(latest.map(|(base, blockers)| (base.to_owned(), blockers)))
}

/// A proposed first reader may confirm blockers that its scope reads past.
/// The actual reviewer must check each fix and report its verdict independently.
fn if_review_passes(
    history: &mut impl Ancestry,
    placed: &mut [Placed],
    head: &str,
    owed: u32,
) -> Result<Result<Vec<OpenBlocker>, Refusal>, ArchonError> {
    let probe = &placed[0];
    assert!(probe.named && probe.pass && probe.head == head);
    assert!(probe.claims.resolved.is_empty());
    let Err(mut refusal) = counted(history, placed, head, owed)? else {
        return Ok(Ok(Vec::new()));
    };
    let Some(decisions) = &mut refusal.review_decisions else {
        return Ok(Err(refusal));
    };
    if decisions.open.is_empty() {
        return Ok(Err(refusal));
    }
    let confirmations = FindingClaims {
        resolved: decisions
            .open
            .iter()
            .map(|blocker| blocker.id.clone())
            .collect(),
        open: Some(BTreeSet::new()),
        ..FindingClaims::default()
    };
    let unconfirmed = std::mem::replace(&mut placed[0].claims, Arc::new(confirmations));
    let tested = counted(history, placed, head, owed);
    placed[0].claims = unconfirmed;
    Ok(match tested? {
        Ok(_) => Ok(std::mem::take(&mut decisions.open)),
        Err(_) => Err(refusal),
    })
}
