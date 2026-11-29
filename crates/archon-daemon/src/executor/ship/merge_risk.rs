//! Auto-merge against delivered risk (ARCHITECTURE §8.7): it is withheld only when the pull
//! request's effective risk is above what the delivery asking for it judged.

use archon_core::Timestamp;
use archon_core::error::ArchonError;
use archon_core::id::{PipelineRunId, QueueItemId};
use archon_core::pull_request::PullRequestRef;
use archon_core::repo::Repo;
use archon_core::risk::RiskLevel;
use archon_queue::Store;
use serde::{Deserialize, Serialize};

use crate::context::DaemonContext;

/// `kv`: `ship_judged:<run>` → the level the run's own delivery judged.
const JUDGED_PREFIX: &str = "ship_judged:";
/// `kv`: `ship_armed:<url>` → the JSON [`Armed`] auto-merge request Archon holds for it.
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
    Ok(judged)
}

/// The auto-merge request Archon asked GitHub for, told apart from a person's by
/// when GitHub says it was enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Armed {
    /// The level judged by the delivery the request rests on.
    pub level: RiskLevel,
    /// When GitHub enabled it, once Archon read that back.
    pub enabled_at: Option<Timestamp>,
    /// When Archon asked, while GitHub's answer is unread (a crash, a lost reply).
    pub asked_at: Option<Timestamp>,
    /// When GitHub enabled the request it showed just before that ask, which is
    /// not Archon's unless an earlier request of its own was it.
    #[serde(default)]
    pub shown_before: Option<Timestamp>,
}

/// What `gh pr merge --auto` answered an ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answer {
    Took,
    /// GitHub refused it: the ask turned nothing on.
    Refused,
    /// The reply was lost or ambiguous, so the ask may have turned one on.
    Unknown,
}

/// How far GitHub's clock may run behind this one for a request still unread.
fn clock_slack() -> chrono::TimeDelta {
    chrono::TimeDelta::minutes(2)
}

impl Armed {
    fn confirmed(level: RiskLevel, enabled_at: Timestamp) -> Self {
        Self {
            level,
            enabled_at: Some(enabled_at),
            asked_at: None,
            shown_before: None,
        }
    }

    /// Whether GitHub's request, enabled at `enabled_at`, is this one: the one
    /// read back, or one enabled since an unread ask that was not there before it.
    pub(super) fn owns(&self, enabled_at: Timestamp) -> bool {
        if self.enabled_at == Some(enabled_at) {
            return true;
        }
        let asked = self.asked_at.map(|at| at - clock_slack());
        asked.is_some_and(|at| enabled_at >= at) && self.shown_before != Some(enabled_at)
    }

    /// The record kept while Archon asks at `level` at `now`, GitHub showing a request
    /// enabled at `before`: until GitHub's answer is read, it holds any earlier
    /// request of Archon's too, at the lower level of the two.
    fn asking(
        previous: Option<Self>,
        level: RiskLevel,
        now: Timestamp,
        before: Option<Timestamp>,
    ) -> Self {
        let earlier_own = |at: &Timestamp| previous.is_some_and(|p| p.owns(*at));
        let shown_before = before.filter(|at| !earlier_own(at));
        let Some(previous) = previous else {
            return Self {
                level,
                enabled_at: None,
                asked_at: Some(now),
                shown_before,
            };
        };
        let asking = Self {
            level: previous.level.min(level),
            enabled_at: before.filter(earlier_own).or(previous.enabled_at),
            asked_at: Some(previous.asked_at.map_or(now, |at| at.min(now))),
            shown_before,
        };
        assert!(asking.level <= level && asking.asked_at <= Some(now));
        asking
    }

    /// What Archon holds after GitHub refused the ask: the request it confirmed
    /// before, if any, and no claim on one enabled since.
    fn refused(self) -> Option<Self> {
        assert!(self.asked_at.is_some(), "refused after an ask");
        let held = self.enabled_at.map(|at| Self::confirmed(self.level, at));
        assert!(held.is_none_or(|held| held.asked_at.is_none() && held.level == self.level));
        held
    }

    /// What Archon holds once GitHub shows `active` after the ask at `level`
    /// and its `answer`: nothing when no request of its own is on. One GitHub
    /// showed before the ask is never Archon's, nor one it refused to turn on.
    fn settled(self, level: RiskLevel, answer: Answer, active: Option<Timestamp>) -> Option<Self> {
        assert!(self.asked_at.is_some(), "settled after an ask");
        let active = active?;
        let held = match answer {
            Answer::Took if self.shown_before != Some(active) => Self::confirmed(level, active),
            Answer::Refused if self.enabled_at == Some(active) => {
                Self::confirmed(self.level, active)
            }
            Answer::Took | Answer::Unknown if self.owns(active) => {
                Self::confirmed(self.level, active)
            }
            _ => return None,
        };
        assert!(held.level <= level.max(self.level) && held.asked_at.is_none());
        Some(held)
    }
}

/// The auto-merge request Archon holds for `url`, if any.
pub(super) fn armed(store: &Store, url: &str) -> Result<Option<Armed>, ArchonError> {
    let key = key(ARMED_PREFIX, url)?;
    let Some(raw) = store.kv_get(&key)? else {
        return Ok(None);
    };
    serde_json::from_str(&raw)
        .map(Some)
        .map_err(|e| ArchonError::Corrupt(format!("{key} holds no auto-merge request: {e}")))
}

fn keep_armed(store: &mut Store, url: &str, armed: Option<Armed>) -> Result<(), ArchonError> {
    let key = key(ARMED_PREFIX, url)?;
    match armed {
        Some(armed) => store.kv_set(&key, &serde_json::to_string(&armed)?),
        None => store.kv_delete(&key),
    }
}

/// Remember, before GitHub is asked, that Archon asks for an auto-merge of `url`
/// at `level`, GitHub showing a request enabled at `before`; returns the record
/// [`settle_ask`] settles.
pub(super) fn begin_ask(
    store: &mut Store,
    url: &str,
    level: RiskLevel,
    before: Option<Timestamp>,
) -> Result<Armed, ArchonError> {
    let asking = Armed::asking(armed(store, url)?, level, archon_core::now(), before);
    keep_armed(store, url, Some(asking))?;
    Ok(asking)
}

/// Settle the ask `asking` at `level` by the request GitHub shows now, enabled at
/// `active`: one that failed and left no request of Archon's on is forgotten.
pub(super) fn settle_ask(
    store: &mut Store,
    url: &str,
    asking: Armed,
    level: RiskLevel,
    (answer, active): (Answer, Option<Timestamp>),
) -> Result<(), ArchonError> {
    assert!(asking.asked_at.is_some(), "an ask is settled");
    let current = armed(store, url)?;
    assert_eq!(
        current,
        Some(asking),
        "the pull request lock held the record"
    );
    keep_armed(store, url, asking.settled(level, answer, active))
}

/// Settle the ask `asking` GitHub refused, unread what it shows now: only a
/// request Archon's record confirmed before the ask stays Archon's.
pub(super) fn settle_refused(
    store: &mut Store,
    url: &str,
    asking: Armed,
) -> Result<(), ArchonError> {
    assert!(asking.asked_at.is_some(), "an ask is settled");
    let current = armed(store, url)?;
    assert_eq!(
        current,
        Some(asking),
        "the pull request lock held the record"
    );
    keep_armed(store, url, asking.refused())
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
/// asker judged; `true` when GitHub had it on. One a person turned on, even
/// after turning Archon's off, stays; Archon's record of a request gone is dropped.
pub(super) async fn withdraw_outranked(
    ctx: &DaemonContext,
    repo: &Repo,
    url: &str,
    effective: RiskLevel,
) -> Result<bool, ArchonError> {
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    let asked = armed(&*ctx.store.lock().await, url)?;
    if asked.is_none_or(|asked| effective <= asked.level) {
        return Ok(false);
    }
    withdraw_held(ctx, repo, url).await
}

/// Turn off the auto-merge Archon holds for `url`, whatever its level, and drop
/// its record; `true` when GitHub had it on. One a person turned on stays.
pub(super) async fn withdraw_held(
    ctx: &DaemonContext,
    repo: &Repo,
    url: &str,
) -> Result<bool, ArchonError> {
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    let Some(asked) = armed(&*ctx.store.lock().await, url)? else {
        return Ok(false);
    };
    let active = super::remote::active_auto_merge(ctx, repo, url).await?;
    let ours = active.is_some_and(|enabled_at| asked.owns(enabled_at));
    if ours {
        super::remote::disable_auto_merge(ctx, repo, url).await?;
    }
    keep_armed(&mut *ctx.store.lock().await, url, None)?;
    Ok(ours)
}

/// Judge the auto-merge a ship agent of a run that allows it turned on itself, under
/// the pull request lock and after [`withdraw_outranked`]: a request GitHub enabled
/// since `since`, the agent's start, that is not Archon's earlier one is the agent's.
/// It stays, recorded at `judged`, unless `effective` is above that; `true` when withdrawn.
pub(super) async fn judge_agent_request(
    ctx: &DaemonContext,
    repo: &Repo,
    url: &str,
    since: Timestamp,
    (effective, judged): (RiskLevel, RiskLevel),
) -> Result<bool, ArchonError> {
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    assert!(
        effective >= judged,
        "the effective risk includes the delivery's"
    );
    let Some(enabled_at) = super::remote::active_auto_merge(ctx, repo, url).await? else {
        return Ok(false);
    };
    let held = armed(&*ctx.store.lock().await, url)?;
    let earlier = enabled_at < since - clock_slack();
    if earlier || held.is_some_and(|held| held.owns(enabled_at)) {
        return Ok(false);
    }
    match permit(Some(effective), Some(judged)) {
        Ok(level) => {
            let armed = Armed::confirmed(level, enabled_at);
            keep_armed(&mut *ctx.store.lock().await, url, Some(armed))?;
            Ok(false)
        }
        Err(why) => {
            tracing::warn!(%url, %why, "withdrawing a ship agent's auto-merge");
            super::remote::disable_auto_merge(ctx, repo, url).await?;
            keep_armed(&mut *ctx.store.lock().await, url, None)?;
            Ok(true)
        }
    }
}

/// Turn off, when its risk could not be judged, a request a ship agent may have
/// turned on since `since` or one Archon holds; one a person turned on before stays.
/// `true` when GitHub had one on.
pub(super) async fn withdraw_unjudged(
    ctx: &DaemonContext,
    repo: &Repo,
    url: &str,
    since: Timestamp,
) -> Result<bool, ArchonError> {
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    let Some(enabled_at) = super::remote::active_auto_merge(ctx, repo, url).await? else {
        return Ok(false);
    };
    let held = armed(&*ctx.store.lock().await, url)?;
    let recent = enabled_at >= since - clock_slack();
    if !recent && !held.is_some_and(|held| held.owns(enabled_at)) {
        return Ok(false);
    }
    super::remote::disable_auto_merge(ctx, repo, url).await?;
    keep_armed(&mut *ctx.store.lock().await, url, None)?;
    Ok(true)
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

    fn at(minute: u32) -> Timestamp {
        use chrono::TimeZone;
        chrono::Utc
            .with_ymd_and_hms(2026, 11, 30, 10, minute, 0)
            .unwrap()
    }

    #[test]
    fn only_the_request_archon_enabled_is_its_own() {
        let ours = Armed::confirmed(Low, at(10));
        assert!(ours.owns(at(10)));
        assert!(!ours.owns(at(30)), "a person turned it off and on again");
        let unread = Armed::asking(None, Medium, at(20), None);
        assert!(unread.owns(at(20)) && unread.owns(at(30)));
        assert!(!unread.owns(at(10)), "enabled before Archon asked");
    }

    #[test]
    fn an_ask_is_settled_by_the_request_github_shows() {
        let asking = Armed::asking(None, Medium, at(20), None);
        assert_eq!(
            asking.settled(Medium, Answer::Took, Some(at(20))),
            Some(Armed::confirmed(Medium, at(20)))
        );
        assert_eq!(
            asking.settled(Medium, Answer::Refused, None),
            None,
            "it failed"
        );
        assert_eq!(
            asking.settled(Medium, Answer::Took, None),
            None,
            "turned off since"
        );
        assert_eq!(
            asking.settled(Medium, Answer::Unknown, Some(at(5))),
            None,
            "a person's earlier request stays theirs"
        );
        assert_eq!(
            asking.settled(Medium, Answer::Unknown, Some(at(21))),
            Some(Armed::confirmed(Medium, at(21))),
            "a lost reply GitHub took"
        );
        assert_eq!(
            asking.settled(Medium, Answer::Refused, Some(at(21))),
            None,
            "a person's request turned on while GitHub refused Archon's"
        );
    }

    #[test]
    fn an_unread_ask_keeps_an_earlier_request_at_the_lower_level() {
        let earlier = Armed::confirmed(Low, at(10));
        let asking = Armed::asking(Some(earlier), High, at(20), Some(at(10)));
        assert_eq!(asking.level, Low);
        assert!(asking.owns(at(10)) && asking.owns(at(20)));
        let failed = asking.settled(High, Answer::Refused, Some(at(10)));
        assert_eq!(failed, Some(Armed::confirmed(Low, at(10))));
        let again = Armed::asking(Some(asking), High, at(40), None);
        assert_eq!(again.asked_at, Some(at(20)), "the first unread ask counts");
        assert_eq!(again.refused(), Some(Armed::confirmed(Low, at(10))));
        assert_eq!(Armed::asking(None, Low, at(20), None).refused(), None);
    }

    #[test]
    fn a_request_github_showed_before_the_ask_is_never_archon_s() {
        // A person turned it on 30 seconds before Archon asked.
        let person = at(20) - chrono::TimeDelta::seconds(30);
        let asking = Armed::asking(None, Low, at(20), Some(person));
        assert!(!asking.owns(person) && asking.owns(at(21)));
        assert_eq!(
            asking.settled(Low, Answer::Refused, Some(person)),
            None,
            "refused"
        );
        assert_eq!(
            asking.settled(Low, Answer::Took, Some(person)),
            None,
            "already on"
        );
        let ours = Armed::confirmed(Low, person);
        let again = Armed::asking(Some(ours), Medium, at(20), Some(person));
        assert_eq!(again.shown_before, None, "Archon's own earlier request");
        assert_eq!(
            again.settled(Medium, Answer::Refused, Some(person)),
            Some(ours)
        );
    }
}
