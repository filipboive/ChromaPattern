// SPDX-License-Identifier: GPL-3.0-or-later
//! Lifetime of one player's input. Playback keeps the decisions independent
//! of GTK. A Driver ties it to the player for one synchronous call. Never
//! keep a borrow of the input across a native call or event delivery.

mod commands;
mod end;
mod events;
mod prepare;
mod recovery;
mod replace;
mod seek;
mod selection;
mod steps;

pub(super) use commands::Command;
use end::Ending;

use super::*;
use diagnosis::Explanation;
use load::{LoadState, StopAction, SubtitleSwitch, UriAcknowledgement};
use position::{PendingSeek, TransportPosition};
use seek::Seek;
use startup::{Paint, StartupAutoplay};
use trace::{Moment, Trouble};
use tracks::default_audio_id;
use watchdog::{Activity, Verdict, Waiting, Watchdog};

// Bound waits for an external input that never finishes opening.
const SIDECAR_PREROLL_LIMIT: Duration = Duration::from_secs(2);

fn sidecar_prerolled(message: &gst_play::PlayMessage<'_>) -> bool {
    use gst_play::PlayMessage as M;
    matches!(message, M::Error(_))
        || matches!(message, M::StateChanged(s) if s.state() == gst_play::PlayState::Paused)
}

/// State of the visible video and its current or pending native input.
pub(super) struct Playback {
    closed: Cell<bool>,
    load: RefCell<LoadState>,
    transport: TransportPosition,
    transport_revision: Cell<u64>,
    // Calling a window can replace a queued input without changing either
    // the media ID or the native attempt. Only synchronous continuations
    // use this revision. Delayed work still needs its own native identity.
    input_revision: Cell<u64>,
    // Diagnosis and volume follow each submission, including a marker
    // or a retry. Pipeline messages carry the acknowledged generation.
    load_id: Arc<AtomicU64>,
    generation: Arc<AtomicU64>,
    active_uri: RefCell<Option<String>>,
    media: RefCell<Option<MediaSnapshot>>,
    state: Cell<PlayerState>,
    steady_intent: Cell<TransportIntent>,
    // The selected rate can differ from GstPlay's while loading or stopped.
    desired_rate: Cell<f64>,
    pending_missing: RefCell<Vec<MissingPlugin>>,
    startup: StartupAutoplay,
    watch: Watchdog,
}

#[derive(Debug, PartialEq, Eq)]
enum InputAction {
    Wait,
    SetUri(String),
    Configure { arrival: Arrival, stopped: bool },
    Activate(SubtitleChoice),
}

/// Only an invalidated presentation needs an acknowledgement. A native
/// text retry still belongs to the announced video. A hidden replacement
/// also keeps the original volume observation.
#[derive(Debug, PartialEq, Eq)]
enum Arrival {
    Announce(String),
    Retry,
    Hidden,
}

/// The native text branch must be configured before Pause. Selecting a
/// stream on an active input never carries an instruction to set suburi.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PrerollText {
    Embedded(bool),
    Sidecar { uri: String, restoring: bool },
}

impl Playback {
    pub(super) fn new(load_id: Arc<AtomicU64>) -> Self {
        Self {
            closed: Cell::new(false),
            load: RefCell::default(),
            transport: TransportPosition::default(),
            transport_revision: Cell::new(0),
            input_revision: Cell::new(0),
            load_id,
            generation: Arc::default(),
            active_uri: RefCell::default(),
            media: RefCell::default(),
            state: Cell::new(PlayerState::Stopped),
            steady_intent: Cell::new(TransportIntent::Stop),
            desired_rate: Cell::new(1.0),
            pending_missing: RefCell::default(),
            startup: StartupAutoplay::default(),
            watch: Watchdog::default(),
        }
    }

    pub(super) fn revision(&self) -> u64 {
        self.transport_revision.get()
    }

    fn advance_revision(&self) -> u64 {
        let token = self.revision().wrapping_add(1);
        self.transport_revision.set(token);
        token
    }

    fn supersede(&self) {
        let next = self.input_revision.get().wrapping_add(1);
        self.input_revision.set(next);
    }

    /// Take this before calling out and check it before continuing. Updating
    /// the intent or target in place does not abandon the input.
    fn continuation(&self) -> impl Fn() -> bool + '_ {
        let revision = self.input_revision.get();
        move || self.input_revision.get() == revision
    }

    pub(super) fn closed(&self) -> bool {
        self.closed.get()
    }

    pub(super) fn loading(&self) -> bool {
        self.phase().is_some()
    }

    pub(super) fn has_media(&self) -> bool {
        self.loading() || self.media.borrow().is_some()
    }

    pub(super) fn snapshot(&self) -> Option<MediaSnapshot> {
        self.media.borrow().clone()
    }

    pub(super) fn title(&self) -> Option<String> {
        self.media.borrow().as_ref()?.title.clone()
    }

    pub(super) fn active_uri(&self) -> Option<String> {
        self.active_uri.borrow().clone()
    }

    pub(super) fn local(&self) -> bool {
        self.active_uri
            .borrow()
            .as_deref()
            .is_some_and(is_local_file)
    }

    pub(super) fn history_position(
        &self,
        current: impl FnOnce() -> Option<gst::ClockTime>,
    ) -> Option<gst::ClockTime> {
        if let Some(held) = self.load.borrow().subtitle_switch() {
            return held.confirmed;
        }
        self.transport
            .for_history(self.prepared(), self.state(), current)
    }

    pub(super) fn state(&self) -> PlayerState {
        self.state.get()
    }

    pub(super) fn rate(&self) -> f64 {
        self.desired_rate.get()
    }

    pub(super) fn seeking(&self) -> bool {
        self.transport.seeking()
    }

    /// Where a seek on its way will land. Not yet a confirmed position.
    pub(super) fn destination(&self) -> Option<gst::ClockTime> {
        self.transport.destination()
    }

    pub(super) fn last_activity(&self) -> Option<Instant> {
        self.transport.last_activity()
    }

    /// Whether Play acts on the video now, and is what the user wants.
    pub(super) fn resumes(&self) -> bool {
        self.transport.ready() && self.intent() == TransportIntent::Play
    }

    /// A frame step waits for the load and for any seek on its way.
    pub(super) fn accepts_steps(&self) -> bool {
        !self.seeking() && !self.loading()
    }

    /// Whether a drag that was at `previous` may show previews, as far as the
    /// lifecycle can tell. A new drag needs a video that the user has paused.
    pub(super) fn accepts_preview(&self, previous: Option<gst::ClockTime>) -> bool {
        self.transport.ready()
            && (!self.seeking() || previous.is_some() && self.destination() == previous)
            && (previous.is_some()
                || self.intent() == TransportIntent::Pause && self.state() == PlayerState::Paused)
            && self.rate() == 1.0
    }

    /// The picture of a frame step is on screen, so its time is progress.
    pub(super) fn confirm_step(&self, position: gst::ClockTime) {
        self.transport.observe(Some(position));
        self.transport.note_activity();
    }

    /// Reads the current generation from any thread, to stamp a pipeline
    /// message with it.
    pub(super) fn epoch(&self) -> impl Fn() -> u64 + Send + Sync + 'static + use<> {
        let generation = self.generation.clone();
        move || generation.load(Ordering::SeqCst)
    }

    pub(super) fn accepts_discovery(&self, id: u64) -> bool {
        self.load.borrow().accepts_discovery(id)
    }

    pub(super) fn accepts_preference(&self, id: u64) -> bool {
        let load = self.load.borrow();
        load.phase() == Some(LoadPhase::Preroll)
            && load.request().is_some_and(|request| {
                request.id == id
                    && request.subtitle_choice == Some(SubtitleChoice::EmbeddedPreference)
            })
    }

    fn held_track(&self, id: &str) -> Option<bool> {
        let load = self.load.borrow();
        Some(
            load.subtitle_switch()?
                .tracks
                .iter()
                .any(|known| known == id),
        )
    }

    fn restoring(&self) -> Option<String> {
        self.load.borrow().subtitle_switch()?.selected.clone()
    }

    fn can_hold(&self) -> bool {
        self.media
            .borrow()
            .as_ref()
            .is_some_and(|media| media.seekable && is_local_file(&media.uri))
    }

    pub(super) fn hold_tracks(&self) -> bool {
        !self.running() || !self.transport.ready()
    }

    pub(super) fn request_geometry(&self, id: u64) {
        self.load.borrow_mut().request_geometry_hint(id);
    }

    pub(super) fn disconnect(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Never fall back to the native cache for a pending jump. It can
    /// still describe the previous video.
    fn known_duration(&self) -> Option<gst::ClockTime> {
        self.media.borrow().as_ref()?.duration
    }

    pub(super) fn phase(&self) -> Option<LoadPhase> {
        self.load.borrow().phase()
    }

    pub(super) fn hidden(&self) -> bool {
        self.load.borrow().hides_input()
    }

    pub(super) fn attempt(&self) -> u64 {
        self.load_id.load(Ordering::SeqCst)
    }

    /// A replacement, an acknowledgement, the end of a sidecar attachment,
    /// a discovery result and a change of intent all unblock the same input.
    /// Reserve the action before calling out. Repeated wakeups are harmless.
    fn next_input(&self) -> InputAction {
        let mut load = self.load.borrow_mut();
        if let Some(uri) = load.begin_uri() {
            self.load_id.fetch_add(1, Ordering::SeqCst);
            self.active_uri.take();
            InputAction::SetUri(uri)
        } else if let Some(choice) = load.begin_preroll() {
            InputAction::Activate(choice)
        } else {
            InputAction::Wait
        }
    }

    fn preroll_text(
        &self,
        choice: SubtitleChoice,
        target: impl FnOnce() -> gst::ClockTime,
    ) -> PrerollText {
        match choice {
            SubtitleChoice::Default => PrerollText::Embedded(true),
            SubtitleChoice::Off => PrerollText::Embedded(false),
            // Prepare the renderer before the saved-position seek.
            // An early MediaInfo can still veto the preference.
            SubtitleChoice::EmbeddedPreference => PrerollText::Embedded(!target().is_zero()),
            SubtitleChoice::External(uri) => PrerollText::Sidecar {
                uri,
                restoring: self
                    .load
                    .borrow()
                    .subtitle_switch()
                    .is_some_and(|held| held.selected.is_some()),
            },
        }
    }

    fn acknowledge(&self, uri: &str, seq: gst::Seqnum) -> InputAction {
        let mut load = self.load.borrow_mut();
        let request = match load.acknowledge_uri(uri, seq) {
            UriAcknowledgement::Stale => return InputAction::Wait,
            UriAcknowledgement::Superseded => {
                drop(load);
                return self.next_input();
            }
            UriAcknowledgement::Current(request) => request,
        };
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.active_uri.replace(Some(uri.to_owned()));
        let arrival = if request.subtitle_switch.is_some() {
            Arrival::Hidden
        } else {
            let previous = self.media.replace(Some(MediaSnapshot {
                id: request.id,
                uri: uri.to_owned(),
                title: None,
                duration: None,
                ready: false,
                seekable: false,
            }));
            if previous.is_some() {
                Arrival::Retry
            } else {
                Arrival::Announce(uri.to_owned())
            }
        };
        let stopped = request.intent == TransportIntent::Stop;
        if stopped {
            self.state.set(PlayerState::Stopped);
        }
        InputAction::Configure { arrival, stopped }
    }
}

pub(super) struct Driver<'a> {
    player: &'a Player,
    playback: &'a Playback,
}

impl Player {
    pub(super) fn playback(&self) -> Driver<'_> {
        Driver {
            player: self,
            playback: &self.0.playback,
        }
    }

    pub(super) fn load_phase(&self) -> Option<LoadPhase> {
        self.0.playback.phase()
    }

    pub(super) fn switching_subtitles(&self) -> bool {
        self.0.playback.hidden()
    }

    pub(super) fn has_prepared_media(&self) -> bool {
        self.0.playback.prepared()
    }
}

impl Driver<'_> {
    pub(super) fn position(&self) -> Option<gst::ClockTime> {
        if let Some(held) = self.playback.load.borrow().subtitle_switch() {
            return Some(held.position);
        }
        let inner = &self.player.0;
        // Borrowed while GstPlay asks the pipeline for its position. That query
        // calls no handler of ours, and a shared borrow only bars changes.
        let stepper = inner.stepper.borrow();
        if stepper.holds_position() {
            stepper.stable_position().or_else(|| inner.play.position())
        } else {
            inner.play.position()
        }
    }

    pub(super) fn duration(&self) -> Option<gst::ClockTime> {
        if self.playback.hidden() {
            return self.playback.known_duration();
        }
        self.player.0.play.duration()
    }

    pub(super) fn seekable(&self) -> Option<bool> {
        if self.playback.hidden() && self.playback.inactive() {
            let media = self.playback.media.borrow();
            return media.as_ref().map(|media| media.seekable);
        }
        let info = self.player.0.play.media_info()?;
        Some(info.is_seekable())
    }

    fn next_command(&self) -> u64 {
        let token = self.playback.advance_revision();
        self.watch_transport();
        token
    }

    /// Stop disarms before the Stopped reply. A sidecar read finishing
    /// in that gap must never turn a checkpoint into a resume target.
    pub(super) fn ready_for_choices(&self) -> bool {
        let playback = self.playback;
        playback.transport.ready()
            && !playback.loading()
            && playback.active_uri.borrow().is_some()
            && playback.media.borrow().as_ref().is_some_and(|m| m.ready)
            && matches!(playback.state(), PlayerState::Playing | PlayerState::Paused)
            && !playback.transport.seeking()
            && !self.player.0.stepper.borrow().busy()
    }

    pub(super) fn discovered(&self, id: u64, choice: SubtitleChoice) -> bool {
        if !self.playback.load.borrow_mut().finish_discovery(id, choice) {
            return false;
        }
        self.advance();
        true
    }

    fn advance(&self) {
        self.perform(self.playback.next_input());
    }

    fn perform(&self, action: InputAction) {
        let player = self.player;
        match action {
            InputAction::Wait => {}
            InputAction::SetUri(uri) => {
                self.playback.watch.finish_buffering();
                player.0.tracks.borrow_mut().replace_input();
                player.0.diagnosis.clear();
                // Changing rate now would seek to GstPlay's old cached
                // position. Reconcile it with position after preroll.
                player.0.play.set_uri(Some(&uri));
            }
            InputAction::Configure { arrival, stopped } => self.configure(arrival, stopped),
            InputAction::Activate(choice) => {
                let text = self.playback.preroll_text(choice, || self.initial_target());
                if matches!(text, PrerollText::Sidecar { .. }) {
                    // A broken old input must not indefinitely block a newer open.
                    let attempt = self.playback.attempt();
                    let weak = Rc::downgrade(&player.0);
                    glib::timeout_add_local_once(SIDECAR_PREROLL_LIMIT, move || {
                        if let Some(inner) = weak.upgrade()
                            && inner.playback.attempt() == attempt
                        {
                            Player(inner).playback().attachment_finished();
                        }
                    });
                }
                self.watch_transport();
                player.prepare_subtitles(text);
                player.0.play.pause();
            }
        }
    }

    /// Paused and Error can still belong to the input blocking a replacement.
    /// Consume that message before testing whether the new input is active.
    fn attachment_finished(&self) -> bool {
        let released = self.playback.load.borrow_mut().sidecar_settled();
        if released && self.playback.phase() == Some(LoadPhase::Queued) {
            self.advance();
            return true;
        }
        false
    }

    fn configure(&self, arrival: Arrival, stopped: bool) {
        let player = self.player;
        let current = self.playback.continuation();
        player.0.subtitles.uri_loaded();
        if arrival != Arrival::Hidden {
            player.0.volume.expect_own_level();
        }
        let mut config = player.0.play.config();
        // This also controls rate changes. Without it MPEG-TS can jump back
        // a GOP and stall on the next seek.
        config.set_seek_accurate(true);
        let _ = player.0.play.set_config(config);
        self.advance();
        if let Arrival::Announce(uri) = arrival
            && current()
        {
            player.emit(PlayerEvent::UriLoaded(uri));
        }
        if stopped && current() && self.playback.phase() == Some(LoadPhase::InputReady) {
            player.emit(PlayerEvent::State(PlayerState::Stopped));
        }
    }
}
