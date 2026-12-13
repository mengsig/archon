//! The pass that brings Aether in line with the ledger (rules 1 to 3 and 5).

use std::collections::BTreeMap;

use archon_core::Timestamp;
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::{PausedMember, TreePause};
use archon_core::run::{StageRun, StageState};
use archon_queue::Store;

use super::{
    Entry, Op, ReceiptRecovery, Scope, Step, covering, entries, load, next_serial, save, scopes,
};
use crate::context::DaemonContext;
use crate::executor::{text_end, turn_lock, wake};

/// A pause confirmed, then released, then asked anew by a scope put back.
const MAX_STEPS: usize = 3;
/// How long a pause Aether refused waits before it is asked again.
const REFUSED_RETRY_SECS: i64 = 60;

/// Why a release that resumed its members one by one is not done.
const LEAD_WAITS: &str = "its lead ended under the pause, which Aether lifts from an ended agent \
    only with a resume of its whole tree; that waits while another member is not paused or is \
    held by a pause that is not Archon's";

/// How far one pass got in Aether.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Tally {
    /// Agents counted for the request or maintenance pass.
    pub agents: usize,
    /// One line per agent Aether did not answer or refused, naming it.
    pub failures: Vec<String>,
    /// Failures of agents asked in this pass, not waiting out a refusal.
    pub asked: usize,
}

/// What Aether said to one step.
enum Answer {
    Settled,
    /// No answer: the step may or may not have been applied.
    Unanswered(String),
    /// The replay had no usable answer. Only a tree read can settle it now.
    ReadTree(String),
    /// Aether applied nothing and said why.
    Refused(String),
}

/// What one agent's pass came to.
enum Settled {
    Done,
    /// Aether refused or gave no answer now, or a release waits on its tree:
    /// the line says which.
    Failed(String),
    /// Refused before, and not asked again yet.
    Waiting(String),
}

impl Step {
    pub(super) fn new(op: Op, agent: &AetherAgentId, serial: u64) -> Self {
        let verb = match op {
            Op::Pause => "pause",
            Op::Release => "release",
        };
        let key = format!("archon:{verb}:{agent}:{serial}");
        assert!(
            key.len() <= 200 && key.bytes().all(|byte| byte.is_ascii_graphic()),
            "Aether takes a printable key of at most 200 bytes"
        );
        let now = archon_core::now();
        Self {
            op,
            key,
            at: now,
            asked: now,
            tries: 0,
            receipt_recovery: None,
            refused: None,
            spared: None,
            rooted: Vec::new(),
            adopted: false,
            sent_tree: false,
            recheck: false,
        }
    }
}

/// Wait for the lock one pass holds, so a pause the operator asks for and
/// the sweep never settle the same agent at once.
async fn pass_lock(ctx: &DaemonContext) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = ctx.runs.lock().await.hold_pass.clone();
    assert!(
        std::sync::Arc::strong_count(&lock) >= 2,
        "the run table keeps the lock"
    );
    lock.lock_owned().await
}

/// Pause every tree a scope covers and release every tree none covers any
/// more. The tally names each agent left for the next pass and its stored key.
pub(crate) async fn reconcile(ctx: &DaemonContext) -> Result<Tally, ArchonError> {
    reconcile_pass(ctx, None).await
}

pub(crate) async fn reconcile_scope(
    ctx: &DaemonContext,
    scope: &Scope,
    paused: bool,
) -> Result<Tally, ArchonError> {
    reconcile_pass(ctx, Some((scope, paused))).await
}

async fn reconcile_pass(
    ctx: &DaemonContext,
    request: Option<(&Scope, bool)>,
) -> Result<Tally, ArchonError> {
    let _pass = pass_lock(ctx).await;
    let agents = {
        let mut store = ctx.store.lock().await;
        super::adopt_legacy(&mut store)?;
        prune(&mut store)?;
        due(&store, request)?
    };
    let mut tally = Tally::default();
    for (agent, report) in agents {
        // Boxed: the pass is awaited deep inside the sweep's and a request's future.
        let settled = match Box::pin(settle(ctx, &agent)).await {
            Ok(settled) => settled,
            Err(error) if error.is_store() => return Err(error),
            Err(error) => Settled::Failed(error.to_string()),
        };
        if !report {
            if let Settled::Failed(why) = settled {
                tracing::warn!(%agent, %why, "another pause scope is still settling");
            }
            continue;
        }
        tally.agents += 1;
        match settled {
            Settled::Done => {}
            Settled::Waiting(why) => tally.failures.push(format!("{agent}: {why}")),
            Settled::Failed(why) => {
                tally.asked += 1;
                tally.failures.push(format!("{agent}: {why}"));
            }
        }
    }
    assert!(tally.asked <= tally.failures.len() && tally.failures.len() <= tally.agents);
    Ok(tally)
}

/// Lift every scope nothing can lift by name any more: one whose dispatch
/// flag is gone, and an item's once the item ended.
fn prune(store: &mut Store) -> Result<(), ArchonError> {
    let in_force = scopes(store)?;
    if in_force.is_empty() {
        return Ok(());
    }
    let flags = store.pause_state()?;
    let mut stale = Vec::new();
    for record in &in_force {
        let live = match &record.scope {
            Scope::Global => flags.global,
            Scope::Repo(repo) => flags.repos.contains(repo),
            Scope::Pipeline(name) => flags.pipelines.contains(name),
            Scope::Item(item) => match store.item(item) {
                Ok(found) => !found.state.is_terminal(),
                // History retention took the item: nothing of it is left to hold.
                Err(ArchonError::NotFound(_)) => false,
                Err(error) => return Err(error),
            },
        };
        if !live {
            stale.push(&record.scope);
        }
    }
    assert!(stale.len() <= in_force.len(), "only scopes that were read");
    for scope in stale {
        tracing::info!(scope = %scope.label(), "lifting a pause scope left with nothing to hold");
        super::record(store, &flags, Some((scope, false)))?;
    }
    Ok(())
}

/// Plan the reconciliation pass and mark the agents counted in its tally.
fn due(
    store: &Store,
    request: Option<(&Scope, bool)>,
) -> Result<BTreeMap<AetherAgentId, bool>, ArchonError> {
    let request = request.map(|(scope, paused)| (scope.label(), paused));
    let resumed_scope = request.as_ref().filter(|(_, paused)| !paused);
    let mut agents: BTreeMap<_, _> = entries(store)?
        .into_iter()
        .map(|entry| {
            let report =
                request.is_none() || resumed_scope.is_some_and(|(label, _)| entry.owes_lift(label));
            (entry.agent, report)
        })
        .collect();
    let in_force = scopes(store)?;
    if in_force.is_empty() {
        return Ok(agents);
    }
    for stage in store.live_stage_runs()? {
        let scopes = covering(store, &in_force, &stage)?;
        if scopes.is_empty() {
            continue;
        }
        let lead = stage.aether_agent.expect("a covered stage has a lead");
        let report = request
            .as_ref()
            .is_none_or(|(label, paused)| *paused && scopes.contains(label));
        *agents.entry(lead).or_default() |= report;
    }
    Ok(agents)
}

/// Take `agent` as far as Aether answers: each step is planned and stored
/// under the store lock, asked without it, and its answer stored again.
async fn settle(ctx: &DaemonContext, agent: &AetherAgentId) -> Result<Settled, ArchonError> {
    let led = ctx.store.lock().await.stage_run_by_agent(agent)?;
    // Rule 4: a wake of the stage holds this lock across its own Aether call.
    let _turn = match &led {
        Some(stage) => Some(turn_lock(ctx, &stage.id).await),
        None => None,
    };
    for asked in 0..=MAX_STEPS {
        let planned = plan(&mut *ctx.store.lock().await, agent)?;
        let Some(step) = planned else {
            return Ok(Settled::Done);
        };
        if let Some(refused) = waits_out(&step) {
            return Ok(Settled::Waiting(refused));
        }
        // The step planned after the last ask is stored for the next sweep.
        if asked == MAX_STEPS {
            break;
        }
        if let Some(result) = settle_step(ctx, agent, &step).await? {
            return Ok(result);
        }
    }
    Ok(Settled::Failed(
        "still being settled; the next sweep goes on".to_owned(),
    ))
}

/// Ask or recover one step. `None` continues planning in the same pass.
async fn settle_step(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    step: &Step,
) -> Result<Option<Settled>, ArchonError> {
    assert!(!step.key.is_empty(), "only a stored step is settled");
    assert!(step.receipt_recovery.is_none() || step.refused.is_none());
    if step.receipt_recovery == Some(ReceiptRecovery::ReadTree) {
        return Ok(recover_receipt(ctx, agent, step)
            .await?
            .map(Settled::Failed));
    }
    let answer = match step.op {
        Op::Pause => pause(ctx, agent, step).await,
        Op::Release => match release(ctx, agent, step).await {
            Ok(Released::Done) => Ok(Vec::new()),
            Ok(progress @ (Released::Changed | Released::Waits(_))) => {
                set_replay_phase(ctx, agent, step, ReceiptRecovery::Replay).await?;
                return Ok(match progress {
                    Released::Waits(why) => Some(Settled::Failed(why)),
                    _ => None,
                });
            }
            Err(error) => Err(error),
        },
    };
    let said = answered(&mut *ctx.store.lock().await, agent, step, answer)?;
    match said {
        Answer::Settled => Ok(None),
        Answer::ReadTree(why) => {
            tracing::debug!(%agent, key = %step.key, %why, "recovering an unreadable pause ledger receipt");
            Ok(None)
        }
        Answer::Unanswered(why) => Ok(Some(Settled::Failed(why))),
        Answer::Refused(why) => {
            let stopped = let_go_of_stopped(ctx, agent, step).await?;
            Ok((!stopped).then_some(Settled::Failed(why)))
        }
    }
}

/// Reserve the replay before sending it. Readable release progress leaves
/// it available while the tree still owes work.
async fn set_replay_phase(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    step: &Step,
    phase: ReceiptRecovery,
) -> Result<(), ArchonError> {
    if step.receipt_recovery != Some(ReceiptRecovery::Replay) {
        return Ok(());
    }
    let mut store = ctx.store.lock().await;
    let mut entry = load(&store, agent)?
        .ok_or_else(|| ArchonError::Corrupt(format!("agent hold of {agent} went mid-step")))?;
    let pending = entry.pending.as_mut().expect("the step asked is stored");
    assert_eq!(pending.key, step.key, "one pass at a time settles an agent");
    assert!(
        pending.receipt_recovery.is_some(),
        "the step has an unreadable receipt"
    );
    if pending.receipt_recovery == Some(phase) {
        return Ok(());
    }
    pending.receipt_recovery = Some(phase);
    save(&mut store, &entry, None)
}

/// After the replay, only the tree can settle an unreadable mutation reply.
async fn recover_receipt(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    step: &Step,
) -> Result<Option<String>, ArchonError> {
    assert_eq!(step.receipt_recovery, Some(ReceiptRecovery::ReadTree));
    let tree = match read_tree(ctx, agent).await {
        Ok(tree) => tree,
        Err(ArchonError::NotFound(_)) => TreePause::default(),
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            return Ok(Some(format!(
                "receipt {} is unreadable; cannot check the tree: {error}",
                step.key
            )));
        }
    };
    let mut store = ctx.store.lock().await;
    let mut entry = answer_entry(&store, agent, step)?;
    let mut pending = entry.pending.take().expect("the step asked is stored");
    if pending.op == Op::Release && still_owned(agent, &pending, &tree) {
        return Ok(Some(format!(
            "receipt {} is unreadable and the pause remains; operator action is needed",
            step.key
        )));
    }
    if pending.op == Op::Pause && !entry.scopes.is_empty() && !tree.unpaused.is_empty() {
        return Ok(Some(format!(
            "receipt {} is unreadable and some members are running; operator action is needed",
            step.key
        )));
    }
    let owns_pause = pending.op == Op::Pause && recover_paused(agent, &mut pending, &tree);
    let serial = confirmed(&store, &mut entry, &pending, owns_pause)?;
    finish_answer(&mut store, entry, &Answer::Settled, serial)?;
    Ok(None)
}

fn recover_paused(agent: &AetherAgentId, step: &mut Step, tree: &TreePause) -> bool {
    assert_eq!(step.op, Op::Pause, "only a pause records ownership");
    recheck_spared(agent, step, tree);
    let live = tree.paused.iter();
    let lead_stamp = tree.stamped.iter().filter(|member| member.agent == *agent);
    live.chain(lead_stamp)
        .any(|member| still_owned_member(agent, step, member))
}

/// A read has no keyed receipt. Its unreadable reply leaves the step pending.
async fn read_tree(ctx: &DaemonContext, agent: &AetherAgentId) -> Result<TreePause, ArchonError> {
    ctx.backend
        .tree_pause(agent)
        .await
        .map_err(|error| match error {
            ArchonError::Protocol(_) => ArchonError::Unavailable(format!(
                "the paused tree of {agent} could not be read: {error}"
            )),
            error => error,
        })
}

/// Ask the pause `step`. Before its first ask, and again after a refusal,
/// which applied nothing, what another's pause holds is read and stored; a
/// retry under a hold in place reads what another paused since.
async fn pause(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    step: &Step,
) -> Result<Vec<AetherAgentId>, ArchonError> {
    assert_eq!(step.op, Op::Pause, "only a pause is asked here");
    assert!(!step.key.is_empty(), "a step is keyed before it is asked");
    let first = step.spared.is_none() || step.refused.is_some();
    let entry = load(&*ctx.store.lock().await, agent)?;
    let refresh = !step.adopted && entry.is_some_and(|e| e.paused || e.foreign.is_some());
    if first || refresh {
        let tree = match read_tree(ctx, agent).await {
            Ok(tree) => tree,
            // An earlier ask may have applied: a read that failed refuses nothing.
            Err(error)
                if !first && !error.is_store() && !matches!(error, ArchonError::NotFound(_)) =>
            {
                return Err(ArchonError::Unavailable(format!(
                    "the tree of {agent} could not be read before its pause was asked again: {error}"
                )));
            }
            Err(error) => return Err(error),
        };
        spare(&mut *ctx.store.lock().await, agent, step, &tree)?;
    }
    set_replay_phase(ctx, agent, step, ReceiptRecovery::ReadTree).await?;
    let moved = ctx.backend.pause_tree(agent, &step.key).await?;
    settle_doubt(ctx, agent, step).await?;
    Ok(moved)
}

/// A pause in doubt (see [`Step::recheck`]) was answered: read the tree once.
/// With no member left running this read says what is another's, and
/// nothing is asked anew that could write over a pause made meanwhile.
async fn settle_doubt(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    step: &Step,
) -> Result<(), ArchonError> {
    let stored = load(&*ctx.store.lock().await, agent)?.and_then(|entry| entry.pending);
    let doubt = stored.is_some_and(|pending| pending.key == step.key && pending.recheck);
    if !doubt {
        return Ok(());
    }
    let tree = match read_tree(ctx, agent).await {
        Ok(tree) => tree,
        // Unread, the step stays pending: its retry replays and reads again,
        // and no fresh pause is asked that could write over another's.
        Err(error) if !error.is_store() => {
            return Err(ArchonError::Unavailable(format!(
                "the tree of {agent} could not be read after its pause was answered: {error}"
            )));
        }
        Err(error) => return Err(error),
    };
    if !tree.unpaused.is_empty() {
        return Ok(());
    }
    let mut store = ctx.store.lock().await;
    let mut entry = load(&store, agent)?
        .ok_or_else(|| ArchonError::Corrupt(format!("agent hold of {agent} went mid-step")))?;
    let pending = entry.pending.as_mut().expect("the step asked is stored");
    assert_eq!(pending.key, step.key, "one pass at a time settles an agent");
    assert_eq!(pending.op, Op::Pause, "only a pause is in doubt");
    recheck_spared(agent, pending, &tree);
    save(&mut store, &entry, None)
}

fn recheck_spared(agent: &AetherAgentId, step: &mut Step, tree: &TreePause) {
    assert_eq!(step.op, Op::Pause, "only a pause records what it spared");
    let spared = step
        .spared
        .as_deref()
        .expect("read before the pause was asked");
    let theirs = theirs_still(agent, spared, &step.rooted, tree);
    step.rooted = theirs.rooted;
    step.spared = Some(theirs.spared);
    step.recheck = false;
}

/// Store with `agent`'s pause step the members of `tree` it spares, and drop
/// its earlier refusal: the answer to the ask that follows may be lost.
fn spare(
    store: &mut Store,
    agent: &AetherAgentId,
    step: &Step,
    tree: &TreePause,
) -> Result<(), ArchonError> {
    let mut entry = load(store, agent)?
        .ok_or_else(|| ArchonError::Corrupt(format!("agent hold of {agent} went mid-step")))?;
    let known = (entry.paused).then(|| (entry.spared.clone(), entry.rooted.clone()));
    let pending = entry.pending.as_mut().expect("the step asked is stored");
    assert_eq!(pending.key, step.key, "one pass at a time settles an agent");
    assert_eq!(pending.op, Op::Pause, "only a pause spares");
    // A retry's earlier ask may have applied over what its own read spared:
    // that read, not the entry's, says what is another's.
    let retry = pending.spared.clone().filter(|_| pending.refused.is_none());
    assert!(
        retry.is_none() || !pending.adopted,
        "an adopted pause is never read again on a retry"
    );
    // Stored before the ask: a replay's answer may hide a member left running.
    pending.recheck |= retry.is_some();
    let theirs = match (&retry, &known) {
        (Some(spared), _) => theirs_still(agent, spared, &pending.rooted, tree),
        // Archon's earlier pause holds whatever else is paused.
        (None, Some((spared, rooted))) if !pending.adopted => {
            theirs_still(agent, spared, rooted, tree)
        }
        _ => theirs_at_first(agent, pending.adopted, tree),
    };
    pending.rooted = theirs.rooted;
    pending.spared = Some(theirs.spared);
    pending.refused = None;
    save(store, &entry, None)
}

/// The members of a tree another's pause holds.
struct Theirs {
    spared: Vec<AetherAgentId>,
    /// Those of `spared` a subtree pause rooted at another agent holds.
    rooted: Vec<AetherAgentId>,
}

/// Sort `tree` before Archon's own pause of `lead` holds any of it: every
/// paused member is another's, and of the ended those rooted in another's
/// subtree pause. An older archond's pause (`adopted`) is the lead's own.
fn theirs_at_first(lead: &AetherAgentId, adopted: bool, tree: &TreePause) -> Theirs {
    let stamps_name_a_root = tree.stamped.iter().all(|member| member.via.is_some());
    assert!(
        stamps_name_a_root,
        "only a subtree pause outlasts its agent"
    );
    let of_lead = |member: &PausedMember| member.via.as_ref() == Some(lead);
    // Another's subtree pause of the lead still holds the lead itself.
    let holds_lead = (tree.paused.iter()).any(|member| member.agent == *lead && of_lead(member));
    let another_s_lead = holds_lead && !adopted;
    let rooted =
        |member: &&PausedMember| member.via.is_some() && (!of_lead(member) || another_s_lead);
    let live = (tree.paused.iter()).filter(|member| !(adopted && of_lead(member)));
    // The lead's own pause that let go of the lead left a stamp no one keeps.
    let spared: Vec<&PausedMember> = live.chain(tree.stamped.iter().filter(rooted)).collect();
    assert!(
        !adopted || spared.iter().all(|member| !of_lead(member)),
        "what the older archond's pause holds is never another's"
    );
    Theirs {
        rooted: named(spared.iter().copied().filter(rooted)),
        spared: named(spared.iter().copied()),
    }
}

/// Sort `tree` under Archon's pause of `lead`, which stamped over how each of
/// `spared` was paused: those, and any paused since by another (one rooted
/// elsewhere or alone), are another's. One of `spared` not among `rooted`
/// that ended is not: the pause of it alone ended with it.
fn theirs_still(
    lead: &AetherAgentId,
    spared: &[AetherAgentId],
    rooted: &[AetherAgentId],
    tree: &TreePause,
) -> Theirs {
    assert!(
        rooted.iter().all(|member| spared.contains(member)),
        "only a spared member is rooted in another's pause"
    );
    let later = |member: &&PausedMember| member.via.as_ref() != Some(lead);
    let was = |member: &&PausedMember| spared.contains(&member.agent) || later(member);
    // How a member paused since is held shows; Archon's stamp hides the rest.
    let is_rooted = |member: &&PausedMember| match later(member) {
        true => member.via.is_some(),
        false => rooted.contains(&member.agent),
    };
    let ended = (tree.stamped.iter()).filter(|member| was(member) && is_rooted(member));
    let still: Vec<&PausedMember> = tree.paused.iter().filter(was).chain(ended).collect();
    assert!(
        still
            .iter()
            .all(|member| spared.contains(&member.agent) || later(member)),
        "a later read spares only the earlier spared and later pauses"
    );
    Theirs {
        rooted: named(still.iter().copied().filter(is_rooted)),
        spared: named(still.iter().copied()),
    }
}

/// The agents of `members`.
fn named<'a>(members: impl Iterator<Item = &'a PausedMember>) -> Vec<AetherAgentId> {
    members.map(|member| member.agent.clone()).collect()
}

/// How Archon's pause is lifted from a tree, as Aether shows the tree now.
#[derive(Debug, PartialEq, Eq)]
enum Lift {
    /// Every pause in it is Archon's and every member that can act is paused:
    /// one subtree resume, which also clears the stamps of the ended members.
    Tree,
    /// Each of `own` alone. `lead_stamped`: the lead ended under Archon's
    /// pause, whose stamp only the subtree resume lifts.
    Members {
        own: Vec<AetherAgentId>,
        lead_stamped: bool,
    },
}

/// Decide the lift of `lead`'s tree under the release `step`, whose spared
/// members Archon never resumes. Aether's subtree resume unpauses every
/// member, clears every stamp and lifts a provider suspension from a member
/// not paused, so it is sent only when none of that touches another's.
fn lift_of(lead: &AetherAgentId, step: &Step, tree: &TreePause) -> Lift {
    let spared = step.spared.as_deref().unwrap_or_default();
    // A pause not rooted at the lead came after Archon's, which it replaced.
    let later = |member: &&PausedMember| member.via.as_ref() != Some(lead);
    let theirs = |member: &&PausedMember| spared.contains(&member.agent) || later(member);
    // Only another's subtree pause keeps its stamp on a member that ended.
    let kept = |member: &&PausedMember| {
        later(member) || (theirs(member) && step.rooted.contains(&member.agent))
    };
    let lead_stamp = tree.stamped.iter().find(|member| member.agent == *lead);
    // The stamp of a pause rooted above the lead is that pause's, not Archon's.
    let above = lead_stamp.is_some_and(|stamp| stamp.via.as_ref() != Some(lead));
    let held = tree.paused.iter().any(|m| theirs(&m)) || tree.stamped.iter().any(|m| kept(&m));
    if !above && !held && tree.unpaused.is_empty() {
        return Lift::Tree;
    }
    let own: Vec<AetherAgentId> = (tree.paused.iter().filter(|m| !theirs(m)))
        .map(|member| member.agent.clone())
        .collect();
    let lead_stamped = lead_stamp.is_some_and(|stamp| !above && !kept(&stamp));
    assert!(
        own.iter().all(|member| !spared.contains(member)),
        "a spared member is never resumed"
    );
    assert!(
        !(lead_stamped && own.contains(lead)),
        "the lead ended or can act, not both"
    );
    Lift::Members { own, lead_stamped }
}

/// How far a release got.
#[derive(Debug, PartialEq, Eq)]
enum Released {
    Done,
    /// A member ended or was resumed between the read and its resume: what
    /// was read no longer holds, and an ended lead may now keep the stamp.
    Changed,
    /// Why it stays pending.
    Waits(String),
}

/// Lift Archon's pause under `step` from what Aether shows paused now (see
/// [`lift_of`]).
async fn release(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    step: &Step,
) -> Result<Released, ArchonError> {
    assert_eq!(step.op, Op::Release, "only a release resumes");
    let tree = read_tree(ctx, agent).await?;
    // A subtree resume sent applied unless Archon's pause still shows; one
    // that never applied is planned anew from the tree as it is now.
    if step.sent_tree && !still_owned(agent, step, &tree) {
        return Ok(Released::Done);
    }
    let (own, lead_stamped) = match lift_of(agent, step, &tree) {
        Lift::Tree => {
            if !step.sent_tree {
                sending_tree(&mut *ctx.store.lock().await, agent, step)?;
            }
            set_replay_phase(ctx, agent, step, ReceiptRecovery::ReadTree).await?;
            ctx.backend.resume_tree(agent, &step.key).await?;
            return Ok(Released::Done);
        }
        Lift::Members { own, lead_stamped } => (own, lead_stamped),
    };
    if !own.is_empty() {
        set_replay_phase(ctx, agent, step, ReceiptRecovery::ReadTree).await?;
        if resume_members(ctx, step, &own).await? {
            return Ok(Released::Changed);
        }
    }
    if lead_stamped {
        return Ok(Released::Waits(LEAD_WAITS.to_owned()));
    }
    // A helper delegated since the read was born under the pause: read again.
    let again = read_tree(ctx, agent).await?;
    let born = (again.paused.iter())
        .filter(|member| !own.contains(&member.agent))
        .any(|member| still_owned_member(agent, step, member));
    Ok(if born {
        Released::Changed
    } else {
        Released::Done
    })
}

/// Resume each of `own` alone under `step`; `true` when Aether refused one
/// that ended or was resumed since the read, so the tree is read again.
async fn resume_members(
    ctx: &DaemonContext,
    step: &Step,
    own: &[AetherAgentId],
) -> Result<bool, ArchonError> {
    assert_eq!(step.op, Op::Release, "only a release resumes");
    let spared = step.spared.as_deref().unwrap_or_default();
    assert!(
        own.iter().all(|m| !spared.contains(m)),
        "a spared member is never resumed"
    );
    let mut changed = false;
    let mut unreadable = None;
    for member in own {
        let key = format!("{}:{member}", step.key);
        assert!(key.len() <= 200, "Aether takes a key of at most 200 bytes");
        match ctx.backend.resume_paused(member, &key).await {
            Ok(()) => {}
            Err(ArchonError::Invalid(_) | ArchonError::NotFound(_)) => changed = true,
            Err(error @ ArchonError::Protocol(_)) => {
                unreadable.get_or_insert(error);
            }
            Err(error) if error.is_store() => return Err(error),
            Err(error) => {
                return Err(match unreadable {
                    Some(receipt) => receipt.with_detail(&format!("resume of {member}: {error}")),
                    None => error,
                });
            }
        }
    }
    unreadable.map_or(Ok(changed), Err)
}

/// Store that `agent`'s release `step` is sent as one subtree resume, before
/// it is: a lost answer is then asked for again as that, under its key.
fn sending_tree(store: &mut Store, agent: &AetherAgentId, step: &Step) -> Result<(), ArchonError> {
    let mut entry = load(store, agent)?
        .ok_or_else(|| ArchonError::Corrupt(format!("agent hold of {agent} went mid-step")))?;
    let pending = entry.pending.as_mut().expect("the step asked is stored");
    assert_eq!(pending.key, step.key, "one pass at a time settles an agent");
    assert_eq!(pending.op, Op::Release, "only a release resumes a tree");
    pending.sent_tree = true;
    save(store, &entry, None)
}

/// Record which pause holds the tree and preserve the members the step spares.
fn took(entry: &mut Entry, step: &Step, owns_pause: bool) {
    assert_eq!(step.op, Op::Pause, "only a pause takes a tree");
    let mut spared = (step.spared.clone()).expect("read before the pause was asked");
    let holds = step.adopted || entry.paused || owns_pause;
    if !holds && spared.is_empty() {
        // Another paused the tree between the read and the pause: all theirs.
        spared.push(entry.agent.clone());
    }
    entry.paused = holds;
    entry.adopted |= step.adopted;
    entry.foreign = (!spared.is_empty()).then(archon_core::now);
    if step.recheck {
        // A member it may not have taken runs: the pause is asked anew at once.
        let due = archon_core::now() - chrono::Duration::seconds(REFUSED_RETRY_SECS);
        entry.foreign = Some(due);
    }
    entry.rooted = (step.rooted.iter().filter(|member| spared.contains(member)))
        .cloned()
        .collect();
    entry.spared = spared;
    assert!(
        entry.paused || entry.foreign.is_some(),
        "held by one of the two"
    );
}

/// The refusal a step waits out before Aether is asked again.
fn waits_out(step: &Step) -> Option<String> {
    let refused = step.refused.as_ref()?;
    let since = archon_core::now() - step.asked;
    assert!(step.tries > 0, "a refusal answers a step that was asked");
    let waiting = since < chrono::Duration::seconds(REFUSED_RETRY_SECS);
    waiting.then(|| format!("Aether refused: {refused}"))
}

/// Whether the release Aether refused is of an agent that stopped, with
/// nothing of Archon's pause left in its tree: then its entry lets go.
async fn let_go_of_stopped(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
    step: &Step,
) -> Result<bool, ArchonError> {
    if step.op != Op::Release || !ctx.backend.is_stopped(agent).await? {
        return Ok(false);
    }
    // The lead tells nothing of its helpers; a tree that cannot be read keeps the release.
    match read_tree(ctx, agent).await {
        Ok(tree) if still_owned(agent, step, &tree) => return Ok(false),
        Ok(_) | Err(ArchonError::NotFound(_)) => {}
        Err(error) => return Err(error),
    }
    let mut store = ctx.store.lock().await;
    let Some(mut entry) = load(&store, agent)? else {
        return Ok(true);
    };
    assert_eq!(
        entry.pending.as_ref().map(|pending| &pending.key),
        Some(&step.key),
        "one pass at a time settles an agent"
    );
    entry.pending = None;
    released(&mut entry);
    // A scope put back meanwhile holds it again: the pass goes on to plan its pause.
    if !entry.pause_held() {
        let_go(&mut store, &mut entry)?;
    }
    save(&mut store, &entry, None)?;
    Ok(true)
}

/// Whether `tree` still shows Archon's pause of `lead` under the release
/// `step`: a member it holds that can act, or the lead's own stamp.
fn still_owned(lead: &AetherAgentId, step: &Step, tree: &TreePause) -> bool {
    assert_eq!(step.op, Op::Release, "only a release is let go");
    assert!(
        tree.stamped.iter().all(|member| member.via.is_some()),
        "a stamp names the root of its subtree pause"
    );
    let held = (tree.paused.iter()).any(|member| still_owned_member(lead, step, member));
    let stamped = !step.rooted.contains(lead)
        && tree
            .stamped
            .iter()
            .any(|m| m.agent == *lead && m.via.as_ref() == Some(lead));
    held || stamped
}

/// Whether paused `member` is held by Archon's pause of `lead` that the
/// release `step` lifts: rooted at the lead, and spared by none.
fn still_owned_member(lead: &AetherAgentId, step: &Step, member: &PausedMember) -> bool {
    let spared = step.spared.as_deref().unwrap_or_default();
    member.via.as_ref() == Some(lead) && !spared.contains(&member.agent)
}

/// Clear the quota note and restart the wake and decision windows on release.
fn let_go(store: &mut Store, entry: &mut Entry) -> Result<(), ArchonError> {
    assert!(
        !entry.pause_held(),
        "only an agent no pause holds is let go"
    );
    entry.quota = false;
    wake::restart_retry_window(store, &entry.stage, &entry.agent)?;
    text_end::extend_window(store, &entry.stage)
}

/// The step `agent` needs now, stored before it is returned; `None` when the
/// ledger and Aether agree.
fn plan(store: &mut Store, agent: &AetherAgentId) -> Result<Option<Step>, ArchonError> {
    let led = (store.stage_run_by_agent(agent)?).filter(|s| s.state == StageState::Running);
    let wanted = wanted(store, led.as_ref())?;
    let entry = match (load(store, agent)?, &led) {
        (Some(entry), _) => entry,
        (None, Some(stage)) if !wanted.is_empty() => {
            Entry::new(stage, agent, store.run(&stage.run)?.item)
        }
        (None, _) => return Ok(None),
    };
    match &led {
        Some(stage) if !wanted.is_empty() => plan_hold(store, entry, stage, wanted),
        _ => plan_release(store, entry, led.is_some()),
    }
}

/// Keep `stage`'s lead under the scopes `wanted`: a tree neither paused nor
/// being asked gets a pause step, keyed and stored here.
fn plan_hold(
    store: &mut Store,
    mut entry: Entry,
    stage: &StageRun,
    wanted: Vec<String>,
) -> Result<Option<Step>, ArchonError> {
    assert!(!wanted.is_empty(), "a held stage has a scope covering it");
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(&entry.agent),
        "an entry is of its stage's lead"
    );
    let before = entry.clone();
    fold(&mut entry, wanted);
    entry.stage = stage.id.clone();
    entry.stage_id = stage.stage_id.clone();
    let mut serial = None;
    // A root another's pause holds is asked for again once that wait is over.
    let wait = chrono::Duration::seconds(REFUSED_RETRY_SECS);
    let waits = |at: Timestamp| archon_core::now() - at < wait;
    let whole = entry.paused && entry.foreign.is_none();
    if entry.pending.is_none() && !whole && !entry.foreign.is_some_and(waits) {
        let next = next_serial(store)?;
        entry.task = stage.aether_task.clone();
        entry.pending = Some(Step::new(Op::Pause, &entry.agent, next));
        serial = Some(next);
    }
    if entry != before || serial.is_some() {
        save(store, &entry, serial)?;
    }
    Ok(entry.pending)
}

/// The labels of the scopes in force now covering `led`, the running stage
/// an agent leads: none for an agent that leads none.
fn wanted(store: &Store, led: Option<&StageRun>) -> Result<Vec<String>, ArchonError> {
    let Some(stage) = led else {
        return Ok(Vec::new());
    };
    assert!(stage.aether_agent.is_some(), "a led stage names its lead");
    covering(store, &scopes(store)?, stage)
}

/// Make `wanted` the scopes holding `entry`. With none left, those it held
/// are owed their lift; one wanted again owes none.
fn fold(entry: &mut Entry, wanted: Vec<String>) {
    let scopes = std::mem::take(&mut entry.scopes);
    if wanted.is_empty() {
        for label in scopes {
            if !entry.lifted.contains(&label) {
                entry.lifted.push(label);
            }
        }
    }
    entry.lifted.retain(|label| !wanted.contains(label));
    entry.scopes = wanted;
    assert!(
        entry
            .scopes
            .iter()
            .all(|label| !entry.lifted.contains(label)),
        "a scope in force is never owed its lift"
    );
}

/// Store the release `entry`'s tree is owed now that no scope holds it, with
/// the serial its key took; none for a tree Archon's pause does not hold.
fn owe_release(store: &Store, entry: &mut Entry) -> Result<Option<u64>, ArchonError> {
    assert!(
        entry.scopes.is_empty(),
        "only a tree no scope holds is released"
    );
    // A pause asked anew beside another's is answered first (rule 3): it may
    // have taken what the other let go of, and its answer says what to resume.
    if entry.pending.is_some() {
        return Ok(None);
    }
    entry.foreign = None;
    if !entry.paused {
        return Ok(None);
    }
    let next = next_serial(store)?;
    let mut step = Step::new(Op::Release, &entry.agent, next);
    step.spared = Some(entry.spared.clone());
    step.rooted = entry.rooted.clone();
    entry.pending = Some(step);
    Ok(Some(next))
}

/// Let go of an agent no scope covers: a pending step first (rule 3), then
/// one release step, and none for an agent Archon never paused (rule 2).
fn plan_release(
    store: &mut Store,
    mut entry: Entry,
    running: bool,
) -> Result<Option<Step>, ArchonError> {
    let before = entry.clone();
    fold(&mut entry, Vec::new());
    // A pause Aether refused applied nothing: none is left to confirm.
    let refused = |step: &Step| step.op == Op::Pause && step.refused.is_some();
    if entry.pending.as_ref().is_some_and(refused) {
        entry.pending = None;
    }
    let serial = owe_release(store, &mut entry)?;
    if entry.pending.is_none() {
        entry.spared.clear();
        entry.rooted.clear();
        entry.lifted.clear();
    }
    if !entry.pause_held() && (before.pause_held() || entry.quota) {
        let_go(store, &mut entry)?;
    }
    if !running && entry.pending.is_none() {
        // What an ended stage's lead was blocked for went with it.
        entry.inspection = None;
    }
    assert!(
        entry.pending.is_some() || !entry.paused,
        "a paused tree has its release step"
    );
    if entry != before || serial.is_some() {
        save(store, &entry, serial)?;
    }
    Ok(entry.pending)
}

/// Archon's pause of `entry`'s tree is lifted: nothing of it is left to resume.
fn released(entry: &mut Entry) {
    assert!(entry.pending.is_none(), "its release step is answered");
    entry.paused = false;
    entry.adopted = false;
    entry.spared.clear();
    entry.rooted.clear();
    entry.lifted.clear();
}

fn answer_entry(store: &Store, agent: &AetherAgentId, step: &Step) -> Result<Entry, ArchonError> {
    let mut entry = load(store, agent)?
        .ok_or_else(|| ArchonError::Corrupt(format!("agent hold of {agent} went mid-step")))?;
    let pending = entry.pending.as_ref().expect("the step asked is stored");
    assert_eq!(pending.key, step.key, "one pass at a time settles an agent");
    assert_eq!(pending.op, step.op, "the same operation is being settled");
    let led = store.stage_run_by_agent(agent)?;
    fold(&mut entry, wanted(store, led.as_ref())?);
    Ok(entry)
}

/// Store Aether's `answer` to `step`, and say what it came to.
fn answered(
    store: &mut Store,
    agent: &AetherAgentId,
    step: &Step,
    answer: Result<Vec<AetherAgentId>, ArchonError>,
) -> Result<Answer, ArchonError> {
    let mut entry = answer_entry(store, agent, step)?;
    let pending = entry.pending.as_mut().expect("the step asked is stored");
    pending.asked = archon_core::now();
    pending.tries = pending.tries.saturating_add(1);
    let asked = pending.clone();
    let replay_pending = asked.receipt_recovery == Some(ReceiptRecovery::Replay);
    let mut serial = None;
    let said = match answer {
        Ok(moved) => {
            entry.pending = None;
            serial = confirmed(store, &mut entry, &asked, !moved.is_empty())?;
            Answer::Settled
        }
        Err(error) if error.is_store() => return Err(error),
        Err(error) if asked.receipt_recovery == Some(ReceiptRecovery::ReadTree) => {
            return Ok(Answer::ReadTree(error.to_string()));
        }
        Err(error @ ArchonError::Protocol(_)) => {
            pending.receipt_recovery = Some(ReceiptRecovery::Replay);
            pending.refused = None;
            Answer::Unanswered(format!(
                "Aether receipt {} could not be read: {error}",
                step.key
            ))
        }
        Err(ArchonError::NotFound(_)) if step.op == Op::Release => {
            entry.pending = None;
            released(&mut entry);
            Answer::Settled
        }
        // Before the replay is reserved, a failed read cannot refuse the mutation.
        Err(error) if replay_pending || wake::unanswered(&error) => Answer::Unanswered(format!(
            "Aether gave no answer ({error}); archond asks again under the same key"
        )),
        // What the older archond paused stays Archon's to lift, whatever this came to.
        Err(_) if asked.adopted && asked.spared.is_some() => {
            entry.pending = None;
            took(&mut entry, &asked, false);
            Answer::Settled
        }
        // A refused pause was never Archon's: with no scope left it goes, unresumed.
        Err(_) if step.op == Op::Pause && entry.scopes.is_empty() => {
            entry.pending = None;
            Answer::Settled
        }
        Err(refusal) => {
            pending.refused = Some(refusal.to_string());
            Answer::Refused(format!("Aether refused: {refusal}"))
        }
    };
    finish_answer(store, entry, &said, serial)?;
    Ok(said)
}

fn finish_answer(
    store: &mut Store,
    mut entry: Entry,
    said: &Answer,
    serial: Option<u64>,
) -> Result<(), ArchonError> {
    let serial = owed(store, &mut entry, said, serial)?;
    if !entry.pause_held() {
        let_go(store, &mut entry)?;
    }
    save(store, &entry, serial)
}

/// What `entry` owes under the scopes it holds now, once `said` is stored
/// with the pause `asked_anew`: with none left, the release of its tree.
/// The serial the new step took is returned.
fn owed(
    store: &Store,
    entry: &mut Entry,
    said: &Answer,
    asked_anew: Option<u64>,
) -> Result<Option<u64>, ArchonError> {
    if entry.scopes.is_empty() {
        assert!(
            asked_anew.is_none(),
            "a pause is asked anew only under a scope"
        );
        return owe_release(store, entry);
    }
    if matches!(said, Answer::Settled) {
        // A pause that stands under a scope in force owes no earlier lift.
        entry.lifted.clear();
    }
    Ok(asked_anew)
}

/// Record the observed result under the current scopes. A pause in doubt
/// that left a member running is re-planned here with a new serial.
fn confirmed(
    store: &Store,
    entry: &mut Entry,
    step: &Step,
    owns_pause: bool,
) -> Result<Option<u64>, ArchonError> {
    assert!(entry.pending.is_none(), "the step is answered");
    if step.op == Op::Release {
        released(entry);
        return Ok(None);
    }
    took(entry, step, owns_pause);
    // With no scope left its release is owed instead (see `answered`).
    if !step.recheck || entry.scopes.is_empty() {
        return Ok(None);
    }
    assert!(entry.foreign.is_some(), "a pause asked anew is a refresh");
    let next = next_serial(store)?;
    entry.pending = Some(Step::new(Op::Pause, &entry.agent, next));
    Ok(Some(next))
}
