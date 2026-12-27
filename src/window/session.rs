//! The open video, and the latest thing the user asked to open. Hides when one
//! replaces the other, which facts about the video can be trusted yet, how its
//! playback begins and what may be saved about it.
//!
//! Answers are copies, and no borrow outlives a call. The caller can go on to
//! GTK and the player, which may ask again before they return.
use std::{
    cell::RefCell,
    collections::HashSet,
    rc::{Rc, Weak},
    sync::Arc,
    time::Instant,
};

use gstreamer as gst;
use gtk::prelude::*;

use super::discovery::StartMode;
use crate::{
    history::{History, PlaybackPosition},
    player::MediaSnapshot,
    progress::Viewed,
    series::{Series, VideoSeries, Viewing},
};

const NS_PER_SECOND: u64 = 1_000_000_000;

// An open request can show a continuation prompt, select a folder for
// the existing episode or fail. Only starting playback replaces MediaId.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct OpenRequest(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MediaId(u64);

#[derive(Clone)]
pub(super) struct SeriesSelection {
    pub(super) series: Arc<Series>,
    pub(super) index: usize,
}

impl SeriesSelection {
    pub(super) fn has_next(&self) -> bool {
        self.index + 1 < self.series.episodes().len()
    }

    pub(super) fn neighbor(&self, step: i32) -> Option<(gio::File, Arc<Series>)> {
        let index = self.index.checked_add_signed(step as isize)?;
        let file = self.series.episodes().get(index)?;
        Some((file.clone(), Arc::clone(&self.series)))
    }
}

/// Which video is open, and as part of what.
#[derive(Clone)]
pub(super) struct Video {
    pub(super) id: MediaId,
    pub(super) file: gio::File,
    pub(super) key: String,
    pub(super) series: Option<SeriesSelection>,
    folder_key: Option<String>,
    // Keep a browsing load separate even if the folder is re-enabled before
    // this video closes. The media key itself also identifies subtitles.
    browsing: bool,
}

impl Video {
    /// Whether progress in this video counts for its folder's series.
    pub(super) fn is_episode(&self) -> bool {
        !self.browsing
    }

    /// The user turned Series Mode off for this video's folder.
    pub(super) fn opted_out(&self) -> bool {
        self.browsing && self.series.is_none()
    }

    fn in_folder(&self, key: &str) -> bool {
        self.folder_key.as_deref() == Some(key)
    }

    pub(super) fn is_episode_of(&self, folder: &str) -> bool {
        self.is_episode() && self.in_folder(folder)
    }

    pub(super) fn folder_changed(&self, changes: &FolderChanges) -> bool {
        self.folder_key
            .as_deref()
            .is_some_and(|key| changes.contains(key))
    }

    /// What to open to load the same video again.
    pub(super) fn into_source(self) -> (gio::File, VideoSeries) {
        let found = VideoSeries {
            series: self.series.map(|selection| selection.series),
            folder_key: self.folder_key,
            disabled: self.browsing,
        };
        (self.file, found)
    }
}

// A worker can be resolving a document grant when another window changes
// this folder. Keep only changes made during the outstanding open request.
// A change that failed counts too, since the worker may have read it before it
// was taken back.
#[derive(Default)]
pub(super) struct FolderChanges(RefCell<HashSet<String>>);

impl FolderChanges {
    pub(super) fn contains(&self, key: &str) -> bool {
        self.0.borrow().contains(key)
    }
}

/// How playback of a newly opened video begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Start {
    From {
        position: Option<u64>,
        play: bool,
    },
    /// Wait at the saved position and ask whether to resume.
    Ask {
        position: u64,
        play_if_moot: bool,
    },
}

impl Start {
    /// Moving between episodes and browsing resume without asking. A file
    /// opened by hand asks, or starts over if little of it was watched.
    fn decide(saved: u64, browsing: bool, mode: StartMode) -> Self {
        let automatic = browsing || mode.resumes();
        if !automatic && saved >= 60 * NS_PER_SECOND {
            return Self::Ask {
                position: saved,
                play_if_moot: mode == StartMode::Normal,
            };
        }
        Self::From {
            position: (automatic && saved > 0).then_some(saved),
            play: mode != StartMode::Paused,
        }
    }

    pub(super) fn position(self) -> Option<gst::ClockTime> {
        match self {
            Self::From { position, .. } => position,
            Self::Ask { position, .. } => Some(position),
        }
        .map(gst::ClockTime::from_nseconds)
    }

    pub(super) fn plays(self) -> bool {
        matches!(self, Self::From { play: true, .. })
    }

    pub(super) fn asks(self) -> bool {
        matches!(self, Self::Ask { .. })
    }
}

/// The question whether to resume, once the player has the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResumePrompt {
    Ask,
    /// Both answers would start at zero. Play, unless the user has
    /// given the player another command since this revision.
    Moot {
        autoplay_revision: Option<u64>,
    },
}

struct Question {
    position: u64,
    autoplay_revision: Option<u64>,
}

struct Media {
    video: Video,
    acknowledged: bool,
    question: Option<Question>,
    // Preserve the last confirmed point across the player's automatic
    // rewind, including when a partial download ends early.
    end_position: Option<gst::ClockTime>,
    viewing: Option<Viewing>,
    /// The user has chosen a place in this video.
    sought: bool,
    /// Last non-zero duration this session knows, seeded from the stored
    /// record. GstPlay forgets its own duration on Stop, so saves fall back to
    /// this value.
    known_duration: Option<u64>,
}

#[derive(Default)]
struct State {
    media: Option<Media>,
    serial: u64,
    latest_open: OpenRequest,
    deferred: bool,
    discovery: Option<gio::Cancellable>,
    folder_changes: Weak<FolderChanges>,
}

impl State {
    fn next_id(&mut self) -> u64 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }
}

#[derive(Default)]
pub(super) struct Session(RefCell<State>);

impl Session {
    /// Makes every earlier request stale. The open video stays.
    pub(super) fn begin_open(&self) -> OpenRequest {
        let replaced = self.0.borrow_mut().discovery.take();
        if let Some(cancel) = replaced {
            cancel.cancel();
        }
        let state = &mut *self.0.borrow_mut();
        state.latest_open = OpenRequest(state.next_id());
        state.deferred = false;
        state.latest_open
    }

    /// Only opens waiting for a clear or Series Mode let a seek cancel them.
    pub(super) fn defer_open(&self) -> OpenRequest {
        let request = self.begin_open();
        self.0.borrow_mut().deferred = true;
        request
    }

    /// `cancel` stops the search when something else is opened.
    pub(super) fn begin_discovery(&self, cancel: &gio::Cancellable) -> OpenRequest {
        let request = self.begin_open();
        self.0.borrow_mut().discovery = Some(cancel.clone());
        request
    }

    pub(super) fn finish_discovery(&self, request: OpenRequest) {
        if self.is_latest(request) {
            self.0.borrow_mut().discovery = None;
        }
    }

    pub(super) fn is_latest(&self, request: OpenRequest) -> bool {
        self.0.borrow().latest_open == request
    }

    /// Collects the folders whose Series Mode changes from now on, for as long
    /// as the caller keeps the result.
    pub(super) fn watch_folders(&self) -> Rc<FolderChanges> {
        let changes = Rc::new(FolderChanges::default());
        self.0.borrow_mut().folder_changes = Rc::downgrade(&changes);
        changes
    }

    pub(super) fn folder_changed(&self, key: &str) {
        if let Some(changes) = self.0.borrow().folder_changes.upgrade() {
            changes.0.borrow_mut().insert(key.to_owned());
        }
    }

    /// Replaces the open video. `saved` is its record in the history and the
    /// position to resume, which can differ.
    pub(super) fn start(
        &self,
        file: gio::File,
        key: String,
        found: VideoSeries,
        saved: Option<(PlaybackPosition, u64)>,
        mode: StartMode,
    ) -> (MediaId, Start) {
        // Correcting the current episode replaces its media and invalidates its
        // callbacks, but a newer request waiting on storage still comes next.
        let id = if mode == StartMode::Copied && self.0.borrow().deferred {
            MediaId(self.0.borrow_mut().next_id())
        } else {
            MediaId(self.begin_open().0)
        };
        let VideoSeries {
            series,
            folder_key,
            disabled: browsing,
        } = found;
        let index = series.as_ref().and_then(|s| s.episode_index(&file));
        let (record, resume_at) = saved.unzip();
        self.0.borrow_mut().media = Some(Media {
            video: Video {
                id,
                file,
                key,
                series: series
                    .zip(index)
                    .map(|(series, index)| SeriesSelection { series, index }),
                folder_key,
                browsing,
            },
            acknowledged: false,
            question: None,
            end_position: None,
            viewing: None,
            sought: false,
            known_duration: seeded_duration(record.as_ref()),
        });
        (id, Start::decide(resume_at.unwrap_or(0), browsing, mode))
    }

    pub(super) fn close(&self) {
        self.0.borrow_mut().media = None;
    }

    pub(super) fn video(&self) -> Option<Video> {
        let state = self.0.borrow();
        Some(state.media.as_ref()?.video.clone())
    }

    pub(super) fn is_open(&self, id: MediaId) -> bool {
        let state = self.0.borrow();
        state.media.as_ref().is_some_and(|m| m.video.id == id)
    }

    /// Whether the player has this video. Until then its answers may still
    /// describe the previous file.
    pub(super) fn is_confirmed(&self) -> bool {
        let state = self.0.borrow();
        state.media.as_ref().is_some_and(|m| m.acknowledged)
    }

    /// Whether the user has asked for nothing else since this video.
    pub(super) fn is_latest_open(&self) -> bool {
        let state = self.0.borrow();
        let media = state.media.as_ref();
        media.is_some_and(|m| m.video.id.0 == state.latest_open.0)
    }

    pub(super) fn invalidated(&self) {
        self.update(|media| media.acknowledged = false);
    }

    /// The player publishes this only for its latest load.
    pub(super) fn loaded(&self, uri: &str) {
        self.update(|media| {
            if media.video.file.uri() == uri {
                media.acknowledged = true;
            }
        });
    }

    fn update<T>(&self, change: impl FnOnce(&mut Media) -> T) -> Option<T> {
        self.0.borrow_mut().media.as_mut().map(change)
    }

    /// Asks whether to resume at `position` once the player has the file.
    pub(super) fn ask_after_preroll(
        &self,
        id: MediaId,
        position: u64,
        autoplay_revision: Option<u64>,
    ) {
        self.update(|media| {
            if media.video.id == id {
                media.question = Some(Question {
                    position,
                    autoplay_revision,
                });
            }
        });
    }

    // A path can now point to a shorter file. At preroll the player has
    // already rejected any resume target beyond the new duration. Never
    // ask the user to choose between two ways of starting at zero.
    pub(super) fn take_resume_prompt(
        &self,
        duration: impl FnOnce() -> Option<gst::ClockTime>,
    ) -> Option<ResumePrompt> {
        let question = self
            .update(|media| media.question.take_if(|_| media.acknowledged))
            .flatten()?;
        let moot =
            duration().is_some_and(|end| !end.is_zero() && question.position >= end.nseconds());
        Some(if moot {
            ResumePrompt::Moot {
                autoplay_revision: question.autoplay_revision,
            }
        } else {
            ResumePrompt::Ask
        })
    }

    /// Selects this video's episode without interrupting playback.
    pub(super) fn attach_series(&self, series: Arc<Series>, index: usize) {
        self.update(|media| {
            media.video.folder_key = Some(series.key().to_owned());
            media.video.series = Some(SeriesSelection { series, index });
        });
    }

    /// The episode to attach after another window turned Series Mode on, if
    /// this video was opened on its own from that folder.
    pub(super) fn episode_to_attach(&self, series: &Series) -> Option<usize> {
        let video = self.video()?;
        if !video.opted_out() || !video.in_folder(series.key()) {
            return None;
        }
        series.index_in_folder(&video.file)
    }

    /// Series Mode was turned off for a folder. Returns whether it is this
    /// video's folder.
    ///
    /// The open video keeps its own progress even if the folder is re-enabled
    /// before closing. Only a new load tracks episodes.
    pub(super) fn detach_series(&self, folder: &str) -> bool {
        self.update(|media| {
            let ours = media.video.in_folder(folder);
            if ours {
                media.video.browsing = true;
                media.video.series = None;
            }
            ours
        })
        .unwrap_or(false)
    }

    /// A live read before URI acknowledgement may still describe the
    /// previous file. A snapshot carries its own URI and can be checked.
    pub(super) fn remember_duration(
        &self,
        snapshot: Option<MediaSnapshot>,
        live: impl FnOnce() -> Option<gst::ClockTime>,
    ) {
        let live = self.is_confirmed().then(live).flatten();
        self.update(|media| {
            let snapshot = snapshot
                .filter(|snapshot| media.video.file.uri() == snapshot.uri)
                .and_then(|snapshot| snapshot.duration);
            if let Some(duration) = live.or(snapshot).filter(|duration| !duration.is_zero()) {
                media.known_duration = Some(duration.nseconds());
            }
        });
    }

    /// Playback is running. An episode counts as viewed from the first
    /// confirmed position.
    pub(super) fn note_viewing(&self, position: impl FnOnce() -> Option<gst::ClockTime>) {
        let starts = self
            .update(|m| m.acknowledged && m.video.series.is_some() && m.viewing.is_none())
            .unwrap_or(false);
        if starts && let Some(position) = position() {
            self.update(|media| media.viewing = Some(Viewing::new(position.nseconds())));
        }
    }

    /// Watching on from here is a new viewing.
    pub(super) fn end_viewing(&self) {
        self.update(|media| media.viewing = None);
    }

    pub(super) fn note_seek(&self) {
        if self.0.borrow().deferred {
            self.begin_open();
        }
        self.update(|media| media.sought = true);
    }

    pub(super) fn has_sought(&self) -> bool {
        self.update(|media| media.sought).unwrap_or(false)
    }

    pub(super) fn ended(&self, position: Option<gst::ClockTime>) {
        self.update(|media| media.end_position = position);
    }

    pub(super) fn moved_to(&self, position: u64, duration: Option<u64>) {
        if replay_progress(position, duration) {
            self.update(|media| media.end_position = None);
        }
    }

    /// What to save. Only an acknowledged session and a confirmed player
    /// position can replace a history record. Reads the duration after
    /// qualifying the point.
    pub(super) fn viewed(
        &self,
        position: impl FnOnce() -> Option<gst::ClockTime>,
        duration: impl FnOnce() -> Option<gst::ClockTime>,
        activity: Option<Instant>,
        credits_start_ns: Option<u64>,
    ) -> Option<Viewed> {
        let end_position = self
            .update(|media| media.acknowledged.then_some(media.end_position))
            .flatten()?;
        let position = end_position.or_else(position)?;
        let duration = duration();
        self.update(|media| {
            let video = &media.video;
            Viewed {
                key: if video.browsing {
                    History::browsing_key(&video.key)
                } else {
                    video.key.clone()
                },
                folder: video.folder_key.clone().filter(|_| video.is_episode()),
                saved: saved_playback(
                    position.nseconds(),
                    duration.map(gst::ClockTime::nseconds),
                    media.known_duration,
                    end_position.is_some(),
                    credits_start_ns,
                ),
                activity,
                series: video
                    .series
                    .as_ref()
                    .filter(|_| video.is_episode())
                    .map(|selection| selection.series.clone()),
                viewing: media.viewing,
            }
        })
    }
}

// An automatic rewind to zero keeps the end position. Actual replay
// supersedes it even for inputs that never report a duration.
fn replay_progress(position: u64, duration: Option<u64>) -> bool {
    position > 0 && duration.is_none_or(|end| position < end)
}

/// The duration a session starts with: the stored record's non-zero duration,
/// so a session that never learns a live duration does not write zero over it.
fn seeded_duration(saved: Option<&PlaybackPosition>) -> Option<u64> {
    saved
        .map(|saved| saved.duration_ns)
        .filter(|duration| *duration > 0)
}

/// Builds the history record for the current media session. The live duration
/// wins over the cached one, and a known duration is never replaced by zero.
/// Allow for rounding and a final position update slightly before the end.
/// An early EOS on a truncated file must keep its actual resume position.
fn saved_playback(
    position: u64,
    live_duration: Option<u64>,
    cached_duration: Option<u64>,
    at_eos: bool,
    credits_start_ns: Option<u64>,
) -> PlaybackPosition {
    let duration_ns = live_duration
        .filter(|duration| *duration > 0)
        .or(cached_duration.filter(|duration| *duration > 0))
        .unwrap_or(0);
    let tolerance = (duration_ns / 10).min(2 * NS_PER_SECOND);
    let position_ns = if duration_ns == 0 {
        position
    } else if at_eos && position >= duration_ns - tolerance {
        duration_ns
    } else {
        position.min(duration_ns)
    };
    PlaybackPosition {
        position_ns,
        duration_ns,
        credits_start_ns,
        recovered: false,
    }
}
