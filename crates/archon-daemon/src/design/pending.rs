//! A picture is only evidence once the agent that reported the note has looked
//! at it: until then it is held here and written into the worktree to be read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use archon_core::design::{
    DesignNote, DesignSession, DesignSessionId, NO_PICTURE, NoteStatus, ReplyAuthor, SessionState,
    Target,
};
use archon_core::error::{ArchonError, DesignRefusal};
use archon_core::protocol::{AgentNoteStatus, Reply};
use archon_design_browser as adb;
use archon_queue::store::NoteChange;

use super::reports::{NoteReport, thread};
use super::{DesignService, WorktreeRef, refuse};
use crate::context::DaemonContext;
use crate::executor::acceptance::pages;

/// Where held pictures are written, relative to the worktree. It ignores
/// itself, so a picture is never committed.
const PICTURE_DIR: &str = ".archon/design";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShotKind {
    Before,
    After,
}

impl ShotKind {
    fn word(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

/// A picture taken and not yet checked.
pub(crate) struct Shot {
    pub kind: ShotKind,
    pub picture: adb::Picture,
    /// The page and steps it shows.
    pub target: Option<Target>,
    /// The commit it was taken at.
    pub commit: Option<String>,
}

struct Held {
    shot: Shot,
    file: PathBuf,
}

/// The unchecked picture of each note, at most one, for as long as its
/// session is open.
#[derive(Default)]
pub(crate) struct Pending(Mutex<HashMap<(DesignSessionId, String), Held>>);

impl Pending {
    fn all(&self) -> MutexGuard<'_, HashMap<(DesignSessionId, String), Held>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hold `shot` for `note`, written where the agent can read it. Returns
    /// the file's path relative to the worktree.
    pub(crate) fn hold(
        &self,
        worktree: &Path,
        session: &DesignSessionId,
        note: &str,
        shot: Shot,
    ) -> Result<String, ArchonError> {
        assert!(archon_core::design::valid_note_id(note), "a note id");
        assert!(!shot.picture.bytes.is_empty(), "a picture has bytes");
        let extension = match shot.picture.mime {
            "image/png" => "png",
            _ => "jpg",
        };
        let relative = format!("{PICTURE_DIR}/{note}-{}.{extension}", shot.kind.word());
        let directory = worktree.join(PICTURE_DIR);
        pages::directory_in_workspace(worktree, &directory)?;
        pages::save(&directory.join(".gitignore"), b"*\n")?;
        let file = worktree.join(&relative);
        pages::save(&file, &shot.picture.bytes)?;
        self.all()
            .insert((session.clone(), note.to_owned()), Held { shot, file });
        Ok(relative)
    }

    /// Take `note`'s unchecked picture, if any, and delete its file.
    pub(crate) fn take(&self, session: &DesignSessionId, note: &str) -> Option<Shot> {
        let held = self.all().remove(&(session.clone(), note.to_owned()))?;
        delete(&held.file);
        Some(held.shot)
    }

    pub(crate) fn forget(&self, session: &DesignSessionId) {
        self.all().retain(|(of, _), held| {
            if of == session {
                delete(&held.file);
            }
            of != session
        });
    }
}

fn delete(file: &Path) {
    match std::fs::remove_file(file) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(%error, file = %file.display(), "design: an unchecked picture was not deleted");
        }
    }
}

/// What the agent is told when a picture waits for its check.
pub(super) fn check_request(note: &DesignNote, kind: ShotKind, file: &str) -> Reply {
    let id = &note.id;
    let words = archon_core::design::clean_text(&note.text, 200);
    let again = match kind {
        ShotKind::Before => {
            "report working again with `steps` that reach it, before you change \
                             the code"
        }
        ShotKind::After => "report done again with the same commit and `steps` that reach it",
    };
    Reply::DesignAgent {
        message: format!(
            "{id}: the {} picture is not kept yet. Read {file} in your worktree and check that it \
             shows the state the note is about (\"{words}\"). If it does, report status \
             \"picture_ok\" for {id}. If it shows another state, another page, a blank or an \
             error screen, report \"picture_wrong\" with what is wrong in `reply`, then {again}.",
            kind.word()
        ),
    }
}

/// Whether the after picture of `note` may still be kept or dropped.
fn after_still_open(note: &DesignNote, all: &[DesignNote]) -> Result<(), ArchonError> {
    let id = &note.id;
    let gone = if note.status != NoteStatus::Done {
        Some("is not done".to_owned())
    } else if let Some(by) = archon_core::design::undone_by(all).get(id) {
        Some(format!("was undone by {by}"))
    } else {
        note.superseded_by
            .as_ref()
            .map(|by| format!("was superseded by {by}"))
    };
    match gone {
        None => Ok(()),
        Some(why) => Err(refuse(
            DesignRefusal::NotYours,
            format!("{id} {why}; it has no after picture to check"),
        )),
    }
}

impl DesignService {
    /// `picture_ok` and `picture_wrong`: the agent's word on the picture it
    /// was given to read, or that a stored after picture is wrong.
    pub(super) async fn picture_check(
        &self,
        ctx: &DaemonContext,
        session: &DesignSession,
        note: &DesignNote,
        report: &NoteReport,
        reply_text: Option<String>,
    ) -> Result<Reply, ArchonError> {
        let id = note.id.as_str();
        if note.session != session.id {
            return Err(refuse(
                DesignRefusal::NotYours,
                format!("{id} belongs to an earlier design session; its pictures are frozen"),
            ));
        }
        if !matches!(session.state, SessionState::Starting | SessionState::Live) {
            return Err(refuse(
                DesignRefusal::Finishing,
                format!("the operator is finishing the session; {id}'s pictures are frozen"),
            ));
        }
        if report.status == AgentNoteStatus::PictureOk {
            self.keep_checked(ctx, session, note, reply_text).await?;
        } else {
            let why = reply_text.ok_or_else(|| {
                ArchonError::Invalid("picture_wrong needs `reply`: what is wrong".into())
            })?;
            self.drop_wrong(ctx, session, note, why).await?;
        }
        self.emit_note(ctx, &note.item, id).await;
        self.note_reply(ctx, &note.item, id).await
    }

    async fn keep_checked(
        &self,
        ctx: &DaemonContext,
        session: &DesignSession,
        note: &DesignNote,
        reply_text: Option<String>,
    ) -> Result<(), ArchonError> {
        let id = note.id.as_str();
        let all = ctx.store.lock().await.design_notes(&note.item)?;
        let Some(shot) = self.pending.take(&session.id, id) else {
            return Err(ArchonError::Invalid(format!(
                "{id} has no picture waiting to be checked; report working or done with `steps` \
                 to take one"
            )));
        };
        if let Some(text) = reply_text {
            self.say(ctx, note, ReplyAuthor::Agent, text).await?;
        }
        match shot.kind {
            ShotKind::Before => {
                self.keep_before(ctx, note, shot.target, &shot.picture)
                    .await
            }
            ShotKind::After => {
                after_still_open(note, &all)?;
                let head = shot
                    .commit
                    .as_deref()
                    .ok_or_else(|| ArchonError::Corrupt("an after picture has a commit".into()))?;
                if !self
                    .keep_after(ctx, note, shot.target, &shot.picture, head)
                    .await?
                {
                    let why = format!("{NO_PICTURE}: the picture limit of the item is reached");
                    self.say(ctx, note, ReplyAuthor::Archon, why).await?;
                }
                Ok(())
            }
        }
    }

    /// Discard the unchecked picture; with none, drop the stored after one.
    async fn drop_wrong(
        &self,
        ctx: &DaemonContext,
        session: &DesignSession,
        note: &DesignNote,
        why: String,
    ) -> Result<(), ArchonError> {
        let pending = self.pending.take(&session.id, &note.id);
        let all = ctx.store.lock().await.design_notes(&note.item)?;
        match pending.map(|shot| shot.kind) {
            // The before picture the note already has stays.
            Some(ShotKind::Before) => {
                return self.say(ctx, note, ReplyAuthor::Agent, why).await;
            }
            Some(ShotKind::After) => {}
            None => {
                after_still_open(note, &all)?;
                ctx.store.lock().await.design_note_change(
                    &note.item,
                    &note.id,
                    NoteChange::DropAfter,
                )?;
            }
        }
        let text = format!("{NO_PICTURE}: the agent found the picture wrong: {why}");
        self.say(ctx, note, ReplyAuthor::Archon, text).await
    }

    /// Add one entry to a note's conversation.
    pub(super) async fn say(
        &self,
        ctx: &DaemonContext,
        note: &DesignNote,
        from: ReplyAuthor,
        text: String,
    ) -> Result<(), ArchonError> {
        ctx.store.lock().await.design_note_change(
            &note.item,
            &note.id,
            NoteChange::Thread(thread(from, text)),
        )?;
        Ok(())
    }

    /// Hold a picture for `note` in its session's worktree.
    pub(super) fn hold_picture(
        &self,
        wt: &WorktreeRef,
        session: &DesignSession,
        note: &DesignNote,
        shot: Shot,
    ) -> Result<String, String> {
        self.pending
            .hold(&wt.worktree, &session.id, &note.id, shot)
            .map_err(|error| format!("the picture could not be written to be checked: {error}"))
    }
}
