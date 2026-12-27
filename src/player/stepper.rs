// SPDX-License-Identifier: GPL-3.0-or-later
//! Frame-step ordering, preroll decisions and visible position ownership.
//! The player supplies live observations and delivers the returned events.

use gstreamer::{self as gst, prelude::*};
use std::{
    cell::Cell,
    collections::VecDeque,
    sync::{Arc, Mutex},
};

mod leading;

/// The seek sent to GstPlay can answer after the stepper has moved on.
/// A retry can have the same phase and timestamp, but gets a new event.
#[derive(Default)]
pub(super) struct SeekReplies(Cell<Option<gst::Seqnum>>);

impl SeekReplies {
    pub(super) fn sent(&self, event: &gst::EventRef) -> gst::Seqnum {
        let seqnum = event.seqnum();
        self.0.set(Some(seqnum));
        seqnum
    }

    pub(super) fn accepts(&self, seqnum: gst::Seqnum, step: &Stepper) -> bool {
        self.0.get() == Some(seqnum)
            && (step.forward_seek().is_some()
                || matches!(step.phase, Some(StepPhase::ReverseSeekInFlight(_))))
    }
}

/// The forward seek a step is waiting for, and the picture it must show.
#[derive(Clone, Default)]
pub(super) struct Awaited(Arc<Mutex<Option<(gst::Seqnum, gst::ClockTime)>>>);

impl Awaited {
    pub(super) fn set(&self, seq: gst::Seqnum, target: gst::ClockTime) {
        *self.0.lock().unwrap() = Some((seq, target));
    }

    fn target(&self, seq: gst::Seqnum) -> Option<gst::ClockTime> {
        let awaited = self.0.lock().unwrap();
        awaited.filter(|(own, _)| *own == seq).map(|(_, t)| t)
    }
}

// Reverse segments are used only while paused to find the preceding PTS.
// Open GOPs can be missing references in this direction. GstVideoSink can
// keep last-sample and complete native steps without painting the preroll.
// Follow serialized segments at the actual sink so any forward restore,
// superseding seek or new load re-enables painting before its first frame.
// A step's forward seek can miss and preroll a later scene. Keep the old
// picture until another attempt finds the right one.
pub(super) fn hide_step_searches(sink: &gst::Element, awaited: Awaited) {
    let pad = sink.static_pad("sink").expect("gtk4paintablesink sink pad");
    let search = Mutex::new(Search::default());
    let mask = gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::BUFFER;
    pad.add_probe(mask, move |pad, info| {
        let mut search = search.lock().unwrap();
        let show = if let Some(buffer) = info.buffer() {
            search.buffer(buffer)
        } else if let Some(gst::EventView::Segment(event)) = info.event().map(|e| e.view()) {
            Some(search.segment(event.segment(), awaited.target(event.seqnum())))
        } else {
            None
        };
        if let Some(show) = show
            && let Some(sink) = pad.parent_element()
        {
            sink.set_property("show-preroll-frame", show);
        }
        gst::PadProbeReturn::Ok
    });
}

#[derive(Default)]
struct Search {
    segment: Option<gst::FormattedSegment<gst::ClockTime>>,
    target: Option<gst::ClockTime>,
    hidden: bool,
}

impl Search {
    fn segment(&mut self, segment: &gst::Segment, target: Option<gst::ClockTime>) -> bool {
        let forward = segment.rate() > 0.0;
        self.segment = segment.downcast_ref().cloned();
        self.target = target.filter(|_| forward);
        self.hidden = false;
        forward
    }

    // Only the first picture after the seek can be a miss. Show the next one
    // in any case: Play may follow, and a later pause prerolls again.
    fn buffer(&mut self, buffer: &gst::BufferRef) -> Option<bool> {
        if self.target.is_none() && !self.hidden {
            return None;
        }
        let segment = self.segment.as_ref()?;
        let pts = buffer.pts()?;
        // The sink drops a picture outside the segment without a preroll.
        segment.clip(pts, buffer.duration().map(|duration| pts + duration))?;
        let shown = self
            .target
            .take()
            .is_none_or(|target| segment.to_stream_time(pts) == Some(target));
        self.hidden = !shown;
        Some(shown)
    }
}

#[derive(Default)]
pub(super) struct Stepper {
    requests: VecDeque<(bool, Option<gst::ClockTime>)>,
    phase: Option<StepPhase>,
    completed: VecDeque<gst::ClockTime>,
    resume_pending: bool,
    stable_position: Option<gst::ClockTime>,
    hold_position: bool,
    forward_step_retried: bool,
    leading: Option<leading::Leading>,
    restore_fallback: Option<gst::ClockTime>,
    /// The restore goes to a remembered time. Search in reverse from here
    /// if the picture is not there.
    direct: Option<gst::ClockTime>,
    /// The seek in flight repeats one that found no usable picture.
    retrying: bool,
    times: super::decode::PictureTimes,
}

/// Paused frames after a seek can have identical clipped stream times.
/// Preserve a known interval end across the matching native step messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FrameTiming {
    pub position: gst::ClockTime,
    pub end: Option<gst::ClockTime>,
}

impl FrameTiming {
    // After clipping, consecutive overlapping frames can start at the same
    // stream time. Retry only when the sink hasn't shown a later interval.
    fn end_advanced(self, current_end: impl FnOnce() -> Option<gst::ClockTime>) -> bool {
        self.end.is_some_and(|end| {
            end > self.position && current_end().is_some_and(|current| current > end)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StepPhase {
    ForwardAnchor(gst::ClockTime),
    ForwardAnchorInFlight(gst::ClockTime),
    ForwardAnchorDone(gst::ClockTime),
    ForwardStep,
    ForwardStepInFlight(FrameTiming, gst::Seqnum),
    ForwardStepDone(FrameTiming, bool),
    ForwardStepReady(FrameTiming, bool),
    /// Decode up to the picture on screen, to learn which one precedes it.
    LookBehind(gst::ClockTime),
    LookBehindInFlight(gst::ClockTime),
    LookBehindDone(gst::ClockTime),
    ReverseSeek(gst::ClockTime),
    ReverseSeekInFlight(gst::ClockTime),
    ReverseSeekDone(gst::ClockTime),
    ReverseStep(gst::ClockTime),
    ReverseStepInFlight(gst::ClockTime, gst::Seqnum),
    ReverseStepDone(gst::ClockTime),
    ReverseStepReady(gst::ClockTime),
    ReverseRunReady(gst::ClockTime),
    Restore(gst::ClockTime),
    RestoreInFlight(gst::ClockTime),
    RestoreDone(gst::ClockTime),
    ManagedRestore,
}

pub(super) enum StepAction {
    Event(gst::Event),
    Done(gst::ClockTime),
    Unavailable { restore: Option<gst::ClockTime> },
    Resume,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum StepRecovery {
    Restore(gst::ClockTime),
    ResumeForward,
    CheckRestore,
}

impl Stepper {
    pub(super) fn set_times(&mut self, times: super::decode::PictureTimes) {
        self.times = times;
    }

    pub(super) fn watch_reverse_input(&mut self, pipeline: &gst::Element, seq: gst::Seqnum) {
        if matches!(self.phase, Some(StepPhase::ReverseSeekInFlight(_))) {
            self.leading.get_or_insert_default().watch(pipeline, seq);
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.phase.is_some() || !self.requests.is_empty()
    }

    // A completed frame or deferred Play can still need delivery once the
    // last step has finished. A held position alone needs no pipeline query.
    pub(super) fn has_work(&self) -> bool {
        self.busy() || !self.completed.is_empty() || self.resume_pending
    }

    pub(super) fn resume_pending(&self) -> bool {
        self.resume_pending
    }

    pub(super) fn phase(&self) -> Option<StepPhase> {
        self.phase
    }

    pub(super) fn holds_position(&self) -> bool {
        self.busy() || self.hold_position
    }

    pub(super) fn stable_position(&self) -> Option<gst::ClockTime> {
        self.stable_position
    }

    pub(super) fn enqueue(
        &mut self,
        forward: bool,
        before_pause: Option<gst::ClockTime>,
        current: Option<gst::ClockTime>,
    ) {
        if !self.busy() || self.stable_position.is_none() {
            // Several leading pictures can be stepped through separately.
            // Keep their times only while paused at our last confirmed step.
            if !self.hold_position || current != self.stable_position {
                self.leading = None;
            }
            self.stable_position = current;
        }
        self.resume_pending = false;
        self.requests.push_back((forward, before_pause));
    }

    // The transport owns the destination. Keep Play deferred through a
    // Pause/Play pair until GstPlay confirms the forward segment.
    pub(super) fn await_restore(&mut self) {
        self.phase = Some(StepPhase::ManagedRestore);
    }

    // A frame key queued behind a seek may have captured the preview
    // frame. Publish the exact landing until the step itself completes.
    pub(super) fn seek_landed(&mut self, position: Option<gst::ClockTime>) {
        if self.phase == Some(StepPhase::ManagedRestore) {
            self.phase = None;
        }
        if self.phase.is_none() && !self.requests.is_empty() && position.is_some() {
            self.stable_position = position;
        }
    }

    /// Return whether the caller needs to arm the lost-completion watchdog.
    pub(super) fn resume(&mut self, play: impl FnOnce()) -> bool {
        if !self.busy() {
            self.hold_position = false;
        }
        self.requests.clear();
        if self.phase.is_none() {
            play();
        } else {
            self.resume_pending = true;
        }
        self.resume_pending
    }

    pub(super) fn cancel_resume(&mut self) {
        self.resume_pending = false;
    }
    pub(super) fn cancel_steps_keep_resume(&mut self) {
        let resume_pending = self.resume_pending;
        self.reset();
        self.resume_pending = resume_pending;
    }
    // Keep the deferred Play intact until the transport supersedes the
    // step. A reverse segment must be cleared even if the sink lost its
    // last sample. Every phase that can own one has a recovery anchor.
    pub(super) fn pending_recovery(
        &self,
        current: impl FnOnce() -> Option<gst::ClockTime>,
        seekable: impl FnOnce() -> bool,
    ) -> Option<StepRecovery> {
        use StepPhase::*;
        let phase = self.phase.filter(|_| self.resume_pending)?;
        let position = || current().or(self.stable_position);
        Some(match phase {
            LookBehind(t)
            | LookBehindInFlight(t)
            | LookBehindDone(t)
            | ReverseSeek(t)
            | ReverseSeekInFlight(t)
            | ReverseSeekDone(t)
            | ReverseStep(t)
            | ReverseStepInFlight(t, _)
            | ReverseStepDone(t)
            | ReverseStepReady(t)
            | ReverseRunReady(t)
            | Restore(t)
            | RestoreInFlight(t)
            | RestoreDone(t) => StepRecovery::Restore(position().unwrap_or(t)),
            ManagedRestore => StepRecovery::CheckRestore,
            _ => position()
                .filter(|_| seekable())
                .map_or(StepRecovery::ResumeForward, StepRecovery::Restore),
        })
    }
    pub(super) fn reset(&mut self) {
        self.leading = None;
        self.restore_fallback = None;
        self.direct = None;
        self.retrying = false;
        self.requests.clear();
        self.phase = None;
        self.completed.clear();
        self.resume_pending = false;
        self.stable_position = None;
        self.hold_position = false;
        self.forward_step_retried = false;
    }

    pub(super) fn seek_previous_frame(&mut self, fps: gst::Fraction) -> bool {
        let Some(StepPhase::ReverseSeekInFlight(anchor)) = self.phase else {
            return false;
        };
        if fps.numer() <= 0 || fps.denom() <= 0 {
            return false;
        }
        let frame = gst::ClockTime::SECOND * fps.denom() as u64 / fps.numer() as u64;
        self.restore_fallback = Some(anchor);
        self.phase = Some(StepPhase::Restore(anchor.saturating_sub(frame)));
        true
    }

    /// The target of a forward seek about to be sent.
    pub(super) fn forward_seek(&self) -> Option<gst::ClockTime> {
        match self.phase {
            Some(StepPhase::ForwardAnchorInFlight(t) | StepPhase::RestoreInFlight(t)) => Some(t),
            Some(StepPhase::LookBehindInFlight(t)) => Some(just_before(t)),
            _ => None,
        }
    }

    /// The same, but only for its first attempt.
    pub(super) fn new_forward_seek(&self) -> Option<gst::ClockTime> {
        self.forward_seek().filter(|_| !self.retrying)
    }

    /// A settled forward seek without the picture at its target can start
    /// decoding earlier, like any other seek. The caller owns that budget.
    pub(super) fn retry_missed_seek(&mut self, retry: impl FnOnce(gst::ClockTime) -> bool) {
        let (target, again) = match self.phase {
            Some(StepPhase::ForwardAnchorDone(t)) => (t, StepPhase::ForwardAnchor(t)),
            Some(StepPhase::RestoreDone(t)) => (t, StepPhase::Restore(t)),
            Some(StepPhase::LookBehindDone(t)) => (just_before(t), StepPhase::LookBehind(t)),
            _ => return,
        };
        if retry(target) {
            self.retrying = true;
            self.phase = Some(again);
        } else {
            self.retrying = false;
            if let Some(StepPhase::LookBehindDone(anchor)) = self.phase {
                self.phase = Some(StepPhase::ReverseSeek(anchor));
                return;
            }
            // A remembered time is only a shortcut. Search for the picture
            // before telling the user that there is none.
            if let Some(anchor) = self.direct.take() {
                self.restore_fallback = None;
                self.phase = Some(StepPhase::ReverseSeek(anchor));
            }
        }
    }

    pub(super) fn event_rejected(&mut self) -> Option<gst::ClockTime> {
        self.leading = None;
        self.direct = None;
        self.retrying = false;
        match self.phase.take() {
            // A rejected initial reverse seek never installed a reverse
            // segment. A subsequent buffer step or restore can leave one.
            Some(StepPhase::ReverseStepInFlight(t, _) | StepPhase::RestoreInFlight(t)) => {
                Some(self.restore_fallback.take().unwrap_or(t))
            }
            _ => None,
        }
    }

    pub(super) fn async_done(&mut self) {
        let old = self.phase;
        self.phase = match self.phase.take() {
            Some(StepPhase::ForwardAnchorInFlight(target)) => {
                Some(StepPhase::ForwardAnchorDone(target))
            }
            // Consume a buffer step only after its matching STEP_DONE is
            // followed by the pipeline's ASYNC_DONE. This keeps queued rapid
            // steps from overtaking the prior step's preroll.
            Some(StepPhase::ForwardStepDone(before, eos)) => {
                Some(StepPhase::ForwardStepReady(before, eos))
            }
            Some(StepPhase::LookBehindInFlight(anchor)) => Some(StepPhase::LookBehindDone(anchor)),
            Some(StepPhase::ReverseSeekInFlight(target)) => {
                Some(StepPhase::ReverseSeekDone(target))
            }
            Some(StepPhase::ReverseStepDone(target)) => Some(StepPhase::ReverseStepReady(target)),
            Some(StepPhase::RestoreInFlight(position)) => Some(StepPhase::RestoreDone(position)),
            pending => pending,
        };
        step_debug(|| format!("async phase {old:?} -> {:?}", self.phase));
    }

    pub(super) fn step_done(&mut self, seqnum: gst::Seqnum, eos: bool) {
        let old = self.phase;
        self.phase = match self.phase.take() {
            Some(StepPhase::ForwardStepInFlight(before, expected)) if seqnum == expected => {
                Some(StepPhase::ForwardStepDone(before, eos))
            }
            Some(StepPhase::ReverseStepInFlight(target, expected)) if seqnum == expected => {
                Some(StepPhase::ReverseStepDone(target))
            }
            pending => pending,
        };
        step_debug(|| format!("step-done seq={seqnum:?} phase {old:?} -> {:?}", self.phase));
    }

    // Only a clipped reverse preroll or a forward step with an unchanged
    // timestamp needs the sample's interval end.
    pub(super) fn preroll_ready(
        &mut self,
        sample: impl FnOnce() -> Option<(gst::ClockTime, f64)>,
        interval_end: impl FnOnce() -> Option<gst::ClockTime>,
        seekable: impl FnOnce() -> bool,
    ) {
        self.phase = match self.phase.take() {
            Some(phase @ StepPhase::ForwardAnchorDone(target)) => match sample() {
                Some((position, rate)) if rate > 0.0 && position == target => {
                    self.retrying = false;
                    Some(StepPhase::ForwardStep)
                }
                _ => Some(phase),
            },
            Some(StepPhase::LookBehindDone(anchor)) => Some(match self.times.preceding(anchor) {
                Some(previous) => {
                    self.retrying = false;
                    self.restore_remembered(anchor, previous)
                }
                None => StepPhase::LookBehindDone(anchor),
            }),
            Some(phase @ StepPhase::ReverseSeekDone(target)) => match sample() {
                Some((position, rate)) if rate < 0.0 && position == target => {
                    Some(StepPhase::ReverseStep(target))
                }
                // Some demuxers preroll the preceding sample for a reverse
                // segment. Python's stepper accepts that sample directly and
                // restores the normal segment instead of waiting for an exact
                // target timestamp that may never arrive. A clipped sample
                // can also have a timestamp just before the requested target
                // while still spanning it; step back in that case so the
                // visible frame actually moves backward.
                Some((position, rate)) if rate < 0.0 && position < target => match interval_end() {
                    Some(end) if target < end => {
                        if let Some(leading) = &self.leading {
                            leading.shown(position);
                        }
                        Some(StepPhase::ReverseStep(target))
                    }
                    _ => Some(self.finish_reverse_step(target, position)),
                },
                _ => Some(phase),
            },
            Some(phase @ StepPhase::RestoreDone(position)) => match sample() {
                Some((sample_position, rate)) if rate > 0.0 && sample_position == position => {
                    self.restore_fallback = None;
                    self.direct = None;
                    self.retrying = false;
                    self.completed.push_back(sample_position);
                    None
                }
                _ => Some(phase),
            },
            Some(StepPhase::ForwardStepReady(frame, eos)) => {
                let before = frame.position;
                match sample() {
                    Some((position, rate))
                        if position > before
                            || (position == before
                                && !eos
                                && rate > 0.0
                                && frame.end_advanced(interval_end)) =>
                    {
                        self.completed.push_back(position);
                        self.forward_step_retried = false;
                        None
                    }
                    Some((position, _))
                        if position == before && !eos && !self.forward_step_retried =>
                    {
                        // Some sinks report a non-EOS step with the same clipped
                        // PTS before the next decoded buffer is available.
                        self.forward_step_retried = true;
                        Some(StepPhase::ForwardStep)
                    }
                    _ => {
                        self.forward_step_retried = false;
                        // A failed forward step has no reverse segment to
                        // clear. Only return to the anchor where possible.
                        seekable().then_some(StepPhase::Restore(before))
                    }
                }
            }
            Some(StepPhase::ReverseStepReady(target)) => match sample() {
                Some((position, rate)) if rate < 0.0 && position < target => {
                    Some(self.finish_reverse_step(target, position))
                }
                sample => Some(StepPhase::Restore(
                    sample.map_or(target, |(position, _)| position),
                )),
            },
            pending => pending,
        };
    }

    // Go to a remembered picture, or past it if more backward steps wait.
    fn restore_remembered(
        &mut self,
        position: gst::ClockTime,
        mut previous: gst::ClockTime,
    ) -> StepPhase {
        let mut anchor = position;
        // Report each step of a burst, but only show the last.
        while self.requests.front() == Some(&(false, None))
            && let Some(earlier) = self.times.before(previous)
        {
            self.requests.pop_front();
            self.completed.push_back(previous);
            anchor = previous;
            previous = earlier;
        }
        self.restore_fallback = Some(position);
        self.direct = Some(anchor);
        StepPhase::Restore(previous)
    }

    fn finish_reverse_step(
        &mut self,
        mut target: gst::ClockTime,
        position: gst::ClockTime,
    ) -> StepPhase {
        // The native step may have crossed one or more discarded pictures.
        // Consume queued requests up to the actual native position before
        // asking the sink to step again.
        while let Some(leading) = self.leading.as_mut()
            && let Some(skipped) = leading.skipped(position, target)
        {
            if self.requests.front().is_none_or(|(forward, _)| *forward) {
                self.restore_fallback = Some(position);
                return StepPhase::Restore(skipped);
            }
            self.completed.push_back(skipped);
            self.requests.pop_front();
            target = skipped;
        }
        // Report each position in a queued burst, but paint only the final
        // forward restore. The intermediate samples are timing data only.
        if !position.is_zero() && self.requests.front().is_some_and(|(forward, _)| !forward) {
            self.completed.push_back(position);
            StepPhase::ReverseRunReady(position)
        } else {
            StepPhase::Restore(position)
        }
    }

    // Drain internal transitions until a single effect is ready or a
    // native confirmation is required. Re-read the frame at each decision.
    pub(super) fn next_action(
        &mut self,
        current: impl Fn() -> Option<FrameTiming>,
        rate: impl Fn() -> f64,
    ) -> Option<StepAction> {
        loop {
            if let Some(position) = self.completed.pop_front() {
                self.stable_position = Some(position);
                self.hold_position = true;
                return Some(StepAction::Done(position));
            }
            if let Some(phase) = self.phase {
                match phase {
                    StepPhase::ForwardAnchor(target) => {
                        let seqnum = gst::Seqnum::next();
                        self.phase = Some(StepPhase::ForwardAnchorInFlight(target));
                        return Some(StepAction::Event(seek_event(rate(), target, None, seqnum)));
                    }
                    StepPhase::ForwardStep => {
                        let Some(before) = current() else {
                            self.cancel_steps_keep_resume();
                            return Some(StepAction::Unavailable { restore: None });
                        };
                        let seqnum = gst::Seqnum::next();
                        self.phase = Some(StepPhase::ForwardStepInFlight(before, seqnum));
                        return Some(StepAction::Event(step_event(seqnum)));
                    }
                    // Only a GAP or a mismatched sample survives preroll_ready
                    // after ASYNC_DONE and a settled pause. A native TS seek
                    // can land on a later keyframe even for a forward anchor.
                    // Recover via the managed seek deadline instead of waiting
                    // for a second preroll that may never come.
                    StepPhase::ForwardAnchorDone(t)
                    | StepPhase::LookBehindDone(t)
                    | StepPhase::ReverseSeekDone(t)
                    | StepPhase::RestoreDone(t) => {
                        let restore = match phase {
                            StepPhase::ForwardAnchorDone(_) if current().is_none() => None,
                            _ => Some(self.restore_fallback.unwrap_or(t)),
                        };
                        self.cancel_steps_keep_resume();
                        return Some(StepAction::Unavailable { restore });
                    }
                    StepPhase::ForwardAnchorInFlight(..)
                    | StepPhase::ForwardStepInFlight(..)
                    | StepPhase::ForwardStepDone(..)
                    | StepPhase::ForwardStepReady(..) => {
                        return None;
                    }
                    StepPhase::LookBehind(anchor) => {
                        let seqnum = gst::Seqnum::next();
                        self.phase = Some(StepPhase::LookBehindInFlight(anchor));
                        return Some(StepAction::Event(seek_event(
                            rate(),
                            just_before(anchor),
                            None,
                            seqnum,
                        )));
                    }
                    StepPhase::ReverseSeek(target) => {
                        let stop = target.nseconds().saturating_add(1);
                        let seqnum = gst::Seqnum::next();
                        self.phase = Some(StepPhase::ReverseSeekInFlight(target));
                        return Some(StepAction::Event(seek_event(
                            -1.0,
                            gst::ClockTime::ZERO,
                            Some(gst::ClockTime::from_nseconds(stop)),
                            seqnum,
                        )));
                    }
                    StepPhase::ReverseStep(target) => {
                        let seqnum = gst::Seqnum::next();
                        self.phase = Some(StepPhase::ReverseStepInFlight(target, seqnum));
                        return Some(StepAction::Event(step_event(seqnum)));
                    }
                    StepPhase::ReverseRunReady(position) => {
                        self.phase = Some(
                            if self.requests.front().is_some_and(|(forward, _)| !forward) {
                                self.requests.pop_front();
                                StepPhase::ReverseStep(position)
                            } else {
                                StepPhase::Restore(position)
                            },
                        );
                        continue;
                    }
                    StepPhase::Restore(position) => {
                        if let Some(leading) = self.leading.as_mut() {
                            leading.stop();
                        }
                        let seqnum = gst::Seqnum::next();
                        self.phase = Some(StepPhase::RestoreInFlight(position));
                        return Some(StepAction::Event(seek_event(
                            rate(),
                            position,
                            None,
                            seqnum,
                        )));
                    }
                    StepPhase::LookBehindInFlight(..)
                    | StepPhase::ReverseSeekInFlight(..)
                    | StepPhase::ReverseStepInFlight(..)
                    | StepPhase::ReverseStepDone(_)
                    | StepPhase::ReverseStepReady(_)
                    | StepPhase::RestoreInFlight(..)
                    | StepPhase::ManagedRestore => return None,
                }
            }
            if let Some((forward, before_pause)) = self.requests.pop_front() {
                self.forward_step_retried = false;
                let Some(prerolled) = current().map(|frame| frame.position) else {
                    // The player has already waited for a settled pause.
                    // A GAP cannot supply a frame for any key in this batch.
                    self.cancel_steps_keep_resume();
                    return Some(StepAction::Unavailable { restore: None });
                };
                let position = before_pause.unwrap_or(prerolled);
                if forward {
                    self.leading = None;
                    self.phase = Some(if position != prerolled {
                        StepPhase::ForwardAnchor(position)
                    } else {
                        StepPhase::ForwardStep
                    });
                    continue;
                }
                if position.is_zero() {
                    self.completed.push_back(position);
                    continue;
                }
                self.phase = Some(match self.times.before(position) {
                    Some(previous) => self.restore_remembered(position, previous),
                    // Reverse playback can stall for good when keyframes are
                    // far apart: the decoder waits for an earlier group while
                    // audio fills the queues. Only use it as a last resort.
                    // A seek into the middle of a picture must leave all of it.
                    None => StepPhase::LookBehind(
                        self.times
                            .current(position)
                            .filter(|start| !start.is_zero())
                            .unwrap_or(position),
                    ),
                });
                continue;
            }
            if self.resume_pending {
                self.resume_pending = false;
                self.hold_position = false;
                return Some(StepAction::Resume);
            }
            return None;
        }
    }
}

/// The last moment of the preceding picture. Getting there decodes all the
/// pictures shown earlier, whether or not that one is long enough to show.
fn just_before(anchor: gst::ClockTime) -> gst::ClockTime {
    anchor.saturating_sub(gst::ClockTime::from_nseconds(1))
}

fn step_event(seqnum: gst::Seqnum) -> gst::Event {
    gst::event::Step::builder(gst::format::Buffers::ONE, 1.0, true, false)
        .seqnum(seqnum)
        .build()
}

pub(super) fn seek_event(
    rate: f64,
    start: gst::ClockTime,
    stop: Option<gst::ClockTime>,
    seqnum: gst::Seqnum,
) -> gst::Event {
    gst::event::Seek::builder(
        rate,
        gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
        gst::SeekType::Set,
        start,
        // Explicitly clear the prior segment stop on ordinary forward seeks.
        // SeekType::None preserves the previous stop, which can leave a
        // reverse-step boundary in place and make the next forward step hit
        // EOS immediately.
        gst::SeekType::Set,
        stop,
    )
    .seqnum(seqnum)
    .build()
}

pub(super) fn step_debug(message: impl FnOnce() -> String) {
    if std::env::var_os("SHOWTIME_STEP_DEBUG").is_some() {
        eprintln!("STEP DEBUG {}", message());
    }
}
