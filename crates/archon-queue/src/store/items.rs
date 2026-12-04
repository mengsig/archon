//! Queue items, their dependencies and their state transitions.

use std::collections::BTreeSet;

use archon_core::Timestamp;
use archon_core::autonomy::AutonomyPatch;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId, RepoId};
use archon_core::intent::IntentBinding;
use archon_core::model::{ModelPlan, ModelPlanDraft};
use archon_core::protocol::ItemQuery;
use archon_core::pull_request::OntoTarget;
use archon_core::queue::{QueueItem, QueueState};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use super::codec::{SqlContext, from_json, priority_rank, sql_limit, to_json, ts, write_tx};
use super::repos;

pub(super) const DEFAULT_LIST_LIMIT: usize = 50;

/// What an enqueue asked for, before archond resolved and filled it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Asked {
    /// The autonomy knobs it named.
    pub autonomy: AutonomyPatch,
    /// Its `model_plan` as sent: routing may fill the rest otherwise on a retry.
    pub model_plan: ModelPlanDraft,
    /// Whether enqueue inherited the effective intent from its target.
    pub inherited_intent: bool,
}

impl Asked {
    /// An insert that asked for every knob and the whole plan of `item`.
    pub fn everything(item: &QueueItem) -> Self {
        Self {
            autonomy: AutonomyPatch::from(item.autonomy),
            model_plan: item.model_plan.plan().clone().into(),
            inherited_intent: false,
        }
    }
}

/// The fields an enqueue request decides. Two enqueues with the same
/// idempotency key are "the same request" when these agree. `origin` only
/// when set, so fingerprints stored before it existed still match.
fn request_value(item: &QueueItem, asked: &Asked) -> serde_json::Value {
    let mut value = serde_json::json!({
        "repo": item.repo,
        "pipeline": item.pipeline,
        "title": item.title,
        "brief": item.brief,
        "priority": item.priority,
        "dependencies": item.dependencies,
        "tags": item.tags,
        "asked_plan": asked.model_plan,
        "budget_usd": item.budget_usd,
        "autonomy": item.autonomy,
    });
    // Omit empty overrides so fingerprints written before this field still match.
    if !item.stage_timeouts.is_empty() {
        value["stage_timeouts"] = serde_json::json!(item.stage_timeouts);
    }
    if let Some(deadline) = &item.deadline {
        value["deadline"] = serde_json::json!(deadline);
    }
    if let Some(supersedes) = &item.supersedes {
        value["supersedes"] = serde_json::json!(supersedes);
    }
    if let Some(intent) = &item.intent {
        value["intent"] = serde_json::json!(intent);
        value["inherited_intent"] = asked.inherited_intent.into();
    }
    if let archon_core::brief::BriefSource::RequestExcerpt { text } = &item.scope.source {
        value["request_excerpt"] = serde_json::json!(text);
    }
    if let Some(origin) = &item.origin {
        value["origin"] = serde_json::json!(origin);
    }
    if let Some(reasons) = &item.model_reasons {
        value["model_reasons"] = serde_json::json!(reasons);
    }
    // The target as asked: what it resolved to may move between retries.
    if let Some(onto) = &item.onto {
        value["onto"] = serde_json::json!(onto.target);
    }
    value
}

pub(super) fn load(conn: &Connection, id: &QueueItemId) -> Result<QueueItem, ArchonError> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM items WHERE id = ?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .ctx("read item")?;
    let data = data.ok_or_else(|| ArchonError::NotFound(format!("queue item {id}")))?;
    let item: QueueItem = from_json(&data, "queue item")?;
    debug_assert_eq!(&item.id, id, "item row {id} holds another item");
    Ok(item)
}

fn exists(conn: &Connection, id: &QueueItemId) -> Result<bool, ArchonError> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM items WHERE id = ?1)",
        [id.as_str()],
        |row| row.get(0),
    )
    .ctx("look up item")
}

/// Dependencies are distinct, exist, and adding them keeps the graph
/// acyclic: `id` must not be reachable from any of them.
fn check_dependencies(
    conn: &Connection,
    id: &QueueItemId,
    deps: &[QueueItemId],
) -> Result<(), ArchonError> {
    let mut seen = BTreeSet::new();
    for dep in deps {
        if dep == id {
            return Err(ArchonError::Invalid(format!(
                "item {id} cannot depend on itself"
            )));
        }
        if !seen.insert(dep) {
            return Err(ArchonError::Invalid(format!(
                "dependency {dep} is listed twice"
            )));
        }
        if !exists(conn, dep)? {
            return Err(ArchonError::NotFound(format!("dependency {dep}")));
        }
        let cycle: bool = conn
            .query_row(
                "WITH RECURSIVE reach (id) AS (
                     SELECT ?1
                     UNION
                     SELECT d.depends_on FROM item_deps d JOIN reach r ON d.item = r.id
                 )
                 SELECT EXISTS (SELECT 1 FROM reach WHERE id = ?2)",
                params![dep.as_str(), id.as_str()],
                |row| row.get(0),
            )
            .ctx("check dependency cycle")?;
        if cycle {
            return Err(ArchonError::Invalid(format!(
                "depending on {dep} would create a cycle: {dep} already depends on {id}"
            )));
        }
    }
    Ok(())
}

fn replace_deps(conn: &Connection, item: &QueueItem) -> Result<(), ArchonError> {
    conn.execute("DELETE FROM item_deps WHERE item = ?1", [item.id.as_str()])
        .ctx("clear dependencies")?;
    let mut stmt = conn
        .prepare_cached("INSERT INTO item_deps (item, depends_on) VALUES (?1, ?2)")
        .ctx("prepare dependency insert")?;
    for dep in &item.dependencies {
        stmt.execute(params![item.id.as_str(), dep.as_str()])
            .ctx("insert dependency")?;
    }
    Ok(())
}

/// `item` as it is stored: plan origins that do not describe its plan, such
/// as those a clone kept from the item it was cloned from, become
/// unattributed, and every plan key recorded for sizing is sized from the
/// title, brief, tags and review level the item is stored with.
fn as_stored(item: &QueueItem) -> std::borrow::Cow<'_, QueueItem> {
    let mut item = attributed(item);
    if item.model_plan.has_unsized() {
        let settled = item.to_mut().settle_sizing(archon_core::now());
        assert!(settled, "a plan with keys to size was sized");
    }
    debug_assert!(
        !item.model_plan.has_unsized(),
        "no stored plan awaits sizing"
    );
    item
}

fn attributed(item: &QueueItem) -> std::borrow::Cow<'_, QueueItem> {
    let Some(plan) = item.model_plan.reconciled(&item.id) else {
        return std::borrow::Cow::Borrowed(item);
    };
    let fault = item.model_plan.fault(&item.id);
    tracing::error!(item = %item.id, ?fault, "plan origins no writer accounted for are stored as unattributed");
    debug_assert!(fault.is_none(), "item {}: {fault:?}", item.id);
    assert!(plan.fault(&item.id).is_none(), "reconciled origins fit");
    std::borrow::Cow::Owned(QueueItem {
        model_plan: plan,
        ..item.clone()
    })
}

/// What [`Store::plan_field_count`](super::Store::plan_field_count) found in the unfinished items.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PlanFieldCount {
    /// Fields no writer accounted for.
    pub unattributed: usize,
    /// Fields stored before origins were recorded.
    pub legacy: usize,
    /// Rows that do not decode as an item, so their fields are in neither count.
    pub unreadable: usize,
}

/// A row of an unfinished item as the item it holds; why not, when its data
/// does not decode or holds an item in another state than its column says.
fn unfinished_item(row: &rusqlite::Row<'_>) -> Result<QueueItem, String> {
    let state = row
        .get_ref(1)
        .map(|state| state.as_str().map(str::to_owned));
    let data = row.get_ref(2).map(|data| data.as_str().map(str::to_owned));
    let (Ok(Ok(state)), Ok(Ok(data))) = (&state, &data) else {
        return Err(format!("state {state:?}, data {data:?}"));
    };
    let item: QueueItem = serde_json::from_str(data).map_err(|e| e.to_string())?;
    if item.state.kind() != state {
        let held = item.state.kind();
        return Err(format!("the row is {state} and its item is {held}"));
    }
    Ok(item)
}

/// The plan fields of every unfinished item that read as unattributed or as
/// legacy, by the rules an item read uses. A row that does not decode is
/// counted, never fatal.
pub(super) fn plan_field_count(conn: &Connection) -> Result<PlanFieldCount, ArchonError> {
    let unfinished =
        "SELECT id, state, data FROM items WHERE state NOT IN ('succeeded', 'failed', 'cancelled')";
    let mut stmt = conn.prepare(unfinished).ctx("prepare plan field count")?;
    let mut rows = stmt.query([]).ctx("count plan fields")?;
    let mut count = PlanFieldCount::default();
    while let Some(row) = rows.next().ctx("read item for plan field count")? {
        match unfinished_item(row) {
            Ok(item) => {
                count.unattributed += item.model_plan.unattributed_fields(&item.id);
                count.legacy += item.model_plan.legacy_fields(&item.id);
            }
            Err(error) => {
                let id = row.get_ref(0).map(|id| id.as_str().map(str::to_owned));
                tracing::error!(item = ?id, %error, "an item row does not decode; its plan fields are not counted");
                count.unreadable += 1;
            }
        }
    }
    Ok(count)
}

/// Rewrites every derived column from `item`, so columns and `data` agree.
pub(super) fn write_columns(conn: &Connection, item: &QueueItem) -> Result<(), ArchonError> {
    let item = &*as_stored(item);
    let changed = conn
        .execute(
            "UPDATE items SET repo = ?2, pipeline = ?3, priority = ?4, state = ?5, tags = ?6,
                              created_at = ?7, updated_at = ?8, data = ?9, initiative_id = ?10
             WHERE id = ?1",
            params![
                item.id.as_str(),
                item.repo.as_ref().map(|r| r.as_str()),
                item.pipeline,
                priority_rank(item.priority),
                item.state.kind(),
                to_json(&item.tags, "tags")?,
                ts(&item.created_at),
                ts(&item.updated_at),
                to_json(item, "queue item")?,
                item.initiative.as_ref().map(|i| i.as_str()),
            ],
        )
        .ctx("write item")?;
    if changed != 1 {
        return Err(ArchonError::NotFound(format!("queue item {}", item.id)));
    }
    Ok(())
}

fn find_by_key(conn: &Connection, key: &str) -> Result<Option<(QueueItemId, String)>, ArchonError> {
    conn.query_row(
        "SELECT id, request FROM items WHERE idempotency_key = ?1",
        [key],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )
    .optional()
    .ctx("look up idempotency key")?
    .map(|(id, request)| Ok((QueueItemId::parse(&id)?, request)))
    .transpose()
}

pub(super) fn by_key(conn: &Connection, key: &str) -> Result<Option<QueueItem>, ArchonError> {
    let Some((id, _)) = find_by_key(conn, key)? else {
        return Ok(None);
    };
    let item = load(conn, &id)?;
    assert_eq!(item.id, id, "load reads the item asked for");
    Ok(Some(item))
}

/// Stored inputs needed to compare a keyed enqueue before resolving live targets or models.
#[derive(Debug)]
pub struct EnqueueReplay {
    pub item: QueueItemId,
    pub intent: Option<IntentBinding>,
    pub legacy_plan: Option<ModelPlan>,
}

pub(super) fn enqueue_replay(
    conn: &Connection,
    key: &str,
    target: Option<&OntoTarget>,
) -> Result<Option<EnqueueReplay>, ArchonError> {
    assert!(!key.trim().is_empty(), "a replay needs a key");
    let Some((item, stored)) = find_by_key(conn, key)? else {
        return Ok(None);
    };
    let request: serde_json::Value = from_json(&stored, "enqueue request")?;
    let asked = request.get("onto");
    if asked != target.map(serde_json::to_value).transpose()?.as_ref() {
        return Err(different_request(key, &item));
    }
    let intent = request
        .get("intent")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?;
    let legacy_plan = request
        .get("model_plan")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?;
    Ok(Some(EnqueueReplay {
        item,
        intent,
        legacy_plan,
    }))
}

fn validate_new(item: &QueueItem, key: Option<&str>) -> Result<(), ArchonError> {
    if item.state != QueueState::Queued {
        return Err(ArchonError::Invalid(format!(
            "a new item must be queued, not {}",
            item.state.kind()
        )));
    }
    if item.pipeline.trim().is_empty() || item.title.trim().is_empty() {
        return Err(ArchonError::Invalid(
            "an item needs a pipeline and a title".into(),
        ));
    }
    if key.is_some_and(|k| k.trim().is_empty()) {
        return Err(ArchonError::Invalid("idempotency key is empty".into()));
    }
    Ok(())
}

/// Refuse `key` reused for a different request. A fingerprint without
/// `autonomy` predates the knobs (store migration 3): it matches a retry
/// that asks for no knob and agrees on every other field. One with a filled
/// `model_plan` predates `asked_plan` and matches a retry that fills it alike.
fn check_replay(
    key: &str,
    (first, mut stored): (&QueueItemId, serde_json::Value),
    item: &QueueItem,
    mut request: serde_json::Value,
    Asked {
        autonomy: asked,
        model_plan: asked_plan,
        ..
    }: &Asked,
) -> Result<(), ArchonError> {
    let Some(stored_fields) = stored.as_object_mut() else {
        return Err(ArchonError::Store(format!(
            "enqueue request of {first} is not a JSON object"
        )));
    };
    // Earlier adoptions cached the resolved PR beside the immutable request.
    stored_fields.remove("frozen_onto");
    let fields = request
        .as_object_mut()
        .expect("request_value builds an object");
    // Older fingerprints compare the effective binding, without recording its source.
    if !stored_fields.contains_key("inherited_intent") {
        fields.remove("inherited_intent");
    }
    if let Some(stored_plan) = stored_fields.get("model_plan") {
        assert!(
            fields.remove("asked_plan").is_some(),
            "request_value has asked_plan"
        );
        // That store kept a named model as asked; the plan now holds its canonical id.
        let as_asked = serde_json::json!(plan_as_asked(item.model_plan.plan(), asked_plan));
        let filled = match *stored_plan == as_asked {
            true => as_asked,
            false => serde_json::json!(item.model_plan.plan()),
        };
        fields.insert("model_plan".into(), filled);
    }
    let legacy = !stored_fields.contains_key("autonomy");
    if legacy {
        assert!(
            fields.remove("autonomy").is_some(),
            "request_value has autonomy"
        );
    }
    if stored != request {
        return Err(different_request(key, first));
    }
    if legacy && !asked.is_empty() {
        return Err(ArchonError::Invalid(format!(
            "idempotency key {key:?} was used before autonomy knobs existed ({first}); \
             a retry of that request asks for none, not {}",
            asked.describe()
        )));
    }
    Ok(())
}

/// `plan` with each model the request named put back as it was `asked`: the
/// plan a store from before canonical ids filled for the same request.
fn plan_as_asked(plan: &ModelPlan, asked: &ModelPlanDraft) -> ModelPlan {
    let mut named = plan.clone();
    for (key, drafts) in &asked.0 {
        let Some(choices) = named.0.get_mut(key) else {
            continue;
        };
        for (choice, draft) in choices.iter_mut().zip(drafts) {
            if let Some(model) = &draft.model {
                choice.model = model.clone();
            }
        }
    }
    assert_eq!(named.0.len(), plan.0.len(), "only models are put back");
    assert!(named.0.keys().eq(plan.0.keys()), "no key is added or lost");
    named
}

fn different_request(key: &str, first: &QueueItemId) -> ArchonError {
    ArchonError::Invalid(format!(
        "idempotency key {key:?} was already used for a different request ({first})"
    ))
}

/// The item an earlier enqueue stored under `key` when `item` asks for the
/// same request, without inserting; `None` when the key is unused. A
/// fingerprint that filled `model_plan` is matched by `item`'s filled plan,
/// so it gives `None` while that plan is still unfilled.
pub(super) fn replayed(
    conn: &Connection,
    item: &QueueItem,
    key: &str,
    (asked, target): (&Asked, Option<&OntoTarget>),
) -> Result<Option<QueueItem>, ArchonError> {
    assert!(!key.trim().is_empty(), "a replay needs a key");
    let Some((first, stored)) = find_by_key(conn, key)? else {
        return Ok(None);
    };
    let stored: serde_json::Value = from_json(&stored, "enqueue request")?;
    let filled = !item.model_plan.plan().0.is_empty();
    if stored.get("model_plan").is_some() && !filled {
        return Ok(None);
    }
    // As the request filled it, before sizing, as an insert under the key compares it.
    let item = &*attributed(item);
    let mut request = request_value(item, asked);
    if let Some(target) = target {
        assert!(
            item.onto.is_none(),
            "a target supplied separately has no frozen pull request"
        );
        request["onto"] = serde_json::json!(target);
    }
    check_replay(key, (&first, stored), item, request, asked)?;
    load(conn, &first).map(Some)
}

/// The plan a fingerprint from before `asked_plan` filled for `key`; `None`
/// when the key is unused or its fingerprint keeps the request as asked.
pub(super) fn legacy_plan(conn: &Connection, key: &str) -> Result<Option<ModelPlan>, ArchonError> {
    assert!(!key.trim().is_empty(), "a replay needs a key");
    let Some((first, stored)) = find_by_key(conn, key)? else {
        return Ok(None);
    };
    let stored: serde_json::Value = from_json(&stored, "enqueue request")?;
    let Some(plan) = stored.get("model_plan") else {
        return Ok(None);
    };
    let plan: ModelPlan = serde_json::from_value(plan.clone()).map_err(|e| {
        ArchonError::Corrupt(format!("decode the stored model_plan of {first}: {e}"))
    })?;
    Ok(Some(plan))
}

/// `asked` is what the enqueue named, before resolution.
pub(super) fn insert(
    conn: &mut Connection,
    item: &QueueItem,
    key: Option<&str>,
    asked: &Asked,
) -> Result<QueueItem, ArchonError> {
    let tx = write_tx(conn)?;
    let stored = insert_in(&tx, item, key, asked)?;
    tx.commit().ctx("commit item")?;
    Ok(stored)
}

pub(super) fn insert_in(
    tx: &Connection,
    item: &QueueItem,
    key: Option<&str>,
    asked: &Asked,
) -> Result<QueueItem, ArchonError> {
    insert_requested_in(tx, item, key, asked, request_value(item, asked))
}

/// [`insert_in`] for an item asked `onto` the branch `target` names, which
/// stores no `onto` record: its fingerprint keeps the target as asked.
pub(super) fn insert_onto_in(
    tx: &Connection,
    item: &QueueItem,
    key: Option<&str>,
    asked: &Asked,
    target: &OntoTarget,
) -> Result<QueueItem, ArchonError> {
    assert!(item.onto.is_none(), "no pull request to deliver into");
    let mut request = request_value(item, asked);
    request["onto"] = serde_json::json!(target);
    insert_requested_in(tx, item, key, asked, request)
}

fn insert_requested_in(
    tx: &Connection,
    item: &QueueItem,
    key: Option<&str>,
    asked: &Asked,
    request: serde_json::Value,
) -> Result<QueueItem, ArchonError> {
    validate_new(item, key)?;
    assert_eq!(item.state, QueueState::Queued);
    assert!(
        !tx.is_autocommit(),
        "item insertion belongs to a transaction"
    );
    if let Some(key) = key
        && let Some((first, stored)) = find_by_key(tx, key)?
    {
        // As the request filled it, before sizing: a fingerprint of 1.6.3 holds that plan.
        let asked_item = &*attributed(item);
        let stored: serde_json::Value = from_json(&stored, "enqueue request")?;
        check_replay(key, (&first, stored), asked_item, request, asked)?;
        return load(tx, &first);
    }
    let mut stored = as_stored(item).into_owned();
    check_identity(tx, &stored)?;
    stored.supersedes = supersedes(tx, &stored)?;
    let item = &stored;
    check_dependencies(tx, &item.id, &item.dependencies)?;
    tx.execute(
        "INSERT INTO items (id, repo, pipeline, priority, state, tags, idempotency_key,
                            request, created_at, updated_at, data, initiative_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            item.id.as_str(),
            item.repo.as_ref().map(|r| r.as_str()),
            item.pipeline,
            priority_rank(item.priority),
            item.state.kind(),
            to_json(&item.tags, "tags")?,
            key,
            to_json(&request, "enqueue request")?,
            ts(&item.created_at),
            ts(&item.updated_at),
            to_json(item, "queue item")?,
            item.initiative.as_ref().map(|i| i.as_str()),
        ],
    )
    .ctx("insert item")?;
    replace_deps(tx, item)?;
    super::changes::record_item(tx, item, None)?;
    super::changes::record_dependencies(tx, &item.id, &[], &item.dependencies)?;
    super::github_links::record_origin(tx, item)?;
    Ok(item.clone())
}

fn check_identity(tx: &Connection, item: &QueueItem) -> Result<(), ArchonError> {
    assert!(
        !tx.is_autocommit(),
        "identity is checked inside the insertion transaction"
    );
    if exists(tx, &item.id)? {
        return Err(ArchonError::Invalid(format!(
            "queue item {} already exists",
            item.id
        )));
    }
    if let Some(repo) = &item.repo
        && !repos::exists(tx, repo)?
    {
        return Err(ArchonError::NotFound(format!("repository {repo}")));
    }
    Ok(())
}

fn supersedes(conn: &Connection, item: &QueueItem) -> Result<Option<QueueItemId>, ArchonError> {
    assert!(
        !conn.is_autocommit(),
        "duplicate detection holds the write transaction"
    );
    if let Some(id) = &item.supersedes {
        let prior = load(conn, id)?;
        if item.repo.is_none() || prior.repo != item.repo {
            return Err(ArchonError::Invalid(
                "superseded item must belong to the same repository".into(),
            ));
        }
        return Ok(Some(id.clone()));
    }
    let Some(repo) = &item.repo else {
        return Ok(None);
    };
    let title = item.title.trim().to_lowercase();
    assert!(!title.is_empty(), "new items have a title");
    assert!(!item.pipeline.is_empty(), "new items name a pipeline");
    let mut stmt = conn
        .prepare(
            "SELECT id, CASE WHEN json_valid(data) THEN json_extract(data, '$.title') END, \
                    CASE WHEN json_valid(data) THEN json_extract(data, '$.brief') END \
             FROM items INDEXED BY items_by_duplicate_candidate \
             WHERE repo = ?1 AND pipeline = ?2 AND state != 'succeeded' ORDER BY seq DESC",
        )
        .ctx("prepare near-duplicate lookup")?;
    let mut rows = stmt
        .query([repo.as_str(), item.pipeline.as_str()])
        .ctx("find near-duplicate items")?;
    while let Some(row) = rows.next().ctx("read near-duplicate candidate")? {
        let prior: String = row.get(1).ctx("read candidate title")?;
        if strsim::normalized_levenshtein(&title, &prior.trim().to_lowercase()) < 0.9 {
            continue;
        }
        let brief: Option<String> = row.get(2).ctx("read candidate brief")?;
        if same_substance(&item.brief, brief.as_deref().unwrap_or_default()) {
            let id: String = row.get(0).ctx("read candidate id")?;
            return Ok(Some(QueueItemId::parse(&id)?));
        }
    }
    Ok(None)
}

/// Whether two briefs ask for the same work: they share a word, and at least
/// 80% of their distinct words. A similar title alone never links two items.
fn same_substance(brief: &str, prior: &str) -> bool {
    let words = |text: &str| -> std::collections::BTreeSet<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let (ours, theirs) = (words(brief), words(prior));
    let union = ours.union(&theirs).count();
    let shared = ours.intersection(&theirs).count();
    assert!(shared <= union, "an intersection is within its union");
    // Briefs without words share no substance either.
    shared > 0 && shared * 5 >= union * 4
}

/// `Running` names the item's live run; `Succeeded` and `Failed` name one
/// of its runs. Re-queueing and settling require that no run of the item is
/// still live: a live run is finished together with its item by
/// `runs::finish`, so an item never outlives or strands its run.
fn check_run_refs(
    conn: &Connection,
    id: &QueueItemId,
    next: &QueueState,
) -> Result<(), ArchonError> {
    let live = super::runs::active_run_of(conn, id)?;
    let named: Option<&PipelineRunId> = match next {
        QueueState::Running { run } => {
            if live.as_ref() != Some(run) {
                return Err(ArchonError::Invalid(format!(
                    "run {run} is not the live run of item {id}"
                )));
            }
            None
        }
        QueueState::Succeeded { run, .. } => Some(run),
        QueueState::Failed { run, .. } => run.as_ref(),
        QueueState::Queued => {
            if let Some(live) = live {
                return Err(ArchonError::InvalidTransition(format!(
                    "item {id} cannot be re-queued while its run {live} is still active"
                )));
            }
            None
        }
        _ => None,
    };
    if next.is_terminal()
        && let Some(live) = live
    {
        return Err(ArchonError::InvalidTransition(format!(
            "item {id} cannot become {} while its run {live} is still active; \
             finish the run with finish_run",
            next.kind()
        )));
    }
    let Some(run) = named else {
        return Ok(());
    };
    let owner: Option<String> = conn
        .query_row(
            "SELECT item FROM runs WHERE id = ?1",
            [run.as_str()],
            |row| row.get(0),
        )
        .optional()
        .ctx("look up run")?;
    if owner.as_deref() != Some(id.as_str()) {
        return Err(ArchonError::Invalid(format!(
            "run {run} is not a run of item {id}"
        )));
    }
    Ok(())
}

pub(super) fn transition(
    conn: &mut Connection,
    id: &QueueItemId,
    next: QueueState,
    at: Timestamp,
    min_uses: u32,
) -> Result<QueueItem, ArchonError> {
    let tx = write_tx(conn)?;
    let item = transition_in(&tx, id, next, at, min_uses)?;
    tx.commit().ctx("commit item transition")?;
    Ok(item)
}

/// The checked transition inside the caller's write transaction.
pub(super) fn transition_in(
    tx: &Connection,
    id: &QueueItemId,
    next: QueueState,
    at: Timestamp,
    min_uses: u32,
) -> Result<QueueItem, ArchonError> {
    let mut item = load(tx, id)?;
    let before = item.state.clone();
    // Edge check first, in memory. A wall clock stepping back must not make
    // `updated_at` go backwards.
    item.transition(next, at.max(item.updated_at))?;
    debug_assert!(before.can_transition_to(&item.state));
    check_run_refs(tx, id, &item.state)?;
    write_columns(tx, &item)?;
    super::changes::record_item(tx, &item, Some(&before))?;
    if let QueueState::Succeeded { run, .. } = &before
        && item.state == QueueState::Queued
    {
        super::outcomes::correct(
            tx,
            run,
            archon_core::outcome::Correction::RetryAfterDone,
            min_uses,
        )?;
    }
    if before.is_terminal()
        && item.state == QueueState::Queued
        && let Some(initiative) = &item.initiative
    {
        super::initiatives::reopen_for_member_in(tx, initiative)?;
    }
    Ok(item)
}

/// Everything but the state (which goes through [`transition`]) and the
/// identity fields may change. Changed dependencies are re-validated.
pub(super) fn update(conn: &mut Connection, item: &QueueItem) -> Result<(), ArchonError> {
    update_with_kv(conn, item, &[])
}

pub(super) fn update_with_kv(
    conn: &mut Connection,
    item: &QueueItem,
    updates: &[(&str, &str)],
) -> Result<(), ArchonError> {
    let tx = write_tx(conn)?;
    update_in(&tx, item)?;
    for (key, value) in updates {
        super::settings::kv_set(&tx, key, value)?;
    }
    tx.commit().ctx("commit item update")
}

pub(super) fn update_in(tx: &Connection, item: &QueueItem) -> Result<(), ArchonError> {
    assert!(!tx.is_autocommit(), "item changes hold a write transaction");
    let stored = load(tx, &item.id)?;
    if stored.state != item.state {
        return Err(ArchonError::InvalidTransition(format!(
            "update_item cannot move {} from {} to {}; use transition_item",
            item.id,
            stored.state.kind(),
            item.state.kind()
        )));
    }
    if stored.initiative != item.initiative
        || stored.repo != item.repo
        || stored.pipeline != item.pipeline
        || stored.created_at != item.created_at
    {
        return Err(ArchonError::Invalid(format!(
            "the repository, pipeline and creation time of {} cannot change",
            item.id
        )));
    }
    if item.title.trim().is_empty() {
        return Err(ArchonError::Invalid("an item needs a title".into()));
    }
    let deps_changed = stored.dependencies != item.dependencies;
    if deps_changed {
        check_dependencies(tx, &item.id, &item.dependencies)?;
    }
    assert_eq!(stored.id, item.id, "an update keeps the item's identity");
    check_scope_update(&stored, item)?;
    write_columns(tx, item)?;
    if deps_changed {
        replace_deps(tx, item)?;
        super::changes::record_dependencies(
            tx,
            &item.id,
            &stored.dependencies,
            &item.dependencies,
        )?;
    }
    Ok(())
}

fn check_scope_update(stored: &QueueItem, item: &QueueItem) -> Result<(), ArchonError> {
    assert_eq!(stored.id, item.id);
    let unchanged_legacy =
        item.scope.version() == 1 && item.scope.source == archon_core::brief::BriefSource::Legacy;
    let keeps_source = unchanged_legacy
        || item.scope.original(&item.brief) == stored.scope.original(&stored.brief);
    if !keeps_source || !item.scope.keeps_history(&stored.scope) {
        return Err(ArchonError::InvalidTransition(format!(
            "item {} cannot replace its retained request or an earlier scope amendment",
            item.id
        )));
    }
    assert!(item.scope.version() >= stored.scope.version());
    if item.scope.version() > stored.scope.version() {
        archon_core::protocol::check_amendment_reply(item)?;
    }
    Ok(())
}

pub(super) fn requeue_in(
    tx: &Connection,
    id: &QueueItemId,
    at: Timestamp,
    min_uses: u32,
) -> Result<QueueItem, ArchonError> {
    assert!(!tx.is_autocommit(), "requeueing holds a write transaction");
    let queued = transition_in(tx, id, QueueState::Queued, at, min_uses)?;
    assert_eq!(queued.state, QueueState::Queued);
    for dependent in dependents(tx, id)? {
        let item = load(tx, &dependent)?;
        if !matches!(item.state, QueueState::Blocked { .. }) || item.state.is_model_pin_block() {
            continue;
        }
        let mut broken = false;
        for dep in &item.dependencies {
            broken |= matches!(
                load(tx, dep)?.state,
                QueueState::Failed { .. } | QueueState::Cancelled { .. }
            );
        }
        if !broken {
            transition_in(tx, &dependent, QueueState::Queued, at, min_uses)?;
        }
    }
    Ok(queued)
}

pub(super) fn dependents(
    conn: &Connection,
    id: &QueueItemId,
) -> Result<Vec<QueueItemId>, ArchonError> {
    if !exists(conn, id)? {
        return Err(ArchonError::NotFound(format!("queue item {id}")));
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT d.item FROM item_deps d JOIN items i ON i.id = d.item
             WHERE d.depends_on = ?1 ORDER BY i.seq",
        )
        .ctx("list dependents")?;
    let rows = stmt
        .query_map([id.as_str()], |row| row.get::<_, String>(0))
        .ctx("list dependents")?;
    let mut out = Vec::new();
    for raw in rows {
        out.push(QueueItemId::parse(&raw.ctx("read dependent")?)?);
    }
    Ok(out)
}

/// The repositories of items in state `kind`, each once; `None` stands for
/// items without one.
pub(super) fn repos_in_state(
    conn: &Connection,
    kind: &str,
) -> Result<Vec<Option<RepoId>>, ArchonError> {
    assert!(
        QueueState::KINDS.contains(&kind),
        "{kind:?} is not a queue state"
    );
    let mut stmt = conn
        .prepare_cached("SELECT DISTINCT repo FROM items WHERE state = ?1 ORDER BY repo")
        .ctx("list item repositories")?;
    let rows = stmt
        .query_map([kind], |row| row.get::<_, Option<String>>(0))
        .ctx("list item repositories")?;
    let mut out = Vec::new();
    for raw in rows {
        let raw = raw.ctx("read item repository")?;
        out.push(raw.as_deref().map(RepoId::parse).transpose()?);
    }
    debug_assert!(out.windows(2).all(|w| w[0] != w[1]), "distinct");
    Ok(out)
}

/// Crash recovery (ARCHITECTURE §16): `dispatching` items that have no live
/// run go back to `queued`. This edge exists only here, never in
/// `QueueState::can_transition_to`, because only a restart may take it.
pub(super) fn requeue_orphaned_dispatching(
    conn: &mut Connection,
    at: Timestamp,
) -> Result<Vec<QueueItemId>, ArchonError> {
    let tx = write_tx(conn)?;
    let ids: Vec<String> = {
        let mut stmt = tx
            .prepare(
                "SELECT id FROM items i WHERE state = 'dispatching'
                 AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.item = i.id AND r.terminal = 0)
                 ORDER BY seq",
            )
            .ctx("find orphaned dispatching items")?;
        let rows = stmt.query_map([], |row| row.get(0)).ctx("read orphans")?;
        rows.collect::<rusqlite::Result<_>>().ctx("read orphans")?
    };
    let mut requeued = Vec::with_capacity(ids.len());
    for raw in ids {
        let mut item = load(&tx, &QueueItemId::parse(&raw)?)?;
        if item.state != QueueState::Dispatching {
            return Err(ArchonError::Corrupt(format!(
                "item {} is indexed dispatching but its record says {}",
                item.id,
                item.state.kind()
            )));
        }
        item.state = QueueState::Queued;
        item.updated_at = at.max(item.updated_at);
        write_columns(&tx, &item)?;
        super::changes::record_item(&tx, &item, Some(&QueueState::Dispatching))?;
        requeued.push(item.id);
    }
    tx.commit().ctx("commit recovery")?;
    Ok(requeued)
}

pub(super) fn release_dispatching(
    conn: &mut Connection,
    id: &QueueItemId,
    at: Timestamp,
) -> Result<bool, ArchonError> {
    let tx = write_tx(conn)?;
    let mut item = load(&tx, id)?;
    if item.state != QueueState::Dispatching {
        return Ok(false);
    }
    let live: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE item = ?1 AND terminal = 0)",
            [id.as_str()],
            |row| row.get(0),
        )
        .ctx("check live runs before releasing dispatch")?;
    if live {
        return Err(ArchonError::InvalidTransition(format!(
            "cannot release {id}: it has a live run"
        )));
    }
    item.state = QueueState::Queued;
    item.updated_at = at.max(item.updated_at);
    write_columns(&tx, &item)?;
    super::changes::record_item(&tx, &item, Some(&QueueState::Dispatching))?;
    tx.commit().ctx("release dispatching item")?;
    assert_eq!(item.state, QueueState::Queued);
    Ok(true)
}

fn query_filters(
    conn: &Connection,
    query: &ItemQuery,
) -> Result<(String, Vec<Value>), ArchonError> {
    let mut clauses = Vec::new();
    let mut args: Vec<Value> = Vec::new();
    if !query.states.is_empty() {
        for state in &query.states {
            if !QueueState::KINDS.contains(&state.as_str()) {
                return Err(ArchonError::Invalid(format!(
                    "unknown state {state:?}; expected one of {}",
                    QueueState::KINDS.join(", ")
                )));
            }
            args.push(Value::Text(state.clone()));
        }
        let marks = vec!["?"; query.states.len()].join(", ");
        clauses.push(format!("state IN ({marks})"));
    }
    if let Some(reference) = &query.repo {
        let repo = repos::find(conn, reference)?;
        clauses.push("repo = ?".to_owned());
        args.push(Value::Text(repo.id.as_str().to_owned()));
    }
    if let Some(pipeline) = &query.pipeline {
        clauses.push("pipeline = ?".to_owned());
        args.push(Value::Text(pipeline.clone()));
    }
    if let Some(tag) = &query.tag {
        clauses.push("EXISTS (SELECT 1 FROM json_each(items.tags) WHERE value = ?)".to_owned());
        args.push(Value::Text(tag.clone()));
    }
    history_filters(query, &mut clauses, &mut args)?;
    let filter = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    Ok((filter, args))
}

/// The longest `text` filter, in characters.
const MAX_TEXT_FILTER_CHARS: usize = 200;

/// The protocol 24 filters (feature `item_filters`): a window on
/// `updated_at`, and `text` found in the title or brief, ignoring ASCII case.
fn history_filters(
    query: &ItemQuery,
    clauses: &mut Vec<String>,
    args: &mut Vec<Value>,
) -> Result<(), ArchonError> {
    if let (Some(since), Some(before)) = (&query.updated_since, &query.before)
        && since >= before
    {
        return Err(ArchonError::Invalid(format!(
            "updated_since {since} must be earlier than before {before}"
        )));
    }
    if let Some(since) = &query.updated_since {
        clauses.push("updated_at >= ?".to_owned());
        args.push(Value::Text(ts(since)));
    }
    if let Some(before) = &query.before {
        clauses.push("updated_at < ?".to_owned());
        args.push(Value::Text(ts(before)));
    }
    let Some(text) = &query.text else {
        return Ok(());
    };
    let chars = text.chars().count();
    if !(1..=MAX_TEXT_FILTER_CHARS).contains(&chars) {
        return Err(ArchonError::Invalid(format!(
            "a text filter is 1 to {MAX_TEXT_FILTER_CHARS} characters, not {chars}"
        )));
    }
    let pattern = like_pattern(text);
    clauses.push(
        "(json_extract(data, '$.title') LIKE ? ESCAPE '\\' \
          OR json_extract(data, '$.brief') LIKE ? ESCAPE '\\')"
            .to_owned(),
    );
    args.push(Value::Text(pattern.clone()));
    args.push(Value::Text(pattern));
    Ok(())
}

/// `%text%` with LIKE's own characters escaped, so `text` matches literally.
fn like_pattern(text: &str) -> String {
    let mut pattern = String::with_capacity(text.len() + 2);
    pattern.push('%');
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    debug_assert!(pattern.len() >= text.len() + 2);
    pattern
}

/// Newest first; `limit` defaults to [`DEFAULT_LIST_LIMIT`].
pub(super) fn list(conn: &Connection, query: &ItemQuery) -> Result<Vec<QueueItem>, ArchonError> {
    let limit = query.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    if limit == 0 {
        return Err(ArchonError::Invalid("limit must be at least 1".into()));
    }
    let (filter, mut args) = query_filters(conn, query)?;
    args.push(Value::Integer(sql_limit(limit)));
    let sql = format!("SELECT data FROM items {filter} ORDER BY seq DESC LIMIT ?");
    let mut stmt = conn.prepare(&sql).ctx("list items")?;
    let rows = stmt
        .query_map(params_from_iter(args), |row| row.get::<_, String>(0))
        .ctx("list items")?;
    let mut items = Vec::new();
    for data in rows {
        items.push(from_json(&data.ctx("read item")?, "queue item")?);
    }
    debug_assert!(items.len() <= limit);
    Ok(items)
}

/// Items whose id starts with `prefix` (`qi_` and upper-case ULID
/// characters, as [`archon_core::id::queue_item_prefix`] makes it), oldest
/// first, at most `limit`.
pub(super) fn with_id_prefix(
    conn: &Connection,
    prefix: &str,
    limit: usize,
) -> Result<Vec<QueueItem>, ArchonError> {
    assert!(limit > 0, "a prefix lookup returns something");
    assert!(
        prefix.starts_with("qi_") && prefix[3..].bytes().all(|b| b.is_ascii_alphanumeric()),
        "prefix {prefix:?} is checked before the lookup"
    );
    // '~' sorts after every id character, so this range is exactly the ids
    // that start with `prefix`, and the id index serves it.
    let end = format!("{prefix}~");
    let mut stmt = conn
        .prepare("SELECT data FROM items WHERE id >= ?1 AND id < ?2 ORDER BY id LIMIT ?3")
        .ctx("find items by id prefix")?;
    let rows = stmt
        .query_map(params![prefix, end, sql_limit(limit)], |row| {
            row.get::<_, String>(0)
        })
        .ctx("find items by id prefix")?;
    let mut items: Vec<QueueItem> = Vec::new();
    for data in rows {
        items.push(from_json(&data.ctx("read item")?, "queue item")?);
    }
    debug_assert!(items.iter().all(|i| i.id.as_str().starts_with(prefix)));
    Ok(items)
}
