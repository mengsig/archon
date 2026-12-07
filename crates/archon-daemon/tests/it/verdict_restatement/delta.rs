use archon_aether::AetherEvent;
use archon_aether::events::EventKind;
use archon_aether::fake::Scripted;
use archon_core::aether_ids::AetherAgentId;
use archon_core::id::QueueItemId;
use archon_core::protocol::Reply;
use archon_core::queue::QueueState;
use archon_core::run::StageRun;
use serde_json::{Value, json};

use super::only_running;
use super::records::{precheck, refusal};
use crate::common::delivery::{blocker, change, closure, pass_by, record};
use crate::common::{Harness, connect_aether_for_delegations, git};
use crate::executor::adaptive_item;
use crate::review_rounds::{fail, finish, handle, reporter};

struct Fixed {
    h: Harness,
    item: QueueItemId,
    lead: StageRun,
    failed: AetherAgentId,
    id: String,
    base: Value,
    delivery: Value,
}

impl Fixed {
    async fn new() -> Self {
        let h = Harness::new().await;
        let item = adaptive_item(&h).await.id;
        let lead = only_running(&h, "build").await;
        let workspace = h.run(&item).await.workspace;
        let base = change(&workspace)["commit"].clone();
        let initial = fail(
            &h,
            &lead,
            &base,
            None,
            json!([blocker("retry loses pending writes")]),
        );
        handle(&h, &initial).await;
        let failed = initial.agent.unwrap();
        let id = format!("{failed}:1");
        std::fs::write(workspace.join("change.txt"), "preserve pending writes\n").unwrap();
        git(&workspace, &["add", "change.txt"]);
        git(
            &workspace,
            &[
                "commit",
                "-qm",
                "Preserve pending writes",
                "-m",
                &format!("Review-Fix: {id}"),
            ],
        );
        let delivery = record(&workspace);
        assert_ne!(base, delivery["commit"]);
        Self {
            h,
            item,
            lead,
            failed,
            id,
            base,
            delivery,
        }
    }

    fn pass(&self) -> Value {
        json!({"verdict":"pass", "head": self.delivery["commit"], "base": self.base, "findings":[]})
    }

    fn proposal(&self, reviewer: &AetherAgentId) -> Value {
        let mut proposed = self.delivery.clone();
        proposed["review"] = pass_by(&[self.failed.clone(), reviewer.clone()])["review"].clone();
        proposed
    }

    async fn ship(&self, reviewer: AetherAgentId) {
        let reply = precheck(&self.h, &self.lead, self.proposal(&reviewer)).await;
        assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
        assert!(
            self.h
                .backend
                .notes()
                .iter()
                .all(|(_, note)| !note.contains("INFRASTRUCTURE"))
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(8),
            finish(&self.h, &self.delivery, &[self.failed.clone(), reviewer]),
        )
        .await
        .expect("shipping settles the stage");
        self.h.dispatch().await;
        assert!(matches!(
            self.h.state(&self.item).await,
            QueueState::Succeeded { .. }
        ));
    }
}

#[tokio::test]
async fn a_delta_pass_resolving_the_original_finding_ships() {
    let fixed = Fixed::new().await;
    let short = &fixed.delivery["commit"].as_str().unwrap()[..12];
    let mut pass = fixed.pass();
    pass["resolved_findings"] = json!([closure(&fixed.id, &json!(short))]);
    let delta = reporter(&fixed.h, &fixed.lead, pass);
    handle(&fixed.h, &delta).await;
    fixed.ship(delta.agent.unwrap()).await;
}

#[tokio::test]
async fn a_replacement_requested_by_precheck_can_run_and_ship() {
    let fixed = Fixed::new().await;
    let incomplete = reporter(&fixed.h, &fixed.lead, fixed.pass());
    handle(&fixed.h, &incomplete).await;
    let proposed = fixed.proposal(&incomplete.agent.unwrap());
    let why = refusal(precheck(&fixed.h, &fixed.lead, proposed).await);
    assert!(
        why.contains(&format!(
            "no subsequent review confirmed blocker {} resolved",
            fixed.id
        )),
        "{why}"
    );
    assert!(why.contains("mcp__aether__delegate"), "{why}");

    let replacement = admitted_reviewer(&fixed.h, &fixed.lead).await;
    let parent = fixed.lead.aether_agent.as_ref().unwrap();
    let mut pass = fixed.pass();
    pass["resolved_findings"] = json!([closure(&fixed.id, &fixed.delivery["commit"])]);
    fixed.h.backend.complete_delegated(&replacement, pass);
    archon_daemon::executor::reviewer_settled(&fixed.h.ctx, parent, &replacement)
        .await
        .unwrap();
    fixed.ship(replacement).await;
}

pub(super) async fn admitted_reviewer(h: &Harness, lead: &StageRun) -> AetherAgentId {
    let fake = connect_aether_for_delegations(h).await;
    fake.set_default(
        "get_agent",
        Scripted::reply(
            "agent",
            json!({"role":"reviewer", "config":{"effort":"medium"}}),
        ),
    );
    fake.set_default("cancel", Scripted::ok());
    let parent = lead.aether_agent.as_ref().unwrap();
    let request = h.backend.requests().into_iter().last().unwrap();
    let model = request
        .delegation_policy
        .unwrap()
        .exempt_models
        .into_iter()
        .next()
        .expect("the stage contract names a reviewer model");
    let replacement = h.backend.delegate(parent, &model.to_string());
    let event = AetherEvent {
        seq: 10,
        at: archon_core::now(),
        agent: Some(replacement.clone()),
        task: None,
        parent: Some(parent.clone()),
        run: None,
        kind: EventKind::AgentCreated {
            model,
            name: "replacement".into(),
        },
    };
    handle(h, &event).await;
    let cancels = fake.received_named("cancel");
    assert!(cancels.is_empty(), "{cancels:?}");

    replacement
}

#[tokio::test]
async fn a_retry_can_delegate_the_reviewer_precheck_requests_for_a_carried_finding() {
    use crate::capped_retry::{first_run_escalates, retried};

    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let first = first_run_escalates(&h, &item).await;
    let id = format!("{}:1", first.reviewers[0]);
    let lead = retried(&h, &item, false).await;
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let fixed = change(&workspace);
    let mut pass = json!({
        "verdict": "pass", "head": fixed["commit"], "base": first.head, "findings": []
    });
    let incomplete = reporter(&h, &lead, pass.clone());
    handle(&h, &incomplete).await;
    let mut proposed = fixed.clone();
    proposed["review"] = pass_by(&[incomplete.agent.unwrap()])["review"].clone();
    let why = refusal(precheck(&h, &lead, proposed.clone()).await);
    assert!(why.contains(&id) && why.contains("the fix delta"), "{why}");

    let replacement = admitted_reviewer(&h, &lead).await;
    pass["resolved_findings"] = json!([closure(&id, &fixed["commit"])]);
    h.backend.complete_delegated(&replacement, pass);
    proposed["review"] = pass_by(&[replacement])["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
}
