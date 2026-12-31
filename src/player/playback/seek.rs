// SPDX-License-Identifier: GPL-3.0-or-later
//! GstPlay changes speed by seeking to its cached position. Keep the reason
//! for seeking until submission, then track only the required reply.

use super::*;
use gst::ClockTime;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Seek {
    Initial { position: ClockTime, rate: f64 },
    Jump { position: ClockTime, scrub: bool },
    Speed,
    Rewind,
}

impl Seek {
    /// GstPlay can answer a rate change after it has received a second one.
    /// Wait for that reply before sending another speed alone. An explicit
    /// destination supersedes either immediately and always goes last.
    pub(super) fn pending(self, transport: &TransportPosition) -> Option<PendingSeek> {
        match self {
            Self::Initial { position, .. } | Self::Jump { position, .. } => {
                Some(PendingSeek::Position(position))
            }
            Self::Rewind => Some(PendingSeek::Position(ClockTime::ZERO)),
            Self::Speed if transport.changing_rate() => None,
            Self::Speed => Some(transport.rate_request()),
        }
    }
}

impl Driver<'_> {
    /// A known non-seekable input ignores the seek without sending SeekDone.
    /// Leave the stepper, the resume watchdog and the checkpoint alone then.
    pub(super) fn request_seek(&self, seek: Seek) -> bool {
        let player = self.player;
        if !player.accepts_managed_requests() {
            return false;
        }
        let transport = &self.playback.transport;
        if matches!(seek, Seek::Jump { .. } | Seek::Speed) {
            self.prepare_user_seek();
        }
        let Some(pending) = seek.pending(transport) else {
            return true;
        };
        if transport.changing_rate() {
            self.apply_rate(self.playback.rate());
        }
        self.watch_transport();
        transport.begin_seek(pending);
        match seek {
            Seek::Initial { position, rate } => {
                self.apply_rate(rate);
                self.submit_position(position);
                self.playback.load.borrow_mut().begin_initial_seek(position);
            }
            Seek::Jump { position, scrub } => {
                if scrub && self.playback.steady_intent.get() == TransportIntent::Play {
                    self.playback.startup.cancel();
                    // Play deferred behind a step now waits for the drag too.
                    player.0.stepper.borrow_mut().cancel_resume();
                    player.0.play.pause();
                }
                if !player.finish_preview(scrub.then_some(TransportIntent::Pause)) {
                    self.submit_position(position);
                }
            }
            Seek::Speed if player.finish_preview(None) => {}
            Seek::Speed => match pending {
                PendingSeek::Position(target) => {
                    player.0.play.set_rate(self.playback.rate());
                    self.submit_position(target);
                }
                PendingSeek::RateChange => self.submit_rate(),
            },
            Seek::Rewind => self.submit_position(ClockTime::ZERO),
        }
        true
    }

    fn prepare_user_seek(&self) {
        // Capture the stable frame before a flush discards it. A Stop,
        // Quit or file change now can still save the confirmed position.
        let player = self.player;
        let confirmed = player.history_position();
        self.playback.transport.checkpoint(confirmed);
        self.next_command();
        player.0.stepper.borrow_mut().cancel_steps_keep_resume();
    }

    pub(in crate::player) fn begin_drag(&self, target: ClockTime) {
        self.prepare_user_seek();
        let pending = PendingSeek::Position(target);
        self.playback.transport.begin_seek(pending);
    }

    pub(in crate::player) fn land_drag(&self, resume: bool) {
        let Some(target) = self.playback.transport.destination() else {
            return;
        };
        self.apply_rate(self.playback.rate());
        self.submit_position(target);
        if resume && self.player.can_resume_scrub() {
            self.player.0.play.play();
        }
    }

    fn apply_rate(&self, rate: f64) {
        let play = &self.player.0.play;
        if play.rate() != rate {
            play.set_rate(rate);
        }
    }

    /// The implicit seek can miss its keyframe like any other seek.
    pub(super) fn submit_rate(&self) {
        let inner = &self.player.0;
        inner.seek_recovery.begin_at_next_seek();
        self.playback
            .transport
            .submit(|| inner.play.set_rate(self.playback.rate()));
    }

    pub(in crate::player) fn submit_position(&self, target: ClockTime) {
        // A drag can be held indefinitely between preview and commit.
        self.watch_transport();
        self.player.0.seek_recovery.begin(target);
        self.resubmit_position(target);
    }

    /// Reasserting a pending command must not grant a new recovery attempt.
    pub(super) fn resubmit_position(&self, target: ClockTime) {
        self.playback
            .transport
            .submit(|| self.player.0.play.seek(target));
    }

    pub(super) fn retry_missing_picture(&self, destination: Option<ClockTime>) -> bool {
        let player = self.player;
        let transport = &self.playback.transport;
        let recovery = &player.0.seek_recovery;
        // A coarse or missing index can preroll on a gap or skip to the
        // next picture. Keep the command pending for a few bounded retries.
        if let Some(target) = recovery.missing()
            && (transport.destination() == Some(target) || transport.changing_rate())
            && player.accepts_managed_requests()
            && self.playback.local()
            && !player.frame_contains(target)
            && recovery.retry(target)
        {
            // The pipeline just replied. Time each attempt by itself.
            self.watch_transport();
            self.resubmit_position(target);
            return true;
        }
        if recovery.unsupported()
            && destination.is_some_and(|target| !player.frame_contains(target))
        {
            step_debug(|| "seek missed its picture, no retry in this container".into());
        }
        recovery.cancel();
        false
    }
}
