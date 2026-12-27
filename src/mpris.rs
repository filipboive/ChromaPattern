//! One desktop player for the whole application. The route picks a window
//! on transitions. Each call or batch then samples just that player.
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap},
    rc::Rc,
};

use gio::prelude::*;
use glib::variant::{ObjectPath, ToVariant};
use gstreamer as gst;
use gtk::prelude::{GtkApplicationExt, GtkWindowExt};

use crate::{
    player::{MediaSnapshot, Player, PlayerEvent, PlayerState, SUPPORTED_RATES},
    window::{Window, WindowEvent},
};

mod bus;
mod route;

pub(crate) use bus::Mpris;
use route::Route;

const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refresh {
    Window,
    Track,
    Transport,
    Rate,
    Volume,
    Loop,
}

#[derive(Debug, PartialEq)]
enum Delivery {
    Properties(Refresh),
    Seeked,
}

/// A background player can become the target, or the target can lose its
/// media. In both cases publish the new window even if the sender loses.
fn delivery(
    event: &PlayerEvent,
    selected: bool,
    reselect: impl FnOnce() -> bool,
) -> Option<Delivery> {
    use Delivery::Properties;

    let reconsider = |fields| {
        if reselect() {
            Some(Properties(Refresh::Window))
        } else {
            selected.then_some(Properties(fields))
        }
    };
    match event {
        PlayerEvent::State(_) => reconsider(Refresh::Transport),
        PlayerEvent::MediaInvalidated
        | PlayerEvent::UriLoaded(_)
        | PlayerEvent::Error { .. }
        | PlayerEvent::MissingPlugins { error: true, .. } => reconsider(Refresh::Track),
        PlayerEvent::MediaInfo { .. } | PlayerEvent::Duration if selected => {
            Some(Properties(Refresh::Track))
        }
        PlayerEvent::VolumeChanged(_) if selected => Some(Properties(Refresh::Volume)),
        PlayerEvent::RateChanged(_) if selected => Some(Properties(Refresh::Rate)),
        PlayerEvent::SeekDone(_) | PlayerEvent::FrameStepped(_) if selected => {
            Some(Delivery::Seeked)
        }
        _ => None,
    }
}

/// Each property is read once at dispatch, after any transient seek states.
#[derive(Default)]
struct PlayerUpdates {
    pending: BTreeSet<&'static str>,
    announced: HashMap<&'static str, glib::Variant>,
}

impl PlayerUpdates {
    /// Each field has one set of causes. A handoff replaces everything
    /// belonging to the window. State changes alone need no metadata work.
    fn request(&mut self, change: Refresh) -> bool {
        use Refresh::*;

        let mut dispatch = false;
        if matches!(change, Window | Track | Transport) {
            dispatch |= self.queue(&["PlaybackStatus", "CanPlay", "CanPause", "CanSeek"]);
        }
        if matches!(change, Window | Track) {
            dispatch |= self.queue(&["Metadata"]);
        }
        if matches!(change, Window | Rate) {
            dispatch |= self.queue(&["Rate"]);
        }
        if matches!(change, Window | Volume) {
            dispatch |= self.queue(&["Volume"]);
        }
        if change == Loop {
            dispatch |= self.queue(&["LoopStatus"]);
        }
        dispatch
    }

    /// True if the caller needs to queue a dispatch.
    fn queue(&mut self, names: &[&'static str]) -> bool {
        let empty = self.pending.is_empty();
        self.pending.extend(names);
        empty && !self.pending.is_empty()
    }

    fn take_changed(
        &mut self,
        read: impl Fn(&str) -> glib::Variant,
    ) -> HashMap<String, glib::Variant> {
        let mut changed = HashMap::new();
        for name in std::mem::take(&mut self.pending) {
            let value = read(name);
            if self.announced.get(name) != Some(&value) {
                self.announced.insert(name, value.clone());
                changed.insert(name.to_owned(), value);
            }
        }
        changed
    }

    fn resolve(&mut self, view: &PlayerView, looping: bool) -> HashMap<String, glib::Variant> {
        self.take_changed(|name| match name {
            "LoopStatus" => loop_status(looping),
            _ => view.property(name),
        })
    }
}

struct Desktop {
    app: adw::Application,
    connection: gio::DBusConnection,
    settings: gio::Settings,
    route: Route,
    fullscreen: Cell<bool>,
    updates: RefCell<PlayerUpdates>,
}

impl Desktop {
    fn new(app: &adw::Application, connection: gio::DBusConnection) -> Rc<Self> {
        let this = Rc::new(Self {
            app: app.clone(),
            connection,
            settings: gio::Settings::new("io.github.filipboive.ChromaPattern.State"),
            route: Route::default(),
            fullscreen: Cell::new(false),
            updates: RefCell::default(),
        });
        let weak = Rc::downgrade(&this);
        this.settings.connect_changed(Some("looping"), move |_, _| {
            if let Some(this) = weak.upgrade() {
                this.queue(Refresh::Loop);
            }
        });
        this
    }

    fn window_event(self: &Rc<Self>, event: WindowEvent<'_>) {
        match event {
            WindowEvent::WindowsChanged => {
                self.refresh_fullscreen();
                if self.route.refresh(&self.app) {
                    self.queue(Refresh::Window);
                }
            }
            WindowEvent::Fullscreen => self.refresh_fullscreen(),
            WindowEvent::Playback(player, event) => self.playback_event(player, event),
        }
    }

    fn playback_event(self: &Rc<Self>, player: &Player, event: &PlayerEvent) {
        let selected = self.route.id() == Some(player.id());
        match delivery(event, selected, || self.route.refresh(&self.app)) {
            Some(Delivery::Properties(change)) => self.queue(change),
            Some(Delivery::Seeked) => {
                let view = PlayerView::capture(Some(player));
                if let Some(position) = view.seeked(|| player.position()) {
                    self.announce_seeked(position);
                }
            }
            None => {}
        }
    }

    fn refresh_fullscreen(&self) {
        // Report actual fullscreen. The player's Restore action also covers
        // maximized windows. Keep these separate.
        let fullscreen = self
            .app
            .active_window()
            .is_some_and(|root| root.is_fullscreen());
        if self.fullscreen.replace(fullscreen) != fullscreen {
            self.announce_fullscreen(fullscreen);
        }
    }

    fn player_property(&self, name: &str) -> glib::Variant {
        // GetAll reads these separately. Only window properties need a
        // playback snapshot. Position alone can query the native clock.
        match name {
            "LoopStatus" => loop_status(self.settings.boolean("looping")),
            "MinimumRate" => SUPPORTED_RATES[0].to_variant(),
            "MaximumRate" => SUPPORTED_RATES[SUPPORTED_RATES.len() - 1].to_variant(),
            "CanControl" => true.to_variant(),
            "Shuffle" | "CanGoNext" | "CanGoPrevious" => false.to_variant(),
            _ => {
                let player = self.route.window().map(|window| window.player());
                let view = PlayerView::capture(player.as_ref());
                if name == "Position" {
                    view.position(|| player.as_ref()?.position()).to_variant()
                } else {
                    view.property(name)
                }
            }
        }
    }

    fn set_player_property(&self, name: &str, value: &glib::Variant) -> bool {
        if name == "LoopStatus" {
            return match value.str() {
                Some("None") => self.settings.set_boolean("looping", false).is_ok(),
                Some("Track") => self.settings.set_boolean("looping", true).is_ok(),
                _ => false,
            };
        }
        self.dispatch(|view, _| view.write(name, value))
    }

    fn handle_player_method(&self, method: &str, parameters: &glib::Variant) {
        self.dispatch(|view, player| {
            let origin = || player.seek_origin();
            view.method(method, parameters, origin)
        });
    }

    /// Validate and execute against the same window. Commands can emit
    /// events synchronously, including ones that change the route.
    fn dispatch(&self, decide: impl FnOnce(&PlayerView, &Player) -> Option<Command>) -> bool {
        let Some(window) = self.route.window() else {
            return false;
        };
        let player = window.player();
        let view = PlayerView::capture(Some(&player));
        let Some(command) = decide(&view, &player) else {
            return false;
        };
        command.apply(&window);
        true
    }

    /// A seek can produce several state and metadata updates in one turn.
    /// Publish the final values once. Seeked remains a separate event.
    fn queue(self: &Rc<Self>, change: Refresh) {
        if !self.updates.borrow_mut().request(change) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(this) = weak.upgrade() {
                let player = this.route.window().map(|window| window.player());
                this.publish(PlayerView::capture(player.as_ref()));
            }
        });
    }

    fn publish(&self, view: PlayerView) {
        let looping = self.settings.boolean("looping");
        let changed = self.updates.borrow_mut().resolve(&view, looping);
        if !changed.is_empty() {
            self.announce_player(changed);
        }
    }
}

/// The facts used by desktop controls at one instant. Loading, having a
/// track, and being ready to expose its clock are deliberately distinct.
struct PlayerView {
    has_media: bool,
    media: Option<MediaSnapshot>,
    state: PlayerState,
    rate: f64,
    volume: f64,
}

impl PlayerView {
    fn capture(player: Option<&Player>) -> Self {
        Self {
            has_media: player.is_some_and(Player::has_media),
            media: player.and_then(Player::media_snapshot),
            state: player.map_or(PlayerState::Stopped, Player::state),
            rate: player.map_or(1.0, Player::rate),
            volume: player.map_or(0.0, Player::volume),
        }
    }

    fn ready(&self) -> Option<&MediaSnapshot> {
        self.media.as_ref().filter(|media| media.ready)
    }

    fn status(&self) -> &'static str {
        match (self.ready(), self.state) {
            (None, _) | (_, PlayerState::Stopped) => "Stopped",
            (_, PlayerState::Playing) => "Playing",
            (_, PlayerState::Paused | PlayerState::Buffering) => "Paused",
        }
    }

    fn seekable_duration(&self) -> Option<gst::ClockTime> {
        let media = self.ready()?;
        media
            .duration
            .filter(|_| media.seekable && self.state != PlayerState::Stopped)
    }

    fn seeked(&self, read: impl FnOnce() -> Option<gst::ClockTime>) -> Option<i64> {
        self.ready()?;
        read().map(micros)
    }

    fn position(&self, read: impl FnOnce() -> Option<gst::ClockTime>) -> i64 {
        if self.state == PlayerState::Stopped {
            return 0;
        }
        self.seeked(read).unwrap_or_default()
    }

    fn property(&self, name: &str) -> glib::Variant {
        match name {
            "PlaybackStatus" => self.status().to_variant(),
            "Rate" => self.rate.to_variant(),
            "Metadata" => self.metadata(),
            "Volume" => self.volume.to_variant(),
            "CanPlay" | "CanPause" => self.has_media.to_variant(),
            "CanSeek" => self.seekable_duration().is_some().to_variant(),
            _ => false.to_variant(),
        }
    }

    fn metadata(&self) -> glib::Variant {
        let mut metadata = BTreeMap::<String, glib::Variant>::new();
        if let Some(media) = &self.media {
            metadata.insert(
                "mpris:trackid".into(),
                track_object_path(media.id).to_variant(),
            );
            metadata.insert("xesam:url".into(), media.uri.to_variant());
            if let Some(duration) = media.duration.filter(|_| media.ready) {
                metadata.insert("mpris:length".into(), micros(duration).to_variant());
            }
            if media.ready {
                let fallback;
                let title =
                    if let Some(title) = media.title.as_deref().filter(|title| !title.is_empty()) {
                        title
                    } else {
                        fallback = gio::File::for_uri(&media.uri)
                            .basename()
                            .map(|name| name.to_string_lossy().into_owned());
                        fallback.as_deref().unwrap_or("Unknown Title")
                    };
                metadata.insert("xesam:title".into(), title.to_variant());
            }
        }
        if metadata.is_empty() {
            metadata.insert(
                "mpris:trackid".into(),
                ObjectPath::try_from(NO_TRACK)
                    .expect("valid MPRIS NoTrack object path")
                    .to_variant(),
            );
        }
        metadata.to_variant()
    }

    fn method(
        &self,
        name: &str,
        parameters: &glib::Variant,
        origin: impl FnOnce() -> Option<gst::ClockTime>,
    ) -> Option<Command> {
        match name {
            "Pause" if self.has_media => Some(Command::Pause),
            "Play" if self.has_media => Some(Command::Play),
            "PlayPause" if self.has_media => Some(Command::Toggle),
            "Stop" if self.has_media => Some(Command::Stop),
            "Seek" => {
                let (offset,) = parameters.get::<(i64,)>()?;
                let duration = self.seekable_duration()?;
                relative_seek_target(origin(), offset, Some(duration)).map(Command::Seek)
            }
            "SetPosition" => {
                let (track, position) = parameters.get::<(ObjectPath, i64)>()?;
                absolute_seek_target(
                    track.as_str(),
                    position,
                    self.media.as_ref()?.id,
                    self.seekable_duration(),
                )
                .map(Command::Seek)
            }
            _ => None,
        }
    }

    fn write(&self, name: &str, value: &glib::Variant) -> Option<Command> {
        match name {
            "Rate" => Some(match requested_rate(value.get()?)? {
                RateRequest::Pause if self.has_media => Command::Pause,
                RateRequest::Pause => Command::Unchanged,
                RateRequest::Set(rate) => Command::Rate(rate),
            }),
            "Volume" => requested_volume(value.get()?).map(Command::Volume),
            "Shuffle" if value.get::<bool>() == Some(false) => Some(Command::Unchanged),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq)]
enum Command {
    Play,
    Toggle,
    Pause,
    Stop,
    Seek(gst::ClockTime),
    Rate(f64),
    Volume(f64),
    Unchanged,
}

impl Command {
    fn apply(self, window: &Window) {
        match self {
            Self::Play => window.play(),
            Self::Toggle => window.toggle_playback(),
            Self::Pause => window.player().pause(),
            Self::Stop => window.player().stop(),
            Self::Seek(position) => {
                window.seek(position);
            }
            Self::Rate(rate) => window.player().set_rate(rate),
            Self::Volume(volume) => window.player().set_volume(volume),
            Self::Unchanged => {}
        }
    }
}

fn loop_status(looping: bool) -> glib::Variant {
    (if looping { "Track" } else { "None" }).to_variant()
}

fn micros(position: gst::ClockTime) -> i64 {
    (position.nseconds() / 1_000) as i64
}

fn track_id(id: u64) -> String {
    format!("/io/github/filipboive/ChromaPattern/Track/{id}")
}

fn track_object_path(id: u64) -> ObjectPath {
    ObjectPath::try_from(track_id(id)).expect("valid Showtime MPRIS track path")
}

#[derive(Debug, PartialEq)]
enum RateRequest {
    Pause,
    Set(f64),
}

fn requested_rate(rate: f64) -> Option<RateRequest> {
    if rate == 0.0 {
        return Some(RateRequest::Pause);
    }
    let min = SUPPORTED_RATES[0];
    let max = SUPPORTED_RATES[SUPPORTED_RATES.len() - 1];
    (rate.is_finite() && (min..=max).contains(&rate))
        .then(|| RateRequest::Set(nearest_supported_rate(rate)))
}

/// The volume a `Volume` write sets, or `None` for NaN. A negative value mutes,
/// as MPRIS requires. Values above 1.0 are capped, because Player never goes
/// above 1.0.
fn requested_volume(volume: f64) -> Option<f64> {
    (!volume.is_nan()).then(|| volume.clamp(0.0, 1.0))
}

fn nearest_supported_rate(rate: f64) -> f64 {
    SUPPORTED_RATES
        .iter()
        .copied()
        .min_by(|left, right| (left - rate).abs().total_cmp(&(right - rate).abs()))
        .unwrap_or(1.0)
}

fn relative_seek_target(
    position: Option<gst::ClockTime>,
    offset_us: i64,
    duration: Option<gst::ClockTime>,
) -> Option<gst::ClockTime> {
    let position_ns = i128::from(position?.nseconds());
    let target = (position_ns + i128::from(offset_us) * 1_000).max(0);
    (target <= i128::from(duration?.nseconds()))
        .then(|| gst::ClockTime::from_nseconds(target as u64))
}

fn absolute_seek_target(
    requested_track_id: &str,
    position_us: i64,
    active_media_id: u64,
    duration: Option<gst::ClockTime>,
) -> Option<gst::ClockTime> {
    if position_us < 0 || requested_track_id != track_id(active_media_id) {
        return None;
    }
    let target = i128::from(position_us) * 1_000;
    (target <= i128::from(duration?.nseconds()))
        .then(|| gst::ClockTime::from_nseconds(target as u64))
}
