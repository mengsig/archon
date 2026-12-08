//! The roles strategy's gate over the adaptive review: which roles read the
//! head, which must re-check a fix, and the item's persistent review budget.

use std::collections::BTreeMap;
use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::ports::Descendant;
use archon_core::run::{PipelineRun, StageRun};
use archon_pipeline::review::CapFindings;
use archon_pipeline::review::roles::{self, Assessment, MAX_ROLES, Role, RoleRead, Selection};
use archon_pipeline::{Refusal, Remedy};

use super::{Read, adaptive_state::Decision, budget, rounds};
use crate::context::DaemonContext;
use crate::worktree::daemon_git::DaemonGit;

/// Whether the stage's lead was issued the roles contract.
pub(super) async fn issued(ctx: &DaemonContext, stage: &StageRun) -> Result<bool, ArchonError> {
    let store = ctx.store.lock().await;
    let spawn = crate::executor::issuing_spawn(&store, &stage.id)?;
    Ok(spawn.is_some_and(|spawn| spawn.role_reviews))
}

/// Hold the role `reads` to the review's selection rules at `head`, from
/// Archon's own records: reviewer models, the branch diff and the run's base.
pub(super) async fn assess(
    ctx: &DaemonContext,
    (run, stage): (&PipelineRun, &StageRun),
    beneath: &[Descendant],
    reads: &[Read],
    (head, minimum): (&str, u32),
) -> Result<Assessment, ArchonError> {
    assert!(!head.is_empty(), "a head is assessed");
    assert!(
        minimum as usize <= MAX_ROLES,
        "at most three roles are owed"
    );
    let (vendors, offered, base) = {
        let store = ctx.store.lock().await;
        let tally = rounds::load_from(&store, &stage.id)?;
        let mut vendors: BTreeMap<String, String> = tally
            .reports
            .iter()
            .map(|r| (r.agent.clone(), provider(&r.model).to_owned()))
            .collect();
        vendors.extend(
            beneath
                .iter()
                .map(|c| (c.agent.to_string(), c.model.provider.clone())),
        );
        let issued = crate::executor::issuing_spawn(&store, &stage.id)?;
        let named = issued
            .and_then(|spawn| spawn.issued_reviewers)
            .unwrap_or_default();
        let offered: std::collections::BTreeSet<_> = named
            .iter()
            .map(|choice| choice.model.provider.clone())
            .collect();
        let vars = crate::executor::recover::load_run_vars(&store, &run.id)?;
        (vendors, offered.len(), vars.get("base_commit").cloned())
    };
    let workspace = run.workspace.clone();
    let reads = reads.to_vec();
    let head = head.to_owned();
    tokio::task::spawn_blocking(move || {
        let changes = Changes::read(&workspace, &head, &reads, base.as_deref())?;
        let role_reads = role_reads(&reads, &vendors);
        let selection = Selection {
            minimum,
            strict: minimum >= 2,
            code: changes.code,
            vendors: offered,
        };
        let since = |at: &str| changes.since.get(at).cloned().unwrap_or_default();
        Ok(roles::assess(&role_reads, &head, selection, since))
    })
    .await
    .map_err(|e| ArchonError::io("assess the review roles", std::io::Error::other(e)))?
}

fn provider(model: &str) -> &str {
    model
        .split_once('/')
        .map_or(model, |(provider, _)| provider)
}

fn role_reads<'a>(reads: &'a [Read], vendors: &'a BTreeMap<String, String>) -> Vec<RoleRead<'a>> {
    let readable = reads
        .iter()
        .filter(|(_, verdict)| verdict.coverage_error.is_none());
    readable
        .filter_map(|(agent, verdict)| {
            let role = Role::parse(verdict.role.as_deref()?)?;
            Some(RoleRead {
                agent,
                vendor: vendors.get(agent).map_or("", String::as_str),
                role,
                head: &verdict.head,
                pass: verdict.pass,
                scope: &verdict.scope,
            })
        })
        .collect()
}

/// What the branch changed: since each head a role read, and whether the
/// whole change touches more than docs.
struct Changes {
    since: BTreeMap<String, Vec<String>>,
    code: bool,
}

impl Changes {
    fn read(
        workspace: &Path,
        head: &str,
        reads: &[Read],
        base: Option<&str>,
    ) -> Result<Self, ArchonError> {
        assert!(workspace.is_absolute(), "a run's workspace is absolute");
        let mut since = BTreeMap::new();
        for (_, verdict) in reads {
            if !rounds::same_commit(&verdict.head, head) && !since.contains_key(&verdict.head) {
                since.insert(
                    verdict.head.clone(),
                    changed(workspace, &verdict.head, head)?,
                );
            }
        }
        // Without a known base the change is taken to touch code: the stricter rule.
        let code = match base {
            Some(base) => {
                roles::touches_code(changed(workspace, base, head)?.iter().map(String::as_str))
            }
            None => true,
        };
        Ok(Self { since, code })
    }
}

fn changed(workspace: &Path, from: &str, to: &str) -> Result<Vec<String>, ArchonError> {
    assert!(!from.is_empty() && !to.is_empty(), "a diff has two ends");
    let names = DaemonGit::sealed_in(workspace)
        .args(["diff", "--name-only", "--no-renames", from, to, "--"])
        .text()?;
    Ok(names
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Whether one more reviewer may read `head` under the roles strategy; `Some`
/// says why not. Counts it against the item's budget when it may.
pub(super) async fn slot(
    ctx: &DaemonContext,
    (run, stage): (&PipelineRun, &StageRun),
    (agent, beneath): (&str, &[Descendant]),
    (reads, head, state): (&[Read], &str, &Decision),
    (live, minimum): (usize, u32),
) -> Result<Option<String>, ArchonError> {
    assert!(
        !head.is_empty() && !agent.is_empty(),
        "a reviewer of a known head"
    );
    let mut budget = budget::load(&*ctx.store.lock().await, &run.item)?;
    let known = budget.spawns.contains(agent);
    budget.heads.extend(state.reviewed.iter().cloned());
    let new_head = !budget.heads.iter().any(|h| rounds::same_commit(h, head));
    if !known && (budget.spawns.len() >= budget::SPAWN_CAP || budget.heads_spent() && new_head) {
        let why = budget.why_spent();
        return Ok(Some(format!(
            "{why}. Submit the ship record; Archon delivers a draft listing the open findings."
        )));
    }
    let here = reads
        .iter()
        .filter(|(_, r)| rounds::same_commit(head, &r.head))
        .count();
    let limit = if state.heads == 0 || state.heads == 1 && here > 0 {
        MAX_ROLES
    } else {
        let owed = assess(ctx, (run, stage), beneath, reads, (head, minimum)).await?;
        (owed.owed.len() + owed.gaps.len()).clamp(1, MAX_ROLES)
    };
    assert!(
        (1..=MAX_ROLES).contains(&limit),
        "one to three role reviewers a head"
    );
    if !known && here + live >= limit {
        return Ok(Some(format!(
            "This head already has its {limit} role reviewer(s): only roles that blocked, or whose scope the fix touched, re-check. Wait for them or submit the ship record."
        )));
    }
    if !known {
        let reviewed = state.reviewed.iter().cloned();
        budget::record(
            &mut *ctx.store.lock().await,
            &run.item,
            reviewed,
            Some(agent),
        )?;
    }
    Ok(None)
}

/// Under roles, charge the heads `reviewed` to the item's budget and return it;
/// `None` for a lead on the legacy gate.
pub(super) async fn charge(
    ctx: &DaemonContext,
    (run, stage): (&PipelineRun, &StageRun),
    reviewed: &std::collections::BTreeSet<String>,
) -> Result<Option<budget::Budget>, ArchonError> {
    assert_eq!(stage.run, run.id, "a stage of the run");
    if !issued(ctx, stage).await? {
        return Ok(None);
    }
    let mut store = ctx.store.lock().await;
    let budget = budget::record(&mut store, &run.item, reviewed.iter().cloned(), None)?;
    assert!(
        reviewed.is_subset(&budget.heads),
        "every reviewed head is charged"
    );
    Ok(Some(budget))
}

/// Hold a delivery to the roles `assessment`: before the budget is spent an
/// unmet one refuses the pass; once `capped`, what is unmet joins the draft's blockers.
pub(super) fn hold(
    assessment: &Assessment,
    capped: Option<&budget::Budget>,
    found: &mut Result<impl Sized, Refusal>,
    cap: &mut CapFindings,
) {
    let unmet = assessment.lines();
    if let Some(budget) = capped {
        for line in &unmet {
            push_new(&mut cap.blockers, format!("role-review: {line}"));
        }
        if found.is_err() && cap.blockers.is_empty() && budget.spent() {
            push_new(
                &mut cap.blockers,
                format!(
                    "review-budget: {} before the head passed",
                    budget.why_spent()
                ),
            );
        }
        assert!(
            unmet.is_empty() || !cap.blockers.is_empty(),
            "a capped gap is listed"
        );
        return;
    }
    if found.is_ok() && !unmet.is_empty() {
        let why = format!("The roles review is incomplete: {}.", unmet.join("; "));
        *found = Err(Refusal::new(why, Remedy::FinalReview));
    }
    assert!(
        unmet.is_empty() || found.is_err(),
        "an unmet review never passes uncapped"
    );
}

fn push_new(list: &mut Vec<String>, entry: String) {
    if !list.contains(&entry) {
        list.push(entry);
    }
}

/// The draft's opening line under roles.
pub(super) fn draft_note(budget: &budget::Budget) -> String {
    match budget.spent() {
        true => budget.why_spent(),
        false => format!("{} reviewed heads", budget.heads.len()),
    }
}

#[cfg(test)]
mod tests;
