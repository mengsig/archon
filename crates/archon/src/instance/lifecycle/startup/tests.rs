use std::os::unix::net::UnixListener;
use std::process::Command;

use super::*;

#[test]
fn a_living_old_daemon_can_answer_after_forty_silent_minutes() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("aetherd.sock");
    let mut child = Command::new("sh")
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    let started = Instant::now();
    let mut minute = 0;
    let mut listener = None;
    let log = StartupLog::snapshot(&socket);
    wait_for_start(
        child,
        tempfile::tempfile().unwrap(),
        &socket,
        &log,
        &drop,
        || {
            if minute == 40 {
                listener = Some(UnixListener::bind(&socket).unwrap());
            }
            assert!(minute <= 40, "readiness was not noticed");
            let at = started + Duration::from_secs(minute * 60);
            minute += 10;
            at
        },
    )
    .unwrap();
    assert_eq!(minute, 50, "waited until the socket answered");
    assert!(is_listening(&socket));
    drop(input);
}

#[test]
fn a_daemon_that_dies_reports_its_stderr_promptly() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("aetherd.sock");
    let diagnostics = tempfile::tempfile().unwrap();
    let child = Command::new("sh")
        .args(["-c", "printf 'database is corrupt\n' >&2; exit 9"])
        .stderr(diagnostics.try_clone().unwrap())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let log = StartupLog::snapshot(&socket);
    let error = wait_for_start(child, diagnostics, &socket, &log, &drop, || {
        let now = Instant::now();
        assert!(
            now.duration_since(started) < Duration::from_secs(3),
            "child exit was missed"
        );
        now
    })
    .unwrap_err()
    .to_string();
    assert!(started.elapsed() < Duration::from_secs(3), "{error}");
    assert!(error.contains("exit status: 9"), "{error}");
    assert!(error.contains("database is corrupt"), "{error}");
}

#[test]
fn version_one_progress_uses_complete_records_from_this_daemon() {
    let records = "AETHER_STARTUP_V1 {\"timestamp_ms\":9000,\"pid\":42,\"phase\":\"compressing\",\"done\":134217728,\"total\":5368709120}\n\
                   AETHER_STARTUP_V1 {\"timestamp_ms\":9100,\"pid\":7,\"phase\":\"checking_store\",\"done\":null,\"total\":null}\n\
                   AETHER_STARTUP_V1 {\"timestamp_ms\":9200,\"pid\":42,\"phase\":\"migrating\",\"done\":28,\"total\":33}";
    assert_eq!(
        latest_progress(records, 42).unwrap().describe(),
        "compressing 134217728/5368709120 bytes"
    );
    assert_eq!(
        latest_progress(records, 7).unwrap().describe(),
        "checking store"
    );
    assert!(latest_progress(records, 9).is_none());
}

#[test]
fn version_one_error_is_read_when_the_daemon_leaves_stderr_empty() {
    let dir = tempfile::tempdir().unwrap();
    let log = StartupLog::snapshot(&dir.path().join("aetherd.sock"));
    std::fs::write(
        &log.path,
        "AETHER_STARTUP_ERROR_V1 {\"pid\":42,\"error\":\"could not migrate\"}\n\
         AETHER_STARTUP_ERROR_V1 {\"pid\":7,\"error\":\"another daemon\"}\n",
    )
    .unwrap();
    let mut diagnostics = tempfile::tempfile().unwrap();
    assert_eq!(
        startup_failure(42, &log, &mut diagnostics),
        "could not migrate"
    );
    let unchanged = StartupLog::snapshot(&dir.path().join("aetherd.sock"));
    assert!(
        unchanged.records().unwrap().is_empty(),
        "ignores an earlier start's log"
    );
    assert_eq!(
        startup_failure(9, &log, &mut diagnostics),
        "the daemon wrote nothing to stderr"
    );
}

#[test]
fn startup_reports_wait_one_interval_and_come_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("aetherd.sock");
    let mut child = Command::new("sh")
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    let started = Instant::now();
    let mut tick = 0;
    let mut listener = None;
    let said = std::cell::RefCell::new(Vec::new());
    let log = StartupLog::snapshot(&socket);
    wait_for_start(
        child,
        tempfile::tempfile().unwrap(),
        &socket,
        &log,
        &|message| said.borrow_mut().push(message),
        || {
            if tick == 4 {
                listener = Some(UnixListener::bind(&socket).unwrap());
            }
            let at = started + Duration::from_secs(tick * 4);
            tick += 1;
            at
        },
    )
    .unwrap();
    let said = said.into_inner();
    let elapsed: Vec<&str> = said
        .iter()
        .map(|line| {
            line.split(" elapsed")
                .next()
                .unwrap()
                .rsplit('(')
                .next()
                .unwrap()
        })
        .collect();
    assert_eq!(elapsed, ["8s", "16s"], "{said:?}");
    drop(input);
}

#[test]
fn a_failed_start_reports_its_record_and_its_stderr_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let log = StartupLog::snapshot(&dir.path().join("aetherd.sock"));
    std::fs::write(
        &log.path,
        "AETHER_STARTUP_ERROR_V1 {\"pid\":42,\"error\":\"could not migrate\"}\n",
    )
    .unwrap();
    let (mut diagnostics, path) = stderr_file(dir.path()).unwrap();
    std::io::Write::write_all(&mut diagnostics, b"panicked at store.rs\n").unwrap();
    assert_eq!(
        startup_failure(42, &log, &mut diagnostics),
        "could not migrate; stderr: panicked at store.rs"
    );
    let (_next, again) = stderr_file(dir.path()).unwrap();
    assert_eq!(path, again, "every start keeps stderr under one name");
    assert!(
        std::fs::read(&again).unwrap().is_empty(),
        "a new start begins a new file"
    );
}
