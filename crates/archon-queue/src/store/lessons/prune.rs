//! Operator pruning: delete retracted lessons and unused stale proposals.
//! A lesson a run used or held out keeps its evidence, so it is never pruned.
use super::super::Store;
use super::super::codec::{SqlContext, from_json};
use archon_core::Timestamp;
use archon_core::error::ArchonError;
use archon_core::id::{LessonId, RepoId};
use archon_core::lesson::{Lesson, LessonScope, LessonState};
use rusqlite::{Connection, params};
use std::collections::{BTreeMap, BTreeSet};

impl Store {
    /// The lessons pruning removes, oldest first; with `dry_run` none is deleted.
    /// `repo` limits it to that repository's lessons; proposals created
    /// before `stale_before` with no uses go too when it is set.
    pub fn prune_lessons(
        &self,
        repo: Option<&RepoId>,
        stale_before: Option<Timestamp>,
        dry_run: bool,
    ) -> Result<Vec<Lesson>, ArchonError> {
        let tx = self
            .conn
            .unchecked_transaction()
            .ctx("begin lesson prune")?;
        let mut pruned = candidates(&tx, repo, stale_before)?;
        keep_referenced(&tx, &mut pruned)?;
        assert!(pruned.iter().all(|l| l.state != LessonState::Active));
        assert!(
            pruned
                .iter()
                .all(|l| repo.is_none() || l.scope.repo.as_ref() == repo)
        );
        if dry_run || pruned.is_empty() {
            return Ok(pruned);
        }
        delete(&tx, &pruned)?;
        let scopes: BTreeSet<_> = pruned
            .iter()
            .map(|l| (l.scope.repo.clone(), l.scope.pipeline.clone()))
            .collect();
        for (repo, pipeline) in scopes {
            super::consolidation::consolidate(&tx, &LessonScope { repo, pipeline })?;
        }
        tx.commit().ctx("commit lesson prune")?;
        Ok(pruned)
    }
}

/// Retracted lessons, and unused proposals older than `stale_before`,
/// that no run used or held out.
fn candidates(
    conn: &Connection,
    repo: Option<&RepoId>,
    stale_before: Option<Timestamp>,
) -> Result<Vec<Lesson>, ArchonError> {
    let mut stmt = conn
        .prepare(
            "SELECT l.id, l.data FROM lessons l WHERE (?1 IS NULL OR l.repo = ?1)
             AND (l.state = 'retracted' OR (?2 AND l.state = 'proposed' AND l.uses = 0))
             AND NOT EXISTS (SELECT 1 FROM lesson_uses u WHERE u.lesson = l.id)
             AND NOT EXISTS (SELECT 1 FROM lesson_trials t WHERE t.lesson = l.id)
             ORDER BY l.created_at, l.id",
        )
        .ctx("prepare prunable lessons")?;
    let rows = stmt
        .query_map(
            params![repo.map(RepoId::as_str), stale_before.is_some()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .ctx("query prunable lessons")?;
    let mut found = Vec::new();
    for row in rows {
        let (id, raw) = row.ctx("read prunable lesson")?;
        let lesson: Lesson = from_json(&raw, "lesson")?;
        if lesson.id.as_str() != id {
            return Err(ArchonError::Store(format!(
                "lesson row {id} holds the data of {}; prune deletes nothing until it is repaired",
                lesson.id
            )));
        }
        let stale = stale_before.is_some_and(|before| lesson.created_at < before);
        if lesson.state == LessonState::Retracted || stale {
            found.push(lesson);
        }
    }
    assert!(found.iter().all(|l| l.state != LessonState::Active));
    Ok(found)
}

/// Drops from `pruned` every lesson a kept lesson was superseded by, until
/// none is left: a surviving row must still find what replaced it.
fn keep_referenced(conn: &Connection, pruned: &mut Vec<Lesson>) -> Result<(), ArchonError> {
    let mut stmt = conn
        .prepare("SELECT id, superseded_by FROM lessons WHERE superseded_by IS NOT NULL")
        .ctx("prepare superseded lessons")?;
    let replaced: BTreeMap<String, String> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .ctx("query superseded lessons")?
        .collect::<rusqlite::Result<_>>()
        .ctx("read superseded lessons")?;
    loop {
        let ids: BTreeSet<&str> = pruned.iter().map(|l| l.id.as_str()).collect();
        let needed: BTreeSet<String> = replaced
            .iter()
            .filter(|(id, by)| !ids.contains(id.as_str()) && ids.contains(by.as_str()))
            .map(|(_, by)| by.clone())
            .collect();
        if needed.is_empty() {
            return Ok(());
        }
        let before = pruned.len();
        pruned.retain(|l| !needed.contains(l.id.as_str()));
        assert!(
            pruned.len() < before,
            "each round keeps at least one lesson"
        );
    }
}

/// Deletes `pruned` with the clusters and settings that name them.
fn delete(conn: &Connection, pruned: &[Lesson]) -> Result<(), ArchonError> {
    let ids: BTreeSet<&LessonId> = pruned.iter().map(|l| &l.id).collect();
    assert_eq!(ids.len(), pruned.len(), "each lesson is pruned once");
    // Clusters first: rewriting a member restores its stored `superseded_by`.
    for id in &ids {
        clear_cluster(conn, id)?;
    }
    for id in &ids {
        conn.execute(
            "UPDATE lessons SET superseded_by = NULL WHERE id = ?1",
            [id.as_str()],
        )
        .ctx("unlink pruned lesson")?;
        super::super::settings::kv_delete(conn, &format!("learning/lesson-epoch/{id}"))?;
        super::super::settings::kv_delete(conn, &format!("learning/rewrite/{id}"))?;
    }
    for (key, old) in super::super::settings::kv_prefix(conn, "learning/rewrite/")? {
        if ids.iter().any(|id| id.as_str() == old) {
            super::super::settings::kv_delete(conn, &key)?;
        }
    }
    for id in &ids {
        let removed = conn
            .execute("DELETE FROM lessons WHERE id = ?1", [id.as_str()])
            .ctx("delete pruned lesson")?;
        assert_eq!(removed, 1, "lesson {id} was read in this transaction");
    }
    Ok(())
}

/// Drops the cluster `id` heads from each lesson's column and stored data,
/// which scoring writes back, so no surviving row names a deleted lesson.
fn clear_cluster(conn: &Connection, id: &LessonId) -> Result<(), ArchonError> {
    let mut stmt = conn
        .prepare("SELECT id, data FROM lessons WHERE cluster = ?1")
        .ctx("prepare pruned cluster members")?;
    let members = stmt
        .query_map([id.as_str()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .ctx("query pruned cluster members")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .ctx("read pruned cluster members")?;
    for (row, raw) in members {
        let mut member: Lesson = from_json(&raw, "lesson")?;
        if member.id.as_str() != row || member.cluster.as_ref() != Some(id) {
            return Err(ArchonError::Store(format!(
                "lesson row {row} disagrees with its stored data; prune deletes nothing until it is repaired"
            )));
        }
        member.cluster = None;
        super::write(conn, &member)?;
    }
    Ok(())
}
