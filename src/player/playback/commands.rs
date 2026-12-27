// SPDX-License-Identifier: GPL-3.0-or-later
//! Commands act on the newest logical input, even while the old input is
//! still installed. Ending playback is a separate decision from native Stop.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::player) enum Command {
    Play,
    PlayAgain,
    Pause,
}

impl Command {
    fn intent(self) -> TransportIntent {
        match self {
            Self::Play | Self::PlayAgain => TransportIntent::Play,
            Self::Pause => TransportIntent::Pause,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Route {
    Ignore,
    Preparing,
    Rebuild,
    Direct,
}

impl Playback {
    pub(in crate::player) fn intent(&self) -> TransportIntent {
        self.load
            .borrow()
            .request()
            .map_or(self.steady_intent.get(), |request| request.intent)
    }

    pub(super) fn route(&self, command: Command, attached: impl FnOnce() -> bool) -> Route {
        if self.closed() {
            return Route::Ignore;
        }
        if self
            .load
            .borrow_mut()
            .set_intent(command.intent(), command == Command::PlayAgain)
        {
            Route::Preparing
        } else if self.media.borrow().is_none() {
            // GstPlay retains the URI after an error. Never restart it
            // behind the error page.
            Route::Ignore
        } else if self.steady_intent.get() == TransportIntent::Stop && attached() {
            Route::Rebuild
        } else {
            Route::Direct
        }
    }

    pub(super) fn preparing(&self) -> bool {
        matches!(
            self.load.borrow().phase(),
            Some(LoadPhase::Preroll | LoadPhase::Seeking(_))
        )
    }
}

impl Driver<'_> {
    pub(in crate::player) fn command(&self, command: Command) {
        let player = self.player;
        let route = self
            .playback
            .route(command, || player.external_subtitle_uri().is_some());
        if route == Route::Ignore {
            return;
        }
        if command == Command::Pause {
            let revision = self.next_command();
            // GstPlay may only answer once the file goes on.
            self.set_stalled(false);
            if player.transport_revision() != revision {
                return;
            }
            player.0.stepper.borrow_mut().cancel_resume();
        }
        match route {
            Route::Ignore => {}
            Route::Preparing => {
                // Stop can retire the watchdog before a URI has answered.
                // Repeated Play must not extend a live deadline.
                self.ensure_transport_watch();
                self.advance();
            }
            Route::Rebuild => self.restart(command.intent()),
            Route::Direct => match command {
                Command::PlayAgain => {
                    player.seek(gst::ClockTime::ZERO);
                    self.command(Command::Play);
                }
                Command::Play => self.resume(),
                Command::Pause => {
                    self.playback.steady_intent.set(TransportIntent::Pause);
                    player.finish_preview(Some(TransportIntent::Pause));
                    player.0.play.pause();
                }
            },
        }
    }

    fn resume(&self) {
        let player = self.player;
        self.playback.steady_intent.set(TransportIntent::Play);
        // Repeated Play must neither restart a step's watchdog nor slip
        // past the recovery seek that now owns its deferred resume.
        if self.playback.startup.pending_open().is_some()
            || player.0.stepper.borrow().resume_pending()
        {
            return;
        }
        let token = self.next_command();
        // The stepper stays borrowed for Play, or for the rate, the seek and
        // Play that end a drag. GstPlay hands each of them to its own thread
        // and answers through a bus, which waits for the main loop. Starting
        // the watch timer does not run it. Nothing in here may read the
        // displayed position, because that needs the stepper.
        let deferred = player.0.stepper.borrow_mut().resume(|| {
            if !player.finish_preview(Some(TransportIntent::Play)) {
                player.0.play.play();
            }
        });
        if deferred {
            self.watch_step_resume(token);
        }
    }

    pub(in crate::player) fn seek(&self, position: gst::ClockTime, scrub: bool) -> bool {
        // Callers derive a position from the duration and chapters. Until
        // the media information arrives those can be the previous video's.
        let described = self
            .playback
            .media
            .borrow()
            .as_ref()
            .is_some_and(|media| media.ready && media.seekable);
        if (described || self.playback.hidden()) && self.retarget(position) {
            return true;
        }
        // GstPlay retains its last position on Stop and queues seeks for
        // the next Play. Only an armed transport can accept a user seek.
        self.playback.transport.ready() && self.request_seek(Seek::Jump { position, scrub })
    }

    pub(in crate::player) fn seek_origin(&self) -> Option<gst::ClockTime> {
        let playback = self.playback;
        let origin = playback
            .load
            .borrow()
            .jump_origin(|| playback.known_duration());
        origin.or_else(|| playback.transport.seek_origin(|| self.position()))
    }

    pub(in crate::player) fn skip_seconds(&self, seconds: i64) {
        let (accepted, duration) = if self.playback.loading() {
            let accepts_jump = self.playback.load.borrow().accepts_jump();
            (accepts_jump, self.playback.known_duration())
        } else {
            (self.playback.transport.ready(), self.player.duration())
        };
        if !accepted {
            return;
        }
        let now = self
            .seek_origin()
            .unwrap_or(gst::ClockTime::ZERO)
            .nseconds() as i128;
        let delta = seconds as i128 * gst::ClockTime::SECOND.nseconds() as i128;
        let max = duration.map(|t| t.nseconds() as i128);
        let value = (now + delta).max(0).min(max.unwrap_or(i128::MAX));
        let target = gst::ClockTime::from_nseconds(value as u64);
        // The saved position is this video's own, so a skip needs no more.
        if !self.retarget(target) {
            self.player.seek(target);
        }
    }

    pub(in crate::player) fn set_rate(&self, rate: f64) {
        if !rate.is_finite() {
            return;
        }
        let player = self.player;
        let rate = if self.playback.transport.ready() && player.media_seekable() == Some(false) {
            1.0
        } else {
            rate.clamp(0.25, 4.0)
        };
        self.playback.desired_rate.set(rate);
        player.emit(PlayerEvent::RateChanged(rate));
        // Unarmed inputs apply this at preroll or the next arm after Stop.
        // Sending it now would seek to the previous video's cached point
        // and cancel the watchdog for a Play waiting on a frame step.
        if self.playback.transport.ready() && player.rate() == rate {
            self.request_seek(Seek::Speed);
        }
    }

    /// An input played again after Stop can arm without a new preroll.
    pub(super) fn sync_rate_on_arm(&self) {
        let player = self.player;
        match player.media_seekable() {
            Some(false) if self.playback.desired_rate.replace(1.0) != 1.0 => {
                player.emit(PlayerEvent::RateChanged(1.0));
            }
            Some(true) if player.rate() != player.0.play.rate() => {
                self.request_seek(Seek::Speed);
            }
            _ => {}
        }
    }

    pub(in crate::player) fn can_step(&self, sample: bool) -> bool {
        if self.player.loading() {
            // Pausing earlier could activate an input without its subtitle.
            self.playback.preparing()
        } else {
            self.playback.transport.ready() && (sample || self.player.frame_step_pending())
        }
    }

    pub(in crate::player) fn step(&self, forward: bool) -> bool {
        let player = self.player;
        let preparing = player.loading();
        let current = (!preparing)
            .then(|| frame_position(&player.0.sink))
            .flatten();
        if !self.can_step(current.is_some()) {
            if preparing {
                self.playback.load.borrow_mut().pause_pending_play();
            } else if self.playback.transport.ready() {
                player.emit(PlayerEvent::FrameStepUnavailable);
            }
            return false;
        }
        if preparing {
            self.playback.load.borrow_mut().pause_pending_play();
        }
        // Another key press must not give a stuck step or seek more time.
        self.playback.advance_revision();
        self.ensure_transport_watch();
        player.finish_preview(Some(TransportIntent::Pause));
        let paused = player.state() != PlayerState::Playing
            && self.playback.steady_intent.get() != TransportIntent::Play;
        let seeking = self.playback.transport.seeking();
        // Never anchor a step to the pre-seek sample.
        let mut stepper = player.0.stepper.borrow_mut();
        let anchor = if paused || stepper.busy() || seeking {
            None
        } else {
            current
        };
        stepper.enqueue(forward, anchor, current);
        drop(stepper);
        if !preparing {
            self.playback.steady_intent.set(TransportIntent::Pause);
            if !paused || seeking {
                player.0.play.pause();
            }
        }
        player.advance_stepper()
    }
}
