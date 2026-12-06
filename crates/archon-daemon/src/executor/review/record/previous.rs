use std::collections::{BTreeMap, BTreeSet};

use archon_core::catalog::StageKind;
use archon_core::error::ArchonError;
use archon_core::id::StageRunId;
use archon_core::run::{PipelineRun, StageRun};
use archon_pipeline::contract;
use archon_pipeline::review::DeltaHistory;
use archon_queue::Store;
use serde_json::Value;

use super::{Finding, Rounds, reopen_unproven};
use crate::executor::review::handoff;

pub(in crate::executor::review) fn prior_findings(
    store: &Store,
    stage: &StageRun,
) -> Result<Vec<Finding>, ArchonError> {
    Ok(previous(store, stage)?.map_or_else(Vec::new, |p| p.findings))
}

/// The blocking finding IDs an earlier attempt of `stage`'s own run handed it still open;
/// those of earlier runs are on the gate's list, by the reads it carries.
pub(in crate::executor::review) fn same_run_blockers(
    store: &Store,
    stage: &StageRun,
) -> Result<BTreeSet<String>, ArchonError> {
    let attempts = store.stage_runs(&stage.run)?;
    assert!(
        attempts.iter().any(|s| s.id == stage.id),
        "the run lists its stage"
    );
    let Some(mut prior) = findings_before(store, &attempts, stage, true)? else {
        return Ok(BTreeSet::new());
    };
    reopen_unproven(
        &store.run(&stage.run)?.workspace,
        "HEAD",
        &mut prior.findings,
    )?;
    Ok(prior
        .findings
        .into_iter()
        .filter(|f| f.blocking && f.is_open())
        .map(|f| f.id)
        .collect())
}

pub(super) struct Prior {
    stage: StageRunId,
    head: Option<String>,
    pub(super) findings: Vec<Finding>,
    record: Value,
    delta_history: Option<DeltaHistory>,
}

impl Prior {
    pub(super) fn history(&self) -> DeltaHistory {
        if let Some(history) = &self.delta_history {
            return history.clone();
        }
        let saved = |key: &str| {
            self.record
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let mut history = DeltaHistory {
            first_reviewed: saved("first_reviewed_head"),
            first_failed: saved("first_failed_head"),
            ..DeltaHistory::default()
        };
        let rounds = self.record.get("rounds").and_then(Value::as_array);
        for round in rounds.into_iter().flatten() {
            let Some(head) = round.get("head").and_then(Value::as_str) else {
                continue;
            };
            let reviews = round.get("reviews").and_then(Value::as_array);
            for review in reviews.into_iter().flatten() {
                match review.get("verdict").and_then(Value::as_str) {
                    Some("pass") => history.record(head, false),
                    Some("fail") => history.record(head, true),
                    _ => {}
                }
            }
        }
        history
    }
}

pub(super) fn previous(store: &Store, stage: &StageRun) -> Result<Option<Prior>, ArchonError> {
    let run = store.run(&stage.run)?;
    let current = store.stage_runs(&run.id)?;
    if let Some(prior) = findings_before(store, &current, stage, true)? {
        return Ok(Some(prior));
    }
    let runs = store.runs_for_item(&run.item)?;
    let earlier = runs
        .iter()
        .take_while(|r| r.id != run.id)
        .collect::<Vec<_>>();
    let same_branch = |r: &&PipelineRun| r.branch == run.branch && r.workspace == run.workspace;
    for earlier in earlier.into_iter().rev().filter(same_branch) {
        let stages = store.stage_runs(&earlier.id)?;
        if let Some(prior) = findings_before(store, &stages, stage, false)? {
            return Ok(Some(prior));
        }
    }
    Ok(None)
}

fn findings_before(
    store: &Store,
    stages: &[StageRun],
    stage: &StageRun,
    same_run: bool,
) -> Result<Option<Prior>, ArchonError> {
    // The early end a warm resume goes on from: its reports go on in this stage's tally.
    let resumed_from = |c: &StageRun| {
        same_run
            && c.ended_early()
            && c.attempt == stage.attempt
            && c.aether_agent.is_some()
            && c.aether_agent == stage.aether_agent
    };
    let earlier = stages.iter().rev().filter(|candidate| {
        candidate.stage_id == stage.stage_id
            && candidate.fan_index == stage.fan_index
            && (!same_run || (candidate.started_at, &candidate.id) < (stage.started_at, &stage.id))
            && candidate.state.is_terminal()
            && !resumed_from(candidate)
    });
    for candidate in earlier {
        assert_ne!(stage.id, candidate.id);
        assert_eq!(stage.run == candidate.run, same_run);
        if let Some(prior) = read_prior(store, candidate)? {
            return Ok(Some(prior));
        }
    }
    Ok(None)
}

fn review_record(stage: &StageRun) -> Option<&Value> {
    stage
        .structured
        .as_ref()
        .and_then(|s| s.get("review_rounds"))
}

fn read_prior(store: &Store, stage: &StageRun) -> Result<Option<Prior>, ArchonError> {
    let Some(record) = review_record(stage).filter(|r| r.get("findings").is_some()) else {
        return Ok(None);
    };
    assert!(stage.state.is_terminal());
    let found: BTreeMap<String, Finding> = serde_json::from_value(record["findings"].clone())?;
    let mut findings: Vec<_> = found.into_values().collect();
    restore_resolution_heads(store, &stage.id, &mut findings)?;
    let head = record
        .get("rounds")
        .and_then(Value::as_array)
        .and_then(|rounds| rounds.last())
        .and_then(|r| r.get("head"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let delta_history: Option<DeltaHistory> = record
        .get("delta_history")
        .map(|history| serde_json::from_value(history.clone()))
        .transpose()?;
    let head = delta_history
        .as_ref()
        .and_then(|history| history.latest_reviewed.clone())
        .or(head);
    Ok(Some(Prior {
        stage: stage.id.clone(),
        head,
        findings,
        record: record.clone(),
        delta_history,
    }))
}

pub(in crate::executor::review) fn restore_resolution_heads<'a>(
    store: &Store,
    stage: &StageRunId,
    findings: impl IntoIterator<Item = &'a mut Finding>,
) -> Result<(), ArchonError> {
    let mut records = BTreeMap::new();
    let mut item_stages = None;
    for finding in findings
        .into_iter()
        .filter(|f| !f.is_open() && f.resolved_head.is_none())
    {
        assert!(!finding.id.is_empty());
        if let Some(agent) = &finding.resolved_by {
            if item_stages.is_none() {
                let source = store.stage_run(stage)?;
                let item = store.run(&source.run)?.item;
                item_stages = Some(store.stage_runs_for_item(&item)?);
            }
            let stages = item_stages
                .as_deref()
                .expect("legacy carried resolutions need prior stages");
            finding.resolved_head = carried_resolution_head(stages, agent);
        } else if let Some(at) = &finding.resolved_in {
            let record = match records.entry(&at.stage) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let id = StageRunId::parse(&at.stage)?;
                    let record = match store.stage_run(&id) {
                        Ok(source) => review_record(&source).cloned(),
                        Err(ArchonError::NotFound(_)) => None,
                        Err(error) => return Err(error),
                    };
                    entry.insert(record)
                }
            };
            if at.number == 0 {
                return Err(ArchonError::Corrupt(format!(
                    "review finding {} names resolution round zero in stage {}",
                    finding.id, at.stage
                )));
            }
            finding.resolved_head = saved_rounds(record.as_ref())
                .find(|round| round["number"].as_u64() == Some(at.number as u64))
                .and_then(|round| round["head"].as_str())
                .map(str::to_owned);
        }
    }
    Ok(())
}

fn saved_rounds(record: Option<&Value>) -> impl Iterator<Item = &Value> {
    record
        .and_then(|r| r["rounds"].as_array())
        .into_iter()
        .flatten()
}

fn carried_resolution_head(stages: &[StageRun], agent: &str) -> Option<String> {
    assert!(!agent.is_empty());
    let mut heads = stages
        .iter()
        .flat_map(|stage| saved_rounds(review_record(stage)))
        .filter(|round| {
            round["reviews"].as_array().is_some_and(|reviews| {
                reviews.iter().any(|review| {
                    review["agent"].as_str() == Some(agent)
                        && matches!(review["verdict"].as_str(), Some("pass" | "fail"))
                })
            })
        })
        .map(|round| round["head"].as_str());
    let head = heads.next()?.filter(|head| !head.is_empty())?;
    heads
        .all(|other| other == Some(head))
        .then(|| head.to_owned())
}

pub(in crate::executor) struct PriorHandoff {
    pub text: String,
    pub file: Option<handoff::FindingsFile>,
}

/// The open findings an earlier attempt hands `stage`'s agent, with the rule its reviewer
/// follows: `issued` is the contract that agent holds (`None`: no longer stored, read as now).
pub(in crate::executor) fn prior_handoff(
    store: &Store,
    stage: &StageRun,
    (delegates_review, issued): (bool, Option<&str>),
    replacing: Option<&StageRun>,
) -> Result<Option<PriorHandoff>, ArchonError> {
    if stage.only_reviews == Some(true)
        || (!delegates_review && stage.kind != Some(StageKind::Review))
    {
        return Ok(None);
    }
    let prior = if let Some(replaced) = replacing
        && let Some(prior) = read_prior(store, replaced)?
    {
        Some(prior)
    } else {
        previous(store, stage)?
    };
    let Some(mut prior) = prior else {
        return Ok(None);
    };
    assert_ne!(stage.id, prior.stage);
    let workspace = store.run(&stage.run)?.workspace;
    reopen_unproven(&workspace, "HEAD", &mut prior.findings)?;
    let scoped = delegates_review && issued.is_some_and(contract::has_fix_review_order);
    let findings: Vec<_> = prior
        .findings
        .iter()
        .filter(|finding| finding.is_open() && (!scoped || finding.blocking))
        .map(|finding| (finding.id.as_str(), finding.description.as_str()))
        .collect();
    if findings.is_empty() {
        return Ok(None);
    }
    let mut objective = "\n\n## Open findings from the previous review\n\n".to_owned();
    if let Some(head) = prior.head.as_deref() {
        objective.push_str(&format!(
            "The last review read `{head}`. Review the new delta if that head is still an ancestor.\n"
        ));
    }
    if scoped && let Some(first) = prior.history().comparison_head() {
        objective.push_str(&format!(
            "Use `{first}` as the first head for paired evidence.\n"
        ));
    }
    if delegates_review {
        objective.push_str(
            "Give the next reviewer this list or its file path and the instructions below.\n",
        );
    }
    objective.push_str(&handoff_rule(delegates_review, issued));
    let (list, file) = handoff::prepare(&findings);
    objective.push_str("\n\n");
    objective.push_str(&list);
    Ok(Some(PriorHandoff {
        text: objective,
        file,
    }))
}

/// What the reviewer of a handoff returns. Only a delegated review under an `issued`
/// contract stating the probe rule records a new blocker lacking a citation or probe as a
/// follow-up; a standalone review stage's own verdict never demotes one.
fn handoff_rule(delegates_review: bool, issued: Option<&str>) -> String {
    if delegates_review && issued.is_some_and(contract::has_fix_review_order) {
        return "Use your contract's fix review order for this delta.".to_owned();
    }
    let probes = delegates_review && !issued.is_some_and(contract::issued_before_probes);
    let mut rule = HANDOFF_RULE.to_owned();
    if probes {
        rule.push(' ');
        if issued.is_some_and(contract::admits_inspection) {
            use archon_pipeline::child_brief::{
                BLOCKER_CITATION, BLOCKER_PROBE, DEMOTION_RULE, INSPECTION_RULE,
            };
            rule.push_str(
                &[
                    BLOCKER_CITATION,
                    BLOCKER_PROBE,
                    INSPECTION_RULE,
                    DEMOTION_RULE,
                ]
                .join(" "),
            );
        } else {
            rule.push_str(PROBE_DEMOTION);
        }
    }
    assert!(
        rule.starts_with("Return confirmed fixes"),
        "the rule opens the same"
    );
    assert_eq!(
        rule.contains("`probe`"),
        probes,
        "only a probe contract asks for one"
    );
    rule
}

const HANDOFF_RULE: &str = "Return confirmed fixes in `resolved_findings`: each the ID string, or an object with that `id` and an optional `status` of `\"resolved\"`, `\"withdrawn\"` (a disputed finding it does not uphold) or `\"open\"`; notes beside it are not read. List each finding still open again in `findings` under its `id`: an ID listed there, or given `\"open\"` in any entry, stays open. A reviewer fails only on a defect in the commits it reads, or an open finding left unfixed: a new finding in code a pass already read is `\"blocking\": false`. A new blocking finding states its concrete failure in `failure_scenario`: the input and the wrong result or crash. Every blocking finding, an upheld one included, gives `citation` (a verbatim quote of the request, or a spec or doc line with its path) or `evidence` (a test name, command output or code line).";

const PROBE_DEMOTION: &str = "A new blocking finding gives both `citation` and `probe` (`{\"command\", \"expected\", \"observed\"}`, all filled, a probe the lead can rerun), else Archon records it as a follow-up.";

pub(super) fn update_previous(
    mut previous: Prior,
    stage: &StageRun,
    rounds: &Rounds<'_>,
) -> Option<(StageRunId, Value)> {
    assert_ne!(stage.id, previous.stage);
    let first = rounds.rounds.first()?;
    let last = previous
        .record
        .get_mut("rounds")?
        .as_array_mut()?
        .last_mut()?;
    let reviews = last.get_mut("reviews")?.as_array_mut()?;
    let mut changed = false;
    for review in reviews {
        let ids = review.get("finding_ids").and_then(Value::as_array);
        let Some(ids) = ids.filter(|ids| !ids.is_empty()) else {
            continue;
        };
        let resolved = ids
            .iter()
            .all(|id| id.as_str().is_some_and(|id| first.resolved.contains(id)));
        review["next_round_resolved"] = Value::Bool(resolved);
        changed = true;
    }
    changed.then_some((previous.stage, previous.record))
}

#[cfg(test)]
mod handoff_rule_tests {
    use super::{PROBE_DEMOTION, handoff_rule};
    use archon_pipeline::contract::PROBE_RULE;

    /// The probe demotion is stated only to a delegated review whose lead was issued it.
    #[test]
    fn the_handoff_states_the_probe_demotion_only_where_it_applies() {
        let section = |rule: &str| format!("intro\n## Review on record\n- {rule}\n## Deadline\n");
        let now = section(PROBE_RULE);
        let then = section("Archon refuses a blocker with neither.");
        let quoted = format!("{then}## Learned advice\n- \"{PROBE_RULE}\"\n");
        assert!(handoff_rule(true, Some(&now)).ends_with(PROBE_DEMOTION));
        assert!(
            handoff_rule(true, None).ends_with(PROBE_DEMOTION),
            "unknown reads as now"
        );
        for (delegates, issued) in [
            (true, Some(&then)),
            (true, Some(&quoted)),
            (false, Some(&now)),
        ] {
            let rule = handoff_rule(delegates, issued.map(String::as_str));
            assert!(!rule.contains(PROBE_DEMOTION), "{delegates} {issued:?}");
            assert!(rule.contains("gives `citation`"), "{rule}");
        }
    }
}
