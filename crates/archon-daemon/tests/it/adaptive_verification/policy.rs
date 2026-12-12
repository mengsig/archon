//! A role reviewer is judged by the model policy it was admitted under: a cap
//! tightened before its result is read keeps the protections the merge base had.

use archon_aether::events::{AetherEvent, EventKind};
use archon_aether::fake::{self, Scripted};
use archon_core::id::QueueItemId;
use archon_core::model::{Effort, ModelRef};
use archon_pipeline::review::roles::{ReviewBudgetLedger, RoleOutcome, RoleRecordKind};

use super::*;

const LOW_CAP: &str = "[models]\nmax_effort = \"low\"\n";

/// The fleet event can arrive before get_agent reports the reviewer's task.
async fn admit(
    h: &Harness,
    stage: &StageRun,
    lead: &AetherAgentId,
    reviewer: &AetherAgentId,
    held_model: Option<&ModelRef>,
) {
    let children = h.ctx.backend.descendants(lead).await.unwrap();
    let child = children
        .iter()
        .find(|child| &child.agent == reviewer)
        .unwrap();
    let model = child.model.clone();
    let mut held = fake::agent(reviewer.as_str(), None);
    held["role"] = json!("reviewer");
    held["model"] = json!(held_model.unwrap_or(&model));
    held["config"]["effort"] = json!(child.effort.unwrap());
    h.catalog_server
        .script("get_agent", Scripted::reply("agent", held));
    let event = AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: Some(lead.clone()),
        run: None,
        kind: EventKind::AgentCreated {
            model,
            name: reviewer.to_string(),
        },
    };
    crate::review_rounds::handle(h, &event).await;
    let store = h.ctx.store.lock().await;
    let item = store.run(&stage.run).unwrap().item;
    let ledger: Value =
        serde_json::from_str(&store.kv_get(&review_budget_key(&item)).unwrap().unwrap()).unwrap();
    assert_eq!(
        ledger["reservations"][reviewer.as_str()][0],
        stage.id.as_str()
    );
    assert!(
        store
            .kv_get(&format!("link_unchecked_{reviewer}"))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .kv_get(&format!("link_cancelled_{reviewer}"))
            .unwrap()
            .is_none()
    );
}

/// QA alone accepted a code change: code review is still required, as at the base.
#[tokio::test]
async fn a_cap_tightened_after_admission_keeps_the_code_role_required() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let h1 = commit_file(&run.workspace, "src/lib.rs", "pub fn x() {}\n", "code");
    let qa = h.backend.delegate(&lead, REVIEW_MODEL);
    admit(&h, &stage, &lead, &qa, None).await;
    let head = h1["commit"].as_str().unwrap();
    let accepted = role_outcome(
        "qa",
        "ACCEPTED",
        head,
        None,
        json!([]),
        json!([]),
        json!([]),
    );
    h.backend.complete_delegated_with(&qa, accepted);
    h.repo_config(LOW_CAP);
    executor::reviewer_settled(&h.ctx, &lead, &qa)
        .await
        .unwrap();
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(h1.clone()),
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert_eq!(gh.count("pr create"), 0, "{state:?}");
    assert!(!matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

#[tokio::test]
async fn a_cap_tightened_after_a_record_reask_keeps_the_code_role_required() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let ship = commit_file(&run.workspace, "src/lib.rs", "pub fn x() {}\n", "code");
    let qa = h.backend.delegate(&lead, REVIEW_MODEL);
    admit(&h, &stage, &lead, &qa, None).await;
    let before = h.ctx.backend.descendants(&lead).await.unwrap();
    assert_eq!(before[0].agent, qa);
    let task = before[0].task.as_ref().unwrap();
    h.backend.set_review_assignment(task, json!({"role": "qa"}));
    h.backend
        .complete_delegated_with(&qa, crate::common::completed("I reviewed the change."));
    executor::reviewer_settled(&h.ctx, &lead, &qa)
        .await
        .unwrap();
    assert_eq!(h.backend.reopens().len(), 1);
    let reopened = h.ctx.backend.descendants(&lead).await.unwrap();
    assert_ne!(reopened[0].task.as_ref().unwrap(), task);

    h.repo_config(LOW_CAP);
    let accepted = role_outcome(
        "qa",
        "ACCEPTED",
        ship["commit"].as_str().unwrap(),
        None,
        json!([]),
        json!([]),
        json!([]),
    );
    h.backend.complete_delegated_with(&qa, accepted);
    executor::reviewer_settled(&h.ctx, &lead, &qa)
        .await
        .unwrap();
    assert_saved_qa_acceptance(&h, &item.id, &qa, &ship).await;
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert_eq!(gh.count("pr create"), 0, "{state:?}");
    assert!(!matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

#[tokio::test]
async fn a_cap_tightened_after_alias_retirement_keeps_the_code_role_required() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let ship = commit_file(&run.workspace, "src/lib.rs", "pub fn x() {}\n", "code");
    let qa = h.backend.delegate(&lead, REVIEW_MODEL);

    let alias: ModelRef = "codex/review-alias".parse().unwrap();
    let canonical: ModelRef = REVIEW_MODEL.parse().unwrap();
    let original_catalog = h.ctx.store.lock().await.model_catalog();
    let mut catalog = original_catalog.clone();
    catalog.add_alias(alias.clone(), canonical.clone());
    let generation = h.ctx.aether.generation().unwrap();
    h.ctx
        .aether
        .install_aliases(generation, catalog.aliases())
        .unwrap();
    h.set_catalog(catalog).await;
    admit(&h, &stage, &lead, &qa, Some(&alias)).await;

    h.set_catalog(original_catalog).await;
    h.ctx
        .aether
        .install_aliases(generation, Default::default())
        .unwrap();
    assert!(!h.ctx.aether.aliases().contains_key(&alias));
    let child = h.ctx.backend.descendants(&lead).await.unwrap().remove(0);
    assert_eq!(child.model, canonical);
    h.repo_config(LOW_CAP);
    let accepted = role_outcome(
        "qa",
        "ACCEPTED",
        ship["commit"].as_str().unwrap(),
        None,
        json!([]),
        json!([]),
        json!([]),
    );
    h.backend.complete_delegated_with(&qa, accepted);
    executor::reviewer_settled(&h.ctx, &lead, &qa)
        .await
        .unwrap();
    assert_saved_qa_acceptance(&h, &item.id, &qa, &ship).await;
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert_eq!(gh.count("pr create"), 0, "{state:?}");
    assert!(!matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

async fn assert_saved_qa_acceptance(
    h: &Harness,
    item: &QueueItemId,
    qa: &AetherAgentId,
    ship: &Value,
) {
    let raw = h.kv(&review_budget_key(item)).await.unwrap();
    let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();
    let head = ship["commit"].as_str().unwrap();
    assert_eq!(ledger.reviewed_heads, [head]);
    assert!(
        ledger.records.iter().any(|record| {
            record.agent == qa.as_str()
                && record.head.as_deref() == Some(head)
                && matches!(
                    record.kind,
                    RoleRecordKind::Verdict {
                        outcome: RoleOutcome::Accepted,
                        ..
                    }
                )
        }),
        "{ledger:?}"
    );
}

async fn admit_then_remap_qa_alias(
    h: &Harness,
    stage: &StageRun,
    lead: &AetherAgentId,
) -> AetherAgentId {
    let alias: ModelRef = "codex/review-alias".parse().unwrap();
    let canonical: ModelRef = REVIEW_MODEL.parse().unwrap();
    let remapped: ModelRef = MODEL.parse().unwrap();
    let mut catalog = h.ctx.store.lock().await.model_catalog();
    let generation = h.ctx.aether.generation().unwrap();
    catalog.add_alias(alias.clone(), canonical.clone());
    h.ctx
        .aether
        .install_aliases(generation, catalog.aliases())
        .unwrap();
    h.set_catalog(catalog.clone()).await;
    let qa = h.backend.delegate(lead, &alias.to_string());
    admit(h, stage, lead, &qa, Some(&canonical)).await;
    let raw = h.kv(&format!("link_eligible_{qa}")).await.unwrap();
    let memo: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(memo["admitted"]["model"], json!(canonical));
    assert_eq!(memo["admitted"]["reported_aliases"], json!([alias]));

    catalog.add_alias(alias.clone(), remapped.clone());
    h.ctx
        .aether
        .install_aliases(generation, catalog.aliases())
        .unwrap();
    h.set_catalog(catalog).await;
    assert_eq!(h.ctx.aether.aliases().get(&alias), Some(&remapped));
    assert_eq!(
        h.ctx.backend.descendants(lead).await.unwrap()[0].model,
        alias
    );
    qa
}

#[tokio::test]
async fn a_cap_tightened_after_alias_remap_keeps_the_qa_verdict_and_review_requirement() {
    let blocker =
        json!([{"id": "QA-1", "blocking": true, "location": "src/lib.rs:1", "summary": "broken"}]);
    for (expected, findings) in [
        (RoleOutcome::Accepted, json!([])),
        (RoleOutcome::Blocked, blocker),
    ] {
        let verdict = expected.as_str();
        let h = roles_harness().await;
        let gh = FakeGh::install(&h);
        let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
        let run = h.run(&item.id).await;
        let stage = h.running().await.remove(0);
        let lead = lead_agent(&stage);
        let ship = commit_file(&run.workspace, "src/lib.rs", "pub fn x() {}\n", "code");
        let head = ship["commit"].as_str().unwrap();

        let qa = admit_then_remap_qa_alias(&h, &stage, &lead).await;
        h.repo_config(LOW_CAP);
        let outcome = role_outcome("qa", verdict, head, None, findings, json!([]), json!([]));
        h.backend.complete_delegated_with(&qa, outcome);
        executor::reviewer_settled(&h.ctx, &lead, &qa)
            .await
            .unwrap();
        let raw = h.kv(&review_budget_key(&item.id)).await.unwrap();
        let ledger: ReviewBudgetLedger = serde_json::from_str(&raw).unwrap();

        h.settle_running(|_| StageOutcome::Completed {
            summary: "Done.".into(),
            structured: Some(ship.clone()),
        })
        .await;
        h.dispatch().await;
        let state = h.state(&item.id).await;
        assert_eq!(gh.count("pr create"), 0, "{verdict}: {state:?}");
        assert!(
            !matches!(state, QueueState::Succeeded { .. }),
            "{verdict}: {state:?}"
        );
        assert!(
            matches!(
                ledger.records.as_slice(),
                [record] if record.agent == qa.as_str()
                    && matches!(record.kind, RoleRecordKind::Verdict { outcome, .. } if outcome == expected)
            ),
            "{verdict}: {ledger:?}"
        );
    }
}

/// QA on H1 and code review on H2 share no initial head: the gate holds.
#[tokio::test]
async fn a_cap_tightened_after_admission_keeps_the_shared_initial_head_required() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let h1 = commit_file(&run.workspace, "src/lib.rs", "pub fn x() {}\n", "code");
    let qa = h.backend.delegate(&lead, REVIEW_MODEL);
    admit(&h, &stage, &lead, &qa, None).await;
    let h2 = commit_file(
        &run.workspace,
        "src/lib.rs",
        "pub fn y() {}\n",
        "code followup",
    );
    let code = h.backend.delegate(&lead, MODEL);
    admit(&h, &stage, &lead, &code, None).await;
    let at = |ship: &Value| ship["commit"].as_str().unwrap().to_owned();
    let none = || json!([]);
    let code_accept = role_outcome(
        "code_reviewer",
        "ACCEPTED",
        &at(&h2),
        None,
        none(),
        none(),
        none(),
    );
    h.backend.complete_delegated_with(&code, code_accept);
    executor::reviewer_settled(&h.ctx, &lead, &code)
        .await
        .unwrap();
    let qa_accept = role_outcome("qa", "ACCEPTED", &at(&h1), None, none(), none(), none());
    h.backend.complete_delegated_with(&qa, qa_accept);
    h.repo_config(LOW_CAP);
    executor::reviewer_settled(&h.ctx, &lead, &qa)
        .await
        .unwrap();
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(h2.clone()),
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert_eq!(gh.count("pr create"), 0, "{state:?}");
}

/// R1 is blocked on H1, resolved by a whole read of H2, then an H1→H3 delta
/// accepts without resolving it: R1 stays open, as at the base.
#[tokio::test]
async fn a_cap_tightened_before_a_late_delta_is_read_keeps_its_blocker_open() {
    let mut config = roles_config();
    config.models.max_effort = Some(Effort::High);
    let h = Harness::with_config(config).await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let fork = git(&run.workspace, &["rev-parse", "HEAD"]);
    let blocker =
        json!([{"id": "R1", "blocking": true, "location": "src/lib.rs:1", "summary": "data loss"}]);
    let mut first = String::new();
    let mut ship = Value::Null;
    for round in 1..=3 {
        let text = format!("pub fn x() -> u8 {{ {round} }}\n");
        ship = commit_file(&run.workspace, "src/lib.rs", &text, "work");
        let head = ship["commit"].as_str().unwrap().to_owned();
        let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
        admit(&h, &stage, &lead, &reviewer, None).await;
        let (base, outcome, findings, resolved) = match round {
            1 => (&fork, "BLOCKED", blocker.clone(), json!([])),
            2 => (&fork, "ACCEPTED", json!([]), json!(["R1"])),
            _ => (&first, "ACCEPTED", json!([]), json!([])),
        };
        let scope = json!(["src/lib.rs"]);
        let verdict = role_outcome(
            "code_reviewer",
            outcome,
            &head,
            Some(base),
            findings,
            resolved,
            scope,
        );
        h.backend.complete_delegated_with(&reviewer, verdict);
        if round == 1 {
            first = head;
        }
        if round == 3 {
            h.repo_config(LOW_CAP);
        }
        executor::reviewer_settled(&h.ctx, &lead, &reviewer)
            .await
            .unwrap();
    }
    h.settle_running(|_| StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(ship.clone()),
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert_eq!(gh.count("pr create"), 1, "{state:?}");
    assert!(gh.is_draft(1), "{state:?}");
    let (_, body) = gh.pr_labels(1);
    assert!(body.contains("R1"), "{body}");
}
