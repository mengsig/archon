//! Review rounds end: a re-review's new test gaps are follow-ups, a defect
//! still blocks, and a capped lead is never left waiting on Archon.

use archon_aether::events::{AetherEvent, EventKind};
use archon_aether::wire::TaskResult;
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::run::{RunState, StageRun, StageState, review_tally_key};
use archon_daemon::dispatcher;
use serde_json::{Value, json};

use crate::common::delivery::{change, record};
use crate::common::{Harness, REVIEW_MODEL, git};
use crate::deadline::stop_at_deadline;
use crate::executor::adaptive_item;
use crate::review_rounds::{fail, findings_notes, finish, handle, read_tally, reporter};

fn rounds(tally: &Value) -> usize {
    tally["fails"].as_array().map_or(0, Vec::len)
}

#[tokio::test]
async fn only_an_issued_successor_contract_infers_its_predecessors_resolution() {
    for successor_contract in [false, true] {
        check_inferred_resolution(successor_contract).await;
    }
}

async fn check_inferred_resolution(successor_contract: bool) {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    if successor_contract {
        crate::review_rounds::use_issued_probe_rules(&h, &lead).await;
    }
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
    if !successor_contract {
        assert_owner_refusal(&h, &item).await;
        crate::capped_retry::retried(&h, &item, false).await;
        finish(&h, &fixed, &reviewers).await;
        h.dispatch().await;
        assert_owner_refusal(&h, &item).await;
        return;
    }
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

async fn assert_owner_refusal(h: &Harness, item: &archon_core::queue::QueueItem) {
    let archon_core::queue::QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("a second reviewer cannot implicitly close its predecessor's blocker");
    };
    assert!(error.contains("must verify its own findings"), "{error}");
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
/// did until the stage timed out. The gaps become follow-ups: the defect the
/// second round found is fixed, the third round passes and the change ships.
#[tokio::test]
async fn an_issued_probe_order_keeps_successive_new_test_gaps_as_follow_ups() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    crate::review_rounds::use_issued_probe_rules(&h, &lead).await;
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

    let second = change(&workspace);
    let gap_and_defect = reporter(
        &h,
        &lead,
        json!({
            "verdict": "fail", "head": second["commit"], "base": first["commit"],
            "resolved_findings": [first_id],
            "findings": [
                {"title": "the fix releases the lock twice", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}},
                {"title": "no test for the lock timeout", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
            ]
        }),
    );
    let defect_id = format!("{}:1", gap_and_defect.agent.as_ref().unwrap());
    let first_gap = format!("{}:2", gap_and_defect.agent.as_ref().unwrap());
    handle(&h, &gap_and_defect).await;
    assert_eq!(
        rounds(&read_tally(&h, &lead).await),
        2,
        "the defect is a round"
    );
    let notes = findings_notes(&h);
    let last = notes.last().expect("the open defect is told");
    assert!(last.contains(&defect_id), "{last}");
    assert!(
        !last.contains(&first_gap),
        "a new test gap is no blocker: {last}"
    );

    let third = change(&workspace);
    let gap_only = reporter(
        &h,
        &lead,
        json!({
            "verdict": "fail", "head": third["commit"], "base": second["commit"],
            "resolved_findings": [defect_id],
            "findings": [
                {"title": "no test for a poisoned lock", "blocking": true, "category": "Test-Gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
            ]
        }),
    );
    let second_gap = format!("{}:1", gap_only.agent.as_ref().unwrap());
    handle(&h, &gap_only).await;
    assert_eq!(
        rounds(&read_tally(&h, &lead).await),
        2,
        "a gap adds no round"
    );
    assert_eq!(
        findings_notes(&h).len(),
        notes.len(),
        "nothing is open to tell"
    );

    let reviewers = [whole, gap_and_defect, gap_only].map(|e| e.agent.unwrap());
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
    assert_eq!(findings[&defect_id]["blocking"], true, "{findings}");
}

/// A re-review's new defect blocks, and so does an earlier ID it still
/// lists, whatever category it gives it.
#[tokio::test]
async fn a_defect_or_an_open_earlier_id_in_a_re_review_still_blocks() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    crate::review_rounds::use_issued_probe_rules(&h, &lead).await;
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
    let defect_id = format!("{}:1", still_open.agent.as_ref().unwrap());
    handle(&h, &still_open).await;
    assert_eq!(
        rounds(&read_tally(&h, &lead).await),
        2,
        "the re-review is a round"
    );
    let notes = findings_notes(&h);
    let last = notes.last().unwrap();
    assert!(
        last.contains(&defect_id) && last.contains(&first_id),
        "{last}"
    );
    assert_eq!(stage_of(&h, &lead).await.state, StageState::Running);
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

/// A child Aether lists as completed whose task never settles.
fn never_settling_child(h: &Harness, lead: &StageRun) {
    let parent = lead.aether_agent.as_ref().unwrap();
    let child = h.backend.delegate_as(parent, REVIEW_MODEL, "worker");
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
                summary: "Reviewed".into(),
                structured: Some(verdict.clone()),
                artifacts: Vec::new(),
            },
        },
    }
}

async fn stage_of(h: &Harness, lead: &StageRun) -> StageRun {
    h.ctx.store.lock().await.stage_run(&lead.id).unwrap()
}

async fn write_tally(h: &Harness, lead: &StageRun, tally: &Value) {
    let key = review_tally_key(&lead.id);
    let mut store = h.ctx.store.lock().await;
    store.kv_set(&key, &tally.to_string()).unwrap();
}
