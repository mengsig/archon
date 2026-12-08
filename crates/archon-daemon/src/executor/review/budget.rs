//! Durable item review budget and role-based evaluation.
//!
//! Review accounting (reviewed heads, fix batches, reviewer spawns, and all
//! readable/infra outcomes) is stored in SQLite `kv` under
//! `review_budget:<item>`, so it is shared across stage retries,
//! respawned pipelines, replacement reviewers, and daemon restarts.

use std::collections::BTreeSet;
use std::path::Path;

use archon_core::aether_ids::AetherAgentId;
use archon_core::config::ReviewStrategy;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{PipelineRun, StageOutcome, StageRun, review_budget_key};
use archon_pipeline::review::roles::{
    MAX_VERIFICATION_ROLES, ReviewBudgetLedger, RoleEvaluation, RoleRecordKind, RoleReviewRecord,
    RoleVerdict, SelectionCheck, VerificationRole, evaluate_role_rounds, is_docs_only,
};
use archon_queue::Store;

use super::{Base, confirm, coverage, rounds};
use crate::context::DaemonContext;
use crate::resolve::RepoEnv;
use crate::worktree::{self, daemon_git::DaemonGit};

/// Load the persistent review budget ledger for the item.
pub(in crate::executor) fn load(
    store: &Store,
    item: &QueueItemId,
) -> Result<ReviewBudgetLedger, ArchonError> {
    let key = review_budget_key(item);
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(ReviewBudgetLedger::default());
    };
    let ledger: ReviewBudgetLedger =
        serde_json::from_str(&raw).map_err(|e| ArchonError::Corrupt(format!("kv {key}: {e}")))?;
    ledger
        .validate()
        .map_err(|why| ArchonError::Corrupt(format!("kv {key}: {why}")))?;
    Ok(ledger)
}

/// Persist the durable review budget ledger for the item.
pub(in crate::executor) fn save(
    store: &mut Store,
    item: &QueueItemId,
    ledger: &ReviewBudgetLedger,
) -> Result<(), ArchonError> {
    let key = review_budget_key(item);
    let raw = serde_json::to_string(ledger)?;
    store.kv_set(&key, &raw)
}

/// Effective review strategy for a stage run. Spawns created before this feature
/// lack `review_strategy` and default to [`ReviewStrategy::Legacy`].
pub(in crate::executor) fn stage_strategy(
    store: &Store,
    stage: &StageRun,
) -> Result<ReviewStrategy, ArchonError> {
    if let Some(spawn) = crate::executor::issuing_spawn(store, &stage.id)? {
        return Ok(spawn.effective_review_strategy());
    }
    Ok(ReviewStrategy::Legacy)
}

/// Sync all reviewer children of `stage` into the durable item
/// review budget ledger, recording readable verdicts and infrastructure outcomes.
pub(super) async fn sync_role_ledger(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    beneath: &[Descendant],
) -> Result<ReviewBudgetLedger, ArchonError> {
    sync_role_ledger_except(ctx, run, stage, beneath, None).await
}

async fn sync_role_ledger_except(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    beneath: &[Descendant],
    skip: Option<&AetherAgentId>,
) -> Result<ReviewBudgetLedger, ArchonError> {
    assert_eq!(stage.run, run.id);
    let lead = super::lead_of(stage)?;
    let earlier = rounds::load_from(&*ctx.store.lock().await, &stage.id)?
        .earlier
        .unwrap_or_default();
    let mut observations = Vec::new();
    for child in confirm::reviewers(lead, beneath)
        .filter(|c| !earlier.iter().any(|id| id == c.agent.as_str()))
        .filter(|c| skip.is_none_or(|id| c.agent != *id))
        .filter(|c| c.state != DescendantState::Live)
    {
        observations.push(read_role_child(ctx, run, stage, child).await?);
    }
    let mut store = ctx.store.lock().await;
    let mut ledger = load(&store, &run.item)?;
    let mut changed = false;
    for record in observations {
        changed |= ledger.record_outcome(record);
    }
    if changed {
        save(&mut store, &run.item, &ledger)?;
    }
    Ok(ledger)
}

/// Enforce persistent review budget and role re-check rules when a lead spawns a reviewer.
pub(super) async fn role_reviewer_slot(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    lead: &AetherAgentId,
    agent: &AetherAgentId,
    beneath: &[Descendant],
) -> Result<Option<String>, ArchonError> {
    assert_eq!(stage.run, run.id);
    assert_ne!(lead, agent);
    let ledger = sync_role_ledger_except(ctx, run, stage, beneath, Some(agent)).await?;
    let head = crate::executor::restatement::corrections::head_of(&run.workspace).await?;
    let mut live: BTreeSet<_> = confirm::reviewers(lead, beneath)
        .take_while(|c| c.agent != *agent)
        .filter(|c| c.state == DescendantState::Live)
        .map(|c| c.agent.to_string())
        .collect();
    if !ledger.can_review_head(&head) {
        return Ok(Some(
            "Persistent review budget exhausted. Submit the ship record.".into(),
        ));
    }
    let eval = evaluate_at_head(ctx, run, stage, &ledger, &head).await?;
    let mut store = ctx.store.lock().await;
    let mut ledger = load(&store, &run.item)?;
    if !ledger.can_review_head(&head) {
        return Ok(Some("Persistent review budget exhausted. Submit the ship record with the remaining blocker IDs.".into()));
    }
    if ledger.reservations.contains_key(agent.as_str()) {
        return Ok(None);
    }
    for (reserved, (issued_stage, issued_head)) in &ledger.reservations {
        if issued_stage == stage.id.as_str() && issued_head == &head {
            live.insert(reserved.clone());
        }
    }
    if let Some(reason) = role_capacity(&ledger, &eval, &head, live.len()) {
        return Ok(Some(reason));
    }
    if !ledger
        .spawned_reviewers
        .iter()
        .any(|id| id == agent.as_str())
        && ledger.spawns_exhausted()
    {
        return Ok(Some(
            "Persistent reviewer spawn budget exhausted. Submit the ship record.".into(),
        ));
    }
    ledger.record_spawn(agent.as_str());
    ledger
        .reservations
        .insert(agent.to_string(), (stage.id.to_string(), head));
    save(&mut store, &run.item, &ledger)?;
    Ok(None)
}

fn role_capacity(
    ledger: &ReviewBudgetLedger,
    eval: &RoleEvaluation,
    head: &str,
    live: usize,
) -> Option<String> {
    let readable_here = ledger
        .records
        .iter()
        .filter(|r| {
            r.head
                .as_deref()
                .is_some_and(|h| rounds::same_commit(h, head))
                && matches!(r.kind, RoleRecordKind::Verdict { .. })
        })
        .count();
    let is_initial = ledger.reviewed_heads.is_empty()
        || (ledger.reviewed_heads.len() == 1
            && rounds::same_commit(&ledger.reviewed_heads[0], head))
        || (eval.selection_error.is_some() && eval.open_blockers.is_empty());
    let allowed = if is_initial {
        MAX_VERIFICATION_ROLES
    } else {
        eval.roles_needing_recheck.len()
    };
    if allowed == 0 {
        return Some(
            "No blocking or invalidated role needs a re-check on this head. Submit the ship record."
                .into(),
        );
    }
    let completed = if is_initial { readable_here } else { 0 };
    if live >= allowed.saturating_sub(completed) {
        return Some(format!(
            "This head already has its {allowed} role reviewer(s). Wait for them or submit the ship record."
        ));
    }
    None
}

fn make_record(
    child: &Descendant,
    stage: &StageRun,
    role: Option<VerificationRole>,
    head: Option<String>,
    base: Option<String>,
    kind: RoleRecordKind,
) -> RoleReviewRecord {
    RoleReviewRecord {
        agent: child.agent.to_string(),
        stage_run: stage.id.to_string(),
        role,
        model: child.model.to_string(),
        vendor: child.model.provider.clone(),
        head,
        base,
        kind,
    }
}

fn outcome_infra_reason(outcome: StageOutcome) -> String {
    match outcome {
        StageOutcome::Failed { error, .. } => error,
        StageOutcome::Cancelled { reason: Some(r) } => format!("cancelled: {r}"),
        StageOutcome::Cancelled { reason: None } => "reviewer cancelled".into(),
        StageOutcome::TimedOut => "reviewer timed out".into(),
        StageOutcome::Completed { .. } => "reviewer stopped without a readable verdict".into(),
    }
}

async fn resolve_opt_commit(workspace: &Path, raw: &str) -> Result<Option<String>, ArchonError> {
    let ws = workspace.to_path_buf();
    let sha = raw.to_owned();
    tokio::task::spawn_blocking(move || worktree::commit_id(&ws, &sha))
        .await
        .map_err(|e| ArchonError::io("resolve role review commit", std::io::Error::other(e)))?
}

async fn read_role_child(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    child: &Descendant,
) -> Result<RoleReviewRecord, ArchonError> {
    let infra = |role, reason| {
        make_record(
            child,
            stage,
            role,
            None,
            None,
            RoleRecordKind::Infra { reason },
        )
    };
    let Some(task) = &child.task else {
        return Ok(infra(None, "reviewer has no task".into()));
    };
    if child.state != DescendantState::Completed {
        let reason = match ctx.backend.task_outcome(task).await {
            Ok(Some(out)) => outcome_infra_reason(out),
            Ok(None) => "reviewer stopped before returning a verdict".into(),
            Err(error) => return Err(error),
        };
        return Ok(infra(None, reason));
    }
    let outcome = match ctx
        .backend
        .review_outcome(&child.agent, task, RoleVerdict::readable_head)
        .await
    {
        Ok(Some(outcome)) => outcome,
        Ok(None) => {
            return Err(ArchonError::Unavailable(format!(
                "reviewer {} is still settling",
                child.agent
            )));
        }
        Err(error)
            if error.is_store()
                || matches!(
                    error,
                    ArchonError::Unavailable(_) | ArchonError::Io { .. } | ArchonError::Corrupt(_)
                ) =>
        {
            return Err(error);
        }
        Err(error) => return Ok(infra(None, error.to_string())),
    };
    let StageOutcome::Completed {
        summary,
        structured,
    } = outcome
    else {
        return Ok(infra(None, outcome_infra_reason(outcome)));
    };
    parse_role_verdict(run, stage, child, &summary, structured.as_ref()).await
}

async fn resolve_base(
    workspace: &Path,
    raw: Option<&str>,
    head: &str,
) -> Result<Result<Option<String>, String>, ArchonError> {
    let Some(raw) = raw else {
        return Ok(Ok(None));
    };
    let base = resolve_opt_commit(workspace, raw).await?;
    if let Some(base) = base
        && base != head
        && super::History::new(workspace).holds(&base, head)?
    {
        return Ok(Ok(Some(base)));
    }
    Ok(Err(format!(
        "review base {raw} is not an ancestor of {head}"
    )))
}

async fn parse_role_verdict(
    run: &PipelineRun,
    stage: &StageRun,
    child: &Descendant,
    summary: &str,
    structured: Option<&serde_json::Value>,
) -> Result<RoleReviewRecord, ArchonError> {
    let infra = |role, reason| {
        make_record(
            child,
            stage,
            role,
            None,
            None,
            RoleRecordKind::Infra { reason },
        )
    };
    let parsed = match RoleVerdict::parse(child.agent.as_str(), summary, structured) {
        Ok(verdict) => verdict,
        Err(why) => return Ok(infra(VerificationRole::from_structured(structured), why)),
    };
    if let Some(why) = parsed.coverage_error {
        return Ok(infra(Some(parsed.role), why));
    }
    let Some(full_head) = resolve_opt_commit(&run.workspace, &parsed.head).await? else {
        return Ok(infra(
            Some(parsed.role),
            format!("reviewed commit {} does not resolve", parsed.head),
        ));
    };
    let resolved_base =
        match resolve_base(&run.workspace, parsed.base.as_deref(), &full_head).await? {
            Ok(base) => base,
            Err(why) => return Ok(infra(Some(parsed.role), why)),
        };
    Ok(make_record(
        child,
        stage,
        Some(parsed.role),
        Some(full_head),
        resolved_base,
        RoleRecordKind::Verdict {
            outcome: parsed.outcome,
            findings: parsed.findings,
            resolved_findings: parsed.resolved_findings,
            unresolved_findings: parsed.unresolved_findings,
            scope_paths: parsed.scope_paths,
        },
    ))
}

/// Evaluate role-based review state at `head` using git ancestry and diff paths.
pub(super) async fn evaluate_at_head(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    ledger: &ReviewBudgetLedger,
    head: &str,
) -> Result<RoleEvaluation, ArchonError> {
    assert!(!head.is_empty());
    let (selection, forks) = selection_check(ctx, run, stage, head).await?;
    let workspace = run.workspace.clone();
    let head_owned = head.to_owned();
    let ledger_cloned = ledger.clone();
    tokio::task::spawn_blocking(move || {
        let mut history = super::History::new(&workspace);
        evaluate_role_rounds(
            &ledger_cloned,
            &head_owned,
            selection,
            &forks,
            |ancestor, of| history.holds(ancestor, of).map_err(|e| e.to_string()),
            |from, to| diff_names(&workspace, from, to).map_err(|e| e.to_string()),
        )
        .map_err(ArchonError::Protocol)
    })
    .await
    .map_err(|e| ArchonError::io("evaluate role reviews", std::io::Error::other(e)))?
}

async fn selection_check(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    head: &str,
) -> Result<(SelectionCheck, Vec<String>), ArchonError> {
    let (level, repo, catalog, governed, allowed) = {
        let store = ctx.store.lock().await;
        let item = store.item(&run.item)?;
        let repo = item
            .repo
            .as_ref()
            .map(|id| store.repo(&crate::resolve::repo_ref(id)))
            .transpose()?;
        let catalog = store.model_catalog();
        let governed = crate::executor::spawn::item_budget(
            ctx,
            &store,
            &item,
            ctx.config.limits.count_estimated_cost,
        )?
        .is_some();
        let allowed = crate::executor::issuing_spawn(&store, &stage.id)?
            .and_then(|s| s.request.delegation_policy)
            .map(|p| p.exempt_models)
            .filter(|models| !models.is_empty());
        (item.autonomy.review, repo, catalog, governed, allowed)
    };
    let level = ctx
        .runs
        .lock()
        .await
        .drivers
        .get(&run.id)
        .and_then(|driver| driver.spec().file.pipeline.review.as_ref())
        .filter(|review| review.stage == stage.stage_id)
        .map_or(level, |review| review.level);
    let (touches_code, forks) = change_scope(ctx, run, head).await?;
    let multiple_vendors_available = match allowed {
        Some(models) => {
            models
                .iter()
                .map(|model| &model.provider)
                .collect::<BTreeSet<_>>()
                .len()
                >= 2
        }
        None => multiple_vendors(ctx, stage, repo.as_ref(), &catalog, governed)?,
    };
    Ok((
        SelectionCheck {
            level,
            touches_code,
            multiple_vendors_available,
        },
        forks,
    ))
}

async fn change_scope(
    ctx: &DaemonContext,
    run: &PipelineRun,
    head: &str,
) -> Result<(bool, Vec<String>), ArchonError> {
    if !run.workspace.join(".git").exists() {
        return Ok((true, Vec::new()));
    }
    let resolved = super::base_of(ctx, run).await?;
    let workspace = run.workspace.clone();
    let head = head.to_owned();
    tokio::task::spawn_blocking(move || {
        let starts = Base {
            branch: &resolved.branch,
            onto_head: resolved.onto_head.as_deref(),
            merged_from: resolved.merged_from.as_deref(),
        };
        let forks = coverage::fork_points(&workspace, starts, &head)?;
        let Some(fork) = forks.first() else {
            return Ok((true, Vec::new()));
        };
        let files = diff_names(&workspace, fork, &head)?;
        Ok((!is_docs_only(&files), forks))
    })
    .await
    .map_err(|e| {
        ArchonError::io(
            "check changed files for review role selection",
            std::io::Error::other(e),
        )
    })?
}

fn multiple_vendors(
    ctx: &DaemonContext,
    stage: &StageRun,
    repo: Option<&archon_core::repo::Repo>,
    catalog: &archon_core::model_tier::ModelCatalog,
    governed: bool,
) -> Result<bool, ArchonError> {
    let env = RepoEnv::new(repo.cloned())?;
    let policy = env.policy_in(&ctx.config, &catalog.aliases());
    let models = archon_pipeline::contract::roles_reviewer_models(
        None,
        &stage.choice.model,
        &policy,
        (&ctx.config.review, catalog),
        governed,
    );
    let vendors: BTreeSet<&str> = models.iter().map(|m| m.provider.as_str()).collect();
    Ok(vendors.len() >= 2)
}

fn diff_names(workspace: &Path, from: &str, to: &str) -> Result<Vec<String>, ArchonError> {
    let range = format!("{from}..{to}");
    let out = DaemonGit::sealed_in(workspace)
        .args(["diff", "--name-only", &range, "--"])
        .text()?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Format open blockers as `id: description` entries for draft PR delivery.
pub(super) fn blocker_lines(eval: &RoleEvaluation) -> Vec<String> {
    eval.open_blockers
        .values()
        .map(|f| format!("{}: {}", f.id, f.display_line()))
        .collect()
}

/// Format non-blocking recommendations for the PR body.
pub(super) fn recommendation_lines(eval: &RoleEvaluation) -> Vec<String> {
    eval.recommendations
        .iter()
        .map(|f| format!("{}: {}", f.id, f.display_line()))
        .collect()
}

/// Mark draft delivered in the durable ledger so no automatic re-entry runs.
pub(in crate::executor) fn mark_draft_delivered(
    store: &mut Store,
    item: &QueueItemId,
) -> Result<(), ArchonError> {
    let mut ledger = load(store, item)?;
    ledger.mark_draft_delivered();
    save(store, item, &ledger)
}
