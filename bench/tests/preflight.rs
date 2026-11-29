//! Fail before starting daemons or agents when the private environment is invalid.

use std::path::Path;
use std::process::Command;

fn bench(suite: Option<&Path>, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_archon-bench"));
    command.env_clear();
    if let Some(path) = suite {
        command.arg("--tasks").arg(path);
    }
    command.args(args);
    command
}

fn suite() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let ids = ["alpha", "bravo", "charlie", "delta"];
    for id in ids {
        let task = root.path().join(id);
        std::fs::create_dir_all(task.join("fixture")).unwrap();
        std::fs::write(
            task.join("task.toml"),
            format!(
                "id = {id:?}\ntitle = \"Sample\"\nprompt = \"Say hello.\"\ntimeout_minutes = 1\n"
            ),
        )
        .unwrap();
        std::fs::write(task.join("grade.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    }
    std::fs::write(
        root.path().join("smoke-tasks.json"),
        serde_json::to_string(&ids).unwrap(),
    )
    .unwrap();
    root
}

#[test]
fn task_commands_require_an_explicit_suite() {
    for args in [
        vec!["list"],
        vec!["verify"],
        vec!["run", "--dry-run"],
        vec!["smoke", "--dry-run"],
    ] {
        let output = bench(None, &args).output().unwrap();
        assert!(!output.status.success(), "{args:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("set --tasks <directory>"), "{error}");
    }
}

#[test]
fn list_rejects_missing_and_empty_directories_and_reads_an_external_suite() {
    let empty = tempfile::tempdir().unwrap();
    for (dir, diagnostic) in [
        (
            empty.path().join("missing"),
            "cannot open --tasks directory",
        ),
        (
            empty.path().to_path_buf(),
            "set --tasks to a populated suite",
        ),
    ] {
        let output = bench(Some(&dir), &["list"]).output().unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(diagnostic), "{error}");
    }

    let suite = suite();
    let output = bench(Some(suite.path()), &["list"]).output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 4);
    assert!(stdout.starts_with("alpha\t"));
}

#[test]
fn smoke_rejects_an_invalid_external_roster() {
    let suite = suite();
    std::fs::write(
        suite.path().join("smoke-tasks.json"),
        r#"["alpha","alpha","bravo","charlie"]"#,
    )
    .unwrap();
    let output = bench(Some(suite.path()), &["smoke", "--dry-run"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("duplicate smoke task id"), "{error}");
}

#[test]
fn plain_daemon_runs_and_bootstrap_require_an_explicit_socket() {
    let suite = suite();
    for args in [
        vec!["run", "--arms", "archon"],
        vec!["run", "--arms", "aether"],
        vec!["smoke", "--bootstrap"],
    ] {
        let output = bench(Some(suite.path()), &args).output().unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("need --aether-socket")
        );
    }
}

fn sandbox_command(data: &Path, suite: &Path) -> Command {
    assert!(data.is_absolute());
    assert!(data.is_dir());
    let root = data.join("archon-bench");
    std::fs::create_dir(&root).unwrap();
    let mut command = bench(Some(suite), &["run", "--arms", "archon,aether"]);
    command.env("XDG_DATA_HOME", data);
    command.env("ARCHON_SOCKET", root.join("archon.sock"));
    command.arg("--aether-socket").arg(root.join("aether.sock"));
    for name in [
        "ARCHON_CONFIG_DIR",
        "ARCHON_DATA_DIR",
        "AETHER_CONFIG_DIR",
        "AETHER_DATA_DIR",
    ] {
        let path = root.join(name);
        std::fs::create_dir(&path).unwrap();
        command.env(name, path);
    }
    command
}

#[test]
fn every_private_directory_is_required_and_aliases_fail_closed() {
    let data = tempfile::tempdir().unwrap();
    let suite = suite();
    let mut command = sandbox_command(data.path(), suite.path());
    let root = data.path().join("archon-bench");
    command.env_remove("ARCHON_DATA_DIR");
    let missing = command.output().unwrap();
    assert!(!missing.status.success());
    assert!(
        String::from_utf8(missing.stderr)
            .unwrap()
            .contains("need ARCHON_DATA_DIR")
    );
    for alias in [root.join("ARCHON_CONFIG_DIR"), root.join("alias")] {
        if alias.file_name().unwrap() == "alias" {
            std::os::unix::fs::symlink(root.join("ARCHON_CONFIG_DIR"), &alias).unwrap();
        }
        command.env("ARCHON_DATA_DIR", alias);
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("must be distinct")
        );
    }
}

#[test]
fn bootstrap_and_check_results_cannot_be_combined() {
    let output = bench(None, &["smoke", "--bootstrap", "--check-results", "unused"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("cannot be used with")
    );
}

/// Output redacts `$HOME`, so the check looks for any socket file name: a
/// dry run without a private sandbox must neither probe nor print one.
#[test]
fn a_dry_run_with_default_env_never_resolves_a_default_socket() {
    let runtime = tempfile::tempdir().unwrap();
    let suite = suite();
    let home = std::env::var_os("HOME").expect("HOME locates the default work directory");
    for args in [
        vec!["run", "--dry-run", "--arms", "archon,aether"],
        vec!["smoke", "--dry-run"],
    ] {
        let output = bench(Some(suite.path()), &args)
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{args:?}: {stderr}");
        for socket in ["aetherd.sock", "archond.sock"] {
            assert!(!stdout.contains(socket), "{args:?} resolved {socket}");
            assert!(!stderr.contains(socket), "{args:?} resolved {socket}");
        }
        assert!(stdout.contains("aetherd not probed"), "{stdout}");
        assert!(stderr.contains("no private sandbox"), "{stderr}");
    }
}
