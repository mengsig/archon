//! Processes that belong to an installation must outlive the Aether agent that started them.

use std::ffi::OsStr;
use std::io;
use std::process::Command;

/// Start a daemon outside the agent's systemd scope when it has one.
pub fn detached_command(program: impl AsRef<OsStr>) -> io::Result<Command> {
    let program = program.as_ref();
    let mut command = if in_agent_scope()? {
        let mut command = Command::new("systemd-run");
        command
            .args(["--user", "--scope", "--collect", "--quiet", "--"])
            .arg(program);
        command
    } else {
        Command::new(program)
    };
    clear_agent_env(&mut command);
    Ok(command)
}

/// Remove Aether's agent, job and call context while keeping configuration and credentials.
pub fn clear_agent_env(command: &mut Command) {
    for name in [
        "AETHER_BACKGROUND_JOB",
        "AETHER_FOREGROUND_CALL",
        "AETHER_ENGINE_AGENT",
        "AETHER_ENGINE_RUN",
        "AETHER_BUDGET_SOCKET",
        "AETHER_BUDGET_RECEIPT",
    ] {
        command.env_remove(name);
    }
}

#[cfg(target_os = "linux")]
fn in_agent_scope() -> io::Result<bool> {
    // Aether also reaps the cgroup, even after a daemon clears its tags and calls setsid.
    match std::fs::read_to_string("/proc/self/cgroup") {
        Ok(groups) => Ok(groups
            .lines()
            .filter_map(|line| line.strip_prefix("0::"))
            .any(|path| {
                path.split('/')
                    .any(|unit| unit.starts_with("aether-engine-") && unit.ends_with(".scope"))
            })),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(not(target_os = "linux"))]
fn in_agent_scope() -> io::Result<bool> {
    Ok(false)
}
