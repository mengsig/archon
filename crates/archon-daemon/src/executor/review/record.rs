mod previous;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use archon_core::catalog::StageKind;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::ports::Descendant;
use archon_core::run::{StageRun, Verdict as StageVerdict, summary_json};
use archon_pipeline::child_brief::ReviewerOrder;
use archon_pipeline::contract;
use archon_pipeline::review::{
    BlockerDecisions, DeltaHistory, PriorRounds, ReviewFinding, Verdict, has_recorded_inspection,
    recorded_citation, recorded_probe,
};
use archon_queue::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::admission::replacement::Replacement;
use super::rounds::{load_from, same_commit};
use crate::worktree;
pub(in crate::executor) use previous::prior_handoff;
use previous::{Prior, previous, update_previous};
pub(super) use previous::{prior_findings, restore_resolution_heads, same_run_blockers};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum ReportVersion {
    #[serde(rename = "1")]
    Scoped,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Report {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<ReportVersion>,
    pub agent: String,
    pub model: String,
    pub pass: Option<bool>,
    pub head: Option<String>,
    /// Missing is unknown; an explicit null records a whole-change read.
    #[serde(
        default,
        deserialize_with = "read_base",
        skip_serializing_if = "Option::is_none"
    )]
    pub base: Option<Option<String>>,
    pub finding_count: Option<usize>,
    pub findings: Vec<ReviewFinding>,
    /// Daemon-assigned IDs, aligned with `findings` in submission order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub finding_ids: Vec<String>,
    pub resolved_findings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_findings: Option<Vec<String>>,
    /// How many children the lead had when its task settled: a reviewer created
    /// later was delegated after it. `None` in a tally an earlier archond kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<usize>,
}

fn read_base<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

impl Report {
    /// `child`'s `verdict`, settled when its lead had `seen` children.
    pub fn new(child: &Descendant, verdict: &Verdict, seen: usize) -> Self {
        assert!(!verdict.head.is_empty(), "a verdict identifies its head");
        assert!(seen > 0, "the child is among those its lead had");
        assert_eq!(verdict.findings.unwrap_or(0), verdict.listed_findings.len());
        assert!(verdict.scope_known, "a new report came from the reviewer");
        Self {
            version: Some(ReportVersion::Scoped),
            agent: child.agent.to_string(),
            model: child.model.to_string(),
            pass: Some(verdict.pass),
            head: Some(verdict.head.clone()),
            base: Some(verdict.base.clone()),
            finding_count: verdict.findings,
            findings: verdict.listed_findings.clone(),
            finding_ids: Vec::new(),
            resolved_findings: verdict.resolved_findings.clone(),
            open_findings: verdict.open_findings.clone(),
            seen: Some(seen),
        }
    }

    /// The verdict this report keeps, as the gate reads one; `None` for a
    /// report with no verdict or head.
    pub fn verdict(&self) -> Option<Verdict> {
        let (pass, head) = (self.pass?, self.head.clone()?);
        assert!(!head.is_empty(), "a kept head names a commit");
        let blocking_findings: Vec<String> = self
            .findings
            .iter()
            .filter(|f| f.blocking)
            .map(|f| f.description.clone())
            .collect();
        assert!(
            self.finding_count
                .is_none_or(|n| n >= blocking_findings.len()),
            "blocking findings are among those counted"
        );
        let base = self.base.clone().flatten();
        let scope_known = self.scope_known();
        if pass && !scope_known {
            return None;
        }
        Some(Verdict {
            pass,
            head,
            base,
            scope_known,
            findings: self.finding_count,
            blocking: self.finding_count.map(|_| blocking_findings.len()),
            blocking_findings,
            listed_findings: self.listed_findings(),
            resolved_findings: if scope_known {
                self.resolved_findings.clone()
            } else {
                Vec::new()
            },
            open_findings: self.open_findings.clone(),
            escalate: None,
        })
    }

    fn listed_findings(&self) -> Vec<ReviewFinding> {
        let mut findings = self.findings.clone();
        if !self.finding_ids.is_empty() {
            assert_eq!(findings.len(), self.finding_ids.len());
            assert!(self.finding_ids.iter().all(|id| !id.is_empty()));
            for (finding, id) in findings.iter_mut().zip(&self.finding_ids) {
                finding.recorded_id = Some(id.clone());
            }
        }
        findings
    }

    pub(super) fn scope_known(&self) -> bool {
        // Old reconstructed reports kept no `seen` and wrote a null base.
        self.base
            .as_ref()
            .is_some_and(|base| base.is_some() || self.version.is_some() || self.seen.is_some())
    }

    fn standalone(stage: &StageRun) -> Option<Self> {
        let agent = stage.aether_agent.as_ref()?.to_string();
        assert!(stage.attempt > 0);
        assert!(stage.state.is_terminal());
        let pass = match stage.verdict {
            Some(StageVerdict::Pass) => Some(true),
            Some(StageVerdict::Fail) => Some(false),
            _ => None,
        };
        let summary = stage.summary.as_deref().and_then(summary_json);
        let field = |key| {
            stage
                .structured
                .as_ref()
                .and_then(|s| s.get(key))
                .or_else(|| summary.as_ref().and_then(|s| s.get(key)))
        };
        let listed = stage
            .structured
            .as_ref()
            .and_then(ReviewFinding::listed)
            .or_else(|| summary.as_ref().and_then(ReviewFinding::listed));
        let model = stage.current_choice();
        Some(Self {
            version: Some(ReportVersion::Scoped),
            agent,
            model: model.model.to_string(),
            pass,
            head: field("head")
                .and_then(Value::as_str)
                .filter(|h| super::is_commit_id(h))
                .map(str::to_owned),
            base: Some(
                field("base")
                    .and_then(Value::as_str)
                    .filter(|b| super::is_commit_id(b))
                    .map(str::to_owned),
            ),
            finding_count: listed.as_ref().map(Vec::len),
            resolved_findings: ReviewFinding::resolved(
                field("resolved_findings"),
                listed.as_deref().unwrap_or_default(),
            ),
            open_findings: Some(ReviewFinding::held_open(field("resolved_findings"))),
            findings: listed.unwrap_or_default(),
            finding_ids: Vec::new(),
            // A review stage is no child of a lead.
            seen: None,
        })
    }
}

/// The finding IDs Archon recorded for a stage's reviews: those an earlier
/// attempt handed on, and each report's, beside when its reviewer was created
/// and, for a fail, the head it read.
#[derive(Debug, Default)]
pub(super) struct RecordedIds {
    handed_on: BTreeSet<String>,
    reported: Vec<(String, Vec<String>)>,
    /// Those of them recorded blocking: a re-review upholds only these without a new probe.
    blocking: BTreeSet<String>,
    open_blockers: BTreeSet<String>,
    /// The probe each recorded finding's description carries, by ID.
    probes: BTreeMap<String, Value>,
    /// The stage's lead was issued its contract before blockers needed a probe.
    pub(super) issued_before_probes: bool,
    pub(super) admits_inspection: bool,
    reads: Vec<ReadHead>,
    pub(super) prior_delta: Option<DeltaHistory>,
    pub(super) persistent: bool,
    pub(super) replacement: Option<Replacement>,
    pub verdicts: BTreeMap<String, Verdict>,
    created: BTreeMap<String, usize>,
    earlier: Option<Vec<String>>,
    /// Reviewers that requested escalation to a second reviewer in this attempt.
    pub(super) escalated_by: BTreeSet<String>,
}

/// A recorded review: its reviewer, the head it read, and how many children its
/// lead had when its task settled.
#[derive(Debug, Clone)]
struct ReadHead {
    agent: String,
    head: String,
    seen: Option<usize>,
    failed: bool,
}

/// The contract `stage`'s lead was issued; `None` for a stage with no stored spawn,
/// which holds the rules rendered now.
fn issued_contract(store: &Store, stage: &StageRun) -> Result<Option<String>, ArchonError> {
    let spawn = crate::executor::issuing_spawn(store, &stage.id)?;
    Ok(spawn.map(|spawn| spawn.request.instructions))
}

pub(super) fn disposition_refusal(reason: &str) -> bool {
    reason.starts_with("Reviewer ") || reason.starts_with("Verify your open finding ")
}

pub(super) fn issued_successor_contract(
    store: &Store,
    stage: &StageRun,
) -> Result<bool, ArchonError> {
    Ok(issued_contract(store, stage)?.is_some_and(|text| {
        !contract::persistent_review(&text) && text.contains("One new reviewer verifies the fixes")
    }))
}

pub(in crate::executor) fn reviewer_order(
    store: &Store,
    stage: &StageRun,
) -> Result<ReviewerOrder, ArchonError> {
    let issued = issued_contract(store, stage)?;
    let Some(issued) = issued.as_deref() else {
        return Ok(ReviewerOrder::Probes);
    };
    if contract::persistent_review(issued) {
        return Ok(ReviewerOrder::Persistent);
    }
    let inspection = contract::admits_inspection(issued);
    let order = if contract::has_fix_review_order(issued) {
        ReviewerOrder::Initial { inspection }
    } else if inspection {
        ReviewerOrder::Inspection
    } else {
        ReviewerOrder::issued(contract::reviews_before_probes(issued))
    };
    Ok(order)
}

pub(super) fn review_history(
    store: &Store,
    stage: &StageRun,
    reports: &[Report],
) -> Result<DeltaHistory, ArchonError> {
    Ok(history_with(previous(store, stage)?.as_ref(), reports))
}

fn history_with(prior: Option<&Prior>, reports: &[Report]) -> DeltaHistory {
    let mut history = prior.map_or_else(DeltaHistory::default, Prior::history);
    for report in reports {
        if let (Some(head), Some(pass)) = (report.head.as_deref(), report.pass) {
            history.record(head, !pass);
        }
    }
    history
}

/// The IDs of `findings` recorded blocking.
fn blocking_ids<'a>(findings: impl IntoIterator<Item = &'a Finding>) -> BTreeSet<String> {
    let ids: BTreeSet<String> = (findings.into_iter())
        .filter(|finding| finding.blocking)
        .map(|finding| finding.id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| !id.is_empty()),
        "a recorded finding has an ID"
    );
    ids
}

/// The probe each of `findings` carries in its recorded description, by ID.
fn probes_of<'a>(findings: impl IntoIterator<Item = &'a Finding>) -> BTreeMap<String, Value> {
    let carried =
        |finding: &Finding| Some((finding.id.clone(), recorded_probe(&finding.description)?));
    findings.into_iter().filter_map(carried).collect()
}

/// Only the owner may give a disposition under the persistent review contract.
pub(super) fn check_owner(
    reviewer: &str,
    id: &str,
    persistent: impl Fn(&str) -> bool,
) -> Result<(), String> {
    if let Some((owner, _)) = id.split_once(':')
        && owner != reviewer
        && (persistent(owner) || persistent(reviewer))
    {
        return Err(format!("Reviewer {owner} must verify its own findings."));
    }
    Ok(())
}

impl RecordedIds {
    /// Whether this resume's recorded child boundary puts `agent` in its own attempt.
    pub(super) fn started_before(&self, agent: &str) -> bool {
        self.earlier
            .as_ref()
            .is_some_and(|earlier| !earlier.iter().any(|child| child == agent))
    }

    /// Apply the issuing proof rules and the delegating attempt's earlier review heads.
    pub(super) fn untallied(
        &self,
        store: &Store,
        (stage, history): (&StageRun, &Self),
        agent: &str,
    ) -> Result<Self, ArchonError> {
        assert!(
            history.created.contains_key(agent),
            "the lead delegated this reviewer"
        );
        assert_eq!(
            history.created.get(agent),
            self.created.get(agent),
            "the attempts share a child order"
        );
        let prior_delta = if self.prior_delta.is_some() {
            let delta = match &history.prior_delta {
                Some(delta) => delta.clone(),
                None => review_history(store, stage, &[])?,
            };
            Some(history.extend_delta(delta, &mut history.reads_before(agent)))
        } else {
            None
        };
        Ok(Self {
            issued_before_probes: self.issued_before_probes,
            admits_inspection: self.admits_inspection,
            prior_delta,
            persistent: self.persistent,
            created: history.created.clone(),
            ..Self::default()
        })
    }

    /// The IDs `stage`'s saved tally records; `beneath` lists its lead's
    /// descendants, each child of the lead in creation order.
    pub fn of(
        store: &Store,
        stage: &StageRun,
        beneath: &[Descendant],
    ) -> Result<Self, ArchonError> {
        let tally = load_from(store, &stage.id)?;
        let mut recorded = Self::in_tally(
            store,
            stage,
            (&tally.reports, &tally.prior_findings),
            beneath,
        )?;
        recorded.earlier = tally.earlier;
        recorded.escalated_by = tally.escalations.iter().map(|e| e.by.clone()).collect();
        Ok(recorded)
    }

    /// The IDs Archon gives `reports` and the `prior` findings they follow;
    /// before the first report, those an earlier attempt handed on.
    pub fn in_tally(
        store: &Store,
        stage: &StageRun,
        (reports, prior): (&[Report], &[Finding]),
        beneath: &[Descendant],
    ) -> Result<Self, ArchonError> {
        let lead = stage.aether_agent.as_ref();
        assert!(
            lead.is_some() || beneath.is_empty(),
            "only a lead has descendants"
        );
        // Places among the lead's own children, the places a report's `seen` counts.
        let children = lead.map(|lead| super::own_children(lead, beneath));
        let issued = issued_contract(store, stage)?;
        let scoped = issued
            .as_deref()
            .is_some_and(contract::has_fix_review_order);
        let previous = if scoped || reports.is_empty() {
            previous(store, stage)?
        } else {
            None
        };
        let created = (children.unwrap_or_default().iter().enumerate())
            .map(|(at, agent)| (agent.to_string(), at))
            .collect();
        let handed_on = if reports.is_empty() {
            assert!(
                prior.is_empty(),
                "prior findings are kept with a first report"
            );
            previous.as_ref().map_or(&[][..], |p| p.findings.as_slice())
        } else {
            prior
        };
        let mut handed_on = handed_on.to_vec();
        if handed_on.iter().any(|f| f.blocking && !f.is_open()) {
            restore_resolution_heads(store, &stage.id, &mut handed_on)?;
            reopen_unproven(&store.run(&stage.run)?.workspace, "HEAD", &mut handed_on)?;
        }
        let mut recorded = Self::from_reports(stage, reports, &handed_on);
        recorded.created = created;
        recorded.replacement = Replacement::load(store, stage)?;
        recorded.persistent = issued.as_deref().is_some_and(contract::persistent_review);
        recorded.issued_before_probes = issued
            .as_deref()
            .is_some_and(contract::issued_before_probes);
        recorded.admits_inspection = issued.as_deref().is_some_and(contract::admits_inspection);
        recorded.prior_delta = scoped.then(|| {
            previous
                .as_ref()
                .map_or_else(DeltaHistory::default, Prior::history)
        });
        Ok(recorded)
    }

    pub(super) fn check_dispositions(&self, agent: &str, verdict: &Verdict) -> Result<(), String> {
        assert!(!agent.is_empty());
        assert!(!verdict.head.is_empty());
        if !self.persistent {
            return Ok(());
        }
        let replacement = self.replacement.as_ref().filter(|r| r.successor == agent);
        let answerable = replacement
            .map(|_| self.for_reviewer(agent))
            .unwrap_or_default();
        let ids = verdict
            .resolved_findings
            .iter()
            .chain(verdict.open_findings.iter().flatten())
            .chain(verdict.listed_findings.iter().filter_map(|f| f.id.as_ref()));
        for id in ids {
            if replacement.is_some_and(|r| r.authorizes(agent, id)) {
                if !answerable.contains(id) {
                    return Err(format!(
                        "Reviewer {agent} must use an ID from the replacement handoff. Finding {id} is unknown."
                    ));
                }
            } else {
                check_owner(agent, id, |_| self.persistent)?;
            }
        }
        if verdict.pass {
            let resolved: BTreeSet<_> = verdict.resolved_findings.iter().collect();
            if let Some(id) = self
                .open_blockers
                .iter()
                .find(|id| self.owns(agent, id) && !resolved.contains(id))
            {
                return Err(format!(
                    "Verify your open finding {id} and include its disposition before passing."
                ));
            }
        }
        Ok(())
    }

    fn owns(&self, agent: &str, id: &str) -> bool {
        id.split_once(':').is_some_and(|(owner, _)| owner == agent)
            || self
                .replacement
                .as_ref()
                .is_some_and(|r| r.authorizes(agent, id))
    }

    /// Blockers this owner must confirm, including those its live pass just closed on this head.
    pub(super) fn owner_blockers_before_pass(&self, agent: &str, data: &Value) -> BTreeSet<String> {
        assert!(self.persistent);
        assert!(!agent.is_empty());
        let mut open: BTreeSet<_> = self
            .open_blockers
            .iter()
            .filter(|id| self.owns(agent, id))
            .cloned()
            .collect();
        if let Some(last) = self.verdicts.get(agent)
            && last.pass
            && data["head"]
                .as_str()
                .is_some_and(|head| same_commit(head, &last.head))
        {
            open.extend(
                last.resolved_findings
                    .iter()
                    .filter(|id| self.owns(agent, id) && self.blocking.contains(*id))
                    .cloned(),
            );
        }
        open
    }

    pub(super) fn unverified_prior(&self, decisions: &BlockerDecisions) -> Option<&str> {
        self.handed_on
            .intersection(&self.open_blockers)
            .find(|id| !decisions.resolved.contains_key(*id))
            .map(String::as_str)
    }

    fn from_reports(stage: &StageRun, reports: &[Report], prior: &[Finding]) -> Self {
        let rounds = Rounds::new(stage, reports, prior.to_vec(), 1);
        let reported: Vec<(String, Vec<String>)> = rounds
            .reviews()
            .map(|review| (review.agent.to_owned(), review.finding_ids.clone()))
            .collect();
        assert_eq!(reported.len(), reports.len(), "one review per report");
        let reads = reports
            .iter()
            .filter_map(|r| {
                let (agent, head, seen) = (r.agent.clone(), r.head.clone()?, r.seen);
                Some(ReadHead {
                    agent,
                    head,
                    seen,
                    failed: !r.pass?,
                })
            })
            .collect();
        let blocking = blocking_ids(rounds.findings.values());
        assert!(
            blocking_ids(prior).is_subset(&blocking),
            "a handed-on blocker stays recorded blocking"
        );
        Self {
            handed_on: prior.iter().map(|f| f.id.clone()).collect(),
            reported,
            blocking,
            open_blockers: rounds
                .findings
                .values()
                .filter(|f| f.blocking && f.is_open())
                .map(|f| f.id.clone())
                .collect(),
            verdicts: reports
                .iter()
                .filter_map(|r| Some((r.agent.clone(), r.verdict()?)))
                .collect(),
            probes: probes_of(rounds.findings.values()),
            reads,
            ..Self::default()
        }
    }

    /// The attempt among one lead's `attempts`, oldest first, that read `agent`:
    /// only the IDs it held can that review have answered.
    pub fn reading<'a>(attempts: &'a [Self], agent: &str) -> Option<&'a Self> {
        assert!(!agent.is_empty(), "a reviewer's agent id");
        attempts
            .iter()
            .find(|ids| ids.reported.iter().any(|(by, _)| by == agent))
    }

    /// The IDs a re-review by `agent` answers: those handed on, and those of
    /// reports by reviewers created before it, which it may have been given.
    /// No ID of its own findings, or of a reviewer created after it, counts.
    pub fn for_reviewer(&self, agent: &str) -> BTreeSet<String> {
        assert!(!agent.is_empty(), "a reviewer's agent id");
        let precedes = |by: &str| self.precedes(by, agent);
        let reported =
            self.reported
                .iter()
                .filter(|(by, _)| {
                    precedes(by) == Some(true)
                        || (self.persistent && by == agent)
                        || self.replacement.as_ref().is_some_and(|binding| {
                            binding.owner == *by && binding.successor == agent
                        })
                })
                .flat_map(|(_, found)| found);
        self.handed_on
            .iter()
            .chain(reported)
            .filter(|id| {
                id.split_once(':').is_some_and(|(by, _)| {
                    precedes(by) != Some(false) || (self.persistent && by == agent)
                })
            })
            .cloned()
            .collect()
    }

    /// The rounds before `agent`'s read: whether it was delegated after a fail
    /// was read or findings were handed on, and the heads earlier reviewers failed.
    pub fn rounds_before(&self, agent: &str) -> PriorRounds {
        assert!(!agent.is_empty(), "a reviewer's agent id");
        let mut before = self.reads_before(agent);
        let own = self.created.get(agent);
        // A fail read when its lead had `seen` children came before the `seen`-th.
        let settled_before =
            |read: &ReadHead| read.seen.zip(own).is_some_and(|(seen, own)| *own >= seen);
        let after_a_fail = !self.handed_on.is_empty()
            || before.iter().any(|read| {
                read.failed && settled_before(read) && !self.escalated_by.contains(&read.agent)
            });
        let failed_heads: BTreeSet<String> = before
            .iter()
            .filter(|r| r.failed)
            .map(|r| r.head.clone())
            .collect();
        let delta = self
            .prior_delta
            .clone()
            .map(|delta| self.extend_delta(delta, &mut before));
        assert!(failed_heads.len() <= self.reads.len());
        assert!(
            failed_heads.iter().all(|head| !head.is_empty()),
            "a fail names its head"
        );
        let blockers: BTreeSet<String> = (self.for_reviewer(agent).into_iter())
            .filter(|id| self.blocking.contains(id))
            .collect();
        let probes = (blockers.iter())
            .filter_map(|id| Some((id.clone(), self.probes.get(id)?.clone())))
            .collect();
        PriorRounds {
            after_a_fail,
            failed_heads,
            blockers,
            persistent: self.persistent,
            issued_before_probes: self.issued_before_probes,
            admits_inspection: self.admits_inspection,
            probes,
            delta,
        }
    }

    fn reads_before(&self, agent: &str) -> Vec<&ReadHead> {
        self.reads
            .iter()
            .filter(|read| self.precedes(&read.agent, agent) == Some(true))
            .collect()
    }

    fn extend_delta(&self, mut history: DeltaHistory, before: &mut [&ReadHead]) -> DeltaHistory {
        // Missing fleet timing does not erase a recorded base on a distinct head.
        before.sort_by_key(|read| self.created[&read.agent]);
        for read in before {
            history.record(&read.head, read.failed);
        }
        history
    }

    /// Whether reviewer `by` was created before `agent`; `None` for a reviewer
    /// another lead delegated, which `created` does not list.
    fn precedes(&self, by: &str, agent: &str) -> Option<bool> {
        if by == agent {
            return Some(false);
        }
        let own = self.created.get(agent);
        let at = self.created.get(by)?;
        Some(own.is_some_and(|own| at < own))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Finding {
    pub id: String,
    pub description: String,
    pub blocking: bool,
    found_in: RoundId,
    resolved_in: Option<RoundId>,
    /// The delivery gate credited this reviewer from an earlier stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolved_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolved_head: Option<String>,
}

impl Finding {
    pub(super) fn is_open(&self) -> bool {
        self.resolved_in.is_none() && self.resolved_by.is_none()
    }

    fn reopen(&mut self) {
        self.resolved_in = None;
        self.resolved_by = None;
        self.resolved_head = None;
    }
}

fn reopen_unproven<'a>(
    workspace: &Path,
    head: &str,
    findings: impl IntoIterator<Item = &'a mut Finding>,
) -> Result<(), ArchonError> {
    let mut closed = findings
        .into_iter()
        .filter(|finding| !finding.is_open())
        .peekable();
    if closed.peek().is_none() {
        return Ok(());
    }
    assert!(!head.is_empty());
    let tip = worktree::commit_id(workspace, head)?;
    let mut ancestry = BTreeMap::new();
    for finding in closed {
        assert!(!finding.id.is_empty());
        let present = match (finding.resolved_head.as_deref(), tip.as_deref()) {
            (Some(fix), Some(tip)) => {
                if let Some(present) = ancestry.get(fix) {
                    *present
                } else {
                    let present = match worktree::commit_id(workspace, fix)? {
                        Some(commit) if commit.starts_with(fix) => {
                            worktree::is_ancestor(workspace, &commit, tip)?
                        }
                        _ => false,
                    };
                    ancestry.insert(fix.to_owned(), present);
                    present
                }
            }
            _ => false,
        };
        if !present {
            finding.reopen();
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RoundId {
    stage: String,
    number: usize,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct Rounds<'a> {
    rounds: Vec<Round<'a>>,
    pub findings: BTreeMap<String, Finding>,
}

#[derive(Debug, Serialize)]
struct Round<'a> {
    number: usize,
    head: Option<&'a str>,
    reviews: Vec<Review<'a>>,
    #[serde(skip)]
    open: Vec<Finding>,
    #[serde(skip)]
    resolved: BTreeSet<String>,
}

#[derive(Debug, Serialize)]
struct Review<'a> {
    agent: &'a str,
    model: &'a str,
    verdict: Option<&'static str>,
    base: Option<&'a str>,
    finding_count: Option<usize>,
    finding_ids: Vec<String>,
    next_round_resolved: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    inferred_resolutions: Vec<String>,
}

impl<'a> Rounds<'a> {
    pub fn new(stage: &StageRun, reports: &'a [Report], prior: Vec<Finding>, first: usize) -> Self {
        Self::build(&stage.id, reports, prior, first, None)
    }

    /// Reopen findings whose confirming commit is absent from the proposed history.
    pub async fn open_at(
        self,
        stage: &StageRunId,
        workspace: &Path,
        head: &str,
    ) -> Result<Vec<Finding>, ArchonError> {
        let workspace = workspace.to_owned();
        let head = head.to_owned();
        let mut findings: Vec<_> = self.findings.into_values().filter(|f| f.blocking).collect();
        tokio::task::spawn_blocking(move || {
            reopen_unproven(&workspace, &head, &mut findings)?;
            findings.retain(Finding::is_open);
            Ok(findings)
        })
        .await
        .map_err(|err| {
            ArchonError::io(
                format!("review resolution ancestry for {stage}"),
                std::io::Error::other(err),
            )
        })?
    }

    pub(super) fn assign_ids(
        &mut self,
        stage: &StageRun,
        report: &Report,
        replacement: Option<&Replacement>,
    ) -> Vec<String> {
        assert!(report.finding_ids.is_empty());
        assert!(!report.agent.is_empty());
        let number = self
            .rounds
            .iter()
            .find(|r| {
                r.head
                    .zip(report.head.as_deref())
                    .is_some_and(|(a, b)| same_commit(a, b))
            })
            .map_or(self.rounds.len() + 1, |r| r.number);
        let at = RoundId {
            stage: stage.id.to_string(),
            number,
        };
        let mut ids = Vec::with_capacity(report.findings.len());
        for (index, mut finding) in report.findings.iter().cloned().enumerate() {
            if let Some(id) = &finding.id
                && replacement.is_some_and(|r| r.authorizes(&report.agent, id))
                && self.findings.contains_key(id)
                && !ids.contains(id)
            {
                finding.recorded_id = Some(id.clone());
            }
            let id = record_finding(
                &mut self.findings,
                &report.agent,
                index,
                &finding,
                &at,
                &ids,
            );
            ids.push(id);
        }
        ids
    }

    fn build(
        stage: &StageRunId,
        reports: &'a [Report],
        prior: Vec<Finding>,
        first: usize,
        decisions: Option<&BlockerDecisions>,
    ) -> Self {
        let mut result = Self {
            rounds: Vec::new(),
            findings: prior.into_iter().map(|f| (f.id.clone(), f)).collect(),
        };
        let stage = stage.to_string();
        for reads in group(reports) {
            let mut round = Round {
                number: result.rounds.len() + first,
                head: reports[reads[0]].head.as_deref(),
                reviews: Vec::new(),
                open: Vec::new(),
                resolved: BTreeSet::new(),
            };
            let at = RoundId {
                stage: stage.clone(),
                number: round.number,
            };
            let reports = reads.into_iter().map(|index| &reports[index]);
            let (open, resolved) = round.record(&mut result.findings, reports, &at, decisions);
            for (id, head) in resolved.into_iter().filter(|(id, _)| !open.contains(id)) {
                let finding = result
                    .findings
                    .get_mut(&id)
                    .expect("only known findings resolve");
                finding.resolved_in = Some(at.clone());
                finding.resolved_by = None;
                finding.resolved_head = Some(head.to_owned());
                round.resolved.insert(id);
            }
            round.open = result
                .findings
                .values()
                .filter(|f| f.is_open())
                .cloned()
                .collect();
            result.rounds.push(round);
        }
        if let Some(decisions) = decisions {
            result.apply_decisions(&stage, first, decisions);
        }
        result.record_next_round();
        result
    }

    fn apply_decisions(&mut self, stage: &str, first: usize, decisions: &BlockerDecisions) {
        let last = self.rounds.last().map_or(first, |round| round.number);
        assert!(!stage.is_empty());
        assert!(last >= first, "a decision belongs to this attempt");
        for blocker in &decisions.open {
            assert!(
                !decisions.resolved.contains_key(&blocker.id),
                "gate decisions are disjoint"
            );
            let finding = self
                .findings
                .entry(blocker.id.clone())
                .or_insert_with(|| Finding {
                    id: blocker.id.clone(),
                    description: blocker.description.clone(),
                    blocking: true,
                    found_in: RoundId {
                        stage: stage.to_owned(),
                        number: last,
                    },
                    resolved_in: None,
                    resolved_by: None,
                    resolved_head: None,
                });
            finding.blocking = true;
            clear_local_resolution(&mut self.rounds, stage, finding);
            finding.reopen();
        }
        for (id, resolved) in &decisions.resolved {
            if let Some(finding) = self.findings.get_mut(id) {
                record_resolution(&mut self.rounds, stage, finding, resolved);
            }
        }
    }

    fn record_next_round(&mut self) {
        for index in 1..self.rounds.len() {
            let (before, after) = self.rounds.split_at_mut(index);
            let round = before.last_mut().expect("there is a preceding round");
            let resolved = &after[0].resolved;
            assert_eq!(round.number + 1, after[0].number);
            for review in &mut round.reviews {
                if review.finding_ids.is_empty() {
                    continue;
                }
                review.next_round_resolved =
                    Some(review.finding_ids.iter().all(|id| resolved.contains(id)));
            }
        }
    }

    fn reviews(&self) -> impl Iterator<Item = &Review<'a>> {
        self.rounds.iter().flat_map(|round| &round.reviews)
    }
}

pub(super) fn fill_legacy_ids(stage: &StageRunId, reports: &mut [Report], prior: &[Finding]) {
    if reports
        .iter()
        .all(|r| r.findings.len() == r.finding_ids.len())
    {
        return;
    }
    assert!(
        reports
            .iter()
            .all(|r| r.finding_ids.is_empty() || r.findings.len() == r.finding_ids.len())
    );
    let rounds = Rounds::build(stage, reports, prior.to_vec(), 1, None);
    let mut assigned = vec![Vec::new(); reports.len()];
    for (index, review) in group(reports).into_iter().flatten().zip(rounds.reviews()) {
        assigned[index] = review.finding_ids.clone();
    }
    for (report, ids) in reports.iter_mut().zip(assigned) {
        assert_eq!(report.findings.len(), ids.len(), "each finding has an ID");
        report.finding_ids = ids;
    }
}

fn clear_local_resolution(rounds: &mut [Round<'_>], stage: &str, finding: &mut Finding) {
    if let Some(at) = &finding.resolved_in
        && at.stage == stage
    {
        let round = rounds
            .iter_mut()
            .find(|r| r.number == at.number)
            .expect("a local resolution names a recorded round");
        round.resolved.remove(&finding.id);
        finding.resolved_in = None;
    }
}

fn record_resolution(
    rounds: &mut [Round<'_>],
    stage: &str,
    finding: &mut Finding,
    resolution: &archon_pipeline::review::BlockerResolution,
) {
    let agent = resolution.agent.as_str();
    assert!(!agent.is_empty() && !stage.is_empty());
    assert!(!finding.id.is_empty());
    let local = rounds.iter().rposition(|round| {
        round.reviews.iter().any(|r| r.agent == agent)
            && match &resolution.head {
                Some(head) => round.head.is_some_and(|read| same_commit(head, read)),
                None => round.resolved.contains(&finding.id),
            }
    });
    clear_local_resolution(rounds, stage, finding);
    if let Some(index) = local {
        let round = &mut rounds[index];
        finding.resolved_head = resolution
            .head
            .clone()
            .or_else(|| round.head.map(str::to_owned));
        finding.resolved_in = Some(RoundId {
            stage: stage.to_owned(),
            number: round.number,
        });
        finding.resolved_by = None;
        round.resolved.insert(finding.id.clone());
    } else {
        if finding.resolved_by.as_deref() != Some(agent) {
            finding.reopen();
        }
        if let Some(head) = &resolution.head {
            finding.resolved_head = Some(head.clone());
        }
        finding.resolved_by = Some(agent.to_owned());
    }
}

fn group(reports: &[Report]) -> Vec<Vec<usize>> {
    let mut rounds: Vec<Vec<usize>> = Vec::new();
    for (index, report) in reports.iter().enumerate() {
        match rounds.iter_mut().find(|r| {
            reports[r[0]]
                .head
                .as_ref()
                .zip(report.head.as_ref())
                .is_some_and(|(a, b)| same_commit(a, b))
        }) {
            Some(round) => round.push(index),
            None => rounds.push(vec![index]),
        };
    }
    assert_eq!(rounds.iter().map(Vec::len).sum::<usize>(), reports.len());
    rounds
}

impl<'a> Round<'a> {
    fn record(
        &mut self,
        findings: &mut BTreeMap<String, Finding>,
        reports: impl Iterator<Item = &'a Report>,
        at: &RoundId,
        decisions: Option<&BlockerDecisions>,
    ) -> (BTreeSet<String>, BTreeMap<String, &'a str>) {
        let mut open = BTreeSet::new();
        let mut resolved = BTreeMap::new();
        for report in reports {
            assert!(
                report
                    .head
                    .as_deref()
                    .zip(self.head)
                    .is_none_or(|(a, b)| same_commit(a, b))
            );
            let implicit = inferred_for(report, findings, at, decisions);
            if let Some(head) = report.head.as_deref() {
                resolved.extend(implicit.iter().map(|id| (id.clone(), head)));
                if report.pass.is_some() && report.scope_known() {
                    resolved.extend(report.resolved_findings.iter().filter_map(|id| {
                        let finding = findings.get(id)?;
                        (finding.found_in != *at).then(|| (id.clone(), head))
                    }));
                }
            }
            for id in report.open_findings.iter().flatten() {
                if let Some(finding) = findings.get_mut(id) {
                    finding.reopen();
                    open.insert(id.clone());
                }
            }
            let mut finding_ids = Vec::with_capacity(report.findings.len());
            for (index, finding) in report.listed_findings().iter().enumerate() {
                let id = record_finding(findings, &report.agent, index, finding, at, &finding_ids);
                assert!(
                    !finding_ids.contains(&id),
                    "each finding in a report has its own ID"
                );
                finding_ids.push(id);
            }
            open.extend(finding_ids.iter().cloned());
            self.reviews.push(Review {
                agent: &report.agent,
                model: &report.model,
                verdict: report.pass.map(|p| if p { "pass" } else { "fail" }),
                base: report.base.as_ref().and_then(Option::as_deref),
                finding_count: report.finding_count,
                finding_ids,
                next_round_resolved: None,
                inferred_resolutions: implicit,
            });
        }
        assert!(!self.reviews.is_empty(), "a round has at least one verdict");
        (open, resolved)
    }
}

fn known_open(findings: &BTreeMap<String, Finding>, at: &RoundId, id: &str) -> bool {
    findings
        .get(id)
        .is_some_and(|f| f.is_open() && f.found_in != *at)
}

fn inferred_for(
    report: &Report,
    findings: &BTreeMap<String, Finding>,
    at: &RoundId,
    decisions: Option<&BlockerDecisions>,
) -> Vec<String> {
    let inferred: Vec<_> = decisions
        .into_iter()
        .flat_map(|verified| &verified.resolved)
        .filter(|(id, by)| {
            by.inferred
                && by.agent == report.agent
                && report.pass == Some(true)
                && by.head.as_deref().is_none_or(|head| {
                    report
                        .head
                        .as_deref()
                        .is_some_and(|read| same_commit(head, read))
                })
                && known_open(findings, at, id)
        })
        .map(|(id, _)| id.clone())
        .collect();
    assert!(inferred.is_empty() || report.pass == Some(true));
    assert!(
        inferred.iter().all(|id| findings[id].blocking),
        "only blockers infer a fix"
    );
    inferred
}

fn record_finding(
    findings: &mut BTreeMap<String, Finding>,
    agent: &str,
    index: usize,
    finding: &ReviewFinding,
    at: &RoundId,
    seen: &[String],
) -> String {
    assert!(!agent.is_empty(), "the id names a reviewer");
    let named = finding.recorded_id.as_ref().or(finding.id.as_ref());
    if let Some(prior) = named.and_then(|id| findings.get_mut(id))
        && (finding.recorded_id.is_some()
            || prior.found_in != *at
            || prior
                .id
                .split_once(':')
                .is_some_and(|(owner, _)| owner == agent))
        && !seen.contains(&prior.id)
    {
        prior.blocking |= finding.blocking;
        prior.reopen();
        // Keep the support for an open blocker when a later report gives less.
        let has_probe = recorded_probe(&finding.description).is_some();
        let drops_proof = !has_probe
            && (recorded_probe(&prior.description).is_some()
                || (has_recorded_inspection(&prior.description)
                    && !has_recorded_inspection(&finding.description)));
        // Whether it cites comes from its own field: free text may read like a citation.
        let drops_citation = recorded_citation(&prior.description).is_some() && !finding.cited;
        if finding.blocking && !drops_proof && !drops_citation {
            prior.description = finding.description.clone();
        }
        return prior.id.clone();
    }
    let id = match &finding.recorded_id {
        Some(id) => id.clone(),
        None => next_finding_id(findings, agent, index, finding, seen),
    };
    upsert_finding(findings, &id, finding, at);
    id
}

fn next_finding_id(
    findings: &BTreeMap<String, Finding>,
    agent: &str,
    index: usize,
    finding: &ReviewFinding,
    seen: &[String],
) -> String {
    assert!(!agent.is_empty());
    let prefix = format!("{agent}:");
    if let Some(id) = findings.iter().find_map(|(id, existing)| {
        (id.starts_with(&prefix)
            && !seen.contains(id)
            && existing.description == finding.description)
            .then_some(id)
    }) {
        return id.clone();
    }
    let mut seq = index + 1;
    loop {
        let candidate = format!("{agent}:{seq}");
        if !findings.contains_key(&candidate) {
            assert!(!seen.contains(&candidate));
            return candidate;
        }
        seq += 1;
    }
}

fn upsert_finding(
    findings: &mut BTreeMap<String, Finding>,
    id: &str,
    finding: &ReviewFinding,
    at: &RoundId,
) {
    assert!(!id.is_empty());
    assert!(at.number > 0);
    let entry = findings.entry(id.to_owned()).or_insert_with(|| Finding {
        id: id.to_owned(),
        description: finding.description.clone(),
        blocking: finding.blocking,
        found_in: at.clone(),
        resolved_in: None,
        resolved_by: None,
        resolved_head: None,
    });
    entry.blocking |= finding.blocking;
    entry.reopen();
}

pub(in crate::executor) fn attach(
    store: &Store,
    stage: &mut StageRun,
    decisions: Option<&BlockerDecisions>,
) -> Result<Option<(StageRunId, Value)>, ArchonError> {
    assert!(stage.state.is_terminal(), "the stage has a settled outcome");
    if let Some(object) = stage.structured.as_mut().and_then(Value::as_object_mut) {
        object.remove("review_rounds");
    }
    let kept = if decisions.is_none() {
        crate::executor::restatement::corrections::refused_review(store, stage)?
    } else {
        None
    };
    let decisions = decisions.or(kept.as_ref());
    let tally = load_from(store, &stage.id)?;
    let own;
    let standalone = stage.kind == Some(StageKind::Review) || stage.only_reviews == Some(true);
    let (reports, first) = if !tally.reports.is_empty() {
        (tally.reports.as_slice(), 1)
    } else if standalone {
        let Some(report) = Report::standalone(stage) else {
            return Ok(None);
        };
        own = [report];
        (own.as_slice(), stage.attempt as usize)
    } else if decisions.is_some_and(|d| !d.open.is_empty() || !d.resolved.is_empty()) {
        // A carried-only check can change findings without another local review.
        (&[][..], stage.attempt as usize)
    } else {
        return Ok(None);
    };
    let prior = previous(store, stage)?;
    let history = history_with(prior.as_ref(), reports);
    let findings = prior.as_ref().map_or_else(Vec::new, |p| p.findings.clone());
    let mut rounds = Rounds::build(&stage.id, reports, findings, first, decisions);
    restore_resolution_heads(store, &stage.id, rounds.findings.values_mut())?;
    let previous = prior.and_then(|p| update_previous(p, stage, &rounds));
    let mut structured = match stage.structured.take() {
        Some(Value::Object(object)) => object,
        Some(value) => serde_json::Map::from_iter([("result".into(), value)]),
        None => serde_json::Map::new(),
    };
    let mut record = serde_json::to_value(rounds)?;
    record["delta_history"] = serde_json::to_value(&history)?;
    record["first_reviewed_head"] = serde_json::to_value(history.first_reviewed)?;
    record["first_failed_head"] = serde_json::to_value(history.first_failed)?;
    structured.insert("review_rounds".into(), record);
    stage.structured = Some(Value::Object(structured));
    Ok(previous)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorded(handed_on: &[&str], reported: &[(&str, usize)], created: &[&str]) -> RecordedIds {
        let ids = |by: &str, n: usize| (1..=n).map(|i| format!("{by}:{i}")).collect();
        RecordedIds {
            handed_on: handed_on.iter().map(|id| id.to_string()).collect(),
            reported: reported
                .iter()
                .map(|&(by, n)| (by.to_owned(), ids(by, n)))
                .collect(),
            blocking: BTreeSet::new(),
            probes: BTreeMap::new(),
            issued_before_probes: false,
            created: created
                .iter()
                .enumerate()
                .map(|(at, a)| (a.to_string(), at))
                .collect(),
            ..RecordedIds::default()
        }
    }

    fn answerable(ids: &RecordedIds, agent: &str) -> Vec<String> {
        ids.for_reviewer(agent).into_iter().collect()
    }

    /// A reviewer answers the IDs handed on and those of reviewers created
    /// before it, never its own nor a later reviewer's it could only guess.
    #[test]
    fn a_reviewer_answers_only_the_ids_of_earlier_reviewers() {
        let ids = recorded(
            &["agt_prior:1"],
            &[("agt_first", 2), ("agt_second", 1)],
            &["agt_first", "agt_second", "agt_third"],
        );
        let for_second = answerable(&ids, "agt_second");
        assert_eq!(for_second, ["agt_first:1", "agt_first:2", "agt_prior:1"]);
        assert_eq!(answerable(&ids, "agt_first"), ["agt_prior:1"]);
        assert_eq!(answerable(&ids, "agt_third").len(), 4);
        assert_eq!(answerable(&ids, "agt_unlisted"), ["agt_prior:1"]);
        assert!(RecordedIds::default().for_reviewer("agt_first").is_empty());
    }

    /// A reviewer delegated after a fail was read comes after it, whatever
    /// head it reads; one created before that read is its parallel peer.
    /// Only an earlier ID recorded blocking is one a re-review upholds without a new
    /// probe: a follow-up's ID, re-listed blocking, must prove itself as a new blocker does.
    #[test]
    fn a_re_review_upholds_without_a_probe_only_ids_recorded_blocking() {
        let mut ids = recorded(
            &["agt_prior:1"],
            &[("agt_first", 2)],
            &["agt_first", "agt_second"],
        );
        ids.blocking = ["agt_prior:1", "agt_first:2", "agt_second:1"]
            .map(String::from)
            .into();
        let rounds = ids.rounds_before("agt_second");
        let upheld: Vec<&str> = rounds.blockers.iter().map(String::as_str).collect();
        assert_eq!(
            upheld,
            ["agt_first:2", "agt_prior:1"],
            "never its own nor a follow-up"
        );
        assert!(
            ids.rounds_before("agt_first")
                .blockers
                .contains("agt_prior:1")
        );
    }

    #[test]
    fn the_rounds_before_a_read_are_the_fails_read_before_it_was_delegated() {
        let created = ["agt_first", "agt_peer", "agt_next"];
        let mut ids = recorded(&[], &[("agt_first", 1)], &created);
        ids.prior_delta = Some(DeltaHistory::default());
        let (agent, head) = ("agt_first".to_owned(), "abcdef1".to_owned());
        ids.reads.push(ReadHead {
            agent,
            head,
            seen: Some(2),
            failed: true,
        });
        let peer = ids.rounds_before("agt_peer");
        assert_eq!(peer.failed_heads, BTreeSet::from(["abcdef1".to_owned()]));
        assert!(
            peer.delta
                .as_ref()
                .unwrap()
                .reviewed_heads
                .contains("abcdef1")
        );
        assert!(!peer.after_a_fail && !peer.precede("abcdef1234") && peer.precede("1234567"));
        let next = ids.rounds_before("agt_next");
        assert!(
            next.after_a_fail && next.precede("abcdef1234"),
            "same head, later round"
        );
        assert!(
            !ids.rounds_before("agt_first").precede("abcdef1"),
            "not its own fail"
        );
        let handed = recorded(&["agt_prior:1"], &[], &["agt_first"]);
        assert!(handed.rounds_before("agt_first").precede("abcdef1"));
    }

    #[test]
    fn a_late_parallel_result_does_not_replace_the_latest_reviewed_head() {
        let created = ["agt_first", "agt_peer", "agt_fix", "agt_next"];
        let mut ids = recorded(&[], &[], &created);
        ids.prior_delta = Some(DeltaHistory::default());
        ids.reads = [
            ("agt_first", "abcdef1", true),
            ("agt_fix", "abcdef2", false),
            ("agt_peer", "abcdef1", true),
        ]
        .into_iter()
        .map(|(agent, head, failed)| ReadHead {
            agent: agent.to_owned(),
            head: head.to_owned(),
            seen: None,
            failed,
        })
        .collect();
        let history = ids.rounds_before("agt_next").delta.unwrap();
        assert_eq!(history.comparison_head(), Some("abcdef1"));
        assert_eq!(history.latest_reviewed.as_deref(), Some("abcdef2"));
    }

    fn probe(observed: &str) -> Value {
        serde_json::json!({"command": "make probe", "expected": "0", "observed": observed})
    }

    fn failed_read(agent: &str, head: &str, findings: Value) -> Report {
        Report {
            version: Some(ReportVersion::Scoped),
            agent: agent.to_owned(),
            model: "a/review".to_owned(),
            pass: Some(false),
            head: Some(head.repeat(40)),
            base: Some(None),
            finding_count: findings.as_array().map(Vec::len),
            findings: ReviewFinding::listed(&serde_json::json!({ "findings": findings }))
                .expect("a list"),
            finding_ids: Vec::new(),
            resolved_findings: Vec::new(),
            open_findings: Some(Vec::new()),
            seen: None,
        }
    }

    /// Two blockers found, then one re-probed and one made advisory, then both listed bare.
    fn three_reads_of_two_blockers(first: &Value, second: &Value) -> [Report; 3] {
        use serde_json::json;

        let found = json!([
            {"title": "racy", "blocking": true, "citation": "c", "probe": first},
            {"title": "slow", "blocking": true, "citation": "c"}
        ]);
        let reprobed = json!([
            {"title": "racy still", "id": "agt_a:1", "blocking": true, "citation": "c", "probe": second},
            {"title": "slow, maybe", "id": "agt_a:2", "blocking": false}
        ]);
        let bare = json!([
            {"title": "racy yet", "id": "agt_a:1", "blocking": true, "citation": "c"},
            {"title": "slow yet", "id": "agt_a:2", "blocking": true, "citation": "c"}
        ]);
        [
            failed_read("agt_a", "1", found),
            failed_read("agt_b", "2", reprobed),
            failed_read("agt_c", "3", bare),
        ]
    }

    /// The probes and the wording of both findings a settled attempt saves after `reports`,
    /// as the next attempt restores them.
    fn handed_on(reports: &[Report]) -> (BTreeMap<String, Value>, String, String) {
        use archon_core::model::Effort;
        use archon_core::run::StageState;

        let stage =
            crate::executor::failure_class::tests::stage(StageState::Running, Effort::Medium);
        let rounds = Rounds::new(&stage, reports, Vec::new(), 1);
        let saved = serde_json::to_value(&rounds).expect("the rounds serialize");
        let restored: BTreeMap<String, Finding> =
            serde_json::from_value(saved["findings"].clone()).expect("the findings restore");
        let live = probes_of(rounds.findings.values());
        assert_eq!(
            probes_of(restored.values()),
            live,
            "one probe, live and resumed"
        );
        let worded = |id: &str| restored[id].description.clone();
        (live, worded("agt_a:1"), worded("agt_a:2"))
    }

    /// The finding kept for an ID is worded as its latest blocking listing, never one that
    /// would drop its probe: saved and restored, a resumed lead reads what a live one does.
    #[test]
    fn a_recorded_finding_keeps_its_latest_blocker_wording_and_probe() {
        let (first, second) = (probe("1"), probe("2"));
        let reports = three_reads_of_two_blockers(&first, &second);
        let racy = "agt_a:1".to_owned();
        let (probes, racy_as, slow_as) = handed_on(&reports[..1]);
        assert_eq!(probes, BTreeMap::from([(racy.clone(), first.clone())]));
        assert_eq!(racy_as, format!("racy (citation: c; probe: {first})"));
        assert_eq!(slow_as, "slow (citation: c)");
        let (probes, racy_as, slow_as) = handed_on(&reports[..2]);
        assert_eq!(probes, BTreeMap::from([(racy.clone(), second.clone())]));
        let replaced = format!("racy still (citation: c; probe: {second})");
        assert_eq!(
            racy_as, replaced,
            "a probe of its own replaces the one kept"
        );
        assert_eq!(
            slow_as, "slow (citation: c)",
            "an advisory listing rewords none"
        );
        let (probes, racy_as, slow_as) = handed_on(&reports);
        assert_eq!(probes, BTreeMap::from([(racy, second.clone())]));
        assert_eq!(racy_as, replaced, "a bare listing drops no probe");
        assert_eq!(
            slow_as, "slow yet (citation: c)",
            "its latest blocker wording"
        );
    }

    /// An upheld blocker re-listed on evidence alone keeps the request citation and the probe
    /// it was recorded with; a re-listing that cites the request again rewords it.
    #[test]
    fn an_evidence_only_relisting_keeps_the_recorded_citation() {
        use archon_core::model::Effort;
        use archon_core::run::StageState;
        use serde_json::json;

        let first = probe("1");
        let mut reports = vec![
            failed_read(
                "agt_a",
                "1",
                json!([{"title": "racy", "blocking": true,
                "citation": "no lost updates", "probe": first}]),
            ),
            failed_read(
                "agt_b",
                "2",
                json!([{"title": "racy still", "id": "agt_a:1",
                "blocking": true, "evidence": "src/a.rs:9", "probe": first}]),
            ),
        ];
        let stage =
            crate::executor::failure_class::tests::stage(StageState::Running, Effort::Medium);
        let rounds = Rounds::new(&stage, &reports, Vec::new(), 1);
        let racy = &rounds.findings["agt_a:1"].description;
        assert_eq!(
            racy,
            &format!("racy (citation: no lost updates; probe: {first})")
        );
        assert_eq!(recorded_citation(racy).as_deref(), Some("no lost updates"));

        // A title that reads like a citation is none: only its own field cites.
        reports.push(failed_read(
            "agt_d",
            "4",
            json!([{"title": "wrong (citation: missing)", "id": "agt_a:1",
                "blocking": true, "evidence": "line 9", "probe": first}]),
        ));
        let rounds = Rounds::new(&stage, &reports, Vec::new(), 1);
        let kept = &rounds.findings["agt_a:1"].description;
        assert_eq!(kept, racy, "the recorded citation stays");
        reports.pop();

        reports.push(failed_read(
            "agt_c",
            "3",
            json!([{"title": "racy yet",
            "id": "agt_a:1", "blocking": true, "citation": "atomic writes", "probe": first}]),
        ));
        let rounds = Rounds::new(&stage, &reports, Vec::new(), 1);
        let racy = &rounds.findings["agt_a:1"].description;
        assert_eq!(
            racy,
            &format!("racy yet (citation: atomic writes; probe: {first})")
        );
    }

    #[test]
    fn a_relisting_without_evidence_keeps_the_inspected_code_citation() {
        use archon_core::model::Effort;
        use archon_core::run::StageState;
        use serde_json::json;

        let first = json!([{
            "title": "Required option is rejected",
            "blocking": true,
            "citation": "accept empty values",
            "evidence": {"path": "src/parse.rs", "line": 9, "quote": "assert!(!value.is_empty())"}
        }]);
        let open = json!([{
            "title": "Still rejects the option",
            "id": "agt_a:1",
            "blocking": true,
            "citation": "accept empty values"
        }]);
        let reports = [
            failed_read("agt_a", "1", first),
            failed_read("agt_b", "2", open),
        ];
        let stage =
            crate::executor::failure_class::tests::stage(StageState::Running, Effort::Medium);
        let rounds = Rounds::new(&stage, &reports, Vec::new(), 1);
        let finding = &rounds.findings["agt_a:1"];
        assert!(finding.blocking);
        assert!(has_recorded_inspection(&finding.description));
        assert!(finding.description.contains("src/parse.rs"));
    }

    /// A resumed lead's later attempt is handed IDs of reviewers created after
    /// an earlier attempt's: a carried read of that attempt answers none.
    #[test]
    fn a_carried_read_answers_only_what_its_own_attempt_held() {
        let created = ["agt_first", "agt_later"];
        let attempts = [
            recorded(&[], &[("agt_first", 1)], &created),
            recorded(
                &["agt_first:1", "agt_later:1"],
                &[("agt_later", 1)],
                &created,
            ),
        ];
        let first = RecordedIds::reading(&attempts, "agt_first").expect("read once");
        assert!(answerable(first, "agt_first").is_empty());
        assert!(
            answerable(&attempts[1], "agt_first").is_empty(),
            "not even handed on"
        );
        let later = RecordedIds::reading(&attempts, "agt_later").expect("read once");
        assert_eq!(answerable(later, "agt_later"), ["agt_first:1"]);
        assert!(RecordedIds::reading(&attempts, "agt_never").is_none());
    }
}
