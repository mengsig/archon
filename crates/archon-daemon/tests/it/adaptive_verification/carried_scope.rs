use archon_core::pull_request::OntoTarget;
use archon_pipeline::review::roles::{ReviewBudgetLedger, RoleRecordKind};

use super::*;

async fn delivering_harness() -> Harness {
    let h = Harness::with_config(roles_config()).await;
    add_origin(&h);
    FakeGh::install(&h);
    h
}

fn enqueue_request(onto: Option<OntoTarget>) -> EnqueueRequest {
    EnqueueRequest {
        intent: None,
        onto,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(crate::common::REPO_NAME.into())),
        pipeline: Some("adaptive".into()),
        title: "carried change".into(),
        brief: "change the library".into(),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: Default::default(),
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: AutonomyPatch {
            review: Some(ReviewLevel::Standard),
            ..Default::default()
        },
        origin: None,
    }
}

/// Enqueue and start an item; returns it, its run's workspace and its lead.
async fn start(
    h: &Harness,
    onto: Option<OntoTarget>,
) -> (QueueItem, std::path::PathBuf, AetherAgentId) {
    let Reply::Item(item) = h
        .cli(Request::Enqueue(enqueue_request(onto)))
        .await
        .unwrap()
    else {
        panic!("enqueue must return item");
    };
    h.dispatch().await;
    let run = h.run(&item.id).await;
    let lead = lead_agent(&h.running().await.remove(0));
    (item, run.workspace, lead)
}

/// Have one `code_reviewer` on `lead` read `head` with `findings`.
async fn review(h: &Harness, lead: &AetherAgentId, head: &str, outcome: &str, findings: Value) {
    let reviewer = h.backend.delegate(lead, REVIEW_MODEL);
    let result = role_outcome(
        "code_reviewer",
        outcome,
        head,
        None,
        findings,
        json!([]),
        json!([]),
    );
    h.backend.complete_delegated_with(&reviewer, result);
    executor::reviewer_settled(&h.ctx, lead, &reviewer)
        .await
        .unwrap();
}

async fn finish(h: &Harness, item: &QueueItem, built: Value) {
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(built.clone()),
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

async fn blocking_flags(h: &Harness, item: &QueueItem) -> Vec<(String, bool, String)> {
    let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
    let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();
    let mut flags = Vec::new();
    for record in &ledger.records {
        if let RoleRecordKind::Verdict { findings, .. } = &record.kind {
            flags.extend((findings.iter()).map(|f| (f.id.clone(), f.blocking, f.summary.clone())));
        }
    }
    flags
}

#[tokio::test]
async fn an_onto_items_old_code_finding_is_a_follow_up_but_a_crash_blocks() {
    let h = delivering_harness().await;
    let (first, workspace, lead) = start(&h, None).await;
    let built = commit_file(&workspace, "src/lib.rs", "pub fn old() {}\n", "feat");
    let head = built["commit"].as_str().unwrap();
    review(&h, &lead, head, "ACCEPTED", json!([])).await;
    finish(&h, &first, built.clone()).await;

    let (later, workspace, lead) = start(&h, Some(OntoTarget::Item(first.id.clone()))).await;
    let objective = h.backend.requests().last().unwrap().objective.clone();
    assert!(objective.contains("## Carried review scope"), "{objective}");
    assert!(objective.contains(head), "the rule names the baseline");
    let built = commit_file(&workspace, "src/new.rs", "pub fn new() {}\n", "feat");
    let later_head = built["commit"].as_str().unwrap();
    let findings = json!([
        {"id": "CR-1", "blocking": true, "location": "src/lib.rs:1", "category": "naming", "summary": "old naming is unclear"},
        {"id": "CR-4", "blocking": true, "location": "src/lib.rs:1", "category": "correctness", "summary": "Replacing the destination deletes the only copy of the customer records"},
        {"id": "CR-5", "blocking": true, "location": "src/lib.rs:1", "summary": "old naming has no category"},
        {"id": "CR-2", "blocking": true, "location": "src/lib.rs:1", "category": "security", "summary": "old input is trusted"},
        {"id": "CR-3", "blocking": true, "location": "src/new.rs:1", "summary": "new code is wrong"}
    ]);
    review(&h, &lead, later_head, "BLOCKED", findings).await;
    let flags = blocking_flags(&h, &later).await;
    let flag = |id: &str| flags.iter().find(|(f, ..)| f == id).cloned().unwrap();
    assert!(!flag("CR-1").1, "old code is a follow-up: {flags:?}");
    assert!(
        flag("CR-1")
            .2
            .starts_with("[outside the carried review scope]")
    );
    assert!(flag("CR-2").1, "a security defect blocks anywhere");
    assert!(flag("CR-3").1, "the delta's defect blocks");
    assert!(flag("CR-4").1, "a correctness defect blocks anywhere");
    assert!(flag("CR-5").1, "a finding without a category blocks");
}

async fn deliver_draft_with_a_crash(h: &Harness) -> QueueItem {
    let (first, workspace, lead) = start(h, None).await;
    let built = commit_file(&workspace, "src/lib.rs", "pub fn old() {}\n", "feat");
    let head = built["commit"].as_str().unwrap().to_owned();
    let blocker = json!([{"id": "CR-9", "blocking": true, "location": "src/lib.rs:1", "category": "crash", "summary": "panics on empty input"}]);
    review(h, &lead, &head, "BLOCKED", blocker).await;
    let tester = h.backend.delegate(&lead, MODEL);
    h.backend.stop_delegated(
        &tester,
        StageOutcome::Failed {
            error: "sandbox crashed".into(),
            infra: true,
        },
    );
    h.settle_running(|_| StageOutcome::Failed {
        error: "tester crashed while code_reviewer had blockers".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let state = h.state(&first.id).await;
    assert!(
        matches!(state, QueueState::Succeeded { .. }),
        "draft delivered: {state:?}"
    );
    first
}

#[tokio::test]
async fn a_carried_blocker_holds_the_onto_items_gate_until_resolved() {
    let h = delivering_harness().await;
    let first = deliver_draft_with_a_crash(&h).await;
    let (later, workspace, lead) = start(&h, Some(OntoTarget::Item(first.id.clone()))).await;
    let objective = h.backend.requests().last().unwrap().objective.clone();
    let built = commit_file(&workspace, "src/new.rs", "pub fn new() {}\n", "feat");
    let later_head = built["commit"].as_str().unwrap().to_owned();
    review(&h, &lead, &later_head, "ACCEPTED", json!([])).await;
    let run = h.run(&later.id).await;
    let open = executor::open_role_blockers(&h.ctx, &run, &later_head)
        .await
        .unwrap();
    let [handed_id] = open.as_slice() else {
        panic!("expected one handed blocker, got {open:?}");
    };
    assert!(handed_id.starts_with(first.id.as_str()));
    assert!(objective.contains(&format!(
        "`{handed_id}`: code_reviewer at src/lib.rs:1: panics on empty input"
    )));

    let resolved = role_outcome(
        "code_reviewer",
        "ACCEPTED",
        &later_head,
        None,
        json!([]),
        json!([handed_id]),
        json!([]),
    );
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    h.backend.complete_delegated_with(&reviewer, resolved);
    executor::reviewer_settled(&h.ctx, &lead, &reviewer)
        .await
        .unwrap();
    let open = executor::open_role_blockers(&h.ctx, &run, &later_head)
        .await
        .unwrap();
    assert!(open.is_empty(), "the handed ID was resolved: {open:?}");
}

#[tokio::test]
async fn freezing_never_drops_a_blocker_only_the_summary_lists() {
    let h = delivering_harness().await;
    let (first, workspace, lead) = start(&h, None).await;
    let built = commit_file(&workspace, "src/lib.rs", "pub fn old() {}\n", "feat");
    let head = built["commit"].as_str().unwrap();
    review(&h, &lead, head, "ACCEPTED", json!([])).await;
    finish(&h, &first, built.clone()).await;

    let (later, workspace, lead) = start(&h, Some(OntoTarget::Item(first.id.clone()))).await;
    let built = commit_file(&workspace, "src/new.rs", "pub fn new() {}\n", "feat");
    let later_head = built["commit"].as_str().unwrap();
    let naming = json!({"id": "CR-1", "blocking": true, "location": "src/lib.rs:1", "category": "naming", "summary": "old naming is unclear"});
    let crash = json!({"id": "CR-7", "blocking": true, "location": "src/new.rs:1", "summary": "panics on empty input"});
    let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
    let structured = json!({"role": "code_reviewer", "outcome": "BLOCKED", "head": later_head, "findings": [naming]});
    let record =
        json!({"role": "code_reviewer", "outcome": "BLOCKED", "findings": [naming, crash]});
    let result = StageOutcome::Completed {
        summary: format!("Two blockers.\nReview result: {record}\nVERDICT: BLOCKED"),
        structured: Some(structured),
    };
    h.backend.complete_delegated_with(&reviewer, result);
    executor::reviewer_settled(&h.ctx, &lead, &reviewer)
        .await
        .unwrap();

    let raw = h.kv(&review_budget_key(&later.id)).await.unwrap();
    let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();
    let kinds: Vec<_> = ledger.records.iter().map(|r| &r.kind).collect();
    assert_eq!(kinds.len(), 1, "{kinds:?}");
    let RoleRecordKind::Ineligible { reason } = kinds[0] else {
        panic!("a result whose summary lists an unfrozen blocker is voided: {kinds:?}");
    };
    assert!(reason.contains("CR-7"), "{reason}");
}
