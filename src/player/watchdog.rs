// SPDX-License-Identifier: GPL-3.0-or-later
//! Decide whether GstPlay owes an answer, how long it may take, and what is
//! left to do when none comes. The player reports what it is doing and carries
//! out the verdict. One timer serves all commands, so that a drag does not
//! start one for each of its events.

use super::{
    load::LoadPhase,
    stepper::StepPhase,
    transport::{PlayerState, TransportIntent},
};
use glib::ControlFlow;
use gstreamer::{self as gst, prelude::*};
use std::{
    cell::{Cell, RefCell},
    time::{Duration, Instant},
};

// Match multiqueue's own allowance for inactive streams. This is a
// compressed-data time budget, not an extra delay before playback.
const PREROLL_TIME: u64 = 5 * gst::ClockTime::SECOND.nseconds();
const REPLY_LIMIT: Duration = Duration::from_secs(8);
const OPEN_LIMIT: Duration = Duration::from_secs(20);
// Give slow media more time, but a single buffering message is not progress.
const BUFFERING_LIMIT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Waiting {
    Uri,
    Preroll,
    Seek,
    Step,
    Pause,
    Play,
    Stop,
}

impl Waiting {
    fn needs_forward_preroll(self, phase: Option<StepPhase>) -> bool {
        match self {
            Self::Seek | Self::Preroll => true,
            // Stepping seeks forward to anchor a frame or to display the
            // picture found by the reverse search. Either seek can stall
            // behind queued audio just like an ordinary paused seek.
            Self::Step => matches!(
                phase,
                Some(
                    StepPhase::ForwardAnchorInFlight(_)
                        | StepPhase::LookBehindInFlight(_)
                        | StepPhase::RestoreInFlight(_)
                )
            ),
            Self::Uri | Self::Pause | Self::Play | Self::Stop => false,
        }
    }
}

/// What the player is doing, as far as it decides who has to answer.
#[derive(Clone, Copy)]
pub(super) struct Activity {
    pub(super) closed: bool,
    /// The intent and phase of a load on its way.
    pub(super) load: Option<(TransportIntent, LoadPhase)>,
    /// What the user wants once nothing is loading.
    pub(super) intent: TransportIntent,
    pub(super) state: PlayerState,
    pub(super) has_media: bool,
    /// A drag is in progress.
    pub(super) dragging: bool,
    /// The picture for the drag is on screen. The next move is the user's.
    pub(super) drag_settled: bool,
    pub(super) seeking: bool,
    pub(super) stepping: bool,
    pub(super) step_phase: Option<StepPhase>,
    pub(super) autoplay_held: bool,
}

impl Activity {
    /// `native` is the current and pending state of the pipeline.
    fn awaiting(&self, native: impl FnOnce() -> (gst::State, gst::State)) -> Option<Waiting> {
        if self.closed {
            return None;
        }
        if let Some((intent, phase)) = self.load {
            if intent == TransportIntent::Stop {
                // The URI handoff stops whatever was running before it.
                return self.awaiting_stop();
            }
            return match phase {
                LoadPhase::Queued | LoadPhase::AwaitingUri => Some(Waiting::Uri),
                // Discovery and its file read have their own deadlines. They
                // run on workers and have not asked GstPlay to preroll.
                LoadPhase::InputReady => None,
                LoadPhase::Preroll => Some(Waiting::Preroll),
                LoadPhase::Seeking(_) => Some(Waiting::Seek),
            };
        }
        // GstPlay also owes a Stopped after an error, which leaves no media.
        if self.intent == TransportIntent::Stop {
            return self.awaiting_stop();
        }
        if !self.has_media || self.drag_settled {
            return None;
        }
        if self.seeking {
            return Some(Waiting::Seek);
        }
        if self.stepping {
            return Some(Waiting::Step);
        }
        match self.intent {
            TransportIntent::Pause if self.state != PlayerState::Paused => Some(Waiting::Pause),
            TransportIntent::Play
                if !self.autoplay_held
                    && (self.state != PlayerState::Playing || {
                        // Subtitle switches retain the visible Playing state
                        // throughout the replacement's paused preroll.
                        let (current, pending) = native();
                        !playing_settled(current, pending)
                    }) =>
            {
                Some(Waiting::Play)
            }
            _ => None,
        }
    }

    /// Playback runs, and nobody has asked for anything else.
    pub(super) fn steady(&self, native: impl FnOnce() -> (gst::State, gst::State)) -> bool {
        !self.closed
            && self.load.is_none()
            && self.has_media
            && self.intent == TransportIntent::Play
            && self.state == PlayerState::Playing
            && !self.autoplay_held
            && !self.dragging
            && !self.drag_settled
            && self.awaiting(native).is_none()
    }

    fn awaiting_stop(&self) -> Option<Waiting> {
        (self.state != PlayerState::Stopped).then_some(Waiting::Stop)
    }
}

/// What the player has to do now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Verdict {
    /// Nothing is owed. The watch has ended.
    Idle,
    Wait,
    /// A paused seek may be stuck behind full audio queues. Make room.
    WidenQueue,
    /// GstPlay did not stop. Nothing further can be asked of it.
    AssumeStopped,
    /// Load the video again where it was, or give up if that is impossible.
    Reload(Waiting),
    GiveUp(Waiting),
}

#[derive(Default)]
pub(super) struct Watchdog {
    scheduled: Cell<bool>,
    buffering: Cell<Option<u32>>,
    deadline: Cell<Option<(Waiting, Instant)>>,
    retried: Cell<bool>,
    step_recheck: Cell<Option<u64>>,
    expanded: RefCell<Option<(glib::WeakRef<gst::Element>, u64)>>,
    pub(super) sidecar_end: Cell<Option<u64>>,
}

impl Watchdog {
    pub(super) fn reset(&self) {
        self.restore_queue();
        self.retried.set(false);
        self.deadline.take();
        self.buffering.set(None);
    }

    pub(super) fn buffering(&self, percent: u32) {
        if percent >= 100 {
            self.finish_buffering();
        } else if self
            .buffering
            .get()
            .is_none_or(|previous| percent > previous)
        {
            self.buffering.set(Some(percent));
            self.deadline.take();
        }
    }

    pub(super) fn finish_buffering(&self) {
        if self.buffering.take().is_some() {
            self.deadline.take();
        }
    }

    /// A new command has its own deadline.
    pub(super) fn restart(&self) {
        self.deadline.take();
    }

    /// Start checking, unless that is under way. A tick always examines the
    /// current command, also when an earlier one started the timer.
    pub(super) fn schedule(&self, tick: impl FnMut() -> ControlFlow + 'static) {
        if !self.scheduled.replace(true) {
            glib::timeout_add_local(Duration::from_millis(250), tick);
        }
    }

    /// Any verdict but Wait and WidenQueue ends the timer. The player can start
    /// a new one while it carries the verdict out.
    pub(super) fn check(
        &self,
        activity: &Activity,
        now: Instant,
        native: impl FnOnce() -> (gst::State, gst::State),
    ) -> Verdict {
        let Some(wait) = activity.awaiting(native) else {
            self.scheduled.set(false);
            self.reset();
            return Verdict::Idle;
        };
        if self.expired(wait, now) {
            self.scheduled.set(false);
            return self.unanswered(wait);
        }
        if wait.needs_forward_preroll(activity.step_phase)
            && !activity.dragging
            && self.expanded.borrow().is_none()
        {
            return Verdict::WidenQueue;
        }
        Verdict::Wait
    }

    fn expired(&self, wait: Waiting, now: Instant) -> bool {
        if let Some((operation, until)) = self.deadline.get()
            && operation == wait
        {
            return now >= until;
        }
        let limit = match wait {
            _ if self.buffering.get().is_some() => BUFFERING_LIMIT,
            Waiting::Uri | Waiting::Preroll => OPEN_LIMIT,
            _ => REPLY_LIMIT,
        };
        self.deadline.set(Some((wait, now + limit)));
        false
    }

    fn unanswered(&self, wait: Waiting) -> Verdict {
        match wait {
            Waiting::Stop => Verdict::AssumeStopped,
            // The handoff itself is stuck. Another one would only queue up.
            Waiting::Uri => Verdict::GiveUp(wait),
            // One attempt until playback settles, even if it proves impossible.
            _ if self.retried.replace(true) => Verdict::GiveUp(wait),
            _ => Verdict::Reload(wait),
        }
    }

    pub(super) fn is_buffering(&self) -> bool {
        self.buffering.get().is_some()
    }

    /// Returns false if this command is already being rechecked.
    pub(super) fn begin_step_recheck(&self, revision: u64) -> bool {
        self.step_recheck.replace(Some(revision)) != Some(revision)
    }

    pub(super) fn finish_step_recheck(&self, revision: u64) {
        if self.step_recheck.get() == Some(revision) {
            self.step_recheck.take();
        }
    }

    // A variable-rate video can need many seconds of compressed data to
    // produce one frame. If audio fills its queue first, the demuxer stops
    // feeding video and a paused seek can never finish. Give the decoder
    // room only while it is blocked. Keep the per-stream byte limit intact.
    // Returns true if this was the case.
    pub(super) fn widen_queue(&self, pipeline: &gst::Element) -> bool {
        let Some(bin) = pipeline.downcast_ref::<gst::Bin>() else {
            return false;
        };
        // If decodebin is rebuilding, try again on the next tick.
        for queue in bin.iterate_recurse().into_iter().map_while(Result::ok) {
            if !queue.factory().is_some_and(|f| f.name() == "multiqueue")
                || !queue.property::<bool>("use-interleave")
                || queue.property::<u32>("max-size-bytes") == 0
            {
                continue;
            }
            let original = queue.property::<u64>("min-interleave-time");
            let limit = queue.property::<u64>("max-size-time");
            if original >= PREROLL_TIME || limit == 0 || limit >= PREROLL_TIME {
                continue;
            }
            let mut video_empty = false;
            let mut audio_full = false;
            for pad in queue.sink_pads() {
                let Some(caps) = pad.current_caps() else {
                    continue;
                };
                let Some(kind) = caps.structure(0) else {
                    continue;
                };
                video_empty |= kind.name().starts_with("video/")
                    && pad.property::<u32>("current-level-buffers") == 0;
                audio_full |= kind.name().starts_with("audio/")
                    && pad.property::<u64>("current-level-time") >= limit;
            }
            if video_empty && audio_full {
                self.expanded.replace(Some((queue.downgrade(), original)));
                queue.set_property("min-interleave-time", PREROLL_TIME);
                return true;
            }
        }
        false
    }

    fn restore_queue(&self) {
        if let Some((weak, original)) = self.expanded.take()
            && let Some(queue) = weak.upgrade()
            && queue.property::<u64>("min-interleave-time") == PREROLL_TIME
        {
            queue.set_property("min-interleave-time", original);
        }
    }
}

fn playing_settled(current: gst::State, pending: gst::State) -> bool {
    current == gst::State::Playing && pending == gst::State::VoidPending
}

pub(super) fn reached_end(position: Option<gst::ClockTime>, duration: gst::ClockTime) -> bool {
    !duration.is_zero() && position.is_some_and(|p| p >= duration)
}
