//! Public CLI wait contract against an isolated protocol fixture.
mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

use archon_core::id::{FeedItemId, PipelineRunId, QueueItemId};
use archon_core::notify::{FeedEntry, FeedItem};
use archon_core::protocol::{
    ClientFrame, ErrorReply, ItemDetail, PROTOCOL_VERSION, Reply, Request, ServerFrame, Welcome,
};
use archon_core::queue::{QueueItem, QueueState};
use common::Env;
use serde_json::Value;

fn item(state: QueueState) -> QueueItem {
    QueueItem {
        intent: None,
        onto: None,
        id: QueueItemId::new(),
        repo: None,
        pipeline: "ask".into(),
        title: "test".into(),
        brief: String::new(),
        priority: Default::default(),
        dependencies: vec![],
        tags: vec![],
        model_plan: Default::default(),
        model_reasons: None,
        budget_usd: None,
        autonomy: Default::default(),
        origin: None,
        stage_timeouts: Default::default(),
        deadline: None,
        supersedes: None,
        fresh_retries: 0,
        routed_provider: None,
        provider_switch: None,
        initiative: None,
        risk: None,
        state,
        created_at: archon_core::now(),
        updated_at: archon_core::now(),
    }
}

fn succeeded() -> QueueState {
    QueueState::Succeeded {
        run: PipelineRunId::new(),
        summary: "done".into(),
    }
}

/// The first snapshot can be queued; its feed wakeup makes the next one terminal.
/// A stalled request exercises the outer deadline, not just the idle wait.
fn wait(
    states: Vec<QueueState>,
    transition: bool,
    stall: bool,
) -> (std::process::Output, Duration) {
    wait_with_reason(states, transition, stall, None)
}

fn snapshot(row: QueueItem, waiting_reason: Option<archon_core::protocol::WaitingReason>) -> Reply {
    Reply::ItemDetail(Box::new(ItemDetail {
        acceptance: Default::default(),
        plan_origins: Default::default(),
        default_efforts: Default::default(),
        worker_policies: Default::default(),
        stage_notes: Default::default(),
        steers: Vec::new(),
        item: row,
        runs: vec![],
        stages: vec![],
        spent_usd: 0.0,
        gates: vec![],
        delegations: Default::default(),
        waiting_on: None,
        waiting_reason,
        switched_to: None,
        merges: Vec::new(),
        stage_warnings: Vec::new(),
        message_caps: Vec::new(),
        clarifications: Vec::new(),
    }))
}

/// The feed event that wakes a waiter to read its items again.
fn completion_feed() -> ServerFrame {
    ServerFrame::Feed {
        sub: 1,
        item: FeedItem {
            id: FeedItemId::new(),
            seq: 1,
            at: archon_core::now(),
            entry: FeedEntry::System {
                command_id: None,
                command_result: None,
                text: "completion".into(),
            },
        },
    }
}

/// A daemon answering one `queue wait`: `transition` makes the first snapshot
/// queued and the feed wake it, `stall` holds every snapshot past the deadline,
/// and only the first item waits for `waiting_reason`.
fn serve(
    listener: UnixListener,
    rows: Vec<QueueItem>,
    transition: bool,
    stall: bool,
    waiting_reason: Option<archon_core::protocol::WaitingReason>,
) {
    let (stream, _) = listener.accept().unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut subscribed = false;
    let mut gets = 0;
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let frame: ClientFrame = serde_json::from_str(&line).unwrap();
        let reply = match frame.request {
            Request::Hello { .. } => Reply::Welcome(Welcome {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: "fixture".into(),
                pid: std::process::id(),
                min_protocol_version: PROTOCOL_VERSION,
                features: Vec::new(),
                device: None,
            }),
            Request::SubscribeFeed { .. } => {
                subscribed = true;
                Reply::Subscribed { id: 1, last_seq: 0 }
            }
            Request::GetItem { item: id } => {
                assert!(subscribed, "subscribe before the first snapshot");
                if stall {
                    std::thread::sleep(Duration::from_secs(4));
                }
                let mut row = rows.iter().find(|row| row.id == id).unwrap().clone();
                if transition && gets == 0 {
                    row.state = QueueState::Queued;
                }
                gets += 1;
                let reason = waiting_reason.clone().filter(|_| row.id == rows[0].id);
                snapshot(row, reason)
            }
            other => panic!("unexpected request {other:?}"),
        };
        let response = ServerFrame::Reply {
            id: frame.id,
            result: Ok(reply),
        };
        if writeln!(writer, "{}", serde_json::to_string(&response).unwrap()).is_err() {
            break;
        }
        if transition && gets == 1 {
            let feed = completion_feed();
            if writeln!(writer, "{}", serde_json::to_string(&feed).unwrap()).is_err() {
                break;
            }
        }
    }
}

fn wait_with_reason(
    states: Vec<QueueState>,
    transition: bool,
    stall: bool,
    waiting_reason: Option<archon_core::protocol::WaitingReason>,
) -> (std::process::Output, Duration) {
    let env = Env::new();
    let rows: Vec<_> = states.into_iter().map(item).collect();
    let mut args = vec!["queue".to_owned(), "wait".to_owned()];
    args.extend(rows.iter().map(|row| row.id.to_string()));
    args.extend(["--timeout", "1s", "--json"].map(str::to_owned));
    let listener = UnixListener::bind(env.path("archond.sock")).unwrap();
    let server =
        std::thread::spawn(move || serve(listener, rows, transition, stall, waiting_reason));
    let started = Instant::now();
    let out = env
        .command(&args.iter().map(String::as_str).collect::<Vec<_>>())
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    server.join().unwrap();
    (out, elapsed)
}

#[test]
fn wait_success_failure_cancellation_and_mixed_results() {
    for (states, code) in [
        (vec![succeeded(), succeeded()], 0),
        (
            vec![QueueState::Failed {
                run: None,
                error: "failed".into(),
            }],
            3,
        ),
        (vec![QueueState::Cancelled { reason: None }], 3),
        (
            vec![
                succeeded(),
                QueueState::Failed {
                    run: None,
                    error: "failed".into(),
                },
            ],
            3,
        ),
    ] {
        let count = states.len();
        let (out, _) = wait(states, false, false);
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["timed_out"], false);
        assert_eq!(value["items"].as_array().unwrap().len(), count);
    }
}

#[test]
fn wait_observes_completion_after_subscribing() {
    let (out, _) = wait(vec![succeeded()], true, false);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["items"][0]["state"]["state"], "succeeded");
}

#[test]
fn timeout_includes_blocked_items_and_stalled_requests() {
    for (state, stall) in [
        (QueueState::Queued, false),
        (
            QueueState::Blocked {
                reason: "dependency".into(),
            },
            false,
        ),
        (succeeded(), true),
    ] {
        let (out, elapsed) = wait(vec![state], false, stall);
        assert_eq!(out.status.code(), Some(4), "{out:?}");
        assert!(
            elapsed < Duration::from_secs(4),
            "deadline exceeded: {elapsed:?}"
        );
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["timed_out"], true);
    }
}

#[test]
fn empty_items_and_invalid_timeouts_fail_before_connecting() {
    let env = Env::new();
    let out = env.command(&["queue", "wait"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    for timeout in ["0s", "forever", "999999999999999999999w"] {
        let out = env
            .command(&["queue", "wait", "qi_bad", "--timeout", timeout, "--json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["error"]["code"], "invalid_argument");
    }
    assert!(!env.path("archond.sock").exists());
}

#[test]
fn wait_does_not_autostart_daemons_in_dedicated_mode() {
    let env = Env::with_config("[aether]\nmode = 'dedicated'\n");
    let id = QueueItemId::new().to_string();
    let out = env
        .command(&["queue", "wait", &id, "--timeout", "1s", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["error"]["code"], "unavailable");
    assert!(!env.path("data").exists());
}

#[test]
fn failed_or_cancelled_dependency_returns_promptly_with_its_name_and_every_item() {
    for state in ["failed", "cancelled"] {
        let reason = archon_core::protocol::WaitingReason {
            code: archon_core::protocol::WaitingReasonCode::DependencyFailed,
            message: format!("Dependency qi_required (required migration) {state}"),
            next_action: "archon queue retry qi_required".into(),
        };
        let (out, _) = wait_with_reason(
            vec![
                QueueState::Blocked {
                    reason: "dependency".into(),
                },
                QueueState::Queued,
            ],
            false,
            false,
            Some(reason),
        );
        assert_eq!(out.status.code(), Some(5), "{out:?}");
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["timed_out"], false);
        let items = value["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "every item is observed: {value}");
        assert_eq!(items[1]["state"]["state"], "queued");
        assert_eq!(value["blocked_dependencies"].as_array().unwrap().len(), 1);
        assert!(
            value["blocked_dependencies"][0]
                .as_str()
                .unwrap()
                .contains("required migration")
        );
        assert!(
            value["blocked_dependencies"][0]
                .as_str()
                .unwrap()
                .contains(state)
        );
    }
}

/// How long a fixture waits for `queue wait` to connect or reconnect.
const ACCEPT_LIMIT: Duration = Duration::from_secs(10);

/// One fixture connection: its first `refused` snapshots answer
/// `unavailable` as a busy archond's timeout does, and `hang_up` drops the
/// connection at its first snapshot instead.
fn answer_connection(stream: UnixStream, row: &QueueItem, refused: usize, hang_up: bool) {
    let mut writer = stream.try_clone().unwrap();
    let mut gets = 0;
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let frame: ClientFrame = serde_json::from_str(&line).unwrap();
        let result = match frame.request {
            Request::Hello { .. } => Ok(Reply::Welcome(Welcome {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: "fixture".into(),
                pid: std::process::id(),
                min_protocol_version: PROTOCOL_VERSION,
                features: Vec::new(),
                device: None,
            })),
            Request::SubscribeFeed { .. } => Ok(Reply::Subscribed { id: 1, last_seq: 0 }),
            Request::GetItem { .. } if hang_up => return,
            Request::GetItem { item } => {
                assert_eq!(item, row.id, "the waited item is polled");
                gets += 1;
                if gets <= refused {
                    let busy = archon_core::ArchonError::Unavailable(
                        "archond did not answer `get_item` within 60s".into(),
                    );
                    Err(ErrorReply::from(&busy))
                } else {
                    Ok(snapshot(row.clone(), None))
                }
            }
            other => panic!("unexpected request {other:?}"),
        };
        let response = ServerFrame::Reply {
            id: frame.id,
            result,
        };
        if writeln!(writer, "{}", serde_json::to_string(&response).unwrap()).is_err() {
            break;
        }
    }
}

/// The next client of `listener`; a client that never comes fails the test.
fn accept_within(listener: &UnixListener, limit: Duration) -> UnixStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + limit;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "no client came within {limit:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("accept: {error}"),
        }
    }
}

fn wait_for(env: &Env, row: &QueueItem) -> std::process::Output {
    let id = row.id.to_string();
    env.command(&["queue", "wait", &id, "--timeout", "30s", "--json"])
        .output()
        .unwrap()
}

#[test]
fn unanswered_polls_are_retried_until_archond_answers() {
    let env = Env::new();
    let row = item(succeeded());
    let listener = UnixListener::bind(env.path("archond.sock")).unwrap();
    let served = row.clone();
    let server = std::thread::spawn(move || {
        let stream = accept_within(&listener, ACCEPT_LIMIT);
        answer_connection(stream, &served, 2, false);
    });
    let out = wait_for(&env, &row);
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["items"][0]["state"]["state"], "succeeded");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("poll 1/8 failed"), "{stderr}");
    assert!(stderr.contains("poll 2/8 failed"), "{stderr}");
}

#[test]
fn a_dropped_connection_reconnects_while_archond_still_runs() {
    let env = Env::new();
    let row = item(succeeded());
    let listener = UnixListener::bind(env.path("archond.sock")).unwrap();
    let served = row.clone();
    let server = std::thread::spawn(move || {
        let first = accept_within(&listener, ACCEPT_LIMIT);
        answer_connection(first, &served, 0, true);
        let second = accept_within(&listener, ACCEPT_LIMIT);
        answer_connection(second, &served, 0, false);
    });
    let out = wait_for(&env, &row);
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("reconnecting"), "{stderr}");
}

#[test]
fn archond_gone_is_a_clear_unavailable_error_not_a_failed_item() {
    let env = Env::new();
    let row = item(QueueState::Queued);
    let socket = env.path("archond.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let served = row.clone();
    let server = std::thread::spawn(move || {
        let stream = accept_within(&listener, ACCEPT_LIMIT);
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
        answer_connection(stream, &served, 0, true);
    });
    let started = Instant::now();
    let out = wait_for(&env, &row);
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "no wait for the deadline"
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["error"]["code"], "unavailable", "{value}");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("archond went away while waiting"),
        "{message}"
    );
}
