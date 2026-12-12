//! Bounded lessons, operator precedence, stable use snapshots and outcome scoring.
mod consolidation;
mod holdout;
mod provenance;
mod prune;
mod scoring;
mod selection;

use super::Store;
use super::codec::{SqlContext, from_json, to_json, ts};
use archon_core::error::ArchonError;
use archon_core::id::{LessonId, RepoId};
use archon_core::lesson::{Lesson, LessonPatch, LessonQuery, LessonSource, LessonState};
pub(super) use holdout::lift as holdout_lift;
use rusqlite::{Connection, OptionalExtension, params};
pub(super) use scoring::{rescore_failed_runs, score_run};

/// Active and proposed lessons a repository (or the global scope) may hold.
const MAX_SCOPE_LESSONS: usize = 100;
/// Proposed lessons distillation may leave in a scope, so it never fills one.
const MAX_SCOPE_PROPOSED: usize = 40;
/// Slots distillation never takes, kept for the orchestrator and operator.
const DISTILLATION_RESERVE: usize = 10;

impl Store {
    pub fn lesson(&self, id: &LessonId) -> Result<Lesson, ArchonError> {
        load(&self.conn, id)
    }

    pub fn lessons(&self, query: &LessonQuery) -> Result<Vec<Lesson>, ArchonError> {
        let repo = query.repo.as_ref().map(|r| self.repo(r)).transpose()?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT data FROM lessons WHERE superseded_by IS NULL
            AND (?1 IS NULL OR repo=?1 OR repo IS NULL) AND (?2 IS NULL OR state=?2)
            AND (?3 IS NULL OR kind=?3) ORDER BY repo IS NULL,confidence DESC,id",
            )
            .ctx("prepare lessons")?;
        let rows = stmt
            .query_map(
                params![
                    repo.as_ref().map(|r| r.id.as_str()),
                    query.state.map(|s| s.as_str()),
                    query.kind.map(|k| k.as_str())
                ],
                |r| r.get::<_, String>(0),
            )
            .ctx("query lessons")?;
        rows.map(|r| from_json(&r.ctx("read lesson")?, "lesson"))
            .collect()
    }

    pub fn record_lesson(&self, lesson: Lesson) -> Result<Lesson, ArchonError> {
        require_enabled(self)?;
        let tx = self.conn.unchecked_transaction().ctx("begin lesson")?;
        let recorded = record_on(&tx, lesson)?;
        tx.commit().ctx("commit lesson")?;
        Ok(recorded)
    }

    /// Read the target and validate the operator's edit before any writes.
    pub fn prepare_lesson_edit(
        &self,
        id: &LessonId,
        patch: &LessonPatch,
    ) -> Result<Lesson, ArchonError> {
        require_enabled(self)?;
        if patch.is_empty() {
            return Err(ArchonError::Invalid("lesson patch is empty".into()));
        }
        let mut lesson = self.lesson(id)?;
        assert_eq!(&lesson.id, id, "read by its id");
        if let Some(text) = &patch.text {
            lesson.text = archon_core::lesson::sanitized_text(text)?;
        }
        if let Some(kind) = patch.kind {
            lesson.kind = kind;
        }
        if let Some(pinned) = patch.pinned {
            lesson.pinned = pinned;
        }
        if let Some(state) = patch.state {
            lesson.state = state;
            lesson.retirement = None;
        }
        Ok(lesson)
    }

    pub fn update_lesson(&self, id: &LessonId, patch: LessonPatch) -> Result<Lesson, ArchonError> {
        let tx = self.conn.unchecked_transaction().ctx("begin lesson edit")?;
        let reset = patch.text.is_some()
            || patch.kind.is_some()
            || patch.state == Some(LessonState::Active);
        let reactivated = patch.state.is_some_and(|s| s != LessonState::Retracted)
            && self.lesson(id)?.state == LessonState::Retracted;
        let mut lesson = self.prepare_lesson_edit(id, &patch)?;
        lesson.source = LessonSource::Operator;
        lesson.updated_at = archon_core::now();
        lesson.confirmed_at = Some(lesson.updated_at);
        lesson.confidence = 1.0;
        if reset {
            lesson.uses = 0;
            lesson.wins = 0;
            super::settings::kv_set(
                &tx,
                &format!("learning/lesson-epoch/{id}"),
                &ts(&lesson.updated_at),
            )?;
        }
        accept_rewrite(&tx, &lesson)?;
        merge_duplicates(&tx, &lesson)?;
        if reactivated {
            // After the rewrite and merges above, which may free slots of their own.
            let others: Vec<Lesson> = scoped(&tx, lesson.scope.repo.as_ref())?
                .into_iter()
                .filter(|l| l.id != *id)
                .collect();
            ensure_slot(&others)?;
        }
        write(&tx, &lesson)?;
        consolidation::consolidate(&tx, &lesson.scope)?;
        let lesson = load(&tx, id)?;
        assert_eq!(lesson.source, LessonSource::Operator);
        assert!(lesson.confirmed_at.is_some());
        tx.commit().ctx("commit lesson edit")?;
        Ok(lesson)
    }

    pub fn refresh_lessons(&self, at: archon_core::Timestamp) -> Result<(), ArchonError> {
        let config = self.learning_config()?;
        if !config.enabled {
            return Ok(());
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .ctx("begin lesson decay")?;
        for mut lesson in scoped_all(&tx)? {
            let previous = lesson.clone();
            // Counts cached by 1.4.6 still hold unscored uses as losses.
            scoring::recount(&tx, &mut lesson)?;
            scoring::refresh(&tx, &mut lesson, at, config.retire_min_uses)?;
            if lesson != previous {
                scoring::save_scored(&tx, previous.state, lesson, at)?;
            }
        }
        // After the loop: its lessons were read before, so consolidating
        // inside it would have them write back their old clusters.
        consolidation::consolidate_all(&tx)?;
        tx.commit().ctx("commit lesson decay")
    }
}

fn require_enabled(store: &Store) -> Result<(), ArchonError> {
    if !store.learning_config()?.enabled {
        return Err(ArchonError::Invalid("learning is disabled".into()));
    }
    Ok(())
}

fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn scoped(conn: &Connection, repo: Option<&RepoId>) -> Result<Vec<Lesson>, ArchonError> {
    let mut stmt = conn
        .prepare("SELECT data FROM lessons WHERE repo IS ?1 AND superseded_by IS NULL")
        .ctx("prepare scoped lessons")?;
    let rows = stmt
        .query_map([repo.map(RepoId::as_str)], |r| r.get::<_, String>(0))
        .ctx("query scoped lessons")?;
    rows.map(|r| from_json(&r.ctx("read scoped lesson")?, "lesson"))
        .collect()
}

fn scoped_all(conn: &Connection) -> Result<Vec<Lesson>, ArchonError> {
    let mut stmt = conn
        .prepare("SELECT data FROM lessons WHERE state='active' AND superseded_by IS NULL")
        .ctx("prepare active lessons")?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .ctx("query active lessons")?;
    rows.map(|r| from_json(&r.ctx("read active lesson")?, "lesson"))
        .collect()
}

fn load(conn: &Connection, id: &LessonId) -> Result<Lesson, ArchonError> {
    let raw: Option<String> = conn
        .query_row("SELECT data FROM lessons WHERE id=?1", [id.as_str()], |r| {
            r.get(0)
        })
        .optional()
        .ctx("read lesson")?;
    from_json(
        &raw.ok_or_else(|| ArchonError::NotFound(format!("lesson {id}")))?,
        "lesson",
    )
}

fn merge_duplicates(conn: &Connection, lesson: &Lesson) -> Result<(), ArchonError> {
    assert!(lesson.superseded_by.is_none());
    for mut other in scoped(conn, lesson.scope.repo.as_ref())? {
        if other.id == lesson.id
            || other.scope != lesson.scope
            || normalized(&other.text) != normalized(&lesson.text)
        {
            continue;
        }
        assert_ne!(other.id, lesson.id);
        other.superseded_by = Some(lesson.id.clone());
        other.state = LessonState::Retracted;
        write(conn, &other)?;
    }
    Ok(())
}

fn write(conn: &Connection, l: &Lesson) -> Result<(), ArchonError> {
    assert!(l.wins <= l.uses);
    assert!(l.confidence.is_finite() && (0.0..=1.0).contains(&l.confidence));
    assert!(l.refs.len() <= archon_core::lesson::MAX_LESSON_REFS);
    conn.execute("INSERT INTO lessons (id,repo,pipeline,kind,state,pinned,uses,wins,confidence,source,
        superseded_by,created_at,updated_at,confirmed_at,data,cluster)
        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
        ON CONFLICT(id) DO UPDATE SET kind=excluded.kind,state=excluded.state,pinned=excluded.pinned,
        uses=excluded.uses,wins=excluded.wins,confidence=excluded.confidence,source=excluded.source,
        superseded_by=excluded.superseded_by,updated_at=excluded.updated_at,
        confirmed_at=excluded.confirmed_at,data=excluded.data,cluster=excluded.cluster",
        params![l.id.as_str(),l.scope.repo.as_ref().map(RepoId::as_str),l.scope.pipeline,l.kind.as_str(),
            l.state.as_str(),l.pinned,l.uses,l.wins,l.confidence,l.source.as_str(),
            l.superseded_by.as_ref().map(LessonId::as_str),ts(&l.created_at),ts(&l.updated_at),
            l.confirmed_at.as_ref().map(ts),to_json(l,"lesson")?,
            l.cluster.as_ref().map(LessonId::as_str)]).ctx("write lesson")?;
    Ok(())
}

fn accept_rewrite(conn: &Connection, lesson: &Lesson) -> Result<(), ArchonError> {
    if lesson.state != LessonState::Active {
        return Ok(());
    }
    let Some(raw) = super::settings::kv_get(conn, &format!("learning/rewrite/{}", lesson.id))?
    else {
        return Ok(());
    };
    let mut old = load(conn, &LessonId::parse(&raw)?)?;
    assert_ne!(old.id, lesson.id);
    assert_eq!(old.scope.repo, lesson.scope.repo);
    if old.source == LessonSource::Operator || old.pinned {
        return Ok(());
    }
    old.state = LessonState::Retracted;
    old.superseded_by = Some(lesson.id.clone());
    write(conn, &old)
}

fn record_on(conn: &Connection, mut lesson: Lesson) -> Result<Lesson, ArchonError> {
    lesson.text = archon_core::lesson::sanitized_text(&lesson.text)?;
    record_provenance(conn, &mut lesson)?;
    let at = lesson.created_at;
    scoring::refresh_confidence(&mut lesson, at);
    let existing = scoped(conn, lesson.scope.repo.as_ref())?;
    let text = normalized(&lesson.text);
    if let Some(known) = existing
        .iter()
        .find(|l| l.scope == lesson.scope && normalized(&l.text) == text)
    {
        assert_eq!(known.scope, lesson.scope);
        if known.source == LessonSource::Operator || lesson.source != LessonSource::Operator {
            return reinforced(conn, known.clone(), lesson);
        }
        if known.state == LessonState::Retracted && lesson.state != LessonState::Retracted {
            ensure_slot(&existing)?;
        }
        let found = std::mem::take(&mut lesson.refs);
        lesson.add_refs(known.refs.iter().cloned().chain(found));
        lesson.id = known.id.clone();
        lesson.created_at = known.created_at;
        lesson.uses = known.uses;
        lesson.wins = known.wins;
        lesson.confidence = known.confidence;
        lesson.cluster = known.cluster.clone();
        if lesson.item.is_none() {
            lesson.item = known.item.clone();
            lesson.failure_class = known.failure_class;
        }
    } else if let Some(known) = consolidation::near_duplicate(&lesson, &existing) {
        if lesson.source == LessonSource::Operator {
            return Err(ArchonError::Invalid(format!(
                "lesson nearly duplicates {}; edit the existing lesson or clarify the new advice",
                known.id
            )));
        }
        return reinforced(conn, known.clone(), lesson);
    } else {
        ensure_slot(&existing)?;
    }
    assert!(lesson.wins <= lesson.uses);
    write(conn, &lesson)?;
    consolidation::consolidate(conn, &lesson.scope)?;
    load(conn, &lesson.id)
}

/// Refuses another active or proposed lesson in a scope holding `existing`.
fn ensure_slot(existing: &[Lesson]) -> Result<(), ArchonError> {
    let live = live_count(existing);
    assert!(live <= existing.len());
    if live < MAX_SCOPE_LESSONS {
        return Ok(());
    }
    Err(ArchonError::Invalid(format!(
        "lesson scope limit is {MAX_SCOPE_LESSONS} active or proposed lessons; \
         run `archon lessons prune --stale-proposed DAYS` or retract or edit lessons"
    )))
}

/// Lessons that hold a scope slot: retracted ones do not.
fn live_count(lessons: &[Lesson]) -> usize {
    lessons
        .iter()
        .filter(|l| l.state != LessonState::Retracted)
        .count()
}

/// Why distillation must skip `lesson`, when it would add a row to a scope
/// whose proposals reached their cap or whose free slots are only the reserve.
fn distillation_skip(conn: &Connection, lesson: &Lesson) -> Result<Option<String>, ArchonError> {
    assert_eq!(lesson.source, LessonSource::Distilled);
    let existing = scoped(conn, lesson.scope.repo.as_ref())?;
    let mut probe = lesson.clone();
    probe.text = archon_core::lesson::sanitized_text(&lesson.text)?;
    let text = normalized(&probe.text);
    let known = existing
        .iter()
        .any(|l| l.scope == probe.scope && normalized(&l.text) == text);
    if known || consolidation::near_duplicate(&probe, &existing).is_some() {
        return Ok(None);
    }
    let proposed = existing
        .iter()
        .filter(|l| l.state == LessonState::Proposed)
        .count();
    let live = live_count(&existing);
    assert!(proposed <= live);
    if proposed >= MAX_SCOPE_PROPOSED {
        return Ok(Some(format!(
            "the scope already holds {proposed} proposed lessons (cap {MAX_SCOPE_PROPOSED})"
        )));
    }
    if live + DISTILLATION_RESERVE >= MAX_SCOPE_LESSONS {
        return Ok(Some(format!(
            "the scope holds {live} of {MAX_SCOPE_LESSONS} active or proposed lessons; \
             the last {DISTILLATION_RESERVE} are kept for recorded lessons"
        )));
    }
    Ok(None)
}

/// The lesson a distilled rewrite replaces; `None` once pruning deleted it,
/// since a queued distillation may name a lesson pruned after it started.
fn rewrite_target(conn: &Connection, id: &LessonId) -> Result<Option<Lesson>, ArchonError> {
    match load(conn, id) {
        Ok(prior) if prior.id == *id => Ok(Some(prior)),
        Ok(prior) => Err(ArchonError::Store(format!(
            "lesson row {id} holds the data of {}",
            prior.id
        ))),
        Err(ArchonError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

fn record_provenance(conn: &Connection, lesson: &mut Lesson) -> Result<(), ArchonError> {
    let Some(item) = &lesson.item else {
        return Ok(());
    };
    let failure = provenance::failure_of_item(conn, item, lesson.scope.repo.as_ref())?;
    if lesson.source == LessonSource::Distilled
        && (lesson.scope.repo.is_none() || failure.is_none())
    {
        return Err(ArchonError::Invalid(format!(
            "distilled lesson source {item} must have a recorded failure in this repository"
        )));
    }
    let refs = provenance::of_item(conn, item)?;
    assert!(
        refs.iter()
            .any(|reference| reference.value == item.as_str())
    );
    lesson.failure_class = failure;
    lesson.add_refs(refs);
    assert!(lesson.refs.len() <= archon_core::lesson::MAX_LESSON_REFS);
    Ok(())
}

/// Repeated advice contributes evidence without changing the recorded advice.
fn reinforced(
    conn: &Connection,
    mut known: Lesson,
    incoming: Lesson,
) -> Result<Lesson, ArchonError> {
    let before = known.clone();
    assert_eq!(known.scope, incoming.scope);
    if known.failure_class.is_none() && (known.item.is_none() || known.item == incoming.item) {
        known.failure_class = incoming.failure_class;
        if known.failure_class.is_some() {
            known.item = incoming.item;
        }
    }
    known.add_refs(incoming.refs);
    assert_eq!(
        (&known.text, known.state, known.confidence),
        (&before.text, before.state, before.confidence)
    );
    if known != before {
        write(conn, &known)?;
    }
    Ok(known)
}

impl Store {
    /// Lessons, rewrites and the proposal outbox become visible in one commit.
    pub fn apply_distillation(
        &self,
        run: &archon_core::id::PipelineRunId,
        lessons: Vec<(Lesson, Option<LessonId>)>,
        proposal: Option<&serde_json::Value>,
    ) -> Result<(), ArchonError> {
        require_enabled(self)?;
        let key = format!("learning/applied/{run}");
        let tx = self
            .conn
            .unchecked_transaction()
            .ctx("begin distillation")?;
        if super::settings::kv_get(&tx, &key)?.is_some() {
            return Ok(());
        }
        assert!(lessons.len() <= 10);
        let source = archon_core::lesson::LessonRef {
            kind: archon_core::lesson::LessonRefKind::Run,
            value: run.to_string(),
        };
        for (mut lesson, mut replaces) in lessons {
            lesson.add_refs([source.clone()]);
            assert_eq!(lesson.state, LessonState::Proposed);
            assert_eq!(lesson.source, LessonSource::Distilled);
            let prior = replaces
                .as_ref()
                .map(|id| rewrite_target(&tx, id))
                .transpose()?
                .flatten();
            if prior.is_none()
                && let Some(id) = replaces.take()
            {
                tracing::info!(%run, lesson = %lesson.id, "distillation rewrites {id}, which was pruned; recording it as new");
            }
            if let Some(prior) = prior {
                if prior.scope.repo != lesson.scope.repo {
                    return Err(ArchonError::Invalid(
                        "a rewrite keeps its repository scope".into(),
                    ));
                }
                if prior.source == LessonSource::Operator || prior.pinned {
                    continue;
                }
            }
            if let Some(reason) = distillation_skip(&tx, &lesson)? {
                tracing::info!(%run, lesson = %lesson.id, "distillation skipped a lesson: {reason}");
                continue;
            }
            let proposed = lesson.id.clone();
            let recorded = record_on(&tx, lesson)?;
            if let Some(id) = replaces.filter(|_| recorded.id == proposed) {
                super::settings::kv_set(
                    &tx,
                    &format!("learning/rewrite/{}", recorded.id),
                    id.as_str(),
                )?;
            }
        }
        if let Some(proposal) = proposal {
            super::settings::kv_set(
                &tx,
                &format!("learning/proposal-pending/{run}"),
                &to_json(proposal, "proposal outbox")?,
            )?;
        }
        super::settings::kv_set(&tx, &key, "1")?;
        tx.commit().ctx("commit distillation")
    }
}

impl Store {
    pub fn lesson_why(
        &self,
        item: &archon_core::id::QueueItemId,
    ) -> Result<archon_core::lesson::LessonWhy, ArchonError> {
        let store = self;
        let runs = store.runs_for_item(item)?;
        let run = runs.last();
        let lessons = run
            .map(|r| store.used_lessons(&r.id))
            .transpose()?
            .unwrap_or_default();
        let frozen = run
            .map(|r| store.kv_get(&format!("learning/routing-run/{}", r.id)))
            .transpose()?
            .flatten();
        let routing = frozen
            .or(store.kv_get(&format!("learning/routing/{item}"))?)
            .map(|raw| {
                serde_json::from_str(&raw)
                    .map_err(|e| ArchonError::Store(format!("routing evidence: {e}")))
            })
            .transpose()?
            .unwrap_or_default();
        assert!(lessons.len() <= archon_core::lesson::CONTRACT_LESSONS);
        assert!(run.is_none_or(|r| r.item == *item));
        Ok(archon_core::lesson::LessonWhy {
            item: item.clone(),
            run: run.map(|r| r.id.clone()),
            lessons,
            routing,
        })
    }
}
