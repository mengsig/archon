//! A stage agent's effective deadline: the earlier of its stage's own window
//! and the item's `deadline`, the wall limit its caller gave at enqueue.
//! Nothing here extends either limit; it only picks the earlier one.

use crate::Timestamp;

/// The least time reserved for final verification, review and hand-off.
pub const MIN_RESERVE_MINUTES: u32 = 10;
/// The share of the window reserved for them, in percent, when that is more.
pub const RESERVE_PERCENT: u32 = 20;

/// Which limit an effective deadline comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binds {
    /// The stage's own window (its timeout, perhaps shortened by history).
    Stage,
    /// The item's deadline, earlier than the stage's window would end.
    Item,
}

/// When Archon stops a stage agent, `minutes` after its start, and why then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effective {
    pub at: Timestamp,
    pub minutes: u32,
    pub binds: Binds,
}

impl Effective {
    /// When the reserve ([`reserve_minutes`]) of this window begins.
    pub fn reserve_from(&self) -> Timestamp {
        let reserve = chrono::Duration::minutes(i64::from(reserve_minutes(self.minutes)));
        self.at - reserve
    }
}

/// The effective deadline of a stage starting at `now` with a window of
/// `stage_minutes`, under the item's `item` deadline; `None` once it passed.
pub fn effective(now: Timestamp, stage_minutes: u32, item: Option<Timestamp>) -> Option<Effective> {
    assert!(stage_minutes >= 1, "validated stages have a timeout");
    let stage_at = now + chrono::Duration::minutes(i64::from(stage_minutes));
    let Some(item_at) = item.filter(|at| *at < stage_at) else {
        return Some(Effective {
            at: stage_at,
            minutes: stage_minutes,
            binds: Binds::Stage,
        });
    };
    if item_at <= now {
        return None;
    }
    let seconds = (item_at - now).num_seconds().max(1);
    // Rounded up: a window that ends within a minute is still a minute.
    let minutes = u32::try_from((seconds + 59) / 60).expect("shorter than the stage window");
    assert!(
        (1..=stage_minutes).contains(&minutes),
        "an item deadline only shortens the window"
    );
    Some(Effective {
        at: item_at,
        minutes,
        binds: Binds::Item,
    })
}

/// `at`, or the item's deadline when that is earlier: what any later move of
/// a stage deadline (a wake, a hold, a steer, a delayed retry) is bounded by.
pub fn bounded(at: Timestamp, item: Option<Timestamp>) -> Timestamp {
    let bounded = item.map_or(at, |item| at.min(item));
    assert!(bounded <= at, "bounding never extends a deadline");
    bounded
}

/// The minutes of a `minutes`-long window kept for final verification, review
/// and hand-off: the larger of a fifth and ten minutes, never over half of it.
pub fn reserve_minutes(minutes: u32) -> u32 {
    assert!(minutes >= 1, "a window has at least a minute");
    let share = (minutes * RESERVE_PERCENT).div_ceil(100);
    let reserve = share.max(MIN_RESERVE_MINUTES).min(minutes.div_ceil(2));
    assert!(
        reserve >= 1 && reserve <= minutes,
        "the reserve lies within the window"
    );
    reserve
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    #[test]
    fn without_an_item_deadline_the_stage_window_binds() {
        let now = at("2026-11-28T12:00:00Z");
        let effective = effective(now, 180, None).unwrap();
        assert_eq!(effective.at, at("2026-11-28T15:00:00Z"));
        assert_eq!((effective.minutes, effective.binds), (180, Binds::Stage));
    }

    #[test]
    fn an_item_deadline_before_the_stage_window_ends_binds() {
        let now = at("2026-11-28T12:00:00Z");
        let item = at("2026-11-28T12:45:30Z");
        let effective = effective(now, 180, Some(item)).unwrap();
        assert_eq!(effective.at, item, "never later than the caller's limit");
        assert_eq!((effective.minutes, effective.binds), (46, Binds::Item));
    }

    #[test]
    fn a_stage_window_shorter_than_the_item_deadline_binds() {
        let now = at("2026-11-28T12:00:00Z");
        let item = at("2026-11-28T18:00:00Z");
        let effective = effective(now, 60, Some(item)).unwrap();
        assert_eq!(effective.at, at("2026-11-28T13:00:00Z"));
        assert_eq!((effective.minutes, effective.binds), (60, Binds::Stage));
    }

    #[test]
    fn a_passed_item_deadline_leaves_no_window() {
        let now = at("2026-11-28T12:00:00Z");
        assert_eq!(effective(now, 60, Some(now)), None);
        assert_eq!(effective(now, 60, Some(at("2026-11-28T11:00:00Z"))), None);
        let soon = effective(now, 60, Some(at("2026-11-28T12:00:20Z"))).unwrap();
        assert_eq!(soon.minutes, 1, "seconds left are still a minute");
    }

    #[test]
    fn a_moved_deadline_is_bounded_by_the_item_deadline() {
        let later = at("2026-11-28T15:00:00Z");
        let item = at("2026-11-28T14:00:00Z");
        assert_eq!(bounded(later, Some(item)), item);
        assert_eq!(bounded(later, None), later);
        assert_eq!(bounded(item, Some(later)), item);
    }

    #[test]
    fn the_reserve_is_a_fifth_or_ten_minutes_but_never_over_half() {
        assert_eq!(reserve_minutes(180), 36);
        assert_eq!(reserve_minutes(60), 12);
        assert_eq!(reserve_minutes(30), 10);
        assert_eq!(reserve_minutes(15), 8);
        assert_eq!(reserve_minutes(1), 1);
    }
}
