//! Withdrawing merge confirmations whose "yes" could no longer merge anything.
//! Nothing is merged, and the request is never recorded as confirmed.

use archon_core::error::ArchonError;
use archon_core::merge::{MergeAuthority, MergeRequest, MergeState, NOTHING_TO_MERGE, short};
use archon_core::notify::{AnswerVia, NotificationKind};

use super::{Shipped, expected_base, observe_merge, shipped};
use crate::context::DaemonContext;
use crate::executor::finish;
use crate::triggers::{self, TriggerEvent};
use crate::{feed, worktree};

/// Why the waiting confirmation of `merge` closes.
struct Settled {
    why: String,
    /// The change is in its base already.
    merged: bool,
}

impl Settled {
    fn unmerged(why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            merged: false,
        }
    }

    /// Ends in `NOTHING_TO_MERGE`, so it reads as an outcome and not a blocker.
    fn nothing_left(why: &str, merged: bool) -> Self {
        Self {
            why: format!("{why}; {NOTHING_TO_MERGE}"),
            merged,
        }
    }
}

/// Close the confirmation of `merge` if it is settled. `true` when it closed.
pub(super) async fn close_if_settled(
    ctx: &DaemonContext,
    merge: MergeRequest,
) -> Result<bool, ArchonError> {
    assert_eq!(
        merge.state,
        MergeState::AwaitingOperator,
        "only a waiting confirmation"
    );
    let delivery = {
        let store = ctx.store.lock().await;
        shipped(&store, &merge.item)
    };
    let settled = match delivery {
        Err(error) if error.is_store() => return Err(error),
        Err(error) => Some(Settled::unmerged(error.to_string())),
        Ok(delivery) => settled(ctx, &merge, delivery).await?,
    };
    match settled {
        Some(settled) => withdraw(ctx, merge, settled).await,
        None => Ok(false),
    }
}

async fn settled(
    ctx: &DaemonContext,
    merge: &MergeRequest,
    delivery: Shipped,
) -> Result<Option<Settled>, ArchonError> {
    assert_eq!(delivery.item.id, merge.item, "the item asked for");
    let reviewed = merge.carried.as_ref().map_or(&merge.head, |c| &c.reviewed);
    if (&delivery.run, &delivery.pr_url, &delivery.head) != (&merge.run, &merge.pr_url, reviewed) {
        return Ok(Some(Settled::unmerged(
            "the item was delivered again since it was asked",
        )));
    }
    if delivery.local_branch().is_some() {
        return settled_locally(ctx, merge, delivery).await;
    }
    let facts = observe_merge(ctx, &delivery.repo, &merge.pr_url).await?;
    Ok(match facts.state.as_str() {
        "MERGED" => Some(Settled::nothing_left(
            "the pull request was merged outside this confirmation",
            true,
        )),
        "CLOSED" => Some(Settled::unmerged("the pull request was closed unmerged")),
        "OPEN" if facts.head != merge.head => Some(Settled::unmerged(format!(
            "its head moved to {} since the question named {}",
            short(&facts.head),
            short(&merge.head)
        ))),
        _ => None,
    })
}

/// A local branch that is gone, moved or already in its base. A base that
/// moved on leaves the question open: a refresh can still make it mergeable.
async fn settled_locally(
    ctx: &DaemonContext,
    merge: &MergeRequest,
    delivery: Shipped,
) -> Result<Option<Settled>, ArchonError> {
    let branch = delivery
        .local_branch()
        .expect("a local delivery")
        .to_owned();
    let (head, repo) = (merge.head.clone(), delivery.repo.path.clone());
    assert!(repo.is_absolute(), "registered repositories are absolute");
    // An undecidable base leaves only the branch itself to judge by.
    let base = expected_base(&mut *ctx.store.lock().await, &delivery)?.ok();
    tokio::task::spawn_blocking(move || {
        let commit = |name: &str| worktree::commit_id(&repo, &format!("refs/heads/{name}"));
        let Some(tip) = commit(&branch)? else {
            return Ok(Some(Settled::nothing_left("its branch is gone", false)));
        };
        if tip != head {
            return Ok(Some(Settled::unmerged(format!(
                "branch `{branch}` moved since the question named {}",
                short(&head)
            ))));
        }
        let Some(base_tip) = base.as_deref().map(commit).transpose()?.flatten() else {
            return Ok(None);
        };
        Ok(worktree::is_ancestor(&repo, &head, &base_tip)?
            .then(|| Settled::nothing_left("its base already holds the commit", true)))
    })
    .await
    .map_err(|e| ArchonError::io("local merge check", std::io::Error::other(e)))?
}

async fn withdraw(
    ctx: &DaemonContext,
    mut merge: MergeRequest,
    settled: Settled,
) -> Result<bool, ArchonError> {
    let MergeAuthority::Confirmed { number, .. } = merge.authority else {
        unreachable!("only a confirmed request waits on the operator");
    };
    assert!(!settled.why.is_empty(), "a withdrawal gives its reason");
    assert_eq!(merge.state, MergeState::AwaitingOperator, "never confirmed");
    merge.state = MergeState::Refused {
        reason: settled.why.clone(),
    };
    merge.updated_at = archon_core::now();
    let answer = format!("withdrawn: {}", settled.why);
    // Without `answering`, which a merge may hold while it waits for this
    // pass's lock: the store takes only the first decision.
    let closed = ctx
        .store
        .lock()
        .await
        .decide_merge(&merge, &answer, AnswerVia::Archon);
    match closed {
        Ok(items) => feed::publish(ctx, items),
        Err(ArchonError::InvalidTransition(_)) => return Ok(false),
        Err(error) => return Err(error),
    }
    tell(ctx, &merge, number, &settled).await?;
    Ok(true)
}

async fn tell(
    ctx: &DaemonContext,
    merge: &MergeRequest,
    number: u64,
    settled: &Settled,
) -> Result<(), ArchonError> {
    assert!(number > 0, "a stored question is numbered");
    assert!(!merge.state.is_open(), "told only once it ended");
    let text = format!(
        "Q{number} is closed, and Archon merged nothing: {} of {}: {}.",
        merge.subject(),
        merge.item,
        settled.why
    );
    finish::notify(
        ctx,
        NotificationKind::Outcome,
        &text,
        Some(&merge.item),
        Some(&merge.run),
    )
    .await?;
    let news = TriggerEvent::MergeFinished {
        item: merge.item.clone(),
        pr_url: merge.pr_url.clone(),
        merged: settled.merged,
        text,
    };
    match merge.authority.orchestrator_asked() {
        true => triggers::push(ctx, news).await,
        false => triggers::push_quiet(ctx, news).await,
    }
}
