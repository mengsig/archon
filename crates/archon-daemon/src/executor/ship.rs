//! Shipping (ARCHITECTURE §8.7). archond delivers a run itself where its
//! pipeline declares `[pipeline.ship]` ([`deliver`]); a pipeline that still
//! ends in a ship agent has that agent's claim checked here. Either way, PR
//! evidence comes from GitHub, never from an agent's report.

mod abbreviated;
mod auto_merge;
mod checks;
mod deliver;
pub(crate) mod evidence;
mod existing;
mod gate;
mod merge_risk;
mod pr_checks;
pub(crate) mod remote;
pub(crate) mod risk;
mod risk_history;

use archon_core::catalog::StageKind;
use archon_core::error::ArchonError;
use archon_core::repo::Repo;
use archon_core::run::{PipelineRun, StageOutcome, StageRun, StageState};
use archon_pipeline::Refusal;
use serde_json::Value;

use super::{frozen, recover};
use crate::context::DaemonContext;

pub(crate) use auto_merge::pay as pay_owed_merges;
pub(crate) use auto_merge::withdraw as withdraw_owed_merge;
pub(super) use checks::repairable as repairable_refusal;
pub(super) use deliver::{LOCAL_COMMIT_KEY, base_of, deliver, delivering, queue, replay, stalled};
pub(crate) use deliver::{prune_finished_ships, shipped_commit};
pub(super) use existing::Locks as PullRequestLocks;
pub use gate::Gates;
pub(crate) use pr_checks::look as look_at_checks;
pub(super) use remote::{MergeRefusal, auto_merge as pin_auto_merge, merge_method};

/// `outcome` with the pull request GitHub lists for a ship agent's stage, or
/// failed without one; nothing to check when archond ships (`daemon_ships`).
pub(super) async fn verify(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    daemon_ships: bool,
    outcome: StageOutcome,
) -> Result<StageOutcome, ArchonError> {
    assert_eq!(stage.run, run.id, "a stage is verified with its own run");
    let StageOutcome::Completed {
        summary,
        structured,
    } = outcome
    else {
        return Ok(outcome);
    };
    if run.state.is_terminal() || daemon_ships {
        return Ok(StageOutcome::Completed {
            summary,
            structured: without_pr_url(structured),
        });
    }
    match agent_pr(ctx, run, stage).await {
        Ok(None) => Ok(StageOutcome::Completed {
            summary,
            structured,
        }),
        Err(error) if error.is_store() => Err(error),
        Ok(Some((repo, url))) => {
            report_agent_delivery(ctx, run, stage, &repo, &url, summary, structured).await
        }
        Err(error) => Ok(StageOutcome::Failed {
            error: format!(
                "PR shipping verification failed for pushed branch `{}`: {error}. \
                 Create or reopen its PR, confirm `gh pr list --head {} --state open`, then retry the item.",
                run.branch, run.branch
            ),
            infra: false,
        }),
    }
}

async fn report_agent_delivery(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    repo: &Repo,
    url: &str,
    summary: String,
    structured: Option<Value>,
) -> Result<StageOutcome, ArchonError> {
    assert_eq!(stage.run, run.id, "a stage delivers its own run");
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    let pushed = format!("refs/heads/{}", run.branch);
    super::initiative_ship::verify_stack(ctx, run, &pushed).await?;
    super::initiative_ship::record(ctx, run, url).await?;
    super::pull_requests::record_delivery(&mut *ctx.store.lock().await, &run.id, url, None)?;
    let risk = match label_agent_pr(ctx, run, stage, repo, url, structured.as_ref()).await {
        Ok(risk) => risk,
        Err(ArchonError::Invalid(error)) => {
            return Ok(StageOutcome::Failed {
                error,
                infra: false,
            });
        }
        Err(error) => return Err(error),
    };
    let mut data = structured
        .and_then(|s| s.as_object().cloned())
        .unwrap_or_default();
    data.insert("pr_url".into(), url.into());
    Ok(StageOutcome::Completed {
        summary: format!("{}\n\n{risk}", summary.trim_end()),
        structured: Some(data.into()),
    })
}

/// `outcome` with the abbreviated `commit` and `tree` of its ship record
/// replaced by the full ids git resolves in the run worktree, so a short hash
/// as `git commit` prints it ships like the full one.
pub(super) async fn with_full_ids(
    run: &PipelineRun,
    outcome: StageOutcome,
) -> Result<StageOutcome, ArchonError> {
    assert!(run.workspace.is_absolute(), "a run has a worktree");
    let StageOutcome::Completed {
        summary,
        structured: Some(mut data),
    } = outcome
    else {
        return Ok(outcome);
    };
    let workspace = run.workspace.clone();
    let data = tokio::task::spawn_blocking(move || {
        abbreviated::resolve(&workspace, &mut data).map(|()| data)
    })
    .await
    .map_err(|e| ArchonError::io("ship record id task", std::io::Error::other(e)))??;
    Ok(StageOutcome::Completed {
        summary,
        structured: Some(data),
    })
}

/// Why the record stage's "no change needed" claim is refused: the run worktree
/// holds one, and a claim never bypasses the review of a change.
async fn refused_no_change(
    ctx: &DaemonContext,
    run: &PipelineRun,
    outcome: &StageOutcome,
) -> Result<Option<Refusal>, ArchonError> {
    let StageOutcome::Completed { structured, .. } = outcome else {
        return Ok(None);
    };
    let Some(reason) = archon_pipeline::ship::no_change_reason(structured.as_ref()) else {
        return Ok(None);
    };
    let unproven = deliver::prove_unchanged(ctx, run).await?.err();
    Ok(unproven.map(|why| {
        Refusal::work(format!(
            "the stage reported no change needed ({reason}), but that is not so: {why}. \
             Either drop the claim and write the ship record with its review, or undo the change."
        ))
    }))
}

/// `outcome`, failed with what `refusal` says of it.
pub(super) fn failed_if(refusal: Option<Refusal>, outcome: StageOutcome) -> StageOutcome {
    match refusal {
        Some(refusal) => StageOutcome::Failed {
            error: refusal.why,
            infra: false,
        },
        None => outcome,
    }
}

/// `outcome` with the record's git ids normalized, and why a claim that nothing
/// ships is refused.
pub(super) async fn check_record(
    ctx: &DaemonContext,
    run: &PipelineRun,
    outcome: StageOutcome,
) -> Result<(StageOutcome, Option<Refusal>), ArchonError> {
    let outcome = with_full_ids(run, outcome).await?;
    let refusal = refused_no_change(ctx, run, &outcome).await?;
    Ok((outcome, refusal))
}

/// Normalize the record's git ids and verify any claim that nothing ships.
pub(super) async fn verify_record(
    ctx: &DaemonContext,
    run: &PipelineRun,
    outcome: StageOutcome,
) -> Result<StageOutcome, ArchonError> {
    let (outcome, refusal) = check_record(ctx, run, outcome).await?;
    Ok(failed_if(refusal, outcome))
}

/// `outcome`, failed when a stage after the record stage ends with the record
/// stage's earlier "no change needed" claim no longer true.
pub(super) async fn verify_standing_no_change(
    ctx: &DaemonContext,
    run: &PipelineRun,
    record_stage: &str,
    stage: &StageRun,
    outcome: StageOutcome,
) -> Result<StageOutcome, ArchonError> {
    if !matches!(outcome, StageOutcome::Completed { .. }) {
        return Ok(outcome);
    }
    let claimed = {
        let store = ctx.store.lock().await;
        let latest = store
            .stage_runs(&run.id)?
            .into_iter()
            .filter(|s| s.stage_id == record_stage && s.state == StageState::Completed)
            .filter(|s| s.started_at <= stage.started_at)
            .max_by_key(|s| s.started_at);
        latest.and_then(|s| archon_pipeline::ship::no_change_reason(s.structured.as_ref()))
    };
    let Some(reason) = claimed else {
        return Ok(outcome);
    };
    match deliver::prove_unchanged(ctx, run).await? {
        Ok(()) => Ok(outcome),
        Err(why) => Ok(StageOutcome::Failed {
            error: format!(
                "stage `{record_stage}` reported no change needed ({reason}), but this stage \
                 left the run branch changed: {why}. Review and ship the change, or undo it."
            ),
            infra: false,
        }),
    }
}

/// `structured` without a pull request URL, which only GitHub vouches for.
fn without_pr_url(mut structured: Option<Value>) -> Option<Value> {
    if let Some(data) = structured.as_mut().and_then(Value::as_object_mut) {
        data.remove("pr_url");
    }
    structured
}

/// Label the pull request a ship agent delivered by the `risk` call in its
/// own `structured` result: no reviewer judged it, and without one it is high.
async fn label_agent_pr(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    repo: &Repo,
    url: &str,
    structured: Option<&Value>,
) -> Result<String, ArchonError> {
    assert_eq!(stage.run, run.id, "the run's own ship stage");
    let proposal = archon_pipeline::risk::Proposal::read(structured);
    let evidence = archon_pipeline::evidence::Evidence::read(structured);
    let summary = archon_pipeline::ship::pr_summary(structured);
    let source = evidence::Source {
        workspace: &run.workspace,
        item: &run.item,
    };
    let assessment =
        archon_pipeline::risk::Assessment::settle(stage.stage_id.as_str(), &proposal, None);
    let judged = assessment.level;
    merge_risk::record_judged(&mut *ctx.store.lock().await, &run.id, judged)?;
    let labelling = risk::Labelling {
        assessment,
        id: run.id.as_str(),
        diff: None,
        against: "the base the ship agent chose; see the pull request's files".into(),
        checks: &[],
        review: None,
        detail: None,
        outcome: risk::Outcome {
            by: stage.stage_id.as_str(),
            summary: summary.as_deref(),
            evidence: &evidence,
            source: Some(source),
        },
    };
    let _held = risk::hold(ctx, url).await?;
    let vars = recover::load_run_vars(&*ctx.store.lock().await, &run.id)?;
    let merges = vars.get("ship.auto_merge").map(String::as_str) == Some("true");
    let prior = match risk::check_existing(ctx, repo, url, &labelling).await {
        Ok(prior) if merges => judge_agent_merge(ctx, stage, repo, url, prior, judged).await?,
        Ok(prior) => prior,
        Err(error) if merges => return Err(withdraw_unjudged(ctx, stage, repo, url, error).await),
        Err(error) => return Err(error),
    };
    risk::label_locked(ctx, repo, Some(&run.item), url, labelling, prior).await
}

/// `prior` once the auto-merge a ship agent allowed to merge turned on is judged
/// as Archon's own ask would be, under the pull request lock `prior` was read in.
async fn judge_agent_merge(
    ctx: &DaemonContext,
    stage: &StageRun,
    repo: &Repo,
    url: &str,
    prior: risk::Prior,
    judged: archon_core::risk::RiskLevel,
) -> Result<risk::Prior, ArchonError> {
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    let effective = prior.level().map_or(judged, |level| level.max(judged));
    assert!(
        effective >= judged,
        "the effective risk includes the agent's"
    );
    let levels = (effective, judged);
    let since = stage.started_at;
    let withdrawn = merge_risk::judge_agent_request(ctx, repo, url, since, levels).await?;
    Ok(prior.with_withdrawn(withdrawn))
}

/// `error`, which left the pull request's risk unjudged, once the auto-merge a ship
/// agent (or Archon) turned on is withdrawn: nothing merges on an unknown risk.
async fn withdraw_unjudged(
    ctx: &DaemonContext,
    stage: &StageRun,
    repo: &Repo,
    url: &str,
    error: ArchonError,
) -> ArchonError {
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    let withdrawn = merge_risk::withdraw_unjudged(ctx, repo, url, stage.started_at).await;
    let note = match withdrawn {
        Ok(false) => return error,
        Ok(true) => "its auto-merge was turned off, as its risk could not be judged".to_owned(),
        Err(failed) => {
            tracing::error!(%url, %failed, "an unjudged auto-merge could not be turned off");
            format!(
                "its auto-merge, which could not be judged, could not be turned off either: {failed}"
            )
        }
    };
    tracing::warn!(%url, %error, %note, "the ship agent's pull request was not judged");
    match error {
        ArchonError::Invalid(why) => ArchonError::Invalid(format!("{why}. For {url}, {note}")),
        other => other,
    }
}

/// The repository and open pull request a ship agent's `stage` must have
/// left in `pr` mode; `None` for any other stage and in `local` mode.
async fn agent_pr(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
) -> Result<Option<(Repo, String)>, ArchonError> {
    let vars = recover::load_run_vars(&*ctx.store.lock().await, &run.id)?;
    match vars.get("ship.mode").map(String::as_str) {
        Some("pr") => {}
        Some("local") => return Ok(None),
        mode => {
            return Err(ArchonError::Protocol(format!(
                "invalid recorded ship mode: {mode:?}"
            )));
        }
    }
    let spec = frozen::thaw(ctx, &run.id, &run.pipeline).await?;
    let ships =
        |s: &archon_pipeline::spec::StageSpec| s.id == stage.stage_id && s.kind == StageKind::Ship;
    if !spec.file.stages.iter().any(ships) {
        return Ok(None);
    }
    let repo = {
        let store = ctx.store.lock().await;
        let Some(repo) = store.item(&run.item)?.repo else {
            return Err(ArchonError::Invalid("the item has no repository".into()));
        };
        store.repo(&crate::resolve::repo_ref(&repo))?
    };
    let gh = &ctx.config.github.binary;
    let url = remote::open_pr(gh, &repo, &run.branch).await?;
    Ok(Some((repo, url)))
}
