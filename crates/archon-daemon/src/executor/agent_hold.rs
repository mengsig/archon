//! The pause ledger: one durable record per stage agent of what holds it.
//!
//! **Scopes.** An item pause, a pipeline pause, a repository pause with
//! `hard` and the operator's global `--hard` pause are *pause scopes*. Each is
//! one `pause_scope:` record, written in the same store transaction as the
//! dispatch flag it comes with and before Aether is asked anything, so a pause
//! cut short still knows what it holds. A pause scope covers every running
//! stage of the items it names. An inspection block and a quota hold are
//! *observed holds*: Aether holds the agent and Archon records that it does,
//! so that their own lifts wait for the pause.
//!
//! **Entries.** `agent_hold:{agent}` lists the pause scopes covering the stage
//! the agent leads, whether Aether acknowledged Archon's pause of its tree,
//! the Aether task the stage was on, and at most one pending step: a pause or
//! a release with the idempotency key minted for that step, stored before
//! Aether is asked. A lost answer is retried under the stored key. An
//! unreadable answer gets one replay before reconciliation switches to tree
//! reads. The entry also names the scopes lifted while their release is
//! still owed: a resume retried after one Aether left unanswered asks again.
//!
//! **Rules.**
//! 1. [`reconcile`] alone pauses and resumes trees. It runs after every scope
//!    change and in every sweep, one pass at a time, and derives each agent's
//!    next step from the scopes in force and its entry: a stage that starts
//!    under a pause, ends under one, or whose step a restart cut short needs
//!    no other path and is never asked twice under two keys. The write that
//!    stores Aether's answer to a step takes in the scopes in force by then:
//!    with none left the release owed is stored with it, and a scope in
//!    force leaves no earlier lift owed.
//! 2. A tree is paused while at least one pause scope covers its stage, and
//!    resumed once, when the last one lets go, and only if the entry says
//!    Aether acknowledged Archon's pause. Aether's subtree pause also takes
//!    over a member someone else paused, and its answer does not tell the two
//!    apart. So Archon reads which members are paused, beneath archived
//!    helpers too, before it first asks a pause and stores them with the
//!    step: those are *spared*, never resumed by Archon, and while the pause
//!    holds it is asked anew every minute for what the other let go of. Such
//!    an ask retried may have applied over what its own read spared: the
//!    retry reads the tree again against that read, not the entry's. Only
//!    once such an ask is answered does the tree show what it took, so it is
//!    read again: a member then running has the pause asked anew at once.
//!    A tree the retry cannot read keeps the step pending.
//!
//!    A member that ended keeps the stamp of a subtree pause, never a pause
//!    of it alone. Its stamp is another's, and it is spared, only when that
//!    subtree pause is *rooted* at another agent, or at the lead while it
//!    still holds the lead. The lead's own subtree pause that no longer holds
//!    the lead left a stamp no one keeps, such as one an earlier release of
//!    Archon's that resumed the members one by one could not clear. And a
//!    spared member not so rooted that a later read finds ended is spared no
//!    longer: the pause another made of it ended with it. A member a later
//!    read finds paused alone or rooted elsewhere is another's from then on,
//!    rooted as that read shows it.
//!
//!    Archon reads the tree again before any resume. Aether's subtree resume
//!    unpauses every member, lifts a provider suspension from one that is not
//!    paused, and alone clears the pause Aether keeps on a member that ended:
//!    a wake brings a lead that ended under the pause back paused. So a tree
//!    is resumed whole only when every pause in it is Archon's and every
//!    member that can still act is paused, also when none can act any more.
//!    Otherwise each member Archon's pause holds, rooted at the lead and not
//!    spared, is resumed alone: a pause rooted elsewhere came after Archon's
//!    and stays. The tree is read again when Aether refuses one that ended
//!    meanwhile, and after the resumes: a helper delegated meanwhile was born
//!    under the pause, and the release holds until none is left. A lead that
//!    ended under Archon's pause then keeps the release pending, read again
//!    every sweep, until the tree can be resumed whole. A spared member that
//!    ended stands in its way only if it is rooted in another's subtree
//!    pause: the stamp any other keeps is the one Archon's own pause wrote
//!    over it.
//!
//!    The hard pause an archond before 1.7.2 left has no record of what it
//!    paused. Archon takes as that pause the members the lead's own subtree
//!    pause holds, the only shape it leaves, and spares every other one. A
//!    subtree pause of the same lead by someone else looks the same and is
//!    lifted with it: the one pause Archon cannot tell from its own.
//! 3. A release that finds its pause unanswered asks that pause again under
//!    its key first, one asked anew beside another's pause included.
//!    Acknowledged, it is resumed; refused (the agent ended), it is dropped
//!    with no resume. A subtree resume is stored as sent before it is sent.
//!    A tree that shows none of Archon's pause after it settles it; one that
//!    still does never had it applied, and is lifted anew as the tree is now.
//!    A refused release lets go only of a lead that stopped and whose whole
//!    tree, read anew, shows nothing of Archon's pause.
//! 4. A pause and a wake of one stage hold its turn lock in turn. While a
//!    pause holds a stage no wake is decided, sent or committed for it, and
//!    its decision window, stall watchdog, inspection clear and quota release
//!    wait. An agent that ended its turn has nothing running to pause: only
//!    those waits hold it.
//! 5. The store lock is never held across an Aether call.

mod reconcile;

use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::id::{QueueItemId, RepoId, StageRunId};
use archon_core::protocol::{AgentHoldState, PausedAgent};
use archon_core::queue::PauseState;
use archon_core::run::{StageRun, StageState};
use archon_queue::Store;
use serde::{Deserialize, Serialize};

pub(crate) use reconcile::{Tally, reconcile, reconcile_scope};

const SCOPE_PREFIX: &str = "pause_scope:";
const ENTRY_PREFIX: &str = "agent_hold:";
/// The last number given to a step or an inspection block: none is reused.
const SERIAL_KEY: &str = "agent_hold_serial";
/// Set by an archond before 1.7.2 while `pause --hard` held agents paused,
/// with no list of them: read as the hard global scope until it is lifted.
const LEGACY_HARD_KEY: &str = "global_pause_hard";
const INSPECTION: &str = "inspection";
const QUOTA: &str = "quota hold";
const FOREIGN: &str = "a pause in Aether that is not Archon's";
const LEGACY: &str = "the hard pause of an archond before 1.7.2";

/// A pause that holds the agents of the running stages it covers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    Global,
    Repo(RepoId),
    Pipeline(String),
    Item(QueueItemId),
}

impl Scope {
    fn key(&self) -> String {
        match self {
            Self::Global => format!("{SCOPE_PREFIX}global"),
            Self::Repo(repo) => format!("{SCOPE_PREFIX}repo:{repo}"),
            Self::Pipeline(name) => format!("{SCOPE_PREFIX}pipeline:{name}"),
            Self::Item(item) => format!("{SCOPE_PREFIX}item:{item}"),
        }
    }

    /// How status and a refusal name the scope.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Global => "hard global".to_owned(),
            Self::Repo(repo) => format!("hard repo {repo}"),
            Self::Pipeline(name) => format!("pipeline {name}"),
            Self::Item(item) => format!("item {item}"),
        }
    }

    fn covers(&self, item: &QueueItemId, pipeline: &str, repo: Option<&RepoId>) -> bool {
        match self {
            Self::Global => true,
            Self::Repo(held) => repo == Some(held),
            Self::Pipeline(name) => name == pipeline,
            Self::Item(held) => held == item,
        }
    }
}

/// A pause scope in force, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ScopeRecord {
    scope: Scope,
    since: Timestamp,
}

/// A pause or a release of one tree: asked under `key` until Aether answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Step {
    op: Op,
    key: String,
    at: Timestamp,
    /// When Aether was last asked.
    asked: Timestamp,
    /// How often Aether was asked.
    tries: u32,
    /// Recovery from an unreadable keyed mutation reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipt_recovery: Option<ReceiptRecovery>,
    /// Aether's last refusal, if it gave one.
    refused: Option<String>,
    /// The members another's pause holds, never resumed. A pause reads them
    /// before it is first asked (`None` until then); a release has its entry's.
    spared: Option<Vec<AetherAgentId>>,
    /// Those of `spared` a subtree pause rooted at another agent holds: only
    /// such a pause keeps its stamp on an agent that ended, and stays theirs.
    #[serde(default)]
    rooted: Vec<AetherAgentId>,
    /// A pause of a tree an archond before 1.7.2 paused with no record of it.
    adopted: bool,
    /// A release sent as one subtree resume, stored before it was sent: a
    /// tree that then shows none of Archon's pause has had it applied.
    #[serde(default)]
    sent_tree: bool,
    /// A pause under a hold in place read again on a retry, whose earlier ask
    /// may have applied: once answered, the tree is read again, and a member
    /// it shows running has the pause asked anew at once.
    #[serde(default)]
    recheck: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReceiptRecovery {
    Replay,
    ReadTree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Op {
    Pause,
    Release,
}

/// What holds one stage agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    agent: AetherAgentId,
    stage: StageRunId,
    item: QueueItemId,
    stage_id: String,
    /// The Aether task the stage was on when its pause was asked.
    task: Option<AetherTaskId>,
    /// The pause scopes covering the stage, by label.
    scopes: Vec<String>,
    /// The scopes lifted while their pause or release is still owed, by
    /// label: a retried resume of one finds what it has yet to settle.
    #[serde(default)]
    lifted: Vec<String>,
    /// Aether acknowledged Archon's pause of the tree, not yet released.
    paused: bool,
    /// The members another's pause held before Archon's: never resumed by Archon.
    spared: Vec<AetherAgentId>,
    /// Those of `spared` under another's subtree pause (see [`Step::rooted`]).
    #[serde(default)]
    rooted: Vec<AetherAgentId>,
    /// When Archon last found such members: the pause is asked anew a minute
    /// on, or at once when a pause in doubt left a member running.
    foreign: Option<Timestamp>,
    /// The pause was taken over from an archond before 1.7.2.
    adopted: bool,
    pending: Option<Step>,
    /// The open inspection block's own id, which keys its clear.
    inspection: Option<String>,
    /// A quota release of a reviewer in the tree waits for the pause.
    quota: bool,
    since: Timestamp,
}

impl Entry {
    fn new(stage: &StageRun, agent: &AetherAgentId, item: QueueItemId) -> Self {
        assert_eq!(stage.aether_agent.as_ref(), Some(agent), "the stage's lead");
        Self {
            agent: agent.clone(),
            stage: stage.id.clone(),
            item,
            stage_id: stage.stage_id.clone(),
            task: stage.aether_task.clone(),
            scopes: Vec::new(),
            lifted: Vec::new(),
            paused: false,
            spared: Vec::new(),
            rooted: Vec::new(),
            foreign: None,
            adopted: false,
            pending: None,
            inspection: None,
            quota: false,
            since: archon_core::now(),
        }
    }

    /// Whether a pause holds the agent or is still being lifted from it.
    fn pause_held(&self) -> bool {
        !self.scopes.is_empty() || self.paused || self.pending.is_some()
    }

    fn owes_lift(&self, label: &str) -> bool {
        self.pause_held()
            && self
                .lifted
                .iter()
                .chain(&self.scopes)
                .any(|held| held == label)
    }

    /// Whether nothing is left to record: the entry goes.
    fn idle(&self) -> bool {
        !self.pause_held() && self.inspection.is_none() && !self.quota
    }

    fn state(&self) -> AgentHoldState {
        match &self.pending {
            Some(step) if step.op == Op::Release => AgentHoldState::Resuming,
            Some(step) if step.refused.is_some() => AgentHoldState::Refused,
            Some(_) => AgentHoldState::Pausing,
            None if self.paused || self.foreign.is_some() => AgentHoldState::Paused,
            // Between two steps of one pass, as a status read may find it.
            None => AgentHoldState::Pausing,
        }
    }
}

fn entry_key(agent: &AetherAgentId) -> String {
    format!("{ENTRY_PREFIX}{agent}")
}

fn load(store: &Store, agent: &AetherAgentId) -> Result<Option<Entry>, ArchonError> {
    let key = entry_key(agent);
    store
        .kv_get(&key)?
        .map(|raw| decode_entry(&key, &raw))
        .transpose()
}

fn decode_entry(key: &str, raw: &str) -> Result<Entry, ArchonError> {
    let entry: Entry =
        serde_json::from_str(raw).map_err(|e| ArchonError::Corrupt(format!("{key}: {e}")))?;
    let expected = entry_key(&entry.agent);
    if expected != key {
        return Err(ArchonError::Corrupt(format!(
            "{key}: agent hold belongs under {expected}"
        )));
    }
    Ok(entry)
}

fn entries(store: &Store) -> Result<Vec<Entry>, ArchonError> {
    store
        .kv_prefix(ENTRY_PREFIX)?
        .into_iter()
        .map(|(key, raw)| decode_entry(&key, &raw))
        .collect()
}

/// Write `entry`, or remove it once nothing holds its agent, with the serial
/// a new step or block id took in the same transaction.
fn save(store: &mut Store, entry: &Entry, serial: Option<u64>) -> Result<(), ArchonError> {
    assert!(
        entry
            .pending
            .as_ref()
            .is_none_or(|step| !step.key.is_empty()),
        "a step is keyed before it is stored"
    );
    let pausing = entry.pending.as_ref().is_some_and(|s| s.op == Op::Pause);
    assert!(
        !(pausing && entry.paused && entry.foreign.is_none()),
        "an acknowledged pause of the whole tree is no longer pending"
    );
    let key = entry_key(&entry.agent);
    let serial = serial.map(|serial| serial.to_string());
    let mut set: Vec<(&str, &str)> = Vec::new();
    if let Some(serial) = &serial {
        set.push((SERIAL_KEY, serial.as_str()));
    }
    if entry.idle() {
        return store.kv_update(&set, &[key.as_str()]);
    }
    let raw = serde_json::to_string(entry)?;
    set.push((key.as_str(), raw.as_str()));
    store.kv_update(&set, &[])
}

/// The next serial: stored by [`save`] with the entry that uses it.
fn next_serial(store: &Store) -> Result<u64, ArchonError> {
    let last = match store.kv_get(SERIAL_KEY)? {
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|e| ArchonError::Corrupt(format!("{SERIAL_KEY} {raw:?}: {e}")))?,
        None => 0,
    };
    last.checked_add(1)
        .ok_or_else(|| ArchonError::Corrupt(format!("{SERIAL_KEY} overflowed")))
}

/// The pause scopes in force, oldest first.
fn scopes(store: &Store) -> Result<Vec<ScopeRecord>, ArchonError> {
    let mut found = Vec::new();
    for (key, raw) in store.kv_prefix(SCOPE_PREFIX)? {
        let record: ScopeRecord =
            serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("{key}: {e}")))?;
        let expected = record.scope.key();
        if expected != key {
            return Err(ArchonError::Corrupt(format!(
                "{key}: pause scope belongs under {expected}"
            )));
        }
        found.push(record);
    }
    let legacy = store.kv_get(LEGACY_HARD_KEY)?.is_some_and(|v| v == "1");
    if legacy && !found.iter().any(|record| record.scope == Scope::Global) {
        found.push(ScopeRecord {
            scope: Scope::Global,
            since: archon_core::now(),
        });
    }
    found.sort_by_key(|record| record.since);
    Ok(found)
}

/// Take up the hard pause an archond before 1.7.2 left, in one write: its
/// scope, and a pause step for each running lead, whose tree it may have paused.
pub(crate) fn adopt_legacy(store: &mut Store) -> Result<(), ArchonError> {
    if store.kv_get(LEGACY_HARD_KEY)?.is_none_or(|v| v != "1") {
        return Ok(());
    }
    let first = next_serial(store)?;
    let mut serial = first;
    let mut writes = vec![(SERIAL_KEY.to_owned(), String::new())];
    for stage in store.live_stage_runs()? {
        let lead = stage.aether_agent.as_ref();
        let Some(lead) = lead.filter(|_| stage.state == StageState::Running) else {
            continue;
        };
        let mut entry = match load(store, lead)? {
            // Only what waits on that pause is recorded yet: a block, a quota hold.
            Some(entry) if !entry.pause_held() => entry,
            Some(_) => continue,
            None => Entry::new(&stage, lead, store.run(&stage.run)?.item),
        };
        entry.scopes = vec![Scope::Global.label()];
        let mut step = Step::new(Op::Pause, lead, serial);
        step.adopted = true;
        entry.pending = Some(step);
        writes.push((entry_key(lead), serde_json::to_string(&entry)?));
        serial += 1;
    }
    let scope = Scope::Global;
    if store.kv_get(&scope.key())?.is_none() {
        let since = archon_core::now();
        let raw = serde_json::to_string(&ScopeRecord { scope, since })?;
        writes.push((Scope::Global.key(), raw));
    }
    assert!(serial >= first && first >= 1, "serials only grow");
    writes[0].1 = (serial - 1).to_string();
    let set: Vec<(&str, &str)> = (writes.iter())
        .map(|(key, raw)| (key.as_str(), raw.as_str()))
        .collect();
    store.kv_update(&set, &[LEGACY_HARD_KEY])
}

/// Whether `scope` is in force.
pub(crate) fn in_force(store: &Store, scope: &Scope) -> Result<bool, ArchonError> {
    Ok(scopes(store)?.iter().any(|record| record.scope == *scope))
}

/// Whether a lift of `scope` still owes an agent its pause's settling: a
/// resume of it that Aether has not answered yet, so a retry asks again.
pub(crate) fn lifting(store: &Store, scope: &Scope) -> Result<bool, ArchonError> {
    let label = scope.label();
    Ok(entries(store)?.iter().any(|entry| entry.owes_lift(&label)))
}

/// Write the dispatch pause `state` and put `scope` in force (`held`) or
/// lift it, in one transaction: a crash keeps both or neither.
pub(crate) fn record(
    store: &mut Store,
    state: &PauseState,
    scope: Option<(&Scope, bool)>,
) -> Result<(), ArchonError> {
    let Some((scope, held)) = scope else {
        return store.set_pause_state(state);
    };
    let key = scope.key();
    if !held {
        let legacy = (*scope == Scope::Global).then_some(LEGACY_HARD_KEY);
        let delete: Vec<&str> = std::iter::once(key.as_str()).chain(legacy).collect();
        return store.set_pause_state_with(state, &[], &delete);
    }
    if in_force(store, scope)? && store.kv_get(&key)?.is_some() {
        return store.set_pause_state(state);
    }
    let raw = serde_json::to_string(&ScopeRecord {
        scope: scope.clone(),
        since: archon_core::now(),
    })?;
    store.set_pause_state_with(state, &[(key.as_str(), raw.as_str())], &[])
}

/// The labels of the pause scopes among `in_force` covering running `stage`.
fn covering(
    store: &Store,
    in_force: &[ScopeRecord],
    stage: &StageRun,
) -> Result<Vec<String>, ArchonError> {
    if in_force.is_empty() || stage.state != StageState::Running || stage.aether_agent.is_none() {
        return Ok(Vec::new());
    }
    let run = store.run(&stage.run)?;
    if run.state.is_terminal() {
        return Ok(Vec::new());
    }
    let repo = store.item(&run.item)?.repo;
    let labels = in_force
        .iter()
        .filter(|record| record.scope.covers(&run.item, &run.pipeline, repo.as_ref()))
        .map(|record| record.scope.label())
        .collect();
    Ok(labels)
}

/// Use the key and dispatch flags to keep a corrupt scope within its coverage.
fn coverage_from_keys(store: &Store, stage: &StageRun) -> Result<Vec<String>, ArchonError> {
    if stage.state != StageState::Running || stage.aether_agent.is_none() {
        return Ok(Vec::new());
    }
    let run = store.run(&stage.run)?;
    if run.state.is_terminal() {
        return Ok(Vec::new());
    }
    let item = store.item(&run.item)?;
    assert_eq!(run.id, stage.run, "the stage's run");
    assert_eq!(item.id, run.item, "the run's item");
    let flags = store.pause_state()?;
    let candidates = [
        (flags.global, Scope::Global),
        (
            flags.pipelines.contains(&run.pipeline),
            Scope::Pipeline(run.pipeline),
        ),
        (true, Scope::Item(item.id)),
    ];
    let repo = item
        .repo
        .map(|repo| (flags.repos.contains(&repo), Scope::Repo(repo)));
    let scopes = candidates.into_iter().chain(repo);
    let legacy = store.kv_get(LEGACY_HARD_KEY)?.is_some_and(|v| v == "1");
    let mut labels = Vec::new();
    for (active, scope) in scopes {
        if (legacy && scope == Scope::Global) || (active && store.kv_get(&scope.key())?.is_some()) {
            labels.push(scope.label());
        }
    }
    Ok(labels)
}

/// What pauses hold `stage`, or that one is still being lifted from its
/// agent: no wake, timeout, stall, inspection clear or quota release meanwhile.
pub(crate) fn held_by(store: &Store, stage: &StageRun) -> Result<Option<String>, ArchonError> {
    let labels = match scopes(store) {
        Ok(scopes) => covering(store, &scopes, stage)?,
        Err(ArchonError::Corrupt(_)) => coverage_from_keys(store, stage)?,
        Err(error) => return Err(error),
    };
    if !labels.is_empty() {
        return Ok(Some(labels.join(", ")));
    }
    let Some(agent) = &stage.aether_agent else {
        return Ok(None);
    };
    let lifting = match load(store, agent) {
        Ok(entry) => entry.is_some_and(|entry| entry.pause_held()),
        Err(error @ ArchonError::Corrupt(_)) => return Ok(Some(error.to_string())),
        Err(error) => return Err(error),
    };
    Ok(lifting.then(|| "a pause being lifted".to_owned()))
}

/// Why `agent`'s stage may not move to another task, when Archon's pause of
/// its tree was asked or acknowledged: the pause record names the task.
pub(super) fn paused_tree(
    store: &Store,
    agent: &AetherAgentId,
) -> Result<Option<String>, ArchonError> {
    let Some(entry) = load(store, agent)?.filter(|e| e.paused || e.pending.is_some()) else {
        return Ok(None);
    };
    let task = entry
        .task
        .map_or_else(|| "no task".to_owned(), |t| t.to_string());
    Ok(Some(format!(
        "agent {agent} was paused on {task}; archond applies the resume once the pause is lifted"
    )))
}

/// The entry of `stage`'s lead, loaded or new, with the item it works for.
fn entry_of(store: &Store, stage: &StageRun) -> Result<Entry, ArchonError> {
    let lead = stage
        .aether_agent
        .as_ref()
        .expect("only a stage with a lead is held");
    match load(store, lead)? {
        Some(entry) => Ok(entry),
        None => Ok(Entry::new(stage, lead, store.run(&stage.run)?.item)),
    }
}

/// The key `stage`'s open inspection block is cleared under: the block's own
/// id, kept until the clear is acknowledged. `None` while a pause holds it.
pub(super) fn inspection_key(
    store: &mut Store,
    stage: &StageRun,
) -> Result<Option<String>, ArchonError> {
    let held = held_by(store, stage)?.is_some();
    let mut entry = entry_of(store, stage)?;
    if entry.inspection.is_none() {
        let next = next_serial(store)?;
        entry.inspection = Some(format!("{}:{next}", entry.agent));
        save(store, &entry, Some(next))?;
    }
    let block = entry.inspection.as_ref().expect("the block has its id");
    let key = format!("archon:inspection:{block}");
    assert!(
        key.len() <= 120,
        "room for the per-agent suffix in Aether's key"
    );
    Ok((!held).then_some(key))
}

/// Forget the inspection block of `stage`: its clear was acknowledged, so a
/// block seen later is another one and gets its own id.
pub(super) fn inspection_cleared(store: &mut Store, stage: &StageRun) -> Result<(), ArchonError> {
    let mut entry = entry_of(store, stage)?;
    assert!(entry.inspection.is_some(), "a cleared block was recorded");
    entry.inspection = None;
    save(store, &entry, None)
}

/// Whether a pause holds `stage`, so the quota release of a reviewer in its
/// tree waits: Aether's resume would only unpause it. Noted on the entry.
pub(super) fn defers_quota(store: &mut Store, stage: &StageRun) -> Result<bool, ArchonError> {
    if held_by(store, stage)?.is_none() {
        return Ok(false);
    }
    let mut entry = entry_of(store, stage)?;
    assert_eq!(
        Some(&entry.agent),
        stage.aether_agent.as_ref(),
        "its lead's"
    );
    if !entry.quota {
        entry.quota = true;
        save(store, &entry, None)?;
    }
    Ok(true)
}

/// The agents a pause holds or is being lifted from, and the pause scopes in
/// force, for `status`.
pub(crate) fn status(store: &Store) -> Result<(Vec<PausedAgent>, Vec<String>), ArchonError> {
    let in_force: Vec<String> = (scopes(store)?.iter())
        .map(|record| record.scope.label())
        .collect();
    let mut agents = Vec::new();
    for entry in entries(store)?.into_iter().filter(Entry::pause_held) {
        let mut holds = entry.scopes.clone();
        holds.extend(entry.inspection.as_ref().map(|_| INSPECTION.to_owned()));
        holds.extend(entry.quota.then(|| QUOTA.to_owned()));
        let foreign = entry.foreign.is_some() && !entry.spared.is_empty();
        holds.extend(foreign.then(|| FOREIGN.to_owned()));
        let adopting = entry.pending.as_ref().is_some_and(|step| step.adopted);
        holds.extend((entry.adopted || adopting).then(|| LEGACY.to_owned()));
        // A lift still owed is named beside any scope in force now.
        if entry.scopes.is_empty() || !entry.lifted.is_empty() {
            holds.insert(0, archon_core::protocol::lifted_pause(&entry.lifted));
        }
        agents.push(PausedAgent {
            state: entry.state(),
            agent: entry.agent,
            item: entry.item,
            stage: entry.stage_id,
            scopes: holds,
            since: entry.since,
        });
    }
    assert!(
        agents.iter().all(|agent| !agent.scopes.is_empty()),
        "a held agent names what holds it"
    );
    Ok((agents, in_force))
}

/// The stages a pause holds now, for the watchdogs that leave them alone.
pub(super) fn held_stages(
    store: &Store,
    running: &[StageRun],
) -> Result<std::collections::BTreeSet<StageRunId>, ArchonError> {
    let mut held = std::collections::BTreeSet::new();
    if store.kv_prefix(SCOPE_PREFIX)?.is_empty()
        && store.kv_prefix(ENTRY_PREFIX)?.is_empty()
        && store.kv_get(LEGACY_HARD_KEY)?.is_none_or(|v| v != "1")
    {
        return Ok(held);
    }
    for stage in running {
        if held_by(store, stage)?.is_some() {
            held.insert(stage.id.clone());
        }
    }
    assert!(held.len() <= running.len(), "only stages that were read");
    Ok(held)
}
