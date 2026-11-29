//! The pictures of a note's change: taken at the note's viewport on a page
//! that has finished reloading, in the UI state the agent named (a dialog a
//! button opens, a hovered menu), refused when blank, compared with the before
//! picture, and held until the agent has looked (see `pending`).

use std::time::Duration;

use archon_core::design::{
    AssetSource, DesignNote, DesignSession, MAX_STEP_WAIT_MS, Target, UiStep, ViewportPreset,
};
use archon_core::error::ArchonError;
use archon_design_browser as adb;
use archon_queue::store::NoteChange;

use super::assets::NewAsset;
use super::browser::{PreviewBrowser, to_adb_viewport};
use super::finish::{origin_of, recorded_box};
use super::pending::{Shot, ShotKind};
use super::reports::page_target;
use super::{DesignService, WorktreeRef};
use crate::context::DaemonContext;

/// Longest a page gets to load and stop moving.
const SETTLE_MAX: Duration = Duration::from_secs(10);
/// Longest one picture takes besides its steps: a cold browser start, a load
/// that never settles, the capture.
const CAPTURE_BASE: Duration = Duration::from_secs(60);
/// What each step adds: an element to wait for and a settle after it.
const CAPTURE_PER_STEP: Duration = Duration::from_secs(25);

/// Longest a picture with these steps takes.
fn capture_budget(steps: &[UiStep]) -> Duration {
    CAPTURE_BASE + CAPTURE_PER_STEP * u32::try_from(steps.len()).unwrap_or(u32::MAX)
}

/// What the agent is told when a picture ran out of time.
fn out_of_time(budget: Duration) -> String {
    format!(
        "the picture was not ready within {} seconds: the page is slow to load or settle, or a \
         step waits too long",
        budget.as_secs()
    )
}
/// Longest a page gets to answer one step.
const STEP_SETTLE: Duration = Duration::from_secs(3);

/// Where and how the after picture is taken.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AfterShot<'a> {
    /// The page a page note's change shows on.
    pub path: Option<&'a str>,
    /// The steps to the state that shows the change.
    pub steps: &'a [UiStep],
}

/// What taking the after picture came to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AfterOutcome {
    /// A picture that differs from the before one waits, in this file, for
    /// the agent to check it.
    Held(String),
    /// The picture matched the before picture: nothing was kept.
    Matched,
    /// No preview browser is running.
    Skipped,
    /// No reliable picture could be taken; why, in plain words.
    StepFailed(String),
}

/// Replay `steps` from the page loaded at `origin`. `Err` says which step
/// failed and why, in words for the agent.
pub(crate) async fn replay_steps(
    browser: &(dyn PreviewBrowser + 'static),
    origin: &str,
    steps: &[UiStep],
) -> Result<(), String> {
    for (n, step) in steps.iter().enumerate() {
        let at = n + 1;
        let failed = |why: adb::BrowserError| format!("step {at}: {why}");
        match step {
            UiStep::Open { path } => {
                let url = format!("{origin}{path}");
                if !browser
                    .navigate_settled(&url, SETTLE_MAX)
                    .await
                    .map_err(failed)?
                {
                    return Err(format!(
                        "step {at}: the page did not finish loading and settle"
                    ));
                }
            }
            UiStep::Click { selector } | UiStep::Hover { selector } => {
                let Some((x, y)) = browser.center_of(selector).await.map_err(failed)? else {
                    return Err(format!(
                        "step {at}: no visible element matches `{selector}`"
                    ));
                };
                let click = matches!(step, UiStep::Click { .. });
                act(browser, at, &pointer(x, y, click)).await?;
            }
            UiStep::Press { key } => {
                let stroke = archon_core::design::key_stroke(key)
                    .ok_or_else(|| format!("step {at}: `{key}` is not a key"))?;
                act(browser, at, &press(stroke)).await?;
            }
            UiStep::Type { text } => {
                act(browser, at, &[adb::Input::Text { text: text.clone() }]).await?;
            }
            UiStep::Wait { ms } => {
                tokio::time::sleep(Duration::from_millis(u64::from(
                    (*ms).min(MAX_STEP_WAIT_MS),
                )))
                .await;
            }
        }
    }
    Ok(())
}

/// Send step `at`'s input and wait for the page to answer it.
async fn act(
    browser: &(dyn PreviewBrowser + 'static),
    at: usize,
    events: &[adb::Input],
) -> Result<(), String> {
    assert!(at >= 1, "steps are counted from one");
    assert!(!events.is_empty(), "a step sends input");
    let failed = |why: adb::BrowserError| format!("step {at}: {why}");
    browser.input(events).await.map_err(failed)?;
    if !browser.wait_settled(STEP_SETTLE).await.map_err(failed)? {
        return Err(format!("step {at}: the page did not settle"));
    }
    Ok(())
}

/// A key going down and up.
fn press(stroke: archon_core::design::KeyStroke) -> [adb::Input; 2] {
    let key = |action, text| adb::Input::Key {
        action,
        key: stroke.key.clone(),
        code: stroke.code.clone(),
        text,
        modifiers: stroke.modifiers,
    };
    [
        key(adb::KeyAction::Down, stroke.text.clone()),
        key(adb::KeyAction::Up, None),
    ]
}

/// A move over a point, then, for a click, the press and release.
fn pointer(x: f64, y: f64, click: bool) -> Vec<adb::Input> {
    let mouse = |action, button, click_count| adb::Input::Mouse {
        action,
        x,
        y,
        button,
        click_count,
        modifiers: 0,
    };
    let mut events = vec![mouse(adb::MouseAction::Move, adb::MouseButton::None, 0)];
    if click {
        events.push(mouse(adb::MouseAction::Down, adb::MouseButton::Left, 1));
        events.push(mouse(adb::MouseAction::Up, adb::MouseButton::Left, 1));
    }
    events
}

/// A fresh load of `page` (a reload when the preview is already there, so the
/// query and fragment stay), settled. Returns the location loaded.
pub(super) async fn load_fresh(
    browser: &(dyn PreviewBrowser + 'static),
    origin: &str,
    page: Option<&str>,
) -> Result<String, String> {
    let current = browser
        .current_path()
        .await
        .map_err(|error| format!("the preview page could not be read: {error}"))?;
    let page = page.unwrap_or(&current);
    if page == current {
        reload_fresh(browser).await?;
    } else {
        navigate_fresh(browser, origin, page).await?;
    }
    // Where the load ended up: a reload keeps the query, a page may redirect.
    browser
        .current_location()
        .await
        .map_err(|error| format!("the preview page could not be read: {error}"))
}

pub(super) async fn reload_fresh(browser: &(dyn PreviewBrowser + 'static)) -> Result<(), String> {
    check_loaded("the current page", browser.reload_settled(SETTLE_MAX).await)
}

pub(super) async fn navigate_fresh(
    browser: &(dyn PreviewBrowser + 'static),
    origin: &str,
    page: &str,
) -> Result<(), String> {
    let loaded = browser
        .navigate_settled(&format!("{origin}{page}"), SETTLE_MAX)
        .await;
    check_loaded(page, loaded)
}

fn check_loaded(page: &str, loaded: Result<bool, adb::BrowserError>) -> Result<(), String> {
    match loaded {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("{page} did not finish loading and settle")),
        Err(error) => Err(format!("could not load {page}: {error}")),
    }
}

/// The viewport a note was written at: every picture of it is taken there.
pub(super) fn note_preset(note: &DesignNote) -> ViewportPreset {
    note.target
        .as_ref()
        .map_or(note.viewport.preset, |t| t.viewport.preset)
}

/// Emulate the note's viewport, whatever the operator's preview is set to.
pub(super) async fn use_viewport(
    browser: &(dyn PreviewBrowser + 'static),
    preset: ViewportPreset,
) -> Result<(), String> {
    let (_, viewport) = to_adb_viewport(preset);
    browser
        .set_viewport(viewport)
        .await
        .map_err(|error| format!("could not set the picture's viewport: {error}"))
}

/// Refuse a picture taken at another viewport, or one that shows nothing.
pub(super) async fn check_reliable(
    browser: &(dyn PreviewBrowser + 'static),
    preset: ViewportPreset,
    picture: &adb::Picture,
) -> Result<(), String> {
    let (width, height) = preset.size();
    let taken = picture.capture;
    if (taken.viewport_w, taken.viewport_h) != (width, height) {
        return Err(format!(
            "the picture was taken at {}x{}, not the note's {width}x{height} viewport",
            taken.viewport_w, taken.viewport_h
        ));
    }
    match browser.is_blank((picture.mime, &picture.bytes)).await {
        Ok(false) => Ok(()),
        Ok(true) => Err("the page was blank".into()),
        Err(error) => Err(format!("the picture could not be checked: {error}")),
    }
}

/// The part of the loaded page an after picture shows: an element's own box,
/// and the whole view for a region, a page, or a state reached by steps.
pub(super) async fn after_clip(
    browser: &(dyn PreviewBrowser + 'static),
    note: &DesignNote,
    steps: &[UiStep],
) -> Result<Option<adb::ClipRect>, String> {
    let Some(target) = note.target.as_ref().filter(|_| steps.is_empty()) else {
        return Ok(None);
    };
    let Some(selector) = target.selector.as_deref() else {
        return Ok(None);
    };
    let found = browser
        .resolve_selector(selector, Some(recorded_box(target)))
        .await
        .map_err(|error| format!("the element could not be resolved: {error}"))?;
    found.map(Some).ok_or_else(|| {
        format!(
            "the noted element `{selector}` is not on a fresh load of {}; pass `steps` that \
             show it (a single wait takes the whole view)",
            target.path
        )
    })
}

impl DesignService {
    /// The picture after a change: the note's page freshly loaded at the
    /// note's viewport, the agent's steps replayed, the element's new box or
    /// the whole view. It is held for the agent to check; one that matches
    /// the before picture is not.
    pub(crate) async fn after_picture(
        &self,
        ctx: &DaemonContext,
        session: &DesignSession,
        note: &DesignNote,
        wt: &WorktreeRef,
        shot: AfterShot<'_>,
    ) -> AfterOutcome {
        self.pending.take(&session.id, &note.id);
        let Some(browser) = self
            .existing_runtime(&session.id)
            .and_then(|rt| rt.browser())
        else {
            return AfterOutcome::Skipped;
        };
        let budget = capture_budget(shot.steps);
        let taking = self.take_after(ctx, &*browser, session, note, wt, shot);
        let outcome = tokio::time::timeout(budget, taking)
            .await
            .unwrap_or_else(|_| AfterOutcome::StepFailed(out_of_time(budget)));
        restore_viewport(&*browser, session, note).await;
        outcome
    }

    async fn take_after(
        &self,
        ctx: &DaemonContext,
        browser: &(dyn PreviewBrowser + 'static),
        session: &DesignSession,
        note: &DesignNote,
        wt: &WorktreeRef,
        shot: AfterShot<'_>,
    ) -> AfterOutcome {
        let (picture, base) = match shoot_after(browser, session, note, shot).await {
            Ok(taken) => taken,
            Err(why) => return AfterOutcome::StepFailed(why),
        };
        if self.matches_before(ctx, browser, note, &picture).await {
            return AfterOutcome::Matched;
        }
        let head = match self.head_of(wt) {
            Ok(head) => head,
            Err(error) => return AfterOutcome::StepFailed(format!("could not read HEAD: {error}")),
        };
        let held = Shot {
            kind: ShotKind::After,
            picture,
            target: Some(recorded_state(note, shot, &base)),
            commit: Some(head),
        };
        match self.hold_picture(wt, session, note, held) {
            Ok(file) => AfterOutcome::Held(file),
            Err(why) => AfterOutcome::StepFailed(why),
        }
    }

    /// Whether `picture` shows what the note's before picture shows. Only a
    /// page capture is a baseline: a drawing or an upload is not the page.
    async fn matches_before(
        &self,
        ctx: &DaemonContext,
        browser: &(dyn PreviewBrowser + 'static),
        note: &DesignNote,
        picture: &adb::Picture,
    ) -> bool {
        let Some(id) = note.before_asset.as_ref() else {
            return false;
        };
        let before = match ctx.store.lock().await.design_asset(&note.item, id) {
            Ok(Some(asset)) if asset.source == AssetSource::Capture => asset,
            Ok(_) => return false,
            Err(error) => {
                tracing::warn!(%error, note = %note.id, "design: the before picture could not be read to compare");
                return false;
            }
        };
        let bytes = match self.asset_bytes(&before) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(%error, note = %note.id, "design: the before picture file could not be read to compare");
                return false;
            }
        };
        match browser
            .pictures_match((&before.mime, &bytes), (picture.mime, &picture.bytes))
            .await
        {
            Ok(same) => same,
            Err(error) => {
                tracing::info!(%error, "design: the pictures could not be compared");
                false
            }
        }
    }

    /// Retake the note's before picture in the state `steps` reach, on the
    /// code as it is now (the agent has not changed it yet). Returns the file
    /// holding it for the agent's check, or `None` when the operator's own
    /// picture stays. `Err` says why it could not, in words for the agent.
    pub(crate) async fn before_in_state(
        &self,
        ctx: &DaemonContext,
        session: &DesignSession,
        note: &DesignNote,
        wt: &WorktreeRef,
        steps: &[UiStep],
    ) -> Result<Option<String>, String> {
        self.pending.take(&session.id, &note.id);
        if !self.before_is_replaceable(ctx, note).await {
            tracing::info!(note = %note.id, "design: the operator's own picture stays the before picture");
            return Ok(None);
        }
        let browser = match self.ensure_browser(ctx, &session.id).await {
            Ok(Some(browser)) => browser,
            Ok(None) => return Err("the preview browser is not running".into()),
            Err(error) => return Err(format!("the preview browser is unavailable: {error}")),
        };
        let budget = capture_budget(steps);
        let shot = AfterShot { path: None, steps };
        let taken = tokio::time::timeout(budget, shoot_before(&*browser, session, note, shot))
            .await
            .unwrap_or_else(|_| Err(out_of_time(budget)));
        restore_viewport(&*browser, session, note).await;
        let (picture, base) = taken?;
        let held = Shot {
            kind: ShotKind::Before,
            picture,
            target: Some(recorded_state(note, shot, &base)),
            commit: None,
        };
        self.hold_picture(wt, session, note, held).map(Some)
    }

    /// Whether the note's before picture may be retaken: a page capture, or
    /// none yet. A sketch or an upload is the operator's own and stays.
    async fn before_is_replaceable(&self, ctx: &DaemonContext, note: &DesignNote) -> bool {
        let Some(id) = note.before_asset.as_ref() else {
            return true;
        };
        match ctx.store.lock().await.design_asset(&note.item, id) {
            Ok(Some(asset)) => asset.source == AssetSource::Capture,
            Ok(None) => true,
            Err(error) => {
                tracing::warn!(%error, note = %note.id, "design: the before picture could not be read");
                false
            }
        }
    }

    pub(super) async fn keep_before(
        &self,
        ctx: &DaemonContext,
        note: &DesignNote,
        target: Option<Target>,
        picture: &adb::Picture,
    ) -> Result<(), ArchonError> {
        let asset = self
            .put_asset(
                ctx,
                &note.item,
                NewAsset {
                    source: AssetSource::Capture,
                    target,
                    note: Some(note.id.clone()),
                    commit: note.base_commit.clone(),
                    mime: picture.mime,
                    bytes: &picture.bytes,
                    width: picture.width,
                    height: picture.height,
                    sketch: None,
                    capture: Some(super::assets::capture_of(picture)),
                },
            )
            .await?
            .ok_or_else(|| ArchonError::Invalid("the picture was not stored".into()))?;
        ctx.store.lock().await.design_note_change(
            &note.item,
            &note.id,
            NoteChange::Before { asset: asset.id },
        )?;
        Ok(())
    }
}

/// Put the operator's preview back at their own viewport.
async fn restore_viewport(
    browser: &(dyn PreviewBrowser + 'static),
    session: &DesignSession,
    note: &DesignNote,
) {
    if session.viewport_preset == note_preset(note) {
        return;
    }
    if let Err(error) = use_viewport(browser, session.viewport_preset).await {
        tracing::warn!(error, session = %session.id, "design: the preview's viewport was not restored");
    }
}

/// Load the note's page (or the shot's) at the note's viewport and replay
/// the steps. Returns the path loaded.
async fn reach_state(
    browser: &(dyn PreviewBrowser + 'static),
    session: &DesignSession,
    note: &DesignNote,
    shot: AfterShot<'_>,
) -> Result<String, String> {
    let page = shot
        .path
        .or_else(|| note.target.as_ref().map(|t| t.path.as_str()));
    let url = session
        .preview_url
        .as_deref()
        .ok_or("the preview URL is missing")?;
    let origin = origin_of(url);
    use_viewport(browser, note_preset(note)).await?;
    let base = load_fresh(browser, &origin, page).await?;
    replay_steps(browser, &origin, shot.steps).await?;
    Ok(base)
}

async fn shoot_after(
    browser: &(dyn PreviewBrowser + 'static),
    session: &DesignSession,
    note: &DesignNote,
    shot: AfterShot<'_>,
) -> Result<(adb::Picture, String), String> {
    let base = reach_state(browser, session, note, shot).await?;
    let clip = after_clip(browser, note, shot.steps).await?;
    let picture = browser
        .capture(clip, 2.0)
        .await
        .map_err(|error| format!("the after picture could not be taken: {error}"))?;
    check_reliable(browser, note_preset(note), &picture).await?;
    Ok((picture, base))
}

async fn shoot_before(
    browser: &(dyn PreviewBrowser + 'static),
    session: &DesignSession,
    note: &DesignNote,
    shot: AfterShot<'_>,
) -> Result<(adb::Picture, String), String> {
    let base = reach_state(browser, session, note, shot).await?;
    let picture = browser
        .capture(None, 2.0)
        .await
        .map_err(|e| format!("the before picture was not taken: {e}"))?;
    check_reliable(browser, note_preset(note), &picture).await?;
    Ok((picture, base))
}

/// What a picture records of where it was taken: the note's target or the
/// page note's page, at the location loaded (`base`), with the steps.
fn recorded_state(note: &DesignNote, shot: AfterShot<'_>, base: &str) -> Target {
    assert!(base.starts_with('/'), "a location in the app");
    let mut target = match note.target.as_ref().filter(|_| shot.path.is_none()) {
        Some(target) => Target {
            path: base.to_owned(),
            ..target.clone()
        },
        None => page_target(base, note),
    };
    target.steps = shot.steps.into();
    target
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path, a dialog to open and a click always fit: the budget grows with
    /// the steps and covers a page that never settles (two waits of
    /// `SETTLE_MAX`) before each one.
    #[test]
    fn the_time_for_a_picture_grows_with_its_steps() {
        let click = UiStep::Click {
            selector: "button".into(),
        };
        assert_eq!(capture_budget(&[]), CAPTURE_BASE);
        let three = capture_budget(&[click.clone(), click.clone(), click]);
        assert_eq!(three, CAPTURE_BASE + CAPTURE_PER_STEP * 3);
        assert!(three > SETTLE_MAX * 2 + (STEP_SETTLE + SETTLE_MAX * 2) * 3);
    }
}
