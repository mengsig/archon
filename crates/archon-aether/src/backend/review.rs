//! Select a reviewer's final text before interpreting any verdict.

use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::run::StageOutcome;
use serde_json::{Value, json};

use super::{AetherClient, EventQuery, review_event_seq, task_outcome};

pub(super) async fn outcome(
    client: &AetherClient,
    agent: &AetherAgentId,
    task: &AetherTaskId,
) -> Result<Option<StageOutcome>, ArchonError> {
    let completed = match client.get_task(task).await {
        Ok(record) => {
            if record.id != *task || record.owner.as_ref().is_some_and(|owner| owner != agent) {
                return Err(ArchonError::Protocol(format!(
                    "unexpected task for reviewer {agent}"
                )));
            }
            match task_outcome(&record) {
                Some(done @ StageOutcome::Completed { .. }) => {
                    Some(with_assignment(done, &record.objective))
                }
                other => return Ok(other),
            }
        }
        Err(ArchonError::NotFound(_)) => None,
        Err(error) => return Err(error),
    };
    let query = |kind: &str| EventQuery {
        agent: Some(agent.clone()),
        task: Some(task.clone()),
        types: vec![kind.into()],
        ..Default::default()
    };
    let mut messages = Assistant::new(client, query("agent.message"), agent, task);
    let message = match messages.next().await {
        Ok(message) => message,
        Err(ArchonError::NotFound(_)) if completed.is_some() => return Ok(completed),
        Err(error) => return Err(error),
    };
    let Some(mut message) = message else {
        return completed.map(Some).ok_or_else(|| {
            ArchonError::NotFound(format!("no result or final message for {agent}"))
        });
    };
    let task_order = if completed.is_some() {
        let events = match client.latest_events_raw(query("task.completed"), 1).await {
            Ok(events) => events,
            Err(ArchonError::NotFound(_)) => return Ok(completed),
            Err(error) => return Err(error),
        };
        if let Some(event) = events.first() {
            review_event_seq(event, agent, task, "task.completed")?;
            event_order(event)
        } else {
            None
        }
    } else {
        None
    };
    let recorded = match &completed {
        Some(StageOutcome::Completed {
            structured: Some(data),
            ..
        }) => reviewed_role(data),
        _ => None,
    };
    if let (Some(reviewed), Some(order)) = (recorded, task_order) {
        let newest = match messages.past_chat(message, &reviewed, order).await {
            Ok(Some(newest)) => newest,
            Ok(None) | Err(ArchonError::NotFound(_)) => return Ok(completed),
            Err(error) => return Err(error),
        };
        message = newest;
    }
    select(completed, task_order, &message).map(Some)
}

/// The role and head of a completed role review: its verdict holds for that head
/// until a warm re-check result for a new range replaces it.
struct RoleReview {
    role: String,
    head: Option<String>,
}

fn reviewed_role(data: &Value) -> Option<RoleReview> {
    let role = data["assigned_role"]
        .as_str()
        .or_else(|| data["role"].as_str())?;
    Some(RoleReview {
        role: role.to_owned(),
        head: data["head"].as_str().map(str::to_owned),
    })
}

/// A later message's warm re-check result for the reviewed role, or `None` for
/// chat, a restatement, an unreadable message or a result for the reviewed head.
fn warm_recheck(message: &Value, reviewed: &RoleReview) -> Option<(String, Value)> {
    let summary = message_text(message).ok()?;
    let data = warm_role_result(&summary, &reviewed.role).ok()?;
    let head = data["head"]
        .as_str()
        .expect("warm_role_result checks the head");
    if head.is_empty() {
        return None;
    }
    let same_head = reviewed
        .head
        .as_deref()
        .is_some_and(|old| !old.is_empty() && (old.starts_with(head) || head.starts_with(old)));
    (!same_head).then_some((summary, data))
}

fn message_text(message: &Value) -> Result<String, ArchonError> {
    let blocks = message["kind"]["content"]
        .as_array()
        .ok_or_else(|| ArchonError::Protocol("unreadable reviewer message content".into()))?;
    blocks
        .iter()
        .filter(|b| b["type"] == "text")
        .map(|b| {
            b["text"]
                .as_str()
                .ok_or_else(|| ArchonError::Protocol("unreadable reviewer message text".into()))
        })
        .collect()
}

pub(super) fn assignment(objective: &str) -> Value {
    let mut range = json!({});
    for (key, label) in [
        ("head", "Review head: "),
        ("base", "Review base: "),
        ("role", "Review role: "),
    ] {
        if let Some(value) = objective.lines().find_map(|line| line.strip_prefix(label)) {
            range[key] = value.trim().into();
        }
    }
    range
}

fn with_assignment(mut result: StageOutcome, objective: &str) -> StageOutcome {
    let StageOutcome::Completed { structured, .. } = &mut result else {
        unreachable!("only a completed task contributes review coordinates");
    };
    if let Some(data) = structured.as_mut().and_then(Value::as_object_mut) {
        data.remove("assigned_range");
        data.remove("assigned_role");
    }
    let range = assignment(objective);
    if let Some(role) = range["role"].as_str().filter(|s| !s.is_empty()) {
        let data = structured.get_or_insert_with(|| json!({}));
        if !data.is_object() {
            *data = json!({});
        }
        data["assigned_role"] = role.into();
        if data["role"].is_null() {
            data["role"] = role.into();
        }
    }
    for key in ["head", "base"] {
        let Some(value) = range[key].as_str() else {
            continue;
        };
        let data = structured.get_or_insert_with(|| json!({}));
        if !data.is_object() {
            *data = json!({});
        }
        if data[key].is_null() {
            data[key] = value.into();
        } else if data[key].as_str() != Some(value) {
            if !data["assigned_range"].is_object() {
                data["assigned_range"] = json!({});
            }
            data["assigned_range"][key] = value.into();
        }
    }
    result
}

/// Walks a reviewer's assistant messages on one task, newest first, a page at a time.
struct Assistant<'a> {
    client: &'a AetherClient,
    query: EventQuery,
    agent: &'a AetherAgentId,
    task: &'a AetherTaskId,
    before: u64,
    page: std::collections::VecDeque<Value>,
    last_page: bool,
}

impl<'a> Assistant<'a> {
    const PAGE: usize = 16;

    fn new(
        client: &'a AetherClient,
        query: EventQuery,
        agent: &'a AetherAgentId,
        task: &'a AetherTaskId,
    ) -> Self {
        Self {
            client,
            query,
            agent,
            task,
            before: u64::MAX,
            page: Default::default(),
            last_page: false,
        }
    }

    /// From `latest`, the newest message after the task result (seq `order`) that
    /// is a warm re-check result replacing `reviewed`; `None` when no message is.
    async fn past_chat(
        &mut self,
        latest: Value,
        reviewed: &RoleReview,
        order: u64,
    ) -> Result<Option<Value>, ArchonError> {
        assert!(order > 0, "a task result has an event sequence");
        let mut message = latest;
        while event_order(&message).is_some_and(|seq| seq > order) {
            if warm_recheck(&message, reviewed).is_some() {
                return Ok(Some(message));
            }
            let Some(older) = self.next().await? else {
                return Ok(None);
            };
            message = older;
        }
        Ok(None)
    }

    async fn next(&mut self) -> Result<Option<Value>, ArchonError> {
        loop {
            let Some(event) = self.page.pop_front() else {
                if self.last_page {
                    return Ok(None);
                }
                let page = self
                    .client
                    .events_before_raw(self.before, self.query.clone(), Self::PAGE)
                    .await?;
                self.last_page = page.len() < Self::PAGE;
                self.page = page.into();
                continue;
            };
            let seq = review_event_seq(&event, self.agent, self.task, "agent.message")?;
            if seq >= self.before {
                return Err(ArchonError::Protocol(
                    "review messages are not in descending order".into(),
                ));
            }
            self.before = seq;
            if event["kind"]["role"] == "assistant" {
                return Ok(Some(event));
            }
        }
    }
}

fn event_order(event: &Value) -> Option<u64> {
    event["at"].as_str()?.parse::<Timestamp>().ok()?;
    event["seq"].as_u64().filter(|&seq| seq > 0)
}

fn select(
    completed: Option<StageOutcome>,
    task_order: Option<u64>,
    message: &Value,
) -> Result<StageOutcome, ArchonError> {
    // The event sequence orders events even when their clocks tie or move backward.
    let newer = event_order(message)
        .zip(task_order)
        .is_some_and(|(message, result)| message > result);
    let (previous, mut structured) = match completed {
        Some(result) if !newer => return Ok(result),
        Some(StageOutcome::Completed {
            summary,
            structured,
        }) => (Some(summary), structured),
        Some(_) => unreachable!("only a completed reviewer supplies a result"),
        None => (None, None),
    };
    if let Some(reviewed) = structured.as_ref().and_then(reviewed_role) {
        let previous = previous.expect("a role verdict comes from a completed task");
        // Only a warm re-check result replaces it; chat or a malformed re-check never does.
        let Some((summary, data)) = warm_recheck(message, &reviewed) else {
            return Ok(StageOutcome::Completed {
                summary: previous,
                structured,
            });
        };
        return Ok(StageOutcome::Completed {
            summary,
            structured: Some(data),
        });
    }
    let summary = message_text(message)?;
    if let Some(data) = structured.as_mut().and_then(Value::as_object_mut)
        && let Some(previous) = previous
    {
        let decision = |text: &str| match text.trim_end().lines().next_back().map(str::trim) {
            Some(
                "VERDICT: PASS" | "VERDICT: ACCEPTED" | "VERDICT: ACCEPTED_WITH_RECOMMENDATIONS",
            ) => Some(true),
            Some("VERDICT: FAIL" | "VERDICT: BLOCKED") => Some(false),
            _ => None,
        };
        if decision(&previous)
            .zip(decision(&summary))
            .is_some_and(|(a, b)| a != b)
        {
            // Keep the review coordinates so a repair targets the same head.
            data.remove("findings");
            data.remove("resolved_findings");
            data.remove("trivial_commits");
        }
    }
    Ok(StageOutcome::Completed {
        summary,
        structured,
    })
}

// A later message belongs to the same session, but its review range and findings
// describe the new task. Never inherit either from the completed task.
fn warm_role_result(summary: &str, role: &str) -> Result<Value, ArchonError> {
    let mut lines = summary.trim_end().lines().rev();
    let verdict = lines.next().and_then(|line| line.strip_prefix("VERDICT: "));
    let raw = lines
        .next()
        .and_then(|line| line.strip_prefix("Review result: "));
    let Some((verdict, raw)) = verdict.zip(raw) else {
        return Err(ArchonError::Protocol(
            "warm reviewer must supply the fixed range and findings in a Review result line".into(),
        ));
    };
    let mut data: Value = serde_json::from_str(raw)
        .map_err(|err| ArchonError::Protocol(format!("invalid warm review result: {err}")))?;
    if data["role"] != role
        || data["outcome"] != verdict
        || !data["findings"].is_array()
        || !data["base"].is_string()
        || !data["head"].is_string()
        || data["head"] == data["base"]
    {
        return Err(ArchonError::Protocol(
            "warm review role, verdict, findings or fix coordinates are inconsistent".into(),
        ));
    }
    data.as_object_mut()
        .expect("validated role result")
        .remove("assigned_range");
    data["assigned_role"] = role.into();
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reviewed_range_is_never_replaced_by_the_assigned_range() {
        let review = StageOutcome::Completed {
            summary: "VERDICT: PASS".into(),
            structured: Some(json!({"head":"aaaaaaa","base":"bbbbbbb","assigned_range":"legacy"})),
        };
        let assigned = "Review head: ccccccc\nReview base: ddddddd";
        let StageOutcome::Completed {
            structured: Some(data),
            ..
        } = with_assignment(review, assigned)
        else {
            panic!("completed review")
        };
        assert_eq!(data["head"], "aaaaaaa");
        assert_eq!(data["base"], "bbbbbbb");
        assert_eq!(
            data["assigned_range"],
            json!({"head":"ccccccc","base":"ddddddd"})
        );
    }

    #[test]
    fn only_the_objective_can_supply_an_assignment() {
        let review = StageOutcome::Completed {
            summary: "VERDICT: PASS".into(),
            structured: Some(json!({"assigned_range":{"head":"aaaaaaa"}, "findings":[]})),
        };
        let StageOutcome::Completed {
            summary,
            structured,
        } = with_assignment(review, "")
        else {
            panic!("expected completed review")
        };
        assert_eq!(summary, "VERDICT: PASS");
        assert_eq!(structured, Some(json!({"findings":[]})));
    }

    #[test]
    fn later_text_wins_and_the_task_wins_unproven_order() {
        let result = StageOutcome::Completed {
            summary: "VERDICT: FAIL".into(),
            structured: Some(json!({"head":"1234567", "findings":[{"blocking":true}]})),
        };
        let message = json!({"seq":42, "at":"2026-01-02T12:00:00Z", "kind":{"content":[{"type":"text","text":"VERDICT: PASS"}]}});
        for order in [None, Some(42), Some(43)] {
            assert_eq!(
                select(Some(result.clone()), order, &message).unwrap(),
                result
            );
        }
        let earlier = Some(41);
        let latest = select(Some(result.clone()), earlier, &message).unwrap();
        assert!(
            matches!(latest, StageOutcome::Completed {summary, structured:Some(data)} if summary == "VERDICT: PASS" && data.get("findings").is_none() && data["head"] == "1234567")
        );
        assert!(
            matches!(select(None, None, &message).unwrap(), StageOutcome::Completed {summary, ..} if summary == "VERDICT: PASS")
        );
        let missing_time = json!({"seq":42, "kind": message["kind"]});
        assert_eq!(
            select(Some(result.clone()), earlier, &missing_time).unwrap(),
            result
        );
    }

    #[test]
    fn assistant_text_blocks_preserve_existing_line_boundaries() {
        for (parts, expected) in [
            (["VERDICT: PASS", " if fixed"], "VERDICT: PASS if fixed"),
            (["VERDICT: ", "PASS"], "VERDICT: PASS"),
        ] {
            let message = json!({"kind":{"content":[
                {"type":"text","text":parts[0]},
                {"type":"text","text":parts[1]}
            ]}});
            assert_eq!(
                select(None, None, &message).unwrap(),
                StageOutcome::Completed {
                    summary: expected.into(),
                    structured: None
                }
            );
        }
    }

    #[test]
    fn role_assignment_and_warm_role_verdicts_are_extracted() {
        let review = StageOutcome::Completed {
            summary: "VERDICT: BLOCKED".into(),
            structured: Some(json!({"head": "aaaaaaa", "findings": []})),
        };
        let objective = "Review role: tester\nReview head: ccccccc\nReview base: ddddddd";
        let StageOutcome::Completed {
            structured: Some(data),
            ..
        } = with_assignment(review, objective)
        else {
            panic!("expected completed review")
        };
        assert_eq!(data["assigned_role"], "tester");
        assert_eq!(data["role"], "tester");

        let blocked = StageOutcome::Completed {
            summary: "VERDICT: BLOCKED".into(),
            structured: Some(
                json!({"role": "code_reviewer", "head": "1234567", "findings": [{"id": "CR-1", "blocking": true}]}),
            ),
        };
        let result = json!({"role":"code_reviewer", "outcome":"ACCEPTED", "base":"1234567",
            "head":"7654321", "findings":[], "resolved_findings":[{"id":"CR-1","resolved":true}]});
        let text = format!("Review result: {result}\nVERDICT: ACCEPTED");
        let warm = json!({"seq":50, "at":"2026-01-02T12:00:00Z", "kind":{"content":[{"type":"text","text":text}]}});
        let latest = select(Some(blocked.clone()), Some(41), &warm).unwrap();
        let StageOutcome::Completed {
            structured: Some(data),
            ..
        } = latest
        else {
            panic!("warm review")
        };
        assert_eq!(data["head"], "7654321");
        assert_eq!(data["base"], "1234567");
        assert_eq!(data["resolved_findings"], result["resolved_findings"]);
        let mut stale = warm;
        stale["kind"]["content"][0]["text"] = "VERDICT: ACCEPTED".into();
        assert_eq!(
            select(Some(blocked.clone()), Some(41), &stale).unwrap(),
            blocked
        );
    }

    fn role_review(verdict: &str, findings: Value) -> StageOutcome {
        StageOutcome::Completed {
            summary: format!("Read the change.\nVERDICT: {verdict}"),
            structured: Some(
                json!({"role": "code_reviewer", "assigned_role": "code_reviewer",
                "outcome": verdict, "head": "1234567", "findings": findings}),
            ),
        }
    }

    fn later(text: &str) -> Value {
        json!({"seq":50, "at":"2026-01-02T12:00:00Z", "kind":{"content":[{"type":"text","text":text}]}})
    }

    #[test]
    fn chat_after_a_blocked_role_verdict_keeps_the_verdict_and_its_findings() {
        let blocked = role_review(
            "BLOCKED",
            json!([{"id": "CR-1", "blocking": true, "summary": "empty input panics"}]),
        );
        for text in [
            "Happy to look again once the fix lands.",
            "To summarise the findings above:\nVERDICT: BLOCKED",
        ] {
            assert_eq!(
                select(Some(blocked.clone()), Some(41), &later(text)).unwrap(),
                blocked,
                "{text}"
            );
        }
    }

    #[test]
    fn chat_after_an_accepted_role_verdict_keeps_the_accept() {
        let accepted = role_review("ACCEPTED", json!([]));
        let chat = later("Anything else you need from me?");
        assert_eq!(
            select(Some(accepted.clone()), Some(41), &chat).unwrap(),
            accepted
        );
    }

    #[test]
    fn a_blocked_verdict_without_a_verdict_line_survives_a_restatement() {
        let mut blocked = role_review("BLOCKED", json!([{"id": "CR-1", "blocking": true}]));
        let StageOutcome::Completed { summary, .. } = &mut blocked else {
            unreachable!("a role review is completed")
        };
        *summary = "Empty input panics; see CR-1.".into();
        let restated = later("As I said, CR-1 stands.\nVERDICT: BLOCKED");
        assert_eq!(
            select(Some(blocked.clone()), Some(41), &restated).unwrap(),
            blocked
        );
    }

    #[test]
    fn a_later_verdict_without_a_valid_result_line_never_replaces_the_verdict() {
        let accepted = role_review("ACCEPTED", json!([]));
        let blocked = role_review("BLOCKED", json!([{"id": "CR-1", "blocking": true}]));
        let result = |head: &str, outcome: &str| {
            json!({"role":"code_reviewer", "outcome":outcome, "base":"1234567", "head":head,
                "findings":[]})
        };
        for (earlier, text) in [
            (
                &accepted,
                "Thinking again, this is risky.\nVERDICT: BLOCKED".to_owned(),
            ),
            (
                &accepted,
                "All good, as above. Nothing else.\nVERDICT: ACCEPTED".to_owned(),
            ),
            (&blocked, "CR-1 is fixed now.\nVERDICT: ACCEPTED".to_owned()),
            (
                &blocked,
                format!(
                    "Review result: {}\n\nVERDICT: ACCEPTED",
                    result("7654321", "ACCEPTED")
                ),
            ),
            (
                &blocked,
                format!(
                    "Review result: {}\nVERDICT: ACCEPTED",
                    result("7654321", "BLOCKED")
                ),
            ),
            (
                &blocked,
                format!(
                    "Review result: {}\nVERDICT: ACCEPTED",
                    result("1234567abc", "ACCEPTED")
                ),
            ),
            (
                &blocked,
                "Review result: {not json\nVERDICT: ACCEPTED".to_owned(),
            ),
        ] {
            assert_eq!(
                select(Some(earlier.clone()), Some(41), &later(&text)).unwrap(),
                *earlier,
                "{text}"
            );
        }
    }

    #[test]
    fn an_unreadable_later_message_keeps_the_verdict() {
        let blocked = role_review("BLOCKED", json!([{"id": "CR-1", "blocking": true}]));
        let mut unreadable = later("");
        unreadable["kind"]["content"] = json!([{"type": "text", "text": 7}]);
        assert_eq!(
            select(Some(blocked.clone()), Some(41), &unreadable).unwrap(),
            blocked
        );
        unreadable["kind"] = json!({"role": "assistant"});
        assert_eq!(
            select(Some(blocked.clone()), Some(41), &unreadable).unwrap(),
            blocked
        );
    }
}
