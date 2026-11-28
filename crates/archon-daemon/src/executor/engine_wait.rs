//! Spawns that wait on an engine held for a failed login (ARCHITECTURE
//! §7.3): held back while it is, and released with the time they waited.

use std::collections::BTreeSet;
use std::time::Instant;

use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::notify::NotificationKind;
use archon_core::run::{StageRun, StageState};
use archon_queue::Store;

use super::resume;
use super::spawn::{self, ParentBinding, StoredSpawn};
use crate::context::DaemonContext;
use crate::engine_login::EngineHold;

/// Hold the engine `stage`'s agent ran on, which failed on its login with
/// `error` (see [`report`]).
pub(super) async fn hold(
    ctx: &DaemonContext,
    stage: &StageRun,
    error: &str,
) -> Result<(), ArchonError> {
    assert!(
        !stage.state.is_terminal(),
        "a live stage run failed on its login"
    );
    report(ctx, &stage.current_choice().model.provider, error).await
}

/// Hold `engine`, whose agent (a stage's or the orchestrator's) failed or
/// was suspended on its login with `error`. The hold that starts an outage
/// is announced with one `Blocker` (see [`announce`]); one already held, or a
/// relapse right after the last hold lifted, is the same outage and is not.
/// `error` is redacted before it is kept, logged or shown.
pub(crate) async fn report(
    ctx: &DaemonContext,
    engine: &str,
    error: &str,
) -> Result<(), ArchonError> {
    assert!(!engine.is_empty(), "a model names its engine");
    assert!(!error.trim().is_empty(), "a login failure says what failed");
    let error = archon_core::engine_login::redact(error);
    if let Some(hold) = ctx.engines.report(engine, &error, Instant::now()) {
        ctx.engines.save(&mut *ctx.store.lock().await)?;
        tracing::warn!(%engine, %error, relapse = hold.relapse, "engine login failed; holding the engine");
    }
    announce(ctx).await
}

/// Post the `Blocker` of every outage not yet told. Each is written in one
/// transaction with its hold's record as told, so a failed post stays owed
/// (posted by the next report or probe round, also after a restart) and a
/// written one is never posted again.
pub(crate) async fn announce(ctx: &DaemonContext) -> Result<(), ArchonError> {
    while let Some(hold) = ctx.engines.to_announce() {
        assert!(
            !hold.error.trim().is_empty(),
            "the blocker says what failed"
        );
        post_blocker(ctx, &hold).await?;
    }
    Ok(())
}

/// Write claimed `hold`'s `Blocker` with its record as told, unless it
/// lifted meanwhile, and end the claim while the store is still held.
async fn post_blocker(ctx: &DaemonContext, hold: &EngineHold) -> Result<(), ArchonError> {
    let text = blocker_text(hold, false);
    let mut store = ctx.store.lock().await;
    let written = match ctx.engines.record_told(&hold.engine) {
        Ok(Some(record)) => {
            let entry = super::notification(NotificationKind::Blocker, &text, None, None);
            let updates = [(crate::engine_login::HOLDS_KEY, record.as_str())];
            store
                .append_feed_with_kv(entry, archon_core::now(), &updates)
                .map(Some)
        }
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    };
    let told_at = matches!(written, Ok(Some(_))).then(Instant::now);
    ctx.engines.end_claim(&hold.engine, told_at);
    drop(store);
    if let Some(item) = written? {
        crate::feed::publish(ctx, vec![item]);
    }
    Ok(())
}

/// What the operator reads when an engine is held, or reminded that it
/// still is: the engine, since when, what waits, and how to bring it back.
pub(crate) fn blocker_text(hold: &EngineHold, reminder: bool) -> String {
    let engine = &hold.engine;
    let since = hold.held_at.format("%Y-%m-%d %H:%M UTC");
    let fix = match engine.starts_with("claude") {
        true => "log in again with `claude /login`, or set Aether's long-lived Claude token \
                 file (made by `claude setup-token`, see Aether's docs) so its agents stop \
                 refreshing the shared login"
            .to_owned(),
        false => {
            format!("renew the login (`archon aether login {engine}`, or the engine's own CLI)")
        }
    };
    let lead = match reminder {
        true => "Still paused: engine",
        false => "Engine",
    };
    let text = format!(
        "{lead} `{engine}` cannot log in since {since} ({}). Its stages wait instead of \
         failing, no retry is spent, and no new stage starts on it; other engines go on. \
         Archon checks its login at least every {} minutes and resumes the waiting stages \
         once it works. To fix: {fix}.",
        hold.error,
        crate::engine_login::MAX_PROBE.as_secs() / 60,
    );
    assert!(
        text.contains(engine.as_str()),
        "the blocker names the engine"
    );
    text
}

/// The spawns of `issue` no engine hold keeps back. A spawn that may have
/// reached Aether goes on, as does one of a finished run, which settles.
pub(super) async fn ready(
    ctx: &DaemonContext,
    issue: BTreeSet<StageRunId>,
) -> Result<BTreeSet<StageRunId>, ArchonError> {
    if issue.is_empty() || !ctx.engines.any_held() {
        return Ok(issue);
    }
    let store = ctx.store.lock().await;
    let mut ready = BTreeSet::new();
    for id in &issue {
        let waits = waiting_spawn(&store, id)?
            .is_some_and(|spawn| ctx.engines.is_held(engine_of(&spawn)))
            && !store.run(&store.stage_run(id)?.run)?.state.is_terminal();
        if !waits {
            ready.insert(id.clone());
        }
    }
    let held = issue.len() - ready.len();
    if held > 0 {
        tracing::debug!(spawns = held, "spawns wait on a held engine");
    }
    debug_assert!(ready.is_subset(&issue));
    Ok(ready)
}

/// The stored spawn of `id` when it was never sent, so it may still wait.
fn waiting_spawn(store: &Store, id: &StageRunId) -> Result<Option<StoredSpawn>, ArchonError> {
    match spawn::load_spawn(store, id) {
        Ok(stored) if stored.parent == ParentBinding::Pending => Ok(Some(stored)),
        Ok(_) | Err(ArchonError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn engine_of(spawn: &StoredSpawn) -> &str {
    let engine = spawn.request.choice.model.provider.as_str();
    assert!(!engine.is_empty(), "a model names its engine");
    engine
}

/// Give each spawn that waited on `hold`'s engine the time it waited, so its
/// stage deadline counts from now; returns how many waited. Called before
/// the hold lifts, so none is issued with the deadline it was reserved with.
pub(crate) async fn release(ctx: &DaemonContext, hold: &EngineHold) -> Result<usize, ArchonError> {
    // A clock stepped back past `held_at` moves no deadline: `waited` is then negative.
    let now = archon_core::now();
    assert!(!hold.engine.is_empty(), "a hold names its engine");
    let mut store = ctx.store.lock().await;
    let live = store.live_stage_runs()?;
    let mut released = 0;
    for stage in &live {
        if stage.state != StageState::Spawning {
            continue;
        }
        let Some(mut stored) = waiting_spawn(&store, &stage.id)? else {
            continue;
        };
        if engine_of(&stored) != hold.engine {
            continue;
        }
        released += 1;
        let waited = now - stage.started_at.max(hold.held_at);
        let Some(deadline) = stored
            .request
            .deadline
            .filter(|_| waited > chrono::Duration::zero())
        else {
            continue;
        };
        let moved = deadline + waited;
        stored.request.deadline = Some(moved);
        stored.resume = stored
            .resume
            .map(|kept| resume::with_moved_deadline(kept, moved));
        assert!(
            moved > deadline,
            "a waiting spawn's deadline only moves later"
        );
        spawn::save_spawn(&mut store, &stage.id, &stored)?;
    }
    assert!(
        released <= live.len(),
        "each waiting spawn is released once"
    );
    Ok(released)
}
