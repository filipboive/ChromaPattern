// SPDX-License-Identifier: GPL-3.0-or-later
//! GTK-main-thread playback backend built on GstPlay.

use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    sync::atomic::{AtomicU64, Ordering},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

mod caption_clip;
mod decode;
mod diagnosis;
mod load;
mod native_seek;
mod output;
mod paint;
mod playback;
mod position;
mod release;
mod scrub;
mod standstill;
mod startup;
mod stepper;
mod subtitles;
mod title;
mod trace;
mod tracks;
mod transport;
mod video_geometry;
mod volume;
mod watchdog;
pub use decode::{SeekRecovery, VideoPipeline, protect_video_decoders};
use diagnosis::Diagnosis;
pub use load::SubtitleChoice;
use load::{LoadPhase, LoadRequest};
use native_seek::NativeSeeks;
#[cfg(target_os = "linux")]
pub use output::prepare_first_window;
use paint::after_picture_paint;
use playback::{Command, Playback};
pub use release::finish_releases;
use scrub::{Drag, Preview};
use standstill::Standstill;
use stepper::{FrameTiming, StepAction, StepPhase, StepRecovery, Stepper, step_debug};
use subtitles::Subtitles;
pub use subtitles::{EXTERNAL_SUBTITLE_NOT_SELECTED, external_subtitle_readable};
pub use tracks::AudioTrack;
use tracks::{AudioSelection, Tracks, audio_tracks, stream_index, stream_title};
pub use transport::PlayerState;
use transport::TransportIntent;
pub use video_geometry::VideoGeometryHint;
use volume::Volume;

/// Whether a URI names a file on this computer. Reopening one to recover, or
/// to change its subtitles, is quick and gives the same video.
pub fn is_local_file(uri: &str) -> bool {
    uri.starts_with("file:")
}

static NEXT_PLAYER_ID: AtomicU64 = AtomicU64::new(1);

/// Tells players apart. Never used again, even after its player is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PlayerId(u64);
static GST_READY: Mutex<bool> = Mutex::new(false);

fn initialize_gstreamer() -> Result<(), glib::Error> {
    let mut ready = GST_READY.lock().unwrap_or_else(|error| error.into_inner());
    if !*ready {
        gst::init()?;
        *ready = true;
    }
    Ok(())
}

/// Whether GStreamer has started. Does not wait for a start in progress.
#[cfg(target_os = "linux")]
fn gstreamer_ready() -> bool {
    GST_READY.try_lock().is_ok_and(|ready| *ready)
}

/// Start GStreamer's plugin registry initialization while GTK starts up.
/// Player construction uses the same lock and still reports initialization
/// errors through its existing result path if this best-effort attempt fails.
pub fn warm_registry_async() {
    let _ = thread::Builder::new()
        .name("showtime-gst-registry".into())
        .spawn(|| {
            let _ = initialize_gstreamer();
        });
}

pub const SUPPORTED_RATES: [f64; 5] = [0.5, 1.0, 1.25, 1.5, 2.0];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaSnapshot {
    pub id: u64,
    pub uri: String,
    pub title: Option<String>,
    pub duration: Option<gst::ClockTime>,
    pub ready: bool,
    pub seekable: bool,
}

use glib::ControlFlow;
use gst::prelude::*;
use gst_play::prelude::*;
use gtk::gdk::prelude::PaintableExt;
use gtk::prelude::*;

use crate::chapters::{self, Chapter};

use gstreamer as gst;
use gstreamer_play as gst_play;
use gtk::gdk;

/// Metadata from a single stream listing. A sidecar appears in that listing
/// too, but its language comes from discovery, not the subtitle decoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleTrack {
    pub id: String,
    pub title: Option<String>,
    pub language: Option<String>,
    pub external_uri: Option<String>,
}

#[derive(Clone, Debug)]
pub struct MissingPlugin {
    pub description: String,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub enum PlayerEvent {
    MediaInvalidated,
    UriLoaded(String),
    State(PlayerState),
    /// Playback stands still because its file does not arrive, or no longer
    /// does. The state stays Playing, and playback goes on by itself.
    Stalled(bool),
    Duration,
    Position(Option<gst::ClockTime>),
    SeekDone(Option<gst::ClockTime>),
    VideoGeometryHint {
        load_id: u64,
        hint: VideoGeometryHint,
    },
    /// Another audio track plays now, and not because of a click.
    AudioTrack(String),
    /// The title in the file, ahead of MediaInfo. Not sent if it has none.
    Title(String),
    MediaInfo {
        title: Option<String>,
        audio_tracks: Vec<AudioTrack>,
        subtitle_tracks: Vec<SubtitleTrack>,
        video_size: Option<(i32, i32)>,
        video_pixel_aspect_ratio: Option<(i32, i32)>,
        selected_audio_track: Option<u32>,
        selected_subtitle_track: Option<u32>,
    },
    RateChanged(f64),
    FrameStepped(gst::ClockTime),
    /// A frame key or queued batch had no video sample to step from.
    FrameStepUnavailable,
    EndOfStream,
    Chapters {
        uri: String,
        chapters: Rc<[Chapter]>,
    },
    Warning(String),
    /// A sidecar the user asked for is still unmatched in MediaInfo. Sent at
    /// most once per pending sidecar, and shown to the user.
    ExternalSubtitleNotSelected,
    Error {
        message: String,
        technical_details: String,
    },
    MissingPlugins {
        items: Vec<MissingPlugin>,
        error: bool,
    },
    VolumeChanged(f64),
}

#[derive(Debug)]
pub enum PlayerError {
    Initialization(glib::Error),
    MissingPaintableSink,
    CreatePaintableSink,
}

impl std::fmt::Display for PlayerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Initialization(error) => write!(f, "Could not initialize GStreamer: {error}"),
            Self::MissingPaintableSink => f.write_str("GStreamer gtk4paintablesink is missing"),
            Self::CreatePaintableSink => f.write_str("Could not create gtk4paintablesink"),
        }
    }
}

impl std::error::Error for PlayerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Initialization(error) => Some(error),
            _ => None,
        }
    }
}

type EventCallback = Rc<dyn Fn(&PlayerEvent)>;

/// Cloneable handle to one GTK-thread-confined GstPlay instance.
#[derive(Clone)]
pub struct Player(Rc<Inner>);

struct Inner {
    id: PlayerId,
    play: gst_play::Play,
    pipeline: gst::Element,
    sink: gst::Element,
    paintable: gdk::Paintable,
    picture: glib::WeakRef<gtk::Picture>,
    callbacks: RefCell<Vec<EventCallback>>,
    play_bus: gst::Bus,
    play_bus_watch: RefCell<Option<gst::bus::BusWatchGuard>>,
    pipeline_bus: gst::Bus,
    pipeline_bus_handler: RefCell<Option<glib::SignalHandlerId>>,
    pipeline_sync_error_handler: RefCell<Option<glib::SignalHandlerId>>,
    pipeline_sender: async_channel::Sender<(u64, Option<String>, gst::Message)>,
    pipeline_messages: async_channel::Receiver<(u64, Option<String>, gst::Message)>,
    playback: Playback,
    diagnosis: Diagnosis,
    stepper: RefCell<Stepper>,
    drag: Drag,
    seek_recovery: SeekRecovery,
    native_seeks: NativeSeeks,
    step_replies: stepper::SeekReplies,
    step_target: stepper::Awaited,
    standstill: Standstill,
    rotation: Cell<i32>,
    looping: Cell<bool>,
    volume: Volume,
    tracks: RefCell<Tracks>,
    subtitles: Subtitles,
    // Keep this field last. See `release::Native`.
    _native: release::Native,
}

impl Player {
    pub fn new(picture: &gtk::Picture) -> Result<Self, PlayerError> {
        initialize_gstreamer().map_err(PlayerError::Initialization)?;
        if gst::ElementFactory::find("gtk4paintablesink").is_none() {
            return Err(PlayerError::MissingPaintableSink);
        }
        let sink = gst::ElementFactory::make("gtk4paintablesink")
            .build()
            .map_err(|_| PlayerError::CreatePaintableSink)?;
        let step_target = stepper::Awaited::default();
        stepper::hide_step_searches(&sink, step_target.clone());
        let paintable: gdk::Paintable = sink.property("paintable");
        picture.set_paintable(Some(&paintable));

        let render_sink = output::render_sink(&sink, &paintable);
        let renderer = gst_play::PlayVideoOverlayVideoRenderer::with_sink(&render_sink);
        let play = gst_play::Play::new(Some(renderer));
        let pipeline = play.pipeline();
        let seek_recovery = protect_video_decoders(&pipeline, VideoPipeline::Playback);
        caption_clip::watch(&pipeline);
        title::announce(&pipeline);
        let mut stepper = Stepper::default();
        stepper.set_times(seek_recovery.times());
        let play_bus = play.message_bus();
        let pipeline_bus = pipeline.bus().expect("GstPlay pipeline must have a bus");
        let (pipeline_sender, pipeline_messages) = async_channel::unbounded();

        let native = release::Native::new(&play, &pipeline, &sink, &paintable);
        let load_id = Arc::new(AtomicU64::new(0));
        let player = Self(Rc::new_cyclic(|weak: &Weak<Inner>| {
            let weak = weak.clone();
            let volume = Volume::new(&play, &pipeline, load_id.clone(), move |level| {
                if let Some(inner) = weak.upgrade() {
                    Player(inner).emit(PlayerEvent::VolumeChanged(level));
                }
            });
            Inner {
                id: PlayerId(NEXT_PLAYER_ID.fetch_add(1, Ordering::Relaxed)),
                play,
                seek_recovery,
                step_target,
                pipeline,
                sink,
                paintable,
                picture: picture.downgrade(),
                callbacks: RefCell::new(Vec::new()),
                play_bus,
                play_bus_watch: RefCell::new(None),
                pipeline_bus,
                pipeline_bus_handler: RefCell::new(None),
                pipeline_sync_error_handler: RefCell::new(None),
                pipeline_sender,
                pipeline_messages,
                diagnosis: Diagnosis::new(load_id.clone()),
                playback: Playback::new(load_id),
                stepper: RefCell::new(stepper),
                drag: Drag::default(),
                native_seeks: NativeSeeks::default(),
                step_replies: stepper::SeekReplies::default(),
                standstill: Standstill::default(),
                rotation: Cell::new(0),
                looping: Cell::new(false),
                volume,
                tracks: RefCell::default(),
                subtitles: Subtitles::default(),
                _native: native,
            }
        }));
        player.install_watches();
        Ok(player)
    }

    pub fn connect_event(&self, callback: impl Fn(&PlayerEvent) + 'static) {
        self.0.callbacks.borrow_mut().push(Rc::new(callback));
    }

    pub fn paintable(&self) -> gdk::Paintable {
        self.0.paintable.clone()
    }
    pub fn id(&self) -> PlayerId {
        self.0.id
    }
    /// Set the Pango font description used by GStreamer's subtitle renderer.
    pub fn set_subtitle_font_desc(&self, font_desc: Option<&str>) {
        if self
            .0
            .pipeline
            .find_property("subtitle-font-desc")
            .is_some()
        {
            self.0
                .pipeline
                .set_property("subtitle-font-desc", font_desc);
        }
    }
    pub fn volume(&self) -> f64 {
        self.0.volume.level()
    }
    pub fn position(&self) -> Option<gst::ClockTime> {
        self.playback().position()
    }

    /// A position belonging to the current successfully prepared media.
    /// The native GstPlay position cache is not suitable for this purpose:
    /// it may still contain the previous URI's position during a new load.
    pub fn history_position(&self) -> Option<gst::ClockTime> {
        self.0
            .playback
            .history_position(|| self.current_history_position())
    }

    /// Compare two players showing the same file by confirmed activity.
    /// Restoring a paused file and changing speed alone do not count.
    pub fn last_playback_activity(&self) -> Option<Instant> {
        self.0.playback.last_activity()
    }

    fn current_history_position(&self) -> Option<gst::ClockTime> {
        let stepper = self.0.stepper.borrow();
        if stepper.holds_position() {
            return stepper.stable_position();
        }
        drop(stepper);
        self.0.pipeline.query_position::<gst::ClockTime>()
    }

    pub fn duration(&self) -> Option<gst::ClockTime> {
        self.playback().duration()
    }

    pub fn rate(&self) -> f64 {
        self.0.playback.rate()
    }
    pub fn media_snapshot(&self) -> Option<MediaSnapshot> {
        self.0.playback.snapshot()
    }
    pub fn selected_audio_track(&self) -> Option<u32> {
        let selected = self.0.play.current_audio_track()?.stream_id();
        let streams = gst_play::Play::audio_streams(&self.0.play.media_info()?);
        stream_index(&selected, streams.iter().map(|stream| stream.stream_id()))
    }
    pub fn state(&self) -> PlayerState {
        self.0.playback.state()
    }

    /// Start loading immediately while an external subtitle search runs.
    /// The player acknowledges the URI but waits to start preroll until
    /// `finish_subtitle_discovery` supplies a choice.
    pub fn open_discovering(
        &self,
        uri: &str,
        resume_at: Option<gst::ClockTime>,
        autoplay: bool,
    ) -> u64 {
        self.open_mode(uri, resume_at, autoplay, None)
    }

    /// Opt in to a single provisional size for this open before preroll.
    /// The normal media information path is independent of this request.
    pub fn request_video_geometry_hint(&self, id: u64) {
        self.0.playback.request_geometry(id);
    }

    /// GstPlay can only seek after preroll, which shows the start of the file.
    /// Leave the video empty, as it is between files, until the load completes
    /// at its saved position or fails.
    fn hide_picture(&self) {
        if let Some(picture) = self.0.picture.upgrade() {
            picture.set_paintable(None::<&gdk::Paintable>);
        }
    }

    fn restore_picture(&self) {
        if let Some(picture) = self.0.picture.upgrade()
            && picture.paintable().as_ref() != Some(&self.0.paintable)
        {
            picture.set_paintable(Some(&self.0.paintable));
        }
    }

    fn has_picture(&self) -> bool {
        self.0
            .sink
            .property::<Option<gst::Sample>>("last-sample")
            .is_some()
    }

    /// True until a new video can be shown at the position it starts from.
    pub fn loading(&self) -> bool {
        self.0.playback.loading()
    }

    pub fn has_media(&self) -> bool {
        self.0.playback.has_media()
    }

    /// What it does now, or will do once the file is loaded.
    pub fn wants_to_play(&self) -> bool {
        self.0.playback.intent() == TransportIntent::Play
    }

    pub fn toggle_playback(&self) {
        if self.wants_to_play() {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn play_from_start(&self) {
        self.playback().command(Command::PlayAgain);
    }

    pub fn play(&self) {
        self.playback().command(Command::Play);
    }

    // The stepper stays borrowed while the closures read the last sample and
    // the media info. Reading them calls no handler of ours.
    fn step_recovery(&self) -> Option<StepRecovery> {
        self.0.stepper.borrow().pending_recovery(
            || frame_position(&self.0.sink),
            || self.accepts_managed_requests(),
        )
    }

    pub fn pause(&self) {
        self.playback().command(Command::Pause);
    }

    /// End this window's playback even if a GTK callback still owns a handle.
    /// Unlike a user Stop, closing never prepares the input for a later Play.
    /// If running, keep the native player alive until Stop has completed.
    /// Disposing GstPlay mid-transition can deadlock its streaming thread.
    pub fn shutdown(&self) -> Option<impl Future<Output = ()> + 'static> {
        self.playback().shutdown()
    }

    pub fn stop(&self) {
        self.playback().stop();
    }

    /// Returns false, and changes nothing, when GstPlay cannot seek the media,
    /// or while a load has yet to describe it. On the way to a saved position
    /// the seek replaces that position and keeps the Play or Pause intent.
    pub fn seek(&self, position: gst::ClockTime) -> bool {
        self.playback().seek(position, false)
    }

    /// Pause the native transport temporarily without changing what the user
    /// wants to happen when the drag ends. Never interrupt a load or Stop.
    pub fn scrub(&self, position: gst::ClockTime) -> bool {
        self.playback().seek(position, true)
    }

    fn reset_steps(&self) {
        self.0.seek_recovery.cancel();
        self.0.drag.reset();
        self.0.stepper.borrow_mut().reset();
    }

    /// A click by itself never requests an approximate seek.
    pub fn drag_scrub(&self, target: gst::ClockTime, previous: Option<gst::ClockTime>) -> bool {
        let seeking = self.0.playback.seeking();
        let can_start = || self.can_start_scrub(previous);
        let act = self
            .0
            .drag
            .moved(previous, target, seeking, can_start, self);
        let Some(act) = act else {
            return self.scrub(target);
        };
        self.playback().begin_drag(target);
        self.carry_out_drag(act);
        true
    }

    fn can_start_scrub(&self, previous: Option<gst::ClockTime>) -> bool {
        self.0.playback.accepts_preview(previous)
            && !self.0.stepper.borrow().busy()
            && self.0.play.rate() == 1.0
            && self.media_seekable() == Some(true)
            && self.0.play.current_video_track().is_some()
            && self.0.playback.local()
    }

    pub fn settle_scrub(&self) {
        self.carry_out_drag(self.0.drag.release());
    }

    /// Returns false if no preview is in the way of a new command.
    fn finish_preview(&self, intent: Option<TransportIntent>) -> bool {
        let Some(act) = self.0.drag.finish(intent) else {
            return false;
        };
        self.carry_out_drag(act);
        true
    }

    fn scrub_async_done(&self, message: gst::Seqnum) {
        let destination = self.0.playback.destination();
        self.carry_out_drag(self.0.drag.async_done(message, destination, self));
    }

    fn carry_out_drag(&self, act: scrub::Act) {
        match act {
            scrub::Act::Wait => {}
            scrub::Act::Show(preview) => self.show_preview(preview),
            scrub::Act::Repeat(target) => self.playback().submit_position(target),
            scrub::Act::Land { resume } => self.playback().land_drag(resume),
            scrub::Act::Hold(delay) => {
                let revision = self.transport_revision();
                let weak = Rc::downgrade(&self.0);
                glib::timeout_add_local_once(delay, move || {
                    if let Some(inner) = weak.upgrade()
                        && inner.playback.revision() == revision
                    {
                        let act = inner.drag.refine();
                        Player(inner).carry_out_drag(act);
                    }
                });
            }
        }
    }

    fn show_preview(&self, preview: Preview) {
        let seq = gst::Seqnum::next();
        let event = self.0.drag.prepare(preview, seq, &self.0.sink);
        let accepted = event.is_some_and(|event| {
            if event.type_() != gst::EventType::Seek {
                return self.0.pipeline.send_event(event);
            }
            // Without an answer yet this is one more preview that is late.
            // PREVIEW_LIMIT ends it, also if the pipeline still rejects it.
            self.0
                .native_seeks
                .send(&self.0.pipeline, event, |_| {})
                .unwrap_or(true)
        });
        if !accepted {
            return self.carry_out_drag(self.0.drag.rejected());
        }
        self.0.drag.sent(preview, seq);
        let weak = Rc::downgrade(&self.0);
        glib::timeout_add_local_once(scrub::PREVIEW_LIMIT, move || {
            if let Some(inner) = weak.upgrade() {
                let act = inner.drag.expire(seq);
                Player(inner).carry_out_drag(act);
            }
        });
    }

    pub fn can_resume_scrub(&self) -> bool {
        self.0.playback.resumes()
    }

    /// A flushing seek can still be preparing a paused frame when the
    /// inactivity timer fires. Check without blocking the UI thread.
    pub fn scrub_preroll_pending(&self) -> bool {
        self.0.playback.seeking()
            && (self.0.drag.active()
                || self.0.pipeline.state(gst::ClockTime::ZERO).2 == gst::State::Paused)
    }

    /// Let the final scrub frame reach GTK before advancing playback.
    /// The caller keeps its original deadline even if the window stops painting.
    pub fn after_scrub_paint(&self, limit: Duration, resume: impl Fn() + 'static) {
        if self.can_resume_scrub()
            && let Some(picture) = self
                .0
                .picture
                .upgrade()
                .filter(|picture| picture.is_mapped())
        {
            after_picture_paint(&picture, limit, Duration::ZERO, resume);
        }
    }

    /// A later Pause or Stop (including over MPRIS) wins over the drag timer.
    pub fn finish_scrub(&self) {
        if self.can_resume_scrub() {
            self.play();
        }
    }

    /// GstPlay can coalesce several jumps before publishing a position.
    /// Base the next navigation command on the most recent destination,
    /// without exposing an unconfirmed seek to the timeline or history.
    pub fn seek_origin(&self) -> Option<gst::ClockTime> {
        self.playback().seek_origin()
    }

    /// Whether a jump has yet to land.
    pub fn seeking(&self) -> bool {
        self.0.playback.seeking()
    }

    pub fn skip_seconds(&self, seconds: i64) {
        self.playback().skip_seconds(seconds);
    }

    pub fn set_rate(&self, rate: f64) {
        self.playback().set_rate(rate);
    }

    /// Whether a managed seek or rate change may be sent now. Callers check
    /// this before any other side effect, so a withheld request leaves the
    /// resume watchdog and the frame stepper alone.
    fn accepts_managed_requests(&self) -> bool {
        managed_request_allowed(self.media_seekable())
    }

    /// Whether the current media can seek. None means GstPlay has no media
    /// info, so the answer is unknown. Callers that get None do nothing to
    /// GstPlay's rate.
    pub fn media_seekable(&self) -> Option<bool> {
        self.playback().seekable()
    }

    pub fn set_volume(&self, volume: f64) {
        self.0.volume.set(volume);
    }
    pub fn adjust_volume(&self, delta: f64) {
        self.0.volume.adjust(delta);
    }
    pub fn toggle_mute(&self) {
        self.0.volume.toggle_mute();
    }
    pub fn set_looping(&self, looping: bool) {
        self.0.looping.set(looping);
    }

    fn apply_held_tracks(&self) {
        if self.0.playback.hold_tracks() {
            return;
        }
        // Preroll can finish before GstPlay reports every stream. Only a
        // successful selection consumes a held ID. A new open clears both.
        let (audio, text) = {
            let tracks = self.0.tracks.borrow();
            (tracks.held_audio(), tracks.held_subtitle())
        };
        if let Some(id) = audio {
            self.select_audio_id(&id);
        } else {
            self.apply_default_audio();
        }
        if let Some(id) = text {
            self.select_subtitle_id(id.as_deref());
        }
    }

    /// The open menu can still describe an earlier stream collection. Only
    /// apply the exact stream the user saw, even if its position changed.
    pub fn select_audio_id(&self, id: &str) -> bool {
        if self.0.playback.closed() {
            return false;
        }
        if self.0.playback.hold_tracks() {
            return self.0.tracks.borrow_mut().hold_audio(id);
        }
        let Some(uri) = self.0.playback.active_uri() else {
            return false;
        };
        if self.apply_audio_id(id).is_none() {
            return false;
        }
        self.0.tracks.borrow_mut().choose_audio(uri, id);
        true
    }

    fn apply_audio_id(&self, id: &str) -> Option<AudioSelection> {
        if !self.0.play.media_info().is_some_and(|info| {
            gst_play::Play::audio_streams(&info)
                .iter()
                .any(|stream| stream.stream_id() == id)
        }) {
            return None;
        }
        // GstPlay reports failure when the requested track is already selected.
        if self
            .0
            .play
            .current_audio_track()
            .is_some_and(|current| current.stream_id() == id)
        {
            return Some(AudioSelection::AlreadySelected);
        }
        self.0.play.set_audio_track_id(Some(id)).ok()?;
        Some(AudioSelection::Switched)
    }

    /// Lets the caller name the audio track of the video that was opened last,
    /// once its tracks are known. This never delays playback. A pick by the
    /// user, before or after, and the next open end it.
    pub fn prefer_audio(
        &self,
        preference: impl Fn(&[AudioTrack], Option<&str>) -> Option<String> + 'static,
    ) {
        if self.0.playback.closed() {
            return;
        }
        self.0.tracks.borrow_mut().prefer_audio(Rc::new(preference));
        self.apply_default_audio();
    }

    fn apply_preferred_audio(&self) -> Option<AudioSelection> {
        let (preference, default) = {
            let tracks = self.0.tracks.borrow();
            (tracks.preferred_audio(), tracks.file_default())
        };
        let preference = preference?;
        let uri = self.0.playback.active_uri()?;
        let info = self.0.play.media_info()?;
        let id = preference(&audio_tracks(&info), default.as_deref())?;
        self.switch_audio(&id, |tracks| tracks.choose_audio(uri, &id))
    }

    /// MediaInfo does not always follow a switch, so report one that nobody
    /// clicked. Behind a held picture the old menu stays until the end.
    fn switch_audio(&self, id: &str, taken: impl FnOnce(&mut Tracks)) -> Option<AudioSelection> {
        let selected = self.apply_audio_id(id)?;
        taken(&mut self.0.tracks.borrow_mut());
        if selected == AudioSelection::Switched && !self.switching_subtitles() {
            self.emit(PlayerEvent::AudioTrack(id.to_owned()));
        }
        Some(selected)
    }

    // The pipeline and GstPlay buses can deliver their collections in
    // either order. Wait for a matching ID on this input and an idle transport.
    fn apply_default_audio(&self) {
        if self.can_apply_deferred_subtitle() && self.apply_preferred_audio().is_none() {
            self.select_file_default();
        }
    }

    fn select_file_default(&self) -> Option<AudioSelection> {
        let id = self.0.tracks.borrow().default_audio()?;
        self.switch_audio(&id, Tracks::default_audio_taken)
    }

    /// Before the first seek, so that the video starts with this track.
    fn restore_audio_track(&self) -> Option<AudioSelection> {
        let held = self.0.tracks.borrow().held_audio();
        if let Some(id) = held {
            let uri = self.0.playback.active_uri()?;
            return self.switch_audio(&id, |tracks| tracks.choose_audio(uri, &id));
        }
        if let Some(selected) = self.apply_preferred_audio() {
            return Some(selected);
        }
        let chosen = self.0.tracks.borrow().audio_to_restore();
        let Some(id) = chosen else {
            return self.select_file_default();
        };
        let selected = self.apply_audio_id(&id);
        if selected.is_none() {
            self.0.tracks.borrow_mut().retry_audio(id);
        }
        selected
    }

    /// A settled pipeline may have prerolled on a GAP instead of a picture.
    /// During a seek, preroll or another step, wait for the new sample.
    pub fn frame_step_available(&self) -> bool {
        let sample = frame_position(&self.0.sink);
        self.playback().can_step(sample.is_some())
    }

    /// Return whether the frame key was accepted for stepping. An early
    /// key still pauses an autoplay load, but must not activate a stopped one.
    pub fn step_frame(&self, forward: bool) -> bool {
        self.playback().step(forward)
    }

    /// Check the sink's current frame in stream time. A flushing seek may
    /// clip the start of the buffer to the requested position.
    pub fn frame_contains(&self, target: gst::ClockTime) -> bool {
        frame_snapshot(&self.0.sink).is_some_and(|(frame, _)| {
            frame.position == target
                || (frame.position < target && frame.end.is_some_and(|end| target < end))
        })
    }

    pub fn frame_step_pending(&self) -> bool {
        self.0.playback.seeking() || self.0.stepper.borrow().busy()
    }

    pub fn rotate_left(&self) {
        let next = match self.0.rotation.get() {
            0 | 1 => 4,
            5 => 8,
            value => value - 1,
        };
        self.set_rotation(next);
    }
    pub fn rotate_right(&self) {
        let next = match self.0.rotation.get() {
            0 => 2,
            4 => 1,
            8 => 5,
            value => value + 1,
        };
        self.set_rotation(next);
    }

    /// The GTK paintable starts in automatic mode. An explicit rotation
    /// replaces the stream orientation.
    pub fn rotation_override(&self) -> Option<gstreamer_video::VideoOrientationMethod> {
        use gstreamer_video::VideoOrientationMethod as Orientation;
        match self.0.rotation.get() {
            1 => Some(Orientation::Identity),
            2 => Some(Orientation::_90r),
            3 => Some(Orientation::_180),
            4 => Some(Orientation::_90l),
            _ => None,
        }
    }

    pub fn video_aspect_ratio(&self) -> Option<f64> {
        let aspect = self.0.paintable.intrinsic_aspect_ratio();
        (aspect.is_finite() && aspect > 0.0).then_some(aspect)
    }
    fn set_rotation(&self, rotation: i32) {
        self.0.rotation.set(rotation);
        if let Some(spec) = self.0.paintable.find_property("orientation")
            && let Some(class) = glib::EnumClass::with_type(spec.value_type())
            && let Some(value) = class.value(rotation)
        {
            self.0
                .paintable
                .set_property("orientation", value.to_value(&class));
        }
    }

    fn emit(&self, event: PlayerEvent) {
        let callbacks = self.0.callbacks.borrow().clone();
        for callback in callbacks {
            callback(&event);
        }
    }

    fn install_watches(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.paintable.connect_invalidate_contents(move |_| {
            if let Some(inner) = weak.upgrade()
                && !inner.playback.loading()
            {
                Player(inner).restore_picture();
            }
        });

        let weak = Rc::downgrade(&self.0);
        let play_watch = self
            .0
            .play_bus
            .add_watch_local(move |_bus, message| {
                if let Some(inner) = weak.upgrade() {
                    Player(inner).on_play_message(message);
                }
                ControlFlow::Continue
            })
            .expect("could not watch GstPlay message bus");
        *self.0.play_bus_watch.borrow_mut() = Some(play_watch);

        // GstPlay owns a watch on its pipeline bus on a private context. Add a
        // signal handler to that watch, then hand the messages we need
        // to a lightweight queue consumed on GTK's thread.
        let sender = self.0.pipeline_sender.clone();
        let epoch = self.0.playback.epoch();
        let pipeline = self.0.pipeline.clone();
        let native_seeks = self.0.native_seeks.clone();
        let pipeline_handler =
            self.0
                .pipeline_bus
                .connect_message(None, move |_bus, message: &gst::Message| {
                    native_seeks.learn_thread();
                    if matches!(
                        message.type_(),
                        gst::MessageType::Application
                            | gst::MessageType::AsyncDone
                            | gst::MessageType::StreamCollection
                            | gst::MessageType::Toc
                            | gst::MessageType::StepDone
                    ) {
                        // These messages can be queued on GstPlay's private
                        // context while a replacement URI is being installed.
                        // Capture the load epoch before handing them to GTK.
                        let message_generation = epoch();
                        let toc_uri = if message.type_() == gst::MessageType::Toc
                            && pipeline.find_property("current-uri").is_some()
                        {
                            pipeline.property::<Option<String>>("current-uri")
                        } else {
                            None
                        };
                        let _ = sender.try_send((message_generation, toc_uri, message.copy()));
                    }
                });
        *self.0.pipeline_bus_handler.borrow_mut() = Some(pipeline_handler);

        // Capture ERROR synchronously when it is posted. GstPlay can emit its
        // own generic error before its private bus watch has dispatched the
        // underlying pipeline error, so a queued GTK callback is too late for
        // the Copy Technical Details action.
        let diagnosis = self.0.diagnosis.clone();
        let pipeline = self.0.pipeline.clone();
        self.0.pipeline_bus.enable_sync_message_emission();
        let sync_error_handler =
            self.0
                .pipeline_bus
                .connect_sync_message(Some("error"), move |_bus, message| {
                    diagnosis.record(message, &pipeline);
                });
        *self.0.pipeline_sync_error_handler.borrow_mut() = Some(sync_error_handler);

        let weak = Rc::downgrade(&self.0);
        let receiver = self.0.pipeline_messages.clone();
        glib::MainContext::default().spawn_local(async move {
            while let Ok((generation, uri, message)) = receiver.recv().await {
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                Player(inner)
                    .playback()
                    .pipeline_message(generation, uri.as_deref(), &message);
            }
        });
    }

    /// Start this video only once its window is revealed and has shown it.
    pub fn defer_video_autoplay(&self, id: u64, reveal: Duration) {
        self.playback().defer_autoplay(id, reveal);
    }

    fn on_play_message(&self, message: &gst::Message) {
        if let Ok(parsed) = gst_play::PlayMessage::parse(message) {
            self.playback().message(parsed, message.seqnum());
        }
    }

    fn media_info_event(&self, info: &gst_play::PlayMediaInfo) -> PlayerEvent {
        let title = self.0.playback.title();
        let audio_tracks = audio_tracks(info);
        let subtitle_tracks = self.subtitle_tracks(info);
        self.0.tracks.borrow_mut().list(
            audio_tracks.iter().map(|track| track.id.clone()).collect(),
            subtitle_tracks
                .iter()
                .map(|track| track.id.clone())
                .collect(),
        );
        let video_stream = gst_play::Play::video_streams(info).into_iter().next();
        let video_size = video_stream.as_ref().map(|v| (v.width(), v.height()));
        let video_pixel_aspect_ratio = video_stream.map(|v| {
            let par = v.pixel_aspect_ratio();
            (par.numer(), par.denom())
        });
        // Map the live selection onto this event's lists. GstPlay's current
        // media info may already describe a different order of streams.
        let selected_audio_track = self.0.play.current_audio_track().and_then(|track| {
            stream_index(
                &track.stream_id(),
                audio_tracks.iter().map(|stream| &stream.id),
            )
        });
        let selected_subtitle_track = self
            .selected_subtitle_id()
            .and_then(|id| stream_index(&id, subtitle_tracks.iter().map(|track| &track.id)));
        PlayerEvent::MediaInfo {
            title,
            audio_tracks,
            subtitle_tracks,
            video_size,
            video_pixel_aspect_ratio,
            selected_audio_track,
            selected_subtitle_track,
        }
    }

    fn native_state(&self) -> (gst::State, gst::State) {
        let (_, current, pending) = self.0.pipeline.state(gst::ClockTime::ZERO);
        (current, pending)
    }

    /// Commands that supersede a seek or a deferred Play invalidate both
    /// the frame-step watchdog and the timeline's last drag destination.
    pub fn transport_revision(&self) -> u64 {
        self.0.playback.revision()
    }
}

impl scrub::View for Player {
    fn now(&self) -> i64 {
        glib::monotonic_time()
    }
    fn settled(&self) -> bool {
        self.native_state().1 == gst::State::VoidPending
    }
    fn paused_end(&self) -> Option<gst::ClockTime> {
        (self.native_state() == (gst::State::Paused, gst::State::VoidPending))
            .then(|| self.duration())
            .flatten()
    }
    fn frame(&self) -> Option<gst::ClockTime> {
        frame_position(&self.0.sink)
    }
    fn pipeline_position(&self) -> Option<gst::ClockTime> {
        self.0.pipeline.query_position()
    }
}

impl Inner {
    fn disconnect_watches(&self) {
        self.subtitles.finish_sidecar_preroll();
        drop(self.play_bus_watch.take());
        self.pipeline_sender.close();
        self.playback.disconnect();
        if let Some(id) = self.pipeline_bus_handler.take() {
            self.pipeline_bus.disconnect(id);
        }
        if let Some(id) = self.pipeline_sync_error_handler.take() {
            self.pipeline_bus.disconnect(id);
            self.pipeline_bus.disable_sync_message_emission();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if self.play_bus_watch.get_mut().is_some() {
            self.disconnect_watches();
            self.play_bus.set_flushing(true);
            self.play.stop();
        }
    }
}

/// Whether a managed seek or rate change is sent to GstPlay, given what
/// GstPlay knows about the media. The same answer decides whether
/// a seek is marked pending. Unknown media info (None) keeps the request.
fn managed_request_allowed(seekable: Option<bool>) -> bool {
    seekable != Some(false)
}

fn frame_position(sink: &gst::Element) -> Option<gst::ClockTime> {
    frame_snapshot(sink).map(|(frame, _)| frame.position)
}

fn frame_snapshot(sink: &gst::Element) -> Option<(FrameTiming, f64)> {
    let sample: Option<gst::Sample> = sink.property("last-sample");
    let sample = sample?;
    let segment = sample.segment()?.downcast_ref::<gst::ClockTime>()?;
    let buffer = sample.buffer()?;
    let position = segment.to_stream_time(buffer.pts()?)?;
    let end = buffer
        .duration()
        .map(|duration| position.saturating_add(duration));
    Some((FrameTiming { position, end }, segment.rate()))
}
