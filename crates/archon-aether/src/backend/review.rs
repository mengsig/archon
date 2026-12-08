//! Select a reviewer's final text before interpreting any verdict.

use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::ports::{RoleRead, RoleResultReader};
use archon_core::run::StageOutcome;
use serde_json::{Value, json};

use super::{AetherClient, EventQuery, review_event_seq, task_outcome};

pub(super) async fn outcome(
    client: &AetherClient,
    agent: &AetherAgentId,
    task: &AetherTaskId,
    roles: Option<&dyn RoleResultReader>,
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
        Some(completed) => latest_word(&mut messages, completed, message, roles)
            .await
            .map(Some),
        None => select(None, None, &message).map(Some),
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
/// whose text replaces it; under role review only a valid warm re-check result does.
async fn latest_word(
    messages: &mut Assistant<'_>,
    completed: StageOutcome,
    latest: Value,
    roles: Option<&dyn RoleResultReader>,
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
    let Some(reader) = roles else {
        return select(Some(completed), Some(order), &latest);
    };
    let reviewed = role_review(&completed, reader).await?;
    match messages.past_chat(latest, &reviewed, order, reader).await {
        Ok(Some((summary, data))) => Ok(StageOutcome::Completed {
            summary,
            structured: Some(data),
        }),
        Ok(None) | Err(ArchonError::NotFound(_)) => Ok(completed),
        Err(error) => Err(error),
    }
}

/// A completed role review: the role label it was given and, when the daemon reads
/// it, its verdict. A readable verdict holds until a warm result for a new head replaces it.
struct RoleReview {
    label: Option<String>,
    readable: Option<RoleRead>,
}

async fn role_review(
    completed: &StageOutcome,
    reader: &dyn RoleResultReader,
) -> Result<RoleReview, ArchonError> {
    let StageOutcome::Completed {
        summary,
        structured,
    } = completed
    else {
        unreachable!("only a completed task holds a role verdict");
    };
    let readable = reader.read(summary, structured.as_ref()).await?.ok();
    let named = structured.as_ref().and_then(|data| {
        let label = |key: &str| data[key].as_str().map(str::trim).filter(|s| !s.is_empty());
        label("assigned_role").or_else(|| label("role"))
    });
    let label = named
        .map(str::to_owned)
        .or_else(|| readable.as_ref().map(|read| read.role.clone()));
    assert!(
        readable
            .as_ref()
            .is_none_or(|read| !read.role.is_empty() && !read.head.is_empty()),
        "a readable role verdict names its role and head"
    );
    Ok(RoleReview { label, readable })
}

const RESULT_LINE: &str = "Review result:";

/// What a later message does to a recorded role verdict.
#[derive(Debug)]
enum Recheck {
    /// A valid warm re-check result for a new head, or the repair of an unreadable verdict.
    Replaces(String, Value),
    /// Chat, an unreadable message, or no `Review result:` line.
    Stands,
    /// A valid result for the readable verdict's own head: the newest word restates it.
    Restates,
    /// A `Review result:` the daemon would not record for this role; it replaces nothing.
    Rejected(String),
}

async fn recheck(
    message: &Value,
    reviewed: &RoleReview,
    reader: &dyn RoleResultReader,
) -> Result<Recheck, ArchonError> {
    let Ok(summary) = message_text(message) else {
        return Ok(Recheck::Stands);
    };
    let explicit = summary
        .lines()
        .any(|line| line.trim_start().starts_with(RESULT_LINE));
    if !explicit {
        return Ok(Recheck::Stands);
    }
    let data = match warm_role_result(&summary, reviewed.label.as_deref()) {
        Ok(data) => data,
        Err(error) => return Ok(Recheck::Rejected(error.to_string())),
    };
    let read = match reader.read(&summary, Some(&data)).await? {
        Ok(read) => read,
        Err(why) => return Ok(Recheck::Rejected(why)),
    };
    assert!(
        !read.role.is_empty() && !read.head.is_empty(),
        "a read result names its role and head"
    );
    let Some(recorded) = &reviewed.readable else {
        return Ok(Recheck::Replaces(summary, data));
    };
    if read.role != recorded.role {
        let why = format!(
            "a {} result cannot replace a {} verdict",
            read.role, recorded.role
        );
        return Ok(Recheck::Rejected(why));
    }
    if read.head == recorded.head {
        return Ok(Recheck::Restates);
    }
    Ok(Recheck::Replaces(summary, data))
}

/// Where the newest-first walk goes after reading one later message.
enum Step {
    /// The message replaces the recorded verdict.
    Found(String, Value),
    /// The newest valid result restates the recorded verdict; nothing older counts.
    Done,
    /// The message replaces nothing; read the one before it.
    Older,
}

async fn step(
    message: &Value,
    reviewed: &RoleReview,
    reader: &dyn RoleResultReader,
) -> Result<Step, ArchonError> {
    Ok(match recheck(message, reviewed, reader).await? {
        Recheck::Replaces(summary, data) => Step::Found(summary, data),
        Recheck::Restates => Step::Done,
        Recheck::Stands => Step::Older,
        Recheck::Rejected(why) => {
            tracing::warn!(
                agent = %message["agent_id"], seq = %message["seq"], role = ?reviewed.label,
                %why, "a Review result line is not a valid role result; it replaces no verdict"
            );
            Step::Older
        }
    })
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

/// The `Review head:`, `Review base:` and `Review role:` (or `Verification role:`) lines
/// of an objective, also as list items or with Markdown emphasis; quoted lines are examples.
pub(super) fn assignment(objective: &str) -> Value {
    let mut range = json!({});
    for (key, labels) in [
        ("head", &["Review head:"][..]),
        ("base", &["Review base:"]),
        ("role", &["Review role:", "Verification role:"]),
    ] {
        let labelled = |line: &str| {
            let plain = line.replace(['`', '*'], "");
            let plain = plain.trim_start().trim_start_matches(['-', ' ']);
            labels
                .iter()
                .find_map(|label| plain.strip_prefix(label))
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

    /// From `latest`, the newest message after the task result (seq `order`) that is
    /// a valid warm re-check result replacing `reviewed`; `None` when no message is.
    async fn past_chat(
        &mut self,
        latest: Value,
        reviewed: &RoleReview,
        order: u64,
        reader: &dyn RoleResultReader,
    ) -> Result<Option<(String, Value)>, ArchonError> {
        assert!(order > 0, "a task result has an event sequence");
        let mut message = latest;
        while let Some(seq) = event_order(&message).filter(|&seq| seq > order) {
            match step(&message, reviewed, reader).await? {
                Step::Found(summary, data) => return Ok(Some((summary, data))),
                Step::Done => return Ok(None),
                Step::Older => {}
            }
            let Some(older) = self.next().await? else {
                return Ok(None);
            };
            let older_seq = event_order(&older);
            assert!(
                older_seq.is_none_or(|older| older < seq),
                "messages walk newest first"
            );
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
    let completed = match completed {
        Some(result) if !newer => return Ok(result),
        other => other,
    };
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
fn warm_role_result(summary: &str, assigned_role: Option<&str>) -> Result<Value, ArchonError> {
    let mut lines = summary.trim_end().lines().rev();
    let verdict = lines
        .next()
        .and_then(|line| line.trim().strip_prefix("VERDICT: "));
    let raw = lines
        .next()
        .and_then(|line| line.trim().strip_prefix("Review result: "));
    let Some((verdict, raw)) = verdict.zip(raw) else {
        return Err(ArchonError::Protocol(
            "warm reviewer must supply the fixed range and findings in a Review result line".into(),
        ));
    };
    let mut data: Value = serde_json::from_str(raw)
        .map_err(|err| ArchonError::Protocol(format!("invalid warm review result: {err}")))?;
    if !data.is_object()
        || data["outcome"] != verdict.trim()
        || !data["findings"].is_array()
        || !data["base"].is_string()
        || !data["head"].is_string()
    {
        return Err(ArchonError::Protocol(
            "warm review verdict, findings or fix coordinates are missing or inconsistent".into(),
        ));
    }
    let fields = data.as_object_mut().expect("checked to be an object");
    fields.remove("assigned_range");
    fields.remove("assigned_role");
    if let Some(role) = assigned_role {
        fields.insert("assigned_role".into(), role.into());
    }
    Ok(data)
}

#[cfg(test)]
mod tests;
