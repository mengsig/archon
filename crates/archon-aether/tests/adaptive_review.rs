mod common;

use std::sync::Arc;

use archon_aether::fake::{self, Scripted};
use archon_aether::{AetherBackend, AetherLink};
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::config::ModelsConfig;
use archon_core::ports::AgentBackend;
use archon_core::run::StageOutcome;
use common::{AGENT, RUN, TASK, connect, fake_aether};
use serde_json::json;

#[tokio::test]
async fn unavailable_history_preserves_the_task_and_its_assigned_diff() {
    let (_dir, fake) = fake_aether().await;
    let result = json!({"state":"completed", "result":{"summary":"VERDICT: PASS", "artifacts":[]}});
    let mut task = fake::task(TASK, Some(AGENT), RUN, result);
    task["objective"] = "Review head: abcdef1\nReview base: abcdef0".into();
    fake.set_default("get_task", Scripted::reply("task", task));
    let link = Arc::new(AetherLink::new());
    link.replace(Some(Arc::new(connect(&fake).await))).unwrap();
    let backend = AetherBackend::new(link, ModelsConfig::default().policy());
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let task = AetherTaskId::parse(TASK).unwrap();
    for has_message in [false, true] {
        if has_message {
            let mut message = fake::event(
                Some(AGENT),
                Some(TASK),
                json!({"type":"agent.message",
                "role":"assistant","content":[{"type":"text","text":"VERDICT: FAIL"}]}),
            );
            message["seq"] = 7.into();
            fake.script("get_events", Scripted::reply("events", json!([message])));
        }
        fake.script(
            "get_events",
            Scripted::refuse("history_expired", "history expired"),
        );
        let Some(StageOutcome::Completed {
            summary,
            structured,
        }) = backend.review_outcome(&agent, &task).await.unwrap()
        else {
            panic!("expected task result")
        };
        assert_eq!(summary, "VERDICT: PASS");
        assert_eq!(
            structured.unwrap(),
            json!({"head":"abcdef1","base":"abcdef0"})
        );
    }
}

fn message(seq: u64, text: &str) -> serde_json::Value {
    let mut event = fake::event(
        Some(AGENT),
        Some(TASK),
        json!({"type":"agent.message", "role":"assistant",
            "content":[{"type":"text","text":text}]}),
    );
    event["seq"] = seq.into();
    event["at"] = "2026-01-02T12:00:00Z".into();
    event
}

#[tokio::test]
async fn chat_after_a_role_verdict_never_replaces_the_newest_readable_verdict() {
    let (_dir, fake) = fake_aether().await;
    let summary = "Empty input panics.\nVERDICT: BLOCKED";
    let findings = json!([{"id":"CR-1","blocking":true,"summary":"empty input panics"}]);
    let result = json!({"state":"completed", "result":{"summary":summary, "artifacts":[],
        "structured":{"role":"code_reviewer","outcome":"BLOCKED","head":"abcdef1","findings":findings}}});
    let mut task = fake::task(TASK, Some(AGENT), RUN, result);
    task["objective"] = "Review role: code_reviewer\nReview head: abcdef1".into();
    fake.set_default("get_task", Scripted::reply("task", task));
    let link = Arc::new(AetherLink::new());
    link.replace(Some(Arc::new(connect(&fake).await))).unwrap();
    let backend = AetherBackend::new(link, ModelsConfig::default().policy());
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let task = AetherTaskId::parse(TASK).unwrap();
    let mut completed = fake::event(Some(AGENT), Some(TASK), json!({"type":"task.completed"}));
    completed["seq"] = 5.into();
    completed["at"] = "2026-01-02T12:00:00Z".into();
    let warm = json!({"role":"code_reviewer","outcome":"ACCEPTED","base":"abcdef1","head":"abcdef2",
        "findings":[],"resolved_findings":[{"id":"CR-1","resolved":true}]});
    let warm = format!("Review result: {warm}\nVERDICT: ACCEPTED");
    let chat = message(9, "Thanks, nothing further from me.");
    let restated = message(9, "CR-1 still stands.\nVERDICT: BLOCKED");
    let unproven = message(8, "CR-1 is fixed now.\nVERDICT: ACCEPTED");
    for (messages, head) in [
        (json!([chat.clone()]), "abcdef1"),
        (json!([restated.clone(), unproven.clone()]), "abcdef1"),
        (json!([restated, unproven, message(7, &warm)]), "abcdef2"),
        (json!([chat, message(8, &warm)]), "abcdef2"),
    ] {
        fake.script("get_events", Scripted::reply("events", messages));
        fake.script(
            "get_events",
            Scripted::reply("events", json!([completed.clone()])),
        );
        let Some(StageOutcome::Completed {
            summary,
            structured: Some(data),
        }) = backend.review_outcome(&agent, &task).await.unwrap()
        else {
            panic!("expected a readable role verdict")
        };
        assert_eq!(data["head"], head);
        if head == "abcdef1" {
            assert!(summary.ends_with("VERDICT: BLOCKED"), "{summary}");
            assert_eq!(data["findings"][0]["id"], "CR-1");
        } else {
            assert!(summary.ends_with("VERDICT: ACCEPTED"), "{summary}");
        }
    }
}
