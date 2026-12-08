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
    let message = match final_message(client, query("agent.message"), agent, task).await {
        Ok(message) => message,
        Err(ArchonError::NotFound(_)) if completed.is_some() => return Ok(completed),
        Err(error) => return Err(error),
    };
    let Some(message) = message else {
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
    select(completed, task_order, &message).map(Some)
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

async fn final_message(
    client: &AetherClient,
    query: EventQuery,
    agent: &AetherAgentId,
    task: &AetherTaskId,
) -> Result<Option<Value>, ArchonError> {
    const PAGE: usize = 16;
    let mut before = u64::MAX;
    loop {
        let page = client
            .events_before_raw(before, query.clone(), PAGE)
            .await?;
        let full = page.len() == PAGE;
        for event in page {
            let seq = review_event_seq(&event, agent, task, "agent.message")?;
            if seq >= before {
                return Err(ArchonError::Protocol(
                    "review messages are not in descending order".into(),
                ));
            }
            before = seq;
            if event["kind"]["role"] == "assistant" {
                return Ok(Some(event));
            }
        }
        if !full {
            return Ok(None);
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
    let blocks = message["kind"]["content"]
        .as_array()
        .ok_or_else(|| ArchonError::Protocol("unreadable reviewer message content".into()))?;
    let summary = blocks
        .iter()
        .filter(|b| b["type"] == "text")
        .map(|b| {
            b["text"]
                .as_str()
                .ok_or_else(|| ArchonError::Protocol("unreadable reviewer message text".into()))
        })
        .collect::<Result<String, _>>()?;
    if let Some(role) = structured.as_ref().and_then(|data| {
        data["assigned_role"]
            .as_str()
            .or_else(|| data["role"].as_str())
    }) {
        let data = warm_role_result(&summary, role)?;
        return Ok(StageOutcome::Completed {
            summary,
            structured: Some(data),
        });
    }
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
        assert!(select(Some(blocked), Some(41), &stale).is_err());
    }
}
