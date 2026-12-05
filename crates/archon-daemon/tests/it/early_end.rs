//! A lead that ends its task without its stage result is resumed once, warm,
//! in the same agent; a second early end falls to the cold retry. A passing
//! review a lead left on record still counts for the attempt after it.

use crate::capped_retry::{lead_agent, strict_item};
use crate::common;

use archon_core::aether_ids::AetherAgentId;
use archon_core::ports::{AgentBackend, DescendantState};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::executor;
use common::delivery::{pass_by, record, shipped_by, verdict_on};
use common::{Harness, REVIEW_MODEL, git};
use serde_json::{Value, json};

/// How the error of an early end starts, as Archon records it.
const ENDED: &str = "The lead ended its task without its stage result";

/// A completion in prose alone: no stage result.
fn prose_only() -> StageOutcome {
    StageOutcome::Completed {
        summary: "I reviewed the change and it is ready.".into(),
        structured: None,
    }
}

fn missing_output(output: &str) -> Value {
    json!({
        "title": format!("missing {output}"),
        "blocking": true,
        "citation": "return every output",
        "probe": {"command": "cargo test outputs", "expected": output, "observed": "missing"},
    })
}

/// The first lead commits a change its three whole-change reviewers pass,
/// then ends its task in prose; returns the lead, its reviewers and the head.
async fn reviewed_then_ended(h: &Harness) -> (StageRun, Vec<AetherAgentId>, Value) {
    let lead = h.running().await.remove(0);
    let agent = lead_agent(&lead);
    let reviewers: Vec<AetherAgentId> = (0..3)
        .map(|_| h.backend.delegate(&agent, REVIEW_MODEL))
        .collect();
    let built = shipped_by(h, &lead, "the reviewed head", json!({})).await;
    for reviewer in &reviewers {
        h.backend
            .complete_delegated(reviewer, verdict_on(&built, "pass"));
    }
    let head = verdict_on(&built, "pass")["head"].clone();
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    (lead, reviewers, head)
}

/// The resumed lead's agent ends its turn with `outcome`.
async fn resumed_ends(h: &Harness, agent: &AetherAgentId, outcome: StageOutcome) {
    h.backend.answer(agent, outcome);
    executor::turn_ended(&h.ctx, agent).await.expect("turn end");
    h.dispatch().await;
}

/// Both early ends of the first attempt, then the cold lead of attempt 2.
pub(crate) async fn cold_after_two_early_ends(
    h: &Harness,
) -> (StageRun, Vec<AetherAgentId>, Value) {
    let (first, reviewers, head) = reviewed_then_ended(h).await;
    resumed_ends(h, &lead_agent(&first), prose_only()).await;
    let cold = h.running().await.remove(0);
    assert_eq!(cold.attempt, 2, "the cold retry is the next attempt");
    assert_ne!(lead_agent(&cold), lead_agent(&first), "a fresh lead");
    (cold, reviewers, head)
}

/// The first lead's `earlier` reviewers pass one head whole and one more passes the fix
/// after it, then both early ends: the cold lead, the earlier reviewers and the last.
pub(crate) async fn cold_after_a_fix_one_reviewer_read(
    h: &Harness,
    earlier: usize,
) -> (StageRun, Vec<AetherAgentId>, AetherAgentId) {
    let first = h.running().await.remove(0);
    let agent = lead_agent(&first);
    let reviewers: Vec<AetherAgentId> = (0..earlier)
        .map(|_| h.backend.delegate(&agent, REVIEW_MODEL))
        .collect();
    let built = shipped_by(h, &first, "the reviewed head", json!({})).await;
    for reviewer in &reviewers {
        h.backend
            .complete_delegated(reviewer, verdict_on(&built, "pass"));
    }
    let fixed = shipped_by(h, &first, "the fix", json!({})).await;
    let last = h.backend.delegate(&agent, REVIEW_MODEL);
    let mut delta = verdict_on(&fixed, "pass");
    delta["base"] = verdict_on(&built, "pass")["head"].clone();
    h.backend.complete_delegated(&last, delta);
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    resumed_ends(h, &agent, prose_only()).await;
    let cold = h.running().await.remove(0);
    assert_eq!(cold.attempt, 2, "the cold retry is the next attempt");
    let sorts_last = reviewers.iter().all(|one| one.as_str() < last.as_str());
    assert!(sorts_last, "the fix's reader sorts after the others");
    (cold, reviewers, last)
}

/// As many of `lead`'s reviewers as `readers` pass its first commit, which the lead then
/// amends away: the commit that replaced it.
async fn amended_after_passes(h: &Harness, lead: &StageRun, readers: usize) -> Value {
    assert!(readers >= 1, "an amended-away commit was read");
    let agent = lead_agent(lead);
    let before = h.backend.delegate(&agent, REVIEW_MODEL);
    let replaced = shipped_by(h, lead, "the first try", json!({})).await;
    let passed = verdict_on(&replaced, "pass");
    h.backend.complete_delegated(&before, passed.clone());
    for _ in 1..readers {
        let also = h.backend.delegate(&agent, REVIEW_MODEL);
        h.backend.complete_delegated(&also, passed.clone());
    }
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let amend = [
        "commit",
        "--quiet",
        "--amend",
        "--allow-empty",
        "-m",
        "Change it again",
    ];
    git(&workspace, &amend);
    let head = json!(git(&workspace, &["rev-parse", "HEAD"]));
    assert_ne!(head, passed["head"], "the reviewed commit is amended away");
    head
}

/// One reviewer of the first lead passed a commit since amended away, `passing` passed the
/// head that replaced it whole and one failed that head with a blocker. Then both early
/// ends: the cold lead, the passing reviewers and the one that failed.
pub(crate) async fn cold_after_an_amend_and_a_standing_fail(
    h: &Harness,
    passing: usize,
) -> (StageRun, Vec<AetherAgentId>, AetherAgentId) {
    let first = h.running().await.remove(0);
    let agent = lead_agent(&first);
    let head = amended_after_passes(h, &first, 1).await;
    let reviewers: Vec<AetherAgentId> = (0..passing)
        .map(|_| h.backend.delegate(&agent, REVIEW_MODEL))
        .collect();
    for reviewer in &reviewers {
        let pass = json!({"verdict": "pass", "head": head, "findings": []});
        h.backend.complete_delegated(reviewer, pass);
    }
    let failed = h.backend.delegate(&agent, REVIEW_MODEL);
    let blocker = missing_output("tail");
    let fail = json!({"verdict": "fail", "head": head, "findings": [blocker]});
    h.backend.complete_delegated(&failed, fail);
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    resumed_ends(h, &agent, prose_only()).await;
    let cold = h.running().await.remove(0);
    assert_eq!(cold.attempt, 2, "the cold retry is the next attempt");
    assert_ne!(lead_agent(&cold), agent, "a fresh lead");
    (cold, reviewers, failed)
}

/// One reviewer of the first lead passed a commit since amended away, `whole` passed the
/// head that replaced it whole and `after` each passed the fix after that as a delta. Then
/// both early ends: the cold lead, the whole-change readers and the fix's readers.
pub(crate) async fn cold_after_an_amend_and_a_fix_many_read(
    h: &Harness,
    (whole, after): (usize, usize),
) -> (StageRun, Vec<AetherAgentId>, Vec<AetherAgentId>) {
    let first = h.running().await.remove(0);
    let agent = lead_agent(&first);
    let reviewed = amended_after_passes(h, &first, 1).await;
    let delegated = |count: usize| -> Vec<AetherAgentId> {
        (0..count)
            .map(|_| h.backend.delegate(&agent, REVIEW_MODEL))
            .collect()
    };
    let anchors = delegated(whole);
    for reviewer in &anchors {
        let pass = json!({"verdict": "pass", "head": reviewed, "findings": []});
        h.backend.complete_delegated(reviewer, pass);
    }
    let fixed = shipped_by(h, &first, "the fix", json!({})).await;
    let readers = delegated(after);
    for reviewer in &readers {
        let mut delta = verdict_on(&fixed, "pass");
        delta["base"] = reviewed.clone();
        h.backend.complete_delegated(reviewer, delta);
    }
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    resumed_ends(h, &agent, prose_only()).await;
    let cold = h.running().await.remove(0);
    assert_eq!(cold.attempt, 2, "the cold retry is the next attempt");
    assert_ne!(lead_agent(&cold), agent, "a fresh lead");
    (cold, anchors, readers)
}

/// One reviewer of the first lead passed a commit since amended away and one passed the
/// head that replaced it whole. Eleven then passed the fix after it as a delta, and two
/// more read that fix from the merge base: whole-change reads that name a base. Then both
/// early ends: the cold lead and its three whole-change readers, their IDs sorting last.
pub(crate) async fn cold_after_reads_of_a_fix_from_the_merge_base(
    h: &Harness,
) -> (StageRun, Vec<AetherAgentId>) {
    let first = h.running().await.remove(0);
    let agent = lead_agent(&first);
    let reviewed = amended_after_passes(h, &first, 1).await;
    let workspace = h.ctx.store.lock().await.run(&first.run).unwrap().workspace;
    let fork = json!(git(&workspace, &["merge-base", "HEAD", "main"]));
    assert_ne!(fork, reviewed, "the change starts before its first commit");
    let delegated = |count: usize| -> Vec<AetherAgentId> {
        (0..count)
            .map(|_| h.backend.delegate(&agent, REVIEW_MODEL))
            .collect()
    };
    let mut whole = delegated(1);
    let pass = json!({"verdict": "pass", "head": reviewed, "findings": []});
    h.backend.complete_delegated(&whole[0], pass);
    let fixed = shipped_by(h, &first, "the fix", json!({})).await;
    let deltas = delegated(11);
    let from_fork = delegated(2);
    for (reviewer, base) in
        (deltas.iter().map(|one| (one, &reviewed))).chain(from_fork.iter().map(|one| (one, &fork)))
    {
        let mut read = verdict_on(&fixed, "pass");
        read["base"] = base.clone();
        h.backend.complete_delegated(reviewer, read);
    }
    whole.extend(from_fork);
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    resumed_ends(h, &agent, prose_only()).await;
    let cold = h.running().await.remove(0);
    assert_eq!(cold.attempt, 2, "the cold retry is the next attempt");
    (cold, whole)
}

/// Three reviewers of the first lead passed its first head whole and a fourth failed it
/// with a blocker; a fifth passed the commit after it, which changes no file, as the fix.
/// Then both early ends: the cold lead, the three that passed and the first head.
pub(crate) async fn cold_after_a_fail_the_next_commit_s_reader_answered(
    h: &Harness,
) -> (StageRun, Vec<AetherAgentId>, String) {
    let first = h.running().await.remove(0);
    crate::review_rounds::use_issued_probe_rules(h, &first).await;
    let agent = lead_agent(&first);
    let built = shipped_by(h, &first, "the reviewed head", json!({})).await;
    let reviewed = verdict_on(&built, "pass")["head"].clone();
    let passing: Vec<AetherAgentId> = (0..3)
        .map(|_| h.backend.delegate(&agent, REVIEW_MODEL))
        .collect();
    for reviewer in &passing {
        h.backend
            .complete_delegated(reviewer, verdict_on(&built, "pass"));
    }
    let failed = h.backend.delegate(&agent, REVIEW_MODEL);
    let blocker = missing_output("tail");
    let fail = json!({"verdict": "fail", "head": reviewed, "findings": [blocker]});
    h.backend.complete_delegated(&failed, fail);
    let workspace = h.ctx.store.lock().await.run(&first.run).unwrap().workspace;
    let unchanged = ["commit", "--quiet", "--allow-empty", "-m", "Keep the tail"];
    git(&workspace, &unchanged);
    let fixed = git(&workspace, &["rev-parse", "HEAD"]);
    let last = h.backend.delegate(&agent, REVIEW_MODEL);
    let answer = json!({"verdict": "pass", "head": fixed, "base": reviewed, "findings": [],
        "resolved_findings": [format!("{failed}:1")]});
    h.backend.complete_delegated(&last, answer);
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    resumed_ends(h, &agent, prose_only()).await;
    let cold = h.running().await.remove(0);
    assert_eq!(cold.attempt, 2, "the cold retry is the next attempt");
    let reviewed = reviewed.as_str().expect("a commit id").to_owned();
    (cold, passing, reviewed)
}

/// Three reviewers of `lead` pass its first head whole, then one reviewer passes each of
/// `fixes` commits after it as a delta from the commit before; `amended` more passed a
/// commit since amended away. The first head and the last.
async fn fixes_each_read_from_the_one_before(
    h: &Harness,
    lead: &StageRun,
    fixes: usize,
    amended: usize,
) -> (Value, Value) {
    let agent = lead_agent(lead);
    let start = match amended {
        0 => {
            let built = shipped_by(h, lead, "the reviewed head", json!({})).await;
            verdict_on(&built, "pass")["head"].clone()
        }
        readers => amended_after_passes(h, lead, readers).await,
    };
    for _ in 0..3 {
        let reviewer = h.backend.delegate(&agent, REVIEW_MODEL);
        let pass = json!({"verdict": "pass", "head": start, "findings": []});
        h.backend.complete_delegated(&reviewer, pass);
    }
    let mut reviewed = start.clone();
    for fix in 0..fixes {
        let fixed = shipped_by(h, lead, &format!("fix {fix}"), json!({})).await;
        let mut delta = verdict_on(&fixed, "pass");
        delta["base"] = reviewed;
        reviewed = delta["head"].clone();
        let reviewer = h.backend.delegate(&agent, REVIEW_MODEL);
        h.backend.complete_delegated(&reviewer, delta);
    }
    assert_eq!(start == reviewed, fixes == 0, "each fix moves the head");
    (start, reviewed)
}

/// The first lead's review is [`fixes_each_read_from_the_one_before`]. Then both early
/// ends: the cold lead.
pub(crate) async fn cold_after_fixes_each_read_from_the_one_before(
    h: &Harness,
    fixes: usize,
    amended: usize,
) -> StageRun {
    let first = h.running().await.remove(0);
    let agent = lead_agent(&first);
    fixes_each_read_from_the_one_before(h, &first, fixes, amended).await;
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    resumed_ends(h, &agent, prose_only()).await;
    let cold = h.running().await.remove(0);
    assert_eq!(cold.attempt, 2, "the cold retry is the next attempt");
    assert_ne!(lead_agent(&cold), agent, "a fresh lead");
    cold
}

/// Beside a pass since amended away, `fixes` commits were each read from the one before,
/// and a last reviewer read the final head from the first, which three passed whole. Then
/// both early ends: the cold lead and that last reviewer, its ID sorting after the others.
pub(crate) async fn cold_after_fixes_one_reviewer_also_read_together(
    h: &Harness,
    fixes: usize,
) -> (StageRun, AetherAgentId) {
    let first = h.running().await.remove(0);
    let agent = lead_agent(&first);
    let (start, end) = fixes_each_read_from_the_one_before(h, &first, fixes, 1).await;
    let together = h.backend.delegate(&agent, REVIEW_MODEL);
    let pass = json!({"verdict": "pass", "head": end, "base": start, "findings": []});
    h.backend.complete_delegated(&together, pass);
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    resumed_ends(h, &agent, prose_only()).await;
    let cold = h.running().await.remove(0);
    assert_eq!(cold.attempt, 2, "the cold retry is the next attempt");
    assert_ne!(lead_agent(&cold), agent, "a fresh lead");
    (cold, together)
}

/// One reviewer of the first lead passed a commit since amended away; ten passed the head
/// that replaced it whole and one failed it with a blocker. Of the fix after it, one read
/// the whole change and one the delta, which alone says the blocker is resolved. Then both
/// early ends: the cold lead, the reviewer that failed and the one that answered it.
pub(crate) async fn cold_after_an_amend_and_a_fail_one_delta_answered(
    h: &Harness,
) -> (StageRun, AetherAgentId, AetherAgentId) {
    let first = h.running().await.remove(0);
    crate::review_rounds::use_issued_probe_rules(h, &first).await;
    let agent = lead_agent(&first);
    let reviewed = amended_after_passes(h, &first, 1).await;
    for _ in 0..10 {
        let reviewer = h.backend.delegate(&agent, REVIEW_MODEL);
        let pass = json!({"verdict": "pass", "head": reviewed, "findings": []});
        h.backend.complete_delegated(&reviewer, pass);
    }
    let failed = h.backend.delegate(&agent, REVIEW_MODEL);
    let blocker = missing_output("tail");
    let fail = json!({"verdict": "fail", "head": reviewed, "findings": [blocker]});
    h.backend.complete_delegated(&failed, fail);
    let fixed = shipped_by(h, &first, "the fix", json!({})).await;
    let whole = h.backend.delegate(&agent, REVIEW_MODEL);
    h.backend
        .complete_delegated(&whole, verdict_on(&fixed, "pass"));
    let answer = h.backend.delegate(&agent, REVIEW_MODEL);
    let mut delta = verdict_on(&fixed, "pass");
    delta["base"] = reviewed.clone();
    delta["resolved_findings"] = json!([format!("{failed}:1")]);
    h.backend.complete_delegated(&answer, delta);
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    resumed_ends(h, &agent, prose_only()).await;
    let cold = h.running().await.remove(0);
    assert_eq!(cold.attempt, 2, "the cold retry is the next attempt");
    assert_ne!(lead_agent(&cold), agent, "a fresh lead");
    (cold, failed, answer)
}

/// A failed whole-change reviewer needs a different delta to answer each blocker.
/// Two later whole-change passes of that commit make an alternative to naming the fail.
pub(crate) async fn cold_after_separately_answered_blockers(
    h: &Harness,
) -> (StageRun, AetherAgentId, AetherAgentId) {
    use archon_pipeline::review::MAX_NAMED_REVIEWERS;

    let stage = h.running().await.remove(0);
    crate::review_rounds::use_issued_probe_rules(h, &stage).await;
    let agent = lead_agent(&stage);
    let start = amended_after_passes(h, &stage, MAX_NAMED_REVIEWERS).await;
    let failed = h.backend.delegate(&agent, REVIEW_MODEL);
    let findings: Vec<_> = (1..=MAX_NAMED_REVIEWERS)
        .map(|n| missing_output(&format!("output {n}")))
        .collect();
    let fail = json!({"verdict": "fail", "head": start, "findings": findings});
    h.backend.complete_delegated(&failed, fail);
    for _ in 0..2 {
        let reader = h.backend.delegate(&agent, REVIEW_MODEL);
        assert!(
            failed < reader,
            "the fail ranks before the alternative whole reads"
        );
        h.backend.complete_delegated(
            &reader,
            json!({"verdict": "pass", "head": start, "findings": []}),
        );
    }
    let fixed = shipped_by(h, &stage, "the fix", json!({})).await;
    let final_reader = h.backend.delegate(&agent, REVIEW_MODEL);
    let pass = verdict_on(&fixed, "pass");
    h.backend.complete_delegated(&final_reader, pass.clone());
    for n in 1..=MAX_NAMED_REVIEWERS {
        let reader = h.backend.delegate(&agent, REVIEW_MODEL);
        let mut delta = pass.clone();
        delta["base"] = start.clone();
        delta["resolved_findings"] = json!([format!("{failed}:{n}")]);
        h.backend.complete_delegated(&reader, delta);
    }
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    resumed_ends(h, &agent, prose_only()).await;
    let cold = h.running().await.remove(0);
    assert_ne!(
        lead_agent(&cold),
        agent,
        "the new lead carries the earlier review"
    );
    (cold, failed, final_reader)
}

fn recorded_reviewers(structured: &Value) -> Vec<String> {
    let review = &structured["review"];
    let mut found: Vec<String> = serde_json::from_value(review["reviewer_agents"].clone())
        .unwrap_or_else(|e| panic!("{e}: {review}"));
    found.sort();
    found
}

fn sorted(agents: &[AetherAgentId]) -> Vec<String> {
    let mut agents: Vec<String> = agents.iter().map(ToString::to_string).collect();
    agents.sort();
    agents
}

async fn succeeded(h: &Harness, item: &QueueItem) {
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

#[tokio::test]
async fn an_early_end_resumes_the_same_lead_once_not_a_cold_retry() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (first, reviewers, _) = reviewed_then_ended(&h).await;
    let agent = lead_agent(&first);
    assert!(
        h.backend.requests()[0].keep,
        "a ship-record lead outlives its task"
    );

    let resumed = h.running().await.remove(0);
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent");
    assert!(
        h.backend.woken().is_empty(),
        "a parked lead is told, not woken"
    );
    assert_ne!(resumed.id, first.id);
    assert_eq!(
        (resumed.attempt, resumed.aether_agent.as_ref()),
        (first.attempt, Some(&agent))
    );
    let told = h.backend.resumed_with(&resumed);
    assert!(told.contains("resumed you once"), "{told}");
    let ended = h.ctx.store.lock().await.stage_run(&first.id).unwrap();
    let StageState::Failed { error } = &ended.state else {
        panic!("the early end is recorded: {:?}", ended.state)
    };
    assert!(error.starts_with(ENDED), "{error}");
    assert!(error.contains("it is ready"), "keeps what it said: {error}");

    // Its reviews stand: the same head ships on them, with no new reviewer.
    let workspace = h.ctx.store.lock().await.run(&first.run).unwrap().workspace;
    let mut finished = record(&workspace);
    finished["review"] = pass_by(&reviewers)["review"].clone();
    let done = StageOutcome::Completed {
        summary: "finished".into(),
        structured: Some(finished),
    };
    resumed_ends(&h, &agent, done).await;
    succeeded(&h, &item).await;
    let stored = h.ctx.store.lock().await.stage_run(&resumed.id).unwrap();
    let found = recorded_reviewers(stored.structured.as_ref().unwrap());
    assert_eq!(found, sorted(&reviewers), "the attempt's own reviews");
}

#[tokio::test]
async fn a_second_early_end_falls_back_to_the_cold_retry() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, _, _) = cold_after_two_early_ends(&h).await;

    assert_eq!(h.backend.requests().len(), 2, "one fresh agent");
    assert!(h.state(&item.id).await.is_active(), "the item goes on");
    let stages = h.stages(&item.id).await;
    let ended = stages
        .iter()
        .filter(|s| matches!(&s.state, StageState::Failed { error } if error.starts_with(ENDED)))
        .count();
    assert_eq!(ended, 1, "only the first early end is resumed: {stages:?}");
    assert!(
        stages.iter().filter(|s| s.attempt == 1).count() == 2,
        "the first attempt and its one warm resume: {stages:?}"
    );
    assert_eq!(cold.state, StageState::Running);
}

/// The cold lead ships the head the first lead's reviewers passed, naming them:
/// nothing is reviewed again.
#[tokio::test]
async fn an_unchanged_head_with_a_passing_review_on_record_is_not_reviewed_again() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, reviewers, head) = cold_after_two_early_ends(&h).await;
    let workspace = h.ctx.store.lock().await.run(&cold.run).unwrap().workspace;
    let mut same = record(&workspace);
    assert_eq!(same["commit"], head, "the head is unchanged");
    same["review"] = pass_by(&reviewers)["review"].clone();
    let done = StageOutcome::Completed {
        summary: "shipped the reviewed head".into(),
        structured: Some(same),
    };
    h.settle_running(|_| done.clone()).await;
    h.dispatch().await;

    succeeded(&h, &item).await;
    let stored = h.ctx.store.lock().await.stage_run(&cold.id).unwrap();
    let found = recorded_reviewers(stored.structured.as_ref().unwrap());
    assert_eq!(found, sorted(&reviewers), "the reviews on record stand");
    assert_eq!(h.backend.requests().len(), 2, "no reviewer was asked again");
}

/// The cold lead commits past the reviewed head: one delta read of its new
/// commits ships it, beside the three whole reads on record.
#[tokio::test]
async fn a_changed_head_ships_on_a_delta_review_of_the_new_commits() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, reviewers, head) = cold_after_two_early_ends(&h).await;
    let delta = h.backend.delegate(&lead_agent(&cold), REVIEW_MODEL);
    let built = shipped_by(
        &h,
        &cold,
        "one more fix",
        pass_by(std::slice::from_ref(&delta)),
    )
    .await;
    let mut verdict = verdict_on(&built, "pass");
    verdict["base"] = head;
    h.backend.complete_delegated(&delta, verdict);
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;

    succeeded(&h, &item).await;
    let stored = h.ctx.store.lock().await.stage_run(&cold.id).unwrap();
    let found = recorded_reviewers(stored.structured.as_ref().unwrap());
    let all: Vec<AetherAgentId> = reviewers.iter().cloned().chain([delta]).collect();
    assert_eq!(
        found,
        sorted(&all),
        "the whole reads on record and the delta"
    );
}

/// The cold lead commits past the reviewed head and names no new reviewer:
/// the reads on record do not cover its commits, so nothing ships.
#[tokio::test]
async fn a_changed_head_without_a_review_of_the_new_commits_is_refused() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, reviewers, _) = cold_after_two_early_ends(&h).await;
    let built = shipped_by(&h, &cold, "unreviewed fix", pass_by(&reviewers)).await;
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;

    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Succeeded { .. }),
        "an unreviewed commit never ships: {state:?}"
    );
    let stored = h.ctx.store.lock().await.stage_run(&cold.id).unwrap();
    let check = stored.structured.as_ref().map(|s| s["review"].clone());
    assert!(
        check.is_some_and(|review| review.get("reviewer_agents").is_none()),
        "no review is on record: {stored:?}"
    );
}

/// The lead that ended early is gone when its resume comes: its early end
/// settles as sent, and the record repair follows with a fresh agent.
#[tokio::test]
async fn an_early_end_its_lead_cannot_be_told_of_takes_the_record_repair() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let first = h.running().await.remove(0);
    // Aether loses the lead as its task ends, before Archon can tell it.
    h.backend.kill(&lead_agent(&first));
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;

    let repair = h.running().await.remove(0);
    assert_eq!(repair.attempt, 2, "the record repair is the next attempt");
    assert_ne!(lead_agent(&repair), lead_agent(&first), "a fresh lead");
    let requests = h.backend.requests();
    assert_eq!(requests.len(), 2, "one fresh agent");
    let objective = &requests[1].objective;
    assert!(
        objective.contains("Archon record repair: attempt 1"),
        "{objective}"
    );
    let unresumed: Vec<StageRun> = h
        .stages(&item.id)
        .await
        .into_iter()
        .filter(|s| s.attempt == 1 && s.id != first.id)
        .collect();
    let [unresumed] = unresumed.as_slice() else {
        panic!("one warm resume was reserved: {unresumed:?}")
    };
    assert_eq!(unresumed.state, StageState::Completed, "settled as sent");
    assert!(unresumed.aether_agent.is_none(), "no agent took it");
}

/// The resumed lead hands in a whole record that still says it is
/// `unfinished`: the slot's one warm resume is spent, so nothing ships and the
/// record repair, told the work is unfinished, follows with a fresh agent.
#[tokio::test]
async fn an_unfinished_record_after_the_warm_resume_never_ships() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (first, reviewers, _) = reviewed_then_ended(&h).await;
    let resumed = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&first.run).unwrap().workspace;
    let mut unfinished = record(&workspace);
    unfinished["review"] = pass_by(&reviewers)["review"].clone();
    unfinished["unfinished"] = json!(true);
    let half = StageOutcome::Completed {
        summary: "most of it is done".into(),
        structured: Some(unfinished),
    };
    resumed_ends(&h, &lead_agent(&first), half).await;

    let state = h.state(&item.id).await;
    assert!(state.is_active(), "the item goes on: {state:?}");
    let repair = h.running().await.remove(0);
    assert_eq!(repair.attempt, 2, "the record repair is the next attempt");
    assert_ne!(lead_agent(&repair), lead_agent(&first), "a fresh lead");
    let objective = &h.backend.requests()[1].objective;
    assert!(
        objective.contains("says its work is unfinished") && objective.contains("most of it"),
        "{objective}"
    );
    let ended = h.ctx.store.lock().await.stage_run(&resumed.id).unwrap();
    assert_eq!(ended.state, StageState::Completed, "settled as sent");
}

/// The lead that ended early cannot be told to go on, and a reviewer it
/// delegated still runs: its whole tree is stopped, and the record repair
/// starts only once nothing it delegated is live.
#[tokio::test]
async fn an_unresumed_early_end_stops_the_lead_and_what_it_delegated() {
    let h = Harness::new().await;
    strict_item(&h).await;
    let first = h.running().await.remove(0);
    let lead = lead_agent(&first);
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.kill(&lead);
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;

    assert!(
        h.backend.cancelled().contains(&lead),
        "the lead's tree is cancelled: {:?}",
        h.backend.cancelled()
    );
    let key = format!("descendant_stop:{}", first.id);
    assert!(h.kv(&key).await.is_some(), "the stop is owed while it runs");
    assert!(h.running().await.is_empty(), "nothing starts beside it");
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent yet");

    h.backend.end_delegated(&reviewer, DescendantState::Stopped);
    h.dispatch().await;
    assert!(h.kv(&key).await.is_none(), "the stop is done");
    let repair = h.running().await.remove(0);
    assert_eq!(repair.attempt, 2, "the record repair follows");
    assert_eq!(h.backend.requests().len(), 2, "one fresh agent");
}

/// The model of the lead that ended early is retired before its resume is
/// issued: no other model takes over its context, so its early end settles
/// as sent, its tree is stopped and the record repair follows with a fresh agent.
#[tokio::test]
async fn an_early_end_whose_lead_model_is_retired_takes_the_record_repair() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let first = h.running().await.remove(0);
    let lead = lead_agent(&first);
    let retired = h.backend.requests()[0].choice.model.clone();
    let catalog = common::catalog::default_models();
    let listed = catalog.models().iter().map(|m| m.model.clone());
    let left: Vec<_> = listed.filter(|model| *model != retired).collect();
    h.set_catalog(common::catalog::untiered(left)).await;
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    h.dispatch().await;

    assert!(h.backend.cancelled().contains(&lead), "the lead is stopped");
    let unresumed: Vec<StageRun> = h
        .stages(&item.id)
        .await
        .into_iter()
        .filter(|s| s.attempt == 1 && s.id != first.id)
        .collect();
    let [unresumed] = unresumed.as_slice() else {
        panic!("one warm resume was reserved: {unresumed:?}")
    };
    assert_eq!(unresumed.state, StageState::Completed, "settled as sent");
    assert!(unresumed.aether_agent.is_none(), "no agent took it");
    let state = h.state(&item.id).await;
    assert!(state.is_active(), "the item goes on: {state:?}");
    let repair = h.running().await.remove(0);
    assert_eq!(repair.attempt, 2, "the record repair is the next attempt");
    assert_ne!(lead_agent(&repair), lead, "a fresh lead");
}

/// A catalog of every model but the one the item's first lead, `stage`'s, runs.
pub(crate) async fn retire_model_of(h: &Harness, stage: &StageRun) {
    assert_eq!(stage.attempt, 1, "the first lead");
    let retired = h.backend.requests()[0].choice.model.clone();
    let catalog = common::catalog::default_models();
    let listed = catalog.models().iter().map(|m| m.model.clone());
    let left: Vec<_> = listed.filter(|model| *model != retired).collect();
    assert!(!left.is_empty(), "another model is left to run the repair");
    h.set_catalog(common::catalog::untiered(left)).await;
}

/// A `direct` item, dispatched: one leaf lead, no review, owes the ship record.
async fn direct_item(h: &Harness) -> QueueItem {
    common::delivery::add_origin(h);
    let request = common::enqueue_request(
        common::REPO_NAME,
        "direct",
        "a leaf change",
        Default::default(),
    );
    let reply = (h
        .cli(archon_core::protocol::Request::Enqueue(request))
        .await)
        .expect("enqueue");
    let archon_core::protocol::Reply::Item(item) = reply else {
        panic!("enqueue replies with the item: {reply:?}")
    };
    h.dispatch().await;
    item
}

/// A leaf lead outlives its task only for its warm resume. When its model is retired
/// before the resume, nothing else ends it: it is stopped before the repair starts.
#[tokio::test]
async fn an_unresumed_leaf_lead_is_stopped_before_its_repair() {
    let h = Harness::new().await;
    let item = direct_item(&h).await;
    let first = h.running().await.remove(0);
    let lead = lead_agent(&first);
    let request = h.backend.requests().remove(0);
    assert!(request.leaf && request.keep, "a leaf lead Aether keeps");
    retire_model_of(&h, &first).await;
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    h.dispatch().await;

    assert!(
        h.backend.cancelled().contains(&lead),
        "the leaf lead is stopped"
    );
    assert!(h.state(&item.id).await.is_active(), "the item goes on");
    let repair = h.running().await.remove(0);
    assert_eq!(repair.attempt, 2, "the record repair is the next attempt");
    assert_ne!(lead_agent(&repair), lead, "a fresh lead");
}

/// Aether accepts the cancel of an unresumed leaf lead while that lead still runs:
/// the repair shares its worktree, so it starts only once the lead has ended.
#[tokio::test]
async fn a_repair_waits_for_an_unresumed_leaf_lead_that_is_slow_to_end() {
    let h = Harness::new().await;
    direct_item(&h).await;
    let first = h.running().await.remove(0);
    let lead = lead_agent(&first);
    retire_model_of(&h, &first).await;
    h.backend.cancel_slowly(&lead);
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    h.dispatch().await;

    let key = format!("descendant_stop:{}", first.id);
    assert!(h.backend.cancelled().contains(&lead), "its cancel is taken");
    assert!(h.backend.is_live(&lead).await.unwrap(), "yet it still runs");
    assert!(h.kv(&key).await.is_some(), "so its stop stays owed");
    assert!(h.running().await.is_empty(), "no repair beside it");
    assert_eq!(h.backend.requests().len(), 1, "no fresh agent yet");

    h.backend.kill(&lead);
    h.dispatch().await;
    assert!(h.kv(&key).await.is_none(), "the stop is done once it ended");
    let repair = h.running().await.remove(0);
    assert_eq!(repair.attempt, 2, "the record repair follows");
    assert_ne!(lead_agent(&repair), lead, "a fresh lead");
}

/// A lead hands in a record saying its work is unfinished, and its model is retired
/// before the warm resume: the repair lead is told to finish the work, not that it is done.
#[tokio::test]
async fn an_unresumed_unfinished_early_end_tells_the_repair_to_finish_the_work() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let first = h.running().await.remove(0);
    retire_model_of(&h, &first).await;
    let unfinished = shipped_by(&h, &first, "half of it", json!({"unfinished": true})).await;
    h.settle_running(|_| unfinished.clone()).await;
    h.dispatch().await;
    h.dispatch().await;

    assert!(h.state(&item.id).await.is_active(), "the item goes on");
    let repair = h.running().await.remove(0);
    assert_eq!(repair.attempt, 2, "the record repair is the next attempt");
    let requests = h.backend.requests();
    let objective = &requests.last().expect("the repair").objective;
    assert!(objective.contains("finish what is left"), "{objective}");
    assert!(
        !objective.contains("finished its work"),
        "not a record-only repair: {objective}"
    );
}

/// A reviewer the lead delegated before it ended early failed the head with a
/// blocker. The warm resume goes on with the same attempt, so a record naming
/// only the other reviewers' passes is refused: the blocker still stands.
#[tokio::test]
async fn a_blocker_found_before_the_early_end_stands_after_the_warm_resume() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let first = h.running().await.remove(0);
    let agent = lead_agent(&first);
    let blocking = h.backend.delegate(&agent, REVIEW_MODEL);
    let passing: Vec<AetherAgentId> = (0..3)
        .map(|_| h.backend.delegate(&agent, REVIEW_MODEL))
        .collect();
    let built = shipped_by(&h, &first, "the reviewed head", json!({})).await;
    let mut fail = verdict_on(&built, "fail");
    fail["findings"] = json!([missing_output("tail")]);
    h.backend.complete_delegated(&blocking, fail);
    for reviewer in &passing {
        h.backend
            .complete_delegated(reviewer, verdict_on(&built, "pass"));
    }
    h.settle_running(|_| prose_only()).await;
    h.dispatch().await;
    let resumed = h.running().await.remove(0);
    assert_eq!(
        resumed.aether_agent.as_ref(),
        Some(&agent),
        "the warm resume"
    );

    let workspace = h.ctx.store.lock().await.run(&first.run).unwrap().workspace;
    let mut finished = record(&workspace);
    finished["review"] = pass_by(&passing)["review"].clone();
    let done = StageOutcome::Completed {
        summary: "finished".into(),
        structured: Some(finished),
    };
    resumed_ends(&h, &agent, done).await;

    let branch = h.run(&item.id).await.branch;
    let origin = common::delivery::origin_of(&h);
    assert_eq!(
        common::delivery::pushed(&origin, &branch),
        None,
        "nothing ships"
    );
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the review is refused: {:?}", h.state(&item.id).await);
    };
    let stands = format!("reviewer {blocking} failed the change at");
    assert!(error.contains(&stands), "{error}");
}
