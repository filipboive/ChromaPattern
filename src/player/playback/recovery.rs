// SPDX-License-Identifier: GPL-3.0-or-later
//! Supervise the outstanding command. The watchdog owns time limits, while
//! the lifecycle decides what is safe to restart and what must be abandoned.

use super::*;

impl Player {
    pub(in crate::player) fn restore_after_step(&self, position: gst::ClockTime) {
        let driver = self.playback();
        if !driver.seek(position, false) {
            return driver.fail_step_restore();
        }
        self.0.stepper.borrow_mut().await_restore();
        if self.0.stepper.borrow().resume_pending() {
            driver.watch_step_resume(self.transport_revision());
        }
    }
}

impl Driver<'_> {
    pub(super) fn watch_step_resume(&self, token: u64) {
        let phase = self.player.0.stepper.borrow().phase();
        let interval = if phase == Some(StepPhase::ManagedRestore) {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(900)
        };
        let weak = Rc::downgrade(&self.player.0);
        glib::timeout_add_local_once(interval, move || {
            let Some(inner) = weak.upgrade() else { return };
            let player = Player(inner);
            if player.transport_revision() != token {
                return;
            }
            match player.step_recovery() {
                Some(StepRecovery::Restore(position)) => player.restore_after_step(position),
                Some(StepRecovery::ResumeForward) => {
                    player.0.stepper.borrow_mut().reset();
                    player.0.play.play();
                }
                Some(StepRecovery::CheckRestore) => {
                    // If only the message was lost, reassert the destination
                    // once. An unsettled segment uses the shared deadline.
                    if player.0.pipeline.state(gst::ClockTime::ZERO).2 == gst::State::VoidPending
                        && let Some(target) = player.0.playback.transport.destination()
                        && player.accepts_managed_requests()
                    {
                        player.playback().resubmit_position(target);
                    }
                }
                None => {}
            }
        });
    }

    fn fail_step_restore(&self) {
        // Stop tears down any reverse segment so even another Play cannot
        // run backwards if the forward seek was rejected or never confirmed.
        self.stop();
        self.player.emit(PlayerEvent::Warning(
            "Could not restore forward playback after frame stepping".to_owned(),
        ));
    }

    // Called on new commands and on leaving the subtitle discovery hold.
    pub(in crate::player) fn watch_transport(&self) {
        self.playback.watch.restart();
        self.ensure_transport_watch();
    }

    pub(super) fn ensure_transport_watch(&self) {
        if self.playback.closed() {
            return;
        }
        let weak = Rc::downgrade(&self.player.0);
        self.playback.watch.schedule(move || {
            let Some(inner) = weak.upgrade() else {
                return ControlFlow::Break;
            };
            let player = Player(inner);
            let driver = player.playback();
            let activity = driver.activity();
            let verdict = driver
                .playback
                .watch
                .check(&activity, Instant::now(), || player.native_state());
            driver.carry_out(verdict)
        });
    }

    /// Runs during playback only. A stalled read has no limit and no remedy,
    /// so this shows it and leaves the rest to the disk.
    pub(super) fn watch_standstill(&self) {
        let weak = Rc::downgrade(&self.player.0);
        self.player.0.standstill.schedule(move || {
            let Some(inner) = weak.upgrade() else {
                return ControlFlow::Break;
            };
            let player = Player(inner);
            if player.0.playback.closed() || player.state() != PlayerState::Playing {
                player.0.standstill.finished();
                return ControlFlow::Break;
            }
            let steady = player
                .playback()
                .activity()
                .steady(|| player.native_state());
            let starved = || standstill::file_starved(&player.0.pipeline);
            if player
                .0
                .standstill
                .stands_still(steady, Instant::now(), starved)
            {
                player.playback().set_stalled(true);
            }
            ControlFlow::Continue
        });
    }

    pub(super) fn set_stalled(&self, stalled: bool) {
        if self.player.0.standstill.report(stalled) {
            if stalled {
                trace::log(Trouble::Starved, &self.moment());
            }
            self.player.emit(PlayerEvent::Stalled(stalled));
        }
    }

    /// For the log. The pipeline may be stuck, so this asks it nothing that the
    /// recovery does not ask as well.
    pub(super) fn moment(&self) -> Moment {
        let activity = self.activity();
        Moment {
            load: activity.load.map(|(_, phase)| phase),
            intent: activity.load.map_or(activity.intent, |(intent, _)| intent),
            state: activity.state,
            native: self.player.native_state(),
            position: self.player.history_position(),
            destination: self.playback.transport.destination(),
        }
    }

    fn activity(&self) -> Activity {
        let load = self.playback.load.borrow();
        let stepper = self.player.0.stepper.borrow();
        Activity {
            closed: self.playback.closed(),
            load: load
                .request()
                .map(|request| request.intent)
                .zip(load.phase()),
            intent: self.playback.steady_intent.get(),
            state: self.player.state(),
            has_media: self.playback.media.borrow().is_some(),
            dragging: self.player.0.drag.active(),
            drag_settled: self.player.0.drag.held(),
            seeking: self.playback.transport.seeking(),
            stepping: stepper.has_work(),
            step_phase: stepper.phase(),
            autoplay_held: self.playback.startup.pending_open().is_some(),
        }
    }

    fn carry_out(&self, verdict: Verdict) -> ControlFlow {
        match verdict {
            Verdict::Wait => return ControlFlow::Continue,
            Verdict::WidenQueue => {
                if self.playback.watch.widen_queue(&self.player.0.pipeline) {
                    trace::log(Trouble::QueueWidened, &self.moment());
                }
                return ControlFlow::Continue;
            }
            Verdict::Idle => {}
            Verdict::AssumeStopped => self.assume_stopped(),
            Verdict::Reload(wait) => {
                trace::log(Trouble::Reloading(wait), &self.moment());
                if !self.recover() {
                    self.give_up(wait);
                }
            }
            Verdict::GiveUp(wait) => self.give_up(wait),
        }
        ControlFlow::Break
    }

    fn give_up(&self, wait: Waiting) {
        trace::log(Trouble::GivingUp(wait), &self.moment());
        // A second Stop through LoadState::stop would itself request a
        // replacement URI during preroll. Terminate this attempt instead.
        if !self.end(Ending::TimedOut) {
            return;
        }
        self.player.emit(PlayerEvent::Error {
            message: unanswered_message(wait).into(),
            technical_details: format!("Timed out waiting for {wait:?} from GStreamer."),
        });
    }

    /// There is nothing further to ask of GstPlay. Show what the user asked
    /// for and keep the media, so that Play gets its own supervised attempt.
    fn assume_stopped(&self) {
        trace::log(Trouble::StopUnanswered, &self.moment());
        self.playback.watch.reset();
        self.playback.pending_missing.borrow_mut().clear();
        self.playback.state.set(PlayerState::Stopped);
        self.player.emit(PlayerEvent::State(PlayerState::Stopped));
    }

    // Excess cues can block the text queue after the audio and video
    // sinks have finished. Only consider a fully reached local timeline.
    // A missing position, a changing duration or a new command disarms it.
    pub(super) fn watch_sidecar_end(&self, position: Option<gst::ClockTime>) {
        let revision = self.player.transport_revision();
        if self.playback.watch.sidecar_end.get() == Some(revision)
            || self.player.external_subtitle_uri().is_none()
            || !self.player.can_apply_deferred_subtitle()
            || self.playback.steady_intent.get() != TransportIntent::Play
            || self.player.state() != PlayerState::Playing
        {
            return;
        }
        let Some(media) = self.player.media_snapshot() else {
            return;
        };
        let Some(end) = media.duration else { return };
        if !media.seekable || !is_local_file(&media.uri) || !watchdog::reached_end(position, end) {
            return;
        }
        self.playback.watch.sidecar_end.set(Some(revision));
        let weak = Rc::downgrade(&self.player.0);
        glib::timeout_add_local_once(Duration::from_secs(2), move || {
            let Some(inner) = weak.upgrade() else { return };
            if inner.playback.watch.sidecar_end.get() != Some(revision) {
                return;
            }
            inner.playback.watch.sidecar_end.take();
            let player = Player(inner);
            if player.transport_revision() != revision
                || player.0.playback.closed()
                || !player.can_apply_deferred_subtitle()
                || player.0.playback.steady_intent.get() != TransportIntent::Play
                || player.state() != PlayerState::Playing
                || player.0.playback.watch.is_buffering()
                || player.duration() != Some(end)
                || player.current_history_position() != position
            {
                return;
            }
            let driver = player.playback();
            if let Some(request) = driver.recovery_request() {
                driver.finish_stream(position, Some(request));
            }
        });
    }

    // Sometimes ASYNC_DONE has already been delivered while the pipeline
    // still reports Paused -> Paused. Poll briefly, then leave a genuine
    // stall to the transport deadline.
    pub(in crate::player) fn recheck_step(&self) {
        let revision = self.player.transport_revision();
        if !self.playback.watch.begin_step_recheck(revision) {
            return;
        }
        let weak = Rc::downgrade(&self.player.0);
        let mut remaining = 25;
        glib::timeout_add_local(Duration::from_millis(20), move || {
            let Some(inner) = weak.upgrade() else {
                return ControlFlow::Break;
            };
            let player = Player(inner);
            if player.transport_revision() != revision || !player.0.stepper.borrow().has_work() {
                player.0.playback.watch.finish_step_recheck(revision);
                return ControlFlow::Break;
            }
            remaining -= 1;
            let (_, state, pending) = player.0.pipeline.state(gst::ClockTime::ZERO);
            if state == gst::State::Paused && pending == gst::State::VoidPending {
                player.0.playback.watch.finish_step_recheck(revision);
                player.advance_stepper();
                return ControlFlow::Break;
            }
            if remaining == 0 {
                player.0.playback.watch.finish_step_recheck(revision);
                return ControlFlow::Break;
            }
            ControlFlow::Continue
        });
    }
}

/// GstPlay handles one command after another on a thread of its own. A slow
/// disk lets go of it in the end. If it hangs for good, only a new window helps.
fn unanswered_message(wait: Waiting) -> &'static str {
    match wait {
        Waiting::Uri => {
            "The player stopped responding. Try again, or close this window and open the video again."
        }
        _ => "Playback stopped because the player did not respond.",
    }
}
