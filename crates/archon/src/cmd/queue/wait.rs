//! Subscribe before reading state, so a completion cannot fall between them.
//! A poll archond did not answer is retried: a busy daemon is not a failed item.

use std::process::ExitCode;
use std::time::Duration;

use archon_client::{ArchonClient, FeedSubscription};
use archon_core::ArchonError;
use archon_core::age::Age;
use archon_core::id::QueueItemId;
use archon_core::protocol::{Reply, Request, WaitingReasonCode};
use archon_core::queue::QueueItem;
use tokio::time::{Instant, timeout_at};

use crate::cmd::emit;
use crate::connect::{connect_existing, not_running_text, unexpected};
use crate::views;

pub async fn run(items: Vec<String>, timeout: &str, json: bool) -> anyhow::Result<ExitCode> {
    let duration = Age::parse(timeout)?.duration();
    if duration.is_zero() {
        return Err(ArchonError::Invalid("--timeout must be greater than zero".into()).into());
    }
    let deadline = Instant::now()
        .checked_add(duration)
        .ok_or_else(|| ArchonError::Invalid("--timeout is too long".into()))?;
    let mut rows = Vec::new();
    let mut blocked_dependencies = Vec::new();
    let timed_out = match timeout_at(
        deadline,
        observe(&items, &mut rows, &mut blocked_dependencies),
    )
    .await
    {
        Ok(result) => {
            result?;
            false
        }
        Err(_) => true,
    };
    let text = rows
        .iter()
        .map(|item: &QueueItem| format!("{} {}", item.id, item.state.kind()))
        .chain(blocked_dependencies.iter().cloned())
        .chain(timed_out.then(|| "Timed out waiting for queue items.".to_owned()))
        .collect::<Vec<_>>()
        .join("\n");
    emit(
        json,
        || {
            Ok(
                serde_json::json!({"timed_out": timed_out, "items": rows, "blocked_dependencies": blocked_dependencies}),
            )
        },
        &text,
    )?;
    let code = if timed_out {
        4
    } else if !blocked_dependencies.is_empty() {
        5
    } else if rows.iter().all(|item| item.state.kind() == "succeeded") {
        0
    } else {
        3
    };
    Ok(ExitCode::from(code))
}

/// Polls in a row archond may leave unanswered before `queue wait` gives up;
/// a failed connection, handshake or subscription counts as a poll.
const MAX_FAILED_POLLS: u32 = 8;
/// The pause after the first failed poll; it doubles up to [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(16);

async fn observe(
    items: &[String],
    rows: &mut Vec<QueueItem>,
    blocked_dependencies: &mut Vec<String>,
) -> anyhow::Result<()> {
    let mut ids = Vec::with_capacity(items.len());
    let mut patience = Patience::default();
    let mut session = None;
    let mut lost: Option<String> = None;
    loop {
        let progress = (&mut ids, &mut patience);
        let watched = watch(&mut session, items, progress, rows, blocked_dependencies).await;
        if session.as_ref().is_some_and(Session::is_lost) {
            session = None;
        }
        let error = match watched {
            Ok(Ended::Done) => return Ok(()),
            Ok(Ended::Gone) => return Err(gone(lost.as_deref())),
            Err(error) => error,
        };
        let reason = format!("{error:#}");
        let delay = patience.failed(error)?;
        assert!(!delay.is_zero(), "a retry always pauses");
        lost = Some(reason);
        tokio::time::sleep(delay).await;
    }
}

/// How one session of [`watch`] ended without an error.
enum Ended {
    /// Every item is terminal or waits on a failed dependency.
    Done,
    /// Nothing listens on archond's socket any more.
    Gone,
}

/// Polls on `slot`'s session, opening one when it holds none, until the
/// items are done or an error (a poll, the handshake, the feed) stops it.
async fn watch(
    slot: &mut Option<Session>,
    items: &[String],
    (ids, patience): (&mut Vec<QueueItemId>, &mut Patience),
    rows: &mut Vec<QueueItem>,
    blocked_dependencies: &mut Vec<String>,
) -> anyhow::Result<Ended> {
    if slot.is_none() {
        let Some(opened) = Session::open().await? else {
            return Ok(Ended::Gone);
        };
        *slot = Some(opened);
    }
    let session = slot.as_mut().expect("a session was opened");
    if ids.is_empty() {
        // Resolved whole or not at all, so a lost session resolves them again.
        let mut resolved = Vec::with_capacity(items.len());
        for item in items {
            resolved.push(views::resolve_item(&session.client, item).await?);
        }
        *ids = resolved;
    }
    assert_eq!(ids.len(), items.len(), "every item is resolved once");
    // Reconcile periodically too: a feed notice is a wakeup, not the state itself.
    let period = Duration::from_secs(1);
    let mut reconcile = tokio::time::interval_at(Instant::now() + period, period);
    reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        refresh(&session.client, ids, rows, blocked_dependencies).await?;
        patience.answered();
        if !blocked_dependencies.is_empty() || rows.iter().all(|item| item.state.is_terminal()) {
            return Ok(Ended::Done);
        }
        tokio::select! {
            entry = session.feed.items.recv() => {
                if entry.is_none() {
                    let reason = format!("the feed stopped: {}", session.feed.close_reason());
                    return Err(ArchonError::Unavailable(reason).into());
                }
            }
            _ = reconcile.tick() => {}
        }
    }
}

/// The error for an archond that no longer listens, after `lost` ended the
/// last session; `None` when `queue wait` never reached it.
fn gone(lost: Option<&str>) -> anyhow::Error {
    let reason = match lost {
        None => not_running_text(),
        Some(lost) => format!(
            "archond went away while waiting ({lost}): {}",
            not_running_text()
        ),
    };
    ArchonError::Unavailable(reason).into()
}

/// One connection to a running archond and its feed.
struct Session {
    client: ArchonClient,
    feed: FeedSubscription,
}

impl Session {
    /// A session, or `None` when nothing listens. A daemon that accepts but
    /// does not finish its handshake is busy, not gone: that is an error to retry.
    async fn open() -> anyhow::Result<Option<Self>> {
        // Dedicated autostart takes blocking process/file locks that cannot be
        // cancelled by the deadline. Waiting only observes an existing daemon.
        let Some(client) = connect_existing().await? else {
            let socket = archon_client::default_socket();
            if tokio::net::UnixStream::connect(&socket).await.is_err() {
                return Ok(None);
            }
            let busy = "archond accepts connections but did not complete the handshake";
            return Err(ArchonError::Unavailable(busy.to_owned()).into());
        };
        let feed = client.subscribe_feed(None, true).await?;
        Ok(Some(Self { client, feed }))
    }

    /// Whether the connection or its feed ended, so the next poll needs a new session.
    fn is_lost(&self) -> bool {
        self.client.is_closed() || self.feed.items.is_closed()
    }
}

/// Counts the polls archond left unanswered in a row and paces the retries.
#[derive(Debug, Default)]
struct Patience {
    failed: u32,
}

impl Patience {
    fn answered(&mut self) {
        self.failed = 0;
    }

    /// The pause before polling again after `error`, or the error itself
    /// when it is not transient or [`MAX_FAILED_POLLS`] were reached.
    fn failed(&mut self, error: anyhow::Error) -> anyhow::Result<Duration> {
        let transient = matches!(
            error.downcast_ref::<ArchonError>(),
            Some(ArchonError::Unavailable(_) | ArchonError::Recovering(_))
        );
        if !transient {
            return Err(error);
        }
        self.failed += 1;
        assert!(self.failed > 0, "a failure is counted");
        if self.failed >= MAX_FAILED_POLLS {
            let reason = format!(
                "archond left {} polls in a row unanswered, the last: {error:#}; the items may \
                 still be running (see `archon queue show <id>`)",
                self.failed
            );
            return Err(ArchonError::Unavailable(reason).into());
        }
        let delay = RETRY_FIRST
            .saturating_mul(1 << (self.failed - 1).min(4))
            .min(RETRY_MAX);
        assert!(
            delay >= RETRY_FIRST && delay <= RETRY_MAX,
            "the pause is bounded"
        );
        eprintln!(
            "archon: queue wait: {error:#}; poll {}/{MAX_FAILED_POLLS} failed, retrying in {}s",
            self.failed,
            delay.as_secs()
        );
        Ok(delay)
    }
}

async fn refresh(
    client: &ArchonClient,
    ids: &[QueueItemId],
    rows: &mut Vec<QueueItem>,
    blocked_dependencies: &mut Vec<String>,
) -> anyhow::Result<()> {
    blocked_dependencies.clear();
    for (index, id) in ids.iter().enumerate() {
        let reply = client
            .request(Request::GetItem { item: id.clone() })
            .await?;
        let Reply::ItemDetail(detail) = reply else {
            return Err(unexpected(&reply, "item_detail"));
        };
        assert_eq!(&detail.item.id, id, "the daemon answers for the item asked");
        if let Some(reason) = &detail.waiting_reason
            && reason.code == WaitingReasonCode::DependencyFailed
        {
            blocked_dependencies.push(format!(
                "{}: {}",
                detail.item.id,
                crate::wrap::sanitize_line(&reason.message)
            ));
        }
        if index < rows.len() {
            rows[index] = detail.item;
        } else {
            rows.push(detail.item);
        }
    }
    assert_eq!(rows.len(), ids.len(), "one observation per item");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unavailable() -> anyhow::Error {
        ArchonError::Unavailable("archond did not answer `get_item` within 60s".into()).into()
    }

    #[test]
    fn transient_failures_back_off_and_an_answer_resets_the_count() {
        let mut patience = Patience::default();
        let delays: Vec<_> = (0..6)
            .map(|_| {
                patience
                    .failed(unavailable())
                    .expect("still patient")
                    .as_secs()
            })
            .collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 16]);
        patience.answered();
        let again = patience.failed(unavailable()).expect("patient again");
        assert_eq!(again, RETRY_FIRST, "an answer starts the count over");
    }

    #[test]
    fn the_limit_ends_the_wait_with_a_clear_unavailable_error() {
        let mut patience = Patience::default();
        for _ in 1..MAX_FAILED_POLLS {
            patience.failed(unavailable()).expect("within the limit");
        }
        let error = patience
            .failed(unavailable())
            .expect_err("the limit is reached");
        let text = format!("{error:#}");
        assert!(text.contains("8 polls in a row"), "{text}");
        assert!(text.contains("may still be running"), "{text}");
        assert!(matches!(
            error.downcast_ref::<ArchonError>(),
            Some(ArchonError::Unavailable(_))
        ));
    }

    #[test]
    fn a_failure_that_is_not_transient_is_not_retried() {
        let mut patience = Patience::default();
        let refused = anyhow::Error::from(ArchonError::NotFound("qi_x".into()));
        let error = patience.failed(refused).expect_err("not retried");
        assert!(matches!(
            error.downcast_ref::<ArchonError>(),
            Some(ArchonError::NotFound(_))
        ));
        assert_eq!(
            patience.failed, 0,
            "a real error is not counted as patience"
        );
    }
}
