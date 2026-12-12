//! A declared review is checked against Aether and the run's branch, never
//! taken from the lead's word: each reviewer the lead names must be an agent
//! it delegated to whose own result passed the change as the branch holds it.
//! A named delta read it left unanchored may rest on a fresh lead's settled
//! earlier reviewers, which Archon finds, checks and records itself. A
//! reviewer of the attempt that failed the change counts, named or not. Reads
//! from the item's earlier runs on the branch count while it still holds their heads.

mod adaptive;
mod adaptive_gate;
mod adaptive_state;
pub(in crate::executor) mod budget;
mod carried;
use adaptive_gate::adaptive_reads;
pub use adaptive_gate::adaptive_reviewer_slot;
pub use role_read::WorkspaceRoles;
mod confirm;
mod coverage;
pub(super) mod delivery;
mod fresh;
mod handoff;
mod reask;
mod record;
pub(super) mod recovery;
mod restate;
mod role_read;
mod rounds;
mod trivial;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::delegation::REVIEWER_ROLE;
use archon_core::error::ArchonError;
use archon_core::ports::{Descendant, DescendantState, RoleResultReader};
use archon_core::protocol::Reply;
use archon_core::pull_request::OntoPullRequest;
use archon_core::repo::Repo;
use archon_core::run::{PipelineRun, StageOutcome, StageRun};
use archon_pipeline::review::{self, MAX_NAMED_REVIEWERS, Reviewer, Verdict};
use archon_pipeline::spec::Owed;
use archon_pipeline::{Refusal, Remedy, ShipRecord};
use archon_queue::RunReview;

use super::recover;
use crate::context::DaemonContext;
use crate::worktree;
use crate::worktree::shadow::Shadow;
use crate::worktree::stack::{self, is_commit_id};
pub(super) use carried::handoff_text as carried_handoff;

/// The IDs the role gate holds open for `run`'s newest stage at `head`.
pub(super) async fn open_role_blockers(
    ctx: &DaemonContext,
    run: &PipelineRun,
    head: &str,
) -> Result<Vec<String>, ArchonError> {
    assert!(!head.is_empty(), "the gate reads a head");
    let (stage, ledger) = {
        let store = ctx.store.lock().await;
        let stage = store.stage_runs(&run.id)?.pop();
        (stage, budget::load(&store, &run.item)?)
    };
    let stage = stage.ok_or_else(|| ArchonError::NotFound(format!("a stage of run {}", run.id)))?;
    let eval = budget::evaluate_at_head(ctx, run, &stage, &ledger, head).await?;
    assert!(
        eval.open_blockers.is_empty() || !eval.passed,
        "an open blocker never passes"
    );
    Ok(eval
        .open_blockers
        .keys()
        .map(|(_, id)| id.clone())
        .collect())
}
use coverage::{Base, Held, History, Verdicts};
pub(super) use handoff::FindingsFile;
use record::{RecordedIds, Report, same_run_blockers};
pub(super) use record::{attach as attach_rounds, prior_handoff};
pub(super) use restate::reviewer_unreadable;
pub(super) use rounds::{
    Capped, attempt_resumed, capped_at_completion, capped_on_failure,
    confirmation_reviewer_stopped, recount, review_fix_waiting, reviewer_settled,
};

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
    /// The reviewer ids Archon resolved other than as the lead named them.
    corrections: Vec<String>,
    inferred: InferredResolutions,
}

impl Found {
    fn submission(&self) -> Option<serde_json::Value> {
        assert!(!self.reads.is_empty(), "a verified review has evidence");
        assert!(
            !self.reviewers.is_empty(),
            "a verified review counts reviewers"
        );
        let agents: Vec<_> = self.reads.iter().map(|(agent, _)| agent).collect();
        (agents.len() <= MAX_NAMED_REVIEWERS)
            .then(|| serde_json::json!({"verdict": "pass", "reviewers": agents}))
    }
}

/// Finding ID to the reviewer whose passing read contained its committed fix.
pub(super) type InferredResolutions = BTreeMap<String, String>;

pub(super) struct Verified {
    pub review: RunReview,
    pub inferred: InferredResolutions,
}

/// The reviewers a review rests on, the verdicts they returned and how their
/// ids were resolved.
struct Chosen<'a> {
    picked: Vec<&'a Descendant>,
    verdicts: Vec<Read>,
    corrections: Vec<String>,
    settled_minimum: Option<u32>,
}

/// What Archon puts on the record: the review it found, or why not.
type Finding = Result<Found, Refusal>;

/// A reviewer's agent id and the verdict its task returned.
type Read = (String, Verdict);

/// Check a live reviewer's result without creating review evidence.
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
    let live = confirm::reviewers(lead, &beneath).any(|child| {
        child.agent == *agent && child.state == DescendantState::Live && child.task.is_some()
    });
    if !live {
        return Err(ArchonError::Forbidden(
            "only a live reviewer can submit its verdict".into(),
        ));
    }
    if crate::executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?
        .is_some_and(|s| s.explicit_reviews)
    {
        return reask::precheck(ctx, stage, sent).await;
    }
    if sent.structured.is_some_and(|data| !data.is_object()) {
        return Err(ArchonError::Invalid(
            "submit_verdict: `structured` must be an object, as `complete_task` takes it".into(),
        ));
    }
    if let Some(data) = sent.structured
        && review::pass_with_open_blockers(data)
    {
        return Err(ArchonError::Invalid(
            "Your verdict is pass and lists open blocking findings. Submit verdict fail with the \
            blocker IDs and details, or use blocking: false for genuine follow-ups. Call \
            `submit_verdict` again with the corrected verdict before `complete_task`."
                .into(),
        ));
    }
    let recorded = RecordedIds::of(&*ctx.store.lock().await, stage, &beneath)?;
    let open = open_before_reviewer(ctx, (stage, &beneath), agent, None);
    let outcome = StageOutcome::Completed {
        summary: sent.summary.to_owned(),
        structured: sent.structured.cloned(),
    };
    read_settling(ReviewResult::Task(outcome), (agent, &recorded), open)
        .await?
        .map(|_| Reply::Ok)
        .map_err(ArchonError::Invalid)
}

/// The verdicts of the reviewers earlier leads of a stage delegated to on its run's
/// branch, each beside the reviewer it names, in the same order.
#[derive(Debug, Default)]
struct Carried {
    reads: Vec<Read>,
    reviewers: Vec<Reviewer>,
    /// An earlier recorded fail could not be read, so nothing is carried.
    lost: bool,
}

/// What checking the verdicts against the branch came to.
enum Checked {
    /// The passes hold for the branch at this head, a review item's change
    /// read from this fork.
    Held(Held, String, Option<String>),
    Refused(String),
    /// Too few settled verdicts remain after dropping unusable passes.
    TooFewSettled(usize, u32),
    /// Every fail is answered and only whole-change coverage or a pass of the final
    /// head is missing: one more review of the whole change at the head settles it.
    Owed(String),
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
) -> Result<(StageOutcome, Option<Verified>), ArchonError> {
    assert_eq!(stage.run, run.id);
    let StageOutcome::Completed {
        summary,
        structured: Some(mut structured),
    } = outcome
    else {
        return Ok((outcome, None));
    };
    let shipped = if owed.ship_record {
        ShipRecord::read(Some(&structured))
            .ok()
            .map(|record| record.tree)
    } else {
        None
    };
    let count = owed.review.map_or(0, |duty| duty.reviewers);
    let (explicit, strategy) = {
        let store = ctx.store.lock().await;
        let explicit =
            super::issuing_spawn(&store, &stage.id)?.is_some_and(|spawn| spawn.explicit_reviews);
        let strategy = budget::stage_strategy(&store, stage)?;
        (explicit, strategy)
    };
    let named = review::claimed_reviewers(&structured);
    let adaptive = explicit
        && count > 0
        && structured.is_object()
        && archon_pipeline::ship::no_change_reason(Some(&structured)).is_none();
    let mut verified = None;
    if adaptive && strategy == archon_core::config::ReviewStrategy::Roles {
        verified = verify_role_review(ctx, run, stage, shipped, &mut structured).await?;
    } else if count > 0 && (adaptive || named.is_some()) {
        let ids = named.as_deref().unwrap_or_default();
        let source = recovery::source(ctx, stage, (!adaptive).then_some(ids)).await?;
        let source = source.as_ref().unwrap_or(stage);
        let selection = if adaptive {
            Selection::Settled
        } else {
            Selection::Named(ids)
        };
        let (found, delivery) =
            assess_review(ctx, run, source, count, selection, shipped, &mut structured).await?;
        if let adaptive_gate::Delivery::Ordinary(publication) = delivery {
            if adaptive {
                let agents = match &found {
                    Ok(found) => found.reviewers.iter().map(|r| r.agent.clone()).collect(),
                    Err(_) => ids.to_vec(),
                };
                structured["review"] = serde_json::json!({"verdict":"pass","reviewers":agents});
            }
            verified = record_verified(run, &mut structured, found, publication).await?;
        }
    } else {
        review::record_check(&mut structured, None);
    }
    Ok((
        StageOutcome::Completed {
            summary,
            structured: Some(structured),
        },
        verified,
    ))
}

async fn verify_role_review(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    shipped: Option<String>,
    record: &mut serde_json::Value,
) -> Result<Option<Verified>, ArchonError> {
    assert_eq!(stage.run, run.id);
    if record
        .get("review")
        .and_then(serde_json::Value::as_object)
        .is_none()
    {
        record["review"] = serde_json::json!({"verdict": "pass", "reviewers": []});
    }
    let beneath = match lead_descendants(ctx, lead_of(stage)?).await? {
        Ok(beneath) => beneath,
        Err(refusal) => {
            review::record_check(record, Some(Err(refusal)));
            return Ok(None);
        }
    };
    if confirm::reviewers(lead_of(stage)?, &beneath).any(|c| c.state == DescendantState::Live) {
        return Err(ArchonError::Unavailable(
            "role reviewers are still running".into(),
        ));
    }
    let ledger = budget::sync_role_ledger(ctx, run, stage, &beneath).await?;
    let head = super::restatement::corrections::head_of(&run.workspace).await?;
    if let Some(tree) = shipped.as_deref()
        && let Err(why) = coverage::holds_tree(&run.workspace, &head, tree)?
    {
        review::record_check(record, Some(Err(Refusal::new(why, Remedy::Rewrite))));
        return Ok(None);
    }
    let eval = budget::evaluate_at_head(ctx, run, stage, &ledger, &head).await?;
    if eval.passed {
        return record_role_pass(run, &ledger, &eval, head, record).await;
    }
    if (eval.exhausted || ledger.draft_delivered) && !eval.open_blockers.is_empty() {
        let cap = review::CapFindings {
            before_cap: false,
            blockers: budget::blocker_lines(&eval),
            follow_ups: budget::recommendation_lines(&eval),
            fix_round: false,
        };
        adaptive_gate::record_role_draft(record, ledger.reviewed_heads.len(), cap);
        return Ok(None);
    }
    let why = archon_pipeline::review::roles::refusal_reason(&eval, &ledger);
    review::record_check(record, Some(Err(Refusal::work(why))));
    Ok(None)
}

async fn record_role_pass(
    run: &PipelineRun,
    ledger: &archon_pipeline::review::roles::ReviewBudgetLedger,
    eval: &archon_pipeline::review::roles::RoleEvaluation,
    head: String,
    record: &mut serde_json::Value,
) -> Result<Option<Verified>, ArchonError> {
    let mut reviewers = Vec::new();
    for (role, status) in &eval.role_states {
        let archon_pipeline::review::roles::RoleStatus::Accepted { head, .. } = status else {
            unreachable!("a passing role evaluation has only accepted roles");
        };
        let rec = ledger
            .records
            .iter()
            .rev()
            .find(|rec| rec.role == Some(*role) && rec.head.as_ref() == Some(head))
            .expect("a passing role has a recorded verdict");
        reviewers.push(Reviewer {
            agent: rec.agent.clone(),
            model: rec.model.clone(),
        });
    }
    let agents: Vec<_> = reviewers.iter().map(|r| r.agent.clone()).collect();
    record["review"] = serde_json::json!({"verdict": "pass", "reviewers": agents});
    let rec_lines = budget::recommendation_lines(eval);
    let publication = (!rec_lines.is_empty()).then_some(review::CapFindings {
        before_cap: true,
        blockers: Vec::new(),
        follow_ups: rec_lines,
        fix_round: false,
    });
    let found = Found {
        reviewers,
        head,
        fork: None,
        implicit: Vec::new(),
        reads: Vec::new(),
        corrections: Vec::new(),
        inferred: BTreeMap::new(),
    };
    record_verified(run, record, Ok(found), publication).await
}

async fn assess_review(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    count: u32,
    selection: Selection<'_>,
    shipped: Option<String>,
    record: &mut serde_json::Value,
) -> Result<(Finding, adaptive_gate::Delivery), ArchonError> {
    let ordinary = adaptive_gate::Delivery::Ordinary(None);
    let beneath = match lead_descendants(ctx, lead_of(stage)?).await? {
        Ok(beneath) => beneath,
        Err(refusal) => return Ok((Err(refusal), ordinary)),
    };
    let explicit = matches!(selection, Selection::Settled);
    let mut found = reviewers_beneath(
        ctx,
        (run, stage),
        &beneath,
        selection,
        count,
        shipped.clone(),
    )
    .await?;
    let delivery = if explicit {
        adaptive_gate::record_delivery(
            ctx,
            run,
            stage,
            &beneath,
            shipped.as_deref(),
            &mut found,
            record,
        )
        .await?
    } else {
        ordinary
    };
    Ok((found, delivery))
}

async fn record_verified(
    run: &PipelineRun,
    record: &mut serde_json::Value,
    found: Finding,
    publication: Option<review::CapFindings>,
) -> Result<Option<Verified>, ArchonError> {
    let found = match found {
        Ok(found) => found,
        Err(why) => {
            review::record_check(record, Some(Err(why)));
            return Ok(None);
        }
    };
    let review = verified_review(run, &found.head).await?;
    review::record_check(record, Some(Ok(found.reviewers)));
    if let Some(findings) = publication {
        review::record_publication(record, findings);
    }
    review::record_reviewed_head(record, &found.head);
    if let Some(fork) = found.fork {
        review::record_reviewed_fork(record, &fork);
    }
    review::record_implicit(record, &found.implicit);
    if !found.reads.is_empty() {
        review::record_reads(record, &found.reads);
    }
    review::record_corrections(record, &found.corrections);
    Ok(Some(Verified {
        review,
        inferred: found.inferred,
    }))
}

/// The review a held pass verified: the branch `head` its passes were held to
/// and that commit's tree in `run`'s workspace.
async fn verified_review(run: &PipelineRun, head: &str) -> Result<RunReview, ArchonError> {
    assert!(is_commit_id(head), "a reviewed head is a full commit id");
    let (workspace, commit) = (run.workspace.clone(), head.to_ascii_lowercase());
    let tree = tokio::task::spawn_blocking(move || stack::tree_of(&workspace, &commit))
        .await
        .map_err(|e| ArchonError::io("reviewed tree task", std::io::Error::other(e)))??;
    assert!(is_commit_id(&tree), "git prints a full tree id");
    Ok(RunReview {
        head: head.to_ascii_lowercase(),
        tree: tree.to_ascii_lowercase(),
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
    selection: Selection<'_>,
    owed: u32,
    shipped: Option<String>,
) -> Result<Finding, ArchonError> {
    assert_eq!(
        stage.run, run.id,
        "reviewers belong to the run being verified"
    );
    assert!(owed > 0, "a review is owed before checking reviewers");
    let lead = lead_of(stage)?;
    let beneath = match lead_descendants(ctx, lead).await? {
        Ok(beneath) => beneath,
        Err(refusal) => return Ok(Err(refusal)),
    };
    reviewers_beneath(ctx, (run, stage), &beneath, selection, owed, shipped).await
}

async fn reviewers_beneath(
    ctx: &DaemonContext,
    (run, stage): (&PipelineRun, &StageRun),
    beneath: &[Descendant],
    selection: Selection<'_>,
    owed: u32,
    shipped: Option<String>,
) -> Result<Finding, ArchonError> {
    let lead = lead_of(stage)?;
    let carried = carried_reads(ctx, run, stage, lead).await?;
    if carried.reads.is_empty()
        && let Some(refusal) = unrun_review(ctx, run, stage, beneath, owed).await?
    {
        return Ok(Err(refusal));
    }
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
        (owed, &carried),
        chosen,
        shipped,
    )
    .await?;
    if found.is_ok()
        && let Some(note) = fresh::pending(&*ctx.store.lock().await, stage)?
    {
        return Ok(Err(Refusal::work(note)));
    }
    let Some(refusal) = correction else {
        return Ok(found);
    };
    Ok(Err(review_rewrite(found, refusal)))
}

fn review_rewrite(found: Finding, original: Refusal) -> Refusal {
    let Ok(found) = found else {
        return original;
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
    let checked = check_chosen(
        ctx,
        (run, stage, recorded),
        beneath,
        &mut chosen,
        (owed, carried),
    );
    let checked = checked.await?;
    let (chosen, checked) = recover_whole_pass(
        ctx,
        (run, stage, recorded),
        beneath,
        (owed, carried),
        (chosen, checked),
    )
    .await?;
    let checked = beside_tree(&run.workspace, checked, shipped).await?;
    conclude(ctx, (lead_of(stage)?, beneath), carried, chosen, checked).await
}

pub(super) async fn missing_review_precheck(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    owed: u32,
) -> Result<Option<Refusal>, ArchonError> {
    let lead = lead_of(stage)?;
    let beneath = match lead_descendants(ctx, lead).await? {
        Ok(beneath) => beneath,
        Err(refusal) => return Ok(Some(refusal)),
    };
    unrun_review(ctx, run, stage, &beneath, owed).await
}

fn lead_of(stage: &StageRun) -> Result<&AetherAgentId, ArchonError> {
    stage.aether_agent.as_ref().ok_or_else(|| {
        ArchonError::Protocol(format!("review-holding stage {} has no lead", stage.id))
    })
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
    if confirm::reviewers(lead, beneath).next().is_some() {
        return Ok(None);
    }
    let tally = rounds::attempt_children(ctx, &stage.id).await?;
    if !tally.reports.is_empty() || tally.children.iter().any(|(_, head)| head.is_some()) {
        return Ok(None);
    }
    let why = missing_review(ctx, run, owed).await?;
    Ok(Some(Refusal::new(why, Remedy::MissingReview)))
}

/// A usable review already occupies this head's standard reviewer slot.
pub(crate) async fn standard_review_already_read(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    beneath: &[Descendant],
) -> Result<Option<String>, ArchonError> {
    assert!(!stage.state.is_terminal());
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    let completed: Vec<_> = confirm::reviewers(lead, beneath)
        .filter(|child| child.state == DescendantState::Completed && child.task.is_some())
        .collect();
    if completed.is_empty() {
        return Ok(None);
    }
    let store = ctx.store.lock().await;
    let run = store.run(&stage.run)?;
    let recorded = RecordedIds::of(&store, stage, beneath)?;
    drop(store);
    let Ok(reads) = earlier_verdicts(ctx, &completed, (stage, beneath, &recorded)).await? else {
        return Ok(None);
    };
    if reads.is_empty() {
        return Ok(None);
    }
    let head = super::restatement::corrections::head_of(&run.workspace).await?;
    let at_head = |verdict: &Verdict| rounds::same_commit(&head, &verdict.head);
    if let Some((agent, _)) = reads
        .iter()
        .find(|(_, verdict)| !verdict.pass && at_head(verdict))
    {
        return Ok(Some(format!(
            "reviewer {agent} already failed this head. Commit fixes for its open findings before delegating one successor"
        )));
    }
    if !reads
        .iter()
        .any(|(_, verdict)| verdict.pass && at_head(verdict))
    {
        return Ok(None);
    }
    let names: Vec<_> = reads.into_iter().map(|(agent, _)| agent).collect();
    let checked = reviewers(ctx, &run, stage, Selection::Named(&names), 1, None).await?;
    Ok(checked.ok().and_then(|found| {
        found.submission().map(|record| format!(
            "this head already has its standard review. Set `structured.review` to `{record}`, call `submit_verdict`, then complete the task with the accepted record"
        ))
    }))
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
    if !matches!(&checked, Checked::Refused(_) | Checked::Owed(_)) {
        return Ok((chosen, checked));
    }
    let omitted: Vec<_> = confirm::reviewers(lead, beneath)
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
        &mut chosen,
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
        ..
    } = chosen;
    assert_eq!(picked.len(), verdicts.len(), "one verdict per reviewer");
    Ok(match checked {
        Checked::Held(held, head, fork) => {
            assert!(is_commit_id(&head), "the passes are held to a commit");
            let found = found(ctx, (&picked, carried), (held, head), verdicts, corrections).await?;
            Ok(Found { fork, ..found })
        }
        Checked::Refused(why) if !corrections.is_empty() => Err(Refusal::work(format!(
            "{why} ({})",
            lead_children(beneath, lead)
        ))),
        Checked::Refused(why) => Err(Refusal::work(why)),
        Checked::TooFewSettled(count, owed) => Err(too_few_settled(count, owed, beneath, lead)),
        Checked::Owed(why) => Err(Refusal::new(why, Remedy::FinalReview)),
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
    chosen: &mut Chosen<'_>,
    (owed, carried): (u32, &Carried),
) -> Result<Checked, ArchonError> {
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("a checked stage has its agent");
    assert_eq!(
        chosen.picked.len(),
        chosen.verdicts.len(),
        "one verdict per reviewer picked"
    );
    let left_out = match left_out_fails(ctx, (stage, recorded), beneath, &chosen.picked).await? {
        Ok(left_out) => left_out,
        Err(why) => return Ok(Checked::Refused(why)),
    };
    let adaptive = super::issuing_spawn(&*ctx.store.lock().await, &stage.id)?
        .is_some_and(|spawn| spawn.explicit_reviews);
    // A run whose own whole reviews read the final head judges it afresh.
    if !carried.reads.is_empty() && chosen.picked.len() >= owed as usize {
        let alone = holding(ctx, run, chosen, (&left_out, None, &[]), (owed, adaptive)).await?;
        if matches!(&alone, Checked::Held(held, ..) if held.whole_at_head >= owed as usize)
            || matches!(alone, Checked::TooFewSettled(..))
        {
            return Ok(alone);
        }
    }
    let checked = holding(
        ctx,
        run,
        chosen,
        (&left_out, None, &carried.reads),
        (owed, adaptive),
    )
    .await?;
    let Checked::Unanchored(stray) = checked else {
        return Ok(checked);
    };
    let earlier = match earlier_reads(ctx, (stage, recorded), lead, beneath, &chosen.picked).await?
    {
        Ok(earlier) => earlier,
        Err(why) => return Ok(Checked::Refused(format!("{stray}: {why}"))),
    };
    holding(
        ctx,
        run,
        chosen,
        (&left_out, Some(earlier), &carried.reads),
        (owed, adaptive),
    )
    .await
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
    if let Some(lost) = lost_fail(ctx, &stages, &carried.reads, &not_reviewers).await? {
        tracing::warn!(stage = %stage.id, reviewer = %lost, "an earlier run's recorded fail is no longer readable, so nothing is carried");
        return Ok(Carried {
            lost: true,
            ..Carried::default()
        });
    }
    if !carried.reads.is_empty() {
        tracing::info!(stage = %stage.id, reads = carried.reads.len(), "carrying earlier runs' reviews");
    }
    Ok(carried)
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
    let records = CarriedRecords {
        first_read: carried.reads.len(),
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
        let read = Box::pin(carried_read(ctx, run, child, &records, &carried.reads)).await?;
        let verdict = match read {
            Ok(verdict) => verdict,
            Err(why) => {
                tracing::warn!(agent = %child.agent, %why, "an earlier run's review is not carried");
                continue;
            }
        };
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
    first_read: usize,
    led: Vec<&'a StageRun>,
    attempts: Vec<RecordedIds>,
    in_order: bool,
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
    let CarriedRecords {
        led,
        attempts,
        in_order,
        first_read,
    } = records;
    assert_eq!(led.len(), attempts.len(), "one record per attempt led");
    assert!(
        before
            .iter()
            .all(|(agent, _)| agent != child.agent.as_str()),
        "a carried reviewer is read once"
    );
    let mut outcome = match result_of(ctx, child).await? {
        Ok(outcome) => outcome,
        Err(why) => return Ok(Err(why)),
    };
    let unread = RecordedIds::default();
    let recorded = RecordedIds::reading(attempts, child.agent.as_str());
    let source = recorded.and_then(|this| {
        led.iter()
            .zip(attempts)
            .find_map(|(stage, ids)| std::ptr::eq(this, ids).then_some(*stage))
    });
    let classified = if let Some(stage) = source {
        let tally = rounds::load_from(&*ctx.store.lock().await, &stage.id)?;
        let prior = tally
            .reports
            .iter()
            .take_while(|r| r.agent != child.agent.as_str());
        outcome.after_heads(
            prior
                .filter(|r| r.pass.is_some() && r.coverage_error.is_none())
                .filter_map(|r| r.head.as_deref()),
        )
    } else {
        outcome.after_reads(&before[*first_read..])
    };
    if let Err(why) = classified {
        return Ok(Err(why));
    }
    let read_in = source.filter(|_| *in_order);
    let open = async {
        Ok(match read_in {
            Some(stage) => open_ids(ctx, (run, stage), Vec::new(), before).await,
            None => BTreeSet::new(),
        })
    };
    read_settling(outcome, (&child.agent, recorded.unwrap_or(&unread)), open).await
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

/// A reviewer whose fail an earlier attempt in `stages` recorded but whose verdict is not
/// among the `carried` reads: carrying the rest would let that fail go unanswered. A fail
/// of a child Aether still lists in another role, `not_reviewers`, was never a review.
async fn lost_fail(
    ctx: &DaemonContext,
    stages: &[StageRun],
    carried: &[Read],
    not_reviewers: &[String],
) -> Result<Option<String>, ArchonError> {
    assert!(
        not_reviewers
            .iter()
            .all(|a| carried.iter().all(|(c, _)| c != a)),
        "a child is carried as a reviewer or listed in another role, not both"
    );
    for earlier in stages {
        let tallied = rounds::attempt_children(ctx, &earlier.id).await?;
        let mut failed = tallied
            .children
            .into_iter()
            .filter(|(_, head)| head.is_some());
        let unread = |agent: &String| {
            carried.iter().all(|(a, _)| a != agent) && !not_reviewers.contains(agent)
        };
        if let Some((agent, _)) = failed.find(|(agent, _)| unread(agent)) {
            assert!(!agent.is_empty(), "a recorded fail names its reviewer");
            return Ok(Some(agent));
        }
    }
    Ok(None)
}

/// The attempts of `stage` in the item's earlier runs on `run`'s branch and in its worktree
/// whose lead is not `lead`. A review item's frozen head carries none.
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
    assert!(
        stages.iter().all(|s| s.run != run.id),
        "the stage's own run is not carried"
    );
    if stage.attempt > 1 {
        let prior = store.stage_runs(&run.id)?.into_iter().find(|previous| {
            previous.stage_id == stage.stage_id
                && previous.fan_index == stage.fan_index
                && previous.attempt.checked_add(1) == Some(stage.attempt)
                && previous.aether_agent.as_ref().is_some_and(|a| a != lead)
                && review::cap_draft(previous).is_some()
        });
        stages.extend(prior);
    }
    Ok(stages)
}

/// The fails of `stage`'s attempt by its reviewers other than the `picked` ones, or why one
/// cannot be read: each stands as a named fail does.
async fn left_out_fails(
    ctx: &DaemonContext,
    (stage, recorded): (&StageRun, &RecordedIds),
    beneath: &[Descendant],
    picked: &[&Descendant],
) -> Result<Result<Vec<Read>, String>, ArchonError> {
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("a checked stage has its agent");
    assert!(!picked.is_empty(), "a review names its reviewers");
    let mut tallied = rounds::attempt_children(ctx, &stage.id).await?;
    let mut reads = Vec::with_capacity(tallied.children.len());
    for (agent, tallied_head) in tallied.children {
        if picked.iter().any(|p| p.agent.as_str() == agent) {
            continue;
        }
        let listed = beneath
            .iter()
            .find(|d| d.parent == *lead && d.agent.as_str() == agent && d.task.is_some());
        let Some(child) = listed else {
            // Aether no longer lists it: any fail the tally kept still stands.
            match tallied_head {
                Some(head) => {
                    let saved = tallied.reports.remove(&agent);
                    reads.push((agent, tallied_fail(head, saved)));
                }
                None if !tallied.every_fail_kept => {
                    return Ok(Err(forgotten_unkept(&agent)));
                }
                None => {}
            }
            continue;
        };
        // A fail Aether could not show may be the one that stands, voided or not.
        let outcome = match raw_result_of(ctx, child).await? {
            Ok(outcome) => outcome,
            Err(_) if voided(ctx, child).await? => {
                if let Some(head) = tallied_head {
                    let saved = tallied.reports.remove(&agent);
                    reads.push((agent, tallied_fail(head, saved)));
                }
                continue;
            }
            Err(why) => {
                return Ok(Err(format!(
                    "reviewer {agent} of this attempt, which the record leaves out, {why}"
                )));
            }
        };
        // Read for its fail alone, which no settled blocker changes.
        match verdict_in(&outcome, &child.agent, recorded, &BTreeSet::new()) {
            Ok(verdict) if !verdict.pass => reads.push((agent, verdict)),
            Ok(_) => {}
            Err(why) => tracing::debug!(%agent, %why, "a child with no verdict reviewed nothing"),
        }
    }
    assert!(
        reads.iter().all(|(_, read)| !read.pass),
        "only fails are left out"
    );
    Ok(Ok(reads))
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

/// The fail of `head` the attempt's tally read, for a reviewer Aether no
/// longer lists: read as a whole-change fail.
fn tallied_fail(head: String, report: Option<record::Report>) -> Verdict {
    assert!(!head.is_empty(), "a counted fail names its head");
    assert!(report.as_ref().is_none_or(|r| r.pass == Some(false)));
    let (listed_findings, resolved_findings, coverage_error, trivial_commits) =
        report.map_or_else(Default::default, |r| {
            (
                r.findings,
                r.resolved_findings,
                r.coverage_error,
                r.trivial_commits,
            )
        });
    Verdict {
        coverage_error,
        pass: false,
        head,
        base: None,
        findings: None,
        blocking: None,
        blocking_findings: Vec::new(),
        listed_findings,
        resolved_findings,
        trivial_commits,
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
        inferred: held.inferred,
        reads,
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
            settled_minimum: None,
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
        settled_minimum: None,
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
    if confirm::reviewers(lead, beneath).any(|child| child.state == DescendantState::Live) {
        return Ok(Err(Refusal::work(
            "wait for all delegated reviewers before recording the review",
        )));
    }
    let earlier = rounds::load_from(&*ctx.store.lock().await, &stage.id)?
        .earlier
        .unwrap_or_default();
    let completed: Vec<_> = confirm::reviewers(lead, beneath)
        .filter(|child| child.state == DescendantState::Completed && child.task.is_some())
        .filter(|c| !earlier.iter().any(|id| id == c.agent.as_str()))
        .collect();
    let reads = earlier_verdicts(ctx, &completed, (stage, beneath, recorded)).await?;
    let reads = match reads {
        Ok(reads) => reads,
        Err(why) => return Ok(Err(Refusal::work(why))),
    };
    if reads.len() <= 1 && reads.len() < owed as usize {
        return Ok(Err(too_few_settled(reads.len(), owed, beneath, lead)));
    }
    let picked: Vec<_> = completed
        .into_iter()
        .filter(|child| reads.iter().any(|(agent, _)| agent == child.agent.as_str()))
        .collect();
    assert_eq!(picked.len(), reads.len());
    Ok(Ok(Chosen {
        picked,
        settled_minimum: (reads.len() > 1).then_some(owed),
        verdicts: reads,
        corrections: Vec::new(),
    }))
}

fn too_few_settled(
    count: usize,
    owed: u32,
    beneath: &[Descendant],
    lead: &AetherAgentId,
) -> Refusal {
    Refusal::work(format!(
        "only {count} completed reviewer(s) returned a readable verdict and this item's review level needs {owed}. {}",
        lead_children(beneath, lead)
    ))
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
    let children: Vec<&Descendant> = beneath.iter().filter(|d| d.parent == *lead).collect();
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
    let done: Vec<&Descendant> = confirm::reviewers(lead, beneath)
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
    let mut verdicts = Vec::with_capacity(picked.len());
    for child in picked {
        let read = match result_of(ctx, child).await? {
            Ok(outcome) => {
                let open = open_before_reviewer(ctx, (stage, beneath), &child.agent, None);
                read_settling(outcome, (&child.agent, recorded), open).await?
            }
            Err(why) => Err(why),
        };
        match read {
            Ok(verdict) => verdicts.push((child.agent.to_string(), verdict)),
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
    let mut verdicts = Vec::with_capacity(earlier.len());
    for child in earlier {
        // A fail Aether could not show may be the one that stands.
        let mut outcome = match raw_result_of(ctx, child).await? {
            Ok(outcome) => outcome,
            Err(_) if voided(ctx, child).await? => {
                tracing::debug!(agent = %child.agent, "a voided review anchors nothing");
                continue;
            }
            Err(why) => return Ok(Err(format!("earlier reviewer {} {why}", child.agent))),
        };
        outcome
            .after_reads(&verdicts)
            .map_err(ArchonError::Protocol)?;
        let open = open_before_reviewer(ctx, (stage, beneath), &child.agent, None);
        match read_settling(outcome, (&child.agent, recorded), open).await? {
            Ok(verdict) if verdict.pass && voided(ctx, child).await? => {
                tracing::debug!(agent = %child.agent, "a voided pass anchors nothing")
            }
            Ok(verdict) => verdicts.push((child.agent.to_string(), verdict)),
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

/// Whether another of the run's stage `runs` names `stage`'s agent.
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
    runs.iter()
        .any(|s| s.id != stage.id && s.aether_agent.as_ref() == Some(lead))
}

/// The lead's direct children, other than the `picked` ones, that completed
/// a task, or why none is read: one still running may yet fail the head.
fn earlier_reviewers<'a>(
    lead: &AetherAgentId,
    beneath: &'a [Descendant],
    picked: &[&Descendant],
) -> Result<Vec<&'a Descendant>, String> {
    assert!(!picked.is_empty(), "earlier reviewers anchor named ones");
    let children = || beneath.iter().filter(|d| d.parent == *lead);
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
    let earlier: Vec<&Descendant> = confirm::reviewers(lead, beneath)
        .filter(|d| d.state == DescendantState::Completed && d.task.is_some())
        .filter(|d| picked.iter().all(|p| p.agent != d.agent))
        .collect();
    assert!(
        earlier.iter().all(|d| d.agent != *lead),
        "a lead is not its own reviewer"
    );
    Ok(earlier)
}

/// A settled reviewer's result as the gate reads it. One whose review is ineligible (run
/// above the policy effort cap, or cancelled by policy) reads as an infrastructure failure.
async fn review_outcome(
    ctx: &DaemonContext,
    reviewer: &Descendant,
    task: &AetherTaskId,
    roles: Option<&dyn RoleResultReader>,
) -> Result<Option<StageOutcome>, ArchonError> {
    assert_eq!(
        reviewer.task.as_ref(),
        Some(task),
        "the reviewer's own task"
    );
    if let Some(error) = ineligible(ctx, reviewer).await? {
        assert!(!error.is_empty(), "an ineligible review says why");
        return Ok(Some(StageOutcome::Failed { error, infra: true }));
    }
    raw_review_outcome(ctx, reviewer, task, roles).await
}

/// A settled reviewer's result whatever its eligibility, for the role ledger, which
/// voids all but the blocker evidence an ineligible reviewer gives.
async fn raw_review_outcome(
    ctx: &DaemonContext,
    reviewer: &Descendant,
    task: &AetherTaskId,
    roles: Option<&dyn RoleResultReader>,
) -> Result<Option<StageOutcome>, ArchonError> {
    assert_eq!(
        reviewer.task.as_ref(),
        Some(task),
        "the reviewer's own task"
    );
    ctx.backend
        .review_outcome(&reviewer.agent, task, roles)
        .await
}

/// Why Archon's policy voids `reviewer`'s review, read only after its effort was held
/// to the cap: a reconnect may settle a stage before the watchdog sees the reviewer.
async fn ineligible(
    ctx: &DaemonContext,
    reviewer: &Descendant,
) -> Result<Option<String>, ArchonError> {
    crate::pump::mark_unclamped_over_cap(ctx, reviewer).await?;
    crate::pump::ineligible_review(&*ctx.store.lock().await, &reviewer.agent)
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
                "{name} was not delegated as a reviewer"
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
enum ReviewResult {
    Task(StageOutcome),
    VerifiedRound(StageOutcome, Verdict, bool),
    Fresh(StageOutcome, String),
}

impl ReviewResult {
    /// Parallel readers of the first head share its whole-change review policy.
    fn after_reads(&mut self, prior: &[Read]) -> Result<(), String> {
        let heads = prior
            .iter()
            .filter(|(_, r)| r.coverage_error.is_none())
            .map(|(_, r)| r.head.as_str());
        self.after_heads(heads)
    }

    fn after_heads<'a>(&mut self, mut heads: impl Iterator<Item = &'a str>) -> Result<(), String> {
        if let Self::VerifiedRound(
            StageOutcome::Completed {
                summary,
                structured,
            },
            verdict,
            true,
        ) = self
            && heads.any(|head| !rounds::same_commit(head, &verdict.head))
        {
            *verdict = Verdict::explicit_round(summary, structured.as_ref(), true)?;
        }
        Ok(())
    }

    fn raw(&self) -> &StageOutcome {
        match self {
            Self::Task(raw) | Self::VerifiedRound(raw, _, _) | Self::Fresh(raw, _) => raw,
        }
    }
}

/// Whether Archon's policy voided `reviewer`'s review, so it counts for nothing.
async fn voided(ctx: &DaemonContext, reviewer: &Descendant) -> Result<bool, ArchonError> {
    Ok(ineligible(ctx, reviewer).await?.is_some())
}

/// A reviewer's result as the gate reads it: an ineligible review is void, whatever it says.
async fn result_of(
    ctx: &DaemonContext,
    reviewer: &Descendant,
) -> Result<Result<ReviewResult, String>, ArchonError> {
    if let Some(why) = ineligible(ctx, reviewer).await? {
        assert!(!why.is_empty(), "an ineligible review says why");
        return Ok(Err(why));
    }
    raw_result_of(ctx, reviewer).await
}

/// A reviewer's result whatever its eligibility: only a fail may be read from an
/// ineligible one, since a blocker stands whoever reported it.
async fn raw_result_of(
    ctx: &DaemonContext,
    reviewer: &Descendant,
) -> Result<Result<ReviewResult, String>, ArchonError> {
    let task = reviewer.task.as_ref().expect("picked with a task");
    let explicit = if reviewer.role.eq_ignore_ascii_case(REVIEWER_ROLE) {
        let store = ctx.store.lock().await;
        let stage = store.stage_run_by_agent(&reviewer.parent)?;
        if let Some(stage) = stage {
            crate::executor::issuing_spawn(&store, &stage.id)?
                .is_some_and(|s| s.explicit_reviews)
                .then_some(stage)
        } else {
            None
        }
    } else {
        None
    };
    let result = if let Some(stage) = explicit {
        adaptive::result(ctx, &stage, reviewer).await
    } else {
        ctx.backend
            .task_outcome(task)
            .await
            .map(|raw| raw.map(ReviewResult::Task))
    };
    match result {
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
    outcome: &ReviewResult,
    reviewer: &AetherAgentId,
    recorded: &RecordedIds,
    open: &BTreeSet<String>,
) -> Result<Verdict, String> {
    match outcome {
        ReviewResult::VerifiedRound(_, verdict, _) => return Ok(verdict.clone()),
        ReviewResult::Fresh(_, why) => return Err(why.clone()),
        _ => {}
    }
    match outcome.raw() {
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
    outcome: ReviewResult,
    (reviewer, recorded): (&AetherAgentId, &RecordedIds),
    open: impl Future<Output = Result<BTreeSet<String>, ArchonError>>,
) -> Result<Result<Verdict, String>, ArchonError> {
    let unsettled = verdict_in(&outcome, reviewer, recorded, &BTreeSet::new());
    let could = matches!(
        outcome.raw(),
        StageOutcome::Completed { structured: Some(data), .. } if review::could_settle(data)
    );
    if matches!(outcome, ReviewResult::VerifiedRound(..)) || unsettled.is_ok() || !could {
        return Ok(unsettled);
    }
    Ok(verdict_in(
        &outcome,
        reviewer,
        recorded,
        &Box::pin(open).await?,
    ))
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
    Ok(Box::pin(open_ids(ctx, (&run, stage), attempt, &carried.reads)).await)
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
    carried: &[Read],
) -> BTreeSet<String> {
    assert!(
        attempt.is_empty() || stage.run == run.id,
        "only the live run's attempt has reads of its own"
    );
    let union = async {
        let handed_on = same_run_blockers(&*ctx.store.lock().await, stage)?;
        if !holds_fail_commits(run, attempt.iter().chain(carried))? {
            return Ok(Err("a failed read names a commit not held".to_owned()));
        }
        let open = open_list(ctx, run, attempt, carried.to_vec()).await?;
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
async fn holding(
    ctx: &DaemonContext,
    run: &PipelineRun,
    chosen: &mut Chosen<'_>,
    (left_out, earlier, carried): (&[Read], Option<Vec<Read>>, &[Read]),
    (owed, adaptive): (u32, bool),
) -> Result<Checked, ArchonError> {
    assert!(!chosen.verdicts.is_empty(), "a named reviewer was read");
    assert!(
        carried
            .iter()
            .all(|(agent, _)| chosen.verdicts.iter().all(|(named, _)| named != agent)),
        "a carried reviewer is another lead's, never named"
    );
    let resolved = match resolved_base(ctx, run).await? {
        Ok(resolved) => resolved,
        Err(why) => return Ok(Checked::Refused(why)),
    };
    // A review item reads a frozen pull request whole: `earlier_leads` carries it nothing.
    assert!(
        resolved.reviewed_pr.is_none() || carried.is_empty(),
        "a review item carries nothing"
    );
    let (carried, left_out) = (carried.to_vec(), left_out.to_vec());
    let mut verdicts = chosen.verdicts.clone();
    let settled_minimum = chosen.settled_minimum.take();
    let workspace = run.workspace.clone();
    let checked = tokio::task::spawn_blocking(move || {
        let expect = Expected {
            owed,
            adaptive,
            settled_minimum,
        };
        let checked = on_branch(
            &workspace,
            &resolved,
            &mut verdicts,
            (&left_out, earlier.as_deref(), &carried),
            expect,
        )?;
        Ok::<_, ArchonError>((checked, verdicts))
    })
    .await
    .map_err(|e| ArchonError::io("reviewed commits task", std::io::Error::other(e)))??;
    let (checked, verdicts) = checked;
    if verdicts.len() < chosen.verdicts.len() {
        chosen.picked.retain(|child| {
            verdicts
                .iter()
                .any(|(agent, _)| child.agent.as_str() == agent)
        });
        assert_eq!(chosen.picked.len(), verdicts.len());
        chosen.verdicts = verdicts;
    }
    Ok(checked)
}

/// The blocking findings open for `stage`'s lead after its attempt's `reports`, judged
/// by the gate's own rule beside the reads carried from earlier runs; `Err` says why not.
async fn note_blockers(
    ctx: &DaemonContext,
    stage: &StageRun,
    reports: &[record::Report],
) -> Result<Result<Vec<coverage::OpenBlocker>, String>, ArchonError> {
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("a reviewed stage has its lead");
    assert!(!reports.is_empty(), "a note follows a read verdict");
    let run = ctx.store.lock().await.run(&stage.run)?;
    let carried = carried_reads(ctx, &run, stage, lead).await?.reads;
    let attempt: Vec<Read> = reports
        .iter()
        .filter_map(|r| Some((r.agent.clone(), r.verdict()?)))
        .collect();
    open_list(ctx, &run, attempt, carried).await
}

/// The gate's open blockers over `attempt` and `carried` reads of `run`; it reads no
/// reviewer result, so reading one may ask it. `Err` says why they cannot be told.
async fn open_list(
    ctx: &DaemonContext,
    run: &PipelineRun,
    attempt: Vec<Read>,
    carried: Vec<Read>,
) -> Result<Result<Vec<coverage::OpenBlocker>, String>, ArchonError> {
    let resolved = match resolved_base(ctx, run).await? {
        Ok(resolved) => resolved,
        Err(why) => return Ok(Err(why)),
    };
    let workspace = run.workspace.clone();
    let open = tokio::task::spawn_blocking(move || {
        let base = resolved.range();
        coverage::note_blockers(&mut History::new(&workspace), base, &attempt, &carried)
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
    fn range(&self) -> Base<'_> {
        Base {
            branch: &self.branch,
            onto_head: self.onto_head.as_deref(),
            merged_from: self.merged_from.as_deref(),
        }
    }
}

/// The base `run`'s review reads from, or why a reviewed pull request's fork is not trusted.
async fn resolved_base(
    ctx: &DaemonContext,
    run: &PipelineRun,
) -> Result<Result<Resolved, String>, ArchonError> {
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
        Err(why) => return Ok(Err(why)),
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
    let resolved = resolved_base(ctx, run).await?;
    let workspace = run.workspace.clone();
    let step = tokio::task::spawn_blocking(move || -> Result<_, ArchonError> {
        let Some(head) = worktree::commit_id(&workspace, "HEAD")? else {
            return Ok("Commit the change before delegating its review".to_owned());
        };
        let resolved = resolved.map_err(ArchonError::Invalid)?;
        let forks = coverage::fork_points(&workspace, resolved.range(), &head)?;
        Ok(whole_review_step(
            &head,
            &forks,
            &format!("{owed} whole-change review(s)"),
        ))
    })
    .await
    .map_err(|e| ArchonError::io("missing review scope", std::io::Error::other(e)))??;
    Ok(format!(
        "no review ran and this item's review level needs {owed}. {step}"
    ))
}

fn whole_review_step(head: &str, forks: &[String], needed: &str) -> String {
    assert!(is_commit_id(head));
    assert!(!needed.is_empty());
    let scope = forks.last().map_or_else(
        || format!("the entire change at `{head}`"),
        |fork| format!("the whole diff `git diff {fork} {head}`"),
    );
    format!(
        "For {needed}, call `mcp__aether__delegate` (role `reviewer`, `wait: false`) with \
        {scope}. Call `wait_for` with the task IDs. If the review holds, copy the agent IDs \
        to `structured.review.reviewers` and call `submit_verdict`"
    )
}

/// What [`on_branch`] holds the placed verdicts to.
struct Expected {
    adaptive: bool,
    owed: u32,
    settled_minimum: Option<u32>,
}

/// The verdicts `read`, placed on the branch in `workspace` and judged there.
fn on_branch(
    workspace: &std::path::Path,
    resolved: &Resolved,
    verdicts: &mut Vec<Read>,
    (left_out, earlier, carried): (&[Read], Option<&[Read]>, &[Read]),
    expect: Expected,
) -> Result<Checked, ArchonError> {
    assert!(!verdicts.is_empty(), "a named reviewer was read");
    assert!(expect.owed >= 1, "only an owed review is checked");
    let mut history = History::new(workspace);
    history.adaptive = expect.adaptive;
    let head = worktree::commit_id(workspace, "HEAD")?;
    let mut forks = None;
    let mut passes = BTreeMap::new();
    if let Some(minimum) = expect.settled_minimum {
        if let Some(head) = &head {
            let starts = coverage::fork_points(workspace, resolved.range(), head)?;
            passes = coverage::place_settled_passes(&mut history, (head, &starts), verdicts)?;
            forks = Some(starts);
        }
        if verdicts.len() < minimum as usize {
            return Ok(Checked::TooFewSettled(verdicts.len(), minimum));
        }
    }
    if resolved.fork.is_some()
        && let Some(why) = unbased_pass(verdicts, earlier)
    {
        return Ok(Checked::Refused(why));
    }
    let Some(head) = head else {
        return Ok(Checked::Refused(
            "the run's workspace has no commit to review".into(),
        ));
    };
    let forks = match forks {
        Some(starts) => starts,
        None => coverage::fork_points(workspace, resolved.range(), &head)?,
    };
    let read = Verdicts {
        named: verdicts,
        earlier: earlier.unwrap_or_default(),
        left_out,
        carried,
    };
    let placed = match coverage::place_at(&mut history, (&head, &forks), read, passes)? {
        Ok(placed) => placed,
        Err(why) => return Ok(Checked::Refused(why)),
    };
    if let Some(why) = moved_off(resolved.reviewed_pr.as_ref(), &head) {
        return Ok(Checked::Refused(why));
    }
    if earlier.is_none()
        && let Some(stray) = coverage::unanchored_named(&mut history, &placed)?
    {
        return Ok(Checked::Unanchored(stray));
    }
    judge_coverage(&mut history, (head, &forks), &placed, resolved, expect.owed)
}

fn judge_coverage(
    history: &mut History<'_>,
    (head, forks): (String, &[String]),
    placed: &[coverage::Placed],
    resolved: &Resolved,
    owed: u32,
) -> Result<Checked, ArchonError> {
    assert!(is_commit_id(&head));
    assert!(owed > 0);
    let why = match coverage::counted(history, placed, &head, owed)? {
        Ok(held) => return Ok(Checked::Held(held, head, resolved.fork.clone())),
        Err(why) => why,
    };
    if coverage::one_read_settles(history, placed, &head, owed)? {
        let step = final_review_step(&head, forks, placed);
        return Ok(Checked::Owed(format!("{why}. {step}")));
    }
    let step = if why.contains("read only from") || why.contains("reviewers read the whole change")
    {
        whole_review_step(&head, forks, "each missing whole-change read")
    } else if why.contains("0 of the reviewers named passed the branch head") {
        format!(
            "Call `mcp__aether__delegate` (role `reviewer`, `wait: false`) for one review of \
            `{head}`, whole or from the last reviewed head. Call `wait_for` and include its \
            result before calling `submit_verdict`"
        )
    } else {
        String::new()
    };
    Ok(Checked::Refused(match step.is_empty() {
        true => why,
        false => format!("{why}. {step}"),
    }))
}

/// What settles a review that owes one more read: exactly one reviewer of the whole
/// change from the merge base at `head`, named beside the reviewers `placed` names.
fn final_review_step(head: &str, forks: &[String], placed: &[coverage::Placed]) -> String {
    assert!(is_commit_id(head), "the final read is of a commit");
    let named: Vec<&str> = placed
        .iter()
        .filter(|read| read.named)
        .map(|read| read.agent.as_str())
        .collect();
    assert!(!named.is_empty(), "a checked record names a reviewer");
    let scope = forks.last().map_or_else(
        || format!("the entire change at `{head}`"),
        |fork| format!("the whole diff `git diff {fork} {head}` from the merge base"),
    );
    format!(
        "Every fail on record is answered, so one review settles this. Call \
        `mcp__aether__delegate` (role `reviewer`, `wait: false`) for exactly one reviewer of \
        {scope}, judging the fixes since the last reviewed head first. Call `wait_for`, list \
        it among the reviewers beside {}, then call `submit_verdict`. Tell it a review \
        with only follow-ups (`\"blocking\": false`) passes: its fail stands like any other",
        named.join(", ")
    )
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
        Checked::Refused(_) | Checked::Owed(_) => None,
        Checked::TooFewSettled(..) => return Ok(checked),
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
        (Checked::Refused(why), Err(_)) => Checked::Refused(format!(
            "the ship record names another tree than the branch head's, and {why}"
        )),
        (Checked::Owed(why), Err(_)) => Checked::Owed(format!(
            "the ship record names another tree than the branch head's, and {why}"
        )),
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
    let stacked = super::onto::reviewed_dependency(&store, &item)?;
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
) -> Result<Result<String, String>, ArchonError> {
    assert!(
        reviewed.review_only,
        "only a review item reviews a pull request whole"
    );
    assert!(is_commit_id(&reviewed.head_sha), "frozen at enqueue");
    let url = reviewed.pr.url();
    let shown = super::gh::base_commit(&ctx.config.github.binary, &repo, &url).await?;
    if shown.branch != reviewed.base_ref {
        // A retarget can put the base inside the change and hide its start.
        return Ok(Err(format!(
            "{url} now targets `{}`, not `{}` as when it was queued: its change has no \
             start to review from",
            shown.branch, reviewed.base_ref
        )));
    }
    let Some(base) = shown.commit else {
        return Ok(Err(format!(
            "GitHub shows no base commit for {url}: its change has no start to review from"
        )));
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
        return Ok(Err(format!(
            "{url}'s head {} shares no history with its base `{}` on GitHub: its change has \
             no start to review from",
            reviewed.head_sha, reviewed.base_ref
        )));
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
    fn attempt(run: &PipelineRunId, n: u32, agent_id: &str) -> StageRun {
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
            coverage_error: None,
            agent: agent.into(),
            model: "a/review".into(),
            pass,
            head: Some("abcdef1234567".into()),
            base: None,
            finding_count: Some(0),
            findings: Vec::new(),
            resolved_findings: Vec::new(),
            trivial_commits: Vec::new(),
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
