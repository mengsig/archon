//! The installed binaries, checked again before a step stops or starts a
//! daemon: another install may have replaced them while the job waited.

use anyhow::Context as _;

use super::super::{Version, aether, reported_version};
use super::handover;
use super::state::{AetherBuild, State};

/// That the installed archon is still the release this job installed, and
/// the installed Aether still the build it checked; before the handover is
/// planned, an Aether that changed but still serves the release is taken.
pub(super) async fn installed(state: &mut State) -> anyhow::Result<()> {
    archon(state).await?;
    aether(state).await
}

async fn archon(state: &State) -> anyhow::Result<()> {
    assert!(state.archon.is_absolute(), "the installation is located");
    let target: Version = state.target()?.parse()?;
    let found = reported_version(&state.archon)
        .await
        .with_context(|| format!("checking {} before the handover", state.archon.display()))?;
    anyhow::ensure!(
        found == target,
        "{} is now archon {found}, not the {target} this update installed, so this step stopped \
         and started nothing. Reinstall {target} with `archon update --no-restart --version {}`",
        state.archon.display(),
        target.tag()
    );
    Ok(())
}

async fn aether(state: &mut State) -> anyhow::Result<()> {
    let recorded = state.aether.as_ref().context("Aether was not updated")?;
    let program = recorded.program.clone();
    assert!(program.is_absolute(), "the checked Aether is located");
    let served = aether::served_by(&program).await?;
    let found = aether::release_from_version_line(&served.version)?.to_string();
    if found == recorded.version {
        return Ok(());
    }
    let checked = recorded.version.clone();
    anyhow::ensure!(
        state.handover.is_none(),
        "{} is now aether {found}, not the {checked} this handover planned on, so this step \
         stopped and started nothing. Reinstall aether {checked} first",
        program.display()
    );
    let archon = format!("archon {}", state.target()?);
    let needed = handover::requirement(state).await?;
    let (compatible, verdict) = aether::verdict(&archon, needed, Some(&served));
    anyhow::ensure!(
        compatible,
        "{} changed from aether {checked} to {found} since the update checked it, so this step \
         stopped nothing. {verdict}",
        program.display()
    );
    state.note(format!(
        "Aether changed from {checked} to {found} since the update checked it; it still serves {archon}."
    ));
    state.aether = Some(AetherBuild {
        program,
        version: found,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use archon_core::testing::write_script;

    use super::super::state::Handover;
    use super::*;
    use crate::cli::UpdateArgs;

    fn archon_reporting(path: &Path, version: &str) {
        write_script(path, &format!("#!/bin/sh\necho 'archon {version}'\n"));
    }

    fn aether_serving(path: &Path, version: &str, min: u32, max: u32) {
        let schema = format!(r#"{{"min_protocol_version":{min},"protocol_version":{max}}}"#);
        write_script(
            path,
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n--version) echo 'aether {version}' ;;\nschema) echo '{schema}' ;;\n*) exit 64 ;;\nesac\n"
            ),
        );
    }

    /// A job that installed archon 1.6.8 and checked aether 1.5.1, which
    /// needs protocol 14 to 17 and aether 0.9.0 or later.
    fn checked_job(dir: &Path) -> State {
        let archon = dir.join("archon");
        let mut job = State::open(
            dir,
            archon.clone(),
            &UpdateArgs::everything(),
            true,
            "1.6.7",
        )
        .unwrap();
        job.target = Some("1.6.8".into());
        job.requirement = Some(aether::Requirement {
            min: 14,
            max: 17,
            minimum_version: Some("0.9.0".into()),
        });
        job.aether = Some(AetherBuild {
            program: dir.join("aether"),
            version: "1.5.1".into(),
        });
        archon_reporting(&archon, "1.6.8");
        aether_serving(&dir.join("aether"), "1.5.1", 16, 17);
        job
    }

    #[tokio::test]
    async fn an_archon_installed_over_the_release_stops_the_step() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = checked_job(dir.path());
        installed(&mut job).await.unwrap();
        archon_reporting(&job.archon, "1.6.9");
        let refused = format!("{:#}", installed(&mut job).await.unwrap_err());
        assert!(
            refused.contains("is now archon 1.6.9, not the 1.6.8 this update installed")
                && refused.contains("`archon update --no-restart --version v1.6.8`"),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn a_changed_aether_is_taken_only_before_the_plan_and_only_when_it_serves() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = checked_job(dir.path());
        let program = dir.path().join("aether");
        aether_serving(&program, "1.5.2", 12, 13);
        let refused = format!("{:#}", installed(&mut job).await.unwrap_err());
        assert!(
            refused.contains("changed from aether 1.5.1 to 1.5.2") && refused.contains("too old"),
            "{refused}"
        );
        assert_eq!(job.aether.as_ref().unwrap().version, "1.5.1");

        aether_serving(&program, "1.5.3", 16, 17);
        installed(&mut job).await.unwrap();
        assert_eq!(job.aether.as_ref().unwrap().version, "1.5.3");
        let noted = job.progress.lines.last().unwrap();
        assert!(noted.contains("changed from 1.5.1 to 1.5.3"), "{noted}");

        job.handover = Some(Handover {
            archond: true,
            restart_archond: true,
            aetherd: false,
            restart_aetherd: false,
        });
        aether_serving(&program, "1.5.4", 16, 17);
        let refused = format!("{:#}", installed(&mut job).await.unwrap_err());
        assert!(
            refused.contains("is now aether 1.5.4, not the 1.5.3 this handover planned on"),
            "{refused}"
        );
    }
}
