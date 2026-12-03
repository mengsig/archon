//! Subscribe before reading state, so a completion cannot fall between them.
//! A poll archond did not answer is retried: a busy daemon is not a failed item.

use std::process::ExitCode;
use std::time::Duration;

use archon_client::{ArchonClient, FeedSubscription};
use archon_core::ArchonError;
use archon_core::age::Age;
use archon_core::id::QueueItemId;
use archon_core::protocol::{ClientKind, Reply, Request};
use archon_core::queue::{QueueItem, QueueState};
use tokio::time::{Instant, timeout_at};

use crate::cmd::emit;
use crate::connect::{not_running_text, principal, unexpected};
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

/// Consecutive unanswered attempts allowed for one read or initial setup.
const MAX_FAILED_POLLS: u32 = 8;
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(16);

async fn observe(
    items: &[String],
    rows: &mut Vec<QueueItem>,
    blocked_dependencies: &mut Vec<String>,
) -> anyhow::Result<()> {
    assert!(!items.is_empty(), "wait requires at least one item");
    assert!(
        rows.is_empty() && blocked_dependencies.is_empty(),
        "a new observation starts without cached output"
    );
    let mut ids = Vec::with_capacity(items.len());
    let mut connection = Patience::default();
    let mut established = false;
    loop {
        let mut session = open_session(established, &mut connection).await?;
        if !established {
            connection.answered();
            established = true;
        }
        let watched = watch(
            &mut session,
            items,
            &mut ids,
            rows,
            blocked_dependencies,
            &mut connection,
        )
        .await;
        match watched {
            Ok(()) => return Ok(()),
            Err(error) if session.is_lost() => {
                drop(session);
                connection.pause(error, Retry::Reconnect).await?;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn open_session(established: bool, connection: &mut Patience) -> anyhow::Result<Session> {
    let retry = if established {
        Retry::Reconnect
    } else {
        Retry::Poll
    };
    loop {
        let error = match Session::open(established).await {
            Ok(Some(session)) => return Ok(session),
            Ok(None) => {
                assert!(
                    !established,
                    "only startup fails immediately when no daemon listens"
                );
                return Err(ArchonError::Unavailable(not_running_text()).into());
            }
            Err(error) => error,
        };
        connection.pause(error, retry).await?;
    }
}

/// Subscribe before polling, then reconcile even if no feed entry arrives.
async fn watch(
    session: &mut Session,
    items: &[String],
    ids: &mut Vec<QueueItemId>,
    rows: &mut Vec<QueueItem>,
    blocked_dependencies: &mut Vec<String>,
    connection: &mut Patience,
) -> anyhow::Result<()> {
    assert!(ids.len() <= items.len(), "one id per resolved argument");
    for item in &items[ids.len()..] {
        ids.push(
            session
                .poll(|| views::resolve_item(&session.client, item))
                .await?,
        );
    }
    assert_eq!(
        ids.len(),
        items.len(),
        "polling starts after all ids resolve"
    );

    let period = Duration::from_secs(1);
    let mut reconcile = tokio::time::interval_at(Instant::now() + period, period);
    reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        refresh(session, ids, rows, blocked_dependencies).await?;
        connection.answered();
        if !blocked_dependencies.is_empty() || rows.iter().all(|item| item.state.is_terminal()) {
            return Ok(());
        }
        tokio::select! {
            entry = session.feed.items.recv() => {
                if entry.is_none() {
                    return Err(session.feed_stopped());
                }
            }
            _ = reconcile.tick() => {}
        }
    }
}

struct Session {
    client: ArchonClient,
    feed: FeedSubscription,
}

impl Session {
    /// A session, or `None` if no daemon listens on initial startup.
    async fn open(established: bool) -> anyhow::Result<Option<Self>> {
        // Autostart takes process/file locks that cannot be cancelled by the deadline.
        let socket = archon_client::default_socket();
        let client = match ArchonClient::connect(&socket, ClientKind::ArchonCli).await {
            Ok(client) => client.acting_for(principal()),
            Err(error @ ArchonError::Unavailable(_)) if !established => {
                match tokio::net::UnixStream::connect(&socket).await {
                    Err(probe)
                        if matches!(
                            probe.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        return Ok(None);
                    }
                    Err(probe) => {
                        return Err(ArchonError::io(
                            format!("probing {}", socket.display()),
                            probe,
                        )
                        .into());
                    }
                    Ok(_) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        };
        let feed = client.subscribe_feed(None, true).await?;
        Ok(Some(Self { client, feed }))
    }

    fn is_lost(&self) -> bool {
        self.client.is_closed() || self.feed.items.is_closed()
    }

    fn feed_stopped(&self) -> anyhow::Error {
        ArchonError::Unavailable(format!("the feed stopped: {}", self.feed.close_reason())).into()
    }

    /// Retry one read on this session. A lost session must resubscribe before polling.
    async fn poll<T, F>(&self, read: impl Fn() -> F) -> anyhow::Result<T>
    where
        F: Future<Output = anyhow::Result<T>>,
    {
        let mut patience = Patience::default();
        loop {
            if self.feed.items.is_closed() {
                return Err(self.feed_stopped());
            }
            let error = match read().await {
                Ok(value) => return Ok(value),
                Err(error) if self.is_lost() => return Err(error),
                Err(error) => error,
            };
            patience.pause(error, Retry::Poll).await?;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Retry {
    Poll,
    Reconnect,
}

#[derive(Debug, Default)]
struct Patience {
    failed: u32,
}

impl Patience {
    fn answered(&mut self) {
        self.failed = 0;
    }

    async fn pause(&mut self, error: anyhow::Error, retry: Retry) -> anyhow::Result<()> {
        tokio::time::sleep(self.failed(error, retry)?).await;
        Ok(())
    }

    fn failed(&mut self, error: anyhow::Error, retry: Retry) -> anyhow::Result<Duration> {
        if !matches!(
            error.downcast_ref::<ArchonError>(),
            Some(ArchonError::Unavailable(_) | ArchonError::Recovering(_))
        ) {
            return Err(error);
        }
        self.failed = self.failed.saturating_add(1);
        assert!(self.failed > 0, "a failure is counted");
        if retry == Retry::Poll && self.failed >= MAX_FAILED_POLLS {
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
        let retry_note = match retry {
            Retry::Poll => format!("poll {}/{MAX_FAILED_POLLS} failed, retrying", self.failed),
            Retry::Reconnect => "reconnecting".to_owned(),
        };
        eprintln!(
            "archon: queue wait: {error:#}; {retry_note} in {}s",
            delay.as_secs()
        );
        Ok(delay)
    }
}

async fn refresh(
    session: &Session,
    ids: &[QueueItemId],
    rows: &mut Vec<QueueItem>,
    blocked_dependencies: &mut Vec<String>,
) -> anyhow::Result<()> {
    assert!(
        rows.len() <= ids.len(),
        "rows are observations of the watched ids"
    );
    blocked_dependencies.clear();
    for (index, id) in ids.iter().enumerate() {
        let (item, failure) = session.poll(|| item_status(&session.client, id)).await?;
        if let Some(reason) = failure {
            blocked_dependencies.push(format!("{id}: {}", crate::wrap::sanitize_line(&reason)));
        }
        if index < rows.len() {
            assert_eq!(&rows[index].id, id, "a refresh preserves argument order");
            rows[index] = item;
        } else {
            rows.push(item);
        }
    }
    assert_eq!(rows.len(), ids.len(), "one observation per item");
    Ok(())
}

async fn item_status(
    client: &ArchonClient,
    id: &QueueItemId,
) -> anyhow::Result<(QueueItem, Option<String>)> {
    let reply = client
        .request(Request::GetItemStatus { item: id.clone() })
        .await?;
    let Reply::ItemStatus {
        item,
        failed_dependency,
    } = reply
    else {
        return Err(unexpected(&reply, "item_status"));
    };
    assert_eq!(&item.id, id, "the daemon answers for the requested item");
    assert!(
        failed_dependency.is_none()
            || matches!(item.state, QueueState::Queued | QueueState::Blocked { .. }),
        "only queued or blocked items wait for dependencies"
    );
    Ok((*item, failed_dependency))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unavailable() -> anyhow::Error {
        ArchonError::Unavailable("archond did not answer `get_item_status` within 60s".into())
            .into()
    }

    #[test]
    fn transient_failures_back_off_and_an_answer_resets_the_count() {
        let mut patience = Patience::default();
        let delays: Vec<_> = (0..6)
            .map(|_| {
                patience
                    .failed(unavailable(), Retry::Poll)
                    .expect("still patient")
                    .as_secs()
            })
            .collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 16]);
        patience.answered();
        let again = patience
            .failed(unavailable(), Retry::Poll)
            .expect("patient again");
        assert_eq!(again, RETRY_FIRST, "an answer starts the count over");
    }

    #[test]
    fn the_limit_ends_the_wait_with_a_clear_unavailable_error() {
        let mut patience = Patience::default();
        for _ in 1..MAX_FAILED_POLLS {
            patience
                .failed(unavailable(), Retry::Poll)
                .expect("within the limit");
        }
        let error = patience
            .failed(unavailable(), Retry::Poll)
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
        let error = patience
            .failed(refused, Retry::Poll)
            .expect_err("not retried");
        assert!(matches!(
            error.downcast_ref::<ArchonError>(),
            Some(ArchonError::NotFound(_))
        ));
        assert_eq!(
            patience.failed, 0,
            "a real error is not counted as patience"
        );
    }

    #[test]
    fn reconnects_continue_at_the_backoff_cap_past_the_poll_limit() {
        let mut patience = Patience::default();
        for _ in 0..=MAX_FAILED_POLLS {
            let delay = patience.failed(unavailable(), Retry::Reconnect).unwrap();
            assert!(delay <= RETRY_MAX);
        }
        assert_eq!(
            patience.failed(unavailable(), Retry::Reconnect).unwrap(),
            RETRY_MAX,
        );
    }
}
