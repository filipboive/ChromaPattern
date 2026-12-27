// SPDX-License-Identifier: GPL-3.0-or-later
//! Admit native replies before interpreting them. Internal preparation may
//! consume an event without publishing it to observers of the visible video.

use super::*;
use replace::Change;

/// Who sent a native reply. GstPlay and its pipeline each have a bus, and
/// nothing orders the messages of one against those of the other.
#[derive(Clone, Copy, Debug)]
pub(super) enum Reply {
    Play,
    /// `generation` is the input that was current when the message arrived
    /// on GstPlay's thread.
    Pipeline {
        generation: u64,
    },
}

impl Playback {
    /// The one rule for replies about the current input. It must have been
    /// acknowledged, and nothing may have replaced or closed it since.
    pub(super) fn admits(&self, reply: Reply) -> bool {
        let current = !self.closed() && !self.inactive() && self.active_uri.borrow().is_some();
        current
            && match reply {
                // A failed input has no media any more, but GstPlay still owes
                // its Stopped. Without it the window would show the old state
                // until the watchdog gives up waiting.
                Reply::Play => true,
                // The pipeline owes nothing after a failure. Its streams,
                // chapters and step replies need a video to belong to. They
                // also wait in a queue of ours, so they carry a generation.
                Reply::Pipeline { generation } => {
                    generation == self.generation.load(Ordering::SeqCst)
                        && self.media.borrow().is_some()
                }
            }
    }

    /// An inactive input can still accept a sidecar. Its bus can also still
    /// contain positions, seeks and state changes from the previous file.
    pub(super) fn inactive(&self) -> bool {
        matches!(
            self.phase(),
            Some(LoadPhase::Queued | LoadPhase::AwaitingUri | LoadPhase::InputReady)
        )
    }

    pub(in crate::player) fn prepared(&self) -> bool {
        self.phase().is_none() && self.media.borrow().is_some()
    }

    pub(super) fn running(&self) -> bool {
        self.phase().is_none() && self.steady_intent.get() != TransportIntent::Stop
    }

    /// The window saves progress synchronously at EOS. Ask whether to loop
    /// after that callback, which can also pause, stop or replace the video.
    pub(super) fn reached_end(
        &self,
        position: Option<gst::ClockTime>,
        report_and_check_looping: impl FnOnce() -> bool,
    ) -> Option<TransportIntent> {
        let current = self.continuation();
        // A truncated stream can end far before its declared duration.
        self.transport.observe(position);
        self.transport.note_activity();
        let looping = report_and_check_looping();
        if !current() || !self.running() {
            return None;
        }
        Some(if looping && self.intent() == TransportIntent::Play {
            TransportIntent::Play
        } else {
            TransportIntent::Pause
        })
    }

    fn update_info(&self, info: &gst_play::PlayMediaInfo) {
        if let Some(snapshot) = self.media.borrow_mut().as_mut() {
            if let Some(title) = title::from_media_info(info) {
                snapshot.title = Some(title);
            }
            snapshot.duration = info.duration().or(snapshot.duration);
            snapshot.ready = true;
            snapshot.seekable = info.is_seekable();
        }
    }
}

impl Player {
    pub(in crate::player) fn on_play_state(&self, state: PlayerState) {
        let intent = self.0.playback.steady_intent.get();
        let internal_pause = self.0.subtitles.hides_state(state, intent);
        self.playback().state_changed(state, internal_pause);
    }
}

impl Driver<'_> {
    pub(in crate::player) fn title(&self, title: String) {
        // Every video track can announce the same title.
        if self.playback.phase() == Some(LoadPhase::Preroll)
            && !self.playback.hidden()
            && let Some(media) = self.playback.media.borrow_mut().as_mut()
            && media.title.as_ref() != Some(&title)
        {
            media.title = Some(title.clone());
        } else {
            return;
        }
        self.player.emit(PlayerEvent::Title(title));
    }

    pub(in crate::player) fn collection(&self, streams: &gst::StreamCollection) {
        if let Some(id) = default_audio_id(streams) {
            self.player.0.tracks.borrow_mut().offer_default_audio(id);
            self.player.apply_default_audio();
        }
        let request = self.playback.load.borrow_mut().take_geometry_request();
        if let Some(load_id) = request
            && let Some(hint) = VideoGeometryHint::from_streams(streams)
        {
            self.player
                .emit(PlayerEvent::VideoGeometryHint { load_id, hint });
        }
    }

    /// Input observations would repeat or contradict the video that the
    /// window still shows. User commands, warnings and errors always go out.
    fn report(&self, event: PlayerEvent) {
        if !self.playback.hidden() {
            self.player.emit(event);
        }
    }

    pub(in crate::player) fn message(&self, parsed: gst_play::PlayMessage<'_>, seq: gst::Seqnum) {
        use gst_play::PlayMessage as M;
        if let M::UriLoaded(loaded) = parsed {
            let action = self.playback.acknowledge(loaded.uri().as_ref(), seq);
            return self.perform(action);
        }
        if sidecar_prerolled(&parsed) && self.attachment_finished() {
            return;
        }
        if !self.playback.admits(Reply::Play) {
            return;
        }

        let player = self.player;
        let transport = &self.playback.transport;
        match parsed {
            M::Buffering(update) => self.playback.watch.buffering(update.percent()),
            // GstPlay posts EOS followed by Stopped before processing a
            // flushing seek. A real EOS at the destination follows SeekDone
            // on the same FIFO. Explicit Stop disarms synchronously.
            M::EndOfStream(_) if transport.destination().is_some() => {}
            M::StateChanged(changed)
                if changed.state() == gst_play::PlayState::Stopped
                    && transport.destination().is_some() => {}
            M::StateChanged(changed) => {
                if changed.state() != gst_play::PlayState::Buffering {
                    self.playback.watch.finish_buffering();
                }
                player.on_play_state(match changed.state() {
                    gst_play::PlayState::Playing => PlayerState::Playing,
                    gst_play::PlayState::Paused => PlayerState::Paused,
                    gst_play::PlayState::Buffering => PlayerState::Buffering,
                    _ => PlayerState::Stopped,
                });
            }
            M::PositionUpdated(updated) => self.position_updated(seq, updated.position()),
            M::DurationChanged(changed) => {
                if let Some(snapshot) = self.playback.media.borrow_mut().as_mut() {
                    snapshot.duration = changed.duration();
                }
                self.report(PlayerEvent::Duration);
            }
            M::SeekDone(done) => {
                let position = done.position();
                let retry = |target| player.0.play.seek(target);
                if transport.accepts_completion(seq, position, retry) {
                    player.on_seek_done(position);
                }
            }
            M::MediaInfoUpdated(updated) => self.media_info(updated.media_info()),
            M::EndOfStream(_) => self.eos(),
            M::Warning(warning) => {
                if let Some(missing) = missing_plugins(warning.missing_plugin()) {
                    self.playback.pending_missing.borrow_mut().extend(missing);
                }
                player.emit(PlayerEvent::Warning(warning.error().to_string()));
            }
            M::Error(error) => {
                if self.try_without_sidecar() {
                    return;
                }
                // The pipeline can hang while GstPlay takes it down. Its
                // Stopped is still to come, with a limit.
                let moment = self.moment();
                if !self.end(Ending::Failed) {
                    return;
                }
                if let Some(items) = missing_plugins(error.missing_plugin()) {
                    player.emit(PlayerEvent::MissingPlugins { items, error: true });
                } else {
                    let uri = self.playback.active_uri();
                    let event = self.playback_error(error.error(), uri.as_deref(), &moment);
                    player.emit(event);
                }
            }
            M::VolumeChanged(_) | M::MuteChanged(_) => player.0.volume.native_changed(),
            _ => {}
        }
    }

    /// The pipeline has a bus of its own. `toc_uri` is the video it was
    /// reading when it posted a table of chapters.
    pub(in crate::player) fn pipeline_message(
        &self,
        generation: u64,
        toc_uri: Option<&str>,
        message: &gst::Message,
    ) {
        if !self.playback.admits(Reply::Pipeline { generation }) {
            return;
        }
        let player = self.player;
        if let Some(title) = title::announced(message) {
            self.title(title);
            return;
        }
        if let gst::MessageView::StreamCollection(message) = message.view() {
            self.collection(&message.stream_collection());
            return;
        }
        step_debug(|| {
            let (_, state, pending) = player.0.pipeline.state(gst::ClockTime::ZERO);
            format!(
                "bus {:?} seq={:?} src={:?} pipeline={state:?}/{pending:?} sample={:?} phase={:?}",
                message.type_(),
                message.seqnum(),
                message.src().map(|src| src.name()),
                frame_snapshot(&player.0.sink),
                player.0.stepper.borrow().phase()
            )
        });
        if let gst::MessageView::StepDone(done) = message.view() {
            step_debug(|| {
                format!(
                    "step-done details seq={:?} duration={:?} eos={}",
                    message.seqnum(),
                    done.duration(),
                    done.eos()
                )
            });
            player.0.drag.step_done(message.seqnum(), done.eos());
            player
                .0
                .stepper
                .borrow_mut()
                .step_done(message.seqnum(), done.eos());
            player.advance_stepper();
        }
        if let gst::MessageView::AsyncDone(done) = message.view()
            && done
                .src()
                .is_some_and(|src| src == player.0.pipeline.upcast_ref::<gst::Object>())
        {
            player.scrub_async_done(message.seqnum());
            player.0.stepper.borrow_mut().async_done();
            player.advance_stepper();
        }
        if let gst::MessageView::Toc(toc_msg) = message.view() {
            let (toc, _) = toc_msg.toc();
            let Some(uri) = self.playback.active_uri() else {
                return;
            };
            if toc_uri != Some(uri.as_str()) {
                return;
            }
            let duration_ns = player.0.play.duration().map(|duration| duration.nseconds());
            let parsed = chapters::parse(&toc, duration_ns);
            player.emit(PlayerEvent::Chapters {
                uri,
                chapters: parsed.into(),
            });
        }
    }

    fn playback_error(
        &self,
        error: &glib::Error,
        uri: Option<&str>,
        moment: &Moment,
    ) -> PlayerEvent {
        let Explanation {
            message,
            details,
            code,
        } = self.player.0.diagnosis.explain(error, uri);
        trace::log(Trouble::Failed(code), moment);
        PlayerEvent::Error {
            message,
            technical_details: details,
        }
    }

    fn position_updated(&self, seq: gst::Seqnum, position: Option<gst::ClockTime>) {
        let player = self.player;
        let current = self.playback.continuation();
        player.0.standstill.moved(Instant::now());
        self.set_stalled(false);
        if !current() || player.0.drag.active() || player.0.stepper.borrow().holds_position() {
            return;
        }
        self.watch_sidecar_end(position);
        if let Some(position) = position
            && player.state() == PlayerState::Playing
            && self.playback.steady_intent.get() == TransportIntent::Play
            && player.has_prepared_media()
        {
            self.playback.transport.observe_playing(seq, position);
        }
        self.report(PlayerEvent::Position(position));
    }

    fn media_info(&self, info: &gst_play::PlayMediaInfo) {
        let player = self.player;
        let current = self.playback.continuation();
        player.apply_pending_subtitle_application(info, true);
        if !current() {
            return;
        }
        self.playback.update_info(info);
        if !self.playback.hidden() {
            // Applying a held choice can start a switch. This info still
            // describes the video that callers see, so ask only once.
            self.apply_choices();
            player.emit(player.media_info_event(info));
        }
    }

    pub(super) fn apply_choices(&self) {
        self.player.apply_held_tracks();
        self.player.schedule_subtitle_choice();
    }

    fn state_changed(&self, state: PlayerState, internal_pause: bool) {
        let player = self.player;
        let current = self.playback.continuation();
        // A Stopped already reported by the watchdog is not news again.
        let late_stop = state == PlayerState::Stopped && player.state() == state;
        self.set_stalled(false);
        if !current() {
            return;
        }
        if !internal_pause && !player.switching_subtitles() {
            self.playback.state.set(state);
        }
        match state {
            PlayerState::Playing | PlayerState::Paused => self.preroll_or_arm(state),
            PlayerState::Stopped => {
                self.playback.transport.disarm();
                self.playback.pending_missing.borrow_mut().clear();
                player.reset_steps();
            }
            PlayerState::Buffering => {}
        }
        if !current() {
            return;
        }
        if state == PlayerState::Playing {
            self.watch_standstill();
        }
        if !internal_pause && !late_stop {
            self.report(PlayerEvent::State(state));
        }
        if !current() {
            return;
        }
        self.apply_choices();
        if state == PlayerState::Paused && current() {
            player.advance_stepper();
            if !current() {
                return;
            }
            let items = self.playback.pending_missing.take();
            if !items.is_empty() {
                player.emit(PlayerEvent::MissingPlugins {
                    items,
                    error: false,
                });
            }
        }
    }

    fn preroll_or_arm(&self, state: PlayerState) {
        let player = self.player;
        let transport = &self.playback.transport;
        if player.0.subtitles.awaiting_track()
            && let Some(info) = player.0.play.media_info()
        {
            player.apply_pending_subtitle_application(&info, false);
        }
        player.0.volume.prerolled();
        if state == PlayerState::Paused && self.playback.phase() == Some(LoadPhase::Preroll) {
            return self.prerolled();
        }
        if !self.playback.running() {
            return;
        }
        if transport.arm() {
            player.restore_audio_track();
            self.sync_rate_on_arm();
        }
        if state == PlayerState::Playing && self.playback.running() && !transport.seeking() {
            transport.observe(player.current_history_position());
            if self.playback.steady_intent.get() == TransportIntent::Play {
                self.playback.watch.reset();
                transport.note_activity();
            }
        }
    }

    fn eos(&self) {
        self.playback.watch.sidecar_end.take();
        if self.player.has_prepared_media() {
            self.finish_stream(self.player.current_history_position(), None);
        }
    }

    pub(super) fn finish_stream(
        &self,
        position: Option<gst::ClockTime>,
        replacement: Option<LoadRequest>,
    ) {
        let player = self.player;
        let revision = self.playback.revision();
        let Some(intent) = self.playback.reached_end(position, || {
            player.emit(PlayerEvent::EndOfStream);
            player.0.looping.get()
        }) else {
            return;
        };
        if let Some(mut request) = replacement {
            // A blocked graph cannot rewind. Rebuild only if the command
            // for which we took this snapshot still owns the transport.
            if self.playback.revision() == revision {
                request.resume_at = Some(gst::ClockTime::ZERO);
                request.intent = intent;
                self.replace(Change::Input, request);
            }
            return;
        }
        player.reset_steps();
        self.playback.steady_intent.set(intent);
        if intent == TransportIntent::Pause {
            player.0.play.pause();
        }
        self.request_seek(Seek::Rewind);
        if intent == TransportIntent::Play {
            player.0.play.play();
        }
    }
}

fn missing_plugins(
    parsed: Option<Vec<(glib::GString, glib::GString)>>,
) -> Option<Vec<MissingPlugin>> {
    let plugins: Vec<_> = parsed?
        .into_iter()
        .filter(|(_, detail)| !detail.contains("x-gst-fourcc"))
        .map(|(description, detail)| MissingPlugin {
            description: description.to_string(),
            detail: detail.to_string(),
        })
        .collect();
    (!plugins.is_empty()).then_some(plugins)
}
