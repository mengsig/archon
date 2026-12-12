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
    SelectionCheck, VerificationRole, evaluate_role_rounds, is_docs_only,
};
use archon_queue::Store;

use super::{Base, confirm, coverage, rounds};
use crate::context::DaemonContext;
use crate::resolve::RepoEnv;
use crate::worktree;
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
    let (eval, selection) =
        evaluate_at_head_with_selection(ctx, run, stage, &ledger, &head).await?;
    let mut store = ctx.store.lock().await;
    let mut ledger = load(&store, &run.item)?;
    if !ledger.can_review_head(&head) {
        return Ok(Some("Persistent review budget exhausted. Submit the ship record with the remaining blocker IDs.".into()));
    }
    if let Some((issued_stage, issued_head)) = ledger.reservations.get(agent.as_str()) {
        let assigned_here = issued_stage == stage.id.as_str() && issued_head == &head;
        return Ok((!assigned_here).then(|| "Reviewer assigned to another stage or head.".into()));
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
    let first_head = ledger.reviewed_heads.is_empty()
        || (ledger.reviewed_heads.len() == 1
            && rounds::same_commit(&ledger.reviewed_heads[0], head));
    let is_initial =
        first_head || (eval.selection_error.is_some() && eval.open_blockers.is_empty());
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
    let completed = if first_head {
        ledger
            .records
            .iter()
            .filter(|record| {
                !matches!(record.kind, RoleRecordKind::Infra { .. })
                    && record
                        .head
                        .as_deref()
                        .is_some_and(|reviewed| rounds::same_commit(head, reviewed))
            })
            .count()
    } else if is_initial {
        eval.whole_reviews_at_head
    } else {
        0
    };
    // An unmet gate can use a free slot when nobody is left to wait for.
    if live == 0 && !eval.passed && completed < allowed {
        return None;
    }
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
    let settled = eval
        .role_states
        .keys()
        .filter(|role| !eval.roles_needing_recheck.contains(role))
        .count();
    let min_gap = archon_pipeline::review::roles::min_roles(selection.level)
        .saturating_sub(settled + eval.roles_needing_recheck.len());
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
    assert_eq!(stage.aether_agent.as_ref(), Some(&child.parent));
    assert_ne!(child.state, DescendantState::Live);
    let infra = |reason| {
        let kind = RoleRecordKind::Infra { reason };
        make_record(child, stage, None, None, None, kind)
    };
    let Some(task) = &child.task else {
        return Ok(infra("reviewer has no task".into()));
    };
    if child.state != DescendantState::Completed {
        let reason = match ctx.backend.task_outcome(task).await {
            Ok(Some(out)) => outcome_infra_reason(out),
            Ok(None) => "reviewer stopped before returning a verdict".into(),
            Err(error) => return Err(error),
        };
        return Ok(infra(reason));
    }
    let refusal = crate::pump::review_policy_refusal(ctx, child).await?;
    let roles = super::role_read::WorkspaceRoles::new(run.workspace.clone());
    let read = ctx.backend.review_outcome(&child.agent, task, Some(&roles));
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
        Err(error) => return Ok(infra(error.to_string())),
    };
    let StageOutcome::Completed {
        summary,
        structured,
    } = outcome
    else {
        return Ok(infra(outcome_infra_reason(outcome)));
    };
    let mut record =
        parse_role_verdict(ctx, run, stage, child, (&summary, structured.as_ref())).await?;
    if let (
        Some(reason),
        RoleRecordKind::Verdict {
            outcome,
            scope_paths,
            ..
        },
    ) = (refusal, &record.kind)
        && outcome.is_accepted()
    {
        assert!(record.role.is_some() && record.head.is_some());
        record.kind = RoleRecordKind::PolicyRefused {
            reason,
            scope_paths: scope_paths.clone(),
        };
    }
    Ok(record)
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
            Err((role, why)) => return Ok(infra(role, why)),
        };
    let (mut parsed, full_head, resolved_base) = (found.verdict, found.head, found.base);
    super::carried::freeze(ctx, run, &mut parsed, &full_head).await?;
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
        // A resolving commit this repository no longer has is in no reviewed head.
        let holds = |ancestor: &str, of: &str| match worktree::commit_id(&workspace, ancestor) {
            Ok(Some(commit)) => history.holds(&commit, of).map_err(|e| e.to_string()),
            Ok(None) => Ok(false),
            Err(e) => Err(e.to_string()),
        };
        super::carried::hold_handed(
            (&handed.0, &handed.1),
            &ledger_cloned,
            &head_owned,
            holds,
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
    const H3: &str = "3333333333333333333333333333333333333333";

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
        let order = |c: &str| [FORK, H1, H2, H3].iter().position(|h| *h == c);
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

    fn accepted_record(
        agent: &str,
        role: VerificationRole,
        base: &str,
        ids: &[&str],
    ) -> RoleReviewRecord {
        let mut record = blocked_record(agent, role, "codex", &[]);
        record.head = Some(H2.into());
        record.base = Some(base.into());
        record.kind = RoleRecordKind::Verdict {
            outcome: RoleOutcome::Accepted,
            findings: Vec::new(),
            resolved_findings: ids.iter().map(|id| (*id).to_owned()).collect(),
            unresolved_findings: Vec::new(),
            scope_paths: vec!["src/lib.rs".into()],
        };
        record
    }

    #[test]
    fn strict_capacity_counts_an_unanchored_blocking_role_once() {
        let mut ledger = ReviewBudgetLedger::default();
        ledger.record_outcome(blocked_record(
            "agt_tester",
            VerificationRole::Tester,
            "codex",
            &["T1"],
        ));
        let mut delta = blocked_record(
            "agt_cr",
            VerificationRole::CodeReviewer,
            "claude-code",
            &["C1"],
        );
        delta.head = Some(H2.into());
        delta.base = Some(H1.into());
        ledger.record_outcome(delta);
        let (eval, check) = eval_on(&ledger, H3, ReviewLevel::Strict);
        assert_eq!(
            eval.roles_needing_recheck,
            BTreeSet::from([VerificationRole::CodeReviewer, VerificationRole::Tester])
        );
        assert_eq!(eval.role_states.len(), 1, "{eval:?}");
        assert_eq!(role_capacity(&ledger, &eval, check, H3, 1), None);
        assert!(role_capacity(&ledger, &eval, check, H3, 2).is_some());
    }

    #[test]
    fn a_passed_initial_head_counts_completed_delta_reads() {
        let mut ledger = ReviewBudgetLedger::default();
        ledger.record_outcome(accepted_record(
            "agt_whole",
            VerificationRole::CodeReviewer,
            FORK,
            &[],
        ));
        for agent in ["agt_delta_a", "agt_delta_b"] {
            ledger.record_outcome(accepted_record(
                agent,
                VerificationRole::CodeReviewer,
                H1,
                &[],
            ));
        }
        let (eval, check) = eval_on(&ledger, H2, ReviewLevel::Standard);
        assert!(eval.passed, "{eval:?}");
        assert_eq!(eval.whole_reviews_at_head, 1);
        let refusal = role_capacity(&ledger, &eval, check, H2, 0);
        assert!(refusal.is_some_and(|why| why.contains("its 3 role reviewer(s)")));
    }

    #[test]
    fn settled_deltas_leave_slots_for_the_whole_reads_selection_needs() {
        let mut ledger = ReviewBudgetLedger::default();
        let mut unreadable =
            blocked_record("agt_cr1", VerificationRole::CodeReviewer, "codex", &[]);
        unreadable.kind = RoleRecordKind::Infra {
            reason: "unreadable".into(),
        };
        ledger.record_outcome(unreadable);
        ledger.record_outcome(blocked_record(
            "agt_t1",
            VerificationRole::Tester,
            "codex",
            &["T1"],
        ));
        ledger.record_outcome(blocked_record(
            "agt_q1",
            VerificationRole::Qa,
            "claude-code",
            &["Q1"],
        ));
        ledger.record_outcome(accepted_record(
            "agt_t2",
            VerificationRole::Tester,
            H1,
            &["T1"],
        ));
        ledger.record_outcome(accepted_record("agt_q2", VerificationRole::Qa, H1, &["Q1"]));
        let whole_code = accepted_record("agt_cr2", VerificationRole::CodeReviewer, FORK, &[]);
        ledger.record_outcome(whole_code);
        let (eval, check) = eval_on(&ledger, H2, ReviewLevel::Strict);
        assert!(eval.open_blockers.is_empty(), "{eval:?}");
        assert!(eval.selection_error.is_some(), "{eval:?}");
        assert_eq!(
            eval.whole_roles_at_head,
            BTreeSet::from([VerificationRole::CodeReviewer])
        );
        assert_eq!(role_capacity(&ledger, &eval, check, H2, 0), None);
        assert_eq!(role_capacity(&ledger, &eval, check, H2, 1), None);
        let third = role_capacity(&ledger, &eval, check, H2, 2).expect("3rd must be refused");
        assert!(
            third.contains("already has its 3 role reviewer(s)"),
            "{third}"
        );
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
