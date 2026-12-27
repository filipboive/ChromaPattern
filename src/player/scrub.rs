// SPDX-License-Identifier: GPL-3.0-or-later
//! What a drag on the seek bar shows. Previews share the paused video
//! pipeline. They take the latest movement, what is on screen and what GstPlay
//! has completed, and say what to do next. The player carries it out, keeps
//! the timers, and owns the latest exact destination throughout, even while a
//! preview lags.

mod guard;
mod motion;

use super::transport::TransportIntent;
use gstreamer::{self as gst, ClockTime};
use guard::PreviewGuard;
pub(super) use motion::Direction;
use motion::{COARSE_MOVE, Motion};
use std::{cell::Cell, time::Duration};

/// How long a preview may take. Bound recovery below the slider's inactivity
/// timeout.
pub(super) const PREVIEW_LIMIT: Duration = Duration::from_millis(150);

impl Direction {
    fn remaining(self, from: ClockTime, target: ClockTime) -> Option<ClockTime> {
        match self {
            Self::Forward => target.checked_sub(from),
            Self::Backward => from.checked_sub(target),
        }
    }

    // SNAP_AFTER can select an audio packet in an interleaved file and
    // force a full video decode. Seek to the last keyframe in the interval
    // instead, leaving the exact destination on the far side of the preview.
    fn preview_position(self, frame: ClockTime, target: ClockTime) -> Option<ClockTime> {
        if self.remaining(frame, target)? < COARSE_MOVE {
            return None;
        }
        Some(match self {
            Self::Forward => target,
            Self::Backward => target + COARSE_MOVE,
        })
    }

    fn accepts(self, frame: ClockTime, target: ClockTime) -> bool {
        self.remaining(frame, target)
            .is_some_and(|gap| gap <= COARSE_MOVE)
    }
}

fn step_distance(from: ClockTime, target: ClockTime, end: ClockTime) -> Option<ClockTime> {
    let delta = target.checked_sub(from)?;
    (target < end && !delta.is_zero() && delta <= ClockTime::SECOND * 2).then_some(delta)
}

/// What is on screen. Read only when an answer depends on it.
pub(super) trait View {
    /// Monotonic time in microseconds.
    fn now(&self) -> i64;
    /// No state change is under way.
    fn settled(&self) -> bool;
    /// The end of the video, if it is paused and settled.
    fn paused_end(&self) -> Option<ClockTime>;
    /// The start of the frame in the sink.
    fn frame(&self) -> Option<ClockTime>;
    /// Where GStreamer decodes on from.
    fn pipeline_position(&self) -> Option<ClockTime>;
}

/// What the player has to do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Act {
    /// The next move is GstPlay's or the user's.
    Wait,
    /// Send the event from `prepare` for this preview, then report `sent` or
    /// `rejected`.
    Show(Preview),
    /// Ask `refine` after this time, unless another command comes first.
    Hold(Duration),
    /// Seek to the latest destination exactly, and play on if `resume`.
    Land { resume: bool },
    /// The answer was for another seek. Seek here once more.
    Repeat(ClockTime),
}

/// A picture near `target`, found faster than by seeking there exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Preview {
    target: ClockTime,
    way: Way,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    /// Decode on from the picture on screen.
    Step(ClockTime),
    /// The last keyframe before `position`. It must not end before `floor`.
    Keyframe {
        direction: Direction,
        position: ClockTime,
        floor: ClockTime,
    },
}

/// What a preview on its way still needs from GStreamer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Step,
    Preroll,
    Keyframe(Direction),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum State {
    #[default]
    Idle,
    Anchoring {
        next: Option<Direction>,
    },
    Held,
    Preview {
        seq: gst::Seqnum,
        target: ClockTime,
        phase: Phase,
        finish: Option<TransportIntent>,
        next: Option<Direction>,
    },
    // Sparse keyframes made this gesture unsuitable for previews.
    Exact,
    Recovering,
}

#[derive(Default)]
pub(super) struct Drag {
    state: Cell<State>,
    motion: Cell<Motion>,
    guard: Cell<Option<PreviewGuard>>,
}

impl Drag {
    pub(super) fn reset(&self) {
        // Name every field, without `..`, as `Playback::retire` does.
        let Self {
            state,
            motion,
            guard,
        } = self;
        guard.set(None);
        state.set(State::Idle);
        motion.take();
    }

    /// Previews may be on screen instead of the destination.
    pub(super) fn active(&self) -> bool {
        matches!(
            self.state.get(),
            State::Anchoring { .. } | State::Preview { .. } | State::Held
        )
    }

    /// The preview is on screen. The next move is the user's.
    pub(super) fn held(&self) -> bool {
        self.state.get() == State::Held
    }

    /// The pointer is at `target` and was at `previous`, unless this starts
    /// the gesture. None asks for an ordinary seek there. `can_start` tells
    /// whether this video can show previews at all.
    pub(super) fn moved(
        &self,
        previous: Option<ClockTime>,
        target: ClockTime,
        seeking: bool,
        can_start: impl FnOnce() -> bool,
        view: &impl View,
    ) -> Option<Act> {
        let mut motion = self.motion.get();
        let next = motion.update(previous, target, view.now());
        self.motion.set(motion);
        if next.is_none() && previous.is_some_and(|last| last > target) {
            return None;
        }
        let mut state = self.state.get();
        match &mut state {
            State::Preview {
                finish: None,
                next: queued,
                ..
            }
            | State::Anchoring { next: queued } => {
                // The in-flight seek retains its direction even on a turn.
                *queued = next;
            }
            State::Held => return Some(self.preview(target, next, view)),
            State::Idle if can_start() => {
                if !seeking {
                    return Some(self.preview(target, next, view));
                }
                // Let the initial seek land once. Restarting it on each
                // motion can starve forward steps for the whole gesture.
                state = State::Anchoring { next };
            }
            _ => return None,
        }
        self.state.set(state);
        Some(Act::Wait)
    }

    fn preview(&self, target: ClockTime, next: Option<Direction>, view: &impl View) -> Act {
        let Some(end) = view.paused_end().filter(|end| target < *end) else {
            return self.land(State::Idle, false);
        };
        let way = if let Some(direction) = next {
            // A queued preview can outlive the drag while the previous
            // seek is finishing. Go directly to the destination then.
            if self.refine_in(view).is_zero() {
                return self.land(State::Idle, false);
            }
            let Some(frame) = view.frame() else {
                return self.land(State::Idle, false);
            };
            let Some(position) = direction.preview_position(frame, target) else {
                return self.hold(view);
            };
            Way::Keyframe {
                direction,
                position,
                floor: frame.min(target),
            }
        } else if let Some(from) = view.pipeline_position()
            && let Some(delta) = step_distance(from, target, end)
        {
            Way::Step(delta)
        } else {
            return self.land(State::Idle, false);
        };
        Act::Show(Preview { target, way })
    }

    /// The event that asks for the preview. None if a sparse keyframe could
    /// not be kept off the screen.
    pub(super) fn prepare(
        &self,
        preview: Preview,
        seq: gst::Seqnum,
        sink: &gst::Element,
    ) -> Option<gst::Event> {
        Some(match preview.way {
            Way::Step(delta) => gst::event::Step::builder(delta, 1.0, true, false)
                .seqnum(seq)
                .build(),
            Way::Keyframe {
                position, floor, ..
            } => {
                self.guard
                    .set(Some(PreviewGuard::install(sink, seq, floor)?));
                gst::event::Seek::builder(
                    1.0,
                    gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE,
                    gst::SeekType::Set,
                    position,
                    gst::SeekType::Set,
                    None::<ClockTime>,
                )
                .seqnum(seq)
                .build()
            }
        })
    }

    /// Ask `expire` after `PREVIEW_LIMIT`.
    pub(super) fn sent(&self, preview: Preview, seq: gst::Seqnum) {
        let (phase, next) = match preview.way {
            Way::Step(_) => (Phase::Step, None),
            Way::Keyframe { direction, .. } => (Phase::Keyframe(direction), Some(direction)),
        };
        self.state.set(State::Preview {
            seq,
            target: preview.target,
            phase,
            finish: None,
            next,
        });
    }

    pub(super) fn rejected(&self) -> Act {
        self.land(State::Idle, false)
    }

    pub(super) fn expire(&self, sent: gst::Seqnum) -> Act {
        match self.state.get() {
            State::Preview { seq, finish, .. } if seq == sent => {
                self.land(State::Recovering, finish == Some(TransportIntent::Play))
            }
            _ => Act::Wait,
        }
    }

    /// The pointer was released.
    pub(super) fn release(&self) -> Act {
        self.motion.take();
        if self.state.get() == State::Exact {
            self.state.set(State::Idle);
            return Act::Wait;
        }
        self.finish(None).unwrap_or(Act::Wait)
    }

    /// End the previews at the destination, which a command may just have
    /// changed. None if there are none, so that the command acts at once.
    ///
    /// An outstanding native ASYNC_DONE can acknowledge a new GstPlay
    /// seek at the previous position. Finish that native operation first.
    pub(super) fn finish(&self, intent: Option<TransportIntent>) -> Option<Act> {
        let resume = intent == Some(TransportIntent::Play);
        let mut state = self.state.get();
        match &mut state {
            State::Preview { finish, .. } => {
                *finish = intent.or(*finish).or(Some(TransportIntent::Pause));
                self.state.set(state);
                Some(Act::Wait)
            }
            State::Held => Some(self.land(State::Idle, resume)),
            State::Anchoring { .. } => Some(self.land(State::Recovering, resume)),
            _ => None,
        }
    }

    pub(super) fn step_done(&self, seqnum: gst::Seqnum, eos: bool) {
        let mut state = self.state.get();
        if let State::Preview {
            seq, phase, finish, ..
        } = &mut state
            && *phase == Phase::Step
            && *seq == seqnum
        {
            *phase = Phase::Preroll;
            if eos {
                finish.get_or_insert(TransportIntent::Pause);
            }
            self.state.set(state);
        }
    }

    /// The pipeline has prerolled. `destination` is the user's latest.
    pub(super) fn async_done(
        &self,
        message: gst::Seqnum,
        destination: Option<ClockTime>,
        view: &impl View,
    ) -> Act {
        let State::Preview {
            seq,
            target,
            phase,
            finish,
            next,
        } = self.state.get()
        else {
            return Act::Wait;
        };
        // Pipeline ASYNC_DONE has its own sequence number and can arrive
        // late from the preceding managed seek.
        if phase == Phase::Step || message < seq || !view.settled() {
            return Act::Wait;
        }
        let Some(latest) = destination else {
            return Act::Wait;
        };
        let sparse = self.guard.take().is_some_and(|guard| guard.skipped());
        if finish.is_some() {
            self.land(State::Idle, finish == Some(TransportIntent::Play))
        } else if let Phase::Keyframe(direction) = phase
            && (sparse
                || !view
                    .frame()
                    .is_some_and(|frame| direction.accepts(frame, target)))
        {
            self.land(State::Exact, false)
        } else if latest != target {
            self.preview(latest, next, view)
        } else if matches!(phase, Phase::Keyframe(_)) {
            self.hold(view)
        } else {
            // The native time step already supplied a fine-grained picture.
            self.state.set(State::Held);
            Act::Wait
        }
    }

    /// GstPlay completed a seek at `position`. None if that is the user's own
    /// and not one that a preview has overtaken.
    pub(super) fn seek_done(
        &self,
        position: Option<ClockTime>,
        destination: Option<ClockTime>,
        view: &impl View,
    ) -> Option<Act> {
        match self.state.get() {
            State::Idle | State::Exact => None,
            State::Anchoring { next } => {
                self.state.set(State::Idle);
                let latest = destination.filter(|_| position != destination)?;
                Some(self.preview(latest, next, view))
            }
            State::Recovering => {
                // After a timeout a late step can still consume the first
                // seek. Retry a mismatched acknowledgement at most once.
                self.state.set(State::Idle);
                destination
                    .filter(|_| position != destination)
                    .map(Act::Repeat)
            }
            State::Held | State::Preview { .. } => Some(Act::Wait),
        }
    }

    /// The wait that `Hold` asked for is over. The pointer may still be down.
    /// Keep the same motion history as when preroll consumed the entire delay.
    pub(super) fn refine(&self) -> Act {
        if self.held() {
            self.land(State::Idle, false)
        } else {
            Act::Wait
        }
    }

    fn refine_in(&self, view: &impl View) -> Duration {
        self.motion.get().refine_in(view.now())
    }

    fn hold(&self, view: &impl View) -> Act {
        // Refine a keyframe even if the pointer stays down. A new drag
        // destination or intervening command supersedes this deadline.
        let delay = self.refine_in(view);
        if delay.is_zero() {
            return self.land(State::Idle, false);
        }
        self.state.set(State::Held);
        Act::Hold(delay)
    }

    fn land(&self, state: State, resume: bool) -> Act {
        self.guard.set(None);
        self.state.set(state);
        Act::Land { resume }
    }
}
