//! Whether a review's `resolved_findings` confirmation resolves a blocker, and,
//! for each blocker still open, what the confirmation lacks, named so the lead
//! can supply it instead of asking again.

use archon_core::error::ArchonError;

use super::{Ancestry, OpenBlocker, Placed, answers, covers, listing_not_read_past, short};

/// How many IDs a pass's `resolved_findings` is quoted with.
const SHOWN_IDS: usize = 3;

/// What keeps one review's confirmation of a blocker from resolving it.
#[derive(Debug, Clone, Copy)]
pub(super) enum Gap<'a> {
    /// The branch no longer holds the commit it read.
    Superseded,
    /// A pass of an earlier head that no later pass read past.
    Unheld,
    /// It read the head that failed, a commit not after it, or, when the
    /// failing head was rewritten away, less than the whole change.
    NotAfter,
    /// This read lists the finding open at a head the confirmation did not read past.
    Relisted(&'a Placed),
    /// Its delta starts after the failing head and after every later listing of
    /// the finding, so it did not read every commit since the finding was last open.
    FromAfter,
}

/// What keeps `read`'s confirmation of `id`, which `fail` listed, from resolving
/// it among `reads`, `held` marking a pass that holds for the head; `None` when nothing does.
pub(super) fn gap<'a>(
    history: &mut impl Ancestry,
    (reads, current): (&'a [Placed], &[bool]),
    (read, held): (&Placed, bool),
    (fail, id): (&Placed, &str),
) -> Result<Option<Gap<'a>>, ArchonError> {
    assert!(!fail.pass, "a blocker is a fail's");
    assert!(
        read.claims.resolved.contains(id),
        "only a stated confirmation is judged"
    );
    assert!(read.pass || !held, "only a pass holds");
    if read.superseded {
        return Ok(Some(Gap::Superseded));
    }
    if read.pass && !held {
        return Ok(Some(Gap::Unheld));
    }
    let whole = held && read.reads_whole() && answers(history, read, fail)?;
    let later =
        !fail.superseded && read.head != fail.head && history.holds(&fail.head, &read.head)?;
    if !whole && !later {
        return Ok(Some(Gap::NotAfter));
    }
    if let Some(relisted) = listing_not_read_past(history, reads, current, read, id)? {
        return Ok(Some(Gap::Relisted(relisted)));
    }
    let from_listing = reads_from_a_listing(history, (reads, current), read, (fail, id))?;
    Ok((!from_listing).then_some(Gap::FromAfter))
}

/// Whether `read` read every commit after `fail`'s head, or after the head of a
/// later read that lists `id` open, so no commit since it was open went unread.
fn reads_from_a_listing(
    history: &mut impl Ancestry,
    (reads, current): (&[Placed], &[bool]),
    read: &Placed,
    (fail, id): (&Placed, &str),
) -> Result<bool, ArchonError> {
    assert_eq!(reads.len(), current.len(), "one mark per read");
    assert!(fail.claims.lists(id), "the fail lists its blocker");
    if covers(history, read, &fail.head)? {
        return Ok(true);
    }
    for (other, held) in reads.iter().zip(current) {
        if other.superseded || (other.pass && !held) || !other.claims.holds_open(id) {
            continue;
        }
        if covers(history, read, &other.head)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Why each `open` blocker is open among `reads`, blockers with one reason
/// grouped: "`A:1`, `A:2`: <reason>; `A:3`: <reason>".
pub(super) fn reasons(
    history: &mut impl Ancestry,
    (reads, current): (&[Placed], &[bool]),
    open: &[OpenBlocker],
) -> Result<String, ArchonError> {
    assert!(!open.is_empty(), "only an open blocker has a reason");
    assert_eq!(reads.len(), current.len(), "one mark per read");
    let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
    for blocker in open {
        let why = why_open(history, (reads, current), blocker)?;
        let id = format!("`{}`", blocker.id);
        match grouped.iter_mut().find(|(said, _)| *said == why) {
            Some((_, ids)) => ids.push(id),
            None => grouped.push((why, vec![id])),
        }
    }
    let ids: usize = grouped.iter().map(|(_, ids)| ids.len()).sum();
    assert_eq!(ids, open.len(), "each open blocker has one reason");
    let each = grouped
        .iter()
        .map(|(why, ids)| format!("{}: {why}", ids.join(", ")));
    Ok(each.collect::<Vec<_>>().join("; "))
}

/// Why no read of `reads` confirmed `blocker`: the first confirmation's gap, else
/// the passes that read past its fail without confirming it in `resolved_findings`.
fn why_open(
    history: &mut impl Ancestry,
    (reads, current): (&[Placed], &[bool]),
    blocker: &OpenBlocker,
) -> Result<String, ArchonError> {
    let id = blocker.id.as_str();
    let fail = reads
        .iter()
        .find(|read| !read.pass && read.agent == blocker.agent && read.head == blocker.head)
        .expect("an open blocker's fail is among the reads");
    for (read, held) in reads.iter().zip(current) {
        if !read.claims.resolved.contains(id) {
            continue;
        }
        if let Some(gap) = gap(history, (reads, current), (read, *held), (fail, id))? {
            return Ok(described(gap, read, fail));
        }
    }
    unlisted(history, (reads, current), fail)
}

/// The passes that hold and read past `fail`, none of which lists its blocker.
fn unlisted(
    history: &mut impl Ancestry,
    (reads, current): (&[Placed], &[bool]),
    fail: &Placed,
) -> Result<String, ArchonError> {
    assert!(!fail.pass, "a blocker is a fail's");
    let mut passes = Vec::new();
    for (read, held) in reads.iter().zip(current) {
        if *held && answers(history, read, fail)? {
            passes.push(passed(read));
        }
    }
    if passes.is_empty() {
        return Ok(format!(
            "no pass that read past {} lists it in `resolved_findings`",
            short(&fail.head)
        ));
    }
    Ok(format!(
        "{} without confirming it in `resolved_findings`",
        passes.join(" and ")
    ))
}

/// What `pass` read, and which IDs its `resolved_findings` gave, so a mistyped one shows.
fn passed(pass: &Placed) -> String {
    assert!(pass.pass && !pass.superseded, "a pass that holds");
    let listed: Vec<&str> = pass.claims.resolved.iter().map(String::as_str).collect();
    let mut said = format!(
        "reviewer {} passed {} ({}",
        pass.agent,
        short(&pass.head),
        span(pass)
    );
    if !listed.is_empty() {
        let shown = listed[..listed.len().min(SHOWN_IDS)].join(", ");
        said.push_str(&format!("; its `resolved_findings` gives {shown}"));
    }
    said.push(')');
    said
}

fn described(gap: Gap, read: &Placed, fail: &Placed) -> String {
    let by = format!("reviewer {} lists it in `resolved_findings`", read.agent);
    let at = short(&read.head);
    match gap {
        Gap::Superseded => {
            format!("{by} at {at}, a commit the branch no longer holds")
        }
        Gap::Unheld => format!(
            "{by} in its pass of {at}, which does not hold for the branch head: no \
             passing reviewer read the commits after {at}"
        ),
        Gap::NotAfter if fail.superseded => format!(
            "{by}, but the head {} that failed is no longer on the branch, so only a pass \
             of the whole change confirms it, and that review read {}",
            short(&fail.head),
            span(read)
        ),
        Gap::NotAfter if read.head == fail.head => format!(
            "{by} at {at}, the head that failed: a confirmation reads a later commit with the fix"
        ),
        Gap::NotAfter => format!(
            "{by} at {at}, which does not follow the failing head {}",
            short(&fail.head)
        ),
        Gap::Relisted(other) => format!(
            "{by} at {at}, but reviewer {} lists it still open (`findings[].id`) at {}, which \
             that confirmation did not read past: a review of a later head must list it in \
             `resolved_findings`",
            other.agent,
            short(&other.head)
        ),
        Gap::FromAfter => format!(
            "{by} at {at}, but that review read only {}, after the failing head {}: a \
             confirmation reads every commit from that head, or from a later review that \
             lists it open (`findings[].id`)",
            span(read),
            short(&fail.head)
        ),
    }
}

/// Where the diff `read` read starts, in words.
fn span(read: &Placed) -> String {
    match &read.base {
        None => "the whole change".to_owned(),
        Some(base) => format!("a delta from {}", short(base)),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use super::super::{FindingClaim, FindingClaims, counted};
    use super::*;

    /// A straight history `c1`..`c9`: each commit follows the one before.
    struct Line;

    impl Ancestry for Line {
        fn holds(&mut self, ancestor: &str, of: &str) -> Result<bool, ArchonError> {
            Ok(ancestor <= of)
        }
    }

    /// A named read of `head` from `base`, listing `open` IDs and confirming `resolved` ones.
    fn read(agent: &str, (pass, head, base): (bool, &str, Option<&str>), open: &[&str]) -> Placed {
        read_resolving(agent, (pass, head, base), open, &[])
    }

    fn read_resolving(
        agent: &str,
        (pass, head, base): (bool, &str, Option<&str>),
        open: &[&str],
        resolved: &[&str],
    ) -> Placed {
        let listed = open.iter().enumerate().map(|(n, continued)| FindingClaim {
            id: format!("{agent}:{}", n + 1),
            continued: Some(continued)
                .filter(|id| !id.is_empty())
                .map(|id| (*id).to_owned()),
            blocking: !pass,
            description: "a defect".into(),
            path: None,
        });
        let claims = FindingClaims {
            listed: listed.collect(),
            resolved: resolved
                .iter()
                .map(|id| (*id).to_owned())
                .collect::<BTreeSet<_>>(),
            open: Some(BTreeSet::new()),
        };
        Placed {
            agent: agent.into(),
            named: true,
            left_out: false,
            carried: false,
            pass,
            head: head.into(),
            base: base.map(Into::into),
            scope_known: true,
            superseded: false,
            claims: Arc::new(claims),
        }
    }

    fn refused(placed: &[Placed], head: &str) -> String {
        counted(&mut Line, placed, head, 1)
            .unwrap()
            .unwrap_err()
            .why
    }

    /// Two blockers failed at `c1`; a delta pass of `c2` confirms `resolved` of them.
    fn delta_confirming(resolved: &[&str]) -> [Placed; 2] {
        [
            read("agt_a", (false, "c1", None), &["", ""]),
            read_resolving("agt_b", (true, "c2", Some("c1")), &[], resolved),
        ]
    }

    #[test]
    fn a_delta_pass_confirming_every_blocker_holds_and_one_left_out_is_named() {
        let both = delta_confirming(&["agt_a:1", "agt_a:2"]);
        assert!(counted(&mut Line, &both, "c2", 1).unwrap().is_ok());
        let why = refused(&delta_confirming(&["agt_a:1"]), "c2");
        assert!(why.contains("Open blocking finding IDs: agt_a:2."), "{why}");
        let reason = "Why each is open: `agt_a:2`: reviewer agt_b passed c2 (a delta from c1; \
                      its `resolved_findings` gives agt_a:1) without confirming it in \
                      `resolved_findings`.";
        assert!(why.contains(reason), "{why}");
        let none = refused(&delta_confirming(&[]), "c2");
        let reason = "`agt_a:1`, `agt_a:2`: reviewer agt_b passed c2 (a delta from c1) without";
        assert!(none.contains(reason), "{none}");
        assert!(
            none.contains("list each finding still open again in `findings` with its `id`"),
            "{none}"
        );
    }

    /// Each reason a confirmation does not count is named: a read of the failing head,
    /// a pass the branch head does not hold, and a later read listing the ID open again.
    #[test]
    fn a_confirmation_that_does_not_count_says_why() {
        let same_head = [
            read("agt_a", (false, "c2", None), &[""]),
            read_resolving("agt_b", (true, "c2", None), &[], &["agt_a:1"]),
        ];
        let why = refused(&same_head, "c2");
        assert!(why.contains("at c2, the head that failed"), "{why}");
        let unheld = delta_confirming(&["agt_a:1", "agt_a:2"]);
        let why = refused(&unheld, "c3");
        assert!(
            why.contains("in its pass of c2, which does not hold"),
            "{why}"
        );
        let reopened = [
            read("agt_a", (false, "c1", None), &[""]),
            read_resolving("agt_b", (true, "c2", Some("c1")), &[], &["agt_a:1"]),
            read("agt_c", (true, "c3", Some("c2")), &["agt_a:1"]),
        ];
        let why = refused(&reopened, "c3");
        assert!(why.contains("Open blocking finding IDs: agt_a:1."), "{why}");
        assert!(
            why.contains("reviewer agt_c lists it still open (`findings[].id`) at c3"),
            "{why}"
        );
    }

    /// A confirmation counts only when its delta reads every commit since the
    /// finding was last listed open: from the failing head or a later listing.
    #[test]
    fn a_confirmation_whose_delta_starts_after_the_failing_head_does_not_count() {
        let bridged = |confirming: (&str, Option<&str>)| {
            [
                read("agt_a", (false, "c1", None), &[""]),
                read("agt_b", (true, "c2", Some("c1")), &[]),
                read_resolving(
                    "agt_c",
                    (true, confirming.0, confirming.1),
                    &[],
                    &["agt_a:1"],
                ),
            ]
        };
        let why = refused(&bridged(("c3", Some("c2"))), "c3");
        assert!(why.contains("Open blocking finding IDs: agt_a:1."), "{why}");
        let reason = "reviewer agt_c lists it in `resolved_findings` at c3, but that review read \
                      only a delta from c2, after the failing head c1";
        assert!(why.contains(reason), "{why}");
        let from_fail = bridged(("c3", Some("c1")));
        assert!(counted(&mut Line, &from_fail, "c3", 1).unwrap().is_ok());
        let relisted = [
            read("agt_a", (false, "c1", None), &[""]),
            read("agt_b", (false, "c2", Some("c1")), &["agt_a:1"]),
            read_resolving("agt_c", (true, "c3", Some("c2")), &[], &["agt_a:1"]),
        ];
        assert!(counted(&mut Line, &relisted, "c3", 1).unwrap().is_ok());
    }
}
