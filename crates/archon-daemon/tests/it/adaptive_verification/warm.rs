use super::*;

#[tokio::test]
async fn original_reviewer_session_can_clear_its_blocker_only_on_the_fixed_head() {
    let h = roles_harness().await;
    let gh = FakeGh::install(&h);
    let item = enqueue_adaptive(&h, ReviewLevel::Standard).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let lead = lead_agent(&stage);
    let reviewer = h.backend.delegate(&lead, MODEL);
    let children = h.ctx.backend.descendants(&lead).await.unwrap();
    let task = children[0].task.as_ref().unwrap();
    let first = commit_file(&run.workspace, "src/lib.rs", "fn a() {}", "work");
    let first = first["commit"].as_str().unwrap();
    let findings = json!([{"id":"CR-1","summary":"missing check","blocking":true}]);
    h.backend.complete_delegated_with(
        &reviewer,
        role_outcome(
            "code_reviewer",
            "BLOCKED",
            first,
            None,
            findings,
            json!([]),
            json!([]),
        ),
    );
    executor::reviewer_settled(&h.ctx, &lead, &reviewer)
        .await
        .unwrap();
    let fixed = commit_file(&run.workspace, "src/lib.rs", "fn checked() {}", "fix");
    let result = json!({"role":"code_reviewer","outcome":"ACCEPTED","base":first,"head":fixed["commit"],"findings":[],"resolved_findings":[{"id":"CR-1","resolved":true}]});
    let reply = warm_reply(&h, (&reviewer, task), &run.workspace, first, &result).await;
    h.backend.complete_delegated_with(&reviewer, reply);
    h.settle_running(|_| StageOutcome::Completed {
        summary: "fixed".into(),
        structured: Some(fixed.clone()),
    })
    .await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    assert_eq!(
        pushed(&origin_of(&h), &run.branch).as_deref(),
        fixed["commit"].as_str()
    );
    assert!(!gh.is_draft(1));
}

async fn warm_reply(
    h: &Harness,
    (reviewer, task): (&AetherAgentId, &archon_core::aether_ids::AetherTaskId),
    workspace: &std::path::Path,
    first: &str,
    result: &Value,
) -> StageOutcome {
    use archon_aether::{
        AetherBackend, AetherClient, AetherLink,
        fake::{self, FakeAether, Scripted},
    };
    use archon_core::ports::AgentBackend;
    use std::sync::Arc;

    let temp = tempfile::tempdir().unwrap();
    let wire = FakeAether::start(&temp.path().join("warm.sock"))
        .await
        .unwrap();
    let status =
        json!({"state":"completed","result":{"summary":"VERDICT: BLOCKED","artifacts":[]}});
    let mut original = fake::task(
        task.as_str(),
        Some(reviewer.as_str()),
        fake::FAKE_RUN,
        status,
    );
    original["objective"] = format!("Review role: code_reviewer\nReview head: {first}").into();
    wire.set_default("get_task", Scripted::reply("task", original));
    let text = format!("Review result: {result}\nVERDICT: ACCEPTED");
    for (seq, kind) in [
        (
            2,
            json!({"type":"agent.message","role":"assistant","content":[{"type":"text","text":text}]}),
        ),
        (1, json!({"type":"task.completed"})),
    ] {
        let mut event = fake::event(Some(reviewer.as_str()), Some(task.as_str()), kind);
        event["seq"] = seq.into();
        event["at"] = "2026-01-02T12:00:00Z".into();
        wire.script("get_events", Scripted::reply("events", json!([event])));
    }
    let link = Arc::new(AetherLink::new());
    link.replace(Some(Arc::new(
        AetherClient::connect(&wire.endpoint()).await.unwrap(),
    )))
    .unwrap();
    let backend = AetherBackend::new(link, h.ctx.config.models.policy());
    backend
        .review_outcome(
            reviewer,
            task,
            Some(&executor::WorkspaceRoles::new(workspace.to_path_buf())),
        )
        .await
        .unwrap()
        .unwrap()
}
