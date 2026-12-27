//! Which subtitles the open video shows, and what a choice teaches the series,
//! or a video on its own.
//! Hides the search for files, the order of preference writes and the menu.
use super::{
    notice::{Notices, plain_toast},
    session::{MediaId, SeriesSelection, Session, Video},
    subtitle_setup,
};
use crate::{
    commands::{Actions, Command, SUBTITLES_OFF, Target},
    player::{Player, SubtitleChoice, SubtitleTrack},
    series::Series,
    subtitles::{
        Candidate, Episode, PlaybackAction, PlaybackSelection, SubtitleMode, SubtitleOverride,
        SubtitlePreferences, SubtitleScope, SubtitleSeed, candidate_for_uri,
        tracks::{embedded_labels, file_labels, track_language},
    },
};
use adw::prelude::*;
use gstreamer as gst;
use std::{cell::RefCell, rc::Rc, time::Duration};

// Normally the scan finishes before this deadline. Slow storage should not
// hold up opening the video, so a late match can attach after the first seek.
const SUBTITLE_LOOKUP_GRACE: Duration = Duration::from_millis(24);

// GTK can retain a section model after its parent removes it. Attach
// each section once per window and replace only the rows on navigation.
pub(super) struct SubtitleMenu {
    pub(super) model: gio::Menu,
    tracks: gio::Menu,
    external: gio::Menu,
    actions: gio::Menu,
    select: Target<u16>,
    file: Target<String>,
}

impl SubtitleMenu {
    pub(super) fn new(commands: &Actions) -> Self {
        let model = gio::Menu::new();
        let tracks = gio::Menu::new();
        let external = gio::Menu::new();
        let actions = gio::Menu::new();
        model.append_section(None, &tracks);
        model.append_section(Some("External Subtitles"), &external);
        model.append_section(None, &actions);
        Self {
            model,
            tracks,
            external,
            actions,
            select: commands.subtitles.clone(),
            file: commands.external.clone(),
        }
    }

    fn show(&self, tracks: &[SubtitleTrack], candidates: &[Candidate], in_series: bool) {
        self.clear();
        let menu = &self.tracks;
        menu.append_item(&self.select.item("Off", &SUBTITLES_OFF));
        let attached = tracks
            .iter()
            .enumerate()
            .find_map(|(index, track)| Some((index, track.external_uri.as_deref()?)));
        for (index, (track, label)) in tracks.iter().zip(embedded_labels(tracks)).enumerate() {
            let label = if let Some(uri) = &track.external_uri {
                if candidates.iter().any(|file| file.uri == *uri) {
                    continue;
                }
                candidate_for_uri(uri)
                    .map_or_else(|| "External Subtitles".to_owned(), |file| file.label)
            } else {
                label
            };
            let label = label.replace('_', "__");
            menu.append_item(&self.select.subtitle_item(&label, index));
        }
        if !candidates.is_empty() {
            let external = &self.external;
            for (label, candidate) in file_labels(candidates) {
                let label = label.replace('_', "__");
                if let Some((index, uri)) = attached
                    && candidate.uri == uri
                {
                    // Put the checked row in view even in a 40-language pack.
                    external.prepend_item(&self.select.subtitle_item(&label, index));
                } else {
                    external.append_item(&self.file.item(&label, &candidate.uri));
                }
            }
        }
        let actions = &self.actions;
        Command::ChooseSubtitles.append(actions, "Add Subtitle File…");
        if in_series {
            Command::SeriesSubtitleSettings.append(actions, "Series Subtitle Settings…");
        }
    }

    fn clear(&self) {
        self.tracks.remove_all();
        self.external.remove_all();
        self.actions.remove_all();
    }
}

impl Drop for SubtitleMenu {
    fn drop(&mut self) {
        // Retained GTK models must not keep a closed file's rows or URIs.
        self.clear();
    }
}

#[derive(Default)]
struct MediaSubtitles {
    scope: Option<SubtitleScope>,
    lookup_id: u64,
    opening_review: bool,
    load_id: Option<u64>,
    candidates: Vec<Candidate>,
    native_tracks: Vec<SubtitleTrack>,
    pending: Option<PlaybackSelection>,
    // Manual choices since the last application of series settings. Two
    // different manual choices can straddle an asynchronous dialog save.
    manual_choices: u64,
    seed: Option<SubtitleSeed>,
}

fn episode_for(video: &Video) -> Episode {
    let accessible_file = video
        .series
        .as_ref()
        .and_then(|selection| selection.series.episodes().get(selection.index))
        .unwrap_or(&video.file);
    Episode {
        key: video.key.clone(),
        uri: accessible_file.uri().into(),
    }
}

// Preference writes run off GTK, in click order across all windows. A new
// episode or settings dialog waits only for writes already requested. Closing
// the sender wakes every reader, even if the write failed.
thread_local! {
    static LAST_WRITE: RefCell<Option<async_channel::Receiver<()>>> = const { RefCell::new(None) };
}

pub(super) fn pending_write() -> Option<async_channel::Receiver<()>> {
    LAST_WRITE.with_borrow(|last| last.clone().filter(|done| !done.is_closed()))
}

/// Finds, attaches and remembers the subtitles of the open video. The player
/// only learns which track or file to show.
pub(super) struct Subtitles {
    app: adw::Application,
    player: Player,
    session: Rc<Session>,
    notices: Rc<Notices>,
    menu: SubtitleMenu,
    state: RefCell<MediaSubtitles>,
}

impl Subtitles {
    pub(super) fn new(
        app: &adw::Application,
        player: &Player,
        session: &Rc<Session>,
        notices: &Rc<Notices>,
        menu: SubtitleMenu,
    ) -> Rc<Self> {
        let subtitles = Rc::new(Self {
            app: app.clone(),
            player: player.clone(),
            session: session.clone(),
            notices: notices.clone(),
            menu,
            state: RefCell::default(),
        });
        subtitles.rebuild_menu();
        subtitles
    }

    /// A retained menu item can name a file that is no longer offered.
    pub(super) fn select_file(self: &Rc<Self>, uri: &str) {
        let offered = |candidate: &Candidate| candidate.uri == uri;
        let known = self.state.borrow().candidates.iter().any(offered);
        if known {
            self.use_file(&gio::File::for_uri(uri));
        }
    }

    /// Opens the session's new video in the player, and gives matching files
    /// a moment to be found first. Returns the player's load ID.
    pub(super) fn open_video(
        self: &Rc<Self>,
        video: MediaId,
        uri: &str,
        resume_at: Option<gst::ClockTime>,
        autoplay: bool,
    ) -> u64 {
        self.state.take();
        self.rebuild_menu();
        let load_id = self.player.open_discovering(uri, resume_at, autoplay);
        self.start_lookup(video, Some(load_id));
        load_id
    }

    /// The video now belongs to a series, or no longer does.
    pub(super) fn series_changed(self: &Rc<Self>) {
        if let Some(video) = self.session.video() {
            self.start_lookup(video.id, None);
        }
    }

    fn start_lookup(self: &Rc<Self>, id: MediaId, load_id: Option<u64>) {
        let Some(video) = self.session.video().filter(|video| video.id == id) else {
            return;
        };
        let episode = episode_for(&video);
        // A filename like Show.S01E02 can normally share a language even
        // without a folder grant. An explicit opt-out also stops that.
        let series_key = video.series.as_ref().map(|s| s.series.key());
        let scope = (!video.opted_out())
            .then(|| SubtitleScope::new(&video.file, series_key))
            .flatten()
            .unwrap_or_else(|| SubtitleScope::for_video(&video.key));
        let series = video.series.map(|selection| selection.series);
        let lookup_id = {
            let mut state = self.state.borrow_mut();
            state.lookup_id = state.lookup_id.wrapping_add(1);
            state.opening_review = false;
            state.scope = Some(scope.clone());
            state.lookup_id
        };
        // Refresh the available sidecars on detach without changing the
        // track the user is already watching.
        let detached = load_id.is_none() && series.is_none();
        if detached {
            {
                let mut state = self.state.borrow_mut();
                state.pending = None;
                state.seed = None;
                state.candidates.clear();
            }
            self.rebuild_menu();
        }
        let timeout_choice = if scope.is_single_video() {
            SubtitleChoice::Default
        } else {
            SubtitleChoice::Off
        };
        let pending = pending_write();
        let deadline = Rc::new(RefCell::new(None));
        if let Some(load_id) = load_id {
            self.state.borrow_mut().load_id = Some(load_id);
            let armed = deadline.clone();
            let weak = Rc::downgrade(self);
            *deadline.borrow_mut() = Some(glib::timeout_add_local_once(
                SUBTITLE_LOOKUP_GRACE,
                move || {
                    armed.borrow_mut().take();
                    if let Some(subtitles) = weak.upgrade() {
                        subtitles
                            .player
                            .finish_subtitle_discovery(load_id, timeout_choice);
                    }
                },
            ));
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let Some(done) = pending {
                let _ = done.recv().await;
            }
            let result = gio::spawn_blocking(move || {
                let (preferences, error) = scope.for_playback();
                let uris = series.as_deref().map_or(&[][..], Series::episode_uris);
                let (candidates, choice) = episode.for_playback(uris, preferences);
                (candidates, choice, error)
            })
            .await;
            if let Some(deadline) = deadline.borrow_mut().take() {
                deadline.remove();
            }
            let Some(subtitles) = weak.upgrade() else {
                return;
            };
            let found = result.ok().filter(|_| subtitles.is_latest(id, lookup_id));
            let update_menu = found.is_some();
            let mut preference_error = None;
            let mut chosen = None;
            if let Some((candidates, choice, error)) = found {
                preference_error = error;
                let mut state = subtitles.state.borrow_mut();
                state.candidates = candidates;
                if !detached && state.manual_choices == 0 {
                    chosen = Some(choice);
                }
            }
            let applied_before_preroll = load_id.is_some_and(|id| {
                subtitles.player.finish_subtitle_discovery(
                    id,
                    chosen
                        .as_ref()
                        .map_or(SubtitleChoice::Off, PlaybackSelection::before_preroll),
                )
            });
            if let Some(choice) = chosen {
                if let Some(pending) = choice.deferred(applied_before_preroll)
                    && subtitles.is_latest(id, lookup_id)
                {
                    subtitles.state.borrow_mut().pending = Some(pending);
                }
                subtitles.apply_pending();
            }
            if let Some(error) = preference_error {
                subtitles.notices.unreadable_settings(
                    "subtitle_preferences.json",
                    "Could not read all subtitle settings",
                    error,
                    crate::subtitles::repair_preferences,
                );
            }
            if update_menu {
                subtitles.rebuild_menu();
            }
        });
    }

    /// What a choice for the open video applies to.
    pub(super) fn scope(&self) -> Option<SubtitleScope> {
        self.state.borrow().scope.clone()
    }

    fn is_latest(&self, video: MediaId, lookup_id: u64) -> bool {
        self.session.is_open(video) && self.state.borrow().lookup_id == lookup_id
    }

    /// Keep the preference pending for late tags and external fallbacks.
    /// Only preselect from the current load, before presenting its video.
    pub(super) fn prepare_resume(&self, tracks: &[SubtitleTrack]) {
        if !self.session.is_confirmed() {
            return;
        }
        let state = self.state.borrow();
        if state.manual_choices == 0
            && let Some(load_id) = state.load_id
            && let Some(plan) = &state.pending
            && let Some(id) = plan.before_resume(tracks)
        {
            drop(state);
            self.player.prepare_resume_subtitle(load_id, id);
        }
    }

    /// Shows what the lookup chose, as soon as the player can switch.
    pub(super) fn apply_pending(&self) {
        if !self.session.is_confirmed() || self.state.borrow().pending.is_none() {
            return;
        }
        if !self.player.can_apply_deferred_subtitle() {
            return;
        }
        let action = {
            let mut state = self.state.borrow_mut();
            let Some(plan) = state.pending.take() else {
                return;
            };
            plan.after_preroll(&state.native_tracks)
        };
        match action {
            PlaybackAction::Set(choice) => self.player.set_subtitle_choice(choice),
            PlaybackAction::SelectId(id) => {
                self.player.select_subtitle_id(Some(&id));
            }
            PlaybackAction::AwaitTags(plan) => {
                self.state.borrow_mut().pending = Some(plan);
                if self.player.selected_subtitle_track().is_some() {
                    self.player.set_subtitle_choice(SubtitleChoice::Off);
                }
            }
        }
    }

    /// The only write path for menu clicks. Discovery, GstPlay notifications
    /// and fallback tracks must never train the series preference. The file is
    /// only kept for a video on its own, where it cannot mislead other episodes.
    fn remember(self: &Rc<Self>, mode: Option<SubtitleMode>, file: Option<String>) {
        let Some(video) = self.session.video() else {
            return;
        };
        let scope = {
            let mut state = self.state.borrow_mut();
            state.manual_choices += 1;
            state.pending = None;
            state.seed = None;
            state.scope.clone()
        };
        let Some(scope) = scope else {
            return;
        };
        if scope.is_single_video() {
            self.queue_write(
                scope,
                move |preferences| {
                    preferences.overrides = file
                        .map(|uri| (video.key, SubtitleOverride::File { uri }))
                        .into_iter()
                        .collect();
                    preferences.mode = mode.unwrap_or_default();
                    Ok(())
                },
                |subtitles, result| {
                    if result.is_err() {
                        subtitles
                            .notices
                            .toast("Could not save the subtitle choice for this video");
                    }
                },
            );
            return;
        }
        let Some(mode) = mode else {
            return;
        };
        self.queue_write(
            scope,
            move |preferences| {
                // Selecting a language supersedes this episode's old
                // correction. Series Off temporarily masks all corrections.
                if mode != SubtitleMode::Off {
                    preferences.overrides.remove(&video.key);
                }
                preferences.mode = mode;
                Ok(())
            },
            |subtitles, result| {
                if result.is_err() {
                    subtitles
                        .notices
                        .toast("Could not save the subtitle choice for this series");
                }
            },
        );
    }

    fn queue_write(
        self: &Rc<Self>,
        scope: SubtitleScope,
        edit: impl FnOnce(&mut SubtitlePreferences) -> std::io::Result<()> + Send + 'static,
        finished: impl FnOnce(Rc<Self>, std::io::Result<()>) + 'static,
    ) {
        let (complete, done) = async_channel::bounded(1);
        let previous = LAST_WRITE.replace(Some(done));
        let weak = Rc::downgrade(self);
        let hold = self.app.hold();
        glib::spawn_future_local(async move {
            let _hold = hold;
            if let Some(previous) = previous {
                let _ = previous.recv().await;
            }
            let result = gio::spawn_blocking(move || scope.update(edit))
                .await
                .unwrap_or_else(|_| Err(std::io::Error::other("Subtitle save failed")));
            drop(complete);
            if let Some(subtitles) = weak.upgrade() {
                finished(subtitles, result);
            }
        });
    }

    /// Selects a track of the video by its place in the menu.
    pub(super) fn select_track(self: &Rc<Self>, index: u16) -> bool {
        if !self.session.is_confirmed() {
            return false;
        }
        let (load_id, id, mode, file) = {
            let state = self.state.borrow();
            let single = state
                .scope
                .as_ref()
                .is_some_and(SubtitleScope::is_single_video);
            if index == SUBTITLES_OFF {
                (state.load_id, None, Some(SubtitleMode::Off), None)
            } else {
                let Some(track) = state.native_tracks.get(usize::from(index)) else {
                    return false;
                };
                let mode = if let Some(uri) = &track.external_uri {
                    state
                        .candidates
                        .iter()
                        .find(|c| &c.uri == uri)
                        .and_then(|file| SubtitleMode::from_file(file, &state.candidates))
                } else {
                    SubtitleMode::from_embedded(track, &state.native_tracks).or_else(|| {
                        single
                            .then(|| SubtitleMode::from_place(track, &state.native_tracks))
                            .flatten()
                    })
                };
                let file = track.external_uri.clone();
                (state.load_id, Some(track.id.clone()), mode, file)
            }
        };
        let off_before_preroll = id.is_none()
            && load_id.is_some_and(|id| {
                self.player
                    .finish_subtitle_discovery(id, SubtitleChoice::Off)
            });
        if !off_before_preroll && !self.player.select_subtitle_id(id.as_deref()) {
            return false;
        }
        self.remember(mode, file);
        true
    }

    /// Shows a file the user chose, if the player has the video.
    pub(super) fn use_file(self: &Rc<Self>, file: &gio::File) {
        if !self.session.is_confirmed() {
            return;
        }
        let uri = file.uri();
        let (load_id, mode) = {
            let state = self.state.borrow();
            let mode = state
                .candidates
                .iter()
                .find(|file| file.uri == uri)
                .and_then(|file| SubtitleMode::from_file(file, &state.candidates));
            (state.load_id, mode)
        };
        if !load_id.is_some_and(|id| {
            self.player
                .finish_subtitle_discovery(id, SubtitleChoice::External(uri.to_string()))
        }) {
            self.player.set_external_subtitle(&uri);
        }
        let offer_review = mode.is_none();
        self.remember(mode, Some(uri.to_string()));
        if !offer_review {
            return;
        }
        let Some(video) = self.session.video().filter(|video| video.series.is_some()) else {
            return;
        };
        let episode = episode_for(&video);
        self.state.borrow_mut().seed = Some(SubtitleSeed {
            episode_key: episode.key,
            episode_uri: episode.uri,
            subtitle_uri: uri.to_string(),
        });
        let toast = plain_toast("Subtitle selected for this episode");
        toast.set_button_label(Some("Review Series"));
        toast.set_action_name(Some(Command::SeriesSubtitleSettings.detailed()));
        self.notices.add_toast(toast);
    }

    /// The video and the user's choices so far, if they concern this scope.
    fn selection(&self, scope: &SubtitleScope) -> Option<(MediaId, u64)> {
        let video = self.session.video()?;
        let state = self.state.borrow();
        (state.scope.as_ref() == Some(scope)).then_some((video.id, state.manual_choices))
    }

    /// Shows the settings of the current series, whose keys must be ready.
    pub(super) fn edit_series(
        self: &Rc<Self>,
        parent: &adw::ApplicationWindow,
        file_dialogs: &gio::Cancellable,
    ) {
        let Some(id) = self.session.video().map(|video| video.id) else {
            return;
        };
        let (scope, lookup) = {
            let mut state = self.state.borrow_mut();
            let Some(scope) = state.scope.clone() else {
                return;
            };
            if state.opening_review || parent.visible_dialog().is_some() {
                return;
            }
            state.opening_review = true;
            (scope, state.lookup_id)
        };
        let weak = Rc::downgrade(self);
        let parent = parent.downgrade();
        let file_dialogs = file_dialogs.clone();
        glib::spawn_future_local(async move {
            let current = || weak.upgrade().filter(|s| s.is_latest(id, lookup));
            while current().is_some() {
                let last = LAST_WRITE.with_borrow(Clone::clone);
                if let Some(write) = &last
                    && !write.is_closed()
                {
                    let _ = write.recv().await;
                    continue;
                }
                let read = scope.clone();
                let result = gio::spawn_blocking(move || read.load())
                    .await
                    .unwrap_or_else(|_| Err(std::io::Error::other("Subtitle read failed")));
                let Some(subtitles) = current() else {
                    return;
                };
                // A newer choice might already have finished writing. Its
                // channel still identifies it even after the sender closed.
                if LAST_WRITE.with_borrow(|now| {
                    now.as_ref()
                        .is_some_and(|new| last.as_ref().is_none_or(|old| !old.same_channel(new)))
                }) {
                    continue;
                }
                subtitles.state.borrow_mut().opening_review = false;
                let Some(parent) = parent.upgrade() else {
                    return;
                };
                if file_dialogs.is_cancelled() || parent.visible_dialog().is_some() {
                    return;
                }
                match result {
                    Ok(saved) => subtitles.present_review(&parent, &file_dialogs, scope, saved),
                    Err(error) => subtitles
                        .notices
                        .toast(&format!("Could not read series subtitles: {error}")),
                }
                return;
            }
        });
    }

    fn present_review(
        self: &Rc<Self>,
        parent: &adw::ApplicationWindow,
        file_dialogs: &gio::Cancellable,
        scope: SubtitleScope,
        saved_preferences: SubtitlePreferences,
    ) {
        let Some(SeriesSelection { series, index }) =
            self.session.video().and_then(|video| video.series)
        else {
            return;
        };
        let (seed, languages) = {
            let state = self.state.borrow();
            let languages = state.native_tracks.iter().filter_map(track_language);
            (state.seed.clone(), languages.collect())
        };
        let mut preferences = saved_preferences.clone();
        if let Some(seed) = seed {
            preferences.overrides.insert(
                seed.episode_key.clone(),
                SubtitleOverride::File {
                    uri: seed.subtitle_uri.clone(),
                },
            );
            if matches!(preferences.mode, SubtitleMode::Automatic)
                && let Some(candidate) = candidate_for_uri(&seed.subtitle_uri)
                && candidate.language.is_some()
            {
                preferences.mode = SubtitleMode::Preferred {
                    language: candidate.language,
                    variant: candidate.variant,
                    track: None,
                };
            }
            preferences.seed = Some(seed);
        }
        let weak = Rc::downgrade(self);
        subtitle_setup::present(
            parent,
            file_dialogs,
            &series,
            index,
            languages,
            preferences,
            move |preferences, finish| {
                let Some(subtitles) = weak.upgrade() else {
                    return;
                };
                let saved_preferences = saved_preferences.clone();
                let current_scope = scope.clone();
                let selection = subtitles.selection(&scope);
                subtitles.queue_write(
                    scope.clone(),
                    move |latest| {
                        if *latest != saved_preferences {
                            return Err(std::io::Error::other("Series subtitle settings changed in another window. Reopen this dialog to review the saved changes."));
                        }
                        *latest = preferences;
                        Ok(())
                    },
                    move |subtitles, result| {
                        if let Err(error) = result {
                            let message = format!("Could not save series subtitles: {error}");
                            if !finish(Err(&message)) {
                                subtitles.notices.toast(&message);
                            }
                            return;
                        }
                        finish(Ok(()));
                        // A new episode starts its own lookup after the write.
                        // A later manual selection takes priority over this save.
                        if let Some((video, _)) = selection
                            && subtitles.selection(&current_scope) == selection
                        {
                            subtitles.apply_series_settings(video);
                        }
                    },
                );
            },
        );
    }

    /// Replaces the user's choices for this video with the saved settings.
    fn apply_series_settings(self: &Rc<Self>, video: MediaId) {
        {
            let mut state = self.state.borrow_mut();
            state.manual_choices = 0;
            state.pending = None;
            state.seed = None;
        }
        self.start_lookup(video, None);
    }

    /// The tracks the player found in the video, or attached to it.
    pub(super) fn set_tracks(&self, tracks: &[SubtitleTrack]) {
        if self.state.borrow().native_tracks == tracks {
            return;
        }
        self.state.borrow_mut().native_tracks = tracks.to_vec();
        self.rebuild_menu();
    }

    fn rebuild_menu(&self) {
        let in_series = self
            .session
            .video()
            .is_some_and(|video| video.series.is_some());
        let (tracks, candidates) = {
            let state = self.state.borrow();
            (state.native_tracks.clone(), state.candidates.clone())
        };
        self.menu.show(&tracks, &candidates, in_series);
    }
}
