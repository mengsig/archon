//! Focused integration tests for the persistent-reviewer flow:
//! 1. Pass in round 1.
//! 2. Fail, then a fix, then a pass in round 2 with the same reviewer agent.
//! 3. Escalation starts exactly one second reviewer, and the fixer receives both lists.
//! 4. A third reviewer request is refused.
//! 5. Round cap with committed work delivers with the incomplete note and count.
//! 6. Unreadable verdict: one restate request, then delivery with the note.
//! 7. A reviewer blocked by the parallel cap waits and starts once a slot frees.
//! 8. A pinned `<stage>.review` overrides the lead's choice.

use archon_core::aether_ids::AetherAgentId;
use archon_core::autonomy::AutonomyPatch;
use archon_core::config::Config;
use archon_core::model::ModelPlanDraft;
use archon_core::model_tier::{CatalogModel, ModelCatalog, Tier};
use archon_core::ports::DescendantState;
use archon_core::protocol::{EnqueueRequest, Reply, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{RunState, StageOutcome, StageRun, StageState};
use archon_daemon::executor;
use serde_json::{Value, json};

use crate::common::delivery::{FakeGh, add_origin, change, pass_by};
use crate::common::{Harness, REPO_NAME, REVIEW_MODEL};
use crate::executor::adaptive_item;

const SECOND_REVIEW_MODEL: &str = "codex/sol";

async fn submit_verdict(
    h: &Harness,
    agent: &AetherAgentId,
    summary: &str,
    structured: Option<Value>,
) -> Result<Reply, archon_core::error::ArchonError> {
    h.cli(Request::SubmitVerdict {
        caller: Some(agent.clone()),
        summary: summary.to_owned(),
        structured,
        restating: false,
    })
    .await
}

fn ship_with(mut ship: Value, extra: Value) -> Value {
    ship.as_object_mut()
        .expect("ship object")
        .extend(extra.as_object().expect("extra object").clone());
    ship
}

fn finish_with_ship(ship: Value, review: Option<Value>) -> StageOutcome {
    let structured = match review {
        Some(review) => ship_with(ship, review),
        None => ship,
    };
    StageOutcome::Completed {
        summary: "Implemented and verified the change.".into(),
        structured: Some(structured),
    }
}

fn notes_for(h: &Harness, agent: &AetherAgentId) -> Vec<String> {
    h.backend
        .notes()
        .into_iter()
        .filter(|(to, _)| to == agent)
        .map(|(_, text)| text)
        .collect()
}

fn failing_verdict(
    head: &Value,
    base: Option<&str>,
    findings: Value,
    escalate: Option<Value>,
) -> Value {
    let mut obj = json!({
        "verdict": "fail",
        "head": head,
        "findings": findings,
    });
    if let Some(base) = base {
        obj["base"] = json!(base);
    }
    if let Some(esc) = escalate {
        obj["escalate"] = esc;
    }
    obj
}

fn passing_verdict(head: &Value, base: Option<&str>, resolved: Vec<String>) -> Value {
    let mut obj = json!({
        "verdict": "pass",
        "head": head,
        "findings": [],
        "resolved_findings": resolved,
    });
    if let Some(base) = base {
        obj["base"] = json!(base);
    }
    obj
}

fn blocking_finding(title: &str) -> Value {
    json!({
        "title": title,
        "blocking": true,
        "evidence": ["src/lib.rs:12"],
    })
}

async fn setup_shipping_adaptive() -> (Harness, FakeGh, QueueItem, StageRun, std::path::PathBuf) {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&stage.run).unwrap().workspace;
    (h, gh, item, stage, workspace)
}

async fn admit_reviewer(
    h: &Harness,
    stage: &StageRun,
    lead: &AetherAgentId,
    model: &str,
) -> (AetherAgentId, Option<String>) {
    let reviewer = h.backend.delegate(lead, model);
    h.ctx
        .store
        .lock()
        .await
        .record_delegation_event(&reviewer, lead, &model.parse().unwrap(), 1)
        .unwrap();
    let refusal = executor::on_reviewer_created(&h.ctx, stage, lead, &reviewer)
        .await
        .unwrap();
    (reviewer, refusal)
}

async fn delivered_summary(h: &Harness, item: &QueueItem) -> String {
    let run = h.run(&item.id).await;
    let RunState::Succeeded { summary } = run.state else {
        panic!("expected delivered run to succeed, got {:?}", run.state);
    };
    summary
}

/// 1. Pass in round 1: one reviewer passes the committed change and delivery keeps `REVIEW: pass`.
#[tokio::test]
async fn pass_in_round_1() {
    let (h, gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap().clone();
    let committed = change(&workspace);

    let (r1, refusal) = admit_reviewer(&h, &stage, &lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let pass = passing_verdict(&committed["commit"], None, Vec::new());
    assert!(matches!(
        submit_verdict(&h, &r1, "clean pass", Some(pass.clone()))
            .await
            .unwrap(),
        Reply::Ok
    ));
    h.backend.complete_delegated(&r1, pass);

    let outcome = finish_with_ship(committed, Some(pass_by(std::slice::from_ref(&r1))));
    h.settle_running(|_| outcome.clone()).await;

    let saved = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert_eq!(saved.state, StageState::Completed);
    let summary = delivered_summary(&h, &item).await;
    assert!(
        summary.contains(&format!("REVIEW: pass, by {REVIEW_MODEL} (agent {r1})")),
        "delivered summary missing REVIEW: pass: {summary}"
    );
    let (_title, body) = gh.created();
    assert!(
        body.contains(&format!("REVIEW: pass, by {REVIEW_MODEL} (agent {r1})")),
        "PR body missing REVIEW: pass: {body}"
    );
}

/// 2. Fail, then a fix, then a pass in round 2 with the SAME persistent reviewer agent.
#[tokio::test]
async fn fail_fix_then_pass_in_round_2_with_same_reviewer() {
    let (h, gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap().clone();
    let round1 = change(&workspace);

    let (r1, refusal) = admit_reviewer(&h, &stage, &lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);

    // Round 1: same live reviewer fails via submit_verdict (keeps session open).
    let fail1 = failing_verdict(
        &round1["commit"],
        None,
        json!([blocking_finding("missing null check")]),
        None,
    );
    assert!(matches!(
        submit_verdict(&h, &r1, "round 1 fail", Some(fail1))
            .await
            .unwrap(),
        Reply::Ok
    ));
    let lead_notes = notes_for(&h, &lead);
    assert!(
        lead_notes
            .iter()
            .any(|n| n.contains("missing null check") && n.contains(&format!("{r1}:1"))),
        "lead should receive round 1 findings: {lead_notes:?}"
    );
    assert!(h.backend.cancelled().is_empty(), "reviewer stays alive");

    // Lead commits fix and sends fix commits (base=round1, head=round2) to the SAME reviewer.
    let round2 = change(&workspace);
    let pass2 = passing_verdict(
        &round2["commit"],
        round1["commit"].as_str(),
        vec![format!("{r1}:1")],
    );
    assert!(matches!(
        submit_verdict(&h, &r1, "round 2 pass", Some(pass2.clone()))
            .await
            .unwrap(),
        Reply::Ok
    ));
    h.backend.complete_delegated(&r1, pass2);

    let outcome = finish_with_ship(round2, Some(pass_by(std::slice::from_ref(&r1))));
    h.settle_running(|_| outcome.clone()).await;

    let saved = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert_eq!(saved.state, StageState::Completed);
    let summary = delivered_summary(&h, &item).await;
    assert!(
        summary.contains(&format!("REVIEW: pass, by {REVIEW_MODEL} (agent {r1})")),
        "expected same reviewer pass in summary: {summary}"
    );
    let (_title, body) = gh.created();
    assert!(body.contains(&format!("REVIEW: pass, by {REVIEW_MODEL} (agent {r1})")));
}

/// 3. Escalation starts exactly one second reviewer, and the fixer receives both lists.
#[tokio::test]
async fn escalation_starts_one_second_reviewer_and_fixer_gets_both_lists() {
    let (h, gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap().clone();
    let round1 = change(&workspace);

    let (r1, refusal) = admit_reviewer(&h, &stage, &lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);

    let escalate = json!({
        "model": SECOND_REVIEW_MODEL,
        "focus": "auth middleware",
        "reason": "touches credential verification"
    });
    let fail1 = failing_verdict(
        &round1["commit"],
        None,
        json!([blocking_finding("missing auth check")]),
        Some(escalate),
    );
    assert!(matches!(
        submit_verdict(&h, &r1, "fail + escalate", Some(fail1))
            .await
            .unwrap(),
        Reply::Ok
    ));
    let notes_after_r1 = notes_for(&h, &lead);
    assert!(
        notes_after_r1
            .iter()
            .any(|n| n.contains(SECOND_REVIEW_MODEL)
                && n.contains("auth middleware")
                && n.contains("touches credential verification")),
        "lead should be told of escalation request: {notes_after_r1:?}"
    );

    // Lead starts the ONE additional reviewer.
    let (r2, refusal) = admit_reviewer(&h, &stage, &lead, SECOND_REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let fail2 = failing_verdict(
        &round1["commit"],
        None,
        json!([blocking_finding("token expiry not checked")]),
        None,
    );
    assert!(matches!(
        submit_verdict(&h, &r2, "second reviewer fail", Some(fail2))
            .await
            .unwrap(),
        Reply::Ok
    ));

    // Fixer receives BOTH lists in the combined findings handoff note.
    let latest_notes = notes_for(&h, &lead);
    assert!(
        latest_notes
            .iter()
            .any(|n| n.contains("missing auth check") && n.contains("token expiry not checked")),
        "fixer should receive both reviewers' findings: {latest_notes:?}"
    );

    // Fixer addresses both lists; each persistent reviewer verifies its own findings.
    let round2 = change(&workspace);
    let pass1 = passing_verdict(
        &round2["commit"],
        round1["commit"].as_str(),
        vec![format!("{r1}:1")],
    );
    let pass2 = passing_verdict(
        &round2["commit"],
        round1["commit"].as_str(),
        vec![format!("{r2}:1")],
    );
    assert!(matches!(
        submit_verdict(&h, &r1, "r1 pass", Some(pass1.clone()))
            .await
            .unwrap(),
        Reply::Ok
    ));
    assert!(matches!(
        submit_verdict(&h, &r2, "r2 pass", Some(pass2.clone()))
            .await
            .unwrap(),
        Reply::Ok
    ));
    h.backend.complete_delegated(&r1, pass1);
    h.backend.complete_delegated(&r2, pass2);

    let outcome = finish_with_ship(round2, Some(pass_by(&[r1.clone(), r2.clone()])));
    h.settle_running(|_| outcome.clone()).await;

    let saved = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert_eq!(saved.state, StageState::Completed);
    let summary = delivered_summary(&h, &item).await;
    assert!(summary.contains(&format!("agent {r1}")) && summary.contains(&format!("agent {r2}")));
    let (_title, body) = gh.created();
    assert!(body.contains(&format!("agent {r1}")) && body.contains(&format!("agent {r2}")));
}

/// 4. A third reviewer request is refused (both via escalate field and via delegation).
#[tokio::test]
async fn third_reviewer_request_is_refused() {
    let (h, _gh, _item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap().clone();
    let committed = change(&workspace);

    let (r1, refusal) = admit_reviewer(&h, &stage, &lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let mut pass = passing_verdict(&committed["commit"], None, vec![]);
    pass["escalate"] =
        json!({"model":SECOND_REVIEW_MODEL,"focus":"the whole change","reason":"coverage"});
    assert!(matches!(
        submit_verdict(&h, &r1, "pass with escalation", Some(pass))
            .await
            .unwrap(),
        Reply::Ok
    ));
    let (r2, refusal) = admit_reviewer(&h, &stage, &lead, SECOND_REVIEW_MODEL).await;
    assert_eq!(refusal, None);

    // Path A: Reviewer 2 tries to escalate to a 3rd reviewer.
    let third_esc = json!({
        "model": "c/third",
        "focus": "everything",
        "reason": "want one more opinion"
    });
    let fail2 = failing_verdict(
        &committed["commit"],
        None,
        json!([blocking_finding("needs another look")]),
        Some(third_esc),
    );
    let err = submit_verdict(&h, &r2, "escalate again", Some(fail2))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("reviewer cap reached")
            && err.to_string().contains("third reviewer request refused"),
        "expected cap refusal on escalate: {err}"
    );

    // Path B: Lead tries to start a 3rd reviewer child directly.
    let (_r3, refusal) = admit_reviewer(&h, &stage, &lead, "c/third").await;
    let refusal = refusal.expect("3rd reviewer must be refused");
    assert!(
        refusal.contains("reviewer cap reached")
            && refusal.contains("third reviewer request refused"),
        "unexpected refusal: {refusal}"
    );
}

/// 5. Round cap (3 rounds) with committed work delivers with `REVIEW: incomplete` and count.
#[tokio::test]
async fn round_cap_with_committed_work_delivers_with_incomplete_note_and_count() {
    let (h, gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap().clone();
    let (r1, refusal) = admit_reviewer(&h, &stage, &lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);

    let h1 = change(&workspace);
    let f1 = failing_verdict(
        &h1["commit"],
        None,
        json!([
            blocking_finding("race condition in cache invalidation"),
            blocking_finding("unbounded retry loop on timeout"),
        ]),
        None,
    );
    assert!(matches!(
        submit_verdict(&h, &r1, "round 1 fail", Some(f1))
            .await
            .unwrap(),
        Reply::Ok
    ));

    let h2 = change(&workspace);
    let f2 = failing_verdict(
        &h2["commit"],
        h1["commit"].as_str(),
        json!([blocking_finding("race condition in cache invalidation")]),
        None,
    );
    assert!(matches!(
        submit_verdict(&h, &r1, "round 2 fail", Some(f2))
            .await
            .unwrap(),
        Reply::Ok
    ));

    let h3 = change(&workspace);
    let f3 = failing_verdict(
        &h3["commit"],
        h2["commit"].as_str(),
        json!([blocking_finding("race condition in cache invalidation")]),
        None,
    );
    assert!(matches!(
        submit_verdict(&h, &r1, "round 3 fail", Some(f3))
            .await
            .unwrap(),
        Reply::Ok
    ));

    // Stage is NOT killed on round cap; lead is notified to commit and deliver.
    assert!(
        h.backend.cancelled().is_empty(),
        "stage must not be cancelled"
    );
    let lead_notes = notes_for(&h, &lead);
    assert!(
        lead_notes
            .iter()
            .any(|n| n.contains("Review round cap (3 rounds)") && n.contains("REVIEW: incomplete")),
        "lead should be notified of round cap: {lead_notes:?}"
    );

    // Lead stops live reviewer and completes with committed ship record (no passing review).
    h.backend.end_delegated(&r1, DescendantState::Stopped);
    let outcome = finish_with_ship(h3, None);
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;

    let saved = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert_eq!(saved.state, StageState::Completed);
    let summary = delivered_summary(&h, &item).await;
    assert!(
        summary.contains("REVIEW: incomplete: round cap (3 rounds); open blocking findings: 2"),
        "delivered summary missing incomplete line: {summary}"
    );
    assert!(
        summary.contains("race condition in cache invalidation"),
        "{summary}"
    );
    assert!(
        summary.contains("unbounded retry loop on timeout"),
        "{summary}"
    );

    let (_title, body) = gh.created();
    assert!(
        body.contains("REVIEW: incomplete: round cap (3 rounds); open blocking findings: 2"),
        "PR body missing incomplete line: {body}"
    );
    assert!(
        body.contains("race condition in cache invalidation"),
        "{body}"
    );
    assert!(body.contains("unbounded retry loop on timeout"), "{body}");
}

/// 6. Unreadable verdict: one restate request to the same reviewer, then delivery with the note.
#[tokio::test]
async fn unreadable_verdict_restates_once_then_delivers_incomplete() {
    let (h, gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap().clone();
    let committed = change(&workspace);

    let (r1, refusal) = admit_reviewer(&h, &stage, &lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);

    executor::reviewer_message(&h.ctx, &lead, &r1, "Where are the UI screenshots?")
        .await
        .unwrap();
    assert!(notes_for(&h, &r1).is_empty());

    // First unreadable verdict via message -> ONE restate request sent back to the SAME reviewer.
    executor::reviewer_message(
        &h.ctx,
        &lead,
        &r1,
        "REVIEW VERDICT: Looks pretty good overall, maybe check logs.",
    )
    .await
    .unwrap();
    let r1_notes_1 = notes_for(&h, &r1);
    assert_eq!(
        r1_notes_1.len(),
        1,
        "exactly one restate request: {r1_notes_1:?}"
    );
    assert!(
        r1_notes_1[0].contains("Restate your verdict once"),
        "{}",
        r1_notes_1[0]
    );

    // Second unreadable verdict -> restate limit reached, lead told to deliver incomplete.
    executor::reviewer_message(
        &h.ctx,
        &lead,
        &r1,
        "REVIEW VERDICT: Still looks fine to me!",
    )
    .await
    .unwrap();
    let lead_notes = notes_for(&h, &lead);
    assert!(
        lead_notes
            .iter()
            .any(|n| n.contains("after one restate request") && n.contains("REVIEW: incomplete")),
        "lead should be told to deliver incomplete: {lead_notes:?}"
    );

    // Lead stops live reviewer, commits and finishes with ship record -> Archon delivers with REVIEW: incomplete.
    h.backend.end_delegated(&r1, DescendantState::Stopped);
    let outcome = finish_with_ship(committed, None);
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;

    let saved = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    assert_eq!(saved.state, StageState::Completed);
    let summary = delivered_summary(&h, &item).await;
    assert!(
        summary.contains(
            "REVIEW: incomplete: unreadable verdict after restate; open blocking findings: 0"
        ),
        "delivered summary missing unreadable incomplete note: {summary}"
    );
    let (_title, body) = gh.created();
    assert!(
        body.contains(
            "REVIEW: incomplete: unreadable verdict after restate; open blocking findings: 0"
        ),
        "PR body missing unreadable incomplete note: {body}"
    );
}

/// 7. A reviewer blocked by the parallel cap waits (never cancelled, does not consume reviewer cap)
/// and starts once a slot frees.
#[tokio::test]
async fn reviewer_blocked_by_parallel_cap_waits_and_starts_when_slot_frees() {
    let mut config = Config::default();
    config.limits.max_parallel_agents = 2;
    let h = Harness::with_config(config).await;
    let _gh = FakeGh::install(&h);
    add_origin(&h);

    // Start two live stages, occupying both parallel-agent slots.
    let _item1 = crate::executor::planned_item(&h, "adaptive", &["build"]).await;
    let _item2 = crate::executor::planned_item(&h, "adaptive", &["build"]).await;
    let running = h.running().await;
    assert_eq!(running.len(), 2, "two live stages fill cap=2");
    let stage1 = running[0].clone();
    let stage2 = running[1].clone();
    let lead1 = stage1.aether_agent.as_ref().unwrap().clone();

    // Stage 1 delegates reviewer r1 while cap=2 is full -> paused to wait, NEVER cancelled!
    let r1 = h.backend.delegate(&lead1, REVIEW_MODEL);
    let refusal = executor::on_reviewer_created(&h.ctx, &stage1, &lead1, &r1)
        .await
        .unwrap();
    assert_eq!(
        refusal, None,
        "waiting reviewer must never be refused/cancelled"
    );
    assert_eq!(
        h.backend.paused_agents(),
        vec![r1.clone()],
        "blocked reviewer must be paused to wait for a slot"
    );
    assert!(
        h.backend.resumed_agents().is_empty(),
        "reviewer must remain paused while cap is full"
    );
    assert!(
        h.backend.cancelled().is_empty(),
        "never cancelled while waiting"
    );

    // Stage 2 finishes, freeing a parallel-agent slot -> waiting reviewer resumes!
    let stage2_agent = stage2.aether_agent.as_ref().unwrap().clone();
    executor::stage_settled(
        &h.ctx,
        &stage2_agent,
        StageOutcome::Failed {
            error: "BLOCKED: stopped to free slot".into(),
            infra: false,
        },
    )
    .await
    .unwrap();

    assert_eq!(
        h.backend.resumed_agents(),
        vec![r1.clone()],
        "waiting reviewer must resume once a parallel slot frees"
    );
}

#[tokio::test]
async fn a_waiting_lead_lends_its_only_slot_to_the_reviewer() {
    let mut config = Config::default();
    config.limits.max_parallel_agents = 1;
    let h = Harness::with_config(config).await;
    crate::executor::planned_item(&h, "adaptive", &["build"]).await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.as_ref().unwrap();
    let (reviewer, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refused, None);
    assert_eq!(h.backend.paused_agents(), std::slice::from_ref(&reviewer));
    let waiting = archon_aether::events::AetherEvent {
        seq: 42,
        at: archon_core::now(),
        agent: Some(lead.clone()),
        task: None,
        parent: None,
        run: None,
        kind: archon_aether::events::EventKind::AgentWaiting { idle: false },
    };
    crate::review_rounds::handle(&h, &waiting).await;
    assert_eq!(h.backend.resumed_agents(), [reviewer]);
    assert!(h.backend.cancelled().is_empty());
}

/// 8. A pinned `<stage>.review` overrides the lead's agentic model choice.
#[tokio::test]
async fn pinned_stage_review_overrides_lead_choice() {
    let h = Harness::new().await;
    add_origin(&h);
    let entry = |model: &str, tier| CatalogModel {
        model: model.parse().unwrap(),
        tier: Some(tier),
        is_default: false,
    };
    let lead_model = "claude-code/lead";
    let pinned_model = "codex/pinned-reviewer";
    let other_model = "codex/other-reviewer";
    h.set_catalog(ModelCatalog::new(vec![
        entry(lead_model, Tier::Balanced),
        entry(pinned_model, Tier::Strong),
        entry(other_model, Tier::Balanced),
    ]))
    .await;

    let plan: ModelPlanDraft = serde_json::from_value(json!({
        "build": [{"model": lead_model, "effort": "medium"}],
        "build.review": [{"model": pinned_model, "effort": "medium"}],
    }))
    .unwrap();
    let req = EnqueueRequest {
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some("adaptive".into()),
        title: "pinned review test".into(),
        brief: "verify build.review pin overrides lead choice".into(),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: plan,
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: AutonomyPatch::default(),
        origin: None,
    };
    let Reply::Item(item) = h.cli(Request::Enqueue(req)).await.unwrap() else {
        panic!("expected enqueued item");
    };
    assert_eq!(item.state, QueueState::Queued);
    h.dispatch().await;

    let requests = h.backend.requests();
    let spawn = requests.last().expect("spawned build stage");
    assert!(
        spawn.instructions.contains(pinned_model)
            && spawn
                .instructions
                .contains("Archon cancels a child labelled `reviewer` on any other"),
        "contract should enforce pinned reviewer model: {}",
        spawn.instructions
    );
    let policy = spawn
        .delegation_policy
        .as_ref()
        .expect("delegation policy sent");
    let exempt: Vec<String> = policy
        .exempt_models
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        exempt,
        vec![pinned_model.to_owned()],
        "exempt_models must hold only the pinned reviewer model"
    );
}
