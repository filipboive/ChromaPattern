use std::{
    cell::{Cell, RefCell},
    io,
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};

use adw::prelude::*;
use gstreamer as gst;

use crate::{
    app_info::{APP_ID, APP_NAME},
    commands::{Actions, Command, Handler, LOOPING},
    history::{History, LoadStatus, PlaybackPosition, Receipt},
    player::{AudioTrack, Player, PlayerEvent, PlayerState, SubtitleTrack},
    progress::{Edit, Failure, Progress, Target, TurnOffError, Viewed, newest_first},
    series::{Added, DEFAULT_ENDING_SECONDS, Former, Series, VideoSeries, WatchedChange},
    state_file::exit_deadline,
};

mod audio;
use audio::Audio;

mod buttons;

mod continuation;
use continuation::{Answer, ContinuationPrompt, Question};

mod controls;
use controls::{Controls, VOLUME_STEP, VolumeControls};

mod crash;
pub(crate) use crash::refresh_crash_details;

mod discovery;
use discovery::{Discovery, OpenError, OpenSource, StartMode};

mod geometry;
use geometry::{Geometry, VideoSize};

mod episode_panel;
use episode_panel::{EpisodePanel, EpisodePanelCallbacks, RangeMarked};

mod menus;
use menus::Menus;

mod pages;
use pages::Pages;

mod range_selection;

mod scrub;
use scrub::SeekBar;

mod notice;
use notice::{Notices, plain_toast};

mod observe;
pub(crate) use observe::{WeakWindow, WindowEvent, WindowWatch};

mod seek_preview;
mod seek_scale;
mod seek_track;

mod session;
use session::{FolderChanges, MediaId, OpenRequest, ResumePrompt, SeriesSelection, Session, Start};

mod step_arrow;
use step_arrow::StepArrow;

mod subtitle_setup;
mod subtitles;
use subtitles::{SubtitleMenu, Subtitles};

mod timeline;
mod way_back;
use timeline::{SeekWidgets, timestamp};
use way_back::WayBackChoice;

thread_local! { static WINDOWS: RefCell<Vec<Rc<Inner>>> = const { RefCell::new(Vec::new()) }; }
thread_local! { static SHARED_PROGRESS: Progress = Progress::start_session(progress_written, marks_changed, settle_after); }
/// The folder of a video, and what opens it once its Series Mode is settled.
type WaitingVideo = (String, Box<dyn FnOnce()>);

thread_local! { static WAITING_FOR_MODE: RefCell<Vec<WaitingVideo>> = const { RefCell::new(Vec::new()) }; }
thread_local! { static MARKS_REFRESH_QUEUED: Cell<bool> = const { Cell::new(false) }; }
thread_local! { static RECOVERY_NOTICE_SHOWN: Cell<bool> = const { Cell::new(false) }; }
thread_local! { static HISTORY_NOTICE_SHOWN: Cell<bool> = const { Cell::new(false) }; }

// A finished write can leave the other choice outstanding. A newer click
// in either queue gets its own deadline when the last window closes again.
type ChoiceWrites = [Option<async_channel::Receiver<()>>; 3];

fn choices_stalled(at_close: &ChoiceWrites, now: &ChoiceWrites) -> bool {
    now.iter().any(Option::is_some)
        && now.iter().flatten().all(|pending| {
            at_close
                .iter()
                .flatten()
                .any(|old| old.same_channel(pending))
        })
}

/// Called on the thread that writes the history and the series preferences.
fn progress_written() {
    use std::sync::atomic::{AtomicBool, Ordering};

    // One idle collects the whole batch, including results from other files.
    static QUEUED: AtomicBool = AtomicBool::new(false);
    if QUEUED.swap(true, Ordering::AcqRel) {
        return;
    }
    glib::idle_add_once(|| {
        // A result published during collection needs its own wake-up.
        QUEUED.store(false, Ordering::Release);
        let now = Some(std::time::Instant::now());
        match Window::in_use() {
            Some(window) => {
                window.settle_progress(now);
            }
            // What the user has started goes on without a window. The next one
            // shows what has failed.
            None => {
                SHARED_PROGRESS.with(Clone::clone).settle(now);
            }
        }
        for inner in WINDOWS.with_borrow(Clone::clone) {
            let copy = inner.unconfirmed_copy.take();
            if copy.is_some() {
                Window(inner).confirm_place_kept(copy);
            }
        }
    });
}

/// An operation has to hear that the disk did not answer in time.
fn settle_after(time: Duration) {
    glib::timeout_add_local_once(time, progress_written);
}

/// The Series Mode of a folder is changing. Whatever way that ends, the videos
/// that waited for it open afterwards.
struct ModeChange(String);

impl Drop for ModeChange {
    fn drop(&mut self) {
        // The thread can be ending.
        let waiting = WAITING_FOR_MODE.try_with(|waiting| {
            let waiting = &mut *waiting.borrow_mut();
            let ready = waiting.extract_if(.., |(folder, _)| *folder == self.0);
            ready.map(|(_, open)| open).collect::<Vec<_>>()
        });
        for open in waiting.unwrap_or_default() {
            glib::idle_add_local_once(open);
        }
    }
}

/// Lets every open episode list follow a change of the watched marks. Waits
/// until the caller has let go of the progress, but not for the next frame.
fn marks_changed() {
    if MARKS_REFRESH_QUEUED.replace(true) {
        return;
    }
    glib::idle_add_local_full(glib::Priority::HIGH_IDLE, || {
        MARKS_REFRESH_QUEUED.set(false);
        for inner in WINDOWS.with_borrow(Clone::clone) {
            Window(inner).show_watched_marks();
        }
        glib::ControlFlow::Break
    });
}

struct Ui {
    root: adw::ApplicationWindow,
    actions: Actions,
    pages: Pages,
    continuation: ContinuationPrompt,
    drag_hint: adw::StatusPage,
    picture: gtk::Picture,
    chapters: Rc<SeekWidgets>,
    video_overlay: gtk::Overlay,
    episode_panel: EpisodePanel,
    notices: Rc<Notices>,
    step_arrow: Rc<StepArrow>,
    controls: Rc<Controls>,
    menus: Rc<Menus>,
    volume: Rc<VolumeControls>,
    settings: gio::Settings,
}

/// A callback for this particular playback, even if a later load uses
/// the same URI. Keep neither the window nor the old episode alive.
#[derive(Clone)]
struct MediaTarget {
    window: Weak<Inner>,
    id: Option<MediaId>,
}

impl MediaTarget {
    fn capture(window: &Window) -> Self {
        Self {
            window: Rc::downgrade(&window.0),
            id: window.0.session.video().map(|video| video.id),
        }
    }

    fn upgrade(&self) -> Option<Window> {
        let id = self.id?;
        let inner = self.window.upgrade()?;
        inner.session.is_open(id).then_some(Window(inner))
    }

    fn reload(&self) {
        if let Some(window) = self.upgrade() {
            window.reload_video();
        }
    }
}

/// Removes the entry that `target` points to, keeping the order of the others.
/// Identity is checked by pointer, so a dead `target` is still matched and
/// never has to be upgraded. The removed `Rc` is returned to the caller, which
/// should drop it after the registry borrow has ended.
fn unregister<T>(registry: &RefCell<Vec<Rc<T>>>, target: &Weak<T>) -> Option<Rc<T>> {
    let index = registry
        .borrow()
        .iter()
        .position(|entry| std::ptr::eq(Rc::as_ptr(entry), target.as_ptr()))?;
    Some(registry.borrow_mut().remove(index))
}

fn continues_at_copied(here: Option<&PlaybackPosition>, copied: u64) -> bool {
    let Some(here) = here else { return copied > 0 };
    // A different file can have the same name. Its length may be unknown.
    let fits = here.duration_ns == 0 || copied < here.duration_ns;
    fits && here.gives_way_to(copied)
}

/// Takes whether the progress was kept.
type AfterAnswer = Box<dyn FnOnce(&Window, bool)>;

/// Whether to keep the progress of another folder, and what waits for it.
struct FormerQuestion {
    series: Arc<Series>,
    former: Former,
    request: OpenRequest,
    /// The question paused the video it is about.
    plays_on: bool,
    then: AfterAnswer,
}

/// A slow disk or portal must not hold up the video for long. Without a result
/// in time, the question comes when the series is opened again.
async fn find_former(series: Arc<Series>, history: History) -> Option<Former> {
    let search = gio::spawn_blocking(move || series.find_former(&history));
    let found = glib::future_with_timeout(Duration::from_secs(2), search).await;
    found.ok()?.ok()?
}

/// How long a video waits for progress that is added without a question. This
/// takes milliseconds unless the disk is busy or asleep.
const OPEN_LIMIT: Duration = Duration::from_secs(1);

/// Why Showtime asks. The folder may have been moved, renamed or replaced, or
/// be on a disk that isn't connected. Nothing tells which, so don't name one.
fn former_summary(former: &Former) -> String {
    let what = match former.watched {
        0 => "started the series".to_owned(),
        1 => "watched 1 episode".to_owned(),
        count => format!("watched {count} episodes"),
    };
    format!("You {what} in its old folder.")
}

struct Inner {
    app: adw::Application,
    ui: Ui,
    player: Player,
    session: Rc<Session>,
    crash_context: RefCell<crate::crash::Playback>,
    subtitles: Rc<Subtitles>,
    audio: Rc<Audio>,
    way_back: Rc<WayBackChoice>,
    /// The latest one. An answer replaces it, so that its result is dropped.
    former: RefCell<Option<FormerQuestion>>,
    /// The place was kept, but the user hears of it once this is on disk.
    unconfirmed_copy: RefCell<Option<Receipt>>,
    seek_bar: Rc<SeekBar>,
    idle_inhibitor: Cell<u32>,
    startup_presentation_pending: Cell<bool>,
    progress: Progress,
    release_timer: RefCell<Option<glib::SourceId>>,
    startup_presentation_timer: RefCell<Option<glib::SourceId>>,
    geometry: Rc<Geometry>,
    removed_handler: RefCell<Option<glib::SignalHandlerId>>,
    file_dialogs: gio::Cancellable,
    gtk_settings_handlers: RefCell<Option<(gtk::Settings, Vec<glib::SignalHandlerId>)>>,
}

#[derive(Clone)]
pub struct Window(Rc<Inner>);

impl Window {
    pub fn active(app: &adw::Application) -> Option<Self> {
        let active = app.active_window()?;
        WINDOWS.with(|windows| {
            windows
                .borrow()
                .iter()
                .find(|inner| inner.ui.root == active)
                .cloned()
                .map(Window)
        })
    }

    /// Where the user most likely sees a message.
    fn in_use() -> Option<Self> {
        WINDOWS.with_borrow(|windows| {
            let active = windows.iter().find(|inner| inner.ui.root.is_active());
            active.or(windows.first()).cloned().map(Window)
        })
    }

    /// The window that a result is meant for, or another one if that is closed.
    fn to_tell(origin: &Weak<Inner>) -> Option<Self> {
        let origin = origin.upgrade().map(Window);
        origin
            .filter(|window| !window.is_closed())
            .or_else(Self::in_use)
    }

    /// Something can keep a window alive after that.
    fn is_closed(&self) -> bool {
        self.0.removed_handler.borrow().is_none()
    }

    pub(crate) fn registered(app: &adw::Application) -> Vec<Self> {
        WINDOWS.with_borrow(|windows| {
            windows
                .iter()
                .filter(|inner| &inner.app == app)
                .cloned()
                .map(Window)
                .collect()
        })
    }

    // Removing the last window lets GApplication exit once pending preference
    // writes and player stops have released their holds. quit() ignores holds.
    pub(crate) fn close_all(app: &adw::Application) {
        let mut windows = Self::registered(app);
        newest_first(&mut windows, |w| w.0.player.last_playback_activity());
        // Silence every window before the first history write can block.
        for window in &windows {
            window.stop_for_close();
        }
        // Keep every controller alive until all saves have completed.
        // Final native teardown can block.
        for window in &windows {
            window.0.ui.root.destroy();
        }
    }

    fn stop_for_close(&self) {
        self.remember_duration();
        if let Some(stopped) = self.0.player.shutdown() {
            let hold = self.0.app.hold();
            glib::spawn_future_local(async move {
                stopped.await;
                drop(hold);
            });
        }
    }

    pub(crate) fn limit_pending_writes(app: &adw::Application) {
        if !app.windows().is_empty() {
            return;
        }
        let pending = || {
            [
                subtitles::pending_write(),
                audio::pending_write(),
                way_back::pending_write(),
            ]
        };
        let writes = pending();
        if writes.iter().all(Option::is_none) {
            return;
        }
        // A new window or a later selection owns its own shutdown decision.
        let weak = app.downgrade();
        glib::timeout_add_local_once(crate::state_file::STALL_LIMIT, move || {
            let Some(app) = weak.upgrade() else { return };
            if app.windows().is_empty() && choices_stalled(&writes, &pending()) {
                eprintln!("Timed out saving pending choices for a video before exit");
                app.quit();
            }
        });
    }

    pub fn player(&self) -> Player {
        self.0.player.clone()
    }
    pub fn present_window(&self) {
        if self.0.startup_presentation_pending.get() {
            self.present_startup(None);
        } else {
            self.0.ui.root.present();
        }
    }
    pub fn current_uri(&self) -> Option<String> {
        Some(self.0.session.video()?.file.uri().to_string())
    }

    pub fn present(app: &adw::Application, file: Option<&gio::File>) {
        Self::present_with_mode(app, file, StartMode::Normal);
    }

    pub fn present_files(app: &adw::Application, files: &[gio::File]) {
        // A batch gets one independent player per file, all waiting for Play.
        let mode = if files.len() == 1 {
            StartMode::Normal
        } else {
            StartMode::Paused
        };
        for file in files {
            Self::present_with_mode(app, Some(file), mode);
        }
    }

    fn present_with_mode(app: &adw::Application, file: Option<&gio::File>, mode: StartMode) {
        #[cfg(target_os = "linux")]
        if app.windows().is_empty() {
            crate::player::prepare_first_window(file);
        }
        // Construction can change active-window. Every focus observer must
        // be able to find the controller by the time it gets that notification.
        let notifications = app.freeze_notify();
        match Self::new(app) {
            Ok(window) => {
                window.register();
                drop(notifications);
                if let Some(file) = file {
                    window.0.startup_presentation_pending.set(true);
                    let weak = Rc::downgrade(&window.0);
                    *window.0.startup_presentation_timer.borrow_mut() = Some(
                        glib::timeout_add_local_once(Duration::from_millis(1200), move || {
                            if let Some(inner) = weak.upgrade() {
                                inner.startup_presentation_timer.borrow_mut().take();
                                let window = Window(inner);
                                window.present_slow_startup();
                            }
                        }),
                    );
                    window.discover_series(OpenSource::Video(file.clone(), mode));
                } else {
                    window.0.ui.root.present();
                }
            }
            Err(err) => eprintln!("Could not create player window: {err}"),
        }
    }

    fn new(app: &adw::Application) -> Result<Self, crate::player::PlayerError> {
        let settings = gio::Settings::new("io.github.filipboive.ChromaPattern.State");
        let (ui, subtitle_menu) = build_ui(app, &settings);
        // The window is already registered with the application, so destroy it
        // on failure; a hidden leftover would keep the process alive.
        let player = Player::new(&ui.picture).inspect_err(|_| ui.root.destroy())?;
        let session = Rc::new(Session::default());
        let subtitles = Subtitles::new(app, &player, &session, &ui.notices, subtitle_menu);
        let audio = Audio::new(app, &player, &session, &ui.notices);
        let way_back = WayBackChoice::new(
            app,
            &session,
            &ui.notices,
            &ui.chapters.way_back,
            &ui.actions.way_back,
        );
        let seek_bar = SeekBar::new(&ui.chapters, &player, &session);
        let window = Self(Rc::new(Inner {
            app: app.clone(),
            geometry: Geometry::new(&ui.root, &ui.picture),
            ui,
            player,
            session,
            crash_context: RefCell::default(),
            subtitles,
            audio,
            way_back,
            former: RefCell::default(),
            unconfirmed_copy: RefCell::default(),
            seek_bar,
            startup_presentation_pending: Cell::new(false),
            progress: SHARED_PROGRESS.with(Clone::clone),
            idle_inhibitor: Cell::new(0),
            release_timer: RefCell::new(None),
            startup_presentation_timer: RefCell::new(None),
            removed_handler: RefCell::new(None),
            file_dialogs: gio::Cancellable::new(),
            gtk_settings_handlers: RefCell::new(None),
        }));
        let load_status = window.0.progress.history().load_status().clone();
        window.report_history_load(&load_status);
        window.report_failures();
        window.0.player.set_looping(settings.boolean(LOOPING.name));
        update_subtitle_font(&window.0.player);
        let gtk_settings = gtk::Settings::default().expect("GTK settings unavailable");
        let mut gtk_settings_handlers = Vec::new();
        for property in ["gtk-font-name", "gtk-xft-dpi"] {
            let weak = Rc::downgrade(&window.0);
            gtk_settings_handlers.push(gtk_settings.connect_notify_local(
                Some(property),
                move |_, _| {
                    if let Some(inner) = weak.upgrade() {
                        update_subtitle_font(&inner.player);
                    }
                },
            ));
        }
        *window.0.gtk_settings_handlers.borrow_mut() = Some((gtk_settings, gtk_settings_handlers));
        window.install_actions();
        window.connect_ui();
        window.install_drop_target();
        let weak = Rc::downgrade(&window.0);
        window.0.player.connect_event(move |event| {
            if let Some(inner) = weak.upgrade() {
                Window(inner).on_player_event(event);
            }
        });
        let weak = Rc::downgrade(&window.0);
        window.0.ui.controls.connect(
            &window.0.player,
            &window.0.seek_bar,
            &window.0.ui.step_arrow,
            &window.0.ui.episode_panel,
            move || {
                weak.upgrade().is_some_and(|inner| {
                    inner.ui.pages.asks_to_resume() || inner.ui.continuation.card.is_visible()
                })
            },
        );
        Ok(window)
    }

    fn connect_ui(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.geometry.connect(move |width, height| {
            if let Some(inner) = weak.upgrade() {
                Window(inner).update_control_layout(width, height);
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.ui.root.connect_map(move |_| {
            if let Some(inner) = weak.upgrade() {
                crash::on_map(&inner.ui);
                Window(inner).update_idle_inhibition();
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.ui.root.connect_unmap(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.ui.controls.dismiss_volume();
                inner.set_idle_inhibited(false);
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.ui.root.connect_suspended_notify(move |_| {
            if let Some(inner) = weak.upgrade() {
                Window(inner).update_idle_inhibition();
            }
        });
        self.0.seek_bar.connect();
        let weak = Rc::downgrade(&self.0);
        // A close request can be vetoed. Detachment is the actual end of
        // this window, including direct destruction during application quit.
        let removed = self.0.app.connect_window_removed(move |_, root| {
            let Some(inner) = weak.upgrade() else { return };
            if inner.ui.root != *root {
                return;
            }
            inner.disconnect_removed_handler();
            let window = Window(inner);
            window.detach();
            window.stop_for_close();
            window.0.ui.notices.dismiss_note();
            window.0.file_dialogs.cancel();
            window.0.seek_bar.set_video(None);
            window.0.session.begin_open();
            window.0.startup_presentation_pending.set(false);
            if let Some(timer) = window.0.startup_presentation_timer.take() {
                timer.remove();
            }
            window.0.set_idle_inhibited(false);
            disconnect_gtk_settings_handlers(&window.0);
            window.save_position();
            window.0.session.close();
            // The main loop collects this only while there is a window.
            if window.0.app.windows().is_empty() {
                window.0.progress.finish_before_exit();
                window.report_failures();
            }
        });
        *self.0.removed_handler.borrow_mut() = Some(removed);
        let weak = Rc::downgrade(&self.0);
        self.0
            .ui
            .root
            .connect_notify_local(Some("maximized"), move |root, _| {
                if let Some(inner) = weak.upgrade() {
                    let _ = inner
                        .ui
                        .settings
                        .set_boolean("is-maximized", root.is_maximized());
                }
            });
        let weak = Rc::downgrade(&self.0);
        self.0
            .ui
            .root
            .connect_notify_local(Some("is-active"), move |root, _| {
                if let Some(inner) = weak.upgrade() {
                    let window = Window(inner);
                    if root.is_active() {
                        window.0.ui.controls.reveal();
                    } else {
                        window.0.ui.episode_panel.widget().set_visible(false);
                        window.0.ui.controls.window_deactivated();
                    }
                }
            });
        let weak = Rc::downgrade(&self.0);
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, keycode, modifiers| {
            let Some(inner) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if let Some(result) = inner.ui.controls.capture_key(key, keycode, modifiers) {
                return result;
            }
            Window(inner).range_key_pressed(key, modifiers)
        });
        let weak = Rc::downgrade(&self.0);
        keys.connect_key_released(move |_, key, keycode, _| {
            if let Some(inner) = weak.upgrade() {
                inner.ui.episode_panel.range().key_released(key);
                inner.ui.controls.key_released(keycode);
            }
        });
        self.0.ui.root.add_controller(keys);
        let weak = Rc::downgrade(&self.0);
        self.0
            .ui
            .episode_panel
            .widget()
            .connect_visible_notify(move |panel| {
                if !panel.get_visible()
                    && let Some(inner) = weak.upgrade()
                {
                    inner.ui.notices.dismiss_undo();
                }
            });
        let outside_click = gtk::GestureClick::new();
        outside_click.set_button(0);
        outside_click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&self.0);
        outside_click.connect_pressed(move |gesture, _, x, y| {
            // Observe the press without taking the sequence from its picked
            // widget, so controls and drag gestures continue normally.
            gesture.set_state(gtk::EventSequenceState::Denied);
            if let Some(inner) = weak.upgrade() {
                let window = Window(inner);
                let ui = &window.0.ui;
                let surface = gesture.current_event().and_then(|event| event.surface());
                ui.controls.pressed_outside_volume(surface, x, y);
                window.dismiss_episodes_panel_from_outside_press(x, y);
                if ui.pages.video_shown() {
                    window.0.ui.controls.reveal();
                }
            }
        });
        self.0.ui.root.add_controller(outside_click);
        let weak = Rc::downgrade(&self.0);
        self.0
            .ui
            .settings
            .connect_changed(Some("end-timestamp-type"), move |settings, _| {
                if let Some(inner) = weak.upgrade() {
                    let remaining = settings.enum_("end-timestamp-type") == 1;
                    inner.seek_bar.show_remaining(remaining);
                }
            });
        let weak = Rc::downgrade(&self.0);
        self.0
            .ui
            .settings
            .connect_changed(Some(LOOPING.name), move |settings, _| {
                if let Some(inner) = weak.upgrade() {
                    inner.player.set_looping(settings.boolean(LOOPING.name));
                }
            });
    }

    fn install_drop_target(&self) {
        let drop = gtk::DropTarget::new(gio::File::static_type(), gtk::gdk::DragAction::COPY);
        let hint = self.0.ui.drag_hint.clone();
        drop.connect_enter(move |_, _, _| {
            hint.set_visible(true);
            gtk::gdk::DragAction::COPY
        });
        let hint = self.0.ui.drag_hint.clone();
        drop.connect_leave(move |_| hint.set_visible(false));
        let weak = Rc::downgrade(&self.0);
        drop.connect_drop(move |_, value, _, _| {
            let Ok(file) = value.get::<gio::File>() else {
                return false;
            };
            if let Some(inner) = weak.upgrade() {
                Window(inner).open_video(file);
            }
            true
        });
        self.0.ui.root.add_controller(drop);
    }

    fn install_actions(&self) {
        let ui = &self.0.ui;
        // A native file chooser can retain the GTK window and its actions
        // long after the user has closed it.
        let weak = Rc::downgrade(&self.0);
        let owner = move || weak.upgrade().map(Window);
        ui.actions.install(&ui.root, owner);
        ui.root.add_action(&ui.settings.create_action(LOOPING.name));
        Command::install_shortcuts(&self.0.app);
    }
}

impl Handler for Window {
    fn select_audio(&self, id: &str) -> bool {
        self.0.audio.select(id, self.0.subtitles.scope())
    }

    fn select_subtitles(&self, index: u16) -> bool {
        self.0.subtitles.select_track(index)
    }

    fn use_subtitle_file(&self, uri: &str) {
        self.0.subtitles.select_file(uri);
    }

    fn change_rate(&self, rate: f64) {
        self.0.player.set_rate(rate);
    }

    fn change_way_back(&self, enabled: bool) {
        self.0.way_back.change(enabled, self.0.subtitles.scope());
    }

    fn change_series_mode(&self, enabled: bool) {
        if enabled {
            self.enable_series(None);
        } else if let Some(series) = self.current_series() {
            let target = MediaTarget::capture(self);
            self.disable_series_mode(&series, move |_| {
                if let Some(window) = target.upgrade() {
                    window.confirm_series_mode();
                }
            });
        }
    }

    fn run_command(&self, command: Command) {
        let ui = &self.0.ui;
        let player = &self.0.player;
        match command {
            Command::OpenVideo => self.choose_file(false),
            Command::VideoOptions => {
                if !ui.video_overlay.is_mapped()
                    || ui.root.visible_dialog().is_some()
                    || ui.continuation.card.is_visible()
                    || ui.episode_panel.widget().is_visible()
                    || gtk::prelude::RootExt::focus(&ui.root)
                        .is_some_and(|focus| focus.ancestor(gtk::Popover::static_type()).is_some())
                {
                    return;
                }
                ui.controls.reveal();
                if !ui.controls.open_options() {
                    // Compact mode and the resume prompt hide the toolbar button.
                    let overlay = &ui.video_overlay;
                    ui.menus
                        .popup_options(overlay, overlay.width() / 2, overlay.height() / 2);
                }
            }
            Command::OpenSeriesFolder => self.choose_file(true),
            Command::CloseWindow => ui.root.close(),
            Command::TogglePlayback => self.toggle_playback(),
            Command::Space => {
                if ui.episode_panel.widget().is_visible()
                    && ui.root.gets_focus_visible()
                    && let Some(check) =
                        gtk::prelude::RootExt::focus(&ui.root).and_downcast::<gtk::CheckButton>()
                    && check.is_ancestor(ui.episode_panel.widget())
                {
                    check.activate();
                } else {
                    self.toggle_playback();
                }
            }
            Command::ToggleFullscreen => self.0.geometry.toggle_fullscreen(),
            Command::LeaveFullscreen => {
                // Progress from another folder needs an answer.
                if ui.continuation.card.is_visible() && self.0.former.borrow().is_none() {
                    self.dismiss_continuation();
                } else if ui.episode_panel.widget().is_visible() {
                    self.close_episodes_panel();
                } else {
                    self.0.geometry.leave_fullscreen();
                }
            }
            Command::ToggleEpisodes => self.toggle_episodes_panel(),
            Command::CloseEpisodes => self.close_episodes_panel(),
            Command::Backwards => self.skip_seconds(-5),
            Command::Forwards => self.skip_seconds(5),
            Command::Backwards10 => self.skip_seconds(-10),
            Command::Forwards10 => self.skip_seconds(10),
            Command::PreviousFrame => self.step_frame(false),
            Command::NextFrame => self.step_frame(true),
            Command::PreviousChapter => self.seek_chapter(false),
            Command::NextChapter => self.seek_chapter(true),
            Command::IncreaseVolume => player.adjust_volume(VOLUME_STEP),
            Command::DecreaseVolume => player.adjust_volume(-VOLUME_STEP),
            Command::ToggleMute => ui.volume.toggle_mute(),
            Command::AdjustVolume => ui.controls.open_volume(),
            Command::IncreaseRate => self.step_rate(1),
            Command::DecreaseRate => self.step_rate(-1),
            Command::RotateLeft | Command::RotateRight => {
                if command == Command::RotateLeft {
                    player.rotate_left();
                } else {
                    player.rotate_right();
                }
                self.0.seek_bar.rotated();
                self.0.geometry.rotated(player.video_aspect_ratio());
            }
            Command::PreviousEpisode => self.change_episode(-1),
            Command::NextEpisode => self.change_episode(1),
            Command::SkipIntro => self.skip_intro(),
            Command::ReturnToSpot => self.return_to_spot(),
            Command::SeriesEnding => self.edit_series_ending(),
            Command::Resume => self.answer_resume(Player::play),
            Command::PlayAgain => self.answer_resume(Player::play_from_start),
            Command::Screenshot => self.save_screenshot(),
            Command::ShowInFiles => {
                if let Some(video) = self.0.session.video() {
                    gtk::FileLauncher::new(Some(&video.file)).open_containing_folder(
                        Some(&ui.root),
                        gio::Cancellable::NONE,
                        |_| {},
                    );
                }
            }
            Command::ChooseSubtitles => self.choose_subtitle_file(),
            Command::SeriesSubtitleSettings => self.edit_series_subtitles(),
            Command::StartNewHistory => self.start_new_history(),
            Command::CrashDetails => crash::review(self),
            Command::About => {
                let about = adw::AboutDialog::builder()
                    .application_name(APP_NAME)
                    .application_icon(APP_ID)
                    .developer_name("Filip Boive")
                    .version(env!("CARGO_PKG_VERSION"))
                    .build();
                about.add_credit_section(
                    Some("Original GNOME Showtime"),
                    &["kramo", "Peter Eisenmann", "GNOME Showtime contributors"],
                );
                about.present(Some(&ui.root));
            }
        }
    }
}

impl Window {
    fn open_video(&self, file: gio::File) {
        self.discover_series(OpenSource::Video(file, StartMode::Normal));
    }

    fn open_series_folder(&self, folder: gio::File) {
        self.discover_series(OpenSource::Folder(folder));
    }

    fn discover_series(&self, source: OpenSource) {
        if self.is_closed() {
            return;
        }
        self.dismiss_continuation();
        let cancel = gio::Cancellable::new();
        let request = self.0.session.begin_discovery(&cancel);
        self.0.ui.notices.dismiss_note();
        let changes = self.0.session.watch_folders();
        let weak = Rc::downgrade(&self.0);
        glib::spawn_future_local(async move {
            if cancel.is_cancelled() {
                return;
            }
            let result = gio::spawn_blocking(move || source.discover(&cancel)).await;
            let Some(window) = Self::latest(&weak, request) else {
                return;
            };
            window.0.session.finish_discovery(request);
            let discovery = match result {
                Ok(Ok(found)) => found,
                Ok(Err(OpenError::Video(file, error))) => {
                    window.present_startup(None);
                    window.show_open_error(&file, &error);
                    return;
                }
                Ok(Err(OpenError::Folder(error))) => {
                    eprintln!("Could not read selected series folder: {error}");
                    window.0.ui.notices.toast("Could not read this folder");
                    return;
                }
                Err(_) => {
                    window.0.ui.pages.open_failed();
                    window.present_startup(None);
                    window
                        .0
                        .ui
                        .notices
                        .toast("Could not open this video or folder");
                    return;
                }
            };
            // A position saved just before replacing existing media can create
            // the first history entry. Resolve identities before that save, then
            // make the continuation decision against live history on GTK.
            let need_keys =
                !window.0.progress.history().is_empty() || window.0.session.video().is_some();
            let snapshot = match &discovery {
                Discovery::Video(_, found, ..) if !found.disabled => found.series.as_ref(),
                Discovery::Folder(series) => series.as_ref(),
                Discovery::Attach(series, _) => Some(series),
                _ => None,
            };
            let (window, former) = if let Some(snapshot) = snapshot {
                let history = window.0.progress.history().snapshot();
                drop(window);
                let ready = !need_keys || snapshot.prepare_keys().await;
                let former = find_former(snapshot.clone(), history).await;
                let Some(window) = Self::latest(&weak, request) else {
                    return;
                };
                if !ready {
                    window.0.ui.pages.open_failed();
                    window.present_startup(None);
                    window
                        .0
                        .ui
                        .notices
                        .toast("Could not read episode identities");
                    return;
                }
                (window, former)
            } else {
                (window, None)
            };
            // A different window could have changed this folder while the
            // worker was discovering episodes or resolving their identities.
            match discovery {
                Discovery::Video(file, found, mode, error) => {
                    if let Some(error) = error {
                        window.0.ui.notices.unreadable_settings(
                            "series_preferences.json",
                            "Could not read all series settings",
                            error,
                            crate::series::repair_preferences,
                        );
                    }
                    let series = found.series.clone();
                    // While the mode is changing, nobody knows what the worker
                    // has read.
                    let changed = move |window: &Window, found: &VideoSeries| {
                        let key = found.folder_key.as_deref();
                        key.is_some_and(|key| changes.contains(key) || window.is_changing_mode(key))
                    };
                    let former = series.zip(former);
                    let former = former.filter(|_| !changed(&window, &found));
                    window.ask_former(former, request, false, move |window, kept| {
                        if changed(window, &found) {
                            let folder = found.folder_key.unwrap_or_default();
                            window.once_mode_is_settled(folder, request, move |window| {
                                window.discover_series(OpenSource::Video(file, mode));
                            });
                        } else {
                            // Kept progress needs no second question about it.
                            let mode = match mode {
                                StartMode::Normal if kept => StartMode::Resume,
                                mode => mode,
                            };
                            window.finish_video_open(file, found, request, mode);
                        }
                    });
                }
                Discovery::Folder(Some(series)) | Discovery::Attach(series, _)
                    if changes.contains(series.key()) =>
                {
                    window
                        .0
                        .ui
                        .notices
                        .toast("Series settings changed. Try again.");
                }
                Discovery::Folder(Some(series)) => {
                    window.attach_series_folder(series, former, request)
                }
                Discovery::Folder(None) => window
                    .0
                    .ui
                    .notices
                    .toast("No episodes found in this folder"),
                Discovery::Attach(series, index) => {
                    let attached = Arc::clone(&series);
                    window.remember_series(&series, request, move |window| {
                        window.attach_current_series(attached.clone(), index);
                        window.confirm_series_mode();
                        let former = former.map(|former| (attached, former));
                        window.ask_former(former, request, true, |_, _| ());
                    });
                }
                Discovery::RequestAccess(hint) => {
                    window.request_series_access(request, hint, changes)
                }
                Discovery::OfferSeriesFolder => {
                    let toast = plain_toast("Could not verify this video’s folder");
                    toast.set_button_label(Some("Open Series Folder…"));
                    toast.set_action_name(Some(Command::OpenSeriesFolder.detailed()));
                    window.0.ui.notices.add_toast(toast);
                }
                Discovery::WrongFolder => {
                    let notices = &window.0.ui.notices;
                    notices.show_note("Choose this video’s folder", Duration::from_secs(5));
                }
            }
        });
    }

    /// The window, if the user has not asked it for something else since.
    fn latest(weak: &Weak<Inner>, request: OpenRequest) -> Option<Window> {
        let inner = weak.upgrade()?;
        let latest = inner.session.is_latest(request);
        latest.then_some(Window(inner))
    }

    fn finish_video_open(
        &self,
        file: gio::File,
        found: VideoSeries,
        request: OpenRequest,
        mode: StartMode,
    ) {
        self.save_position();
        if let Some(series) = &found.series
            && !found.disabled
            && self.offer_continuation(series, &file, request)
        {
            return;
        }
        self.start_video(file, found, mode);
    }

    fn file_name(&self) -> String {
        let video = self.0.session.video();
        let name = video.and_then(|video| video.file.basename());
        name.map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    }

    fn reload_video(&self) {
        let Some(video) = self.0.session.video() else {
            return;
        };
        let (file, found) = video.into_source();
        self.save_position();
        self.start_video(file, found, StartMode::Normal);
    }

    fn is_changing_mode(&self, folder: &str) -> bool {
        let target = Target::Mode(folder.to_owned());
        self.0.progress.is_changing(&target)
    }

    /// Runs `then` at once, or when the mode of this folder has changed or
    /// failed to. The user can ask for something else in the meantime.
    fn once_mode_is_settled(
        &self,
        folder: String,
        request: OpenRequest,
        then: impl FnOnce(&Window) + 'static,
    ) {
        if !self.is_changing_mode(&folder) {
            return then(self);
        }
        let weak = Rc::downgrade(&self.0);
        let open = move || {
            if let Some(window) = Self::latest(&weak, request) {
                then(&window);
            }
        };
        WAITING_FOR_MODE.with_borrow_mut(|waiting| waiting.push((folder, Box::new(open))));
    }

    fn play_video(&self, file: gio::File, series: Option<Arc<Series>>, resume: bool) {
        self.save_position();
        let found = VideoSeries {
            disabled: false,
            folder_key: series.as_ref().map(|s| s.key().to_owned()),
            series,
        };
        let mode = if resume {
            StartMode::Resume
        } else {
            StartMode::Normal
        };
        self.start_video(file, found, mode);
    }

    /// A video of a folder whose Series Mode is off.
    fn play_on_its_own(&self, file: gio::File, folder: &Series) {
        let found = VideoSeries {
            folder_key: Some(folder.key().to_owned()),
            series: None,
            disabled: true,
        };
        self.start_video(file, found, StartMode::Resume);
    }

    /// Keep the chosen episode even if the mode change fails. Discovering the
    /// folder again could put another Continue question in front of it.
    fn after_mode_change(&self, file: gio::File, found: VideoSeries, mode: StartMode) {
        let Some(series) = &found.series else {
            return self.discover_series(OpenSource::Video(file, mode));
        };
        if self.is_changing_mode(series.key()) {
            let request = self.0.session.defer_open();
            self.once_mode_is_settled(series.key().to_owned(), request, move |window| {
                window.after_mode_change(file, found, mode);
            });
            return;
        }
        self.save_position();
        if series.is_turned_off() {
            self.play_on_its_own(file, series);
        } else {
            self.start_video(file, found, mode);
        }
    }

    fn start_video(&self, file: gio::File, found: VideoSeries, mode: StartMode) {
        if !found.disabled
            && let Some(series) = &found.series
            && self.is_changing_mode(series.key())
        {
            return self.after_mode_change(file, found, mode);
        }
        let (key, path) = crate::media_identity::file_key_and_path(&file.uri());
        if !found.disabled
            && let Some(clear) = self.0.progress.pending_clear(&key)
        {
            // A range can still fail. Leave playback alone until we know
            // whether the episode starts over or keeps its old place.
            let weak = Rc::downgrade(&self.0);
            let request = self.0.session.defer_open();
            let changes = self.0.session.watch_folders();
            glib::spawn_future_local(async move {
                let _ = clear.recv().await;
                let Some(window) = Self::latest(&weak, request) else {
                    return;
                };
                if found
                    .folder_key
                    .as_ref()
                    .is_some_and(|folder| changes.contains(folder))
                {
                    window.after_mode_change(file, found, mode);
                } else {
                    window.save_position();
                    window.start_video(file, found, mode);
                }
            });
            return;
        }
        self.0
            .crash_context
            .borrow_mut()
            .open(path.or_else(|| file.path()).as_deref());
        self.load_video(file, found, mode, key);
    }

    fn load_video(&self, file: gio::File, found: VideoSeries, mode: StartMode, key: String) {
        self.0.ui.notices.dismiss_note();
        self.0.unconfirmed_copy.take();
        self.0.ui.controls.end_frame_inspection();
        self.dismiss_continuation();
        self.0.set_idle_inhibited(false);
        self.0.ui.episode_panel.widget().set_visible(false);
        let uri = file.uri();
        self.0.seek_bar.set_video(Some(&uri));
        self.0.geometry.reset_video();
        let saved = self.0.progress.resume(
            &key,
            found.series.as_deref(),
            found.disabled,
            mode.resumes(),
        );
        self.report_failures();
        let credits_start = saved
            .as_ref()
            .and_then(|(record, _)| record.credits_start_ns);
        let same_file = self.current_uri().as_deref() == Some(uri.as_str());
        // The session, the chapters, the subtitles and the audio each keep
        // something about the open video. Replace them all before returning to
        // the main loop.
        let (media_id, start) = self.0.session.start(file, key, found, saved, mode);
        self.0.ui.chapters.open_video(credits_start);
        if !same_file {
            self.0.ui.controls.await_title(self.file_name());
        }
        self.0.ui.pages.open_video(start.asks());
        if start.asks() {
            self.0.ui.controls.reveal();
        }
        let subtitles = &self.0.subtitles;
        let load_id = subtitles.open_video(media_id, &uri, start.position(), start.plays());
        self.0.audio.open_video(media_id, subtitles.scope());
        self.0.way_back.open_video(media_id, subtitles.scope());
        if let Start::Ask {
            position,
            play_if_moot,
        } = start
        {
            let revision = play_if_moot.then(|| self.0.player.transport_revision());
            self.0
                .session
                .ask_after_preroll(media_id, position, revision);
        }
        if mode != StartMode::Paused && self.0.startup_presentation_pending.get() {
            self.0.player.request_video_geometry_hint(load_id);
            // GTK can paint while Mutter still shows a transparent window.
            // The picture becomes readable partway through the fade. Leave
            // some margin for compositor stalls before advancing the video.
            let reveal = if self.0.ui.root.settings().is_gtk_enable_animations() {
                Duration::from_millis(175)
            } else {
                Duration::ZERO
            };
            self.0.player.defer_video_autoplay(load_id, reveal);
        }
        self.update_series_buttons();
        let show_in_files = self.0.ui.actions.get(Command::ShowInFiles);
        show_in_files.set_enabled(true);
    }

    fn resolve_restore_prompt(&self) {
        let player = &self.0.player;
        let Some(prompt) = self.0.session.take_resume_prompt(|| player.duration()) else {
            return;
        };
        let stale = prompt != ResumePrompt::Ask;
        self.0.ui.pages.settle_resume(!stale);
        if let ResumePrompt::Moot {
            autoplay_revision: Some(revision),
        } = prompt
        {
            // Finish handling preroll (including any missing-plugin warning)
            // before restoring the normal open policy.
            let weak = Rc::downgrade(&self.0);
            glib::idle_add_local_once(move || {
                if let Some(inner) = weak.upgrade()
                    && inner.player.transport_revision() == revision
                    && inner.player.state() == PlayerState::Paused
                    && inner.ui.pages.video_shown()
                {
                    inner.player.play();
                }
            });
        }
    }

    fn remember_duration(&self) {
        let snapshot = self.0.player.media_snapshot();
        let session = &self.0.session;
        session.remember_duration(snapshot, || self.0.player.duration());
    }

    pub(crate) fn checkpoint_all(app: &adw::Application) {
        let windows = Self::registered(app);
        let Some(first) = windows.first() else { return };
        first
            .0
            .progress
            .checkpoint(windows.iter().filter_map(Window::viewed));
        first.report_failures();
    }

    /// The session may end as soon as this returns.
    pub(crate) fn finish_checkpoint(app: &adw::Application) {
        Self::checkpoint_all(app);
        if let Some(window) = Self::registered(app).first() {
            window.settle_progress(exit_deadline());
        }
    }

    fn checkpoint(&self) {
        self.0.progress.checkpoint(self.viewed());
        self.report_failures();
    }

    /// Returns false if the history could not be saved.
    fn report_failures(&self) -> bool {
        if self.is_closed()
            && let Some(other) = Self::in_use()
        {
            return other.report_failures();
        }
        let mut history_saved = true;
        if self.0.progress.take_history_saved() {
            // The history works again, so a failure from now on is a new event.
            HISTORY_NOTICE_SHOWN.set(false);
        }
        for failure in self.0.progress.take_failures() {
            match failure {
                Failure::History(error) => {
                    history_saved = false;
                    self.report_history_save_error(&error);
                }
                Failure::Recovery(error) => self.report_recovery_error(&error),
                Failure::LostRecovery(error) => {
                    eprintln!("Could not recover the last session: {error}");
                    self.0
                        .ui
                        .notices
                        .toast("The last session’s progress could not be recovered");
                }
                Failure::Preference(edit, error) => {
                    let what = match edit {
                        Edit::Watched => "save watched status".to_owned(),
                        Edit::Episode(title) => format!("update watched status for {title}"),
                        Edit::Range => "update watched status".to_owned(),
                        Edit::Ending => "save episode completion settings".to_owned(),
                        Edit::SeriesMode => "change Series Mode".to_owned(),
                        Edit::Former => "save progress from another folder".to_owned(),
                        Edit::DeclineFormer => "remember your answer".to_owned(),
                    };
                    // The window may be gone by now.
                    eprintln!("Could not {what}: {error}");
                    self.0
                        .ui
                        .notices
                        .toast(&format!("Could not {what}: {error}"));
                }
            }
        }
        history_saved
    }

    fn report_recovery_error(&self, error: &io::Error) {
        if !RECOVERY_NOTICE_SHOWN.replace(true) {
            eprintln!("Could not recover playback progress: {error}");
            self.0
                .ui
                .notices
                .toast("Playback recovery is unavailable. Close the video to save your place.");
        }
    }

    fn viewed(&self) -> Option<Viewed> {
        self.remember_duration();
        let player = &self.0.player;
        self.0.session.viewed(
            || player.history_position(),
            || player.duration(),
            player.last_playback_activity(),
            self.0.ui.chapters.credits_start(),
        )
    }

    fn save_position(&self) {
        if let Some(viewed) = self.viewed() {
            self.0.progress.save(viewed);
            self.report_failures();
        }
    }

    fn settle_progress(&self, until: Option<std::time::Instant>) -> bool {
        self.0.progress.settle(until);
        self.report_failures()
    }

    /// Reports a history that could not be read when the window starts.
    fn report_history_load(&self, status: &LoadStatus) {
        if let LoadStatus::Unreadable(kind, message) = status {
            eprintln!("Could not read playback history: {message}");
            self.history_notice("Playback history could not be read", *kind);
        }
    }

    fn report_history_save_error(&self, error: &io::Error) {
        eprintln!("Could not save playback history: {error}");
        self.history_notice("Playback history could not be saved", error.kind());
    }

    /// Shows the history failure toast once until a save works again. Only
    /// malformed content (InvalidData) can be repaired by Start New History;
    /// I/O errors such as a full or read-only disk show the message alone.
    fn history_notice(&self, title: &str, kind: io::ErrorKind) {
        if HISTORY_NOTICE_SHOWN.replace(true) {
            return;
        }
        let toast = plain_toast(title);
        toast.set_timeout(0);
        if kind == io::ErrorKind::InvalidData {
            toast.set_button_label(Some("Start New History"));
            toast.set_action_name(Some(Command::StartNewHistory.detailed()));
        }
        self.0.ui.notices.add_toast(toast);
    }

    fn start_new_history(&self) {
        if self.0.progress.is_changing(&Target::History) {
            return;
        }
        let weak = Rc::downgrade(&self.0);
        let origin = weak.clone();
        let slow = move || {
            if let Some(window) = Self::to_tell(&origin) {
                let notices = &window.0.ui.notices;
                notices.toast("Starting a new playback history takes longer than usual");
            }
        };
        self.0.progress.start_new_history(slow, move |result| {
            if let Some(window) = Self::to_tell(&weak) {
                window.new_history_started(result);
            }
        });
    }

    fn new_history_started(&self, result: io::Result<Option<std::path::PathBuf>>) {
        // A reload that is no longer unreadable means the history is healthy
        // again, so a later failure is a new event to report. This also covers
        // the case where nothing was moved.
        if !matches!(
            self.0.progress.history().load_status(),
            LoadStatus::Unreadable(..)
        ) {
            HISTORY_NOTICE_SHOWN.set(false);
        }
        self.report_failures();
        match result {
            Ok(Some(_)) => {
                self.0.ui.notices.toast("Started a new playback history");
            }
            Ok(None) => {
                self.0
                    .ui
                    .notices
                    .toast("No unreadable playback history was found, so nothing was moved");
            }
            Err(error) => {
                eprintln!("Could not start a new playback history: {error}");
                self.0
                    .ui
                    .notices
                    .toast(&format!("Could not start a new playback history: {error}"));
            }
        }
    }

    fn offer_continuation(
        &self,
        series: &Arc<Series>,
        selected: &gio::File,
        originating_request: OpenRequest,
    ) -> bool {
        let Some((episode, position)) =
            continuation_to_offer(series, selected, &self.0.progress.history())
        else {
            return false;
        };
        let basename = episode
            .basename()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let title = basename
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or(&basename);
        let body = if position > 0 {
            format!("Continue “{title}” at {}?", timestamp(position))
        } else {
            format!("Continue with “{title}”?")
        };
        let answer = |label, file: gio::File, resume, disable| {
            let weak = Rc::downgrade(&self.0);
            let series = series.clone();
            Answer::new(label, move || {
                let Some(window) = Self::latest(&weak, originating_request) else {
                    return;
                };
                let (file, folder) = (file.clone(), series.clone());
                let weak = weak.clone();
                let go = move || {
                    let Some(window) = Self::latest(&weak, originating_request) else {
                        return;
                    };
                    window.dismiss_continuation();
                    if disable && window.current_uri().as_deref() == Some(file.uri().as_str()) {
                        window.confirm_series_mode();
                        return;
                    }
                    let changes = window.0.session.watch_folders();
                    glib::idle_add_local_once(move || {
                        if let Some(window) = Self::latest(&weak, originating_request) {
                            if changes.contains(folder.key()) {
                                window.open_video(file);
                                return;
                            }
                            if disable {
                                window.save_position();
                                window.play_on_its_own(file, &folder);
                                window.confirm_series_mode();
                            } else {
                                window.play_video(file, Some(folder), resume);
                            }
                        }
                    });
                };
                if disable {
                    window.disable_series_mode(&series, move |_| go());
                } else {
                    go();
                }
            })
        };
        let ui = &self.0.ui;
        ui.continuation.show(Question {
            folder: series.key(),
            heading: "Continue Watching?",
            body: &body,
            detail: "",
            other: answer("Play Selected Video", selected.clone(), false, false),
            suggested: answer("Continue", episode, true, false),
            turn_off: Some(answer("Turn Off Series Mode", selected.clone(), true, true)),
        });
        self.present_startup(None);
        ui.controls.reveal();
        ui.continuation.focus_suggested();
        true
    }

    fn dismiss_continuation(&self) {
        self.0.former.take();
        let ui = &self.0.ui;
        if ui.continuation.card.is_visible() {
            ui.continuation.dismiss();
            self.0.ui.controls.restart_hiding();
        }
    }

    fn selection(&self) -> Option<SeriesSelection> {
        self.0.session.video()?.series
    }

    fn current_series(&self) -> Option<Arc<Series>> {
        Some(self.selection()?.series)
    }

    fn enable_series(&self, folder: Option<gio::File>) {
        if self.current_series().is_some() {
            return;
        }
        if let Some(video) = self.0.session.video() {
            let video = video.file;
            self.discover_series(OpenSource::Enable { video, folder });
        }
    }

    fn request_series_access(
        &self,
        request: OpenRequest,
        hint: Option<gio::File>,
        changes: Rc<FolderChanges>,
    ) {
        let dialog = gtk::FileDialog::builder()
            .title("Select the Folder Containing This Video")
            .accept_label("Enable Series Mode")
            .modal(false)
            .build();
        dialog.set_initial_folder(hint.as_ref());
        let weak = Rc::downgrade(&self.0);
        dialog.select_folder(
            Some(&self.0.ui.root),
            Some(&self.0.file_dialogs),
            move |result| {
                if let Ok(folder) = result
                    && let Some(window) = Self::latest(&weak, request)
                {
                    let video = window.0.session.video();
                    let stale = video.is_some_and(|video| video.folder_changed(&changes));
                    if stale {
                        window
                            .0
                            .ui
                            .notices
                            .toast("Series settings changed. Try again.");
                    } else {
                        window.enable_series(Some(folder));
                    }
                }
            },
        );
    }

    fn attach_current_series(&self, series: Arc<Series>, index: usize) {
        self.0.session.attach_series(series, index);
        self.refresh_series_controls();
    }

    fn refresh_series_controls(&self) {
        self.0.ui.notices.dismiss_note();
        self.update_series_buttons();
        self.0.subtitles.series_changed();
        self.0.audio.series_changed();
        self.0.way_back.series_changed(self.0.subtitles.scope());
    }

    /// Turns Series Mode on. `then` runs if that is on disk and the user has not
    /// asked this window for something else since.
    fn remember_series(
        &self,
        series: &Arc<Series>,
        request: OpenRequest,
        then: impl FnOnce(&Window) + 'static,
    ) {
        let weak = Rc::downgrade(&self.0);
        let change = ModeChange(series.key().to_owned());
        let remembered = Arc::clone(series);
        self.0.progress.turn_on_series(series, move |result| {
            // Videos that wait for this open when it is over.
            let _change = change;
            let series = remembered;
            let windows = Self::windows_with(&weak);
            for window in &windows {
                window.0.session.folder_changed(series.key());
            }
            if let Err(error) = result {
                eprintln!("Could not remember a series folder: {error}");
                if let Some(window) = Self::to_tell(&weak) {
                    let text = format!("Could not remember this folder: {error}");
                    window.0.ui.notices.toast(&text);
                }
                return;
            }
            let origin = Self::latest(&weak, request);
            for window in windows {
                // This one attaches or opens the selected episode itself.
                let is_origin = |origin: &Window| Rc::ptr_eq(&window.0, &origin.0);
                if origin.as_ref().is_some_and(is_origin) {
                    continue;
                }
                let index = window.0.session.episode_to_attach(&series);
                if let Some(index) = index {
                    window.attach_current_series(series.clone(), index);
                }
            }
            if let Some(window) = origin {
                then(&window);
            }
        });
    }

    /// `then` runs once Series Mode is off, unless this window was closed.
    fn disable_series_mode(&self, series: &Arc<Series>, then: impl FnOnce(&Window) + 'static) {
        if self.is_changing_mode(series.key()) {
            return;
        }
        let windows = self.series_windows();
        let open = windows
            .iter()
            .filter(|window| {
                let video = window.0.session.video();
                video.is_some_and(|video| video.is_episode_of(series.key()))
            })
            .filter_map(Window::viewed)
            .collect();
        let weak = Rc::downgrade(&self.0);
        let change = ModeChange(series.key().to_owned());
        self.0
            .progress
            .turn_off_series(series, open, move |result| {
                // Videos that wait for this open when it is over.
                let folder = change;
                let windows = Self::windows_with(&weak);
                let origin = weak.upgrade().map(Window);
                if let Some(origin) = &origin {
                    origin.report_failures();
                }
                if !matches!(result, Err(TurnOffError::Position)) {
                    for window in &windows {
                        window.0.session.folder_changed(&folder.0);
                    }
                }
                let problem = match result {
                    Ok(()) => None,
                    Err(TurnOffError::Position) => {
                        Some("Could not save your place. Series Mode is still on.".to_owned())
                    }
                    Err(TurnOffError::Preference(error)) => {
                        Some(format!("Could not change Series Mode: {error}"))
                    }
                };
                if let Some(problem) = problem {
                    eprintln!("{problem}");
                    if let Some(window) = Self::to_tell(&weak) {
                        window.0.ui.notices.toast(&problem);
                    }
                    return;
                }
                for window in windows {
                    // What waits for an answer looks at the folder again.
                    window.end_former_question(&folder.0, false, None);
                    if window.0.ui.continuation.asks_about(&folder.0) {
                        window.dismiss_continuation();
                    }
                    if window.0.session.detach_series(&folder.0) {
                        window.refresh_series_controls();
                    }
                }
                if let Some(origin) = origin {
                    then(&origin);
                }
            });
    }

    /// The windows there are by now, wherever the user started from.
    fn windows_with(origin: &Weak<Inner>) -> Vec<Window> {
        match origin.upgrade().map(Window) {
            Some(window) => window.series_windows(),
            None => WINDOWS.with_borrow(|all| all.iter().cloned().map(Window).collect()),
        }
    }

    fn series_windows(&self) -> Vec<Window> {
        let mut windows = WINDOWS.with_borrow(|windows| {
            windows
                .iter()
                .filter(|inner| inner.app == self.0.app && !Rc::ptr_eq(inner, &self.0))
                .cloned()
                .map(Window)
                .collect::<Vec<_>>()
        });
        windows.push(self.clone());
        windows
    }

    fn confirm_series_mode(&self) {
        let text = if self.current_series().is_some() {
            "Series Mode on for this folder"
        } else {
            "Series Mode off for this folder"
        };
        let notices = &self.0.ui.notices;
        notices.show_note(text, Duration::from_secs(2));
    }

    fn change_episode(&self, step: i32) {
        let target = self
            .selection()
            .and_then(|selection| selection.neighbor(step));
        if let Some((file, series)) = target {
            self.play_video(file, Some(series), true);
        }
    }

    /// Neither a key nor the desktop may start the video behind the question
    /// about it. The question has paused it, so there is nothing to pause.
    fn may_play(&self) -> bool {
        self.0.former.borrow().is_none()
    }

    pub fn play(&self) {
        if self.may_play() {
            self.0.player.play();
        }
    }

    pub fn toggle_playback(&self) {
        if self.may_play() {
            self.0.player.toggle_playback();
        }
    }

    /// Answers whether to resume. That can wait behind the question about the
    /// series, which comes first.
    fn answer_resume(&self, start: fn(&Player)) {
        if self.may_play() {
            self.0.session.note_seek();
            self.0.ui.pages.settle_resume(false);
            start(&self.0.player);
        }
    }

    /// Brings over the progress that the series has in a folder that is gone.
    /// Asks first if there is none here yet. `then` waits for the answer, or
    /// for the progress if there is no question, and is told whether the answer
    /// was yes. If there is nothing to bring over, it runs at once.
    /// Closing the window or opening something else is no answer.
    fn ask_former(
        &self,
        former: Option<(Arc<Series>, Former)>,
        request: OpenRequest,
        is_open: bool,
        then: impl FnOnce(&Window, bool) + 'static,
    ) {
        let Some((series, former)) = former else {
            return then(self, false);
        };
        if former.underway {
            return self.add_missing_progress(&series, &former, request, is_open, then);
        }
        let answer = |label, copy| {
            let weak = Rc::downgrade(&self.0);
            Answer::new(label, move || {
                if let Some(inner) = weak.upgrade() {
                    Window(inner).answer_former(copy);
                }
            })
        };
        let question = Question {
            folder: series.key(),
            heading: "Keep Your Place in This Series?",
            body: &former_summary(&former),
            detail: &format!("Old folder: {}", former.name),
            other: answer("Start Over", false),
            suggested: answer("Keep My Place", true),
            turn_off: None,
        };
        self.dismiss_continuation();
        let ui = &self.0.ui;
        ui.continuation.show(question);
        let player = &self.0.player;
        let plays_on = is_open && player.wants_to_play();
        player.pause();
        self.0.former.replace(Some(FormerQuestion {
            series,
            former,
            request,
            plays_on,
            then: Box::new(then),
        }));
        self.present_startup(None);
        ui.controls.reveal();
        ui.continuation.focus_suggested();
    }

    /// What was watched here stays as it is, so this needs no answer. A failed
    /// copy is tried again the next time. `then` runs once the places are
    /// known, so that a video opens at the right one, or after `OPEN_LIMIT`. A
    /// place that comes later is still taken up at the beginning of the video.
    fn add_missing_progress(
        &self,
        series: &Arc<Series>,
        former: &Former,
        request: OpenRequest,
        is_open: bool,
        then: impl FnOnce(&Window, bool) + 'static,
    ) {
        let weak = Rc::downgrade(&self.0);
        let (added_to, name) = (Arc::clone(series), former.name.clone());
        let waiting = Rc::new(Cell::new(Some(then)));
        let origin = weak.clone();
        let opens = Rc::clone(&waiting);
        let open = move || {
            let then = opens.take();
            if let Some(window) = Self::latest(&origin, request)
                && let Some(then) = then
            {
                then(&window, false);
            }
        };
        glib::timeout_add_local_once(OPEN_LIMIT, open.clone());
        let added = move |added: Option<Added>| {
            let window = weak.upgrade().map(Window);
            if let Some(window) = &window {
                window.report_failures();
            }
            // This window is about to open another video at its place.
            let then = waiting.take();
            let opens = then.is_some() && !is_open && Self::latest(&weak, request).is_some();
            waiting.set(then);
            glib::idle_add_local_once(open);
            let Some(added) = added.filter(|added| !added.is_empty()) else {
                return;
            };
            for window in Self::windows_with(&weak) {
                window.end_former_question(added_to.key(), true, None);
            }
            let windows = Self::windows_with(&weak).into_iter().filter(|window| {
                let opens = opens && Rc::as_ptr(&window.0) == weak.as_ptr();
                // Nobody has asked, so where the user has gone since counts.
                !opens && !window.0.session.has_sought()
            });
            Self::show_copied(windows, &added_to, &added.position_keys());
            let text = format!("Added what you watched in “{name}”");
            // After the video has been opened.
            glib::idle_add_local_once(move || {
                if let Some(window) = weak.upgrade().map(Window) {
                    window.offer_added_undo(&text, added_to, added);
                }
            });
        };
        self.0.progress.copy_former(series, former, added);
    }

    fn offer_added_undo(&self, text: &str, series: Arc<Series>, added: Added) {
        let weak = Rc::downgrade(&self.0);
        self.0.ui.notices.offer_undo(text, 10, move || {
            let Some(window) = weak.upgrade().map(Window) else {
                return;
            };
            let origin = weak.clone();
            let undone = move || {
                if let Some(window) = origin.upgrade().map(Window) {
                    window.report_failures();
                }
            };
            window.0.progress.undo_former(&series, &added, undone);
        });
    }

    /// Counts for every window of this series. A copy that failed is no answer.
    /// While one is on its way, neither button does anything.
    fn answer_former(&self, copy: bool) {
        let asked = self.0.former.borrow();
        let Some((series, former, request)) = asked
            .as_ref()
            .map(|asked| (asked.series.clone(), asked.former.clone(), asked.request))
        else {
            return;
        };
        drop(asked);
        let progress = &self.0.progress;
        if progress.is_changing(&Target::Former(series.key().to_owned())) {
            return;
        }
        let weak = Rc::downgrade(&self.0);
        let answered = series.clone();
        if !copy {
            progress.decline_former(&series, &former, move || {
                if let Some(window) = weak.upgrade().map(Window) {
                    window.report_failures();
                }
                // Start Over answers the question in every window, even
                // when the one that sent the answer has since closed.
                for window in Self::windows_with(&weak) {
                    let origin = Rc::as_ptr(&window.0) == weak.as_ptr();
                    window.end_former_question(answered.key(), false, origin.then_some(request));
                }
            });
            return;
        }
        progress.copy_former(&series, &former, move |added| {
            if let Some(window) = weak.upgrade().map(Window) {
                window.report_failures();
            }
            if let Some(added) = added {
                Self::former_kept(&weak, request, &answered, added);
            }
        });
    }

    /// The window that has asked can be closed or show something else by now.
    fn former_kept(origin: &Weak<Inner>, request: OpenRequest, series: &Arc<Series>, added: Added) {
        let asker = Self::latest(origin, request);
        for window in Self::windows_with(origin) {
            window.end_former_question(series.key(), true, None);
        }
        let windows = Self::windows_with(origin);
        Self::show_copied(windows, series, &added.position_keys());
        if asker.is_none() {
            return;
        }
        // After the video that waited for the answer has been opened.
        let weak = origin.clone();
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                Window(inner).confirm_place_kept(added.positions.receipt);
            }
        });
    }

    fn offer_former_undo(&self, series: Arc<Series>, former: Former) {
        let weak = Rc::downgrade(&self.0);
        let notices = &self.0.ui.notices;
        notices.offer_undo("Starting over", 10, move || {
            let Some(window) = weak.upgrade().map(Window) else {
                return;
            };
            let target = MediaTarget::capture(&window);
            let (kept, origin) = (Arc::clone(&series), weak.clone());
            window
                .0
                .progress
                .copy_former(&series, &former, move |added| {
                    let same_video = target.upgrade().is_some();
                    let window = origin.upgrade().map(Window);
                    if let Some(window) = &window {
                        window.report_failures();
                    }
                    let Some(added) = added else { return };
                    let windows = Self::windows_with(&origin);
                    Self::show_copied(windows, &kept, &added.position_keys());
                    if let Some(window) = window.filter(|_| same_video) {
                        window.confirm_place_kept(added.positions.receipt);
                    }
                });
        });
    }

    /// `copy` is the write of the positions, unless there were none. One that
    /// fails never succeeds, so then only the error appears.
    fn confirm_place_kept(&self, copy: Option<Receipt>) {
        if copy.as_ref().is_some_and(Receipt::pending) {
            self.0.unconfirmed_copy.replace(copy);
            return;
        }
        if copy.as_ref().is_some_and(Receipt::failed) {
            return;
        }
        let notices = &self.0.ui.notices;
        notices.show_note("Your place was kept", Duration::from_secs(2));
    }

    fn end_former_question(&self, series: &str, kept: bool, undo: Option<OpenRequest>) {
        let question = self
            .0
            .former
            .borrow_mut()
            .take_if(|question| question.series.key() == series);
        let Some(question) = question else { return };
        self.dismiss_continuation();
        if question.plays_on {
            self.0.player.play();
        }
        let weak = Rc::downgrade(&self.0);
        glib::idle_add_local_once(move || {
            if let Some(window) = Self::latest(&weak, question.request) {
                (question.then)(&window, kept);
                // Offer Undo only for the original request, after opening
                // its video. Starting that video advances the request.
                if undo == Some(question.request) {
                    window.offer_former_undo(question.series, question.former);
                }
            }
        });
    }

    fn show_copied(windows: impl IntoIterator<Item = Window>, series: &Series, copied: &[String]) {
        for window in windows {
            if window.has_episode_open(|key| copied.contains(key)) {
                window.skip_to_copied(series);
            }
        }
    }

    /// An episode that has only just begun would soon save that over the
    /// position copied for it. A seek would leave a moment for it, and the
    /// player refuses one while it is stopped or loading. Until a file that is
    /// loaded again has reached its position, nothing is saved.
    fn skip_to_copied(&self, series: &Series) {
        let Some(video) = self.0.session.video() else {
            return;
        };
        let here = self.viewed().map(|viewed| viewed.saved);
        let copied = self
            .0
            .progress
            .resume(&video.key, Some(series), false, true);
        let copied = copied.map_or(0, |(_, position)| position);
        if !continues_at_copied(here.as_ref(), copied) {
            return;
        }
        let plays = self.0.player.wants_to_play();
        let key = video.key.clone();
        let (file, found) = video.into_source();
        // Correct the current viewing immediately, preserving Pause.
        self.load_video(file, found, StartMode::Copied, key);
        if !plays {
            self.0.player.pause();
        }
    }

    fn update_series_buttons(&self) {
        let video = self.0.session.video();
        let selection = video.as_ref().and_then(|video| video.series.as_ref());
        let has_series = selection.is_some_and(|s| !s.series.episodes().is_empty());
        let has_previous = selection.is_some_and(|s| s.index > 0);
        let has_next = selection.is_some_and(SeriesSelection::has_next);
        let can_enable = !has_series
            && video
                .as_ref()
                .is_some_and(|video| video.file.is_native() && video.file.parent().is_some());
        let actions = &self.0.ui.actions;
        actions.series_mode(has_series, can_enable);
        let episodes = selection.map_or(0, |s| s.series.episodes().len());
        self.0.ui.controls.set_episodes(episodes);
        actions.series(has_series, has_previous, has_next);
        self.0.seek_bar.set_has_next(has_next);
        let panel = &self.0.ui.episode_panel;
        if !has_series {
            if panel.widget().is_visible() {
                panel.widget().set_visible(false);
                self.0.ui.controls.focus_episode_opener();
            }
            panel.clear();
        } else if panel.widget().is_visible() {
            self.refresh_episode_panel();
        }
    }

    fn toggle_episodes_panel(&self) {
        if self.0.ui.episode_panel.widget().is_visible() {
            self.close_episodes_panel();
            return;
        }
        if self.selection().is_none() {
            return;
        }
        // Include any newly completed episode before showing its checkmark.
        self.save_position();
        self.refresh_episode_panel();
        self.0.ui.episode_panel.widget().set_visible(true);
        self.focus_current_episode_row();
        self.0.ui.controls.reveal();
    }

    fn close_episodes_panel(&self) {
        self.0.ui.episode_panel.widget().set_visible(false);
        self.0.ui.controls.focus_episode_opener();
    }

    fn dismiss_episodes_panel_from_outside_press(&self, x: f64, y: f64) -> bool {
        let panel = self.0.ui.episode_panel.widget().clone();
        if !panel.is_visible()
            || widget_contains_point(panel.upcast_ref(), self.0.ui.root.upcast_ref(), x, y)
        {
            return false;
        }
        let picked = self.0.ui.root.pick(x, y, gtk::PickFlags::DEFAULT);
        if picked.is_some_and(|picked| {
            self.0.ui.controls.is_episode_opener(&picked) || self.0.ui.notices.is_undo(&picked)
        }) {
            return false;
        }
        // Keep focus with the actual click target; the explicit close action
        // still restores focus to the opener for keyboard use.
        panel.set_visible(false);
        true
    }

    fn present_slow_startup(&self) {
        if self.0.startup_presentation_pending.get() {
            self.0.ui.pages.still_opening();
        }
        self.present_startup(None);
    }

    fn present_startup(&self, video_size: Option<VideoSize>) {
        // Claim presentation before GTK can deliver any nested signals.
        if !self.0.startup_presentation_pending.take() {
            return;
        }
        if let Some(size) = video_size {
            self.0.geometry.startup_size(size);
        }
        if let Some(timer) = self.0.startup_presentation_timer.borrow_mut().take() {
            timer.remove();
        }
        self.0.ui.root.present();
    }

    fn step_frame(&self, forward: bool) {
        if !self.0.ui.pages.video_shown() {
            return;
        }
        if !self.0.player.step_frame(forward) {
            return;
        }
        self.0.session.note_seek();
        self.0.seek_bar.reset();
        self.0.ui.controls.stepped(forward);
    }

    fn step_rate(&self, step: i32) {
        let rates = crate::player::SUPPORTED_RATES;
        let current = self.0.player.rate();
        let index = rates
            .iter()
            .position(|v| (*v - current).abs() < 0.01)
            .unwrap_or(1) as i32;
        let last = rates.len() as i32 - 1;
        let next = rates[(index + step).clamp(0, last) as usize];
        self.0.player.set_rate(next);
    }

    fn update_idle_inhibition(&self) {
        let root = &self.0.ui.root;
        let wanted = self.0.player.state() == PlayerState::Playing
            && root.is_mapped()
            && !root.is_suspended()
            && self.0.geometry.aspect().is_some()
            && self.0.ui.pages.video_shown()
            && self.0.session.is_confirmed();
        self.0.set_idle_inhibited(wanted);
    }

    fn note_viewing_start(&self) {
        let player = &self.0.player;
        if player.state() == PlayerState::Playing {
            self.0.session.note_viewing(|| player.history_position());
        }
    }

    fn on_player_event(&self, event: &PlayerEvent) {
        self.0.crash_context.borrow_mut().observe(event);
        match event {
            PlayerEvent::MediaInvalidated => {
                self.0.seek_bar.reset();
                self.0.set_idle_inhibited(false);
                self.0.session.invalidated();
            }
            PlayerEvent::UriLoaded(uri) => {
                self.0.session.loaded(uri);
                self.return_freed_memory();
            }
            PlayerEvent::State(state) => {
                let state = *state;
                if state == PlayerState::Stopped {
                    self.0.ui.chapters.cancel_skip();
                }
                let controls = &self.0.ui.controls;
                controls.update_play_button(state == PlayerState::Playing);
                // Paused also marks the preroll before a saved position.
                let busy = state == PlayerState::Buffering
                    || (state == PlayerState::Paused && self.0.player.loading());
                controls.set_busy(busy);
                if state == PlayerState::Playing {
                    self.note_viewing_start();
                    self.0.ui.pages.playing();
                    controls.playing();
                }
                let prepare_window = state == PlayerState::Buffering
                    && self.0.startup_presentation_pending.get()
                    && !self.0.ui.root.is_realized();
                // Create the surface and renderer while GStreamer prerolls.
                // Only present_startup may map the window and choose its size.
                if prepare_window {
                    gtk::prelude::WidgetExt::realize(&self.0.ui.root);
                }
                if state == PlayerState::Paused {
                    self.resolve_restore_prompt();
                    self.checkpoint();
                    controls.paused();
                }
                self.0.subtitles.apply_pending();
                self.update_idle_inhibition();
            }
            PlayerEvent::Stalled(stalled) => {
                // The end of a stall may be the start of another video.
                let busy = *stalled || self.0.player.loading();
                self.0.ui.controls.set_busy(busy);
                // The spinner hides with the controls.
                let note = stalled.then_some("Waiting for the file…");
                self.0.ui.notices.set_lasting_note(note);
            }
            PlayerEvent::Position(position) => {
                if position.is_some() {
                    self.note_viewing_start();
                }
                self.0.seek_bar.update_position(*position);
            }
            PlayerEvent::Duration => {
                self.remember_duration();
                self.0.seek_bar.update_position(None);
            }
            PlayerEvent::SeekDone(position) => {
                let landing = position.map(|p| p.nseconds());
                self.0.seek_bar.seek_done(landing);
                if self.0.player.state() == PlayerState::Paused {
                    self.0.ui.controls.set_busy(false);
                }
                // GstPlay may coalesce a skip with a later seek back into
                // the intro. Re-evaluate the action at the actual landing.
                self.0.ui.chapters.cancel_skip();
                self.0.seek_bar.update_position(*position);
                // A seek away from EOS retires the end position first.
                if self.0.player.state() == PlayerState::Paused {
                    self.checkpoint();
                }
                self.0.subtitles.apply_pending();
            }
            PlayerEvent::VideoGeometryHint { load_id, hint } => {
                let session = &self.0.session;
                let current = self.0.startup_presentation_pending.get()
                    && session.is_confirmed()
                    && session.is_latest_open();
                if current
                    && self
                        .0
                        .player
                        .media_snapshot()
                        .is_some_and(|media| media.id == *load_id)
                {
                    self.present_startup(Some(VideoSize::Hint {
                        aspect: hint.aspect(),
                        height: hint.height(),
                    }));
                }
            }
            PlayerEvent::AudioTrack(id) => self.0.ui.actions.audio_track(id),
            PlayerEvent::Title(title) => self.0.ui.controls.set_title(title),
            PlayerEvent::MediaInfo {
                title,
                audio_tracks,
                subtitle_tracks,
                selected_audio_track,
                selected_subtitle_track,
                video_size,
                video_pixel_aspect_ratio,
            } => {
                self.0.subtitles.prepare_resume(subtitle_tracks);
                self.remember_duration();
                let title = title.clone().unwrap_or_else(|| self.file_name());
                self.0.ui.controls.set_title(&title);
                self.populate_tracks(audio_tracks, subtitle_tracks);
                if let Some(dimensions) = *video_size
                    && let Some(size) = VideoSize::decoded(
                        dimensions,
                        *video_pixel_aspect_ratio,
                        self.0.player.video_aspect_ratio(),
                    )
                {
                    if self.0.startup_presentation_pending.get() {
                        self.present_startup(Some(size));
                    } else {
                        self.0.geometry.video_changed(size);
                    }
                }
                let audio = selected_audio_track
                    .and_then(|index| audio_tracks.get(index as usize))
                    .map(|track| &track.id);
                self.0.ui.actions.tracks(audio, *selected_subtitle_track);
                self.0.subtitles.apply_pending();
                self.update_idle_inhibition();
            }
            PlayerEvent::RateChanged(rate) => self.0.ui.actions.rate_changed(*rate),
            PlayerEvent::FrameStepUnavailable => {
                // A key queued during a seek can fail after we showed its arrow.
                self.0.ui.controls.step_unavailable();
                let notices = &self.0.ui.notices;
                notices.show_note("No video frame at this position", Duration::from_secs(2));
                self.0.subtitles.apply_pending();
            }
            PlayerEvent::FrameStepped(position) => {
                self.0.seek_bar.update_position(Some(*position));
                self.0.subtitles.apply_pending();
            }
            PlayerEvent::EndOfStream => {
                self.0.seek_bar.reset();
                let position = self.0.player.history_position();
                self.0.session.ended(position);
                self.save_position();
                self.0.session.end_viewing();
            }
            PlayerEvent::Chapters { uri, chapters } => {
                let video = self.0.session.video();
                if video.is_none_or(|video| video.file.uri() != *uri) {
                    return;
                }
                self.0.seek_bar.set_chapters(chapters);
            }
            PlayerEvent::Warning(text) => eprintln!("GStreamer warning: {text}"),
            PlayerEvent::ExternalSubtitleNotSelected => {
                eprintln!(
                    "GStreamer warning: {}",
                    crate::player::EXTERNAL_SUBTITLE_NOT_SELECTED
                );
                self.0
                    .ui
                    .notices
                    .toast(crate::player::EXTERNAL_SUBTITLE_NOT_SELECTED);
            }
            PlayerEvent::Error {
                message,
                technical_details,
            } => {
                self.0.set_idle_inhibited(false);
                self.present_startup(None);
                self.save_position();
                self.show_error(message, technical_details)
            }
            PlayerEvent::MissingPlugins { items, error } => {
                self.0.set_idle_inhibited(false);
                self.present_startup(None);
                if *error {
                    self.save_position();
                } else {
                    self.0.player.pause();
                }
                self.show_missing_plugins(items, *error);
            }
            PlayerEvent::VolumeChanged(volume) => {
                self.0.ui.volume.sync(*volume);
            }
        }
    }

    pub(crate) fn seek(&self, position: gst::ClockTime) {
        let player = &self.0.player;
        let origin = player.seek_origin();
        self.0.session.note_seek();
        if player.seek(position)
            && let (Some(origin), Some(duration)) = (origin, player.duration())
        {
            let [from, to, duration] = [origin, position, duration].map(|time| time.nseconds());
            self.0.ui.chapters.way_back.jump(from, to, duration);
        }
    }

    fn return_to_spot(&self) {
        let way_back = &self.0.ui.chapters.way_back;
        let Some(spot) = way_back.spot() else { return };
        self.0.session.note_seek();
        self.0.ui.chapters.cancel_skip();
        if self.0.player.seek(gst::ClockTime::from_nseconds(spot)) {
            way_back.returned();
        }
    }

    fn skip_seconds(&self, seconds: i64) {
        self.0.session.note_seek();
        self.0.player.skip_seconds(seconds);
    }

    fn skip_intro(&self) {
        let player = &self.0.player;
        let chapters = &self.0.ui.chapters;
        let duration = player.duration().map(|v| v.nseconds());
        let origin = player.seek_origin();
        let Some(target) = chapters.end_of_intro(duration, || origin.map(|v| v.nseconds())) else {
            return;
        };
        let video = MediaTarget::capture(self);
        self.0.session.note_seek();
        if player.seek(gst::ClockTime::from_nseconds(target)) && video.upgrade().is_some() {
            chapters.skipping_to(target);
        }
    }

    fn seek_chapter(&self, forward: bool) {
        let player = &self.0.player;
        if !self.0.session.is_confirmed() {
            return;
        }
        let Some(position) = player.seek_origin() else {
            return;
        };
        let chapters = &self.0.ui.chapters;
        if let Some(target) = chapters.neighbor(position.nseconds(), forward)
            && player.state() != PlayerState::Stopped
            && player.media_snapshot().is_some_and(|media| {
                media.seekable
                    && media
                        .duration
                        .is_none_or(|duration| target < duration.nseconds())
            })
        {
            self.seek(gst::ClockTime::from_nseconds(target));
        }
    }

    fn show_open_error(&self, file: &gio::File, error: &io::Error) {
        let reason = match error.kind() {
            io::ErrorKind::InvalidInput => "The file address is invalid.",
            io::ErrorKind::NotFound => "The file could not be found. Its name may be incomplete.",
            io::ErrorKind::IsADirectory => "The file address points to a folder.",
            _ => "The file could not be accessed.",
        };
        // A failed drop or selection must not hide ongoing playback or bind
        // a retry button to the previously loaded video.
        if self.0.session.video().is_some() {
            let toast = plain_toast(reason);
            toast.set_button_label(Some("Open Video"));
            toast.set_action_name(Some(Command::OpenVideo.detailed()));
            self.0.ui.notices.add_toast(toast);
            return;
        }
        let message = format!("{reason} Use Open Video to select the file directly.");
        let mut details = format!(
            "Chroma Pattern file open error\nURI from GIO: {}\nReason: {error}",
            file.uri()
        );
        if let Some(path) = file.path() {
            details.push_str(&format!("\nNative path: {}", path.display()));
        }
        let open = gtk::Button::with_label("Open Video");
        open.set_action_name(Some(Command::OpenVideo.detailed()));
        self.show_error_page("Unable to Open Video", &message, &details, open);
    }

    fn show_error(&self, text: &str, technical_details: &str) {
        let retry = gtk::Button::with_label("Try Again");
        let target = MediaTarget::capture(self);
        retry.connect_clicked(move |_| target.reload());
        self.show_error_page("Unable to Play Video", text, technical_details, retry);
    }

    fn show_error_page(
        &self,
        title: &str,
        text: &str,
        technical_details: &str,
        action: gtk::Button,
    ) {
        action.add_css_class("suggested-action");
        let copy = gtk::Button::with_label("Copy Technical Details");
        let detail = technical_details.to_owned();
        let weak = Rc::downgrade(&self.0);
        copy.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                if let Some(display) = gtk::gdk::Display::default() {
                    display.clipboard().set_text(&detail);
                }
                inner.ui.notices.toast("Details copied");
            }
        });
        self.0.ui.pages.show_error(title, text, &[action, copy]);
    }

    fn show_missing_plugins(&self, items: &[crate::player::MissingPlugin], error: bool) {
        let detail = items
            .iter()
            .map(|item| item.description.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let install_supported = crate::plugins::supported();
        let text = if install_supported {
            format!("Codecs are required to play this video. {detail}")
        } else if std::env::var_os("FLATPAK_ID").is_some() {
            format!(
                "Flatpak could not find {detail}.\n\nCheck that the codecs-extra extension is installed, then restart Chroma Pattern."
            )
        } else {
            format!("The required codecs could not be found on your system. {detail}")
        };
        let mut buttons = Vec::new();
        if !error {
            let try_anyway = gtk::Button::with_label("Try Anyway");
            let target = MediaTarget::capture(self);
            try_anyway.connect_clicked(move |_| {
                if let Some(window) = target.upgrade() {
                    window.0.ui.pages.show_video();
                    window.0.player.play();
                }
            });
            buttons.push(try_anyway);
        }
        if install_supported {
            let install = gtk::Button::with_label("Install Codecs…");
            install.add_css_class("suggested-action");
            let details: Vec<String> = items.iter().map(|item| item.detail.clone()).collect();
            let target = MediaTarget::capture(self);
            install.connect_clicked(move |_| {
                let target = target.clone();
                crate::plugins::install(details.clone(), move |result| {
                    let Some(window) = target.upgrade() else {
                        return;
                    };
                    let pages = &window.0.ui.pages;
                    match result {
                        crate::plugins::InstallResult::Installed => window.reload_video(),
                        crate::plugins::InstallResult::NotFound => pages
                            .explain_missing_plugins("No installer could provide these codecs."),
                        crate::plugins::InstallResult::Failed => pages
                            .explain_missing_plugins("Codec installation was cancelled or failed."),
                    }
                });
            });
            buttons.push(install);
        }
        let retry = gtk::Button::with_label("Try Again");
        let target = MediaTarget::capture(self);
        retry.connect_clicked(move |_| target.reload());
        buttons.push(retry);
        self.0.ui.pages.show_missing_plugins(&text, error, &buttons);
    }

    // Coalesce surface changes and let GTK finish allocating the window before
    // reading its content size or moving controls between containers.
    fn update_control_layout(&self, width: i32, height: i32) {
        let ui = &self.0.ui;
        if !ui.controls.resize(width, height) {
            return;
        }
        let compact = ui.controls.is_compact();
        self.0.seek_bar.set_compact(compact);
        ui.continuation.set_layout(compact, width, height);
        ui.episode_panel.set_layout(height);
        ui.notices.set_compact(compact);
        ui.pages.set_compact(compact);
    }

    /// Every load brings new streaming threads, each with its own allocator
    /// pool. The C library keeps what they free, so memory use grew with every
    /// episode. Return it once the new file has settled, and only once after a
    /// run of quick changes. This takes a millisecond or two, on a worker thread.
    fn return_freed_memory(&self) {
        if let Some(id) = self.0.release_timer.borrow_mut().take() {
            id.remove();
        }
        let weak = Rc::downgrade(&self.0);
        *self.0.release_timer.borrow_mut() = Some(glib::timeout_add_local_once(
            Duration::from_secs(1),
            move || {
                if let Some(inner) = weak.upgrade() {
                    inner.release_timer.borrow_mut().take();
                }
                drop(gio::spawn_blocking(|| {
                    // SAFETY: malloc_trim is thread safe and has no preconditions.
                    unsafe { libc::malloc_trim(0) }
                }));
            },
        ));
    }

    fn choose_file(&self, folder: bool) {
        let dialog = gtk::FileDialog::builder()
            .title(if folder {
                "Open Series Folder"
            } else {
                "Open Video"
            })
            .accept_label("Open")
            .modal(false)
            .build();
        if !folder {
            set_video_filters(&dialog);
        }
        // The parent of a single-file grant is a portal ID, not a folder
        // the user can browse when opening the series.
        if let Some(video) = self.0.session.video()
            && !crate::media_identity::is_single_file_grant(&video.file)
            && let Some(parent) = video.file.parent()
        {
            dialog.set_initial_folder(Some(&parent));
        }
        let weak = Rc::downgrade(&self.0);
        let on_selected = move |result| {
            if let (Some(inner), Ok(file)) = (weak.upgrade(), result) {
                let window = Window(inner);
                if folder {
                    window.open_series_folder(file);
                } else {
                    window.open_video(file);
                }
            }
        };
        if folder {
            dialog.select_folder(
                Some(&self.0.ui.root),
                Some(&self.0.file_dialogs),
                on_selected,
            );
        } else {
            dialog.open(
                Some(&self.0.ui.root),
                Some(&self.0.file_dialogs),
                on_selected,
            );
        }
    }

    fn choose_subtitle_file(&self) {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Subtitles"));
        for suffix in crate::subtitles::SUBTITLE_EXTENSIONS {
            filter.add_suffix(suffix);
        }
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let dialog = gtk::FileDialog::builder()
            .title("Choose Subtitles")
            .accept_label("Open")
            .modal(false)
            .filters(&filters)
            .default_filter(&filter)
            .build();
        if let Some(parent) = self.0.session.video().and_then(|v| v.file.parent()) {
            dialog.set_initial_folder(Some(&parent));
        }
        let target = MediaTarget::capture(self);
        dialog.open(
            Some(&self.0.ui.root),
            Some(&self.0.file_dialogs),
            move |result| {
                if let (Some(window), Ok(file)) = (target.upgrade(), result) {
                    window.0.subtitles.use_file(&file);
                }
            },
        );
    }

    fn attach_series_folder(
        &self,
        series: Arc<Series>,
        former: Option<Former>,
        request: OpenRequest,
    ) {
        let attached = Arc::clone(&series);
        self.remember_series(&series, request, move |window| {
            window.series_folder_attached(attached, former, request);
        });
    }

    fn series_folder_attached(
        &self,
        series: Arc<Series>,
        former: Option<Former>,
        request: OpenRequest,
    ) {
        let current_episode = self.0.session.video().and_then(|video| {
            let index = series.episode_index(&video.file)?;
            Some((video.file, index))
        });
        let former = former.map(|former| (series.clone(), former));
        if let Some((file, index)) = current_episode {
            self.attach_current_series(series.clone(), index);
            self.ask_former(former, request, true, move |window, _| {
                // Series Mode can be off again by now.
                if window.current_series().is_some() {
                    window.offer_continuation(&series, &file, request);
                }
            });
            return;
        }
        self.ask_former(former, request, false, move |window, _| {
            let continuation = series.continuation(&window.0.progress.history());
            let episode = continuation
                .map(|c| c.0)
                .unwrap_or_else(|| series.episodes()[0].clone());
            window.play_video(episode, Some(series), true);
        });
    }

    fn edit_series_ending(&self) {
        let Some(series) = self.current_series() else {
            return;
        };
        if !series.keys_ready() {
            self.prepare_series_action(&series, Window::edit_series_ending);
            return;
        }
        let row = adw::SpinRow::with_range(0.0, 3600.0, 1.0);
        row.set_title("Seconds remaining");
        row.set_subtitle("Set to 0 to require playback to reach the end.");
        let original = self.0.progress.ending_seconds(&series);
        row.set_value(original.unwrap_or(DEFAULT_ENDING_SECONDS) as f64);
        let group = adw::PreferencesGroup::new();
        group.add(&row);
        let dialog = adw::AlertDialog::builder()
            .heading("When to Mark Episodes as Watched")
            .body("Automatically mark an episode as watched when you stop with this much time left or less. Applies to this series only.")
            .extra_child(&group)
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("default", "Use Default");
        dialog.add_response("save", "Save");
        dialog.set_close_response("cancel");
        dialog.set_default_response(Some("save"));
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        let weak = Rc::downgrade(&self.0);
        dialog.connect_response(None, move |_, response| {
            let seconds = match response {
                "default" => None,
                "save" => Some(row.value() as u32),
                _ => return,
            };
            let Some(inner) = weak.upgrade() else { return };
            inner
                .progress
                .set_ending_seconds(&series, original, seconds);
            Window(inner).report_failures();
        });
        dialog.present(Some(&self.0.ui.root));
    }

    fn save_screenshot(&self) {
        let paintable = self.0.player.paintable();
        let width = paintable.intrinsic_width();
        let height = paintable.intrinsic_height();
        if width <= 0 || height <= 0 {
            self.0
                .ui
                .notices
                .toast("Cannot take a screenshot before the video is ready");
            return;
        }
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(&snapshot, width as f64, height as f64);
        let Some(node) = snapshot.to_node() else {
            self.0
                .ui
                .notices
                .toast("Could not capture this video frame");
            return;
        };
        let Some(renderer) = self.0.ui.root.native().and_then(|native| native.renderer()) else {
            self.0
                .ui
                .notices
                .toast("Could not create a screenshot renderer");
            return;
        };
        let viewport = gtk::graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
        let texture = renderer.render_texture(&node, Some(&viewport));
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let dialog = gtk::FileDialog::builder()
            .title("Save Screenshot")
            .accept_label("Save")
            .modal(false)
            .initial_name(format!("{APP_NAME}-{stamp}.png"))
            .build();
        let weak = Rc::downgrade(&self.0);
        dialog.save(
            Some(&self.0.ui.root),
            Some(&self.0.file_dialogs),
            move |result| {
                let (Some(inner), Ok(file)) = (weak.upgrade(), result) else {
                    return;
                };
                let hold = inner.app.hold();
                glib::spawn_future_local(async move {
                    let _hold = hold;
                    let saved = gio::spawn_blocking(move || {
                        file.path()
                            .is_some_and(|path| texture.save_to_png(path).is_ok())
                    })
                    .await;
                    if let Some(inner) = weak.upgrade() {
                        inner.ui.notices.toast(if matches!(saved, Ok(true)) {
                            "Screenshot saved"
                        } else {
                            "Could not save screenshot"
                        });
                    }
                });
            },
        );
    }
    fn populate_tracks(&self, audio: &[AudioTrack], subtitles: &[SubtitleTrack]) {
        self.0.ui.menus.set_audio(audio);
        self.0.audio.set_tracks(audio);
        self.0.subtitles.set_tracks(subtitles);
    }

    // Empty history leaves the snapshot unkeyed. The first panel or subtitle
    // review may need those identities while video is already playing.
    fn prepare_series_action(&self, series: &Arc<Series>, ready: fn(&Window)) {
        let target = MediaTarget::capture(self);
        let series = series.clone();
        glib::spawn_future_local(async move {
            let prepared = series.prepare_keys().await;
            let Some(window) = target.upgrade() else {
                return;
            };
            let current = window
                .current_series()
                .is_some_and(|current| Arc::ptr_eq(&current, &series));
            if !current {
                return;
            }
            if prepared {
                ready(&window);
            } else {
                window.0.ui.episode_panel.widget().set_visible(false);
                window
                    .0
                    .ui
                    .notices
                    .toast("Could not read episode identities");
            }
        });
    }

    fn refresh_episode_panel(&self) {
        let Some(SeriesSelection { series, index }) = self.selection() else {
            return;
        };
        if !series.keys_ready() {
            self.0.ui.episode_panel.show_loading(&series);
            self.prepare_series_action(&series, |window| {
                if window.0.ui.episode_panel.widget().is_visible() {
                    window.refresh_episode_panel();
                    window.focus_current_episode_row();
                }
            });
            return;
        }
        let statuses = self.0.progress.remember_watched(&series);
        self.report_failures();
        let panel = &self.0.ui.episode_panel;
        let weak = Rc::downgrade(&self.0);
        let weak_range = weak.clone();
        let weak_watched = weak.clone();
        panel.refresh(&series, Some(index), statuses, move || {
            // Rows may be reused across opens of the same files. Resolve the
            // selection from the live snapshot, including its current mode.
            let on_open = Rc::new(move |index: usize| {
                let Some(window) = weak.upgrade().map(Window) else {
                    return;
                };
                let Some(selection) = window.selection() else {
                    return;
                };
                let SeriesSelection {
                    series,
                    index: current,
                } = selection;
                if index == current {
                    window.close_episodes_panel();
                } else if let Some(file) = series.episodes().get(index) {
                    window.play_video(file.clone(), Some(series), true);
                }
            });
            let on_range = Rc::new(move |last: usize, watched: bool, done: RangeMarked| {
                if let Some(inner) = weak_range.upgrade() {
                    Window(inner).mark_episodes_through(last, watched, done);
                }
            });
            let on_watched = Rc::new(move |series: &Series, index, watched, title: &str| {
                weak_watched
                    .upgrade()
                    .is_some_and(|inner| Window(inner).mark_episode(series, index, watched, title))
            });
            EpisodePanelCallbacks {
                on_open,
                on_range,
                on_watched,
            }
        });
    }

    /// Only reads, unlike `refresh_episode_panel`, whose own edits would bring it
    /// here again. A hidden list is brought up to date when it opens.
    fn show_watched_marks(&self) {
        let panel = &self.0.ui.episode_panel;
        if let Some(series) = self.current_series()
            && panel.widget().is_visible()
            && series.keys_ready()
        {
            let statuses = series.watched_statuses(&self.0.progress.history());
            panel.update_marks(&series, statuses);
        }
    }

    fn range_key_pressed(
        &self,
        key: gtk::gdk::Key,
        modifiers: gtk::gdk::ModifierType,
    ) -> glib::Propagation {
        let ui = &self.0.ui;
        let focus = gtk::prelude::RootExt::focus(&ui.root)
            .filter(|_| ui.episode_panel.widget().is_visible() && ui.root.gets_focus_visible());
        ui.episode_panel.range().key_pressed(key, modifiers, focus)
    }

    /// Returns false if the mark could not be changed.
    fn mark_episode(&self, series: &Series, index: usize, watched: bool, title: &str) -> bool {
        let changed = self.0.progress.set_watched(series, index, watched, title);
        self.report_failures();
        changed
    }

    fn mark_episodes_through(&self, last: usize, watched: bool, done: RangeMarked) {
        let Some(series) = self.current_series() else {
            return done(false);
        };
        // The next one depends on what this one does to the list.
        let target = Target::Range(series.key().to_owned());
        if self.0.progress.is_changing(&target) {
            return done(false);
        }
        let open: Vec<_> = self
            .series_windows()
            .into_iter()
            .filter(|window| window.has_episode_open(|key| series.keys()[..=last].contains(key)))
            .collect();
        let viewed = open.iter().filter_map(Window::viewed).collect();
        let weak = Rc::downgrade(&self.0);
        let marked = move |change: Option<WatchedChange>| {
            done(change.is_some());
            if let Some(change) = &change
                && !watched
            {
                // Watching on from here is a new viewing, which can complete
                // the episode again. This window can be closed by now, and an
                // episode can have been opened since.
                for window in Self::windows_with(&weak) {
                    if window.has_episode_open(|key| change.contains(key)) {
                        window.0.session.end_viewing();
                        window.note_viewing_start();
                    }
                }
            }
            let Some(window) = weak.upgrade().map(Window) else {
                return;
            };
            window.report_failures();
            if let Some(change) = change.filter(|change| change.len() > 0) {
                window.offer_range_undo(change, watched);
            }
        };
        let progress = &self.0.progress;
        progress.mark_through(&series, last, watched, viewed, marked);
    }

    fn has_episode_open(&self, matches: impl FnOnce(&String) -> bool) -> bool {
        let video = self.0.session.video();
        video.is_some_and(|video| video.is_episode() && matches(&video.key))
    }

    fn offer_range_undo(&self, change: WatchedChange, watched: bool) {
        let count = change.len();
        let text = format!(
            "Marked {count} {} as {}",
            if count == 1 { "episode" } else { "episodes" },
            if watched { "watched" } else { "unwatched" },
        );
        let weak = Rc::downgrade(&self.0);
        self.0.ui.notices.offer_undo(&text, 0, move || {
            let Some(window) = weak.upgrade().map(Window) else {
                return;
            };
            window.0.progress.undo(&change);
            window.report_failures();
        });
    }
    fn edit_series_subtitles(&self) {
        if let Some(done) = subtitles::pending_write() {
            let target = MediaTarget::capture(self);
            glib::spawn_future_local(async move {
                let _ = done.recv().await;
                if let Some(window) = target.upgrade() {
                    window.edit_series_subtitles();
                }
            });
            return;
        }
        let Some(series) = self.current_series() else {
            return;
        };
        if !series.keys_ready() {
            self.prepare_series_action(&series, |window| {
                if window.0.ui.root.visible_dialog().is_none() {
                    window.edit_series_subtitles();
                }
            });
            return;
        }
        self.0
            .subtitles
            .edit_series(&self.0.ui.root, &self.0.file_dialogs);
    }

    fn focus_current_episode_row(&self) {
        let button = { self.0.ui.episode_panel.focus_current() };
        if let Some(button) = button {
            button.grab_focus();
        }
    }
}

fn disconnect_gtk_settings_handlers(inner: &Inner) {
    if let Some((settings, handlers)) = inner.gtk_settings_handlers.borrow_mut().take() {
        for handler in handlers {
            settings.disconnect(handler);
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.disconnect_removed_handler();
        self.set_idle_inhibited(false);
        disconnect_gtk_settings_handlers(self);
    }
}

impl Inner {
    fn disconnect_removed_handler(&self) {
        if let Some(id) = self.removed_handler.take() {
            self.app.disconnect(id);
        }
    }

    fn set_idle_inhibited(&self, wanted: bool) {
        let cookie = self.idle_inhibitor.get();
        if wanted && cookie == 0 {
            let cookie = self.app.inhibit(
                Some(&self.ui.root),
                gtk::ApplicationInhibitFlags::IDLE,
                Some("Playing a video"),
            );
            self.idle_inhibitor.set(cookie);
        } else if !wanted && cookie != 0 {
            self.idle_inhibitor.set(0);
            self.app.uninhibit(cookie);
        }
    }
}

/// `selected` was found through this series, so its folder is known already.
/// An episode from the list can still be a link that leads to another folder.
fn continuation_to_offer(
    series: &Series,
    selected: &gio::File,
    history: &History,
) -> Option<(gio::File, u64)> {
    let continuation = series.continuation(history)?;
    let target_index = series.episode_index(&continuation.0)?;
    if series.index_in_folder(selected) == Some(target_index) {
        return None;
    }
    Some(continuation)
}

fn widget_contains_point(
    widget: &gtk::Widget,
    coordinate_widget: &gtk::Widget,
    x: f64,
    y: f64,
) -> bool {
    widget
        .compute_bounds(coordinate_widget)
        .is_some_and(|bounds| {
            x >= f64::from(bounds.x())
                && x <= f64::from(bounds.x() + bounds.width())
                && y >= f64::from(bounds.y())
                && y <= f64::from(bounds.y() + bounds.height())
        })
}

fn build_ui(app: &adw::Application, settings: &gio::Settings) -> (Ui, SubtitleMenu) {
    let root = adw::ApplicationWindow::builder()
        .application(app)
        .title(APP_NAME)
        .default_width(800)
        .default_height(500)
        .width_request(geometry::BASE_MINIMUM.0)
        .height_request(geometry::BASE_MINIMUM.1)
        .build();
    if settings.boolean("is-maximized") {
        root.maximize();
    }
    root.set_icon_name(Some(APP_ID));
    let outer = gtk::Overlay::new();
    root.set_content(Some(&outer));
    let video_overlay = gtk::Overlay::new();
    video_overlay.set_hexpand(true);
    video_overlay.set_vexpand(true);
    video_overlay.add_css_class("background");
    let picture = gtk::Picture::new();
    picture.set_can_shrink(true);
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    let offload = gtk::GraphicsOffload::new(Some(&picture));
    offload.set_black_background(true);
    video_overlay.set_child(Some(&offload));
    let actions = Actions::new();
    let subtitle_menu = SubtitleMenu::new(&actions);
    let menus = Menus::new(&subtitle_menu.model, &actions);
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text("Main Menu")
        .menu_model(&menus.primary)
        .primary(true)
        .build();

    let remaining = settings.enum_("end-timestamp-type") == 1;
    let seek_widgets = SeekWidgets::new(
        &video_overlay,
        &picture,
        remaining,
        actions.get(Command::SkipIntro),
        actions.get(Command::ReturnToSpot),
    );
    let volume = VolumeControls::new();
    let controls = Controls::new(&root, &video_overlay, &volume, &seek_widgets, &menus);
    let notices = Notices::new(&video_overlay, controls.header());

    let step_arrow = StepArrow::new(&video_overlay);
    controls.attach_chapter_buttons();
    let pages = Pages::new(actions.get(Command::Screenshot), &menu_button, &controls);
    pages.add_resume_question(&video_overlay);
    seek_widgets
        .preview
        .attach(&video_overlay, &seek_widgets.scale);
    seek_widgets.way_back.attach(&video_overlay);
    let episode_panel = EpisodePanel::new();
    controls.attach_panel(&episode_panel);
    let click = gtk::GestureClick::new();
    click.set_button(1);
    let fullscreen = actions.get(Command::ToggleFullscreen).clone();
    let weak_episodes = episode_panel.widget().downgrade();
    let weak_overlay_for_hit_test = video_overlay.downgrade();
    click.connect_released(move |_, n, x, y| {
        if let (Some(panel), Some(overlay)) =
            (weak_episodes.upgrade(), weak_overlay_for_hit_test.upgrade())
            && panel.is_visible()
            && widget_contains_point(panel.upcast_ref(), overlay.upcast_ref(), x, y)
        {
            return;
        }
        if n % 2 == 0 {
            fullscreen.activate(None);
        }
    });
    video_overlay.add_controller(click);
    let context = gtk::GestureClick::new();
    context.set_button(gtk::gdk::BUTTON_SECONDARY);
    let weak_episodes = episode_panel.widget().downgrade();
    let weak_overlay = video_overlay.downgrade();
    let context_menus = menus.clone();
    context.connect_pressed(move |_, _, x, y| {
        let Some(overlay) = weak_overlay.upgrade() else {
            return;
        };
        if let Some(panel) = weak_episodes.upgrade()
            && panel.is_visible()
            && widget_contains_point(panel.upcast_ref(), overlay.upcast_ref(), x, y)
        {
            return;
        }

        context_menus.popup_options(&overlay, x as i32, y as i32);
    });
    video_overlay.add_controller(context);
    outer.set_child(Some(pages.with_video(&video_overlay)));
    let continuation = ContinuationPrompt::new(pages.background());
    outer.add_overlay(&continuation.card);
    let panel = episode_panel.widget().upcast_ref();
    notices.attach_toasts(&outer, controls.header(), panel);
    let drag_hint = adw::StatusPage::builder()
        .icon_name("video-x-generic-symbolic")
        .title("Drop Video to Play")
        .build();
    drag_hint.add_css_class("showtime-dragging-area-highlight");
    drag_hint.set_visible(false);
    drag_hint.set_can_target(false);
    outer.add_overlay(&drag_hint);
    seek_widgets.end.connect_clicked({
        let settings = settings.clone();
        let controls = Rc::downgrade(&controls);
        move |_| {
            let n = if settings.enum_("end-timestamp-type") == 0 {
                1
            } else {
                0
            };
            settings.set_enum("end-timestamp-type", n).ok();
            if let Some(controls) = controls.upgrade() {
                controls.reveal();
            }
        }
    });
    let ui = Ui {
        root,
        actions,
        pages,
        continuation,
        drag_hint,
        picture,
        chapters: seek_widgets,
        video_overlay,
        episode_panel,
        notices,
        step_arrow,
        controls,
        menus,
        volume,
        settings: settings.clone(),
    };
    (ui, subtitle_menu)
}

fn set_video_filters(dialog: &gtk::FileDialog) {
    // KDE Frameworks before 6.20 hides every file for a video/* filter.
    // Offer the same concrete types as the file manager's Open With menu.
    let video = gtk::FileFilter::new();
    video.set_name(Some("Video"));
    let types = include_str!("../data/io.github.filipboive.ChromaPattern.desktop")
        .lines()
        .find_map(|line| line.strip_prefix("MimeType="))
        .expect("desktop entry must declare video types");
    for mime in types.split_terminator(';') {
        video.add_mime_type(mime);
    }
    let all = gtk::FileFilter::new();
    all.set_name(Some("All Files"));
    all.add_pattern("*");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&video);
    filters.append(&all);
    dialog.set_filters(Some(&filters));
    dialog.set_default_filter(Some(&video));
}

fn update_subtitle_font(player: &Player) {
    let Some(settings) = gtk::Settings::default() else {
        player.set_subtitle_font_desc(None);
        return;
    };
    let font_name = settings.property::<String>("gtk-font-name");
    let dpi = settings.property::<i32>("gtk-xft-dpi");
    let Some((prefix, size_str)) = font_name.rsplit_once(' ') else {
        player.set_subtitle_font_desc(Some(&font_name));
        return;
    };
    let Ok(size) = size_str.parse::<f64>() else {
        player.set_subtitle_font_desc(Some(&font_name));
        return;
    };
    // Match GTK's user font scaling used by the original Showtime UI.
    let scaled_size = (size * ((dpi as f64 / 1024.0) / 72.0)).round();
    let scaled = format!("{prefix} {scaled_size:.0}");
    player.set_subtitle_font_desc(Some(&scaled));
}
