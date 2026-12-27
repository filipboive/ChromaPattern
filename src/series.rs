//! Episode discovery, continuation and per-folder playback preferences.
//! State lives separately from the Python application for coexistence.
use crate::episode_name::{self, Candidate, EpisodeDisplay, EpisodeDisplayLabel};
use crate::history::{Completion, History, PlaybackPosition, Receipt};
use crate::media_identity::{episode_keys, file_hash_identifier, get_file_location};
use gio::prelude::*;
use std::{
    collections::{BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::SystemTime,
};

mod former;
pub(crate) use former::{Added, Former, Marked};
mod preferences;
use preferences::{
    MarkEdits, Marking, Patch, Preferences, decide, playback_preferences, preferences_path,
    queue_choice, read_preferences, read_strictly, try_edit_preferences, with_mark_edits,
};
pub(crate) use preferences::{PreferenceEdit, SettingsLock, mark_revision, repair_preferences};

pub const DEFAULT_ENDING_SECONDS: u32 = 120;
/// Largest folder, counting entries of every kind, that is read for episodes. A
/// larger folder is not a series. Bound the work even on a background thread.
const MAX_SERIES_FOLDER_ENTRIES: usize = 10_000;
/// Folders already logged as over the cap, so each is reported once.
static OVERSIZED_FOLDERS_LOGGED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
const VIDEO_EXTENSIONS: &[&str] = &[
    "3gp", "3gpp", "3g2", "asf", "avi", "divx", "flv", "m2ts", "m4v", "mkv", "mov", "mp4", "mpeg",
    "mpg", "mts", "ogm", "ogv", "ts", "webm", "wmv",
];

/// Everything the preferences store about one episode's checkmark. No value
/// for `watched` means that it still follows the playback history.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mark {
    watched: Option<bool>,
    unticked_at: Option<SystemTime>,
    rewatch: Option<u64>,
}

impl Preferences {
    fn complete(&mut self, key: &str) {
        self.watched.insert(key.to_owned(), true);
        self.unticked_at.remove(key);
        self.rewatch.remove(key);
    }

    fn mark_watched(&mut self, key: &str, watched: bool) {
        if watched {
            self.complete(key);
        } else {
            self.watched.insert(key.to_owned(), false);
            self.unticked_at.insert(key.to_owned(), SystemTime::now());
        }
    }

    fn mark(&self, key: &str) -> Mark {
        Mark {
            watched: self.watched.get(key).copied(),
            unticked_at: self.unticked_at.get(key).copied(),
            rewatch: self.rewatch.get(key).copied(),
        }
    }

    fn restore_mark(&mut self, key: &str, mark: &Mark) {
        fn put<T: Copy>(map: &mut HashMap<String, T>, key: &str, value: Option<T>) {
            match value {
                Some(value) => map.insert(key.to_owned(), value),
                None => map.remove(key),
            };
        }
        put(&mut self.watched, key, mark.watched);
        put(&mut self.unticked_at, key, mark.unticked_at);
        put(&mut self.rewatch, key, mark.rewatch);
    }

    /// Where to resume a saved position. Every reader of an episode's position
    /// goes through here, so none can return to one that a rewatch passes over.
    fn resume_at(&self, key: &str, saved: &PlaybackPosition) -> u64 {
        if self.rewatch.get(key) == Some(&saved.position_ns) {
            0
        } else {
            saved.resume_at()
        }
    }
}

/// The episodes changed by one range action, with what Undo needs to restore.
#[derive(Clone)]
pub struct WatchedChange(Vec<ChangedMark>);

#[derive(Clone)]
struct ChangedMark {
    key: String,
    before: Mark,
    after: Mark,
    revision: u64,
}

impl WatchedChange {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.0.iter().any(|episode| episode.key == key)
    }

    /// Restore the previous marks, except where an episode was changed again.
    pub fn undo(&self) -> io::Result<PreferenceEdit> {
        self.undo_at(&preferences_path()?)
    }

    /// The same if the change did not get through in time. It never waits, and
    /// changes nothing if the change itself fails in the end.
    pub fn take_back(&self) -> io::Result<PreferenceEdit> {
        let ours = |change: &&ChangedMark, edits: &MarkEdits| {
            edits.current(&change.key) == change.revision
        };
        let ours: Vec<_> = with_mark_edits(|edits| {
            let ours = self.0.iter().filter(|change| ours(change, edits));
            ours.cloned().collect()
        });
        decide(&preferences_path()?, None, move |prefs| {
            for change in &ours {
                change.restore(prefs);
            }
        })
    }

    fn undo_at(&self, path: &Path) -> io::Result<PreferenceEdit> {
        try_edit_preferences(path, |prefs, edits, chosen| {
            self.restore(prefs, edits, chosen);
            Ok(Marking::None)
        })
    }

    fn restore(&self, prefs: &mut Preferences, edits: &MarkEdits, chosen: &mut Patch) {
        for change in &self.0 {
            let key = &change.key;
            if edits.current(key) == change.revision && change.restore(prefs) {
                chosen.choose_mark(prefs, key);
                chosen.choose_rewatch(prefs, key);
            }
        }
    }
}

impl ChangedMark {
    /// Returns false if the mark is a different one by now.
    fn restore(&self, prefs: &mut Preferences) -> bool {
        // Playback may have updated the rewatch entry in the meantime.
        // That isn't a change of the mark.
        let now = prefs.mark(&self.key);
        let ours = (now.watched, now.unticked_at) == (self.after.watched, self.after.unticked_at);
        if ours {
            prefs.restore_mark(&self.key, &self.before);
        }
        ours
    }
}

/// A confirmed point from actual playback before the ending window. A
/// paused restore, a panel refresh or a seek alone cannot undo an untick.
#[derive(Clone, Copy)]
pub(crate) struct Viewing {
    started: SystemTime,
    position_ns: u64,
}

/// An episode can still be open when it's cleared for a rewatch. Closing it or
/// moving on soon after must not count as the start of that rewatch.
const MIN_REWATCH_NS: u64 = 60 * 1_000_000_000;

impl Viewing {
    fn continues_rewatch(&self, cleared: Option<&SystemTime>, position_ns: u64) -> bool {
        cleared.is_none_or(|time| self.started > *time)
            && (self.position_ns < MIN_REWATCH_NS
                || position_ns.abs_diff(self.position_ns) >= MIN_REWATCH_NS)
    }

    pub fn new(position_ns: u64) -> Self {
        Self {
            started: SystemTime::now(),
            position_ns,
        }
    }
}

/// Keep the resolved folder identity even without a matching episode, so
/// windows playing standalone videos can follow changes to the same folder.
#[derive(Default)]
pub(crate) struct VideoSeries {
    pub series: Option<Arc<Series>>,
    pub folder_key: Option<String>,
    pub disabled: bool,
}

/// A discovered folder is a snapshot. The player, episode panel and
/// dialogs share its file order and lazy identities as one unit. Reopening
/// the folder discovers a new snapshot, including changes to portal grants.
#[derive(Debug)]
pub struct Series {
    folder: gio::File,
    key: String,
    episodes: Vec<gio::File>,
    display: EpisodeDisplay,
    uris: OnceLock<Vec<String>>,
    keys: OnceLock<Vec<String>>,
}

impl Series {
    fn snapshot(
        folder: gio::File,
        key: String,
        episodes: Vec<gio::File>,
        display: EpisodeDisplay,
    ) -> Arc<Self> {
        debug_assert_eq!(episodes.len(), display.labels.len());
        Arc::new(Self {
            folder,
            key,
            episodes,
            display,
            uris: OnceLock::new(),
            keys: OnceLock::new(),
        })
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn episodes(&self) -> &[gio::File] {
        &self.episodes
    }

    /// Immutable access URIs for subtitle matching. Unlike history keys these
    /// retain the exact grants used to discover this snapshot.
    pub fn episode_uris(&self) -> &[String] {
        self.uris
            .get_or_init(|| self.episodes.iter().map(|file| file.uri().into()).collect())
    }

    /// Reusing panel rows requires the same grants in the same order.
    /// Compare the actual files without forcing a portal identity lookup.
    pub fn same_episodes(&self, other: &Self) -> bool {
        self.key == other.key
            && self.folder.equal(&other.folder)
            && self.episodes.len() == other.episodes.len()
            && self
                .episodes
                .iter()
                .zip(&other.episodes)
                .all(|(a, b)| a.equal(b))
    }

    /// The identity key of each episode, in episode order. The first call makes
    /// one portal query per episode under Flatpak, and later calls make none. The
    /// keys are a snapshot taken on that first call.
    pub fn keys(&self) -> &[String] {
        self.keys
            .get_or_init(|| episode_keys(&self.folder, &self.episodes))
    }
    pub fn keys_ready(&self) -> bool {
        self.keys.get().is_some()
    }

    /// Resolve a snapshot without blocking the main loop on per-file portal IO.
    pub async fn prepare_keys(self: &Arc<Self>) -> bool {
        let series = self.clone();
        gio::spawn_blocking(move || {
            series.keys();
        })
        .await
        .is_ok()
    }

    /// The header and labels in the same order as `episodes`. Reading these
    /// never resolves a portal grant, even while the keys are being prepared.
    pub fn display_labels(&self) -> (&Option<String>, &[EpisodeDisplayLabel]) {
        (&self.display.header, &self.display.labels)
    }

    pub fn has_episode_titles(&self) -> bool {
        self.display.has_titles
    }

    pub fn discover_checked(
        folder: &gio::File,
        selected: bool,
        cancel: Option<&gio::Cancellable>,
    ) -> Result<Option<Arc<Self>>, glib::Error> {
        Self::discover_group(folder, selected, None, cancel)
    }

    fn discover_group(
        folder: &gio::File,
        selected: bool,
        opened: Option<Candidate>,
        cancel: Option<&gio::Cancellable>,
    ) -> Result<Option<Arc<Self>>, glib::Error> {
        let Some(names) = enumerate_names(folder, cancel)? else {
            log_oversized_folder(folder);
            return Ok(None);
        };
        let Some((paths, display)) =
            episode_name::arrange_episodes(folder, names, selected, opened.as_ref())
        else {
            return Ok(None);
        };
        Ok(Some(Self::snapshot(
            folder.clone(),
            file_hash_identifier(&folder.uri()),
            paths.into_iter().map(|path| folder.child(path)).collect(),
            display,
        )))
    }

    /// Resolve the parent before looking for episodes. A folder opt-out
    /// applies even when the video arrived through a single-file grant.
    pub(crate) fn for_video_with_mode(
        video: &gio::File,
        cancel: Option<&gio::Cancellable>,
    ) -> (VideoSeries, Option<io::Error>) {
        let (prefs, error) = playback_preferences(preferences_path());
        (
            Self::discover_with_preferences(video, &prefs, cancel),
            error,
        )
    }

    fn discover_with_preferences(
        video: &gio::File,
        prefs: &Preferences,
        cancel: Option<&gio::Cancellable>,
    ) -> VideoSeries {
        let Some(parent) = get_file_location(video).parent() else {
            return VideoSeries::default();
        };
        let key = file_hash_identifier(&parent.uri());
        if prefs.disabled_series.contains(&key) {
            return VideoSeries {
                folder_key: Some(key),
                disabled: true,
                series: None,
            };
        }
        let discover = |folder: &gio::File, opened: Option<Candidate>| {
            let series = Self::discover_group(folder, opened.is_none(), opened, cancel).ok()??;
            series.episode_index(video)?;
            Some(series)
        };
        let series = prefs
            .folders
            .get(&key)
            .and_then(|uri| discover(&gio::File::for_uri(uri), None))
            .or_else(|| {
                if !video.is_native() {
                    return None;
                }
                let opened = Candidate::parse(&video.basename()?.to_string_lossy())?;
                discover(&video.parent()?, Some(opened))
            });
        VideoSeries {
            series,
            folder_key: Some(key),
            disabled: false,
        }
    }

    /// Explicit re-entry may need a previous directory grant even though
    /// standalone playback deliberately skipped opening that directory.
    pub fn remembered_folder(video: &gio::File) -> Option<gio::File> {
        let parent = get_file_location(video).parent()?;
        let key = file_hash_identifier(&parent.uri());
        read_preferences()
            .folders
            .get(&key)
            .map(|uri| gio::File::for_uri(uri))
    }

    pub fn disable_series_mode(&self) -> io::Result<PreferenceEdit> {
        self.save_series_mode(&preferences_path()?, false)
    }

    pub fn remember_folder(&self) -> io::Result<PreferenceEdit> {
        self.save_series_mode(&preferences_path()?, true)
    }

    /// Whether the user turned Series Mode off for this folder.
    pub fn is_turned_off(&self) -> bool {
        read_preferences().disabled_series.contains(&self.key)
    }

    fn save_series_mode(&self, path: &Path, enabled: bool) -> io::Result<PreferenceEdit> {
        try_edit_preferences(path, |prefs, _, chosen| {
            if enabled {
                prefs
                    .folders
                    .insert(self.key.clone(), self.folder.uri().to_string());
                prefs.disabled_series.remove(&self.key);
                chosen.choose_folder(prefs, &self.key);
            } else {
                prefs.disabled_series.insert(self.key.clone());
                // Turning it on again asks about an earlier folder again. A
                // place from after "Start Over" is no first look by then.
                if prefs.declined.remove(&self.key).is_some() {
                    prefs.copying.remove(&self.key);
                }
                chosen.choose_answer(prefs, &self.key);
            }
            chosen.choose_mode(prefs, &self.key);
            Ok(Marking::None)
        })
    }

    pub fn episode_index(&self, video: &gio::File) -> Option<usize> {
        let parent = get_file_location(video).parent()?;
        if self.key != file_hash_identifier(&parent.uri()) {
            return None;
        }
        self.index_in_folder(video)
    }

    /// For windows that already matched the resolved folder key on open.
    pub fn index_in_folder(&self, video: &gio::File) -> Option<usize> {
        let basename = video.basename()?;
        self.episodes
            .iter()
            .position(|episode| episode.basename().as_ref() == Some(&basename))
    }
    pub fn ending_seconds(&self) -> Option<u32> {
        read_preferences().endings.get(&self.key).copied()
    }

    /// A position that earned a mark may already have been replaced by
    /// a replay. Carry the mark in the same write as the new rule, since
    /// retrying the earlier write under that rule can lose it.
    fn keep_finished<'a>(
        &self,
        pending: impl IntoIterator<Item = &'a Completion>,
        prefs: &Preferences,
        chosen: &mut Patch,
    ) {
        // An earlier rule change may have made the cutoff more generous.
        // Never apply it retroactively to a viewing that left no mark.
        let earned = pending
            .into_iter()
            .filter(|c| c.series == self.key && prefs.watched.get(&c.key) == Some(&true));
        chosen.completions.extend(earned.cloned());
    }

    pub fn set_ending_seconds<'a>(
        &self,
        original: Option<u32>,
        seconds: Option<u32>,
        history: &History,
        pending: impl IntoIterator<Item = &'a Completion>,
    ) -> io::Result<PreferenceEdit> {
        self.set_ending_seconds_at(&preferences_path()?, original, seconds, history, pending)
    }
    fn set_ending_seconds_at<'a>(
        &self,
        path: &Path,
        original: Option<u32>,
        seconds: Option<u32>,
        history: &History,
        pending: impl IntoIterator<Item = &'a Completion>,
    ) -> io::Result<PreferenceEdit> {
        try_edit_preferences(path, |prefs, _, chosen| {
            // The default can follow chapter markers, even when the dialog
            // displays the same number as an explicit override.
            let current = prefs.endings.get(&self.key).copied();
            if current != original && current != seconds {
                return Err(io::Error::other(
                    "Another window changed this setting. Reopen Episode Completion to review it.",
                ));
            }
            self.keep_finished(pending, prefs, chosen);
            // Keep completions from older versions under the rule that earned them.
            record_completions(&self.key, prefs, self.saved_positions(history));
            if let Some(seconds) = seconds {
                prefs.endings.insert(self.key.clone(), seconds);
            } else {
                prefs.endings.remove(&self.key);
            }
            chosen.choose_ending(prefs, &self.key);
            // An earlier change of the rule can have kept some of them.
            for (key, saved) in self.saved_positions(history) {
                if Self::can_be_finished(saved) && prefs.watched.get(key) == Some(&true) {
                    chosen.choose_mark(prefs, key);
                }
            }
            Ok(Marking::None)
        })
    }
    /// Keep a completion even when a replay replaces the last position. Older
    /// versions recorded completion only in that previous position.
    ///
    /// None if these positions cannot finish the episode under any rule.
    pub fn completion(
        &self,
        key: &str,
        previous: Option<&PlaybackPosition>,
        saved: &PlaybackPosition,
        viewing: Option<Viewing>,
    ) -> Option<Completion> {
        previous
            .into_iter()
            .chain([saved])
            .any(Self::can_be_finished)
            .then(|| Completion {
                series: self.key.clone(),
                key: key.to_owned(),
                previous: previous.cloned(),
                saved: saved.clone(),
                viewing: viewing.map(|viewing| (viewing.started, viewing.position_ns)),
            })
    }

    /// Persist older checkmarks in one batch when the episode list is shown.
    pub fn remember_watched_statuses(
        &self,
        history: &History,
    ) -> io::Result<(Vec<bool>, Option<PreferenceEdit>)> {
        let (prefs, edit) =
            self.remember_finished_at(&preferences_path()?, self.saved_positions(history))?;
        Ok((self.watched_statuses_with(history, &prefs), edit))
    }

    fn saved_positions<'a>(
        &'a self,
        history: &'a History,
    ) -> impl Iterator<Item = (&'a str, &'a PlaybackPosition)> + Clone {
        self.keys()
            .iter()
            .filter_map(|key| Some((key.as_str(), history.get(key)?)))
    }

    fn remember_finished_at<'a>(
        &self,
        path: &Path,
        positions: impl Iterator<Item = (&'a str, &'a PlaybackPosition)> + Clone,
    ) -> io::Result<(Preferences, Option<PreferenceEdit>)> {
        let mut prefs = read_strictly(path)?;
        let ending = prefs.endings.get(&self.key).copied();
        if !positions
            .clone()
            .any(|(key, pos)| !prefs.watched.contains_key(key) && Self::is_finished(pos, ending))
        {
            return Ok((prefs, None));
        }
        let finished: Vec<_> = positions
            .filter(|(_, pos)| Self::can_be_finished(pos))
            .map(|(key, pos)| (key.to_owned(), pos.clone()))
            .collect();
        let series = self.key.clone();
        let record = move |prefs: &mut Preferences| {
            let positions = finished.iter().map(|(key, pos)| (key.as_str(), pos));
            record_completions(&series, prefs, positions);
        };
        record(&mut prefs);
        // This rechecks the ending rule and respects any manual untick made by
        // another process since the read above.
        let edit = decide(path, None, record)?;
        Ok((prefs, Some(edit)))
    }

    pub fn watched_statuses(&self, history: &History) -> Vec<bool> {
        let prefs = read_preferences();
        self.watched_statuses_with(history, &prefs)
    }
    fn watched_statuses_with(&self, history: &History, prefs: &Preferences) -> Vec<bool> {
        self.watched_iter(history, prefs).collect()
    }
    fn watched_iter(&self, history: &History, prefs: &Preferences) -> impl Iterator<Item = bool> {
        let keys = self.keys();
        debug_assert_eq!(
            keys.len(),
            self.episodes.len(),
            "episodes changed after construction"
        );
        let ending = prefs.endings.get(&self.key).copied();
        keys.iter().map(move |key| {
            prefs.watched.get(key).copied().unwrap_or_else(|| {
                history
                    .get(key)
                    .is_some_and(|saved| Self::is_finished(saved, ending))
            })
        })
    }
    /// Persist a user correction for one episode without changing its saved position.
    /// Never waits, not even for another process.
    pub fn set_watched(&self, index: usize, watched: bool) -> io::Result<PreferenceEdit> {
        let key = self.keys().get(index).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "episode index is out of range")
        })?;
        let path = preferences_path()?;
        let mark = |prefs: &mut Preferences, chosen: &mut Patch| {
            prefs.mark_watched(key, watched);
            chosen.choose_mark(prefs, key);
            if watched {
                chosen.choose_rewatch(prefs, key);
            }
        };
        let edit = try_edit_preferences(&path, |prefs, _, chosen| {
            mark(prefs, chosen);
            Ok(Marking::Episode(key.clone()))
        });
        match edit {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let mut chosen = Patch::default();
                mark(&mut Preferences::default(), &mut chosen);
                queue_choice(&path, Marking::Episode(key.clone()), chosen)
            }
            edit => edit,
        }
    }
    /// Give every episode from the first through `last` the same mark in one
    /// write. Cleared episodes also start from the beginning next time.
    ///
    /// The user can have set some of them after asking for this, while it had
    /// to wait. These keep their newer mark. `asked` is `mark_revision` of the
    /// time when the user asked.
    pub fn set_watched_through_since(
        &self,
        last: usize,
        watched: bool,
        history: &History,
        asked: u64,
    ) -> io::Result<(WatchedChange, PreferenceEdit)> {
        self.set_watched_through_in(&preferences_path()?, last, watched, history, asked)
    }
    fn set_watched_through_in(
        &self,
        path: &Path,
        last: usize,
        watched: bool,
        history: &History,
        asked: u64,
    ) -> io::Result<(WatchedChange, PreferenceEdit)> {
        let mut changes = Vec::new();
        let edit = try_edit_preferences(path, |prefs, edits, chosen| {
            let newer = |key: &&String| edits.ticked_since(key, asked);
            // Another window may have changed some of them since the list was shown.
            let statuses = self.watched_statuses_with(history, prefs);
            for (key, _) in self
                .keys()
                .iter()
                .zip(statuses)
                .take(last + 1)
                .filter(|(key, status)| *status != watched && !newer(key))
            {
                let before = prefs.mark(key);
                prefs.mark_watched(key, watched);
                if !watched && let Some(saved) = history.get(key) {
                    prefs.rewatch.insert(key.clone(), saved.position_ns);
                }
                changes.push(ChangedMark {
                    key: key.clone(),
                    before,
                    after: prefs.mark(key),
                    revision: edits.revision,
                });
            }
            let keys = self.keys().iter().take(last + 1);
            for key in keys.filter(|key| !newer(key)) {
                chosen.choose_mark(prefs, key);
                // A place to pass over in a watched episode is not the user's.
                if !watched || !prefs.rewatch.contains_key(key) {
                    chosen.choose_rewatch(prefs, key);
                }
            }
            Ok(Marking::Changed)
        })?;
        Ok((WatchedChange(changes), edit))
    }
    pub fn continuation(&self, history: &History) -> Option<(gio::File, u64)> {
        // Watched overrides can refine a history entry, never create one.
        // Avoid a preferences read and a portal lookup per episode on first use.
        if history.is_empty() {
            return None;
        }
        let prefs = read_preferences();
        self.continuation_with(history, &prefs)
    }
    fn continuation_with(
        &self,
        history: &History,
        prefs: &Preferences,
    ) -> Option<(gio::File, u64)> {
        // Only offer a series we've played. A sample later in the series
        // counts as playback, but must never move us past an earlier gap.
        self.saved_positions(history).next()?;
        let index = self.watched_iter(history, prefs).position(|done| !done)?;
        let ending = prefs.endings.get(&self.key).copied();
        let position = history.get(&self.keys()[index]).map_or(0, |saved| {
            Self::resume_position(prefs, &self.keys()[index], saved, ending)
        });
        Some((self.episodes[index].clone(), position))
    }
    /// Preserve an older implicit checkmark before crash recovery could
    /// replace this record. Navigation uses only the latest resume point and
    /// restarts an episode in its ending. A failed save still returns the
    /// position according to the settings that can be read.
    pub fn prepare_replay(
        &self,
        key: &str,
        saved: &PlaybackPosition,
        navigating: bool,
    ) -> (u64, io::Result<Option<PreferenceEdit>>) {
        let remembered = if Self::can_be_finished(saved) {
            preferences_path()
                .and_then(|path| self.remember_finished_at(&path, [(key, saved)].into_iter()))
        } else {
            Ok((read_preferences(), None))
        };
        let (prefs, edit) = match remembered {
            Ok((prefs, edit)) => (prefs, Ok(edit)),
            Err(error) => (read_preferences(), Err(error)),
        };
        let position = if navigating {
            let ending = prefs.endings.get(&self.key).copied();
            Self::resume_position(&prefs, key, saved, ending)
        } else {
            prefs.resume_at(key, saved)
        };
        (position, edit)
    }

    fn resume_position(
        prefs: &Preferences,
        key: &str,
        saved: &PlaybackPosition,
        ending: Option<u32>,
    ) -> u64 {
        if Self::is_finished(saved, ending) {
            0
        } else {
            prefs.resume_at(key, saved)
        }
    }

    // No ending rule covers more than half an episode. Avoid reading the
    // preferences file on early playback saves that cannot earn a checkmark.
    fn can_be_finished(saved: &PlaybackPosition) -> bool {
        !saved.recovered
            && saved.duration_ns > 0
            && saved.position_ns > 0
            && saved.position_ns >= saved.duration_ns / 2
    }

    pub fn is_finished(saved: &PlaybackPosition, ending_override_seconds: Option<u32>) -> bool {
        if !Self::can_be_finished(saved) {
            return false;
        }
        if saved.position_ns >= saved.duration_ns {
            return true;
        }
        // The ending window never covers more than half of the episode, so a
        // long override or a mis-tagged early Credits chapter cannot mark short
        // episodes as watched after a few seconds.
        let half_ns = saved.duration_ns / 2;
        let ending_ns = if let Some(seconds) = ending_override_seconds {
            u64::from(seconds)
                .saturating_mul(1_000_000_000)
                .min(half_ns)
        } else if let Some(credits) = saved.credits_start_ns.filter(|credits| *credits >= half_ns) {
            return saved.position_ns >= credits;
        } else {
            (u64::from(DEFAULT_ENDING_SECONDS) * 1_000_000_000).min(half_ns)
        };
        saved.position_ns >= saved.duration_ns.saturating_sub(ending_ns)
    }
}

/// The resume point of a video opened without its series.
pub fn resume_at(key: &str, saved: &PlaybackPosition) -> u64 {
    read_preferences().resume_at(key, saved)
}

/// Ticks what these have earned by the time it is saved. That can be a while
/// after the viewing, if it failed before, and an untick since then stays.
pub(crate) fn save_completions(completions: Vec<Completion>) -> io::Result<PreferenceEdit> {
    save_completions_at(&preferences_path()?, completions)
}

fn save_completions_at(path: &Path, completions: Vec<Completion>) -> io::Result<PreferenceEdit> {
    // Undo of a range need not count this as another change of the mark. It
    // can only tick an episode, so the value shows it.
    decide(path, None, move |prefs| {
        apply_completions(prefs, &completions);
    })
}

fn apply_completions(prefs: &mut Preferences, completions: &[Completion]) {
    for completion in completions {
        if is_earned(completion, prefs) {
            prefs.complete(&completion.key);
        }
    }
}

fn is_earned(completion: &Completion, prefs: &Preferences) -> bool {
    let Completion {
        series,
        key,
        previous,
        saved,
        viewing,
    } = completion;
    let ending = prefs.endings.get(series).copied();
    match prefs.watched.get(key) {
        Some(true) => false,
        None => previous
            .iter()
            .chain([saved])
            .any(|pos| Series::is_finished(pos, ending)),
        Some(false) => viewing.is_some_and(|(started, position_ns)| {
            let unticked_at = prefs.unticked_at.get(key);
            let begun = PlaybackPosition {
                position_ns,
                ..saved.clone()
            };
            unticked_at.is_none_or(|time| started > *time)
                && Series::is_finished(saved, ending)
                && !Series::is_finished(&begun, ending)
        }),
    }
}

/// Ticks the episodes of `series` that these positions finish and that have no
/// mark of their own yet.
fn record_completions<'a>(
    series: &str,
    prefs: &mut Preferences,
    positions: impl Iterator<Item = (&'a str, &'a PlaybackPosition)>,
) {
    let ending = prefs.endings.get(series).copied();
    for (key, pos) in positions {
        if !prefs.watched.contains_key(key) && Series::is_finished(pos, ending) {
            prefs.watched.insert(key.to_owned(), true);
        }
    }
}

/// Call once an episode's position is being saved. New playback ends its fresh
/// start. A window that was open when the episode was cleared only moves the
/// position to pass over. Project that change immediately, then settle it
/// against the actual predecessor only if this particular save succeeds.
pub(crate) fn settle_rewatch(
    key: &str,
    saved_ns: u64,
    viewing: Option<Viewing>,
    save: Receipt,
) -> io::Result<PreferenceEdit> {
    let path = preferences_path()?;
    settle_rewatch_at(&path, key, None, saved_ns, viewing, Some(save))
}

/// A known predecessor for an existing position, or the live prediction
/// and eventual answer of a save in progress.
fn settle_rewatch_at(
    path: &Path,
    key: &str,
    previous_ns: Option<u64>,
    saved_ns: u64,
    viewing: Option<Viewing>,
    save: Option<Receipt>,
) -> io::Result<PreferenceEdit> {
    let key = key.to_owned();
    decide(path, save.clone(), move |prefs| {
        let Some(skipped) = prefs.rewatch.get(&key).copied() else {
            return;
        };
        let previous_ns = save.as_ref().map_or(previous_ns, Receipt::previous_ns);
        let continues = viewing.is_some_and(|viewing| {
            viewing.continues_rewatch(prefs.unticked_at.get(&key), saved_ns)
        });
        // After clearing, a new viewing can reach exactly the same place,
        // especially at the end. Preserve inherited skips on other episodes.
        if previous_ns == Some(saved_ns) && (!continues || prefs.watched.get(&key) != Some(&false))
        {
            return;
        }
        if previous_ns == Some(skipped) && !continues {
            prefs.rewatch.insert(key.clone(), saved_ns);
        } else {
            prefs.rewatch.remove(&key);
        }
    })
}

/// Lists the episode candidates in `folder`. Reading stops at the first entry
/// past `MAX_SERIES_FOLDER_ENTRIES`, and the result is None for such a folder.
fn enumerate_names(
    folder: &gio::File,
    cancel: Option<&gio::Cancellable>,
) -> Result<Option<Vec<(PathBuf, String)>>, glib::Error> {
    let e = folder.enumerate_children(
        "standard::name,standard::type",
        gio::FileQueryInfoFlags::NONE,
        cancel,
    )?;
    let mut names = Vec::new();
    let mut entries = 0usize;
    loop {
        match e.next_file(cancel) {
            Ok(Some(info)) => {
                entries += 1;
                if entries > MAX_SERIES_FOLDER_ENTRIES {
                    return Ok(None);
                }
                let path = info.name();
                let display = path.to_string_lossy().into_owned();
                let ext = display
                    .rsplit_once('.')
                    .map(|(_, x)| x.to_ascii_lowercase());
                if info.file_type() == gio::FileType::Regular
                    && !display.starts_with('.')
                    && ext
                        .as_deref()
                        .is_some_and(|x| VIDEO_EXTENSIONS.contains(&x))
                {
                    names.push((path, display));
                }
            }
            Ok(None) => break,
            Err(error) => return Err(error),
        }
    }
    Ok(Some(names))
}

fn log_oversized_folder(folder: &gio::File) {
    let uri = folder.uri().to_string();
    let mut logged = OVERSIZED_FOLDERS_LOGGED
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if logged.insert(uri.clone()) {
        eprintln!(
            "Not treating {uri} as a series: it has more than {MAX_SERIES_FOLDER_ENTRIES} entries"
        );
    }
}
