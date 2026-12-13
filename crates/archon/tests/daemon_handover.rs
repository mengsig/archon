//! Local daemon handover under real Unix socket credentials and file locks.
#![cfg(target_os = "linux")]

mod common;
#[path = "common/legacy_archond.rs"]
mod legacy;

use std::io::Write as _;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::Env;
use legacy::Legacy;
use serde_json::Value;

const LIMIT: Duration = Duration::from_secs(20);

struct Sandbox(Env);

impl Sandbox {
    fn legacy(&self, name: &str, hold_log: Duration) -> Legacy {
        Legacy::start(
            &self.0.path("data"),
            &self.0.path("archond.sock"),
            name,
            hold_log,
        )
    }

    fn status(&self) -> Value {
        let out = run(self.0.command(&["--json", "daemon", "status"]));
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if self.0.path("archond.sock").exists() {
            let stopped = run(self.0.command(&["daemon", "stop", "--keep-aether"]));
            assert!(stopped.status.success(), "{stopped:?}");
        }
    }
}

fn run(mut command: Command) -> Output {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    exit_within(child)
}

fn exit_within(mut child: Child) -> Output {
    let deadline = Instant::now() + LIMIT;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            panic!("command timed out: {:?}", child.wait_with_output().unwrap());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn stop_sends_term_to_the_verified_older_daemon() {
    let env = Sandbox(Env::new());
    let mut legacy = env.legacy("archon", Duration::ZERO);
    let pid = legacy.child.id();
    let out = run(env
        .0
        .command(&["--json", "daemon", "stop", "--keep-aether"]));
    assert!(out.status.success(), "{out:?}");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result, serde_json::json!({"stopped": true, "pid": pid}));
    assert!(!env.0.path("archond.sock").exists());
    assert!(legacy.child.try_wait().unwrap().is_some());
}

#[test]
fn stop_refuses_an_impostor_even_with_a_valid_record_and_exclusive_flock() {
    let env = Sandbox(Env::new());
    let mut peer = env.legacy("not-archon", Duration::ZERO);
    let out = run(env.0.command(&["daemon", "stop", "--keep-aether"]));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert!(stderr.contains("could not safely stop archond"), "{stderr}");
    assert!(!stderr.contains("daemon stop"), "{stderr}");
    assert!(peer.child.try_wait().unwrap().is_none());
}

#[test]
fn stop_refuses_a_lock_record_for_a_different_socket() {
    let env = Sandbox(Env::new());
    let mut legacy = env.legacy("archon", Duration::ZERO);
    let record = serde_json::json!({"pid": legacy.child.id(), "socket": env.0.path("other.sock")});
    std::fs::write(env.0.path("data/data.lock"), record.to_string()).unwrap();
    let out = run(env.0.command(&["daemon", "stop", "--keep-aether"]));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        stderr.contains("the data lock record does not match"),
        "{stderr}"
    );
    assert!(legacy.child.try_wait().unwrap().is_none());
}

#[test]
fn restart_waits_for_the_old_log_lock_after_the_data_lock_is_released() {
    let env = Sandbox(Env::new());
    let hold = Duration::from_secs(5);
    let legacy = env.legacy("archon", hold);
    let start = Instant::now();
    let out = run(env.0.command(&["daemon", "restart", "--keep-aether"]));
    assert!(out.status.success(), "{out:?}");
    assert!(start.elapsed() >= hold, "the old log lock was still held");
    let status = env.status();
    assert_eq!(status["running"], true, "{status}");
    assert_ne!(status["welcome"]["pid"], legacy.child.id(), "{status}");
}

#[test]
fn aether_ownership_does_not_follow_a_daemon_started_by_mcp() {
    let env = Sandbox(Env::new());
    let mut command = env.0.command(&["mcp"]);
    let ownership = [
        ("AETHER_BACKGROUND_JOB", "proc_handover"),
        ("AETHER_FOREGROUND_CALL", "proc_foreground"),
        ("AETHER_ENGINE_AGENT", "agt_test"),
        ("AETHER_ENGINE_RUN", "run_test"),
    ];
    let mut proxy = command
        .envs(ownership)
        .env("AETHER_TOKEN", "test-provider-token")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = proxy.stdin.take().unwrap();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"pause","arguments":{{"scope":"global"}}}}}}"#)
        .unwrap();
    drop(stdin);
    let out = exit_within(proxy);
    assert!(out.status.success(), "{out:?}");
    let status = env.status();
    let pid = status["welcome"]["pid"].as_u64().unwrap();
    let bytes = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
    let entries: Vec<_> = bytes.split(|byte| *byte == 0).collect();
    for (name, _) in ownership {
        let key = format!("{name}=");
        assert!(
            !entries
                .iter()
                .any(|entry| entry.starts_with(key.as_bytes())),
            "{name} reached archond"
        );
    }
    assert!(entries.contains(&b"AETHER_TOKEN=test-provider-token".as_slice()));
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    assert!(!cgroup.contains("/aether-engine-"), "{cgroup}");
}
