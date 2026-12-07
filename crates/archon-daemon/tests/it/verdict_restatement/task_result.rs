//! The most common review sequence, read only from Aether task results: a
//! first reviewer fails with findings and no `verdict`, the lead fixes it, and
//! a delta reviewer passes, naming the finding it resolved. Neither read spends
//! the replacement budget, and a requested replacement is admitted as it spawns.

use archon_aether::events::{AetherEvent, EventKind};
use archon_aether::fake::{FakeAether, Scripted};
use archon_aether::wire::TaskResult;
use archon_core::aether_ids::AetherAgentId;
use archon_core::protocol::Reply;
use archon_core::run::{StageOutcome, StageRun};
use serde_json::{Value, json};

use super::only_running;
use super::records::precheck;
use crate::common::delivery::{blocker, change, pass_by, record};
use crate::common::{Harness, connect_aether_for_delegations, git};
use crate::executor::adaptive_item;
use crate::review_rounds::handle;

/// Aether's `task.completed` event for `reviewer`'s `outcome`.
fn task_completed(
    lead: &StageRun,
    reviewer: &AetherAgentId,
    outcome: &StageOutcome,
) -> AetherEvent {
    let StageOutcome::Completed {
        summary,
        structured,
    } = outcome
    else {
        panic!("a completed review: {outcome:?}");
    };
    AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: lead.aether_agent.clone(),
        run: None,
        kind: EventKind::TaskCompleted {
            result: TaskResult {
                summary: summary.clone(),
                structured: structured.clone(),
                artifacts: Vec::new(),
            },
        },
    }
}

/// An Aether that answers reviewer lookups and records cancellations.
async fn watched(h: &Harness) -> FakeAether {
    let fake = connect_aether_for_delegations(h).await;
    let reviewer = json!({"role":"reviewer", "config":{"effort":"medium"}});
    fake.set_default("get_agent", Scripted::reply("agent", reviewer));
    fake.set_default("cancel", Scripted::ok());
    fake
}

/// A reviewer the lead delegates on the contract's model, announced as Aether creates it.
async fn spawned(h: &Harness, lead: &StageRun, seq: u64) -> AetherAgentId {
    let parent = lead.aether_agent.as_ref().unwrap();
    let request = h.backend.requests().into_iter().last().unwrap();
    let policy = request.delegation_policy.expect("a delegation policy");
    let model = policy.exempt_models.into_iter().next();
    let model = model.expect("the stage contract names a reviewer model");
    let reviewer = h.backend.delegate(parent, &model.to_string());
    let created = AetherEvent {
        seq,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: Some(parent.clone()),
        run: None,
        kind: EventKind::AgentCreated {
            model,
            name: "reviewer".into(),
        },
    };
    handle(h, &created).await;
    reviewer
}

async fn completes(h: &Harness, lead: &StageRun, reviewer: &AetherAgentId, outcome: StageOutcome) {
    h.backend.complete_delegated_with(reviewer, outcome.clone());
    handle(h, &task_completed(lead, reviewer, &outcome)).await;
}

fn asked_for_replacement(h: &Harness) -> Vec<String> {
    let notes = h.backend.notes().into_iter().map(|(_, note)| note);
    let fresh =
        |note: &String| note.contains("no readable verdict") || note.contains("INFRASTRUCTURE");
    notes.filter(fresh).collect()
}

#[tokio::test]
async fn a_findings_only_fail_then_a_delta_pass_resolving_it_is_accepted() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await.id;
    let lead = only_running(&h, "build").await;
    let fake = watched(&h).await;
    let workspace = h.run(&item).await.workspace;
    let base = change(&workspace)["commit"].clone();

    let first = spawned(&h, &lead, 10).await;
    let finding = blocker("retry loses pending writes");
    let failed = StageOutcome::Completed {
        summary: "FAIL review of the change: retry loses pending writes.".into(),
        structured: Some(json!({"head": base, "findings": [finding]})),
    };
    completes(&h, &lead, &first, failed).await;
    let id = format!("{first}:1");

    std::fs::write(workspace.join("change.txt"), "preserve pending writes\n").unwrap();
    git(&workspace, &["add", "change.txt"]);
    let trailer = format!("Review-Fix: {id}");
    git(
        &workspace,
        &["commit", "-qm", "Preserve pending writes", "-m", &trailer],
    );
    let delivery = record(&workspace);
    let fixed = delivery["commit"].clone();

    let delta = spawned(&h, &lead, 11).await;
    let passed = StageOutcome::Completed {
        summary: "Delta review of the fix: the retry keeps pending writes.\nFinal verdict PASS."
            .into(),
        structured: Some(json!({
            "verdict": "PASS", "head": fixed, "base": base,
            "resolved_findings": [{"id": id, "head": fixed}],
        })),
    };
    completes(&h, &lead, &delta, passed).await;

    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(&[first, delta])["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
    let asked = asked_for_replacement(&h);
    assert!(
        asked.is_empty(),
        "readable reads spend no replacement: {asked:?}"
    );
    let cancels = fake.received_named("cancel");
    assert!(cancels.is_empty(), "{cancels:?}");
}

fn whole_pass(head: &Value, base: &str) -> StageOutcome {
    let pass = json!({"verdict": "pass", "head": head, "base": base, "findings": []});
    StageOutcome::Completed {
        summary: "Whole change read.\nVERDICT: PASS".into(),
        structured: Some(pass),
    }
}

#[tokio::test]
async fn replacements_spawned_while_one_is_requested_are_admitted_and_count() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await.id;
    let lead = only_running(&h, "build").await;
    let fake = watched(&h).await;
    let workspace = h.run(&item).await.workspace;
    let delivery = change(&workspace);
    let head = delivery["commit"].clone();
    let base = git(&h.repo, &["rev-parse", "main"]);

    let original = spawned(&h, &lead, 10).await;
    let unreadable = StageOutcome::Completed {
        summary: "Done.".into(),
        structured: Some(json!({"head": head})),
    };
    completes(&h, &lead, &original, unreadable).await;
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(std::slice::from_ref(&original))["review"].clone();
    let refused = precheck(&h, &lead, proposed.clone()).await;
    assert!(
        refused.is_err(),
        "an unreadable read is no pass: {refused:?}"
    );
    assert!(
        asked_for_replacement(&h)
            .iter()
            .any(|n| n.contains("Delegate one fresh reviewer")),
        "one replacement is asked for"
    );

    let first = spawned(&h, &lead, 11).await;
    let second = spawned(&h, &lead, 12).await;
    let cancels = fake.received_named("cancel");
    assert!(
        cancels.is_empty(),
        "a requested replacement runs: {cancels:?}"
    );

    completes(&h, &lead, &first, whole_pass(&head, &base)).await;
    completes(&h, &lead, &second, whole_pass(&head, &base)).await;
    proposed["review"] = pass_by(std::slice::from_ref(&first))["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
    let notes = h.backend.notes();
    assert!(
        notes
            .iter()
            .all(|(_, note)| !note.contains("INFRASTRUCTURE")),
        "{notes:?}"
    );
}
