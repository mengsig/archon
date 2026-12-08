mod common;

use std::sync::Arc;

use archon_aether::fake::{self, Scripted};
use archon_aether::{AetherBackend, AetherLink};
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::config::ModelsConfig;
use archon_core::error::ArchonError;
use archon_core::ports::{AgentBackend, RoleRead, RoleResultReader, RoleUnread};
use archon_core::run::StageOutcome;
use archon_pipeline::review::roles::{RoleVerdict, VerificationRole};
use async_trait::async_trait;
use common::{AGENT, RUN, TASK, connect, fake_aether};
use serde_json::{Value, json};

/// Reads role results as the daemon does over a linear history abcdef0 → abcdef4.
struct Linear;

fn position(raw: &str) -> Option<u8> {
    let at = raw
        .to_ascii_lowercase()
        .strip_prefix("abcdef")?
        .parse()
        .ok()?;
    (at <= 4).then_some(at)
}

#[async_trait]
impl RoleResultReader for Linear {
    async fn read(
        &self,
        summary: &str,
        structured: Option<&Value>,
    ) -> Result<Result<RoleRead, RoleUnread>, ArchonError> {
        let role = VerificationRole::of_result(structured).ok();
        let unread = |why: String| {
            let role = role.map(|role| role.as_str().to_owned());
            Ok(Err(RoleUnread { role, why }))
        };
        let verdict = match RoleVerdict::parse("agt_role", summary, structured) {
            Ok(verdict) if verdict.coverage_error.is_none() => verdict,
            Ok(verdict) => return unread(verdict.coverage_error.unwrap_or_default()),
            Err(why) => return unread(why),
        };
        let Some(head) = position(&verdict.head) else {
            return unread(format!("head {} does not resolve", verdict.head));
        };
        let base = verdict.base.as_deref().map(position);
        if base.is_some_and(|base| base.is_none_or(|base| base >= head)) {
            return unread("the base is not an ancestor of the head".into());
        }
        Ok(Ok(RoleRead {
            role: verdict.role.as_str().to_owned(),
            head: format!("abcdef{head}"),
            base: base.flatten().map(|base| format!("abcdef{base}")),
        }))
    }
}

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
        }) = backend.review_outcome(&agent, &task, None).await.unwrap()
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
        }) = backend
            .review_outcome(&agent, &task, Some(&Linear))
            .await
            .unwrap()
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

/// A backend over `fake` whose task holds a readable code_reviewer BLOCKED on abcdef1,
/// settled at event seq 5.
async fn blocked_role_review(fake: &fake::FakeAether) -> (AetherBackend, serde_json::Value) {
    let findings = json!([{"id":"CR-1","blocking":true,"summary":"empty input panics"}]);
    let result = json!({"state":"completed", "result":{"summary":"Panics.\nVERDICT: BLOCKED",
        "artifacts":[], "structured":{"role":"code_reviewer","outcome":"BLOCKED","head":"abcdef1",
        "findings":findings}}});
    let mut task = fake::task(TASK, Some(AGENT), RUN, result);
    task["objective"] = "Review role: code_reviewer\nReview head: abcdef1".into();
    fake.set_default("get_task", Scripted::reply("task", task));
    let link = Arc::new(AetherLink::new());
    link.replace(Some(Arc::new(connect(fake).await))).unwrap();
    let mut completed = fake::event(Some(AGENT), Some(TASK), json!({"type":"task.completed"}));
    completed["seq"] = 5.into();
    completed["at"] = "2026-01-02T12:00:00Z".into();
    let backend = AetherBackend::new(link, ModelsConfig::default().policy());
    (backend, completed)
}

/// The head, final line and first finding ID of the role verdict the backend reads.
async fn read_role_verdict(backend: &AetherBackend) -> (String, String, serde_json::Value) {
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let task = AetherTaskId::parse(TASK).unwrap();
    let Some(StageOutcome::Completed {
        summary,
        structured: Some(data),
    }) = backend
        .review_outcome(&agent, &task, Some(&Linear))
        .await
        .unwrap()
    else {
        panic!("expected a readable role verdict")
    };
    let last = summary.lines().next_back().unwrap_or_default().to_owned();
    let head = data["head"].as_str().unwrap_or_default().to_owned();
    (head, last, data["findings"][0]["id"].clone())
}

fn warm(outcome: &str, head: &str, findings: serde_json::Value) -> String {
    let data = json!({"role":"code_reviewer","outcome":outcome,"base":"abcdef1","head":head,
        "findings":findings});
    format!("Review result: {data}\nVERDICT: {outcome}")
}

#[tokio::test]
async fn the_walk_skips_invalid_results_and_keeps_the_newest_valid_one() {
    let (_dir, fake) = fake_aether().await;
    let (backend, completed) = blocked_role_review(&fake).await;
    let unknown_word = message(12, &warm("MAYBE", "abcdef4", json!([])));
    let contradiction = message(11, &warm("BLOCKED", "abcdef4", json!([])));
    let bad_head = message(10, &warm("ACCEPTED", "not-a-commit", json!([])));
    let newest = message(9, &warm("ACCEPTED", "abcdef3", json!([])));
    let older = message(
        8,
        &warm("BLOCKED", "abcdef2", json!([{"id":"CR-2","summary":"x"}])),
    );
    for (messages, expected) in [
        (
            json!([unknown_word, contradiction, bad_head, newest, older]),
            ("abcdef3", "VERDICT: ACCEPTED", json!(null)),
        ),
        (
            json!([unknown_word, contradiction, bad_head]),
            ("abcdef1", "VERDICT: BLOCKED", json!("CR-1")),
        ),
        (
            json!([unknown_word, older]),
            ("abcdef2", "VERDICT: BLOCKED", json!("CR-2")),
        ),
    ] {
        fake.script("get_events", Scripted::reply("events", messages));
        fake.script(
            "get_events",
            Scripted::reply("events", json!([completed.clone()])),
        );
        let (head, last, finding) = read_role_verdict(&backend).await;
        assert_eq!((head.as_str(), last.as_str(), finding), expected);
    }
}

#[tokio::test]
async fn history_expiring_mid_walk_keeps_the_head_and_its_blocker() {
    let (_dir, fake) = fake_aether().await;
    let (backend, completed) = blocked_role_review(&fake).await;
    let page: Vec<_> = (15..31)
        .rev()
        .map(|seq| message(seq, "Still thinking about CR-1."))
        .collect();
    assert_eq!(page.len(), 16, "a full first page");
    fake.script("get_events", Scripted::reply("events", json!(page)));
    fake.script("get_events", Scripted::reply("events", json!([completed])));
    fake.script(
        "get_events",
        Scripted::refuse("history_expired", "history expired"),
    );
    let (head, last, finding) = read_role_verdict(&backend).await;
    assert_eq!(head, "abcdef1");
    assert_eq!(last, "VERDICT: BLOCKED");
    assert_eq!(finding, "CR-1");
}
