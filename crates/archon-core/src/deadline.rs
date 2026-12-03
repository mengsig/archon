//! A stage agent's effective deadline. Stages have no wall-clock limit of
//! their own (a hang guard stops one that shows no progress); the only
//! deadline an agent is given is its item's `deadline`, the wall limit its
//! caller gave at enqueue. Nothing here extends it.

use crate::Timestamp;

/// The least time reserved for final verification, review and hand-off.
pub const MIN_RESERVE_MINUTES: u32 = 10;
/// The share of the window reserved for them, in percent, when that is more.
pub const RESERVE_PERCENT: u32 = 20;

/// Which limit an effective deadline comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binds {
    /// The stage's own window: no longer given, but a contract stored with
    /// one may still be restated.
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

/// The deadline of a stage starting at `now` under its item's `item`
/// deadline: `None` without one, and a one-minute window at `item` once it
/// passed, which the spawn's claim then refuses.
pub fn of_item(now: Timestamp, item: Option<Timestamp>) -> Option<Effective> {
    let at = item?;
    let seconds = (at - now).num_seconds().max(1);
    // Rounded up: a window that ends within a minute is still a minute.
    let minutes = u32::try_from((seconds + 59) / 60).unwrap_or(u32::MAX);
    assert!(minutes >= 1, "a window has at least a minute");
    assert!(
        at > now || minutes == 1,
        "a passed deadline leaves a minute"
    );
    Some(Effective {
        at,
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
    let share = (u64::from(minutes) * u64::from(RESERVE_PERCENT)).div_ceil(100);
    let share = u32::try_from(share).expect("the percentage is at most 100");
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
    fn only_an_item_deadline_gives_a_stage_one() {
        let now = at("2026-11-28T12:00:00Z");
        assert_eq!(of_item(now, None), None, "no stage window of its own");
        let item = at("2026-11-29T12:00:30Z");
        let window = of_item(now, Some(item)).unwrap();
        assert_eq!(
            (window.at, window.minutes, window.binds),
            (item, 1441, Binds::Item)
        );
        let passed = of_item(now, Some(at("2026-11-28T11:00:00Z"))).unwrap();
        assert_eq!(passed.minutes, 1, "a passed deadline is refused at claim");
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
        assert_eq!(reserve_minutes(u32::MAX), 858_993_459);
        assert_eq!(reserve_minutes(u32::MAX - 1), 858_993_459);
    }

    #[test]
    #[should_panic(expected = "a window has at least a minute")]
    fn a_zero_length_window_has_no_valid_reserve() {
        reserve_minutes(0);
    }
}
