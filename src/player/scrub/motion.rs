// SPDX-License-Identifier: GPL-3.0-or-later
//! Classify the latest slider movement independently of decoder progress.

use gstreamer::ClockTime;
use std::time::Duration;

/// Allow the demuxer to round by one keyframe gap. A larger observed
/// gap disables keyframe previews for the rest of this gesture.
pub(super) const COARSE_MOVE: ClockTime = ClockTime::from_seconds(4);
// Give another pointer event at 30 Hz a chance to arrive before refining.
const REFINE_DELAY: Duration = Duration::from_millis(38);
// Enter near four seconds of video per 30 Hz frame. Allow for uneven
// event delivery once moving quickly, but never average away a fine move.
const ENTER_SPEED: u64 = 120;
const HOLD_SPEED: u64 = 80;
// Cap the inferred event rate at 125 Hz when GTK delivers events in bursts.
const MIN_INTERVAL_US: i64 = 8_000;
const MAX_INTERVAL_US: i64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::player) enum Direction {
    Forward,
    Backward,
}

fn coarse_move(previous: Option<ClockTime>, target: ClockTime) -> bool {
    previous
        .is_some_and(|last| last.nseconds().abs_diff(target.nseconds()) >= COARSE_MOVE.nseconds())
}

#[derive(Clone, Copy, Default)]
pub(super) struct Motion {
    last: Option<(ClockTime, i64)>,
    direction: Option<Direction>,
    fast: bool,
}

impl Motion {
    pub(super) fn refine_in(&self, now_us: i64) -> Duration {
        let Some((_, at)) = self.last else {
            return Duration::ZERO;
        };
        let age = now_us.saturating_sub(at).max(0) as u64;
        REFINE_DELAY.saturating_sub(Duration::from_micros(age))
    }

    pub(super) fn update(
        &mut self,
        previous: Option<ClockTime>,
        target: ClockTime,
        now_us: i64,
    ) -> Option<Direction> {
        let last = self.last.replace((target, now_us));
        let direction = match previous {
            Some(from) if target > from => Some(Direction::Forward),
            Some(from) if target < from => Some(Direction::Backward),
            _ => None,
        };
        self.fast = match last {
            None => coarse_move(previous, target),
            Some((from, _)) if previous != Some(from) => false,
            Some(_) if self.direction.is_some() && self.direction != direction => false,
            Some((from, at)) => {
                let elapsed = now_us.saturating_sub(at);
                // A batch or a long pause gives no reliable speed estimate.
                if !(1_000..=MAX_INTERVAL_US).contains(&elapsed) {
                    coarse_move(previous, target)
                } else {
                    let speed = if self.fast { HOLD_SPEED } else { ENTER_SPEED };
                    let travel = target.nseconds().abs_diff(from.nseconds());
                    travel >= speed * elapsed.max(MIN_INTERVAL_US) as u64 * 1_000
                }
            }
        };
        self.direction = direction;
        if self.fast { direction } else { None }
    }
}
