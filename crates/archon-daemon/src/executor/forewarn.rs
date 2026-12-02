//! The deadline warning: once a running stage enters the reserve its contract
//! names ([`deadline::reserve_minutes`] of its effective window, which ends at
//! its item's deadline when that is earlier), the sweep tells its agent, once
//! per stage run, to commit what works and report. A run woken at its
//! deadline was told so already and is not warned.

use archon_core::Timestamp;
use archon_core::deadline;
use archon_core::error::ArchonError;
use archon_core::run::{StageRun, StageState};

use super::{resume, spawn};
use crate::context::DaemonContext;

/// When `deadline`, ending a window of `timeout_minutes`, is near enough to warn.
fn warn_at(deadline: Timestamp, timeout_minutes: u32) -> Timestamp {
    let left = chrono::Duration::minutes(i64::from(deadline::reserve_minutes(timeout_minutes)));
    assert!(
        left > chrono::Duration::zero(),
        "a warning comes before the deadline"
    );
    deadline - left
}

/// What the agent is told; the same words each time, so a repeated send
/// under the same key is one message. `item` says the item's deadline binds.
fn warning(deadline: Timestamp, timeout_minutes: u32, item: bool) -> String {
    let left = deadline::reserve_minutes(timeout_minutes);
    let whose = match item {
        true => "your item's deadline, which its caller set and Archon never extends,",
        false => "your stage deadline",
    };
    let text = format!(
        "Archon: {whose} is {} (about {left} min from now), when Archon stops you \
         and every agent you delegated to. Start nothing new: finish verifying, commit what \
         works, run no check you cannot wait for in the foreground, and report as your \
         instructions ask before then, naming what is unverified or unfinished: time running \
         out never makes unverified work pass.",
        deadline.format("%Y-%m-%d %H:%M UTC"),
    );
    assert!(
        text.contains("commit what works"),
        "the warning says what to do"
    );
    text
}

/// Warn each of the `running` stages whose deadline nears at `now` and that
/// was not warned yet. One Aether did not answer for is warned next sweep.
pub(super) async fn sweep(
    ctx: &DaemonContext,
    running: &[StageRun],
    now: Timestamp,
) -> Result<(), ArchonError> {
    for stage in running {
        assert_eq!(
            stage.state,
            StageState::Running,
            "only a running stage is warned"
        );
        let Some(agent) = &stage.aether_agent else {
            continue;
        };
        let Some(text) = owed(&*ctx.store.lock().await, stage, now)? else {
            continue;
        };
        let key = format!("{}:deadline-warning", stage.id);
        match ctx.backend.send_note(agent, &text, &key).await {
            Ok(()) => {}
            Err(error) if resume::unanswered(&error) => {
                tracing::info!(stage = %stage.id, %error, "deadline warning unanswered; sent again next sweep");
                continue;
            }
            Err(error) if error.is_store() => return Err(error),
            // Most likely the agent ended; it is not asked again.
            Err(refusal) => {
                tracing::warn!(stage = %stage.id, %agent, %refusal, "deadline warning refused");
            }
        }
        mark(&mut *ctx.store.lock().await, stage)?;
    }
    Ok(())
}

/// The warning `stage` is owed at `now`; `None` before its time, once it
/// was warned, for a deadline wake and for a stage no item deadline binds.
fn owed(
    store: &archon_queue::Store,
    stage: &StageRun,
    now: Timestamp,
) -> Result<Option<String>, ArchonError> {
    let stored = match spawn::load_spawn(store, &stage.id) {
        Ok(stored) => stored,
        Err(ArchonError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    // Only an item's deadline stops a stage: a park's or an older archond's is lifted.
    let Some(deadline) = stored.item_deadline.and(stored.request.deadline) else {
        return Ok(None);
    };
    if stored.deadline_warned || stored.deadline_wake || stored.timeout_minutes == 0 {
        return Ok(None);
    }
    if now < warn_at(deadline, stored.timeout_minutes) {
        return Ok(None);
    }
    let item = stored.item_deadline == Some(deadline);
    Ok(Some(warning(deadline, stored.timeout_minutes, item)))
}

/// Record that `stage`'s agent was warned, so no later sweep warns it again.
fn mark(store: &mut archon_queue::Store, stage: &StageRun) -> Result<(), ArchonError> {
    let mut stored = spawn::load_spawn(store, &stage.id)?;
    assert!(!stored.deadline_wake, "a deadline wake is not warned");
    stored.deadline_warned = true;
    spawn::save_spawn(store, &stage.id, &stored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_warning_comes_as_the_contract_s_reserve_begins() {
        let deadline = archon_core::now();
        let minutes = |window| (deadline - warn_at(deadline, window)).num_minutes();
        assert_eq!(minutes(60), 12, "a fifth of a long window");
        assert_eq!(minutes(150), 30);
        assert_eq!(minutes(30), 10, "at least ten minutes");
        assert_eq!(minutes(1), 1, "never more than the window");
    }

    #[test]
    fn the_warning_names_the_deadline_and_the_minutes_left() {
        let deadline = "2026-11-01T14:30:00Z".parse::<Timestamp>().unwrap();
        let text = warning(deadline, 150, false);
        assert!(
            text.contains("your stage deadline is 2026-11-01 14:30 UTC"),
            "{text}"
        );
        assert!(text.contains("about 30 min"), "{text}");
        assert!(text.contains("never makes unverified work pass"), "{text}");
        assert_eq!(
            text,
            warning(deadline, 150, false),
            "the same words each time"
        );
        let item = warning(deadline, 40, true);
        assert!(item.contains("your item's deadline"), "{item}");
        assert!(item.contains("about 10 min"), "{item}");
    }
}
