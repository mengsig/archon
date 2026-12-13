//! `status`, `pause`, `resume`, `resume-agent`, `fail-stage` and
//! `orchestrator status|restart`.

use std::process::ExitCode;
use std::time::Duration;

use archon_core::aether_ids::AetherAgentId;
use archon_core::id::QueueItemId;
use archon_core::protocol::{ErrorCode, PauseTarget, Reply, RepoRef, Request};
use archon_core::update_progress::{self, Phase, Snapshot};

use super::{emit, to_json};
use crate::cli::{OrchestratorCommand, PauseArgs};
use crate::connect::{
    connect_existing, connect_or_start, connect_running, not_running_text, unexpected,
};
use crate::format;
use crate::ops;
use crate::views;

/// Never starts archond or Aether: without archond, its link to Aether
/// cannot be observed either.
/// `check_updates` first has archond ask the network for the latest releases;
/// `verbose` lists every storage directory.
pub async fn status(check_updates: bool, verbose: bool, json: bool) -> anyhow::Result<ExitCode> {
    let update = LocalUpdate::read()?;
    let live = running_status(check_updates, verbose, json, update.as_ref());
    let result = if !check_updates && update.as_ref().is_some_and(|update| update.running) {
        tokio::time::timeout(Duration::from_secs(2), live)
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("archond did not answer")))
    } else {
        live.await
    };
    match result {
        Ok(Some(code)) => Ok(code),
        other => disconnected_status(other.map(|_| ()), update.as_ref(), json),
    }
}

async fn running_status(
    check_updates: bool,
    verbose: bool,
    json: bool,
    update: Option<&LocalUpdate>,
) -> anyhow::Result<Option<ExitCode>> {
    let Some(client) = connect_existing().await? else {
        return Ok(None);
    };
    if check_updates {
        match client.call(Request::CheckUpdates).await? {
            Ok(Reply::Versions(_)) => {}
            Ok(other) => return Err(unexpected(&other, "versions")),
            Err(refusal) => return Err(archon_client::refusal_error(refusal).into()),
        }
    }
    if json {
        let status = views::fetch_status(&client).await?;
        emit(true, || status_json(&status, update), "")?;
        return Ok(Some(ExitCode::SUCCESS));
    }
    println!(
        "{}{}{}{}",
        views::status_text(&client, verbose).await?,
        crash_note(),
        quarantine_note(),
        update.map_or_else(String::new, |update| format!(
            "\nupdate: {}",
            update.describe()
        ))
    );
    Ok(Some(ExitCode::SUCCESS))
}

#[derive(serde::Serialize)]
struct LocalUpdate {
    #[serde(flatten)]
    snapshot: Snapshot,
    running: bool,
}

impl LocalUpdate {
    fn read() -> anyhow::Result<Option<Self>> {
        let data = archon_core::paths::data_dir();
        match update_progress::read(&data) {
            Ok(snapshot) => snapshot
                .map(|snapshot| {
                    Ok(Self {
                        snapshot,
                        running: update_progress::active(&data)?,
                    })
                })
                .transpose(),
            Err(error) => {
                eprintln!("archon: could not read the update record: {error}");
                Ok(None)
            }
        }
    }

    fn describe(&self) -> String {
        if !self.running && self.snapshot.phase != Phase::Done && self.snapshot.error.is_none() {
            return format!(
                "Update interrupted during ‘{}’. Resume with `archon update --yes`.",
                self.snapshot.phase.describe()
            );
        }
        self.snapshot.describe()
    }
}

fn disconnected_status(
    connect: anyhow::Result<()>,
    update: Option<&LocalUpdate>,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let reason = match connect {
        Ok(()) => format!(
            "{}; aether: disconnected (cannot observe its link without archond){}",
            not_running_text(),
            crash_note() + &quarantine_note()
        ),
        Err(error) if update.is_none_or(|update| update.snapshot.phase == Phase::Done) => {
            return Err(error);
        }
        Err(error) => format!("archond is unavailable: {error:#}"),
    };
    let Some(update) =
        update.filter(|update| update.running || update.snapshot.phase != Phase::Done)
    else {
        return Err(archon_core::error::ArchonError::Unavailable(reason).into());
    };
    emit(
        json,
        || Ok(serde_json::json!({"archond_error": reason, "update": update})),
        &format!("update: {}\n{reason}", update.describe()),
    )?;
    Ok(ExitCode::SUCCESS)
}

/// The status with the last archond crash under `crash`, `null` when none.
fn status_json(
    status: &impl serde::Serialize,
    update: Option<&LocalUpdate>,
) -> anyhow::Result<serde_json::Value> {
    let mut value = to_json(status)?;
    let crash = archon_core::crash::read_latest(&archon_core::paths::data_dir())
        .map_err(|e| anyhow::anyhow!("reading the crash record: {e}"))?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("the daemon status is not a JSON object"))?;
    object.insert("crash".into(), to_json(&crash)?);
    if let Some(update) = update {
        object.insert("update".into(), to_json(update)?);
    }
    let set_aside = archon_core::quarantine::list(&archon_core::paths::data_dir())
        .map_err(|e| anyhow::anyhow!("reading the quarantine records: {e}"))?;
    object.insert("quarantined".into(), to_json(&set_aside)?);
    Ok(value)
}

/// A line on the last archond crash, empty when none is recorded.
fn crash_note() -> String {
    match archon_core::crash::read_latest(&archon_core::paths::data_dir()) {
        Ok(Some(record)) => format!("\ncrash: {}", record.describe()),
        Ok(None) => String::new(),
        Err(error) => format!("\ncrash: {error}"),
    }
}

/// Lines on the records archond set aside, empty when there are none.
fn quarantine_note() -> String {
    match archon_core::quarantine::list(&archon_core::paths::data_dir()) {
        Ok(set_aside) if set_aside.is_empty() => String::new(),
        Ok(set_aside) => format!(
            "\nset aside: {} record(s) archond could not use; `archon doctor` lists them with the command to fix or cancel each",
            set_aside.len()
        ),
        Err(error) => format!("\nset aside: {error}"),
    }
}

pub fn pause_target(args: PauseArgs) -> anyhow::Result<PauseTarget> {
    let agents_always = args.pipeline.is_some() || args.item.is_some();
    if args.hard && agents_always {
        return Err(archon_core::ArchonError::Invalid(
            "--hard applies to a global or --repo pause; a pipeline or item pause always \
             pauses its agents"
                .into(),
        )
        .into());
    }
    let target = match (args.repo, args.pipeline, args.item) {
        (Some(repo), None, None) => PauseTarget::Repo {
            name: RepoRef(repo),
            hard: args.hard,
        },
        (None, Some(pipeline), None) => PauseTarget::Pipeline { name: pipeline },
        (None, None, Some(item)) => PauseTarget::Item {
            item: QueueItemId::parse(&item)?,
        },
        (None, None, None) => PauseTarget::Global { hard: args.hard },
        _ => unreachable!("clap rejects more than one of --repo, --pipeline and --item"),
    };
    Ok(target)
}

pub async fn pause(args: PauseArgs, pause: bool, json: bool) -> anyhow::Result<ExitCode> {
    let target = pause_target(args)?;
    let what = format::pause_target(&target);
    let client = connect_or_start().await?;
    let changed = ops::pause(&client, target, pause).await?;
    let verb = if pause { "Paused" } else { "Resumed" };
    let line = match changed {
        true => format!("{verb} {what}."),
        false => format!("Nothing was paused: {what} was running."),
    };
    emit(json, || Ok(serde_json::json!({"ok": true})), &line)?;
    Ok(ExitCode::SUCCESS)
}

/// `archon resume-agent`: wake a stage agent with `message`.
pub async fn resume_agent(agent: &str, message: String, json: bool) -> anyhow::Result<ExitCode> {
    let agent = AetherAgentId::parse(agent)?;
    let client = connect_running().await?;
    let resumed = match client.call(Request::ResumeAgent { agent, message }).await? {
        Ok(Reply::AgentResumed(resumed)) => resumed,
        Ok(other) => return Err(unexpected(&other, "agent_resumed")),
        Err(refusal) => return Err(archon_client::refusal_error(refusal).into()),
    };
    emit(json, || to_json(&resumed), &resumed.describe())?;
    Ok(ExitCode::SUCCESS)
}

/// `archon fail-stage`: fail the stage of an agent that ended in text.
pub async fn fail_stage(agent: &str, reason: String, json: bool) -> anyhow::Result<ExitCode> {
    let agent = AetherAgentId::parse(agent)?;
    let client = connect_running().await?;
    match client
        .call(Request::FailStage {
            agent: agent.clone(),
            reason,
        })
        .await?
    {
        Ok(Reply::Ok) => {}
        Ok(other) => return Err(unexpected(&other, "ok")),
        Err(refusal) => return Err(archon_client::refusal_error(refusal).into()),
    }
    let line = format!("Failed the stage of agent {agent}.");
    emit(json, || Ok(serde_json::json!({"ok": true})), &line)?;
    Ok(ExitCode::SUCCESS)
}

pub async fn orchestrator(command: OrchestratorCommand, json: bool) -> anyhow::Result<ExitCode> {
    let client = match command {
        OrchestratorCommand::Status => connect_running().await?,
        OrchestratorCommand::Restart => connect_or_start().await?,
    };
    let reply = match command {
        OrchestratorCommand::Status => client.call(Request::OrchestratorStatus).await?,
        OrchestratorCommand::Restart => client.call(Request::OrchestratorRestart).await?,
    };
    let info = match reply {
        Ok(Reply::Orchestrator(info)) => Some(info),
        Ok(Reply::Ok) => None,
        // Status before the orchestrator exists (Aether not reached yet).
        Err(refusal)
            if refusal.code == ErrorCode::NotFound
                && matches!(command, OrchestratorCommand::Status) =>
        {
            None
        }
        Err(refusal) => return Err(archon_client::refusal_error(refusal).into()),
        Ok(other) => return Err(unexpected(&other, "orchestrator")),
    };
    let line = info
        .as_ref()
        .map_or_else(|| "not running".to_owned(), format::orchestrator_line);
    let text = match command {
        OrchestratorCommand::Status => format!("orchestrator: {line}"),
        OrchestratorCommand::Restart => {
            format!("Restarted the orchestrator.\norchestrator: {line}")
        }
    };
    emit(json, || to_json(&info), &text)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(repo: Option<&str>, pipeline: Option<&str>, hard: bool) -> PauseArgs {
        PauseArgs {
            repo: repo.map(str::to_owned),
            pipeline: pipeline.map(str::to_owned),
            item: None,
            hard,
        }
    }

    #[test]
    fn pause_targets_follow_the_flags() {
        assert_eq!(
            pause_target(args(None, None, false)).unwrap(),
            PauseTarget::Global { hard: false }
        );
        assert_eq!(
            pause_target(args(None, None, true)).unwrap(),
            PauseTarget::Global { hard: true }
        );
        assert_eq!(
            pause_target(args(Some("api"), None, false)).unwrap(),
            PauseTarget::Repo {
                name: RepoRef("api".into()),
                hard: false,
            }
        );
        assert_eq!(
            pause_target(args(Some("api"), None, true)).unwrap(),
            PauseTarget::Repo {
                name: RepoRef("api".into()),
                hard: true,
            }
        );
        let item = QueueItemId::new();
        let by_item = PauseArgs {
            item: Some(item.to_string()),
            ..args(None, None, false)
        };
        assert_eq!(pause_target(by_item).unwrap(), PauseTarget::Item { item });
        let bad_item = PauseArgs {
            item: Some("nope".into()),
            ..args(None, None, false)
        };
        assert!(pause_target(bad_item).is_err());
        assert!(pause_target(args(None, Some("ask"), true)).is_err());
        assert_eq!(
            pause_target(args(None, Some("ask"), false)).unwrap(),
            PauseTarget::Pipeline { name: "ask".into() }
        );
    }
}
