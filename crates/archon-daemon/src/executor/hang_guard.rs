//! The stage hang guard. Archon sets a stage no wall-clock limit: a stage is
//! stopped only when no agent of its tree, its lead or any agent beneath it,
//! has shown progress for `limits.hang_minutes`. Progress is any event of the
//! tree's agents on archond's fleet stream (an agent created, a turn
//! completed, a usage update as the model outputs, a question, a task or
//! agent changing state), as the stage watchdog's
//! [`Activity`](super::stall::Activity) book records it, or Aether's own
//! newest event of the tree; delivered mail does not count. A tool call still open within its own limit (see `hung`),
//! read from Aether, is progress too. A stop is a stall: an
//! infrastructure failure `limits.infra_retries` retries.

use std::time::Duration;

use archon_core::Timestamp;
use archon_core::aether_ids::AetherAgentId;
use archon_core::config::LimitsConfig;
use archon_core::error::ArchonError;
use archon_core::ports::{DescendantState, OpenToolCall};
use archon_core::run::{StageRun, StageState};

use super::hung;
use super::stall::{self, Heard};
use crate::context::DaemonContext;

/// How long a stage tree may show no progress before it is stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guard {
    pub window: Duration,
    /// The open-tool-call limits, when that check is on.
    pub tool: Option<hung::Limits>,
}

impl Guard {
    /// `None` when `limits.hang_minutes` is 0.
    pub fn of(limits: &LimitsConfig) -> Option<Self> {
        if limits.hang_minutes == 0 {
            return None;
        }
        let window = Duration::from_secs(u64::from(limits.hang_minutes) * 60);
        Some(Self {
            window,
            tool: hung::Limits::of(limits),
        })
    }

    /// How long `call` may stay open and still count as progress: its own
    /// hung-call limit, never shorter than the window.
    fn call_limit(&self, call: &OpenToolCall) -> Duration {
        let own = self.tool.map_or(self.window, |limits| limits.of_call(call));
        own.max(self.window)
    }
}

fn since(now: Timestamp, at: Timestamp) -> Duration {
    (now - at).to_std().unwrap_or(Duration::ZERO)
}

/// The failure `stage`, led by `lead`, settles with when its tree showed no
/// progress for the guard's window at `now`; `None` while it shows some, or
/// while Aether holds it (an approval, a quota, an inspection).
pub(super) async fn check(
    ctx: &DaemonContext,
    guard: &Guard,
    stage: &StageRun,
    lead: &AetherAgentId,
    now: Timestamp,
) -> Result<Option<String>, ArchonError> {
    assert_eq!(
        stage.state,
        StageState::Running,
        "only a running stage hangs"
    );
    assert_eq!(
        stage.aether_agent.as_ref(),
        Some(lead),
        "the stage's own lead"
    );
    // The lead alone costs no call: a lead heard within the window is progress.
    if since(now, ctx.activity.newest(lead, &[], now)) < guard.window {
        return Ok(None);
    }
    if !ctx.activity.may_read_hang(lead, now) {
        return Ok(None);
    }
    let beneath = live_beneath(ctx, lead).await?;
    let heard = ctx.activity.last_heard(lead, &beneath, now);
    let quiet = since(now, heard.at);
    if quiet < guard.window || vouched_for(ctx, guard, lead, now).await? {
        return Ok(None);
    }
    if any_call_in_progress(ctx, guard, lead, &beneath, now).await? {
        return Ok(None);
    }
    Ok(Some(reason(quiet, guard.window, &heard)))
}

/// The live agents beneath `lead`.
async fn live_beneath(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
) -> Result<Vec<AetherAgentId>, ArchonError> {
    let beneath: Vec<AetherAgentId> = ctx
        .backend
        .descendants(lead)
        .await?
        .into_iter()
        .filter(|d| d.state == DescendantState::Live)
        .map(|d| d.agent)
        .collect();
    assert!(!beneath.contains(lead), "a lead is not beneath itself");
    Ok(beneath)
}

/// The failure a stop for `hung`, the lead's call quiet past its own limit,
/// carries once the tree also shows no progress for the window: the call quiet
/// past [`Guard::call_limit`], nothing heard of the tree on the fleet stream and
/// no other call open within its limit; `None` while it shows some. Aether's
/// newest event is not asked: its lease renewals are no output.
pub(super) async fn hung_past_window(
    ctx: &DaemonContext,
    guard: &Guard,
    lead: &AetherAgentId,
    hung: &hung::Hung,
    now: Timestamp,
) -> Result<Option<String>, ArchonError> {
    assert!(hung.silent >= hung.limit, "only a hang past its limit");
    if hung.silent < guard.call_limit(&hung.call) {
        return Ok(None);
    }
    let beneath = live_beneath(ctx, lead).await?;
    let heard = ctx.activity.last_heard(lead, &beneath, now);
    let quiet = since(now, heard.at);
    if quiet < guard.window || any_call_in_progress(ctx, guard, lead, &beneath, now).await? {
        return Ok(None);
    }
    Ok(Some(reason(quiet, guard.window, &heard)))
}

async fn any_call_in_progress(
    ctx: &DaemonContext,
    guard: &Guard,
    lead: &AetherAgentId,
    beneath: &[AetherAgentId],
    now: Timestamp,
) -> Result<bool, ArchonError> {
    for agent in std::iter::once(lead).chain(beneath) {
        if open_call_in_progress(ctx, guard, agent, now).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether Aether vouches for `lead`'s tree: it holds it, so silence is
/// expected, it heard the tree within the window, or it cannot say now.
async fn vouched_for(
    ctx: &DaemonContext,
    guard: &Guard,
    lead: &AetherAgentId,
    now: Timestamp,
) -> Result<bool, ArchonError> {
    match ctx.backend.pulse(lead).await {
        Ok(Some(pulse)) => {
            let heard = pulse
                .last_event_at
                .is_some_and(|at| since(now, at) < guard.window);
            Ok(pulse.held || pulse.inspection || heard)
        }
        // Aether no longer knows the lead: its end settles the stage.
        Ok(None) => Ok(true),
        Err(ArchonError::Unavailable(why)) => {
            tracing::info!(%lead, %why, "pulse unanswered; the hang guard looks again");
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

/// Whether `agent` has a tool call open within its limit at `now`. An
/// unreadable call counts as one: a refused read must not stop a stage.
async fn open_call_in_progress(
    ctx: &DaemonContext,
    guard: &Guard,
    agent: &AetherAgentId,
    now: Timestamp,
) -> Result<bool, ArchonError> {
    let call = match ctx.backend.open_tool_call(agent).await {
        Ok(call) => call,
        Err(error) if error.is_store() => return Err(error),
        Err(error) => {
            tracing::warn!(%agent, %error, "open tool call unread; the hang guard looks again");
            return Ok(true);
        }
    };
    let in_progress = call.is_some_and(|call| {
        let quiet_since = call.last_event_at.max(call.requested_at);
        since(now, quiet_since) < guard.call_limit(&call)
    });
    Ok(in_progress)
}

/// The failure of a stage whose tree was `quiet` for at least `window`,
/// naming the last activity `heard`.
pub(super) fn reason(quiet: Duration, window: Duration, heard: &Heard) -> String {
    assert!(quiet >= window, "only a tree quiet for the window hangs");
    assert!(!window.is_zero(), "a hang guard that is on has a window");
    let at = heard.at.format("%Y-%m-%d %H:%M UTC");
    let last = match &heard.kind {
        Some(kind) => format!("`{kind}` from {} at {at}", heard.agent),
        None => format!(
            "none heard of {} since archond began watching it at {at}",
            heard.agent
        ),
    };
    let text = format!(
        "{}: stopped by the hang guard after no progress for {} min (limits.hang_minutes = {}); \
         last activity: {last}",
        stall::STALLED,
        quiet.as_secs() / 60,
        window.as_secs() / 60,
    );
    assert!(stall::is_stall(&text), "a hang settles as a stall");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minute: i64) -> Timestamp {
        "2026-12-02T12:00:00Z".parse::<Timestamp>().unwrap() + chrono::Duration::minutes(minute)
    }

    fn agent() -> AetherAgentId {
        AetherAgentId::parse("agt_01M5PSP3TDHS01R20WX39T6P5W").unwrap()
    }

    #[test]
    fn the_guard_is_off_at_zero_and_defaults_to_thirty_minutes() {
        let limits = LimitsConfig::default();
        let guard = Guard::of(&limits).unwrap();
        assert_eq!(guard.window, Duration::from_secs(30 * 60));
        let off = LimitsConfig {
            hang_minutes: 0,
            ..limits
        };
        assert_eq!(Guard::of(&off), None);
    }

    #[test]
    fn a_long_check_counts_as_progress_up_to_its_own_limit() {
        let guard = Guard::of(&LimitsConfig::default()).unwrap();
        let call = |command: &str| OpenToolCall {
            id: "call_1".into(),
            name: "Bash".into(),
            command: Some(command.into()),
            requested_at: at(0),
            last_event_at: at(0),
        };
        assert_eq!(
            guard.call_limit(&call("ls")),
            guard.window,
            "never under the window"
        );
        assert_eq!(
            guard.call_limit(&call("make ci")),
            Duration::from_secs(60 * 60)
        );
    }

    #[test]
    fn the_reason_names_the_window_and_the_last_activity() {
        let heard = Heard {
            agent: agent(),
            at: at(0),
            kind: Some("tool.call_completed".into()),
        };
        let window = Duration::from_secs(30 * 60);
        let text = reason(Duration::from_secs(31 * 60 + 5), window, &heard);
        assert!(
            text.starts_with(
                "agent stalled: stopped by the hang guard after no progress for 31 min"
            ),
            "{text}"
        );
        assert!(text.contains("limits.hang_minutes = 30"), "{text}");
        assert!(
            text.contains("last activity: `tool.call_completed` from agt_01M5PSP3TDHS01R20WX39T6P5W at 2026-12-02 12:00 UTC"),
            "{text}"
        );
        let unheard = Heard {
            kind: None,
            ..heard
        };
        assert!(reason(window, window, &unheard).contains("since archond began watching"));
    }
}
