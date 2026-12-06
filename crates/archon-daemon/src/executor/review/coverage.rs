//! Whether reviewers' verdicts hold for the change as the run's branch holds
//! it: as many reviewers as the review level asks read the whole change, and
//! one counted pass read the head itself, whole or as an anchored delta; a
//! pass of an earlier head holds, as an anchor, while later passes read every
//! commit since. A verdict on a commit the branch no longer holds (amended or
//! rebased away) is superseded: it never counts, and a superseded fail stands
//! until the counted passes read the whole change. A named delta read no named
//! one anchors may rest on the lead's earlier reviewers, which Archon adds itself.
//! A fail of the attempt the record leaves out stands as a named one would.
//! Reads carried from earlier stage runs of the item on this branch anchor and
//! count as whole-change reviewers while the branch holds every head they read;
//! a carried fail, anchored or not, stands as one of this attempt would.

mod cut;
mod fixes;
mod unconfirmed;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use archon_core::error::ArchonError;
use archon_pipeline::Refusal;
use archon_pipeline::review::{BlockerDecisions, BlockerResolution, OpenBlocker, Verdict};

use super::Read;
use crate::worktree;
use crate::worktree::stack::is_commit_id;

/// Commits a refusal names, shortened past this many digits.
const SHOWN_DIGITS: usize = 12;

/// One reviewer's verdict, its commits resolved in the run's workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Placed {
    pub agent: String,
    /// The lead named it; an earlier reviewer it did not name only anchors.
    pub named: bool,
    /// An omitted fail or a pass retained only for its explicit open IDs.
    pub left_out: bool,
    /// Read for an earlier stage run of the item on this branch, under another lead.
    pub carried: bool,
    pub pass: bool,
    pub head: String,
    /// Where the diff it read starts; `None` when it read the whole change.
    pub base: Option<String>,
    scope_known: bool,
    /// The branch no longer holds `head`: an amend or rebase replaced it.
    pub superseded: bool,
    claims: Arc<FindingClaims>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FindingClaims {
    listed: Vec<FindingClaim>,
    resolved: BTreeSet<String>,
    open: Option<BTreeSet<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FindingClaim {
    id: String,
    continued: Option<String>,
    blocking: bool,
    description: String,
    path: Option<String>,
}

impl FindingClaims {
    fn new(agent: &str, verdict: &Verdict) -> Self {
        assert!(!agent.is_empty());
        let mut continued_ids = BTreeSet::new();
        let listed = verdict
            .listed_findings
            .iter()
            .enumerate()
            .map(|(index, finding)| FindingClaim {
                id: finding
                    .recorded_id
                    .clone()
                    .unwrap_or_else(|| format!("{agent}:{}", index + 1)),
                continued: finding
                    .id
                    .as_ref()
                    .filter(|id| finding.recorded_id.is_none() && continued_ids.insert(id.as_str()))
                    .cloned(),
                blocking: finding.blocking,
                description: finding.description.clone(),
                path: finding.path.clone(),
            })
            .collect::<Vec<_>>();
        assert_eq!(listed.len(), verdict.listed_findings.len());
        Self {
            listed,
            resolved: verdict.resolved_findings.iter().cloned().collect(),
            open: verdict
                .open_findings
                .as_ref()
                .map(|ids| ids.iter().cloned().collect()),
        }
    }

    fn explicitly_open(&self, id: &str) -> bool {
        self.open.as_ref().is_some_and(|ids| ids.contains(id))
    }

    fn lists(&self, id: &str) -> bool {
        self.listed
            .iter()
            .any(|f| f.id == id || f.continued.as_deref() == Some(id))
    }
}

impl Placed {
    fn reads_whole(&self) -> bool {
        self.scope_known && !self.opens_only() && self.base.is_none()
    }

    fn opens_only(&self) -> bool {
        self.pass && self.left_out
    }

    fn has_open_ids(&self) -> bool {
        self.claims.open.as_ref().is_some_and(|ids| !ids.is_empty())
    }

    fn holds_open(&self, held: bool, id: &str) -> bool {
        !self.superseded
            && if self.opens_only() {
                self.claims.explicitly_open(id)
            } else {
                (!self.pass || held) && (self.claims.lists(id) || self.claims.explicitly_open(id))
            }
    }

    fn open_notice(&self) -> Self {
        assert!(self.pass && self.has_open_ids());
        assert!(!self.agent.is_empty());
        Self {
            named: false,
            carried: false,
            left_out: true,
            claims: Arc::new(FindingClaims {
                open: self.claims.open.clone(),
                ..FindingClaims::default()
            }),
            ..self.clone()
        }
    }
}

/// Ancestry in the run's workspace, each pair asked of git once.
pub(super) struct History<'a> {
    dir: &'a Path,
    known: BTreeMap<(String, String), bool>,
    fixes: BTreeMap<(String, String, String), fixes::FixPaths>,
}

impl<'a> History<'a> {
    pub(super) fn dir(&self) -> &'a Path {
        self.dir
    }

    pub(super) fn new(dir: &'a Path) -> Self {
        Self {
            dir,
            known: BTreeMap::new(),
            fixes: BTreeMap::new(),
        }
    }

    /// Whether `ancestor` is `of` or one of its ancestors.
    pub(super) fn holds(&mut self, ancestor: &str, of: &str) -> Result<bool, ArchonError> {
        if ancestor == of {
            return Ok(true);
        }
        let key = (ancestor.to_owned(), of.to_owned());
        if let Some(known) = self.known.get(&key) {
            return Ok(*known);
        }
        let held = worktree::is_ancestor(self.dir, ancestor, of)?;
        self.known.insert(key, held);
        Ok(held)
    }
}

/// Where the change under review starts.
#[derive(Debug, Clone, Copy)]
pub(super) struct Base<'a> {
    /// The branch the run forked from; empty when its variables name none.
    pub branch: &'a str,
    /// The frozen pull request head an `onto` item's branch was forked at: the
    /// change is what the item added on top of it, not the pull request.
    pub onto_head: Option<&'a str>,
    /// A refresh's branch head before its merge: the change is the merge's
    /// resolution and what follows, so a read from there is whole.
    pub merged_from: Option<&'a str>,
}

/// What a reviewer that read only the base branch is refused for.
const READ_THE_BASE: &str = "read the base branch, not the change";

/// The verdicts a review is held to: the reviewers the lead `named`, its
/// `earlier` ones that may anchor them, the attempt's omitted fails and opens, and
/// the reads `carried` from earlier stage runs of the item on this branch.
#[derive(Debug, Clone, Copy)]
pub(super) struct Verdicts<'a> {
    pub named: &'a [(String, Verdict)],
    pub earlier: &'a [(String, Verdict)],
    pub left_out: &'a [(String, Verdict)],
    pub carried: &'a [(String, Verdict)],
}

/// The branch head and each verdict on its commits, `named` first, or why a named or
/// left-out one is not on the branch (an `earlier` one is dropped). `base` gives the fork.
pub(super) fn place(
    history: &mut History,
    base: Base,
    verdicts: Verdicts,
) -> Result<Result<(String, Vec<Placed>), String>, ArchonError> {
    let Some(head) = worktree::commit_id(history.dir, "HEAD")? else {
        return Ok(Err("the run's workspace has no commit to review".into()));
    };
    place_at(history, base, verdicts, head)
}

/// [`place`] with the branch read as ending at `head`, wherever the worktree stands now:
/// a review judged in steps holds each step to the head the first one found.
pub(super) fn place_at(
    history: &mut History,
    base: Base,
    verdicts: Verdicts,
    head: String,
) -> Result<Result<(String, Vec<Placed>), String>, ArchonError> {
    assert!(is_commit_id(&head), "reads are placed on a full commit id");
    let dir = history.dir;
    let forks = fork_points(dir, base, &head)?;
    let Verdicts { named, .. } = verdicts;
    let mut placed = Vec::with_capacity(named.len() + verdicts.earlier.len());
    for (agent, verdict) in named {
        match place_one(history, &head, &forks, agent, verdict)? {
            Ok(read) => placed.push(read),
            Err(why) => return Ok(Err(format!("reviewer {agent} {why}"))),
        }
    }
    assert_eq!(placed.len(), named.len(), "every named verdict is placed");
    if let Err(why) = place_unnamed(history, (&head, &forks), verdicts, &mut placed)? {
        return Ok(Err(why));
    }
    assert!(
        placed.iter().all(|read| is_commit_id(&read.head)),
        "every placed head is a full commit id"
    );
    Ok(Ok((head, placed)))
}

/// Add the `earlier` and `left_out` verdicts to `placed` as unnamed reads, or say why a
/// left-out fail is not on the branch; an earlier read that cannot be placed is dropped.
fn place_unnamed(
    history: &mut History,
    (head, forks): (&str, &[String]),
    verdicts: Verdicts,
    placed: &mut Vec<Placed>,
) -> Result<Result<(), String>, ArchonError> {
    let Verdicts {
        named,
        earlier,
        left_out,
        carried,
    } = verdicts;
    assert!(named.iter().all(|(agent, _)| !agent.is_empty()));
    let omitted_fail = |agent: &str| {
        left_out
            .iter()
            .any(|(a, verdict)| a == agent && !verdict.pass)
    };
    for (agent, verdict) in earlier.iter().filter(|(a, _)| !omitted_fail(a)) {
        match place_one(history, head, forks, agent, verdict)? {
            Ok(read) => placed.push(Placed {
                named: false,
                ..read
            }),
            Err(why) => tracing::debug!(%agent, %why, "an earlier reviewer anchors nothing"),
        }
    }
    place_carried(history, (head, forks), carried, placed)?;
    for (agent, verdict) in left_out {
        if verdict.pass && placed.iter().any(|read| read.agent == *agent) {
            continue;
        }
        match place_one(history, head, forks, agent, verdict)? {
            Ok(read) => placed.push(Placed {
                named: false,
                left_out: true,
                ..read
            }),
            Err(why) if verdict.pass => {
                tracing::debug!(%agent, %why, "the omitted reviewer marked nothing open on the branch")
            }
            // It judged the base before the change, not the change.
            Err(why) if why == READ_THE_BASE => {
                tracing::debug!(%agent, "a left-out fail of the base branch blocks nothing")
            }
            Err(why) => {
                return Ok(Err(format!(
                    "reviewer {agent}, which failed this attempt's change and which the \
                     record leaves out, {why}"
                )));
            }
        }
    }
    Ok(Ok(()))
}

/// Place the reads of earlier runs' reviewers, while the branch at `head` holds every
/// commit they read. Once one was rewritten away, the history is rewritten: none is carried.
fn place_carried(
    history: &mut History,
    (head, forks): (&str, &[String]),
    carried: &[(String, Verdict)],
    placed: &mut Vec<Placed>,
) -> Result<(), ArchonError> {
    let mut reads = Vec::with_capacity(carried.len());
    for (agent, verdict) in carried {
        assert!(
            !placed.iter().any(|p| p.agent == *agent),
            "a carried reviewer is read once"
        );
        let gone = worktree::commit_id(history.dir, &verdict.head)?.is_none();
        match place_one(history, head, forks, agent, verdict)? {
            Ok(read) if !read.superseded && !gone => reads.push(Placed {
                named: false,
                carried: true,
                ..read
            }),
            Err(why) if !gone => {
                tracing::debug!(%agent, %why, "an earlier run's read anchors nothing")
            }
            _ => {
                tracing::info!(%agent, "an earlier run's read is of a rewritten history: none is carried");
                return Ok(());
            }
        }
    }
    assert!(
        reads.len() <= carried.len(),
        "each carried read is placed at most once"
    );
    assert!(
        reads.iter().all(|r| r.carried && !r.named),
        "only carried reads are added"
    );
    placed.extend(reads);
    Ok(())
}

/// Whether the branch at `head`, which the verdicts are held to, holds the
/// `tree` the ship record names: archond delivers only a branch holding it.
pub(super) fn holds_tree(
    dir: &Path,
    head: &str,
    tree: &str,
) -> Result<Result<(), String>, ArchonError> {
    assert!(
        matches!(tree.len(), 40 | 64),
        "a ship record names a full tree id"
    );
    let at = format!("{head}^{{tree}}");
    let held = worktree::git(dir, &["rev-parse", "--verify", at.as_str()])?;
    assert!(
        matches!(held.len(), 40 | 64),
        "rev-parse --verify prints a full id"
    );
    if held == tree {
        return Ok(Ok(()));
    }
    Ok(Err(format!(
        "the ship record names tree {}, but the reviewers `review.reviewers` names are held to \
         the branch head {}, which holds tree {}: record the commit the reviewers passed, \
         `\"commit\": \"{head}\", \"tree\": \"{held}\"`",
        short(tree),
        short(head),
        short(&held)
    )))
}

/// Where the run's branch last took in `base.branch`, local or as fetched from
/// `origin`: after a refresh merged the remote base, the newer of the two. Empty
/// when neither is there, so only a review stating no base reads the whole change.
/// An `onto` item's change starts at its frozen head, which the branch holds; a
/// newer base a refresh merged is a start too, as both hold the item's change.
/// A refresh's change also starts at the branch head it merged into.
pub(super) fn fork_points(dir: &Path, base: Base, head: &str) -> Result<Vec<String>, ArchonError> {
    let mut starts = base_starts(dir, base, head)?;
    let Some(from) = base.merged_from else {
        return Ok(starts);
    };
    let Some(from) = worktree::commit_id(dir, from)? else {
        return Ok(starts);
    };
    assert!(
        is_commit_id(&from),
        "git names the merged-into head in full"
    );
    if !starts.contains(&from) && worktree::is_ancestor(dir, &from, head)? {
        starts.push(from);
    }
    assert!(!starts.is_empty(), "the merged-into head is a start");
    Ok(starts)
}

/// Where the change starts on the base branch, or at an `onto` item's frozen head.
fn base_starts(dir: &Path, base: Base, head: &str) -> Result<Vec<String>, ArchonError> {
    let forks: Vec<String> = worktree::branch_fork(dir, base.branch, head)?
        .into_iter()
        .collect();
    let Some(onto) = base.onto_head else {
        return Ok(forks);
    };
    let Some(onto) = worktree::commit_id(dir, onto)? else {
        return Ok(forks);
    };
    if !worktree::is_ancestor(dir, &onto, head)? {
        return Ok(forks);
    }
    // The pull request's fork from its base is behind the frozen head: not a start.
    let mut starts = Vec::with_capacity(forks.len() + 1);
    for fork in forks {
        if !worktree::is_ancestor(dir, &fork, &onto)? {
            starts.push(fork);
        }
    }
    starts.push(onto);
    Ok(starts)
}

/// `agent`'s verdict with its head and base as full commit ids, the base
/// dropped when it is at or before the fork: such a reviewer read the whole change.
fn place_one(
    history: &mut History,
    head: &str,
    forks: &[String],
    agent: &str,
    verdict: &Verdict,
) -> Result<Result<Placed, String>, ArchonError> {
    // Ids are compared as text below, so both must be full.
    assert!(is_commit_id(head), "the branch head is a full commit id");
    let dir = history.dir;
    let Some(read) = worktree::commit_id(dir, &verdict.head)? else {
        return Ok(Err(format!(
            "read {}, a commit the run's workspace does not hold",
            verdict.head
        )));
    };
    assert!(is_commit_id(&read), "git names the commit read in full");
    let placed = |head: String, base: Option<String>, superseded: bool| Placed {
        agent: agent.to_owned(),
        named: true,
        left_out: false,
        carried: false,
        pass: verdict.pass,
        head,
        base,
        scope_known: verdict.scope_known,
        superseded,
        claims: Arc::new(FindingClaims::new(agent, verdict)),
    };
    if !history.holds(&read, head)? {
        return Ok(Ok(placed(read, None, true)));
    }
    if forks.contains(&read) {
        return Ok(Err(READ_THE_BASE.into()));
    }
    let Some(base) = &verdict.base else {
        return Ok(Ok(placed(read, None, false)));
    };
    let Some(base) = worktree::commit_id(dir, base)? else {
        return Ok(Err(format!(
            "read from {base}, a commit the workspace does not hold"
        )));
    };
    if !history.holds(&base, &read)? {
        return Ok(Err(format!(
            "read from {}, which is not behind its head",
            short(&base)
        )));
    }
    if base == read {
        return Ok(Err(format!(
            "read from its own head {}, an empty diff",
            short(&read)
        )));
    }
    let mut whole = false;
    for fork in forks {
        whole |= history.holds(&base, fork)?;
    }
    Ok(Ok(placed(read, (!whole).then_some(base), false)))
}

/// What makes a review: the named passes that hold, by index in the placed
/// reads, and the earlier reviewers Archon added to anchor named delta reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Held {
    pub passes: Vec<usize>,
    pub whole_at_head: usize,
    /// The named whole-change reads that failed and whose findings were
    /// fixed: the record names them beside the passes, as the level counts them.
    pub answered: Vec<usize>,
    /// The agents of the whole-change reads carried from earlier stage runs that the level counts.
    pub carried: Vec<String>,
    pub implicit: Vec<String>,
    pub decisions: BlockerDecisions,
    /// The named reads the branch places as whole-change ones, whatever base each gave.
    pub whole: Vec<usize>,
}

/// The `placed` passes that hold for the branch at `head`, or why the
/// verdicts do not make a review: `owed` whole-change reads, every fail
/// answered, left-out ones too, and a named pass of `head`. A fail never counts as a pass.
pub(super) fn counted(
    history: &mut impl Ancestry,
    placed: &[Placed],
    head: &str,
    owed: u32,
) -> Result<Result<Held, Refusal>, ArchonError> {
    assert!(owed >= 1, "only an owed review is checked");
    assert!(
        placed
            .iter()
            .all(|read| !read.superseded || read.base.is_none()),
        "a superseded read keeps no base"
    );
    let in_play = match in_play(history, placed)? {
        Ok(in_play) => in_play,
        Err(why) => {
            let anchored = anchored(history, placed)?;
            let relevant: Vec<_> = placed
                .iter()
                .zip(anchored)
                .filter_map(|(read, held)| {
                    if held || !read.pass {
                        Some(read.clone())
                    } else {
                        read.has_open_ids().then(|| read.open_notice())
                    }
                })
                .collect();
            return with_open_ids(history, (&relevant, &relevant), head, why).map(Err);
        }
    };
    let reads: Vec<Placed> = in_play.iter().map(|i| placed[*i].clone()).collect();
    let beside = beside_play(placed, &in_play);
    let (passes, answered, carried) = match judged(history, &reads, head, owed)? {
        Ok(judged) => judged,
        Err(why) => return with_open_ids(history, (&reads, &beside), head, why).map(Err),
    };
    if let Some(why) = open_left_out(history, placed, &in_play, head)? {
        return with_open_ids(history, (&reads, &beside), head, why).map(Err);
    }
    let current = holding_passes(history, &beside, head)?;
    let blockers = blocker_states(history, &beside, &current, head)?;
    assert!(blockers.open.is_empty(), "all blockers were answered");
    let implicit: Vec<String> = (0..reads.len())
        .filter(|i| !reads[*i].named && !carried.contains(i))
        .map(|i| reads[i].agent.clone())
        .collect();
    let at =
        |picked: Vec<usize>| -> Vec<usize> { picked.into_iter().map(|i| in_play[i]).collect() };
    let (passes, answered, carried) = (at(passes), at(answered), at(carried));
    let counted = (passes, answered, carried);
    Ok(Ok(held_by(placed, head, counted, implicit, blockers)))
}

/// The review the `passes`, `answered` fails and `carried` reads among `placed` make at
/// `head`, each by its index there, with the readers Archon added and the fixes it inferred.
fn held_by(
    placed: &[Placed],
    head: &str,
    (passes, answered, carried): (Vec<usize>, Vec<usize>, Vec<usize>),
    implicit: Vec<String>,
    decisions: BlockerDecisions,
) -> Held {
    assert!(
        passes.iter().chain(&answered).all(|i| placed[*i].named),
        "only a named read counts toward the review"
    );
    assert!(
        answered.iter().all(|i| !placed[*i].pass),
        "an answered read is a fail"
    );
    assert!(
        carried
            .iter()
            .all(|i| placed[*i].carried && placed[*i].reads_whole()),
        "only a carried whole-change read counts beside the named ones"
    );
    let whole_at_head = passes
        .iter()
        .filter(|i| placed[**i].reads_whole() && placed[**i].head == head)
        .count();
    let reads_whole = |read: &Placed| read.named && !read.superseded && read.reads_whole();
    let whole = (0..placed.len()).filter(|i| reads_whole(&placed[*i]));
    Held {
        passes,
        whole_at_head,
        answered,
        carried: (carried.iter().map(|i| placed[*i].agent.clone())).collect(),
        implicit,
        decisions,
        whole: whole.collect(),
    }
}

/// The agent of the hypothetical read [`one_read_settles`] adds; no Aether agent has it.
const FINAL_READ: &str = "archon-final-read";

/// Whether one more named pass of the whole change at `head`, resolving nothing,
/// would make `placed` hold: every fail and blocker is answered, and only whole-change
/// coverage or a pass of the final head is missing. A fail of `head` itself never settles.
pub(super) fn one_read_settles(
    history: &mut impl Ancestry,
    placed: &[Placed],
    head: &str,
    owed: u32,
) -> Result<bool, ArchonError> {
    assert!(owed >= 1, "only an owed review is checked");
    assert!(
        placed.iter().all(|read| read.agent != FINAL_READ),
        "no reviewer is the hypothetical final read"
    );
    if placed.iter().any(|read| !read.pass && read.head == head) {
        return Ok(false);
    }
    // Named reads lead `placed`, so the final read joins them last, before the unnamed.
    let mut with_final = placed.to_vec();
    with_final.insert(
        named_count(placed),
        Placed {
            agent: FINAL_READ.to_owned(),
            named: true,
            left_out: false,
            carried: false,
            pass: true,
            head: head.to_owned(),
            base: None,
            scope_known: true,
            superseded: false,
            claims: Arc::default(),
        },
    );
    Ok(counted(history, &with_final, head, owed)?.is_ok())
}

/// The readers a record of at most `limit` names keeps of `placed`, or `None`.
/// Prefer removing unranked and lower-ranked names while the review still holds.
pub(super) fn cut_to(
    history: &mut impl Ancestry,
    placed: &[Placed],
    (head, owed): (&str, u32),
    ranked: &[String],
    limit: usize,
) -> Result<Option<Vec<String>>, ArchonError> {
    assert!(limit >= 1, "a record names a reviewer");
    let all_named = placed.iter().all(|read| read.named && !read.carried);
    assert!(all_named, "every reader is named before the cut");
    if counted(history, placed, head, owed)?.is_err() {
        return Ok(None);
    }
    let rank = |at: &usize| ranked.iter().position(|agent| *agent == placed[*at].agent);
    let mut tried: Vec<(usize, bool)> = (0..placed.len())
        .map(|at| (at, rank(&at).is_some()))
        .collect();
    tried.sort_by_key(|(at, _)| std::cmp::Reverse(rank(at).unwrap_or(usize::MAX)));
    let mut kept = left_out_in_turn(history, placed, (head, owed), &tried, limit)?;
    let rewritten = placed.iter().filter(|read| read.superseded).count();
    if kept.is_none() && (1..limit).contains(&rewritten) {
        // Left out, a read of a rewritten history carries off the rest; named, it lets
        // those left out stand beside the names.
        tried.retain(|(at, _)| !placed[*at].superseded);
        kept = left_out_in_turn(history, placed, (head, owed), &tried, limit)?;
    }
    // If every rewritten read fits beside a head pass, the other reads still count as carried.
    if kept.is_none() && rewritten >= limit {
        let preferred = tried.iter().rev().map(|(at, _)| *at);
        kept = cut::standalone(history, placed, (head, owed), preferred, limit)?;
    }
    let Some(kept) = kept else {
        return Ok(None);
    };
    let mut names: Vec<usize> = (0..placed.len()).filter(|at| kept[*at]).collect();
    names.sort_by_key(|at| rank(at).unwrap_or(usize::MAX));
    assert!(names.len() <= limit, "a cut fits the record");
    let agents = names.into_iter().map(|at| placed[at].agent.clone());
    Ok(Some(agents.collect()))
}

/// Which of `placed` stay named once those `tried`, each with whether the ranking has it,
/// are left out in turn while the rest make the review; `None` when more than `limit` stay.
fn left_out_in_turn(
    history: &mut impl Ancestry,
    placed: &[Placed],
    (head, owed): (&str, u32),
    tried: &[(usize, bool)],
    limit: usize,
) -> Result<Option<Vec<bool>>, ArchonError> {
    assert!(tried.len() <= placed.len(), "a reader is tried once");
    let mut tried = tried.to_vec();
    let mut kept = vec![true; placed.len()];
    let mut names = placed.len();
    // Leaving one reader out may free another, so they are tried until a round frees none.
    for _round in 0..placed.len() {
        let before = names;
        for (at, ranked) in &tried {
            // A reader the ranking leaves out counts for nothing: it goes whatever the limit.
            if names <= limit && *ranked {
                break;
            }
            kept[*at] = false;
            match counted(history, &naming_only(placed, &kept), head, owed)?.is_ok() {
                true => names -= 1,
                false => kept[*at] = true,
            }
        }
        tried.retain(|(at, _)| kept[*at]);
        if names <= limit || names == before {
            break;
        }
    }
    let named = kept.iter().filter(|stays| **stays).count();
    assert_eq!(named, names, "each reader kept is named once");
    Ok((names <= limit).then_some(kept))
}

/// `placed` as a record naming only the `kept` readers has it judged: the rest stand beside
/// as carried reads, or not at all once one of them read a commit the branch no longer holds.
fn naming_only(placed: &[Placed], kept: &[bool]) -> Vec<Placed> {
    assert_eq!(placed.len(), kept.len(), "one mark per read");
    let (named, beside): (Vec<usize>, Vec<usize>) = (0..placed.len()).partition(|at| kept[*at]);
    let mut reads: Vec<Placed> = named.iter().map(|at| placed[*at].clone()).collect();
    // As [`place_carried`] has it: a rewritten history carries none of its reads.
    if beside.iter().all(|at| !placed[*at].superseded) {
        reads.extend(beside.iter().map(|at| Placed {
            named: false,
            carried: true,
            ..placed[*at].clone()
        }));
    }
    assert!(reads.len() <= placed.len(), "no read is judged twice");
    reads
}

/// Why a named read in `placed` is refused when no named or carried read anchors
/// it and the lead's earlier reviewers are not read; `None` when every one is anchored.
pub(super) fn unanchored_named(
    history: &mut impl Ancestry,
    placed: &[Placed],
) -> Result<Option<String>, ArchonError> {
    let named = named_count(placed);
    let (_, alone) = named_and_carried(history, placed)?;
    let stray = alone[..named].iter().position(|held| !held);
    Ok(stray.map(|stray| unanchored(&placed[stray], false)))
}

/// Indexes of the named and carried reads in `placed`, named first, and for
/// each whether it read the whole change or from where another of them read up to.
fn named_and_carried(
    history: &mut impl Ancestry,
    placed: &[Placed],
) -> Result<(Vec<usize>, Vec<bool>), ArchonError> {
    let named = named_count(placed);
    let core: Vec<usize> = (0..placed.len())
        .filter(|i| *i < named || placed[*i].carried)
        .collect();
    let reads: Vec<Placed> = core.iter().map(|i| placed[*i].clone()).collect();
    let marks = anchored(history, &reads)?;
    assert_eq!(marks.len(), core.len(), "one mark per read");
    assert!(
        core[..named].iter().enumerate().all(|(n, i)| n == *i),
        "named reads lead"
    );
    Ok((core, marks))
}

/// Indexes of the reads coverage rests on: the named ones, the carried ones anchored
/// with them, and when a named one is unanchored, every earlier read anchored with
/// them. `Err` says which is not.
fn in_play(
    history: &mut impl Ancestry,
    placed: &[Placed],
) -> Result<Result<Vec<usize>, String>, ArchonError> {
    let named = named_count(placed);
    let (core, alone) = named_and_carried(history, placed)?;
    if !alone[..named].contains(&false) {
        // A carried read nothing anchors read only part of the change: it is left out.
        let kept = core.into_iter().zip(alone).filter(|(_, held)| *held);
        return Ok(Ok(kept.map(|(i, _)| i).collect()));
    }
    let with_earlier = anchored(history, placed)?;
    if let Some(stray) = with_earlier[..named].iter().position(|held| !held) {
        return Ok(Err(unanchored(&placed[stray], true)));
    }
    // An earlier read nothing anchors read only part of the change: it is left out.
    let kept: Vec<usize> = (0..placed.len()).filter(|i| with_earlier[*i]).collect();
    assert!(kept.len() > named, "an earlier read anchors a named one");
    Ok(Ok(kept))
}

/// How many reads lead `placed`, all named: the earlier ones follow them.
fn named_count(placed: &[Placed]) -> usize {
    let named = placed.iter().take_while(|read| read.named).count();
    assert!(
        placed[named..].iter().all(|read| !read.named),
        "named reads come first"
    );
    named
}

/// For each of `reads`, whether it read the whole change or from a commit
/// another of them read the change up to.
fn anchored(history: &mut impl Ancestry, reads: &[Placed]) -> Result<Vec<bool>, ArchonError> {
    // What a superseded read covered is not on the branch, so it anchors nothing.
    spread(
        reads,
        |_, read| read.reads_whole() || (!read.scope_known && !read.pass),
        |read, by| {
            if read.opens_only() {
                return Ok(false);
            }
            let base = read.base.as_deref().expect("unanchored reads have a base");
            Ok(by.scope_known && !by.superseded && history.holds(base, &by.head)?)
        },
    )
}

/// Why the named `read` is unanchored, by its own or, once `earlier_read`,
/// the lead's earlier reviewers.
fn unanchored(read: &Placed, earlier_read: bool) -> String {
    assert!(read.named, "only a named read is refused for its anchor");
    let base = short(read.base.as_deref().expect("a stray read has a base"));
    let by = match earlier_read {
        true => "no reviewer named, nor any earlier one of this attempt,",
        false => "no reviewer named",
    };
    format!(
        "reviewer {} read only from {base}, and {by} read the change up to it",
        read.agent
    )
}

/// Indexes of the named passes that hold, of the named whole-change fails
/// they answered, and of the carried whole-change reads the level counts.
type Judged = (Vec<usize>, Vec<usize>, Vec<usize>);

/// Indexes of the anchored `reads` whose named passes hold for the branch
/// at `head`, and of the named whole-change fails they answered; or why none
/// read `head` itself, a fail is unanswered, or fewer than `owed` read the
/// whole change. A pass of an earlier head holds only beside one of `head`:
/// after a fix, one anchored delta pass reaches it.
fn judged(
    history: &mut impl Ancestry,
    reads: &[Placed],
    head: &str,
    owed: u32,
) -> Result<Result<Judged, String>, ArchonError> {
    let current = holding_passes(history, reads, head)?;
    let passes: Vec<usize> = (0..reads.len())
        .filter(|i| current[*i] && reads[*i].named)
        .collect();
    assert!(
        passes
            .iter()
            .all(|i| reads[*i].pass && !reads[*i].superseded),
        "only a pass of a commit the branch holds counts"
    );
    let at_head = passes.iter().filter(|i| reads[**i].head == head).count();
    if at_head == 0 {
        return Ok(Err(short_of(reads, &current, head)));
    }
    if let Some(why) = open_fail(history, reads, (&current, head))? {
        return Ok(Err(why));
    }
    let mut whole = whole_reads(reads, &current);
    // Later rounds read the commits since an earlier run's whole read, so it counts as on the branch.
    let carried: Vec<usize> = (0..reads.len())
        .filter(|i| reads[*i].carried && reads[*i].reads_whole())
        .collect();
    let unheld: Vec<usize> = carried
        .iter()
        .copied()
        .filter(|i| !whole.contains(i))
        .collect();
    whole.extend(unheld);
    if whole.len() < owed as usize {
        return Ok(Err(too_few_whole(reads, &current, whole.len(), owed)));
    }
    let answered: Vec<usize> = whole
        .iter()
        .copied()
        .filter(|i| reads[*i].named && !reads[*i].pass)
        .collect();
    let on_record = passes.len() + answered.len() + carried.len();
    if on_record < owed as usize {
        return Ok(Err(unnamed_whole(on_record, owed)));
    }
    Ok(Ok((passes, answered, carried)))
}

/// For each of `reads`, whether it is a pass that holds for the branch at
/// `head`: one of `head`, or one whose later commits a holding pass read.
fn holding_passes(
    history: &mut impl Ancestry,
    reads: &[Placed],
    head: &str,
) -> Result<Vec<bool>, ArchonError> {
    let current = spread(
        reads,
        |_, read| read.pass && !read.opens_only() && read.head == head,
        |read, by| {
            Ok(read.pass
                && !read.opens_only()
                && !read.superseded
                && covers(history, by, &read.head)?)
        },
    )?;
    assert!(
        reads
            .iter()
            .zip(&current)
            .all(|(read, held)| (read.pass && !read.opens_only()) || !held),
        "only a credited pass can hold"
    );
    Ok(current)
}

/// Why a left-out or carried fail outside play still stands beside the `in_play` reads of
/// `placed`, which [`judged`] found answered; `None` when every one is answered.
fn open_left_out(
    history: &mut impl Ancestry,
    placed: &[Placed],
    in_play: &[usize],
    head: &str,
) -> Result<Option<String>, ArchonError> {
    let reads = beside_play(placed, in_play);
    if reads.len() == in_play.len() {
        return Ok(None);
    }
    assert!(
        reads[in_play.len()..]
            .iter()
            .all(|read| read.left_out || (read.carried && !read.pass)),
        "only fails and explicit opens are judged beside the review"
    );
    // The in-play fails are answered: a fail that stands is a left-out one.
    let current = holding_passes(history, &reads, head)?;
    let Some(why) = open_fail(history, &reads, (&current, head))? else {
        return Ok(None);
    };
    let standing = if reads[in_play.len()..].iter().any(Placed::opens_only) {
        "an omitted reviewer explicitly held a finding open"
    } else {
        "a fail of this attempt or an earlier run stands until a pass reads past it"
    };
    Ok(Some(format!(
        "{why}: the record leaves that reviewer out, but {standing}"
    )))
}

/// The `in_play` reads, then omitted fails and explicit opens without coverage credit.
fn beside_play(placed: &[Placed], in_play: &[usize]) -> Vec<Placed> {
    assert!(
        in_play.iter().all(|i| *i < placed.len()),
        "in play indexes placed"
    );
    let mut reads: Vec<Placed> = in_play.iter().map(|i| placed[*i].clone()).collect();
    for (_, read) in placed
        .iter()
        .enumerate()
        .filter(|(i, _)| !in_play.contains(i))
    {
        if read.pass && !read.superseded && read.has_open_ids() {
            reads.push(read.open_notice());
        } else if !read.pass && (read.left_out || read.carried) {
            reads.push(read.clone());
        }
    }
    assert!(reads.len() >= in_play.len(), "the reads in play lead");
    reads
}

/// Indexes of the `reads` that read the whole change on the branch: a pass
/// that holds, or a fail, which [`open_fail`] has already found answered.
fn whole_reads(reads: &[Placed], current: &[bool]) -> Vec<usize> {
    assert_eq!(reads.len(), current.len(), "one mark per read");
    let mut readers = BTreeSet::new();
    let whole: Vec<usize> = (0..reads.len())
        .filter(|i| {
            let read = &reads[*i];
            read.reads_whole()
                && !read.superseded
                && (!read.pass || current[*i])
                && readers.insert(&read.agent)
        })
        .collect();
    assert!(
        whole.iter().all(|i| reads[*i].reads_whole()),
        "only a whole-change read counts"
    );
    whole
}

/// Why the record would name only `on_record` reviewers, though the level
/// needs `owed`: the earlier whole-change reads coverage rests on are unnamed.
fn unnamed_whole(on_record: usize, owed: u32) -> String {
    assert!(on_record < owed as usize, "only a short record is refused");
    format!(
        "the reviewers named make a record of {on_record} and this item's review level \
         needs {owed}: name every reviewer that read the whole change, passed or with its \
         findings fixed, beside the pass of the head"
    )
}

/// What `holds` answers: ancestry, asked of git or of a test's history.
pub(super) trait Ancestry {
    fn holds(&mut self, ancestor: &str, of: &str) -> Result<bool, ArchonError>;

    fn retains_fix(
        &mut self,
        _range: (&str, &str, &str),
        _id: &str,
        _path: &str,
    ) -> Result<bool, ArchonError> {
        Ok(false)
    }
}

impl Ancestry for History<'_> {
    fn holds(&mut self, ancestor: &str, of: &str) -> Result<bool, ArchonError> {
        History::holds(self, ancestor, of)
    }

    fn retains_fix(
        &mut self,
        (after, reviewed, delivered): (&str, &str, &str),
        id: &str,
        path: &str,
    ) -> Result<bool, ArchonError> {
        assert_ne!(after, reviewed, "a fix follows its finding");
        assert!(!id.is_empty() && !path.is_empty());
        let key = (after.to_owned(), reviewed.to_owned(), delivered.to_owned());
        if let std::collections::btree_map::Entry::Vacant(entry) = self.fixes.entry(key.clone()) {
            entry.insert(fixes::retained(self.dir, (after, reviewed, delivered))?);
        }
        Ok(self.fixes[&key]
            .get(id)
            .is_some_and(|paths| paths.contains(path.as_bytes())))
    }
}

/// Whether `by` read every commit after `commit`: the whole change, or a
/// diff starting at or before it.
fn covers(history: &mut impl Ancestry, by: &Placed, commit: &str) -> Result<bool, ArchonError> {
    if !by.scope_known {
        return Ok(false);
    }
    match &by.base {
        None => Ok(true),
        Some(base) => history.holds(base, commit),
    }
}

/// The reads marked by `seed`, then every read `joins` links to a marked
/// one, until none is added. At most `placed.len()` rounds.
fn spread(
    placed: &[Placed],
    seed: impl Fn(usize, &Placed) -> bool,
    mut joins: impl FnMut(&Placed, &Placed) -> Result<bool, ArchonError>,
) -> Result<Vec<bool>, ArchonError> {
    let mut marked: Vec<bool> = placed.iter().enumerate().map(|(i, r)| seed(i, r)).collect();
    for _round in 0..placed.len() {
        let mut added = false;
        for i in 0..placed.len() {
            if marked[i] {
                continue;
            }
            for j in (0..placed.len()).filter(|j| marked[*j]) {
                if joins(&placed[i], &placed[j])? {
                    marked[i] = true;
                    added = true;
                    break;
                }
            }
        }
        if !added {
            break;
        }
    }
    assert_eq!(marked.len(), placed.len(), "one mark per read");
    Ok(marked)
}

/// Why a fail of this run still stands: no counted pass read past its head and
/// the commits after it, nor a later fail that read past it and was answered.
fn open_fail(
    history: &mut impl Ancestry,
    placed: &[Placed],
    (current, head): (&[bool], &str),
) -> Result<Option<String>, ArchonError> {
    assert_eq!(placed.len(), current.len(), "one mark per read");
    let mut by_a_pass = Vec::with_capacity(placed.len());
    for read in placed {
        by_a_pass.push(!read.pass && answered_by_a_pass(history, placed, current, read)?);
    }
    // A reviewer that read a fix and failed it again answers the fail it read past once its own is.
    let answered = spread(
        placed,
        |i, _| by_a_pass[i],
        |read, by| {
            let chained = !read.pass && !by.pass && !read.superseded && !by.superseded;
            Ok(chained && reads_past(history, by, read)?)
        },
    )?;
    let Some(fail) = placed
        .iter()
        .zip(&answered)
        .find(|(read, held)| !read.pass && !**held)
        .map(|(read, _)| read)
    else {
        return open_blocker(history, placed, current, head);
    };
    let at = short(&fail.head);
    Ok(Some(match fail.superseded {
        true => format!(
            "reviewer {} failed {at}, which the branch no longer holds, and no passing \
             reviewer named read the whole change since",
            fail.agent
        ),
        false => format!(
            "reviewer {} failed the change at {at}, and no passing reviewer named read \
             what changed after it",
            fail.agent
        ),
    }))
}

fn open_blocker(
    history: &mut impl Ancestry,
    reads: &[Placed],
    current: &[bool],
    head: &str,
) -> Result<Option<String>, ArchonError> {
    let open = open_blockers(history, reads, current, head)?;
    Ok(open.first().map(|blocker| {
        format!(
            "reviewer {} failed the change at {}, and no subsequent review confirmed blocker {} resolved",
            blocker.agent,
            short(&blocker.head),
            blocker.id
        )
    }))
}

fn with_open_ids(
    history: &mut impl Ancestry,
    (reads, beside): (&[Placed], &[Placed]),
    head: &str,
    mut why: String,
) -> Result<Refusal, ArchonError> {
    assert!(!why.is_empty());
    assert!(!head.is_empty());
    let current = holding_passes(history, beside, head)?;
    let decisions = blocker_decisions(history, reads, (beside, &current), head)?;
    let open = &decisions.open;
    if !open.is_empty() {
        let ids = open
            .iter()
            .map(|b| b.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let step = if open.iter().all(|b| b.head == open[0].head)
            && open[0].head != head
            && history.holds(&open[0].head, head)?
        {
            format!(
                "the fix delta from `{}` to `{head}` once it includes those fixes",
                open[0].head
            )
        } else {
            format!("the change at the resulting branch head (currently `{head}`)")
        };
        let each = unconfirmed::reasons(history, (beside, &current), open)?;
        why.push_str(&format!(
            ". Open blocking finding IDs: {ids}. Why each is open: {each}. Commit fixes with \
            `Review-Fix: <id>` trailers. Send {step} to each persistent reviewer with its own open IDs and ask it to \
            return each ID it confirms fixed in `resolved_findings` (`[\"<id>\"]`, or an object \
            with that `id` and an optional `status` of `\"resolved\"` or `\"open\"`) and to list \
            each finding still open again in `findings` with its `id` (an ID in both lists stays \
            open). Call `wait_for` for that task; include its result before calling \
            `submit_verdict`"
        ));
    }
    let mut refusal = Refusal::work(why);
    refusal.review_decisions = Some(Box::new(decisions));
    Ok(refusal)
}

/// Every blocking finding the `reads` leave open, each once by its ID, in
/// the order the fails list them; the one source of the gate and the note.
fn open_blockers(
    history: &mut impl Ancestry,
    reads: &[Placed],
    current: &[bool],
    head: &str,
) -> Result<Vec<OpenBlocker>, ArchonError> {
    Ok(blocker_states(history, reads, current, head)?.open)
}

fn blocker_decisions(
    history: &mut impl Ancestry,
    reads: &[Placed],
    (beside, current): (&[Placed], &[bool]),
    head: &str,
) -> Result<BlockerDecisions, ArchonError> {
    assert!(beside.len() >= reads.len());
    assert_eq!(beside.len(), current.len());
    let mut decisions = blocker_states(history, beside, current, head)?;
    if reads.len() != beside.len() {
        let held = holding_passes(history, reads, head)?;
        for blocker in open_blockers(history, reads, &held, head)? {
            decisions.resolved.remove(&blocker.id);
            if !decisions.open.iter().any(|b| b.id == blocker.id) {
                decisions.open.push(blocker);
            }
        }
    }
    Ok(decisions)
}

fn blocker_states(
    history: &mut impl Ancestry,
    reads: &[Placed],
    current: &[bool],
    head: &str,
) -> Result<BlockerDecisions, ArchonError> {
    assert_eq!(reads.len(), current.len());
    let mut state = BlockerDecisions::default();
    let open = &mut state.open;
    // The head the kept wording was listed at; a listing at a later head rewords it.
    let mut worded_at: Vec<String> = Vec::new();
    for fail in reads.iter().filter(|r| !r.pass) {
        for finding in fail.claims.listed.iter().filter(|f| f.blocking) {
            let id = blocker_id(history, reads, fail, finding)?;
            if let Some(known) = open.iter().position(|b| b.id == id) {
                let later = !fail.superseded
                    && worded_at[known] != fail.head
                    && history.holds(&worded_at[known], &fail.head)?;
                if later {
                    open[known].description = finding.description.clone();
                    worded_at[known] = fail.head.clone();
                }
                continue;
            }
            if let Some((reader, inferred)) =
                blocker_resolution(history, reads, (current, head), (fail, finding, id))?
            {
                if !inferred || !state.resolved.contains_key(id) {
                    state.resolved.insert(
                        id.to_owned(),
                        BlockerResolution {
                            agent: reader.agent.clone(),
                            inferred,
                            head: Some(reader.head.clone()),
                        },
                    );
                }
                continue;
            }
            open.push(OpenBlocker {
                id: id.to_owned(),
                agent: fail.agent.clone(),
                head: fail.head.clone(),
                description: finding.description.clone(),
            });
            worded_at.push(fail.head.clone());
        }
    }
    assert_eq!(open.len(), worded_at.len(), "one wording head per blocker");
    assert!(
        open.iter().all(|b| !b.id.is_empty() && !b.agent.is_empty()),
        "an open blocker names its ID and the reviewer that found it"
    );
    for blocker in open {
        state.resolved.remove(&blocker.id);
    }
    Ok(state)
}

/// The blocking findings the lead is told are open: the attempt's reads
/// and those carried from earlier runs, placed and judged as the gate does.
pub(super) fn note_blockers(
    history: &mut History,
    base: Base,
    attempt: &[Read],
    (carried, objections): (&[Read], &[Read]),
) -> Result<Result<Vec<OpenBlocker>, String>, ArchonError> {
    let verdicts = Verdicts {
        named: &[],
        earlier: attempt,
        left_out: objections,
        carried,
    };
    let (head, placed) = match place(history, base, verdicts)? {
        Ok(placed) => placed,
        Err(why) => return Ok(Err(why)),
    };
    assert!(
        placed.len() <= attempt.len() + carried.len() + objections.len(),
        "each verdict is placed at most once"
    );
    open_for_record(history, placed, &head).map(Ok)
}

/// What the gate holds open for the record the lead is told to make, naming every
/// reviewer of its attempt: `placed` as [`place`] places `earlier` and `carried` reads.
fn open_for_record(
    history: &mut impl Ancestry,
    placed: Vec<Placed>,
    head: &str,
) -> Result<Vec<OpenBlocker>, ArchonError> {
    assert!(placed.iter().all(|read| !read.named));
    let mut placed: Vec<Placed> = placed
        .into_iter()
        .map(|read| Placed {
            named: !read.carried && !read.left_out,
            ..read
        })
        .collect();
    // As `in_play` keeps them: a read nothing anchors counts for no record, and its fail stands.
    let (core, anchored) = named_and_carried(history, &placed)?;
    let in_play: Vec<usize> = core
        .iter()
        .copied()
        .zip(&anchored)
        .filter_map(|(at, held)| held.then_some(at))
        .collect();
    for (at, held) in core.into_iter().zip(&anchored) {
        let read = &mut placed[at];
        read.left_out = read.named && !read.pass && !held;
    }
    let reads: Vec<Placed> = in_play.iter().map(|i| placed[*i].clone()).collect();
    let beside = beside_play(&placed, &in_play);
    let current = holding_passes(history, &beside, head)?;
    Ok(blocker_decisions(history, &reads, (&beside, &current), head)?.open)
}

fn blocker_id<'a>(
    history: &mut impl Ancestry,
    reads: &[Placed],
    fail: &Placed,
    finding: &'a FindingClaim,
) -> Result<&'a str, ArchonError> {
    let Some(continued) = finding.continued.as_deref().filter(|_| !fail.superseded) else {
        return Ok(&finding.id);
    };
    let origin = reads
        .iter()
        .find(|read| read.claims.listed.iter().any(|f| f.id == continued));
    let Some(origin) = origin else {
        return Ok(&finding.id);
    };
    if origin.superseded || origin.head == fail.head || !history.holds(&origin.head, &fail.head)? {
        return Ok(&finding.id);
    }
    Ok(continued)
}

fn blocker_resolution<'a>(
    history: &mut impl Ancestry,
    reads: &'a [Placed],
    (current, delivered): (&[bool], &str),
    (fail, finding, id): (&Placed, &FindingClaim, &str),
) -> Result<Option<(&'a Placed, bool)>, ArchonError> {
    assert!(!fail.pass && !id.is_empty());
    assert_eq!(reads.len(), current.len());
    let mut inferred = None;
    for (read, held) in reads.iter().zip(current) {
        if read.superseded || (read.pass && !held) {
            continue;
        }
        if read.claims.resolved.contains(id)
            && unconfirmed::gap(history, (reads, current), (read, *held), (fail, id))?.is_none()
        {
            return Ok(Some((read, false)));
        }
        if inferred.is_none()
            && *held
            && read.claims.open.is_some()
            && !fail.superseded
            && reads_past(history, read, fail)?
            && listing_not_read_past(history, reads, current, read, id)?.is_none()
            && let Some(path) = finding.path.as_deref()
            && fixes_every_listing(history, reads, (current, delivered), read, (fail, id, path))?
        {
            inferred = Some((read, true));
        }
    }
    Ok(inferred)
}

fn fixes_every_listing(
    history: &mut impl Ancestry,
    reads: &[Placed],
    (current, delivered): (&[bool], &str),
    resolution: &Placed,
    (fail, id, original_path): (&Placed, &str, &str),
) -> Result<bool, ArchonError> {
    assert!(!id.is_empty() && !original_path.is_empty());
    assert!(resolution.pass && !resolution.superseded);
    assert_eq!(reads.len(), current.len());
    for (read, held) in reads.iter().zip(current) {
        // A legacy fail after this listing could have expressly kept the ID open.
        if !read.pass
            && !read.superseded
            && read.claims.open.is_none()
            && !history.holds(&read.head, &fail.head)?
        {
            return Ok(false);
        }
        if !read.holds_open(*held, id) {
            continue;
        }
        let explicit_open = read.claims.explicitly_open(id);
        let paths = read
            .claims
            .listed
            .iter()
            .filter(|f| !read.opens_only() && (f.id == id || f.continued.as_deref() == Some(id)))
            .map(|f| f.path.as_deref().unwrap_or(original_path))
            .chain(explicit_open.then_some(original_path));
        for path in paths {
            if !covers(history, resolution, &read.head)?
                || !history.retains_fix((&read.head, &resolution.head, delivered), id, path)?
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// The first of `reads` that lists `id` open at a head `resolution` did not read
/// past: its own or one it does not follow. `None` when it read past every listing.
fn listing_not_read_past<'a>(
    history: &mut impl Ancestry,
    reads: &'a [Placed],
    current: &[bool],
    resolution: &Placed,
    id: &str,
) -> Result<Option<&'a Placed>, ArchonError> {
    assert_eq!(reads.len(), current.len());
    assert!(!resolution.superseded && !id.is_empty());
    for (read, held) in reads.iter().zip(current) {
        if !read.holds_open(*held, id) {
            continue;
        }
        if read.head == resolution.head || !history.holds(&read.head, &resolution.head)? {
            return Ok(Some(read));
        }
    }
    Ok(None)
}

/// Whether one of the counted passes answers `fail`.
fn answered_by_a_pass(
    history: &mut impl Ancestry,
    placed: &[Placed],
    current: &[bool],
    fail: &Placed,
) -> Result<bool, ArchonError> {
    for (pass, _) in placed.iter().zip(current).filter(|(_, held)| **held) {
        if answers(history, pass, fail)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the counted `pass` read past `fail`: the commits after its head,
/// or, when that head was amended or rebased away, the change from the fork.
fn answers(history: &mut impl Ancestry, pass: &Placed, fail: &Placed) -> Result<bool, ArchonError> {
    assert!(pass.pass && !fail.pass, "a pass answers a fail");
    assert!(!pass.superseded, "a counted pass is on the branch");
    if fail.superseded {
        return Ok(pass.reads_whole());
    }
    reads_past(history, pass, fail)
}

/// Whether `by` read a later head than `earlier` and every commit after it.
fn reads_past(
    history: &mut impl Ancestry,
    by: &Placed,
    earlier: &Placed,
) -> Result<bool, ArchonError> {
    assert!(
        !earlier.superseded,
        "a superseded head has no commits after it"
    );
    let later = by.head != earlier.head && history.holds(&earlier.head, &by.head)?;
    Ok(later && covers(history, by, &earlier.head)?)
}

/// Why no named pass read the branch `head`, naming each read that does
/// not count: one that no longer holds, or a pass of an earlier head.
fn short_of(placed: &[Placed], current: &[bool], head: &str) -> String {
    assert_eq!(placed.len(), current.len(), "one mark per read");
    let stale: Vec<String> = placed
        .iter()
        .zip(current)
        .filter(|(read, held)| !**held || (read.named && read.head != head))
        .map(|(read, held)| match (read.superseded, read.pass) {
            (true, _) => superseded(read),
            (false, true) if *held => format!(
                "{} passed {}, before the head: it anchors a delta read from there but \
                 does not count",
                read.agent,
                short(&read.head)
            ),
            (false, true) => format!(
                "{} passed {} and no passing reviewer named read the commits after it",
                read.agent,
                short(&read.head)
            ),
            (false, false) => format!("{} failed {}", read.agent, short(&read.head)),
        })
        .collect();
    assert!(
        placed
            .iter()
            .all(|read| !read.pass || read.head != head || !read.named),
        "only a review with no named pass of the head is short"
    );
    let mut why = format!(
        "0 of the reviewers named passed the branch head {}, whole or as a delta from a \
         commit a named reviewer read the change up to, and the review needs one",
        short(head)
    );
    if !stale.is_empty() {
        why.push_str(&format!(" ({})", stale.join("; ")));
    }
    why
}

/// Why only `whole` of `placed` read the whole change while `owed` must,
/// naming each whole read that does not count.
fn too_few_whole(placed: &[Placed], current: &[bool], whole: usize, owed: u32) -> String {
    assert!(whole < owed as usize, "only a short review is refused");
    assert_eq!(placed.len(), current.len(), "one mark per read");
    let stale: Vec<String> = placed
        .iter()
        .zip(current)
        .filter(|(read, held)| read.reads_whole() && (read.superseded || (read.pass && !**held)))
        .map(|(read, _)| match read.superseded {
            true => superseded(read),
            false => format!(
                "{} passed {} and no passing reviewer named read the commits after it",
                read.agent,
                short(&read.head)
            ),
        })
        .collect();
    let mut why = format!(
        "{whole} of the reviewers read the whole change as the branch holds it, and this \
         item's review level needs {owed}, each a different agent; a re-review after a fix \
         needs only a delta read"
    );
    if !stale.is_empty() {
        why.push_str(&format!(" ({})", stale.join("; ")));
    }
    why
}

fn superseded(read: &Placed) -> String {
    assert!(read.superseded, "only a superseded read is named so");
    format!(
        "{} read {}, which the branch no longer holds",
        read.agent,
        short(&read.head)
    )
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(SHOWN_DIGITS)]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A straight history `c1`..`c9`: each commit follows the one before.
    struct Line;

    impl Ancestry for Line {
        fn holds(&mut self, ancestor: &str, of: &str) -> Result<bool, ArchonError> {
            Ok(ancestor <= of)
        }
    }

    fn read(agent: &str, pass: bool, head: &str, base: Option<&str>) -> Placed {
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
            claims: Arc::default(),
        }
    }

    /// A read of `head`, a commit an amend or rebase took off the branch.
    fn gone(agent: &str, pass: bool, head: &str) -> Placed {
        Placed {
            superseded: true,
            ..read(agent, pass, head, None)
        }
    }

    /// A read by a reviewer the lead delegated to earlier and did not name.
    fn earlier(agent: &str, pass: bool, head: &str, base: Option<&str>) -> Placed {
        Placed {
            named: false,
            ..read(agent, pass, head, base)
        }
    }

    /// A read by a reviewer of an earlier run's lead on this branch.
    fn carried(agent: &str, pass: bool, head: &str) -> Placed {
        Placed {
            carried: true,
            ..earlier(agent, pass, head, None)
        }
    }

    /// `c1`..`c3` on one line, `d2` beside `c2` from `c1`, and `m` merging both.
    struct Forked;

    impl Ancestry for Forked {
        fn holds(&mut self, ancestor: &str, of: &str) -> Result<bool, ArchonError> {
            let before: &[&str] = match of {
                "c2" | "d2" => &["c1"],
                "c3" => &["c1", "c2"],
                "m" => &["c1", "c2", "d2"],
                _ => &[],
            };
            Ok(ancestor == of || before.contains(&ancestor))
        }
    }

    /// `read` listing a blocker per `(wording, continued ID)` and resolving `resolved`.
    fn claiming(read: Placed, listed: &[(&str, Option<&str>)], resolved: &[&str]) -> Placed {
        let listed = listed
            .iter()
            .enumerate()
            .map(|(n, (wording, continued))| FindingClaim {
                id: format!("{}:{}", read.agent, n + 1),
                continued: continued.map(Into::into),
                blocking: true,
                description: (*wording).into(),
                path: None,
            })
            .collect();
        let resolved = resolved.iter().map(|id| (*id).into()).collect();
        Placed {
            claims: Arc::new(FindingClaims {
                listed,
                resolved,
                open: Some(BTreeSet::new()),
            }),
            ..read
        }
    }

    fn ids(open: Vec<OpenBlocker>) -> BTreeSet<String> {
        open.into_iter().map(|b| b.id).collect()
    }

    /// What the gate holds open for the record `placed` makes, judged for
    /// `head`: the reads in play, then the fails beside them, as `counted` judges.
    fn gate_open(placed: &[Placed], head: &str) -> BTreeSet<String> {
        let in_play = in_play(&mut Forked, placed).unwrap().unwrap();
        let mut open = BTreeSet::new();
        let reads: Vec<Placed> = in_play.iter().map(|i| placed[*i].clone()).collect();
        for reads in [reads, beside_play(placed, &in_play)] {
            let current = holding_passes(&mut Forked, &reads, head).unwrap();
            open.extend(ids(
                open_blockers(&mut Forked, &reads, &current, head).unwrap()
            ));
        }
        open
    }

    /// What the note lists: every read as `place` gives the note them, unnamed.
    fn note_open(placed: &[Placed], head: &str) -> BTreeSet<String> {
        let reads: Vec<Placed> = placed
            .iter()
            .map(|read| Placed {
                named: false,
                left_out: false,
                ..read.clone()
            })
            .collect();
        ids(open_for_record(&mut Forked, reads, head).unwrap())
    }

    /// The note's open blockers are the gate's: one ID for a blocker carried
    /// across a retry, a resolution only from a pass that holds for the head and
    /// that a record can count, ancestry deciding on divergent heads, and fails outside play.
    #[test]
    fn the_notes_open_blockers_are_the_gates() {
        let carried_fail = claiming(carried("agt_x", false, "c1"), &[("race", None)], &[]);
        let retried = claiming(
            read("agt_d", false, "c2", Some("c1")),
            &[("race still there", Some("agt_x:1"))],
            &[],
        );
        let resolving = claiming(read("agt_p", true, "c3", Some("c2")), &[], &["agt_x:1"]);
        let held_pass = claiming(read("agt_b", true, "c2", Some("c1")), &[], &["agt_a:1"]);
        let first = claiming(
            read("agt_a", false, "c1", None),
            &[("unchecked", None)],
            &[],
        );
        let later_fail = claiming(
            read("agt_c", false, "c3", Some("c2")),
            &[("new", None)],
            &[],
        );
        let side = claiming(
            read("agt_s", false, "d2", Some("c1")),
            &[("side regression", None), ("unchecked", Some("agt_a:1"))],
            &[],
        );
        let merged = claiming(read("agt_f", true, "m", None), &[], &["agt_s:1"]);
        // A delta from c2 nothing read up to: no record can count it.
        let unanchored_pass = claiming(earlier("agt_u", true, "c3", Some("c2")), &[], &["agt_a:1"]);
        let whole_pass = read("agt_w", true, "c1", None);
        let unanchored_fail = Placed {
            left_out: true,
            ..claiming(
                earlier("agt_l", false, "c3", Some("c2")),
                &[("leak", None)],
                &[],
            )
        };
        let cases: [(&[Placed], &str, &[&str]); 6] = [
            (&[retried.clone(), carried_fail.clone()], "c2", &["agt_x:1"]),
            (&[retried, resolving, carried_fail], "c3", &[]),
            (
                &[first.clone(), held_pass.clone(), later_fail],
                "c3",
                &["agt_a:1", "agt_c:1"],
            ),
            (&[first.clone(), side, held_pass, merged], "m", &["agt_a:1"]),
            (&[first, unanchored_pass], "c3", &["agt_a:1"]),
            (&[whole_pass, unanchored_fail], "c3", &["agt_l:1"]),
        ];
        for (placed, head, open) in cases {
            let expected: BTreeSet<String> = open.iter().map(|id| (*id).into()).collect();
            assert_eq!(gate_open(placed, head), expected, "the gate at {head}");
            assert_eq!(note_open(placed, head), expected, "the note at {head}");
        }
    }

    /// The newest listing by ancestry words an open blocker, whatever order
    /// the fails came in.
    #[test]
    fn an_open_blockers_wording_is_its_newest_listing() {
        let later = claiming(
            read("agt_b", false, "c2", Some("c1")),
            &[("still unchecked", Some("agt_a:1"))],
            &[],
        );
        let first = claiming(
            read("agt_a", false, "c1", None),
            &[("unchecked", None)],
            &[],
        );
        let open = open_blockers(&mut Forked, &[later, first], &[false, false], "c2").unwrap();
        assert_eq!(open.len(), 1, "{open:?}");
        assert_eq!(
            (open[0].id.as_str(), open[0].agent.as_str()),
            ("agt_a:1", "agt_b")
        );
        assert_eq!(open[0].description, "still unchecked");
    }

    /// A strict review carried from a capped run: three whole reads of c3, one
    /// failed, and the new lead's one delta pass of its fix from c3.
    #[test]
    fn an_earlier_runs_whole_reads_count_toward_the_level_with_one_named_delta() {
        let continued = [
            read("agt_d", true, "c4", Some("c3")),
            carried("agt_x", false, "c3"),
            carried("agt_y", true, "c3"),
            carried("agt_z", true, "c3"),
        ];
        let held = held(&continued, "c4", 3).unwrap();
        assert_eq!(held.passes, [0]);
        assert_eq!(held.carried, ["agt_x", "agt_y", "agt_z"]);
        assert!(held.implicit.is_empty(), "{:?}", held.implicit);
        let unnamed = continued.clone().map(|read| Placed {
            carried: false,
            ..read
        });
        let refused = count(&unnamed, "c4", 3).unwrap_err();
        assert!(refused.contains("review level needs 3"), "{refused}");
        let unread = count(&continued[..2], "c5", 3).unwrap_err();
        assert!(unread.contains("passed the branch head c5"), "{unread}");
    }

    /// A carried fail is no waiver: a new pass of the head it failed reads
    /// nothing past it, whole or as a delta, so it still stands.
    #[test]
    fn an_earlier_runs_fail_stands_until_a_pass_reads_past_it() {
        let same_head = [
            read("agt_d", true, "c3", None),
            carried("agt_x", false, "c3"),
            carried("agt_y", true, "c3"),
            carried("agt_z", true, "c3"),
        ];
        let refused = count(&same_head, "c3", 3).unwrap_err();
        assert!(
            refused.contains("agt_x failed the change at c3"),
            "{refused}"
        );
        let delta_failed = [
            read("agt_d", true, "c4", Some("c3")),
            carried("agt_x", true, "c3"),
            carried("agt_y", true, "c3"),
            carried("agt_z", true, "c3"),
            Placed {
                base: Some("c3".into()),
                ..carried("agt_w", false, "c4")
            },
        ];
        let refused = count(&delta_failed, "c4", 3).unwrap_err();
        assert!(
            refused.contains("agt_w failed the change at c4"),
            "{refused}"
        );
    }

    /// The verdicts of reviewers the lead named, and no other.
    fn alone(named: &[(String, Verdict)]) -> Verdicts<'_> {
        Verdicts {
            named,
            earlier: &[],
            left_out: &[],
            carried: &[],
        }
    }

    fn held(placed: &[Placed], head: &str, owed: u32) -> Result<Held, String> {
        counted(&mut Line, placed, head, owed)
            .unwrap()
            .map_err(|r| r.why)
    }

    fn count(placed: &[Placed], head: &str, owed: u32) -> Result<Vec<usize>, String> {
        held(placed, head, owed).map(|held| held.passes)
    }

    fn settles(placed: &[Placed], head: &str, owed: u32) -> bool {
        one_read_settles(&mut Line, placed, head, owed).unwrap()
    }

    /// Coverage and final-head evidence that one whole-change pass of the head settles,
    /// and what it never settles: a fail of the head, a blocker no read resolved, or a
    /// level owing more than one more whole-change read.
    #[test]
    fn one_final_read_settles_only_missing_coverage_or_head_evidence() {
        let deltas_only = [
            read("agt_a", false, "c2", Some("c1")),
            read("agt_b", true, "c3", Some("c2")),
        ];
        let unanchored = count(&deltas_only, "c3", 1).unwrap_err();
        assert!(unanchored.contains("read only from c1"), "{unanchored}");
        assert!(settles(&deltas_only, "c3", 1));
        assert!(
            !settles(&deltas_only, "c3", 2),
            "strict owes two more reads"
        );
        let one_whole = [read("agt_a", true, "c3", None)];
        let short = count(&one_whole, "c3", 2).unwrap_err();
        assert!(
            short.starts_with("1 of the reviewers read the whole"),
            "{short}"
        );
        assert!(
            settles(&one_whole, "c3", 2),
            "one more whole read makes two"
        );

        let committed_after = [read("agt_a", true, "c3", None)];
        let evidence = count(&committed_after, "c4", 1).unwrap_err();
        assert!(
            evidence.starts_with("0 of the reviewers named passed"),
            "{evidence}"
        );
        assert!(settles(&committed_after, "c4", 1));
        let beside_earlier = [
            read("agt_b", true, "c3", Some("c2")),
            earlier("agt_a", true, "c2", None),
        ];
        assert!(count(&beside_earlier, "c4", 1).is_err());
        assert!(settles(&beside_earlier, "c4", 1), "earlier reads follow it");

        let failed_head = [
            read("agt_a", true, "c3", None),
            read("agt_b", false, "c4", Some("c3")),
        ];
        assert!(!settles(&failed_head, "c4", 1), "a fail of the head stands");
        let unresolved = [
            claiming(read("agt_a", false, "c3", None), &[("race", None)], &[]),
            read("agt_b", true, "c4", Some("c3")),
        ];
        assert!(count(&unresolved, "c4", 1).is_err());
        assert!(!settles(&unresolved, "c4", 1), "an open blocker stands");
        let resolved = [
            claiming(read("agt_a", false, "c3", None), &[("race", None)], &[]),
            claiming(read("agt_b", true, "c4", Some("c3")), &[], &["agt_a:1"]),
        ];
        assert!(count(&resolved, "c4", 1).is_ok(), "nothing is owed");
    }

    #[test]
    fn a_pass_holds_for_the_head_it_read_or_with_every_later_commit_read() {
        let at_head = [read("agt_a", true, "c3", None)];
        assert_eq!(count(&at_head, "c3", 1).unwrap(), [0]);
        let stale = count(&at_head, "c4", 1).unwrap_err();
        assert!(
            stale.contains("agt_a passed c3 and no passing reviewer"),
            "{stale}"
        );
        assert!(stale.starts_with("0 of the reviewers named"), "{stale}");

        let fixed = [
            read("agt_a", true, "c3", None),
            read("agt_b", true, "c4", Some("c3")),
        ];
        assert_eq!(count(&fixed, "c4", 1).unwrap(), [0, 1]);
        let one_whole = count(&fixed, "c4", 2).unwrap_err();
        assert!(
            one_whole.starts_with("1 of the reviewers read the whole change"),
            "{one_whole}"
        );
        let anchor_only = count(&fixed[..1], "c4", 1).unwrap_err();
        assert!(
            anchor_only.starts_with("0 of the reviewers named passed the branch head c4"),
            "{anchor_only}"
        );
        let gap = [
            read("agt_a", true, "c3", None),
            read("agt_b", true, "c5", Some("c4")),
        ];
        let refused = count(&gap, "c5", 1).unwrap_err();
        assert!(refused.contains("agt_b read only from c4"), "{refused}");
    }

    /// The re-review flow: a reviewer fails, the lead fixes, another reads the fix.
    #[test]
    fn a_fail_never_counts_and_stands_until_a_pass_reads_past_it() {
        let failed = [read("agt_a", false, "c3", None)];
        let refused = count(&failed, "c3", 1).unwrap_err();
        assert!(refused.starts_with("0 of the reviewers named"), "{refused}");
        assert!(refused.contains("agt_a failed c3"), "{refused}");

        let refixed = [
            read("agt_a", false, "c3", None),
            read("agt_b", true, "c4", Some("c3")),
        ];
        assert_eq!(count(&refixed, "c4", 1).unwrap(), [1]);
        let short = count(&refixed, "c4", 2).unwrap_err();
        assert!(
            short.starts_with("1 of the reviewers read the whole change"),
            "{short}"
        );

        let overruled = [
            read("agt_a", false, "c4", None),
            read("agt_b", true, "c4", None),
        ];
        let refused = count(&overruled, "c4", 1).unwrap_err();
        assert!(
            refused.contains("agt_a failed the change at c4"),
            "{refused}"
        );
    }

    /// A strict review: three read the change, one failed, a fourth read the fix.
    /// A fix failed its delta review, and a third reviewer passed the fix of the fix.
    #[test]
    fn a_failed_fix_answered_by_a_later_delta_answers_the_fail_it_read_past() {
        let chain = [
            read("agt_a", false, "c3", None),
            read("agt_b", false, "c4", Some("c3")),
            read("agt_c", true, "c5", Some("c4")),
        ];
        assert_eq!(count(&chain, "c5", 1).unwrap(), [2]);
        let unanswered = [
            read("agt_a", false, "c3", None),
            read("agt_b", false, "c4", Some("c3")),
            read("agt_c", true, "c4", Some("c3")),
        ];
        let refused = count(&unanswered, "c4", 1).unwrap_err();
        assert!(
            refused.contains("agt_b failed the change at c4"),
            "{refused}"
        );
        let skipped = [
            read("agt_a", false, "c3", None),
            read("agt_b", false, "c4", None),
            read("agt_c", false, "c5", Some("c4")),
            read("agt_d", true, "c6", Some("c5")),
        ];
        assert_eq!(count(&skipped, "c6", 1).unwrap(), [3]);
    }

    #[test]
    fn a_strict_review_passes_in_one_round_when_all_three_pass_the_head() {
        let strict = [
            read("agt_a", true, "c3", None),
            read("agt_b", true, "c3", None),
            read("agt_c", true, "c3", None),
        ];
        assert_eq!(count(&strict, "c3", 3).unwrap(), [0, 1, 2]);
        let two = count(&strict[..2], "c3", 3).unwrap_err();
        assert!(
            two.starts_with("2 of the reviewers read the whole change"),
            "{two}"
        );
    }

    /// A strict review where one of three failed: after the fix one reviewer
    /// reads only the fix, given the open findings; no new whole-change read.
    #[test]
    fn a_strict_re_review_after_a_fix_is_one_delta_read() {
        let first = [
            read("agt_a", false, "c3", None),
            read("agt_b", true, "c3", None),
            read("agt_c", true, "c3", None),
        ];
        let fixed = [first.as_slice(), &[read("agt_d", true, "c5", Some("c3"))]].concat();
        assert_eq!(count(&fixed, "c5", 3).unwrap(), [1, 2, 3]);
        assert_eq!(
            held(&fixed, "c5", 3).unwrap().answered,
            [0],
            "the fixed fail is named"
        );
        let unnamed_fail = count(&fixed[1..], "c5", 3).unwrap_err();
        assert_eq!(unnamed_fail, too_few(2));
        let unread = count(&fixed, "c6", 3).unwrap_err();
        assert!(unread.starts_with("0 of the reviewers named"), "{unread}");
        assert!(unread.contains("agt_d passed c5"), "{unread}");
        let empty = [first.as_slice(), &[read("agt_d", true, "c3", Some("c3"))]].concat();
        let refused = count(&empty, "c5", 3).unwrap_err();
        assert!(refused.starts_with("0 of the reviewers named"), "{refused}");
    }

    /// Every first read failed: the one delta pass of the fix and the three
    /// answered fails make the strict record, not the pass alone.
    #[test]
    fn a_strict_review_whose_whole_reads_all_failed_records_them_beside_the_delta() {
        let fixed = [
            read("agt_a", false, "c3", None),
            read("agt_b", false, "c3", None),
            read("agt_c", false, "c3", None),
            read("agt_d", true, "c5", Some("c3")),
        ];
        let found = held(&fixed, "c5", 3).unwrap();
        assert_eq!((found.passes, found.answered), (vec![3], vec![0, 1, 2]));
        let unnamed = [
            read("agt_d", true, "c5", Some("c3")),
            earlier("agt_a", false, "c3", None),
            earlier("agt_b", false, "c3", None),
            earlier("agt_c", false, "c3", None),
        ];
        let refused = held(&unnamed, "c5", 3).unwrap_err();
        assert!(
            refused.starts_with("the reviewers named make a record of 1"),
            "{refused}"
        );
        assert_eq!(held(&unnamed, "c5", 1).unwrap().passes, [0]);
    }

    fn too_few(whole: usize) -> String {
        format!(
            "{whole} of the reviewers read the whole change as the branch holds it, and this \
             item's review level needs 3, each a different agent; a re-review after a fix \
             needs only a delta read"
        )
    }

    /// The re-review read `c4`, and the lead committed `c5` after it.
    #[test]
    fn a_re_review_that_skips_the_final_head_is_refused() {
        let skipped = [
            read("agt_a", false, "c3", None),
            read("agt_b", true, "c3", None),
            read("agt_c", true, "c3", None),
            read("agt_whole", true, "c4", None),
            read("agt_delta_b", true, "c4", Some("c3")),
            read("agt_delta_c", true, "c4", Some("c3")),
        ];
        let refused = count(&skipped, "c5", 3).unwrap_err();
        assert!(
            refused.starts_with("0 of the reviewers named passed the branch head c5"),
            "{refused}"
        );
        assert!(
            refused.contains("agt_whole passed c4 and no passing reviewer named"),
            "{refused}"
        );
        let standard = count(&skipped[3..4], "c5", 1).unwrap_err();
        assert!(
            standard.starts_with("0 of the reviewers named"),
            "{standard}"
        );
    }

    #[test]
    fn a_strict_review_counts_whole_reads_and_needs_one_pass_of_the_new_head() {
        let fixed = [
            read("agt_fail", false, "c3", None),
            read("agt_pass", true, "c3", None),
            read("agt_delta", true, "c4", Some("c3")),
            read("agt_whole", true, "c4", None),
        ];
        assert_eq!(count(&fixed, "c4", 3).unwrap(), [1, 2, 3]);
        let missing = count(&fixed[..3], "c4", 3).unwrap_err();
        assert_eq!(missing, too_few(2));

        // Two reviewers cancelled at c3 are replaced by whole-change reads at c4.
        let fail_anchored = [
            read("agt_fail", false, "c3", None),
            read("agt_delta", true, "c4", Some("c3")),
            read("agt_whole_a", true, "c4", None),
            read("agt_whole_b", true, "c4", None),
        ];
        assert_eq!(count(&fail_anchored, "c4", 3).unwrap(), [1, 2, 3]);
        let unanchored = count(&fail_anchored[1..2], "c4", 1).unwrap_err();
        assert!(
            unanchored.contains("nor any earlier one of this attempt, read the change up to it"),
            "{unanchored}"
        );
    }

    /// The lead amended a reviewed commit (`x3`, off the line) into `c4`.
    #[test]
    fn a_pass_of_an_amended_commit_is_superseded_and_never_counts() {
        let amended = [gone("agt_a", true, "x3"), read("agt_b", true, "c4", None)];
        assert_eq!(count(&amended, "c4", 1).unwrap(), [1]);
        let short = count(&amended, "c4", 2).unwrap_err();
        assert!(
            short.starts_with("1 of the reviewers read the whole change"),
            "{short}"
        );
        assert!(
            short.contains("agt_a read x3, which the branch no longer holds"),
            "{short}"
        );
        // `x3` sorts after `c3` in `Line`, so only the guard keeps it from anchoring.
        let unanchored = [
            gone("agt_a", true, "x3"),
            read("agt_b", true, "c4", Some("c3")),
        ];
        let refused = count(&unanchored, "c4", 1).unwrap_err();
        assert!(refused.contains("agt_b read only from c3"), "{refused}");
    }

    #[test]
    fn a_fail_of_an_amended_commit_stands_until_passes_read_the_whole_change() {
        let delta = [
            gone("agt_a", false, "x3"),
            read("agt_b", false, "c2", None),
            read("agt_c", true, "c4", Some("c2")),
        ];
        let refused = count(&delta, "c4", 1).unwrap_err();
        assert!(
            refused.contains("agt_a failed x3, which the branch no longer holds"),
            "{refused}"
        );
        let chain = [
            gone("agt_a", false, "x3"),
            read("agt_b", true, "c2", None),
            read("agt_c", true, "c4", Some("c2")),
        ];
        assert_eq!(count(&chain, "c4", 1).unwrap(), [1, 2]);
        let whole = [gone("agt_a", false, "x3"), read("agt_b", true, "c4", None)];
        assert_eq!(count(&whole, "c4", 1).unwrap(), [1]);
    }

    /// The holder named only its last delta reviewers; the whole-change pass
    /// and the delta between came from reviewers it delegated earlier.
    #[test]
    fn an_unnamed_earlier_review_anchors_a_named_delta_chain() {
        let reads = [
            read("agt_d1", true, "c5", Some("c4")),
            read("agt_d2", true, "c5", Some("c4")),
            earlier("agt_whole", true, "c3", None),
            earlier("agt_mid", true, "c4", Some("c3")),
        ];
        let found = held(&reads, "c5", 1).unwrap();
        assert_eq!(found.passes, [0, 1], "only named passes count");
        assert_eq!(found.implicit, ["agt_whole", "agt_mid"]);
        let short = count(&reads, "c5", 2).unwrap_err();
        assert!(
            short.starts_with("1 of the reviewers read the whole change"),
            "{short}"
        );
        let named = held(&reads[..2], "c5", 1).unwrap_err();
        assert!(
            named.contains("agt_d1 read only from c4, and no reviewer named"),
            "{named}"
        );
        let stray = unanchored_named(&mut Line, &reads).unwrap().unwrap();
        assert!(
            stray.ends_with("no reviewer named read the change up to it"),
            "{stray}"
        );
        let gap = held(&[reads[0].clone(), reads[2].clone()], "c5", 1).unwrap_err();
        assert!(gap.contains("agt_d1 read only from c4"), "{gap}");
        let whole = [read("agt_a", true, "c5", None), reads[2].clone()];
        let unneeded = held(&whole, "c5", 1).unwrap();
        assert!(unneeded.implicit.is_empty(), "added only when needed");
        assert_eq!(unanchored_named(&mut Line, &whole).unwrap(), None);
    }

    #[test]
    fn an_earlier_fail_that_anchors_a_delta_stands_until_a_pass_covers_it() {
        let answered = [
            read("agt_delta", true, "c5", Some("c4")),
            earlier("agt_fail", false, "c4", None),
        ];
        assert_eq!(count(&answered, "c5", 1).unwrap(), [0]);
        let open = [
            read("agt_delta", true, "c5", Some("c4")),
            earlier("agt_fail", false, "c4", None),
            earlier("agt_late", false, "c5", None),
        ];
        let refused = count(&open, "c5", 1).unwrap_err();
        assert!(
            refused.contains("agt_late failed the change at c5"),
            "{refused}"
        );
    }

    /// An amend took `x2` and `x3` off the branch: what read them anchors nothing,
    /// and a fail of one stands until a pass reads the whole change since.
    #[test]
    fn an_earlier_read_of_an_amended_commit_anchors_nothing() {
        let unnamed = |gone: Placed| Placed {
            named: false,
            ..gone
        };
        let amended = [
            read("agt_delta", true, "c4", Some("c3")),
            unnamed(gone("agt_old", true, "x3")),
        ];
        let refused = count(&amended, "c4", 1).unwrap_err();
        assert!(refused.contains("agt_delta read only from c3"), "{refused}");
        let failed = [
            read("agt_delta", true, "c4", Some("c3")),
            earlier("agt_whole", false, "c3", None),
            unnamed(gone("agt_old", false, "x2")),
        ];
        let refused = count(&failed, "c4", 1).unwrap_err();
        assert!(
            refused.contains("agt_old failed x2, which the branch no longer holds"),
            "{refused}"
        );
        let rereviewed = [
            failed[0].clone(),
            earlier("agt_rereview", true, "c3", None),
            failed[2].clone(),
        ];
        assert_eq!(count(&rereviewed, "c4", 1).unwrap(), [0]);
    }

    /// A fail by a reviewer of this attempt that the lead did not name.
    fn left(agent: &str, head: &str, base: Option<&str>) -> Placed {
        Placed {
            left_out: true,
            ..earlier(agent, false, head, base)
        }
    }

    /// The lead named the reviewer that passed the head and left out the one
    /// that failed it: the fail stands as it would named.
    #[test]
    fn a_left_out_fail_of_the_head_stands() {
        let omitted = [
            read("agt_pass", true, "c3", None),
            left("agt_fail", "c3", None),
        ];
        let refused = count(&omitted, "c3", 1).unwrap_err();
        assert!(
            refused.starts_with("reviewer agt_fail failed the change at c3"),
            "{refused}"
        );
        assert!(
            refused.contains("the record leaves that reviewer out"),
            "{refused}"
        );
        let named = [
            read("agt_pass", true, "c3", None),
            read("agt_fail", false, "c3", None),
        ];
        let also = count(&named, "c3", 1).unwrap_err();
        assert!(also.contains("agt_fail failed the change at c3"), "{also}");
    }

    /// A fail of an earlier head stands until a pass reads past it, whether
    /// the passing reviewer reads the whole fix or only the delta from it.
    #[test]
    fn a_left_out_fail_of_an_earlier_head_is_answered_by_a_pass_that_reads_past_it() {
        let whole = [
            read("agt_whole", true, "c4", None),
            left("agt_fail", "c3", None),
        ];
        let found = held(&whole, "c4", 1).unwrap();
        assert_eq!((found.passes, found.implicit), (vec![0], vec![]));
        let delta = [
            read("agt_first", true, "c3", None),
            read("agt_delta", true, "c4", Some("c3")),
            left("agt_fail", "c3", None),
        ];
        assert_eq!(count(&delta, "c4", 1).unwrap(), [0, 1]);
    }

    /// The fix was amended into the failed commit: a whole-change pass answers
    /// the fail, and a delta chain resting on a fail does not.
    #[test]
    fn a_left_out_fail_of_an_amended_commit_stands_until_a_whole_change_pass() {
        let amended = |fail: Placed| Placed {
            superseded: true,
            ..fail
        };
        let fail = amended(left("agt_fail", "x3", None));
        let whole = [read("agt_whole", true, "c4", None), fail.clone()];
        assert_eq!(count(&whole, "c4", 1).unwrap(), [0]);
        let on_a_fail = [
            read("agt_first", false, "c2", None),
            read("agt_delta", true, "c4", Some("c2")),
            fail,
        ];
        let refused = count(&on_a_fail, "c4", 1).unwrap_err();
        assert!(
            refused.starts_with("reviewer agt_fail failed x3, which the branch no longer holds"),
            "{refused}"
        );
        assert_eq!(count(&on_a_fail[..2], "c4", 1).unwrap(), [1]);
    }

    /// An earlier fail that anchors a named delta is judged in play, and the
    /// review records it as the anchor.
    #[test]
    fn a_left_out_fail_that_anchors_a_named_delta_is_answered_in_play() {
        let anchored = [
            read("agt_delta", true, "c4", Some("c3")),
            left("agt_fail", "c3", None),
        ];
        let found = held(&anchored, "c4", 1).unwrap();
        assert_eq!(
            (found.passes, found.implicit),
            (vec![0], vec!["agt_fail".to_owned()])
        );
        let open = [
            read("agt_delta", true, "c4", Some("c3")),
            left("agt_fail", "c3", None),
            left("agt_late", "c4", None),
        ];
        let refused = count(&open, "c4", 1).unwrap_err();
        assert!(
            refused.contains("agt_late failed the change at c4"),
            "{refused}"
        );
    }

    /// Git in `dir` with no config but the repository's own and a throwaway identity.
    fn git(dir: &Path, args: &[&str]) -> String {
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let git = worktree::daemon_git::DaemonGit::sealed_in(dir).args(who);
        git.args(args.iter().copied()).text().unwrap()
    }

    /// Commit `file` in `dir`; the new commit.
    fn commit(dir: &Path, file: &str) -> String {
        std::fs::write(dir.join(file), file).unwrap();
        git(dir, &["add", file]);
        git(dir, &["commit", "-q", "-m", file]);
        git(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn a_review_from_the_fetched_base_a_refresh_merged_reads_the_whole_change() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        git(&repo, &["init", "-q", "--initial-branch=main"]);
        let fork = commit(&repo, "base.txt");
        git(&repo, &["checkout", "-q", "-b", "run"]);
        commit(&repo, "change.txt");
        git(&repo, &["checkout", "-q", "--detach", &fork]);
        let upstream = commit(&repo, "upstream.txt");
        git(
            &repo,
            &["update-ref", "refs/remotes/origin/main", &upstream],
        );
        git(&repo, &["checkout", "-q", "run"]);
        git(&repo, &["merge", "-q", "--no-edit", &upstream]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        let verdict = Verdict {
            pass: true,
            head: head.clone(),
            base: Some(upstream.clone()),
            scope_known: true,
            findings: None,
            blocking: None,
            blocking_findings: Vec::new(),
            listed_findings: Vec::new(),
            resolved_findings: Vec::new(),
            open_findings: Some(Vec::new()),
            escalate: None,
        };
        let named = [("agt_r".to_owned(), verdict)];

        let mut history = History::new(&repo);
        let (at, placed) = place(
            &mut history,
            Base {
                branch: "main",
                onto_head: None,
                merged_from: None,
            },
            alone(&named),
        )
        .unwrap()
        .unwrap();
        assert_eq!(at, head);
        assert_eq!(
            placed[0].base, None,
            "the local `main` is stale at {fork}; the fetched base is where the change starts"
        );

        git(&repo, &["update-ref", "-d", "refs/remotes/origin/main"]);
        let (_, placed) = place(
            &mut history,
            Base {
                branch: "main",
                onto_head: None,
                merged_from: None,
            },
            alone(&named),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            placed[0].base.as_deref(),
            Some(upstream.as_str()),
            "without the fetched base the same read is only a delta"
        );
    }

    /// A refresh's reviewer reads the resolution from the merge's first parent:
    /// with that head recorded the read is whole, without it only a delta.
    #[test]
    fn a_refresh_review_of_its_resolution_from_the_merged_into_head_is_whole() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        git(&repo, &["init", "-q", "--initial-branch=main"]);
        let fork = commit(&repo, "base.txt");
        git(&repo, &["checkout", "-q", "-b", "run"]);
        let from = commit(&repo, "change.txt");
        git(&repo, &["checkout", "-q", "main"]);
        let upstream = commit(&repo, "upstream.txt");
        git(&repo, &["checkout", "-q", "run"]);
        git(&repo, &["merge", "-q", "--no-edit", &upstream]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        assert_ne!(fork, upstream, "the base moved");
        let verdict = Verdict {
            pass: true,
            head: head.clone(),
            base: Some(from.clone()),
            scope_known: true,
            findings: None,
            blocking: None,
            blocking_findings: Vec::new(),
            listed_findings: Vec::new(),
            resolved_findings: Vec::new(),
            open_findings: Some(Vec::new()),
            escalate: None,
        };
        let named = [("agt_r".to_owned(), verdict)];
        let mut base = Base {
            branch: "main",
            onto_head: None,
            merged_from: Some(from.as_str()),
        };
        let mut history = History::new(&repo);
        let (_, placed) = place(&mut history, base, alone(&named)).unwrap().unwrap();
        assert_eq!(placed[0].base, None, "the resolution is the whole change");
        base.merged_from = None;
        let (_, placed) = place(&mut history, base, alone(&named)).unwrap().unwrap();
        assert_eq!(placed[0].base.as_deref(), Some(from.as_str()));
    }

    /// What `agent` told of the change at `head`, read from `base` or whole.
    fn told(agent: &str, pass: bool, head: &str, base: Option<&str>) -> (String, Verdict) {
        let verdict = Verdict {
            pass,
            head: head.to_owned(),
            base: base.map(str::to_owned),
            scope_known: true,
            findings: None,
            blocking: None,
            blocking_findings: Vec::new(),
            listed_findings: Vec::new(),
            resolved_findings: Vec::new(),
            open_findings: Some(Vec::new()),
            escalate: None,
        };
        (agent.to_owned(), verdict)
    }

    fn agents(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    /// Cut to a record's limit beside a read since amended away, a named fail keeps the
    /// delta that answers its blocker, though that delta ranks last: a whole pass goes instead.
    #[test]
    fn a_cut_keeps_the_delta_that_answers_a_named_fail_though_it_ranks_last() {
        let fail = claiming(read("agt_f", false, "c1", None), &[("race", None)], &[]);
        let answer = claiming(read("agt_z", true, "c2", Some("c1")), &[], &["agt_f:1"]);
        let placed = [
            gone("agt_x", true, "b1"),
            read("agt_h", true, "c2", None),
            read("agt_a", true, "c1", None),
            fail,
            answer,
        ];
        assert!(
            held(&placed, "c2", 2).is_ok(),
            "every read makes the review"
        );
        let first_three = [placed[1].clone(), placed[3].clone(), placed[2].clone()];
        let unanswered = held(&first_three, "c2", 2).unwrap_err();
        assert!(unanswered.contains("agt_f:1"), "{unanswered}");

        let ranked = agents(&["agt_h", "agt_f", "agt_a", "agt_z"]);
        let cut = cut_to(&mut Line, &placed, ("c2", 2), &ranked, 3).unwrap();
        assert_eq!(cut, Some(agents(&["agt_h", "agt_f", "agt_z"])));
        let named = [placed[1].clone(), placed[3].clone(), placed[4].clone()];
        assert!(
            held(&named, "c2", 2).is_ok(),
            "the cut makes the review alone"
        );
    }

    #[test]
    fn a_cut_can_replace_a_ranked_fail_and_its_answers_with_a_whole_pass() {
        let fail = claiming(
            read("agt_f", false, "c1", None),
            &[("race", None), ("leak", None)],
            &[],
        );
        let placed = [
            gone("agt_x", true, "b1"),
            gone("agt_y", true, "b1"),
            gone("agt_z", true, "b1"),
            read("agt_h", true, "c2", None),
            fail,
            claiming(read("agt_a", true, "c2", Some("c1")), &[], &["agt_f:1"]),
            claiming(read("agt_b", true, "c2", Some("c1")), &[], &["agt_f:2"]),
            read("agt_p", true, "c1", None),
        ];
        let ranked = agents(&["agt_h", "agt_f", "agt_p", "agt_a", "agt_b"]);
        assert!(held(&placed, "c2", 2).is_ok());
        let cut = cut_to(&mut Line, &placed, ("c2", 2), &ranked, 2).unwrap();
        assert_eq!(cut, Some(agents(&["agt_h", "agt_p"])));
        assert!(held(&[placed[3].clone(), placed[7].clone()], "c2", 2).is_ok());
        let impossible = cut_to(&mut Line, &placed[..7], ("c2", 2), &ranked, 3).unwrap();
        assert_eq!(impossible, None);
    }

    #[test]
    fn a_cut_cannot_shorten_a_delta_chain_by_naming_interchangeable_reads() {
        let mut placed = (0..12)
            .map(|i| gone(&format!("agt_old{i}"), true, "b1"))
            .collect::<Vec<_>>();
        placed.push(read("agt_whole", true, "c00", None));
        for step in 1..=12 {
            let (base, head) = (format!("c{:02}", step - 1), format!("c{step:02}"));
            for copy in 0..3 {
                placed.push(read(
                    &format!("agt_{step}_{copy}"),
                    true,
                    &head,
                    Some(&base),
                ));
            }
        }
        assert!(held(&placed, "c12", 1).is_ok());
        assert_eq!(
            cut_to(&mut Line, &placed, ("c12", 1), &[], 12).unwrap(),
            None
        );
    }

    /// A pass of the head on a line of deltas needs each of them named once a read of a
    /// rewritten history is left out. Named, that read lets those left out stand beside.
    #[test]
    fn a_cut_names_a_read_of_a_rewritten_history_when_the_rest_must_stand_beside() {
        let placed = [
            gone("agt_x", true, "b1"),
            read("agt_a", true, "c1", None),
            read("agt_b", true, "c2", Some("c1")),
            read("agt_c", true, "c3", Some("c2")),
        ];
        assert!(
            held(&placed, "c3", 1).is_ok(),
            "every read makes the review"
        );
        let ranked = agents(&["agt_c", "agt_b", "agt_a"]);
        let three = cut_to(&mut Line, &placed, ("c3", 1), &ranked, 3).unwrap();
        assert_eq!(three, Some(ranked.clone()), "the line stands alone");
        let two = cut_to(&mut Line, &placed, ("c3", 1), &ranked, 2).unwrap();
        let beside_it = agents(&["agt_c", "agt_x"]);
        assert_eq!(two, Some(beside_it), "the line stands beside");
        let beside = |at: usize| Placed {
            named: false,
            carried: true,
            ..placed[at].clone()
        };
        let judged = [placed[3].clone(), placed[0].clone(), beside(1), beside(2)];
        let as_recorded = held(&judged, "c3", 1);
        assert!(as_recorded.is_ok(), "{as_recorded:?}");
        let one = cut_to(&mut Line, &placed, ("c3", 1), &ranked, 1).unwrap();
        assert_eq!(one, None, "that read and a pass of the head are two names");

        let carried = cut_to(&mut Line, &placed[1..], ("c3", 1), &ranked, 2).unwrap();
        assert_eq!(carried, Some(agents(&["agt_c", "agt_b"])));
        let alone = cut_to(&mut Line, &placed[1..], ("c3", 1), &ranked, 1).unwrap();
        assert_eq!(
            alone,
            Some(agents(&["agt_c"])),
            "the head's pass is kept last"
        );
    }

    /// Reads that do not make the review together have no cut: within a record's limit or
    /// not, a fail none of them answers stands.
    #[test]
    fn a_cut_is_made_only_of_reads_that_make_the_review_together() {
        let fail = claiming(read("agt_f", false, "c1", None), &[("race", None)], &[]);
        let placed = [read("agt_h", true, "c2", None), fail];
        let open = held(&placed, "c2", 1).unwrap_err();
        assert!(open.contains("agt_f:1"), "{open}");
        let ranked = agents(&["agt_h", "agt_f"]);
        let cut = cut_to(&mut Line, &placed, ("c2", 1), &ranked, 2).unwrap();
        assert_eq!(cut, None, "no names make a review the reads do not");
    }

    /// A review judged in two steps reads one head. Three pass the first commit whole, a
    /// fourth fails it and a fifth passes the fix. With the worktree moved back between the
    /// steps, the three names stand there alone: placed at the first step's head, they do not.
    #[test]
    fn reads_placed_at_an_earlier_step_s_head_do_not_follow_a_worktree_moved_since() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        git(&repo, &["init", "-q", "--initial-branch=main"]);
        commit(&repo, "base.txt");
        git(&repo, &["checkout", "-q", "-b", "run"]);
        let (first, fixed) = (commit(&repo, "change.txt"), commit(&repo, "fix.txt"));
        let passed = ["agt_a", "agt_b", "agt_c"].map(|by| told(by, true, &first, None));
        let after = [
            told("agt_f", false, &first, None),
            told("agt_g", true, &fixed, Some(&first)),
        ];
        let every: Vec<(String, Verdict)> = passed.iter().chain(&after).cloned().collect();
        let base = Base {
            branch: "main",
            onto_head: None,
            merged_from: None,
        };
        let mut history = History::new(&repo);
        let (judged, placed) = place(&mut history, base, alone(&every)).unwrap().unwrap();
        assert_eq!(judged, fixed, "the history is judged at the fix");
        let whole = counted(&mut history, &placed, &judged, 3).unwrap();
        assert!(whole.is_ok(), "the fix's pass answers the fail: {whole:?}");

        git(&repo, &["reset", "-q", "--hard", &first]);
        let named = || Verdicts {
            named: &passed,
            earlier: &[],
            left_out: &[],
            carried: &after,
        };
        let mut moved = History::new(&repo);
        let (head, placed) = place(&mut moved, base, named()).unwrap().unwrap();
        assert_eq!(
            head, first,
            "read afresh, the branch ends where it was moved"
        );
        let unpinned = counted(&mut moved, &placed, &head, 3).unwrap();
        assert!(
            unpinned.is_ok(),
            "there the fix's read is gone and takes the fail with it: {unpinned:?}"
        );
        let pinned = place_at(&mut moved, base, named(), judged.clone());
        let (head, placed) = pinned.unwrap().unwrap();
        assert_eq!(head, fixed, "the second step keeps the first's head");
        let refused = counted(&mut moved, &placed, &head, 3)
            .unwrap()
            .unwrap_err()
            .why;
        assert!(
            refused.contains("passed the branch head"),
            "no name read the fix: {refused}"
        );
    }

    /// A delta from its own head read nothing, so it neither counts nor anchors.
    #[test]
    fn a_read_from_its_own_head_is_refused_as_an_empty_diff() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        git(&repo, &["init", "-q", "--initial-branch=main"]);
        commit(&repo, "base.txt");
        git(&repo, &["checkout", "-q", "-b", "run"]);
        let first = commit(&repo, "change1.txt");
        let head = commit(&repo, "change2.txt");
        let verdict = |base: &str| Verdict {
            pass: true,
            head: head.clone(),
            base: Some(base.to_owned()),
            scope_known: true,
            findings: None,
            blocking: None,
            blocking_findings: Vec::new(),
            listed_findings: Vec::new(),
            resolved_findings: Vec::new(),
            open_findings: Some(Vec::new()),
            escalate: None,
        };
        let base = Base {
            branch: "main",
            onto_head: None,
            merged_from: None,
        };
        let mut history = History::new(&repo);
        let empty = [("agt_empty".to_owned(), verdict(&head))];
        let refused = place(&mut history, base, alone(&empty))
            .unwrap()
            .unwrap_err();
        assert!(
            refused.starts_with("reviewer agt_empty read from its own head"),
            "{refused}"
        );
        assert!(refused.ends_with("an empty diff"), "{refused}");
        let delta = [("agt_delta".to_owned(), verdict(&first))];
        let (_, placed) = place(&mut history, base, alone(&delta)).unwrap().unwrap();
        assert_eq!(placed[0].base.as_deref(), Some(first.as_str()));
    }

    /// A pull request of two commits on `main`, and a run branch of two commits
    /// forked at its head: (pull request's first commit, its head, run's first, run's head).
    fn onto_run(repo: &Path) -> (String, String, String, String) {
        git(repo, &["init", "-q", "--initial-branch=main"]);
        commit(repo, "base.txt");
        git(repo, &["checkout", "-q", "-b", "pr"]);
        let first = commit(repo, "pr1.txt");
        let onto = commit(repo, "pr2.txt");
        git(repo, &["checkout", "-q", "-b", "run"]);
        let change = commit(repo, "change1.txt");
        let head = commit(repo, "change2.txt");
        (first, onto, change, head)
    }

    /// The base the placed read of `head` from `from` keeps, for a run on `main`.
    fn kept_base(repo: &Path, onto: Option<&str>, head: &str, from: &str) -> Option<String> {
        let verdict = Verdict {
            pass: true,
            head: head.to_owned(),
            base: Some(from.to_owned()),
            scope_known: true,
            findings: None,
            blocking: None,
            blocking_findings: Vec::new(),
            listed_findings: Vec::new(),
            resolved_findings: Vec::new(),
            open_findings: Some(Vec::new()),
            escalate: None,
        };
        let named = [("agt_r".to_owned(), verdict)];
        let base = Base {
            branch: "main",
            onto_head: onto,
            merged_from: None,
        };
        let mut history = History::new(repo);
        let (_, placed) = place(&mut history, base, alone(&named)).unwrap().unwrap();
        placed[0].base.clone()
    }

    #[test]
    fn an_onto_items_change_starts_at_the_frozen_head_not_the_pull_requests_fork() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        let (first, onto, change, head) = onto_run(&repo);
        let at = Some(onto.as_str());

        assert_eq!(kept_base(&repo, at, &head, &onto), None);
        assert_eq!(kept_base(&repo, at, &head, &first), None);
        assert_eq!(
            kept_base(&repo, at, &head, &change).as_deref(),
            Some(change.as_str()),
            "a read from after the frozen head is a delta needing an anchor"
        );
    }

    #[test]
    fn without_onto_a_read_from_the_pull_requests_head_is_only_a_delta() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        let (_, onto, _, head) = onto_run(&repo);
        assert_eq!(
            kept_base(&repo, None, &head, &onto).as_deref(),
            Some(onto.as_str())
        );
    }

    #[test]
    fn an_onto_item_that_took_a_newer_base_reads_whole_from_either_start() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        let (_, onto, _, _) = onto_run(&repo);
        git(&repo, &["checkout", "-q", "main"]);
        let newer = commit(&repo, "newer.txt");
        git(&repo, &["checkout", "-q", "run"]);
        git(&repo, &["merge", "-q", "--no-edit", "main"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["checkout", "-q", "main"]);
        let at = Some(onto.as_str());

        assert_eq!(kept_base(&repo, at, &head, &onto), None);
        assert_eq!(kept_base(&repo, at, &head, &newer), None);
    }
}
