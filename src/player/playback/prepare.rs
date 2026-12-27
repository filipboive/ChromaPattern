// SPDX-License-Identifier: GPL-3.0-or-later
//! Reconcile the requested starting point and speed with the input that
//! actually prerolled. A native landing is provisional until both agree.

use super::*;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Landing {
    Discard,
    Steady,
    RetryInput,
    Complete { reveal: bool, unmatched: bool },
}

impl Playback {
    pub(super) fn initial_seek(
        &self,
        duration: Option<gst::ClockTime>,
        native_rate: f64,
        seekable: Option<bool>,
        refresh_preroll: bool,
    ) -> Option<Seek> {
        if !managed_request_allowed(seekable) {
            return None;
        }
        let load = self.load.borrow();
        let position = load.initial_target(|| duration);
        let rate = self.desired_rate.get();
        let needed = match load.phase()? {
            // Even at zero, a switch has to land before we reveal it. A
            // late text branch has until this landing to confirm selection.
            LoadPhase::Preroll => {
                !position.is_zero()
                    || load.hides_input()
                    || (seekable == Some(true) && (rate != native_rate || refresh_preroll))
            }
            // Play Again, another jump or a speed change won the race.
            LoadPhase::Seeking(sent) => position != sent || rate != native_rate,
            _ => false,
        };
        needed.then_some(Seek::Initial { position, rate })
    }

    /// Decide this only after the latest destination has landed and the
    /// decoder no longer needs another attempt at the picture.
    pub(super) fn landing(&self, missing: bool) -> Landing {
        let mut load = self.load.borrow_mut();
        match load.phase() {
            Some(LoadPhase::Seeking(_)) if missing && load.retry_sidecar() => {
                self.supersede();
                Landing::RetryInput
            }
            Some(LoadPhase::Seeking(_)) => Landing::Complete {
                reveal: load.hides_input(),
                unmatched: missing,
            },
            None if self.steady_intent.get() != TransportIntent::Stop => Landing::Steady,
            _ => Landing::Discard,
        }
    }

    /// A switch owns the last good point until the new input can supply
    /// one. A confirmed landing can still lack a sample at a gap.
    pub(super) fn confirm_landing(&self, sample: Option<gst::ClockTime>) {
        let confirmed = sample.or_else(|| self.load.borrow().subtitle_switch()?.confirmed);
        self.transport.observe(confirmed);
    }

    pub(super) fn complete(&self) -> Option<LoadRequest> {
        let load = self.load.borrow_mut().complete()?;
        self.transport.arm();
        if load.navigated {
            self.transport.note_activity();
        }
        self.steady_intent.set(load.intent);
        if load.subtitle_switch.is_some() && load.intent == TransportIntent::Pause {
            self.state.set(PlayerState::Paused);
        }
        Some(load)
    }
}

impl Player {
    pub(in crate::player) fn complete_load(&self) {
        self.0.subtitles.finish_sidecar_preroll();
        if let Some(load) = self.0.playback.complete() {
            self.playback().present(&load);
        }
    }

    pub(in crate::player) fn on_seek_done(&self, position: Option<gst::ClockTime>) {
        let destination = self.0.playback.transport.destination();
        if let Some(act) = self.0.drag.seek_done(position, destination, self) {
            return self.carry_out_drag(act);
        }
        self.playback().finish_seek(position, destination);
    }
}

impl Driver<'_> {
    /// Navigation during a saved-position seek can replace it immediately.
    /// A switch keeps holding the old picture and reconciles at landing.
    pub(super) fn retarget(&self, position: gst::ClockTime) -> bool {
        let send = {
            let mut load = self.playback.load.borrow_mut();
            if !load.retarget(position) {
                return false;
            }
            matches!(load.phase(), Some(LoadPhase::Seeking(_))) && !load.hides_input()
        };
        let player = self.player;
        self.next_command();
        player.0.stepper.borrow_mut().reset();
        if send {
            self.request_seek(Seek::Initial {
                position: self.initial_target(),
                rate: player.rate(),
            });
        }
        true
    }

    fn target_duration(&self) -> Option<gst::ClockTime> {
        // No position to check means no need to query a preparing input.
        self.playback.load.borrow().request()?.resume_at?;
        self.duration()
    }

    pub(super) fn initial_target(&self) -> gst::ClockTime {
        let duration = self.target_duration();
        self.playback.load.borrow().initial_target(|| duration)
    }

    fn reconcile(&self, seekable: Option<bool>, switched_audio: bool) -> bool {
        if !managed_request_allowed(seekable) {
            return false;
        }
        let player = self.player;
        let seek = self.playback.initial_seek(
            self.target_duration(),
            player.0.play.rate(),
            seekable,
            switched_audio || player.0.subtitles.sidecar_missing(),
        );
        seek.is_some_and(|seek| self.request_seek(seek))
    }

    pub(super) fn prerolled(&self) {
        let player = self.player;
        let current = self.playback.continuation();
        // A switch leaves samples of the previous track in the output
        // queue. The initial seek flushes them even when starting at zero.
        let switched_audio = player.restore_audio_track() == Some(AudioSelection::Switched);
        if let Some(selected) = self.playback.restoring() {
            player.restore_subtitle_selection(selected);
        }
        if !current() || self.playback.phase() != Some(LoadPhase::Preroll) {
            return;
        }
        // A non-fatal plugin notice requires a subsequent user Play.
        if !self.playback.pending_missing.borrow().is_empty() {
            player.0.subtitles.finish_sidecar_preroll();
            self.playback.load.borrow_mut().pause_for_missing_plugins();
        }
        let seekable = player.media_seekable();
        let reset_rate = seekable == Some(false) && self.playback.desired_rate.replace(1.0) != 1.0;
        if !self.reconcile(seekable, switched_audio) {
            player.complete_load();
        }
        if reset_rate && current() {
            player.emit(PlayerEvent::RateChanged(1.0));
        }
    }

    fn present(&self, load: &LoadRequest) {
        let player = self.player;
        if load.subtitle_switch.is_some() && load.intent == TransportIntent::Play {
            player.0.subtitles.expect_hidden_pause();
        }
        if load.intent == TransportIntent::Pause {
            self.playback.watch.reset();
        }
        // A gap may have no picture at SeekDone. The next picture to arrive
        // ends that wait without ever revealing the start of the file.
        let current = self.playback.continuation();
        if player.has_picture() {
            player.restore_picture();
        }
        if !current() {
            return;
        }
        self.playback.startup.wait_for_frame(
            self.playback.attempt(),
            || player.0.picture.upgrade().filter(|_| player.has_picture()),
            self.play_after_paint(),
        );
        if current() && self.playback.steady_intent.get() == TransportIntent::Play {
            self.command(Command::Play);
        }
    }

    pub(in crate::player) fn defer_autoplay(&self, id: u64, reveal: Duration) {
        let current = self
            .playback
            .load
            .borrow()
            .request()
            .is_some_and(|load| load.id == id);
        if current {
            self.playback.startup.wait_for_window(
                id,
                self.player.0.picture.upgrade(),
                reveal,
                self.play_after_paint(),
            );
        }
    }

    fn play_after_paint(&self) -> impl Fn(u64, Paint) + 'static {
        let weak = Rc::downgrade(&self.player.0);
        move |open_id, paint| {
            let Some(inner) = weak.upgrade() else { return };
            if inner.playback.startup.should_play_after(
                open_id,
                paint,
                inner.playback.attempt(),
                inner.playback.steady_intent.get(),
                inner.playback.transport.ready(),
            ) {
                Player(inner).play();
            }
        }
    }

    fn finish_seek(&self, position: Option<gst::ClockTime>, destination: Option<gst::ClockTime>) {
        let player = self.player;
        let transport = &self.playback.transport;
        if transport.changing_rate()
            && player.0.play.rate() != player.rate()
            && player.accepts_managed_requests()
        {
            self.submit_rate();
            return;
        }
        // Honor the new plan before considering recovery of the old one.
        if matches!(player.load_phase(), Some(LoadPhase::Seeking(_)))
            && self.reconcile(player.media_seekable(), false)
        {
            return;
        }
        if self.retry_missing_picture(destination) {
            return;
        }
        let pending = transport.clear_seek();
        let landing = self.playback.landing(player.0.subtitles.sidecar_missing());
        match landing {
            Landing::Discard => return,
            Landing::RetryInput => {
                player.0.subtitles.finish_sidecar_preroll();
                self.advance();
                return;
            }
            Landing::Complete { .. } => {}
            Landing::Steady => {
                if matches!(pending, Some(PendingSeek::Position(_))) && position.is_some() {
                    transport.note_activity();
                }
            }
        }
        // Paused and MediaInfo can synchronously save progress or issue
        // another seek. Never sample that new flush as this landing.
        if pending.is_some() {
            player.0.stepper.borrow_mut().seek_landed(position);
        }
        self.playback
            .confirm_landing(player.current_history_position());
        if let Landing::Complete { reveal, unmatched } = landing
            && !self.finish_landing(reveal, unmatched)
        {
            return;
        }
        let current = self.playback.continuation();
        player.emit(PlayerEvent::SeekDone(position));
        if current() {
            self.apply_choices();
            player.advance_stepper();
        }
    }

    /// Each callback can replace the video, including from inside Paused.
    /// Stop publishing the discarded attempt as soon as that happens.
    fn finish_landing(&self, hidden: bool, unmatched: bool) -> bool {
        let player = self.player;
        let current = self.playback.continuation();
        player.complete_load();
        if !current() {
            return false;
        }
        if unmatched {
            player.emit(PlayerEvent::ExternalSubtitleNotSelected);
            if !current() {
                return false;
            }
        }
        if hidden {
            if self.playback.steady_intent.get() == TransportIntent::Pause {
                player.emit(PlayerEvent::State(player.state()));
                if !current() {
                    return false;
                }
            }
            if let Some(info) = player.0.play.media_info() {
                player.emit(player.media_info_event(&info));
            }
        }
        current()
    }
}
