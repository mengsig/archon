use std::{collections::BTreeSet, path::Path};

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::ports::{Descendant, DescendantState};
use archon_core::run::{PipelineRun, StageRun};
use archon_pipeline::child_brief::ReviewerOrder;
use serde::{Deserialize, Serialize};

use super::rounds::same_commit;
use super::{handoff, record::Report};
use crate::{context::DaemonContext, worktree};

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Confirmation {
    pub base: String,
    pub head: String,
    findings: Vec<(String, String)>,
    existing: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    disputes: BTreeSet<String>,
}

pub(super) enum Status {
    Waiting,
    WaitingForPeers,
    Ready,
    Passed,
    Refused(&'static str),
}

pub(super) enum Eligibility {
    NoBranch,
    /// The capped IDs no `Review-Fix` trailer after `base`, the capped head,
    /// counts for yet, and the branch head they were looked for at.
    AwaitingFixes {
        missing: Vec<String>,
        base: String,
        head: String,
    },
    Ready(Confirmation),
}

impl Confirmation {
    pub async fn eligible(
        run: PipelineRun,
        failed_head: &str,
        findings: &[(&str, &str)],
    ) -> Result<Eligibility, ArchonError> {
        assert!(!findings.is_empty());
        assert!(!failed_head.is_empty());
        let failed = failed_head.to_owned();
        let fixes = tokio::task::spawn_blocking(move || committed_fixes(&run, &failed))
            .await
            .map_err(|e| {
                ArchonError::io("check committed review fixes", std::io::Error::other(e))
            })??;
        let Some(Committed {
            base,
            head,
            trailers,
        }) = fixes
        else {
            return Ok(Eligibility::NoBranch);
        };
        let missing: Vec<String> = findings
            .iter()
            .filter(|(id, _)| !trailers.fixes.contains(*id) && !trailers.disputes.contains(*id))
            .map(|(id, _)| (*id).to_owned())
            .collect();
        if !missing.is_empty() {
            return Ok(Eligibility::AwaitingFixes {
                missing,
                base,
                head,
            });
        }
        assert_ne!(base, head, "trailer evidence requires a later commit");
        let disputes = findings
            .iter()
            .filter(|(id, _)| trailers.disputes.contains(*id) && !trailers.fixes.contains(*id))
            .map(|(id, _)| (*id).to_owned())
            .collect();
        let findings = findings
            .iter()
            .map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
            .collect();
        Ok(Eligibility::Ready(Self {
            base,
            head,
            findings,
            existing: None,
            disputes,
        }))
    }

    pub fn status(
        &self,
        lead: &AetherAgentId,
        beneath: &[Descendant],
        reports: &[Report],
        capped: &[(&str, &str)],
    ) -> Status {
        assert_ne!(
            self.base, self.head,
            "confirmation reads the committed fixes"
        );
        assert!(
            !self.findings.is_empty(),
            "confirmation has findings to verify"
        );
        if self.has_new_blocker(capped) {
            return Status::Refused("another blocker was reported at the capped head");
        }
        let mut direct = reviewers(lead, beneath).peekable();
        if direct.peek().is_none() {
            return Status::Refused("Aether no longer lists the capped review's reviewers");
        }
        let Some(existing) = &self.existing else {
            return if direct.any(|d| d.state == DescendantState::Live) {
                Status::WaitingForPeers
            } else {
                Status::Ready
            };
        };
        let mut new = direct.filter(|d| !existing.contains(d.agent.as_str()));
        let Some(reviewer) = new.next() else {
            return Status::Waiting;
        };
        if new.next().is_some() {
            return Status::Refused("more than one reviewer followed the capped round");
        }
        if reviewers(lead, beneath)
            .any(|peer| peer.agent != reviewer.agent && peer.state == DescendantState::Live)
        {
            return Status::WaitingForPeers;
        }
        match reviewer.state {
            DescendantState::Live => Status::Waiting,
            DescendantState::Stopped => Status::Refused("the confirmation reviewer stopped"),
            DescendantState::Completed => self.completed(reports, &reviewer.agent),
        }
    }

    pub fn has_new_blocker(&self, capped: &[(&str, &str)]) -> bool {
        capped
            .iter()
            .any(|(id, _)| !self.findings.iter().any(|(known, _)| known == id))
    }

    /// Grant the slot to a review delegated before the instructions arrived.
    /// A candidate present in the cap snapshot must prove its exact scope.
    pub fn adopt_prestarted(
        &mut self,
        lead: &AetherAgentId,
        beneath: &[Descendant],
        reports: &[Report],
        at_cap: Option<&BTreeSet<String>>,
    ) -> Result<bool, &'static str> {
        if self.existing.is_some() {
            return Ok(false);
        }
        assert_ne!(self.base, self.head);
        let direct: Vec<_> = reviewers(lead, beneath).collect();
        let mut candidates = direct.iter().filter(|child| {
            let after_cap = at_cap.is_some_and(|known| !known.contains(child.agent.as_str()));
            let exact = reports
                .iter()
                .any(|report| report.agent == child.agent.as_str() && self.right_scope(report));
            after_cap || exact
        });
        let Some(candidate) = candidates.next() else {
            return Ok(false);
        };
        if candidates.next().is_some() {
            return Err("more than one reviewer followed the capped round");
        }
        let existing = direct
            .iter()
            .filter(|child| child.agent != candidate.agent)
            .map(|child| child.agent.to_string())
            .collect::<BTreeSet<_>>();
        assert!(
            !existing.is_empty(),
            "the capped round already had reviewers"
        );
        self.existing = Some(existing);
        Ok(true)
    }

    pub fn prepare_delivery(
        &mut self,
        lead: &AetherAgentId,
        beneath: &[Descendant],
        capped: &[(&str, &str)],
    ) {
        assert!(self.existing.is_none(), "confirmation is instructed once");
        let existing: BTreeSet<_> = reviewers(lead, beneath)
            .map(|d| d.agent.to_string())
            .collect();
        assert!(
            !existing.is_empty(),
            "the capped round already had reviewers"
        );
        self.existing = Some(existing);
        self.findings.extend(
            capped
                .iter()
                .map(|(id, text)| ((*id).to_owned(), (*text).to_owned())),
        );
        self.findings.sort_unstable();
        self.findings.dedup();
    }

    fn completed(&self, reports: &[Report], agent: &AetherAgentId) -> Status {
        let Some(report) = reports.iter().find(|r| r.agent == agent.as_str()) else {
            return Status::Refused("the confirmation reviewer returned no readable verdict");
        };
        if !self.right_scope(report) {
            return Status::Refused("the confirmation reviewer read a different revision or delta");
        }
        if report.pass != Some(true)
            || self.findings.iter().any(|(id, _)| {
                !report.resolved_findings.contains(id)
                    || report.findings.iter().any(|f| f.id.as_ref() == Some(id))
            })
        {
            return Status::Refused(
                "the confirmation reviewer did not pass and resolve every capped finding",
            );
        }
        if self
            .disputes
            .iter()
            .any(|id| !report.withdrawn_findings.contains(id))
        {
            return Status::Refused(
                "a confirmation must explicitly withdraw each capped finding addressed by an empty dispute commit",
            );
        }
        Status::Passed
    }

    fn right_scope(&self, report: &Report) -> bool {
        report
            .head
            .as_deref()
            .is_some_and(|head| same_commit(head, &self.head))
            && report
                .base
                .as_ref()
                .and_then(Option::as_deref)
                .is_some_and(|base| same_commit(base, &self.base))
    }

    pub async fn tell(
        &self,
        ctx: &DaemonContext,
        stage: &StageRun,
        lead: &AetherAgentId,
    ) -> Result<Option<String>, ArchonError> {
        assert!(
            self.existing.is_some(),
            "the confirmation scope is frozen before delivery"
        );
        let findings: Vec<_> = self
            .findings
            .iter()
            .map(|(id, text)| (id.as_str(), text.as_str()))
            .collect();
        let workspace = ctx.store.lock().await.run(&stage.run)?.workspace;
        let findings = match handoff::findings(&workspace, &findings) {
            Ok(findings) => findings,
            Err(error) => return Ok(Some(error.to_string())),
        };
        let order = super::reviewer_order(&*ctx.store.lock().await, stage)?;
        let mut note = note(&self.base, &self.head, &findings, order);
        if !self.disputes.is_empty() {
            note.insert_str(0, "For each Review-Fix ID addressed only by an empty dispute commit, verify the dispute against the cited text and explicitly give `status: \"withdrawn\"` to pass.\n\n");
        }
        super::rounds::tell(
            ctx,
            lead,
            &note,
            &format!("archon:review-confirm:{}", stage.id),
        )
        .await
    }
}

/// The lead's note for the confirmation read, applying the issued contract.
fn note(base: &str, head: &str, findings: &str, order: ReviewerOrder) -> String {
    assert!(
        !base.is_empty() && !head.is_empty(),
        "the read is a fixed delta"
    );
    let checks = match order {
        ReviewerOrder::Initial { .. } | ReviewerOrder::FixDelta => {
            "Use your contract's fix review order, including the scope line and paired-head evidence."
        }
        ReviewerOrder::BeforeProbes => {
            return legacy_note(base, head, findings, "a `citation` or `evidence`");
        }
        ReviewerOrder::Probes => {
            return legacy_note(
                base,
                head,
                findings,
                "a `citation` and a rerunnable `probe` (else a new one is a follow-up)",
            );
        }
        ReviewerOrder::Inspection => {
            return legacy_note(
                base,
                head,
                findings,
                "a `citation` and either a rerunnable `probe` or a code citation in `evidence` (else a new one is a follow-up)",
            );
        }
    };
    format!(
        "The review reached the cap with fixes committed. Have exactly one reviewer read \
             the fixes from base `{base}` at head `{head}` and verify every finding below. \
             {checks} If it passes, precheck and complete. Report any blockers.\n\n{findings}"
    )
}

fn legacy_note(base: &str, head: &str, findings: &str, grounds: &str) -> String {
    let rule = format!(
        concat!(
            "The review reached the cap with fixes committed. Have exactly one reviewer read ",
            "the fixes from base `{}` at head `{}`. Confirm each ID below as resolved in ",
            "`resolved_findings` or still open by including its `id` in `findings`. Review the ",
            "fix delta for regressions. The reviewer fails only on a defect in the commits ",
            "it reads, or an open finding left unfixed: a new finding in code a pass already ",
            "read is `\"blocking\": false`. A new blocking finding states its concrete ",
            "failure in `failure_scenario`: the input and the wrong result or crash. Each ",
            "blocking finding gives {}. ",
            "If it passes, precheck and complete. Report any blockers.",
        ),
        base, head, grounds
    );
    format!("{rule}\n\n{findings}")
}

pub(super) fn reviewers<'a>(
    lead: &AetherAgentId,
    beneath: &'a [Descendant],
) -> impl Iterator<Item = &'a Descendant> {
    beneath
        .iter()
        .filter(move |d| &d.parent == lead && super::admission::is_reviewer(&d.role))
}

struct Committed {
    base: String,
    head: String,
    trailers: Trailers,
}

#[derive(Default)]
struct Trailers {
    fixes: BTreeSet<String>,
    disputes: BTreeSet<String>,
}

fn committed_fixes(run: &PipelineRun, failed: &str) -> Result<Option<Committed>, ArchonError> {
    let path = &run.workspace;
    if run.branch.is_empty()
        || !path.join(".git").exists()
        || !worktree::head(path)?.is_branch(&run.branch)
    {
        return Ok(None);
    }
    let Some(base) = worktree::commit_id(path, failed)? else {
        return Ok(None);
    };
    let Some(head) = worktree::commit_id(path, "HEAD")? else {
        return Ok(None);
    };
    if base != head && !worktree::is_ancestor(path, &base, &head)? {
        return Ok(None);
    }
    assert_eq!(
        head.len(),
        base.len(),
        "one repository uses one hash algorithm"
    );
    let trailers = if base == head {
        Trailers::default()
    } else {
        let withdrawals_only =
            worktree::stack::tree_of(path, &head)? == worktree::stack::tree_of(path, &base)?;
        confirmation_trailers(path, &base, &head, withdrawals_only)?
    };
    Ok(Some(Committed {
        base,
        head,
        trailers,
    }))
}

fn confirmation_trailers(
    path: &Path,
    base: &str,
    head: &str,
    withdrawals_only: bool,
) -> Result<Trailers, ArchonError> {
    assert_ne!(base, head, "trailers require a later revision");
    assert!(worktree::stack::is_commit_id(base) && worktree::stack::is_commit_id(head));
    let range = format!("{base}..{head}");
    let trailers = worktree::git(
        path,
        &[
            "log",
            "--no-merges",
            "--ancestry-path",
            "--format=%x00%T %P%n%(trailers:key=Review-Fix,valueonly,unfold,separator=%x0a)",
            &range,
            "--",
        ],
    )?;
    let mut ids = Trailers::default();
    for entry in trailers
        .split('\0')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        let mut lines = entry.lines();
        let (tree, parent) = lines
            .next()
            .and_then(|header| header.split_once(' '))
            .expect("git log gives the tree and parent of each descendant");
        let mut trailers = lines.map(str::trim).filter(|id| !id.is_empty()).peekable();
        if trailers.peek().is_none() {
            continue;
        }
        if worktree::stack::tree_of(path, parent)? == tree {
            ids.disputes.extend(trailers.map(str::to_owned));
        } else if !withdrawals_only {
            ids.fixes.extend(trailers.map(str::to_owned));
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::note;
    use archon_pipeline::child_brief::ReviewerOrder;

    /// The confirmation read is told the blocker rule its lead was issued: a citation and a
    /// probe now, a citation or evidence for a lead issued before probes.
    #[test]
    fn the_confirmation_note_states_the_rule_its_lead_was_issued() {
        let findings = "- agt_a:1: racy (citation: `probe` it; probe: {\"command\":\"x\"})";
        let now = note(
            "a".repeat(40).as_str(),
            "b".repeat(40).as_str(),
            findings,
            ReviewerOrder::Probes,
        );
        assert!(
            now.contains("a `citation` and a rerunnable `probe`"),
            "{now}"
        );
        assert!(now.contains("else a new one is a follow-up"), "{now}");
        assert!(now.contains("Have exactly one reviewer read"), "{now}");
        let then = note(
            "a".repeat(40).as_str(),
            "b".repeat(40).as_str(),
            findings,
            ReviewerOrder::BeforeProbes,
        );
        let (rule, listed) = then
            .split_once("\n\n")
            .expect("the findings follow the rule");
        assert!(rule.contains("a `citation` or `evidence`"), "{rule}");
        assert!(!rule.contains("`probe`"), "not its contract's rule: {rule}");
        assert_eq!(listed, findings, "the findings are handed on as given");
    }
}
