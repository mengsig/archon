//! Review rounds end: a re-review's new test gaps are follow-ups, a defect
//! still blocks, and a capped lead is never left waiting on Archon.

use archon_aether::events::{AetherEvent, EventKind};
use archon_aether::wire::TaskResult;
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::run::RunState;
use archon_core::run::{StageRun, StageState, review_tally_key};
use archon_daemon::{dispatcher, pump};
use archon_pipeline::contract::REVIEW_CAP_WAIT_MINUTES;
use serde_json::{Value, json};

use crate::common::delivery::{change, record};
use crate::common::{Harness, REVIEW_MODEL, git};
use crate::deadline::stop_at_deadline;
use crate::executor::adaptive_item;
use crate::review_rounds::{
    Fixes, Loop, fail, findings_notes, finish, handle, read_tally, reporter,
};

fn rounds(tally: &Value) -> usize {
    tally["fails"].as_array().map_or(0, Vec::len)
}

#[tokio::test]
async fn a_passing_delta_records_the_resolution_of_its_committed_fix() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let first = change(&workspace);
    let failed = fail(
        &h,
        &lead,
        &first["commit"],
        None,
        json!([{"title": "an invalid input panics", "path": "change.txt", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]),
    );
    handle(&h, &failed).await;
    let id = format!("{}:1", failed.agent.as_ref().unwrap());
    std::fs::write(workspace.join("change.txt"), "validated input\n").unwrap();
    git(&workspace, &["add", "change.txt"]);
    git(
        &workspace,
        &[
            "commit",
            "-qm",
            "Validate input",
            "-m",
            &format!("Review-Fix: {id}"),
        ],
    );
    let fixed = record(&workspace);
    let passed = reporter(
        &h,
        &lead,
        json!({
            "verdict": "pass", "head": fixed["commit"], "base": first["commit"], "findings": []
        }),
    );
    handle(&h, &passed).await;
    assert_eq!(findings_notes(&h).len(), 1, "the fix leaves nothing open");

    let reviewers = [failed, passed].map(|event| event.agent.unwrap());
    finish(&h, &fixed, &reviewers).await;
    h.dispatch().await;
    assert!(matches!(
        h.run(&item.id).await.state,
        RunState::Succeeded { .. }
    ));
    let stage = stage_of(&h, &lead).await;
    let review = &stage.structured.unwrap()["review_rounds"];
    assert_eq!(review["findings"][&id]["resolved_in"]["number"], 2);
    assert_eq!(
        review["rounds"][1]["reviews"][0]["inferred_resolutions"],
        json!([id])
    );
}

#[derive(Clone, Copy, Debug)]
enum RejectedFix {
    OtherPath,
    Overwritten,
    WrongId,
    Empty,
    Merge,
    OutsideDelta,
}

fn rejected_fix(workspace: &std::path::Path, id: &str, case: RejectedFix) {
    let trailer = match case {
        RejectedFix::WrongId => "Review-Fix: agt_other:1".to_owned(),
        _ => format!("Review-Fix: {id}"),
    };
    let file = match case {
        RejectedFix::OtherPath => "unrelated.txt",
        _ => "change.txt",
    };
    if matches!(case, RejectedFix::Empty) {
        git(
            workspace,
            &[
                "commit",
                "--allow-empty",
                "-qm",
                "Empty fix",
                "-m",
                &trailer,
            ],
        );
        change(workspace);
        return;
    }
    std::fs::write(workspace.join(file), "validated input\n").unwrap();
    git(workspace, &["add", file]);
    if matches!(case, RejectedFix::Merge) {
        let parent = git(workspace, &["rev-parse", "HEAD"]);
        let tree = git(workspace, &["write-tree"]);
        let side = git(
            workspace,
            &["commit-tree", &tree, "-p", &parent, "-m", "Side fix"],
        );
        let merged = git(
            workspace,
            &[
                "commit-tree",
                &tree,
                "-p",
                &parent,
                "-p",
                &side,
                "-m",
                "Merge fix",
                "-m",
                &trailer,
            ],
        );
        git(workspace, &["update-ref", "HEAD", &merged, &parent]);
        return;
    }
    git(
        workspace,
        &["commit", "-qm", "Validate input", "-m", &trailer],
    );
    if matches!(case, RejectedFix::Overwritten) {
        change(workspace);
    }
}

#[tokio::test]
async fn a_tagged_commit_outside_the_retained_reviewed_fix_keeps_the_blocker_open() {
    for case in [
        RejectedFix::OtherPath,
        RejectedFix::Overwritten,
        RejectedFix::WrongId,
        RejectedFix::Empty,
        RejectedFix::Merge,
        RejectedFix::OutsideDelta,
    ] {
        assert_rejects_fix(case).await;
    }
}

async fn assert_rejects_fix(case: RejectedFix) {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let first = change(&workspace);
    let failed = fail(
        &h,
        &lead,
        &first["commit"],
        None,
        json!([
            {"title": "an invalid input panics", "path": "change.txt", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
        ]),
    );
    handle(&h, &failed).await;
    let id = format!("{}:1", failed.agent.as_ref().unwrap());
    rejected_fix(&workspace, &id, case);
    let base = if matches!(case, RejectedFix::OutsideDelta) {
        let base = record(&workspace)["commit"].clone();
        change(&workspace);
        base
    } else {
        first["commit"].clone()
    };
    let fixed = record(&workspace);
    let passed = reporter(
        &h,
        &lead,
        json!({
            "verdict": "pass", "head": fixed["commit"], "base": base, "findings": []
        }),
    );
    handle(&h, &passed).await;
    let reviewers = [failed, passed].map(|event| event.agent.unwrap());
    finish(&h, &fixed, &reviewers).await;
    h.dispatch().await;
    let RunState::Failed { error, .. } = h.run(&item.id).await.state else {
        panic!("{case:?} must not clear an open blocker");
    };
    assert!(
        error.contains(&format!("Open blocking finding IDs: {id}")),
        "{case:?}: {error}"
    );
    let stage = stage_of(&h, &lead).await;
    assert!(
        stage.structured.unwrap()["review_rounds"]["findings"][&id]["resolved_in"].is_null(),
        "{case:?}"
    );
}

/// Each fix round's re-review finds one more test to ask for, as small models
/// did until the stage timed out. The gaps become follow-ups: the first round's
/// defect is fixed, no gap adds a round and the change ships.
#[tokio::test]
async fn successive_new_test_gaps_converge_as_follow_ups() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let whole = fail(
        &h,
        &lead,
        &first["commit"],
        None,
        json!([{"title": "lock held across await", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]),
    );
    let first_id = format!("{}:1", whole.agent.as_ref().unwrap());
    handle(&h, &whole).await;
    let notes = findings_notes(&h);
    assert!(notes.last().unwrap().contains(&first_id), "{notes:?}");

    let second = change(&workspace);
    let first_gap_only = reporter(
        &h,
        &lead,
        json!({
            "verdict": "fail", "head": second["commit"], "base": first["commit"],
            "resolved_findings": [first_id],
            "findings": [
                {"title": "no test for the lock timeout", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
            ]
        }),
    );
    let first_gap = format!("{}:1", first_gap_only.agent.as_ref().unwrap());
    handle(&h, &first_gap_only).await;

    let third = change(&workspace);
    let gap_only = reporter(
        &h,
        &lead,
        json!({
            "verdict": "fail", "head": third["commit"], "base": second["commit"],
            "findings": [
                {"title": "no test for a poisoned lock", "blocking": true, "category": "Test-Gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
            ]
        }),
    );
    let second_gap = format!("{}:1", gap_only.agent.as_ref().unwrap());
    handle(&h, &gap_only).await;
    assert_eq!(
        rounds(&read_tally(&h, &lead).await),
        1,
        "a gap adds no round"
    );
    assert_eq!(
        findings_notes(&h).len(),
        notes.len(),
        "nothing is open to tell"
    );

    let reviewers = [whole, first_gap_only, gap_only].map(|e| e.agent.unwrap());
    finish(&h, &record(&workspace), &reviewers).await;
    let stage = stage_of(&h, &lead).await;
    assert_eq!(stage.state, StageState::Completed, "the change ships");
    let findings = &stage.structured.unwrap()["review_rounds"]["findings"];
    for gap in [&first_gap, &second_gap] {
        assert_eq!(
            findings[gap]["blocking"], false,
            "{gap} is a follow-up: {findings}"
        );
    }
    assert_eq!(findings[&first_id]["blocking"], true, "{findings}");
}

/// A re-review's new defect blocks, and so does an earlier ID it still
/// lists, whatever category it gives it.
#[tokio::test]
async fn a_defect_or_an_open_earlier_id_in_a_re_review_still_blocks() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let whole = fail(
        &h,
        &lead,
        &first["commit"],
        None,
        json!([{"title": "no test for concurrent writers", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]),
    );
    let first_id = format!("{}:1", whole.agent.as_ref().unwrap());
    handle(&h, &whole).await;
    assert_eq!(
        rounds(&read_tally(&h, &lead).await),
        1,
        "a first read's gap blocks"
    );

    let second = change(&workspace);
    let still_open = reporter(
        &h,
        &lead,
        json!({
            "verdict": "fail", "head": second["commit"], "base": first["commit"],
            "findings": [
                {"title": "deadlock when both writers retry", "blocking": true, "category": "defect", "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}},
                {"title": "writers test still missing", "blocking": true, "category": "test-gap", "id": first_id, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
            ]
        }),
    );
    handle(&h, &still_open).await;
    let tally = read_tally(&h, &lead).await;
    assert_eq!(rounds(&tally), 2, "the re-review is a round");
    let blocking = tally["fails"][1]["findings"].as_array().unwrap();
    assert_eq!(
        blocking.len(),
        2,
        "both the defect and the open ID block: {tally}"
    );
    // The second round caps the review: the lead finishes, then Archon escalates.
    assert!(tally["lead_wait"].is_string(), "{tally}");
    assert_eq!(stage_of(&h, &lead).await.state, StageState::Running);
}

/// Inbox report: a capped lead sat idle for hours instead of finishing.
/// Archon ends the stage itself once the bound passes.
#[tokio::test]
async fn a_capped_lead_that_never_finishes_is_ended() {
    let review = Loop::at_cap(Fixes::OnlyOne).await;
    review.h.dispatch().await;
    assert_eq!(
        review.stage().await.state,
        StageState::Running,
        "within the bound"
    );
    age_lead_wait(&review.h, &review.lead).await;
    review.h.dispatch().await;
    let StageState::Failed { error } = review.stage().await.state else {
        panic!("the sweep ends a stage left waiting");
    };
    assert!(error.starts_with("ESCALATE:"), "{error}");
    assert!(
        error.contains("the lead neither finished nor committed"),
        "{error}"
    );
    assert!(error.contains(&review.new_id), "{error}");
}

/// The capped lead keeps committing its fixes: a commit just before the
/// deadline is progress, so the next sweep starts the bound again.
#[tokio::test]
async fn a_commit_during_the_cap_wait_restarts_the_bound() {
    let review = Loop::at_cap(Fixes::All).await;
    review.h.dispatch().await;
    age_lead_wait(&review.h, &review.lead).await;
    let workspace = review
        .h
        .ctx
        .store
        .lock()
        .await
        .run(&review.lead.run)
        .unwrap()
        .workspace;
    let latest = change(&workspace);

    review.h.dispatch().await;
    assert_eq!(
        review.stage().await.state,
        StageState::Running,
        "a new commit is progress"
    );
    let tally = read_tally(&review.h, &review.lead).await;
    assert_eq!(tally["lead_wait_head"], latest["commit"], "{tally}");
    age_lead_wait(&review.h, &review.lead).await;
    review.h.dispatch().await;
    let StageState::Failed { error } = review.stage().await.state else {
        panic!("with no further commit the bound still ends the stage");
    };
    assert!(
        error.contains("the lead neither finished nor committed"),
        "{error}"
    );
}

/// The run seen on 1.6.5: the capping reviewer's `task.completed` arrives while
/// Aether still lists it live, and its `agent.completed` is never handled. No
/// wait was recorded yet, so only the sweep can still count the capping round.
#[tokio::test]
async fn a_capping_fail_no_event_counted_is_found_by_the_sweep() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let base = change(&workspace)["commit"].clone();
    let blocker = json!([{"title": "first defect", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    handle(&h, &fail(&h, &lead, &base, None, blocker)).await;
    let second = change(&workspace)["commit"].clone();
    let verdict = json!({
        "verdict": "fail", "head": second, "base": base,
        "findings": [{"title": "third defect", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]
    });
    let parent = lead.aether_agent.as_ref().unwrap();
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend.settle_delegated_task(&reviewer, verdict.clone());
    handle(&h, &task_completed(&lead, &reviewer, &verdict)).await;
    assert_eq!(
        rounds(&read_tally(&h, &lead).await),
        1,
        "a live agent is not read"
    );
    h.backend.complete_delegated(&reviewer, verdict);

    h.dispatch().await;

    let tally = read_tally(&h, &lead).await;
    assert_eq!(rounds(&tally), 2);
    assert_eq!(tally["fails"][1]["agent"], reviewer.as_str(), "{tally}");
    assert!(
        tally["lead_wait"].is_string(),
        "the cap waits on the lead: {tally}"
    );
    assert_eq!(stage_of(&h, &lead).await.state, StageState::Running);
}

/// A capping review whose count keeps failing would leave its lead waiting
/// on nothing: past the bound the stage escalates instead.
#[tokio::test]
async fn a_cap_count_that_keeps_failing_ends_the_stage() {
    let (review, third) = Loop::pending_cap(Fixes::None).await;
    let h = &review.h;
    let refuse = || {
        h.backend
            .fail_next_outcome(ArchonError::Unavailable("no delivery receipt".into()));
    };
    refuse();
    let failed = pump::handle_fleet_event(&h.ctx, &third).await;
    assert!(
        matches!(failed, Err(ArchonError::Unavailable(_))),
        "{failed:?}"
    );
    let mut tally = read_tally(h, &review.lead).await;
    assert!(tally["failing_since"].is_string(), "{tally}");
    let minutes = REVIEW_CAP_WAIT_MINUTES + 1;
    tally["failing_since"] = json!(archon_core::now() - chrono::Duration::minutes(minutes));
    write_tally(h, &review.lead, &tally).await;
    refuse();

    h.dispatch().await;

    let StageState::Failed { error } = review.stage().await.state else {
        panic!("a count failing past the bound ends the stage");
    };
    assert!(error.starts_with("ESCALATE:"), "{error}");
    assert!(error.contains("no delivery receipt"), "{error}");
}

/// A count that succeeds on a later try starts no bound.
#[tokio::test]
async fn a_cap_count_that_recovers_forgets_its_failure() {
    let (review, third) = Loop::pending_cap(Fixes::None).await;
    let h = &review.h;
    h.backend
        .fail_next_outcome(ArchonError::Unavailable("no delivery receipt".into()));
    assert!(pump::handle_fleet_event(&h.ctx, &third).await.is_err());
    h.dispatch().await;
    let tally = read_tally(h, &review.lead).await;
    assert!(tally["failing_since"].is_null(), "{tally}");
    assert!(tally["lead_wait"].is_string(), "{tally}");
}

/// archond died after saving the cap's stop and before stopping the agent:
/// the sweep stops it, even while a child's result cannot be read.
#[tokio::test]
async fn a_saved_stop_that_never_reached_the_stage_is_issued_by_the_sweep() {
    for unreadable in [false, true] {
        let review = Loop::at_cap(Fixes::None).await;
        if unreadable {
            never_settling_child(&review.h, &review.lead);
        }
        let mut tally = read_tally(&review.h, &review.lead).await;
        let kept = tally.as_object_mut().unwrap();
        for wait in ["lead_wait", "lead_wait_head"] {
            kept.remove(wait);
        }
        tally["stopped"] = json!("ESCALATE: the review reached the cap");
        write_tally(&review.h, &review.lead, &tally).await;

        review.h.dispatch().await;

        let StageState::Failed { error } = review.stage().await.state else {
            panic!("the saved stop is issued (unreadable child: {unreadable})");
        };
        assert!(error.starts_with("ESCALATE:"), "{error}");
    }
}

/// A child whose result never comes, read before or after the capping fail of
/// any role: no later verdict is read past it, and the stage ends with the bound.
#[tokio::test]
async fn an_unreadable_child_never_leaves_a_capped_lead_waiting() {
    for (before, role, counted) in [
        (true, "reviewer", 2),
        (true, "worker", 2),
        (false, "reviewer", 3),
    ] {
        let (h, lead, base) = two_failed_rounds().await;
        if before {
            never_settling_child(&h, &lead);
        }
        let third = third_fail(&h, &lead, &base, role).await;
        if !before {
            never_settling_child(&h, &lead);
        }

        let blocked = pump::handle_fleet_event(&h.ctx, &third).await;

        assert!(
            matches!(blocked, Err(ArchonError::Unavailable(_))),
            "{blocked:?}"
        );
        assert_eq!(rounds(&read_tally(&h, &lead).await), counted);
        assert_ends_after_the_bound(&h, &lead, "has not settled").await;
    }
}

/// A tally an earlier archond saved without reports reads them again first:
/// one that never comes back ends the stage too.
#[tokio::test]
async fn an_unreadable_backfill_never_leaves_a_capped_lead_waiting() {
    let (h, lead, base) = two_failed_rounds().await;
    let mut tally = read_tally(&h, &lead).await;
    let first = tally["fails"][0]["agent"].as_str().unwrap();
    h.backend
        .unsettle_delegated(&AetherAgentId::parse(first).unwrap());
    tally.as_object_mut().unwrap().remove("reports");
    write_tally(&h, &lead, &tally).await;
    let third = third_fail(&h, &lead, &base, "reviewer").await;

    assert!(pump::handle_fleet_event(&h.ctx, &third).await.is_err());

    assert_eq!(rounds(&read_tally(&h, &lead).await), 2);
    assert_ends_after_the_bound(&h, &lead, "has not settled").await;
}

/// Short of the cap an unreadable child starts no bound.
#[tokio::test]
async fn an_unreadable_child_far_from_the_cap_ends_nothing() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    never_settling_child(&h, &lead);

    let swept = dispatcher::dispatch_once(&h.ctx).await;

    assert!(
        matches!(swept, Err(ArchonError::Unavailable(_))),
        "{swept:?}"
    );
    let tally = h.kv(&review_tally_key(&lead.id)).await;
    assert!(
        tally.is_none_or(|t| !t.contains("failing_since")),
        "no bound runs"
    );
    assert_eq!(stage_of(&h, &lead).await.state, StageState::Running);
}

/// A lead whose two rounds were counted, and the head the second one failed.
async fn two_failed_rounds() -> (Harness, StageRun, Value) {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let base = fail_two_rounds(&h, &lead).await;
    (h, lead, base)
}

/// Count two failed rounds of `lead`, returning the head the second one failed.
async fn fail_two_rounds(h: &Harness, lead: &StageRun) -> Value {
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let mut base = Value::Null;
    for title in ["first defect", "second defect"] {
        let head = change(&workspace)["commit"].clone();
        let blocker = json!([{"title": title, "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
        let earlier = (!base.is_null()).then_some(&base);
        handle(h, &fail(h, lead, &head, earlier, blocker)).await;
        base = head;
    }
    assert_eq!(rounds(&read_tally(h, lead).await), 2);
    base
}

/// A lead resumed by an archond that did not record its earlier children, two rounds in.
async fn two_failed_rounds_on_an_unrecorded_resume() -> (Harness, StageRun, Value) {
    let (h, lead) = unrecorded_resume().await;
    let base = fail_two_rounds(&h, &lead).await;
    (h, lead, base)
}

async fn unrecorded_resume() -> (Harness, StageRun) {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let first = h.running().await.remove(0);
    stop_at_deadline(&h, &first, true).await;
    let lead = h.running().await.remove(0);
    assert_ne!(first.id, lead.id);
    assert_eq!(first.aether_agent, lead.aether_agent, "the same lead");
    let mut tally = read_tally(&h, &lead).await;
    let recorded = tally.as_object_mut().unwrap().remove("earlier");
    assert!(recorded.is_some(), "this archond records them");
    write_tally(&h, &lead, &tally).await;
    (h, lead)
}

/// Its re-review's event arrives before that of the reviewer it cites.
#[tokio::test]
async fn an_unrecorded_resume_reads_a_cited_reviewer_first_whatever_the_event_order() {
    let (h, lead) = unrecorded_resume().await;
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace)["commit"].clone();
    let blocker = json!([{"title": "first defect", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let earlier = fail(&h, &lead, &first, None, blocker);
    let earlier_id = format!("{}:1", earlier.agent.as_ref().unwrap());
    let second = change(&workspace)["commit"].clone();
    let later = reporter(
        &h,
        &lead,
        json!({"verdict": "fail", "head": second, "base": first,
            "resolved_findings": [earlier_id],
            "findings": [{"title": "no test", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]}),
    );

    assert!(pump::handle_fleet_event(&h.ctx, &later).await.is_err());
    handle(&h, &later).await;

    let tally = read_tally(&h, &lead).await;
    assert_eq!(rounds(&tally), 1, "{tally}");
    assert_eq!(tally["reports"][1]["pass"], true, "{tally}");
}

/// Only its event names such a lead's capping reviewer, still listed live then:
/// the sweep reads it once it settles.
#[tokio::test]
async fn an_unrecorded_resume_counts_a_reviewer_its_event_found_live() {
    let (mut h, lead, base) = two_failed_rounds_on_an_unrecorded_resume().await;
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let head = change(&workspace)["commit"].clone();
    let verdict = json!({"verdict": "fail", "head": head, "base": base,
        "findings": [{"title": "third defect", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]});
    let parent = lead.aether_agent.as_ref().unwrap();
    let child = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend.settle_delegated_task(&child, verdict.clone());
    handle(&h, &task_completed(&lead, &child, &verdict)).await;
    assert_eq!(rounds(&read_tally(&h, &lead).await), 2);

    h.backend.complete_delegated(&child, verdict);
    // A fresh run table: this pass counts the stage again at once.
    h.restart();
    h.dispatch().await;

    assert_eq!(rounds(&read_tally(&h, &lead).await), 3);
}

/// Its unreadable capping reviewer holds back a later one, and the bound ends the stage.
#[tokio::test]
async fn an_unrecorded_resume_with_an_unreadable_reviewer_is_ended() {
    let (mut h, lead, base) = two_failed_rounds_on_an_unrecorded_resume().await;
    let third = third_fail(&h, &lead, &base, "reviewer").await;
    h.backend.unsettle_delegated(third.agent.as_ref().unwrap());
    assert!(pump::handle_fleet_event(&h.ctx, &third).await.is_err());
    let later = third_fail(&h, &lead, &base, "reviewer").await;

    assert!(pump::handle_fleet_event(&h.ctx, &later).await.is_err());

    assert_eq!(rounds(&read_tally(&h, &lead).await), 2, "none read past it");
    h.restart();
    assert_ends_after_the_bound(&h, &lead, "has not settled").await;
}

/// The capping fail of a new commit after `base`, its event not handled.
async fn third_fail(h: &Harness, lead: &StageRun, base: &Value, role: &str) -> AetherEvent {
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let head = change(&workspace)["commit"].clone();
    let verdict = json!({
        "verdict": "fail", "head": head, "base": base,
        "findings": [{"title": "third defect", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]
    });
    let parent = lead.aether_agent.as_ref().unwrap();
    let child = h.backend.delegate_as(parent, REVIEW_MODEL, role);
    h.backend.complete_delegated(&child, verdict.clone());
    task_completed(lead, &child, &verdict)
}

/// Age the failing count past the bound: the next sweep ends the stage.
pub(crate) async fn assert_ends_after_the_bound(h: &Harness, lead: &StageRun, why: &str) {
    let mut tally = read_tally(h, lead).await;
    assert!(tally["failing_since"].is_string(), "{tally}");
    let minutes = REVIEW_CAP_WAIT_MINUTES + 1;
    tally["failing_since"] = json!(archon_core::now() - chrono::Duration::minutes(minutes));
    write_tally(h, lead, &tally).await;
    h.dispatch().await;
    let StageState::Failed { error } = stage_of(h, lead).await.state else {
        panic!("a count failing past the bound ends the stage");
    };
    assert!(error.starts_with("ESCALATE:"), "{error}");
    assert!(error.contains(why), "{error}");
}

/// A child Aether lists as completed whose task never settles.
fn never_settling_child(h: &Harness, lead: &StageRun) {
    let parent = lead.aether_agent.as_ref().unwrap();
    let child = h.backend.delegate(parent, REVIEW_MODEL);
    h.backend.unsettle_delegated(&child);
}

fn task_completed(lead: &StageRun, reviewer: &AetherAgentId, verdict: &Value) -> AetherEvent {
    AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: lead.aether_agent.clone(),
        run: None,
        kind: EventKind::TaskCompleted {
            result: TaskResult {
                summary: crate::common::reviewer_summary(verdict).into(),
                structured: Some(verdict.clone()),
                artifacts: Vec::new(),
            },
        },
    }
}

async fn stage_of(h: &Harness, lead: &StageRun) -> StageRun {
    h.ctx.store.lock().await.stage_run(&lead.id).unwrap()
}

/// Move the cap's wait on the lead past the bound, as if it had sat idle.
pub(crate) async fn age_lead_wait(h: &Harness, lead: &StageRun) {
    let mut tally = read_tally(h, lead).await;
    assert!(
        tally["lead_wait"].is_string(),
        "the cap waits on the lead: {tally}"
    );
    let minutes = archon_pipeline::contract::REVIEW_CAP_WAIT_MINUTES + 1;
    let since = archon_core::now() - chrono::Duration::minutes(minutes);
    tally["lead_wait"] = json!(since);
    write_tally(h, lead, &tally).await;
}

async fn write_tally(h: &Harness, lead: &StageRun, tally: &Value) {
    let key = review_tally_key(&lead.id);
    let mut store = h.ctx.store.lock().await;
    store.kv_set(&key, &tally.to_string()).unwrap();
}

/// Aether still listed the reviewer live when its event came, so only the sweep
/// reads it: the lead is still owed its finding IDs, until a send is taken.
#[tokio::test]
async fn a_sub_cap_fail_only_the_sweep_reads_still_tells_the_lead() {
    let mut h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let head = change(&workspace)["commit"].clone();
    let blocker = json!([{"title": "first defect", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let missed = fail(&h, &lead, &head, None, blocker);
    let id = format!("{}:1", missed.agent.unwrap());
    h.backend
        .fail_next_message(ArchonError::Unavailable("no delivery receipt".into()));

    assert!(dispatcher::dispatch_once(&h.ctx).await.is_err());
    assert!(findings_notes(&h).is_empty(), "the send was not taken");
    for pass in ["retried", "not repeated"] {
        h.restart();
        h.dispatch().await;
        let notes = findings_notes(&h);
        assert_eq!(notes.len(), 1, "{pass}: {notes:?}");
        assert!(notes[0].contains(&id), "{notes:?}");
    }
}

/// With Aether unable to list children, nothing shows whether the reviewer of
/// an event was the capping one: one round short, that is bounded too.
#[tokio::test]
async fn an_unlistable_capping_review_never_leaves_the_lead_waiting() {
    let (mut h, lead, base) = two_failed_rounds().await;
    let third = third_fail(&h, &lead, &base, "reviewer").await;
    let unlisted = || {
        h.backend
            .fail_next_descendants(ArchonError::Unavailable("no child list".into()));
    };
    unlisted();
    unlisted();
    assert!(pump::handle_fleet_event(&h.ctx, &third).await.is_err());

    h.restart();
    for _ in 0..2 {
        h.backend
            .fail_next_descendants(ArchonError::Unavailable("no child list".into()));
    }
    assert_ends_after_the_bound(&h, &lead, "no child list").await;
}
