//! A declared review is checked against Aether and the run's branch, never
//! taken from the lead's word: each reviewer the lead names must be an agent
//! it delegated to whose own result passed the change as the branch holds it.
//! A named delta read it left unanchored may rest on a fresh lead's settled
//! earlier reviewers, which Archon finds, checks and records itself. A
//! reviewer of the attempt that failed the change counts, named or not. Reads
//! from the item's earlier runs on the branch, and from this run's earlier attempts
//! by other leads, count while it still holds their heads; a lead that delegated no
//! reviewer rests on them alone while they cover its head.

mod admission;
mod coverage;
mod handoff;
mod record;
pub(super) mod recovery;
mod restate;
mod rounds;

use std::collections::{BTreeSet, VecDeque};
use std::future::Future;

use archon_core::aether_ids::AetherAgentId;
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::model::ModelRef;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::protocol::Reply;
use archon_core::pull_request::OntoPullRequest;
use archon_core::repo::Repo;
use archon_core::run::{PipelineRun, StageOutcome, StageRun};
use archon_pipeline::review::{
    self, BlockerDecisions, MAX_NAMED_REVIEWERS, OpenBlocker, Reviewer, Verdict,
};
use archon_pipeline::spec::Owed;
use archon_pipeline::{Refusal, Remedy, ShipRecord};
use archon_queue::RunReview;

use super::recover;
use crate::context::DaemonContext;
use crate::worktree;
use crate::worktree::shadow::Shadow;
use crate::worktree::stack::{self, is_commit_id};
pub(crate) use admission::{active_slots, reviewer_waits, reviewer_wakes};
pub use admission::{admit_waiting, on_reviewer_created, on_reviewer_ended};
use coverage::{Base, Held, History, Verdicts};
pub(super) use handoff::{FindingsFile, write_report};
use record::{RecordedIds, Report, same_run_blockers};
pub(super) use record::{attach as attach_rounds, prior_handoff, reviewer_order};
pub(super) use restate::reviewer_unreadable;
pub(super) use rounds::{attempt_resumed, recount, reviewer_settled};

/// Direct reviewer children of `lead` in `beneath`.
pub(super) fn direct_reviewers<'a>(
    lead: &AetherAgentId,
    beneath: &'a [Descendant],
) -> impl Iterator<Item = &'a Descendant> {
    beneath
        .iter()
        .filter(move |d| d.parent == *lead && d.role.eq_ignore_ascii_case(REVIEWER_ROLE))
}

/// Agents named in a refusal: enough to see what the lead delegated to.
const MAX_LISTED: usize = 6;

/// A review Archon found holds: the named reviewers it rests on (the passes
/// and the whole-change fails they answered), and the earlier reviewers it
/// added to anchor their delta reads.
#[derive(Debug)]
struct Found {
    reviewers: Vec<Reviewer>,
    /// The branch head the passes were held to.
    head: String,
    /// Where a review item's whole pull request started, from GitHub's base.
    fork: Option<String>,
    implicit: Vec<String>,
    /// What every reviewer read returned, fails included.
    reads: Vec<Read>,
    /// The readers the branch places as whole-change ones, whatever base each gave.
    whole: Vec<String>,
    /// The reviewer ids Archon resolved other than as the lead named them.
    corrections: Vec<String>,
    decisions: BlockerDecisions,
}

impl Found {
    /// The pass a record names for this review; `None` when it rests on no reader, or on
    /// more than a record names.
    fn submission(&self) -> Option<serde_json::Value> {
        let agents = if self.reads.is_empty() {
            self.reviewers
                .iter()
                .map(|reviewer| reviewer.agent.as_str())
                .collect()
        } else {
            self.nameable()
        };
        let fits = !agents.is_empty() && agents.len() <= MAX_NAMED_REVIEWERS;
        fits.then(|| serde_json::json!({"verdict": "pass", "reviewers": agents}))
    }

    /// The readers to name for this review: all of them when a record holds them, else
    /// the reviewers it rests on, those a cut record needs first. A caller cuts these.
    fn nameable(&self) -> Vec<&str> {
        assert!(!self.reads.is_empty(), "a verified review has evidence");
        assert!(
            !self.reviewers.is_empty(),
            "a verified review counts reviewers"
        );
        let readers: Vec<&str> = self.reads.iter().map(|(by, _)| by.as_str()).collect();
        if readers.len() <= MAX_NAMED_REVIEWERS {
            return readers;
        }
        let mut rested: Vec<&str> = (self.reviewers.iter())
            .map(|reviewer| reviewer.agent.as_str())
            .filter(|agent| readers.contains(agent))
            .collect();
        rested.sort_unstable();
        rested.dedup();
        let anchored = self.anchored_pass(&rested);
        // Stable: a record cut to its limit keeps a pass of the head and what it stands on.
        rested.sort_by_key(|agent| self.rank(agent, &anchored));
        rested
    }

    /// Whether the branch places `agent`'s read as one of the whole change: a base at
    /// or behind where the change starts reads all of it.
    fn reads_whole(&self, agent: &str) -> bool {
        self.whole.iter().any(|whole| whole == agent)
    }

    /// The fewest passes among `rested` that lead from a pass of the head back to a
    /// whole-change read, each delta starting where the next read up to: a cut keeps them first.
    fn anchored_pass<'a>(&'a self, rested: &[&'a str]) -> Vec<&'a str> {
        assert!(!rested.is_empty(), "a review that holds rests on a reader");
        let read_by = |agent: &str| self.reads.iter().find(|(by, _)| by == agent);
        let passes: Vec<&Read> = (rested.iter().filter_map(|agent| read_by(agent)))
            .filter(|(_, read)| read.pass)
            .collect();
        let of_head = |at: &usize| rounds::same_commit(&self.head, &passes[*at].1.head);
        let mut heads: Vec<usize> = (0..passes.len()).filter(of_head).collect();
        // A whole-change pass of the head stands on no other read, so it is tried first.
        heads.sort_by_key(|at| !self.reads_whole(&passes[*at].0));
        let mut met: Vec<bool> = (0..passes.len()).map(|at| heads.contains(&at)).collect();
        let mut toward_head: Vec<Option<usize>> = vec![None; passes.len()];
        let mut next: VecDeque<usize> = heads.iter().copied().collect();
        // Breadth first: the first whole-change read met ends a shortest chain.
        while let Some(at) = next.pop_front() {
            let (agent, read) = passes[at];
            if self.reads_whole(agent) {
                let chain = chain_from_head(&passes, &toward_head, at);
                let from_head = heads.iter().any(|head| passes[*head].0 == chain[0]);
                assert!(from_head, "a chain starts at a pass of the head");
                return chain;
            }
            let Some(base) = read.base.as_deref() else {
                continue;
            };
            let starts: Vec<usize> = (0..passes.len())
                .filter(|from| !met[*from] && rounds::same_commit(base, &passes[*from].1.head))
                .collect();
            for from in starts {
                met[from] = true;
                toward_head[from] = Some(at);
                next.push_back(from);
            }
        }
        // No chain ends at a whole-change read: a pass of the head leads the cut alone.
        let alone = heads.first().map(|at| passes[*at].0.as_str());
        alone.into_iter().collect()
    }

    /// Where `agent` stands in a cut record: the `anchored` pass of the head in its order,
    /// then whole-change reads, then readers of earlier heads, then other passes of the head.
    fn rank(&self, agent: &str, anchored: &[&str]) -> usize {
        if let Some(at) = anchored.iter().position(|kept| *kept == agent) {
            return at;
        }
        let read = self.reads.iter().find(|(by, _)| by == agent);
        let (_, read) = read.expect("a reviewer to name is a reader");
        let after = match (
            self.reads_whole(agent),
            rounds::same_commit(&self.head, &read.head),
        ) {
            (true, _) => 0,
            (false, false) => 1,
            (false, true) => 2,
        };
        anchored.len() + after
    }
}

/// The readers from a pass of the head to the read at `end`, each step given by
/// `toward_head`: the pass of the head first, the read it stands on last.
fn chain_from_head<'a>(
    passes: &[&'a Read],
    toward_head: &[Option<usize>],
    end: usize,
) -> Vec<&'a str> {
    assert_eq!(passes.len(), toward_head.len(), "one step per pass");
    let mut chain = vec![passes[end].0.as_str()];
    let mut at = end;
    while let Some(after) = toward_head[at] {
        chain.push(passes[after].0.as_str());
        at = after;
        assert!(
            chain.len() <= passes.len(),
            "each pass is on the chain once"
        );
    }
    chain.reverse();
    chain
}

#[derive(Default)]
pub(super) struct Verified {
    pub review: Option<RunReview>,
    pub decisions: Option<Box<BlockerDecisions>>,
}

/// The reviewers a review rests on, the verdicts they returned and how their
/// ids were resolved.
struct Chosen<'a> {
    picked: Vec<&'a Descendant>,
    verdicts: Vec<Read>,
    corrections: Vec<String>,
}

/// What Archon puts on the record: the review it found, or why not.
type Finding = Result<Found, Refusal>;

/// A reviewer's agent id and the verdict its task returned.
type Read = (String, Verdict);

/// Check and record a live reviewer's round verdict without ending its session.
pub(super) async fn check_submission(
    ctx: &DaemonContext,
    stage: &StageRun,
    agent: &AetherAgentId,
    sent: super::restatement::Submitted<'_>,
) -> Result<Reply, ArchonError> {
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("a live review has a lead");
    assert_ne!(
        lead, agent,
        "a lead cannot check a child verdict as its own"
    );
    assert!(!stage.state.is_terminal());
    let beneath = ctx.backend.descendants(lead).await?;
    let Some(child) = direct_reviewers(lead, &beneath).find(|child| {
        child.agent == *agent && child.state == DescendantState::Live && child.task.is_some()
    }) else {
        return Err(ArchonError::Forbidden(
            "only a live reviewer can submit its verdict".into(),
        ));
    };
    let outcome = StageOutcome::Completed {
        summary: sent.summary.to_owned(),
        structured: sent.structured.cloned(),
    };
    rounds::record_live_submission(ctx, stage, (lead, child, &beneath), outcome, None)
        .await?
        .map(|_| Reply::Ok)
        .map_err(ArchonError::Invalid)
}

/// Process a verdict message sent directly from a live persistent reviewer to its lead.
pub async fn reviewer_message(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    seq: u64,
    text: &str,
) -> Result<(), ArchonError> {
    reviewer_inbox_event(ctx, lead, reviewer, (seq, None), text).await
}

pub(crate) async fn reviewer_inbox_event(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    (seq, event): (u64, Option<u64>),
    text: &str,
) -> Result<(), ArchonError> {
    // Reviewers may also ask questions or report progress to the lead.
    let Some(text) = text.trim().strip_prefix("REVIEW VERDICT:") else {
        return Ok(());
    };
    let text = text.trim();
    if lead == reviewer {
        return Ok(());
    }
    let stage = ctx.store.lock().await.stage_run_by_agent(lead)?;
    let Some(stage) = stage.filter(|s| !s.state.is_terminal()) else {
        return Ok(());
    };
    let mut beneath = ctx.backend.descendants(lead).await?;
    if !beneath.iter().any(|child| child.agent == *reviewer)
        && let Some(saved) = admitted_sender(&*ctx.store.lock().await, &stage, lead, reviewer)?
    {
        beneath.push(saved);
    }
    let Some(child) = direct_reviewers(lead, &beneath).find(|d| d.agent == *reviewer) else {
        return Ok(());
    };
    if child.state != DescendantState::Live
        && !rounds::load_from(&*ctx.store.lock().await, &stage.id)?
            .admitted_reviewers
            .contains(&reviewer.to_string())
    {
        return Ok(());
    }
    let outcome = StageOutcome::Completed {
        summary: text.to_owned(),
        structured: serde_json::from_str(text).ok(),
    };
    if let Err(reply) = rounds::record_live_submission(
        ctx,
        &stage,
        (lead, child, &beneath),
        outcome,
        Some((seq, event)),
    )
    .await?
    {
        let key = format!(
            "archon:review-msg-reply:{}:{}:{seq}:{}",
            stage.id,
            reviewer,
            handoff::digest(&reply)
        );
        let _ = rounds::tell(ctx, reviewer, &reply, &key).await?;
    }
    Ok(())
}

fn admitted_sender(
    store: &archon_queue::Store,
    stage: &StageRun,
    lead: &AetherAgentId,
    agent: &AetherAgentId,
) -> Result<Option<Descendant>, ArchonError> {
    let tally = rounds::load_from(store, &stage.id)?;
    if !tally.admitted_reviewers.contains(&agent.to_string())
        || store.delegated_parent(agent)?.as_ref() != Some(lead)
    {
        return Ok(None);
    }
    let delegated = store
        .delegated_beneath(lead, false)?
        .into_iter()
        .find(|d| &d.agent == agent && &d.parent == lead);
    Ok(delegated.map(|d| Descendant {
        agent: d.agent,
        parent: d.parent,
        model: d.model,
        effort: d.effort,
        role: REVIEWER_ROLE.into(),
        state: DescendantState::Stopped,
        task: None,
        deadline: None,
        cost_budget_usd: None,
    }))
}

/// The verdicts of the reviewers earlier leads of a stage delegated to on its run's
/// branch, each beside the reviewer it names, in the same order.
#[derive(Debug, Default)]
struct Carried {
    persistent_reviewers: BTreeSet<String>,
    replacements: Vec<admission::replacement::Replacement>,
    reads: Vec<Read>,
    reviewers: Vec<Reviewer>,
    /// Results that stand beside the carried review without earning coverage.
    objections: Vec<Read>,
    /// An earlier recorded fail could not be read, so nothing is carried.
    lost: bool,
}

impl Carried {
    fn check_resolutions(
        &self,
        decisions: &BlockerDecisions,
        persistent_local: impl Fn(&str) -> bool,
        replacement: Option<&admission::replacement::Replacement>,
    ) -> Result<(), Refusal> {
        let persistent =
            |agent: &str| self.persistent_reviewers.contains(agent) || persistent_local(agent);
        for (id, resolution) in &decisions.resolved {
            if !resolution.inferred
                && self
                    .replacements
                    .iter()
                    .chain(replacement)
                    .any(|r| r.authorizes(&resolution.agent, id))
            {
                continue;
            }
            record::check_owner(&resolution.agent, id, persistent).map_err(Refusal::work)?;
        }
        Ok(())
    }
}

/// What checking the verdicts against the branch came to.
enum Checked {
    /// The passes hold for the branch at this head, a review item's change
    /// read from this fork.
    Held(Held, String, Option<String>),
    Refused(Refusal),
    /// The passes hold, but the ship record names another tree than the head's:
    /// rewriting the record answers that.
    Misrecorded(String),
    /// A named delta read needs an anchor, and the earlier reviewers were not
    /// read: why it is refused if none anchors it.
    Unanchored(String),
}

/// `outcome` with Archon's own finding on the review pass it claims, for a
/// `stage` owing `owed`, and the review it verified when that pass holds.
/// `Err` while Aether cannot be asked.
pub(super) async fn verify(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    owed: Owed,
    outcome: StageOutcome,
) -> Result<(StageOutcome, Verified), ArchonError> {
    assert_eq!(
        stage.run, run.id,
        "a stage's review is checked with its own run"
    );
    let StageOutcome::Completed {
        summary,
        structured,
    } = outcome
    else {
        return Ok((outcome, Verified::default()));
    };
    let delegated_ship = !owed.ship_record
        && owed
            .review
            .is_some_and(|d| d.reviewers > 0 && !d.records_verdict);
    if structured.is_none() && !delegated_ship {
        return Ok((
            StageOutcome::Completed {
                summary,
                structured,
            },
            Verified::default(),
        ));
    }
    let mut structured = structured.unwrap_or_else(|| serde_json::json!({}));
    let record = owed
        .ship_record
        .then(|| ShipRecord::read(Some(&structured)));
    let shipped = record.and_then(Result::ok).map(|record| record.tree);
    let count = owed.review.map_or(0, |duty| duty.reviewers);
    let verified = settle_review(
        ctx,
        run,
        stage,
        (count, delegated_ship),
        &mut structured,
        shipped,
    )
    .await?;
    Ok((
        StageOutcome::Completed {
            summary,
            structured: Some(structured),
        },
        verified,
    ))
}

async fn settle_review(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    (count, delegated_ship): (u32, bool),
    structured: &mut serde_json::Value,
    shipped: Option<String>,
) -> Result<Verified, ArchonError> {
    let named = review::claimed_reviewers(structured);
    let may_deliver = shipped.is_some() || delegated_ship;
    if count == 0 || (!may_deliver && named.is_none()) {
        return record_verified(run, structured, None).await;
    }
    let source = match &named {
        Some(names) => recovery::source(ctx, stage, names).await?,
        None => None,
    };
    let source = source.as_ref().unwrap_or(stage);
    let children = match settlement_children(ctx, source).await? {
        Ok(children) => children,
        Err(refusal) => return record_verified(run, structured, Some(Err(refusal))).await,
    };
    let found = match named {
        Some(names) => Some(
            verified_claim(
                ctx,
                run,
                source,
                (&children, &names),
                count,
                shipped.clone(),
            )
            .await?,
        ),
        None => None,
    };
    if may_deliver && source.id != stage.id {
        rounds::sync_at_completion(ctx, stage, None).await?;
    }
    if may_deliver
        && let Some((reason, open)) = incomplete_if_owed(ctx, stage, &found).await?
        && (shipped.is_some() || has_deliverable_commit(ctx, run).await?)
    {
        review::record_incomplete(structured, &reason, &open);
        return Ok(Verified::default());
    }
    record_verified(run, structured, found).await
}

async fn verified_claim(
    ctx: &DaemonContext,
    run: &PipelineRun,
    source: &StageRun,
    (children, named): (&[Descendant], &[String]),
    count: u32,
    shipped: Option<String>,
) -> Result<Finding, ArchonError> {
    let escalated = attempt_escalated(&*ctx.store.lock().await, run, source)?;
    let required = if escalated { count.max(2) } else { count };
    let found = reviewers(
        ctx,
        run,
        source,
        (children, Selection::Named(named)),
        required,
        shipped,
    )
    .await?;
    if let Ok(pass) = &found {
        let store = ctx.store.lock().await;
        if let Some(refusal) = unfulfilled_escalation(&store, run, source, pass)? {
            return Ok(Err(refusal));
        }
    }
    Ok(found)
}

fn attempt_escalated(
    store: &archon_queue::Store,
    run: &PipelineRun,
    source: &StageRun,
) -> Result<bool, ArchonError> {
    if rounds::escalation_owed(store, &source.id)? {
        return Ok(true);
    }
    for stage in earlier_stages(store, run, source, lead_of(source)?)? {
        if rounds::escalation_owed(store, &stage.id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn unfulfilled_escalation(
    store: &archon_queue::Store,
    run: &PipelineRun,
    source: &StageRun,
    pass: &Found,
) -> Result<Option<Refusal>, ArchonError> {
    let previous = earlier_stages(store, run, source, lead_of(source)?)?;
    let catalog = store.model_catalog();
    let mut admitted_since = BTreeSet::new();
    for stage in std::iter::once(source).chain(previous.iter().rev()) {
        let tally = rounds::load_from(store, &stage.id)?;
        for escalation in tally.escalations {
            let requested: ModelRef =
                escalation.request.model.parse().map_err(|err| {
                    ArchonError::Corrupt(format!("stored escalation model: {err}"))
                })?;
            let requester = pass.reviewers.iter().any(|r| r.agent == escalation.by);
            let mut secondary = false;
            for reviewer in &pass.reviewers {
                let later = admitted_since.contains(&reviewer.agent);
                let eligible = (later || tally.admitted_reviewers.contains(&reviewer.agent))
                    && escalation.accepts_reader(&reviewer.agent, (later, &tally.reports))
                    && pass.reads_whole(&reviewer.agent)
                    && pass
                        .reads
                        .iter()
                        .any(|(agent, read)| agent == &reviewer.agent && read.pass)
                    && reviewer.model.parse::<ModelRef>().is_ok_and(|model| {
                        catalog.canonical_alias(&model) == catalog.canonical_alias(&requested)
                    });
                if eligible && escalation.created_after_request(store, &reviewer.agent)? {
                    secondary = true;
                    break;
                }
            }
            if !requester || !secondary {
                return Ok(Some(Refusal::work(format!(
                    "Reviewer 1 requested escalation. Start the second reviewer on {requested} and name both in `review.reviewers`."
                ))));
            }
        }
        admitted_since.extend(tally.admitted_reviewers);
    }
    Ok(None)
}

// A separate ship stage still needs a commit on the item branch before review can release it.
async fn has_deliverable_commit(
    ctx: &DaemonContext,
    run: &PipelineRun,
) -> Result<bool, ArchonError> {
    let Ok(base) = resolved_base(ctx, run).await? else {
        return Ok(false);
    };
    let workspace = run.workspace.clone();
    let branch = run.branch.clone();
    tokio::task::spawn_blocking(move || {
        if !worktree::head(&workspace)?.is_branch(&branch) {
            return Ok(false);
        }
        let Some(head) = worktree::commit_id(&workspace, "HEAD")? else {
            return Ok(false);
        };
        let starts = coverage::fork_points(&workspace, base.base(), &head)?;
        Ok(!starts.is_empty() && !starts.contains(&head))
    })
    .await
    .map_err(|error| ArchonError::io("reviewed commit task", std::io::Error::other(error)))?
}

async fn incomplete_if_owed(
    ctx: &DaemonContext,
    stage: &StageRun,
    found: &Option<Finding>,
) -> Result<Option<(String, Vec<String>)>, ArchonError> {
    if let Some(Ok(pass)) = found {
        let store = ctx.store.lock().await;
        let tally = rounds::load_from(&store, &stage.id)?;
        if tally.unreadable_final.is_none() && !tally.beyond_round_limit(&pass.head) {
            return Ok(None);
        }
    }
    let incomplete = rounds::incomplete_delivery(ctx, stage).await?;
    Ok(incomplete.map(|(reason, mut open)| {
        if let Some(Err(refusal)) = found
            && let Some(decisions) = &refusal.review_decisions
        {
            append_open_blockers(&mut open, decisions);
        }
        (reason, open)
    }))
}

fn append_open_blockers(open: &mut Vec<String>, decisions: &BlockerDecisions) {
    let mut ids: BTreeSet<String> = open
        .iter()
        .filter_map(|finding| finding.split_once(": ").map(|(id, _)| id.to_owned()))
        .collect();
    for blocker in &decisions.open {
        assert!(!blocker.id.is_empty());
        assert!(is_commit_id(&blocker.head));
        if ids.insert(blocker.id.clone()) {
            open.push(format!("{}: {}", blocker.id, blocker.description));
        }
    }
}

async fn record_verified(
    run: &PipelineRun,
    structured: &mut serde_json::Value,
    found: Option<Finding>,
) -> Result<Verified, ArchonError> {
    let mut verified = Verified::default();
    let found = match found {
        Some(Ok(found)) => found,
        Some(Err(mut refusal)) => {
            verified.decisions = refusal.review_decisions.take();
            review::record_check(structured, Some(Err(refusal)));
            return Ok(verified);
        }
        None => {
            review::record_check(structured, None);
            return Ok(verified);
        }
    };
    assert!(
        !found.reviewers.is_empty(),
        "a verified review has reviewers"
    );
    assert!(
        found.decisions.open.is_empty(),
        "a verified review has no open blockers"
    );
    if !found.implicit.is_empty() {
        tracing::info!(run = %run.id, implicit = ?found.implicit, "anchored named delta reviews on the lead's earlier reviewers");
    }
    verified.review = Some(verified_review(run, &found).await?);
    verified.decisions = Some(Box::new(found.decisions));
    review::record_check(structured, Some(Ok(found.reviewers)));
    review::record_reviewed_head(structured, &found.head);
    if let Some(fork) = found.fork {
        review::record_reviewed_fork(structured, &fork);
    }
    review::record_implicit(structured, &found.implicit);
    if !found.reads.is_empty() {
        review::record_reads(structured, &found.reads);
    }
    review::record_corrections(structured, &found.corrections);
    Ok(verified)
}

/// The review a held pass verified: the branch `head` its passes were held to
/// and that commit's tree in `run`'s workspace.
async fn verified_review(run: &PipelineRun, found: &Found) -> Result<RunReview, ArchonError> {
    let head = &found.head;
    assert!(is_commit_id(head), "a reviewed head is a full commit id");
    let (workspace, commit) = (run.workspace.clone(), head.to_ascii_lowercase());
    let tree = tokio::task::spawn_blocking(move || stack::tree_of(&workspace, &commit))
        .await
        .map_err(|e| ArchonError::io("reviewed tree task", std::io::Error::other(e)))??;
    assert!(is_commit_id(&tree), "git prints a full tree id");
    Ok(RunReview {
        head: head.to_ascii_lowercase(),
        tree: tree.to_ascii_lowercase(),
        allows_same_tree_commit: found.decisions.resolved.values().all(|r| !r.inferred),
    })
}

#[derive(Clone, Copy)]
enum Selection<'a> {
    Named(&'a [String]),
    Settled,
}

/// The verified review of the branch, or why its evidence or tree is refused.
async fn reviewers(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    (beneath, selection): (&[Descendant], Selection<'_>),
    owed: u32,
    shipped: Option<String>,
) -> Result<Finding, ArchonError> {
    assert_eq!(
        stage.run, run.id,
        "reviewers belong to the run being verified"
    );
    assert!(owed > 0, "a review is owed before checking reviewers");
    let lead = lead_of(stage)?;
    if let Some(kept) = kept_pass(ctx, (run, stage), (lead, beneath), selection).await? {
        return Ok(kept);
    }
    let mut carried = carried_reads(ctx, run, stage, lead).await?;
    if carried.reads.is_empty()
        && let Some(refusal) = unrun_review(ctx, run, stage, beneath, owed).await?
    {
        return Ok(Err(refusal));
    }
    if !carried.reads.is_empty() && direct_reviewers(lead, beneath).next().is_none() {
        if let Err(refusal) = add_attempt_objections(ctx, stage, beneath, &mut carried).await? {
            return Ok(Err(refusal));
        }
        return carried_only(ctx, run, &carried, (selection, owed), shipped).await;
    }
    verify_local(
        ctx,
        (run, stage, lead),
        beneath,
        (owed, &carried),
        selection,
        shipped,
    )
    .await
}

async fn verify_local(
    ctx: &DaemonContext,
    (run, stage, lead): (&PipelineRun, &StageRun, &AetherAgentId),
    beneath: &[Descendant],
    (owed, carried): (u32, &Carried),
    selection: Selection<'_>,
    shipped: Option<String>,
) -> Result<Finding, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    assert_eq!(stage.run, run.id);
    let recorded = RecordedIds::of(&*ctx.store.lock().await, stage, beneath)?;
    // With earlier runs' reads on record, a delta reviewer may be all this run names.
    let owed_named = if carried.reads.is_empty() { owed } else { 1 };
    let attempt = (stage, beneath, &recorded);
    let (chosen, correction) = match selection {
        Selection::Settled => (
            settled_choice(ctx, (lead, attempt), owed_named).await?,
            None,
        ),
        Selection::Named(named) => {
            match choose(ctx, (lead, attempt), beneath, named, owed_named).await? {
                Ok(chosen) => (Ok(chosen), None),
                Err(refused) if needs_known_id_rewrite(lead, beneath, named) => (
                    settled_choice(ctx, (lead, attempt), owed_named).await?,
                    Some(refused),
                ),
                Err(refused) => return Ok(Err(refused)),
            }
        }
    };
    let chosen = match chosen {
        Ok(chosen) => chosen,
        Err(refused) => return Ok(Err(correction.unwrap_or(refused))),
    };
    let found = verify_choice(
        ctx,
        (run, stage, &recorded),
        beneath,
        (owed, carried),
        chosen,
        shipped,
    )
    .await?;
    let found = found.and_then(|pass| check_local_resolutions(pass, &recorded, carried, beneath));
    Ok(match correction {
        Some(refusal) => Err(review_rewrite(found, refusal)),
        None => found,
    })
}

fn check_local_resolutions(
    pass: Found,
    recorded: &RecordedIds,
    carried: &Carried,
    beneath: &[Descendant],
) -> Finding {
    assert!(!pass.reviewers.is_empty());
    assert!(!pass.head.is_empty());
    if recorded.persistent
        && let Some(id) = recorded.unverified_prior(&pass.decisions)
    {
        return Err(Refusal::work(format!(
            "The owning reviewer must verify its open finding {id}."
        )));
    }
    carried.check_resolutions(
        &pass.decisions,
        |agent| recorded.persistent && beneath.iter().any(|child| child.agent.as_str() == agent),
        recorded.replacement.as_ref(),
    )?;
    Ok(pass)
}

async fn add_attempt_objections(
    ctx: &DaemonContext,
    stage: &StageRun,
    beneath: &[Descendant],
    carried: &mut Carried,
) -> Result<Result<(), Refusal>, ArchonError> {
    assert!(
        !carried.reads.is_empty(),
        "an older review would stand alone"
    );
    let lead = lead_of(stage)?;
    assert!(direct_reviewers(lead, beneath).next().is_none());
    let recorded = RecordedIds::of(&*ctx.store.lock().await, stage, beneath)?;
    let reads = match left_out_reads(ctx, (stage, &recorded), beneath, &[]).await? {
        Ok(reads) => reads,
        Err(why) => return Ok(Err(Refusal::work(why))),
    };
    carried.objections.extend(reads);
    Ok(Ok(()))
}

/// The finding for a lead that delegated no reviewer, from the reads `carried` alone. The
/// reviewers a record names must make the pass themselves, beside the reads it leaves out.
async fn carried_only(
    ctx: &DaemonContext,
    run: &PipelineRun,
    carried: &Carried,
    (selection, owed): (Selection<'_>, u32),
    shipped: Option<String>,
) -> Result<Finding, ArchonError> {
    assert!(!carried.reads.is_empty(), "only carried reads stand alone");
    assert!(owed >= 1, "only an owed review is checked");
    let Selection::Named(named) = selection else {
        return carried_alone(ctx, run, carried, CarriedSelection::All { shipped }, owed).await;
    };
    let misnamed = named_uncarried(named, carried, owed);
    // Every carried read is judged first: the names a record leaves out set no fail aside.
    let every = carried_alone(ctx, run, carried, CarriedSelection::All { shipped }, owed);
    let whole = match every.await? {
        Ok(whole) => whole,
        Err(stands) => {
            return Ok(Err(match misnamed {
                Some(mut refusal) => {
                    refusal.review_decisions = stands.review_decisions;
                    refusal
                }
                None => stands,
            }));
        }
    };
    if misnamed.is_none() {
        if carried.reads.iter().all(|(by, _)| named.contains(by)) {
            return Ok(Ok(whole));
        }
        // Judged at the head the history was: a worktree moved since sets no read aside.
        let selection = CarriedSelection::Named {
            reviewers: named,
            head: &whole.head,
        };
        if let Ok(found) = carried_alone(ctx, run, carried, selection, owed).await? {
            assert_eq!(found.head, whole.head, "one head is verified");
            return Ok(Ok(found));
        }
    }
    // What the names do not make, the carried reads together do: the lead is told whom to name.
    let Some(review) = carried_offer(ctx, run, carried, &whole, owed).await? else {
        return Ok(Err(unnameable(ctx, run, carried, &whole, owed).await?));
    };
    let how = misnamed.map_or_else(String::new, |refusal| format!(": {}", refusal.why));
    let why = format!(
        "the submitted reviewer IDs do not identify the verified review at {}{how}. Set \
         `structured.review` to `{review}`",
        whole.head
    );
    Ok(Err(Refusal::new(why, Remedy::Rewrite)))
}

enum CarriedSelection<'a> {
    All {
        shipped: Option<String>,
    },
    Named {
        reviewers: &'a [String],
        head: &'a str,
    },
}

/// A subset is checked only after the full history and the submitted tree held at its head.
async fn carried_alone(
    ctx: &DaemonContext,
    run: &PipelineRun,
    carried: &Carried,
    selection: CarriedSelection<'_>,
    owed: u32,
) -> Result<Finding, ArchonError> {
    assert!(!carried.reads.is_empty(), "only carried reads stand alone");
    assert_eq!(
        carried.reads.len(),
        carried.reviewers.len(),
        "each carried read names its reviewer"
    );
    let (named, at, shipped) = match selection {
        CarriedSelection::All { shipped } => (None, None, shipped),
        CarriedSelection::Named { reviewers, head } => (Some(reviewers), Some(head), None),
    };
    let is_named = |agent: &str| named.is_none_or(|names| names.iter().any(|name| name == agent));
    let (mine, beside): (Vec<usize>, Vec<usize>) =
        (0..carried.reads.len()).partition(|at| is_named(&carried.reads[*at].0));
    assert!(!mine.is_empty(), "a named carried reviewer was read");
    let reads_at =
        |at: &[usize]| -> Vec<Read> { at.iter().map(|i| carried.reads[*i].clone()).collect() };
    // Read as named, so none anchors another; one left unnamed stands as a carried read does.
    let read = (
        reads_at(&mine),
        carried.objections.clone(),
        Some(Vec::new()),
    );
    let checked = holding(ctx, run, read, &reads_at(&beside), (owed, at)).await?;
    let (held, head) = match beside_tree(&run.workspace, checked, shipped).await? {
        Checked::Held(held, head, _) => (held, head),
        Checked::Refused(refusal) => return Ok(Err(refusal)),
        Checked::Misrecorded(why) => return Ok(Err(Refusal::new(why, Remedy::Rewrite))),
        Checked::Unanchored(_) => unreachable!("carried reads are judged without anchors"),
    };
    assert!(
        at.is_none_or(|pinned| pinned == head),
        "a pinned check is judged at its pin"
    );
    if let Err(refusal) = carried.check_resolutions(&held.decisions, |_| false, None) {
        return Ok(Err(refusal));
    }
    tracing::info!(%head, reads = carried.reads.len(), named = mine.len(), "earlier leads' reviews stand for an unchanged head");
    Ok(Ok(carried_found(carried, &mine, held, head)))
}

/// The review `held` at `head` by the carried reads at `named`: those it counts, then
/// the unnamed whole-change reads the level counts beside them.
fn carried_found(carried: &Carried, named: &[usize], held: Held, head: String) -> Found {
    assert!(is_commit_id(&head), "the passes are held to a commit");
    let counted = held.passes.iter().chain(&held.answered);
    let mut counted: Vec<usize> = counted.map(|i| named[*i]).collect();
    counted.sort_unstable();
    counted.dedup();
    assert!(!counted.is_empty(), "a review that holds has a pass");
    let unnamed = held.carried.iter().map(|agent| {
        let at = carried.reads.iter().position(|(by, _)| by == agent);
        at.expect("a counted carried read is one of those carried")
    });
    let reviewers = counted.into_iter().chain(unnamed);
    let named_whole = held.whole.iter().map(|i| &carried.reads[named[*i]].0);
    Found {
        reviewers: reviewers.map(|i| carried.reviewers[i].clone()).collect(),
        head,
        fork: None,
        implicit: held.implicit,
        decisions: held.decisions,
        reads: carried.reads.clone(),
        whole: named_whole.chain(&held.carried).cloned().collect(),
        corrections: Vec::new(),
    }
}

/// The pass a record may name for the carried review `whole`: every reader when a record
/// holds them, else the cut of [`carried_cut`], judged as a record naming it is. `None` if not.
async fn carried_offer(
    ctx: &DaemonContext,
    run: &PipelineRun,
    carried: &Carried,
    whole: &Found,
    owed: u32,
) -> Result<Option<serde_json::Value>, ArchonError> {
    let names: Vec<String> = match carried.reads.len() <= MAX_NAMED_REVIEWERS {
        true => (whole.nameable().into_iter().map(str::to_owned)).collect(),
        false => match carried_cut(ctx, run, carried, whole, owed).await? {
            Some(names) => names,
            None => return Ok(None),
        },
    };
    assert!(!names.is_empty(), "a review that holds has a reader");
    assert!(names.len() <= MAX_NAMED_REVIEWERS, "an offer fits a record");
    let is_carried = |name: &String| carried.reads.iter().any(|(by, _)| by == name);
    assert!(
        names.iter().all(is_carried),
        "only carried readers are offered"
    );
    let leaves_out = names.len() < carried.reads.len();
    if leaves_out {
        let offer = CarriedSelection::Named {
            reviewers: &names,
            head: &whole.head,
        };
        let alone = carried_alone(ctx, run, carried, offer, owed).await?;
        if let Err(short) = alone {
            tracing::warn!(head = %whole.head, why = %short.why, "no nameable part of the carried review makes it alone");
            return Ok(None);
        }
    }
    Ok(Some(
        serde_json::json!({"verdict": "pass", "reviewers": names}),
    ))
}

/// The carried readers a record's limit keeps of the review `whole`, read by more than it
/// names: `coverage::cut_to` on the reads placed at its head. `None` when no cut is found.
async fn carried_cut(
    ctx: &DaemonContext,
    run: &PipelineRun,
    carried: &Carried,
    whole: &Found,
    owed: u32,
) -> Result<Option<Vec<String>>, ArchonError> {
    assert!(
        carried.reads.len() > MAX_NAMED_REVIEWERS,
        "fewer readers are all named"
    );
    assert!(is_commit_id(&whole.head), "the review is held to a commit");
    let resolved = match resolved_base(ctx, run).await? {
        Ok(resolved) => resolved,
        Err(none) => {
            tracing::warn!(head = %whole.head, why = %none.why, "no cut of the carried review without its base");
            return Ok(None);
        }
    };
    let ranked: Vec<String> = (whole.nameable().into_iter().map(str::to_owned)).collect();
    let (reads, head) = (carried.reads.clone(), whole.head.clone());
    let workspace = run.workspace.clone();
    let cut = tokio::task::spawn_blocking(move || {
        let every = Verdicts {
            named: &reads,
            earlier: &[],
            left_out: &[],
            carried: &[],
        };
        let mut history = History::new(&workspace);
        let placed = coverage::place_at(&mut history, resolved.base(), every, head)?;
        let (head, placed) = match placed {
            Ok(placed) => placed,
            Err(why) => {
                tracing::warn!(%why, "the carried reads are no longer placed as they were judged");
                return Ok(None);
            }
        };
        let at = (head.as_str(), owed);
        coverage::cut_to(&mut history, &placed, at, &ranked, MAX_NAMED_REVIEWERS)
    });
    cut.await
        .map_err(|e| ArchonError::io("carried cut task", std::io::Error::other(e)))?
}

/// Why no record names the carried review `whole`: more reviewers read it than a record
/// holds, and Archon found no cut of them that makes it. Says which new reviews do.
async fn unnameable(
    ctx: &DaemonContext,
    run: &PipelineRun,
    carried: &Carried,
    whole: &Found,
    owed: u32,
) -> Result<Refusal, ArchonError> {
    assert!(
        whole.reads.len() > MAX_NAMED_REVIEWERS,
        "fewer readers are all named"
    );
    assert!(is_commit_id(&whole.head), "the review is held to a commit");
    // Else as many as the level owes: a lead's own whole reads of the head judge it afresh.
    let (needed, remedy) = match one_new_read_settles(ctx, run, carried, whole, owed).await? {
        true => ("one whole-change review".to_owned(), Remedy::FinalReview),
        false => (
            format!("{owed} whole-change review(s)"),
            Remedy::MissingReview,
        ),
    };
    let needed = format!("{needed} of this head");
    let step = whole_review_of_head(ctx, run, Some(&whole.head), needed).await?;
    let why = format!(
        "the earlier leads' review at {} was read by {} reviewers, more than a record names, \
         and Archon found no {MAX_NAMED_REVIEWERS} of them to name that make it. {step}",
        whole.head,
        whole.reads.len()
    );
    Ok(Refusal::new(why, remedy))
}

/// The agent of the hypothetical read [`one_new_read_settles`] judges; no Aether agent has it.
const NEW_READ: &str = "archon-new-read";

/// Whether one new whole-change pass of `whole`'s head makes the review when its lead names
/// it beside the `carried` reads: judged as a named pass by a reader none of them has.
async fn one_new_read_settles(
    ctx: &DaemonContext,
    run: &PipelineRun,
    carried: &Carried,
    whole: &Found,
    owed: u32,
) -> Result<bool, ArchonError> {
    assert!(is_commit_id(&whole.head), "the new read is of a commit");
    let by_an_agent = |(by, _): &Read| by != NEW_READ;
    assert!(
        carried.reads.iter().all(by_an_agent),
        "no carried read is the hypothetical one"
    );
    let pass = Verdict {
        pass: true,
        head: whole.head.clone(),
        base: None,
        scope_known: true,
        findings: None,
        blocking: None,
        blocking_findings: Vec::new(),
        listed_findings: Vec::new(),
        resolved_findings: Vec::new(),
        open_findings: Some(Vec::new()),
        escalate: None,
    };
    let read = (
        vec![(NEW_READ.to_owned(), pass)],
        carried.objections.clone(),
        None,
    );
    let at = (owed, Some(whole.head.as_str()));
    let checked = holding(ctx, run, read, &carried.reads, at).await?;
    Ok(matches!(checked, Checked::Held(..)))
}

/// Why a record's `named` reviewers are refused when only the `carried` reads stand: none,
/// more than a record holds, one twice, one no carried read is by, or fewer than `owed`.
fn named_uncarried(named: &[String], carried: &Carried, owed: u32) -> Option<Refusal> {
    assert!(!carried.reads.is_empty(), "only carried reads stand");
    assert!(owed >= 1, "only an owed review is checked");
    let rewrite = |why: String| Some(Refusal::new(why, Remedy::Rewrite));
    if named.is_empty() {
        return rewrite("`review.reviewers` names no reviewer agent".into());
    }
    if named.len() > MAX_NAMED_REVIEWERS {
        let count = named.len();
        return rewrite(format!(
            "it names {count} reviewers, and a record names at most {MAX_NAMED_REVIEWERS}"
        ));
    }
    if let Some(twice) = (named.iter().enumerate()).find(|(at, agent)| named[..*at].contains(agent))
    {
        return rewrite(format!("it names reviewer {} twice", twice.1));
    }
    let is_carried = |agent: &str| carried.reads.iter().any(|(by, _)| by == agent);
    let stray: Vec<&str> = (named.iter().map(String::as_str))
        .filter(|agent| !is_carried(agent))
        .collect();
    let listed: Vec<&str> = carried.reads.iter().map(|(by, _)| by.as_str()).collect();
    assert!(!listed.is_empty(), "the carried reviewers are named");
    if !stray.is_empty() {
        return rewrite(format!(
            "the record names {}, which reviewed nothing this lead may carry: only the earlier \
             leads' reviewers {} stand for this change",
            stray.join(", "),
            listed.join(", ")
        ));
    }
    let mut distinct = listed;
    distinct.sort_unstable();
    distinct.dedup();
    let needed = (owed as usize).min(distinct.len());
    (named.len() < needed).then(|| {
        let why = format!(
            "it names {} reviewer(s), and the earlier leads' review it carries rests on {needed}",
            named.len()
        );
        Refusal::new(why, Remedy::Rewrite)
    })
}

/// The pass Archon keeps for a `review` item's owed post, for a lead of a later
/// run that reviewed nothing itself: credited from the verified record its
/// source stage left in the store, never from Aether. `None` when no kept pass
/// applies, so the run is judged by its own reviewers alone.
async fn kept_pass(
    ctx: &DaemonContext,
    (run, stage): (&PipelineRun, &StageRun),
    (lead, beneath): (&AetherAgentId, &[Descendant]),
    selection: Selection<'_>,
) -> Result<Option<Finding>, ArchonError> {
    assert_eq!(stage.run, run.id, "the stage is of the run");
    let deliverable =
        super::review_post::deliverable(&*ctx.store.lock().await, run, &stage.stage_id)?;
    let Some((kept, reviewers)) = deliverable else {
        return Ok(None);
    };
    let delegated_review = direct_reviewers(lead, beneath).next().is_some();
    if !delegated_review && beneath.iter().any(|child| &child.parent == lead) {
        rounds::sync_at_completion(ctx, stage, Some(beneath)).await?;
    }
    let reviewing = delegated_review || lead_tallied_review(ctx, run, stage, beneath).await?;
    if reviewing || replaced_lead_reviewed(ctx, run, stage).await? {
        return Ok(None);
    }
    let kept_set = super::review_post::reviewer_set(kept.reviewers.clone());
    if let Selection::Named(named) = selection
        && super::review_post::reviewer_set(named.to_vec()) != kept_set
    {
        let review = serde_json::json!({"verdict": "pass", "reviewers": kept_set});
        let why = format!(
            "this run delivers the pass Archon keeps for `{}`: set `structured.review` to `{review}`",
            kept.head
        );
        return Ok(Some(Err(Refusal::new(why, Remedy::Rewrite))));
    }
    if let Some(why) = kept_pass_moved(ctx, run, &kept).await? {
        return Ok(Some(Err(Refusal::work(why))));
    }
    assert!(!reviewers.is_empty(), "a kept pass names its reviewers");
    Ok(Some(Ok(Found {
        reviewers,
        head: kept.head,
        fork: kept.fork,
        implicit: Vec::new(),
        reads: Vec::new(),
        corrections: Vec::new(),
        whole: Vec::new(),
        decisions: BlockerDecisions::default(),
    })))
}

/// Why the pass `kept` no longer covers what its comment says passed: `run`'s
/// branch left its head, or the pull request no longer starts where its
/// reviewers read from. Names the recovery that can review it again.
async fn kept_pass_moved(
    ctx: &DaemonContext,
    run: &PipelineRun,
    kept: &super::review_post::KeptPost,
) -> Result<Option<String>, ArchonError> {
    assert!(is_commit_id(&kept.head), "kept for a full commit id");
    let workspace = run.workspace.clone();
    let branch = tokio::task::spawn_blocking(move || worktree::commit_id(&workspace, "HEAD"))
        .await
        .map_err(|e| ArchonError::io("branch head task", std::io::Error::other(e)))??;
    if !branch.is_some_and(|branch| branch.eq_ignore_ascii_case(&kept.head)) {
        return Ok(Some(format!(
            "the branch moved off `{}`, the head the kept pass read",
            kept.head
        )));
    }
    let again = format!(
        "Post nothing and call `fail_task` saying so; `archon queue retry {} --fresh` reviews \
         the pull request again",
        run.item
    );
    let fork = match resolved_base(ctx, run).await? {
        Ok(resolved) => resolved.fork,
        Err(none) => return Ok(Some(startless_pass(kept, &none))),
    };
    let (Some(read_from), Some(fork)) = (kept.fork.as_deref(), fork) else {
        return Ok(Some(format!(
            "Archon cannot tell where the change the pass kept for `{}` read starts, so it \
             cannot stand for the pull request. {again}",
            kept.head
        )));
    };
    assert!(is_commit_id(&fork), "a trusted fork is a full commit id");
    if fork.eq_ignore_ascii_case(read_from) {
        return Ok(None);
    }
    Ok(Some(format!(
        "the pull request's change now starts at `{fork}` on its base, not at `{read_from}`, \
         where the reviewers of the pass kept for `{}` read from: it carries commits none of \
         them read. {again}",
        kept.head
    )))
}

/// Why the pass `kept` cannot be delivered while its pull request has no start
/// to review from, and what recovers it: a new `review` item after a retarget,
/// else nothing until GitHub shows a base the head shares history with.
fn startless_pass(kept: &super::review_post::KeptPost, none: &NoStart) -> String {
    assert!(is_commit_id(&kept.head), "kept for a full commit id");
    assert!(!none.why.is_empty(), "a refusal says why");
    let recovery = match none.retargeted {
        true => {
            "No retry of this item, fresh or not, can review the pull request, as a retry \
             keeps the base branch the item was queued with: queue a new `review` item onto \
             the pull request, which reads it against the base branch it targets now"
        }
        false => {
            "Nothing can review the pull request, by a retry of this item or a new `review` \
             item, until GitHub shows a base commit that its head shares history with; retry \
             this item once it does"
        }
    };
    format!(
        "{}, so the pass kept for `{}` no longer covers it. Post nothing and call `fail_task` \
         saying so. {recovery}",
        none.why, kept.head
    )
}

/// Whether this lead's attempts in the run already recorded review activity.
async fn lead_tallied_review(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    beneath: &[Descendant],
) -> Result<bool, ArchonError> {
    let store = ctx.store.lock().await;
    let attempts = store.stage_runs(&run.id)?;
    assert!(
        attempts.iter().any(|attempt| attempt.id == stage.id),
        "the stage is one of its run's"
    );
    let own = attempts.iter().filter(|attempt| {
        attempt.stage_id == stage.stage_id && attempt.aether_agent == stage.aether_agent
    });
    for attempt in own {
        assert_eq!(attempt.run, run.id, "the run's own stages");
        let read = rounds::reviewers_read(&store, &attempt.id)?;
        if read.reported || read.fail_stands(beneath) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a lead that `stage` replaced in `run` had reviewers of its own. One
/// whose reviewers cannot be listed counts as having had them: the run then
/// reviews for itself, which costs a review and never credits a superseded pass.
async fn replaced_lead_reviewed(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
) -> Result<bool, ArchonError> {
    let attempts = ctx.store.lock().await.stage_runs(&run.id)?;
    assert!(
        attempts.iter().any(|attempt| attempt.id == stage.id),
        "the stage is one of its run's"
    );
    let replaced = attempts.iter().filter(|attempt| {
        attempt.stage_id == stage.stage_id
            && attempt.id != stage.id
            && attempt.aether_agent != stage.aether_agent
    });
    for attempt in replaced {
        assert_eq!(attempt.run, run.id, "the run's own stages");
        match delegated_reviewers(ctx, attempt).await {
            Ok(false) => {}
            Ok(true) => return Ok(true),
            Err(error) if transient(&error) => return Err(error),
            Err(error) => {
                tracing::warn!(stage = %attempt.id, %error, "a replaced lead's reviewers are unknown; no kept pass is credited");
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether an attempt of `run`'s stage `stage_id` read a verdict a reviewer of
/// its own returned, as its review tally in the store kept it.
pub(super) fn tallied_reviewer(
    store: &archon_queue::Store,
    run: &archon_core::id::PipelineRunId,
    stage_id: &str,
) -> Result<bool, ArchonError> {
    let attempts = store.stage_runs(run)?;
    assert!(
        attempts.iter().all(|attempt| &attempt.run == run),
        "the run's own stages"
    );
    for attempt in attempts.iter().filter(|a| a.stage_id == stage_id) {
        if rounds::reviewers_read(store, &attempt.id)?.reported {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `stage`'s lead had reviewers of its own: as its attempt's review
/// tally in the store kept them, or as Aether lists them now. A worker it
/// delegated to is no reviewer, whatever its own check found.
pub(super) async fn delegated_reviewers(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<bool, ArchonError> {
    let read = rounds::reviewers_read(&*ctx.store.lock().await, &stage.id)?;
    if read.reported {
        return Ok(true);
    }
    let Some(lead) = stage.aether_agent.as_ref() else {
        // No lead to list its children: a fail on record stands as a review.
        return Ok(read.fail_stands(&[]));
    };
    let beneath = ctx.backend.descendants(lead).await?;
    assert!(
        beneath.iter().all(|d| &d.agent != lead),
        "a lead is not its own descendant"
    );
    Ok(direct_reviewers(lead, &beneath).next().is_some() || read.fail_stands(&beneath))
}

fn review_rewrite(found: Finding, mut original: Refusal) -> Refusal {
    let found = match found {
        Ok(found) => found,
        Err(refusal) => {
            original.review_decisions = refusal.review_decisions;
            return original;
        }
    };
    let Some(review) = found.submission() else {
        return original;
    };
    assert!(is_commit_id(&found.head));
    assert_eq!(review["verdict"], "pass");
    Refusal::new(
        format!(
            "the submitted reviewer IDs do not identify the verified review at {}. Set `structured.review` to `{review}`",
            found.head
        ),
        Remedy::Rewrite,
    )
}

async fn verify_choice(
    ctx: &DaemonContext,
    (run, stage, recorded): (&PipelineRun, &StageRun, &RecordedIds),
    beneath: &[Descendant],
    (owed, carried): (u32, &Carried),
    mut chosen: Chosen<'_>,
    shipped: Option<String>,
) -> Result<Finding, ArchonError> {
    assert!(
        !chosen.picked.is_empty(),
        "at least one reviewer was picked"
    );
    assert_eq!(chosen.picked.len(), chosen.verdicts.len());
    if recorded.persistent {
        restore_discarded_named_failures(ctx, stage, &mut chosen.verdicts).await?;
    }
    let checked = check_chosen(
        ctx,
        (run, stage, recorded),
        beneath,
        &chosen,
        (owed, carried),
    );
    let checked = checked.await?;
    let (chosen, mut checked) = recover_whole_pass(
        ctx,
        (run, stage, recorded),
        beneath,
        (owed, carried),
        (chosen, checked),
    )
    .await?;
    add_replacement_remedy(recorded, &chosen, &mut checked);
    let checked = beside_tree(&run.workspace, checked, shipped).await?;
    conclude(ctx, (lead_of(stage)?, beneath), carried, chosen, checked).await
}

fn add_replacement_remedy(recorded: &RecordedIds, chosen: &Chosen<'_>, checked: &mut Checked) {
    let (Some(binding), Checked::Refused(refusal)) = (&recorded.replacement, checked) else {
        return;
    };
    assert_ne!(binding.owner, binding.successor);
    assert!(!refusal.why.is_empty());
    if chosen
        .picked
        .iter()
        .any(|child| child.agent.as_str() == binding.successor)
        && refusal.review_decisions.as_ref().is_some_and(|decisions| {
            decisions
                .open
                .iter()
                .any(|finding| binding.authorizes(&binding.successor, &finding.id))
        })
    {
        refusal.why.push_str(&format!(
            ". Reviewer {} is the assigned replacement for {}. Ask {} to verify the fixes and include the open IDs in its final-head `resolved_findings`",
            binding.successor, binding.owner, binding.successor,
        ));
    }
}

async fn restore_discarded_named_failures(
    ctx: &DaemonContext,
    stage: &StageRun,
    reads: &mut [Read],
) -> Result<(), ArchonError> {
    let tally = rounds::load_from(&*ctx.store.lock().await, &stage.id)?;
    let owner_passes = reads.iter_mut().filter(|(_, verdict)| verdict.pass);
    for (agent, pass) in owner_passes {
        assert!(!agent.is_empty());
        assert!(!pass.head.is_empty());
        if verified_owner_pass(ctx, stage, &tally, agent, pass).await? {
            continue;
        }
        if let Some(failure) = last_failed_report(&tally.reports, agent) {
            *pass = failure;
        }
    }
    Ok(())
}

/// Why a record that claims no review is refused before it is sent: no review
/// ran, or the earlier leads' reviews it may carry stand, and it names them.
pub(super) async fn missing_review_precheck(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    owed: u32,
) -> Result<Option<Refusal>, ArchonError> {
    assert_eq!(
        stage.run, run.id,
        "a stage's review is checked with its own run"
    );
    assert!(owed >= 1, "only an owed review is checked");
    let lead = lead_of(stage)?;
    let beneath = match settlement_children(ctx, stage).await? {
        Ok(beneath) => beneath,
        Err(refusal) => return Ok(Some(refusal)),
    };
    if rounds::incomplete_delivery(ctx, stage).await?.is_some() {
        return Ok(None);
    }
    let mut carried = carried_reads(ctx, run, stage, lead).await?;
    if carried.reads.is_empty() {
        return unrun_review(ctx, run, stage, &beneath, owed).await;
    }
    if direct_reviewers(lead, &beneath).next().is_some() {
        return Ok(None);
    }
    if let Err(refusal) = add_attempt_objections(ctx, stage, &beneath, &mut carried).await? {
        return Ok(Some(refusal));
    }
    // A cold repair keeps the review its predecessors left: it is told their IDs.
    let all = CarriedSelection::All { shipped: None };
    let found = match carried_alone(ctx, run, &carried, all, owed).await? {
        Ok(found) => found,
        Err(refusal) => return Ok(Some(refusal)),
    };
    let Some(review) = carried_offer(ctx, run, &carried, &found, owed).await? else {
        return Ok(Some(unnameable(ctx, run, &carried, &found, owed).await?));
    };
    let why = format!(
        "the record claims no review, though the earlier leads' review at {} stands for this \
         change. Set `structured.review` to `{review}`",
        found.head
    );
    Ok(Some(Refusal::new(why, Remedy::Rewrite)))
}

fn lead_of(stage: &StageRun) -> Result<&AetherAgentId, ArchonError> {
    stage.aether_agent.as_ref().ok_or_else(|| {
        ArchonError::Protocol(format!("review-holding stage {} has no lead", stage.id))
    })
}

async fn settlement_children(
    ctx: &DaemonContext,
    stage: &StageRun,
) -> Result<Result<Vec<Descendant>, Refusal>, ArchonError> {
    let children = lead_descendants(ctx, lead_of(stage)?).await?;
    if let Ok(beneath) = &children {
        rounds::sync_at_completion(ctx, stage, Some(beneath)).await?;
    }
    Ok(children)
}

async fn lead_descendants(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
) -> Result<Result<Vec<Descendant>, Refusal>, ArchonError> {
    match ctx.backend.descendants(lead).await {
        Ok(beneath) => Ok(Ok(beneath)),
        // The pump can retry without settling the stage.
        Err(error) if transient(&error) => Err(error),
        Err(error) => Ok(Err(Refusal::work(format!(
            "Aether could not list the agents the lead delegated to: {error}"
        )))),
    }
}

async fn unrun_review(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    beneath: &[Descendant],
    owed: u32,
) -> Result<Option<Refusal>, ArchonError> {
    assert!(owed > 0);
    assert_eq!(stage.run, run.id);
    let lead = lead_of(stage)?;
    if direct_reviewers(lead, beneath).next().is_some() {
        return Ok(None);
    }
    let tally = rounds::attempt_children(ctx, &stage.id).await?;
    if !tally.reports.is_empty() || tally.children.iter().any(|(_, head)| head.is_some()) {
        return Ok(None);
    }
    let why = missing_review(ctx, run, owed).await?;
    Ok(Some(Refusal::new(why, Remedy::MissingReview)))
}

/// Use a later read already returned by one of the lead's reviewers. Every
/// coverage and blocker check still runs on the resulting set of evidence.
async fn recover_whole_pass<'a>(
    ctx: &DaemonContext,
    (run, stage, recorded): (&PipelineRun, &'a StageRun, &RecordedIds),
    beneath: &'a [Descendant],
    (owed, carried): (u32, &Carried),
    (mut chosen, checked): (Chosen<'a>, Checked),
) -> Result<(Chosen<'a>, Checked), ArchonError> {
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("a checked stage has a lead");
    assert_eq!(chosen.picked.len(), chosen.verdicts.len());
    if !matches!(&checked, Checked::Refused(_)) {
        return Ok((chosen, checked));
    }
    let omitted: Vec<_> = direct_reviewers(lead, beneath)
        .filter(|child| child.state == DescendantState::Completed && child.task.is_some())
        .filter(|child| {
            chosen
                .picked
                .iter()
                .all(|picked| picked.agent != child.agent)
        })
        .collect();
    if omitted.is_empty() || ran_another_attempt(ctx, stage).await? {
        return Ok((chosen, checked));
    }
    let Ok(reads) = earlier_verdicts(ctx, &omitted, (stage, beneath, recorded)).await? else {
        return Ok((chosen, checked));
    };
    let head = super::restatement::corrections::head_of(&run.workspace).await?;
    let mut added = Vec::new();
    for (agent, verdict) in reads {
        if !verdict.pass || !rounds::same_commit(&head, &verdict.head) {
            continue;
        }
        let child = omitted
            .iter()
            .find(|child| child.agent.as_str() == agent)
            .expect("an omitted verdict names its child");
        chosen.picked.push(child);
        added.push(agent.clone());
        chosen.verdicts.push((agent, verdict));
    }
    if added.is_empty() {
        return Ok((chosen, checked));
    }
    let recovered = check_chosen(
        ctx,
        (run, stage, recorded),
        beneath,
        &chosen,
        (owed, carried),
    )
    .await?;
    if matches!(recovered, Checked::Held(..)) {
        chosen.corrections.push(format!(
            "included its later passing review of the branch head ({})",
            added.join(", ")
        ));
        return Ok((chosen, recovered));
    }
    chosen.picked.truncate(chosen.picked.len() - added.len());
    chosen
        .verdicts
        .truncate(chosen.verdicts.len() - added.len());
    Ok((chosen, checked))
}

/// The finding the check of `lead`'s `chosen` reviewers comes to.
async fn conclude(
    ctx: &DaemonContext,
    (lead, beneath): (&AetherAgentId, &[Descendant]),
    carried: &Carried,
    chosen: Chosen<'_>,
    checked: Checked,
) -> Result<Finding, ArchonError> {
    let Chosen {
        picked,
        verdicts,
        corrections,
    } = chosen;
    assert_eq!(picked.len(), verdicts.len(), "one verdict per reviewer");
    Ok(match checked {
        Checked::Held(held, head, fork) => {
            assert!(is_commit_id(&head), "the passes are held to a commit");
            let found = found(ctx, (&picked, carried), (held, head), verdicts, corrections).await?;
            Ok(Found { fork, ..found })
        }
        Checked::Refused(mut refusal) => {
            if !corrections.is_empty() {
                refusal
                    .why
                    .push_str(&format!(" ({})", lead_children(beneath, lead)));
            }
            Err(refusal)
        }
        Checked::Misrecorded(why) => Err(Refusal::new(why, Remedy::Rewrite)),
        Checked::Unanchored(_) => unreachable!("the earlier reviewers were read"),
    })
}

/// Whether the `chosen` verdicts hold beside the attempt's left-out fails, read with the
/// lead's earlier reviewers only when a named delta read needs an anchor.
async fn check_chosen(
    ctx: &DaemonContext,
    (run, stage, recorded): (&PipelineRun, &StageRun, &RecordedIds),
    beneath: &[Descendant],
    chosen: &Chosen<'_>,
    (owed, carried): (u32, &Carried),
) -> Result<Checked, ArchonError> {
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("a checked stage has its agent");
    let Chosen {
        picked, verdicts, ..
    } = chosen;
    assert_eq!(
        picked.len(),
        verdicts.len(),
        "one verdict per reviewer picked"
    );
    let left_out = match left_out_reads(ctx, (stage, recorded), beneath, picked).await? {
        Ok(left_out) => left_out,
        Err(why) => return Ok(Checked::Refused(Refusal::work(why))),
    };
    let check_with = |earlier: Option<Vec<Read>>, carrying: bool| {
        let mut objections = left_out.clone();
        let earlier_attempts: &[Read] = if carrying {
            objections.extend_from_slice(&carried.objections);
            &carried.reads
        } else {
            &[]
        };
        let read = (verdicts.clone(), objections, earlier);
        holding(ctx, run, read, earlier_attempts, (owed, None))
    };
    if can_judge_afresh(carried, (recorded.persistent, picked.len(), owed)) {
        let alone = check_with(None, false).await?;
        if matches!(&alone, Checked::Held(held, ..) if held.whole_at_head >= owed as usize) {
            return Ok(alone);
        }
    }
    let check = |earlier: Option<Vec<Read>>| check_with(earlier, true);
    Ok(match check(None).await? {
        Checked::Unanchored(stray) => {
            match earlier_reads(ctx, (stage, recorded), lead, beneath, picked).await? {
                Ok(earlier) => check(Some(earlier)).await?,
                Err(why) => Checked::Refused(Refusal::work(format!("{stray}: {why}"))),
            }
        }
        checked => checked,
    })
}

fn can_judge_afresh(carried: &Carried, (persistent, picked, owed): (bool, usize, u32)) -> bool {
    assert!(owed > 0);
    assert_eq!(carried.reads.len(), carried.reviewers.len());
    !carried.reads.is_empty()
        && picked >= owed as usize
        && !carried
            .reads
            .iter()
            .chain(&carried.objections)
            .any(|(agent, read)| {
                (persistent || carried.persistent_reviewers.contains(agent))
                    && keeps_review_open(read)
            })
}

/// The verdicts of `stage`'s `lead`'s earlier reviewers that may anchor the
/// `picked` ones' delta reads, or why Archon does not anchor on them.
async fn earlier_reads(
    ctx: &DaemonContext,
    (stage, recorded): (&StageRun, &RecordedIds),
    lead: &AetherAgentId,
    beneath: &[Descendant],
    picked: &[&Descendant],
) -> Result<Result<Vec<Read>, String>, ArchonError> {
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(lead),
        "the stage's own lead"
    );
    if ran_another_attempt(ctx, stage).await? {
        return Ok(Err(
            "the lead's agent also ran another attempt of this run, so Archon cannot tell \
             which earlier reviewers are this attempt's: name the one that read the change up to it"
                .into(),
        ));
    }
    let earlier = match earlier_reviewers(lead, beneath, picked) {
        Ok(earlier) => earlier,
        Err(why) => return Ok(Err(why)),
    };
    earlier_verdicts(ctx, &earlier, (stage, beneath, recorded)).await
}

/// The verdicts of the `reviewer` children of this stage's leads in the item's earlier runs on
/// `run`'s branch. A `fresh` retry works on a new branch, so it carries none.
async fn carried_reads(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    lead: &AetherAgentId,
) -> Result<Carried, ArchonError> {
    assert_eq!(stage.run, run.id, "a stage's own run");
    let stages = earlier_stages(&*ctx.store.lock().await, run, stage, lead)?;
    let mut leads: Vec<&AetherAgentId> = Vec::new();
    for agent in stages.iter().filter_map(|s| s.aether_agent.as_ref()) {
        if !leads.contains(&agent) {
            leads.push(agent);
        }
    }
    let mut carried = Carried::default();
    // Listed children of another role, a worker say: their fails are no review to carry.
    let mut not_reviewers: Vec<String> = Vec::new();
    for &earlier in &leads {
        let beneath = match ctx.backend.descendants(earlier).await {
            Ok(beneath) => beneath,
            Err(error) if transient(&error) => return Err(error),
            Err(error) => {
                tracing::warn!(%earlier, %error, "an earlier lead's reviewers are not carried");
                continue;
            }
        };
        let lead = (earlier, beneath.as_slice());
        let others = carry_lead(ctx, (run, &stages), lead, &mut carried).await?;
        not_reviewers.extend(others);
    }
    assert_eq!(
        carried.reads.len(),
        carried.reviewers.len(),
        "one reviewer per read"
    );
    carry_persistent_failures(ctx, &stages, &mut carried).await?;
    if let Some(lost) = carry_objections(ctx, &stages, &mut carried, &not_reviewers).await? {
        tracing::warn!(stage = %stage.id, reviewer = %lost, "an earlier run's reviewer result is still unknown; no carried review earns coverage");
        carried.reads.clear();
        carried.reviewers.clear();
        carried.lost = true;
        carry_persistent_failures(ctx, &stages, &mut carried).await?;
    }
    if !carried.reads.is_empty() {
        tracing::info!(stage = %stage.id, reads = carried.reads.len(), "carrying earlier runs' reviews");
    }
    Ok(carried)
}

async fn carry_persistent_failures(
    ctx: &DaemonContext,
    stages: &[StageRun],
    carried: &mut Carried,
) -> Result<(), ArchonError> {
    let mut kept: BTreeSet<_> = carried
        .objections
        .iter()
        .map(|(agent, _)| agent.clone())
        .collect();
    for stage in stages.iter().rev() {
        let store = ctx.store.lock().await;
        if record::reviewer_order(&store, stage)?
            != archon_pipeline::child_brief::ReviewerOrder::Persistent
        {
            continue;
        }
        let tally = rounds::load_from(&store, &stage.id)?;
        drop(store);
        for latest in tally.reports.iter().rev() {
            if !kept.insert(latest.agent.clone()) {
                continue;
            }
            let failures = failed_reports(&tally.reports, &latest.agent);
            if failures.clone().next().is_none() {
                continue;
            }
            let at = carried.reads.iter().position(|(by, _)| by == &latest.agent);
            let read = at.map(|index| &carried.reads[index].1);
            if read.is_some_and(|verdict| !verdict.pass) {
                carried
                    .objections
                    .extend(failures.map(|fail| (latest.agent.clone(), fail)));
                continue;
            }
            let saved = latest.verdict();
            let pass = read.or(saved.as_ref()).filter(|verdict| verdict.pass);
            if let Some(pass) = pass
                && verified_owner_pass(ctx, stage, &tally, &latest.agent, pass).await?
            {
                continue;
            }
            if let Some(index) = at {
                assert_eq!(carried.reviewers[index].agent, latest.agent);
                carried.reads.remove(index);
                carried.reviewers.remove(index);
            }
            carried.persistent_reviewers.insert(latest.agent.clone());
            carried
                .objections
                .extend(failures.map(|fail| (latest.agent.clone(), fail)));
        }
    }
    Ok(())
}

fn last_failed_report(reports: &[Report], agent: &str) -> Option<Verdict> {
    failed_reports(reports, agent).next()
}

fn failed_reports<'a>(
    reports: &'a [Report],
    agent: &'a str,
) -> impl Iterator<Item = Verdict> + Clone + 'a {
    reports
        .iter()
        .rev()
        .filter(move |report| report.agent == agent && report.pass == Some(false))
        .filter_map(Report::verdict)
}

/// Adds the completed reviews of the `earlier` lead's reviewers to `carried`, oldest first,
/// and returns its listed children of other roles.
async fn carry_lead(
    ctx: &DaemonContext,
    (run, stages): (&PipelineRun, &[StageRun]),
    (earlier, beneath): (&AetherAgentId, &[Descendant]),
    carried: &mut Carried,
) -> Result<Vec<String>, ArchonError> {
    assert!(
        stages
            .iter()
            .any(|s| s.aether_agent.as_ref() == Some(earlier)),
        "an earlier lead ran an earlier attempt"
    );
    let attempts = recorded_by(ctx, stages, (earlier, beneath)).await?;
    let led = stages
        .iter()
        .filter(|s| s.aether_agent.as_ref() == Some(earlier));
    carried
        .replacements
        .extend(attempts.iter().filter_map(|a| a.replacement.clone()));
    let records = CarriedRecords {
        led: led.collect(),
        attempts,
        in_order: led_in_order(stages),
    };
    let children = beneath.iter().filter(|d| d.parent == *earlier);
    let (reviewers, others): (Vec<&Descendant>, Vec<&Descendant>) =
        children.partition(|d| d.role.eq_ignore_ascii_case(REVIEWER_ROLE));
    let done = reviewers
        .into_iter()
        .filter(|d| d.state == DescendantState::Completed && d.task.is_some());
    for child in done {
        // What cannot be read carries nothing: the run needs its own review instead.
        // Boxed: unboxed, the daemon's future overflows the compiler's query depth.
        let read: std::pin::Pin<Box<dyn Future<Output = _> + Send + '_>> =
            Box::pin(carried_read(ctx, run, child, &records, &carried.reads));
        let read = read.await?;
        let mut verdict = match read {
            Ok(verdict) => verdict,
            Err(why) => {
                tracing::warn!(agent = %child.agent, %why, "an earlier run's review is not carried");
                continue;
            }
        };
        let (stage, issued) = records
            .reading(child.agent.as_str())
            .unwrap_or((records.led[0], &records.attempts[0]));
        if issued.persistent {
            rounds::promote_persistent_base(ctx, stage, child.agent.as_str(), &mut verdict).await?;
            carried.persistent_reviewers.insert(child.agent.to_string());
        }
        carried.reads.push((child.agent.to_string(), verdict));
        carried
            .reviewers
            .push(attributed_reviewer(ctx, child).await?);
    }
    Ok(others.iter().map(|d| d.agent.to_string()).collect())
}

/// What an earlier lead's results are read beside: the attempts it ran, oldest
/// first, the finding IDs recorded for each, and whether leads ran [in order](led_in_order).
struct CarriedRecords<'a> {
    led: Vec<&'a StageRun>,
    attempts: Vec<RecordedIds>,
    in_order: bool,
}

impl CarriedRecords<'_> {
    fn reading(&self, agent: &str) -> Option<(&StageRun, &RecordedIds)> {
        assert_eq!(self.led.len(), self.attempts.len());
        let ids = RecordedIds::reading(&self.attempts, agent)?;
        self.led
            .iter()
            .copied()
            .zip(&self.attempts)
            .find(|(_, attempt)| std::ptr::eq(*attempt, ids))
    }

    fn untallied(
        &self,
        store: &archon_queue::Store,
        agent: &str,
    ) -> Result<RecordedIds, ArchonError> {
        assert_eq!(
            self.led.len(),
            self.attempts.len(),
            "one record per attempt led"
        );
        let mut records = self.led.iter().copied().zip(&self.attempts);
        let (first, issued) = records
            .next()
            .expect("the carried lead has an issuing attempt");
        let history = records
            .rfind(|(_, ids)| self.in_order && ids.started_before(agent))
            .unwrap_or((first, issued));
        issued.untallied(store, history, agent)
    }
}

/// An earlier run's reviewer `child`, read as the attempt that read it did, its blockers
/// judged against the reads carried `before` it alone, so no reading re-enters this one.
async fn carried_read(
    ctx: &DaemonContext,
    run: &PipelineRun,
    child: &Descendant,
    records: &CarriedRecords<'_>,
    before: &[Read],
) -> Result<Result<Verdict, String>, ArchonError> {
    assert!(
        !records.attempts.is_empty(),
        "a carried reviewer has an issuing attempt"
    );
    assert!(
        before
            .iter()
            .all(|(agent, _)| agent != child.agent.as_str()),
        "a carried reviewer is read once"
    );
    let recorded = records.reading(child.agent.as_str());
    if let Some((stage, _)) = recorded
        && let Some(rounds::UncountedRead::Unreadable(why)) =
            rounds::attempt_children(ctx, &stage.id)
                .await?
                .uncounted
                .get(child.agent.as_str())
    {
        return Ok(Err(why.clone()));
    }
    if let Some(saved) = recorded
        .and_then(|(_, ids)| ids.verdicts.get(child.agent.as_str()))
        .filter(|v| has_dispositions(v))
    {
        return Ok(Ok(saved.clone()));
    }
    let outcome = match result_of(ctx, child).await? {
        Ok(outcome) => outcome,
        Err(why) => return Ok(Err(why)),
    };
    let Some((stage, recorded)) = recorded else {
        let ids = records.untallied(&*ctx.store.lock().await, child.agent.as_str())?;
        let verdict = verdict_in(&outcome, &child.agent, &ids, &BTreeSet::new());
        return Ok(verdict.map(|mut verdict| {
            verdict.resolved_findings.clear();
            if verdict.pass {
                // Trailer inference requires an authoritative list of open dispositions.
                verdict.open_findings = None;
            }
            verdict
        }));
    };
    let open = async {
        Ok(if records.in_order {
            open_ids(ctx, (run, stage), Vec::new(), (before, &[])).await
        } else {
            BTreeSet::new()
        })
    };
    read_settling(outcome, (&child.agent, recorded), open).await
}

/// Whether each lead's attempts in `stages` run unbroken, so that walking lead by lead walks
/// their reviews oldest first. If not, no carried result settles a blocker.
fn led_in_order(stages: &[StageRun]) -> bool {
    let mut leads: Vec<&AetherAgentId> = stages
        .iter()
        .filter_map(|s| s.aether_agent.as_ref())
        .collect();
    leads.dedup();
    leads
        .iter()
        .enumerate()
        .all(|(at, lead)| !leads[..at].contains(lead))
}

/// The finding IDs recorded for each of the attempts in `stages` that `lead`,
/// with its descendants `beneath`, ran, oldest first.
async fn recorded_by(
    ctx: &DaemonContext,
    stages: &[StageRun],
    (lead, beneath): (&AetherAgentId, &[Descendant]),
) -> Result<Vec<RecordedIds>, ArchonError> {
    let store = ctx.store.lock().await;
    let led = stages
        .iter()
        .filter(|s| s.aether_agent.as_ref() == Some(lead));
    let attempts = led
        .map(|stage| RecordedIds::of(&store, stage, beneath))
        .collect::<Result<Vec<_>, _>>()?;
    assert!(!attempts.is_empty(), "an earlier lead ran an attempt");
    assert!(attempts.len() <= stages.len(), "one record per attempt");
    Ok(attempts)
}

/// Keep omitted open notices from earlier tallies. An unknown result or lost fail prevents carry.
async fn carry_objections(
    ctx: &DaemonContext,
    stages: &[StageRun],
    carried: &mut Carried,
    not_reviewers: &[String],
) -> Result<Option<String>, ArchonError> {
    assert!(
        not_reviewers
            .iter()
            .all(|a| carried.reads.iter().all(|(c, _)| c != a)),
        "a child is carried as a reviewer or listed in another role, not both"
    );
    for earlier in stages {
        let tallied = rounds::attempt_children(ctx, &earlier.id).await?;
        for (agent, head) in tallied.children {
            assert!(!agent.is_empty(), "a tallied child names its agent");
            let mut known = carried.reads.iter().chain(&carried.objections);
            if known.any(|(a, _)| a == &agent) {
                continue;
            }
            let uncounted = tallied.uncounted.get(&agent);
            if head.is_none()
                && let Some(notice) = uncounted.and_then(rounds::open_verdict)
            {
                carried.objections.push((agent, notice));
                continue;
            }
            if not_reviewers.contains(&agent) {
                continue;
            }
            if head.is_some() {
                return Ok(Some(agent));
            }
            let report = tallied
                .reports
                .get(&agent)
                .and_then(|reports| reports.last());
            let saved = report
                .and_then(record::Report::verdict)
                .filter(has_dispositions);
            match saved {
                Some(read) if read.pass && keeps_review_open(&read) => {
                    carried.objections.push((agent, read));
                }
                Some(read) if read.pass => {}
                None if report.is_none()
                    && matches!(uncounted, Some(rounds::UncountedRead::NoFail)) => {}
                None if report.is_none()
                    && matches!(uncounted, Some(rounds::UncountedRead::Unreadable(_)))
                    && carries_replacement(carried, &agent) => {}
                _ => return Ok(Some(agent)),
            }
        }
    }
    Ok(None)
}

fn carries_replacement(carried: &Carried, owner: &str) -> bool {
    carried.replacements.iter().any(|binding| {
        binding.owner == owner
            && carried
                .reads
                .iter()
                .any(|(reader, verdict)| *reader == binding.successor && verdict.pass)
    })
}

/// The attempts of `stage` in the item's earlier runs on `run`'s branch and in its worktree,
/// then the settled earlier attempts of `run` itself, whose lead is not `lead`: a passing
/// review a cold retry's predecessor left on record still counts. A review item's frozen
/// head carries none.
fn earlier_stages(
    store: &archon_queue::Store,
    run: &PipelineRun,
    stage: &StageRun,
    lead: &AetherAgentId,
) -> Result<Vec<StageRun>, ArchonError> {
    assert_eq!(stage.run, run.id, "the stage is of the run");
    if store
        .item(&run.item)?
        .onto
        .is_some_and(|onto| onto.review_only)
    {
        return Ok(Vec::new());
    }
    let same_branch =
        |r: &PipelineRun| r.id != run.id && r.branch == run.branch && r.workspace == run.workspace;
    let mut stages = Vec::new();
    for earlier in store
        .runs_for_item(&run.item)?
        .iter()
        .filter(|r| same_branch(r))
    {
        let attempts = store.stage_runs(&earlier.id)?.into_iter();
        stages.extend(attempts.filter(|s| {
            s.stage_id == stage.stage_id && s.aether_agent.as_ref().is_some_and(|a| a != lead)
        }));
    }
    let carried_runs = stages.len();
    let mut own: Vec<StageRun> = store
        .stage_runs(&run.id)?
        .into_iter()
        .filter(|s| s.stage_id == stage.stage_id && s.id != stage.id)
        .filter(|s| s.state.is_terminal() && run_order(s) < run_order(stage))
        .filter(|s| s.aether_agent.as_ref().is_some_and(|a| a != lead))
        .collect();
    own.sort_by(|a, b| run_order(a).cmp(&run_order(b)));
    stages.extend(own);
    assert!(
        stages[..carried_runs].iter().all(|s| s.run != run.id),
        "earlier runs come first, the stage's own run after them"
    );
    assert!(
        stages.iter().all(|s| s.id != stage.id),
        "the stage does not carry itself"
    );
    Ok(stages)
}

/// Where a stage run falls among its run's own: attempts first, then start time, and on
/// a tie in that, creation order, which its ID keeps.
fn run_order(stage: &StageRun) -> (u32, archon_core::Timestamp, &archon_core::id::StageRunId) {
    (stage.attempt, stage.started_at, &stage.id)
}

/// The omitted reviewers' fails and explicit open dispositions, or why a result is unknown.
async fn left_out_reads(
    ctx: &DaemonContext,
    (stage, recorded): (&StageRun, &RecordedIds),
    beneath: &[Descendant],
    picked: &[&Descendant],
) -> Result<Result<Vec<Read>, String>, ArchonError> {
    let lead = lead_of(stage)?;
    assert!(picked.iter().all(|child| &child.parent == lead));
    assert!(picked.iter().all(|child| child.task.is_some()));
    let tallied = rounds::attempt_children(ctx, &stage.id).await?;
    let mut reads = Vec::with_capacity(tallied.children.len());
    for (agent, failed_head) in &tallied.children {
        let replaced = replaced_by(recorded, picked, agent);
        let reports = tallied.reports.get(agent).map_or(&[][..], Vec::as_slice);
        if picked.iter().any(|p| p.agent.as_str() == agent) {
            if replaced {
                reads.extend(failed_reports(reports, agent).map(|read| (agent.clone(), read)));
            } else if recorded.persistent
                && failed_head.is_some()
                && let Some(failures) =
                    persistent_omission(ctx, stage, (agent, failed_head.as_deref()), reports)
                        .await?
            {
                reads.extend(failures.into_iter().map(|read| (agent.clone(), read)));
            }
            continue;
        }
        let child = beneath
            .iter()
            .find(|d| d.parent == *lead && d.agent.as_str() == agent && d.task.is_some());
        let uncounted = tallied.uncounted.get(agent);
        let verdicts = omitted_reads(
            ctx,
            (stage, recorded),
            (agent, child, replaced),
            (reports, failed_head.as_deref(), uncounted),
        )
        .await?;
        match verdicts {
            Ok(verdicts) => reads.extend(verdicts.into_iter().map(|read| (agent.clone(), read))),
            Err(why) => return Ok(Err(why)),
        }
    }
    assert!(
        reads.iter().all(|(_, read)| keeps_review_open(read)),
        "only fails and open dispositions are judged beside the named reads"
    );
    Ok(Ok(reads))
}

fn replaced_by(recorded: &RecordedIds, picked: &[&Descendant], owner: &str) -> bool {
    recorded.replacement.as_ref().is_some_and(|binding| {
        binding.owner == owner
            && picked
                .iter()
                .any(|child| child.agent.as_str() == binding.successor)
    })
}

async fn omitted_reads(
    ctx: &DaemonContext,
    (stage, recorded): (&StageRun, &RecordedIds),
    (agent, child, replaced): (&str, Option<&Descendant>, bool),
    (reports, failed_head, uncounted): (&[Report], Option<&str>, Option<&rounds::UncountedRead>),
) -> Result<Result<Vec<Verdict>, String>, ArchonError> {
    assert!(reports.iter().all(|report| report.agent == agent));
    assert!(child.is_none_or(|child| child.agent.as_str() == agent));
    if let Some(rounds::UncountedRead::Unreadable(why)) = uncounted
        && !replaced
    {
        return Ok(Err(format!(
            "reviewer {agent} of this attempt, which the record leaves out, {why}"
        )));
    }
    let current = reports.last();
    let failure = if recorded.persistent {
        persistent_omission(ctx, stage, (agent, failed_head), reports).await?
    } else {
        failed_head.map(|head| vec![tallied_fail(head.to_owned(), current)])
    };
    if let Some(failures) = failure {
        return Ok(Ok(failures));
    }
    let kept = current
        .and_then(Report::verdict)
        .filter(has_dispositions)
        .or_else(|| uncounted.and_then(rounds::open_verdict));
    if let Some(verdict) = kept {
        return Ok(Ok(keeps_review_open(&verdict)
            .then_some(verdict)
            .into_iter()
            .collect()));
    }
    let legacy_pass = current.is_some_and(|r| r.pass == Some(true) && r.open_findings.is_none());
    if (!legacy_pass && matches!(uncounted, Some(rounds::UncountedRead::NoFail))) || replaced {
        return Ok(Ok(Vec::new()));
    }
    let Some(child) = child else {
        return Ok(Err(forgotten_unkept(agent)));
    };
    Ok(omitted_verdict(ctx, child, recorded)
        .await?
        .map(|read| read.into_iter().collect()))
}

async fn persistent_omission(
    ctx: &DaemonContext,
    stage: &StageRun,
    (agent, failed_head): (&str, Option<&str>),
    reports: &[Report],
) -> Result<Option<Vec<Verdict>>, ArchonError> {
    assert!(!agent.is_empty());
    assert!(reports.iter().all(|report| report.agent == agent));
    match reports.last().and_then(Report::verdict) {
        Some(read) if !read.pass => {
            let failures: Vec<_> = failed_reports(reports, agent).collect();
            Ok(Some(failures))
        }
        Some(pass) => {
            let Some(head) = failed_head else {
                return Ok(None);
            };
            let tally = rounds::load_from(&*ctx.store.lock().await, &stage.id)?;
            if verified_owner_pass(ctx, stage, &tally, agent, &pass).await? {
                return Ok(None);
            }
            let mut failures: Vec<_> = failed_reports(reports, agent).collect();
            if failures.is_empty() {
                failures.push(tallied_fail(head.to_owned(), None));
            }
            Ok(Some(failures))
        }
        None => Ok(failed_head.map(|head| vec![tallied_fail(head.to_owned(), None)])),
    }
}

async fn verified_owner_pass(
    ctx: &DaemonContext,
    stage: &StageRun,
    tally: &rounds::Tally,
    agent: &str,
    pass: &Verdict,
) -> Result<bool, ArchonError> {
    assert!(pass.pass);
    assert!(!agent.is_empty());
    Ok(branch_contains_fix(ctx, stage, &pass.head).await?
        && rounds::unresolved_by(ctx, stage, tally, agent, pass)
            .await?
            .is_none()
        && !failed_reports(&tally.reports, agent)
            .any(|failed| rounds::same_commit(&failed.head, &pass.head)))
}

async fn branch_contains_fix(
    ctx: &DaemonContext,
    stage: &StageRun,
    fix: &str,
) -> Result<bool, ArchonError> {
    let workspace = ctx.store.lock().await.run(&stage.run)?.workspace;
    let fix = fix.to_owned();
    tokio::task::spawn_blocking(move || {
        let Some(fix) = worktree::commit_id(&workspace, &fix)? else {
            return Ok(false);
        };
        worktree::is_ancestor(&workspace, &fix, "HEAD")
    })
    .await
    .map_err(|err| ArchonError::io("reviewed fix ancestry", std::io::Error::other(err)))?
}

async fn omitted_verdict(
    ctx: &DaemonContext,
    child: &Descendant,
    recorded: &RecordedIds,
) -> Result<Result<Option<Verdict>, String>, ArchonError> {
    assert!(child.task.is_some(), "an omitted read names its task");
    let agent = &child.agent;
    let outcome = match result_of(ctx, child).await? {
        Ok(outcome) => outcome,
        Err(why) => {
            return Ok(Err(format!(
                "reviewer {agent} of this attempt, which the record leaves out, {why}"
            )));
        }
    };
    assert_ne!(
        *agent, child.parent,
        "an omitted review is a child of the lead"
    );
    let verdict = match verdict_in(&outcome, agent, recorded, &BTreeSet::new()) {
        Ok(verdict) => keeps_review_open(&verdict).then_some(verdict),
        Err(why) => {
            tracing::debug!(%agent, %why, "a child with no verdict reviewed nothing");
            None
        }
    };
    Ok(Ok(verdict))
}

fn has_dispositions(read: &Verdict) -> bool {
    !read.pass || read.open_findings.is_some()
}

fn keeps_review_open(read: &Verdict) -> bool {
    !read.pass
        || read
            .open_findings
            .as_ref()
            .is_some_and(|ids| !ids.is_empty())
}

/// Why a left-out reviewer that Aether no longer lists refuses the review when
/// the attempt's tally, begun by an earlier archond, kept no head for its fail.
fn forgotten_unkept(agent: &str) -> String {
    assert!(!agent.is_empty(), "a reviewer's agent id");
    format!(
        "reviewer {agent} of this attempt, which the record leaves out, is no longer listed \
         by Aether, and this attempt's review tally, begun by an earlier archond, did not keep \
         whether it failed the change: retry the stage"
    )
}

/// The fail the attempt recorded, with legacy head-only failures earning no scope credit.
fn tallied_fail(head: String, report: Option<&Report>) -> Verdict {
    assert!(!head.is_empty(), "a counted fail names its head");
    if let Some(saved) = report.and_then(|r| r.verdict()) {
        assert!(!saved.pass && rounds::same_commit(&saved.head, &head));
        return saved;
    }
    Verdict {
        pass: false,
        head,
        base: None,
        scope_known: false,
        findings: None,
        blocking: None,
        blocking_findings: Vec::new(),
        listed_findings: Vec::new(),
        resolved_findings: Vec::new(),
        open_findings: None,
        escalate: None,
    }
}

/// The `picked` reviewers `held` counts at `head` (its passes, and the
/// whole-change fails they answered), and the earlier ones it added.
async fn found(
    ctx: &DaemonContext,
    (picked, carried): (&[&Descendant], &Carried),
    (held, head): (Held, String),
    reads: Vec<Read>,
    corrections: Vec<String>,
) -> Result<Found, ArchonError> {
    assert!(!held.passes.is_empty(), "a review that holds has a pass");
    assert!(is_commit_id(&head), "held to a full commit id");
    assert!(
        held.whole.iter().all(|i| *i < reads.len()),
        "a named read is placed by its index among those read"
    );
    let whole: Vec<String> = (held.whole.iter().map(|i| reads[*i].0.clone())).collect();
    let mut counted: Vec<usize> = held.passes.into_iter().chain(held.answered).collect();
    counted.sort_unstable();
    counted.dedup();
    assert!(
        counted.iter().all(|i| *i < picked.len()),
        "only a named read counts, by its index among those picked"
    );
    let named = futures_util::future::try_join_all(
        counted
            .into_iter()
            .map(|i| attributed_reviewer(ctx, picked[i])),
    )
    .await?;
    let earlier_runs = held.carried.iter().map(|agent| {
        let reviewer = carried.reviewers.iter().find(|r| r.agent == *agent);
        reviewer
            .cloned()
            .expect("a counted carried read names its reviewer")
    });
    let reviewers: Vec<Reviewer> = named.into_iter().chain(earlier_runs).collect();
    assert!(
        reviewers
            .iter()
            .enumerate()
            .all(|(i, r)| reviewers[..i].iter().all(|o| o.agent != r.agent)),
        "each reviewer is recorded once"
    );
    Ok(Found {
        reviewers,
        head,
        fork: None,
        implicit: held.implicit,
        decisions: held.decisions,
        reads,
        whole,
        corrections,
    })
}

async fn attributed_reviewer(
    ctx: &DaemonContext,
    child: &Descendant,
) -> Result<Reviewer, ArchonError> {
    assert_eq!(child.state, DescendantState::Completed);
    let task = child
        .task
        .as_ref()
        .expect("a counted reviewer completed its task");
    let actual = ctx.backend.review_model(&child.agent, task).await?;
    Ok(Reviewer {
        model: actual.as_ref().unwrap_or(&child.model).to_string(),
        agent: child.agent.to_string(),
    })
}

/// The reviewers `named` as the lead's children, the ids it mistyped resolved
/// where one child is the unique near match, else the lead's completed
/// children with a readable verdict, or why none can be taken.
async fn choose<'a>(
    ctx: &DaemonContext,
    (lead, attempt): (&AetherAgentId, Attempt<'_>),
    beneath: &'a [Descendant],
    named: &[String],
    owed: u32,
) -> Result<Result<Chosen<'a>, Refusal>, ArchonError> {
    let children: Vec<&Descendant> = beneath.iter().filter(|d| d.parent == *lead).collect();
    let (names, mut corrections) = correct_names(&children, named);
    let unknown = names
        .iter()
        .find(|n| !children.iter().any(|d| d.agent.as_str() == n.as_str()));
    let Some(unknown) = unknown else {
        let picked = match pick_named(lead, beneath, &names, owed) {
            Ok(picked) => picked,
            Err(refused) => return Ok(Err(refused)),
        };
        let read = verdicts_of(ctx, &picked, attempt).await?;
        return Ok(read.map_err(Refusal::work).map(|verdicts| Chosen {
            picked,
            verdicts,
            corrections,
        }));
    };
    corrections.push(format!(
        "{unknown} is none of the lead's agents and matches none uniquely: used its completed reviewers with a verdict"
    ));
    // The completed reviewers already stand in for the id: what refuses them is no rewrite's.
    let fallback = completed_readers(ctx, (lead, attempt), beneath, owed, unknown).await?;
    let fallback = fallback.map_err(Refusal::work);
    Ok(fallback.map(|(picked, verdicts)| Chosen {
        picked,
        verdicts,
        corrections,
    }))
}

fn needs_known_id_rewrite(lead: &AetherAgentId, beneath: &[Descendant], named: &[String]) -> bool {
    beneath.iter().any(|child| {
        child.parent == *lead
            && (child.state == DescendantState::Stopped
                || !child.role.eq_ignore_ascii_case(REVIEWER_ROLE))
            && named.iter().any(|id| id == child.agent.as_str())
    })
}

async fn settled_choice<'a>(
    ctx: &DaemonContext,
    (lead, (stage, beneath, recorded)): (
        &'a AetherAgentId,
        (&StageRun, &'a [Descendant], &RecordedIds),
    ),
    owed: u32,
) -> Result<Result<Chosen<'a>, Refusal>, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    assert!(owed > 0);
    if beneath
        .iter()
        .any(|child| child.parent == *lead && child.state == DescendantState::Live)
    {
        return Ok(Err(Refusal::work(
            "wait for all delegated agents before recording the review",
        )));
    }
    let completed: Vec<_> = direct_reviewers(lead, beneath)
        .filter(|child| child.state == DescendantState::Completed && child.task.is_some())
        .collect();
    let reads = earlier_verdicts(ctx, &completed, (stage, beneath, recorded)).await?;
    let reads = match reads {
        Ok(reads) => reads,
        Err(why) => return Ok(Err(Refusal::work(why))),
    };
    if reads.len() < owed as usize || reads.len() > MAX_NAMED_REVIEWERS {
        return Ok(Err(Refusal::work(
            "no usable list of completed reviewers was found",
        )));
    }
    let picked: Vec<_> = completed
        .into_iter()
        .filter(|child| reads.iter().any(|(agent, _)| agent == child.agent.as_str()))
        .collect();
    assert_eq!(picked.len(), reads.len());
    Ok(Ok(Chosen {
        picked,
        verdicts: reads,
        corrections: Vec::new(),
    }))
}

/// The lead's completed children whose results are verdicts, with those verdicts,
/// or why they cannot stand for the review: one still running may yet fail the head.
async fn completed_readers<'a>(
    ctx: &DaemonContext,
    (lead, attempt): (&AetherAgentId, Attempt<'_>),
    beneath: &'a [Descendant],
    owed: u32,
    unknown: &str,
) -> Result<Result<(Vec<&'a Descendant>, Vec<Read>), String>, ArchonError> {
    let children: Vec<&Descendant> = direct_reviewers(lead, beneath).collect();
    let refuse = |why: &str| {
        format!(
            "{}, and {why}: name the reviewers by the ids listed",
            missing(&children, unknown)
        )
    };
    if children.iter().any(|d| d.state == DescendantState::Live) {
        return Ok(Err(refuse(
            "a reviewer still runs, so Archon cannot pick among them; wait for it or cancel it",
        )));
    }
    let done: Vec<&Descendant> = children
        .iter()
        .copied()
        .filter(|d| d.state == DescendantState::Completed && d.task.is_some())
        .collect();
    let reads = match earlier_verdicts(ctx, &done, attempt).await? {
        Ok(reads) => reads,
        Err(why) => return Ok(Err(why)),
    };
    let picked: Vec<&Descendant> = done
        .into_iter()
        .filter(|d| reads.iter().any(|(agent, _)| agent == d.agent.as_str()))
        .collect();
    assert_eq!(picked.len(), reads.len(), "one verdict per picked reviewer");
    if picked.len() < owed as usize {
        return Ok(Err(refuse(&format!(
            "only {} completed reviewer(s) returned a readable verdict and this item's review level needs {owed}",
            picked.len()
        ))));
    }
    Ok(Ok((picked, reads)))
}

/// The lead's children as a refusal names them.
fn lead_children(beneath: &[Descendant], lead: &AetherAgentId) -> String {
    let children: Vec<&Descendant> = beneath.iter().filter(|d| d.parent == *lead).collect();
    format!("the lead's reviewers: {}", lead_children_listed(&children))
}

fn lead_children_listed(children: &[&Descendant]) -> String {
    match children.is_empty() {
        true => "none".to_owned(),
        false => listed(children),
    }
}

/// Fewest leading characters two agent ids share for one to be a mistyped tail of the other.
const MIN_SHARED_PREFIX: usize = 14;
/// Most single-character edits between a named id and the child it is taken for.
const MAX_ID_EDITS: usize = 3;

/// `named` with each id that is no child of the lead replaced by the one
/// completed child it unambiguously resembles, and a line for each such fix.
fn correct_names(children: &[&Descendant], named: &[String]) -> (Vec<String>, Vec<String>) {
    let exact = |name: &str| children.iter().any(|d| d.agent.as_str() == name);
    let mut corrections = Vec::new();
    let names = named
        .iter()
        .map(|name| {
            if exact(name) {
                return name.clone();
            }
            let near: Vec<&&Descendant> = children
                .iter()
                .filter(|d| d.state == DescendantState::Completed && d.task.is_some())
                .filter(|d| !named.iter().any(|n| n == d.agent.as_str()))
                .filter(|d| resembles(name, d.agent.as_str()))
                .collect();
            match near.as_slice() {
                [only] => {
                    let real = only.agent.to_string();
                    corrections.push(format!("{name} -> {real}"));
                    real
                }
                _ => name.clone(),
            }
        })
        .collect();
    (names, corrections)
}

/// Whether `name` is a mistyped `real`: a long shared start or few edits apart.
fn resembles(name: &str, real: &str) -> bool {
    let shared = name
        .bytes()
        .zip(real.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    shared >= MIN_SHARED_PREFIX || edit_distance(name, real, MAX_ID_EDITS).is_some()
}

/// The edit distance between `a` and `b` if it is at most `max`.
fn edit_distance(a: &str, b: &str, max: usize) -> Option<usize> {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (above + 1)
                .min(row[j] + 1)
                .min(diagonal + usize::from(ca != cb));
            diagonal = above;
        }
    }
    let distance = row[b.len()];
    (distance <= max).then_some(distance)
}

/// What one live attempt's reviewer results are read beside: its stage,
/// its lead's descendants and the finding IDs recorded for them.
type Attempt<'a> = (&'a StageRun, &'a [Descendant], &'a RecordedIds);

/// The verdict of each `picked` reviewer, in order, or why one is none.
async fn verdicts_of(
    ctx: &DaemonContext,
    picked: &[&Descendant],
    (stage, beneath, recorded): Attempt<'_>,
) -> Result<Result<Vec<Read>, String>, ArchonError> {
    let tally = rounds::attempt_children(ctx, &stage.id).await?;
    let mut verdicts = Vec::with_capacity(picked.len());
    for child in picked {
        if let Some(rounds::UncountedRead::Unreadable(why)) =
            tally.uncounted.get(child.agent.as_str())
            && !(replaced_by(recorded, picked, child.agent.as_str())
                && recorded
                    .verdicts
                    .get(child.agent.as_str())
                    .is_some_and(|read| !read.pass))
        {
            return Ok(Err(format!("reviewer {} {why}", child.agent)));
        }
        if let Some(saved) = recorded
            .verdicts
            .get(child.agent.as_str())
            .filter(|v| has_dispositions(v))
        {
            let mut verdict = saved.clone();
            rounds::promote_persistent_base(ctx, stage, child.agent.as_str(), &mut verdict).await?;
            verdicts.push((child.agent.to_string(), verdict));
            continue;
        }
        let read = match result_of(ctx, child).await? {
            Ok(outcome) => {
                let open = open_before_reviewer(ctx, (stage, beneath), &child.agent, None);
                read_settling(outcome, (&child.agent, recorded), open).await?
            }
            Err(why) => Err(why),
        };
        match read {
            Ok(mut verdict) => {
                rounds::promote_persistent_base(ctx, stage, child.agent.as_str(), &mut verdict)
                    .await?;
                verdicts.push((child.agent.to_string(), verdict));
            }
            Err(why) => return Ok(Err(format!("reviewer {} {why}", child.agent))),
        }
    }
    // `holding` counts passes by index, which must name the picked agent.
    assert_eq!(
        verdicts.len(),
        picked.len(),
        "a verdict for every reviewer picked"
    );
    Ok(Ok(verdicts))
}

/// The verdicts of the `earlier` reviewers that returned one, or why one's
/// result is unknown. A result that is no verdict anchors nothing: it is left out.
async fn earlier_verdicts(
    ctx: &DaemonContext,
    earlier: &[&Descendant],
    (stage, beneath, recorded): Attempt<'_>,
) -> Result<Result<Vec<Read>, String>, ArchonError> {
    let tally = rounds::attempt_children(ctx, &stage.id).await?;
    let mut verdicts = Vec::with_capacity(earlier.len());
    for child in earlier {
        if let Some(rounds::UncountedRead::Unreadable(why)) =
            tally.uncounted.get(child.agent.as_str())
        {
            return Ok(Err(format!("earlier reviewer {} {why}", child.agent)));
        }
        if let Some(saved) = recorded
            .verdicts
            .get(child.agent.as_str())
            .filter(|v| has_dispositions(v))
        {
            let mut verdict = saved.clone();
            rounds::promote_persistent_base(ctx, stage, child.agent.as_str(), &mut verdict).await?;
            verdicts.push((child.agent.to_string(), verdict));
            continue;
        }
        // A fail Aether could not show may be the one that stands.
        let outcome = match result_of(ctx, child).await? {
            Ok(outcome) => outcome,
            Err(why) => return Ok(Err(format!("earlier reviewer {} {why}", child.agent))),
        };
        let open = open_before_reviewer(ctx, (stage, beneath), &child.agent, None);
        match read_settling(outcome, (&child.agent, recorded), open).await? {
            Ok(mut verdict) => {
                rounds::promote_persistent_base(ctx, stage, child.agent.as_str(), &mut verdict)
                    .await?;
                verdicts.push((child.agent.to_string(), verdict));
            }
            Err(why) => {
                tracing::debug!(agent = %child.agent, %why, "an earlier reviewer anchors nothing")
            }
        }
    }
    assert!(
        verdicts.len() <= earlier.len(),
        "one verdict per reviewer at most"
    );
    Ok(Ok(verdicts))
}

/// Whether `stage`'s lead also ran another attempt of its run: what it
/// delegated then cannot be told from what it delegated in this one.
async fn ran_another_attempt(ctx: &DaemonContext, stage: &StageRun) -> Result<bool, ArchonError> {
    let runs = ctx.store.lock().await.stage_runs(&stage.run)?;
    Ok(shares_agent(&runs, stage))
}

/// Whether another attempt among the run's stage `runs` names `stage`'s agent. A run of the
/// same slot and attempt (a warm resume, a wake) is the same attempt going on.
fn shares_agent(runs: &[StageRun], stage: &StageRun) -> bool {
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("a checked stage has its agent");
    assert!(runs.iter().all(|s| s.run == stage.run), "one run's stages");
    assert!(
        runs.iter().any(|s| s.id == stage.id),
        "a stage is checked within its own run"
    );
    let same_attempt = |s: &StageRun| {
        (s.stage_id.as_str(), s.attempt, s.fan_index)
            == (stage.stage_id.as_str(), stage.attempt, stage.fan_index)
    };
    runs.iter()
        .any(|s| s.id != stage.id && !same_attempt(s) && s.aether_agent.as_ref() == Some(lead))
}

/// The lead's direct children, other than the `picked` ones, that completed
/// a task, or why none is read: one still running may yet fail the head.
fn earlier_reviewers<'a>(
    lead: &AetherAgentId,
    beneath: &'a [Descendant],
    picked: &[&Descendant],
) -> Result<Vec<&'a Descendant>, String> {
    assert!(!picked.is_empty(), "earlier reviewers anchor named ones");
    let children = || direct_reviewers(lead, beneath);
    let running: Vec<&Descendant> = children()
        .filter(|d| d.state == DescendantState::Live)
        .collect();
    if !running.is_empty() {
        return Err(format!(
            "Archon anchors on earlier reviewers only once none still runs, and {}: \
             wait for each to finish, or cancel it, before completing",
            listed(&running)
        ));
    }
    let earlier: Vec<&Descendant> = children()
        .filter(|d| d.state == DescendantState::Completed && d.task.is_some())
        .filter(|d| picked.iter().all(|p| p.agent != d.agent))
        .collect();
    assert!(
        earlier.iter().all(|d| d.agent != *lead),
        "a lead is not its own reviewer"
    );
    Ok(earlier)
}

/// An Aether failure the pump retries, not a verdict on the review.
fn transient(error: &ArchonError) -> bool {
    matches!(
        error,
        ArchonError::Unavailable(_) | ArchonError::Protocol(_) | ArchonError::Io { .. }
    )
}

/// The `named` agents as distinct direct children of `lead` that completed
/// a task, or why one is not.
fn pick_named<'a>(
    lead: &AetherAgentId,
    beneath: &'a [Descendant],
    named: &[String],
    owed: u32,
) -> Result<Vec<&'a Descendant>, Refusal> {
    assert!(owed >= 1, "only an owed review is checked");
    let children: Vec<&Descendant> = beneath.iter().filter(|d| d.parent == *lead).collect();
    let finished = |d: &Descendant| d.state == DescendantState::Completed && d.task.is_some();
    // A wrong list is a rewrite's to answer only with reviewers enough to name.
    let reviewer = |d: &&&Descendant| finished(d) && d.role.eq_ignore_ascii_case(REVIEWER_ROLE);
    let enough = children.iter().filter(reviewer).count() >= owed as usize;
    let wrong_list = |why: String| {
        let remedy = if enough {
            Remedy::Rewrite
        } else {
            Remedy::Work
        };
        Refusal::new(why, remedy)
    };
    if named.is_empty() {
        return Err(wrong_list(
            "`review.reviewers` names no reviewer agent".into(),
        ));
    }
    if named.len() < owed as usize || named.len() > MAX_NAMED_REVIEWERS {
        return Err(wrong_list(format!(
            "it names {} reviewer(s), and this item's review level needs {owed} \
             (at most {MAX_NAMED_REVIEWERS}), each a different agent",
            named.len()
        )));
    }
    let mut picked: Vec<&Descendant> = Vec::with_capacity(named.len());
    for name in named {
        if picked.iter().any(|p| p.agent.as_str() == name) {
            return Err(wrong_list(format!("it names reviewer {name} twice")));
        }
        let Some(child) = children.iter().find(|d| d.agent.as_str() == name) else {
            return Err(wrong_list(missing(&children, name)));
        };
        if !child.role.eq_ignore_ascii_case(REVIEWER_ROLE) {
            return Err(wrong_list(format!(
                "it names {name}, delegated as `{}` instead of `reviewer`",
                child.role
            )));
        }
        if !finished(child) {
            let action = match (&child.state, &child.task) {
                (DescendantState::Live, Some(task)) => format!("Call `wait_for` with tasks [\"{task}\"]"),
                _ => "Call `mcp__aether__delegate` with role `reviewer` and `wait: false` for one replacement covering the same diff. Give it any open finding IDs and call `wait_for` before submitting".into(),
            };
            return Err(Refusal::work(format!("it names {}. {action}", held(child))));
        }
        assert_ne!(child.agent, *lead, "a lead is not its own reviewer");
        picked.push(child);
    }
    assert_eq!(picked.len(), named.len(), "one agent per name");
    Ok(picked)
}

/// What `reviewer`'s task returned, or why Aether could not show it.
async fn result_of(
    ctx: &DaemonContext,
    reviewer: &Descendant,
) -> Result<Result<StageOutcome, String>, ArchonError> {
    let task = reviewer.task.as_ref().expect("picked with a task");
    match ctx.backend.task_outcome(task).await {
        Ok(Some(outcome)) => Ok(Ok(outcome)),
        // Aether shows the agent completed before its task settles.
        Ok(None) => Err(ArchonError::Unavailable(format!(
            "reviewer {}'s task {task} has not settled in Aether",
            reviewer.agent
        ))),
        Err(error) if transient(&error) => Err(error),
        Err(error) => Ok(Err(format!("has a result Aether could not show: {error}"))),
    }
}

/// `lead`'s own children among its descendants `beneath`, in creation order. Aether
/// lists every grandchild after them, so counting one would misplace a later child.
fn own_children<'a>(lead: &AetherAgentId, beneath: &'a [Descendant]) -> Vec<&'a AetherAgentId> {
    let children: Vec<&AetherAgentId> = beneath
        .iter()
        .filter(|d| d.parent == *lead)
        .map(|d| &d.agent)
        .collect();
    assert!(children.len() <= beneath.len(), "children are descendants");
    assert!(
        children.iter().all(|child| *child != lead),
        "a lead is no child of its own"
    );
    children
}

/// How many of its lead's own children existed when `child`'s task settled: a
/// later one was delegated after its result. All of them when Aether's events
/// cannot say, as when the result is read at once.
async fn seen_when_settled(
    ctx: &DaemonContext,
    child: &Descendant,
    beneath: &[Descendant],
) -> Result<usize, ArchonError> {
    let task = child.task.as_ref().expect("a settled child has a task");
    let children: Vec<AetherAgentId> = own_children(&child.parent, beneath)
        .into_iter()
        .cloned()
        .collect();
    let own = children.iter().position(|agent| *agent == child.agent);
    let own = own.expect("the child is among its lead's children");
    let told = ctx
        .backend
        .created_before_settled(&child.agent, task, &children)
        .await?;
    let seen = told.unwrap_or(children.len());
    assert!(
        own < seen && seen <= children.len(),
        "it existed, among those listed: {seen} of {} for the {own}-th",
        children.len()
    );
    Ok(seen)
}

/// The verdict `reviewer`'s task `outcome` returned, or what keeps it from
/// being one; it re-reviews only by answering IDs `recorded` for others, and
/// settles its prose's blocker mentions only by resolving every ID in `open`.
fn verdict_in(
    outcome: &StageOutcome,
    reviewer: &AetherAgentId,
    recorded: &RecordedIds,
    open: &BTreeSet<String>,
) -> Result<Verdict, String> {
    let verdict = parsed_verdict(outcome, reviewer, recorded, open)?;
    recorded.check_dispositions(reviewer.as_str(), &verdict)?;
    Ok(verdict)
}

fn parsed_verdict(
    outcome: &StageOutcome,
    reviewer: &AetherAgentId,
    recorded: &RecordedIds,
    open: &BTreeSet<String>,
) -> Result<Verdict, String> {
    match outcome {
        StageOutcome::Completed {
            summary,
            structured,
        } => {
            let earlier = recorded.for_reviewer(reviewer.as_str());
            let rounds = recorded.rounds_before(reviewer.as_str());
            Verdict::read_result_settling(summary, structured.as_ref(), (&earlier, &rounds), open)
        }
        _ => Err("did not complete its task".into()),
    }
}

/// The verdict `reviewer`'s `outcome` returned. Only a pass that could settle blockers and is
/// refused without them awaits `open`, the IDs it must resolve, and is read beside them.
async fn read_settling(
    outcome: StageOutcome,
    (reviewer, recorded): (&AetherAgentId, &RecordedIds),
    open: impl Future<Output = Result<BTreeSet<String>, ArchonError>>,
) -> Result<Result<Verdict, String>, ArchonError> {
    let unsettled = verdict_in(&outcome, reviewer, recorded, &BTreeSet::new());
    if unsettled.is_ok() {
        return Ok(unsettled);
    }
    let StageOutcome::Completed {
        summary,
        structured: Some(data),
    } = &outcome
    else {
        return Ok(unsettled);
    };
    let earlier = recorded.for_reviewer(reviewer.as_str());
    let rounds = recorded.rounds_before(reviewer.as_str());
    if !review::could_settle_as_read(summary, data, (&earlier, &rounds)) {
        return Ok(unsettled);
    }
    let open = if recorded.persistent {
        recorded.owner_blockers_before_pass(reviewer.as_str(), data)
    } else {
        Box::pin(open).await?
    };
    Ok(verdict_in(&outcome, reviewer, recorded, &open))
}

/// The IDs `reviewer` of the live attempt `stage` must resolve, from the attempt's `reports`
/// (the stored tally's when not in hand) of reviewers before it and the carried reads.
async fn open_before_reviewer(
    ctx: &DaemonContext,
    (stage, beneath): (&StageRun, &[Descendant]),
    reviewer: &AetherAgentId,
    reports: Option<&[Report]>,
) -> Result<BTreeSet<String>, ArchonError> {
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("a reviewed stage has its lead");
    assert_ne!(reviewer, lead, "a lead is not its own reviewer");
    let read = async {
        let run = ctx.store.lock().await.run(&stage.run)?;
        let stored = match reports {
            Some(_) => None,
            None => Some(rounds::load_from(&*ctx.store.lock().await, &stage.id)?),
        };
        // Boxed: inline, a debug build's review futures overflow a thread's stack.
        let carried = Box::pin(carried_reads(ctx, &run, stage, lead)).await?;
        Ok::<_, ArchonError>((run, stored, carried))
    };
    let (run, stored, carried) = match read.await {
        Ok(read) => read,
        Err(error) if transient(&error) => return Err(error),
        Err(error) => {
            tracing::warn!(%reviewer, %error, "review record unreadable: no blocker mention is settled");
            return Ok(BTreeSet::new());
        }
    };
    let reports = reports.or(stored.as_ref().map(|tally| tally.reports.as_slice()));
    let reports = reports.expect("reports in hand or stored");
    let Some(attempt) = reads_before(reports, beneath, reviewer.as_str()) else {
        tracing::warn!(%reviewer, "a report keeps no verdict: no blocker mention is settled");
        return Ok(BTreeSet::new());
    };
    if carried.lost {
        return Ok(BTreeSet::new());
    }
    let past = (&carried.reads[..], &carried.objections[..]);
    Ok(Box::pin(open_ids(ctx, (&run, stage), attempt, past)).await)
}

/// The reads of the `reports` by reviewers created before `reviewer`, or whose order Aether
/// no longer tells, which asks more of it; `None` when one keeps no verdict.
fn reads_before(reports: &[Report], beneath: &[Descendant], reviewer: &str) -> Option<Vec<Read>> {
    assert!(!reviewer.is_empty(), "a reviewer names its agent");
    let place = |agent: &str| beneath.iter().position(|d| d.agent.as_str() == agent);
    let own = place(reviewer);
    let before = reports.iter().filter(|report| {
        report.agent != reviewer
            && match (place(&report.agent), own) {
                (Some(at), Some(own)) => at < own,
                _ => true,
            }
    });
    let reads: Option<Vec<Read>> = before
        .map(|report| Some((report.agent.clone(), report.verdict()?)))
        .collect();
    assert!(
        reads.iter().flatten().all(|(agent, _)| agent != reviewer),
        "a reviewer's own report is never earlier"
    );
    reads
}

/// The one set a result read in `stage` must resolve: the gate's open list over the `attempt`
/// and `carried` reads, and the blockers `stage` was handed by its run's earlier attempts.
/// Empty, settling nothing, when either is unreadable or its open state cannot be told.
async fn open_ids(
    ctx: &DaemonContext,
    (run, stage): (&PipelineRun, &StageRun),
    attempt: Vec<Read>,
    (carried, objections): (&[Read], &[Read]),
) -> BTreeSet<String> {
    assert!(
        attempt.is_empty() || stage.run == run.id,
        "only the live run's attempt has reads of its own"
    );
    let union = async {
        let handed_on = same_run_blockers(&*ctx.store.lock().await, stage)?;
        if !holds_fail_commits(run, attempt.iter().chain(carried).chain(objections))? {
            return Ok(Err("a failed read names a commit not held".to_owned()));
        }
        let open = open_list(ctx, run, attempt, (carried.to_vec(), objections.to_vec())).await?;
        Ok::<_, ArchonError>(open.map(|open| {
            let gate = open.into_iter().map(|blocker| blocker.id);
            gate.chain(handed_on).collect::<BTreeSet<String>>()
        }))
    };
    let why = match union.await {
        Ok(Ok(ids)) => return ids,
        Ok(Err(why)) => why,
        Err(error) => error.to_string(),
    };
    tracing::warn!(stage = %stage.id, %why, "open blockers unknown: no blocker mention is settled");
    BTreeSet::new()
}

/// Whether the workspace holds every commit a blocking fail among `reads` names: the gate's
/// list drops a read it cannot place, whose blockers would then go unasked.
fn holds_fail_commits<'a>(
    run: &PipelineRun,
    reads: impl Iterator<Item = &'a Read>,
) -> Result<bool, ArchonError> {
    let blocking = reads.filter(|(_, v)| !v.pass && !v.blocking_findings.is_empty());
    for (agent, verdict) in blocking {
        assert!(!verdict.head.is_empty(), "{agent}'s verdict names a head");
        for commit in std::iter::once(&verdict.head).chain(&verdict.base) {
            if worktree::commit_id(&run.workspace, commit)?.is_none() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Whether the named `verdicts`, beside the `left_out` fails, hold for the branch holding any
/// `shipped` tree. `earlier` reads may anchor delta reads; `None` asks first if any is needed.
/// The branch ends at the commit `at`, or where the worktree stands when none is given.
async fn holding(
    ctx: &DaemonContext,
    run: &PipelineRun,
    (verdicts, left_out, earlier): (Vec<Read>, Vec<Read>, Option<Vec<Read>>),
    carried: &[Read],
    (owed, at): (u32, Option<&str>),
) -> Result<Checked, ArchonError> {
    assert!(!verdicts.is_empty(), "a named reviewer was read");
    assert!(
        carried
            .iter()
            .all(|(agent, _)| verdicts.iter().all(|(named, _)| named != agent)),
        "a carried reviewer is another lead's, never named"
    );
    let resolved = match resolved_base(ctx, run).await? {
        Ok(resolved) => resolved,
        Err(none) => return Ok(Checked::Refused(Refusal::work(none.why))),
    };
    if resolved.fork.is_some()
        && let Some(why) = unbased_pass(&verdicts, earlier.as_deref())
    {
        return Ok(Checked::Refused(Refusal::work(why)));
    }
    // A review item reads a frozen pull request whole: `earlier_leads` carries it nothing.
    assert!(
        resolved.reviewed_pr.is_none() || carried.is_empty(),
        "a review item carries nothing"
    );
    let (carried, at) = (carried.to_vec(), at.map(str::to_owned));
    let workspace = run.workspace.clone();
    let checked = tokio::task::spawn_blocking(move || {
        let base = resolved.base();
        let read = Verdicts {
            named: &verdicts,
            earlier: earlier.as_deref().unwrap_or_default(),
            left_out: &left_out,
            carried: &carried,
        };
        let expect = Expected {
            reviewed_pr: resolved.reviewed_pr.as_ref(),
            owed,
            anchors_named: earlier.is_none(),
            at: at.as_deref(),
        };
        let checked = on_branch(&workspace, base, read, expect)?;
        Ok(match checked {
            Checked::Held(held, head, None) => Checked::Held(held, head, resolved.fork.clone()),
            other => other,
        })
    });
    checked
        .await
        .map_err(|e| ArchonError::io("reviewed commits task", std::io::Error::other(e)))?
}

/// The gate's open blockers over `attempt` and `carried` reads of `run`; it reads no
/// reviewer result, so reading one may ask it. `Err` says why they cannot be told.
async fn open_list(
    ctx: &DaemonContext,
    run: &PipelineRun,
    attempt: Vec<Read>,
    (carried, objections): (Vec<Read>, Vec<Read>),
) -> Result<Result<Vec<OpenBlocker>, String>, ArchonError> {
    let resolved = match resolved_base(ctx, run).await? {
        Ok(resolved) => resolved,
        Err(none) => return Ok(Err(none.why)),
    };
    let workspace = run.workspace.clone();
    let open = tokio::task::spawn_blocking(move || {
        let base = Base {
            branch: &resolved.branch,
            onto_head: resolved.onto_head.as_deref(),
            merged_from: resolved.merged_from.as_deref(),
        };
        let history = &mut History::new(&workspace);
        coverage::note_blockers(history, base, &attempt, (&carried, &objections))
    });
    open.await
        .map_err(|e| ArchonError::io("open blockers task", std::io::Error::other(e)))?
}

/// Where `run`'s review starts: its base branch, or a reviewed pull request's trusted fork.
struct Resolved {
    branch: String,
    onto_head: Option<String>,
    merged_from: Option<String>,
    fork: Option<String>,
    reviewed_pr: Option<OntoPullRequest>,
}

impl Resolved {
    /// Where the change under review starts, as the coverage judge reads it.
    fn base(&self) -> Base<'_> {
        Base {
            branch: &self.branch,
            onto_head: self.onto_head.as_deref(),
            merged_from: self.merged_from.as_deref(),
        }
    }
}

/// Why a reviewed pull request's change has no start to review from.
struct NoStart {
    why: String,
    /// It targets another base branch than the one its item froze: only a new
    /// `review` item reads it against that branch.
    retargeted: bool,
}

/// The base `run`'s review reads from, or why a reviewed pull request's fork is not trusted.
async fn resolved_base(
    ctx: &DaemonContext,
    run: &PipelineRun,
) -> Result<Result<Resolved, NoStart>, ArchonError> {
    let ReviewBase {
        branch,
        onto_head,
        reviewed_pr,
        repo,
        merged_from,
    } = base_of(ctx, run).await?;
    let (Some(reviewed), Some(repo)) = (&reviewed_pr, repo) else {
        return Ok(Ok(Resolved {
            branch,
            onto_head,
            merged_from,
            fork: None,
            reviewed_pr,
        }));
    };
    // No local ref names the start, nor a refresh's: only GitHub's base.
    let fork = match trusted_fork(ctx, run, repo, reviewed).await? {
        Ok(fork) => fork,
        Err(none) => return Ok(Err(none)),
    };
    assert!(!fork.is_empty(), "a trusted fork names its commit");
    Ok(Ok(Resolved {
        branch: String::new(),
        onto_head: Some(fork.clone()),
        merged_from: None,
        fork: Some(fork),
        reviewed_pr,
    }))
}

async fn missing_review(
    ctx: &DaemonContext,
    run: &PipelineRun,
    owed: u32,
) -> Result<String, ArchonError> {
    assert!(owed > 0, "only required reviews need a recovery step");
    let needed = format!("{owed} whole-change review(s)");
    let step = whole_review_of_head(ctx, run, None, needed).await?;
    Ok(format!(
        "no review ran and this item's review level needs {owed}. {step}"
    ))
}

/// How a lead gets `needed`: by delegating a review of the whole change at its
/// worktree's head, or by committing first when it has none.
async fn whole_review_of_head(
    ctx: &DaemonContext,
    run: &PipelineRun,
    reviewed_head: Option<&str>,
    needed: String,
) -> Result<String, ArchonError> {
    assert!(!needed.is_empty(), "the step says what it is for");
    assert!(reviewed_head.is_none_or(is_commit_id));
    let resolved = resolved_base(ctx, run).await?;
    let workspace = run.workspace.clone();
    let reviewed_head = reviewed_head.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let head = match reviewed_head {
            Some(head) => Some(head),
            None => worktree::commit_id(&workspace, "HEAD")?,
        };
        let Some(head) = head else {
            return Ok("Commit the change before delegating its review".to_owned());
        };
        let resolved = resolved.map_err(|none| ArchonError::Invalid(none.why))?;
        whole_review_step(&workspace, resolved.base(), &head, &needed)
    })
    .await
    .map_err(|e| ArchonError::io("missing review scope", std::io::Error::other(e)))?
}

fn whole_review_step(
    dir: &std::path::Path,
    base: Base<'_>,
    head: &str,
    needed: &str,
) -> Result<String, ArchonError> {
    assert!(is_commit_id(head));
    assert!(!needed.is_empty());
    let forks = coverage::fork_points(dir, base, head)?;
    let scope = forks.last().map_or_else(
        || format!("the entire change at `{head}`"),
        |fork| format!("the whole diff `git diff {fork} {head}`"),
    );
    Ok(format!(
        "For {needed}, call `mcp__aether__delegate` (role `reviewer`, `wait: false`) with \
        {scope}. Call `wait_for` with the task IDs. If the review holds, copy the agent IDs \
        to `structured.review.reviewers` and call `submit_verdict`"
    ))
}

/// What [`on_branch`] holds the placed verdicts to.
struct Expected<'a> {
    reviewed_pr: Option<&'a OntoPullRequest>,
    owed: u32,
    /// Whether a named delta nothing named anchors is refused as unanchored, to be
    /// checked again with the lead's earlier reviewers.
    anchors_named: bool,
    /// The head an earlier step of this check judged: this one is held to it too.
    at: Option<&'a str>,
}

/// The verdicts `read`, placed on the branch in `workspace` and judged there.
fn on_branch(
    workspace: &std::path::Path,
    base: Base<'_>,
    read: Verdicts<'_>,
    expect: Expected<'_>,
) -> Result<Checked, ArchonError> {
    assert!(!read.named.is_empty(), "a named reviewer was read");
    assert!(expect.owed >= 1, "only an owed review is checked");
    let mut history = History::new(workspace);
    let placed = match expect.at {
        Some(head) => coverage::place_at(&mut history, base, read, head.to_owned())?,
        None => coverage::place(&mut history, base, read)?,
    };
    let (head, placed) = match placed {
        Ok(placed) => placed,
        Err(why) => return Ok(Checked::Refused(Refusal::work(why))),
    };
    if let Some(why) = moved_off(expect.reviewed_pr, &head) {
        return Ok(Checked::Refused(Refusal::work(why)));
    }
    if expect.anchors_named
        && let Some(stray) = coverage::unanchored_named(&mut history, &placed)?
    {
        return Ok(Checked::Unanchored(stray));
    }
    let refusal = match coverage::counted(&mut history, &placed, &head, expect.owed)? {
        Ok(held) => return Ok(Checked::Held(held, head, None)),
        Err(refusal) => refusal,
    };
    review_step(&mut history, base, &placed, (&head, expect.owed), refusal).map(Checked::Refused)
}

fn review_step(
    history: &mut History,
    base: Base<'_>,
    placed: &[coverage::Placed],
    (head, owed): (&str, u32),
    mut refusal: Refusal,
) -> Result<Refusal, ArchonError> {
    assert!(owed > 0);
    assert!(
        refusal.review_decisions.is_some(),
        "the gate judged the findings"
    );
    let step = if coverage::one_read_settles(history, placed, head, owed)? {
        refusal.remedy = Remedy::FinalReview;
        final_review_step(history.dir(), base, head, placed)?
    } else if refusal.why.contains("read only from")
        || refusal.why.contains("reviewers read the whole change")
    {
        whole_review_step(history.dir(), base, head, "each missing whole-change read")?
    } else if refusal
        .why
        .contains("0 of the reviewers named passed the branch head")
    {
        format!(
            "Send `{head}` to the persistent reviewer for verification from its last reviewed head. Wait for its verdict before calling `submit_verdict`"
        )
    } else {
        String::new()
    };
    if !step.is_empty() {
        refusal.why.push_str(&format!(". {step}"));
    }
    Ok(refusal)
}

/// What settles a review that owes one more read: exactly one reviewer of the whole
/// change from the merge base at `head`, named beside the reviewers `placed` names.
fn final_review_step(
    dir: &std::path::Path,
    base: Base<'_>,
    head: &str,
    placed: &[coverage::Placed],
) -> Result<String, ArchonError> {
    assert!(is_commit_id(head), "the final read is of a commit");
    let named: Vec<&str> = placed
        .iter()
        .filter(|read| read.named)
        .map(|read| read.agent.as_str())
        .collect();
    assert!(!named.is_empty(), "a checked record names a reviewer");
    let forks = coverage::fork_points(dir, base, head)?;
    let scope = forks.last().map_or_else(
        || format!("the entire change at `{head}`"),
        |fork| format!("the whole diff `git diff {fork} {head}` from the merge base"),
    );
    Ok(format!(
        "Every fail on record is answered. Ask exactly one reviewer already on record ({}) to verify {scope}, judging the fixes since its last reviewed head first. Send it the commits via `send_message`, wait for its report, then call `submit_verdict`. Tell it a review \
        with only follow-ups (`\"blocking\": false`) passes: its fail stands like any other",
        named.join(", ")
    ))
}

/// `checked`, beside the tree the ship record names. A rewrite of the record answers
/// another tree only beside passes that hold the head; a refusal keeps its own reason.
async fn beside_tree(
    workspace: &std::path::Path,
    checked: Checked,
    shipped: Option<String>,
) -> Result<Checked, ArchonError> {
    let Some(shipped) = shipped else {
        return Ok(checked);
    };
    let held_at = match &checked {
        Checked::Held(_, head, _) => Some(head.clone()),
        Checked::Refused(_) => None,
        Checked::Misrecorded(_) | Checked::Unanchored(_) => {
            unreachable!("the reviews alone are judged before the tree")
        }
    };
    let workspace = workspace.to_owned();
    let mistold = tokio::task::spawn_blocking(move || {
        let head = match held_at {
            Some(head) => Some(head),
            None => crate::worktree::commit_id(&workspace, "HEAD")?,
        };
        // A workspace with no commit is refused already: no tree to compare.
        head.map_or(Ok(Ok(())), |head| {
            coverage::holds_tree(&workspace, &head, &shipped)
        })
    })
    .await
    .map_err(|e| ArchonError::io("recorded tree task", std::io::Error::other(e)))??;
    Ok(match (checked, mistold) {
        (checked, Ok(())) => checked,
        (Checked::Held(..), Err(why)) => Checked::Misrecorded(why),
        // Said first and briefly: the record keeps one line of a bounded length.
        (Checked::Refused(mut refusal), Err(_)) => {
            refusal.why.insert_str(
                0,
                "the ship record names another tree than the branch head's, and ",
            );
            Checked::Refused(refusal)
        }
        _ => unreachable!("matched above"),
    })
}

/// Where the change a run's reviewers read starts.
struct ReviewBase {
    /// The branch the run forked from; empty when its variables name none.
    branch: String,
    /// The frozen head of the pull request an item delivers into, or the
    /// reviewed head it is stacked on: its change starts there.
    onto_head: Option<String>,
    /// The pull request a review-only item reviews whole, at its frozen head.
    reviewed_pr: Option<OntoPullRequest>,
    /// The repository a review-only item's pull request is in.
    repo: Option<Repo>,
    /// The branch head a refresh merged into.
    merged_from: Option<String>,
}

/// Where `run`'s change starts: its base branch and, for an item queued
/// `onto` a pull request, that pull request's frozen head or, when the item
/// only reviews it, the pull request itself; for one stacked on a reviewed
/// pull request, its reviewed head; and the branch head a refresh merged into.
async fn base_of(ctx: &DaemonContext, run: &PipelineRun) -> Result<ReviewBase, ArchonError> {
    let store = ctx.store.lock().await;
    let item = store.item(&run.item)?;
    let stacked = super::onto::run_start_review(&store, &item, run)?;
    let refresh = store.stack_fix(&run.item)?.and_then(|fix| fix.refresh);
    let merged_from = refresh.and_then(|refresh| refresh.from);
    let (onto_head, reviewed_pr) = match item.onto.map(|onto| *onto) {
        Some(onto) if onto.review_only => (None, Some(onto)),
        Some(onto) => (Some(onto.head_sha), None),
        // Stacked on a reviewed pull request, the change starts at its head.
        None => (stacked.map(|reviewed| reviewed.head_sha), None),
    };
    let branch = match recover::load_run_vars(&store, &run.id) {
        Ok(vars) => vars.get("base_branch").cloned().unwrap_or_default(),
        // Without a base only reviews stating no base read the whole change.
        Err(ArchonError::NotFound(_)) => String::new(),
        Err(error) => return Err(error),
    };
    assert!(
        onto_head.is_none() || reviewed_pr.is_none(),
        "an item delivers into a pull request or only reviews it"
    );
    let repo = match (&reviewed_pr, &item.repo) {
        (Some(_), Some(repo)) => Some(store.repo(&crate::resolve::repo_ref(repo))?),
        _ => None,
    };
    Ok(ReviewBase {
        branch,
        onto_head,
        reviewed_pr,
        repo,
        merged_from,
    })
}

/// Where `reviewed`'s change starts, as GitHub holds its base: the merge base
/// of its frozen head and the base commit GitHub shows for that pull request,
/// fetched by id, so no ref or remote URL here moves it. `Err` refuses the
/// review when that cannot be read.
async fn trusted_fork(
    ctx: &DaemonContext,
    run: &PipelineRun,
    repo: Repo,
    reviewed: &OntoPullRequest,
) -> Result<Result<String, NoStart>, ArchonError> {
    assert!(
        reviewed.review_only,
        "only a review item reviews a pull request whole"
    );
    assert!(is_commit_id(&reviewed.head_sha), "frozen at enqueue");
    let url = reviewed.pr.url();
    let shown = super::gh::base_commit(&ctx.config.github.binary, &repo, &url).await?;
    let none = |why: String, retargeted| NoStart { why, retargeted };
    if shown.branch != reviewed.base_ref {
        // A retarget can put the base inside the change and hide its start.
        let why = format!(
            "{url} now targets `{}`, not `{}` as when it was queued: its change has no \
             start to review from",
            shown.branch, reviewed.base_ref
        );
        return Ok(Err(none(why, true)));
    }
    let Some(base) = shown.commit else {
        let why = format!(
            "GitHub shows no base commit for {url}: its change has no start to review from"
        );
        return Ok(Err(none(why, false)));
    };
    let data_dir = ctx.paths.data_dir.clone();
    let (workspace, branch, head) = (
        run.workspace.clone(),
        reviewed.base_ref.clone(),
        reviewed.head_sha.clone(),
    );
    let fork = tokio::task::spawn_blocking(move || {
        let shadow = Shadow::of(&data_dir, &repo.path)?;
        stack::fetch(&shadow, &repo.path, &branch, &base)?;
        crate::worktree::merge_base(&workspace, &head, &[base])
    })
    .await
    .map_err(|e| ArchonError::io("review fork task", std::io::Error::other(e)))??;
    let Some(fork) = fork else {
        let why = format!(
            "{url}'s head {} shares no history with its base `{}` on GitHub: its change has \
             no start to review from",
            reviewed.head_sha, reviewed.base_ref
        );
        return Ok(Err(none(why, false)));
    };
    assert!(is_commit_id(&fork), "merge-base prints a full commit id");
    Ok(Ok(fork))
}

/// Why a pass of a whole pull request does not count: a reviewer naming no
/// base may have read only a tail that a local base ref pointed it to.
fn unbased_pass(verdicts: &[Read], earlier: Option<&[Read]>) -> Option<String> {
    assert!(!verdicts.is_empty(), "a named reviewer was read");
    let earlier = earlier.unwrap_or_default();
    let (agent, _) = verdicts
        .iter()
        .chain(earlier)
        .find(|(_, verdict)| verdict.pass && verdict.base.is_none())?;
    assert!(!agent.is_empty(), "a read reviewer has an agent id");
    Some(format!(
        "reviewer {agent} passed the pull request without naming the base it read from: a \
         review of a whole pull request counts only from a base at or before where it left \
         GitHub's base"
    ))
}

/// Why a review of `reviewed` does not hold at the branch `head`: a review
/// item adds no commit, so its reviewers passed the pull request's frozen head.
fn moved_off(reviewed: Option<&OntoPullRequest>, head: &str) -> Option<String> {
    let reviewed = reviewed?;
    assert!(
        reviewed.review_only,
        "only a review item reviews a pull request whole"
    );
    assert!(is_commit_id(head), "the branch head is a full commit id");
    (reviewed.head_sha != head).then(|| {
        format!(
            "this item reviews {} at {}, but its branch is at {head}: a review item commits \
             nothing, so reset the branch to {} or queue a new review item at {head}",
            reviewed.pr.url(),
            reviewed.head_sha,
            reviewed.head_sha
        )
    })
}

/// Why `name` is not an agent the lead delegated to, listing those it did.
fn missing(children: &[&Descendant], name: &str) -> String {
    if children.is_empty() {
        return format!("it names reviewer {name}, but the lead delegated to no agent");
    }
    format!(
        "it names reviewer {name}, which is not an agent the lead delegated to ({})",
        listed(children)
    )
}

/// The first `children` as a refusal names them, and how many more there are.
fn listed(children: &[&Descendant]) -> String {
    let mut listed: Vec<String> = children.iter().take(MAX_LISTED).map(|d| held(d)).collect();
    if children.len() > MAX_LISTED {
        listed.push(format!("{} more", children.len() - MAX_LISTED));
    }
    listed.join("; ")
}

/// One delegated agent as a refusal names it.
fn held(child: &Descendant) -> String {
    let how = match child.state {
        DescendantState::Live => "still running",
        DescendantState::Completed if child.task.is_none() => "completed without a task",
        DescendantState::Completed => "completed",
        DescendantState::Stopped => "ended without completing",
    };
    format!("{} on {} {how}", child.agent, child.model)
}

#[cfg(test)]
mod order_tests;

#[cfg(test)]
mod tests {
    use archon_core::aether_ids::AetherTaskId;
    use archon_core::id::PipelineRunId;
    use archon_core::model::ModelRef;

    use super::*;

    fn agent(id: &str) -> AetherAgentId {
        AetherAgentId::parse(id).unwrap()
    }

    fn child(id: &str, parent: &str, state: DescendantState) -> Descendant {
        Descendant {
            agent: agent(id),
            parent: agent(parent),
            model: "a/review".parse::<ModelRef>().unwrap(),
            role: "reviewer".into(),
            effort: None,
            state,
            task: Some(AetherTaskId::parse(&id.replace("agt_", "tsk_")).unwrap()),
            deadline: None,
            cost_budget_usd: None,
        }
    }

    fn pick(beneath: &[Descendant], named: &[&str], owed: u32) -> Result<Vec<String>, String> {
        let named: Vec<String> = named.iter().map(|m| (*m).to_owned()).collect();
        let picked =
            pick_named(&agent("agt_lead"), beneath, &named, owed).map_err(|refused| refused.why)?;
        Ok(picked.iter().map(|d| d.agent.to_string()).collect())
    }

    #[test]
    fn a_named_reviewer_is_a_direct_child_of_the_lead_that_completed_its_task() {
        use DescendantState::{Completed, Live, Stopped};
        let beneath = [
            child("agt_c1", "agt_lead", Completed),
            child("agt_c2", "agt_lead", Stopped),
            child("agt_c3", "agt_c1", Completed),
            child("agt_c4", "agt_lead", Live),
        ];
        assert_eq!(pick(&beneath, &["agt_c1"], 1).unwrap(), ["agt_c1"]);
        let stopped = pick(&beneath, &["agt_c2"], 1).unwrap_err();
        assert!(stopped.contains("ended without completing"), "{stopped}");
        let live = pick(&beneath, &["agt_c4"], 1).unwrap_err();
        assert!(live.contains("still running"), "{live}");
        let grandchild = pick(&beneath, &["agt_c3"], 1).unwrap_err();
        assert!(grandchild.contains("not an agent the lead delegated to"));
        assert!(!grandchild.contains("agt_c3 on"), "{grandchild}");
        let none = pick(&[], &["agt_c1"], 1).unwrap_err();
        assert!(none.contains("delegated to no agent"), "{none}");
    }

    /// A strict review is several agents, so one reviewer named twice or a
    /// record shorter than the level asks for is not it.
    #[test]
    fn several_reviewers_are_different_agents_and_as_many_as_the_level_owes() {
        use DescendantState::Completed;
        let beneath = [
            child("agt_c1", "agt_lead", Completed),
            child("agt_c2", "agt_lead", Completed),
            child("agt_c3", "agt_lead", Completed),
        ];
        let three = ["agt_c3", "agt_c1", "agt_c2"];
        assert_eq!(pick(&beneath, &three, 3).unwrap(), three);
        let short = pick(&beneath, &three[..2], 3).unwrap_err();
        assert!(short.contains("names 2 reviewer(s)") && short.contains("needs 3"));
        let twice = pick(&beneath, &["agt_c1", "agt_c2", "agt_c1"], 3).unwrap_err();
        assert!(twice.contains("agt_c1 twice"), "{twice}");
        let unnamed = pick(&beneath, &[], 1).unwrap_err();
        assert!(unnamed.contains("`review.reviewers`"), "{unnamed}");
        let many = vec!["agt_c1"; MAX_NAMED_REVIEWERS + 1];
        assert!(pick(&beneath, &many, 1).unwrap_err().contains("at most"));
    }

    /// Attempt `n` of `run`'s `build` stage, run by `agent_id`.
    pub(super) fn attempt(run: &PipelineRunId, n: u32, agent_id: &str) -> StageRun {
        StageRun {
            only_reviews: None,
            id: archon_core::id::StageRunId::new(),
            run: run.clone(),
            stage_id: "build".into(),
            kind: None,
            attempt: n,
            fan_index: 0,
            choice: archon_core::model::ModelChoice {
                model: "a/work".parse().unwrap(),
                effort: archon_core::model::Effort::Low,
                tier: None,
            },
            model_segments: Vec::new(),
            infrastructure_failure: false,
            record_repair: None,
            host_context: Default::default(),
            aether_agent: Some(agent(agent_id)),
            aether_task: None,
            state: archon_core::run::StageState::Running,
            verdict: None,
            verdict_note: None,
            sizing: Default::default(),
            restatement: None,
            summary: None,
            structured: None,
            cost_usd: 0.0,
            started_at: archon_core::now(),
            finished_at: None,
        }
    }

    fn pass_on(head: &str) -> Verdict {
        Verdict {
            pass: true,
            head: head.into(),
            base: None,
            scope_known: true,
            findings: Some(0),
            blocking: Some(0),
            blocking_findings: Vec::new(),
            listed_findings: Vec::new(),
            resolved_findings: Vec::new(),
            open_findings: Some(Vec::new()),
            escalate: None,
        }
    }

    /// Read by more reviewers than a record may name, a review names only the readers it
    /// rests on, the one that passed its head first though its ID sorts last.
    #[test]
    fn a_review_read_by_more_than_a_record_names_submits_the_readers_it_rests_on() {
        let name = |n: usize| format!("agt_{n:02}");
        let reviewer = |agent: String| Reviewer {
            model: "a/review".into(),
            agent,
        };
        let last = MAX_NAMED_REVIEWERS + 2;
        let head_of = |n: usize| if n == last { "abc" } else { "old" };
        let reads: Vec<Read> = (0..=last).map(|n| (name(n), pass_on(head_of(n)))).collect();
        let mut found = Found {
            reviewers: vec![reviewer(name(3)), reviewer(name(1)), reviewer(name(3))],
            head: "abc".into(),
            fork: None,
            implicit: Vec::new(),
            reads,
            whole: (0..=last).map(name).collect(),
            corrections: Vec::new(),
            decisions: BlockerDecisions::default(),
        };
        let submitted = found.submission().expect("its own readers fit a record");
        assert_eq!(
            submitted["reviewers"],
            serde_json::json!([name(1), name(3)])
        );
        found.reviewers = (0..=last).map(|n| reviewer(name(n))).collect();
        assert_eq!(found.submission(), None, "more than a record names");
        let ordered = found.nameable();
        assert_eq!(ordered[0], name(last), "the head's reader comes first");
        let others: Vec<String> = (0..last).map(name).collect();
        assert_eq!(ordered[1..], others, "then the others in order");
    }

    /// Cut to a record's limit, the names keep a pass of the head, then the pass its
    /// delta starts from and the other whole-change reads, before the head's other readers.
    #[test]
    fn a_cut_review_names_the_head_s_pass_and_what_it_starts_from_first() {
        let name = |n: usize| format!("agt_{n:02}");
        let last = MAX_NAMED_REVIEWERS + 2;
        // The first two read the first head whole; the rest read the fix after it.
        let read = |n: usize| match n {
            0 | 1 => pass_on("old"),
            _ => Verdict {
                base: Some("old".into()),
                ..pass_on("abc")
            },
        };
        let reviewer = |n: usize| Reviewer {
            model: "a/review".into(),
            agent: name(n),
        };
        let found = Found {
            reviewers: (0..=last).map(reviewer).collect(),
            head: "abc".into(),
            fork: None,
            implicit: Vec::new(),
            reads: (0..=last).map(|n| (name(n), read(n))).collect(),
            whole: vec![name(0), name(1)],
            corrections: Vec::new(),
            decisions: BlockerDecisions::default(),
        };
        let ordered = found.nameable();
        let first: Vec<String> = vec![name(2), name(0), name(1)];
        assert_eq!(ordered[..3], first, "the pass, its start, the whole reads");
        let rest: Vec<String> = (3..=last).map(name).collect();
        assert_eq!(ordered[3..], rest, "then the head's other readers");
    }

    /// Two passes read the head: one after a line of deltas, one from the first head, which
    /// a whole-change read passed. A cut keeps the short chain, though the long sorts first.
    #[test]
    fn a_cut_review_follows_the_shortest_chain_from_a_pass_of_the_head() {
        let name = |n: usize| format!("agt_{n:02}");
        let delta = |base: &str, head: &str| Verdict {
            base: Some(base.into()),
            ..pass_on(head)
        };
        let reads: Vec<Read> = vec![
            (name(0), pass_on("c0")),
            (name(1), delta("c0", "c1")),
            (name(2), delta("c1", "c2")),
            (name(3), delta("c2", "abc")),
            (name(4), delta("c0", "abc")),
        ];
        let reviewer = |n: usize| Reviewer {
            model: "a/review".into(),
            agent: name(n),
        };
        let mut found = Found {
            reviewers: (0..reads.len()).map(reviewer).collect(),
            head: "abc".into(),
            fork: None,
            implicit: Vec::new(),
            reads,
            whole: vec![name(0)],
            corrections: Vec::new(),
            decisions: BlockerDecisions::default(),
        };
        let names: Vec<String> = (0..5).map(name).collect();
        let rested: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(found.anchored_pass(&rested), [name(4), name(0)]);
        // Without the short route, the long one is followed back to the whole-change read.
        found.reads.pop();
        let long: Vec<String> = [3, 2, 1, 0].map(name).to_vec();
        assert_eq!(found.anchored_pass(&rested[..4]), long);
        // No whole-change read at its end: a pass of the head leads alone.
        found.whole.clear();
        assert_eq!(found.anchored_pass(&rested[..4]), [name(3)]);
    }

    /// A read from where the change starts is a whole-change one, though it names a base.
    /// Sorting after eleven deltas of the head, two such reads still lead a cut record.
    #[test]
    fn a_cut_review_ranks_a_read_from_the_change_s_start_as_a_whole_change_one() {
        let name = |n: usize| format!("agt_{n:02}");
        let last = MAX_NAMED_REVIEWERS + 1;
        let from = |base: &str| Verdict {
            base: Some(base.into()),
            ..pass_on("abc")
        };
        // One read the first head whole, eleven the fix after it, two the head from the fork.
        let read = |n: usize| match n {
            0 => pass_on("old"),
            n if n + 2 > last => from("fork"),
            _ => from("old"),
        };
        let reviewer = |n: usize| Reviewer {
            model: "a/review".into(),
            agent: name(n),
        };
        let found = Found {
            reviewers: (0..=last).map(reviewer).collect(),
            head: "abc".into(),
            fork: None,
            implicit: Vec::new(),
            reads: (0..=last).map(|n| (name(n), read(n))).collect(),
            whole: vec![name(0), name(last - 1), name(last)],
            corrections: Vec::new(),
            decisions: BlockerDecisions::default(),
        };
        let ordered = found.nameable();
        assert_eq!(ordered.len(), last + 1, "every reader it rests on");
        let first: Vec<String> = vec![name(last - 1), name(0), name(last)];
        assert_eq!(
            ordered[..3],
            first,
            "the head's whole pass, then the others"
        );
        let deltas: Vec<String> = (1..last - 1).map(name).collect();
        assert_eq!(ordered[3..], deltas, "the deltas come after, cut first");
    }

    /// Runs that started at one instant still fall in order: by attempt, then by
    /// creation, which their IDs keep, whatever order they are listed in.
    #[test]
    fn runs_started_at_one_instant_order_by_attempt_then_creation() {
        let run = PipelineRunId::new();
        let mut retry = attempt(&run, 2, "agt_c");
        let mut first = attempt(&run, 1, "agt_a");
        let mut resumed = attempt(&run, 1, "agt_a");
        let at = first.started_at;
        for stage in [&mut retry, &mut first, &mut resumed] {
            stage.started_at = at;
        }
        assert!(retry.id < first.id, "the retry was created first");
        assert!(
            run_order(&first) < run_order(&resumed),
            "creation breaks the tie"
        );
        assert!(
            run_order(&resumed) < run_order(&retry),
            "the attempt comes first"
        );
        let mut listed = [&retry, &resumed, &first];
        listed.sort_by(|a, b| run_order(a).cmp(&run_order(b)));
        let ids: Vec<_> = listed.iter().map(|s| &s.id).collect();
        assert_eq!(ids, [&first.id, &resumed.id, &retry.id]);
    }

    /// A kept agent's earlier attempt delegated too, so no earlier reviewer
    /// of its can be told to be this attempt's.
    #[test]
    fn a_lead_that_ran_another_attempt_shares_its_agent() {
        let run = PipelineRunId::new();
        let earlier = attempt(&run, 1, "agt_lead");
        let kept = attempt(&run, 2, "agt_lead");
        let fresh = attempt(&run, 2, "agt_fresh");
        let runs = [earlier, fresh.clone(), kept.clone()];
        assert!(shares_agent(&runs, &kept));
        assert!(!shares_agent(&runs, &fresh));
        assert!(
            !shares_agent(std::slice::from_ref(&kept), &kept),
            "alone in its run"
        );
    }

    /// A warm resume or a wake goes on in the same attempt: it is no other one.
    #[test]
    fn a_lead_resumed_in_its_own_attempt_shares_no_agent() {
        let run = PipelineRunId::new();
        let ended = attempt(&run, 1, "agt_lead");
        let resumed = attempt(&run, 1, "agt_lead");
        let runs = [ended.clone(), resumed.clone()];
        assert!(!shares_agent(&runs, &resumed));
        assert!(!shares_agent(&runs, &ended));
        let later = attempt(&run, 2, "agt_lead");
        let runs = [ended, resumed.clone(), later];
        assert!(shares_agent(&runs, &resumed), "a later attempt is another");
    }

    /// Only what this lead delegated and completed may anchor, and nothing
    /// does while one of its reviewers still runs.
    #[test]
    fn earlier_reviewers_are_the_lead_s_settled_children() {
        use DescendantState::{Completed, Live, Stopped};
        let mut beneath = vec![
            child("agt_named", "agt_lead", Completed),
            child("agt_whole", "agt_lead", Completed),
            child("agt_cancelled", "agt_lead", Stopped),
            child("agt_nested", "agt_whole", Completed),
            child("agt_nested_running", "agt_whole", Live),
        ];
        let lead = agent("agt_lead");
        let named = beneath[0].clone();
        let earlier = |beneath: &[Descendant]| -> Result<Vec<String>, String> {
            let found = earlier_reviewers(&lead, beneath, &[&named])?;
            Ok(found.iter().map(|d| d.agent.to_string()).collect())
        };
        assert_eq!(earlier(&beneath).unwrap(), ["agt_whole"]);
        let stranger = agent("agt_other_lead");
        let found = earlier_reviewers(&stranger, &beneath, &[&named]).unwrap();
        assert!(found.is_empty(), "{found:?}");
        beneath.push(child("agt_running", "agt_lead", Live));
        let running = earlier(&beneath).unwrap_err();
        assert!(
            running.contains("agt_running on a/review still running"),
            "{running}"
        );
        assert!(running.contains("or cancel it"), "{running}");
    }

    /// A reviewer's blockers are asked of the reads before it, never its own or a later one's.
    #[test]
    fn a_reviewer_is_judged_after_the_reviewers_created_before_it() {
        let beneath = ["agt_r1", "agt_r2", "agt_r3"]
            .map(|id| child(id, "agt_lead", DescendantState::Completed));
        let report = |agent: &str, pass| record::Report {
            version: Some(record::ReportVersion::Scoped),
            agent: agent.into(),
            model: "a/review".into(),
            pass,
            head: Some("abcdef1234567".into()),
            base: Some(None),
            finding_count: Some(0),
            findings: Vec::new(),
            finding_ids: Vec::new(),
            resolved_findings: Vec::new(),
            open_findings: Some(Vec::new()),
            seen: None,
        };
        let reports = ["agt_r1", "agt_r2", "agt_r3", "agt_gone"].map(|a| report(a, Some(true)));
        let before = |reviewer: &str| -> Vec<String> {
            let reads = reads_before(&reports, &beneath, reviewer).unwrap();
            reads.into_iter().map(|(agent, _)| agent).collect()
        };
        assert_eq!(before("agt_r1"), ["agt_gone"]);
        assert_eq!(before("agt_r3"), ["agt_r1", "agt_r2", "agt_gone"]);
        // One Aether no longer lists may follow any of them: every other report counts.
        assert_eq!(before("agt_gone"), ["agt_r1", "agt_r2", "agt_r3"]);
        let unread = [report("agt_r1", None)];
        assert!(reads_before(&unread, &beneath, "agt_r2").is_none());
    }
}
