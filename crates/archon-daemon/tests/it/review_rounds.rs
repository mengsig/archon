use std::path::Path;

use archon_aether::events::{AetherEvent, EventKind};
use archon_aether::wire::TaskResult;
use archon_core::aether_ids::AetherAgentId;
use archon_core::protocol::Request;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun, review_tally_key};
use archon_daemon::pump;
use serde_json::{Value, json};

use crate::common::delivery::{change, pass_by};
use crate::common::{Harness, REVIEW_MODEL};
use crate::executor::adaptive_item;

pub(crate) async fn finish(h: &Harness, fixed: &Value, approvals: &[AetherAgentId]) {
    assert!(!approvals.is_empty());
    let mut built = fixed.clone();
    built["review"] = pass_by(approvals)["review"].clone();
    let result = StageOutcome::Completed {
        summary: "Reviewed".into(),
        structured: Some(built),
    };
    h.settle_running(|_| result.clone()).await;
}

pub(crate) fn fail(
    h: &Harness,
    lead: &StageRun,
    head: &Value,
    base: Option<&Value>,
    findings: Value,
) -> AetherEvent {
    reporter(
        h,
        lead,
        json!({"verdict": "fail", "head": head, "base": base, "findings": findings}),
    )
}

pub(crate) fn reporter(h: &Harness, lead: &StageRun, verdict: Value) -> AetherEvent {
    let parent = lead.aether_agent.clone().unwrap();
    let reviewer = h.backend.delegate(&parent, REVIEW_MODEL);
    report_event(h, lead, &reviewer, verdict)
}

fn report_event(
    h: &Harness,
    lead: &StageRun,
    reviewer: &AetherAgentId,
    verdict: Value,
) -> AetherEvent {
    h.backend.complete_delegated(reviewer, verdict.clone());
    AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: lead.aether_agent.clone(),
        run: None,
        kind: EventKind::TaskCompleted {
            result: TaskResult {
                summary: String::new(),
                structured: Some(verdict),
                artifacts: Vec::new(),
            },
        },
    }
}

pub(crate) async fn handle(h: &Harness, event: &AetherEvent) {
    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        pump::handle_fleet_event(&h.ctx, event),
    )
    .await
    .expect("a review event does not deadlock")
    .unwrap();
}

/// The findings notes delivered, each checked to be Archon's own trigger:
/// a message would reach the lead labelled an operator instruction.
pub(crate) fn findings_notes(h: &Harness) -> Vec<String> {
    let findings = |note: &String| note.starts_with("These blocking findings are open");
    let messages = h.backend.messages().into_iter().map(|(_, note)| note);
    let notes: Vec<String> = h
        .backend
        .notes()
        .into_iter()
        .map(|(_, note)| note)
        .collect();
    assert_eq!(
        messages.filter(findings).count(),
        notes.iter().filter(|note| findings(note)).count(),
        "every findings note is sent as Archon's"
    );
    notes.into_iter().filter(findings).collect()
}

pub(crate) async fn use_issued_probe_rules(h: &Harness, lead: &StageRun) {
    let spawn = h.kv(&format!("spawn_request:{}", lead.id)).await.unwrap();
    let spawn: Value = serde_json::from_str(&spawn).unwrap();
    let issued = spawn["request"]["instructions"].as_str().unwrap();
    let marker = archon_pipeline::contract::FIX_REVIEW_RULE;
    let prior = issued
        .replace("REVIEW VERDICT:", archon_pipeline::contract::PROBE_RULE)
        .replace(marker, "")
        .replace(archon_pipeline::child_brief::INSPECTION_RULE, "");
    assert!(!archon_pipeline::contract::has_fix_review_order(&prior));
    crate::link_common::amend_spawn_request(&h.ctx, lead, "instructions", json!(prior)).await;
}

/// Only open blockers start another review. A pass whose findings are all
/// follow-ups gets no note: the lead looped on such notes until it timed out.
#[tokio::test]
async fn follow_up_findings_start_no_further_review() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let findings = json!([
        {"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}},
        {"title": "rename the helper", "blocking": false}
    ]);
    let failed = fail(&h, &lead, &first["commit"], None, findings);
    let blocker = format!("{}:1", failed.agent.as_ref().unwrap());
    handle(&h, &failed).await;
    let notes = findings_notes(&h);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains(&blocker), "{}", notes[0]);
    assert!(!notes[0].contains("rename the helper"), "{}", notes[0]);

    let second = change(&workspace);
    let verdict = json!({
        "verdict": "pass", "head": second["commit"], "base": first["commit"],
        "resolved_findings": [blocker],
        "findings": [{"title": "tidy the docs", "blocking": false}]
    });
    handle(&h, &reporter(&h, &lead, verdict)).await;
    assert_eq!(
        findings_notes(&h).len(),
        1,
        "a follow-up-only pass is told nothing"
    );
    assert_eq!(h.running().await[0].id, lead.id, "the lead keeps its turn");
}

/// A lead resumed after a re-review replaced a blocker's probe is handed that finding as
/// last worded, with the probe it then carried: never the first wording's stale one.
#[tokio::test]
async fn a_resumed_lead_is_handed_a_blockers_latest_wording_and_probe() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    use_issued_probe_rules(&h, &lead).await;
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let probe =
        |observed: &str| json!({"command": "cargo test", "expected": "ok", "observed": observed});
    let first = change(&workspace);
    let found = json!([{"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": probe("FAILED once")}]);
    let failed = fail(&h, &lead, &first["commit"], None, found);
    let blocker = format!("{}:1", failed.agent.as_ref().unwrap());
    handle(&h, &failed).await;
    let second = change(&workspace);
    let reprobed = json!([{"title": "still missing", "id": blocker, "blocking": true, "citation": "the request", "probe": probe("FAILED twice")}]);
    let upheld = fail(
        &h,
        &lead,
        &second["commit"],
        Some(&first["commit"]),
        reprobed,
    );
    handle(&h, &upheld).await;

    h.backend.fail_agent(lead.aether_agent.as_ref().unwrap());
    h.settle_running(|_| StageOutcome::Failed {
        error: "engine died".into(),
        infra: true,
    })
    .await;
    h.dispatch().await;
    let resumed = h.running().await.remove(0);
    assert_ne!(lead.id, resumed.id);
    let prompt = h.backend.resumed_with(&resumed);
    let latest = r#"still missing (citation: the request; probe: {"command":"cargo test","expected":"ok","observed":"FAILED twice"})"#;
    assert!(
        prompt.contains(&format!("- {blocker}: {latest}")),
        "{prompt}"
    );
    assert!(
        !prompt.contains("FAILED once"),
        "the replaced probe is not handed on: {prompt}"
    );
}

/// Aether settles a reviewer's task seconds before it lists the agent
/// completed: the note waits for `agent.completed` and lists that verdict.
#[tokio::test]
async fn a_verdict_read_when_its_agent_completes_is_told_then() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let findings = json!([{"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let verdict = json!({"verdict": "fail", "head": first["commit"], "findings": findings});
    let reviewer = review_settling_live(&h, &lead, verdict).await;
    assert!(
        findings_notes(&h).is_empty(),
        "an unread verdict sends no note"
    );
    agent_completed(&h, &lead, &reviewer).await;
    let notes = findings_notes(&h);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains(&format!("{reviewer}:1")), "{}", notes[0]);

    let second = change(&workspace);
    let findings = json!([{"title": "malformed record panics", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let verdict = json!({"verdict": "fail", "head": second["commit"], "base": first["commit"], "findings": findings});
    let later = review_settling_live(&h, &lead, verdict).await;
    assert_eq!(
        findings_notes(&h).len(),
        1,
        "no stale list goes under {later}"
    );
    agent_completed(&h, &lead, &later).await;
    agent_completed(&h, &lead, &later).await;
    let notes = findings_notes(&h);
    assert_eq!(notes.len(), 2, "a replay sends no copy: {notes:?}");
    assert!(notes[1].contains(&format!("{later}:1")), "{}", notes[1]);
}

/// A new reviewer of `lead` whose task completed with `verdict` while Aether
/// still lists it live, and the pump handling that task's event.
async fn review_settling_live(h: &Harness, lead: &StageRun, verdict: Value) -> AetherAgentId {
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    h.backend.settle_delegated_task(&reviewer, verdict.clone());
    let mut event = child_event(lead, &reviewer);
    event.kind = EventKind::TaskCompleted {
        result: TaskResult {
            summary: String::new(),
            structured: Some(verdict),
            artifacts: Vec::new(),
        },
    };
    handle(h, &event).await;
    reviewer
}

async fn agent_completed(h: &Harness, lead: &StageRun, reviewer: &AetherAgentId) {
    h.backend
        .end_delegated(reviewer, archon_core::ports::DescendantState::Completed);
    handle(h, &child_event(lead, reviewer)).await;
}

/// An `agent.completed` event of `lead`'s child `reviewer`.
fn child_event(lead: &StageRun, reviewer: &AetherAgentId) -> AetherEvent {
    AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: lead.aether_agent.clone(),
        run: None,
        kind: EventKind::AgentCompleted,
    }
}

pub(crate) async fn retry_on_branch_of(h: &Harness, item: &QueueItem) {
    h.cli(Request::RetryItem {
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        fresh: false,
        brief_append: None,
        stage_timeouts: Default::default(),
    })
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(12), h.dispatch())
        .await
        .expect("retry issues or refuses its lead");
}

pub(crate) async fn read_tally(h: &Harness, lead: &StageRun) -> Value {
    let key = review_tally_key(&lead.id);
    let store = h.ctx.store.lock().await;
    serde_json::from_str(&store.kv_get(&key).unwrap().unwrap()).unwrap()
}

#[tokio::test]
async fn a_pass_must_confirm_the_blocker_even_if_the_lead_omits_its_reviewer() {
    for (claim, named, whole, ship) in [
        ("omitted", false, false, false),
        ("still open", true, false, false),
        ("resolved", true, false, true),
        ("omitted", false, true, false),
        ("omitted", true, true, false),
        ("resolved", true, true, true),
    ] {
        let h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = h.running().await.remove(0);
        use_issued_probe_rules(&h, &lead).await;
        let workspace = h.run(&item.id).await.workspace;
        let first = change(&workspace);
        let fail = fail(
            &h,
            &lead,
            &first["commit"],
            None,
            json!([{"title": "invalid input panics", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]),
        );
        handle(&h, &fail).await;
        let failed = fail.agent.unwrap();
        let id = format!("{failed}:1");
        let fixed = change(&workspace);
        let mut result = json!({"verdict": "pass", "head": fixed["commit"], "base": first["commit"], "findings": []});
        if whole {
            result.as_object_mut().unwrap().remove("base");
        }
        match claim {
            "still open" => {
                result["findings"] = json!([{"title": "still open", "blocking": false, "id": id}])
            }
            "resolved" => result["resolved_findings"] = json!([id]),
            _ => {}
        }
        let delta = reporter(&h, &lead, result);
        handle(&h, &delta).await;
        let mut approvals = vec![delta.agent.unwrap()];
        if named {
            approvals.push(failed);
        }
        finish(&h, &fixed, &approvals).await;
        h.dispatch().await;
        if ship {
            assert!(matches!(
                h.state(&item.id).await,
                QueueState::Succeeded { .. }
            ));
        } else {
            let QueueState::Failed { error, .. } = h.state(&item.id).await else {
                panic!("{claim}: a missing disposition must block shipping")
            };
            assert!(
                error.contains(&format!(
                    "no subsequent review confirmed blocker {id} resolved"
                )),
                "{error}"
            );
        }
    }
}

#[tokio::test]
async fn a_reopened_blocker_needs_a_resolution_after_the_reopening() {
    for close_again in [false, true] {
        let h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = h.running().await.remove(0);
        use_issued_probe_rules(&h, &lead).await;
        let workspace = h.run(&item.id).await.workspace;
        let initial = change(&workspace);
        let first = fail(
            &h,
            &lead,
            &initial["commit"],
            None,
            json!([{"title": "invalid input panics", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]),
        );
        handle(&h, &first).await;
        let first = first.agent.unwrap();
        let id = format!("{first}:1");
        let (b, fixed) = delta_pass(
            &h,
            &lead,
            &workspace,
            &initial["commit"],
            json!([id]),
            json!([]),
        )
        .await;
        let reopened = json!([{"title": "still open", "blocking": false, "id": id}]);
        let (c, last) =
            delta_pass(&h, &lead, &workspace, &fixed["commit"], json!([]), reopened).await;
        let mut reviewers = vec![first, b, c];
        let head = if close_again {
            let (d, closed) = delta_pass(
                &h,
                &lead,
                &workspace,
                &last["commit"],
                json!([id]),
                json!([]),
            )
            .await;
            reviewers.push(d);
            closed
        } else {
            last
        };
        finish(&h, &head, &reviewers).await;
        h.dispatch().await;
        check_reopened(&h, &item, &lead, &id, close_again).await;
    }
}

async fn delta_pass(
    h: &Harness,
    lead: &StageRun,
    workspace: &Path,
    base: &Value,
    resolved: Value,
    findings: Value,
) -> (AetherAgentId, Value) {
    let changed = change(workspace);
    assert_ne!(changed["commit"], *base);
    let review = reporter(
        h,
        lead,
        json!({"verdict": "pass", "head": changed["commit"], "base": base, "resolved_findings": resolved, "findings": findings}),
    );
    handle(h, &review).await;
    (review.agent.unwrap(), changed)
}

async fn check_reopened(h: &Harness, item: &QueueItem, lead: &StageRun, id: &str, closed: bool) {
    let stage = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    let history = &stage.structured.unwrap()["review_rounds"];
    assert_eq!(
        history["rounds"][0]["reviews"][0]["next_round_resolved"],
        true
    );
    assert_eq!(
        history["rounds"][2]["reviews"][0]["finding_ids"],
        json!([id])
    );
    if closed {
        assert!(matches!(
            h.state(&item.id).await,
            QueueState::Succeeded { .. }
        ));
        assert_eq!(history["findings"][id]["resolved_in"]["number"], 4);
    } else {
        let QueueState::Failed { error, .. } = h.state(&item.id).await else {
            panic!("the reopened finding still blocks")
        };
        assert!(
            error.contains(&format!(
                "no subsequent review confirmed blocker {id} resolved"
            )),
            "{error}"
        );
        assert!(history["findings"][id]["resolved_in"].is_null());
    }
}
