//! The engine-login hold's probes (ARCHITECTURE §7.3): each held engine is
//! probed when due; one found logged in is lifted, with one `Outcome` line
//! saying how long it was out, and the agents that waited on it are woken by
//! the sweep that follows. An outage that lasts is recalled every two hours.

use std::time::{Duration, Instant};

use archon_core::error::ArchonError;
use archon_core::notify::NotificationKind;

use crate::context::DaemonContext;
use crate::engine_login::{EngineHold, HOLDS_KEY};
use crate::executor::{self, engine_wait};

/// The longest a probe of one engine's login takes before it counts as failed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Probe every held engine whose probe is due. A probe that fails, or that
/// Aether does not answer, leaves the engine held, probed later.
pub(crate) async fn check(ctx: &DaemonContext) -> Result<(), ArchonError> {
    engine_wait::announce(ctx).await?;
    for hold in ctx.engines.remind(Instant::now()) {
        let text = engine_wait::blocker_text(&hold, true);
        executor::notify(ctx, NotificationKind::Blocker, &text, None, None).await?;
    }
    for engine in ctx.engines.due(Instant::now()) {
        assert!(!engine.is_empty(), "a held engine has a name");
        match login_problem(ctx, &engine).await {
            Some(problem) => {
                tracing::info!(%engine, %problem, "engine login still fails; probed again later");
                ctx.engines.still_out(&engine, Instant::now());
            }
            None => lift(ctx, &engine).await?,
        }
    }
    Ok(())
}

/// Why `engine` cannot log in now, in fixed words: what the probe said may
/// hold the engine's own, so it is never logged. `None` once it can.
async fn login_problem(ctx: &DaemonContext, engine: &str) -> Option<&'static str> {
    match tokio::time::timeout(PROBE_TIMEOUT, ctx.backend.engine_login(engine)).await {
        Ok(Ok(problem)) => problem.map(|_| "the login is still refused"),
        Ok(Err(_)) => Some("the probe failed"),
        Err(_) => Some("the probe timed out"),
    }
}

/// Lift `engine`'s hold: its waiting spawns first get back the time they
/// waited, then the hold's end and one `Outcome` saying how long the outage
/// lasted are written together, so neither is kept without the other.
async fn lift(ctx: &DaemonContext, engine: &str) -> Result<(), ArchonError> {
    let Some(hold) = ctx.engines.holds().into_iter().find(|h| h.engine == engine) else {
        return Ok(());
    };
    let waiting = engine_wait::release(ctx, &hold).await?;
    let text = recovered_text(&hold, archon_core::now(), waiting);
    let entry = executor::notification(NotificationKind::Outcome, &text, None, None);
    // Under the store, as an alert's claim ends: no save comes between the write and the lift.
    let mut store = ctx.store.lock().await;
    let record = ctx.engines.record_lifted(engine)?;
    let updates = [(HOLDS_KEY, record.as_str())];
    let item = store.append_feed_with_kv(entry, archon_core::now(), &updates)?;
    let lifted = ctx.engines.lift(engine, Instant::now());
    assert!(lifted.is_some(), "only the dispatcher lifts a hold");
    ctx.engines.save(&mut store)?;
    drop(store);
    assert!(!ctx.engines.is_held(engine), "the engine is free again");
    crate::feed::publish(ctx, vec![item]);
    ctx.dispatch.notify_one();
    Ok(())
}

/// The `Outcome` of an outage that ended at `now`: how long, and what resumes.
fn recovered_text(hold: &EngineHold, now: archon_core::Timestamp, waiting: usize) -> String {
    let minutes = (now - hold.held_at).num_minutes().max(0);
    let lasted = match minutes {
        0..60 => format!("{minutes} min"),
        _ => format!("{} h {} min", minutes / 60, minutes % 60),
    };
    let text = format!(
        "Engine `{}` logs in again after {lasted} out; {waiting} stage(s) that waited on it \
         resume, woken agents with their context, and new stages start on it again.",
        hold.engine
    );
    assert!(text.contains(&hold.engine), "the outcome names the engine");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recovery_outcome_says_how_long_the_engine_was_out() {
        let now = archon_core::now();
        let hold = EngineHold {
            engine: "claude-code".into(),
            cause: crate::engine_login::LoginCause::StageFailed,
            held_at: now - chrono::Duration::minutes(9 * 60 + 47),
            alerted_at: Instant::now(),
            interval: Duration::from_secs(300),
            next_probe: Instant::now(),
            relapse: false,
            announced: true,
        };
        let text = recovered_text(&hold, now, 3);
        assert!(text.contains("after 9 h 47 min out; 3 stage(s)"), "{text}");
        let brief = EngineHold {
            held_at: now - chrono::Duration::minutes(4),
            ..hold
        };
        assert!(recovered_text(&brief, now, 0).contains("after 4 min out"));
    }
}
