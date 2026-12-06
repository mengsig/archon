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
