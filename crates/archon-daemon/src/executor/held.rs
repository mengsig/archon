//! A stage whose agents Aether holds (`blocked` on a usage limit or
//! credentials, or waiting for an approval) is suspended, not failed: its
//! deadline is moved on before it passes, so neither Aether nor the sweep
//! ends it for time it could not work. An agent blocked for inspection counts
//! only while the watchdog is on, which resumes it or fails its stage; with
//! the watchdog off it keeps its deadline and cannot wait forever.

use archon_core::Timestamp;
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::{AgentUpdate, Descendant, DescendantState};
use archon_core::run::{StageRun, StageState};

use super::{resume, spawn, stall};
use crate::context::DaemonContext;

/// A held stage whose deadline is this near has it moved.
pub(super) const MARGIN_MINUTES: i64 = 10;
/// How far past `now` a held stage's deadline is moved.
const EXTENSION_MINUTES: i64 = 30;

/// Whether `deadline` is near enough at `now` for a held stage to move it.
pub(super) fn near(deadline: Timestamp, now: Timestamp) -> bool {
    deadline < now + chrono::Duration::minutes(MARGIN_MINUTES)
}

/// Move the deadline of `stage` if Aether holds its tree; `Some(true)` when it
/// now lies ahead, `None` when Aether did not answer whether it holds it. An
/// update it refuses leaves it as is; a later one a steer stored is kept.
pub(super) async fn hold_deadline(
    ctx: &DaemonContext,
    stage: &StageRun,
    now: Timestamp,
) -> Result<Option<bool>, ArchonError> {
    assert_eq!(
        stage.state,
        StageState::Running,
        "only a running stage is held"
    );
    let Some(lead) = &stage.aether_agent else {
        return Ok(Some(false));
    };
    let pulse = match ctx.backend.pulse(lead).await {
        Ok(pulse) => pulse,
        Err(error) if resume::unanswered(&error) => {
            tracing::info!(%lead, %error, "pulse unanswered; whether it is held is read again next sweep");
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let watched = stall::Policy::of(&ctx.config.limits).is_some();
    if !pulse.is_some_and(|pulse| pulse.held || (pulse.inspection && watched)) {
        return Ok(Some(false));
    }
    match move_deadline(ctx, stage, lead, now).await {
        Ok(ahead) => Ok(ahead),
        Err(error) if resume::unanswered(&error) => {
            tracing::info!(%lead, %error, "deadline move unanswered; tried again next sweep");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Move held `stage`'s deadline, Aether's first, to 30 min past `now` but
/// never past the item's deadline. `None` while a helper raise needs retrying.
async fn move_deadline(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    now: Timestamp,
) -> Result<Option<bool>, ArchonError> {
    assert_eq!(
        stage.state,
        StageState::Running,
        "only a running stage is held"
    );
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(lead),
        "the stage's own lead"
    );
    // A steer's owed deadline is sent under the same lock, so neither lowers the other.
    let _steering = ctx.coordination.steering.hold(&stage.id).await;
    let Some((stored, item)) = running_deadline(ctx, &stage.id).await? else {
        return Ok(Some(false));
    };
    let held = now + chrono::Duration::minutes(EXTENSION_MINUTES);
    let until = archon_core::deadline::bounded(held, item);
    if until <= now {
        return Ok(Some(false));
    }
    if stored >= until {
        return Ok(Some(true));
    }
    match raise(ctx, lead, until).await? {
        Raise::Complete => {}
        Raise::LeadRefused => return Ok(Some(false)),
        Raise::HelperPending => return Ok(None),
    }
    let kept = spawn::move_deadline(&mut *ctx.store.lock().await, &stage.id, until)?;
    // A steer stored a later one while ours was sent; Aether gets that again.
    if kept > until {
        return Ok(match raise(ctx, lead, kept).await? {
            Raise::Complete => Some(true),
            Raise::LeadRefused => Some(false),
            Raise::HelperPending => None,
        });
    }
    tracing::info!(stage = %stage.id, deadline = %kept, "agent held by Aether; deadline moved");
    Ok(Some(true))
}

/// The deadline in stage `id`'s stored request as it is now, with the item's
/// deadline that bounds it; `None` once the stage stopped running or has none.
async fn running_deadline(
    ctx: &DaemonContext,
    id: &StageRunId,
) -> Result<Option<(Timestamp, Option<Timestamp>)>, ArchonError> {
    let store = ctx.store.lock().await;
    if store.stage_run(id)?.state != StageState::Running {
        return Ok(None);
    }
    let stored = spawn::load_spawn(&store, id)?;
    Ok(stored.request.deadline.map(|at| (at, stored.item_deadline)))
}

#[derive(PartialEq, Eq)]
enum Raise {
    Complete,
    LeadRefused,
    HelperPending,
}

/// Raise the deadline of `lead` and the agents beneath it to `until`.
async fn raise(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    until: Timestamp,
) -> Result<Raise, ArchonError> {
    let update = AgentUpdate {
        deadline: Some(until),
        ..AgentUpdate::default()
    };
    assert!(!update.is_empty(), "a raise changes the deadline");
    let raised = match ctx.backend.supports_subtree_update().await? {
        true => ctx
            .backend
            .update_subtree(lead, update)
            .await
            .map(|()| Raise::Complete),
        false => raise_each(ctx, lead, update).await,
    };
    match raised {
        Ok(outcome) => Ok(outcome),
        Err(error) if resume::unanswered(&error) || error.is_store() => Err(error),
        Err(refusal) => {
            tracing::warn!(%lead, %refusal, "held agent's deadline not moved");
            Ok(Raise::LeadRefused)
        }
    }
}

/// Raise `lead`, then each live helper beneath it whose deadline is lower,
/// for an Aether that cannot update a subtree: a held helper may be the one
/// Aether holds. Only an ended helper can refuse without delaying the raise.
async fn raise_each(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    update: AgentUpdate,
) -> Result<Raise, ArchonError> {
    let until = update.deadline.expect("a raise sets a deadline");
    ctx.backend.update_agent(lead, update.clone()).await?;
    let helpers = match ctx.backend.descendants(lead).await {
        Ok(helpers) => helpers,
        Err(error) if error.is_store() || resume::unanswered(&error) => return Err(error),
        Err(error) => {
            tracing::warn!(%lead, %error, "helpers unread; deadline raise remains pending");
            return Ok(Raise::HelperPending);
        }
    };
    let lower = helpers.iter().filter(|helper| {
        helper.state == DescendantState::Live && helper.deadline.is_some_and(|d| d < until)
    });
    let mut outcome = Raise::Complete;
    for helper in lower {
        assert_ne!(&helper.agent, lead, "an agent is not beneath itself");
        match ctx
            .backend
            .update_agent(&helper.agent, update.clone())
            .await
        {
            Ok(()) => {}
            Err(error) if resume::unanswered(&error) || error.is_store() => return Err(error),
            Err(refusal) => {
                let stopped = match ctx.backend.is_stopped(&helper.agent).await {
                    Ok(stopped) => stopped,
                    Err(error) if error.is_store() => return Err(error),
                    Err(error) => {
                        tracing::warn!(agent = %helper.agent, %error, "helper state unread; deadline raise remains pending");
                        false
                    }
                };
                tracing::warn!(agent = %helper.agent, %refusal, stopped, "helper deadline not raised");
                if !stopped {
                    outcome = Raise::HelperPending;
                }
            }
        }
    }
    Ok(outcome)
}

/// The deadline the sweep enforces for `spawn` at `now`, and the one Aether's
/// is to be lifted to. Only an item's deadline stops a stage: without one,
/// nothing is enforced and a park is lifted a day before it lapses; an
/// older archond's stage deadline is lifted to the item's, which is enforced.
pub(super) fn deadline_of(
    spawn: &spawn::StoredSpawn,
    now: Timestamp,
) -> (Option<Timestamp>, Option<Timestamp>) {
    let Some(item) = spawn.item_deadline else {
        let lift = match spawn.request.deadline {
            Some(stored) => park_lift(stored, now, !spawn.hang_guarded),
            None if spawn.resume.is_some() => Some(resume::parked_until(now)),
            None => None,
        };
        return (None, lift);
    };
    if spawn.hang_guarded {
        // A wake or a hold moves it, never past the item's.
        let stored = spawn.request.deadline.map_or(item, |at| at.min(item));
        let repair = (spawn.deadline_cap_pending && item > now).then_some(stored);
        return (Some(stored), repair);
    }
    (Some(item), (item > now).then_some(item))
}

fn park_lift(stored: Timestamp, now: Timestamp, legacy: bool) -> Option<Timestamp> {
    let lapses = stored - now <= chrono::Duration::days(1);
    (lapses || legacy).then(|| resume::parked_until(now).max(stored))
}

/// Lift legacy deadlines and expiring parks, and retry pending child caps.
/// Each check is throttled to once a minute.
pub(super) async fn lift(
    ctx: &DaemonContext,
    unbound: &[StageRun],
    now: Timestamp,
) -> Result<(), ArchonError> {
    for stage in unbound {
        assert_eq!(
            stage.state,
            StageState::Running,
            "only a running stage is lifted"
        );
        let Some(lead) = stage.aether_agent.as_ref() else {
            continue;
        };
        match lift_one(ctx, stage, lead, now).await {
            Ok(()) => {}
            Err(error) if resume::unanswered(&error) => {
                tracing::info!(%lead, %error, "deadline lift unanswered; tried again next sweep");
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

async fn lift_one(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    now: Timestamp,
) -> Result<(), ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    let _steering = ctx.coordination.steering.hold(&stage.id).await;
    let stored = {
        let store = ctx.store.lock().await;
        if store.stage_run(&stage.id)?.state != StageState::Running {
            return Ok(());
        }
        spawn::load_spawn(&store, &stage.id)?
    };
    let Some(until) = deadline_of(&stored, now).1 else {
        return Ok(());
    };
    assert!(stored.item_deadline.is_none_or(|item| until <= item));
    let cap = stored
        .item_deadline
        .filter(|_| !stored.hang_guarded || stored.deadline_cap_pending);
    let readable = if stored.hang_guarded && cap.is_some() {
        ctx.activity.may_read_cap(lead, now)
    } else {
        ctx.activity.may_read_deadline(lead, now)
    };
    if !readable {
        return Ok(());
    }
    let lift = until > now && stored.request.deadline != Some(until);
    if lift && raise(ctx, lead, until).await? != Raise::Complete {
        return Ok(());
    }
    if let Some(item) = cap
        && !cap_helpers(ctx, lead, item).await?
    {
        return Ok(());
    }
    let mut store = ctx.store.lock().await;
    if store.stage_run(&stage.id)?.state != StageState::Running {
        return Ok(());
    }
    let mut current = spawn::load_spawn(&store, &stage.id)?;
    if lift {
        current.request.deadline = Some(until);
    }
    if !current.hang_guarded {
        current.hang_guarded = true;
        current.timeout_wake |= current.deadline_wake;
        current.deadline_wake = false;
        current.deadline_warned = false;
    }
    current.deadline_cap_pending = false;
    spawn::save_spawn(&mut store, &stage.id, &current)?;
    tracing::info!(stage = %stage.id, deadline = %until, "stage deadline lifted");
    Ok(())
}

/// Aether's subtree raise only moves earlier deadlines.
async fn cap_helpers(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    item: Timestamp,
) -> Result<bool, ArchonError> {
    let mut repaired = false;
    for helper in ctx.backend.descendants(lead).await? {
        if !over_item(&helper, item) {
            continue;
        }
        repaired = true;
        assert_ne!(&helper.agent, lead, "a lead is not its own helper");
        let update = AgentUpdate {
            deadline: Some(item),
            ..AgentUpdate::default()
        };
        match ctx.backend.update_agent(&helper.agent, update).await {
            Ok(()) => {}
            Err(error) if error.is_store() || resume::unanswered(&error) => return Err(error),
            Err(refusal) => {
                let stopped = ctx.backend.is_stopped(&helper.agent).await?;
                tracing::warn!(agent = %helper.agent, %refusal, stopped, "legacy helper deadline not capped");
                if !stopped {
                    return Ok(false);
                }
            }
        }
    }
    if !repaired {
        return Ok(true);
    }
    // A helper can delegate with its old deadline while its update is in flight.
    let current = ctx.backend.descendants(lead).await?;
    Ok(!current.iter().any(|helper| over_item(helper, item)))
}

pub(super) fn over_item(helper: &Descendant, item: Timestamp) -> bool {
    helper.state == DescendantState::Live && helper.deadline.is_some_and(|at| at > item)
}

/// Hold the deadlines of the `nearing` stages Aether holds, each read at
/// most once a minute, and return the `expired` ones it says it does not
/// hold; one it did not answer for waits for the next sweep.
pub(super) async fn sweep(
    ctx: &DaemonContext,
    expired: Vec<StageRun>,
    nearing: &[StageRun],
    now: Timestamp,
) -> Result<Vec<StageRunId>, ArchonError> {
    for stage in nearing {
        assert_eq!(
            stage.state,
            StageState::Running,
            "only a running stage nears its deadline"
        );
        let readable = stage
            .aether_agent
            .as_ref()
            .is_some_and(|lead| ctx.activity.may_read_deadline(lead, now));
        if readable {
            hold_deadline(ctx, stage, now).await?;
        }
    }
    let mut due = Vec::with_capacity(expired.len());
    for stage in expired {
        let held = match stage.state {
            StageState::Running => hold_deadline(ctx, &stage, now).await?,
            _ => Some(false),
        };
        if held == Some(false) {
            due.push(stage.id);
        }
    }
    Ok(due)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn park_lift_uses_the_sweep_clock_and_the_one_day_threshold() {
        let now: Timestamp = "2300-01-01T00:00:00Z".parse().unwrap();
        let last_day = now + chrono::Duration::days(1);
        let horizon = now + chrono::Duration::days(7);
        assert_eq!(park_lift(last_day, now, false), Some(horizon));
        assert_eq!(
            park_lift(last_day + chrono::Duration::seconds(1), now, false),
            None
        );
        assert_eq!(
            park_lift(now - chrono::Duration::days(90), now, false),
            Some(horizon)
        );
    }
}
