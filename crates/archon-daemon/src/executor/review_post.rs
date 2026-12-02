//! A review item's required pull request comment. The lead hands Archon its
//! verdict and the prepared comment before it posts, so Archon keeps them with
//! the frozen head. A post the engine's approval refuses leaves the review
//! passed with the post owed, and the operator is asked to authorize it. A
//! retry while the pull request's head is unchanged posts the kept comment on
//! the kept verdict, without reviewing again; a moved head drops them.

use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId};
use archon_core::notify::NotificationKind;
use archon_core::pull_request::OntoPullRequest;
use archon_core::queue::QueueItem;
use archon_core::run::{PipelineRun, StageRun, StageState};
use archon_pipeline::review::{reviewed_fork, reviewed_head, verified_reviewers};
use archon_queue::Store;
use archon_queue::store::FinishWrites;
use archon_queue::store::keys::REVIEW_POST_PREFIX;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::gh;
use crate::context::DaemonContext;
use crate::worktree::stack::is_commit_id;

/// The record key a lead reports its post under.
pub(crate) const FIELD: &str = "publication";
/// Most characters of the approval's reason that are kept.
const MAX_REASON_CHARS: usize = 1_000;
/// GitHub refuses a comment over 65,536 characters.
const MAX_BODY_CHARS: usize = 65_536;

/// Where a lead's post stands, as its record reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PostState {
    /// Written and about to be posted.
    Prepared,
    Posted,
    /// The engine's approval, or another permission check, refused the post.
    Refused,
}

/// The `publication` a lead's record carries.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reported {
    state: PostState,
    /// Verbatim, as the lead will post it.
    body: Option<String>,
    reason: Option<String>,
}

/// A passed review whose comment is not on the pull request yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeptPost {
    /// The run whose reviewers passed the head.
    pub run: PipelineRunId,
    /// The stage that holds the review, whose verified record this is.
    pub stage: String,
    /// The frozen head they passed.
    pub head: String,
    /// Where the change they read starts, as Archon recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<String>,
    /// The reviewer agents Archon verified for the pass.
    pub reviewers: Vec<String>,
    pub body: String,
    pub state: PostState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What a verified record's `publication` does to the kept post.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Change {
    Keep(Box<KeptPost>),
    Forget,
    Unchanged,
}

/// Where `item`'s kept post is stored, for a caller that drops it in a
/// transaction of its own.
pub(crate) fn key(item: &QueueItemId) -> String {
    format!("{REVIEW_POST_PREFIX}{item}")
}

/// The pull request a `review` item reads; `None` for any other item.
fn reviewed_pr(item: &QueueItem) -> Option<&OntoPullRequest> {
    item.onto.as_deref().filter(|onto| onto.review_only)
}

/// The `publication` `structured` reports: `None` without one, `Err` saying
/// what is wrong with one that cannot be read.
fn reported(structured: Option<&Value>) -> Result<Option<Reported>, String> {
    let Some(publication) = structured.and_then(|s| s.get(FIELD)) else {
        return Ok(None);
    };
    let shape = "`publication` is `{\"state\": \"prepared\" | \"posted\" | \"refused\", \
                 \"body\": \"<the comment>\", \"reason\": \"<the approval's reason>\"}`";
    let Some(fields) = publication.as_object() else {
        return Err(format!("{shape}, not {publication}"));
    };
    let state = fields.get("state").cloned().map(serde_json::from_value);
    let Some(Ok(state)) = state else {
        return Err(format!(
            "`publication.state` is not one Archon knows: {shape}"
        ));
    };
    let body = match fields.get("body") {
        None | Some(Value::Null) => None,
        Some(Value::String(body)) => Some(body.clone()),
        Some(other) => return Err(format!("`publication.body` is not text ({other}): {shape}")),
    };
    let reason = match fields.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(reason)) => Some(reason.trim()),
        Some(other) => {
            return Err(format!(
                "`publication.reason` is not text ({other}): give the approval's reason word \
                 for word, as a string. {shape}"
            ));
        }
    };
    let reason = reason.filter(|reason| !reason.is_empty());
    Ok(Some(Reported {
        state,
        body,
        reason: reason.map(|reason| super::clip(reason, MAX_REASON_CHARS)),
    }))
}

/// Why `body` cannot be posted as the review of `head`, if it cannot. It must
/// name the head, so a post that lands after a push still says what passed.
fn body_problem(body: &str, head: &str) -> Option<String> {
    assert!(is_commit_id(head), "a review reads a full commit id");
    if body.trim().is_empty() {
        return Some(
            "`publication.body` is empty: give the comment exactly as you will post it".into(),
        );
    }
    let chars = body.chars().count();
    if chars > MAX_BODY_CHARS {
        return Some(format!(
            "`publication.body` is {chars} characters, and GitHub refuses a comment over \
             {MAX_BODY_CHARS}: shorten the comment, then submit it again"
        ));
    }
    if !body
        .to_ascii_lowercase()
        .contains(&head.to_ascii_lowercase())
    {
        return Some(format!(
            "`publication.body` does not name the head it reviewed: put the full commit \
             `{head}` in the comment, so wherever and whenever it lands it says which commit passed"
        ));
    }
    assert!(chars > 0, "a comment to post says something");
    None
}

/// The post kept for `item`, whatever head it was kept for.
pub(crate) fn load(store: &Store, item: &QueueItemId) -> Result<Option<KeptPost>, ArchonError> {
    let Some(raw) = store.kv_get(&key(item))? else {
        return Ok(None);
    };
    let kept: KeptPost = serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("kept review post of {item}: {e}")))?;
    let valid = is_commit_id(&kept.head)
        && kept.state != PostState::Posted
        && !kept.reviewers.is_empty()
        && body_problem(&kept.body, &kept.head).is_none();
    if !valid {
        return Err(ArchonError::Corrupt(format!(
            "kept review post of {item} is not a postable pass: {raw}"
        )));
    }
    Ok(Some(kept))
}

/// The post kept for `item`'s frozen head: its earlier reviewers' pass stands
/// for a run that only posts it. `None` for any other item.
pub(crate) fn kept(store: &Store, item: &QueueItem) -> Result<Option<KeptPost>, ArchonError> {
    let Some(onto) = reviewed_pr(item) else {
        return Ok(None);
    };
    let kept = load(store, &item.id)?;
    Ok(kept.filter(|kept| kept.head.eq_ignore_ascii_case(&onto.head_sha)))
}

/// What `checked`, the verified record of `stage`, makes of the post kept
/// beside it, `earlier`; `Err` says why a reported post cannot be kept.
fn change(
    onto: &OntoPullRequest,
    stage: &StageRun,
    checked: Option<&Value>,
    earlier: Option<&KeptPost>,
    settling: bool,
) -> Result<Change, String> {
    assert!(is_commit_id(&onto.head_sha), "frozen at enqueue");
    let Some(reported) = reported(checked)? else {
        return Ok(Change::Unchanged);
    };
    if reported.state == PostState::Posted {
        // A precheck's report precedes the gate, which still carries the kept pass.
        return Ok(if settling {
            Change::Forget
        } else {
            Change::Unchanged
        });
    }
    let (Some(head), Some(reviewers)) = (reviewed_head(checked), verified_reviewers(checked))
    else {
        // A failed or unreviewed verdict leaves no pass to keep.
        return Ok(Change::Unchanged);
    };
    if !head.eq_ignore_ascii_case(&onto.head_sha) {
        return Err(format!(
            "the review passed `{head}`, not `{}`, the head this item froze: post nothing",
            onto.head_sha
        ));
    }
    let reviewers = reviewer_set(reviewers);
    let same = earlier.filter(|kept| kept.head == head && kept.stage == stage.stage_id);
    let credited = same.filter(|kept| reviewer_set(kept.reviewers.clone()) == reviewers);
    let ours = same.filter(|kept| kept.run == stage.run);
    let body = chosen_body(reported.body, credited, ours, &head)?;
    assert!(!reviewers.is_empty(), "a verified pass names its reviewers");
    Ok(Change::Keep(Box::new(KeptPost {
        run: credited.map_or_else(|| stage.run.clone(), |kept| kept.run.clone()),
        stage: stage.stage_id.clone(),
        fork: reviewed_fork(checked).or_else(|| credited.and_then(|kept| kept.fork.clone())),
        head,
        reviewers,
        body,
        state: reported.state,
        reason: reported.reason,
    })))
}

/// `agents` in one order, each once, so a pass's reviewers compare as a set.
pub(crate) fn reviewer_set(mut agents: Vec<String>) -> Vec<String> {
    agents.sort_unstable();
    agents.dedup();
    assert!(
        agents.windows(2).all(|pair| pair[0] < pair[1]),
        "sorted and unique"
    );
    agents
}

/// The comment to keep for `head`: the one reported, or the one kept beside
/// it, `credited` to the same reviewers or kept by the same run (`ours`). A
/// pass credited to earlier reviewers posts their comment unchanged.
fn chosen_body(
    reported: Option<String>,
    credited: Option<&KeptPost>,
    ours: Option<&KeptPost>,
    head: &str,
) -> Result<String, String> {
    let body = match (reported, credited.or(ours)) {
        (Some(body), Some(kept)) if body != kept.body && credited.is_some() => {
            return Err(format!(
                "`publication.body` differs from the comment kept for `{head}`: post the kept \
                 comment exactly as kept, or review again for a new one"
            ));
        }
        (Some(body), _) => body,
        (None, Some(kept)) => kept.body.clone(),
        (None, None) => {
            return Err(
                "`publication.body` is missing: give the comment exactly as you will post it"
                    .into(),
            );
        }
    };
    if let Some(problem) = body_problem(&body, head) {
        return Err(problem);
    }
    assert!(
        credited.is_none_or(|kept| kept.body == body),
        "a credited pass posts its kept comment"
    );
    Ok(body)
}

/// Refuse a `publication` in `structured` from a stage of `run` that does not
/// `hold_review` of a `review` item, whichever check its submission takes.
pub(crate) fn refuse_unowned(
    store: &Store,
    run: &PipelineRun,
    structured: Option<&Value>,
    holds_review: bool,
) -> Result<(), ArchonError> {
    if holds_review || structured.is_none_or(|s| s.get(FIELD).is_none()) {
        return Ok(());
    }
    let item = store.item(&run.item)?;
    assert_eq!(item.id, run.item, "the run's own item");
    if reviewed_pr(&item).is_none() {
        return Ok(());
    }
    Err(ArchonError::Invalid(format!(
        "only the stage that holds this item's review reports its post: drop `{FIELD}`"
    )))
}

/// Keep what `stage`'s lead reports of its post in `checked`, a record whose
/// review Archon verified, before it posts. A report from a stage that does not
/// `hold_review`, or one that cannot be kept, is refused, so nothing is posted
/// that a refusal would lose.
pub(crate) fn record(
    store: &mut Store,
    (run, stage): (&PipelineRun, &StageRun),
    checked: Option<&Value>,
    holds_review: bool,
) -> Result<(), ArchonError> {
    assert_eq!(stage.run, run.id, "the stage is of the run");
    let item = store.item(&run.item)?;
    assert_eq!(item.id, run.item, "the run's own item");
    let Some(onto) = reviewed_pr(&item) else {
        return Ok(());
    };
    if checked.is_none_or(|checked| checked.get(FIELD).is_none()) {
        return Ok(());
    }
    if !holds_review {
        return Err(ArchonError::Invalid(format!(
            "only the stage that holds this item's review reports its post: drop `{FIELD}`"
        )));
    }
    let earlier = load(store, &item.id)?;
    match change(onto, stage, checked, earlier.as_ref(), false) {
        Ok(Change::Keep(kept)) => store.kv_set(&key(&item.id), &serde_json::to_string(&kept)?),
        Ok(Change::Forget | Change::Unchanged) => Ok(()),
        Err(why) => Err(ArchonError::Invalid(format!(
            "{why}. Archon keeps nothing of this post."
        ))),
    }
}

/// What finishing a review item's run knows that needs Aether: whether its
/// leads delegated reviewers of their own, so it reviewed again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Finishing {
    reviewed_again: bool,
}

/// Read, before `run` finishes, what [`finishing`] needs beyond the store: only
/// for a run that did not succeed while another run's pass is kept.
pub(crate) async fn before_finish(
    ctx: &DaemonContext,
    run: &PipelineRun,
    succeeded: bool,
) -> Result<Finishing, ArchonError> {
    let earlier = {
        let store = ctx.store.lock().await;
        load(&store, &run.item)?
    };
    let Some(earlier) = earlier.filter(|kept| !succeeded && kept.run != run.id) else {
        return Ok(Finishing::default());
    };
    assert!(is_commit_id(&earlier.head), "kept for a full commit id");
    let stages = ctx.store.lock().await.stage_runs(&run.id)?;
    let mut reviewed_again = false;
    for stage in stages.iter().filter(|s| s.stage_id == earlier.stage) {
        match super::review::delegated_reviewers(ctx, stage).await {
            Ok(delegated) => reviewed_again |= delegated,
            Err(error) => {
                // Unknown counts as reviewed again: dropping the pass only costs a new review.
                tracing::warn!(stage = %stage.id, %error, "a failed retry's reviewers are unknown; its kept pass is dropped");
                reviewed_again = true;
            }
        }
    }
    Ok(Finishing { reviewed_again })
}

/// What finishing `run` writes beside it, in the same store transaction: the
/// kept post its final record leaves, and the blocker for a post still owed,
/// whose text is returned too. A run that does not succeed drops a pass it made
/// itself, or any pass once it reviewed again.
pub(crate) fn finishing(
    store: &Store,
    run: &PipelineRun,
    succeeded: bool,
    known: Finishing,
) -> Result<(FinishWrites, Option<String>), ArchonError> {
    let item = store.item(&run.item)?;
    assert_eq!(item.id, run.item, "the run's own item");
    let mut writes = FinishWrites::default();
    let Some(onto) = reviewed_pr(&item) else {
        return Ok((writes, None));
    };
    let earlier = load(store, &item.id)?;
    if !succeeded {
        let drops = earlier.is_some_and(|kept| kept.run == run.id || known.reviewed_again);
        if drops {
            writes.delete.push(key(&item.id));
        }
        return Ok((writes, None));
    }
    let (owed, unread) = settled_post(store, run, onto, earlier)?;
    match &owed {
        Some(owed) => writes
            .set
            .push((key(&item.id), serde_json::to_string(owed)?)),
        None => writes.delete.push(key(&item.id)),
    }
    // A final report that cannot be read never passes for a routine success.
    let text = match (&owed, unread.as_deref()) {
        (Some(owed), unread) => owed_text(&item, onto, owed, unread),
        (None, Some(unread)) => unread_text(&item, onto, unread),
        (None, None) => return Ok((writes, None)),
    };
    let notice = super::finish::notification(
        NotificationKind::Blocker,
        &text,
        Some(&item.id),
        Some(&run.id),
    );
    writes.notices.push(notice);
    assert_eq!(writes.notices.len(), 1, "one blocker per owed post");
    Ok((writes, Some(text)))
}

/// The post a succeeded `run` leaves owed, from its review stage's final
/// record, and why that record's report could not be read, if it could not.
fn settled_post(
    store: &Store,
    run: &PipelineRun,
    onto: &OntoPullRequest,
    earlier: Option<KeptPost>,
) -> Result<(Option<KeptPost>, Option<String>), ArchonError> {
    let stages = store.stage_runs(&run.id)?;
    assert!(
        stages.iter().all(|s| s.run == run.id),
        "the run's own stages"
    );
    // Only the record that holds the pass Archon verified reports the post.
    let last = stages.iter().rev().find(|stage| {
        let structured = stage.structured.as_ref();
        stage.state == StageState::Completed
            && structured.is_some_and(|s| s.get(FIELD).is_some())
            && reviewed_head(structured).is_some()
    });
    let still = earlier.filter(|kept| kept.head.eq_ignore_ascii_case(&onto.head_sha));
    let Some(last) = last else {
        return Ok((still, None));
    };
    Ok(
        match change(onto, last, last.structured.as_ref(), still.as_ref(), true) {
            Ok(Change::Keep(kept)) => (Some(*kept), None),
            Ok(Change::Forget) => (None, None),
            Ok(Change::Unchanged) => (still, None),
            Err(why) => (still, Some(why)),
        },
    )
}

/// The blocker that names a passed review's owed post and how to authorize it.
fn owed_text(
    item: &QueueItem,
    onto: &OntoPullRequest,
    owed: &KeptPost,
    unread: Option<&str>,
) -> String {
    assert!(owed.state != PostState::Posted, "only an owed post is told");
    assert!(is_commit_id(&owed.head), "kept for a full commit id");
    let why = match (owed.state, owed.reason.as_deref(), unread) {
        (_, _, Some(unread)) => format!("its final report could not be read: {unread}"),
        (PostState::Refused, Some(reason), None) => format!("the approval refused it: {reason}"),
        (PostState::Refused, None, None) => "the approval refused it and gave no reason".into(),
        _ => "its lead did not post it".to_owned(),
    };
    format!(
        "Review passed, post refused: {} passed {} at `{}`, but its required comment is not on \
         the pull request ({why}). Archon keeps the verdict and the prepared comment. To deliver \
         it, allow the post in the engine's approval (its permission rules for posting a pull \
         request comment with `gh` on `{}`) and run `archon queue retry {}`: while the head is \
         unchanged it posts the kept comment without a new review. Or post it yourself: \
         `get_stage` of {} with stage `{}` shows it.",
        item.id,
        onto.pr.url(),
        owed.head,
        onto.pr.repository,
        item.id,
        item.id,
        owed.stage
    )
}

/// The blocker for a passed review whose final report of its post could not
/// be read, with no comment kept to post.
fn unread_text(item: &QueueItem, onto: &OntoPullRequest, unread: &str) -> String {
    assert!(is_commit_id(&onto.head_sha), "frozen at enqueue");
    assert!(!unread.is_empty(), "says what could not be read");
    format!(
        "Review passed, post refused or unconfirmed: {} passed {} at `{}`, but its final report \
         of the required comment could not be read ({unread}), and Archon keeps no comment to \
         post. Check the pull request: if the comment is missing, post it yourself or queue a \
         new `review` item onto it.",
        item.id,
        onto.pr.url(),
        onto.head_sha
    )
}

/// What a retry does with a kept post: its note, and whether the post is
/// dropped once the retry is queued, so the retry reviews again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetryPlan {
    pub note: String,
    pub drop: bool,
}

/// Before a retry of `item`: a kept post stays for a run that only posts it
/// while the pull request's head is still the one its reviewers passed, and a
/// `fresh` retry drops it. A moved head refuses the retry, which could only
/// review the frozen head again, and keeps refusing it while the post is kept.
pub(crate) async fn plan_retry(
    ctx: &DaemonContext,
    item: &QueueItem,
    fresh: bool,
) -> Result<Option<RetryPlan>, ArchonError> {
    let Some(onto) = reviewed_pr(item) else {
        return Ok(None);
    };
    let Some(kept) = load(&*ctx.store.lock().await, &item.id)? else {
        return Ok(None);
    };
    assert!(is_commit_id(&onto.head_sha), "frozen at enqueue");
    assert!(
        kept.head.eq_ignore_ascii_case(&onto.head_sha),
        "kept for the frozen head"
    );
    let live = live_head(ctx, item, onto).await?;
    let url = onto.pr.url();
    if !kept.head.eq_ignore_ascii_case(&live) {
        return Err(ArchonError::Invalid(format!(
            "{url}'s head moved from `{}`, the head {} reviewed, to `{live}`: its kept review \
             no longer holds, and a retry would review only the old head. Queue a new `review` \
             item onto {url} to review its new head",
            kept.head, item.id
        )));
    }
    if fresh {
        let note = format!(
            "a fresh retry starts over on a new branch, which carries no earlier reviewer: \
             the kept review of `{}` is dropped and the head is reviewed again",
            kept.head
        );
        return Ok(Some(RetryPlan { note, drop: true }));
    }
    let note = format!(
        "{url}'s head is still `{}`, which its review passed: this retry posts the kept \
         comment without reviewing again",
        kept.head
    );
    Ok(Some(RetryPlan { note, drop: false }))
}

/// Whether a retry of `item`, a review another item depends on, only delivers
/// its kept post: not `fresh`, with a pass kept for its frozen head, which
/// stands for the dependents while the retry runs.
pub(crate) fn delivers_only(
    store: &Store,
    item: &QueueItem,
    fresh: bool,
) -> Result<bool, ArchonError> {
    if fresh {
        return Ok(false);
    }
    let kept = kept(store, item)?;
    assert!(
        kept.as_ref().is_none_or(|kept| !kept.reviewers.is_empty()),
        "a kept pass names its reviewers"
    );
    Ok(kept.is_some())
}

/// The kept pass of `dependency`, a `review` item, that stands for its frozen
/// head while it is not settled as passed: what an item stacked on it reads.
pub(crate) fn standing_pass(
    store: &Store,
    dependency: &QueueItem,
) -> Result<Option<(String, String)>, ArchonError> {
    let Some(kept) = kept(store, dependency)? else {
        return Ok(None);
    };
    assert!(is_commit_id(&kept.head), "kept for a full commit id");
    let fork = kept.fork.filter(|fork| is_commit_id(fork));
    Ok(fork.map(|fork| (kept.head, fork)))
}

/// Forget `item`'s kept post, once a retry that reviews again is queued.
pub(crate) fn forget(store: &mut Store, item: &QueueItemId) -> Result<(), ArchonError> {
    store.kv_delete(&key(item))?;
    assert!(store.kv_get(&key(item))?.is_none(), "forgotten");
    Ok(())
}

/// The pull request's head as GitHub shows it now. An answer without one is
/// an error, never a moved head, so nothing kept is dropped on its account.
async fn live_head(
    ctx: &DaemonContext,
    item: &QueueItem,
    onto: &OntoPullRequest,
) -> Result<String, ArchonError> {
    let reference = item.repo.as_ref().ok_or_else(|| {
        ArchonError::Invalid(format!(
            "{} reviews a pull request but has no repository",
            item.id
        ))
    })?;
    let repo = ctx
        .store
        .lock()
        .await
        .repo(&crate::resolve::repo_ref(reference))?;
    let url = onto.pr.url();
    let viewed = gh::view_headed(&ctx.config.github.binary, &repo, &url)
        .await
        .map_err(|e| e.with_detail(&format!("reading {url}'s head before its review is posted")))?;
    let Some(live) = viewed.pr.head_ref_oid.filter(|head| !head.is_empty()) else {
        return Err(ArchonError::Unavailable(format!(
            "GitHub's answer for {url} gave no head commit, so Archon cannot tell whether the \
             reviewed head `{}` is still there; the kept review is unchanged: try again",
            onto.head_sha
        )));
    };
    assert!(is_commit_id(&live), "checked by gh");
    Ok(live)
}

/// Why the comment `structured` is about to post must not be posted: the pull
/// request's head moved off the frozen head its review read. Checked when a
/// review item's lead reports a `prepared` post, after its record was verified
/// and just before it posts. The caller drops the kept post once it has
/// confirmed, under the store lock, that the stage still holds the run.
pub(crate) async fn moved_before_post(
    ctx: &DaemonContext,
    run: &PipelineRun,
    structured: Option<&Value>,
) -> Result<Option<String>, ArchonError> {
    let item = ctx.store.lock().await.item(&run.item)?;
    assert_eq!(item.id, run.item, "the run's own item");
    let Some(onto) = reviewed_pr(&item) else {
        return Ok(None);
    };
    let prepared = reported(structured).map_err(ArchonError::Invalid)?;
    if prepared.is_none_or(|r| r.state != PostState::Prepared) {
        return Ok(None);
    }
    let live = live_head(ctx, &item, onto).await?;
    if live.eq_ignore_ascii_case(&onto.head_sha) {
        return Ok(None);
    }
    Ok(Some(format!(
        "{} moved from `{}`, the head this review read, to `{live}`: do not post this review. \
         Call `fail_task` saying the pull request moved; queue a new `review` item for its new \
         head",
        onto.pr.url(),
        onto.head_sha
    )))
}

/// The post kept for `item` as `get_stage` shows it beside its review stage
/// `stage_id`; empty for any other stage.
pub(crate) fn shown(
    store: &Store,
    item: &QueueItem,
    stage_id: &str,
) -> Result<String, ArchonError> {
    let Some(kept) = kept(store, item)?.filter(|kept| kept.stage == stage_id) else {
        return Ok(String::new());
    };
    assert!(!kept.body.is_empty(), "a kept post has its comment");
    let reason = kept.reason.as_deref().unwrap_or("none given");
    let fence = fence_for(&kept.body);
    Ok(format!(
        "\n\nkept review post (state {:?}, head {}, run {}, reason: {reason}), to post exactly \
         as kept:\n{fence}markdown\n{}\n{fence}",
        kept.state, kept.head, kept.run, kept.body
    ))
}

/// What a review item's lead is told of its post: how to report it, or the
/// kept verdict and comment that a run on an unchanged head only posts, and
/// whether it only delivers that, so it is told of no review to run.
pub(crate) fn section(store: &Store, item: &QueueItem) -> Result<(String, bool), ArchonError> {
    let Some(onto) = reviewed_pr(item) else {
        return Ok((String::new(), false));
    };
    Ok(match kept(store, item)? {
        Some(kept) => (kept_section(onto, &kept), true),
        None => (report_section(onto), false),
    })
}

fn report_section(onto: &OntoPullRequest) -> String {
    assert!(onto.review_only, "only a review item posts its review");
    assert!(is_commit_id(&onto.head_sha), "frozen at enqueue");
    format!(
        "\n## Posting the review\n\nWhen the brief asks you to post the review on the pull \
         request, write the comment first, naming the head it reviewed, `{}`, in full. Then \
         call `submit_verdict` with your verdict, your review record and `\"publication\": \
         {{\"state\": \"prepared\", \"body\": \"<the comment, exactly as you will post it>\"}}`: \
         Archon checks the pull request's head and, once it accepts the record, keeps the \
         verdict, the frozen head and the comment, so a refused post never costs the review. \
         Then post it at once. If the engine's approval or any other permission check refuses \
         the post, do not call `fail_task` and do not look for another way to post: complete \
         with the same record and `\"publication\": {{\"state\": \"refused\", \"body\": \
         \"<the comment>\", \"reason\": \"<the reason the approval gave, word for word, or none \
         given>\"}}`. Archon keeps the passed review and asks the operator to authorize the \
         post. Once posted, complete with `\"publication\": {{\"state\": \"posted\", \"url\": \
         \"<the comment's URL>\"}}`. With no post to make, add no `publication`.\n",
        onto.head_sha
    )
}

fn kept_section(onto: &OntoPullRequest, kept: &KeptPost) -> String {
    assert!(
        !kept.reviewers.is_empty(),
        "a kept pass names its reviewers"
    );
    assert!(!kept.body.is_empty(), "a kept post has its comment");
    let review = json!({"verdict": "pass", "reviewers": kept.reviewers});
    let fence = fence_for(&kept.body);
    format!(
        "\n## Kept review to post\n\nAn earlier run of this item passed this head `{}`; its \
         comment was not posted. Archon keeps that verdict and stands by it while the head is \
         unchanged, credited to its own reviewers: do not review again and delegate no \
         reviewer. A reviewer of your own reviews again, and if this run then fails, the kept \
         pass is dropped. Right before \
         posting, call `submit_verdict` with `structured.review` set to `{review}` and \
         `\"publication\": {{\"state\": \"prepared\"}}`: Archon reads the pull request's head, \
         and if it moved it refuses and tells you not to post. Otherwise post the comment below \
         on {} exactly as kept, unless the pull request already carries it. Then call \
         `submit_verdict` and complete with that review and `\"publication\": {{\"state\": \
         \"posted\", \"url\": \"<the comment's URL>\"}}`. If the post is refused again, do not \
         call `fail_task`: complete with that review and `\"publication\": {{\"state\": \
         \"refused\", \"reason\": \"<the reason given>\"}}`.\n\n\
         {fence}markdown\n{}\n{fence}\n",
        kept.head,
        onto.pr.url(),
        kept.body
    )
}

/// A code fence longer than any run of backticks in `body`, so it cannot end early.
fn fence_for(body: &str) -> String {
    let longest = body
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(longest.max(2) + 1);
    assert!(
        fence.len() >= 3 && fence.len() > longest,
        "the fence outlasts the body's"
    );
    fence
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn a_publication_is_read_verbatim_with_its_reason() {
        let structured =
            json!({"publication": {"state": "refused", "body": " hi\n", "reason": " no "}});
        let read = reported(Some(&structured))
            .expect("read")
            .expect("reported");
        assert_eq!(read.state, PostState::Refused);
        assert_eq!(read.body.as_deref(), Some(" hi\n"), "verbatim");
        assert_eq!(read.reason.as_deref(), Some("no"));
        assert_eq!(reported(Some(&json!({}))), Ok(None), "no report");
    }

    #[test]
    fn a_malformed_publication_is_an_error_not_silence() {
        for malformed in [
            json!({"publication": {"state": "maybe"}}),
            json!({"publication": "prepared"}),
            json!({"publication": {"state": "prepared", "body": 7}}),
            json!({"publication": {"state": "refused", "body": "b", "reason": {"why": "no"}}}),
        ] {
            let read = reported(Some(&malformed));
            assert!(read.is_err(), "{malformed}: {read:?}");
        }
    }

    #[test]
    fn a_comment_must_fit_github_and_name_its_head() {
        let named = format!("PASS at {HEAD}");
        assert_eq!(body_problem(&named, HEAD), None);
        let unnamed = body_problem("PASS", HEAD).expect("refused");
        assert!(unnamed.contains(HEAD), "{unnamed}");
        let long = format!("{named}{}", "x".repeat(MAX_BODY_CHARS));
        let told = body_problem(&long, HEAD).expect("too long for GitHub");
        assert!(told.contains("65536"), "{told}");
        assert!(body_problem(" \n", HEAD).is_some(), "an empty comment");
    }

    #[test]
    fn the_fence_outlasts_every_backtick_run_in_the_comment() {
        assert_eq!(fence_for("plain"), "```");
        assert_eq!(fence_for("a ```rust\nx\n``` b"), "````");
        assert_eq!(fence_for("`````"), "``````");
    }
}
