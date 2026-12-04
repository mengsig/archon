//! A first reviewer fails the change with two blockers and a delta reviewer
//! confirms them fixed, in the shapes reviewers give: ID strings, or objects
//! with `id` beside notes, with or without a structured `verdict`. Every
//! confirmed blocker settles the gate. One left out, given `"status": "open"`
//! or an unknown status in any entry, or listed again in `findings`, keeps the change from
//! shipping, as does a confirmation whose delta skips the fix; the refusal
//! names the reviewer and what its confirmation lacks.

use std::path::Path;
use std::time::Duration;

use archon_core::aether_ids::AetherAgentId;
use archon_core::protocol::{Clearable, RepoPatch, RepoRef, Request, TiersPatch};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun, review_tally_key};
use serde_json::{Value, json};

use crate::common::delivery::{change, record};
use crate::common::{Harness, REPO_NAME, git};
use crate::executor::adaptive_item;
use crate::review_rounds::{
    fail, findings_notes, handle, read_tally, reporter, retry_on_branch_of,
};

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
    failed_then_fixed_at(h, lead, workspace, None).await
}

async fn failed_then_fixed_at(
    h: &Harness,
    lead: &StageRun,
    workspace: &Path,
    path: Option<&str>,
) -> Fixed {
    let failed_head = change(workspace)["commit"].clone();
    let mut findings = json!([
        {"title": "missing null check", "blocking": true, "failure_scenario": "a null input panics", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}},
        {"title": "lock held across await", "blocking": true, "failure_scenario": "two callers deadlock", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
    ]);
    if let Some(path) = path {
        findings[0]["path"] = json!(path);
    }
    let event = fail(h, lead, &failed_head, None, findings);
    handle(h, &event).await;
    let first = event.agent.unwrap();
    let ids = [format!("{first}:1"), format!("{first}:2")];
    let shipped = commit_fix(workspace, "checked and unlocked", &ids);
    Fixed {
        failed_head,
        first,
        ids,
        shipped,
    }
}

/// Commit `text` with a `Review-Fix` trailer for each of `ids`; the ship record.
fn commit_fix(workspace: &Path, text: &str, ids: &[String]) -> Value {
    assert!(!ids.is_empty(), "a fix names what it fixes");
    std::fs::write(workspace.join("change.txt"), format!("{text}\n")).unwrap();
    git(workspace, &["add", "change.txt"]);
    let trailers: Vec<String> = ids.iter().map(|id| format!("Review-Fix: {id}")).collect();
    git(
        workspace,
        &["commit", "-qm", "Fix blockers", "-m", &trailers.join("\n")],
    );
    record(workspace)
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

/// The lead completes `shipped` naming `reviewers`, with the `delta_review` note leads wrote.
async fn lead_passes(h: &Harness, fixed: &Fixed, shipped: &Value, reviewers: &[&AetherAgentId]) {
    assert!(!reviewers.is_empty(), "a pass rests on a reviewer");
    let mut result = shipped.clone();
    let named: Vec<&str> = reviewers.iter().map(|r| r.as_str()).collect();
    result["review"] = json!({
        "verdict": "pass",
        "reviewers": named,
        "delta_review": {"base": fixed.failed_head, "head": shipped["commit"],
            "resolved_findings": fixed.ids, "verdict": "pass"},
    });
    let outcome = StageOutcome::Completed {
        summary: "Fixed and reviewed".into(),
        structured: Some(result),
    };
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
}

/// A delta pass of the fix from the failing head, confirming `resolved`.
fn confirming(fixed: &Fixed, resolved: Value) -> Value {
    json!({"verdict": "pass", "base": fixed.failed_head, "head": fixed.shipped["commit"],
        "findings": [], "resolved_findings": resolved})
}

/// The delta reviewer's result for `fixed`: its `summary` and `structured`.
type Shape = fn(&Fixed) -> (String, Value);

const PASS: &str = "VERDICT: PASS";

fn id_strings(fixed: &Fixed) -> (String, Value) {
    (PASS.into(), confirming(fixed, json!(fixed.ids)))
}

fn summaries(fixed: &Fixed) -> (String, Value) {
    let [one, two] = &fixed.ids;
    let resolved = json!([{"id": one, "summary": "null check added"},
        {"id": two, "summary": "lock released before the await"}]);
    (PASS.into(), confirming(fixed, resolved))
}

fn resolutions_with_checks(fixed: &Fixed) -> (String, Value) {
    let [one, two] = &fixed.ids;
    let resolved = json!([{"id": one, "resolution": "guarded", "risk": "low"},
        {"id": two, "resolution": "released", "risk": "low"}]);
    let mut verdict = confirming(fixed, resolved);
    verdict["checks"] = json!(["cargo test -p archon-daemon: ok"]);
    (PASS.into(), verdict)
}

/// Only `status` is read: a note beside a `"resolved"` or absent status is not.
fn status_beside_notes(fixed: &Fixed) -> (String, Value) {
    let [one, two] = &fixed.ids;
    let resolved = json!([{"id": one, "status": "resolved", "summary": "was open"},
        {"id": two, "disposition": "reopened, then fixed"}]);
    (PASS.into(), confirming(fixed, resolved))
}

/// As one run's reviewer returned it: no `verdict` in `structured`, which a
/// final `VERDICT:` line beside `head:` and `base:` lines states instead.
fn no_structured_verdict(fixed: &Fixed) -> (String, Value) {
    let (_, mut verdict) = summaries(fixed);
    verdict.as_object_mut().unwrap().remove("verdict");
    let (head, base) = (&verdict["head"], &verdict["base"]);
    let summary = format!(
        "head: {}\nbase: {}\n{PASS}",
        head.as_str().unwrap(),
        base.as_str().unwrap()
    );
    (summary, verdict)
}

#[tokio::test]
async fn a_delta_pass_confirming_blockers_in_any_documented_shape_lets_the_change_ship() {
    let shapes: [(&str, Shape); 5] = [
        ("ID strings", id_strings),
        ("summaries", summaries),
        ("resolutions", resolutions_with_checks),
        ("status beside notes", status_beside_notes),
        ("no structured verdict", no_structured_verdict),
    ];
    for (name, shape) in shapes {
        let h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = h.running().await.remove(0);
        let workspace = h.run(&item.id).await.workspace;
        let fixed = failed_then_fixed(&h, &lead, &workspace).await;
        let (summary, structured) = shape(&fixed);
        let delta = delta_review(&h, &lead, &summary, structured).await;
        lead_passes(&h, &fixed, &fixed.shipped, &[&fixed.first, &delta]).await;
        let state = h.state(&item.id).await;
        assert!(
            matches!(state, QueueState::Succeeded { .. }),
            "{name}: {state:?}"
        );
    }
}

/// How the delta pass leaves the second blocker, `open`, unconfirmed in its `structured`.
type Unconfirmed = fn(&str, &mut Value);

/// A delta pass confirms the first blocker and leaves the second open: the
/// change does not ship, and the refusal names the pass and what it confirmed.
#[tokio::test]
async fn a_blocker_no_delta_review_confirms_keeps_the_change_from_shipping() {
    let seconds: [(&str, Unconfirmed); 5] = [
        ("left out", |_, _| {}),
        ("status open", |open, structured| {
            let entry = json!({"id": open, "status": "open", "summary": "fixed"});
            structured["resolved_findings"]
                .as_array_mut()
                .unwrap()
                .push(entry);
        }),
        ("confirmed and open in two entries", |open, structured| {
            let entries = [json!(open), json!({"id": open, "status": "open"})];
            structured["resolved_findings"]
                .as_array_mut()
                .unwrap()
                .extend(entries);
        }),
        ("unknown status", |open, structured| {
            let entry = json!({"id": open, "status": "fixed"});
            structured["resolved_findings"]
                .as_array_mut()
                .unwrap()
                .push(entry);
        }),
        ("listed again in findings", |open, structured| {
            let entry = json!({"id": open, "status": "resolved"});
            structured["resolved_findings"]
                .as_array_mut()
                .unwrap()
                .push(entry);
            let again = json!({"id": open, "title": "still deadlocks", "blocking": false});
            structured["findings"].as_array_mut().unwrap().push(again);
        }),
    ];
    for (name, second) in seconds {
        assert_unconfirmed_blocker_held(name, second).await;
    }
}

async fn assert_unconfirmed_blocker_held(name: &str, second: Unconfirmed) {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let fixed = failed_then_fixed(&h, &lead, &workspace).await;
    let open = &fixed.ids[1];
    let first = json!({"id": fixed.ids[0], "summary": "null check added"});
    let mut structured = confirming(&fixed, json!([first]));
    second(open, &mut structured);
    let delta = delta_review(&h, &lead, PASS, structured).await;
    lead_passes(&h, &fixed, &fixed.shipped, &[&fixed.first, &delta]).await;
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

/// A confirmation whose delta starts after the fix, so it never read the fix
/// of the failing head, resolves nothing: the change does not ship.
#[tokio::test]
async fn a_confirmation_that_skips_the_fix_keeps_the_change_from_shipping() {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let fixed = failed_then_fixed(&h, &lead, &workspace).await;
    let later = change(&workspace);
    let mut structured = confirming(&fixed, json!(fixed.ids));
    structured["base"] = fixed.shipped["commit"].clone();
    structured["head"] = later["commit"].clone();
    let delta = delta_review(&h, &lead, PASS, structured).await;
    lead_passes(&h, &fixed, &later, &[&fixed.first, &delta]).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("a confirmation that skips the fix must keep the change from shipping")
    };
    let [one, two] = &fixed.ids;
    assert!(
        error.contains(&format!("Open blocking finding IDs: {one}, {two}.")),
        "{error}"
    );

    restart(&mut h).await;
    let (retry, prompt) = retry_prompt(&h, &item).await;
    assert_ne!(retry.run, lead.run);
    for id in &fixed.ids {
        assert!(prompt.contains(id), "missing {id} from {prompt}");
    }
}

/// Fail, fix one, a delta fail that confirms it and lists the other again,
/// fix that, and a delta pass from the second fail confirming it: the change ships.
#[tokio::test]
async fn a_chain_of_delta_reviews_settles_each_blocker_where_it_was_confirmed() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let fixed = failed_then_fixed(&h, &lead, &workspace).await;
    let [one, two] = fixed.ids.clone();
    let still = json!([{"id": two, "title": "lock still held", "blocking": true,
        "failure_scenario": "two callers still deadlock", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let second_head = fixed.shipped["commit"].clone();
    let relisting = json!({"verdict": "fail", "base": fixed.failed_head, "head": second_head,
        "findings": still, "resolved_findings": [one]});
    let event = reporter(&h, &lead, relisting);
    handle(&h, &event).await;
    let second = event.agent.unwrap();
    let relisted = format!("{second}:1");
    let shipped = commit_fix(&workspace, "unlocked", &[two.clone(), relisted.clone()]);
    let confirm = json!({"verdict": "pass", "base": second_head, "head": shipped["commit"],
        "findings": [], "resolved_findings": [two, {"id": relisted}]});
    let third = delta_review(&h, &lead, PASS, confirm).await;
    lead_passes(&h, &fixed, &shipped, &[&fixed.first, &second, &third]).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

/// The lead's record of a review that `reviewers` passed at `shipped`.
async fn lead_completes(h: &Harness, shipped: &Value, reviewers: &[&AetherAgentId]) {
    assert!(!reviewers.is_empty(), "a pass rests on a reviewer");
    let mut result = shipped.clone();
    let named: Vec<&str> = reviewers.iter().map(|r| r.as_str()).collect();
    result["review"] = json!({"verdict": "pass", "reviewers": named});
    let outcome = StageOutcome::Completed {
        summary: "Disputed and reviewed".into(),
        structured: Some(result),
    };
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
}

/// A whole read fails the change on one cited blocker the request refutes, and
/// the lead disputes it in an empty commit quoting the request: the failed head,
/// the blocker's ID, its reviewer and the dispute's ship record.
async fn failed_then_disputed(
    h: &Harness,
    lead: &StageRun,
    workspace: &Path,
) -> (Value, String, AetherAgentId, Value) {
    let failed_head = change(workspace)["commit"].clone();
    let findings = json!([{"title": "unknown ids should answer 404", "blocking": true,
        "citation": "the request: \"answer 404 for an unknown id\"",
        "probe": {"command": "curl -i /x", "expected": "404", "observed": "400"}}]);
    let event = fail(h, lead, &failed_head, None, findings);
    handle(h, &event).await;
    let first = event.agent.unwrap();
    let id = format!("{first}:1");
    let body = format!("The request says \"answer 400 for a malformed id\".\n\nReview-Fix: {id}");
    git(
        workspace,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "Dispute blocker",
            "-m",
            &body,
        ],
    );
    (failed_head, id, first, record(workspace))
}

/// A blocker the lead disputed and the next reviewer withdraws settles: the change ships.
#[tokio::test]
async fn a_disputed_blocker_the_next_reviewer_withdraws_lets_the_change_ship() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let (failed_head, id, first, shipped) = failed_then_disputed(&h, &lead, &workspace).await;
    let withdrawn = json!({"verdict": "pass", "base": failed_head, "head": shipped["commit"],
        "findings": [], "resolved_findings": [{"id": id, "status": "withdrawn",
            "summary": "The request asks for 400."}]});
    let delta = delta_review(&h, &lead, PASS, withdrawn).await;
    lead_completes(&h, &shipped, &[&first, &delta]).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

/// A blocker the lead disputed and the next reviewer upholds with a citation
/// stays open: the change does not ship.
#[tokio::test]
async fn a_disputed_blocker_the_next_reviewer_upholds_keeps_the_change_from_shipping() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let (failed_head, id, first, shipped) = failed_then_disputed(&h, &lead, &workspace).await;
    let cited = "citation: the request: \"answer 404 for an unknown id\"";
    let notes = findings_notes(&h);
    assert!(notes.iter().any(|note| note.contains(cited)), "{notes:?}");
    let upheld = json!({"verdict": "fail", "base": failed_head, "head": shipped["commit"],
        "findings": [{"id": id, "title": "unknown ids should answer 404", "blocking": true,
            "citation": "docs/api.md:12: \"an unknown id answers 404\""}]});
    let event = reporter(&h, &lead, upheld);
    handle(&h, &event).await;
    let delta = event.agent.unwrap();
    lead_completes(&h, &shipped, &[&first, &delta]).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("an upheld blocker must keep the change from shipping")
    };
    assert!(error.contains(&id), "{error}");
}

/// A fail whose only blocker cites nothing is recorded as a follow-up: it blocks
/// nothing, so a whole-change pass of the same head ships.
#[tokio::test]
async fn an_uncited_blocker_blocks_nothing() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let shipped = change(&workspace);
    let opinion = json!([{"title": "should answer 404", "blocking": true,
        "failure_scenario": "GET /x answers 400"}]);
    let event = fail(&h, &lead, &shipped["commit"], None, opinion);
    handle(&h, &event).await;
    let pass = json!({"verdict": "pass", "head": shipped["commit"], "findings": []});
    let second = delta_review(&h, &lead, "Reviewed the change.", pass).await;
    lead_completes(&h, &shipped, &[&second]).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

/// A whole read whose only blocker cites the request but gives no probe the lead
/// can rerun is a pass with a follow-up: the stage gains no refused record, and
/// the change ships on that reviewer alone, with no fix and no second read.
#[tokio::test]
async fn an_unprobed_blocker_is_recorded_as_a_follow_up() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let shipped = change(&workspace);
    let opinion = json!([{"title": "should answer 404", "blocking": true,
        "citation": "the request: \"answer 404 for an unknown id\""}]);
    let event = fail(&h, &lead, &shipped["commit"], None, opinion);
    handle(&h, &event).await;
    let reviewer = event.agent.unwrap();
    assert!(findings_notes(&h).is_empty(), "no blocker is handed on");
    lead_completes(&h, &shipped, &[&reviewer]).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

/// A lead issued its contract before blockers needed a probe keeps that rule (A10):
/// its reviewer's cited blocker without a probe still fails the head, which never ships.
#[tokio::test]
async fn a_lead_issued_the_rule_before_probes_keeps_its_unprobed_blocker() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let key = format!("spawn_request:{}", lead.id);
    {
        let mut store = h.ctx.store.lock().await;
        let mut saved: Value = serde_json::from_str(&store.kv_get(&key).unwrap().unwrap()).unwrap();
        let issued = saved["request"]["instructions"].as_str().unwrap().replace(
            archon_pipeline::contract::PROBE_RULE,
            "Archon refuses a blocker with neither.",
        );
        saved["request"]["instructions"] = json!(issued);
        store.kv_set(&key, &saved.to_string()).unwrap();
    }
    let workspace = h.run(&item.id).await.workspace;
    let shipped = change(&workspace);
    let cited = json!([{"title": "should answer 404", "blocking": true,
        "citation": "the request: \"answer 404 for an unknown id\"", "evidence": "test_404 failed"}]);
    let event = fail(&h, &lead, &shipped["commit"], None, cited);
    handle(&h, &event).await;
    let reviewer = event.agent.unwrap();
    lead_completes(&h, &shipped, &[&reviewer]).await;
    let state = h.state(&item.id).await;
    assert!(!matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

#[tokio::test]
async fn a_later_edit_or_revert_invalidates_inferred_closure_at_delivery() {
    for (restore, confirm) in [(false, false), (true, false), (true, true)] {
        let mut h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = h.running().await.remove(0);
        let workspace = h.run(&item.id).await.workspace;
        let fixed = failed_then_fixed_at(&h, &lead, &workspace, Some("change.txt")).await;
        let [edited, other] = &fixed.ids;
        let pass = delta_review(
            &h,
            &lead,
            "VERDICT: PASS",
            confirming(&fixed, json!([other])),
        )
        .await;
        assert_eq!(
            findings_notes(&h).len(),
            1,
            "the first fix pass leaves no ID open"
        );
        git(&workspace, &["revert", "--no-edit", "HEAD"]);
        if restore {
            git(&workspace, &["revert", "--no-edit", "HEAD"]);
        }
        let delivered = record(&workspace);
        let mut verdict = json!({"verdict": "pass", "base": fixed.shipped["commit"],
            "head": delivered["commit"], "findings": []});
        if confirm {
            verdict["resolved_findings"] = json!([edited]);
            verdict["base"] = fixed.failed_head.clone();
        }
        let final_pass = delta_review(&h, &lead, "VERDICT: PASS", verdict).await;
        restart(&mut h).await;
        lead_completes(&h, &delivered, &[&fixed.first, &pass, &final_pass]).await;
        let state = h.state(&item.id).await;
        if confirm {
            assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
        } else {
            let QueueState::Failed { error, .. } = state else {
                panic!("restore={restore}: an edit after the fix needs an explicit confirmation");
            };
            assert!(
                error.contains(&format!("Open blocking finding IDs: {edited}.")),
                "{error}"
            );
        }
    }
}

#[tokio::test]
async fn delivery_cannot_substitute_a_same_tree_commit_after_an_inferred_fix() {
    for explicit in [false, true] {
        check_ship_head_after_review(explicit).await;
    }
}

async fn check_ship_head_after_review(explicit: bool) {
    let h = Harness::new().await;
    h.cli(Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch: RepoPatch {
            tiers: TiersPatch {
                fast_check: Clearable::Set(
                    "git revert --no-edit HEAD && git revert --no-edit HEAD".into(),
                ),
                ..TiersPatch::default()
            },
            ..RepoPatch::default()
        },
    })
    .await
    .unwrap();
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let run = h.run(&item.id).await;
    let fixed = failed_then_fixed_at(&h, &lead, &run.workspace, Some("change.txt")).await;
    let resolved = if explicit {
        json!(fixed.ids)
    } else {
        json!([fixed.ids[1]])
    };
    let pass = delta_review(&h, &lead, "VERDICT: PASS", confirming(&fixed, resolved)).await;
    lead_completes(&h, &fixed.shipped, &[&fixed.first, &pass]).await;
    let state = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let state = h.state(&item.id).await;
            if state.is_terminal() {
                break state;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            h.dispatch().await;
        }
    })
    .await
    .expect("the fast check and delivery settle");
    let branch = format!("refs/heads/{}", run.branch);
    let actual = git(&h.repo, &["rev-parse", &branch]);
    let tree = git(&h.repo, &["rev-parse", &format!("{branch}^{{tree}}")]);
    assert_eq!(tree, fixed.shipped["tree"].as_str().unwrap());
    assert_ne!(actual, fixed.shipped["commit"].as_str().unwrap());
    if explicit {
        assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    } else {
        let QueueState::Failed { error, .. } = state else {
            panic!("the edit after review invalidates the inference: {state:?}");
        };
        assert!(error.contains("differs from the reviewed head"), "{error}");
        assert!(!h.run(&item.id).await.shipped);
    }
}

#[tokio::test]
async fn a_persisted_explicit_open_status_vetoes_a_covering_passs_trailer() {
    for (named, forgotten) in [(true, false), (false, false), (false, true)] {
        assert_explicit_open_stands(named, forgotten).await;
    }
}

async fn assert_explicit_open_stands(named: bool, forgotten: bool) {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let fixed = failed_then_fixed_at(&h, &lead, &workspace, Some("change.txt")).await;
    let [open, resolved] = &fixed.ids;
    let verdict = confirming(&fixed, json!([resolved, {"id": open, "status": "open"}]));
    let pass = delta_review(&h, &lead, "VERDICT: PASS", verdict).await;
    let picked = if named {
        pass.clone()
    } else {
        let verdict = confirming(&fixed, json!([resolved]));
        delta_review(&h, &lead, "VERDICT: PASS", verdict).await
    };
    if forgotten {
        h.backend.forget_delegated(&pass);
    }
    restart(&mut h).await;
    lead_completes(&h, &fixed.shipped, &[&fixed.first, &picked]).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!(
            "named={named}, forgotten={forgotten}: a trailer cannot override an explicit open status"
        );
    };
    assert!(
        error.contains(&format!("Open blocking finding IDs: {open}.")),
        "{error}"
    );
    let tally = read_tally(&h, &lead).await;
    let saved = tally["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|report| report["agent"] == pass.as_str())
        .expect("the open disposition was saved");
    assert_eq!(saved["open_findings"], json!([open]));
    assert_eq!(saved["resolved_findings"], json!([resolved]));
}

#[tokio::test]
async fn a_cold_retry_keeps_saved_open_notices_beside_the_old_passes() {
    for (worker, forgotten) in [(false, true), (true, false), (true, true)] {
        assert_cold_retry_keeps_open(worker, forgotten).await;
    }
}

async fn assert_cold_retry_keeps_open(worker: bool, forgotten: bool) {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let fixed = failed_then_fixed_at(&h, &lead, &workspace, Some("change.txt")).await;
    let [open, closed] = &fixed.ids;
    let notice = confirming(&fixed, json!([closed, {"id": open, "status": "open"}]));
    let omitted = if worker {
        worker_open_notice(&h, &lead, notice, open).await
    } else {
        delta_review(&h, &lead, "VERDICT: PASS", notice).await
    };
    let verdict = confirming(&fixed, json!([closed]));
    let pass = delta_review(&h, &lead, "VERDICT: PASS", verdict).await;
    let named = [&fixed.first, &pass];
    lead_completes(&h, &fixed.shipped, &named).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the first attempt must respect the omitted open ID");
    };
    assert!(
        error.contains(&format!("Open blocking finding IDs: {open}.")),
        "{error}"
    );

    if forgotten {
        h.backend.forget_delegated(&omitted);
    }
    restart(&mut h).await;
    let (retry, prompt) = retry_prompt(&h, &item).await;
    assert!(prompt.contains(open), "{prompt}");
    let mut result = fixed.shipped.clone();
    result["review"] = json!({"verdict": "pass", "reviewers": named});
    let refusal = crate::review_post::try_submit(&h, &retry, result)
        .await
        .expect_err("the retry must judge the saved objection")
        .to_string();
    assert!(
        refusal.contains(&format!("Open blocking finding IDs: {open}.")),
        "{refusal}"
    );
    lead_completes(&h, &fixed.shipped, &named).await;
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));

    restart(&mut h).await;
    let (retry, prompt) = retry_prompt(&h, &item).await;
    let head = fixed.shipped["commit"].as_str().unwrap();
    assert!(
        prompt.contains(&format!("The last review read `{head}`")),
        "{prompt}"
    );
    assert!(
        prompt.contains(open) && !prompt.contains(closed),
        "{prompt}"
    );
    assert_retry_uses_last_reviewed_head(&h, &retry, &workspace, head).await;
}

async fn assert_retry_uses_last_reviewed_head(
    h: &Harness,
    retry: &StageRun,
    workspace: &Path,
    base: &str,
) {
    let delivered = change(workspace);
    assert_ne!(delivered["commit"], base);
    let verdict =
        json!({"verdict": "pass", "base": base, "head": delivered["commit"], "findings": []});
    let reviewer = delta_review(h, retry, "Reviewed the next delta.", verdict).await;
    let tally = read_tally(h, retry).await;
    assert_eq!(tally["uncounted"][reviewer.as_str()], "NoFail");
    let notes = h.backend.notes();
    let rejection = format!("cannot count reviewer {reviewer}");
    assert!(
        notes
            .iter()
            .any(|(lead, note)| Some(lead) == retry.aether_agent.as_ref()
                && note.contains(&rejection)
                && note.contains("fix-review prose")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn a_carry_only_retry_cannot_skip_its_own_pruned_fail() {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let shipped = change(&h.run(&item.id).await.workspace);
    let head = &shipped["commit"];
    let verdict = json!({"verdict": "pass", "head": head, "findings": []});
    let pass = delta_review(&h, &lead, "Reviewed the change.", verdict).await;
    h.settle_running(|_| StageOutcome::Failed {
        error: "the lead ended before submitting".into(),
        infra: false,
    })
    .await;
    retry_on_branch_of(&h, &item).await;
    let retry = h.running().await.remove(0);
    assert_ne!(retry.run, lead.run);
    let findings = json!([{"title": "missed a broken check", "blocking": true,
        "citation": "the request", "failure_scenario": "an empty input fails",
        "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let failed = fail(&h, &retry, head, None, findings);
    handle(&h, &failed).await;
    let reviewer = failed.agent.unwrap();
    assert_eq!(
        read_tally(&h, &retry).await["fails"][0]["agent"],
        reviewer.as_str()
    );
    h.backend.forget_delegated(&reviewer);
    restart(&mut h).await;

    let refusal = crate::review_post::try_submit(&h, &retry, shipped.clone())
        .await
        .expect_err("a missing review claim cannot be offered the older pass")
        .to_string();
    assert!(refusal.contains(&format!("{reviewer}:1")), "{refusal}");
    let mut record = shipped.clone();
    record["review"] = json!({"verdict": "pass", "reviewers": [pass]});
    let refusal = crate::review_post::try_submit(&h, &retry, record)
        .await
        .expect_err("the retry's pruned fail stands")
        .to_string();
    assert!(refusal.contains(&format!("{reviewer}:1")), "{refusal}");
    lead_completes(&h, &shipped, &[&pass]).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("carried review cannot ship past a fail at the delivered head");
    };
    assert!(error.contains(&format!("{reviewer}:1")), "{error}");
}

#[tokio::test]
async fn explicit_open_survives_a_legacy_pass_or_a_child_without_a_reviewer_report() {
    for (legacy, forgotten) in [(true, false), (false, false), (false, true)] {
        assert_open_without_report(legacy, forgotten).await;
    }
}

async fn assert_open_without_report(legacy: bool, forgotten: bool) {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let fixed = failed_then_fixed_at(&h, &lead, &workspace, Some("change.txt")).await;
    let [open, resolved] = &fixed.ids;
    let mut verdict = confirming(&fixed, json!([resolved, {"id":open,"status":"open"}]));
    verdict["base"] = Value::Null;
    let omitted = if legacy {
        legacy_open_pass(&h, &lead, verdict).await
    } else {
        worker_open_notice(&h, &lead, verdict, open).await
    };
    let verdict = confirming(&fixed, json!([resolved]));
    let pass = delta_review(&h, &lead, "VERDICT: PASS", verdict).await;
    if forgotten {
        h.backend.forget_delegated(&omitted);
    }
    restart(&mut h).await;
    lead_completes(&h, &fixed.shipped, &[&fixed.first, &pass]).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("legacy={legacy}, forgotten={forgotten}: an explicit open ID must block delivery");
    };
    assert!(
        error.contains(&format!("Open blocking finding IDs: {open}.")),
        "{error}"
    );
}

async fn worker_open_notice(
    h: &Harness,
    lead: &StageRun,
    verdict: Value,
    open: &str,
) -> AetherAgentId {
    let parent = lead.aether_agent.as_ref().unwrap();
    let worker = h
        .backend
        .delegate_as(parent, crate::common::REVIEW_MODEL, "worker");
    h.backend.complete_delegated(&worker, verdict);
    archon_daemon::executor::reviewer_settled(&h.ctx, parent, &worker)
        .await
        .unwrap();
    let tally = read_tally(h, lead).await;
    assert!(
        tally["reports"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["agent"] != worker.as_str())
    );
    assert_eq!(
        tally["uncounted"][worker.as_str()]["Open"]["ids"],
        json!([open])
    );
    worker
}

async fn legacy_open_pass(h: &Harness, lead: &StageRun, verdict: Value) -> AetherAgentId {
    let agent = delta_review(h, lead, "Reviewed the whole change.", verdict).await;
    let mut tally = read_tally(h, lead).await;
    let report = tally["reports"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|r| r["agent"] == agent.as_str())
        .unwrap();
    assert!(report["base"].is_null());
    assert!(report["open_findings"].is_array());
    let fields = report.as_object_mut().unwrap();
    for field in ["version", "seen", "open_findings"] {
        fields.remove(field);
    }
    tally["uncounted"]
        .as_object_mut()
        .unwrap()
        .remove(agent.as_str());
    save_tally(h, lead, &tally).await;
    agent
}

#[tokio::test]
async fn a_forgotten_delta_fail_only_confirms_fixes_in_its_saved_scope() {
    for (forgotten, legacy, skips_fix) in [
        (false, false, true),
        (true, false, true),
        (true, true, false),
        (true, false, false),
    ] {
        assert_scope_survives_pruning(forgotten, legacy, skips_fix).await;
    }
}

#[tokio::test]
async fn legacy_fail_replay_cannot_infer_away_an_objection_its_report_did_not_keep() {
    for forgotten in [false, true] {
        assert_legacy_fail_needs_confirmation(forgotten).await;
    }
}

async fn assert_legacy_fail_needs_confirmation(forgotten: bool) {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let fixed = failed_then_fixed_at(&h, &lead, &workspace, Some("change.txt")).await;
    let [open, resolved] = &fixed.ids;
    let verdict = json!({"verdict": "fail", "base": fixed.failed_head, "head": fixed.shipped["commit"],
        "resolved_findings": [resolved, {"id": open, "status":"open"}],
        "findings": [{"title": "new leak", "blocking": true, "citation": "the request",
            "failure_scenario": "file descriptors never close",
            "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]});
    let middle = delta_review(&h, &lead, "One original blocker still stands.", verdict).await;
    let new = format!("{middle}:1");
    let mut tally = read_tally(&h, &lead).await;
    let legacy = tally["reports"][1].as_object_mut().unwrap();
    assert_eq!(legacy.remove("open_findings").unwrap(), json!([open]));
    assert_eq!(legacy.remove("version").unwrap(), "1");
    save_tally(&h, &lead, &tally).await;
    std::fs::write(workspace.join("cleanup.txt"), "closed the file\n").unwrap();
    git(&workspace, &["add", "cleanup.txt"]);
    git(&workspace, &["commit", "-qm", "Fix the separate leak"]);
    let delivered = record(&workspace);
    let verdict = json!({"verdict": "pass", "head": delivered["commit"], "findings": [],
        "resolved_findings": [new]});
    let pass = delta_review(&h, &lead, "Reviewed the delivered change.", verdict).await;
    assert_ne!(pass, middle);
    let tally = read_tally(&h, &lead).await;
    assert_eq!(tally["reports"][2]["resolved_findings"], json!([new]));
    if forgotten {
        h.backend.forget_delegated(&middle);
    }
    restart(&mut h).await;
    lead_completes(&h, &delivered, &[&pass]).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("a legacy fail with unknown dispositions cannot clear {open}");
    };
    assert!(
        error.contains(&format!("Open blocking finding IDs: {open}.")),
        "{error}"
    );
}

async fn assert_scope_survives_pruning(forgotten: bool, legacy: bool, skips_fix: bool) {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let fixed = failed_then_fixed(&h, &lead, &workspace).await;
    let middle = change(&workspace);
    let base = if skips_fix {
        &fixed.shipped["commit"]
    } else {
        &fixed.failed_head
    };
    let verdict = json!({"verdict": "fail", "base": base, "head": middle["commit"],
        "resolved_findings": fixed.ids, "findings": [{"title": "new leak", "blocking": true,
        "citation": "the request", "failure_scenario": "file descriptors never close",
        "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]});
    let middle_review = delta_review(&h, &lead, "VERDICT: FAIL", verdict).await;
    let id = format!("{middle_review}:1");
    let delivered = commit_fix(&workspace, "closed the file", std::slice::from_ref(&id));
    let verdict = json!({"verdict": "pass", "head": delivered["commit"],
        "findings": [], "resolved_findings": [id]});
    let pass = delta_review(&h, &lead, "VERDICT: PASS", verdict).await;
    let mut tally = read_tally(&h, &lead).await;
    let saved = &mut tally["reports"][1];
    assert_eq!(saved["base"], *base);
    assert_eq!(saved["resolved_findings"], json!(fixed.ids));
    assert_eq!(saved["version"], "1");
    if legacy {
        let saved = saved.as_object_mut().unwrap();
        for field in ["version", "base", "seen", "open_findings"] {
            saved.remove(field);
        }
        save_tally(&h, &lead, &tally).await;
    }
    if forgotten {
        h.backend.forget_delegated(&middle_review);
    }
    restart(&mut h).await;
    lead_completes(&h, &delivered, &[&pass]).await;
    let state = h.state(&item.id).await;
    if legacy || skips_fix {
        let QueueState::Failed { error, .. } = state else {
            panic!(
                "forgotten={forgotten}, legacy={legacy}: the delta cannot prove it read the fixes"
            );
        };
        let [one, two] = &fixed.ids;
        assert!(
            error.contains(&format!("Open blocking finding IDs: {one}, {two}.")),
            "{error}"
        );
    } else {
        assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    }
}

async fn restart(h: &mut Harness) {
    h.restart();
    archon_daemon::executor::recover(&h.ctx)
        .await
        .expect("recover the run table");
    h.dispatch().await;
}

async fn save_tally(h: &Harness, lead: &StageRun, tally: &Value) {
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&review_tally_key(&lead.id), &tally.to_string())
        .unwrap();
}

#[tokio::test]
async fn an_upgraded_recorded_fail_stands_with_or_without_its_child() {
    for forgotten in [false, true] {
        let mut h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = h.running().await.remove(0);
        let workspace = h.run(&item.id).await.workspace;
        let shipped = change(&workspace);
        let head = &shipped["commit"];
        let findings = json!([{"title": "drops the tail", "blocking": true}]);
        let event = fail(&h, &lead, head, None, findings);
        let reviewer = event.agent.unwrap();
        let legacy = json!({"fails": [{"agent": reviewer, "head": head, "findings": ["drops the tail"]}],
        "read": [reviewer], "every_fail_kept": true, "reports": [{
            "agent": reviewer, "model": "reviewer", "pass": false, "head": head, "base": null,
            "finding_count": 1, "findings": [{"description": "drops the tail", "blocking": true}],
            "resolved_findings": [], "seen": 1
        }]});
        save_tally(&h, &lead, &legacy).await;
        let verdict = json!({"verdict": "pass", "head": head, "findings": []});
        let pass = delta_review(&h, &lead, "Reviewed the change.", verdict).await;
        if forgotten {
            h.backend.forget_delegated(&reviewer);
        }
        restart(&mut h).await;
        lead_completes(&h, &shipped, &[&pass]).await;
        let QueueState::Failed { error, .. } = h.state(&item.id).await else {
            panic!("forgotten={forgotten}: the pre-upgrade fail still stands");
        };
        assert!(
            error.contains(&format!("reviewer {reviewer} failed the change at")),
            "{error}"
        );
        assert!(error.contains(&format!("{reviewer}:1")), "{error}");
    }
}

#[tokio::test]
async fn an_unreadable_omitted_fail_blocks_a_named_whole_pass_even_after_pruning() {
    for forgotten in [false, true] {
        assert_unreadable_fail_stands(forgotten).await;
    }
}

async fn assert_unreadable_fail_stands(forgotten: bool) {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let shipped = change(&workspace);
    let verdict = json!({"verdict":"pass", "head":shipped["commit"], "findings":[]});
    let pass = delta_review(&h, &lead, "Reviewed the whole change.", verdict).await;
    let omitted = fail(&h, &lead, &shipped["commit"], None, json!([]))
        .agent
        .unwrap();
    h.backend
        .unreadable_delegated(&omitted, "internal: database is locked");
    archon_daemon::executor::reviewer_settled(
        &h.ctx,
        lead.aether_agent.as_ref().unwrap(),
        &omitted,
    )
    .await
    .unwrap();
    let tally = read_tally(&h, &lead).await;
    assert!(
        tally["uncounted"][omitted.as_str()]["Unreadable"]
            .as_str()
            .is_some_and(|why| why.contains("database is locked"))
    );
    if forgotten {
        h.backend.forget_delegated(&omitted);
    }
    restart(&mut h).await;
    lead_completes(&h, &shipped, &[&pass]).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("forgotten={forgotten}: an unreadable result must refuse delivery");
    };
    assert!(error.contains(omitted.as_str()), "{error}");
    assert!(
        error.contains("has a result Aether could not show"),
        "{error}"
    );
}

#[tokio::test]
async fn a_pruned_child_with_a_readable_non_verdict_leaves_no_fail() {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let shipped = change(&workspace);
    let non_verdict = delta_review(&h, &lead, "Notes about how I reviewed.", json!({})).await;
    let tally = read_tally(&h, &lead).await;
    assert_eq!(tally["uncounted"][non_verdict.as_str()], "NoFail");
    h.backend.forget_delegated(&non_verdict);
    let verdict = json!({"verdict":"pass", "head":shipped["commit"], "findings":[]});
    let pass = delta_review(&h, &lead, "Reviewed the whole change.", verdict).await;
    restart(&mut h).await;
    lead_completes(&h, &shipped, &[&pass]).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

#[tokio::test]
async fn an_accepted_carried_resolution_stays_closed_on_the_next_retry() {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let fixed = failed_then_fixed(&h, &lead, &workspace).await;
    let [one, two] = &fixed.ids;
    let verdict = confirming(&fixed, json!([one]));
    let carried = delta_review(&h, &lead, "VERDICT: PASS", verdict).await;
    let delivered = change(&workspace);
    let verdict = json!({"verdict": "pass", "head": delivered["commit"], "findings": []});
    let pass = delta_review(&h, &lead, "Reviewed the head.", verdict).await;
    lead_completes(&h, &delivered, &[&fixed.first, &pass]).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the first attempt leaves the covering confirmation unlisted");
    };
    assert!(
        error.contains(&format!("Open blocking finding IDs: {one}, {two}.")),
        "{error}"
    );

    restart(&mut h).await;
    let (next, _) = retry_prompt(&h, &item).await;
    let later = change(&workspace);
    let verdict = json!({"verdict":"pass", "base":delivered["commit"],
        "head":later["commit"], "findings":[]});
    let pass = delta_review(&h, &next, "VERDICT: PASS", verdict).await;
    lead_completes(&h, &later, &[&pass]).await;
    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the second attempt settles only one blocker");
    };
    assert!(
        error.contains(&format!("Open blocking finding IDs: {two}.")),
        "{error}"
    );
    let stage = h.ctx.store.lock().await.stage_run(&next.id).unwrap();
    assert_eq!(
        stage.structured.unwrap()["review_rounds"]["findings"][one]["resolved_by"],
        carried.as_str()
    );

    restart(&mut h).await;
    let (_, prompt) = retry_prompt(&h, &item).await;
    assert!(prompt.contains(two), "missing open ID: {prompt}");
    assert!(
        !prompt.contains(one),
        "carried resolution lost in retry: {prompt}"
    );
}

#[tokio::test]
async fn a_refused_precheck_keeps_its_open_ids_when_the_lead_fails() {
    let mut h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let fixed = failed_then_fixed(&h, &lead, &workspace).await;
    let mut later = change(&workspace);
    let mut verdict = confirming(&fixed, json!(fixed.ids));
    verdict["base"] = fixed.shipped["commit"].clone();
    verdict["head"] = later["commit"].clone();
    let delta = delta_review(&h, &lead, "VERDICT: PASS", verdict).await;
    later["review"] = json!({"verdict": "pass", "reviewers": [fixed.first, delta]});
    let refused = crate::review_post::try_submit(&h, &lead, later)
        .await
        .unwrap_err()
        .to_string();
    let [one, two] = &fixed.ids;
    assert!(
        refused.contains(&format!("Open blocking finding IDs: {one}, {two}.")),
        "{refused}"
    );

    restart(&mut h).await;
    h.settle_running(|_| StageOutcome::Failed {
        error: "BLOCKED: need to address the findings".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    assert!(matches!(h.state(&item.id).await, QueueState::Failed { .. }));
    let (_, prompt) = retry_prompt(&h, &item).await;
    for id in &fixed.ids {
        assert!(prompt.contains(id), "retry missing {id}: {prompt}");
    }
}

async fn retry_prompt(h: &Harness, item: &QueueItem) -> (StageRun, String) {
    retry_on_branch_of(h, item).await;
    let retry = h.running().await.remove(0);
    let request = h
        .backend
        .requests()
        .into_iter()
        .find(|r| r.idempotency_key == retry.id.as_str())
        .expect("retry's spawn");
    let (_, prompt) = request
        .objective
        .split_once("## Open findings from the previous review")
        .unwrap_or_else(|| panic!("retry has no findings handoff: {}", request.objective));
    assert!(!prompt.trim().is_empty());
    (retry, prompt.to_owned())
}
