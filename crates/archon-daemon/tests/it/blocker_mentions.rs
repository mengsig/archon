//! A reviewer's pass that names blockers in its prose stands only when it resolves every
//! one open before it by ID: as given, carried into a retry, or handed on within a run.

use std::path::{Path, PathBuf};

use archon_core::aether_ids::AetherAgentId;
use archon_core::run::{StageOutcome, StageRun, StageState};
use serde_json::{Value, json};

use crate::common::Harness;
use crate::common::delivery::{change, record};
use crate::executor::adaptive_item;
use crate::review_rounds::{fail, finish, handle, reporter, retry_on_branch_of};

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
        {"title": "missing null check", "blocking": true},
        {"title": "lock held across await", "blocking": true}
    ]);
    let event = fail(h, lead, head, None, findings);
    handle(h, &event).await;
    let reviewer = event.agent.unwrap();
    let ids = [format!("{reviewer}:1"), format!("{reviewer}:2")];
    (reviewer, ids)
}

/// The first lead of an adaptive item and its workspace.
async fn led() -> (Harness, archon_core::queue::QueueItem, StageRun, PathBuf) {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    (h, item, lead, workspace)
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
    for resolved in [2, 1] {
        let (h, _, lead, workspace) = led().await;
        let first = change(&workspace);
        let (_, ids) = two_blockers(&h, &lead, &first["commit"]).await;
        let second = change(&workspace);
        let heads = (&second["commit"], &first["commit"]);
        let pass = says_fixed(&h, &lead, heads, &ids[..resolved]).await;
        let refused = refusal(&h, &lead, &workspace, &[pass]).await;
        match resolved {
            2 => assert_eq!(refused, None),
            _ => assert!(refused.is_some_and(|why| why.contains("it passes but"))),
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
