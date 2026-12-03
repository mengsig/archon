//! The delivery archond makes itself (ARCHITECTURE §8.7) once a driver asks
//! for it: prove the run worktree, push its branch, find or open the pull
//! request, then let the driver finish the run with how that ended.
//!
//! Git and `gh` run without any lock. The outcome is persisted in `kv`
//! before the driver acts on it, so a rebuilt driver replays it; a crash
//! before that repeats the delivery, which pushes nothing twice and reuses
//! the pull request GitHub lists. An auto-merge it owes is recorded first.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId};
use archon_core::pull_request::OntoPullRequest;
use archon_core::repo::Repo;
use archon_core::run::{PipelineRun, StageState};
use archon_pipeline::{RunDriver, ShipOutcome, ShipPlan};
use archon_queue::Store;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::super::{
    FollowUp, RunTable, ShipRetry, descendants, fast_check, gh, initiative_ship, recover,
    repo_identity, restack, settle,
};
use super::rerouted::{self, Destination};
use super::{auto_merge, checks, evidence, existing, gate, pr_checks, remote, risk};
use crate::context::DaemonContext;
use crate::resolve;

/// `kv`: `ship:<run>` → the JSON [`ShipOutcome`].
const SHIP_KEY_PREFIX: &str = "ship:";
/// `kv`: `run_delivered:<run>` → `local` when archond's own delivery of the
/// finished run left its branch, else `none`; kept past the pruned outcome.
const DELIVERED_KEY_PREFIX: &str = "run_delivered:";
/// `kv`: `ship_retry:<run>` → the JSON [`PersistedRetry`] of a failing delivery.
const RETRY_KEY_PREFIX: &str = "ship_retry:";
/// Deliveries tried before a failure another try might pass fails the run.
const MAX_ATTEMPTS: u32 = 5;
/// The wait before the second try; each later one waits twice as long.
const FIRST_RETRY_WAIT: Duration = Duration::from_secs(15);

/// The record stage's field holding the commit a `local` delivery left on the
/// run branch, which the merge of that branch is pinned to.
pub(in crate::executor) const LOCAL_COMMIT_KEY: &str = "local_commit";

fn ship_key(run: &PipelineRunId) -> String {
    format!("{SHIP_KEY_PREFIX}{run}")
}

fn retry_key(run: &PipelineRunId) -> String {
    format!("{RETRY_KEY_PREFIX}{run}")
}

/// A [`ShipRetry`] as it outlives a restart: the wait is a time of day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedRetry {
    failures: u32,
    next_at: DateTime<Utc>,
}

/// A driver asked for `plan`: remember it until it was delivered.
pub(in crate::executor) fn queue(
    table: &mut RunTable,
    run: &PipelineRun,
    plan: ShipPlan,
) -> FollowUp {
    assert!(!run.state.is_terminal(), "only a live run is delivered");
    assert!(!run.branch.is_empty(), "a delivered run has a branch");
    table.ships.insert(run.id.clone(), plan);
    FollowUp {
        ship: vec![run.id.clone()],
        ..FollowUp::default()
    }
}

/// A claimed delivery: what to ship, from where and how.
struct Claimed {
    plan: ShipPlan,
    run: PipelineRun,
    /// `None` when the item's repository is no longer registered.
    repo: Option<Repo>,
    /// The existing pull request the item delivers into, if any.
    onto: Option<Box<OntoPullRequest>>,
    /// The reviewed pull request the item is stacked on, if any, directly or
    /// through the items it stacks on: its branch holds that reviewed head.
    stacked_on: Option<super::super::onto::ReviewedPr>,
    /// Why nothing proves which reviewed pull request the item's branch
    /// carries, forked before forks were recorded: its delivery is refused.
    unproven: Option<String>,
    vars: BTreeMap<String, String>,
    /// The outcome persisted already, if any.
    recorded: Option<ShipOutcome>,
    /// The fast check's verdict or failure, once it finished.
    gate: Option<Result<gate::Verdict, ArchonError>>,
}

/// How far one delivery got: done, or waiting for its fast check to run.
#[derive(Debug)]
enum Carried {
    Done(ShipOutcome, Option<Box<gh::PullRequest>>),
    Gate(gate::Check),
}

/// Run `run`'s queued delivery once and let its driver finish the run; a
/// transient failure stays queued for the sweep, a persisted outcome replays.
pub(in crate::executor) async fn deliver(
    ctx: &DaemonContext,
    run_id: &PipelineRunId,
) -> Result<FollowUp, ArchonError> {
    let Some(mut claimed) = claim(ctx, run_id).await? else {
        return Ok(FollowUp::default());
    };
    let gate = claimed.gate.take();
    let delivered = match claimed.recorded.clone() {
        // A crash may have come between persisting a reroute and adopting it.
        Some(outcome) => adopt_reroute(ctx, &claimed, &outcome)
            .await
            .map(|()| Carried::Done(outcome, None)),
        None => fresh(ctx, &claimed, gate).await,
    };
    let Claimed { plan, run, .. } = claimed;
    let mut table = ctx.runs.lock().await;
    let released = table.shipping.remove(run_id);
    assert!(released, "a claimed delivery is in flight until it ends");
    if table.ships.get(run_id) != Some(&plan) {
        // The run finished or was resumed meanwhile; its replay owns it now.
        return Ok(FollowUp::poke());
    }
    let delivered = match delivered {
        Ok(Carried::Gate(check)) => {
            // Still queued: the gate's verdict wakes the sweep that delivers it.
            table.gates.start(run_id, check, Arc::clone(&ctx.dispatch));
            return Ok(FollowUp::default());
        }
        Ok(Carried::Done(outcome, _)) => Ok(outcome),
        Err(error) => Err(error),
    };
    table.ships.remove(run_id);
    let result = match delivered {
        Ok(outcome) => apply(ctx, &mut table, run, outcome).await,
        Err(error) => retry_or_fail(ctx, &mut table, run, &plan, error).await,
    };
    if result.is_err() {
        requeue(&mut table, run_id, plan);
    }
    result
}

/// The live run's queued delivery, marked in flight; `None` when none is due
/// to run here now or the run's delegated agents are still to be stopped.
async fn claim(
    ctx: &DaemonContext,
    run_id: &PipelineRunId,
) -> Result<Option<Claimed>, ArchonError> {
    let mut table = ctx.runs.lock().await;
    if ctx.ops.draining() {
        return Ok(None);
    }
    let Some(plan) = table.ships.get(run_id).cloned() else {
        return Ok(None);
    };
    let store = ctx.store.lock().await;
    if !table.ship_retries.contains_key(run_id)
        && let Some(retry) = load_retry(&store, run_id)?
    {
        table.ship_retries.insert(run_id.clone(), retry);
    }
    if table.shipping.contains(run_id) || !due(&table, run_id, Instant::now()) {
        return Ok(None);
    }
    let run = store.run(run_id)?;
    if run.state.is_terminal() {
        table.ships.remove(run_id);
        return Ok(None);
    }
    // An agent one of the run's stages delegated to may still write the worktree.
    if descendants::holds(&store, run_id)? {
        return Ok(None);
    }
    let gate = match table.gates.status(run_id) {
        gate::Status::Running => return Ok(None),
        gate::Status::Idle => None,
        gate::Status::Finished(verdict) => Some(verdict),
    };
    let recorded = recorded_outcome(&store, run_id)?;
    let item = store.item(&run.item)?;
    let held = held_to(&store, &item, &run)?;
    let claimed = Claimed {
        plan,
        repo: repo_of(&store, &run)?,
        unproven: held.as_ref().err().cloned(),
        stacked_on: held.ok().flatten(),
        onto: item.onto,
        vars: recover::load_run_vars(&store, run_id)?,
        recorded,
        gate,
        run,
    };
    assert!(
        claimed.run.workspace.is_absolute(),
        "a delivered run has a worktree"
    );
    let unclaimed = table.shipping.insert(run_id.clone());
    assert!(unclaimed, "a run has one delivery in flight");
    Ok(Some(claimed))
}

/// The reviewed pull request `item`'s delivery is held to, or why nothing
/// proves which one its branch carries: that refuses the delivery for good,
/// where a failed lookup is an `Err` another try may pass.
fn held_to(
    store: &Store,
    item: &archon_core::queue::QueueItem,
    run: &PipelineRun,
) -> Result<Result<Option<super::super::onto::ReviewedPr>, String>, ArchonError> {
    match super::super::onto::reviewed_ancestry_pass(store, item, run) {
        Ok(reviewed) => Ok(Ok(reviewed)),
        Err(ArchonError::Invalid(unproven)) => Ok(Err(unproven)),
        Err(error) => Err(error),
    }
}

/// The repository of `run`'s item; `None` once it is unregistered.
fn repo_of(store: &Store, run: &PipelineRun) -> Result<Option<Repo>, ArchonError> {
    let Some(repo) = store.item(&run.item)?.repo else {
        return Ok(None);
    };
    match store.repo(&resolve::repo_ref(&repo)) {
        Ok(found) => {
            assert!(found.path.is_absolute(), "repository paths are canonical");
            Ok(Some(found))
        }
        Err(ArchonError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Deliver `claimed` now and persist how it ended, before anything acts on
/// it, unless its fast check is to run first. `Err` is a failure another
/// try may pass; nothing is persisted then.
async fn fresh(
    ctx: &DaemonContext,
    claimed: &Claimed,
    gate: Option<Result<gate::Verdict, ArchonError>>,
) -> Result<Carried, ArchonError> {
    assert!(
        claimed.recorded.is_none(),
        "a recorded delivery is not repeated"
    );
    let (outcome, observed) = match carry_out(ctx, claimed, gate).await? {
        Carried::Done(outcome, observed) => (outcome, observed),
        Carried::Gate(check) => return Ok(Carried::Gate(check)),
    };
    let (run, plan) = (&claimed.run, &claimed.plan);
    let mut store = ctx.store.lock().await;
    // Delivery into an existing pull request never merges it.
    let owes_merge = claimed.vars.get("ship.auto_merge").map(String::as_str) == Some("true")
        && claimed.onto.is_none();
    if let ShipOutcome::Shipped {
        pr_url: Some(url),
        commit,
        ..
    } = &outcome
    {
        let repo = claimed.repo.as_ref().ok_or_else(|| {
            ArchonError::Corrupt(format!(
                "run {} delivered {url} but its repository is no longer registered; \
                 `archon repo add` registers it again",
                run.id
            ))
        })?;
        pr_checks::owe(&mut store, &run.id, &run.item, &repo.id, url)?;
        if owes_merge {
            auto_merge::owe(&mut store, &run.id, &run.item, &repo.id, url, commit)?;
            ctx.coordination.changed.notify_one();
        }
    }
    persist(&mut store, run, plan, &outcome, observed.as_deref())?;
    store.kv_delete(&retry_key(&run.id))?;
    drop(store);
    adopt_reroute(ctx, claimed, &outcome).await?;
    Ok(Carried::Done(outcome, None))
}

/// Settle a persisted delivery of an `onto` item in a pull request of its
/// own: its run branch moves to the delivered merge and the item drops
/// `onto`. Repeating it changes nothing; any other outcome needs nothing.
async fn adopt_reroute(
    ctx: &DaemonContext,
    claimed: &Claimed,
    outcome: &ShipOutcome,
) -> Result<(), ArchonError> {
    let Some(onto) = claimed.onto.as_deref() else {
        return Ok(());
    };
    let (run, repo) = (&claimed.run, claimed.repo.as_ref());
    let ShipOutcome::Shipped {
        updated: false,
        pr_url: Some(url),
        commit,
        ..
    } = outcome
    else {
        return Ok(());
    };
    assert_ne!(*url, onto.pr.url(), "a pull request of its own");
    let repo = repo.ok_or_else(|| {
        ArchonError::Corrupt(format!(
            "run {} delivered {url} but its repository is no longer registered",
            run.id
        ))
    })?;
    let (data_dir, path) = (ctx.paths.data_dir.clone(), repo.path.clone());
    let worktrees = ctx.paths.worktrees.clone();
    let (branch, commit) = (run.branch.clone(), commit.clone());
    tokio::task::spawn_blocking(move || {
        advance_to_delivered(&data_dir, &path, &worktrees, (&branch, &commit))
    })
    .await
    .map_err(|e| ArchonError::io("the run branch update", std::io::Error::other(e)))??;
    let mut store = ctx.store.lock().await;
    forget_onto(&mut store, &run.item, onto)
}

/// Move the local run `branch`, and its worktree under `worktrees`, to the
/// delivered `commit`, which holds it; nothing when it is there already.
fn advance_to_delivered(
    data_dir: &Path,
    repo: &Path,
    worktrees: &Path,
    (branch, commit): (&str, &str),
) -> Result<(), ArchonError> {
    use crate::worktree::stack;
    assert!(stack::is_commit_id(commit), "a delivered commit");
    let local = stack::sha(repo, branch)?;
    if local == commit {
        return Ok(());
    }
    if !stack::contains(repo, &local, commit)? {
        return Err(ArchonError::Protocol(format!(
            "`{branch}` is at {local}, which the delivered {commit} does not hold"
        )));
    }
    let shadow = crate::worktree::shadow::Shadow::of(data_dir, repo)?;
    let why = match stack::advance(&shadow, repo, worktrees, branch, &local, commit) {
        Ok(()) => return Ok(()),
        Err(ArchonError::Invalid(why)) => why,
        Err(error) => return Err(error),
    };
    // A crash may have come between moving the worktree and moving the branch.
    match stack::finish_advance(&shadow, repo, worktrees, (branch, &local, commit))? {
        true => Ok(()),
        false => Err(ArchonError::Invalid(why)),
    }
}

/// Drop `onto` from `item`, which delivered a pull request of its own after
/// that one merged: it is an ordinary item with that pull request from now on.
fn forget_onto(
    store: &mut Store,
    item: &QueueItemId,
    onto: &OntoPullRequest,
) -> Result<(), ArchonError> {
    assert!(!onto.review_only, "a review item delivers nothing");
    let mut now = store.item(item)?;
    let Some(current) = now.onto.as_deref() else {
        return Ok(());
    };
    assert_eq!(current, onto, "the onto it was delivered for");
    tracing::info!(%item, merged = %onto.pr.url(), "rerouted; the item no longer delivers onto it");
    now.onto = None;
    now.updated_at = archon_core::now();
    store.update_item(&now)
}

/// Prove the worktree and pass its fast check, then in `pr` mode push the
/// checked commit and find or open its pull request. A refusal is the
/// `Failed` outcome, never an `Err`.
async fn carry_out(
    ctx: &DaemonContext,
    claimed: &Claimed,
    gate: Option<Result<gate::Verdict, ArchonError>>,
) -> Result<Carried, ArchonError> {
    let refused = |error: String| Ok(Carried::Done(ShipOutcome::Failed { error }, None));
    let run = &claimed.run;
    if let Some(why) = &claimed.unproven {
        assert!(claimed.stacked_on.is_none(), "unproven, so held to none");
        return refused(why.clone());
    }
    let Some(repo) = claimed.repo.clone() else {
        return refused("the item's repository is no longer registered with Archon".into());
    };
    let pushes = pushes(&claimed.vars)?;
    let (base, draft) = {
        let store = ctx.store.lock().await;
        let base = base_of(&store, run, &claimed.vars)?;
        (base, initiative_ship::opens_as_draft(&store, &run.item)?)
    };
    // Proved again after a fast check ran: it may have changed the worktree.
    let checked = match prove(ctx, claimed, &repo, &base).await? {
        Ok(checked) => checked,
        Err(refusal) => return refused(refusal),
    };
    let acceptance = match super::super::acceptance::require_current(ctx, run).await {
        Ok(text) => text,
        Err(ArchonError::Invalid(why)) => return refused(why),
        Err(error) => return Err(error),
    };
    match gate_step(ctx, claimed, &repo, &base, gate)? {
        GateStep::Pass(None) => {}
        // `prove` just found the worktree on the tree the check passed on.
        GateStep::Pass(Some(pass)) => ctx.runs.lock().await.gates.keep(pass),
        GateStep::Refuse(refusal) => return refused(refusal),
        GateStep::Run(check) => return Ok(Carried::Gate(check)),
    }
    if !pushes {
        let commit = checked.commit;
        // `pr` mode verifies in `deliver_pr`, before its push.
        match initiative_ship::verify_stack(ctx, run, &commit).await {
            Ok(()) => {}
            Err(ArchonError::Invalid(why)) => return refused(why),
            Err(error) => return Err(error),
        }
        if let Some(why) = pass_revoked(ctx, claimed).await? {
            return refused(why);
        }
        let shipped = ShipOutcome::Shipped {
            commit,
            pr_url: None,
            updated: false,
            risk: None,
        };
        return Ok(Carried::Done(shipped, None));
    }
    let Some(onto) = claimed.onto.as_deref() else {
        let opening = Opening {
            base: &base,
            draft,
            acceptance: &acceptance,
            rerouted: None,
        };
        return open_for_delivery(ctx, claimed, &repo, &checked, opening).await;
    };
    deliver_onto(ctx, claimed, (&repo, onto), checked, (draft, &acceptance)).await
}

/// Deliver the `checked` change of an item queued `onto` a pull request: into
/// it while it is open, in a pull request of its own once it merged.
async fn deliver_onto(
    ctx: &DaemonContext,
    claimed: &Claimed,
    (repo, onto): (&Repo, &OntoPullRequest),
    checked: checks::Checked,
    (draft, acceptance): (bool, &str),
) -> Result<Carried, ArchonError> {
    assert!(
        claimed.onto.as_deref() == Some(onto),
        "the item's own pull request"
    );
    if onto.review_only || onto.is_fork() {
        // Refused there: Archon never pushes to such a head.
        return into_existing(ctx, claimed, repo, onto, checked).await;
    }
    let refused = |error: String| Ok(Carried::Done(ShipOutcome::Failed { error }, None));
    let (base, head) = match rerouted::destination(ctx, repo, onto).await? {
        Err(blocked) => return refused(blocked),
        Ok(Destination::Open) => return into_existing(ctx, claimed, repo, onto, checked).await,
        Ok(Destination::Closed) => return refused(rerouted::closed(onto, &claimed.run.branch)),
        Ok(Destination::Merged { base, head }) => (base, head),
    };
    if base != onto.base_ref {
        return refused(rerouted::retargeted(onto, &claimed.run.branch, &base));
    }
    if head == checked.commit {
        // Pushed just before it merged: the merged pull request carries the change.
        let shipped = ShipOutcome::Shipped {
            commit: head,
            pr_url: Some(onto.pr.url()),
            updated: true,
            risk: None,
        };
        return Ok(Carried::Done(shipped, None));
    }
    let rerouted = Rerouted {
        onto,
        merged: (&base, &head),
        note: rerouted::note(onto, &base),
    };
    let opening = Opening {
        base: &base,
        draft,
        acceptance,
        rerouted: Some(&rerouted),
    };
    reroute(ctx, claimed, repo, checked, opening).await
}

/// How a run's own pull request opens: into `base`, and for a change first
/// meant for a merged pull request, saying so.
struct Opening<'a> {
    base: &'a str,
    draft: bool,
    acceptance: &'a str,
    rerouted: Option<&'a Rerouted<'a>>,
}

/// A change first meant for `onto`, whose pull request merged into the branch
/// and at the head `merged` names before it shipped; `note` says so.
struct Rerouted<'a> {
    onto: &'a OntoPullRequest,
    merged: (&'a str, &'a str),
    note: String,
}

/// Deliver the checked change of an `onto` item whose pull request merged
/// before it shipped: merged over that pull request's base, in a pull request
/// of its own from the run branch.
async fn reroute(
    ctx: &DaemonContext,
    claimed: &Claimed,
    repo: &Repo,
    checked: checks::Checked,
    opening: Opening<'_>,
) -> Result<Carried, ArchonError> {
    let rerouted = opening
        .rerouted
        .expect("a rerouted delivery names its pull request");
    assert_eq!(
        opening.base, rerouted.merged.0,
        "into the merged pull request's base"
    );
    let at = (claimed.run.branch.as_str(), checked.commit.as_str());
    let merged =
        match rerouted::merged_over(ctx, repo, at, (rerouted.onto, rerouted.merged)).await? {
            Ok(merged) => merged,
            Err(error) => return Ok(Carried::Done(ShipOutcome::Failed { error }, None)),
        };
    let review = ctx.store.lock().await.run_review(&claimed.run.id)?;
    let merged = match checked_review_head(merged, review.as_ref()) {
        Ok(merged) => merged,
        Err(error) => return Ok(Carried::Done(ShipOutcome::Failed { error }, None)),
    };
    tracing::info!(run = %claimed.run.id, merged = %rerouted.onto.pr.url(), commit = %merged.commit, "onto pull request merged; delivering in a new one");
    open_for_delivery(ctx, claimed, repo, &merged, opening).await
}

async fn open_for_delivery(
    ctx: &DaemonContext,
    claimed: &Claimed,
    repo: &Repo,
    checked: &checks::Checked,
    opening: Opening<'_>,
) -> Result<Carried, ArchonError> {
    let (run, plan) = (&claimed.run, &claimed.plan);
    let commit = checked.commit.clone();
    let base = opening.base;
    // The operator's policy as it stands at delivery, as the checks applied it.
    let has_intent = ctx.store.lock().await.item(&run.item)?.intent.is_some();
    // First, so a body shortened for GitHub keeps it.
    let body = match opening.rerouted {
        Some(rerouted) => format!("{}\n\n{}", rerouted.note, plan.body),
        None => plan.body.clone(),
    };
    let body = if has_intent {
        risk::acceptance_body(&body, opening.acceptance)
    } else {
        body
    };
    let body = archon_pipeline::pr_body(&body, run.item.as_str(), repo.attribution);
    let bound = opening.rerouted.map(|rerouted| rerouted.onto);
    let request = remote::Request {
        branch: &run.branch,
        base,
        title: &plan.record.title,
        body: &body,
        draft: opening.draft,
        within: bound.map(|onto| (&onto.pr, commit.as_str())),
    };
    let (pr, destination) = match deliver_pr(ctx, claimed, repo, (&commit, bound), request).await? {
        Ok(pr) => pr,
        Err(error) => return Ok(Carried::Done(ShipOutcome::Failed { error }, None)),
    };
    let url = pr.url.clone();
    let against = format!("`{base}`");
    let labelling = labelling(claimed, checked, against, false);
    let risk = match opening.rerouted {
        Some(rerouted) => {
            let rerouted = (labelling, rerouted, destination);
            match label_rerouted(ctx, claimed, repo, (&url, &body), rerouted).await {
                Ok(risk) => risk,
                Err(ArchonError::Invalid(error)) => {
                    return Ok(Carried::Done(ShipOutcome::Failed { error }, None));
                }
                Err(error) => return Err(error),
            }
        }
        None => risk::label(ctx, repo, Some(&run.item), &url, labelling).await?,
    };
    let outcome = ShipOutcome::Shipped {
        commit,
        pr_url: Some(url),
        updated: false,
        risk: Some(risk),
    };
    Ok(Carried::Done(outcome, Some(Box::new(pr))))
}

/// Label the pull request at `url` of a rerouted change no lower than the
/// merged one, then make sure GitHub shows that label and the reroute; a
/// pull request that does not yet is delivered again by another try.
async fn label_rerouted(
    ctx: &DaemonContext,
    claimed: &Claimed,
    repo: &Repo,
    (url, body): (&str, &str),
    (mut labelling, rerouted, destination): (risk::Labelling<'_>, &Rerouted<'_>, remote::Prepared),
) -> Result<String, ArchonError> {
    let binary = &ctx.config.github.binary;
    let merged = rerouted.onto.pr.url();
    assert_ne!(url, merged, "a pull request of its own");
    let before = risk::level_of(binary, repo, &merged).await?;
    labelling.assessment = labelling.assessment.rerouted(&merged, before);
    let decided = labelling.assessment.clone();
    assert!(
        before.is_none_or(|before| decided.level >= before),
        "never lower than the merged pull request"
    );
    let labelled = risk::labelled(
        ctx,
        repo,
        Some(&claimed.run.item),
        url,
        labelling,
        Some((body, destination)),
    )
    .await?;
    let written = labelled.body.as_deref();
    risk::shows(binary, repo, url, (&decided, &merged), written).await?;
    // The run summary records the reroute after the report its first line starts.
    Ok(format!("{}\n\n{}", labelled.note, rerouted.note))
}

/// Push the checked commit into the existing pull request `onto` names, by
/// fast-forward, leaving its title and base as they are; only its risk
/// label and section change.
async fn into_existing(
    ctx: &DaemonContext,
    claimed: &Claimed,
    repo: &Repo,
    onto: &OntoPullRequest,
    checked: checks::Checked,
) -> Result<Carried, ArchonError> {
    let commit = checked.commit.clone();
    assert!(
        crate::worktree::stack::is_commit_id(&commit),
        "the checked commit"
    );
    let (outcome, observed) = match existing::deliver(ctx, repo, onto, &commit).await? {
        Ok(pr) => {
            let url = onto.pr.url();
            let head = onto.head_sha.get(..12).unwrap_or(&onto.head_sha);
            let against = format!(
                "`{head}`, the head of {} when this change was queued",
                onto.pr.url()
            );
            let labelling = labelling(claimed, &checked, against, true);
            let risk = risk::label(ctx, repo, Some(&claimed.run.item), &url, labelling).await?;
            let outcome = ShipOutcome::Shipped {
                commit,
                pr_url: Some(url),
                updated: true,
                risk: Some(risk),
            };
            (outcome, Some(Box::new(pr)))
        }
        Err(error) => (ShipOutcome::Failed { error }, None),
    };
    assert!(
        !matches!(&outcome, ShipOutcome::Shipped { pr_url: Some(url), .. } if *url != onto.pr.url()),
        "only the frozen pull request is updated"
    );
    Ok(Carried::Done(outcome, observed))
}

/// What a pull request is labelled by: the risk level `claimed`'s plan
/// settled on, the `checked` diff against `against` as its evidence.
fn labelling<'a>(
    claimed: &'a Claimed,
    checked: &'a checks::Checked,
    against: String,
    onto: bool,
) -> risk::Labelling<'a> {
    let plan = &claimed.plan;
    assert!(
        !onto || claimed.onto.is_some(),
        "only an onto item adds to another's pull request"
    );
    assert!(!against.is_empty(), "the diff's base is named");
    risk::Labelling {
        assessment: plan.risk.clone(),
        onto,
        diff: checked.diff.as_ref(),
        against,
        checks: &plan.record.checks,
        review: plan.review.as_deref(),
        outcome: risk::Outcome {
            by: &plan.record_stage,
            summary: plan.record.summary.as_deref(),
            evidence: &plan.evidence,
            source: Some(evidence::Source {
                workspace: &claimed.run.workspace,
                item: &claimed.run.item,
            }),
        },
    }
}

/// The run branch's head once the worktree holds what the record names
/// ([`checks::check`]), or why it does not.
async fn prove(
    ctx: &DaemonContext,
    claimed: &Claimed,
    repo: &Repo,
    base: &str,
) -> Result<Result<checks::Checked, String>, ArchonError> {
    let identity = repo_identity::of(ctx, repo).await?;
    let run = &claimed.run;
    let stacked = match stacked_since(ctx, repo, claimed.stacked_on.as_ref()).await? {
        Ok(stacked) => stacked,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let onto = claimed.onto.as_ref().map(|onto| onto.head_sha.clone());
    let reviewed = claimed.stacked_on.as_ref().filter(|_| stacked.is_some());
    let reviewed_base = match reviewed {
        // The reviewed pull request's base on GitHub, never a stack parent's branch.
        Some(reviewed) => match super::super::onto::reviewed_base(ctx, repo, reviewed).await? {
            Ok(head) => Some(head),
            Err(refusal) => return Ok(Err(refusal)),
        },
        None => None,
    };
    assert!(
        onto.is_none() || stacked.is_none(),
        "an onto item stacks on nothing"
    );
    let target = checks::Target {
        data_dir: ctx.paths.data_dir.clone(),
        repo_path: repo.path.clone(),
        workspace: run.workspace.clone(),
        branch: run.branch.clone(),
        base: base.to_owned(),
        since: onto.or(stacked),
        reviewed_base,
        repository_base: repository_base(repo)?,
        forked: forked_from(&claimed.vars, base),
        allowed: repo_identity::RepoIdentity::allowed(identity.as_ref()),
        attribution: repo.attribution,
    };
    let own = repo_identity::DAEMON_EMAIL;
    assert!(
        target.allowed.iter().any(|e| e == own),
        "archond's own merges always ship"
    );
    let record = claimed.plan.record.clone();
    let checked = tokio::task::spawn_blocking(move || checks::check(&target, &record))
        .await
        .map_err(|e| ArchonError::io("delivery check task", std::io::Error::other(e)))??;
    let checked = match checked {
        Ok(checked) => checked,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let review = ctx.store.lock().await.run_review(&run.id)?;
    Ok(checked_review_head(checked, review.as_ref()))
}

fn checked_review_head(
    checked: checks::Checked,
    review: Option<&archon_queue::RunReview>,
) -> Result<checks::Checked, String> {
    assert!(crate::worktree::stack::is_commit_id(&checked.commit));
    let Some(review) = review else {
        return Ok(checked);
    };
    assert!(crate::worktree::stack::is_commit_id(&review.head));
    if review.allows_same_tree_commit || checked.commit == review.head {
        return Ok(checked);
    }
    Err(format!(
        "the delivery head {} differs from the reviewed head {}. A matching tree cannot \
         verify the history of a Review-Fix. Review the delivery head before shipping",
        checked.commit, review.head
    ))
}

/// The reviewed head the commits of an item `stacked` on a reviewed pull
/// request must start after, once its review still passes and GitHub shows
/// that pull request open, or merged, at it; `Err` refuses the delivery.
/// `None` for an item stacked on none.
async fn stacked_since(
    ctx: &DaemonContext,
    repo: &Repo,
    stacked: Option<&super::super::onto::ReviewedPr>,
) -> Result<Result<Option<String>, String>, ArchonError> {
    let Some(stacked) = stacked else {
        return Ok(Ok(None));
    };
    let reviewed = &stacked.pr;
    assert!(reviewed.review_only, "stacked on a reviewed pull request");
    let url = reviewed.pr.url();
    if stacked.lost {
        return Ok(Err(lost_pass(reviewed, &stacked.review)));
    }
    let binary = &ctx.config.github.binary;
    let shown = super::super::gh::view_headed(binary, repo, &url).await?;
    // Merged at the reviewed head, its commits are still exactly those reviewed.
    let open = matches!(shown.pr.state.as_str(), "OPEN" | "MERGED");
    let head = shown.pr.head_ref_oid.as_deref();
    if open && head == Some(reviewed.head_sha.as_str()) {
        return Ok(Ok(Some(reviewed.head_sha.clone())));
    }
    let now = match (open, head) {
        (true, Some(head)) => format!("its head moved to {head}"),
        _ => format!("it is {}", shown.pr.state.to_lowercase()),
    };
    Ok(Err(format!(
        "this item is stacked on {url} as reviewed at {}, but {now}: Archon ships another \
         author's commits only as a review passed them, in a pull request open or merged at \
         that head. Queue a new review item of it, or queue this work again once it merged",
        reviewed.head_sha
    )))
}

/// Why an item stacked on `reviewed` ships nothing once `review`, the item
/// that passed it, no longer holds that pass.
fn lost_pass(reviewed: &OntoPullRequest, review: &QueueItemId) -> String {
    assert!(reviewed.review_only, "stacked on a reviewed pull request");
    assert!(
        crate::worktree::stack::is_commit_id(&reviewed.head_sha),
        "frozen at enqueue"
    );
    format!(
        "this item is stacked on {} as reviewed at {}, but {review}, the review item that \
         passed it, no longer holds that pass: a retry of it reviewed the pull request again \
         and failed, dropped the review it kept, or succeeded with no review of its own. \
         Archon ships another author's commits only as a review passed them. `archon queue \
         retry {review}` reviews it again, or delivers a review it still keeps; retry this \
         item once it passed",
        reviewed.pr.url(),
        reviewed.head_sha
    )
}

/// Why the pass `proved` no longer carries a delivery checked on it, read again
/// as `now`: lost, or replaced by a review of other commits. `None` while it holds.
fn revoked(
    proved: &super::super::onto::ReviewedPr,
    now: Option<&super::super::onto::ReviewedPr>,
) -> Option<String> {
    assert!(proved.pr.review_only, "stacked on a reviewed pull request");
    assert!(!proved.lost, "a lost pass is refused before a proof");
    let same = now.filter(|now| {
        now.review == proved.review && now.pr == proved.pr && now.fork == proved.fork
    });
    if let Some(same) = same {
        return same.lost.then(|| lost_pass(&proved.pr, &same.review));
    }
    Some(format!(
        "this item is stacked on {} as reviewed at {}, but the review it stands on changed \
         while this delivery was checked, so those checks no longer cover what would ship. \
         Nothing was pushed; retry this item",
        proved.pr.pr.url(),
        proved.pr.head_sha
    ))
}

/// [`revoked`] for the item `stacked`, its pass read again from `store`: a
/// finish may have dropped it at any moment after the claim proved it.
fn revoked_now(
    store: &Store,
    run: &PipelineRun,
    proved: &super::super::onto::ReviewedPr,
) -> Result<Option<String>, ArchonError> {
    let item = store.item(&run.item)?;
    assert!(!run.branch.is_empty(), "the stacked run has a branch");
    assert!(item.onto.is_none(), "an onto item stacks on nothing");
    let now = super::super::onto::reviewed_ancestry_pass(store, &item, run)?;
    Ok(revoked(proved, now.as_ref()))
}

/// [`revoked_now`] for `claimed` under the store lock, as the last step of a
/// delivery that pushes nothing.
async fn pass_revoked(
    ctx: &DaemonContext,
    claimed: &Claimed,
) -> Result<Option<String>, ArchonError> {
    let Some(proved) = claimed.stacked_on.as_ref() else {
        return Ok(None);
    };
    let store = ctx.store.lock().await;
    revoked_now(&store, &claimed.run, proved)
}

/// [`revoked_now`] for `claimed`, as its push asks when `git push` is about to
/// start: under the store lock, taken by the push's own worker off the runtime.
fn revoked_at_push(claimed: &Claimed) -> remote::PushCheck {
    let Some(proved) = claimed.stacked_on.clone() else {
        return Box::new(|_| Ok(Ok(None)));
    };
    assert!(proved.pr.review_only, "stacked on a reviewed pull request");
    let run = claimed.run.clone();
    Box::new(move |ctx| {
        let store = ctx.store.blocking_lock();
        match revoked_now(&store, &run, &proved)? {
            Some(why) => Ok(Err(why)),
            None => Ok(Ok(Some(store))),
        }
    })
}

/// Whether the run worktree holds no change, as a record stage claims when
/// it reports "no change needed"; `Err` says why the claim is false.
pub(in crate::executor) async fn prove_unchanged(
    ctx: &DaemonContext,
    run: &PipelineRun,
) -> Result<Result<(), String>, ArchonError> {
    assert!(run.workspace.is_absolute(), "a run has a worktree");
    let (repo, since, base, forked) = {
        let store = ctx.store.lock().await;
        let vars = recover::load_run_vars(&store, &run.id)?;
        let base = base_of(&store, run, &vars)?;
        let forked = forked_from(&vars, &base);
        let item = store.item(&run.item)?;
        // Nothing proves where an unrecorded branch's own change starts.
        let stacked = match held_to(&store, &item, run)? {
            Ok(held) => held.map(|reviewed| reviewed.pr),
            Err(unproven) => return Ok(Err(unproven)),
        };
        let since = item.onto.map(|onto| onto.head_sha);
        (
            repo_of(&store, run)?,
            since.or(stacked.map(|s| s.head_sha)),
            base,
            forked,
        )
    };
    let Some(repo) = repo else {
        return Ok(Err(
            "the item's repository is no longer registered with Archon".into(),
        ));
    };
    let target = checks::Target {
        data_dir: ctx.paths.data_dir.clone(),
        repo_path: repo.path.clone(),
        workspace: run.workspace.clone(),
        branch: run.branch.clone(),
        base,
        since,
        // Only a delivery checks identities; no commit is a claim of none.
        reviewed_base: None,
        repository_base: None,
        forked,
        allowed: Vec::new(),
        attribution: repo.attribution,
    };
    tokio::task::spawn_blocking(move || checks::check_unchanged(&target))
        .await
        .map_err(|e| ArchonError::io("no-change check task", std::io::Error::other(e)))?
}

/// What the ship gate says of the proved tree.
#[derive(Debug)]
enum GateStep {
    /// Its check passed, or the repository has no trusted one; a pass the
    /// check earned by running is kept once the worktree proof held.
    Pass(Option<gate::Pass>),
    Refuse(String),
    /// Its check is to run before the delivery goes on.
    Run(gate::Check),
}

/// The ship gate's say on the tree `claimed` records: the verdict on that
/// tree, else the trusted fast check to run on it, if the repository has one.
fn gate_step(
    ctx: &DaemonContext,
    claimed: &Claimed,
    repo: &Repo,
    base: &str,
    gate: Option<Result<gate::Verdict, ArchonError>>,
) -> Result<GateStep, ArchonError> {
    let tree = &claimed.plan.record.tree;
    assert!(!tree.is_empty() && !base.is_empty(), "a proved delivery");
    match gate {
        Some(Err(error)) => return Err(error),
        Some(Ok(verdict)) if verdict.tree == *tree => {
            let step = match verdict.refusal {
                Some(refusal) => GateStep::Refuse(refusal),
                None => GateStep::Pass(verdict.unproved),
            };
            return Ok(step);
        }
        Some(Ok(_)) | None => {}
    }
    let Some(template) = fast_check::trusted(repo)? else {
        return Ok(GateStep::Pass(None));
    };
    let env = crate::resolve::RepoEnv::new(Some(repo.clone()))?;
    let mode = env.config.build_cache(&ctx.config.worktrees);
    let run = &claimed.run;
    let target_dir = crate::build_cache::target_dir(&ctx.paths, &repo.name, &run.item, mode);
    Ok(GateStep::Run(gate::Check {
        tree: tree.clone(),
        workspace: run.workspace.clone(),
        base: base.to_owned(),
        template,
        target_dir,
    }))
}

/// Push `commit` once it holds the stack it is on and the review it stands on
/// still passes, then find or open its pull request and settle the stack and
/// initiative it belongs to.
async fn deliver_pr(
    ctx: &DaemonContext,
    claimed: &Claimed,
    repo: &Repo,
    (commit, bound): (&str, Option<&OntoPullRequest>),
    request: remote::Request<'_>,
) -> Result<Result<(gh::PullRequest, remote::Prepared), String>, ArchonError> {
    let run = &claimed.run;
    assert_eq!(request.branch, run.branch, "the run branch is delivered");
    assert!(
        crate::worktree::stack::is_commit_id(commit),
        "the checked commit"
    );
    match initiative_ship::verify_stack(ctx, run, commit).await {
        Ok(()) => {}
        Err(ArchonError::Invalid(why)) => return Ok(Err(why)),
        Err(error) => return Err(error),
    }
    let gh = &ctx.config.github.binary;
    assert_eq!(
        request.within,
        bound.map(|onto| (&onto.pr, commit)),
        "a bound delivery opens where it pushes"
    );
    // Before the push and anything `gh` creates or changes.
    if let Some((within, _)) = request.within
        && let Some(refusal) = remote::selects_elsewhere(gh, repo, within).await?
    {
        return Ok(Err(refusal));
    }
    let prepared = match remote::prepare(gh, repo).await? {
        Ok(prepared) => prepared,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let push = remote::Push {
        branch: &run.branch,
        commit,
        bound,
    };
    let destination =
        match remote::push(ctx, repo, prepared, push, revoked_at_push(claimed)).await? {
            Ok(destination) => destination,
            Err(refusal) => return Ok(Err(refusal)),
        };
    let pr = match remote::pull_request_with_times(gh, repo, request).await? {
        Ok(pr) => pr,
        Err(refusal) => return Ok(Err(refusal)),
    };
    match initiative_ship::record(ctx, run, &pr.url).await {
        Ok(()) => Ok(Ok((pr, destination))),
        Err(ArchonError::Invalid(why)) => Ok(Err(why)),
        Err(error) => Err(error),
    }
}

/// Whether the run's ship mode pushes and opens a pull request (`pr`) or
/// leaves the commits on the run branch (`local`).
fn pushes(vars: &BTreeMap<String, String>) -> Result<bool, ArchonError> {
    match vars.get("ship.mode").map(String::as_str) {
        Some("pr") => Ok(true),
        Some("local") => Ok(false),
        mode => Err(ArchonError::Protocol(format!(
            "invalid recorded ship mode: {mode:?}"
        ))),
    }
}

/// The branch the run's change is for: the one its item is stacked on now
/// (§8.8), which moves as parents merge, else the base its worktree forked from.
pub(in crate::executor) fn base_of(
    store: &Store,
    run: &PipelineRun,
    vars: &BTreeMap<String, String>,
) -> Result<String, ArchonError> {
    if let Some(stacked) = restack::target_base(store, &run.item)? {
        assert_ne!(stacked, run.branch, "an item is never stacked on itself");
        return Ok(stacked);
    }
    let forked = vars.get("base_branch").map(|base| base.trim());
    match forked.filter(|base| !base.is_empty()) {
        Some(base) => Ok(base.to_owned()),
        None => Err(ArchonError::Protocol(
            "the run's variables name no base branch".into(),
        )),
    }
}

/// The branch `repo`'s new work forks from now, as dispatch picks it; `None`
/// for a name no branch can have, which forks nothing either.
fn repository_base(repo: &Repo) -> Result<Option<String>, ArchonError> {
    let env = resolve::RepoEnv::new(Some(repo.clone()))?;
    let base = env.fork_base(&env.tiers()?);
    let plain = base.filter(|b| super::super::dependencies::is_plain_branch(b));
    assert!(
        plain.as_deref().is_none_or(|b| !b.is_empty()),
        "a named branch"
    );
    Ok(plain)
}

/// The commit of `base` the run forked from, as recorded at dispatch; `None`
/// when the run forked from another branch, as a stack's base moves on.
fn forked_from(vars: &BTreeMap<String, String>, base: &str) -> Option<String> {
    assert!(!base.is_empty(), "a delivery has a base branch");
    let same_base = vars.get("base_branch").map(|b| b.trim()) == Some(base);
    let forked = vars.get("base_commit").filter(|_| same_base)?;
    crate::worktree::stack::is_commit_id(forked).then(|| forked.clone())
}

/// Persist `outcome` for a rebuilt driver to replay. A pull request's URL
/// goes on the stage run that named the change, its identity on the run.
fn persist(
    store: &mut Store,
    run: &PipelineRun,
    plan: &ShipPlan,
    outcome: &ShipOutcome,
    observed: Option<&gh::PullRequest>,
) -> Result<(), ArchonError> {
    if let ShipOutcome::Shipped { pr_url, commit, .. } = outcome {
        if let Some(url) = pr_url {
            assert!(url.starts_with("https://"), "a pull request GitHub listed");
        }
        let stages = store.stage_runs(&run.id)?;
        let wrote = |s: &&archon_core::run::StageRun| {
            s.stage_id == plan.record_stage && s.state == StageState::Completed
        };
        let Some(record) = stages.iter().rev().find(wrote) else {
            // A local delivery without a record is still delivered; its
            // merge then says it has no commit to land.
            if pr_url.is_none() {
                return store.kv_set(&ship_key(&run.id), &serde_json::to_string(outcome)?);
            }
            return Err(ArchonError::Protocol(format!(
                "run {} ships a record no completed `{}` stage wrote",
                run.id, plan.record_stage
            )));
        };
        let mut stage = record.clone();
        let reviewed = &plan.record.commit;
        let delivered = (pr_url.as_deref(), commit.as_str());
        stage.structured = Some(delivered_record(
            stage.structured.take(),
            reviewed,
            delivered,
        ));
        store.upsert_stage_run(&stage)?;
        if let Some(url) = pr_url {
            super::super::pull_requests::record_delivery(store, &run.id, url, observed)?;
        }
    }
    store.kv_set(&ship_key(&run.id), &serde_json::to_string(outcome)?)
}

/// The record stage's `data` once its change is delivered as `pr_url`, or
/// locally as `commit`. A pull request's record names `reviewed` in full.
fn delivered_record(
    data: Option<serde_json::Value>,
    reviewed: &str,
    (pr_url, commit): (Option<&str>, &str),
) -> serde_json::Value {
    use crate::worktree::stack::is_commit_id;
    assert!(
        is_commit_id(reviewed),
        "a plan's record is read in full ids"
    );
    assert!(!commit.is_empty(), "a shipped outcome names its commit");
    let mut data = data
        .and_then(|d| d.as_object().cloned())
        .unwrap_or_default();
    let Some(url) = pr_url else {
        data.insert(LOCAL_COMMIT_KEY.into(), commit.into());
        return data.into();
    };
    // Never the delivered head: a merge request carries the review over to
    // a head pushed since only as it proves (§18.6).
    data.insert("commit".into(), reviewed.into());
    data.insert("pr_url".into(), url.into());
    data.into()
}

/// Let the driver finish the run with `outcome`, which is persisted.
async fn apply(
    ctx: &DaemonContext,
    table: &mut RunTable,
    run: PipelineRun,
    outcome: ShipOutcome,
) -> Result<FollowUp, ArchonError> {
    assert!(!table.shipping.contains(&run.id), "the delivery has ended");
    match &outcome {
        ShipOutcome::Shipped { commit, pr_url, .. } => {
            tracing::info!(run = %run.id, %commit, pr = ?pr_url, "run delivered");
        }
        ShipOutcome::Failed { error } => {
            tracing::info!(run = %run.id, %error, "run not delivered");
        }
    }
    let all = ctx.store.lock().await.stage_runs(&run.id)?;
    let Some(driver) = table.drivers.get_mut(&run.id) else {
        // An earlier rebuild failed; retry it, which replays the outcome.
        return recover::resume_run(ctx, table, run, &all).await;
    };
    let actions = driver.on_shipped(outcome, &all)?;
    settle::apply(ctx, table, run, actions).await
}

/// A delivery failed in a way another try may pass: queue it again for the
/// sweep, to run after a wait, or fail the run once the tries are used up.
async fn retry_or_fail(
    ctx: &DaemonContext,
    table: &mut RunTable,
    run: PipelineRun,
    plan: &ShipPlan,
    error: ArchonError,
) -> Result<FollowUp, ArchonError> {
    let failures = table
        .ship_retries
        .get(&run.id)
        .map_or(1, |r| r.failures + 1);
    assert!(failures <= MAX_ATTEMPTS, "bounded retry backoff");
    let mut store = ctx.store.lock().await;
    // A receipt can already exist if local adoption or its bookkeeping failed.
    let recorded = store.kv_get(&ship_key(&run.id))?.is_some();
    if recorded || failures < MAX_ATTEMPTS {
        let failures = failures.min(MAX_ATTEMPTS - 1);
        let wait = FIRST_RETRY_WAIT * 2u32.pow(failures - 1);
        let retry = ShipRetry {
            failures,
            not_before: Instant::now() + wait,
        };
        if recorded {
            tracing::warn!(run = %run.id, %error, ?wait, "delivery receipt retained; retrying local settlement");
        } else {
            tracing::warn!(run = %run.id, %error, failures, ?wait, "delivery failed; retrying");
        }
        save_retry(&mut store, &run.id, retry)?;
        table.ship_retries.insert(run.id.clone(), retry);
        table.ships.insert(run.id.clone(), plan.clone());
        return Ok(FollowUp::default());
    }
    let outcome = ShipOutcome::Failed {
        error: format!("delivery failed {failures} times, last with: {error}"),
    };
    persist(&mut store, &run, plan, &outcome, None)?;
    drop(store);
    apply(ctx, table, run, outcome).await
}

/// Persist `retry`, so a restart neither forgets the failed tries nor the wait.
fn save_retry(store: &mut Store, run: &PipelineRunId, retry: ShipRetry) -> Result<(), ArchonError> {
    assert!(
        retry.failures > 0 && retry.failures < MAX_ATTEMPTS,
        "a retry is owed"
    );
    let wait = retry.not_before.saturating_duration_since(Instant::now());
    let wait = chrono::Duration::from_std(wait)
        .map_err(|e| ArchonError::Invalid(format!("delivery retry wait {wait:?}: {e}")))?;
    let persisted = PersistedRetry {
        failures: retry.failures,
        next_at: archon_core::now() + wait,
    };
    store.kv_set(&retry_key(run), &serde_json::to_string(&persisted)?)
}

/// The persisted retry of `run`'s delivery, its wait counted from now.
fn load_retry(store: &Store, run: &PipelineRunId) -> Result<Option<ShipRetry>, ArchonError> {
    let key = retry_key(run);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(None);
    };
    let persisted: PersistedRetry =
        serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("kv {key}: {e}")))?;
    if persisted.failures == 0 || persisted.failures >= MAX_ATTEMPTS {
        return Err(ArchonError::Corrupt(format!(
            "kv {key}: {} failures",
            persisted.failures
        )));
    }
    let left = (persisted.next_at - archon_core::now())
        .to_std()
        .unwrap_or_default();
    Ok(Some(ShipRetry {
        failures: persisted.failures,
        not_before: Instant::now() + left,
    }))
}

/// Queue a delivery whose outcome was half acted on again, dropping the
/// driver so the retry rebuilds it from the store and replays the outcome.
fn requeue(table: &mut RunTable, run_id: &PipelineRunId, plan: ShipPlan) {
    assert!(
        !table.shipping.contains(run_id),
        "the failed delivery is not in flight"
    );
    tracing::warn!(run = %run_id, "delivery outcome not applied; retrying");
    table.drivers.remove(run_id);
    table.ships.entry(run_id.clone()).or_insert(plan);
    debug_assert!(table.ships.contains_key(run_id), "the sweep retries it");
}

/// Whether `run` has a delivery queued, running or recorded: its stages may
/// no longer change, or it would ship what they replaced.
pub(in crate::executor) fn delivering(
    table: &RunTable,
    store: &Store,
    run: &PipelineRunId,
) -> Result<bool, ArchonError> {
    let live = table.ships.contains_key(run) || table.shipping.contains(run);
    assert!(
        !table.shipping.contains(run) || table.ships.contains_key(run),
        "in flight is queued"
    );
    Ok(live || store.kv_get(&ship_key(run))?.is_some())
}

/// Replay a receipt once the item has adopted its destination. A pending
/// reroute leaves the driver at delivery, where the receipt retries adoption.
pub(in crate::executor) fn replay(
    store: &Store,
    run: &PipelineRun,
    driver: &mut RunDriver,
) -> Result<(), ArchonError> {
    let Some(outcome) = recorded_outcome(store, &run.id)? else {
        return Ok(());
    };
    if let ShipOutcome::Shipped {
        updated: false,
        pr_url: Some(_),
        ..
    } = &outcome
        && store.item(&run.item)?.onto.is_some()
    {
        return Ok(());
    }
    driver.record_ship(outcome)
}

/// The delivery outcome archond persisted for `run`, while it is still kept.
pub(in crate::executor) fn recorded_outcome(
    store: &Store,
    run: &PipelineRunId,
) -> Result<Option<ShipOutcome>, ArchonError> {
    let key = ship_key(run);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(None);
    };
    let outcome =
        serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("kv {key}: {e}")))?;
    Ok(Some(outcome))
}

/// Keep, as `run` finishes after archond delivered it, whether that delivery
/// left the run's branch: its outcome is pruned soon after, and a dependent
/// starting later must not read the agents' results instead.
pub(in crate::executor) fn retain_delivery(
    store: &mut Store,
    run: &PipelineRunId,
) -> Result<(), ArchonError> {
    let outcome = recorded_outcome(store, run)?;
    assert!(
        !matches!(outcome, Some(ShipOutcome::Failed { .. })),
        "a run whose delivery failed did not succeed"
    );
    let local = matches!(outcome, Some(ShipOutcome::Shipped { pr_url: None, .. }));
    let kept = if local { "local" } else { "none" };
    store.kv_set(&format!("{DELIVERED_KEY_PREFIX}{run}"), kept)
}

/// Whether archond's own delivery of finished `run` left its branch, as
/// [`retain_delivery`] kept it; `None` for a run that finished before it did,
/// or one a ship stage of its pipeline delivered.
pub(in crate::executor) fn retained_delivery(
    store: &Store,
    run: &PipelineRunId,
) -> Result<Option<bool>, ArchonError> {
    let key = format!("{DELIVERED_KEY_PREFIX}{run}");
    match store.kv_get(&key)?.as_deref() {
        None => Ok(None),
        Some("local") => Ok(Some(true)),
        Some("none") => Ok(Some(false)),
        Some(other) => Err(ArchonError::Corrupt(format!("kv {key}: {other:?}"))),
    }
}

/// The commit `run` shipped, while its delivery outcome is still kept.
pub(crate) fn shipped_commit(
    store: &Store,
    run: &PipelineRunId,
) -> Result<Option<String>, ArchonError> {
    let Some(outcome) = recorded_outcome(store, run)? else {
        return Ok(None);
    };
    Ok(match outcome {
        ShipOutcome::Shipped { commit, .. } => {
            assert!(!commit.is_empty(), "a shipped outcome names its commit");
            Some(commit)
        }
        ShipOutcome::Failed { .. } => None,
    })
}

/// Delete the delivery outcomes of finished runs, which only rebuild a live
/// run's driver, and of runs that no longer exist. Returns how many went.
pub(crate) fn prune_finished_ships(store: &mut Store) -> Result<usize, ArchonError> {
    let mut pruned = 0;
    for prefix in [SHIP_KEY_PREFIX, RETRY_KEY_PREFIX] {
        pruned += prune_finished(store, prefix)?;
    }
    Ok(pruned)
}

fn prune_finished(store: &mut Store, prefix: &str) -> Result<usize, ArchonError> {
    let mut pruned = 0;
    for (key, _) in store.kv_prefix(prefix)? {
        let Some(Ok(run)) = key.strip_prefix(prefix).map(PipelineRunId::parse) else {
            tracing::error!(%key, "a delivery record under a malformed key is left alone");
            continue;
        };
        let finished = match store.run(&run) {
            Ok(found) => found.state.is_terminal(),
            Err(ArchonError::NotFound(_)) => true,
            Err(error) if error.is_store() => return Err(error),
            Err(error) => {
                tracing::error!(%run, %error, "a run record is unreadable; its delivery record is left alone");
                continue;
            }
        };
        if finished {
            store.kv_delete(&key)?;
            pruned += 1;
        }
    }
    Ok(pruned)
}

/// Whether `run`'s queued delivery may be tried at `now`.
fn due(table: &RunTable, run: &PipelineRunId, now: Instant) -> bool {
    table
        .ship_retries
        .get(run)
        .is_none_or(|retry| retry.not_before <= now)
}

/// Runs whose delivery is queued, not running and due: the sweep tries them.
pub(in crate::executor) fn stalled(table: &RunTable, now: Instant) -> Vec<PipelineRunId> {
    let waiting = |run: &&PipelineRunId| !table.shipping.contains(*run) && due(table, run, now);
    table.ships.keys().filter(waiting).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        let owned = |(k, v): &(&str, &str)| ((*k).to_owned(), (*v).to_owned());
        pairs.iter().map(owned).collect()
    }

    /// Pull request #7 as a review passed it, from `fork` to its frozen head.
    fn reviewed(review: &QueueItemId, fork: char, lost: bool) -> crate::executor::onto::ReviewedPr {
        let url = "https://github.com/o/r/pull/7";
        let pr = OntoPullRequest {
            target: archon_core::pull_request::OntoTarget::Pr(7),
            pr: archon_core::pull_request::PullRequestRef::from_url(url).expect("a pull request"),
            node_id: None,
            head_repository: "o/r".to_owned(),
            head_ref: "patch".to_owned(),
            base_ref: "main".to_owned(),
            head_sha: "a".repeat(40),
            review_only: true,
        };
        crate::executor::onto::ReviewedPr {
            review: review.clone(),
            pr,
            fork: fork.to_string().repeat(40),
            lost,
        }
    }

    #[test]
    fn a_pass_read_again_before_the_push_refuses_once_it_is_lost_or_replaced() {
        let review = QueueItemId::new();
        let proved = reviewed(&review, 'b', false);
        assert_eq!(
            revoked(&proved, Some(&reviewed(&review, 'b', false))),
            None,
            "it holds"
        );

        let lost = revoked(&proved, Some(&reviewed(&review, 'b', true)));
        let lost = lost.expect("a finish dropped the pass while the proofs ran");
        assert!(lost.contains("no longer holds that pass"), "{lost}");
        assert!(lost.contains(review.as_str()), "{lost}");

        let moved = revoked(&proved, Some(&reviewed(&review, 'c', false)));
        let moved = moved.expect("a new review read other commits");
        assert!(moved.contains("Nothing was pushed"), "{moved}");
        let gone = revoked(&proved, None).expect("no review stands under the stack");
        assert!(gone.contains("Nothing was pushed"), "{gone}");
    }

    #[test]
    fn the_ship_mode_decides_whether_anything_leaves_the_machine() {
        assert!(pushes(&vars(&[("ship.mode", "pr")])).unwrap());
        assert!(!pushes(&vars(&[("ship.mode", "local")])).unwrap());
        assert!(pushes(&vars(&[("ship.mode", "force")])).is_err());
        assert!(pushes(&vars(&[])).is_err());
    }

    /// A record's own spelling of its commit (here a SHA-256 id with the
    /// newline `git rev-parse` ends it with) is not what a merge request
    /// reads, and neither is the delivered head: the reviewed id in full is.
    #[test]
    fn a_delivered_record_names_the_reviewed_commit_in_full() {
        use crate::worktree::stack::is_commit_id;
        let (reviewed, head) = ("ab".repeat(32), "cd".repeat(32));
        let url = "https://github.com/o/r/pull/7";
        let raw = serde_json::json!({"commit": format!("{reviewed}\n"), "tree": "t"});
        assert!(!is_commit_id(raw["commit"].as_str().unwrap()), "as written");

        let by_pr = delivered_record(Some(raw.clone()), &reviewed, (Some(url), &head));
        assert_eq!(by_pr["commit"], reviewed.as_str(), "not {head}");
        assert!(is_commit_id(by_pr["commit"].as_str().unwrap()));
        assert_eq!(by_pr["pr_url"], url);
        assert_eq!(by_pr["tree"], "t", "the rest of the record is kept");

        let local = delivered_record(Some(raw.clone()), &reviewed, (None, &head));
        assert_eq!(local[LOCAL_COMMIT_KEY], head.as_str());
        assert_eq!(
            local["commit"], raw["commit"],
            "a local record is as written"
        );
        assert!(local.get("pr_url").is_none());
    }

    /// A failed delivery waits for its next try; one in flight is left alone.
    #[test]
    fn the_sweep_tries_a_queued_delivery_only_once_it_is_due() {
        let now = Instant::now();
        let (waiting, ready, running) = (
            PipelineRunId::new(),
            PipelineRunId::new(),
            PipelineRunId::new(),
        );
        let plan = ShipPlan {
            record_stage: "implement".into(),
            record: archon_pipeline::ShipRecord {
                commit: "1".repeat(40),
                tree: "2".repeat(40),
                title: "t".into(),
                body: "b".into(),
                summary: None,
                checks: Vec::new(),
            },
            body: "b".into(),
            summary: "s".into(),
            risk: archon_pipeline::risk::Assessment::settle(
                "implement",
                &archon_pipeline::risk::Proposal::read(None),
                None,
            ),
            evidence: Default::default(),
            review: None,
        };
        let mut table = RunTable::default();
        for run in [&waiting, &ready, &running] {
            table.ships.insert(run.clone(), plan.clone());
        }
        table.shipping.insert(running.clone());
        let later = ShipRetry {
            failures: 1,
            not_before: now + FIRST_RETRY_WAIT,
        };
        table.ship_retries.insert(waiting.clone(), later);
        assert_eq!(stalled(&table, now), std::slice::from_ref(&ready));
        let mut due_now = stalled(&table, now + FIRST_RETRY_WAIT);
        due_now.sort();
        let mut expected = vec![waiting, ready];
        expected.sort();
        assert_eq!(due_now, expected, "the wait is over");
    }
}
