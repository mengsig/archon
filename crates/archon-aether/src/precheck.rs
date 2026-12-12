//! A bounded retry policy for event reads made by the verdict precheck.

use std::future::Future;
use std::time::Duration;

use archon_core::error::ArchonError;
use tokio::time::{Instant, sleep_until};

use crate::connection::Answer;

const BUDGET: Duration = Duration::from_secs(180);
// Incident reads took up to 97 s. Give them time before sending another request.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(110);
const BACKOFF: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];
const _: () = assert!(ATTEMPT_TIMEOUT.as_secs() < BUDGET.as_secs());
const _: () = assert!(BACKOFF[0].as_secs() < BACKOFF[1].as_secs());

tokio::task_local! {
    static EVENT_DEADLINE: Instant;
}

/// Let event reads in this precheck retry without changing other Aether calls.
/// All pages in the precheck share the same deadline.
pub async fn with_precheck_event_retries<F: Future>(precheck: F) -> F::Output {
    EVENT_DEADLINE
        .scope(Instant::now() + BUDGET, precheck)
        .await
}

pub(crate) fn deadline() -> Option<Instant> {
    EVENT_DEADLINE.try_with(|deadline| *deadline).ok()
}

pub(crate) async fn read_events<F: Future<Output = Answer>>(
    deadline: Instant,
    mut read: impl FnMut(Duration) -> F,
) -> Answer {
    let mut last_failure = None;
    for backoff in BACKOFF.into_iter().map(Some).chain([None]) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let reason = match read(ATTEMPT_TIMEOUT.min(remaining)).await {
            Err(ArchonError::Unavailable(reason)) => reason,
            answer => return answer,
        };
        last_failure = Some(reason);
        let Some(backoff) = backoff else {
            break;
        };
        let retry_at = Instant::now() + backoff;
        if retry_at >= deadline {
            break;
        }
        tracing::debug!(
            reason = last_failure.as_deref(),
            ?backoff,
            "retrying the verdict precheck event read"
        );
        sleep_until(retry_at).await;
    }
    let last_failure = last_failure
        .as_deref()
        .unwrap_or("the deadline expired before this event page could be read");
    Err(ArchonError::Unavailable(format!(
        "Verdict precheck could not run because aetherd was slow or unavailable while reading events. \
         Resubmit `submit_verdict` shortly. The last event-read failure was {last_failure}."
    )))
}
