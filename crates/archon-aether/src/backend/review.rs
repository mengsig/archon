//! Select a reviewer's final text before interpreting any verdict.

use archon_core::Timestamp;
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::error::ArchonError;
use archon_core::ports::RoleResultReader;
use archon_core::run::{
    LineKind, StageOutcome, any_json_object, markdown_lines, message_object, strip_nested_label,
};
use serde_json::{Value, json};

use super::{AetherClient, EventQuery, review_event_seq, task_outcome};

pub(super) async fn outcome(
    client: &AetherClient,
    agent: &AetherAgentId,
    task: &AetherTaskId,
    roles: Option<&dyn RoleResultReader>,
) -> Result<Option<StageOutcome>, ArchonError> {
    let (completed, objective) = match client.get_task(task).await {
        Ok(record) => {
            if record.id != *task || record.owner.as_ref().is_some_and(|owner| owner != agent) {
                return Err(ArchonError::Protocol(format!(
                    "unexpected task for reviewer {agent}"
                )));
            }
            match task_outcome(&record) {
                Some(done @ StageOutcome::Completed { .. }) => (
                    Some(with_assignment(
                        with_text_record(done, agent),
                        &record.objective,
                    )),
                    record.objective,
                ),
                other => return Ok(other),
            }
        }
        Err(ArchonError::NotFound(_)) => (None, String::new()),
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
    let selected = match completed {
        Some(completed) => {
            latest_word(&mut messages, (completed, &objective), message, roles).await?
        }
        None => select(None, None, &message)?,
    };
    Ok(Some(with_text_record(selected, agent)))
}

fn query(agent: &AetherAgentId, task: &AetherTaskId, kind: &str) -> EventQuery {
    EventQuery {
        agent: Some(agent.clone()),
        task: Some(task.clone()),
        types: vec![kind.into()],
        ..Default::default()
    }
}

/// The completed task's result (with its task objective), or the later message (newest first
/// from `latest`) whose text replaces it; under role review only a valid warm re-check does.
async fn latest_word(
    messages: &mut Assistant<'_>,
    (completed, objective): (StageOutcome, &str),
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
    let reviewed = role_review(&completed, reader, objective).await?;
    match messages.past_chat(latest, reviewed, order, reader).await {
        Ok(Some((summary, data))) => Ok(StageOutcome::Completed {
            summary,
            structured: Some(data),
        }),
        Ok(None) | Err(ArchonError::NotFound(_)) => Ok(completed),
        Err(error) => Err(error),
    }
}

/// A completed role review: the canonical role its labels name, and the heads a later
/// warm result may start from (the recorded head when the daemon reads the verdict,
/// then each accepted warm head). With no anchor, the first valid result repairs it.
struct RoleReview {
    role: Option<String>,
    anchors: Vec<String>,
}

async fn role_review(
    completed: &StageOutcome,
    reader: &dyn RoleResultReader,
    objective: &str,
) -> Result<RoleReview, ArchonError> {
    let StageOutcome::Completed {
        summary,
        structured,
    } = completed
    else {
        unreachable!("only a completed task holds a role verdict");
    };
    let mut reviewed = match reader.read(summary, structured.as_ref()).await? {
        Ok(read) => RoleReview {
            role: Some(read.role),
            anchors: vec![read.head],
        },
        Err(unread) => RoleReview {
            role: unread.role,
            anchors: Vec::new(),
        },
    };
    // A result that is no object carries no assigned role, so the objective's role binds it;
    // as in the gate's role reader, the generic `reviewer` names none.
    let range = assignment(objective);
    let assigned = range["role"]
        .as_str()
        .map(str::trim)
        .filter(|role| !role.is_empty() && !role.eq_ignore_ascii_case("reviewer"));
    if let Some(assigned) = assigned
        && structured.as_ref().is_some_and(no_object)
    {
        reviewed.role = known_role(assigned).map(str::to_owned);
    }
    assert!(
        reviewed.anchors.iter().all(|head| !head.is_empty()),
        "an anchor is a resolved head"
    );
    assert!(
        reviewed.role.as_ref().is_none_or(|role| !role.is_empty()),
        "a named role is canonical"
    );
    Ok(reviewed)
}

const RESULT_LINE: &str = "Review result:";

/// What a later message does to a recorded role verdict.
#[derive(Debug)]
enum Recheck {
    /// A valid warm result for this role from an anchored head; carries its resolved head.
    Replaces(String, Value, String),
    /// Chat, an unreadable message, or no `Review result:` line.
    Stands,
    /// A `Review result:` the daemon would not record for this review; it replaces nothing.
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
    let Some(role) = reviewed.role.as_deref() else {
        let why = "the recorded verdict's role labels name no verification role";
        return Ok(Recheck::Rejected(why.into()));
    };
    if summary.lines().filter(|l| !l.trim().is_empty()).count() != 2 {
        return Ok(Recheck::Rejected(
            "reply with only the Review result and VERDICT lines, nothing before them".into(),
        ));
    }
    let data = match warm_role_result(&summary, Some(role)) {
        Ok(data) => data,
        Err(error) => return Ok(Recheck::Rejected(error.to_string())),
    };
    let read = match reader.read(&summary, Some(&data)).await? {
        Ok(read) => read,
        Err(unread) => return Ok(Recheck::Rejected(unread.why)),
    };
    assert!(!read.head.is_empty(), "a read result names its head");
    if read.role != role {
        let why = format!("a {} result cannot replace a {role} verdict", read.role);
        return Ok(Recheck::Rejected(why));
    }
    let base = read.base.expect("a warm result states its base");
    if !reviewed.anchors.is_empty() && !reviewed.anchors.contains(&base) {
        let why = format!("its range starts at {base}, which this reviewer never reviewed");
        return Ok(Recheck::Rejected(why));
    }
    Ok(Recheck::Replaces(summary, data, read.head))
}

/// The newest valid warm result among later messages, read oldest first so each range
/// must start at the recorded head or an earlier accepted one; `None` when none replaces it.
async fn chain(
    mut reviewed: RoleReview,
    oldest_first: &[Value],
    reader: &dyn RoleResultReader,
) -> Result<Option<(String, Value)>, ArchonError> {
    let mut newest = None;
    for message in oldest_first {
        match recheck(message, &reviewed, reader).await? {
            Recheck::Replaces(summary, data, head) => {
                reviewed.anchors.push(head);
                newest = Some((summary, data));
            }
            Recheck::Stands => {}
            Recheck::Rejected(why) => tracing::warn!(
                agent = %message["agent_id"], seq = %message["seq"], role = ?reviewed.role,
                %why, "a Review result line is not a valid role result; it replaces no verdict"
            ),
        }
    }
    Ok(newest)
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
            // Roles keep their text: `VerificationRole::parse` reads multi-word names.
            let value = if key == "role" {
                &value
            } else {
                commit_of(&value)
            };
            range[key] = value.into();
        }
    }
    range
}

/// The commit a `head` or `base` line binds: its first word when that is a whole hex id of 7
/// to 40 digits, ignoring commentary after it. Otherwise the line keeps its text and is refused.
fn commit_of(value: &str) -> &str {
    // No punctuation is trimmed: `<sha>^`, `<sha>:` or `<sha>..` name other objects.
    let first = value.split_whitespace().next().unwrap_or(value);
    let is_commit = (7..=40).contains(&first.len()) && first.chars().all(|c| c.is_ascii_hexdigit());
    if is_commit { first } else { value }
}

/// A result with no `findings` array (and not an explicit `unable` outcome) that states only
/// coordinates takes the review record its text holds: a plain-text agent leaves a summary.
fn with_text_record(mut result: StageOutcome, agent: &AetherAgentId) -> StageOutcome {
    let StageOutcome::Completed {
        summary,
        structured,
    } = &mut result
    else {
        return result;
    };
    let keep_existing = structured.as_ref().is_some_and(|data| {
        data["findings"].is_array()
            || ["verdict", "outcome"].iter().any(|key| {
                data.get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|word| word.trim().eq_ignore_ascii_case("unable"))
            })
    });
    if keep_existing || !states_only_coordinates(structured.as_ref()) {
        return result;
    }
    let Some(mut record) = record_in_text(summary) else {
        return result;
    };
    assert!(record.is_object(), "a review record is a JSON object");
    assert!(
        record["findings"].is_array(),
        "a review record lists findings"
    );
    // A structured statement the text contradicts stays, unreadable, and is asked again.
    if let Err(key) = carry_existing(structured.as_ref(), &mut record) {
        tracing::warn!(%agent, key, "the reviewer's text contradicts its structured result");
        return result;
    }
    tracing::info!(%agent, "reading the review record from the reviewer's final text");
    *structured = Some(record);
    result
}

/// Whether a structured result without findings states nothing the text's record could
/// hide: only coordinates (role, range, assignment), a risk call, or an accepting verdict,
/// each as text. Anything nested deeper may hold a blocker, so it keeps the result as stated.
fn states_only_coordinates(existing: Option<&Value>) -> bool {
    const WORDS: [&str; 5] = ["role", "verification_role", "head", "base", "assigned_role"];
    let allowed = |key: &str, value: &Value| match key {
        _ if value.is_null() => true,
        _ if WORDS.contains(&key) => value.is_string(),
        "assigned_range" => only_text(value, &["head", "base"]),
        "risk" => only_text(value, &["level", "why"]),
        "review" => only_text(value, &["role"]),
        "outcome" | "verdict" => value.as_str().and_then(accepts) == Some(true),
        _ => false,
    };
    match existing {
        None | Some(Value::Null) => true,
        Some(Value::Object(fields)) => fields.iter().all(|(key, value)| allowed(key, value)),
        Some(_) => false,
    }
}

/// Whether `value` is an object holding only text under `keys`.
fn only_text(value: &Value, keys: &[&str]) -> bool {
    value.as_object().is_some_and(|fields| {
        fields
            .iter()
            .all(|(key, said)| keys.contains(&key.as_str()) && said.is_string())
    })
}

/// Whether a structured result is something other than an object: no assignment can bind
/// it, so it stays as stated, unreadable.
fn no_object(data: &Value) -> bool {
    !data.is_null() && !data.is_object()
}

/// Removes a result's daemon-bound assignment fields. One holding more than text is a
/// statement: it is kept as `stated_<field>`, which no lift takes for a coordinate.
fn set_aside_assignment(data: &mut serde_json::Map<String, Value>) {
    let mut set_aside = false;
    for key in ["assigned_role", "assigned_range"] {
        let Some(value) = data.remove(key) else {
            continue;
        };
        let range = key == "assigned_range" && only_text(&value, &["head", "base"]);
        if !(value.is_null() || value.is_string() || range) {
            data.insert(format!("stated_{key}"), value);
            set_aside = true;
        }
    }
    assert!(
        !data.contains_key("assigned_role") && !data.contains_key("assigned_range"),
        "only the objective supplies an assignment"
    );
    assert!(
        !set_aside || !states_only_coordinates(Some(&Value::Object(data.clone()))),
        "a set-aside statement keeps the result from any text record"
    );
}

/// Carries `existing` onto the text `record`: daemon-bound assignment fields and every
/// statement the text leaves out. `Err` names a statement the two make differently.
fn carry_existing(existing: Option<&Value>, record: &mut Value) -> Result<(), String> {
    let Some(existing) = existing.filter(|data| data.is_object()) else {
        return Ok(());
    };
    let fields = existing.as_object().expect("checked to be an object");
    assert!(record.is_object(), "a review record is a JSON object");
    let (stated_role, said_role) = (role_label(existing), role_label(record));
    if let (Some(stated), Some(said)) = (&stated_role, &said_role)
        && stated != said
    {
        return Err("role".into());
    }
    for key in ["assigned_role", "assigned_range"] {
        if let Some(value) = fields.get(key) {
            record[key] = value.clone();
        }
    }
    let stated = fields.iter().filter(|(key, value)| {
        !value.is_null() && !["assigned_role", "assigned_range"].contains(&key.as_str())
    });
    for (key, value) in stated {
        let said = &record[key.as_str()];
        if said.is_null() || more_precise_commit(key, value, said) {
            record[key.as_str()] = value.clone();
        } else if !same_statement(key, value, said) {
            return Err(key.clone());
        }
    }
    if stated_role.is_some() && role_label(record) != stated_role {
        return Err("role".into());
    }
    assert!(
        record["findings"].is_array(),
        "only a text record's own findings array is kept"
    );
    Ok(())
}

/// Whether `stated` names the same commit as `said`, only more precisely.
fn more_precise_commit(key: &str, stated: &Value, said: &Value) -> bool {
    let longer = match (stated.as_str(), said.as_str()) {
        (Some(stated), Some(said)) => stated.trim().len() > said.trim().len(),
        _ => false,
    };
    longer && same_statement(key, stated, said) && ["head", "base"].contains(&key)
}

/// The verification role a result names: the first of `role`, `review.role` and
/// `verification_role` that names a known role, as the gate's role reader takes it.
fn role_label(data: &Value) -> Option<&'static str> {
    let review_role = &data["review"]["role"];
    [&data["role"], review_role, &data["verification_role"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find_map(known_role)
}

/// Mirrors archon-pipeline's `VerificationRole::parse`, which this crate cannot depend on;
/// a test pins the two together.
fn known_role(raw: &str) -> Option<&'static str> {
    fn unquoted(text: &str) -> &str {
        text.trim().trim_matches(['`', '*', '"', '\'']).trim()
    }
    let cleaned = unquoted(raw);
    role_name(cleaned).or_else(|| {
        let name = cleaned.split(['(', ',', ';', '\u{2014}']).next()?;
        role_name(unquoted(name))
    })
}

fn role_name(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_lowercase().replace(['-', ' '], "_").as_str() {
        "code_reviewer" | "code" | "code_review" => Some("code_reviewer"),
        "tester" | "test" => Some("tester"),
        "qa" | "quality_assurance" => Some("qa"),
        _ => None,
    }
}

/// Whether two statements of `key` agree: commits when one abbreviates the other,
/// words without case or padding.
fn same_statement(key: &str, a: &Value, b: &Value) -> bool {
    let (Some(a), Some(b)) = (a.as_str(), b.as_str()) else {
        return a == b;
    };
    let (a, b) = (a.trim().to_ascii_lowercase(), b.trim().to_ascii_lowercase());
    if ["head", "base"].contains(&key) {
        let (short, long) = if a.len() <= b.len() {
            (&a, &b)
        } else {
            (&b, &a)
        };
        return short.len() >= 7 && long.starts_with(short.as_str());
    }
    a == b
}

/// Whether `text` holds more than one `Review result:` or `VERDICT:` line, so no
/// single verdict can be read from it, wherever it is parsed.
fn ambiguous_verdict(text: &str) -> bool {
    let count = |prefix: &str| {
        text.lines()
            .filter(|line| line.trim_start().starts_with(prefix))
            .count()
    };
    count(RESULT_LINE) > 1 || count("VERDICT:") > 1
}

/// The review record `text` holds: a two-line `Review result: <JSON>` / `VERDICT:`
/// tail, or a labelled/fenced [whole-message object](message_object), each with a
/// `findings` array. Bare unlabelled JSON and loose/ambiguous JSON are refused.
pub(super) fn record_in_text(text: &str) -> Option<Value> {
    if ambiguous_verdict(text) {
        return None;
    }
    let has_header = text
        .find('{')
        .is_some_and(|at| !text[..at].trim().is_empty());
    // A bare whole-message record is read only when it blocks, as base read it.
    let mut record = warm_role_result(text, None)
        .ok()
        .or_else(|| {
            fences_closed(text)
                .then(|| message_object(text))
                .flatten()
                .filter(|record| {
                    (has_header || blocks(record)) && verdict_lines_agree(text, record)
                })
        })
        .filter(|record| record["findings"].is_array())?;
    // An acceptance is lifted only from a text that claims no blocker anywhere.
    if !blocks(&record) && any_json_object(text, &claims_blocker) {
        return None;
    }
    if let Some(fields) = record.as_object_mut() {
        fields.remove("assigned_range");
        fields.remove("assigned_role");
    }
    Some(record)
}

/// Whether every `Verdict:` line beside a whole-message `record`, at any depth (fenced,
/// quoted, indented or listed), names one verdict and agrees with the record's.
fn verdict_lines_agree(text: &str, record: &Value) -> bool {
    let stated = ["outcome", "verdict"]
        .iter()
        .filter_map(|key| record[*key].as_str())
        .find_map(accepts);
    text.lines()
        .filter_map(|line| strip_nested_label(line, "verdict"))
        .all(|value| {
            let value = value.trim().trim_matches(['*', '_', '`']);
            accepts(value.trim_end_matches(['.', '!']))
                .is_some_and(|said| stated.is_none_or(|stated| said == stated))
        })
}

/// Whether a review record states a blocking verdict.
fn blocks(record: &Value) -> bool {
    ["outcome", "verdict"]
        .iter()
        .filter_map(|key| record[*key].as_str())
        .find_map(accepts)
        == Some(false)
}

/// Whether a JSON object in a reviewer's text claims a blocker: a finding flagged blocking,
/// a verdict that neither accepts nor reports being unable, or an ID left open. At least as
/// strict as archon-pipeline's `claims_blocker`, so no lift outruns the gate; a test pins it.
fn claims_blocker(object: &Value) -> bool {
    let flagged = object["blocking"] == Value::Bool(true) || object["blocking"] == "true";
    let stated = ["outcome", "verdict"].iter().any(|key| {
        object[*key].as_str().is_some_and(|word| {
            accepts(word) != Some(true) && !word.trim().eq_ignore_ascii_case("unable")
        })
    });
    let open = object["unresolved_findings"]
        .as_array()
        .is_some_and(|ids| !ids.is_empty());
    let reopened = ["resolved_findings", "resolutions"].iter().any(|key| {
        object[*key]
            .as_array()
            .is_some_and(|list| list.iter().any(left_open))
    });
    flagged || stated || open || reopened
}

/// Whether a resolution entry leaves its finding open: `resolved` false, or a `status`
/// other than the words archon-pipeline's `parse_resolution` reads as resolved.
fn left_open(entry: &Value) -> bool {
    let status_open = entry["status"].as_str().is_some_and(|word| {
        !matches!(
            word.trim().to_ascii_lowercase().as_str(),
            "resolved" | "fixed" | "withdrawn"
        )
    });
    entry["resolved"] == Value::Bool(false) || entry["resolved"] == "false" || status_open
}

/// Whether a role verdict word accepts (`Some(true)`) or blocks; `None` for any other word.
fn accepts(word: &str) -> Option<bool> {
    let word = word.trim().to_ascii_uppercase().replace(['-', ' '], "_");
    match word.as_str() {
        "ACCEPTED" | "PASS" | "ACCEPTED_WITH_RECOMMENDATIONS" => Some(true),
        "BLOCKED" | "FAIL" => Some(false),
        _ => None,
    }
}

/// Whether every fence `text` opens is closed: a record in an open block may be an example.
fn fences_closed(text: &str) -> bool {
    let open = |kind: LineKind| {
        matches!(
            kind,
            LineKind::FenceOpen | LineKind::NestedFenceOpen | LineKind::Fenced
        )
    };
    !markdown_lines(text)
        .last()
        .is_some_and(|(kind, _)| open(kind))
}

fn with_assignment(mut result: StageOutcome, objective: &str) -> StageOutcome {
    let StageOutcome::Completed { structured, .. } = &mut result else {
        unreachable!("only a completed task contributes review coordinates");
    };
    // A result that is no object stays as stated, unreadable: nothing may replace it.
    if structured.as_ref().is_some_and(no_object) {
        return result;
    }
    if let Some(data) = structured.as_mut().and_then(Value::as_object_mut) {
        set_aside_assignment(data);
    }
    let range = assignment(objective);
    if let Some(role) = range["role"].as_str().filter(|s| !s.is_empty()) {
        let data = structured.get_or_insert_with(|| json!({}));
        if !data.is_object() {
            *data = json!({});
        }
        // Only `assigned_role`: a copied `role` would mask a disagreeing nested label.
        data["assigned_role"] = role.into();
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

    /// The valid warm result among the messages after the task result (seq `order`),
    /// from `latest` back, that replaces `reviewed`; `None` when none does.
    async fn past_chat(
        &mut self,
        latest: Value,
        reviewed: RoleReview,
        order: u64,
        reader: &dyn RoleResultReader,
    ) -> Result<Option<(String, Value)>, ArchonError> {
        assert!(order > 0, "a task result has an event sequence");
        let mut later = Vec::new();
        let mut message = latest;
        while let Some(seq) = event_order(&message).filter(|&seq| seq > order) {
            later.push(message);
            let Some(older) = self.next().await? else {
                break;
            };
            let older_seq = event_order(&older);
            assert!(
                older_seq.is_none_or(|older| older < seq),
                "messages walk newest first"
            );
            message = older;
        }
        later.reverse();
        chain(reviewed, &later, reader).await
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
// Only top-level prose ends a result: a tail in a fence, a quote or a list item is an example.
fn warm_role_result(summary: &str, assigned_role: Option<&str>) -> Result<Value, ArchonError> {
    let tail: Vec<(LineKind, &str)> = markdown_lines(summary)
        .filter(|(_, line)| !line.trim().is_empty())
        .collect();
    let mut lines = tail
        .iter()
        .rev()
        .map(|&(kind, line)| (kind == LineKind::Prose).then_some(line.trim()));
    let verdict = lines
        .next()
        .flatten()
        .filter(|line| line.starts_with("VERDICT:"));
    let raw = lines
        .next()
        .flatten()
        .and_then(|line| line.strip_prefix("Review result: "))
        .map(str::trim);
    let Some(raw) = raw.filter(|_| verdict.is_some() && !ambiguous_verdict(summary)) else {
        return Err(ArchonError::Protocol(
            "warm reviewer must supply the fixed range and findings in a Review result line".into(),
        ));
    };
    let mut data: Value = serde_json::from_str(raw)
        .map_err(|err| ArchonError::Protocol(format!("invalid warm review result: {err}")))?;
    // The daemon's reader judges the outcome and findings; a warm range needs both ends.
    if !data.is_object() || !data["base"].is_string() || !data["head"].is_string() {
        return Err(ArchonError::Protocol(
            "a warm review result names its base and head".into(),
        ));
    }
    // A record is lifted only if every verdict line agrees: a reader may decide by the last.
    if !verdict_lines_agree(summary, &data) {
        return Err(ArchonError::Protocol(
            "a verdict line disagrees with the Review result, so it is restated".into(),
        ));
    }
    let fields = data.as_object_mut().expect("checked to be an object");
    fields.remove("assigned_range");
    fields.remove("assigned_role");
    if let Some(role) = assigned_role {
        assert!(!role.is_empty(), "an assigned warm role is non-empty");
        fields.insert("assigned_role".into(), role.into());
    }
    Ok(data)
}

#[cfg(test)]
mod corpus_tests;
#[cfg(test)]
mod tests;
