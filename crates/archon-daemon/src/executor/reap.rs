//! Ending the processes a settled stage left under its worktree, which
//! escaped the engine's process group (double-forked daemons, `nohup`).
//! The services a stage declared for a later one are kept until the run ends.

use std::collections::BTreeSet;
use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::notify::FeedEntry;
use archon_core::run::{KeptService, PipelineRun};

use super::FollowUp;
use crate::context::DaemonContext;

/// Reap the worktree of the run `stage` belongs to, once no other stage of
/// the run is live, and record what was ended or survived in the stage run
/// and the feed. A replacement not yet sent to Aether runs nothing yet. The
/// services the run declared are kept while it goes on.
pub(super) async fn stage_end(
    ctx: &DaemonContext,
    stage: &StageRunId,
) -> Result<FollowUp, ArchonError> {
    let (workspace, keep) = {
        let store = ctx.store.lock().await;
        let stage = store.stage_run(stage)?;
        assert!(stage.state.is_terminal(), "only a settled stage is reaped");
        let run = store.run(&stage.run)?;
        let mut siblings_live = false;
        for s in store.stage_runs(&run.id)? {
            let live = s.id != stage.id && !s.state.is_terminal();
            siblings_live |= live && !super::spawn::never_sent(&store, &s.id)?;
        }
        let keep = match (run.state.is_terminal(), run.team_root.is_some()) {
            (true, team) => Keep::Deliverables { team },
            (false, false) => Keep::Worktree,
            (false, true) => Keep::TeamWorktrees,
        };
        let workspace = run.team_root.unwrap_or(run.workspace);
        // Only the trees Archon made are reaped, never a checkout elsewhere.
        if siblings_live || !managed(ctx, &workspace) {
            return Ok(FollowUp::default());
        }
        (workspace, keep)
    };
    let report = reap(ctx, &workspace, keep).await?;
    if report.is_empty() {
        return Ok(FollowUp::default());
    }
    let text = report.describe(&workspace);
    tracing::warn!(%stage, "{text}");
    {
        // Read again: the reap ran unlocked and may have taken seconds.
        let mut store = ctx.store.lock().await;
        let mut record = store.stage_run(stage)?;
        assert!(record.state.is_terminal(), "a settled stage stays settled");
        record.summary = Some(match record.summary.take() {
            Some(summary) => format!("{summary}\n\n{text}"),
            None => text.clone(),
        });
        store.upsert_stage_run(&record)?;
    }
    crate::feed::append(
        ctx,
        FeedEntry::System {
            text,
            command_id: None,
            command_result: None,
        },
    )
    .await?;
    Ok(FollowUp::default())
}

/// Reap `tree`, a team run's whole directory or else its worktree, once its
/// run ended. Only deliverable services stay. Cleanup is told in the feed.
pub(super) async fn run_end(
    ctx: &DaemonContext,
    tree: &Path,
    team: bool,
) -> Result<FollowUp, ArchonError> {
    let report = reap(ctx, tree, Keep::Deliverables { team }).await?;
    if report.is_empty() {
        return Ok(FollowUp::default());
    }
    let text = format!("{} Its run ended.", report.describe(tree));
    tracing::warn!("{text}");
    crate::feed::append(
        ctx,
        FeedEntry::System {
            text,
            command_id: None,
            command_result: None,
        },
    )
    .await?;
    Ok(FollowUp::default())
}

/// Which services a reap of a run's tree keeps.
enum Keep {
    /// Task-required services registered with the keep flag.
    Deliverables { team: bool },
    /// Those declared in the tree, a run worktree.
    Worktree,
    /// Those declared in any worktree under the tree, a team run's root.
    TeamWorktrees,
}

/// Reap `tree` off the async runtime, keeping the services `keep` names.
async fn reap(
    ctx: &DaemonContext,
    tree: &Path,
    keep: Keep,
) -> Result<crate::reaper::Report, ArchonError> {
    assert!(tree.is_absolute(), "worktrees are absolute");
    assert!(managed(ctx, tree), "only Archon's run trees are reaped");
    let (root, tree) = (ctx.paths.worktrees.clone(), tree.to_path_buf());
    let reaped = tokio::task::spawn_blocking(move || {
        let kept = match keep {
            Keep::Deliverables { team } => crate::reaper::kept_services(&root, &tree, team)?
                .into_iter()
                .map(|service| service.pid)
                .collect::<BTreeSet<_>>(),
            Keep::Worktree => crate::reaper::services::declared(&tree)?,
            Keep::TeamWorktrees => crate::reaper::services::declared_in_team(&tree)?,
        };
        crate::reaper::reap(&root, &tree, &kept)
    });
    reaped
        .await
        .map_err(|e| ArchonError::io("process reaping task", std::io::Error::other(e)))?
}

pub(super) async fn service_handoff(
    ctx: &DaemonContext,
    run: &PipelineRun,
) -> Result<Vec<KeptService>, ArchonError> {
    let tree = run.team_root.as_ref().unwrap_or(&run.workspace);
    if !managed(ctx, tree) {
        return Ok(Vec::new());
    }
    assert!(tree.is_absolute(), "run trees are absolute");
    assert!(
        run.workspace.starts_with(tree),
        "the run belongs to its tree"
    );
    let (root, tree, team) = (
        ctx.paths.worktrees.clone(),
        tree.clone(),
        run.team_root.is_some(),
    );
    tokio::task::spawn_blocking(move || crate::reaper::kept_services(&root, &tree, team))
        .await
        .map_err(|e| ArchonError::io("service handoff task", std::io::Error::other(e)))?
}

fn managed(ctx: &DaemonContext, tree: &Path) -> bool {
    tree != ctx.paths.worktrees && tree.starts_with(&ctx.paths.worktrees)
}
