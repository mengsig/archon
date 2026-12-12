//! Public CLI wait contract against an isolated protocol fixture.
mod common;

use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

use archon_core::id::{FeedItemId, PipelineRunId, QueueItemId};
use archon_core::notify::{FeedEntry, FeedItem};
use archon_core::protocol::{
    ClientFrame, ErrorReply, PROTOCOL_VERSION, Reply, Request, ServerFrame, Welcome, feature,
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
        risk_accepted: false,
        risk_acceptance: None,
        imported_from: None,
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

fn snapshot(row: QueueItem, failed_dependency: Option<String>) -> Reply {
    Reply::ItemStatus {
        item: Box::new(row),
        failed_dependency,
    }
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
    waiting_reason: Option<String>,
) {
    let (stream, _) = listener.accept().unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut subscribed = false;
    let mut gets = 0;
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let frame: ClientFrame = serde_json::from_str(&line).unwrap();
        let reply = match frame.request {
            Request::Hello { .. } => welcome(false),
            Request::SubscribeFeed { .. } => {
                subscribed = true;
                Reply::Subscribed { id: 1, last_seq: 0 }
            }
            Request::GetItemStatus { item: id } => {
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
    waiting_reason: Option<String>,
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
    let out = output_within(
        env.command(&args.iter().map(String::as_str).collect::<Vec<_>>()),
        CHILD_LIMIT,
    );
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
        let reason = format!("Dependency qi_required (required migration) {state}");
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

/// The longest a `queue wait` under test may run before it is killed.
const CHILD_LIMIT: Duration = Duration::from_secs(20);

/// `command`'s output, killing and reaping it when it outlives `limit`.
fn output_within(mut command: std::process::Command, limit: Duration) -> std::process::Output {
    use std::process::Stdio;
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + limit;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let killed = child.wait_with_output().unwrap();
            panic!("queue wait ran past {limit:?}: {killed:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

/// How long a fixture waits for `queue wait` to connect or reconnect.
const ACCEPT_LIMIT: Duration = Duration::from_secs(10);

/// Where a fixture connection drops without answering.
#[derive(Clone, Copy, Debug, PartialEq)]
enum HangUp {
    AfterSubscribe,
    AtResolve,
    AtGet,
}

/// How one fixture connection answers `queue wait`.
#[derive(Clone, Debug, Default)]
struct Script {
    /// Snapshots refused as `unavailable`, as a busy archond's timeout is.
    refused_gets: usize,
    refuse_subscribe: Option<ErrorReply>,
    refuse_resolve_then_disconnect: bool,
    legacy_status: bool,
    hang_up: Option<HangUp>,
}

fn welcome(legacy_status: bool) -> Reply {
    Reply::Welcome(Welcome {
        protocol_version: PROTOCOL_VERSION,
        daemon_version: "fixture".into(),
        pid: std::process::id(),
        min_protocol_version: PROTOCOL_VERSION,
        features: if legacy_status {
            Vec::new()
        } else {
            vec![feature::ITEM_STATUS.to_owned()]
        },
        device: None,
    })
}

fn legacy_snapshot(row: &QueueItem) -> Reply {
    let detail = serde_json::from_value(serde_json::json!({
        "item": row, "runs": [], "stages": [], "spent_usd": 0
    }))
    .expect("legacy item detail");
    Reply::ItemDetail(detail)
}

fn scripted_snapshot(
    script: &Script,
    row: &QueueItem,
    id: &QueueItemId,
    count: usize,
) -> Result<Reply, ErrorReply> {
    assert!(
        !script.legacy_status,
        "the legacy daemon cannot read item status"
    );
    assert_eq!(id, &row.id, "the waited item is polled");
    if count <= script.refused_gets {
        Err(ErrorReply::from(&archon_core::ArchonError::Unavailable(
            "archond did not answer `get_item_status` within 60s".into(),
        )))
    } else {
        Ok(snapshot(row.clone(), None))
    }
}

fn answer_connection(stream: UnixStream, row: &QueueItem, script: &Script) {
    // A client that stops talking ends the connection instead of hanging the fixture.
    stream.set_read_timeout(Some(ACCEPT_LIMIT)).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut gets = 0;
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let frame: ClientFrame = serde_json::from_str(&line).unwrap();
        if script.refuse_resolve_then_disconnect
            && matches!(frame.request, Request::ResolveItem { .. })
        {
            refuse_resolution(&mut writer, frame.id);
            return;
        }
        let mut subscribed = false;
        let result = match frame.request {
            Request::Hello { .. } => Ok(welcome(script.legacy_status)),
            Request::SubscribeFeed { .. } => match &script.refuse_subscribe {
                Some(refusal) => Err(refusal.clone()),
                None => {
                    subscribed = true;
                    Ok(Reply::Subscribed { id: 1, last_seq: 0 })
                }
            },
            Request::ResolveItem { .. } if script.hang_up == Some(HangUp::AtResolve) => return,
            Request::ResolveItem { prefix } => {
                assert!(
                    row.id.as_str().starts_with(&prefix),
                    "{prefix} names the item"
                );
                Ok(Reply::Item(row.clone()))
            }
            Request::GetItem { item } if script.legacy_status => {
                assert_eq!(item, row.id, "the legacy daemon reads the waited item");
                Ok(legacy_snapshot(row))
            }
            Request::GetItemStatus { .. } if script.hang_up == Some(HangUp::AtGet) => return,
            Request::GetItemStatus { item } => {
                gets += 1;
                scripted_snapshot(script, row, &item, gets)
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
        if subscribed && script.hang_up == Some(HangUp::AfterSubscribe) {
            return;
        }
    }
}

fn refuse_resolution(writer: &mut UnixStream, id: u64) {
    let refusal = ServerFrame::Reply {
        id,
        result: Err(ErrorReply::from(&archon_core::ArchonError::Recovering(
            "prefix lookup is recovering".into(),
        ))),
    };
    let closing = ServerFrame::Reply {
        id: 0,
        result: Err(ErrorReply::from(&archon_core::ArchonError::Unavailable(
            "daemon stopping".into(),
        ))),
    };
    let refusal = serde_json::to_string(&refusal).unwrap();
    let closing = serde_json::to_string(&closing).unwrap();
    writer
        .write_all(format!("{refusal}\n{closing}\n").as_bytes())
        .unwrap();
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

/// `queue wait <arg>` against a fixture serving one connection per script;
/// with `then_gone` the socket is removed once the last client connected.
fn wait_scripted(
    row: &QueueItem,
    arg: &str,
    scripts: Vec<Script>,
    then_gone: bool,
) -> std::process::Output {
    assert!(!scripts.is_empty(), "the fixture serves a connection");
    let env = Env::new();
    let socket = env.path("archond.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let served = row.clone();
    let last = scripts.len() - 1;
    let server = std::thread::spawn(move || {
        for (index, script) in scripts.iter().enumerate() {
            let stream = accept_within(&listener, ACCEPT_LIMIT);
            if then_gone && index == last {
                std::fs::remove_file(&socket).unwrap();
            }
            answer_connection(stream, &served, script);
        }
    });
    let timeout = if then_gone { "3s" } else { "10s" };
    let out = output_within(
        env.command(&["queue", "wait", arg, "--timeout", timeout, "--json"]),
        CHILD_LIMIT,
    );
    server.join().unwrap();
    out
}

fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn queue_wait_uses_legacy_item_details_at_startup_and_after_reconnecting() {
    let row = item(succeeded());
    let legacy = Script {
        legacy_status: true,
        ..Script::default()
    };
    let hang_up = Script {
        hang_up: Some(HangUp::AtGet),
        ..Script::default()
    };
    for scripts in [vec![legacy.clone()], vec![hang_up, legacy]] {
        let out = wait_scripted(&row, row.id.as_str(), scripts, false);
        assert!(out.status.success(), "{}", stderr_of(&out));
        let response: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(response["items"][0]["id"], row.id.as_str());
        assert_eq!(response["timed_out"], false);
    }
}

#[test]
fn queue_wait_counts_prefix_refusals_when_the_connection_closes() {
    let row = item(succeeded());
    let refuse = Script {
        refuse_resolve_then_disconnect: true,
        ..Script::default()
    };
    let out = wait_scripted(
        &row,
        &row.id.as_str()[..12],
        vec![refuse.clone(), refuse, Script::default()],
        false,
    );
    let stderr = stderr_of(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("prefix lookup is recovering; poll 1/8 failed"),
        "{stderr}"
    );
    assert!(
        stderr.contains("prefix lookup is recovering; poll 2/8 failed"),
        "{stderr}"
    );
}

#[test]
fn unanswered_polls_are_retried_until_archond_answers() {
    let row = item(succeeded());
    let script = Script {
        refused_gets: 2,
        ..Script::default()
    };
    let out = wait_scripted(&row, row.id.as_str(), vec![script], false);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["items"][0]["state"]["state"], "succeeded");
    let stderr = stderr_of(&out);
    assert!(stderr.contains("poll 1/8 failed"), "{stderr}");
    assert!(stderr.contains("poll 2/8 failed"), "{stderr}");
}

#[test]
fn a_connection_dropped_at_any_step_reconnects_while_archond_still_runs() {
    let row = item(succeeded());
    // A short prefix makes `queue wait` resolve it on the daemon.
    let prefix = &row.id.as_str()[..12];
    for hang_up in [HangUp::AfterSubscribe, HangUp::AtResolve, HangUp::AtGet] {
        let dropped = Script {
            hang_up: Some(hang_up),
            ..Script::default()
        };
        let out = wait_scripted(&row, prefix, vec![dropped, Script::default()], false);
        assert_eq!(out.status.code(), Some(0), "{hang_up:?}: {out:?}");
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["items"][0]["id"], row.id.as_str(), "{hang_up:?}");
        assert!(
            stderr_of(&out).contains("reconnecting in 1s"),
            "{hang_up:?}"
        );
    }
}

#[test]
fn a_recovering_subscription_is_retried_and_a_forbidden_one_is_not() {
    let row = item(succeeded());
    let recovering = Script {
        refuse_subscribe: Some(ErrorReply::from(&archon_core::ArchonError::Recovering(
            "restarting runs".into(),
        ))),
        ..Script::default()
    };
    let out = wait_scripted(
        &row,
        row.id.as_str(),
        vec![recovering, Script::default()],
        false,
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let forbidden = Script {
        refuse_subscribe: Some(ErrorReply::from(&archon_core::ArchonError::Forbidden(
            "not yours".into(),
        ))),
        ..Script::default()
    };
    let out = wait_scripted(&row, row.id.as_str(), vec![forbidden], false);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["error"]["code"], "forbidden", "{value}");
    assert!(
        !stderr_of(&out).contains("retrying"),
        "a refusal is not retried"
    );
}

#[test]
fn queue_wait_times_out_when_an_established_daemon_stays_gone() {
    let row = item(QueueState::Queued);
    let dropped = Script {
        hang_up: Some(HangUp::AtGet),
        ..Script::default()
    };
    let out = wait_scripted(&row, row.id.as_str(), vec![dropped], true);
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["timed_out"], true);
    assert!(value["items"].as_array().unwrap().is_empty());
    assert!(stderr_of(&out).contains("reconnecting"));
}

#[test]
fn queue_wait_reconnects_after_the_socket_is_absent_for_multiple_attempts() {
    let env = Env::new();
    let socket = env.path("archond.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let row = item(succeeded());
    let id = row.id.clone();
    let server = std::thread::spawn(move || {
        let stream = accept_within(&listener, ACCEPT_LIMIT);
        std::fs::remove_file(&socket).unwrap();
        drop(listener);
        let dropped = Script {
            hang_up: Some(HangUp::AtGet),
            ..Script::default()
        };
        answer_connection(stream, &row, &dropped);
        std::thread::sleep(Duration::from_millis(2400));
        let listener = UnixListener::bind(&socket).unwrap();
        answer_connection(
            accept_within(&listener, ACCEPT_LIMIT),
            &row,
            &Script::default(),
        );
    });
    let out = output_within(
        env.command(&["queue", "wait", id.as_str(), "--timeout", "12s", "--json"]),
        CHILD_LIMIT,
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    server.join().unwrap();
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["items"][0]["id"], id.as_str());
}

#[test]
fn queue_wait_retries_one_refusal_for_each_of_eight_items() {
    let env = Env::new();
    let rows: Vec<_> = (0..8).map(|_| item(succeeded())).collect();
    let listener = UnixListener::bind(env.path("archond.sock")).unwrap();
    let served = rows.clone();
    let server = std::thread::spawn(move || refuse_each_once(listener, &served));
    let mut args = vec!["queue", "wait", "--timeout", "12s", "--json"];
    args.extend(rows.iter().map(|row| row.id.as_str()));
    let out = output_within(env.command(&args), CHILD_LIMIT);
    let refused = server.join().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(refused, rows.len(), "each item needed its own retry");
    let observed_polls = stderr_of(&out).matches("poll 1/8 failed").count();
    assert_eq!(observed_polls, rows.len());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    let observed = value["items"].as_array().unwrap();
    assert_eq!(observed.len(), rows.len());
    for (actual, expected) in observed.iter().zip(rows) {
        assert_eq!(actual["id"], expected.id.as_str());
        assert_eq!(actual["state"]["state"], "succeeded");
    }
}

fn refuse_each_once(listener: UnixListener, rows: &[QueueItem]) -> usize {
    let stream = accept_within(&listener, ACCEPT_LIMIT);
    stream.set_read_timeout(Some(CHILD_LIMIT)).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut refused = BTreeSet::new();
    let busy = archon_core::ArchonError::Unavailable("poll temporarily refused".into());
    for line in BufReader::new(stream).lines() {
        let frame: ClientFrame = serde_json::from_str(&line.unwrap()).unwrap();
        let result = match frame.request {
            Request::Hello { .. } => Ok(welcome(false)),
            Request::SubscribeFeed { .. } => Ok(Reply::Subscribed { id: 1, last_seq: 0 }),
            Request::GetItemStatus { item } => {
                let row = rows
                    .iter()
                    .find(|row| row.id == item)
                    .expect("a waited item");
                if refused.insert(item) {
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
        writeln!(writer, "{}", serde_json::to_string(&response).unwrap()).unwrap();
    }
    refused.len()
}
