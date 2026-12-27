// SPDX-License-Identifier: GPL-3.0-or-later
//! Attach subtitles to GstPlay's input and select their streams. The state
//! here is what GstPlay was last told. It changes between GstPlay calls whose
//! order matters, so it stays with the code that makes them.

mod requests;
mod sidecar;

use super::*;
use requests::{Answer, LiveRead, Next, Requests};
pub use sidecar::external_subtitle_readable;
use sidecar::{ExpectedSidecar, SidecarPreroll, SidecarStream, read_in_time};

const EXTERNAL_SUBTITLE_UNREADABLE: &str =
    "The external subtitle could not be loaded. Continuing without it.";
pub const EXTERNAL_SUBTITLE_NOT_SELECTED: &str =
    "The external subtitle file could not be selected. Choose it again from the subtitle menu.";

/// Where a visible menu item comes from. A detached file can still be
/// listed after a switch, even though playbin no longer has its stream.
pub(super) enum SubtitleSource {
    Off,
    Embedded,
    Attached(String),
    Detached(String),
}

#[derive(Clone)]
enum PendingSubtitleApplication {
    Default,
    Embedded(String),
    External(ExpectedSidecar),
}

/// A file left out of the input when the user turned subtitles off or chose
/// an embedded track. Neither needs it, so neither has to wait for its mount.
/// The menu still lists its stream until another file replaces it.
#[derive(Clone)]
struct DetachedSidecar {
    media_id: u64,
    uri: String,
    stream_id: String,
}

/// One owner for native visibility, attached input, and pending requests.
/// A logical load can supersede a request before GstPlay clears its input.
pub(super) struct Subtitles {
    enabled: Cell<bool>,
    preroll: RefCell<Option<SidecarPreroll>>,
    // GstPlay can queue the preroll's Paused immediately after SeekDone.
    // Only the first state after a playing switch can be that notification.
    resuming: Cell<bool>,
    attached_uri: RefCell<Option<String>>,
    detached: RefCell<Option<DetachedSidecar>>,
    pending_track: RefCell<Option<PendingSubtitleApplication>>,
    pub(super) requests: Requests,
    // A replacement can retire the attempt before playbin drops suburi.
    attached_at: Cell<Option<u64>>,
}

impl Default for Subtitles {
    fn default() -> Self {
        Self {
            // GstPlay initializes enabled to TRUE.
            enabled: Cell::new(true),
            preroll: RefCell::new(None),
            resuming: Cell::new(false),
            attached_uri: RefCell::new(None),
            detached: RefCell::new(None),
            pending_track: RefCell::new(None),
            requests: Requests::default(),
            attached_at: Cell::new(None),
        }
    }
}

impl Subtitles {
    pub(super) fn enabled(&self) -> bool {
        self.enabled.get()
    }

    fn source_for_track(&self, selected: Option<&str>) -> SubtitleChoice {
        if let Some(uri) = self.attached_uri.borrow().as_ref()
            && selected.is_none_or(|id| SidecarStream::of(uri).matches(id))
        {
            return SubtitleChoice::External(uri.clone());
        }
        SubtitleChoice::Default
    }

    fn active_source(&self, selected: Option<&str>) -> SubtitleChoice {
        match self.pending_track.borrow().as_ref() {
            Some(PendingSubtitleApplication::External(_)) => self.source_for_track(None),
            Some(_) => SubtitleChoice::Default,
            None if !self.enabled.get() => SubtitleChoice::Off,
            None => self.source_for_track(selected),
        }
    }

    /// Whether the input has to be built again for this choice. `in_place`
    /// tells whether this video can be reloaded without showing it.
    pub(super) fn needs_reload(
        &self,
        choice: &SubtitleChoice,
        in_place: impl FnOnce() -> bool,
    ) -> bool {
        let attached = self.attached_uri.borrow();
        match choice {
            SubtitleChoice::Default => attached.is_some(),
            SubtitleChoice::Off | SubtitleChoice::EmbeddedPreference => false,
            // Choosing the same file again after Off also adds a text
            // branch. Use the checked file's normal reload path.
            SubtitleChoice::External(uri) => {
                attached.as_ref() != Some(uri)
                    || self.awaiting_track()
                    || (!self.enabled.get() && in_place())
            }
        }
    }

    pub(super) fn sidecar_missing(&self) -> bool {
        self.preroll
            .borrow()
            .as_ref()
            .is_some_and(SidecarPreroll::missing)
            && self.enabled.get()
            && self.pending_track.borrow().is_none()
            && !self.requests.waiting()
    }

    pub(super) fn finish_sidecar_preroll(&self) {
        if let Some(watch) = self.preroll.borrow_mut().take() {
            watch.disconnect();
        }
    }

    pub(super) fn cancel_requests(&self) {
        self.requests.take();
        self.reset_input();
    }

    /// A choice made by stream ID replaces any that still waits.
    fn cancel_choice(&self) {
        self.finish_sidecar_preroll();
        self.requests.cancel();
    }

    pub(super) fn hold_selection(&self, id: Option<&str>) -> Option<u64> {
        self.cancel_choice();
        if id.is_none() {
            self.requests.release_load()
        } else {
            None
        }
    }

    pub(super) fn reset_input(&self) {
        self.finish_sidecar_preroll();
        self.requests.replace_input();
        self.resuming.set(false);
        self.attached_at.take();
        self.pending_track.borrow_mut().take();
    }

    /// Only a file whose stream was listed can be offered again.
    pub(super) fn detach_sidecar(&self, media_id: u64, tracks: &[glib::GString]) {
        let Some(uri) = self.attached_uri.borrow().clone() else {
            return;
        };
        let stream = SidecarStream::of(&uri);
        if let Some(id) = tracks.iter().find(|id| stream.matches(id)) {
            *self.detached.borrow_mut() = Some(DetachedSidecar {
                media_id,
                uri,
                stream_id: id.to_string(),
            });
        }
    }

    fn detached_from(&self, media_id: u64) -> Option<DetachedSidecar> {
        self.detached.borrow().clone().filter(|file| {
            file.media_id == media_id && self.attached_uri.borrow().as_ref() != Some(&file.uri)
        })
    }

    fn attached(&self, uri: String, attempt: u64) {
        self.detached.borrow_mut().take_if(|file| file.uri != uri);
        self.attached_uri.replace(Some(uri));
        self.attached_at.set(Some(attempt));
    }

    pub(super) fn sidecar_at(&self, attempt: u64) -> Option<String> {
        if self.attached_at.get() != Some(attempt) {
            return None;
        }
        self.attached_uri.borrow().clone()
    }

    pub(super) fn uri_loaded(&self) {
        self.attached_at.take();
        self.attached_uri.borrow_mut().take();
    }

    /// A switch is complete and playback goes on.
    pub(super) fn expect_hidden_pause(&self) {
        self.resuming.set(true);
    }

    /// Whether this native state still belongs to the preroll of a switch,
    /// which callers never saw. Ask once for every state.
    pub(super) fn hides_state(&self, state: PlayerState, intent: TransportIntent) -> bool {
        self.resuming.take() && state == PlayerState::Paused && intent == TransportIntent::Play
    }

    pub(super) fn awaiting_track(&self) -> bool {
        self.pending_track.borrow().is_some()
    }
}

impl Player {
    // GstPlay exposes its requested ID for menu projection. Never use
    // that ID as a transport barrier or an indication of frame readiness.
    pub(super) fn selected_subtitle_id(&self) -> Option<glib::GString> {
        if !self.0.subtitles.enabled.get() {
            return None;
        }
        Some(self.0.play.current_subtitle_track()?.stream_id())
    }

    pub fn selected_subtitle_track(&self) -> Option<u32> {
        let selected = self.selected_subtitle_id()?;
        let streams = gst_play::Play::subtitle_streams(&self.0.play.media_info()?);
        stream_index(&selected, streams.iter().map(|stream| stream.stream_id()))
    }

    pub(super) fn subtitle_tracks(&self, info: &gst_play::PlayMediaInfo) -> Vec<SubtitleTrack> {
        let external = self.external_subtitle_uri();
        let expected = external.as_deref().map(SidecarStream::of);
        let mut tracks: Vec<_> = gst_play::Play::subtitle_streams(info)
            .iter()
            .map(|track| {
                let id = track.stream_id().to_string();
                let tags = track.tags();
                let language = tags
                    .as_ref()
                    .and_then(|tags| tags.get::<gst::tags::LanguageCode>())
                    .map(|code| code.get().to_owned())
                    .or_else(|| track.language().map(Into::into));
                SubtitleTrack {
                    external_uri: external
                        .as_ref()
                        .filter(|_| {
                            expected
                                .as_ref()
                                .is_some_and(|expected| expected.matches(&id))
                        })
                        .cloned(),
                    id,
                    title: stream_title(tags),
                    language,
                }
            })
            .collect();
        // Append, because the selection is an index into the native streams.
        if let Some(file) = self.detached_sidecar() {
            tracks.push(SubtitleTrack {
                id: file.stream_id,
                title: None,
                language: None,
                external_uri: Some(file.uri),
            });
        }
        tracks
    }

    fn detached_sidecar(&self) -> Option<DetachedSidecar> {
        self.0.subtitles.detached_from(self.media_snapshot()?.id)
    }

    /// Supply the result of a discovery started by `open_discovering`.
    /// A local external subtitle is read on a worker thread first. If the file
    /// cannot be read in time, the load gets the existing warning and continues
    /// without it, keeping any pending resume position. Returns false once the
    /// load has been superseded or a choice was already supplied.
    pub fn finish_subtitle_discovery(&self, id: u64, choice: SubtitleChoice) -> bool {
        // The lookup timer or worker can still deliver Default or Off
        // while a file chosen by the user is being checked.
        if self.0.subtitles.requests.holds_load() {
            return false;
        }
        let SubtitleChoice::External(uri) = &choice else {
            return self.playback().discovered(id, choice);
        };
        if !self.0.playback.accepts_discovery(id) {
            return false;
        }
        let read = self.0.subtitles.requests.begin_load_read(id);
        let uri = uri.clone();
        let weak = Rc::downgrade(&self.0);
        glib::spawn_future_local(async move {
            let readable = read_in_time(uri.clone()).await;
            let Some(inner) = weak.upgrade() else { return };
            let player = Player(inner);
            if !player.0.subtitles.requests.finish_load_read(read)
                || !player.0.playback.accepts_discovery(id)
            {
                return;
            }
            if player.0.subtitles.requests.overtaken(read) {
                // A user subtitle request arrived during the read and takes
                // precedence over the discovered sidecar. Release the hold in
                // the state the user left, so the load continues and any
                // request still pending is applied afterwards.
                let release = if player.0.subtitles.enabled.get() {
                    SubtitleChoice::Default
                } else {
                    SubtitleChoice::Off
                };
                player.playback().discovered(id, release);
                player.schedule_subtitle_choice();
                return;
            }
            let choice = if readable {
                SubtitleChoice::External(uri)
            } else {
                player.emit(PlayerEvent::Warning(
                    EXTERNAL_SUBTITLE_UNREADABLE.to_owned(),
                ));
                SubtitleChoice::Default
            };
            player.playback().discovered(id, choice);
        });
        true
    }

    /// Select while text is already enabled. Reconfiguring the text path
    /// during the first seek can fail negotiation. Enabling it after the
    /// seek can interrupt Pause and Seek on the first Play.
    pub fn prepare_resume_subtitle(&self, load_id: u64, stream_id: Option<&str>) {
        if !self.0.subtitles.enabled.get() || !self.0.playback.accepts_preference(load_id) {
            return;
        }
        if let Some(id) = stream_id
            && self
                .0
                .play
                .current_subtitle_track()
                .is_some_and(|track| track.stream_id() == id)
        {
            return;
        }
        // The automatic preference belongs to this exact preroll. Unlike
        // a menu change it needs to precede the first saved-position seek.
        self.playback().choose_track(stream_id);
    }

    fn lists_subtitle(&self, id: &str) -> bool {
        self.0.play.media_info().is_some_and(|info| {
            gst_play::Play::subtitle_streams(&info)
                .iter()
                .any(|s| s.stream_id() == id)
        })
    }

    /// Reject a stale menu entry. During a native restart the still-visible
    /// menu belongs to the original collection, so check that collection now
    /// and the new one at preroll.
    pub fn select_subtitle_id(&self, id: Option<&str>) -> bool {
        self.playback().select_subtitle(id)
    }

    /// A held collection is authoritative until the replacement lands.
    /// Otherwise reject IDs missing from both playbin and the detached file.
    pub(super) fn subtitle_source(&self, id: &str, held: Option<bool>) -> Option<SubtitleSource> {
        if held == Some(false) {
            return None;
        }
        if let Some(file) = self.detached_sidecar()
            && file.stream_id == id
        {
            return Some(SubtitleSource::Detached(file.uri));
        }
        if held.is_none() && !self.lists_subtitle(id) {
            return None;
        }
        if let Some(uri) = self.external_subtitle_uri()
            && SidecarStream::of(&uri).matches(id)
        {
            return Some(SubtitleSource::Attached(uri));
        }
        Some(SubtitleSource::Embedded)
    }

    pub(super) fn select_listed(&self, id: Option<&str>) -> bool {
        self.0.subtitles.cancel_choice();
        self.0.subtitles.pending_track.borrow_mut().take();
        if id.is_some() {
            return self.request_listed_track(id);
        }
        self.set_subtitle_visibility(false);
        true
    }

    pub fn set_external_subtitle(&self, uri: &str) {
        self.set_subtitle_choice(SubtitleChoice::External(uri.to_owned()));
    }

    /// Apply the latest user choice once the current transport has settled.
    pub fn set_subtitle_choice(&self, choice: SubtitleChoice) {
        self.0.tracks.borrow_mut().drop_held_subtitle();
        self.0.subtitles.finish_sidecar_preroll();
        self.0.subtitles.requests.ask(choice);
        self.schedule_subtitle_choice();
    }

    pub(super) fn schedule_subtitle_choice(&self) {
        if !self.0.subtitles.requests.schedule() {
            return;
        }
        let weak = Rc::downgrade(&self.0);
        glib::idle_add_local_once(move || {
            let Some(inner) = weak.upgrade() else { return };
            let player = Player(inner);
            let ready = player.can_apply_deferred_subtitle();
            match player.0.subtitles.requests.next(ready) {
                Next::Nothing => {}
                Next::Read(read) => player.read_live_subtitle(read),
                Next::Apply(choice) => player.playback().change_source(choice),
            }
        });
    }

    /// Applies a live external subtitle only after it has been read on a worker
    /// thread. An unreadable file keeps the current state and emits the warning.
    fn read_live_subtitle(&self, read: LiveRead) {
        let weak = Rc::downgrade(&self.0);
        glib::spawn_future_local(async move {
            let readable = read_in_time(read.uri().to_owned()).await;
            let Some(inner) = weak.upgrade() else { return };
            let player = Player(inner);
            let ready = || player.can_apply_deferred_subtitle();
            match player.0.subtitles.requests.answer(read, readable, ready) {
                Answer::Outdated => {}
                Answer::Unreadable => player.emit(PlayerEvent::Warning(
                    EXTERNAL_SUBTITLE_UNREADABLE.to_owned(),
                )),
                Answer::Apply(choice) => player.playback().change_source(choice),
                Answer::Wait => player.schedule_subtitle_choice(),
            }
        });
    }

    pub(super) fn detached_track(&self, uri: &str) -> Option<String> {
        self.detached_sidecar()
            .filter(|file| file.uri == uri)
            .map(|file| file.stream_id)
    }

    pub(super) fn first_subtitle_id(&self) -> Option<glib::GString> {
        let info = self.0.play.media_info()?;
        Some(gst_play::Play::subtitle_streams(&info).first()?.stream_id())
    }

    /// The input already has this source. Only change the selected stream.
    pub(super) fn select_attached(&self, choice: SubtitleChoice) {
        let pending = &self.0.subtitles.pending_track;
        match choice {
            SubtitleChoice::Default => {
                if !self.0.subtitles.enabled.get() {
                    pending.replace(Some(PendingSubtitleApplication::Default));
                }
            }
            SubtitleChoice::Off | SubtitleChoice::EmbeddedPreference => {
                self.set_subtitle_visibility(false);
                pending.take();
            }
            SubtitleChoice::External(uri) => {
                pending.replace(Some(PendingSubtitleApplication::External(
                    ExpectedSidecar::new(&uri),
                )));
            }
        }
        if let Some(info) = self.0.play.media_info() {
            self.apply_pending_subtitle_application(&info, false);
        }
    }

    /// Only for the inactive item after URI_LOADED and before Pause.
    pub(super) fn prepare_subtitles(&self, text: playback::PrerollText) {
        use playback::PrerollText;
        let subtitles = &self.0.subtitles;
        // An unmatched file may have suppressed the renderer. Rebuild it
        // before the new streams start delivering data.
        if !subtitles.enabled.get() {
            self.render_subtitles(true);
        }
        let (uri, restoring) = match text {
            PrerollText::Embedded(enabled) => {
                self.set_subtitle_visibility(enabled);
                if !enabled {
                    subtitles.pending_track.take();
                }
                return;
            }
            PrerollText::Sidecar { uri, restoring } => (uri, restoring),
        };
        let pending = ExpectedSidecar::new(&uri);
        if self.0.playback.local() && is_local_file(&uri) {
            subtitles.preroll.replace(Some(SidecarPreroll::watch(
                &self.0.pipeline_bus,
                pending.stream().clone(),
            )));
        }
        self.set_subtitle_visibility(false);
        let _ = self.0.play.set_subtitle_track_id(None);
        // GstPlay's live setter would stop and seek to the previous file's
        // cached point. Instead use playbin's inactive input item. GstPlay
        // clears suburi under its lock after posting URI_LOADED. Reading its
        // URI takes that lock too, so our set cannot be overwritten. A set
        // after Pause would go to another item and silently lose the file.
        let _ = self.0.play.uri();
        self.0.pipeline.set_property("suburi", Some(uri.as_str()));
        subtitles.attached(uri, self.0.playback.attempt());
        if restoring {
            // Establish the branch now and restore its stream at preroll.
            self.set_subtitle_visibility(true);
            self.render_subtitles(true);
        } else {
            subtitles
                .pending_track
                .replace(Some(PendingSubtitleApplication::External(pending)));
        }
    }

    /// Selects the pending subtitle once its stream is listed. A sidecar that
    /// is still unmatched in a MediaInfo update (`report_unmatched`) gets one
    /// not-selected warning. The pending state stays, so a later update can match it.
    pub(super) fn apply_pending_subtitle_application(
        &self,
        info: &gst_play::PlayMediaInfo,
        report_unmatched: bool,
    ) {
        if !self.loading() && self.0.playback.hold_tracks() {
            return;
        }
        let Some(pending) = self.0.subtitles.pending_track.borrow().clone() else {
            return;
        };
        if !subtitle_streams_listed(self.state(), gst_play::Play::video_streams(info).len()) {
            return;
        }
        match pending {
            PendingSubtitleApplication::Default => {
                let default_track = gst_play::Play::subtitle_streams(info)
                    .first()
                    .map(|stream| stream.stream_id());
                if self.request_listed_track(default_track.as_deref()) {
                    self.0.subtitles.pending_track.borrow_mut().take();
                }
            }
            PendingSubtitleApplication::Embedded(id) => {
                if self.lists_subtitle(&id) && self.request_listed_track(Some(&id)) {
                    self.0.subtitles.pending_track.borrow_mut().take();
                }
            }
            PendingSubtitleApplication::External(expected) => {
                let external = gst_play::Play::subtitle_streams(info)
                    .into_iter()
                    .find(|stream| expected.stream().matches(&stream.stream_id()));
                if external
                    .is_some_and(|stream| self.request_listed_track(Some(&stream.stream_id())))
                {
                    self.0.subtitles.pending_track.borrow_mut().take();
                } else {
                    // The default embedded stream can still be feeding the
                    // renderer even when GstPlay reports no enabled track.
                    if !self.0.subtitles.enabled.get() {
                        self.render_subtitles(false);
                    }
                    if report_unmatched && self.take_unmatched_report() {
                        self.emit(PlayerEvent::ExternalSubtitleNotSelected);
                    }
                }
            }
        }
    }

    /// Marks the pending external sidecar as reported. Returns true only the
    /// first time for that sidecar.
    fn take_unmatched_report(&self) -> bool {
        let mut pending = self.0.subtitles.pending_track.borrow_mut();
        match pending.as_mut() {
            Some(PendingSubtitleApplication::External(expected)) => expected.unmatched_report_due(),
            _ => false,
        }
    }

    /// Use only with an ID from this input's stream list. GstPlay stores
    /// the ID before sending SELECT_STREAMS. With text disabled the event
    /// can be unchanged (reported as false) until enabling sends the ID.
    /// Acceptance is not a guarantee that a cue has been rendered.
    fn request_listed_track(&self, id: Option<&str>) -> bool {
        if id.is_some() && self.selected_subtitle_id().as_deref() == id {
            return true;
        }
        if self.0.play.set_subtitle_track_id(id).is_err() && self.0.subtitles.enabled.get() {
            return false;
        }
        self.set_subtitle_visibility(true);
        true
    }

    pub(super) fn current_subtitle_choice(&self) -> SubtitleChoice {
        self.0
            .subtitles
            .active_source(self.selected_subtitle_id().as_deref())
    }

    // Stop can discard GstPlay's selected ID before Play rebuilds the input.
    // Preserve the embedded selection independently of the attached URI.
    pub(super) fn hold_embedded_selection(&self) {
        if self.0.subtitles.requests.waiting()
            || self.0.subtitles.attached_uri.borrow().is_none()
            || self.0.tracks.borrow().held_subtitle().is_some()
        {
            return;
        }
        if let Some(id) = self.selected_subtitle_id()
            && self.0.subtitles.active_source(Some(&id)) == SubtitleChoice::Default
        {
            self.0.tracks.borrow_mut().keep_subtitle(&id);
        }
    }

    pub(super) fn stopped_subtitle_choice(&self) -> SubtitleChoice {
        let held = self.0.tracks.borrow().held_subtitle();
        match held {
            Some(Some(id)) => self.0.subtitles.source_for_track(Some(&id)),
            Some(None) => SubtitleChoice::Off,
            None => self.current_subtitle_choice(),
        }
    }

    pub fn external_subtitle_uri(&self) -> Option<String> {
        self.0.subtitles.attached_uri.borrow().clone()
    }

    /// Whether a late subtitle result can be applied without interrupting an
    /// initial resume, managed seek, frame step, or initial preroll transition.
    pub fn can_apply_deferred_subtitle(&self) -> bool {
        self.playback().ready_for_choices()
    }

    pub(super) fn warn_unreadable_sidecar(&self) {
        self.emit(PlayerEvent::Warning(
            EXTERNAL_SUBTITLE_UNREADABLE.to_owned(),
        ));
    }

    // Preserve every other playbin flag. Only change the renderer when
    // suppressing an unmatched sidecar or restoring a valid selection.
    fn render_subtitles(&self, enabled: bool) {
        let pipeline = &self.0.pipeline;
        let Some(flags) = pipeline
            .find_property("flags")
            .and_then(|p| glib::FlagsClass::with_type(p.value_type()))
        else {
            return;
        };
        let value = pipeline.property_value("flags");
        if flags.is_set_by_nick(&value, "text") == enabled {
            return;
        }
        let changed = if enabled {
            flags.set_by_nick(value, "text")
        } else {
            flags.unset_by_nick(value, "text")
        };
        if let Ok(value) = changed {
            pipeline.set_property_from_value("flags", &value);
        }
    }

    fn set_subtitle_visibility(&self, enabled: bool) {
        if self.0.subtitles.enabled.replace(enabled) != enabled {
            if enabled {
                self.render_subtitles(true);
            }
            self.0.play.set_subtitle_track_enabled(enabled);
        }
    }

    /// Keep the visible menu for the duration of an input replacement.
    pub(super) fn switchable_tracks(&self) -> Option<Rc<[glib::GString]>> {
        let info = self.0.play.media_info()?;
        let tracks: Rc<[_]> = gst_play::Play::subtitle_streams(&info)
            .into_iter()
            .map(|track| track.stream_id())
            .chain(self.detached_sidecar().map(|file| file.stream_id.into()))
            .collect();
        (!tracks.is_empty() && !gst_play::Play::video_streams(&info).is_empty()).then_some(tracks)
    }

    pub(super) fn restore_subtitle_selection(&self, id: String) {
        if !self.lists_subtitle(&id) || !self.request_listed_track(Some(&id)) {
            // A file gets its own warning once the streams are listed.
            let sidecar = self
                .external_subtitle_uri()
                .filter(|uri| SidecarStream::of(uri).matches(&id));
            let warn = sidecar.is_none();
            if !self.0.subtitles.requests.waiting() {
                // The replacement graph may list its text streams late.
                // Retry here without starting another visibility reload.
                *self.0.subtitles.pending_track.borrow_mut() = Some(match sidecar {
                    Some(uri) => PendingSubtitleApplication::External(ExpectedSidecar::new(&uri)),
                    None => PendingSubtitleApplication::Embedded(id),
                });
            }
            self.set_subtitle_visibility(false);
            if !warn {
                return;
            }
            self.emit(PlayerEvent::Warning(
                "The selected subtitle track is unavailable.".to_owned(),
            ));
        }
    }
}

/// Whether a MediaInfo update lists the streams that a pending subtitle choice
/// needs. Until it does, the choice waits without judging it.
fn subtitle_streams_listed(state: PlayerState, video_streams: usize) -> bool {
    matches!(state, PlayerState::Paused | PlayerState::Playing) && video_streams > 0
}
