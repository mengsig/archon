//! Auto-merge against delivered risk (ARCHITECTURE §8.7): it is withheld only when the pull
//! request's effective risk is above what the delivery asking for it judged.

use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId};
use archon_core::pull_request::PullRequestRef;
use archon_core::repo::Repo;
use archon_core::risk::RiskLevel;
use archon_queue::Store;

use crate::context::DaemonContext;

/// `kv`: `ship_judged:<run>` → the level the run's own delivery judged.
const JUDGED_PREFIX: &str = "ship_judged:";
/// `kv`: `ship_armed:<url>` → the level judged by the delivery Archon last asked auto-merge for.
const ARMED_PREFIX: &str = "ship_armed:";
/// `kv`: `ship_raised:<url>` → the least the pull request's risk is, kept before a push.
const RAISED_PREFIX: &str = "ship_raised:";

pub(super) fn record_judged(
    store: &mut Store,
    run: &PipelineRunId,
    level: RiskLevel,
) -> Result<(), ArchonError> {
    store.kv_set(&format!("{JUDGED_PREFIX}{run}"), level.as_str())
}

/// The level `run`'s delivery judged. A delivery from before this was kept
/// recorded none, and its item's level is then the one it judged.
pub(super) fn judged(
    store: &Store,
    run: &PipelineRunId,
    item: &QueueItemId,
) -> Result<Option<RiskLevel>, ArchonError> {
    match stored(store, &format!("{JUDGED_PREFIX}{run}"))? {
        Some(level) => Ok(Some(level)),
        None => Ok(store.item(item)?.risk),
    }
}

/// The level auto-merge is asked under, or why `effective` does not allow it.
pub(super) fn permit(
    effective: Option<RiskLevel>,
    judged: Option<RiskLevel>,
) -> Result<RiskLevel, String> {
    let Some(effective) = effective else {
        return Err(
            "the pull request's effective risk cannot be determined: it has no risk \
                    label or report"
                .into(),
        );
    };
    // Nothing is above low, so an unknown judgement cannot be exceeded there.
    let Some(judged) = judged.or((effective == RiskLevel::Low).then_some(effective)) else {
        return Err(format!(
            "the pull request's risk is {effective}, and no level is recorded for the delivery \
             asking for auto-merge"
        ));
    };
    if effective > judged {
        return Err(format!(
            "the pull request's risk is {effective}, above the {judged} judged by the delivery \
             asking for auto-merge. {}",
            effective.meaning()
        ));
    }
    assert!(
        effective <= judged,
        "auto-merge never rests on a lower level"
    );
    Ok(judged)
}

/// Remember, before GitHub is asked, the level an auto-merge of `url` rests on.
pub(super) fn record_armed(
    store: &mut Store,
    url: &str,
    level: RiskLevel,
) -> Result<(), ArchonError> {
    store.kv_set(&key(ARMED_PREFIX, url)?, level.as_str())
}

/// Keep `level` as the least `url`'s risk is, before a push can land commits
/// that a failed labelling would leave under a lower label.
pub(super) fn record_raised(
    store: &mut Store,
    url: &str,
    level: RiskLevel,
) -> Result<(), ArchonError> {
    let key = key(RAISED_PREFIX, url)?;
    let kept = stored(store, &key)?.map_or(level, |was| was.max(level));
    assert!(kept >= level, "the kept level never drops");
    store.kv_set(&key, kept.as_str())
}

/// The least `url`'s risk is by what a delivery kept before pushing, if any did.
pub(super) fn raised(store: &Store, url: &str) -> Result<Option<RiskLevel>, ArchonError> {
    stored(store, &key(RAISED_PREFIX, url)?)
}

/// Turn off an auto-merge Archon asked for when `effective` is above what its
/// asker judged; `true` when GitHub had it on. One a person turned on stays.
pub(super) async fn withdraw_outranked(
    ctx: &DaemonContext,
    repo: &Repo,
    url: &str,
    effective: RiskLevel,
) -> Result<bool, ArchonError> {
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    let key = key(ARMED_PREFIX, url)?;
    let asked = stored(&*ctx.store.lock().await, &key)?;
    if asked.is_none_or(|asked| effective <= asked) {
        return Ok(false);
    }
    let active = super::remote::disable_active_auto_merge(ctx, repo, url).await?;
    ctx.store.lock().await.kv_delete(&key)?;
    assert!(
        asked.is_some_and(|asked| asked < effective),
        "only an outranked one"
    );
    Ok(active)
}

fn key(prefix: &str, url: &str) -> Result<String, ArchonError> {
    let pr = PullRequestRef::from_url(url)
        .ok_or_else(|| ArchonError::Invalid(format!("invalid pull request URL {url:?}")))?;
    Ok(format!("{prefix}{}", pr.url()))
}

fn stored(store: &Store, key: &str) -> Result<Option<RiskLevel>, ArchonError> {
    let Some(raw) = store.kv_get(key)? else {
        return Ok(None);
    };
    RiskLevel::parse(&raw)
        .map(Some)
        .ok_or_else(|| ArchonError::Corrupt(format!("{key} holds no risk level: {raw:?}")))
}

#[cfg(test)]
mod tests {
    use super::RiskLevel::{High, Low, Medium};
    use super::*;

    #[test]
    fn auto_merge_is_refused_only_above_the_asking_delivery_s_level() {
        for level in [Low, Medium, High] {
            assert_eq!(permit(Some(level), Some(level)), Ok(level));
        }
        assert_eq!(permit(Some(Low), Some(High)), Ok(High));
        assert_eq!(permit(Some(Low), None), Ok(Low));
        for (effective, judged) in [(High, Low), (High, Medium), (Medium, Low)] {
            let why = permit(Some(effective), Some(judged)).unwrap_err();
            assert!(why.contains(&format!("risk is {effective}")), "{why}");
        }
        assert!(
            permit(None, Some(High))
                .unwrap_err()
                .contains("cannot be determined")
        );
        assert!(permit(Some(Medium), None).is_err());
    }
}
