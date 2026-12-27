// SPDX-License-Identifier: GPL-3.0-or-later
//! Carry out what the frame stepper asks for. A step ends here, whichever
//! reply came last: its own, a landed seek or a settled pause.

use super::*;

impl Player {
    // A sample can disappear between keypress and pause. Tell the caller
    // about a synchronous rejection before it shows the step indicator.
    pub(in crate::player) fn advance_stepper(&self) -> bool {
        // A step queued during preparation must wait for the initial seek.
        if !self.0.playback.accepts_steps() || !self.0.stepper.borrow().has_work() {
            return true;
        }
        let (_, state, pending) = self.0.pipeline.state(gst::ClockTime::ZERO);
        if state != gst::State::Paused || pending != gst::State::VoidPending {
            self.playback().recheck_step();
            return true;
        }
        // The stepper stays borrowed while its closures read the last sample,
        // the media info and the rate, spend a retry and start the watch timer,
        // and while `watch_reverse_input` puts a probe on a decoder pad. None
        // of these can come back here. The queries only read, a new timer waits
        // for the main loop, and both buses queue what they have to say.
        // GStreamer takes only handlers and probes that are Send, so none of
        // them can hold a player.
        //
        // A sink can replace its last sample between property reads. Compare
        // the clipped timestamp and interval end of the very same buffer.
        let sample = std::cell::LazyCell::new(|| frame_snapshot(&self.0.sink));
        self.0.stepper.borrow_mut().preroll_ready(
            || sample.map(|(frame, rate)| (frame.position, rate)),
            || sample.and_then(|(frame, _)| frame.end),
            || self.accepts_managed_requests(),
        );
        self.0.stepper.borrow_mut().retry_missed_seek(|target| {
            let retry = self.0.playback.local() && self.0.seek_recovery.retry(target);
            if retry {
                // The pipeline has just replied. Time each attempt by itself.
                self.playback().watch_transport();
            }
            retry
        });
        let mut accepted = true;
        loop {
            let Some(request) = self.0.stepper.borrow_mut().next_action(
                || frame_snapshot(&self.0.sink).map(|(frame, _)| frame),
                || self.0.play.rate(),
            ) else {
                break;
            };
            match request {
                StepAction::Event(event) => {
                    let seek = event.type_() == gst::EventType::Seek;
                    step_debug(|| {
                        format!(
                            "send {:?} seq={:?} seek={seek} sample={:?} phase={:?}",
                            event.type_(),
                            event.seqnum(),
                            frame_position(&self.0.sink),
                            self.0.stepper.borrow().phase()
                        )
                    });
                    if let Some(target) = self.0.stepper.borrow().forward_seek() {
                        self.0.step_target.set(event.seqnum(), target);
                    }
                    if let Some(position) = self.0.stepper.borrow().new_forward_seek() {
                        self.0.seek_recovery.begin(position);
                    }
                    let taken = if seek {
                        self.0
                            .stepper
                            .borrow_mut()
                            .watch_reverse_input(&self.0.pipeline, event.seqnum());
                        self.send_step_seek(event)
                    } else {
                        self.0.sink.send_event(event)
                    };
                    if taken {
                        // Time each part of a step by itself.
                        self.playback().watch_transport();
                        break;
                    }
                    if !self.replace_rejected_step() {
                        break;
                    }
                }
                StepAction::Unavailable { restore } => {
                    accepted = false;
                    if let Some(target) = restore {
                        self.restore_after_step(target);
                    }
                    let revision = self.transport_revision();
                    self.schedule_subtitle_choice();
                    self.emit(PlayerEvent::FrameStepUnavailable);
                    // A callback may have put a new seek ahead of deferred Play.
                    if restore.is_some() || self.transport_revision() != revision {
                        break;
                    }
                }
                StepAction::Done(position) => {
                    self.0.playback.confirm_step(position);
                    self.emit(PlayerEvent::FrameStepped(position));
                    self.apply_default_audio();
                    self.schedule_subtitle_choice();
                }
                StepAction::Resume => {
                    self.0.play.play();
                    break;
                }
            }
        }
        accepted
    }

    /// Assumes that a seek without an answer yet has been accepted.
    fn send_step_seek(&self, event: gst::Event) -> bool {
        let seqnum = self.0.step_replies.sent(&event);
        let weak = Rc::downgrade(&self.0);
        self.0
            .native_seeks
            .send(&self.0.pipeline, event, move |accepted| {
                let Some(player) = weak.upgrade().map(Player) else {
                    return;
                };
                player.step_seek_answered(seqnum, accepted);
            })
            .unwrap_or(true)
    }

    fn step_seek_answered(&self, seqnum: gst::Seqnum, accepted: bool) {
        let replies = &self.0.step_replies;
        if self.0.playback.closed() || !replies.accepts(seqnum, &self.0.stepper.borrow()) {
            return;
        }
        if accepted {
            self.playback().watch_transport();
        } else if self.replace_rejected_step() {
            self.advance_stepper();
        }
    }

    /// Returns false if an ordinary seek now takes over.
    fn replace_rejected_step(&self) -> bool {
        // tsdemux rejects negative rates. When the stream advertises a
        // cadence, seek forward to the preceding frame instead, keeping
        // queued keys and deferred Play.
        if matches!(
            self.0.stepper.borrow().phase(),
            Some(StepPhase::ReverseSeekInFlight(_))
        ) && let Some(video) = self.0.play.current_video_track()
            && self
                .0
                .stepper
                .borrow_mut()
                .seek_previous_frame(video.framerate())
        {
            return true;
        }
        let restore = self.0.stepper.borrow_mut().event_rejected();
        if let Some(position) = restore {
            self.restore_after_step(position);
            return false;
        }
        true
    }
}
