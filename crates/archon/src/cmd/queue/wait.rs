//! Subscribe before reading state, so a completion cannot fall between them.
//! A poll archond did not answer is retried: a busy daemon is not a failed item.

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use archon_client::{ArchonClient, FeedSubscription};
use archon_core::ArchonError;
use archon_core::age::Age;
use archon_core::id::QueueItemId;
use archon_core::protocol::{ClientKind, Reply, Request, WaitingReasonCode, feature};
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
        observe(
            &archon_client::default_socket(),
            &items,
            &mut rows,
            &mut blocked_dependencies,
        ),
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
    socket: &Path,
    items: &[String],
    rows: &mut Vec<QueueItem>,
    blocked_dependencies: &mut Vec<String>,
) -> anyhow::Result<()> {
    assert!(!items.is_empty(), "wait requires at least one item");
    assert!(
        rows.is_empty() && blocked_dependencies.is_empty(),
        "a new observation starts without cached output"
    );
    let mut watched_items = Vec::with_capacity(items.len());
    let mut resolution = Patience::default();
    let mut connection = Patience::default();
    let mut established = false;
    loop {
        let mut session = open_session(socket, established, &mut connection).await?;
        if !established {
            connection.answered();
            established = true;
        }
        let watched = watch(
            &mut session,
            items,
            &mut watched_items,
            rows,
            blocked_dependencies,
            &mut resolution,
            &mut connection,
        )
        .await;
        match watched {
            Ok(()) => return Ok(()),
            Err(WatchError::Lost(error)) => {
                drop(session);
                connection.pause(error, Retry::Reconnect).await?;
            }
            Err(WatchError::Read(error)) => return Err(error),
        }
    }
}

async fn open_session(
    socket: &Path,
    established: bool,
    connection: &mut Patience,
) -> anyhow::Result<Session> {
    let retry = if established {
        Retry::Reconnect
    } else {
        Retry::Poll
    };
    loop {
        let error = match Session::open(socket, established).await {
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
    watched: &mut Vec<WatchedItem>,
    rows: &mut Vec<QueueItem>,
    blocked_dependencies: &mut Vec<String>,
    resolution: &mut Patience,
    connection: &mut Patience,
) -> Result<(), WatchError> {
    assert!(watched.len() <= items.len(), "one id per resolved argument");
    for item in &items[watched.len()..] {
        let id = session
            .poll(resolution, || async {
                views::resolve_item_call(&session.client, item)
                    .await
                    .map_err(|error| session.transport_error(error.into()))?
                    .map_err(WatchError::Read)
            })
            .await?;
        watched.push(WatchedItem {
            id,
            patience: Patience::default(),
        });
    }
    assert_eq!(
        watched.len(),
        items.len(),
        "polling starts after all ids resolve"
    );

    let period = Duration::from_secs(1);
    let mut reconcile = tokio::time::interval_at(Instant::now() + period, period);
    reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        refresh(session, watched, rows, blocked_dependencies).await?;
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

enum WatchError {
    Lost(anyhow::Error),
    Read(anyhow::Error),
}

impl Session {
    /// A session, or `None` if no daemon listens on initial startup.
    async fn open(socket: &Path, established: bool) -> anyhow::Result<Option<Self>> {
        // Autostart takes process/file locks that cannot be cancelled by the deadline.
        let client = match ArchonClient::connect(socket, ClientKind::ArchonCli).await {
            Ok(client) => client.acting_for(principal()),
            Err(error @ ArchonError::Unavailable(_)) if !established => {
                match tokio::net::UnixStream::connect(socket).await {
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

    fn feed_stopped(&self) -> WatchError {
        let reason = format!("the feed stopped: {}", self.feed.close_reason());
        WatchError::Lost(ArchonError::Unavailable(reason).into())
    }

    fn transport_error(&self, error: anyhow::Error) -> WatchError {
        if self.is_lost() {
            WatchError::Lost(error)
        } else {
            WatchError::Read(error)
        }
    }

    async fn read(&self, request: Request) -> Result<Reply, WatchError> {
        self.client
            .call(request)
            .await
            .map_err(|error| self.transport_error(error.into()))?
            .map_err(|refusal| WatchError::Read(archon_client::refusal_error(refusal).into()))
    }

    /// Retry one read on this session while preserving its budget on reattachment.
    async fn poll<T, F>(
        &self,
        patience: &mut Patience,
        read: impl Fn() -> F,
    ) -> Result<T, WatchError>
    where
        F: Future<Output = Result<T, WatchError>>,
    {
        loop {
            if self.feed.items.is_closed() {
                return Err(self.feed_stopped());
            }
            match read().await {
                Ok(value) => {
                    patience.answered();
                    return Ok(value);
                }
                Err(WatchError::Read(error)) => {
                    patience
                        .pause(error, Retry::Poll)
                        .await
                        .map_err(WatchError::Read)?;
                }
                Err(lost @ WatchError::Lost(_)) => return Err(lost),
            }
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

struct WatchedItem {
    id: QueueItemId,
    patience: Patience,
}

async fn refresh(
    session: &Session,
    watched: &mut [WatchedItem],
    rows: &mut Vec<QueueItem>,
    blocked_dependencies: &mut Vec<String>,
) -> Result<(), WatchError> {
    assert!(
        rows.len() <= watched.len(),
        "rows are observations of the watched ids"
    );
    blocked_dependencies.clear();
    for (index, watched_item) in watched.iter_mut().enumerate() {
        let id = &watched_item.id;
        let (item, failure) = session
            .poll(&mut watched_item.patience, || item_status(session, id))
            .await?;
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
    assert_eq!(rows.len(), watched.len(), "one observation per item");
    Ok(())
}

async fn item_status(
    session: &Session,
    id: &QueueItemId,
) -> Result<(QueueItem, Option<String>), WatchError> {
    if !session
        .client
        .welcome()
        .features
        .iter()
        .any(|name| name == feature::ITEM_STATUS)
    {
        let reply = session.read(Request::GetItem { item: id.clone() }).await?;
        let Reply::ItemDetail(detail) = reply else {
            return Err(WatchError::Read(unexpected(&reply, "item_detail")));
        };
        assert_eq!(
            &detail.item.id, id,
            "the daemon answers for the requested item"
        );
        let failure = detail
            .waiting_reason
            .filter(|reason| reason.code == WaitingReasonCode::DependencyFailed)
            .map(|reason| reason.message);
        return Ok((detail.item, failure));
    }
    let reply = session
        .read(Request::GetItemStatus { item: id.clone() })
        .await?;
    let Reply::ItemStatus {
        item,
        failed_dependency,
    } = reply
    else {
        return Err(WatchError::Read(unexpected(&reply, "item_status")));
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

    #[tokio::test(start_paused = true)]
    async fn queue_wait_stops_at_eight_refusals_across_two_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("archond.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let id = QueueItemId::new();
        let items = [id.to_string()];
        let mut rows = Vec::new();
        let mut blocked = Vec::new();
        let serve = async {
            drop(refuse_status_reads(&listener, &id, 7).await);
            let (mut reader, _writer) = refuse_status_reads(&listener, &id, 1).await;
            let next: Option<archon_core::protocol::ClientFrame> =
                archon_client::framing::read_frame(&mut reader)
                    .await
                    .unwrap();
            assert!(next.is_none(), "no ninth request is sent: {next:?}");
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(120), async {
            tokio::join!(observe(&socket, &items, &mut rows, &mut blocked), serve)
        })
        .await
        .expect("the eighth refusal ends the wait");
        let error = result.expect_err("eight explicit refusals with no answer");
        assert!(matches!(
            error.downcast_ref(),
            Some(ArchonError::Unavailable(_))
        ));
        assert!(
            error.to_string().contains("8 polls in a row unanswered"),
            "{error:#}"
        );
        assert!(rows.is_empty());
    }

    async fn refuse_status_reads(
        listener: &tokio::net::UnixListener,
        item: &QueueItemId,
        refusals: usize,
    ) -> (
        tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>,
        tokio::net::unix::OwnedWriteHalf,
    ) {
        use archon_client::framing::{read_frame, write_frame};
        use archon_core::protocol::{
            ClientFrame, ErrorReply, PROTOCOL_VERSION, ServerFrame, Welcome,
        };

        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(reader);
        for index in 0..refusals + 2 {
            let frame: ClientFrame = read_frame(&mut reader).await.unwrap().unwrap();
            let request = match frame.request {
                Request::ForAgent { request, .. } => *request,
                request => request,
            };
            let result = match (index, request) {
                (0, Request::Hello { .. }) => Ok(Reply::Welcome(Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    daemon_version: "fixture".to_owned(),
                    pid: std::process::id(),
                    min_protocol_version: PROTOCOL_VERSION,
                    features: vec![feature::ITEM_STATUS.to_owned()],
                    device: None,
                })),
                (1, Request::SubscribeFeed { .. }) => Ok(Reply::Subscribed { id: 1, last_seq: 0 }),
                (index, Request::GetItemStatus { item: asked }) if index >= 2 => {
                    assert_eq!(&asked, item);
                    Err(ErrorReply::from(&ArchonError::Unavailable(
                        "busy".to_owned(),
                    )))
                }
                (_, other) => panic!("unexpected request {other:?} at {index}"),
            };
            write_frame(
                &mut writer,
                &ServerFrame::Reply {
                    id: frame.id,
                    result,
                },
            )
            .await
            .unwrap();
        }
        (reader, writer)
    }
}
