//! A first reviewer fails the change with two blockers and a delta reviewer
//! confirms them fixed, in the shapes reviewers give: objects with `id` beside
//! `summary` or `resolution`, with or without a structured `verdict`. Every
//! confirmed blocker settles the gate; one left unconfirmed, or listed with a
//! note saying it is still open, keeps the change from shipping, and the
//! refusal says what the confirmation lacks.

use std::path::Path;

use archon_core::aether_ids::AetherAgentId;
use archon_core::queue::QueueState;
use archon_core::run::{StageOutcome, StageRun};
use serde_json::{Value, json};

use crate::common::delivery::{change, record};
use crate::common::{Harness, git};
use crate::executor::adaptive_item;
use crate::review_rounds::{fail, handle, reporter};

/// The failed head, the reviewer that failed it, its two blocker IDs and the
/// ship record of the commit that fixes both.
struct Fixed {
    failed_head: Value,
    first: AetherAgentId,
    ids: [String; 2],
    shipped: Value,
}

/// A whole read fails the change with two pathless blockers, so only a
/// confirmation resolves them, and one commit fixes both under `Review-Fix` trailers.
async fn failed_then_fixed(h: &Harness, lead: &StageRun, workspace: &Path) -> Fixed {
    let failed_head = change(workspace)["commit"].clone();
    let findings = json!([
        {"title": "missing null check", "blocking": true, "failure_scenario": "a null input panics"},
        {"title": "lock held across await", "blocking": true, "failure_scenario": "two callers deadlock"}
    ]);
    let event = fail(h, lead, &failed_head, None, findings);
    handle(h, &event).await;
    let first = event.agent.unwrap();
    let ids = [format!("{first}:1"), format!("{first}:2")];
    std::fs::write(workspace.join("change.txt"), "checked and unlocked\n").unwrap();
    git(workspace, &["add", "change.txt"]);
    let trailers = format!("Review-Fix: {}\nReview-Fix: {}", ids[0], ids[1]);
    git(
        workspace,
        &["commit", "-qm", "Fix both blockers", "-m", &trailers],
    );
    let shipped = record(workspace);
    Fixed {
        failed_head,
        first,
        ids,
        shipped,
    }
}

/// The delta reviewer completes with `structured` and `summary`; its agent.
async fn delta_review(
    h: &Harness,
    lead: &StageRun,
    summary: &str,
    structured: Value,
) -> AetherAgentId {
    let event = reporter(h, lead, structured.clone());
    let reviewer = event.agent.clone().unwrap();
    let outcome = StageOutcome::Completed {
        summary: summary.to_owned(),
        structured: Some(structured),
    };
    h.backend.complete_delegated_with(&reviewer, outcome);
    handle(h, &event).await;
    reviewer
}

/// The lead completes naming both reviewers, with the `delta_review` note leads wrote.
async fn lead_passes(h: &Harness, fixed: &Fixed, delta: &AetherAgentId) {
    let mut result = fixed.shipped.clone();
    result["review"] = json!({
        "verdict": "pass",
        "reviewers": [fixed.first.as_str(), delta.as_str()],
        "delta_review": {"base": fixed.failed_head, "head": fixed.shipped["commit"],
            "resolved_findings": fixed.ids, "verdict": "pass"},
    });
    let outcome = StageOutcome::Completed {
        summary: "Fixed and reviewed".into(),
        structured: Some(result),
    };
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
}

/// The delta reviewer's result for `fixed`: its `summary` and `structured`.
type Shape = fn(&Fixed) -> (String, Value);

fn summaries(fixed: &Fixed) -> (String, Value) {
    let [one, two] = &fixed.ids;
    let resolved = json!([{"id": one, "summary": "null check added"},
        {"id": two, "summary": "lock released before the await"}]);
    let verdict = json!({"verdict": "pass", "base": fixed.failed_head,
        "head": fixed.shipped["commit"], "findings": [], "resolved_findings": resolved});
    ("Verdict: PASS. Both blockers were fixed.".into(), verdict)
}

fn resolutions_with_checks(fixed: &Fixed) -> (String, Value) {
    let [one, two] = &fixed.ids;
    let resolved = json!([{"id": one, "resolution": "guarded", "risk": "low"},
        {"id": two, "resolution": "released", "risk": "low"}]);
    let verdict = json!({"verdict": "pass", "base": fixed.failed_head,
        "head": fixed.shipped["commit"], "findings": [], "resolved_findings": resolved,
        "checks": ["cargo test -p archon-daemon: ok"]});
    ("Reviewed the fix delta.".into(), verdict)
}

/// A note recounting a reopening the fix then settled still confirms the finding.
fn historical_reopening(fixed: &Fixed) -> (String, Value) {
    let (summary, mut verdict) = summaries(fixed);
    let [one, two] = &fixed.ids;
    verdict["resolved_findings"] = json!([
        {"id": one, "summary": "Previously reopened, but fixed in the fix commit"},
        {"id": two, "resolution": "Reopened at the failing head, resolved now"}
    ]);
    (summary, verdict)
}

/// As one run's reviewer returned it: no `verdict` in `structured`, which a
/// final `VERDICT:` line beside `head:` and `base:` lines states instead.
fn no_structured_verdict(fixed: &Fixed) -> (String, Value) {
    let (_, mut verdict) = summaries(fixed);
    verdict.as_object_mut().unwrap().remove("verdict");
    let (head, base) = (&verdict["head"], &verdict["base"]);
    let summary = format!(
        "Both blockers are fixed.\nhead: {}\nbase: {}\nVERDICT: PASS",
        head.as_str().unwrap(),
        base.as_str().unwrap()
    );
    (summary, verdict)
}

#[tokio::test]
async fn a_delta_pass_confirming_blockers_as_objects_lets_the_change_ship() {
    let shapes: [(&str, Shape); 4] = [
        ("summaries", summaries),
        ("resolutions", resolutions_with_checks),
        ("no structured verdict", no_structured_verdict),
        ("historical reopening", historical_reopening),
    ];
    for (name, shape) in shapes {
        let h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = h.running().await.remove(0);
        let workspace = h.run(&item.id).await.workspace;
        let fixed = failed_then_fixed(&h, &lead, &workspace).await;
        let (summary, structured) = shape(&fixed);
        let delta = delta_review(&h, &lead, &summary, structured).await;
        lead_passes(&h, &fixed, &delta).await;
        let state = h.state(&item.id).await;
        assert!(
            matches!(state, QueueState::Succeeded { .. }),
            "{name}: {state:?}"
        );
    }
}

/// The second blocker's `resolved_findings` entry, or `None` to leave it out.
type Second = fn(&str) -> Option<Value>;

/// A delta pass confirms the first blocker and not the second, which it leaves
/// out or lists with a note saying it is still open: the change does not ship,
/// and the refusal names the pass and what it confirmed.
#[tokio::test]
async fn a_blocker_no_delta_review_confirms_keeps_the_change_from_shipping() {
    let seconds: [(&str, Second); 7] = [
        ("left out", |_| None),
        ("noted open", |id| {
            Some(json!({"id": id, "resolution": "not fixed yet; still open"}))
        }),
        ("stated unresolved", |id| {
            Some(json!({"id": id, "resolution": "The finding is unresolved"}))
        }),
        ("reopened after the fix", |id| {
            Some(json!({"id": id, "summary": "Fixed, then reopened by the second commit"}))
        }),
        ("stays open", |id| {
            Some(json!({"id": id, "resolution": "The finding stays open"}))
        }),
        ("fix failed", |id| {
            Some(json!({"id": id, "summary": "Reopened; fix failed"}))
        }),
        ("partly fixed", |id| {
            Some(json!({"id": id, "summary": "Partially fixed: one caller still deadlocks"}))
        }),
    ];
    for (name, second) in seconds {
        let h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = h.running().await.remove(0);
        let workspace = h.run(&item.id).await.workspace;
        let fixed = failed_then_fixed(&h, &lead, &workspace).await;
        let open = &fixed.ids[1];
        let (_, mut structured) = summaries(&fixed);
        let first = json!({"id": fixed.ids[0], "summary": "null check added"});
        structured["resolved_findings"] =
            json!([first].into_iter().chain(second(open)).collect::<Vec<_>>());
        let delta = delta_review(&h, &lead, "Reviewed the fix delta.", structured).await;
        lead_passes(&h, &fixed, &delta).await;
        let QueueState::Failed { error, .. } = h.state(&item.id).await else {
            panic!("{name}: an unconfirmed blocker must keep the change from shipping")
        };
        assert!(
            error.contains(&format!("Open blocking finding IDs: {open}.")),
            "{name}: {error}"
        );
        let why = format!(
            "`{open}`: reviewer {delta} passed {} (a delta from {}; its `resolved_findings` \
             gives {}) without confirming it in `resolved_findings`",
            &fixed.shipped["commit"].as_str().unwrap()[..12],
            &fixed.failed_head.as_str().unwrap()[..12],
            fixed.ids[0]
        );
        assert!(error.contains(&why), "{name}: {error}");
    }
}
