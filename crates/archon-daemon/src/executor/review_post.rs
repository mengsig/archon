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
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{PipelineRun, StageState};
use archon_queue::Store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::gh;
use crate::context::DaemonContext;
use crate::worktree::stack::is_commit_id;

/// The store key prefix of an item's kept post.
const KEY_PREFIX: &str = "review_post:";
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
    body: Option<String>,
    reason: Option<String>,
}

/// A passed review whose comment is not on the pull request yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeptPost {
    /// The run whose reviewers passed the head.
    pub run: PipelineRunId,
    /// The frozen head they passed.
    pub head: String,
    /// The reviewers the pass rests on, as the lead's record names them.
    pub reviewers: Vec<String>,
    pub body: String,
    pub state: PostState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn key(item: &QueueItemId) -> String {
    format!("{KEY_PREFIX}{item}")
}

/// The pull request a `review` item reads; `None` for any other item.
fn reviewed_pr(item: &QueueItem) -> Option<&OntoPullRequest> {
    item.onto.as_deref().filter(|onto| onto.review_only)
}

/// The `publication` `structured` reports; `None` without one or when malformed.
fn reported(structured: Option<&Value>) -> Option<Reported> {
    let publication = structured?.get(FIELD)?;
    let state = serde_json::from_value(publication.get("state")?.clone()).ok()?;
    let text = |name: &str, max: usize| {
        let text = publication.get(name)?.as_str()?.trim();
        (!text.is_empty()).then(|| super::clip(text, max))
    };
    Some(Reported {
        state,
        body: text("body", MAX_BODY_CHARS),
        reason: text("reason", MAX_REASON_CHARS),
    })
}

/// The post kept for `item`, whatever head it was kept for.
pub(crate) fn load(store: &Store, item: &QueueItemId) -> Result<Option<KeptPost>, ArchonError> {
    let Some(raw) = store.kv_get(&key(item))? else {
        return Ok(None);
    };
    let kept: KeptPost = serde_json::from_str(&raw)
        .map_err(|e| ArchonError::Corrupt(format!("kept review post of {item}: {e}")))?;
    assert!(is_commit_id(&kept.head), "kept for a full commit id");
    assert!(
        kept.state != PostState::Posted,
        "a posted comment is not kept"
    );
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

/// Keep, or forget, what `run`'s lead reports of its post in `checked`, a
/// record whose review Archon verified. Only a pass of the frozen head is kept.
pub(crate) fn record(
    store: &mut Store,
    run: &PipelineRun,
    checked: Option<&Value>,
    settling: bool,
) -> Result<Option<KeptPost>, ArchonError> {
    let item = store.item(&run.item)?;
    assert_eq!(item.id, run.item, "the run's own item");
    let Some(onto) = reviewed_pr(&item) else {
        return Ok(None);
    };
    assert!(is_commit_id(&onto.head_sha), "frozen at enqueue");
    let Some(reported) = reported(checked) else {
        return Ok(None);
    };
    if reported.state == PostState::Posted {
        // A precheck's report precedes the gate, which still carries the kept pass.
        if settling {
            forget(store, &item.id)?;
        }
        return Ok(None);
    }
    let head = archon_pipeline::review::reviewed_head(checked);
    let reviewers = checked.and_then(archon_pipeline::review::claimed_reviewers);
    let (Some(head), Some(reviewers)) = (head, reviewers) else {
        return Ok(None);
    };
    if !head.eq_ignore_ascii_case(&onto.head_sha) || reviewers.is_empty() {
        return Ok(None);
    }
    let earlier = load(store, &item.id)?.filter(|kept| kept.head == head);
    // A run that only posts an earlier pass, naming its reviewers, keeps its run and comment.
    let (passed_by, body) = match earlier {
        Some(earlier) if earlier.reviewers == reviewers => (earlier.run, Some(earlier.body)),
        _ => (run.id.clone(), reported.body),
    };
    let Some(body) = body else {
        return Ok(None);
    };
    assert!(!body.is_empty(), "a kept post has its comment");
    let kept = KeptPost {
        run: passed_by,
        head,
        reviewers,
        body,
        state: reported.state,
        reason: reported.reason,
    };
    store.kv_set(&key(&item.id), &serde_json::to_string(&kept)?)?;
    Ok(Some(kept))
}

/// After `run` of a review item succeeded: keep a post its lead did not make,
/// forget one it made, and ask the operator to authorize one still owed.
pub(crate) async fn settle(
    ctx: &DaemonContext,
    run: &PipelineRun,
    item: &QueueItem,
) -> Result<(), ArchonError> {
    assert_eq!(run.item, item.id, "the run is the item's");
    assert!(
        matches!(item.state, QueueState::Succeeded { .. }),
        "only a passed review owes its post"
    );
    let Some(onto) = reviewed_pr(item) else {
        return Ok(());
    };
    let owed = {
        let mut store = ctx.store.lock().await;
        let stages = store.stage_runs(&run.id)?;
        let checked = stages
            .iter()
            .rev()
            .filter(|stage| stage.state == StageState::Completed)
            .find_map(|stage| stage.structured.as_ref().filter(|s| s.get(FIELD).is_some()));
        let recorded = match checked {
            Some(checked) => record(&mut store, run, Some(checked), true)?,
            None => None,
        };
        // A final record that omits its post still owes the one its precheck kept.
        match recorded {
            Some(recorded) => Some(recorded),
            None => kept(&store, item)?,
        }
    };
    let Some(owed) = owed else {
        return Ok(());
    };
    let text = owed_text(item, onto, &owed);
    super::finish::notify(
        ctx,
        NotificationKind::Blocker,
        &text,
        Some(&item.id),
        Some(&run.id),
    )
    .await
}

/// After `run` of a review item ended without success: forget a pass its own
/// reviewers made, which its final verdict or gate did not uphold.
pub(crate) async fn abandon(ctx: &DaemonContext, run: &PipelineRun) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    let item = store.item(&run.item)?;
    assert_eq!(item.id, run.item, "the run's own item");
    assert!(
        !matches!(item.state, QueueState::Succeeded { .. }),
        "a passed review keeps its post"
    );
    let Some(kept) = load(&store, &item.id)? else {
        return Ok(());
    };
    if kept.run == run.id {
        forget(&mut store, &item.id)?;
    }
    Ok(())
}

/// The blocker that names a passed review's owed post and how to authorize it.
fn owed_text(item: &QueueItem, onto: &OntoPullRequest, owed: &KeptPost) -> String {
    assert!(owed.state != PostState::Posted, "only an owed post is told");
    assert!(is_commit_id(&owed.head), "kept for a full commit id");
    let why = match (owed.state, owed.reason.as_deref()) {
        (PostState::Refused, Some(reason)) => format!("the approval refused it: {reason}"),
        (PostState::Refused, None) => "the approval refused it and gave no reason".to_owned(),
        _ => "its lead did not post it".to_owned(),
    };
    format!(
        "Review passed, post refused: {} passed {} at `{}`, but its required comment is not on \
         the pull request ({why}). Archon keeps the verdict and the prepared comment. To deliver \
         it, allow the post in the engine's approval (its permission rules for posting a pull \
         request comment with `gh` on `{}`) and run `archon queue retry {}`: while the head is unchanged it posts the kept \
         comment without a new review. Or post it yourself: `get_stage` on the item's review \
         stage shows it.",
        item.id,
        onto.pr.url(),
        owed.head,
        onto.pr.repository,
        item.id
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

/// Forget `item`'s kept post, once a retry that reviews again is queued.
pub(crate) fn forget(store: &mut Store, item: &QueueItemId) -> Result<(), ArchonError> {
    store.kv_delete(&key(item))?;
    assert!(store.kv_get(&key(item))?.is_none(), "forgotten");
    Ok(())
}

/// The pull request's head as GitHub shows it now.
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
    let live = viewed.pr.head_ref_oid.unwrap_or_default();
    assert!(is_commit_id(&live) || live.is_empty(), "checked by gh");
    Ok(live)
}

/// Why the comment `structured` is about to post must not be posted: the pull
/// request's head moved off the frozen head its review read. Checked when a
/// lead reports a `prepared` post, just before it posts; a moved head also
/// drops any kept post, so no later run posts it either.
pub(crate) async fn moved_before_post(
    ctx: &DaemonContext,
    run: &PipelineRun,
    structured: Option<&Value>,
) -> Result<Option<String>, ArchonError> {
    if reported(structured).is_none_or(|r| r.state != PostState::Prepared) {
        return Ok(None);
    }
    let item = ctx.store.lock().await.item(&run.item)?;
    let Some(onto) = reviewed_pr(&item) else {
        return Ok(None);
    };
    let live = live_head(ctx, &item, onto).await?;
    if live.eq_ignore_ascii_case(&onto.head_sha) {
        return Ok(None);
    }
    forget(&mut *ctx.store.lock().await, &item.id)?;
    Ok(Some(format!(
        "{} moved from `{}`, the head this review read, to `{live}`: do not post this review. \
         Call `fail_task` saying the pull request moved; queue a new `review` item for its new \
         head",
        onto.pr.url(),
        onto.head_sha
    )))
}

/// What a review item's agents are told of its post: how to report it, or the
/// kept verdict and comment that a run on an unchanged head only posts.
pub(crate) fn section(store: &Store, item: &QueueItem) -> Result<String, ArchonError> {
    let Some(onto) = reviewed_pr(item) else {
        return Ok(String::new());
    };
    Ok(match kept(store, item)? {
        Some(kept) => kept_section(onto, &kept),
        None => REPORT_SECTION.to_owned(),
    })
}

const REPORT_SECTION: &str = "\n## Posting the review\n\nWhen the brief asks you to post the \
review on the pull request, write the comment first. Then call `submit_verdict` with your \
verdict, your review record and `\"publication\": {\"state\": \"prepared\", \"body\": \"<the \
comment, exactly as you will post it>\"}`: once Archon accepts it, it keeps the verdict, the \
frozen head and the comment, so a refused post never costs the review. Then post it. If the \
engine's approval or any other permission check refuses the post, do not call `fail_task` and \
do not look for another way to post: complete with the same record and `\"publication\": \
{\"state\": \"refused\", \"body\": \"<the comment>\", \"reason\": \"<the reason the approval \
gave, word for word, or none given>\"}`. Archon keeps the passed review and asks the operator to \
authorize the post. Once posted, complete with `\"publication\": {\"state\": \"posted\", \
\"url\": \"<the comment's URL>\"}`. With no post to make, add no `publication`.\n";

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
         unchanged: do not review again and delegate no reviewer. Right before posting, call \
         `submit_verdict` with `structured.review` set to `{review}` and `\"publication\": \
         {{\"state\": \"prepared\"}}`: Archon reads the pull request's head, and if it moved it \
         refuses and tells you not to post. Otherwise post the comment below on {} exactly as \
         kept, unless the pull request already carries it. Then call `submit_verdict` and \
         complete with that review and `\"publication\": {{\"state\": \"posted\", \"url\": \
         \"<the comment's URL>\"}}`. If the post is refused again, do not call `fail_task`: \
         complete with that review and `\"publication\": {{\"state\": \"refused\", \"reason\": \
         \"<the reason given>\"}}`.\n\n\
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

    #[test]
    fn a_publication_is_read_with_its_comment_and_reason() {
        let structured =
            json!({"publication": {"state": "refused", "body": " hi ", "reason": "no"}});
        let read = reported(Some(&structured)).expect("read");
        assert_eq!(read.state, PostState::Refused);
        assert_eq!(read.body.as_deref(), Some("hi"));
        assert_eq!(read.reason.as_deref(), Some("no"));
        let unknown = json!({"publication": {"state": "maybe"}});
        assert_eq!(
            reported(Some(&unknown)),
            None,
            "an unknown state is no report"
        );
        assert_eq!(reported(Some(&json!({}))), None);
    }

    #[test]
    fn the_fence_outlasts_every_backtick_run_in_the_comment() {
        assert_eq!(fence_for("plain"), "```");
        assert_eq!(fence_for("a ```rust\nx\n``` b"), "````");
        assert_eq!(fence_for("`````"), "``````");
    }
}
