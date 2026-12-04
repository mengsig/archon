//! The socket server over a real Unix socket in a temp directory: hello,
//! requests, feed subscription with catch-up and live items, MCP refusals,
//! a second daemon refused (also mid-start), and `Shutdown`.

use crate::common;

use std::io::{BufRead as _, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;

use archon_client::framing::{read_frame, write_frame};
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::notify::{FeedEntry, FeedItem, NotificationKind};
use archon_core::protocol::{
    Clearable, ClientFrame, ClientKind, ErrorCode, ErrorReply, ItemDetail, ItemPatch,
    MIN_WEB_PROTOCOL_VERSION, PROTOCOL_VERSION, Reply, RepoPatch, RepoRef, Request, ServerFrame,
    feature,
};
use archon_core::queue::{MAX_BRIEF_BYTES, QueueItem};
use archon_core::repo::{Repo, ShipMode};
use archon_core::steer::Steer;
use archon_daemon::server;
use archon_queue::store::keys;
use common::{Harness, PIPELINE, REPO_NAME};
use tokio::io::BufReader;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

const WAIT: Duration = Duration::from_secs(5);
const LARGE_REPLY_WAIT: Duration = Duration::from_secs(30);

#[tokio::test]
async fn a_socket_amendment_accounts_for_existing_and_patched_tags() {
    let h = Harness::new().await;
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let mut client = Client::hello(&h.ctx.paths.socket, ClientKind::ArchonCli).await;
    client.reply_wait = LARGE_REPLY_WAIT;
    let tags = vec!["t".repeat(8 * MAX_BRIEF_BYTES)];
    let text = "x".repeat(MAX_BRIEF_BYTES);
    for existing_tags in [true, false] {
        let mut feed = Vec::new();
        let mut request =
            common::enqueue_request(REPO_NAME, PIPELINE, "parser scope", common::plan());
        if existing_tags {
            request.tags.clone_from(&tags);
        }
        let Reply::Item(mut kept) = h.cli(Request::Enqueue(request)).await.unwrap() else {
            panic!("enqueue replies with the item");
        };
        for version in 2..=4 {
            let update = append_request(&kept, &text, None);
            let Reply::Item(updated) = h.cli(update).await.unwrap() else {
                panic!("append replies with the item");
            };
            assert_eq!(updated.scope.version(), version);
            kept = updated;
        }
        let update = append_request(&kept, &text, (!existing_tags).then(|| tags.clone()));
        let result = client.call(update, &mut feed).await;
        read_after_refused_amendment(&mut client, &mut feed, &kept, result).await;
    }
    serving.abort();
}

fn append_request(item: &QueueItem, text: &str, tags: Option<Vec<String>>) -> Request {
    Request::UpdateItem {
        item: item.id.clone(),
        patch: ItemPatch {
            brief_append: Some(text.to_owned()),
            tags,
            ..ItemPatch::default()
        },
    }
}

async fn read_after_refused_amendment(
    client: &mut Client,
    feed: &mut Vec<FeedItem>,
    kept: &QueueItem,
    result: Result<Reply, ErrorReply>,
) -> Box<ItemDetail> {
    let request = Request::GetItem {
        item: kept.id.clone(),
    };
    let read = client.call(request, feed).await;
    let Ok(Reply::ItemDetail(detail)) = read else {
        panic!("item became unreadable: {:?}", read.err());
    };
    assert!(detail.item == *kept, "the item changed on refusal");
    assert!(matches!(result, Err(ref err) if err.code == ErrorCode::InvalidArgument));
    detail
}

#[tokio::test]
async fn a_socket_amendment_accounts_for_live_clarification_answers() {
    let (h, stage) = crate::clarifications::running(Default::default()).await;
    let item = h.ctx.store.lock().await.run(&stage.run).unwrap().item;
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let mut client = Client::hello(&h.ctx.paths.socket, ClientKind::ArchonCli).await;
    client.reply_wait = LARGE_REPLY_WAIT;
    let mut feed = Vec::new();
    let mut kept = h.item(&item).await;
    for version in 2..=5 {
        if version == 4 {
            let tags = vec!["t".repeat(8 * MAX_BRIEF_BYTES)];
            let update = append_request(&kept, "Keep the format.", Some(tags));
            let result = client.call(update, &mut feed).await;
            read_after_refused_amendment(&mut client, &mut feed, &kept, result).await;
        }
        let question = crate::clarifications::ask(&h, &stage, None).await;
        assert!(question.resolution.is_none());
        let mark = format!("[clarification:{}] ", question.id);
        let note = format!("{mark}{}", "x".repeat(MAX_BRIEF_BYTES - mark.len()));
        let result = client
            .call(
                Request::SteerItem {
                    item: item.clone(),
                    steer: Steer {
                        note: Some(note),
                        ..Steer::default()
                    },
                },
                &mut feed,
            )
            .await;
        if version < 5 {
            let Reply::Item(updated) = result.unwrap() else {
                panic!("steer replies with the item")
            };
            assert_eq!(updated.scope.version(), version);
            kept = updated;
            continue;
        }
        let detail = read_after_refused_amendment(&mut client, &mut feed, &kept, result).await;
        assert_eq!(detail.steers.len(), 3);
        assert!(
            detail.clarifications[..3]
                .iter()
                .all(|record| record.resolution.is_some())
        );
        assert_eq!(
            detail.clarifications.last(),
            Some(&question),
            "the refused amendment didn't answer"
        );
    }
    serving.abort();
}

#[tokio::test]
async fn a_socket_amendment_that_would_overflow_item_replies_is_refused_before_commit() {
    let h = Harness::new().await;
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let mut client = Client::hello(&h.ctx.paths.socket, ClientKind::ArchonCli).await;
    client.reply_wait = LARGE_REPLY_WAIT;
    for (fill, accepted) in [('x', 4), ('"', 2)] {
        let mut feed = Vec::new();
        let request = common::enqueue_request(REPO_NAME, PIPELINE, "parser scope", common::plan());
        let Reply::Item(mut kept) = client
            .call(Request::Enqueue(request), &mut feed)
            .await
            .unwrap()
        else {
            panic!("enqueue replies with the item");
        };
        let amendment = fill.to_string().repeat(MAX_BRIEF_BYTES);
        let refusal = loop {
            assert!(kept.scope.version() <= 8, "an oversized append succeeded");
            let update = Request::UpdateItem {
                item: kept.id.clone(),
                patch: ItemPatch {
                    brief_append: Some(amendment.clone()),
                    ..ItemPatch::default()
                },
            };
            match client.call(update, &mut feed).await {
                Ok(Reply::Item(updated)) => {
                    assert_eq!(updated.scope.version(), kept.scope.version() + 1);
                    assert_eq!(updated.scope.amendments().last().unwrap().1, amendment);
                    kept = updated;
                }
                Err(error) => break error,
                Ok(_) => panic!("update replies with the item"),
            }
        };
        let get = Request::GetItem {
            item: kept.id.clone(),
        };
        let read = client.call(get, &mut feed).await;
        let Ok(Reply::ItemDetail(detail)) = read else {
            panic!(
                "item unreadable after amendment refusal {refusal:?}: {:?}",
                read.err()
            );
        };
        assert!(
            detail.item == kept,
            "the refused amendment must leave the item unchanged"
        );
        assert_eq!(refusal.code, ErrorCode::InvalidArgument, "{refusal:?}");
        assert!(refusal.message.contains("scope"), "{refusal:?}");
        assert_eq!(kept.scope.version(), 1 + accepted);
    }
    serving.abort();
}

#[tokio::test]
async fn only_protocol_27_web_accepts_the_old_restart_default_at_the_socket() {
    use archon_core::ops::{MAX_DRAIN_SECS, UpgradeRequest};

    let h = Harness::new().await;
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let socket = &h.ctx.paths.socket;
    let refused = first_reply(socket, ClientKind::ArchonCli, 27)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Incompatible);
    let welcome = first_reply(socket, ClientKind::ArchonWeb, 27).await;
    assert!(
        matches!(welcome, Ok(Reply::Welcome(ref welcome)) if
            welcome.features.iter().any(|feature| feature == feature::RESTART_AETHER_PLAN)),
        "the daemon advertises plan-aware steering: {welcome:?}"
    );
    let mut old = Client::at_version(socket, ClientKind::ArchonWeb, 27, &[]).await;
    let mut current = Client::hello(socket, ClientKind::ArchonCli).await;
    let restart = |drain_secs| {
        Request::Upgrade(UpgradeRequest {
            archon: None,
            aether: None,
            drain_secs,
            requeue: false,
            keep_aether: true,
        })
    };
    let mut feed = Vec::new();
    let invalid = old.call(restart(MAX_DRAIN_SECS + 1), &mut feed).await;
    assert!(matches!(invalid, Err(ref error) if error.code == ErrorCode::InvalidArgument));
    let current_default = current.call(restart(1_800), &mut feed).await;
    assert!(
        matches!(current_default, Err(ref error) if error.code == ErrorCode::InvalidArgument),
        "{current_default:?}"
    );
    let old_default = old.call(restart(1_800), &mut feed).await;
    assert!(
        matches!(old_default, Ok(Reply::UpgradeStarted { .. })),
        "{old_default:?}"
    );
    serving.abort();
}

struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next: u64,
    reply_wait: Duration,
}

impl Client {
    async fn connect(socket: &std::path::Path) -> Self {
        let stream = UnixStream::connect(socket).await.expect("connect");
        let (read, writer) = stream.into_split();
        Self {
            reader: BufReader::new(read),
            writer,
            next: 1,
            reply_wait: WAIT,
        }
    }

    /// Connect and complete the handshake as `kind`, declaring no features.
    async fn hello(socket: &std::path::Path, kind: ClientKind) -> Self {
        Self::declaring(socket, kind, &[]).await
    }

    /// Connect and complete the handshake as `kind` declaring `features`.
    async fn declaring(socket: &std::path::Path, kind: ClientKind, features: &[&str]) -> Self {
        Self::at_version(socket, kind, PROTOCOL_VERSION, features).await
    }

    async fn at_version(
        socket: &Path,
        kind: ClientKind,
        protocol_version: u32,
        features: &[&str],
    ) -> Self {
        let mut client = Self::connect(socket).await;
        let hello = Request::Hello {
            protocol_version,
            client: kind,
            client_version: "test".into(),
            features: features.iter().map(|f| (*f).to_owned()).collect(),
        };
        let id = client.send(hello).await;
        match client.frame().await {
            Some(ServerFrame::Reply {
                id: got,
                result: Ok(Reply::Welcome(welcome)),
            }) => {
                assert_eq!(got, id);
                assert_eq!(welcome.protocol_version, protocol_version);
                assert_eq!(welcome.pid, std::process::id());
            }
            other => panic!("expected welcome, got {other:?}"),
        }
        client
    }

    async fn send(&mut self, request: Request) -> u64 {
        let id = self.next;
        self.next += 1;
        write_frame(&mut self.writer, &ClientFrame { id, request })
            .await
            .expect("send");
        id
    }

    /// The next frame as JSON, for decoding with an older release's types.
    async fn raw_frame(&mut self) -> serde_json::Value {
        tokio::time::timeout(self.reply_wait, read_frame(&mut self.reader))
            .await
            .expect("a frame in time")
            .expect("a well-formed frame")
            .expect("connection open")
    }

    /// The `Ok` reply to `request` as JSON; no other frame may come first.
    async fn raw_call(&mut self, request: Request) -> serde_json::Value {
        let id = self.send(request).await;
        let frame = self.raw_frame().await;
        assert_eq!(
            (&frame["frame"], &frame["id"]),
            (&"reply".into(), &id.into()),
            "{frame}"
        );
        frame["result"]["Ok"].clone()
    }

    /// The next frame, or `None` once the server closes the connection.
    async fn frame(&mut self) -> Option<ServerFrame> {
        tokio::time::timeout(WAIT, read_frame(&mut self.reader))
            .await
            .expect("a frame in time")
            .expect("a well-formed frame")
    }

    /// Send `request` and wait for its reply, collecting feed items meanwhile.
    async fn call(
        &mut self,
        request: Request,
        feed: &mut Vec<FeedItem>,
    ) -> Result<Reply, ErrorReply> {
        let id = self.send(request).await;
        loop {
            match self.frame().await.expect("connection open") {
                ServerFrame::Reply { id: got, result } if got == id => return result,
                ServerFrame::Reply { id: got, result } => panic!("stray reply {got}: {result:?}"),
                ServerFrame::Feed { item, .. } => feed.push(item),
                ServerFrame::Change { change, .. } => panic!("stray change {change:?}"),
                ServerFrame::Design { event, .. } => panic!("stray design event {event:?}"),
            }
        }
    }

    async fn feed_until(&mut self, count: usize, feed: &mut Vec<FeedItem>) {
        while feed.len() < count {
            match self.frame().await.expect("connection open") {
                ServerFrame::Feed { item, .. } => feed.push(item),
                other => panic!("expected a feed item, got {other:?}"),
            }
        }
    }
}

fn notify(text: &str) -> Request {
    Request::Notify {
        kind: NotificationKind::Decision,
        text: text.into(),
        item: None,
    }
}

fn text_of(item: &FeedItem) -> &str {
    match &item.entry {
        FeedEntry::Notification(n) => &n.text,
        other => panic!("unexpected feed entry {other:?}"),
    }
}

#[tokio::test]
async fn bind_tightens_a_loose_socket_directory_and_keeps_the_socket_private() {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let parent = socket.parent().unwrap();
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_listener, _lock) = server::bind(&h.ctx).expect("bind");
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(parent), 0o700);
    assert_eq!(mode(&socket), 0o600);
}

#[tokio::test]
async fn hello_requests_feed_and_shutdown_over_a_socket() {
    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let second = server::bind(&h.ctx).expect_err("a live daemon keeps its socket");
    assert!(matches!(second, ArchonError::Unavailable(_)), "{second:?}");

    let mut cli = Client::hello(&socket, ClientKind::ArchonCli).await;
    let mut feed = Vec::new();
    let status = cli
        .call(Request::Status(Default::default()), &mut feed)
        .await;
    assert!(matches!(status, Ok(Reply::Status(_))), "{status:?}");
    cli.call(notify("before subscribing"), &mut feed)
        .await
        .expect("notify");

    let subscribe = Request::SubscribeFeed {
        after: Some(0),
        verbose: false,
    };
    match cli.call(subscribe, &mut feed).await {
        Ok(Reply::Subscribed { last_seq, .. }) => assert_eq!(last_seq, 1),
        other => panic!("subscribe: {other:?}"),
    }
    let mut watcher = Client::hello(&socket, ClientKind::ArchonMcp).await;
    let unnamed = watcher
        .call(notify("from nobody"), &mut Vec::new())
        .await
        .expect_err("a change for an agent names the agent");
    assert_eq!(unnamed.code, ErrorCode::Forbidden);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(keys::ORCHESTRATOR_AGENT, common::ORCHESTRATOR)
        .expect("kv");
    let forwarded = Request::ForAgent {
        caller: AetherAgentId::parse(common::ORCHESTRATOR).expect("an agent id"),
        request: Box::new(notify("while subscribed")),
    };
    watcher
        .call(forwarded, &mut Vec::new())
        .await
        .expect("notify");
    cli.feed_until(4, &mut feed).await;
    let seqs: Vec<u64> = feed.iter().map(|item| item.seq).collect();
    assert_eq!(
        seqs,
        [1, 2, 3, 4],
        "catch-up then live, in order, once each"
    );
    assert_eq!(text_of(&feed[0]), "before subscribing");
    let unnamed_notice = text_of(&feed[1]);
    assert!(
        unnamed_notice.starts_with("Aether is not naming the agents"),
        "the operator is told of the unnamed call: {unnamed_notice}"
    );
    assert!(
        matches!(&feed[2].entry, FeedEntry::System { text, .. } if text.contains("again")),
        "and of the named one that follows: {:?}",
        feed[2].entry
    );
    assert_eq!(text_of(&feed[3]), "while subscribed");

    let refused = watcher
        .call(Request::Shutdown, &mut Vec::new())
        .await
        .expect_err("mcp");
    assert_eq!(refused.code, ErrorCode::Forbidden);
    assert!(!serving.is_finished(), "a refused shutdown keeps serving");

    cli.call(Request::Shutdown, &mut feed)
        .await
        .expect("shutdown");
    let served = tokio::time::timeout(WAIT, serving)
        .await
        .expect("server stops");
    served.expect("no panic").expect("a clean stop");
}

#[tokio::test]
async fn queue_wait_subscription_reads_backlog_with_the_writer_held() {
    let h = Harness::new().await;
    let item = h.enqueue("finished before waiting").await;
    let cancel = Request::CancelItem {
        item: item.id.clone(),
        reason: None,
    };
    h.cli(cancel).await.unwrap();
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let mut cli = Client::hello(&h.ctx.paths.socket, ClientKind::ArchonCli).await;
    cli.call(notify("before queue wait"), &mut Vec::new())
        .await
        .unwrap();
    let writer = h.ctx.store.lock().await;
    let head = writer.last_feed_seq().unwrap();
    assert!(head > 0, "the subscription has backlog");
    let mut feed = Vec::new();
    let reply = cli
        .call(
            Request::SubscribeFeed {
                after: Some(head - 1),
                verbose: true,
            },
            &mut feed,
        )
        .await;
    assert!(
        matches!(reply, Ok(Reply::Subscribed { last_seq, .. }) if last_seq == head),
        "{reply:?}"
    );
    cli.feed_until(1, &mut feed).await;
    assert_eq!(feed[0].seq, head);
    let prefix = item.id.as_str()[..12].to_owned();
    let resolved = cli
        .call(Request::ResolveItem { prefix }, &mut feed)
        .await
        .unwrap();
    assert!(matches!(resolved, Reply::Item(row) if row.id == item.id));
    let status = cli
        .call(
            Request::GetItemStatus {
                item: item.id.clone(),
            },
            &mut feed,
        )
        .await
        .unwrap();
    assert!(
        matches!(status, Reply::ItemStatus { item: row, failed_dependency: None } if row.id == item.id && row.state.is_terminal())
    );
    assert_eq!(writer.last_feed_seq().unwrap(), head);
    drop(writer);
    cli.call(Request::Shutdown, &mut feed).await.unwrap();
    let stopped = tokio::time::timeout(WAIT, serving)
        .await
        .expect("server stops");
    stopped.expect("no panic").expect("a clean stop");
}

#[tokio::test]
async fn queue_wait_polling_two_terminal_items_never_advances_the_feed() {
    use archon_core::queue::QueueState;

    let h = Harness::new().await;
    let first = h.enqueue("first cancellation").await;
    let second = h.enqueue("second cancellation").await;
    let live = h.enqueue("still running").await;
    {
        let mut store = h.ctx.store.lock().await;
        for row in [&first, &second] {
            store
                .transition_item(
                    &row.id,
                    QueueState::Cancelled { reason: None },
                    archon_core::now(),
                )
                .unwrap();
        }
    }
    h.dispatch().await;
    assert!(matches!(
        h.state(&live.id).await,
        QueueState::Running { .. }
    ));
    let head = h.ctx.store.lock().await.last_feed_seq().unwrap();
    for _ in 0..2 {
        for row in [&first, &second, &live] {
            let reply = tokio::time::timeout(
                WAIT,
                h.cli(Request::GetItemStatus {
                    item: row.id.clone(),
                }),
            )
            .await
            .unwrap()
            .unwrap();
            let Reply::ItemStatus {
                item,
                failed_dependency,
            } = reply
            else {
                panic!("unexpected reply: {reply:?}");
            };
            assert_eq!(item.id, row.id);
            assert_eq!(item.state.is_terminal(), row.id != live.id);
            assert_eq!(failed_dependency, None);
        }
    }
    assert_eq!(
        h.ctx.store.lock().await.last_feed_seq().unwrap(),
        head,
        "polling must leave the feed head unchanged"
    );
}

#[tokio::test]
async fn first_frame_must_be_hello_at_our_version() {
    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));

    let mut early = Client::connect(&socket).await;
    early.send(Request::Status(Default::default())).await;
    match early.frame().await {
        Some(ServerFrame::Reply {
            id: 0,
            result: Err(e),
        }) => {
            assert_eq!(e.code, ErrorCode::InvalidArgument);
        }
        other => panic!("expected an id-0 refusal, got {other:?}"),
    }
    assert!(early.frame().await.is_none(), "the connection is closed");

    let mut old = Client::connect(&socket).await;
    let hello = Request::Hello {
        protocol_version: PROTOCOL_VERSION + 1,
        client: ClientKind::ArchonCli,
        client_version: "future".into(),
        features: Vec::new(),
    };
    let hello_id = old.send(hello).await;
    assert_ne!(hello_id, 0, "a request id is never the notice id");
    // Under the hello's id, not as an id-0 notice: a 1.4.x client reads only
    // that as `incompatible`, so its updater knows the new archond answered.
    match old.frame().await {
        Some(ServerFrame::Reply { id, result: Err(e) }) if id == hello_id => {
            assert_eq!(e.code, ErrorCode::Incompatible);
        }
        other => panic!("expected incompatible under id {hello_id}, got {other:?}"),
    }
    assert!(old.frame().await.is_none(), "the connection is closed");

    let mut cli = Client::hello(&socket, ClientKind::ArchonCli).await;
    let hello_again = Request::Hello {
        protocol_version: PROTOCOL_VERSION,
        client: ClientKind::ArchonCli,
        client_version: "test".into(),
        features: Vec::new(),
    };
    let again = cli
        .call(hello_again, &mut Vec::new())
        .await
        .expect_err("one hello");
    assert_eq!(again.code, ErrorCode::InvalidArgument);
    // Not JSON for a request: an error under its `req`, and the connection stays.
    tokio::io::AsyncWriteExt::write_all(&mut cli.writer, b"{\"req\":42,\"cmd\":\"nope\"}\n")
        .await
        .expect("write");
    match cli.frame().await {
        Some(ServerFrame::Reply {
            id: 42,
            result: Err(e),
        }) => assert_eq!(e.code, ErrorCode::InvalidArgument),
        other => panic!("expected an error for req 42, got {other:?}"),
    }
    let status = cli
        .call(Request::Status(Default::default()), &mut Vec::new())
        .await;
    assert!(status.is_ok(), "{status:?}");
    serving.abort();
}

/// The first frame of a fresh connection: `hello` as `client` at `version`.
async fn first_reply(socket: &Path, client: ClientKind, version: u32) -> Result<Reply, ErrorReply> {
    let mut connection = Client::connect(socket).await;
    let hello = Request::Hello {
        protocol_version: version,
        client,
        client_version: "test".into(),
        features: Vec::new(),
    };
    let id = connection.send(hello).await;
    match connection.frame().await {
        Some(ServerFrame::Reply { id: got, result }) if got == id || got == 0 => result,
        other => panic!("expected a reply to hello, got {other:?}"),
    }
}

/// Web clients accept a range. The CLI, MCP, and bench require parity.
#[tokio::test]
async fn web_uses_protocol_23_to_26_and_bundled_clients_need_parity() {
    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    for version in MIN_WEB_PROTOCOL_VERSION..=PROTOCOL_VERSION {
        match first_reply(&socket, ClientKind::ArchonWeb, version).await {
            Ok(Reply::Welcome(welcome)) => {
                assert_eq!(welcome.protocol_version, version);
                assert_eq!(welcome.min_protocol_version, MIN_WEB_PROTOCOL_VERSION);
                let roles = welcome.features.iter().any(|f| f == feature::DEVICE_ROLES);
                assert_eq!(roles, version >= 24, "{:?}", welcome.features);
            }
            other => panic!("archon-web {version}: {other:?}"),
        }
    }
    let refused = first_reply(&socket, ClientKind::ArchonWeb, PROTOCOL_VERSION + 1)
        .await
        .expect_err("the next version is refused");
    assert_eq!(refused.code, ErrorCode::Incompatible);
    let range = format!("accepts {MIN_WEB_PROTOCOL_VERSION} to {PROTOCOL_VERSION}");
    assert!(refused.message.contains(&range), "{}", refused.message);
    for kind in [
        ClientKind::ArchonCli,
        ClientKind::ArchonMcp,
        ClientKind::ArchonBench,
    ] {
        for version in MIN_WEB_PROTOCOL_VERSION..PROTOCOL_VERSION {
            let refused = first_reply(&socket, kind, version)
                .await
                .expect_err("bundled clients need their own version");
            assert_eq!(refused.code, ErrorCode::Incompatible);
        }
    }
    match first_reply(&socket, ClientKind::ArchonCli, PROTOCOL_VERSION).await {
        Ok(Reply::Welcome(welcome)) => {
            assert_eq!(welcome.min_protocol_version, PROTOCOL_VERSION);
            let served = &welcome.features;
            for served_feature in [
                feature::DEVICE_ROLES,
                feature::GITHUB_LINKS,
                feature::GITHUB_IMPORT,
                feature::TASK_GRAPH,
                feature::RUN_PLAN,
                feature::ITEM_FILTERS,
                feature::ENQUEUE_ADVICE,
            ] {
                assert!(served.iter().any(|f| f == served_feature), "{served:?}");
            }
        }
        other => panic!("the CLI at {PROTOCOL_VERSION}: {other:?}"),
    }
    serving.abort();
}

#[tokio::test]
async fn unix_web_clients_receive_design_summaries_from_protocol_25() {
    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let item = archon_core::id::QueueItemId::new();
    for version in 23..=26 {
        let mut client = Client::at_version(&socket, ClientKind::ArchonWeb, version, &[]).await;
        let request = Request::DesignGet { item: item.clone() };
        let reply = client.call(request, &mut Vec::new()).await;
        if version < 25 {
            assert_eq!(reply.unwrap_err().code, ErrorCode::Incompatible);
        } else {
            assert_eq!(
                reply.unwrap(),
                Reply::DesignSummary {
                    state: None,
                    note_count: 0
                }
            );
        }
    }
    serving.abort();
}

#[tokio::test]
async fn enqueue_advice_is_opt_in_on_the_unix_wire() {
    use archon_core::protocol::client_feature;

    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    for (declared, expected) in [
        (&[][..], "item"),
        (&[client_feature::ENQUEUE_ADVICE][..], "enqueue_advised"),
    ] {
        let mut client = Client::declaring(&socket, ClientKind::ArchonCli, declared).await;
        let mut request = common::enqueue_request(
            REPO_NAME,
            "direct",
            "Update account storage",
            Default::default(),
        );
        request.brief = "Add a transactional database migration.".into();
        request.tags.push("risk:elevated".into());
        request.autonomy.review = Some(archon_core::autonomy::ReviewLevel::None);
        let reply = client.raw_call(Request::Enqueue(request)).await;
        assert_eq!(reply["reply"], expected, "{reply}");
        assert!(reply["data"]["id"].is_string(), "{reply}");
    }
    serving.abort();
}

/// Every protocol 24 request is served: none answers `unavailable`. The
/// import names an unregistered repository, so it is refused before any `gh` call.
#[tokio::test]
async fn every_protocol_24_request_is_served() {
    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let mut cli = Client::hello(&socket, ClientKind::ArchonCli).await;
    let issue =
        serde_json::json!({"host": "github.com", "repo": "o/r", "number": 1, "kind": "issue"});
    let requests = [
        serde_json::json!({"cmd": "task_graph", "filter": {}}),
        serde_json::json!({"cmd": "run_plan", "run": archon_core::id::PipelineRunId::new()}),
        serde_json::json!({"cmd": "list_items", "repo": null, "pipeline": null, "tag": null, "limit": null, "text": "x"}),
        serde_json::json!({"cmd": "list_github_objects", "repo": "o/r"}),
        serde_json::json!({"cmd": "import_issue", "ref": issue}),
    ];
    for json in requests {
        let request: Request = serde_json::from_value(json.clone()).expect("a request");
        if let Err(refusal) = cli.call(request, &mut Vec::new()).await {
            assert_ne!(refusal.code, ErrorCode::Unavailable, "{json}: {refusal:?}");
            assert!(
                !refusal.message.contains("not implemented yet"),
                "{json}: {refusal:?}"
            );
        }
    }
    serving.abort();
}

/// Two daemons starting at once: while one holds the lock but does not
/// listen yet, the other must neither bind nor remove the socket file.
#[tokio::test]
async fn a_starting_daemon_keeps_its_socket_from_a_racing_one() {
    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let starting = StartingDaemon::start(&socket);

    let raced = server::bind(&h.ctx).expect_err("the lock is held");
    assert!(matches!(raced, ArchonError::Unavailable(_)), "{raced:?}");
    assert!(socket.exists(), "the socket file was left alone");

    starting.exit();
    let (_listener, _lock) = server::bind(&h.ctx).expect("a stale socket is replaced");
    UnixStream::connect(&socket)
        .await
        .expect("the new daemon listens");
}

/// The socket path [`starting_daemon`] runs for, set only in its process.
const STARTING_DAEMON_SOCKET: &str = "ARCHON_TEST_STARTING_DAEMON_SOCKET";
const STARTING_DAEMON_LOCKED: &str = "starting daemon: locked";

/// The first daemon of the race, run as [`starting_daemon`] in a process of
/// its own: a lock or listener held here could leak into another test's
/// `git` fork and outlive its release, failing the second `bind`.
struct StartingDaemon {
    child: Child,
    stdout: std::io::BufReader<ChildStdout>,
}

impl StartingDaemon {
    /// Returns once the stale socket exists and the lock is taken.
    fn start(socket: &Path) -> Self {
        let test_binary = std::env::current_exe().expect("the test binary");
        let mut child = Command::new(test_binary)
            .args([
                &common::exact_test_name(module_path!(), "starting_daemon"),
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env(STARTING_DAEMON_SOCKET, socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the starting daemon");
        let stdout = child.stdout.take().expect("stdout is piped");
        let mut starting = Self {
            child,
            stdout: std::io::BufReader::new(stdout),
        };
        let mut line = String::new();
        while line.trim_end() != STARTING_DAEMON_LOCKED {
            line.clear();
            let read = starting.stdout.read_line(&mut line).expect("its output");
            assert_ne!(read, 0, "the starting daemon exited before locking");
        }
        starting
    }

    /// Returns once its process, and with it the lock, is gone.
    fn exit(mut self) {
        drop(self.child.stdin.take());
        std::io::copy(&mut self.stdout, &mut std::io::sink()).expect("its output");
        let status = self.child.wait().expect("the starting daemon exits");
        assert!(status.success(), "the starting daemon failed: {status}");
    }
}

/// Leaves a stale socket, takes the daemon lock, and holds it until stdin
/// closes. Only [`StartingDaemon`] runs it; elsewhere it does nothing.
#[test]
#[ignore = "a helper process of a_starting_daemon_keeps_its_socket_from_a_racing_one"]
fn starting_daemon() {
    let Some(socket) = std::env::var_os(STARTING_DAEMON_SOCKET).map(PathBuf::from) else {
        return;
    };
    drop(std::os::unix::net::UnixListener::bind(&socket).expect("stale socket"));
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(socket.with_extension("lock"))
        .expect("lock file");
    lock.try_lock().expect("the first daemon takes the lock");
    println!("{STARTING_DAEMON_LOCKED}");
    std::io::stdin()
        .read_to_end(&mut Vec::new())
        .expect("wait for stdin to close");
    drop(lock);
}

async fn update_repo(cli: &mut Client, patch: RepoPatch) -> Repo {
    let update = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch,
    };
    match cli.call(update, &mut Vec::new()).await {
        Ok(Reply::Repo(repo)) => repo,
        other => panic!("repo update: {other:?}"),
    }
}

/// Clearing, keeping and setting a repository's optional settings each
/// survive the socket and reach the registry.
#[tokio::test]
async fn repo_settings_clear_keep_and_set_over_a_socket() {
    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let mut cli = Client::hello(&socket, ClientKind::ArchonCli).await;

    let cleared = update_repo(
        &mut cli,
        RepoPatch {
            base_branch: Clearable::Clear,
            default_pipeline: Clearable::Clear,
            ..RepoPatch::default()
        },
    )
    .await;
    assert_eq!(cleared.base_branch, None);
    assert_eq!(cleared.default_pipeline, None);

    let kept = update_repo(
        &mut cli,
        RepoPatch {
            ship: Some(ShipMode::Local),
            default_pipeline: Clearable::Set(PIPELINE.into()),
            ..RepoPatch::default()
        },
    )
    .await;
    assert_eq!(kept.ship, ShipMode::Local);
    assert_eq!(kept.base_branch, None, "an unchanged field stays cleared");
    assert_eq!(kept.default_pipeline.as_deref(), Some(PIPELINE));

    let set = RepoPatch {
        base_branch: Clearable::Set("main".into()),
        ..RepoPatch::default()
    };
    assert_eq!(
        update_repo(&mut cli, set).await.base_branch.as_deref(),
        Some("main")
    );
    let stored = h.ctx.store.lock().await.repo(&RepoRef(REPO_NAME.into()));
    let stored = stored.expect("registered");
    assert_eq!(stored.base_branch.as_deref(), Some("main"));
    assert_eq!(stored.default_pipeline.as_deref(), Some(PIPELINE));
    serving.abort();
}

/// A client that leaves takes its feed subscription with it, even when no
/// feed item arrives afterwards to find the connection gone.
#[tokio::test]
async fn a_subscription_ends_when_its_client_leaves() {
    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let mut cli = Client::hello(&socket, ClientKind::ArchonCli).await;
    let subscribe = Request::SubscribeFeed {
        after: None,
        verbose: false,
    };
    let subscribed = cli.call(subscribe, &mut Vec::new()).await;
    assert!(
        matches!(subscribed, Ok(Reply::Subscribed { .. })),
        "{subscribed:?}"
    );
    assert_eq!(h.ctx.feed.receiver_count(), 1);

    drop(cli);
    let gone = async {
        while h.ctx.feed.receiver_count() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(WAIT, gone)
        .await
        .expect("the subscription ended with its connection");
    serving.abort();
}

/// A socket's `subscribe_changes` answers `subscribed`, then streams each
/// committed change as a `change` frame under its subscription id.
#[tokio::test]
async fn a_socket_subscription_streams_committed_changes() {
    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let pump = tokio::spawn(archon_daemon::handlers::changes::pump(h.ctx.clone()));
    let mut cli = Client::hello(&socket, ClientKind::ArchonCli).await;
    let id = cli.send(Request::SubscribeChanges { after: None }).await;
    let sub = match cli.frame().await {
        Some(ServerFrame::Reply {
            id: got,
            result:
                Ok(Reply::Subscribed {
                    id: sub,
                    last_seq: 0,
                }),
        }) if got == id => sub,
        other => panic!("expected subscribed at 0, got {other:?}"),
    };
    let item = h.enqueue("streamed").await;
    match cli.frame().await {
        Some(ServerFrame::Change { sub: got, change }) => {
            assert_eq!((got, change.seq), (sub, 1));
            let told = matches!(&change.subject,
                archon_core::protocol::ChangeSubject::Item { item: id, .. } if *id == item.id);
            assert!(told, "{change:?}");
        }
        other => panic!("expected the item's change, got {other:?}"),
    }
    pump.abort();
    serving.abort();
}

/// `TaskEdgeKind` and `ChangeSubject` as 1.6.1 shipped them: closed, with
/// no `onto` and no `pause`. Variant fields are left out; serde ignores them.
mod released {
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(rename_all = "snake_case")]
    pub enum EdgeKind {
        DependsOn,
        InitiativeAfter,
        StackedOn,
    }

    #[derive(Debug, Deserialize)]
    pub struct Edge {
        pub kind: EdgeKind,
    }

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(tag = "subject", rename_all = "snake_case")]
    pub enum Subject {
        Item {},
        Dependency {},
        Run {},
        Stage {},
        Gate {},
        Question {},
        Initiative {},
        Link {},
    }

    #[derive(Debug, Deserialize)]
    pub struct Change {
        pub seq: u64,
        #[serde(flatten)]
        pub subject: Subject,
    }
}

/// A client that does not declare `onto_edges` (1.6.1's typed clients)
/// decodes every graph, page and live change with its own closed enums. Its
/// changes are the very bytes a declaring client gets, and a pause, which the
/// change stream never carried, still records none.
#[tokio::test]
async fn a_client_of_the_last_release_decodes_graphs_and_changes_with_its_types() {
    use archon_core::protocol::graph::TaskEdgeKind;
    use archon_core::protocol::{PauseTarget, TaskFilter, client_feature};
    let h = Harness::new().await;
    let socket = h.ctx.paths.socket.clone();
    let (listener, _lock) = server::bind(&h.ctx).expect("bind");
    let serving = tokio::spawn(server::serve(h.ctx.clone(), listener));
    let pump = tokio::spawn(archon_daemon::handlers::changes::pump(h.ctx.clone()));
    let (owner, onto) = crate::graph::owner_and_onto(&h).await;
    let id = archon_core::id::QueueItemId::new();
    let waiting = archon_core::queue::QueueItem {
        model_plan: owner.model_plan.copy_for(&owner.id, &id, None),
        id,
        dependencies: vec![owner.id.clone()],
        ..owner.clone()
    };
    h.ctx
        .store
        .lock()
        .await
        .insert_item(&waiting, None)
        .expect("insert");
    let mut old = Client::hello(&socket, ClientKind::ArchonCli).await;
    let mut new = Client::declaring(&socket, ClientKind::ArchonCli, &client_feature::ALL).await;
    let opened = old
        .raw_call(Request::SubscribeChanges { after: None })
        .await;
    assert_eq!(opened["reply"], "subscribed", "{opened}");
    let before = opened["data"]["last_seq"].as_u64().expect("a cursor");
    let pause = Request::Pause(PauseTarget::Global { hard: false });
    let paused = new.call(pause, &mut Vec::new()).await;
    assert!(paused.is_ok(), "{paused:?}");
    let later = h.enqueue("after the pause").await;

    // Live: the next change is the enqueue, right after the cursor.
    let live = old.raw_frame().await;
    assert_eq!(live["frame"], "change", "{live}");
    let change: released::Change = serde_json::from_value(live["change"].clone()).unwrap();
    assert_eq!(change.subject, released::Subject::Item {});
    assert_eq!(change.seq, before + 1, "the pause recorded no change");
    assert_eq!(live["change"]["item"], serde_json::json!(later.id));

    // Replayed: both clients read the same page, which the old types decode.
    let page = Request::ChangesPage {
        after: 0,
        limit: None,
    };
    let replayed = old.raw_call(page.clone()).await;
    let changes: Vec<released::Change> =
        serde_json::from_value(replayed["data"]["changes"].clone()).unwrap();
    assert_eq!(
        replayed,
        new.raw_call(page).await,
        "one page for every client"
    );
    let seqs: Vec<u64> = changes.iter().map(|c| c.seq).collect();
    assert_eq!(seqs, (1..=before + 1).collect::<Vec<_>>(), "gapless");
    assert_eq!(replayed["data"]["last_seq"], before + 1);

    // The graph decodes, without the onto edge a declaring client draws.
    let read = Request::TaskGraph {
        filter: TaskFilter::default(),
        limit: None,
    };
    let graph = old.raw_call(read.clone()).await;
    let edges: Vec<released::Edge> =
        serde_json::from_value(graph["data"]["edges"].clone()).unwrap();
    let kinds: Vec<_> = edges.iter().map(|e| &e.kind).collect();
    assert_eq!(kinds, [&released::EdgeKind::DependsOn]);
    let Ok(Reply::TaskGraph(full)) = new.call(read, &mut Vec::new()).await else {
        panic!("a graph");
    };
    let drawn: Vec<_> = full
        .edges
        .iter()
        .filter(|e| e.kind == TaskEdgeKind::Onto)
        .collect();
    assert_eq!((&drawn[0].from, &drawn[0].to), (&owner.id, &onto.id));
    assert_eq!(
        edges.len() + 1,
        full.edges.len(),
        "only the onto edge is left out"
    );

    // Its component of the onto item is joined only by edges it can see.
    let component = Request::TaskGraph {
        filter: TaskFilter {
            component_of: Some(onto.id.clone()),
            ..TaskFilter::default()
        },
        limit: None,
    };
    let alone = old.raw_call(component.clone()).await;
    let ids: Vec<_> = alone["data"]["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .map(|n| n["id"].clone())
        .collect();
    assert_eq!(ids, [serde_json::json!(onto.id)], "{alone}");
    let joined = new.raw_call(component).await;
    assert_eq!(
        joined["data"]["nodes"].as_array().expect("nodes").len(),
        3,
        "{joined}"
    );
    pump.abort();
    serving.abort();
}
