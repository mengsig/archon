//! The engine-login hold (ARCHITECTURE §7.3): an engine whose stage agent
//! failed on its login takes no new agent, and its failed stages wait on it,
//! until a probe finds it logged in again. Other engines go on. The holds
//! are kept in the store, so a restart keeps holding them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use archon_core::Timestamp;
use archon_core::error::ArchonError;
use archon_queue::Store;
use serde::{Deserialize, Serialize};

/// The store key of the holds: each held engine's failure and start.
pub const HOLDS_KEY: &str = "engine_login_holds";

/// What reported an engine's refused login: the only words a hold keeps,
/// logs or shows, so no engine's own text (which may hold a secret) is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginCause {
    StageFailed,
    OrchestratorFailed,
    WakeRefused,
    Suspended,
    /// A stored record from before these words, or with others.
    Unclassified,
}

impl LoginCause {
    const ALL: [Self; 5] = [
        Self::StageFailed,
        Self::OrchestratorFailed,
        Self::WakeRefused,
        Self::Suspended,
        Self::Unclassified,
    ];

    pub fn text(self) -> &'static str {
        match self {
            Self::StageFailed => "provider_auth: a stage agent failed on its login",
            Self::OrchestratorFailed => "provider_auth: the orchestrator failed on its login",
            Self::WakeRefused => "provider_auth: Aether refused to run the orchestrator",
            Self::Suspended => "provider_auth: Aether suspended an agent on its login",
            Self::Unclassified => "provider_auth: unclassified",
        }
    }

    /// The cause a stored record names; any other words are unclassified.
    fn of_text(text: &str) -> Self {
        let known = Self::ALL.into_iter().find(|cause| cause.text() == text);
        known.unwrap_or(Self::Unclassified)
    }
}

/// One hold as the store keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredHold {
    error: String,
    held_at: Timestamp,
    /// A record without it may have been kept before its `Blocker` was
    /// written, so its outage is told again: a second alert is safe, a missed one is not.
    #[serde(default)]
    announced: bool,
}

/// The first probe of a held engine comes this long after the hold starts.
pub const FIRST_PROBE: Duration = Duration::from_secs(60);

/// The wait between probes doubles up to this, so a login that comes back
/// is found within five minutes.
pub const MAX_PROBE: Duration = Duration::from_secs(5 * 60);

/// While a hold lasts, the operator is reminded of it this often.
pub const REMINDER: Duration = Duration::from_secs(2 * 60 * 60);

/// A hold this soon after the engine's last one lifted is a relapse: the
/// probe found it logged in, yet its woken agents failed on the login again.
/// It goes on with the longer wait, and the operator is not told again.
pub const RELAPSE_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Why and since when one engine is held, and when it is probed next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineHold {
    pub engine: String,
    /// What reported the login failure that started the hold.
    pub cause: LoginCause,
    /// When the outage started, kept across a relapse; held spawns get back
    /// the time since.
    pub held_at: Timestamp,
    /// When the operator was last told of this outage.
    pub alerted_at: Instant,
    /// The wait before the next probe.
    pub interval: Duration,
    pub next_probe: Instant,
    /// It started right after the engine's last hold lifted.
    pub relapse: bool,
    /// Whether the operator was told of the outage: its `Blocker` and this
    /// record were written together (see [`EngineLoginWatch::record_told`]).
    pub announced: bool,
}

/// The engine holds shared by settles, spawns and the dispatcher. The first
/// probe's wait is injected so tests probe at once.
pub struct EngineLoginWatch {
    first_probe: Duration,
    state: Mutex<WatchState>,
}

#[derive(Debug, Default)]
struct WatchState {
    held: BTreeMap<String, EngineHold>,
    /// When each engine's last hold lifted, and that hold.
    lifted: BTreeMap<String, (Instant, EngineHold)>,
    /// Engines whose `Blocker` is being written now: kept in memory only, so
    /// no save records an outage as told before its post is.
    announcing: BTreeSet<String>,
}

impl std::fmt::Debug for EngineLoginWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineLoginWatch")
            .field("state", &*self.lock())
            .finish_non_exhaustive()
    }
}

impl EngineLoginWatch {
    pub fn new(first_probe: Duration) -> Self {
        assert!(first_probe <= MAX_PROBE, "the first probe within the cap");
        Self {
            first_probe,
            state: Mutex::new(WatchState::default()),
        }
    }

    /// Probing a minute after a hold starts, as archond does.
    pub fn system() -> Self {
        Self::new(FIRST_PROBE)
    }

    fn lock(&self) -> MutexGuard<'_, WatchState> {
        self.state.lock().expect("no engine watch holder panics")
    }

    /// Hold again the engines the store says were held when archond stopped,
    /// announced or still owing their `Blocker`, with their first probe a
    /// wait from `now`; returns how many. An unreadable record holds nothing and is dropped, loudly.
    pub fn restore(&self, store: &mut Store, now: Instant) -> Result<usize, ArchonError> {
        let Some(raw) = store.kv_get(HOLDS_KEY)? else {
            return Ok(0);
        };
        let stored: BTreeMap<String, StoredHold> = match serde_json::from_str(&raw) {
            Ok(stored) => stored,
            Err(error) => {
                tracing::error!(%error, "the engine-login holds are unreadable; none is restored");
                store.kv_delete(HOLDS_KEY)?;
                return Ok(0);
            }
        };
        let mut state = self.lock();
        for (engine, hold) in stored {
            assert!(!engine.is_empty(), "a stored hold names its engine");
            let restored = EngineHold {
                engine: engine.clone(),
                cause: LoginCause::of_text(&hold.error),
                held_at: hold.held_at,
                alerted_at: now,
                interval: self.first_probe,
                next_probe: now + self.first_probe,
                relapse: false,
                announced: hold.announced,
            };
            state.held.insert(engine, restored);
        }
        Ok(state.held.len())
    }

    /// Keep the holds as they are now in the store.
    pub fn save(&self, store: &mut Store) -> Result<(), ArchonError> {
        let stored = stored_holds(&self.lock().held, None);
        if stored.is_empty() {
            return store.kv_delete(HOLDS_KEY);
        }
        store.kv_set(HOLDS_KEY, &serde_json::to_string(&stored)?)
    }

    /// Hold `engine`, whose agent failed on its login as `cause` says. Returns
    /// the hold this starts; `None` when the engine is held already. A
    /// relapse goes on with the outage it continues: its start and last alert.
    pub fn report(&self, engine: &str, cause: LoginCause, now: Instant) -> Option<EngineHold> {
        assert!(!engine.is_empty(), "a model names its engine");
        assert_ne!(cause, LoginCause::Unclassified, "a report knows its cause");
        let mut state = self.lock();
        if state.held.contains_key(engine) {
            return None;
        }
        let relapsed = state
            .lifted
            .get(engine)
            .filter(|(at, _)| now.saturating_duration_since(*at) < RELAPSE_WINDOW)
            .map(|(_, lifted)| lifted.clone());
        let interval = relapsed
            .as_ref()
            .map_or(self.first_probe, |lifted| longer(lifted.interval));
        let hold = EngineHold {
            engine: engine.to_owned(),
            cause,
            held_at: relapsed
                .as_ref()
                .map_or_else(archon_core::now, |l| l.held_at),
            alerted_at: relapsed.as_ref().map_or(now, |l| l.alerted_at),
            interval,
            next_probe: now + interval,
            relapse: relapsed.is_some(),
            announced: relapsed.as_ref().is_some_and(|lifted| lifted.announced),
        };
        state.held.insert(engine.to_owned(), hold.clone());
        Some(hold)
    }

    /// One hold whose outage the operator was not told of and that no other
    /// caller is posting, claimed for the caller; it writes the `Blocker` with
    /// [`Self::record_told`], then [`Self::end_claim`]s. `None` when none is owed.
    pub fn to_announce(&self) -> Option<EngineHold> {
        let mut state = self.lock();
        let WatchState {
            held, announcing, ..
        } = &mut *state;
        let owed = held
            .values()
            .find(|h| !h.announced && !announcing.contains(&h.engine));
        let hold = owed?.clone();
        assert!(!hold.engine.is_empty(), "a hold names its engine");
        announcing.insert(hold.engine.clone());
        Some(hold)
    }

    /// The store record of the holds with claimed `engine`'s outage told, to
    /// write in one transaction with its `Blocker`; `None` once it lifted.
    pub fn record_told(&self, engine: &str) -> Result<Option<String>, ArchonError> {
        let state = self.lock();
        assert!(
            state.announcing.contains(engine),
            "only a claimed outage is told"
        );
        if !state.held.contains_key(engine) {
            return Ok(None);
        }
        let stored = stored_holds(&state.held, Some(engine));
        assert!(stored[engine].announced, "the record tells the outage");
        Ok(Some(serde_json::to_string(&stored)?))
    }

    /// The store record of the holds once `engine`'s lifts, to write in one
    /// transaction with its `Outcome`; the watch is unchanged until [`Self::lift`].
    pub fn record_lifted(&self, engine: &str) -> Result<String, ArchonError> {
        let state = self.lock();
        assert!(state.held.contains_key(engine), "only a held engine lifts");
        let mut stored = stored_holds(&state.held, None);
        stored.remove(engine);
        assert_eq!(stored.len() + 1, state.held.len(), "only it is dropped");
        Ok(serde_json::to_string(&stored)?)
    }

    /// End `engine`'s claim: `told_at` when its `Blocker` and record were
    /// written, else its outage is owed again. Call it holding the store, so
    /// no save comes between that write and this. A hold lifted meanwhile is
    /// marked told too, so a relapse goes on with its told outage.
    pub fn end_claim(&self, engine: &str, told_at: Option<Instant>) {
        let mut state = self.lock();
        let claimed = state.announcing.remove(engine);
        assert!(claimed, "only a claimed outage ends its claim");
        let Some(now) = told_at else {
            return;
        };
        let WatchState { held, lifted, .. } = &mut *state;
        let told = held
            .get_mut(engine)
            .or_else(|| lifted.get_mut(engine).map(|(_, hold)| hold));
        let hold = told.expect("a claimed outage is held or lifted");
        hold.announced = true;
        hold.alerted_at = now;
    }

    /// Whether `engine` is held now.
    pub fn is_held(&self, engine: &str) -> bool {
        self.lock().held.contains_key(engine)
    }

    /// Whether any engine is held now.
    pub fn any_held(&self) -> bool {
        !self.lock().held.is_empty()
    }

    /// Every hold, by engine.
    pub fn holds(&self) -> Vec<EngineHold> {
        self.lock().held.values().cloned().collect()
    }

    /// The held engines whose probe is due at `now`.
    pub fn due(&self, now: Instant) -> Vec<String> {
        let state = self.lock();
        let due: Vec<String> = state
            .held
            .values()
            .filter(|hold| hold.next_probe <= now)
            .map(|hold| hold.engine.clone())
            .collect();
        debug_assert!(due.len() <= state.held.len());
        due
    }

    /// The holds whose operator was last told [`REMINDER`] or more before
    /// `now`, each marked told at `now`: one reminder per period per outage.
    pub fn remind(&self, now: Instant) -> Vec<EngineHold> {
        let mut state = self.lock();
        let mut due = Vec::new();
        for hold in state.held.values_mut() {
            let recent = now.saturating_duration_since(hold.alerted_at) < REMINDER;
            if !hold.announced || recent {
                continue;
            }
            hold.alerted_at = now;
            due.push(hold.clone());
        }
        assert!(due.len() <= state.held.len(), "each hold reminds once");
        due
    }

    /// A probe found `engine` still unable to run: wait twice as long, up to
    /// [`MAX_PROBE`], before the next.
    pub fn still_out(&self, engine: &str, now: Instant) {
        let mut state = self.lock();
        let Some(hold) = state.held.get_mut(engine) else {
            return;
        };
        hold.interval = longer(hold.interval);
        hold.next_probe = now + hold.interval;
        assert!(hold.interval <= MAX_PROBE, "the wait is bounded");
    }

    /// A probe found `engine` logged in: lift its hold, which is returned;
    /// `None` when it was not held.
    pub fn lift(&self, engine: &str, now: Instant) -> Option<EngineHold> {
        let mut state = self.lock();
        let hold = state.held.remove(engine)?;
        state.lifted.insert(engine.to_owned(), (now, hold.clone()));
        assert!(!state.held.contains_key(engine), "the hold is lifted");
        Some(hold)
    }
}

/// The holds as the store keeps them, `told`'s outage marked told.
fn stored_holds(
    held: &BTreeMap<String, EngineHold>,
    told: Option<&str>,
) -> BTreeMap<String, StoredHold> {
    let stored: BTreeMap<String, StoredHold> = held
        .values()
        .map(|hold| {
            let kept = StoredHold {
                error: hold.cause.text().to_owned(),
                held_at: hold.held_at,
                announced: hold.announced || told == Some(hold.engine.as_str()),
            };
            (hold.engine.clone(), kept)
        })
        .collect();
    assert_eq!(stored.len(), held.len(), "one record per hold");
    stored
}

/// The next wait after `interval`: twice as long, at least a second and at
/// most [`MAX_PROBE`]. A zero wait, as tests use, stays zero.
fn longer(interval: Duration) -> Duration {
    if interval.is_zero() {
        return interval;
    }
    let next = interval.saturating_mul(2).min(MAX_PROBE);
    assert!(next >= interval.min(MAX_PROBE), "the wait never shrinks");
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGIN: LoginCause = LoginCause::StageFailed;

    #[test]
    fn a_login_failure_holds_its_engine_once_and_no_other() {
        let watch = EngineLoginWatch::system();
        let now = Instant::now();
        let hold = watch.report("claude-code", LOGIN, now).expect("starts");
        assert_eq!((hold.interval, hold.relapse), (FIRST_PROBE, false));
        assert!(watch.report("claude-code", LOGIN, now).is_none(), "held");
        assert!(watch.is_held("claude-code"));
        assert!(!watch.is_held("codex"), "other engines go on");
        assert!(watch.due(now).is_empty(), "not probed at once");
        assert_eq!(watch.due(now + FIRST_PROBE), ["claude-code"]);
    }

    #[test]
    fn the_wait_between_probes_doubles_up_to_its_cap() {
        let watch = EngineLoginWatch::system();
        let mut now = Instant::now();
        watch.report("codex", LOGIN, now);
        let mut waits = Vec::new();
        for _ in 0..8 {
            now += Duration::from_secs(3600);
            watch.still_out("codex", now);
            waits.push(watch.holds()[0].interval.as_secs() / 60);
        }
        assert_eq!(waits, [2, 4, 5, 5, 5, 5, 5, 5]);
        assert!(watch.due(now).is_empty(), "the next probe lies ahead");
    }

    #[test]
    fn a_lifted_hold_that_fails_again_soon_is_a_relapse_with_the_longer_wait() {
        let watch = EngineLoginWatch::system();
        let start = Instant::now();
        watch.report("claude-code", LOGIN, start);
        watch.still_out("claude-code", start);
        let lifted = watch.lift("claude-code", start).expect("held");
        assert_eq!(lifted.interval, 2 * FIRST_PROBE);
        assert!(!watch.any_held() && watch.lift("claude-code", start).is_none());
        let again = watch.report("claude-code", LOGIN, start).unwrap();
        assert_eq!((again.interval, again.relapse), (4 * FIRST_PROBE, true));
        assert_eq!(again.held_at, lifted.held_at, "the same outage goes on");
        watch.lift("claude-code", start);
        let later = start + RELAPSE_WINDOW;
        let fresh = watch.report("claude-code", LOGIN, later).unwrap();
        assert_eq!((fresh.interval, fresh.relapse), (FIRST_PROBE, false));
    }

    #[test]
    fn an_outage_is_told_once_and_again_only_when_its_post_failed() {
        let watch = EngineLoginWatch::system();
        let now = Instant::now();
        let hold = watch.report("claude-code", LOGIN, now).expect("starts");
        assert!(!hold.announced, "owed until posted");
        let claimed = watch.to_announce().expect("owed");
        assert_eq!(claimed.engine, "claude-code");
        assert!(watch.to_announce().is_none(), "claimed once");
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("archon.db")).unwrap();
        // Another engine's save while the post is in flight keeps it owed.
        watch.save(&mut store).unwrap();
        let restored = EngineLoginWatch::system();
        assert_eq!(restored.restore(&mut store, now).unwrap(), 1);
        assert!(restored.to_announce().is_some(), "owed after a restart");
        watch.end_claim("claude-code", None);
        assert!(
            watch.remind(now + REMINDER).is_empty(),
            "no reminder of the untold"
        );
        assert!(watch.to_announce().is_some(), "owed after a failed post");
        let record = watch.record_told("claude-code").unwrap().expect("held");
        store.kv_set(HOLDS_KEY, &record).unwrap();
        watch.end_claim("claude-code", Some(now));
        assert!(watch.to_announce().is_none(), "told once");
        let restored = EngineLoginWatch::system();
        assert_eq!(restored.restore(&mut store, now).unwrap(), 1);
        assert!(restored.to_announce().is_none(), "told after a restart");
        watch.lift("claude-code", now);
        watch.report("codex", LOGIN, now);
        watch.to_announce().expect("codex is owed");
        watch.lift("codex", now);
        assert!(watch.record_told("codex").unwrap().is_none(), "lifted");
        watch.end_claim("codex", None);
        let older = r#"{"codex":{"error":"x","held_at":"2026-11-28T00:00:00Z"}}"#;
        store.kv_set(HOLDS_KEY, older).unwrap();
        let restored = EngineLoginWatch::system();
        assert_eq!(restored.restore(&mut store, now).unwrap(), 1);
        assert!(
            restored.to_announce().is_some(),
            "an older record is told again"
        );
    }

    #[test]
    fn a_hold_reminds_the_operator_once_per_period() {
        let watch = EngineLoginWatch::system();
        let start = Instant::now();
        watch.report("claude-code", LOGIN, start);
        watch.to_announce().expect("its first alert is owed");
        watch.end_claim("claude-code", Some(start));
        assert!(
            watch.remind(start + REMINDER / 2).is_empty(),
            "told at the start"
        );
        let due = watch.remind(start + REMINDER);
        assert_eq!(due.len(), 1);
        assert!(watch.remind(start + REMINDER).is_empty(), "once per period");
        assert_eq!(watch.remind(start + 2 * REMINDER).len(), 1);
    }

    #[test]
    fn a_first_alert_posted_late_restarts_the_reminder_clock() {
        let watch = EngineLoginWatch::system();
        let start = Instant::now();
        watch.report("claude-code", LOGIN, start);
        watch.to_announce().expect("its first alert is owed");
        let posted = start + 3 * REMINDER;
        watch.end_claim("claude-code", Some(posted));
        assert!(watch.remind(posted).is_empty(), "just told");
        assert!(watch.remind(posted + REMINDER / 2).is_empty());
        assert_eq!(watch.remind(posted + REMINDER).len(), 1);
    }

    #[test]
    fn a_lift_is_recorded_without_its_hold_before_it_happens() {
        let watch = EngineLoginWatch::system();
        let now = Instant::now();
        watch.report("claude-code", LOGIN, now);
        watch.report("codex", LOGIN, now);
        let record = watch.record_lifted("claude-code").unwrap();
        let stored: BTreeMap<String, StoredHold> = serde_json::from_str(&record).unwrap();
        assert_eq!(stored.keys().collect::<Vec<_>>(), ["codex"], "{record}");
        assert!(watch.is_held("claude-code"), "held until the write is done");
    }

    #[test]
    fn an_outage_told_while_it_lifted_stays_told_through_a_relapse() {
        let watch = EngineLoginWatch::system();
        let now = Instant::now();
        watch.report("claude-code", LOGIN, now);
        watch.to_announce().expect("owed");
        assert!(watch.record_told("claude-code").unwrap().is_some());
        // The dispatcher lifts between the claimant's write and its end.
        watch.lift("claude-code", now).expect("held");
        watch.end_claim("claude-code", Some(now));
        let relapse = watch.report("claude-code", LOGIN, now).expect("held");
        assert!(relapse.relapse && relapse.announced, "{relapse:?}");
        assert!(watch.to_announce().is_none(), "one alert per outage");
    }
}
