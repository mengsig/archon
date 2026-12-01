//! A process with the daemon's invocation, an old hello, and real flocks.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct Legacy {
    pub child: Child,
    _fixture: tempfile::TempDir,
}

impl Legacy {
    pub fn start(data: &Path, socket: &Path, executable_name: &str, hold_log: Duration) -> Self {
        assert!(data.is_absolute() && socket.is_absolute());
        assert!(!socket.exists(), "the stub gets its own socket");
        let fixture = tempfile::tempdir().unwrap();
        let python = Command::new("python3")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .unwrap();
        assert!(python.status.success(), "{python:?}");
        let binary = fixture.path().join(executable_name);
        std::fs::copy(std::str::from_utf8(&python.stdout).unwrap().trim(), &binary).unwrap();
        std::fs::write(
            fixture.path().join("daemon"),
            include_str!("legacy_archond.py"),
        )
        .unwrap();
        std::fs::create_dir_all(data).unwrap();
        let child = Command::new(&binary)
            .args(["daemon", "run"])
            .current_dir(fixture.path())
            .env("ARCHON_TEST_LOG_HOLD", hold_log.as_secs_f64().to_string())
            .env("ARCHON_SOCKET", socket)
            .env("ARCHON_DATA_DIR", data)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut daemon = Self {
            child,
            _fixture: fixture,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::os::unix::net::UnixStream::connect(socket).is_err() {
            assert!(
                daemon.child.try_wait().unwrap().is_none(),
                "legacy archond failed"
            );
            assert!(Instant::now() < deadline, "legacy archond did not listen");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_file(binary).unwrap();
        daemon
    }
}

impl Drop for Legacy {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            self.child.kill().unwrap();
            self.child.wait().unwrap();
        }
    }
}
