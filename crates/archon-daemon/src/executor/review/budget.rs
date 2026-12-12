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
    SelectionCheck, VerificationRole, claims_blocker, evaluate_role_rounds, is_docs_only,
};
use archon_queue::Store;

use super::{Base, confirm, coverage, rounds};
use crate::context::DaemonContext;
use crate::resolve::RepoEnv;
use crate::worktree::daemon_git::DaemonGit;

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
        observations.push((&child.agent, read_role_child(ctx, run, stage, child).await?));
    }
    let mut store = ctx.store.lock().await;
    let mut ledger = load(&store, &run.item)?;
    if record_observations(&store, &mut ledger, observations)? {
        save(&mut store, &run.item, &ledger)?;
    }
    Ok(ledger)
}

/// Records `observations` into `ledger` under the store lock, after voiding every verdict
/// the watchdog has since found ineligible. Returns true if the ledger changed.
fn record_observations(
    store: &Store,
    ledger: &mut ReviewBudgetLedger,
    observations: Vec<(&AetherAgentId, RoleReviewRecord)>,
) -> Result<bool, ArchonError> {
    let mut changed = void_ineligible(store, ledger)?;
    for (agent, mut record) in observations {
        assert_eq!(
            record.agent,
            agent.as_str(),
            "an observation is its agent's"
        );
        // A policy-voided review is no outage either: its role still needs an eligible
        // reviewer. Blocker evidence it gave stands.
        if !record.kind.carries_blocker()
            && let Some(reason) = crate::pump::ineligible_review(store, agent)?
        {
            record.head = None;
            record.base = None;
            record.kind = RoleRecordKind::Ineligible {
                reason,
                blocker: false,
            };
        }
        changed |= ledger.record_outcome(record);
    }
    Ok(changed)
}

/// Voids every recorded outcome but blocker evidence, from any attempt or round, whose
/// reviewer the watchdog has since found ineligible. Returns true if one was voided.
fn void_ineligible(store: &Store, ledger: &mut ReviewBudgetLedger) -> Result<bool, ArchonError> {
    let void: BTreeSet<&str> = ledger
        .records
        .iter()
        .filter(|r| matches!(r.kind, RoleRecordKind::Ineligible { .. }))
        .map(|r| r.agent.as_str())
        .collect();
    let owners: BTreeSet<&str> = ledger
        .records
        .iter()
        .map(|r| r.agent.as_str())
        .filter(|agent| !void.contains(agent))
        .collect();
    let mut voided = Vec::new();
    for owner in owners {
        let agent = AetherAgentId::parse(owner)
            .map_err(|e| ArchonError::Corrupt(format!("review ledger agent {owner:?}: {e}")))?;
        if let Some(reason) = crate::pump::ineligible_review(store, &agent)? {
            voided.push((owner.to_owned(), reason));
        }
    }
    let mut changed = false;
    for (owner, reason) in &voided {
        changed |= ledger.void_reviewer(owner, reason);
    }
    assert_eq!(
        changed,
        !voided.is_empty(),
        "every ineligible owner held an outcome that counted"
    );
    Ok(changed)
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
    let (eval, selection) =
        evaluate_at_head_with_selection(ctx, run, stage, &ledger, &head).await?;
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
    if let Some(reason) = role_capacity(&ledger, &eval, selection, &head, live.len()) {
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
    selection: SelectionCheck,
    head: &str,
    live: usize,
) -> Option<String> {
    assert!(!head.is_empty(), "role capacity targets a committed head");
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
        let recheck = eval.roles_needing_recheck.len();
        (recheck + missing_role_slots(eval, selection)).min(MAX_VERIFICATION_ROLES)
    };
    assert!(allowed <= MAX_VERIFICATION_ROLES, "bounded by role count");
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

/// Extra slots needed on a fix head when selection is still incomplete alongside open blockers.
fn missing_role_slots(eval: &RoleEvaluation, selection: SelectionCheck) -> usize {
    if eval.selection_error.is_none() {
        return 0;
    }
    let need_code = usize::from(
        selection.touches_code
            && !eval
                .role_states
                .contains_key(&VerificationRole::CodeReviewer)
            && !eval
                .roles_needing_recheck
                .contains(&VerificationRole::CodeReviewer),
    );
    let min_gap = archon_pipeline::review::roles::min_roles(selection.level)
        .saturating_sub(eval.role_states.len());
    need_code.max(min_gap)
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
    // Held to the cap before any outcome: a stopped over-cap reviewer is voided, no outage.
    crate::pump::mark_unclamped_over_cap(ctx, child).await?;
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
    let roles = super::role_read::WorkspaceRoles::new(run.workspace.clone());
    // Read whatever its eligibility: `record_observations` voids all but blocker evidence.
    let read = super::raw_review_outcome(ctx, child, task, Some(&roles));
    let outcome = match read.await {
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
    parse_role_verdict(ctx, run, stage, child, (&summary, structured.as_ref())).await
}

async fn parse_role_verdict(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    child: &Descendant,
    (summary, structured): (&str, Option<&serde_json::Value>),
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
    let workspace = &run.workspace;
    let found =
        match super::role_read::resolve(workspace, child.agent.as_str(), summary, structured)
            .await?
        {
            Ok(found) => found,
            // A result that claims a blocker yet reads unreadable is no outage: it stays owed.
            Err((role, why)) if claims_blocker(summary, structured) => {
                let reason = format!("its result claims a blocker but is unreadable: {why}");
                let kind = RoleRecordKind::Ineligible {
                    reason,
                    blocker: true,
                };
                return Ok(make_record(child, stage, role, None, None, kind));
            }
            Err((role, why)) => return Ok(infra(role, why)),
        };
    let (mut parsed, full_head, resolved_base) = (found.verdict, found.head, found.base);
    let frozen = super::carried::freeze(ctx, run, (&mut parsed, summary), &full_head).await?;
    if let Err(why) = frozen {
        // A blocked result its own summary contradicts once frozen is no outage: it stays owed.
        let reason = format!("its result drops a blocker its summary lists: {why}");
        let kind = RoleRecordKind::Ineligible { reason };
        return Ok(make_record(
            child,
            stage,
            Some(parsed.role),
            None,
            None,
            kind,
        ));
    }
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
    evaluate_at_head_with_selection(ctx, run, stage, ledger, head)
        .await
        .map(|(eval, _)| eval)
}

async fn evaluate_at_head_with_selection(
    ctx: &DaemonContext,
    run: &PipelineRun,
    stage: &StageRun,
    ledger: &ReviewBudgetLedger,
    head: &str,
) -> Result<(RoleEvaluation, SelectionCheck), ArchonError> {
    assert!(!head.is_empty());
    let (selection, forks) = selection_check(ctx, run, stage, head).await?;
    let workspace = run.workspace.clone();
    let head_owned = head.to_owned();
    let ledger_cloned = ledger.clone();
    let handed = super::carried::handed_to(&*ctx.store.lock().await, run)?;
    let eval = tokio::task::spawn_blocking(move || {
        let mut history = super::History::new(&workspace);
        let mut eval = evaluate_role_rounds(
            &ledger_cloned,
            &head_owned,
            selection,
            &forks,
            |ancestor, of| history.holds(ancestor, of).map_err(|e| e.to_string()),
            |from, to| diff_names(&workspace, from, to).map_err(|e| e.to_string()),
        )
        .map_err(ArchonError::Protocol)?;
        super::carried::hold_handed(
            &handed,
            &ledger_cloned,
            &head_owned,
            |ancestor, of| history.holds(ancestor, of).map_err(|e| e.to_string()),
            &mut eval,
        )
        .map_err(ArchonError::Protocol)?;
        Ok::<_, ArchonError>(eval)
    })
    .await
    .map_err(|e| ArchonError::io("evaluate role reviews", std::io::Error::other(e)))??;
    Ok((eval, selection))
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

pub(super) fn diff_names(
    workspace: &Path,
    from: &str,
    to: &str,
) -> Result<Vec<String>, ArchonError> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::autonomy::ReviewLevel;
    use archon_pipeline::review::roles::{RoleFinding, RoleOutcome, refusal_reason};

    const FORK: &str = "0000000000000000000000000000000000000000";
    const H1: &str = "1111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222";

    fn blocked_record(
        agent: &str,
        role: VerificationRole,
        vendor: &str,
        ids: &[&str],
    ) -> RoleReviewRecord {
        let findings = ids
            .iter()
            .map(|id| RoleFinding {
                id: (*id).to_owned(),
                role,
                blocking: true,
                summary: format!("issue {id}"),
                location: Some("src/lib.rs:1".into()),
                evidence: None,
                category: None,
            })
            .collect();
        RoleReviewRecord {
            agent: agent.into(),
            stage_run: "stg_1".into(),
            role: Some(role),
            model: format!("{vendor}/model"),
            vendor: vendor.into(),
            head: Some(H1.into()),
            base: Some(FORK.into()),
            kind: RoleRecordKind::Verdict {
                outcome: RoleOutcome::Blocked,
                findings,
                resolved_findings: Vec::new(),
                unresolved_findings: Vec::new(),
                scope_paths: vec!["src/lib.rs".into()],
            },
        }
    }

    /// A policy mark voids every acceptance it covers, recorded or just read, but blocker
    /// evidence stands: review 4 of #622 found a voided blocker let another role ship.
    #[test]
    fn a_policy_mark_voids_acceptances_it_covers_but_never_a_blocker() {
        let mut store = Store::open_in_memory().unwrap();
        let (persisted, observed) = (
            AetherAgentId::parse("agt_persisted").unwrap(),
            AetherAgentId::parse("agt_observed").unwrap(),
        );
        let mut ledger = ReviewBudgetLedger::default();
        let mut old = blocked_record(persisted.as_str(), VerificationRole::Qa, "a", &[]);
        old.kind = RoleRecordKind::Verdict {
            outcome: RoleOutcome::Accepted,
            findings: Vec::new(),
            resolved_findings: Vec::new(),
            unresolved_findings: Vec::new(),
            scope_paths: Vec::new(),
        };
        assert!(ledger.record_outcome(old));
        assert_eq!(ledger.reviewed_heads, [H1]);
        store
            .kv_set(&format!("link_over_cap_{persisted}"), "x_high:high")
            .unwrap();
        store
            .kv_set(&format!("link_cancelled_{observed}"), "1")
            .unwrap();
        let mut read = blocked_record(observed.as_str(), VerificationRole::Tester, "b", &["Y"]);
        read.head = Some(H2.into());
        assert!(record_observations(&store, &mut ledger, vec![(&observed, read.clone())]).unwrap());
        let kinds = |agent: &AetherAgentId| -> Vec<RoleRecordKind> {
            let own = ledger.records.iter().filter(|r| r.agent == agent.as_str());
            own.map(|r| r.kind.clone()).collect()
        };
        assert!(
            matches!(
                kinds(&persisted)[..],
                [RoleRecordKind::Ineligible { blocker: false, .. }]
            ),
            "a marked acceptance is void, and no outage: {ledger:?}"
        );
        assert_eq!(kinds(&observed), [read.kind.clone()], "the blocker stands");
        assert_eq!(ledger.reviewed_heads, [H2], "{ledger:?}");
        assert!(void_ineligible(&store, &mut ledger).unwrap());
        assert!(
            ledger.records.iter().any(|r| r.kind == read.kind),
            "voiding its reviewer keeps the blocker: {ledger:?}"
        );
        assert!(
            !void_ineligible(&store, &mut ledger).unwrap(),
            "voided once"
        );
        assert!(!ledger.has_any_infra() && ledger.validate().is_ok());
    }

    fn eval_on(
        ledger: &ReviewBudgetLedger,
        head: &str,
        level: ReviewLevel,
    ) -> (RoleEvaluation, SelectionCheck) {
        let check = SelectionCheck {
            level,
            touches_code: true,
            multiple_vendors_available: true,
        };
        let order = |c: &str| [FORK, H1, H2].iter().position(|h| *h == c);
        let ancestor =
            |a: &str, b: &str| Ok(matches!((order(a), order(b)), (Some(a), Some(b)) if a <= b));
        let eval = evaluate_role_rounds(ledger, head, check, &[FORK.into()], ancestor, |_, _| {
            Ok(vec!["src/lib.rs".into()])
        })
        .unwrap();
        (eval, check)
    }

    #[test]
    fn two_blocked_roles_admit_two_rereviews_on_fix_head_and_refuse_third() {
        for second_vendor in ["codex", "claude-code"] {
            let mut ledger = ReviewBudgetLedger::default();
            ledger.record_outcome(blocked_record(
                "agt_cr",
                VerificationRole::CodeReviewer,
                "claude-code",
                &["C1", "C2", "C3", "C4", "C5", "C6", "C7", "C8"],
            ));
            ledger.record_outcome(blocked_record(
                "agt_tester",
                VerificationRole::Tester,
                second_vendor,
                &["T1"],
            ));
            let (eval, check) = eval_on(&ledger, H2, ReviewLevel::Strict);
            assert_eq!(
                eval.roles_needing_recheck,
                BTreeSet::from([VerificationRole::CodeReviewer, VerificationRole::Tester])
            );
            let why = refusal_reason(&eval, &ledger);
            assert!(why.contains("code_reviewer, tester"), "{why}");
            assert_eq!(role_capacity(&ledger, &eval, check, H2, 0), None);
            assert_eq!(role_capacity(&ledger, &eval, check, H2, 1), None);
            let third = role_capacity(&ledger, &eval, check, H2, 2).expect("3rd must be refused");
            assert!(
                third.contains("already has its 2 role reviewer(s)"),
                "{second_vendor}: {third}"
            );
        }
    }

    #[test]
    fn unreadable_role_plus_blocked_role_admits_two_and_refuses_third() {
        for level in [ReviewLevel::Standard, ReviewLevel::Strict] {
            let mut ledger = ReviewBudgetLedger::default();
            ledger.record_outcome(RoleReviewRecord {
                agent: "agt_cr".into(),
                stage_run: "stg_1".into(),
                role: Some(VerificationRole::CodeReviewer),
                model: "claude-code/model".into(),
                vendor: "claude-code".into(),
                head: None,
                base: None,
                kind: RoleRecordKind::Infra {
                    reason: "include a findings array".into(),
                },
            });
            ledger.record_outcome(blocked_record(
                "agt_tester",
                VerificationRole::Tester,
                "codex",
                &["T1"],
            ));
            let (eval, check) = eval_on(&ledger, H2, level);
            assert!(eval.selection_error.is_some() && !eval.open_blockers.is_empty());
            assert_eq!(role_capacity(&ledger, &eval, check, H2, 0), None);
            assert_eq!(
                role_capacity(&ledger, &eval, check, H2, 1),
                None,
                "{level:?}: incomplete selection with open blockers must not cap at 1"
            );
            let third = role_capacity(&ledger, &eval, check, H2, 2).expect("3rd must be refused");
            assert!(
                third.contains("already has its 2 role reviewer(s)"),
                "{level:?}: {third}"
            );
        }
    }
}
