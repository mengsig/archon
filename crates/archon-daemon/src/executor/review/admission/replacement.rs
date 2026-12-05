//! A second standard reader may take over a failed owner's open findings only
//! after Aether confirms that owner has ended.
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::DescendantState;
use archon_core::run::StageRun;
use archon_pipeline::child_brief::ReviewerOrder;
use archon_queue::Store;
use serde::{Deserialize, Serialize};

use super::super::{direct_reviewers, handoff, record, rounds};
use crate::context::DaemonContext;
use crate::executor::restatement::corrections::head_of;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::executor::review) struct Replacement {
    pub owner: String,
    pub successor: String,
}

impl Replacement {
    pub fn authorizes(&self, agent: &str, id: &str) -> bool {
        agent == self.successor && id.split_once(':').is_some_and(|(owner, _)| owner == self.owner)
    }

    pub fn load(store: &Store, stage: &StageRun) -> Result<Option<Self>, ArchonError> {
        let key = format!("review_replacement:{}", stage.id);
        Ok(store.kv_get(&key)?.map(|s| serde_json::from_str(&s)).transpose()?)
    }

    pub(super) fn save(&self, store: &mut Store, stage: &StageRun) -> Result<(), ArchonError> {
        assert_ne!(self.owner, self.successor);
        store.kv_set(&format!("review_replacement:{}", stage.id), &serde_json::to_string(self)?)
    }

    pub(super) async fn for_admission(
        ctx: &DaemonContext,
        stage: &StageRun,
        lead: &AetherAgentId,
        agent: &AetherAgentId,
    ) -> Result<Option<Self>, ArchonError> {
        let (owner, reviewed, failed, workspace) = {
            let store = ctx.store.lock().await;
            if let Some(known) = Self::load(&store, stage)? {
                return Ok((known.successor == agent.as_str()).then_some(known));
            }
            let tally = rounds::load_from(&store, &stage.id)?;
            let Some(first) = tally.reports.last() else { return Ok(None) };
            if first.agent == agent.as_str() || !tally.escalations.is_empty()
                || tally.reports.iter().any(|r| r.agent != first.agent)
                || tally.admitted_reviewers.iter().any(|r| r != &first.agent && r != agent.as_str())
                || record::reviewer_order(&store, stage)? != ReviewerOrder::Persistent
            {
                return Ok(None);
            }
            let Some(reviewed) = first.head.clone() else { return Ok(None) };
            (first.agent.clone(), reviewed, first.pass == Some(false), store.run(&stage.run)?.workspace)
        };
        let children = ctx.backend.descendants(lead).await?;
        let ended = direct_reviewers(lead, &children).any(|r| r.agent.as_str() == owner && r.state != DescendantState::Live);
        if !ended || (!failed && head_of(&workspace).await? == reviewed) {
            return Ok(None);
        }
        Ok(Some(Self { owner, successor: agent.to_string() }))
    }

    pub(super) async fn handoff(&self, ctx: &DaemonContext, stage: &StageRun, agent: &AetherAgentId) -> Result<(), ArchonError> {
        assert_eq!(self.successor, agent.as_str());
        let (workspace, tally) = {
            let store = ctx.store.lock().await;
            (store.run(&stage.run)?.workspace, rounds::load_from(&store, &stage.id)?)
        };
        let base = tally.reports.iter().rev().find(|r| r.agent == self.owner).and_then(|r| r.head.as_deref())
            .ok_or_else(|| ArchonError::Corrupt(format!("replacement missing review from {}", self.owner)))?;
        let head = head_of(&workspace).await?;
        let findings = record::Rounds::new(stage, &tally.reports, tally.prior_findings, 1).findings;
        let open: Vec<_> = findings.values().filter(|f| f.is_open() && self.authorizes(agent.as_str(), &f.id))
            .map(|f| (f.id.as_str(), f.description.as_str())).collect();
        let list = if open.is_empty() { String::new() } else { handoff::findings(&workspace, &open)? };
        let note = format!("You replace terminal reviewer {}. Verify its findings and the fix delta from {base} to {head}. If the base was discarded, read the whole change. Return verified IDs in `resolved_findings` on the commit you actually read.\n\n{list}", self.owner);
        ctx.backend.send_note(agent, &note, &format!("review-replacement:{}:{agent}", stage.id)).await
    }
}
