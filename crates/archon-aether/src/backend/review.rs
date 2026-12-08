//! Select a reviewer's final text before interpreting any verdict.

use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::ports::RoleResultCheck;
use archon_core::run::StageOutcome;
use serde_json::{Value, json};

use super::{AetherClient, EventQuery, review_event_seq, task_outcome};

pub(super) async fn outcome(
    client: &AetherClient,
    agent: &AetherAgentId,
    task: &AetherTaskId,
    check: RoleResultCheck,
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
    let mut messages = Assistant::new(client, query(agent, task, "agent.message"), agent, task);
    let message = match messages.next().await {
        Ok(message) => message,
        Err(ArchonError::NotFound(_)) if completed.is_some() => return Ok(completed),
        Err(error) => return Err(error),
    };
    let Some(message) = message else {
        return completed.map(Some).ok_or_else(|| {
            ArchonError::NotFound(format!("no result or final message for {agent}"))
        });
    };
    match completed {
        Some(completed) => latest_word(&mut messages, completed, message, check)
            .await
            .map(Some),
        None => select(None, None, &message, check).map(Some),
    }
}

fn query(agent: &AetherAgentId, task: &AetherTaskId, kind: &str) -> EventQuery {
    EventQuery {
        agent: Some(agent.clone()),
        task: Some(task.clone()),
        types: vec![kind.into()],
        ..Default::default()
    }
}

/// The completed task's result, or the later message (newest first from `latest`)
/// whose text replaces it.
async fn latest_word(
    messages: &mut Assistant<'_>,
    completed: StageOutcome,
    latest: Value,
    check: RoleResultCheck,
) -> Result<StageOutcome, ArchonError> {
    let (client, agent, task) = (messages.client, messages.agent, messages.task);
    let events = match client
        .latest_events_raw(query(agent, task, "task.completed"), 1)
        .await
    {
        Ok(events) => events,
        Err(ArchonError::NotFound(_)) => return Ok(completed),
        Err(error) => return Err(error),
    };
    let Some(event) = events.first() else {
        return Ok(completed);
    };
    review_event_seq(event, agent, task, "task.completed")?;
    // Without a proven order the task result wins.
    let Some(order) = event_order(event) else {
        return Ok(completed);
    };
    let mut message = latest;
    if let Some(reviewed) = role_review(&completed, check) {
        message = match messages.past_chat(message, &reviewed, order, check).await {
            Ok(Some(newest)) => newest,
            Ok(None) | Err(ArchonError::NotFound(_)) => return Ok(completed),
            Err(error) => return Err(error),
        };
    }
    select(Some(completed), Some(order), &message, check)
}

/// The role of a completed role review and, when the daemon can read it, its head:
/// a readable verdict holds for that head until a warm re-check result for a new head replaces it.
struct RoleReview {
    role: String,
    readable_head: Option<String>,
}

fn role_review(completed: &StageOutcome, check: RoleResultCheck) -> Option<RoleReview> {
    let StageOutcome::Completed {
        summary,
        structured: Some(data),
    } = completed
    else {
        return None;
    };
    let role = data["assigned_role"]
        .as_str()
        .or_else(|| data["role"].as_str())?;
    Some(RoleReview {
        role: role.to_owned(),
        readable_head: check(summary, Some(data)).ok(),
    })
}

const RESULT_LINE: &str = "Review result:";

/// What a later message does to a recorded role verdict.
#[derive(Debug)]
enum Recheck {
    /// A warm re-check result for a new head, or the repair of an unreadable verdict.
    Replaces(String, Value),
    /// Chat, a restatement, an unreadable message or a result for the readable head.
    Stands,
    /// A `Review result:` line that does not parse; the verdict stands.
    Unparsed(ArchonError),
}

fn recheck(message: &Value, reviewed: &RoleReview, check: RoleResultCheck) -> Recheck {
    let Ok(summary) = message_text(message) else {
        return Recheck::Stands;
    };
    let (data, head) = match recheck_result(&summary, &reviewed.role, check) {
        Ok(valid) => valid,
        Err(error) => {
            let explicit = summary
                .lines()
                .any(|line| line.trim_start().starts_with(RESULT_LINE));
            return if explicit {
                Recheck::Unparsed(error)
            } else {
                Recheck::Stands
            };
        }
    };
    let same_head = reviewed
        .readable_head
        .as_deref()
        .is_some_and(|old| same_commit(old, &head));
    if same_head {
        return Recheck::Stands;
    }
    Recheck::Replaces(summary, data)
}

/// A later message's warm re-check result replacing the recorded role verdict;
/// an unparsed result line is reported and replaces nothing.
fn warm_recheck(
    message: &Value,
    reviewed: &RoleReview,
    check: RoleResultCheck,
) -> Option<(String, Value)> {
    match recheck(message, reviewed, check) {
        Recheck::Replaces(summary, data) => Some((summary, data)),
        Recheck::Stands => None,
        Recheck::Unparsed(error) => {
            tracing::warn!(
                agent = %message["agent_id"], seq = %message["seq"], role = %reviewed.role,
                %error, "a Review result line did not parse; it replaces no role verdict"
            );
            None
        }
    }
}

/// A warm role result the daemon reads, with its lowercased reviewed head.
fn recheck_result(
    summary: &str,
    role: &str,
    check: RoleResultCheck,
) -> Result<(Value, String), ArchonError> {
    let data = warm_role_result(summary, role)?;
    let head = check(summary, Some(&data))
        .map_err(|why| ArchonError::Protocol(format!("unreadable warm role result: {why}")))?;
    assert!(!head.is_empty(), "a readable role result names its head");
    assert_eq!(
        head,
        head.to_ascii_lowercase(),
        "a checked head is lowercased"
    );
    Ok((data, head))
}

/// Whether two hex commit ids, either abbreviated, name the same commit.
fn same_commit(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    !a.is_empty() && !b.is_empty() && (a.starts_with(&b) || b.starts_with(&a))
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

/// The `Review head:`, `Review base:` and `Review role:` lines of an objective, also
/// when a lead writes them as list items or with Markdown emphasis or code spans.
pub(super) fn assignment(objective: &str) -> Value {
    let mut range = json!({});
    for (key, label) in [
        ("head", "Review head:"),
        ("base", "Review base:"),
        ("role", "Review role:"),
    ] {
        let labelled = |line: &str| {
            let plain = line.replace(['`', '*'], "");
            let plain = plain.trim_start().trim_start_matches(['-', '>', ' ']);
            plain
                .strip_prefix(label)
                .map(|value| value.trim().to_owned())
        };
        if let Some(value) = objective.lines().find_map(labelled) {
            assert!(!value.contains('\n'), "one objective line holds one value");
            range[key] = value.into();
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
        check: RoleResultCheck,
    ) -> Result<Option<Value>, ArchonError> {
        assert!(order > 0, "a task result has an event sequence");
        assert!(!reviewed.role.is_empty(), "a role review names its role");
        let mut message = latest;
        while event_order(&message).is_some_and(|seq| seq > order) {
            if warm_recheck(&message, reviewed, check).is_some() {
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
    check: RoleResultCheck,
) -> Result<StageOutcome, ArchonError> {
    // The event sequence orders events even when their clocks tie or move backward.
    let newer = event_order(message)
        .zip(task_order)
        .is_some_and(|(message, result)| message > result);
    let completed = match completed {
        Some(result) if !newer => return Ok(result),
        other => other,
    };
    if let Some(result) = completed.as_ref()
        && let Some(reviewed) = role_review(result, check)
    {
        // Only a warm re-check result replaces it; chat or a malformed re-check never does.
        return Ok(match warm_recheck(message, &reviewed, check) {
            Some((summary, data)) => StageOutcome::Completed {
                summary,
                structured: Some(data),
            },
            None => completed.expect("a role review comes from a completed task"),
        });
    }
    let (previous, mut structured) = match completed {
        Some(StageOutcome::Completed {
            summary,
            structured,
        }) => (Some(summary), structured),
        Some(_) => unreachable!("only a completed reviewer supplies a result"),
        None => (None, None),
    };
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
        || same_commit(
            data["head"].as_str().unwrap_or_default(),
            data["base"].as_str().unwrap_or_default(),
        )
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
mod tests;
