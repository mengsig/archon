//! A reviewer's pass that names blockers in its prose stands only when it resolves every
//! one open before it by ID: as given, carried into a retry, or handed on within a run.

use std::path::{Path, PathBuf};

use archon_aether::events::AetherEvent;
use archon_core::aether_ids::AetherAgentId;
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::pump;
use serde_json::{Value, json};

use crate::common::delivery::{change, record};
use crate::common::{Harness, REVIEW_MODEL};
use crate::executor::adaptive_item;
use crate::review_convergence::assert_ends_after_the_bound;
use crate::review_rounds::{
    fail, finish, handle, read_tally, reporter, retry_on_branch_of, use_issued_probe_rules,
};

const FIXED: &str = "Verdict: PASS. The blocker was fixed.";

/// A passing re-review of `head` from `base`, saying `FIXED` and resolving `resolved`.
async fn says_fixed(
    h: &Harness,
    lead: &StageRun,
    (head, base): (&Value, &Value),
    resolved: &[String],
) -> AetherAgentId {
    let verdict = json!({"verdict": "pass", "head": head, "base": base,
        "findings": [], "resolved_findings": resolved});
    let event = reporter(h, lead, verdict.clone());
    let reviewer = event.agent.clone().unwrap();
    h.backend.complete_delegated_with(
        &reviewer,
        StageOutcome::Completed {
            summary: FIXED.into(),
            structured: Some(verdict),
        },
    );
    handle(h, &event).await;
    reviewer
}

/// A whole read failing `head` with two blockers; its reviewer and their IDs.
async fn two_blockers(h: &Harness, lead: &StageRun, head: &Value) -> (AetherAgentId, [String; 2]) {
    let findings = json!([
        {"title": "missing null check", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}},
        {"title": "lock held across await", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
    ]);
    let event = fail(h, lead, head, None, findings);
    handle(h, &event).await;
    let reviewer = event.agent.unwrap();
    let ids = [format!("{reviewer}:1"), format!("{reviewer}:2")];
    (reviewer, ids)
}

/// Use the probe-era contract for the legacy review cases.
async fn led() -> (Harness, archon_core::queue::QueueItem, StageRun, PathBuf) {
    let (h, item, lead, workspace) = lead_with_fix_order().await;
    use_issued_probe_rules(&h, &lead).await;
    (h, item, lead, workspace)
}

async fn lead_with_fix_order() -> (Harness, archon_core::queue::QueueItem, StageRun, PathBuf) {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let run = h.ctx.store.lock().await.run(&lead.run).unwrap();
    assert_eq!(run.item, item.id);
    assert!(run.workspace.is_absolute());
    (h, item, lead, run.workspace)
}

async fn stage_of(h: &Harness, lead: &StageRun) -> StageRun {
    h.ctx.store.lock().await.stage_run(&lead.id).unwrap()
}

/// Why the gate left the review `lead` claimed with `reviewers` unverified, if it did.
async fn refusal(
    h: &Harness,
    lead: &StageRun,
    workspace: &Path,
    reviewers: &[AetherAgentId],
) -> Option<String> {
    finish(h, &record(workspace), reviewers).await;
    let stage = stage_of(h, lead).await;
    assert_eq!(stage.state, StageState::Completed);
    let review = &stage.structured.expect("a review record")["review"];
    assert!(review.is_object(), "the lead claimed a review: {review}");
    review["unverified"].as_str().map(str::to_owned)
}

/// Run one fails the change and has a re-review resolve the first `resolved` of the two
/// blockers. A retry's delta pass resolves the rest, read from that re-review's head if it
/// resolved both, and from the failed head (the only one it can anchor on) if it did not.
async fn carried_into_a_retry(resolved: usize) -> (Option<String>, [String; 2]) {
    let (h, item, lead, workspace) = led().await;
    let first = change(&workspace);
    let (_, ids) = two_blockers(&h, &lead, &first["commit"]).await;
    let second = change(&workspace);
    let heads = (&second["commit"], &first["commit"]);
    says_fixed(&h, &lead, heads, &ids[..resolved]).await;
    h.settle_running(|_| StageOutcome::Failed {
        error: "ran out of time".into(),
        infra: false,
    })
    .await;
    retry_on_branch_of(&h, &item).await;
    let retried = h.running().await.remove(0);
    use_issued_probe_rules(&h, &retried).await;
    assert_ne!(lead.run, retried.run, "a retry is a new run");
    assert_ne!(lead.aether_agent, retried.aether_agent);
    let third = change(&workspace);
    let anchor = if resolved == 2 { &second } else { &first };
    let delta = reporter(
        &h,
        &retried,
        json!({"verdict": "pass", "head": third["commit"], "base": anchor["commit"],
            "findings": [], "resolved_findings": &ids[resolved..]}),
    );
    handle(&h, &delta).await;
    let reviewers = [delta.agent.unwrap()];
    (refusal(&h, &retried, &workspace, &reviewers).await, ids)
}

#[tokio::test]
async fn a_carried_pass_that_resolved_every_open_blocker_by_id_stays_a_pass() {
    let (refused, _) = carried_into_a_retry(2).await;
    assert_eq!(refused, None);
}

/// Leaving one open, the earlier pass is disputed when carried too: it resolves
/// neither, so the one it named stays open beside the one it left.
#[tokio::test]
async fn a_carried_pass_leaving_a_blocker_open_resolves_nothing() {
    let (refused, ids) = carried_into_a_retry(1).await;
    let error = refused.expect("the review is refused");
    let unresolved = format!("confirmed blocker {} resolved", ids[0]);
    assert!(error.contains(&unresolved), "{error}");
}

#[tokio::test]
async fn a_pass_naming_blockers_is_judged_by_the_ids_open_before_it() {
    for (legacy, resolved, expected_refusal) in [
        (false, 2, None),
        (false, 1, Some("its fix-review prose disputes the pass")),
        (true, 2, None),
        (true, 1, Some("it passes but")),
    ] {
        let (h, _, lead, workspace) = lead_with_fix_order().await;
        if legacy {
            use_issued_probe_rules(&h, &lead).await;
        }
        let first = change(&workspace);
        let (_, ids) = two_blockers(&h, &lead, &first["commit"]).await;
        let second = change(&workspace);
        let heads = (&second["commit"], &first["commit"]);
        let pass = says_fixed(&h, &lead, heads, &ids[..resolved]).await;
        let refused = refusal(&h, &lead, &workspace, &[pass]).await;
        match expected_refusal {
            None => assert_eq!(refused, None),
            Some(expected) => {
                let why = refused.expect("the delta could not claim both blockers were fixed");
                assert!(why.contains(expected), "expected {expected:?}: {why}");
            }
        }
    }
}

/// A retry within the run is handed the earlier attempt's blockers, which the gate's
/// list does not carry: its re-review must resolve each of them by ID all the same.
#[tokio::test]
async fn a_same_run_retry_must_resolve_every_handed_on_blocker() {
    for resolved in [2, 1] {
        let (h, _, lead, workspace) = led().await;
        let first = change(&workspace);
        let (_, ids) = two_blockers(&h, &lead, &first["commit"]).await;
        h.backend.fail_agent(lead.aether_agent.as_ref().unwrap());
        h.settle_running(|_| StageOutcome::Failed {
            error: "engine died".into(),
            infra: true,
        })
        .await;
        h.dispatch().await;
        let resumed = h.running().await.remove(0);
        assert_ne!(lead.id, resumed.id);
        assert_eq!(lead.run, resumed.run, "a retry within the run");
        let second = change(&workspace);
        // A resumed attempt reads whole: it does not anchor on the earlier one unnamed.
        let heads = (&second["commit"], &Value::Null);
        let pass = says_fixed(&h, &resumed, heads, &ids[..resolved]).await;
        let refused = refusal(&h, &resumed, &workspace, &[pass]).await;
        match resolved {
            2 => assert_eq!(refused, None),
            _ => assert!(refused.is_some_and(|why| why.contains("it passes but"))),
        }
    }
}

/// An earlier fail whose result is unreadable holds back the later re-review; once it
/// settles, one scan reads both, and the later one is judged by the recovered IDs.
#[tokio::test]
async fn a_re_review_held_behind_an_unreadable_one_is_read_by_its_recovered_ids() {
    for passes in [true, false] {
        let (h, _, lead, workspace) = led().await;
        let first = change(&workspace);
        let blocker = json!([{"title": "missing null check", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
        let earlier = fail(&h, &lead, &first["commit"], None, blocker);
        let earlier_agent = earlier.agent.clone().unwrap();
        h.backend.unsettle_delegated(&earlier_agent);
        let second = change(&workspace);
        let (later, outcome) = re_review(&h, &lead, (&second, &first), &earlier_agent, passes);
        let blocked = pump::handle_fleet_event(&h.ctx, &later).await;
        assert!(blocked.is_err(), "{blocked:?}");

        h.backend
            .complete_delegated_with(&earlier_agent, failed_read(&first));
        h.backend
            .complete_delegated_with(later.agent.as_ref().unwrap(), outcome);
        handle(&h, &later).await;

        let tally = read_tally(&h, &lead).await;
        assert_eq!(tally["fails"].as_array().unwrap().len(), 1, "{tally}");
        assert_eq!(tally["reports"][1]["pass"], true, "{tally}");
        let reviewers = [later.agent.unwrap()];
        assert_eq!(refusal(&h, &lead, &workspace, &reviewers).await, None);
    }
}

/// The earlier reviewer's fail of `first`, as its result reads once it settles.
fn failed_read(first: &Value) -> StageOutcome {
    StageOutcome::Completed {
        summary: "reviewed".into(),
        structured: Some(json!({"verdict": "fail", "head": first["commit"],
            "findings": [{"title": "missing null check", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]})),
    }
}

/// A re-review resolving `earlier`'s blocker: a pass whose prose names it, or a
/// fail asking only for a new test, which the gate reads as a pass.
fn re_review(
    h: &Harness,
    lead: &StageRun,
    (head, base): (&Value, &Value),
    earlier: &AetherAgentId,
    passes: bool,
) -> (AetherEvent, StageOutcome) {
    let gap = json!({"title": "no test for it", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
    let verdict = json!({
        "verdict": if passes { "pass" } else { "fail" },
        "head": head["commit"], "base": base["commit"],
        "findings": if passes { json!([]) } else { json!([gap]) },
        "resolved_findings": [format!("{earlier}:1")]
    });
    let summary = if passes { FIXED } else { "VERDICT: FAIL" };
    let outcome = StageOutcome::Completed {
        summary: summary.into(),
        structured: Some(verdict.clone()),
    };
    let event = reporter(h, lead, verdict);
    let agent = event.agent.as_ref().unwrap();
    h.backend.complete_delegated_with(agent, outcome.clone());
    (event, outcome)
}

/// Aether still lists the earlier reviewer live after its task completed: the
/// re-review citing its finding waits for it rather than being judged without it.
#[tokio::test]
async fn a_re_review_waits_for_the_live_reviewer_it_cites() {
    for passes in [true, false] {
        let (mut h, _, lead, workspace) = led().await;
        let first = change(&workspace);
        let parent = lead.aether_agent.as_ref().unwrap();
        let earlier = h.backend.delegate(parent, REVIEW_MODEL);
        let StageOutcome::Completed { structured, .. } = failed_read(&first) else {
            unreachable!("a completed read");
        };
        h.backend
            .settle_delegated_task(&earlier, structured.unwrap());
        let second = change(&workspace);
        let (later, _) = re_review(&h, &lead, (&second, &first), &earlier, passes);
        let blocked = pump::handle_fleet_event(&h.ctx, &later).await;
        assert!(blocked.is_err(), "{blocked:?}");

        h.backend
            .complete_delegated_with(&earlier, failed_read(&first));
        // A fresh run table: this pass counts the stage again at once.
        h.restart();
        h.dispatch().await;

        let tally = read_tally(&h, &lead).await;
        assert_eq!(tally["fails"].as_array().unwrap().len(), 1, "{tally}");
        assert_eq!(tally["reports"][1]["pass"], true, "{tally}");
        let reviewers = [later.agent.unwrap()];
        assert_eq!(refusal(&h, &lead, &workspace, &reviewers).await, None);
    }
}

/// The cited reviewer could add a round too: one that never settles must not hold
/// a review one round short of the cap open for good.
#[tokio::test]
async fn a_cited_reviewer_that_stays_live_never_leaves_a_capped_lead_waiting() {
    let (mut h, _, lead, workspace) = led().await;
    let first = change(&workspace);
    two_blockers(&h, &lead, &first["commit"]).await;
    let parent = lead.aether_agent.as_ref().unwrap();
    let earlier = h.backend.delegate(parent, REVIEW_MODEL);
    let StageOutcome::Completed { structured, .. } = failed_read(&first) else {
        unreachable!("a completed read");
    };
    h.backend
        .settle_delegated_task(&earlier, structured.unwrap());
    let second = change(&workspace);
    let (later, _) = re_review(&h, &lead, (&second, &first), &earlier, false);
    assert!(pump::handle_fleet_event(&h.ctx, &later).await.is_err());

    h.restart();
    assert_ends_after_the_bound(&h, &lead, "is not read yet").await;
}
