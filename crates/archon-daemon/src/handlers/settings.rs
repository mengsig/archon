//! `Settings`, `SetSettings` and `ResetSettings`: the operator's overlays
//! at one scope, and the values in force there with their sources.

use archon_core::autonomy::ProposalMode;
use archon_core::config::FollowUpIssues;
use archon_core::error::ArchonError;
use archon_core::id::RepoId;
use archon_core::protocol::{Reply, RepoRef};
use archon_core::repo::{Repo, ShipMode, github_slug};
use archon_core::settings::{OperatorSettings, SettingsView};

use crate::context::DaemonContext;
use crate::resolve::RepoEnv;

pub(super) async fn view(
    ctx: &DaemonContext,
    repo: Option<&RepoRef>,
) -> Result<Reply, ArchonError> {
    let env = env(ctx, repo).await?;
    let id = env.repo.as_ref().map(|r| r.id.clone());
    let scoped = crate::settings::read(ctx, id.as_ref()).await?;
    let global = crate::settings::read(ctx, None).await?;
    let design_recipe = match &id {
        Some(repo) => crate::design::load_recipe(&*ctx.store.lock().await, repo)?,
        None => None,
    };
    let effective = env.effective(ctx);
    assert!(
        effective
            .autonomy
            .default
            .excess(effective.autonomy.ceiling)
            .is_empty()
    );
    Ok(Reply::Settings(Box::new(SettingsView {
        repo: env.repo_name().map(str::to_owned),
        scoped,
        global,
        effective,
        design_recipe,
    })))
}

pub(super) async fn set(
    ctx: &DaemonContext,
    repo: Option<&RepoRef>,
    settings: OperatorSettings,
    legacy_proposals: bool,
) -> Result<Reply, ArchonError> {
    let (id, _, settings) = settings_change(ctx, repo, settings, legacy_proposals).await?;
    crate::settings::write(ctx, id.as_ref(), settings).await?;
    view(ctx, repo).await
}

pub(crate) async fn settings_change(
    ctx: &DaemonContext,
    repo: Option<&RepoRef>,
    mut settings: OperatorSettings,
    legacy_proposals: bool,
) -> Result<(Option<RepoId>, OperatorSettings, OperatorSettings), ArchonError> {
    let (id, current) = overlay(ctx, repo).await?;
    if legacy_proposals {
        for (new, old) in [
            (&mut settings.autonomy_default, current.autonomy_default),
            (&mut settings.autonomy_max, current.autonomy_max),
        ] {
            if old.proposal == Some(ProposalMode::Live)
                && new.proposal == Some(ProposalMode::Lavish)
            {
                new.proposal = old.proposal;
            }
        }
    }
    settings.validate(crate::settings::scope(id.as_ref()))?;
    let turned_on = |s: &OperatorSettings| s.follow_up_issues == Some(FollowUpIssues::On);
    if turned_on(&settings)
        && !turned_on(&current)
        && let Some(repo) = env(ctx, repo).await?.repo
    {
        require_github_pr(&repo).await?;
    }
    Ok((id, current, settings))
}

/// Follow-up issues are filed beside a pull request on GitHub, so only a
/// repository that delivers one there may turn them on.
async fn require_github_pr(repo: &Repo) -> Result<(), ArchonError> {
    assert!(repo.path.is_absolute(), "registered paths are canonical");
    let root = repo.path.clone();
    let origin = super::repos::blocking(move || crate::worktree::stack::origin_url(&root)).await?;
    let github = origin.as_deref().and_then(github_slug).is_some();
    if repo.ship == ShipMode::Pr && github {
        return Ok(());
    }
    Err(ArchonError::Invalid(format!(
        "follow_up_issues = on needs ship = pr and a github.com `origin`, which {} does not \
         have; set it with `archon repo set {} --ship pr`, or leave follow_up_issues off",
        repo.name, repo.name
    )))
}

pub(crate) async fn overlay(
    ctx: &DaemonContext,
    repo: Option<&RepoRef>,
) -> Result<(Option<RepoId>, OperatorSettings), ArchonError> {
    let id = env(ctx, repo).await?.repo.map(|r| r.id);
    let settings = crate::settings::read(ctx, id.as_ref()).await?;
    Ok((id, settings))
}

pub(super) async fn reset(
    ctx: &DaemonContext,
    repo: Option<&RepoRef>,
) -> Result<Reply, ArchonError> {
    let (id, _) = overlay(ctx, repo).await?;
    crate::settings::reset(ctx, id.as_ref()).await?;
    view(ctx, repo).await
}

/// Forget a repository's saved design preview recipe and show its settings.
pub(super) async fn clear_design_recipe(
    ctx: &DaemonContext,
    repo: &RepoRef,
) -> Result<Reply, ArchonError> {
    crate::design::clear_recipe(ctx, repo).await?;
    let view = view(ctx, Some(repo)).await?;
    debug_assert!(
        matches!(&view, Reply::Settings(v) if v.design_recipe.is_none()),
        "the cleared recipe is not shown"
    );
    Ok(view)
}

/// The repository named, read with its file; a broken file is refused so a
/// view never hides a lowering it could not read.
async fn env(ctx: &DaemonContext, repo: Option<&RepoRef>) -> Result<RepoEnv, ArchonError> {
    let repo = match repo {
        Some(reference) => Some(ctx.store.lock().await.repo(reference)?),
        None => None,
    };
    RepoEnv::new(repo)
}
