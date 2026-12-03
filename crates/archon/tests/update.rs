//! `archon update` against a fake release on a local server: what it
//! installs, what it refuses, and that a refusal leaves the binary alone.

#[allow(dead_code, reason = "only the canned hello is used here")]
#[path = "common/tui.rs"]
mod archond;
#[cfg(target_os = "linux")]
#[path = "common/legacy_archond.rs"]
mod legacy;
#[path = "common/release.rs"]
mod release;
#[path = "common/terminal.rs"]
mod terminal;
#[path = "common/update_aether.rs"]
mod update_aether;

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use archon_core::protocol::{
    ClientFrame, DaemonStatus, ErrorCode, ErrorReply, PROTOCOL_VERSION, Reply, Request,
    ServerFrame, Welcome, feature,
};
use archon_core::testing::write_script;
use archon_core::update_progress::{self, Phase, Snapshot};
use release::{ARCHIVE_MEMBERS, Server, aether_script, archive_members, archon_script, publish};
use terminal::{Session, Terminal};
use update_aether::UpdateAether;

const BUILT: &str = env!("CARGO_BIN_EXE_archon");
const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// `archon update --check` exits with this when a newer release exists.
const UPDATE_AVAILABLE: i32 = 10;

/// The release target of the machine the tests run on.
fn target() -> String {
    let os = match std::env::consts::OS {
        "linux" => "unknown-linux-musl",
        "macos" => "apple-darwin",
        other => panic!("no release is built for {other}"),
    };
    format!("{}-{os}", std::env::consts::ARCH)
}

/// An installed archon, a release server, and an `aether` on PATH. Under
/// the build's tmp directory, so installing the binary is a hard link.
struct Installed {
    aether: Option<UpdateAether>,
    home: tempfile::TempDir,
    /// In the system's temporary directory: a socket path has to be short.
    runtime: tempfile::TempDir,
    server: Server,
}

impl Installed {
    fn new() -> Self {
        let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        for dir in ["bin", "tools", "releases"] {
            std::fs::create_dir(home.path().join(dir)).unwrap();
        }
        let server = Server::serve(&home.path().join("releases"));
        let installed = Self {
            aether: None,
            home,
            runtime: tempfile::tempdir().unwrap(),
            server,
        };
        std::fs::hard_link(BUILT, installed.archon()).unwrap();
        write_script(&installed.path("tools/aether"), &aether_script(16, 17));
        write_script(
            &installed.path("tools/systemd-run"),
            "#!/bin/sh\n[ \"$*\" != \"\" ] || exit 64\nwhile [ \"$1\" != -- ]; do shift || exit 64; done\nshift\nexec \"$@\"\n",
        );
        installed
    }

    fn path(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    fn archon(&self) -> PathBuf {
        self.path("bin/archon")
    }

    fn releases(&self) -> PathBuf {
        self.path("releases")
    }

    /// Nothing listens here unless a test serves it: never a real daemon.
    fn socket(&self) -> PathBuf {
        self.runtime.path().join("archond.sock")
    }

    fn shared_aether_socket(&self) -> PathBuf {
        self.runtime.path().join("shared-aether.sock")
    }

    fn command(&self, program: &Path, args: &[&str]) -> Command {
        let path = std::env::var("PATH").unwrap();
        let mut command = Command::new(program);
        command
            .args(args)
            .env("PATH", format!("{}:{path}", self.path("tools").display()))
            .env("ARCHON_INSTALL_BASE_URL", self.server.url())
            .env("ARCHON_DATA_DIR", self.path("data"))
            .env("ARCHON_CONFIG_DIR", self.path("config"))
            .env("ARCHON_SOCKET", self.socket())
            .env("AETHER_SOCKET", self.shared_aether_socket())
            .env("CARGO_HOME", self.path("cargo"))
            .env("HOME", self.home.path())
            // Never a default location of the operator's, even if a test's
            // ARCHON_* paths stopped being used.
            .env("XDG_RUNTIME_DIR", self.runtime.path())
            .env("XDG_CONFIG_HOME", self.path("xdg-config"))
            .env("XDG_DATA_HOME", self.path("xdg-data"))
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("AETHER_ENGINE_AGENT")
            .env_remove("AETHER_ENGINE_RUN")
            .env("ARCHON_NO_UPDATE_CHECK", "1")
            .env("NO_COLOR", "1");
        command
    }

    fn update(&self, args: &[&str]) -> Output {
        self.command(&self.archon(), &[&["update"], args].concat())
            .output()
            .expect("running the installed archon")
    }

    /// Whether the installed binary is still the built one.
    fn unchanged(&self) -> bool {
        let installed = std::fs::metadata(self.archon()).unwrap();
        installed.ino() == std::fs::metadata(BUILT).unwrap().ino()
    }

    /// What the installed binary says its version is.
    fn version(&self) -> String {
        let out = Command::new(self.archon())
            .arg("--version")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// Everything in the install directory: an update leaves only binaries.
    fn installed_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.path("bin"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The archive in the update's staging directory, once the server was asked
/// for it: the download is under way, and the server never finishes it.
fn wait_for_partial_archive(installed: &Installed) -> PathBuf {
    let deadline = Instant::now() + Duration::from_secs(60);
    let archive = format!("archon-{}.tar.gz", target());
    loop {
        let asked = installed.server.requests();
        let partial = std::fs::read_dir(installed.path("bin"))
            .unwrap()
            .map(|entry| entry.unwrap().path().join(&archive))
            .find(|path| path.is_file());
        if let Some(partial) = partial.filter(|_| asked.iter().any(|path| path.ends_with(&archive)))
        {
            return partial;
        }
        assert!(Instant::now() < deadline, "no download started: {asked:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Start `archon update`, send it `signal` in the middle of the archive's
/// download, and return how it ended.
fn update_interrupted_by(installed: &Installed, signal: &str) -> Output {
    installed.server.stall(".tar.gz");
    let update = installed
        .command(&installed.archon(), &["update"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("starting the installed archon");
    let partial = wait_for_partial_archive(installed);
    let staging = partial.parent().unwrap().file_name().unwrap();
    assert!(
        staging.to_str().unwrap().starts_with(".archon-update."),
        "{partial:?}"
    );
    end_with(update, signal)
}

/// A bare `archon` on `terminal` with the launch-time check on, at its
/// update question for the published 9.9.9.
fn launch_offering_an_update(installed: &Installed, terminal: &Terminal) -> Session {
    let data = installed.path("data");
    std::fs::create_dir(&data).unwrap();
    let cache = serde_json::json!({
        "checked_at": archon_core::update_progress::now_secs(),
        "archon": "9.9.9"
    });
    std::fs::write(data.join("update-check.json"), cache.to_string()).unwrap();
    let mut launch = installed.command(&installed.archon(), &[]);
    launch.env_remove("ARCHON_NO_UPDATE_CHECK");
    let mut session = terminal.start(&mut launch);
    session.wait_for(&format!("Archon 9.9.9 is available (this is {CURRENT})."));
    session.wait_for("Update and restart now? [Y/n/s]");
    assert!(
        installed.unchanged(),
        "nothing is installed before the answer"
    );
    session
}

/// Send `signal` to a running update and return how it ended.
fn end_with(update: Child, signal: &str) -> Output {
    send(&update, signal);
    update.wait_with_output().unwrap()
}

fn send(child: &Child, signal: &str) {
    let sent = signal_pid(child.id(), signal).unwrap();
    assert!(sent.success(), "kill -{signal} failed: {sent}");
}

fn signal_pid(pid: u32, signal: &str) -> std::io::Result<std::process::ExitStatus> {
    Command::new("kill")
        .args([format!("-{signal}"), pid.to_string()])
        .status()
}

/// A command this test stopped, continued however the test ends.
struct Stopped(Option<u32>);

impl Stopped {
    fn new(child: &Child) -> Self {
        send(child, "STOP");
        Self(Some(child.id()))
    }

    fn resume(mut self) {
        let pid = self.0.take().expect("a stopped command");
        let sent = signal_pid(pid, "CONT").unwrap();
        assert!(sent.success(), "kill -CONT {pid} failed: {sent}");
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        let Some(pid) = self.0.take() else {
            return;
        };
        let sent = signal_pid(pid, "CONT");
        if !sent.as_ref().is_ok_and(|status| status.success()) {
            eprintln!("could not continue the stopped command {pid}: {sent:?}");
        }
    }
}

/// The output of `child`, which must exit within `limit`; killed otherwise.
fn exit_within(mut child: Child, limit: Duration) -> Output {
    let deadline = Instant::now() + limit;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _already_gone = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("still running after {limit:?}: {out:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

fn checked_handover(mut command: Command) -> Output {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    exit_within(child, Duration::from_secs(20))
}

/// A stand-in `aether` that creates `asked` and then never answers.
fn silent_aether_script(asked: &Path) -> String {
    let asked = asked.to_str().unwrap();
    assert!(!asked.contains('\''), "{asked} cannot be quoted for sh");
    format!("#!/bin/sh\n: > '{asked}'\nexec sleep 600\n")
}

#[test]
fn check_exits_10_for_a_newer_release_and_0_when_up_to_date() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    let out = installed.update(&["--check"]);
    assert_eq!(out.status.code(), Some(UPDATE_AVAILABLE), "{out:?}");
    let expected = format!("archon 9.9.9 is available; this is {CURRENT}. Run `archon update`.");
    assert_eq!(text(&out.stdout).trim(), expected);
    assert!(installed.unchanged(), "--check installs nothing");
    assert_eq!(installed.server.requests(), ["/latest/download/VERSION"]);

    let json = installed.update(&["--check", "--json"]);
    assert_eq!(json.status.code(), Some(UPDATE_AVAILABLE), "{json:?}");
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(value["status"], "update_available");
    assert_eq!(value["release"], "9.9.9");

    std::fs::write(
        installed.path("releases/latest/download/VERSION"),
        format!("v{CURRENT}\n"),
    )
    .unwrap();
    let out = installed.update(&["--check"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        text(&out.stdout).trim(),
        format!("archon {CURRENT} is up to date.")
    );
    let out = installed.update(&[]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(installed.unchanged(), "an up-to-date archon is left alone");
    assert_eq!(installed.installed_files(), ["archon"]);
}

#[test]
fn update_replaces_the_binary_with_the_latest_release() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    let out = installed.update(&[]);
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(installed.version(), "archon 9.9.9");
    assert!(!installed.unchanged());
    assert_eq!(
        installed.installed_files(),
        ["archon"],
        "staging is removed"
    );
    assert!(
        stdout.contains(&format!("Updated archon {CURRENT} to 9.9.9.")),
        "{stdout}"
    );
    assert!(
        stdout.contains("archond is not running; `archon daemon start`, or the next command that needs it, starts 9.9.9."),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "Aether: aether 0.9.0 speaks protocol 16 to 17; archon 9.9.9 needs protocol 14 to \
             17: compatible."
        ),
        "{stdout}"
    );
    let archive = format!("/download/v9.9.9/archon-{}.tar.gz", target());
    assert_eq!(
        installed.server.requests(),
        [
            "/latest/download/VERSION".to_owned(),
            archive.clone(),
            format!("{archive}.sha256")
        ]
    );
    assert!(
        !installed.socket().exists() && !installed.path("data").exists(),
        "an update starts no daemon and writes no data"
    );
}

#[test]
fn a_running_archond_and_an_old_aether_are_named_with_what_to_run() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    write_script(&installed.path("tools/aether"), &aether_script(12, 13));
    let daemon = archond::serve(&installed.socket(), 1, Vec::new());
    let out = installed.update(&["--json"]);
    assert!(out.status.success(), "{out:?}");
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["status"], "updated");
    assert_eq!(value["archond_running"], true);
    assert_eq!(value["aether_compatible"], false);
    assert_eq!(daemon.join().unwrap().len(), 1, "only the hello was sent");

    // The same again as text, from the release that is installed now.
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    write_script(&installed.path("tools/aether"), &aether_script(12, 13));
    let daemon = archond::serve(&installed.socket(), 1, Vec::new());
    let stdout = text(&installed.update(&[]).stdout);
    daemon.join().unwrap();
    let pid = std::process::id();
    assert!(
        stdout.contains(&format!(
            "archond (pid {pid}) still runs test, and the update itself interrupts no running \
             item; to switch it to 9.9.9, run `archon daemon restart --keep-aether`, which keeps \
             running stage agents and gives the orchestrator the new tools."
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "Aether: aether 0.9.0 speaks protocol 12 to 13, too old: archon 9.9.9 needs \
             protocol 14 to 17. Run `aether update`."
        ),
        "{stdout}"
    );
}

#[test]
fn yes_updates_aether_and_restarts_nothing_when_archond_is_not_running() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9").replace("0.9.0", "1.5.1"),
        true,
    );
    let updating = aether_script(16, 17).replace(
        "--version) echo 'aether 0.9.0' ;;",
        r#"--version)
    if [ -f "$0.updated" ]; then echo "aether 1.5.1"; else echo "aether 1.5.0"; fi ;;
update) [ "$*" = "update --yes --version v1.5.1" ] || exit 65; touch "$0.updated" ;;"#,
    );
    write_script(&installed.path("tools/aether"), &updating);
    let out = installed.update(&["--yes"]);
    let stdout = text(&out.stderr);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(installed.version(), "archon 9.9.9");
    assert!(
        stdout.contains("Updated Aether from aether 1.5.0 to aether 1.5.1."),
        "{stdout}"
    );
    assert!(
        stdout.contains("archond is not running; nothing to restart."),
        "{stdout}"
    );
}

#[test]
fn yes_never_pins_an_aether_at_or_above_the_required_release() {
    for version in ["1.5.1", "1.5.2", "1.6.0", "1.10.0"] {
        let installed = Installed::new();
        publish(
            &installed.releases(),
            "v9.9.9",
            &target(),
            &archon_script("9.9.9").replace("0.9.0", "1.5.1"),
            true,
        );
        let updating = aether_script(16, 17)
            .replace("aether 0.9.0", &format!("aether {version} (protocol 26)"))
            .replace(
                "*) exit 64",
                "update) [ \"$*\" = \"update --yes\" ] || exit 65; echo done ;;\n*) exit 64",
            );
        write_script(&installed.path("tools/aether"), &updating);
        let out = installed.update(&["--yes"]);
        let stdout = text(&out.stderr);
        assert!(out.status.success(), "{version}: {out:?}");
        assert_eq!(installed.version(), "archon 9.9.9");
        assert!(
            stdout.contains(&format!(
                "Aether is aether {version} (protocol 26); `aether update` changed nothing."
            )),
            "{version}: {stdout}"
        );
    }
}

#[test]
fn yes_with_json_prints_one_object_holding_the_install_and_the_restart() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    let updating = aether_script(16, 17).replace("*) exit 64", "update) echo done ;;\n*) exit 64");
    write_script(&installed.path("tools/aether"), &updating);
    let out = installed.update(&["--yes", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["status"], "updated");
    assert_eq!(value["restart"]["restarted"], false);
    assert!(
        value["restart"]["steps"]
            .to_string()
            .contains("nothing to restart"),
        "{value}"
    );
}

#[test]
fn config_opt_in_confirms_an_update_without_a_terminal() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    std::fs::create_dir(installed.path("config")).unwrap();
    std::fs::write(
        installed.path("config/config.toml"),
        "[update]\nauto_update = true\n",
    )
    .unwrap();
    let aether = aether_script(16, 17).replace("*) exit 64", "update) echo done ;;\n*) exit 64");
    write_script(&installed.path("tools/aether"), &aether);
    let output = installed.update(&["--json"]);
    assert!(output.status.success(), "{output:?}");
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["current"], "9.9.9");
    assert_eq!(value["update"]["phase"], "done");
}

fn wait_until(condition: impl Fn() -> bool, problem: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !condition() {
        assert!(Instant::now() < deadline, "{problem}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait until the command writing its errors to `log` follows the running update.
fn wait_until_attached(log: &Path) {
    wait_until(
        || {
            std::fs::read_to_string(log)
                .unwrap()
                .contains("following its progress")
        },
        "the second command did not attach",
    );
}

/// The built release as the latest, and 0.9.0, an older one a pin may ask for.
fn publish_latest_and_older(installed: &Installed) {
    publish(
        &installed.releases(),
        &format!("v{CURRENT}"),
        &target(),
        &archon_script(CURRENT),
        true,
    );
    publish(
        &installed.releases(),
        "v0.9.0",
        &target(),
        &archon_script("0.9.0"),
        false,
    );
}

fn blocking_aether(installed: &Installed) {
    let script = aether_script(16, 17)
        .replace("aether 0.9.0", "aether 1.5.1")
        .replace(
            "*) exit 64",
            r#"update)
    [ -z "${AETHER_BACKGROUND_JOB:-}" ] || exit 65
    printf '%s\n' "$PPID" > "$ARCHON_DATA_DIR/updater-pid"
    printf 'update\n' >> "$ARCHON_DATA_DIR/aether-calls"
    for n in $(seq 100); do
        [ ! -f "$ARCHON_DATA_DIR/release-aether" ] || exit 0
        sleep 0.1
    done
    exit 1 ;;
*) exit 64"#,
        );
    write_script(&installed.path("tools/aether"), &script);
}

#[test]
fn ctrl_c_detaches_the_waiter_and_a_second_update_follows_the_same_job() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        &format!("v{CURRENT}"),
        &target(),
        &archon_script(CURRENT),
        true,
    );
    blocking_aether(&installed);
    let update = |json: bool, stderr: Stdio| {
        let mut command = installed.command(&installed.archon(), &["update", "--yes"]);
        if json {
            command.arg("--json");
        }
        command
            .env("AETHER_BACKGROUND_JOB", "proc_TEST")
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .unwrap()
    };
    let first = update(false, Stdio::piped());
    let calls = installed.path("data/aether-calls");
    wait_until(|| calls.is_file(), "the update never reached Aether");
    let out = end_with(first, "INT");
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    assert!(
        text(&out.stderr).contains("while it runs independently"),
        "{out:?}"
    );
    let data = installed.path("data");
    assert!(archon_core::update_progress::active(&data).unwrap());
    assert_status_during_update(&installed);
    let log_path = installed.path("attached.log");
    let second = update(true, std::fs::File::create(&log_path).unwrap().into());
    wait_until_attached(&log_path);
    std::fs::write(installed.path("data/release-aether"), "").unwrap();
    let out = exit_within(second, Duration::from_secs(8));
    assert!(out.status.success(), "{out:?}");
    assert_eq!(std::fs::read_to_string(calls).unwrap(), "update\n");
    let version_requests = installed.server.requests();
    assert_eq!(version_requests, ["/latest/download/VERSION"]);
}

#[test]
fn a_caller_pinning_another_release_never_attaches_to_the_running_update() {
    let installed = Installed::new();
    publish_latest_and_older(&installed);
    blocking_aether(&installed);
    let pinned = |version: &str, stderr: Stdio| {
        installed
            .command(
                &installed.archon(),
                &["update", "--yes", "--version", version],
            )
            .env("AETHER_BACKGROUND_JOB", "proc_TEST")
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .unwrap()
    };
    let first = pinned(&format!("v{CURRENT}"), Stdio::piped());
    let calls = installed.path("data/aether-calls");
    wait_until(|| calls.is_file(), "the update never reached Aether");
    let other = exit_within(pinned("v0.9.0", Stdio::piped()), Duration::from_secs(20));
    assert!(!other.status.success(), "{other:?}");
    let refused = text(&other.stderr);
    assert!(
        refused.contains(&format!("another update, to {CURRENT}, is running"))
            && refused.contains("it does not install 0.9.0"),
        "{refused}"
    );
    assert!(
        archon_core::update_progress::active(&installed.path("data")).unwrap(),
        "the refused caller left the running update alone"
    );
    let log_path = installed.path("attached.log");
    let same = pinned(
        &format!("v{CURRENT}"),
        std::fs::File::create(&log_path).unwrap().into(),
    );
    wait_until_attached(&log_path);
    std::fs::write(installed.path("data/release-aether"), "").unwrap();
    for update in [first, same] {
        let out = exit_within(update, Duration::from_secs(20));
        assert!(out.status.success(), "{out:?}");
    }
    assert_eq!(std::fs::read_to_string(calls).unwrap(), "update\n");
    assert_eq!(installed.version(), format!("archon {CURRENT}"));
    let requests = installed.server.requests();
    assert!(
        requests.iter().all(|path| !path.contains("v0.9.0")),
        "nothing fetched the other release: {requests:?}"
    );
}

fn assert_status_during_update(installed: &Installed) {
    let status = installed
        .command(&installed.archon(), &["--json", "status"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["update"]["phase"], "update_aether");
    assert_eq!(status["update"]["running"], true);
    assert!(
        status["archond_error"]
            .as_str()
            .unwrap()
            .contains("archond is not running")
    );
}

fn shared_handover_fixture() -> Installed {
    shared_handover_fixture_with(|_| String::new())
}

/// The shared-mode handover fixture, its release's archon running `prelude`
/// (given the install's paths) before it answers.
fn shared_handover_fixture_with(prelude: impl Fn(&Installed) -> String) -> Installed {
    let mut installed = Installed::new();
    let first = format!("#!/bin/sh\n{}", prelude(&installed));
    let switching = archon_script("9.9.9").replacen("#!/bin/sh\n", &first, 1).replace(
        "*) echo",
        r#"'--json daemon start') echo '{"welcome":{"protocol_version":27,"min_protocol_version":27,"daemon_version":"9.9.9","pid":4242}}' ;;
'--json orchestrator status') echo null ;;
'--json orchestrator restart') echo '{"agent":"agt_TEST","model":"openai/test","effort":"low","status":"ready","restarts":0,"generation":2,"freshness":{"created_by":"9.9.9","prompt_outdated":false,"tools_outdated":false,"new_lessons":0}}' ;;
'--json remote status') echo '{"enabled":false,"address":"127.0.0.1:7000","listening":null,"error":null,"public_origins":[],"devices":[],"pairing_expires_at":null}' ;;
*) echo"#,
    );
    publish(&installed.releases(), "v9.9.9", &target(), &switching, true);
    let updating = aether_script(16, 17).replace("*) exit 64", "update) echo done ;;\n*) exit 64");
    write_script(&installed.path("tools/aether"), &updating);
    std::fs::create_dir(installed.path("config")).unwrap();
    std::fs::write(
        installed.path("config/config.toml"),
        "[aether]\nmode = \"shared\"\n",
    )
    .unwrap();
    installed.aether = Some(UpdateAether::unix(&installed.shared_aether_socket(), false));
    installed
}

#[test]
fn a_protocol_27_cli_sends_a_wait_that_the_earlier_daemon_accepts() {
    let installed = Installed::new();
    let listener = UnixListener::bind(installed.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let daemon = std::thread::spawn(move || {
        let (mut reader, mut writer) = welcome_update_client(&listener, false);
        let frame = read_frame(&mut reader);
        let Request::Upgrade(request) = frame.request else {
            panic!("the earlier daemon only understands upgrade");
        };
        assert_eq!(request.drain_secs, 30);
        assert!(
            (1..=86_400).contains(&request.drain_secs),
            "the old daemon's range"
        );
        assert!(!request.requeue && request.keep_aether);
        reply(
            &mut writer,
            frame.id,
            Ok(Reply::UpgradeStarted {
                text: "Old daemon accepted.".into(),
            }),
        );
    });
    let output = installed
        .command(&installed.archon(), &["daemon", "restart", "--keep-aether"])
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(text(&output.stdout).contains("Old daemon accepted."));
}

#[test]
fn an_earlier_daemon_cannot_advance_a_handover_that_may_restart_aether() {
    let installed = Installed::new();
    let listener = UnixListener::bind(installed.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let daemon = std::thread::spawn(move || {
        let released = [feature::UPDATE_HANDOVER, feature::RESTART_CONTROL];
        let (mut reader, mut writer) = welcome_update_client_with_features(&listener, &released);
        let frame = read_frame(&mut reader);
        assert!(
            matches!(&frame.request, Request::Upgrade(request) if request.keep_aether && request.requeue && request.drain_secs == 1),
            "a released daemon would advance its updater's drain on a steer: {frame:?}"
        );
        reply(
            &mut writer,
            frame.id,
            Err(ErrorReply {
                code: ErrorCode::Unavailable,
                message: "a local update owns the restart".into(),
            }),
        );
    });
    let output = checked_handover(installed.command(
        &installed.archon(),
        &["daemon", "restart", "--now", "--keep-aether"],
    ));
    daemon.join().unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        text(&output.stderr).contains("a local update owns the restart"),
        "{output:?}"
    );
    assert!(output.stdout.is_empty(), "the CLI made no keep promise");
}

#[test]
fn update_refreshes_aether_that_survives_the_archon_swap() {
    for (shared, planning_link_lost) in [(true, false), (false, false), (false, true)] {
        let installed = shared_handover_fixture();
        let config = installed.path("config/config.toml");
        let aether = if shared {
            let (server, address) = UpdateAether::tcp();
            std::fs::write(&config, format!(
                "[aether]\nmode = 'shared'\naddress = '{address}'\ntoken_env = 'ARCHON_TEST_AETHER_TOKEN'\n"
            )).unwrap();
            server
        } else {
            std::fs::write(&config, "[aether]\nmode = 'dedicated'\n").unwrap();
            UpdateAether::unix(
                &installed.socket().with_file_name("aetherd.sock"),
                planning_link_lost,
            )
        };
        let daemon = old_compatible_archond(&installed, true);
        let mut command = installed.command(
            &installed.archon(),
            &["update", "--yes", "--wait", "1", "--requeue"],
        );
        command.env("ARCHON_TEST_AETHER_TOKEN", update_aether::TOKEN);
        let output = checked_handover(command);
        daemon.join().unwrap();
        assert!(output.status.success(), "shared={shared}: {output:?}");
        assert_eq!(
            installed.aether.as_ref().unwrap().refresh_count(),
            0,
            "the decoy socket was untouched"
        );
        assert_eq!(
            aether.refresh_count(),
            1,
            "the configured endpoint was refreshed"
        );
        if !shared {
            assert!(text(&output.stderr).contains("Archon's aetherd 0.9.0 is listening."));
            let bytes = std::fs::read(update_progress::path(&installed.path("data"))).unwrap();
            let checkpoint: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                checkpoint["handover"]["restart_aetherd"],
                planning_link_lost
            );
            assert_eq!(checkpoint["aether_started"], false, "Aether kept serving");
        }
    }
}

#[test]
fn the_update_checks_live_status_after_an_unknown_replacement_reply() {
    let installed = shared_handover_fixture_with(unknown_orchestrator_script);
    let daemon = old_compatible_archond(&installed, true);
    let output = checked_handover(installed.command(
        &installed.archon(),
        &["update", "--yes", "--wait", "1", "--requeue"],
    ));
    daemon.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        installed.path("observed-replacement-live").exists(),
        "the update verified the replacement after an unknown response"
    );
    let progress = text(&output.stderr);
    assert!(
        progress.contains("Restarted and briefed orchestrator generation 2"),
        "{progress}"
    );
}

fn unknown_orchestrator_script(installed: &Installed) -> String {
    format!(
        r#"print_info() {{
  printf '%s\n' "{{\"agent\":\"agt_TEST\",\"model\":\"openai/test\",\"effort\":\"low\",\"status\":\"$1\",\"restarts\":0,\"generation\":$2,\"freshness\":{{\"created_by\":\"9.9.9\",\"prompt_outdated\":false,\"tools_outdated\":false,\"new_lessons\":0}}}}"
}}
case "$*" in
  '--json orchestrator restart')
    [ -f '{verified}' ] || exit 65
    [ ! -f '{requested}' ] || exit 64
    touch '{requested}'
    print_info 'unknown (aether disconnected)' 2
    exit 0 ;;
  '--json orchestrator status')
    if [ -f '{requested}' ]; then
      touch '{observed}'
      print_info ready 2
      exit 0
    fi
    if [ ! -f '{initial}' ]; then
      touch '{initial}'
      print_info 'unknown (aether disconnected)' 1
      exit 0
    fi
    touch '{verified}'
    print_info ready 1
    exit 0 ;;
esac
"#,
        requested = installed.path("requested-replacement").display(),
        observed = installed.path("observed-replacement-live").display(),
        initial = installed.path("initial-unknown").display(),
        verified = installed.path("verified-original-live").display(),
    )
}

#[test]
fn a_released_drain_allows_another_pin_while_the_original_daemon_serves() {
    let installed = shared_handover_fixture();
    let aether = installed.path("tools/aether");
    let script = std::fs::read_to_string(&aether).unwrap();
    write_script(&aether, &script.replace("aether 0.9.0", "aether 1.5.1"));
    let current = format!("v{CURRENT}");
    publish(
        &installed.releases(),
        &current,
        &target(),
        &archon_script(CURRENT),
        false,
    );
    let daemon = release_first_drain(&installed);

    let update = |version| {
        checked_handover(installed.command(
            &installed.archon(),
            &[
                "update",
                "--yes",
                "--version",
                version,
                "--wait",
                "1",
                "--requeue",
            ],
        ))
    };
    let first = update(&current);
    assert!(!first.status.success(), "{first:?}");
    assert!(
        text(&first.stderr).contains("archond released the drain without stopping"),
        "{first:?}"
    );
    let state = || {
        let bytes = std::fs::read(update_progress::path(&installed.path("data"))).unwrap();
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
    };
    let released = state();
    assert_eq!(released["progress"]["phase"], "stop_archond");
    assert_eq!(released["shutdown"], "released");

    let switched = update("v9.9.9");
    assert!(switched.status.success(), "{switched:?}");
    daemon.join().unwrap();
    let replacement = state();
    assert_ne!(replacement["progress"]["id"], released["progress"]["id"]);
    assert_eq!(replacement["shutdown"], "committed");
    assert_eq!(replacement["progress"]["phase"], "done");
}

fn release_first_drain(installed: &Installed) -> JoinHandle<()> {
    let data = installed.path("data");
    let listener = UnixListener::bind(installed.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let first = accept_update_handover(&listener, &data);
        let (mut reader, mut writer) = welcome_update_client(&listener, true);
        let status = read_frame(&mut reader);
        assert!(matches!(status.request, Request::Status(_)));
        reply(
            &mut writer,
            status.id,
            Ok(Reply::Status(Box::new(quiet_status()))),
        );
        drop((reader, writer));
        // The first updater takes inventory of the same still-running daemon.
        drop(welcome_update_client(&listener, true));
        let (mut reader, mut writer) = welcome_update_client(&listener, true);
        let status = read_frame(&mut reader);
        assert!(matches!(status.request, Request::OrchestratorStatus));
        reply(
            &mut writer,
            status.id,
            Err(ErrorReply {
                code: ErrorCode::NotFound,
                message: "no orchestrator has been created".into(),
            }),
        );
        drop((reader, writer));
        let second = accept_update_handover(&listener, &data);
        assert_ne!(first, second, "the new pin owns a separate handover");
        finish_update_handover(listener);
    })
}

#[test]
fn update_stops_compatible_archonds_with_and_without_the_handover_feature() {
    for supports_handover in [false, true] {
        let installed = shared_handover_fixture();
        let daemon = old_compatible_archond(&installed, supports_handover);
        // The grace probes three times; the drain is held to one second.
        let wait = if supports_handover { "1" } else { "3" };
        let update = installed
            .command(
                &installed.archon(),
                &["update", "--yes", "--wait", wait, "--requeue"],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = exit_within(update, Duration::from_secs(12));
        assert!(output.status.success(), "{output:?}");
        daemon.join().unwrap();
        let progress = text(&output.stderr);
        assert!(progress.contains("Restarted archond 9.9.9"), "{progress}");
        assert_eq!(
            progress.contains(
                "archond 1.4.12 predates update handover; stopping it with no work in hand"
            ),
            !supports_handover,
            "{progress}"
        );
    }
}

#[test]
fn the_grace_lasts_its_wait_whether_status_fails_at_once_or_stalls() {
    for stalls in [false, true] {
        let (stopped_after, progress) = grace_with_failing_status(stalls);
        assert!(
            stopped_after >= Duration::from_millis(1900),
            "the grace ended early: {stopped_after:?}"
        );
        assert!(
            stopped_after < Duration::from_secs(3),
            "the grace outlasted its wait: {stopped_after:?}"
        );
        assert!(
            progress.contains("stopping it after its 2s grace with its work unreported"),
            "{progress}"
        );
    }
}

/// How long after its welcome an archond whose status never succeeds is told
/// to stop by `update --wait 2`, and the update's progress.
fn grace_with_failing_status(stalls: bool) -> (Duration, String) {
    let installed = shared_handover_fixture();
    let listener = UnixListener::bind(installed.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let daemon = std::thread::spawn(move || {
        let (mut reader, mut writer) = welcome_update_client(&listener, false);
        let welcomed = Instant::now();
        loop {
            let frame = read_frame(&mut reader);
            if matches!(frame.request, Request::Shutdown) {
                drop(listener);
                reply(&mut writer, frame.id, Ok(Reply::Ok));
                return welcomed.elapsed();
            }
            assert!(matches!(frame.request, Request::Status(_)), "{frame:?}");
            if !stalls {
                let refusal = ErrorReply {
                    code: ErrorCode::Internal,
                    message: "status is busy".into(),
                };
                reply(&mut writer, frame.id, Err(refusal));
            }
        }
    });
    let update = installed
        .command(
            &installed.archon(),
            &["update", "--yes", "--wait", "2", "--requeue"],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = exit_within(update, Duration::from_secs(12));
    let stopped_after = daemon.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    (stopped_after, text(&output.stderr))
}

/// A status with nothing under way, for the fake archonds below.
fn quiet_status() -> DaemonStatus {
    use archon_core::autonomy::{AutonomyConfig, AutonomyPolicy};
    use archon_core::protocol::AetherLinkStatus;
    use archon_core::queue::{Caps, PauseState};
    DaemonStatus {
        work_units: None,
        waiting_items: vec![],
        waiting_total: 0,
        waiting_next_offset: None,
        daemon_version: "1.4.12".into(),
        pid: 4243,
        started_at: archon_core::now(),
        aether: AetherLinkStatus::Connected {
            daemon_version: "fake".into(),
            protocol_version: 17,
            instance_id: "01FAKE".into(),
        },
        orchestrator: None,
        orchestrator_refresh_delayed: None,
        caps: Caps::default(),
        pause: PauseState::default(),
        running_agents: 0,
        active_runs: 0,
        queued_items: 0,
        blocked_items: 0,
        open_questions: 0,
        spend_today_usd: 0.0,
        spend_total_usd: 0.0,
        lavish_available: false,
        autonomy: AutonomyPolicy::resolve(&AutonomyConfig::default(), None, None),
        directives: vec![],
        open_gates: 0,
        merges_waiting: vec![],
        merge_granted: vec![],
        held_news: 0,
        held_news_due: false,
        mcp: None,
        github: None,
        disk: None,
        host_load: None,
        versions: None,
        upgrade: None,
        health: None,
        unattributed_plan_fields: 0,
        legacy_plan_fields: 0,
        unreadable_plan_items: 0,
        quota: None,
        recovery: None,
        integration: vec![],
        stage_warnings: vec![],
        message_caps: Vec::new(),
        clarifications: Vec::new(),
        github_outbox: Vec::new(),
        github_outbox_pending: 0,
        engine_holds: Vec::new(),
    }
}

/// A dedicated aetherd that is slow to start, then fails: the updater waits
/// for it, keeps its stderr, and never starts archond without it.
#[test]
fn a_dedicated_update_holds_archond_until_its_aetherd_answers() {
    let installed = shared_handover_fixture_with(|installed| {
        format!(
            "[ \"$*\" != '--json daemon start' ] || : > '{}'\n",
            installed.path("archond-started").display()
        )
    });
    std::fs::remove_file(installed.path("config/config.toml")).unwrap();
    let setup = installed
        .command(&installed.archon(), &["setup"])
        .output()
        .unwrap();
    assert!(setup.status.success(), "{setup:?}");
    let slow = aether_script(16, 17).replace(
        "*) exit 64",
        "update|mcp) echo done ;;\ndaemon) sleep 7; echo 'aetherd: the store is locked' >&2; exit 1 ;;\n*) exit 64",
    );
    write_script(&installed.path("tools/aether"), &slow);
    let daemon = old_compatible_archond(&installed, true);
    let update = installed
        .command(
            &installed.archon(),
            &["update", "--yes", "--wait", "1", "--requeue"],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = exit_within(update, Duration::from_secs(30));
    daemon.join().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let progress = text(&output.stderr);
    assert!(progress.contains("is starting on"), "{progress}");
    assert!(
        !installed.path("archond-started").exists(),
        "archond started before its aetherd answered: {progress}"
    );
    let record = update_progress::read(&installed.path("data"))
        .unwrap()
        .unwrap();
    assert_eq!(record.phase, Phase::StartAether, "{record:?}");
    let error = record.error.unwrap();
    assert!(error.contains("the store is locked"), "{error}");
    assert!(error.contains("aetherd-stderr.log"), "{error}");
}

#[test]
fn a_refused_orchestrator_replacement_is_retried_until_archond_accepts_it() {
    // The first replacement is refused while archond's Aether link is still down.
    let installed = shared_handover_fixture_with(|installed| {
        format!(
            r#"if [ "$*" = "--json orchestrator restart" ] && [ ! -e "{marker}" ]; then
  : > "{marker}"
  echo '{{"error":{{"code":"unavailable","message":"unavailable: not connected to aetherd"}}}}'
  exit 1
fi
"#,
            marker = installed.path("refused-once").display()
        )
    });
    let daemon = old_compatible_archond(&installed, true);
    let update = installed
        .command(
            &installed.archon(),
            &["update", "--yes", "--wait", "1", "--requeue"],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = exit_within(update, Duration::from_secs(20));
    daemon.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        installed.path("refused-once").exists(),
        "the first replacement was refused"
    );
    let record = update_progress::read(&installed.path("data"))
        .unwrap()
        .unwrap();
    assert_eq!(record.phase, Phase::Done, "{record:?}");
    assert!(
        record
            .lines
            .iter()
            .any(|line| line == "Restarted and briefed orchestrator generation 2 on archon 9.9.9."),
        "{record:?}"
    );
}

#[test]
fn a_lasting_refusal_stops_the_update_resumably_at_the_orchestrator() {
    let installed = shared_handover_fixture_with(|_| {
        r#"if [ "$*" = "--json orchestrator restart" ]; then
  echo '{"error":{"code":"forbidden","message":"forbidden: not the operator"}}'
  exit 1
fi
"#
        .to_owned()
    });
    let daemon = old_compatible_archond(&installed, true);
    let update = installed
        .command(
            &installed.archon(),
            &["update", "--yes", "--wait", "1", "--requeue"],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = exit_within(update, Duration::from_secs(12));
    daemon.join().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let record = update_progress::read(&installed.path("data"))
        .unwrap()
        .unwrap();
    assert_eq!(record.phase, Phase::Orchestrator, "{record:?}");
    let error = record.error.unwrap();
    assert!(error.contains("not the operator"), "{error}");
    assert!(
        !error.contains("kept refusing"),
        "a lasting refusal is not retried: {error}"
    );
    // The release's archon is a stand-in; this build reads the record as it would.
    let status = installed
        .command(Path::new(BUILT), &["--json", "status"])
        .output()
        .unwrap();
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["update"]["phase"], "orchestrator", "{status}");
    assert_eq!(status["update"]["running"], false, "{status}");
}

/// An archond that accepts every connection and never answers its hello,
/// until `stop` is set; then its socket is gone.
fn silent_archond(installed: &Installed, stop: Arc<AtomicBool>) -> JoinHandle<usize> {
    let socket = installed.socket();
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => held.push(stream),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("accepting the updater: {error}"),
            }
        }
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
        held.len()
    })
}

#[test]
fn an_archond_that_misses_its_hello_stops_the_update_resumably_before_any_plan() {
    let installed = shared_handover_fixture_with(|installed| {
        format!(
            "[ \"$*\" != '--json daemon start' ] || : > '{}'\n",
            installed.path("archond-started").display()
        )
    });
    let stop = Arc::new(AtomicBool::new(false));
    let silent = silent_archond(&installed, stop.clone());
    let update = installed
        .command(
            &installed.archon(),
            &["update", "--yes", "--wait", "1", "--requeue"],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = exit_within(update, Duration::from_secs(40));
    stop.store(true, Ordering::SeqCst);
    assert!(silent.join().unwrap() > 0, "the updater never connected");
    assert!(!output.status.success(), "{output:?}");
    assert!(
        !installed.path("archond-started").exists(),
        "a silent archond was taken for a stopped one: {output:?}"
    );
    let checkpoint = std::fs::read(update_progress::path(&installed.path("data"))).unwrap();
    let checkpoint: serde_json::Value = serde_json::from_slice(&checkpoint).unwrap();
    assert_eq!(
        checkpoint["progress"]["phase"], "stop_archond",
        "{checkpoint}"
    );
    assert!(
        checkpoint["handover"].is_null(),
        "a silent archond is not recorded as down: {checkpoint}"
    );
    let error = checkpoint["progress"]["error"].as_str().unwrap();
    assert!(error.contains("did not complete its handshake"), "{error}");
    // The release's archon is a stand-in; this build reads the record as it would.
    let status = installed
        .command(Path::new(BUILT), &["--json", "status"])
        .output()
        .unwrap();
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["update"]["phase"], "stop_archond", "{status}");
    assert_eq!(status["update"]["running"], false, "{status}");
}

/// A compatible archond that welcomes every client and refuses every
/// request, returning the requests it was sent once `stop` is set.
fn refusing_archond(installed: &Installed, stop: Arc<AtomicBool>) -> JoinHandle<Vec<String>> {
    let socket = installed.socket();
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let mut sent = Vec::new();
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => sent.extend(serve_refusing(stream)),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("accepting a client: {error}"),
            }
        }
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
        sent
    })
}

fn serve_refusing(stream: UnixStream) -> Vec<String> {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let (mut sent, mut line) = (Vec::new(), String::new());
    while read_request(&mut reader, &mut line) {
        let frame: ClientFrame = serde_json::from_str(&line).unwrap();
        line.clear();
        let answer = match frame.request {
            Request::Hello { .. } => Ok(Reply::Welcome(Welcome {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: "1.4.12".into(),
                pid: 4243,
                min_protocol_version: PROTOCOL_VERSION,
                features: vec![feature::UPDATE_HANDOVER.to_owned()],
                device: None,
            })),
            request => {
                let name = format!("{request:?}");
                let name = name.split(|c: char| !c.is_alphanumeric()).next().unwrap();
                sent.push(name.to_owned());
                Err(ErrorReply {
                    code: ErrorCode::Unavailable,
                    message: "refused by the test".into(),
                })
            }
        };
        let frame = ServerFrame::Reply {
            id: frame.id,
            result: answer,
        };
        match writeln!(writer, "{}", serde_json::to_string(&frame).unwrap()) {
            Ok(()) => {}
            Err(error) if hung_up(&error) => break,
            Err(error) => panic!("answering the updater: {error}"),
        }
    }
    sent
}

/// Whether another request arrived in `line`; `false` once the client hung
/// up, or sent nothing for the stream's read timeout.
fn read_request(reader: &mut BufReader<UnixStream>, line: &mut String) -> bool {
    match reader.read_line(line) {
        Ok(read) => read > 0,
        Err(error) if hung_up(&error) => false,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            false
        }
        Err(error) => panic!("reading the updater's request: {error}"),
    }
}

/// A client that hung up after its request is gone, not a failure.
fn hung_up(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
    )
}

#[test]
fn a_resume_after_another_install_replaced_archon_stops_no_daemon() {
    let installed = shared_handover_fixture();
    let stop = Arc::new(AtomicBool::new(false));
    let silent = silent_archond(&installed, stop.clone());
    let first = installed
        .command(&installed.archon(), &["update", "--yes", "--wait", "1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let first = exit_within(first, Duration::from_secs(40));
    stop.store(true, Ordering::SeqCst);
    assert!(silent.join().unwrap() > 0, "the updater never connected");
    assert!(!first.status.success(), "{first:?}");
    assert_eq!(installed.version(), "archon 9.9.9");
    // As `archon update --no-restart` would: this build is installed over the release.
    std::fs::remove_file(installed.archon()).unwrap();
    std::fs::hard_link(BUILT, installed.archon()).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let working = refusing_archond(&installed, stop.clone());
    let resumed = installed
        .command(&installed.archon(), &["update", "--yes", "--wait", "1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let resumed = exit_within(resumed, Duration::from_secs(40));
    stop.store(true, Ordering::SeqCst);
    let sent = working.join().unwrap();
    assert!(!resumed.status.success(), "{resumed:?}");
    assert!(
        !sent
            .iter()
            .any(|request| request == "PrepareUpdate" || request == "Shutdown"),
        "the resume stopped a working archond: {sent:?}"
    );
    let checkpoint = std::fs::read(update_progress::path(&installed.path("data"))).unwrap();
    let checkpoint: serde_json::Value = serde_json::from_slice(&checkpoint).unwrap();
    assert_eq!(
        checkpoint["progress"]["phase"], "stop_archond",
        "{checkpoint}"
    );
    assert!(
        checkpoint["handover"].is_null(),
        "nothing was planned: {checkpoint}"
    );
    let error = checkpoint["progress"]["error"].as_str().unwrap();
    assert!(
        error.contains(&format!(
            "is now archon {CURRENT}, not the 9.9.9 this update installed"
        )) && error.contains("`archon update --no-restart --version v9.9.9`"),
        "{error}"
    );
}

/// Reopen the finished update as one an interrupted worker left at
/// `phase`; its job id.
fn reopen_at(installed: &Installed, phase: &str) -> String {
    let path = update_progress::path(&installed.path("data"));
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(record["progress"]["phase"], "done", "{record}");
    record["progress"]["phase"] = phase.into();
    record["progress"]["error"] = "the updater was stopped".into();
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    record["progress"]["id"].as_str().unwrap().to_owned()
}

#[test]
fn a_resume_at_the_last_step_after_another_install_replaced_archon_never_records_done() {
    let installed = shared_handover_fixture();
    let first = installed.update(&["--yes"]);
    assert!(first.status.success(), "{first:?}");
    assert_eq!(installed.version(), "archon 9.9.9");
    let job = reopen_at(&installed, "remote");
    // As `archon update --no-restart` would: this build is installed over the release.
    std::fs::remove_file(installed.archon()).unwrap();
    std::fs::hard_link(BUILT, installed.archon()).unwrap();

    let resumed = installed.update(&["--yes"]);
    assert!(!resumed.status.success(), "{resumed:?}");
    let record = update_progress::read(&installed.path("data"))
        .unwrap()
        .unwrap();
    assert_eq!(
        (record.phase, &record.id),
        (Phase::Remote, &job),
        "{record:?}"
    );
    let error = record.error.unwrap();
    assert!(
        error.contains(&format!(
            "is now archon {CURRENT}, not the 9.9.9 this update installed"
        )),
        "{error}"
    );
}

/// A pinned downgrade to 0.9.0 that stops after the swap, the latest
/// release being this build's; the kept updater and the stopped record.
fn stopped_downgrade(installed: &Installed) -> (PathBuf, Snapshot) {
    publish_latest_and_older(installed);
    // Too old for the release, and its update fails: the job stops after the swap.
    write_script(&installed.path("tools/aether"), &aether_script(12, 13));
    let first = installed.update(&["--yes", "--version", "v0.9.0"]);
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    assert_eq!(installed.version(), "archon 0.9.0");
    let kept = installed.path(&format!("data/update-worker/{CURRENT}/archon"));
    let kept = kept.canonicalize().unwrap();
    let resume = format!("Resume with `{} update --yes`", kept.display());
    let stopped = text(&first.stderr);
    assert!(stopped.contains(&resume), "{stopped}");
    let record = update_progress::read(&installed.path("data"))
        .unwrap()
        .unwrap();
    assert_eq!(record.phase, Phase::UpdateAether, "{record:?}");
    (kept, record)
}

/// The kept updater refuses all but resuming its job: an install of its
/// own, another release, and another instance's data.
fn assert_kept_refuses_other_work(installed: &Installed, kept: &Path) {
    let elsewhere = installed.path("other-data");
    let refusals = [
        (
            vec!["update", "--no-restart"],
            "was kept only to finish a pending update",
        ),
        (
            vec!["update", "--yes", "--version", "v9.9.9"],
            "only finishes the pending update to 0.9.0",
        ),
        (
            vec!["update", "--yes"],
            "was kept to finish the update of the Archon whose data is in",
        ),
    ];
    for (run, (args, refusal)) in refusals.into_iter().enumerate() {
        let mut command = installed.command(kept, &args);
        if run == 2 {
            command.env("ARCHON_DATA_DIR", &elsewhere);
        }
        let refused = command.output().unwrap();
        assert!(!refused.status.success(), "{args:?}: {refused:?}");
        assert!(text(&refused.stderr).contains(refusal), "{refused:?}");
    }
    assert!(
        !update_progress::path(&elsewhere).exists(),
        "no job was opened for the other instance"
    );
}

#[test]
fn a_pinned_downgrade_finishes_with_the_kept_updater_and_never_asks_for_the_latest() {
    let installed = Installed::new();
    let (kept, record) = stopped_downgrade(&installed);
    assert_kept_refuses_other_work(&installed, &kept);

    let ready = aether_script(16, 17).replace("*) exit 64", "update) echo done ;;\n*) exit 64");
    write_script(&installed.path("tools/aether"), &ready);
    let finished = installed
        .command(&kept, &["update", "--yes"])
        .output()
        .unwrap();
    assert!(finished.status.success(), "{finished:?}");
    assert!(
        text(&finished.stderr).contains("Resuming update. Updating Aether."),
        "{finished:?}"
    );
    let done = update_progress::read(&installed.path("data"))
        .unwrap()
        .unwrap();
    assert_eq!(
        (done.phase, &done.id, &done.resume),
        (Phase::Done, &record.id, &None),
        "{done:?}"
    );
    assert!(
        !installed.path("data/update-worker").exists(),
        "the kept updater is removed once the job is done"
    );
    assert_eq!(installed.version(), "archon 0.9.0");
    let requests = installed.server.requests();
    assert!(
        requests
            .iter()
            .all(|path| path.starts_with("/download/v0.9.0/")),
        "the pinned job never asked for the latest release: {requests:?}"
    );
}

#[test]
fn the_follower_of_a_killed_downgrade_names_the_kept_updater_to_resume_with() {
    let installed = Installed::new();
    publish_latest_and_older(&installed);
    blocking_aether(&installed);
    let data = installed.path("data");
    let owner = installed
        .command(
            &installed.archon(),
            &["update", "--yes", "--version", "v0.9.0"],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until(
        || data.join("aether-calls").is_file(),
        "the downgrade never reached Aether",
    );
    assert_eq!(installed.version(), "archon 0.9.0", "the swap is done");
    let kept = installed.path(&format!("data/update-worker/{CURRENT}/archon"));
    let kept = kept.canonicalize().unwrap();
    let log_path = installed.path("follower.log");
    let follower = installed
        .command(&kept, &["update", "--yes"])
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&log_path).unwrap())
        .spawn()
        .unwrap();
    wait_until_attached(&log_path);

    let updater = std::fs::read_to_string(data.join("updater-pid")).unwrap();
    let killed = signal_pid(updater.trim().parse().unwrap(), "KILL").unwrap();
    assert!(killed.success(), "kill -KILL {updater} failed: {killed}");
    let out = exit_within(follower, Duration::from_secs(20));
    // Ends the stand-in `aether update` the killed updater left running.
    std::fs::write(data.join("release-aether"), "").unwrap();
    let said = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}: {said}");
    // The job's own resume, quoted as its record has it.
    let record = update_progress::read(&data).unwrap().unwrap();
    let resume = record
        .resume
        .expect("the downgrade recorded its kept updater");
    let named = format!("update-worker/{CURRENT}/archon");
    assert!(
        resume.contains(&named) && resume.contains(" update --yes"),
        "{resume}"
    );
    assert!(
        said.contains("stopped before it reported how the job ended")
            && said.contains(&format!("resume with `{resume}` if it is unfinished")),
        "{said}"
    );
    assert!(
        !said.contains("`archon update --yes`"),
        "the installed 0.9.0 may not read the record: {said}"
    );
    let owned = exit_within(owner, Duration::from_secs(20));
    let owned = text(&owned.stderr);
    assert!(
        owned.contains(&format!("Resume with `{resume}`")),
        "{owned}"
    );
}

#[test]
fn a_follower_resumed_after_a_pin_switch_never_offers_the_new_jobs_resume_as_its_own() {
    let installed = Installed::new();
    publish_latest_and_older(&installed);
    blocking_aether(&installed);
    let data = installed.path("data");
    let pin = format!("v{CURRENT}");
    let update = |stderr: Stdio| {
        installed
            .command(&installed.archon(), &["update", "--yes", "--version", &pin])
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .unwrap()
    };
    let owner = update(Stdio::piped());
    wait_until(
        || data.join("aether-calls").is_file(),
        "the update never reached Aether",
    );
    let log_path = installed.path("follower.log");
    let follower = update(std::fs::File::create(&log_path).unwrap().into());
    wait_until_attached(&log_path);
    let followed = update_progress::read(&data).unwrap().unwrap();

    // The follower sleeps through the kill and the pin that replaces the job.
    let stopped = Stopped::new(&follower);
    let updater = std::fs::read_to_string(data.join("updater-pid")).unwrap();
    let killed = signal_pid(updater.trim().parse().unwrap(), "KILL").unwrap();
    assert!(killed.success(), "kill -KILL {updater} failed: {killed}");
    let owned = exit_within(owner, Duration::from_secs(20));
    assert!(!owned.status.success(), "{owned:?}");
    // Ends the stand-in `aether update` the killed updater left running.
    std::fs::write(data.join("release-aether"), "").unwrap();
    let switched = installed.update(&["--yes", "--version", "v0.9.0"]);
    assert!(switched.status.success(), "{switched:?}");
    let replaced = update_progress::read(&data).unwrap().unwrap();
    assert_ne!(replaced.id, followed.id, "the pin opened a job of its own");
    assert_eq!(installed.version(), "archon 0.9.0");

    stopped.resume();
    let out = exit_within(follower, Duration::from_secs(20));
    let said = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}: {said}");
    let named = format!(
        "job {}, an update to 0.9.0, has replaced it since",
        replaced.id
    );
    assert!(
        said.contains(&format!("(job {})", followed.id)) && said.contains(&named),
        "{said}"
    );
    assert!(
        !said.contains("resume with"),
        "the new job's resume is not the followed one's: {said}"
    );
}

/// An `aether` this build accepts, whose `update` succeeds.
fn ready_aether(installed: &Installed) {
    let ready = aether_script(16, 17)
        .replace("aether 0.9.0", "aether 1.5.1")
        .replace("*) exit 64", "update) echo done ;;\n*) exit 64");
    write_script(&installed.path("tools/aether"), &ready);
}

#[test]
fn a_pin_never_resumes_an_unpinned_update_that_keeps_a_newer_release() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v0.9.0",
        &target(),
        &archon_script("0.9.0"),
        true,
    );
    ready_aether(&installed);
    let first = installed.update(&["--yes"]);
    assert!(first.status.success(), "{first:?}");
    // The latest release is 0.9.0, so the unpinned update kept this build.
    let job = reopen_at(&installed, "remote");

    let pinned = installed.update(&["--yes", "--version", "v0.9.0"]);
    assert!(!pinned.status.success(), "{pinned:?}");
    assert!(
        text(&pinned.stderr).contains(&format!("the pending update to {CURRENT} already reached")),
        "{pinned:?}"
    );
    let record = update_progress::read(&installed.path("data"))
        .unwrap()
        .unwrap();
    assert_eq!(
        (record.phase, &record.id),
        (Phase::Remote, &job),
        "{record:?}"
    );
    assert_eq!(installed.version(), format!("archon {CURRENT}"));
}

/// Leave the finished record as an earlier job's: done, or interrupted
/// unfinished on 0.9.0 and naming a process that still answers.
fn leave_earlier_record(data: &Path, interrupted: bool) -> String {
    let path = update_progress::path(data);
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(record["progress"]["phase"], "done", "{record}");
    if interrupted {
        record["progress"]["phase"] = "release".into();
        record["requested"] = "v0.9.0".into();
        record["release"] = serde_json::Value::Null;
        record["target"] = serde_json::Value::Null;
    }
    // As an unreaped worker or a reused pid does: no proof of the running updater.
    record["worker"] = std::process::id().into();
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    record["progress"]["id"].as_str().unwrap().to_owned()
}

#[test]
fn a_command_follows_only_the_job_the_running_updater_published() {
    let installed = Installed::new();
    publish_latest_and_older(&installed);
    ready_aether(&installed);
    let pin = format!("v{CURRENT}");
    let data = installed.path("data");
    for interrupted in [true, false] {
        let first = installed.update(&["--yes"]);
        assert!(first.status.success(), "{first:?}");
        let earlier = leave_earlier_record(&data, interrupted);
        // An updater that claimed the lock and ends before it publishes a job.
        let claim = update_progress::claim(&data)
            .unwrap()
            .expect("no updater runs");
        let log_path = installed.path("follower.log");
        let follower = installed
            .command(&installed.archon(), &["update", "--yes", "--version", &pin])
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap();
        let said = || std::fs::read_to_string(&log_path).unwrap();
        wait_until(
            || {
                ["waiting for it", "another update", "following"]
                    .iter()
                    .any(|line| said().contains(line))
            },
            "the command never looked for the running job",
        );
        drop(claim);
        let out = exit_within(follower, Duration::from_secs(30));
        let log = said();
        assert!(
            log.contains("waiting for it to record its job")
                && !log.contains("following its progress")
                && !log.contains("another update"),
            "interrupted {interrupted}: {log}"
        );
        assert!(out.status.success(), "{out:?}: {log}");
        let record = update_progress::read(&data).unwrap().unwrap();
        assert_ne!(record.id, earlier, "the command ran a job of its own");
        assert_eq!(record.phase, Phase::Done, "{record:?}");
    }
}

#[test]
fn a_command_resumed_after_another_job_replaced_the_record_reports_its_own() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        &format!("v{CURRENT}"),
        &target(),
        &archon_script(CURRENT),
        true,
    );
    blocking_aether(&installed);
    let update = || {
        installed
            .command(&installed.archon(), &["update", "--yes", "--json"])
            .env("AETHER_BACKGROUND_JOB", "proc_TEST")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let first = update();
    let data = installed.path("data");
    wait_until(
        || installed.path("data/aether-calls").is_file(),
        "the update never reached Aether",
    );
    // The command stops; the updater it started finishes on its own.
    let stopped = Stopped::new(&first);
    std::fs::write(installed.path("data/release-aether"), "").unwrap();
    wait_until(
        || !update_progress::active(&data).unwrap(),
        "the first updater never finished",
    );
    let own = update_progress::read(&data).unwrap().unwrap();
    assert_eq!(own.phase, Phase::Done, "{own:?}");
    let second = exit_within(update(), Duration::from_secs(20));
    assert!(second.status.success(), "{second:?}");
    let replaced = update_progress::read(&data).unwrap().unwrap();
    assert_ne!(
        replaced.id, own.id,
        "the second command ran a job of its own"
    );

    stopped.resume();
    let out = exit_within(first, Duration::from_secs(20));
    assert!(out.status.success(), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["update"]["id"], own.id.as_str(), "{report}");
    assert_eq!(report["update"]["phase"], "done", "{report}");
    let said = text(&out.stderr);
    assert_eq!(
        said.matches("Update complete.").count(),
        1,
        "the command told only its own job: {said}"
    );
}

#[test]
fn a_follower_resumed_after_another_job_replaced_the_record_reports_the_one_it_followed() {
    let installed = Installed::new();
    publish_latest_and_older(&installed);
    blocking_aether(&installed);
    let update = |stderr: Stdio| {
        installed
            .command(&installed.archon(), &["update", "--yes", "--json"])
            .env("AETHER_BACKGROUND_JOB", "proc_TEST")
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .unwrap()
    };
    let owner = update(Stdio::piped());
    let data = installed.path("data");
    wait_until(
        || installed.path("data/aether-calls").is_file(),
        "the update never reached Aether",
    );
    let log_path = installed.path("follower.log");
    let follower = update(std::fs::File::create(&log_path).unwrap().into());
    wait_until_attached(&log_path);
    let followed = update_progress::read(&data).unwrap().unwrap();
    let stopped = Stopped::new(&follower);
    std::fs::write(installed.path("data/release-aether"), "").unwrap();
    let owned = exit_within(owner, Duration::from_secs(20));
    assert!(owned.status.success(), "{owned:?}");
    let later = exit_within(update(Stdio::piped()), Duration::from_secs(20));
    assert!(later.status.success(), "{later:?}");
    let replaced = update_progress::read(&data).unwrap().unwrap();
    assert_ne!(replaced.id, followed.id, "a later job replaced the record");

    stopped.resume();
    let out = exit_within(follower, Duration::from_secs(20));
    let said = std::fs::read_to_string(&log_path).unwrap();
    assert!(out.status.success(), "{out:?}: {said}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["update"]["id"], followed.id.as_str(), "{report}");
    assert_eq!(report["update"]["phase"], "done", "{report}");
}

fn old_compatible_archond(installed: &Installed, supports_handover: bool) -> JoinHandle<()> {
    let listener = UnixListener::bind(installed.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let data = installed.path("data");
    std::thread::spawn(move || {
        if supports_handover {
            accept_update_handover(&listener, &data);
            return finish_update_handover(listener);
        }
        let (mut reader, mut writer) = welcome_update_client(&listener, supports_handover);
        let mut frame = read_frame(&mut reader);
        // A failed probe does not end the grace; it asks until no work is reported.
        assert!(matches!(frame.request, Request::Status(_)), "{frame:?}");
        reply(
            &mut writer,
            frame.id,
            Err(ErrorReply {
                code: ErrorCode::Internal,
                message: "status is busy".into(),
            }),
        );
        frame = read_frame(&mut reader);
        for (active_runs, running_agents) in [(2, 1), (1, 1)] {
            assert!(matches!(frame.request, Request::Status(_)), "{frame:?}");
            let status = DaemonStatus {
                active_runs,
                running_agents,
                ..quiet_status()
            };
            reply(&mut writer, frame.id, Ok(Reply::Status(Box::new(status))));
            frame = read_frame(&mut reader);
        }
        assert!(matches!(frame.request, Request::Shutdown), "{frame:?}");
        drop(listener);
        reply(&mut writer, frame.id, Ok(Reply::Ok));
    })
}

fn accept_update_handover(listener: &UnixListener, data: &Path) -> String {
    let (mut reader, mut writer) = welcome_update_client(listener, true);
    let frame = read_frame(&mut reader);
    let Request::PrepareUpdate {
        id,
        drain_secs: 1,
        requeue: true,
    } = frame.request
    else {
        panic!(
            "missing prepare with requested drain policy: {:?}",
            frame.request
        );
    };
    let progress = update_progress::read(data).unwrap().unwrap();
    assert_eq!(
        progress.id, id,
        "the live checkpoint identifies the handoff"
    );
    assert_eq!(progress.phase, Phase::StopArchond);
    reply(
        &mut writer,
        frame.id,
        Ok(Reply::UpgradeStarted {
            text: "Test drain accepted".into(),
        }),
    );
    id
}

fn finish_update_handover(listener: UnixListener) {
    let (mut reader, mut writer) = welcome_update_client(&listener, true);
    drop(listener);
    let frame = read_frame(&mut reader);
    assert!(matches!(frame.request, Request::Status(_)), "{frame:?}");
    assert!(frame.id > 0);
    reply(
        &mut writer,
        frame.id,
        Err(ErrorReply {
            code: ErrorCode::Unavailable,
            message: "shutting down".into(),
        }),
    );
}

fn welcome_update_client(
    listener: &UnixListener,
    supports_handover: bool,
) -> (BufReader<UnixStream>, UnixStream) {
    if supports_handover {
        welcome_update_client_with_features(listener, &[feature::UPDATE_HANDOVER])
    } else {
        welcome_update_client_with_features(listener, &[])
    }
}

fn welcome_update_client_with_features(
    listener: &UnixListener,
    features: &[&str],
) -> (BufReader<UnixStream>, UnixStream) {
    let mut accepted = None;
    let deadline = Instant::now() + Duration::from_secs(8);
    while accepted.is_none() {
        match listener.accept() {
            Ok((stream, _)) => accepted = Some(stream),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "updater never connected");
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("accepting updater: {error}"),
        }
    }
    let mut stream = accepted.unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let hello = read_frame(&mut reader);
    assert!(matches!(
        hello.request,
        Request::Hello {
            protocol_version: PROTOCOL_VERSION,
            ..
        }
    ));
    reply(
        &mut stream,
        hello.id,
        Ok(Reply::Welcome(Welcome {
            protocol_version: PROTOCOL_VERSION,
            daemon_version: "1.4.12".into(),
            pid: 4243,
            min_protocol_version: PROTOCOL_VERSION,
            features: features
                .iter()
                .map(|feature| (*feature).to_owned())
                .collect(),
            device: None,
        })),
    );
    (reader, stream)
}

fn read_frame(reader: &mut BufReader<UnixStream>) -> ClientFrame {
    let mut line = String::new();
    assert!(
        reader.read_line(&mut line).unwrap() > 0,
        "updater dropped connection"
    );
    serde_json::from_str(&line).unwrap()
}

fn reply(writer: &mut UnixStream, id: u64, result: Result<Reply, ErrorReply>) {
    let frame = ServerFrame::Reply { id, result };
    writeln!(writer, "{}", serde_json::to_string(&frame).unwrap()).unwrap();
}

#[test]
fn archond_cannot_autostart_in_either_protected_phase() {
    let installed = Installed::new();
    let data = installed.path("data");
    std::fs::create_dir(&data).unwrap();
    for phase in [Phase::StopArchond, Phase::StartAether] {
        let mut progress = Snapshot::new();
        progress.phase = phase;
        let checkpoint = serde_json::to_vec(&serde_json::json!({"progress": progress})).unwrap();
        std::fs::write(update_progress::path(&data), checkpoint).unwrap();
        for args in [&["daemon", "start"][..], &["daemon", "run", "--detach"][..]] {
            let output = installed
                .command(&installed.archon(), args)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{output:?}");
            assert!(
                text(&output.stderr).contains("handed over by `archon update`"),
                "{output:?}"
            );
            assert!(!installed.socket().exists(), "the updater owns startup");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn yes_hands_an_incompatible_archond_to_the_installed_binary() {
    let installed = shared_handover_fixture();
    let data = installed.path("data");
    let socket = installed.socket();
    let mut old = legacy::Legacy::start(&data, &socket, "archon", Duration::ZERO);
    let update = installed
        .command(&installed.archon(), &["update", "--yes"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while old.child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let stopped = old.child.try_wait().unwrap();
    let out = exit_within(update, Duration::from_secs(15));
    assert!(out.status.success(), "{out:?}");
    assert!(
        stopped.is_some_and(|status| status.success()),
        "{stopped:?}"
    );
    let progress = text(&out.stderr);
    assert!(progress.contains("across a protocol change"), "{progress}");
    assert!(
        progress.contains("Restarted and briefed orchestrator generation 2 on archon 9.9.9."),
        "{progress}"
    );
}

#[test]
fn confirmed_update_refuses_mixed_locations_before_installing() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    let out = installed
        .command(&installed.archon(), &["update", "--yes"])
        .env_remove("ARCHON_SOCKET")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(installed.unchanged());
    assert!(installed.server.requests().is_empty());
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("`archon update` stops and restarts nothing here")
            && stderr.contains("ARCHON_SOCKET"),
        "{stderr}"
    );
}

#[test]
fn an_aether_failure_is_reported_and_resumes_without_looking_up_the_release_again() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        &format!("v{CURRENT}"),
        &target(),
        &archon_script(CURRENT),
        true,
    );
    // The installed Aether cannot serve this archon, so its failed update stops the handover.
    let old = aether_script(12, 13).replace("aether 0.9.0", "aether 1.5.1");
    write_script(&installed.path("tools/aether"), &old);
    let out = installed.update(&["--yes"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let first = text(&out.stderr);
    assert!(
        first.contains("Update stopped at ‘Updating Aether’")
            && first.contains("archond is not listening."),
        "{first}"
    );
    assert!(
        first.contains("speaks protocol 12 to 13, too old"),
        "{first}"
    );
    assert!(
        first.contains("Resume with `archon update --yes`"),
        "{first}"
    );
    let status = installed
        .command(&installed.archon(), &["status"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(
        text(&status.stdout).contains("Resume with `archon update --yes`"),
        "{status:?}"
    );
    let version_requests = installed.server.requests();
    assert_eq!(version_requests, ["/latest/download/VERSION"]);
    let ready = aether_script(16, 17)
        .replace("aether 0.9.0", "aether 1.5.1")
        .replace("*) exit 64", "update) echo done ;;\n*) exit 64");
    write_script(&installed.path("tools/aether"), &ready);
    let out = installed.update(&["--yes"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        text(&out.stderr).contains("Resuming update. Updating Aether."),
        "{out:?}"
    );
    assert_eq!(installed.server.requests(), version_requests);
    let data = installed.path("data");
    let state = archon_core::update_progress::read(&data).unwrap().unwrap();
    assert_eq!(state.phase, archon_core::update_progress::Phase::Done);
    assert!(state.error.is_none());
}

/// The handover fixture with an `aether` that serves `min` to `max` and
/// answers `update` with `update`, and an archon that marks `daemon start`.
fn handover_with_aether(min: u32, max: u32, update: &str) -> Installed {
    let installed = shared_handover_fixture_with(|installed| {
        format!(
            "[ \"$*\" != '--json daemon start' ] || : > '{}'\n",
            installed.path("archond-started").display()
        )
    });
    let aether = aether_script(min, max).replace(
        "*) exit 64",
        &format!("update) {update} ;;\nmcp) echo done ;;\n*) exit 64"),
    );
    write_script(&installed.path("tools/aether"), &aether);
    installed
}

#[test]
fn a_failed_aether_update_keeps_its_error_and_hands_over_onto_a_compatible_install() {
    let installed = handover_with_aether(16, 17, "echo 'download failed: 502' >&2; exit 1");
    let daemon = old_compatible_archond(&installed, true);
    let update = installed
        .command(
            &installed.archon(),
            &["update", "--yes", "--wait", "1", "--requeue"],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = exit_within(update, Duration::from_secs(20));
    let served = daemon.join();
    assert!(output.status.success(), "{output:?}");
    served.unwrap();
    let record = update_progress::read(&installed.path("data"))
        .unwrap()
        .unwrap();
    assert_eq!(record.phase, Phase::Done, "{record:?}");
    let kept = record
        .lines
        .iter()
        .find(|line| line.contains("`aether update` failed"))
        .unwrap_or_else(|| panic!("the failure was not kept: {record:?}"));
    assert!(kept.contains("download failed: 502"), "{kept}");
    assert!(kept.contains("serves archon 9.9.9"), "{kept}");
    let progress = text(&output.stderr);
    assert!(progress.contains("Restarted archond 9.9.9"), "{progress}");
}

#[test]
fn a_failed_aether_update_and_a_failed_check_after_it_keep_both_causes() {
    let installed = handover_with_aether(
        16,
        17,
        "touch \"$0.updated\"; echo 'download failed: 502' >&2; exit 1",
    );
    let aether = installed.path("tools/aether");
    let script = std::fs::read_to_string(&aether).unwrap().replace(
        "schema) cat",
        "schema) [ ! -f \"$0.updated\" ] || { echo 'schema failed: 500' >&2; exit 2; }\ncat",
    );
    write_script(&aether, &script);
    let output = installed.update(&["--yes"]);
    assert!(!output.status.success(), "{output:?}");
    let record = update_progress::read(&installed.path("data"))
        .unwrap()
        .unwrap();
    assert_eq!(record.phase, Phase::UpdateAether, "{record:?}");
    let error = record.error.unwrap();
    assert!(
        error.contains("download failed: 502") && error.contains("schema failed: 500"),
        "{error}"
    );
    assert!(!installed.path("archond-started").exists());
}

#[test]
fn an_aether_outside_the_release_protocols_stops_the_update_before_any_daemon() {
    for (min, max, update, problem) in [
        (18, 19, "echo done", "newer than archon 9.9.9 supports"),
        (12, 13, "exit 1", "too old"),
    ] {
        let installed = handover_with_aether(min, max, update);
        let output = installed.update(&["--yes"]);
        assert!(!output.status.success(), "{min}..{max}: {output:?}");
        let record = update_progress::read(&installed.path("data"))
            .unwrap()
            .unwrap();
        assert_eq!(record.phase, Phase::UpdateAether, "{record:?}");
        let error = record.error.unwrap();
        assert!(error.contains(problem), "{min}..{max}: {error}");
        assert!(
            error.contains("archon 9.9.9 needs protocol 14 to 17"),
            "{error}"
        );
        assert!(!installed.path("archond-started").exists());
    }
}

#[test]
fn a_pinned_older_release_is_installed_as_a_downgrade() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v0.9.0",
        &target(),
        &archon_script("0.9.0"),
        false,
    );
    let out = installed.update(&["--version", "0.9.0"]);
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout.contains(&format!("Downgrading archon {CURRENT} to 0.9.0 in ")),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("Downgraded archon {CURRENT} to 0.9.0.")),
        "{stdout}"
    );
    assert_eq!(installed.version(), "archon 0.9.0");
    let requests = installed.server.requests();
    assert!(
        requests
            .iter()
            .all(|path| path.starts_with("/download/v0.9.0/")),
        "a pinned version asks for nothing else: {requests:?}"
    );
}

#[test]
fn only_archon_is_installed_from_an_archive_that_carries_the_licence_files() {
    let installed = Installed::new();
    let archive = publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    assert_eq!(archive_members(&archive), ARCHIVE_MEMBERS);
    let out = installed.update(&[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(installed.version(), "archon 9.9.9");
    assert_eq!(
        installed.installed_files(),
        ["archon"],
        "the licence files stay in the archive"
    );
}

#[test]
fn a_checksum_mismatch_is_refused_and_changes_nothing() {
    let installed = Installed::new();
    let archive = publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    let name = archive.file_name().unwrap().to_str().unwrap().to_owned();
    let wrong = format!("{}  {name}\n", "0".repeat(64));
    std::fs::write(archive.with_file_name(format!("{name}.sha256")), wrong).unwrap();
    let out = installed.update(&[]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr.contains("checksum mismatch"), "{stderr}");
    assert!(stderr.contains(&"0".repeat(64)), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "archon {CURRENT} is unchanged; installing 9.9.9 failed"
        )),
        "{stderr}"
    );
    assert!(installed.unchanged());
    assert_eq!(
        installed.installed_files(),
        ["archon"],
        "staging is removed"
    );
}

#[test]
fn an_update_interrupted_in_a_download_leaves_only_the_installed_archon() {
    for (signal, code) in [("TERM", 143), ("INT", 130), ("HUP", 129)] {
        let installed = Installed::new();
        publish(
            &installed.releases(),
            "v9.9.9",
            &target(),
            &archon_script("9.9.9"),
            true,
        );
        let out = update_interrupted_by(&installed, signal);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "SIG{signal}: {out:?}");
        assert_eq!(
            installed.installed_files(),
            ["archon"],
            "SIG{signal}: staging is removed"
        );
        assert!(
            installed.unchanged(),
            "SIG{signal}: the archon is untouched"
        );
        assert!(
            stderr.contains(&format!(
                "archon: update interrupted by SIG{signal}; nothing staged"
            )),
            "{stderr}"
        );
    }
}

#[test]
fn an_update_interrupted_while_it_asks_aether_has_replaced_nothing() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    let asked = installed.path("aether-asked");
    write_script(
        &installed.path("tools/aether"),
        &silent_aether_script(&asked),
    );
    let update = installed
        .command(&installed.archon(), &["update"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("starting the installed archon");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !asked.exists() {
        assert!(Instant::now() < deadline, "aether was never asked");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(installed.unchanged(), "aether is asked before the swap");

    let out = end_with(update, "TERM");
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(143), "{out:?}");
    assert!(
        installed.unchanged(),
        "an interrupted update replaces nothing"
    );
    assert_eq!(installed.version(), format!("archon {CURRENT}"));
    assert_eq!(
        installed.installed_files(),
        ["archon"],
        "staging is removed"
    );
    assert!(
        stderr.contains("archon: update interrupted by SIGTERM; nothing staged"),
        "{stderr}"
    );
    assert!(!stdout.contains("Updated archon"), "{stdout}");
}

#[test]
fn a_killed_update_leaves_staging_that_a_later_update_removes() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    // SIGKILL cannot be handled: the staging directory is left behind.
    let out = update_interrupted_by(&installed, "KILL");
    assert_eq!(out.status.signal(), Some(9), "{out:?}");
    let left = installed.installed_files();
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(left[0].starts_with(".archon-update."), "{left:?}");
    assert!(installed.unchanged());

    // An update soon after keeps it: it might belong to one still running.
    let soon = installed.update(&["--version", "v7.7.7"]);
    assert_eq!(soon.status.code(), Some(1), "{soon:?}");
    assert_eq!(installed.installed_files(), left);

    // Two hours on it is stale, and any update removes it, even one that
    // then installs nothing.
    let stale = std::fs::File::open(installed.path("bin").join(&left[0])).unwrap();
    let two_hours = Duration::from_secs(2 * 60 * 60);
    stale.set_modified(SystemTime::now() - two_hours).unwrap();
    let later = installed.update(&["--version", "v7.7.7"]);
    assert_eq!(later.status.code(), Some(1), "{later:?}");
    assert_eq!(installed.installed_files(), ["archon"]);
    assert!(installed.unchanged());
}

#[test]
fn a_release_that_cannot_be_used_changes_nothing() {
    let installed = Installed::new();
    // Tagged 9.9.9, but the binary inside says otherwise.
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.8"),
        true,
    );
    let out = installed.update(&[]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        stderr.contains("reports version 9.9.8, not 9.9.9"),
        "{stderr}"
    );
    assert!(installed.unchanged());

    let missing = installed.update(&["--version", "v7.7.7"]);
    let stderr = text(&missing.stderr);
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");
    assert!(stderr.contains("/download/v7.7.7/"), "{stderr}");
    assert!(
        stderr.contains(&format!("archon {CURRENT} is unchanged")),
        "{stderr}"
    );

    std::fs::write(
        installed.path("releases/latest/download/VERSION"),
        "<html>not a version</html>\n",
    )
    .unwrap();
    let garbled = installed.update(&[]);
    let stderr = text(&garbled.stderr);
    assert_eq!(garbled.status.code(), Some(1), "{garbled:?}");
    assert!(stderr.contains("does not name a release"), "{stderr}");
    assert!(installed.unchanged());
    assert_eq!(installed.installed_files(), ["archon"]);
}

#[test]
fn an_archon_outside_an_installer_directory_is_refused_before_any_request() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    // The built binary itself: a cargo build directory.
    let out = installed
        .command(Path::new(BUILT), &["update"])
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        stderr.contains("`archon update` does not replace"),
        "{stderr}"
    );
    assert!(stderr.contains("cargo build --release"), "{stderr}");
    assert!(
        stderr.contains(
            "curl -fsSL https://raw.githubusercontent.com/mengsig/archon/main/install.sh | sh"
        ),
        "{stderr}"
    );

    // The same binary where `cargo install` puts it.
    let cargo_bin = installed.path("cargo/bin");
    std::fs::create_dir_all(&cargo_bin).unwrap();
    std::fs::hard_link(BUILT, cargo_bin.join("archon")).unwrap();
    let out = installed
        .command(&cargo_bin.join("archon"), &["update"])
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr.contains("was installed by cargo"), "{stderr}");
    assert!(
        stderr.contains("cargo install --locked --path crates/archon"),
        "{stderr}"
    );
    assert_eq!(
        installed.server.requests(),
        Vec::<String>::new(),
        "a refusal asks the network nothing"
    );

    // Reporting is allowed anywhere.
    let check = installed
        .command(Path::new(BUILT), &["update", "--check"])
        .output()
        .unwrap();
    assert_eq!(check.status.code(), Some(UPDATE_AVAILABLE), "{check:?}");
}

#[test]
fn requirements_print_the_aether_protocols_this_build_speaks() {
    let installed = Installed::new();
    let out = installed.update(&["--requirements"]);
    assert!(out.status.success(), "{out:?}");
    let (min, max) = (
        archon_aether::wire::MIN_PROTOCOL_VERSION,
        archon_aether::wire::PROTOCOL_VERSION,
    );
    assert_eq!(
        text(&out.stdout),
        format!("aether_protocol_min {min}\naether_protocol_max {max}\n")
    );
    assert!(installed.server.requests().is_empty());
}

#[test]
fn yes_at_launch_updates_and_opens_the_new_archon_at_once() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    let updating = aether_script(16, 17).replace("*) exit 64", "update) echo done ;;\n*) exit 64");
    write_script(&installed.path("tools/aether"), &updating);
    let terminal = Terminal::open();
    let mut session = launch_offering_an_update(&installed, &terminal);
    let answered = Instant::now();
    session.type_line("y");
    session.wait_for("fake archon 9.9.9: ");
    let took = answered.elapsed();
    let out = session.finish();
    assert!(out.status.success(), "{out:?}");
    assert!(took < Duration::from_secs(10), "the update took {took:?}");
    assert_eq!(installed.version(), "archon 9.9.9");
    assert_eq!(installed.installed_files(), ["archon"]);
}

#[test]
fn closing_the_launch_terminal_leaves_the_accepted_update_running() {
    let installed = Installed::new();
    publish(
        &installed.releases(),
        "v9.9.9",
        &target(),
        &archon_script("9.9.9"),
        true,
    );
    blocking_aether(&installed);
    let terminal = Terminal::open();
    let mut session = launch_offering_an_update(&installed, &terminal);
    session.type_line("y");
    let data = installed.path("data");
    wait_until(
        || data.join("aether-calls").is_file(),
        "Aether update did not start",
    );
    let signal = Command::new("kill")
        .args(["-INT", &session.pid().to_string()])
        .status()
        .unwrap();
    assert!(signal.success());
    let out = session.finish();
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    assert!(archon_core::update_progress::active(&data).unwrap());
    std::fs::write(data.join("release-aether"), "").unwrap();
    wait_until(
        || !archon_core::update_progress::active(&data).unwrap(),
        "updater did not finish",
    );
    let record = archon_core::update_progress::read(&data).unwrap().unwrap();
    assert_eq!(
        record.phase,
        archon_core::update_progress::Phase::Done,
        "{record:?}"
    );
    assert_eq!(installed.version(), "archon 9.9.9");
}
