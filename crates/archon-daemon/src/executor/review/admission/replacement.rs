//! Transfer an ended standard reviewer's open findings to its one replacement.

use std::path::Path;

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{StageRun, review_tally_key};
use archon_pipeline::child_brief::ReviewerOrder;
use archon_queue::Store;
use serde::{Deserialize, Serialize};

use super::super::{direct_reviewers, handoff, record, rounds};
use crate::context::DaemonContext;
use crate::executor::restatement::corrections::head_of;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::executor::review) struct Replacement {
    pub owner: String,
    pub successor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_note: Option<String>,
}

impl Replacement {
    pub fn authorizes(&self, agent: &str, id: &str) -> bool {
        agent == self.successor
            && id
                .split_once(':')
                .is_some_and(|(owner, _)| owner == self.owner)
    }

    pub fn load(store: &Store, stage: &StageRun) -> Result<Option<Self>, ArchonError> {
        Ok(rounds::load_from(store, &stage.id)?.replacement)
    }

    pub(super) fn reserve(
        &self,
        store: &mut Store,
        stage: &StageRun,
        model: Option<&archon_core::model::ModelRef>,
    ) -> Result<Option<String>, ArchonError> {
        let mut tally = rounds::load_from(store, &stage.id)?;
        if let Some(known) = &tally.replacement {
            assert_eq!(known, self, "admission reuses the attempt's binding");
            return Ok(None);
        }
        assert_eq!(
            first_owner(&tally, &self.successor),
            Some(self.owner.as_str())
        );
        if let Some(request) = tally.escalations.first()
            && let Some(why) =
                super::escalation_model_refusal(store, model, &request.request.model)?
        {
            return Ok(Some(why));
        }
        assert!(self.pending_note.is_some());
        tally.replacement = Some(self.clone());
        tally.unreadable_final = None;
        store.kv_set(
            &review_tally_key(&stage.id),
            &serde_json::to_string(&tally)?,
        )?;
        Ok(None)
    }

    pub(super) fn retire(
        store: &mut Store,
        stage: &StageRunId,
        agent: &AetherAgentId,
    ) -> Result<(), ArchonError> {
        let mut tally = rounds::load_from(store, stage)?;
        let Some(binding) = &tally.replacement else {
            return Ok(());
        };
        if binding.successor != agent.as_str() {
            return Ok(());
        }
        assert!(tally.admitted_reviewers.contains(&binding.owner));
        assert_ne!(binding.owner, binding.successor);
        if tally.admitted_reviewers.contains(&binding.successor) {
            tally.reviewer_cap_hit = true;
        } else {
            tally.replacement = None;
        }
        store.kv_set(&review_tally_key(stage), &serde_json::to_string(&tally)?)
    }

    pub(super) async fn for_admission(
        ctx: &DaemonContext,
        stage: &StageRun,
        agent: &AetherAgentId,
        ended: Option<&AetherAgentId>,
    ) -> Result<Option<Self>, ArchonError> {
        let (owner, tally, workspace) = {
            let store = ctx.store.lock().await;
            let tally = rounds::load_from(&store, &stage.id)?;
            if let Some(known) = tally.replacement {
                return Ok((known.successor == agent.as_str()).then_some(known));
            }
            let Some(owner) =
                ended.filter(|owner| first_owner(&tally, agent.as_str()) == Some(owner.as_str()))
            else {
                return Ok(None);
            };
            (owner, tally, store.run(&stage.run)?.workspace)
        };
        assert_ne!(owner, agent);
        let binding = Self {
            owner: owner.to_string(),
            successor: agent.to_string(),
            pending_note: None,
        };
        let note = binding.prepare_note(&workspace, stage, tally).await?;
        Ok(Some(Self {
            pending_note: Some(note),
            ..binding
        }))
    }

    async fn prepare_note(
        &self,
        workspace: &Path,
        stage: &StageRun,
        tally: rounds::Tally,
    ) -> Result<String, ArchonError> {
        assert_eq!(
            first_owner(&tally, &self.successor),
            Some(self.owner.as_str())
        );
        let head = head_of(workspace).await?;
        assert!(!head.is_empty());
        let base = tally
            .reports
            .last()
            .and_then(|report| report.head.as_deref());
        let review = match base {
            Some(base) if !rounds::same_commit(base, &head) => format!(
                "Verify its findings and the fix delta from {base} to {head}. If the base was discarded, review the whole change at {head}."
            ),
            _ => format!("Review the whole change at {head} and verify any open findings below."),
        };
        let review = match tally.escalations.first() {
            Some(escalation) => format!(
                "Independently review the whole change at {head} with focus {}. {review}",
                escalation.request.focus
            ),
            None => review,
        };
        let findings = record::Rounds::new(stage, &tally.reports, tally.prior_findings, 1)
            .open_at(&stage.id, workspace, &head)
            .await?;
        let open: Vec<_> = findings
            .iter()
            .filter(|finding| self.authorizes(&self.successor, &finding.id))
            .map(|finding| (finding.id.as_str(), finding.description.as_str()))
            .collect();
        let list = if open.is_empty() {
            String::new()
        } else {
            handoff::findings(workspace, &open)?
        };
        Ok(format!(
            "You replace terminal reviewer {}. {review} Return verified IDs in `resolved_findings` on the commit you actually read.\n\n{list}",
            self.owner
        ))
    }

    pub(super) async fn handoff(
        &self,
        ctx: &DaemonContext,
        stage: &StageRun,
        agent: &AetherAgentId,
    ) -> Result<(), ArchonError> {
        assert_eq!(self.successor, agent.as_str());
        let Some(note) = &self.pending_note else {
            return Ok(());
        };
        ctx.backend
            .send_note(agent, note, &format!("review-replacement:{agent}"))
            .await?;
        let mut store = ctx.store.lock().await;
        let mut tally = rounds::load_from(&store, &stage.id)?;
        let binding = tally
            .replacement
            .as_mut()
            .expect("handoff follows reservation");
        assert_eq!(binding, self);
        binding.pending_note = None;
        store.kv_set(
            &review_tally_key(&stage.id),
            &serde_json::to_string(&tally)?,
        )
    }
}

pub(super) async fn recount_terminal_owner(
    ctx: &DaemonContext,
    stage: &StageRun,
    lead: &AetherAgentId,
    agent: &AetherAgentId,
) -> Result<Option<AetherAgentId>, ArchonError> {
    assert_eq!(stage.aether_agent.as_ref(), Some(lead));
    assert_ne!(lead, agent);
    let owner = {
        let store = ctx.store.lock().await;
        let tally = rounds::load_from(&store, &stage.id)?;
        let Some(owner) = first_owner(&tally, agent.as_str()) else {
            return Ok(None);
        };
        if record::reviewer_order(&store, stage)? != ReviewerOrder::Persistent {
            return Ok(None);
        }
        AetherAgentId::parse(owner)?
    };
    let children = ctx.backend.descendants(lead).await?;
    let Some(candidate) = direct_reviewers(lead, &children).find(|child| child.agent == *agent)
    else {
        return Ok(None);
    };
    let previous = direct_reviewers(lead, &children).find(|child| child.agent == owner);
    match previous {
        Some(child) if child.state == DescendantState::Live => return Ok(None),
        Some(child) if child.state == DescendantState::Completed && child.task.is_some() => {
            let task = child
                .task
                .as_ref()
                .expect("a completed reviewer has a task");
            if candidate.state != DescendantState::Live
                && !created_after_owner(ctx, child, candidate, &children).await?
            {
                return Ok(None);
            }
            match ctx.backend.task_outcome(task).await {
                // It can take time for Aether to publish the result after the agent ends.
                Ok(None) => {}
                Err(error) if super::super::transient(&error) || error.is_store() => {
                    return Err(error);
                }
                Ok(Some(_)) | Err(_) => rounds::recount_owner(ctx, stage, child, &children).await?,
            }
        }
        Some(_) => {}
        None if !ctx.backend.is_stopped(&owner).await? => return Ok(None),
        None => {}
    }
    Ok(Some(owner))
}

async fn created_after_owner(
    ctx: &DaemonContext,
    owner: &Descendant,
    candidate: &Descendant,
    descendants: &[Descendant],
) -> Result<bool, ArchonError> {
    assert_eq!(owner.parent, candidate.parent);
    let task = owner.task.as_ref().expect("a completed owner has a task");
    let direct: Vec<_> = descendants
        .iter()
        .filter(|d| d.parent == owner.parent)
        .map(|d| d.agent.clone())
        .collect();
    let seen = ctx
        .backend
        .created_before_settled(&owner.agent, task, &direct)
        .await?;
    Ok(seen.is_some_and(|count| {
        direct
            .iter()
            .skip(count)
            .any(|agent| agent == &candidate.agent)
    }))
}

fn first_owner<'a>(tally: &'a rounds::Tally, candidate: &str) -> Option<&'a str> {
    let [first] = tally.admitted_reviewers.as_slice() else {
        return None;
    };
    (first != candidate
        && tally.replacement.is_none()
        && tally.reports.iter().all(|report| report.agent == *first))
    .then_some(first.as_str())
}
