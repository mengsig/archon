//! A reviewer child of a lead whose item names no `<stage>.review` plan is
//! held to the reviewer models the lead's contract named, as its stored
//! delegation policy records them (`exempt_models`), so a lead cannot pass
//! off a clone of its own model as a reviewer. A lead sent no permitted
//! worker (`workers` empty) may delegate only its exempt roles: Aether reads
//! that list as its tier rule, so Archon holds the lead to working alone.

use archon_core::aether_ids::AetherAgentId;
use archon_core::delegation::{REVIEWER_ROLE, WorkerPolicy};
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::model::ModelRef;
use archon_core::ports::{Descendant, DescendantState};
use serde_json::Value;

use crate::context::DaemonContext;
use crate::executor::{self, StoredSpawn};

/// Why a child with role `reviewer` of stage agent `parent` breaks the
/// reviewer models its contract named; `None` for any other child, or when
/// the contract named none.
pub(super) async fn violation(
    ctx: &DaemonContext,
    parent: &AetherAgentId,
    (model, aliases): (&ModelRef, &super::Aliases),
    held: &Value,
) -> Result<Option<String>, ArchonError> {
    let role = role_of(held);
    if !role.eq_ignore_ascii_case(archon_core::delegation::REVIEWER_ROLE) {
        return Ok(None);
    }
    let Some(named) = named_models(ctx, parent, aliases).await? else {
        return Ok(None);
    };
    assert!(!named.is_empty(), "named_models gives a list or none");
    Ok(refusal(&named, model))
}

/// The refusal of a reviewer on `model` when the contract named `named`.
fn refusal(named: &[ModelRef], model: &ModelRef) -> Option<String> {
    assert!(
        !named.is_empty(),
        "a contract that names reviewers names one"
    );
    if named.contains(model) {
        return None;
    }
    let listed: Vec<String> = named.iter().map(ToString::to_string).collect();
    Some(format!(
        "reviewer on {model} is not a model the stage contract names for its reviewers ({}); \
         delegate it again on one of them",
        listed.join(", ")
    ))
}

/// Why child `held` of `parent`, a stage agent or a worker below one, is a
/// reviewer its stage forbids; `None` otherwise.
pub(super) async fn build_only_violation(
    ctx: &DaemonContext,
    parent: &AetherAgentId,
    held: &Value,
) -> Result<Option<String>, ArchonError> {
    if !role_of(held).eq_ignore_ascii_case(REVIEWER_ROLE) {
        return Ok(None);
    }
    let Some(id) = lead_stage_run(ctx, parent).await? else {
        return Ok(None);
    };
    let stage = ctx.store.lock().await.stage_run(&id)?;
    assert_eq!(stage.id, id, "the lead's own stage run");
    let builds_only = ctx
        .runs
        .lock()
        .await
        .drivers
        .get(&stage.run)
        .and_then(|driver| driver.spec().stage(&stage.stage_id))
        .is_some_and(archon_pipeline::spec::StageSpec::refuses_review);
    Ok(build_only_refusal(builds_only, role_of(held)))
}

/// The refusal of a child with `role` under a lead whose stage
/// forbids reviewers: it delegates workers, never a reviewer.
fn build_only_refusal(builds_only: bool, role: &str) -> Option<String> {
    if !builds_only || !role.eq_ignore_ascii_case(REVIEWER_ROLE) {
        return None;
    }
    Some(
        "this stage only builds (`direct`) and holds no review: it delegates no reviewer, \
         only workers; reviewed work runs on adaptive"
            .to_owned(),
    )
}

/// Why child `held` of stage agent `parent` breaks a policy that left the
/// lead no permitted worker; `None` for an exempt role or any other policy.
pub(super) async fn alone_violation(
    ctx: &DaemonContext,
    parent: &AetherAgentId,
    held: &Value,
) -> Result<Option<String>, ArchonError> {
    let Some(policy) = sent_policy(ctx, parent).await? else {
        return Ok(None);
    };
    Ok(alone_refusal(&policy, role_of(held)))
}

/// Reviewers are exempt from Aether's worker slots. A lead owing one review
/// has a single active reviewer slot of its own.
pub(super) async fn round_violation(
    ctx: &DaemonContext,
    lead: &AetherAgentId,
    agent: &AetherAgentId,
    held: &Value,
) -> Result<Option<String>, ArchonError> {
    assert_ne!(agent, lead, "a reviewer is a child of the lead");
    if !role_of(held).eq_ignore_ascii_case(REVIEWER_ROLE) {
        return Ok(None);
    }
    let Some(id) = stage_run_of(ctx, lead).await? else {
        return Ok(None);
    };
    let stage = ctx.store.lock().await.stage_run(&id)?;
    if stage.state.is_terminal()
        || stage
            .aether_agent
            .as_ref()
            .is_some_and(|parent| parent != lead)
    {
        return Ok(None);
    }
    let owed = ctx
        .runs
        .lock()
        .await
        .drivers
        .get(&stage.run)
        .map_or(0, |driver| driver.reviewers_owed(&stage.stage_id));
    let explicit = executor::issuing_spawn(&*ctx.store.lock().await, &stage.id)?
        .is_some_and(|spawn| spawn.explicit_reviews);
    if owed > 0 && explicit && stage.aether_agent.is_some() {
        let children = ctx.backend.descendants(lead).await?;
        return executor::adaptive_reviewer_slot(
            ctx,
            &stage,
            lead,
            agent,
            &children,
            owed as usize,
        )
        .await;
    }
    if owed != 1 {
        return Ok(None);
    }
    let children = ctx.backend.descendants(lead).await?;
    if let Some(why) = standard_round_refusal(lead, agent, &children) {
        return Ok(Some(why));
    }
    if stage.aether_agent.is_none() {
        return Ok(None);
    }
    executor::standard_review_already_read(ctx, &stage, lead, &children).await
}

fn standard_round_refusal(
    lead: &AetherAgentId,
    agent: &AetherAgentId,
    children: &[Descendant],
) -> Option<String> {
    assert_ne!(agent, lead);
    let mut live = children.iter().filter(|child| {
        child.parent == *lead
            && child.role.eq_ignore_ascii_case(REVIEWER_ROLE)
            && child.state == DescendantState::Live
    });
    let first = live.next()?;
    assert_ne!(&first.agent, lead);
    if first.agent == *agent || !live.any(|child| child.agent == *agent) {
        return None;
    }
    Some(format!(
        "this stage owes one reviewer per round and {} is already reviewing. \
        Call `wait_for` on that reviewer. If it finds a blocker, give its findings and \
        their IDs to one successor after committing the fix",
        first.agent
    ))
}

fn role_of(held: &Value) -> &str {
    held.get("role").and_then(Value::as_str).unwrap_or_default()
}

/// The refusal of a child with `role` under `policy` when it names no worker.
fn alone_refusal(policy: &WorkerPolicy, role: &str) -> Option<String> {
    if !policy.workers.is_empty() {
        return None;
    }
    assert!(
        policy.max_parallel == Some(1),
        "a policy with no workers is only the fallback"
    );
    let exempt = policy
        .exempt_roles
        .iter()
        .any(|r| r.eq_ignore_ascii_case(role));
    if exempt {
        return None;
    }
    Some(format!(
        "child with role {role:?}: no worker is permitted for this stage (its lead may delegate \
         no workers), so its lead works alone and delegates only {}",
        match policy.exempt_roles.is_empty() {
            true => "nothing".to_owned(),
            false => format!("role {}", policy.exempt_roles.join(", ")),
        }
    ))
}

/// The reviewer models stage agent `parent` was sent; `None` when it is no
/// stage agent, its request is gone, or its policy names none.
async fn named_models(
    ctx: &DaemonContext,
    parent: &AetherAgentId,
    aliases: &super::Aliases,
) -> Result<Option<Vec<ModelRef>>, ArchonError> {
    let models = sent_policy(ctx, parent).await?.map(|p| p.exempt_models);
    // Read as the child's model is: a policy sent before aliases were resolved may name one.
    let canonical = |model: ModelRef| aliases.get(&model).cloned().unwrap_or(model);
    let models = models.map(|models| models.into_iter().map(canonical).collect::<Vec<_>>());
    Ok(models.filter(|models| !models.is_empty()))
}

/// The delegation policy stage agent `parent` was sent by the spawn that
/// created it; `None` when it is no stage agent, that spawn is gone (a
/// resuming spawn's policy was never sent to it), or it was sent none.
async fn sent_policy(
    ctx: &DaemonContext,
    parent: &AetherAgentId,
) -> Result<Option<WorkerPolicy>, ArchonError> {
    let Some(stage_run) = stage_run_of(ctx, parent).await? else {
        return Ok(None);
    };
    let store = ctx.store.lock().await;
    let issuing = executor::issuing_spawn(&store, &stage_run)?;
    Ok(issuing.and_then(|spawn| spawn.request.delegation_policy))
}

/// The spawn that issued the contract of the stage agent above `parent`
/// (itself, or the lead it was delegated below); `None` when no stage agent
/// or spawn is found, as once a settled stage's spawn is pruned.
pub(super) async fn lead_spawn(
    ctx: &DaemonContext,
    parent: &AetherAgentId,
) -> Result<Option<StoredSpawn>, ArchonError> {
    let Some(stage_run) = lead_stage_run(ctx, parent).await? else {
        return Ok(None);
    };
    let store = ctx.store.lock().await;
    executor::issuing_spawn(&store, &stage_run)
}

/// The stage run of the stage agent `agent` works for: its own, or that of
/// the nearest agent above it with one, walking up the recorded delegations.
pub(super) async fn lead_stage_run(
    ctx: &DaemonContext,
    agent: &AetherAgentId,
) -> Result<Option<StageRunId>, ArchonError> {
    let most = ctx.config.limits.max_delegation_depth;
    let mut at = agent.clone();
    for _ in 0..=most {
        let up = {
            let store = ctx.store.lock().await;
            if let Some(stage) = store.stage_run_by_agent(&at)? {
                assert_eq!(stage.aether_agent.as_ref(), Some(&at), "bound to it");
                return Ok(Some(stage.id));
            }
            store.delegated_parent(&at)?
        };
        let Some(up) = up else {
            // The top agent: a stage agent whose spawn reply is not recorded yet.
            return stage_run_of(ctx, &at).await;
        };
        assert_ne!(up, at, "an agent is not its own parent");
        at = up;
    }
    Ok(None)
}

/// The stage run `parent` works for: as Archon recorded it, else by the
/// label it was spawned with, since a child may precede the spawn's reply.
async fn stage_run_of(
    ctx: &DaemonContext,
    parent: &AetherAgentId,
) -> Result<Option<StageRunId>, ArchonError> {
    if let Some(stage) = ctx.store.lock().await.stage_run_by_agent(parent)? {
        return Ok(Some(stage.id));
    }
    let held = match super::held_by_aether(ctx, parent).await? {
        super::Held::Agent(held) => held,
        super::Held::Gone => return Ok(None),
        // A failed stage check: an over-cap reviewer whose clamp is due is cancelled.
        super::Held::Malformed(why) => return Err(ArchonError::Protocol(why)),
    };
    let Some(label) = held.pointer("/scope/labels/archon.stage_run") else {
        return Ok(None);
    };
    let raw = label.as_str().ok_or_else(|| {
        ArchonError::Protocol(format!(
            "agent {parent} label archon.stage_run is not a string: {label}"
        ))
    })?;
    let id = StageRunId::parse(raw).map_err(|e| {
        ArchonError::Protocol(format!("agent {parent} label archon.stage_run: {e}"))
    })?;
    Ok(Some(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_only_lead_has_its_reviewer_refused_and_its_workers_kept() {
        let refusal = build_only_refusal(true, "Reviewer").expect("a reviewer is refused");
        assert!(refusal.contains("delegates no reviewer"), "{refusal}");
        assert!(refusal.contains("adaptive"), "{refusal}");
        assert_eq!(
            build_only_refusal(true, "worker"),
            None,
            "workers stay allowed"
        );
        assert_eq!(
            build_only_refusal(false, "reviewer"),
            None,
            "reviewed runs keep theirs"
        );
    }

    #[test]
    fn standard_round_has_one_live_reviewer_then_one_successor() {
        let id = |s| AetherAgentId::parse(s).unwrap();
        let (lead, first, extra, later) = (
            id("agt_lead"),
            id("agt_first"),
            id("agt_extra"),
            id("agt_later"),
        );
        let child = |agent: &AetherAgentId, role: &str| Descendant {
            agent: agent.clone(),
            parent: lead.clone(),
            model: "a/review".parse().unwrap(),
            role: role.into(),
            effort: None,
            state: DescendantState::Live,
            task: None,
            deadline: None,
            cost_budget_usd: None,
        };
        let mut children = [
            child(&id("agt_worker"), "worker"),
            child(&first, "reviewer"),
            child(&extra, "reviewer"),
        ];
        assert!(standard_round_refusal(&lead, &first, &children).is_none());
        let refusal = standard_round_refusal(&lead, &extra, &children).unwrap();
        assert!(
            refusal.contains(first.as_str()) && refusal.contains("`wait_for`"),
            "{refusal}"
        );
        children[1].state = DescendantState::Completed;
        children[2] = child(&later, "reviewer");
        assert!(standard_round_refusal(&lead, &later, &children).is_none());
    }

    #[test]
    fn a_reviewer_off_the_named_models_is_refused_with_them_listed() {
        let named: Vec<ModelRef> = vec!["codex/terra".parse().unwrap()];
        assert_eq!(refusal(&named, &"codex/terra".parse().unwrap()), None);
        let clone: ModelRef = "claude-code/fable".parse().unwrap();
        let why = refusal(&named, &clone).expect("a clone of the lead is refused");
        assert!(
            why.contains("claude-code/fable") && why.contains("codex/terra"),
            "{why}"
        );
    }

    #[test]
    fn a_lead_sent_no_worker_delegates_only_its_exempt_roles() {
        use archon_core::delegation::WorkerChoice;
        use archon_core::model::Effort;
        use archon_core::model_tier::{ModelCatalog, Tier};
        use archon_core::policy::ModelPolicy;
        let planned = WorkerPolicy::new(
            vec![WorkerChoice::of_tier(Tier::Balanced, Effort::Medium)],
            None,
            Some(2),
        )
        .unwrap()
        .with_reviewers(vec!["codex/terra".parse().unwrap()]);
        let open = ModelPolicy::from_lists(&[], &[], None);
        let alone = planned.within(&open, &ModelCatalog::default(), None).policy;
        assert!(alone.workers.is_empty());
        assert_eq!(
            alone_refusal(&alone, "reviewer"),
            None,
            "reviewers are never failed closed"
        );
        assert_eq!(alone_refusal(&alone, "Reviewer"), None);
        let why = alone_refusal(&alone, "worker").expect("a worker is cancelled");
        assert!(
            why.contains("works alone") && why.contains("role reviewer"),
            "{why}"
        );
        assert_eq!(
            alone_refusal(&planned, "worker"),
            None,
            "a policy with workers is Aether's to hold"
        );
    }

    #[test]
    fn a_plan_that_forbids_workers_cancels_a_worker_but_not_a_reviewer() {
        let forbidden = WorkerPolicy::alone().with_reviewers(vec!["codex/terra".parse().unwrap()]);
        assert_eq!(alone_refusal(&forbidden, "reviewer"), None);
        let why = alone_refusal(&forbidden, "worker").expect("a worker is cancelled");
        assert!(
            why.contains("may delegate no workers") && why.contains("role reviewer"),
            "{why}"
        );
    }
}
