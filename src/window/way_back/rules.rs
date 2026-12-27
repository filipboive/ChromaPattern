//! When there is a way back after a jump, to where, and whether its label shows.

const SECOND: u64 = 1_000_000_000;
/// Shorter jumps are easy to undo with the keys.
const FAR: u64 = 60 * SECOND;
/// A drag that comes this close to where it began takes its new mark away.
const RETURNING: u64 = 30 * SECOND;
/// The very start and end of a video are easy to find again.
const EDGE: u64 = 60 * SECOND;
/// This close to the spot counts as back there.
const NEAR: u64 = 10 * SECOND;
/// Whoever keeps watching this long after a jump forward meant to go there.
const SETTLED: u64 = 180 * SECOND;
/// Playback moves in small steps. Anything longer is a report from before a jump.
const STEP: u64 = 15 * SECOND;

/// A press on the seek bar until it ends.
struct Hold {
    origin: u64,
    to: Option<u64>,
    duration: u64,
    /// The spot on display comes from this drag.
    made: bool,
    told: bool,
}

#[derive(Default)]
pub(super) struct Rules {
    enabled: bool,
    spot: Option<u64>,
    label: bool,
    /// The user removed a mark. Later ones in this video come without a label.
    quiet: bool,
    hold: Option<Hold>,
    landed: u64,
    last: Option<u64>,
}

impl Rules {
    pub(super) fn spot(&self) -> Option<u64> {
        self.spot
    }

    pub(super) fn label(&self) -> bool {
        self.label
    }

    /// A video starts without a spot, and turned off until its choice is known.
    pub(super) fn open(&mut self) {
        *self = Self::default();
    }

    pub(super) fn enable(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.clear();
        }
    }

    pub(super) fn clear(&mut self) {
        self.spot = None;
        self.label = false;
        if let Some(hold) = &mut self.hold {
            hold.made = false;
        }
    }

    pub(super) fn dismiss(&mut self) {
        self.clear();
        self.quiet = true;
    }

    pub(super) fn end_label(&mut self) {
        self.label = false;
    }

    pub(super) fn press(&mut self, origin: u64) {
        // Only the first jump has something to say.
        self.label = false;
        self.hold = Some(Hold {
            origin,
            to: None,
            duration: 0,
            made: false,
            told: self.quiet,
        });
    }

    pub(super) fn drag(&mut self, to: u64, duration: u64) {
        let Some(hold) = &mut self.hold else { return };
        hold.to = Some(to);
        hold.duration = duration;
        let way = to.abs_diff(hold.origin);
        let findable = hold.origin < EDGE || hold.origin.saturating_add(EDGE) > duration;
        if self.enabled && self.spot.is_none() && way >= FAR && !findable {
            self.spot = Some(hold.origin);
            self.label = !hold.told;
            hold.made = true;
            hold.told = true;
        } else if hold.made && way < RETURNING {
            self.clear();
        }
    }

    pub(super) fn release(&mut self) {
        let Some(hold) = self.hold.take() else { return };
        let Some(to) = hold.to else { return };
        self.landed = to;
        self.last = None;
        let over = self.spot.is_some_and(|spot| {
            if hold.made {
                to.abs_diff(spot) < FAR
            } else {
                // In a long video one pixel can be more than half a minute.
                to.abs_diff(spot) <= NEAR.max(hold.duration / 500)
            }
        });
        if over {
            self.clear();
        }
    }

    /// A jump without a drag, for example to another chapter.
    pub(super) fn jump(&mut self, from: u64, to: u64, duration: u64) {
        self.press(from);
        self.drag(to, duration);
        self.release();
    }

    /// Playback has come to a position.
    pub(super) fn played(&mut self, position: u64) {
        if self.hold.is_some() {
            return;
        }
        let last = self.last.replace(position);
        let Some(spot) = self.spot else { return };
        let over = if self.landed < spot {
            last.is_some_and(|last| last < spot && spot <= position && position - last <= STEP)
        } else {
            position >= self.landed.saturating_add(SETTLED)
        };
        if over {
            self.clear();
        }
    }
}
