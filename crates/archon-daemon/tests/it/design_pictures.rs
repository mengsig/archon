//! The pictures of a note's change, daemon side: taken at the note's viewport
//! on a reloaded page with the agent's steps replayed, kept only once the
//! agent has looked, and two identical pictures are never offered as a
//! comparison. The browser is a fake; nothing here starts Chromium.

use crate::common::design::{Fixture, jpeg};
use crate::common::git;
use crate::design_session::{note, refused, report, state};
use archon_core::design::{DesignNote, NoteStatus, UiStep, ViewportPreset, no_final, no_picture};
use archon_core::error::{ArchonError, DesignRefusal};
use archon_core::protocol::{AgentNoteStatus, DesignNoteView, Reply, Request};

/// A note about the element under (20, 20): its crop is the before picture.
async fn pick(f: &Fixture, key: &str, text: &str) -> DesignNote {
    let picked = match f
        .operator(Request::DesignResolve {
            session: f.session.clone(),
            x: 20.0,
            y: 20.0,
            depth: 0,
            select: true,
        })
        .await
        .expect("an element is picked")
    {
        Reply::DesignResolved(view) => view,
        other => panic!("DesignResolve replied {other:?}"),
    };
    let asset = picked.asset.expect("the crop is stored");
    match f
        .operator(Request::DesignNoteAdd {
            session: f.session.clone(),
            client_key: key.into(),
            text: text.into(),
            asset: Some(asset),
            send_picture: false,
            details_text: None,
            follows: None,
            refs: Vec::new(),
        })
        .await
        .expect("note added")
    {
        Reply::DesignNote(view) => view.note,
        other => panic!("DesignNoteAdd replied {other:?}"),
    }
}

async fn view(f: &Fixture, id: &str) -> DesignNoteView {
    state(f)
        .await
        .notes
        .into_iter()
        .find(|n| n.note.id == id)
        .unwrap_or_else(|| panic!("note {id}"))
}

fn click(selector: &str) -> UiStep {
    UiStep::Click {
        selector: selector.into(),
    }
}

/// `done` with `commit`, with `steps`.
async fn done(
    f: &Fixture,
    id: &str,
    commit: &str,
    steps: Vec<UiStep>,
    said: Option<&str>,
) -> Result<Reply, ArchonError> {
    f.as_agent(Request::DesignNoteReport {
        id: id.into(),
        status: AgentNoteStatus::Done,
        reply: said.map(str::to_owned),
        commit: Some(commit.into()),
        no_change: false,
        path: None,
        steps,
        caller: Some(f.agent.clone()),
    })
    .await
}

/// The file of the picture waiting for `id`, if one is.
fn held(f: &Fixture, id: &str) -> Option<String> {
    let root = std::fs::read_dir(f.worktree.worktree.join(".archon/design")).ok()?;
    root.flatten()
        .filter_map(|entry| std::fs::read_dir(entry.path()).ok())
        .flat_map(|files| files.flatten())
        .find(|file| {
            let name = file.file_name().to_string_lossy().into_owned();
            name.starts_with(&format!("{id}-"))
        })
        .map(|file| {
            let path = file.path();
            let relative = path.strip_prefix(&f.worktree.worktree).unwrap();
            relative.to_str().unwrap().to_owned()
        })
}

/// The agent's word on the picture of `id`, naming the file it read.
async fn judge_file(
    f: &Fixture,
    id: &str,
    status: AgentNoteStatus,
    file: Option<String>,
    said: Option<&str>,
) -> Result<Reply, ArchonError> {
    f.as_agent(Request::DesignNoteReport {
        id: id.into(),
        status,
        reply: said.map(str::to_owned),
        commit: None,
        no_change: false,
        path: file,
        steps: Vec::new(),
        caller: Some(f.agent.clone()),
    })
    .await
}

/// The agent's word on a picture of `id`.
async fn judge(
    f: &Fixture,
    id: &str,
    status: AgentNoteStatus,
    said: Option<&str>,
) -> Result<Reply, ArchonError> {
    let file = held(f, id).filter(|_| status == AgentNoteStatus::PictureOk);
    judge_file(f, id, status, file, said).await
}

/// Report `picture_ok` on the picture waiting for `id`.
pub(crate) async fn looked(f: &Fixture, id: &str) {
    let reply = judge(f, id, AgentNoteStatus::PictureOk, None)
        .await
        .expect("the picture is kept");
    assert!(matches!(reply, Reply::DesignNote(_)), "{reply:?}");
}

/// `done`, then the agent looks at the after picture it is given.
async fn done_and_looked(f: &Fixture, id: &str, commit: &str, steps: Vec<UiStep>) {
    let told = message(done(f, id, commit, steps, None).await);
    let file = held(f, id).expect("a held picture");
    assert!(file.ends_with(&format!("/{id}-after.jpg")), "{file}");
    assert!(told.contains(&file), "{told}");
    looked(f, id).await;
}

fn message(reply: Result<Reply, ArchonError>) -> String {
    match reply {
        Ok(Reply::DesignAgent { message }) => message,
        other => panic!("expected a message for the agent, got {other:?}"),
    }
}

fn why(reply: Result<Reply, ArchonError>, code: DesignRefusal) -> String {
    refused(&reply, code);
    match reply {
        Err(ArchonError::Design { message, .. }) => message,
        other => panic!("{other:?}"),
    }
}

async fn asset_steps(f: &Fixture, id: &archon_core::design::DesignAssetId) -> Vec<UiStep> {
    f.h.ctx
        .store
        .lock()
        .await
        .design_asset(&f.item, id)
        .unwrap()
        .unwrap()
        .target
        .map(|t| t.steps.into_vec())
        .unwrap_or_default()
}

fn commit_for(f: &Fixture, n: &str) -> String {
    f.commit(
        &format!("{n}.css"),
        &format!("button {{ color: {n} }}\n"),
        &format!("Change {n}\n\nArchon-Note: {n}\n"),
    )
}

/// The after picture is taken on a page that has reloaded and settled, not on
/// the page as it was before the commit.
#[tokio::test]
async fn the_after_picture_waits_for_the_reload() {
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    pick(&f, "k1", "Make the save button green").await;
    let commit = commit_for(&f, "D1");
    browser.captures_return([jpeg(24, 24)]);
    let from = browser.calls(|c| c.ops.len());
    message(done(&f, "D1", &commit, Vec::new(), None).await);
    let ops = browser.calls(|c| c.ops[from..].to_vec());
    assert_eq!(
        ops,
        ["reload", "settle", "capture"],
        "reload, wait for it, only then take the picture"
    );
    looked(&f, "D1").await;
    let done = note(&f, "D1").await;
    assert_eq!(done.status, NoteStatus::Done);
    assert!(done.after_asset.is_some(), "a different picture is kept");
}

#[tokio::test]
async fn a_failed_reload_keeps_no_after_picture() {
    let f = Fixture::new().await;
    pick(&f, "k1", "Restyle the dialog").await;
    let commit = commit_for(&f, "D1");
    let browser = f.factory.browser(0);
    let shots = browser.calls(|c| c.captures.len());
    browser.fail_next_load();

    let reply = message(done(&f, "D1", &commit, Vec::new(), None).await);
    assert!(reply.contains("scripted load failure"), "{reply}");
    assert_eq!(browser.calls(|c| c.captures.len()), shots);
    let note = note(&f, "D1").await;
    assert!(note.after_asset.is_none());
    assert_eq!(note.status, NoteStatus::Done);
}

#[tokio::test]
async fn finish_does_not_keep_a_picture_after_a_step_fails() {
    let f = Fixture::new().await;
    pick(&f, "k1", "Restyle the dialog").await;
    let commit = commit_for(&f, "D1");
    let browser = f.factory.browser(0);
    browser.captures_return([jpeg(24, 24)]);
    done_and_looked(&f, "D1", &commit, vec![click("button.dialog")]).await;
    assert!(note(&f, "D1").await.after_asset.is_some());
    browser.finds_no_elements();
    let shots = browser.calls(|c| c.captures.len());

    let Ok(Reply::DesignFinish(view)) = finish(&f, false).await else {
        panic!("expected a Finish review");
    };
    assert!(view.cards[0].data_url.is_none());
    assert_eq!(browser.calls(|c| c.captures.len()), shots);
    let done = note(&f, "D1").await;
    assert!(done.final_asset.is_none());
    let why = archon_core::design::no_final(&done).expect("a reason");
    assert!(
        why.contains("step 1") && why.contains("button.dialog"),
        "{why}"
    );
}

#[tokio::test]
async fn recapture_clears_a_picture_of_an_element_that_is_now_gone() {
    let f = Fixture::new().await;
    pick(&f, "k1", "Make the button bigger").await;
    let commit = commit_for(&f, "D1");
    let browser = f.factory.browser(0);
    browser.captures_return([jpeg(24, 24)]);
    done_and_looked(&f, "D1", &commit, Vec::new()).await;
    browser.captures_return([jpeg(24, 24)]);
    let Reply::DesignFinish(first) = finish(&f, false).await.expect("first capture") else {
        panic!("expected a Finish review");
    };
    assert!(first.cards[0].asset.is_some());
    let shots = browser.calls(|c| c.captures.len());
    browser.finds_no_elements();

    let Reply::DesignFinish(second) = finish(&f, true).await.expect("text-only review") else {
        panic!("expected a Finish review");
    };
    assert_ne!(first.capture, second.capture);
    assert!(second.cards[0].not_found);
    assert!(second.cards[0].asset.is_none());
    assert!(note(&f, "D1").await.final_asset.is_none());
    assert_eq!(browser.calls(|c| c.captures.len()), shots);
}

async fn finish(f: &Fixture, recapture: bool) -> Result<Reply, ArchonError> {
    f.operator(Request::DesignFinishCapture {
        session: f.session.clone(),
        cancel_queued: false,
        recapture,
    })
    .await
}

/// The agent's steps open the state that shows the change; the before and the
/// after picture are both taken there.
#[tokio::test]
async fn the_steps_are_replayed_for_the_before_and_the_after_picture() {
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    let added = pick(&f, "k1", "Restyle the new screen button and its dialog").await;
    let first_before = added.before_asset.clone().expect("a before picture");
    let steps = vec![click("button.new-screen")];

    let from = browser.calls(|c| c.ops.len());
    browser.captures_return([jpeg(30, 30)]);
    let told = report_working(&f, "D1", steps.clone()).await;
    assert!(told.contains(&held(&f, "D1").unwrap()), "{told}");
    assert_eq!(
        browser.calls(|c| c.ops[from..].to_vec()),
        ["reload", "settle", "input 3", "settle", "capture"],
        "the before picture is taken after the click"
    );
    assert_eq!(
        note(&f, "D1").await.before_asset.as_ref(),
        Some(&first_before),
        "the operator's picture stays until the retake is checked"
    );
    looked(&f, "D1").await;
    let working = note(&f, "D1").await;
    let before = working.before_asset.clone().expect("a before picture");
    assert_ne!(before, first_before, "the before picture was retaken");
    assert_eq!(asset_steps(&f, &before).await, steps);

    let commit = commit_for(&f, "D1");
    let from = browser.calls(|c| c.ops.len());
    browser.captures_return([jpeg(40, 40)]);
    message(
        done(
            &f,
            "D1",
            &commit,
            steps.clone(),
            Some("The dialog is restyled"),
        )
        .await,
    );
    assert_eq!(
        browser.calls(|c| c.ops[from..].to_vec()),
        ["reload", "settle", "input 3", "settle", "capture"],
        "the after picture is taken in the same state"
    );
    let (clip, _) = browser
        .calls(|c| c.captures.last().cloned())
        .expect("a capture");
    assert_eq!(clip, None, "the whole view: the dialog is not the button");
    looked(&f, "D1").await;
    let done = note(&f, "D1").await;
    let after = done.after_asset.expect("an after picture");
    assert_eq!(asset_steps(&f, &after).await, steps);
}

async fn report_working(f: &Fixture, id: &str, steps: Vec<UiStep>) -> String {
    let reply = f
        .as_agent(Request::DesignNoteReport {
            id: id.into(),
            status: AgentNoteStatus::Working,
            reply: None,
            commit: None,
            no_change: false,
            path: None,
            steps,
            caller: Some(f.agent.clone()),
        })
        .await
        .expect("working");
    match reply {
        Reply::DesignAgent { message } => message,
        Reply::DesignNote(_) => String::new(),
        other => panic!("working replied {other:?}"),
    }
}

/// An after picture identical to the before one is not kept: the agent is
/// asked to retake it, and when the retake is identical too the operator sees
/// a notice with the agent's explanation instead of two equal pictures.
#[tokio::test]
async fn identical_pictures_ask_for_a_retake_then_show_a_notice() {
    let f = Fixture::new().await;
    pick(&f, "k1", "Make the save button green").await;
    let commit = commit_for(&f, "D1");

    let asked = message(done(&f, "D1", &commit, Vec::new(), None).await);
    assert!(
        asked.contains("identical") && asked.contains("steps"),
        "{asked}"
    );
    let first = view(&f, "D1").await;
    assert_eq!(first.note.status, NoteStatus::Done);
    assert!(first.note.after_asset.is_none(), "nothing was kept");
    assert_eq!(
        archon_core::design::no_visible_change(&first.note),
        None,
        "not yet: the agent may retake"
    );

    let told = message(
        done(
            &f,
            "D1",
            &commit,
            Vec::new(),
            Some("Only the hover colour changed"),
        )
        .await,
    );
    assert!(told.contains("still matches"), "{told}");
    let second = view(&f, "D1").await;
    assert!(second.note.after_asset.is_none());
    let notice =
        archon_core::design::no_visible_change(&second.note).expect("a notice for the operator");
    assert!(
        notice.contains("Only the hover colour changed"),
        "the agent's explanation is shown: {notice}"
    );
}

/// A retake in the state that shows the change keeps its picture, and the
/// notice goes with it.
#[tokio::test]
async fn a_retake_in_the_right_state_keeps_its_picture() {
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    pick(&f, "k1", "Restyle the dialog").await;
    let commit = commit_for(&f, "D1");
    message(done(&f, "D1", &commit, Vec::new(), None).await);

    browser.captures_return([jpeg(48, 48)]);
    let steps = vec![click("button.new-screen")];
    message(done(&f, "D1", &commit, steps.clone(), Some("The dialog")).await);
    looked(&f, "D1").await;
    let shown = view(&f, "D1").await;
    let after = shown.note.after_asset.clone().expect("an after picture");
    assert_eq!(asset_steps(&f, &after).await, steps);
    assert_eq!(archon_core::design::no_visible_change(&shown.note), None);
}

/// A step that finds nothing is said in words the agent can act on.
#[tokio::test]
async fn a_step_that_finds_nothing_is_reported_to_the_agent() {
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    pick(&f, "k1", "Restyle the dialog").await;
    let commit = commit_for(&f, "D1");
    browser.finds_no_elements();
    let told = message(done(&f, "D1", &commit, vec![click("button.gone")], None).await);
    assert!(
        told.contains("step 1") && told.contains("button.gone"),
        "{told}"
    );
    assert!(note(&f, "D1").await.after_asset.is_none());
}

/// The agent may retake its own done note, and is told plainly when it may
/// not: never "is not yours".
#[tokio::test]
async fn a_second_report_on_a_done_note_is_a_retake_or_says_why_not() {
    let f = Fixture::new().await;
    pick(&f, "k1", "Make the save button green").await;
    let commit = commit_for(&f, "D1");
    done(&f, "D1", &commit, Vec::new(), None)
        .await
        .expect("D1 done");

    let working = report(&f, "D1", AgentNoteStatus::Working, None, None).await;
    let said = why(working, DesignRefusal::NotYours);
    assert!(
        said.contains("already done") && !said.contains("is not yours"),
        "{said}"
    );

    let other = f.commit(
        "other.css",
        "a { color: red }\n",
        "Other\n\nArchon-Note: D1\n",
    );
    let said = why(
        done(&f, "D1", &other, Vec::new(), None).await,
        DesignRefusal::NotYours,
    );
    assert!(said.contains(&commit[..7.min(commit.len())]), "{said}");

    let said = why(
        report(&f, "D9", AgentNoteStatus::Done, Some(commit), None).await,
        DesignRefusal::NotYours,
    );
    assert!(said.contains("not a note of this item"), "{said}");
}

/// A note the operator sent again or the agent failed is closed: the refusal
/// names its state.
#[tokio::test]
async fn a_closed_note_cannot_be_retaken() {
    let f = Fixture::new().await;
    pick(&f, "k1", "Make the save button green").await;
    report(&f, "D1", AgentNoteStatus::Failed, None, Some("cannot"))
        .await
        .expect("failed");
    let commit = commit_for(&f, "D1");
    let said = why(
        done(&f, "D1", &commit, Vec::new(), None).await,
        DesignRefusal::NotYours,
    );
    assert!(said.contains("failed") && said.contains("closed"), "{said}");
}

/// The operator's own picture is theirs: the agent's steps retake a page
/// capture, never a sketch the operator drew.
#[tokio::test]
async fn the_operators_sketch_is_not_replaced_by_a_retaken_before_picture() {
    use base64::Engine;
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    let uploaded = match f
        .operator(Request::DesignUpload {
            session: f.session.clone(),
            media_type: "image/jpeg".into(),
            data: base64::engine::general_purpose::STANDARD.encode(jpeg(32, 32)),
            name: None,
            sketch: Some("[]".into()),
            base: None,
            blank: false,
        })
        .await
        .expect("sketch uploaded")
    {
        Reply::DesignResolved(view) => view.asset.expect("a stored sketch"),
        other => panic!("{other:?}"),
    };
    let added = match f
        .operator(Request::DesignNoteAdd {
            session: f.session.clone(),
            client_key: "k1".into(),
            text: "Make it look like this".into(),
            asset: Some(uploaded.clone()),
            send_picture: true,
            details_text: None,
            follows: None,
            refs: Vec::new(),
        })
        .await
        .expect("note added")
    {
        Reply::DesignNote(view) => view.note,
        other => panic!("{other:?}"),
    };
    assert_eq!(added.before_asset.as_ref(), Some(&uploaded));

    let from = browser.calls(|c| c.captures.len());
    browser.captures_return([jpeg(30, 30)]);
    report_working(&f, "D1", vec![click("button.new-screen")]).await;
    assert_eq!(
        note(&f, "D1").await.before_asset.as_ref(),
        Some(&uploaded),
        "the sketch is still the before picture"
    );
    assert_eq!(
        browser.calls(|c| c.captures.len()),
        from,
        "no picture was taken over it"
    );
}

/// While the session finishes its pictures are frozen. A retake that is
/// already waiting for the item lock when Finish takes it (and moves the
/// session to Finishing) is refused when it gets the lock: it must not run
/// against the pictures Finish just took.
#[tokio::test]
async fn a_retake_waiting_through_finish_is_refused() {
    let f = Fixture::new().await;
    pick(&f, "k1", "Make the save button green").await;
    let commit = commit_for(&f, "D1");
    message(done(&f, "D1", &commit, Vec::new(), None).await);

    let lock = f.h.ctx.design.item_lock_for_tests(&f.item);
    let guard = lock.lock().await;
    let retake = done(
        &f,
        "D1",
        &commit,
        Vec::new(),
        Some("Only the hover changed"),
    );
    let finish = async {
        // The retake has read the session (Live) and waits for the lock.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        {
            let mut store = f.h.ctx.store.lock().await;
            let current = store.design_session(&f.session).unwrap().unwrap();
            store
                .design_session_transition(
                    &f.session,
                    archon_core::design::SessionState::Live,
                    archon_core::design::SessionState::Finishing,
                    Some(archon_queue::store::FinishRecord {
                        capture: "capture-1".into(),
                        head: commit.clone(),
                        note_version: current.note_version,
                        choices: None,
                    }),
                    false,
                )
                .unwrap();
        }
        drop(guard);
    };
    let (reply, ()) = tokio::join!(retake, finish);
    refused(&reply, DesignRefusal::Finishing);
    assert!(
        note(&f, "D1").await.after_asset.is_none(),
        "the frozen pictures are as they were"
    );
}

const UNCHECKED: &str = "No reliable picture yet";

async fn add_follow_up(f: &Fixture, parent: &str) -> DesignNote {
    match f
        .operator(Request::DesignNoteAdd {
            session: f.session.clone(),
            client_key: "follow".into(),
            text: "The wrong photo is attached".into(),
            asset: None,
            send_picture: true,
            details_text: None,
            follows: Some(parent.into()),
            refs: Vec::new(),
        })
        .await
        .expect("follow-up added")
    {
        Reply::DesignNote(view) => view.note,
        other => panic!("DesignNoteAdd replied {other:?}"),
    }
}

/// The picture the agent is given to read, and its own `git add .`.
fn assert_never_committed(f: &Fixture, file: &str, bytes: &[u8]) {
    let worktree = &f.worktree.worktree;
    assert_eq!(std::fs::read(worktree.join(file)).unwrap(), bytes);
    let status = git(
        worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    );
    assert_eq!(status.trim(), "", "the held picture is ignored");
}

/// A popup note pictured without its popup: nothing is evidence until the
/// agent has looked, and one it calls wrong is never kept.
#[tokio::test]
async fn an_after_picture_is_not_evidence_until_the_agent_has_looked() {
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    pick(&f, "k1", "Fix the chooser popup").await;
    let commit = commit_for(&f, "D1");
    browser.captures_return([jpeg(24, 24)]);

    let told = message(done(&f, "D1", &commit, Vec::new(), None).await);
    assert!(
        told.contains("picture_ok") && told.contains("picture_wrong"),
        "{told}"
    );
    let shown = held(&f, "D1").expect("a picture to check");
    assert_never_committed(&f, &shown, &jpeg(24, 24));
    let unchecked = note(&f, "D1").await;
    assert!(unchecked.after_asset.is_none(), "not kept unchecked");
    assert!(no_picture(&unchecked).unwrap().starts_with(UNCHECKED));

    let silent = judge(&f, "D1", AgentNoteStatus::PictureWrong, None).await;
    assert!(silent.unwrap_err().to_string().contains("reply"));
    judge(
        &f,
        "D1",
        AgentNoteStatus::PictureWrong,
        Some("The popup is not open"),
    )
    .await
    .expect("dropped");
    let dropped = note(&f, "D1").await;
    assert!(dropped.after_asset.is_none());
    assert!(
        no_picture(&dropped)
            .unwrap()
            .contains("The popup is not open")
    );
    assert_eq!(held(&f, "D1"), None, "the wrong picture is not left behind");
    let nothing = judge(&f, "D1", AgentNoteStatus::PictureOk, None).await;
    assert!(
        nothing
            .unwrap_err()
            .to_string()
            .contains("no picture waiting")
    );

    let shots = browser.calls(|c| c.captures.len());
    let Reply::DesignFinish(review) = finish(&f, false).await.expect("review") else {
        panic!("expected a Finish review");
    };
    assert_eq!(browser.calls(|c| c.captures.len()), shots, "no final taken");
    assert!(review.cards[0].asset.is_none());
    let caption = review.cards[0].caption.as_deref().unwrap();
    assert!(caption.contains("The popup is not open"), "{caption}");
}

#[tokio::test]
async fn a_stored_after_picture_found_wrong_is_dropped() {
    let f = Fixture::new().await;
    pick(&f, "k1", "Fix the chooser popup").await;
    let commit = commit_for(&f, "D1");
    f.factory.browser(0).captures_return([jpeg(24, 24)]);
    done_and_looked(&f, "D1", &commit, Vec::new()).await;
    assert!(note(&f, "D1").await.after_asset.is_some());

    judge(&f, "D1", AgentNoteStatus::PictureWrong, Some("Wrong item"))
        .await
        .expect("dropped");
    let note = note(&f, "D1").await;
    assert!(note.after_asset.is_none());
    assert!(no_picture(&note).unwrap().contains("Wrong item"));
}

/// A popup preview that needs arrow keys, and a search that needs typing.
#[tokio::test]
async fn steps_type_and_press_keys() {
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    pick(&f, "k1", "Simplify the results page").await;
    let commit = commit_for(&f, "D1");
    let press = |key: &str| UiStep::Press { key: key.into() };

    let nonsense = done(&f, "D1", &commit, vec![press("Hyper+x")], None).await;
    assert!(nonsense.unwrap_err().to_string().contains("not a key"));

    let steps = vec![
        click("input.search"),
        UiStep::Type {
            text: "plates".into(),
        },
        press("Enter"),
        press("ArrowRight"),
    ];
    let from = browser.calls(|c| c.ops.len());
    browser.captures_return([jpeg(30, 30)]);
    done_and_looked(&f, "D1", &commit, steps.clone()).await;
    assert_eq!(
        browser.calls(|c| c.ops[from..].to_vec()),
        [
            "reload", "settle", "input 3", "settle", "input 1", "settle", "input 2", "settle",
            "input 2", "settle", "capture"
        ]
    );
    let after = note(&f, "D1").await.after_asset.unwrap();
    assert_eq!(asset_steps(&f, &after).await, steps);
}

/// The operator previews a tablet; the note was written on a desktop.
#[tokio::test]
async fn pictures_are_taken_at_the_notes_viewport() {
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    pick(&f, "k1", "Simplify the results page").await;
    f.operator(Request::DesignViewport {
        session: f.session.clone(),
        preset: ViewportPreset::Tablet,
    })
    .await
    .expect("tablet");
    let commit = commit_for(&f, "D1");
    browser.captures_return([jpeg(30, 30)]);
    done_and_looked(&f, "D1", &commit, Vec::new()).await;

    let after = note(&f, "D1").await.after_asset.unwrap();
    let asset =
        f.h.ctx
            .store
            .lock()
            .await
            .design_asset(&f.item, &after)
            .unwrap()
            .unwrap();
    assert_eq!(asset.capture.unwrap().viewport.width, 1440);
    let preview = browser.calls(|c| c.viewports.last().map(|v| v.width));
    assert_eq!(preview, Some(834), "the operator's viewport is put back");
}

#[tokio::test]
async fn a_blank_page_or_a_missing_element_is_no_picture() {
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    pick(&f, "k1", "Restyle the chooser").await;
    let commit = commit_for(&f, "D1");

    browser.finds_no_elements();
    let shots = browser.calls(|c| c.captures.len());
    let told = message(done(&f, "D1", &commit, Vec::new(), None).await);
    assert!(told.contains("is not on a fresh load"), "{told}");
    assert_eq!(browser.calls(|c| c.captures.len()), shots);

    browser.renders_blank();
    let wait = vec![UiStep::Wait { ms: 1 }];
    let told = message(done(&f, "D1", &commit, wait, None).await);
    assert!(told.contains("blank"), "{told}");
    let note = note(&f, "D1").await;
    assert!(note.after_asset.is_none());
    assert!(no_picture(&note).unwrap().contains("blank"));
}

/// The final picture showed an error screen, another item, or nothing: it is
/// kept only when it shows what the checked after picture shows.
#[tokio::test]
async fn a_final_picture_unlike_the_checked_one_is_not_kept() {
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    pick(&f, "k1", "Simplify the results page").await;
    let commit = commit_for(&f, "D1");
    browser.captures_return([jpeg(24, 24)]);
    done_and_looked(&f, "D1", &commit, Vec::new()).await;

    browser.captures_return([jpeg(50, 50)]);
    let Reply::DesignFinish(review) = finish(&f, false).await.expect("review") else {
        panic!("expected a Finish review");
    };
    assert!(review.cards[0].asset.is_none());
    assert!(review.cards[0].not_found, "the operator may still capture");
    let caption = review.cards[0].caption.as_deref().unwrap();
    assert!(caption.contains("no longer shows"), "{caption}");
    let first = note(&f, "D1").await;
    assert!(first.final_asset.is_none());
    assert!(no_final(&first).is_some());

    browser.renders_blank();
    let Reply::DesignFinish(review) = finish(&f, true).await.expect("review") else {
        panic!("expected a Finish review");
    };
    let caption = review.cards[0].caption.as_deref().unwrap();
    assert!(caption.contains("blank"), "{caption}");
    assert!(note(&f, "D1").await.final_asset.is_none());
}

/// A follow-up saying "the wrong photo is attached" must not carry it on.
#[tokio::test]
async fn a_follow_up_takes_only_a_checked_picture() {
    let f = Fixture::new().await;
    pick(&f, "k1", "Fix the chooser popup").await;
    let commit = commit_for(&f, "D1");
    f.factory.browser(0).captures_return([jpeg(24, 24)]);
    message(done(&f, "D1", &commit, Vec::new(), None).await);

    let follow = add_follow_up(&f, "D1").await;
    assert_eq!(follow.before_asset, None, "{follow:?}");
    assert!(!follow.send_picture);
}

#[tokio::test]
async fn only_the_latest_held_picture_of_an_open_note_can_be_kept() {
    let f = Fixture::new().await;
    pick(&f, "k1", "Restyle the dialog").await;
    let commit = commit_for(&f, "D1");
    f.factory.browser(0).captures_return([jpeg(24, 24)]);
    message(done(&f, "D1", &commit, vec![click("button.a")], None).await);
    let first = held(&f, "D1").unwrap();
    message(done(&f, "D1", &commit, vec![click("button.b")], None).await);
    let second = held(&f, "D1").unwrap();
    assert_ne!(first, second);
    for read in [None, Some(first)] {
        let refused = judge_file(&f, "D1", AgentNoteStatus::PictureOk, read, None).await;
        assert!(refused.is_err(), "{refused:?}");
        assert!(note(&f, "D1").await.after_asset.is_none());
    }
    looked(&f, "D1").await;
    assert!(note(&f, "D1").await.after_asset.is_some());
}

#[tokio::test]
async fn a_held_before_picture_dies_with_the_report_that_closes_its_note() {
    let f = Fixture::new().await;
    pick(&f, "k1", "Restyle the dialog").await;
    f.factory.browser(0).captures_return([jpeg(24, 24)]);
    let steps = vec![click("button.dialog")];
    report_working(&f, "D1", steps).await;
    let file = held(&f, "D1").expect("a before picture to check");
    let before = note(&f, "D1").await.before_asset;
    report(
        &f,
        "D1",
        AgentNoteStatus::Failed,
        None,
        Some("not possible"),
    )
    .await
    .expect("failed");
    let late = judge_file(&f, "D1", AgentNoteStatus::PictureOk, Some(file), None).await;
    assert!(late.is_err(), "{late:?}");
    assert_eq!(note(&f, "D1").await.before_asset, before);
}

#[tokio::test]
async fn holding_a_picture_leaves_files_already_there_alone() {
    let f = Fixture::new().await;
    let directory = f.worktree.worktree.join(".archon/design");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join(".gitignore"), "mine\n").unwrap();
    std::fs::write(directory.join("D1-after.jpg"), "mine too").unwrap();
    pick(&f, "k1", "Restyle the button").await;
    let commit = commit_for(&f, "D1");
    f.factory.browser(0).captures_return([jpeg(24, 24)]);
    done_and_looked(&f, "D1", &commit, vec![click("button.a")]).await;
    let read = |name: &str| std::fs::read_to_string(directory.join(name)).unwrap();
    assert_eq!(read(".gitignore"), "mine\n");
    assert_eq!(read("D1-after.jpg"), "mine too");
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 2);
}

#[tokio::test]
async fn finish_reloads_the_query_and_fragment_the_checked_picture_showed() {
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    pick(&f, "k1", "Simplify the results").await;
    let commit = commit_for(&f, "D1");
    browser.is_at("/?q=books#results");
    browser.captures_return([jpeg(24, 24)]);
    done_and_looked(&f, "D1", &commit, Vec::new()).await;
    let after = note(&f, "D1").await.after_asset.expect("an after picture");
    let shown = f.h.ctx.store.lock().await.design_asset(&f.item, &after);
    let target = shown.unwrap().unwrap().target.expect("where it was taken");
    assert_eq!(target.path, "/?q=books#results");

    browser.is_at("/");
    let from = browser.calls(|c| c.navigated.len());
    browser.captures_return([jpeg(24, 24)]);
    finish(&f, false).await.expect("review");
    let visited = browser.calls(|c| c.navigated[from..].to_vec());
    assert!(
        visited.iter().any(|url| url.ends_with("/?q=books#results")),
        "{visited:?}"
    );
}

/// `done` with `path` on a new page note, the browser ending up at `location`.
/// Returns what the kept picture records and the URLs navigated to meanwhile.
async fn done_with_path(path: &str, location: &str) -> (String, Vec<String>) {
    let f = Fixture::new().await;
    let browser = f.factory.browser(0);
    crate::design_session::add(&f, "k1", "A new screen").await;
    report(&f, "D1", AgentNoteStatus::Working, None, None)
        .await
        .expect("working");
    let commit = commit_for(&f, "D1");
    browser.is_at(location);
    browser.captures_return([jpeg(24, 24)]);
    let from = browser.calls(|c| c.navigated.len());
    let told = f
        .as_agent(Request::DesignNoteReport {
            id: "D1".into(),
            status: AgentNoteStatus::Done,
            reply: None,
            commit: Some(commit),
            no_change: false,
            path: Some(path.into()),
            steps: Vec::new(),
            caller: Some(f.agent.clone()),
        })
        .await;
    message(told);
    let navigated = browser.calls(|c| c.navigated[from..].to_vec());
    looked(&f, "D1").await;
    let after = note(&f, "D1").await.after_asset.expect("an after picture");
    let shown = f.h.ctx.store.lock().await.design_asset(&f.item, &after);
    let target = shown.unwrap().unwrap().target.expect("where it was taken");
    (target.path, navigated)
}

#[tokio::test]
async fn a_done_path_already_open_records_its_query_and_fragment() {
    // The stand-in browser is on `/`, so this path is reloaded, not navigated to.
    let (recorded, navigated) = done_with_path("/", "/?tab=2#keys").await;
    assert!(navigated.is_empty(), "{navigated:?}");
    assert_eq!(recorded, "/?tab=2#keys");
}

#[tokio::test]
async fn a_done_path_that_redirects_records_where_it_ended_up() {
    let (recorded, navigated) = done_with_path("/settings", "/login?next=settings").await;
    assert!(
        navigated.iter().any(|url| url.ends_with("/settings")),
        "{navigated:?}"
    );
    assert_eq!(recorded, "/login?next=settings");
}
