// SPDX-License-Identifier: GPL-3.0-or-later
//! A user Stop can be replayed. Failure leaves progress for the error
//! handler. Closing is terminal and transfers any native wait to shutdown.

use super::*;
use replace::Change;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ending {
    /// Play can start this video again. Keep any pending load and choice.
    Stop,
    /// Only the confirmed position remains available to save.
    Failed,
    /// No native replies can be trusted until the next input.
    TimedOut,
    /// Keep the media with its checkpoint until the window has saved it.
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shutdown {
    Idle,
    AwaitStop,
    AfterAttachment,
}

impl Playback {
    /// A queued replacement may already have cleared the media snapshot.
    /// Its predecessor can still own the attachment or be playing.
    pub(super) fn shutdown_plan(&self, native_running: impl FnOnce() -> bool) -> Shutdown {
        if self.load.borrow_mut().sidecar_settled() {
            Shutdown::AfterAttachment
        } else if self.state() != PlayerState::Stopped
            || self.preparing()
            || self.steady_intent.get() != TransportIntent::Stop
            || native_running()
        {
            Shutdown::AwaitStop
        } else {
            Shutdown::Idle
        }
    }

    /// Commit the lifetime of each playback field before a picture, state
    /// or error callback can start another video. Only a user Stop leaves
    /// a replayable input, whose native disposition is decided here too.
    pub(super) fn retire(
        &self,
        ending: Ending,
        confirmed: Option<gst::ClockTime>,
    ) -> Option<StopAction> {
        let Self {
            closed,
            input_revision: _,
            transport_revision: _,
            transport,
            load,
            media,
            steady_intent,
            state,
            startup,
            watch,
            active_uri,
            // Attempts and generations survive until submission, current
            // acknowledgement or watch disconnection. A failure still needs
            // its diagnostics. Speed resets on explicit Stop and new opens.
            load_id: _,
            generation: _,
            pending_missing: _,
            desired_rate,
        } = self;
        self.supersede();
        watch.reset();
        startup.cancel();
        transport.disarm();
        match ending {
            Ending::Stop => {
                desired_rate.set(1.0);
                if !self.loading() {
                    steady_intent.set(TransportIntent::Stop);
                    transport.checkpoint(confirmed);
                }
                return Some(load.borrow_mut().stop());
            }
            Ending::Failed | Ending::TimedOut => {
                media.take();
                transport.fail(confirmed);
                // An ordinary error still owes Stopped. A timed-out
                // transport must not affect even the next same-URI open.
                if ending == Ending::TimedOut {
                    active_uri.take();
                    state.set(PlayerState::Stopped);
                }
            }
            Ending::Closed => {
                closed.set(true);
                transport.checkpoint(confirmed);
                state.set(PlayerState::Stopped);
            }
        }
        load.borrow_mut().clear_pending();
        steady_intent.set(TransportIntent::Stop);
        None
    }
}

impl Driver<'_> {
    /// Capture progress before touching a seek, held frame or hidden input.
    /// Only act on the result while that input still owns the player.
    pub(super) fn end(&self, ending: Ending) -> bool {
        let player = self.player;
        let action = self.playback.retire(ending, player.history_position());
        let current = self.playback.continuation();
        if let Some(StopAction::Reload(request)) = action {
            // The replacement owns command retirement and publication.
            self.replace(Change::Stop, request);
            return false;
        }
        self.next_command();
        player.reset_steps();
        if ending != Ending::Stop {
            player.0.subtitles.cancel_requests();
        }
        match ending {
            Ending::Stop => {
                if matches!(action, Some(StopAction::Steady)) {
                    player.hold_embedded_selection();
                    player.0.play.stop();
                } else {
                    // Stop can interrupt MediaInvalidated before submission.
                    self.advance();
                    if self.playback.hidden() {
                        player.restore_picture();
                    }
                }
            }
            Ending::Failed | Ending::TimedOut => {
                player.restore_picture();
                if current() && ending == Ending::TimedOut {
                    player.0.play.stop();
                }
            }
            Ending::Closed => {
                player.0.volume.cancel();
                player.0.disconnect_watches();
            }
        }
        if current() {
            self.set_stalled(false);
        }
        if ending == Ending::Stop && current() {
            player.emit(PlayerEvent::RateChanged(self.playback.rate()));
            if current()
                && self.playback.intent() == TransportIntent::Stop
                && self.playback.phase() == Some(LoadPhase::InputReady)
            {
                self.playback.state.set(PlayerState::Stopped);
                player.emit(PlayerEvent::State(PlayerState::Stopped));
            }
        }
        current()
    }

    pub(in crate::player) fn stop(&self) {
        if !self.playback.closed() {
            self.end(Ending::Stop);
        }
    }

    pub(in crate::player) fn shutdown(&self) -> Option<impl Future<Output = ()> + 'static + use<>> {
        if self.playback.closed() {
            return None;
        }
        let player = self.player;
        let plan = self
            .playback
            .shutdown_plan(|| player.0.pipeline.current_state() > gst::State::Ready);
        self.end(Ending::Closed);
        // Preserve a Paused or Error already queued for the attaching input.
        if plan != Shutdown::AfterAttachment {
            player.0.play_bus.set_flushing(true);
        }
        let completion = (plan != Shutdown::Idle).then(|| self.await_stop(plan));
        if plan != Shutdown::AfterAttachment {
            player.0.play.stop();
        }
        completion
    }

    fn await_stop(&self, plan: Shutdown) -> impl Future<Output = ()> + 'static + use<> {
        let player = self.player.clone();
        let attaching = plan == Shutdown::AfterAttachment;
        // Subscribe before sending Stop so an immediate reply cannot be lost.
        let (sender, receiver) = async_channel::bounded(1);
        let (ready, preroll) = async_channel::bounded(1);
        let watch = player
            .0
            .play_bus
            .add_watch_local(move |_, message| {
                if let Ok(parsed) = gst_play::PlayMessage::parse(message) {
                    if attaching && sidecar_prerolled(&parsed) {
                        let _ = ready.try_send(());
                    } else if let gst_play::PlayMessage::StateChanged(change) = parsed
                        && change.state() == gst_play::PlayState::Stopped
                    {
                        let _ = sender.try_send(());
                    }
                }
                ControlFlow::Continue
            })
            .expect("watch GstPlay shutdown");
        player.0.play_bus.set_flushing(false);
        async move {
            if attaching {
                // uridecodebin3 takes its state lock while parsebin exposes
                // a pad for the external subtitle. Stop takes those locks
                // in reverse order. This input only prerolls to Paused,
                // and the normal watch is gone, so it cannot start playing.
                let _ = glib::future_with_timeout(SIDECAR_PREROLL_LIMIT, preroll.recv()).await;
                player.0.play.stop();
            }
            // READY can be a transient state while Play is still queued.
            // Wait for a reply first, then recheck in case it belongs to
            // an earlier Stop followed by Play in the same GTK turn.
            let settled = async {
                while receiver.recv().await.is_ok() {
                    let (_, state, pending) = player.0.pipeline.state(gst::ClockTime::ZERO);
                    if state <= gst::State::Ready && pending == gst::State::VoidPending {
                        break;
                    }
                }
            };
            // An intervening URI change may already have stopped the old
            // stream before we subscribed. An idle GstPlay owes no reply.
            let _ = glib::future_with_timeout(Duration::from_secs(1), settled).await;
            drop(watch);
            player.0.play_bus.set_flushing(true);
        }
    }
}
