//! The series preferences file and the edits on their way to it.
//!
//! An edit by the user reads, changes and locks the file at once and leaves the
//! durable write to a thread. A single checkmark stands on its own, so it does
//! not need the lock before that either. What follows from playback must not make a window
//! wait, so it is a `Decision`: the thread takes the lock for it and decides
//! again from what the file holds by then.
//!
//! Until an edit is on disk every reader in this process sees its result. Once
//! this process has the lock it keeps it until the last of its edits is on disk,
//! so another process can never edit an outdated copy.
use crate::history::{Completion, Receipt};
use crate::state_file::{
    self, LOCK_LIMIT, PendingWrite, Repair, app_data_dir, atomic_write, lock_with_timeout,
    queue_write, read_json_object_or_missing, unix_seconds, valid_entries,
};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub(super) struct Preferences {
    #[serde(default)]
    pub folders: HashMap<String, String>,
    /// Opt-outs are independent of remembered folder grants.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub disabled_series: BTreeSet<String>,
    #[serde(default)]
    pub endings: HashMap<String, u32>,
    /// Completed episodes and manual choices, independent of the latest resume point.
    #[serde(default)]
    pub watched: HashMap<String, bool>,
    /// Ignore older playbacks, including ones still open in another window.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub unticked_at: HashMap<String, SystemTime>,
    /// Old positions to pass over after several episodes were cleared at once
    /// for a rewatch. An entry counts only while history still holds exactly
    /// that position, so any newer one, including a recovered one, replaces it.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub rewatch: HashMap<String, u64>,
    /// Folders that got the progress of an earlier folder, with the key of
    /// that one. It shows that a series was in both when it moves again.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub copied: HashMap<String, String>,
    /// The same for folders where the user declined it.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub declined: HashMap<String, String>,
    /// Folders in `copied` whose positions may not have arrived, as after a
    /// crash. Only noted if a place that was just begun has to make room for
    /// one of them. 1.2.0 and older leave it alone.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub copying: HashMap<String, String>,
    /// Settings of a newer version. Every edit writes them back, so that going
    /// back to this version for a while does not lose them.
    #[serde(flatten)]
    pub unknown: serde_json::Map<String, serde_json::Value>,
}

/// An edit that every reader sees already and that is on its way to the disk.
/// Dropping it waits for the disk.
#[derive(Debug)]
pub(crate) struct PreferenceEdit {
    path: PathBuf,
    write: PendingWrite,
    /// Empty for a decision or a single choice, which nobody takes back.
    inverse: Patch,
}

impl PreferenceEdit {
    /// None if the write is still running at `until`. After an error readers
    /// see the file without this edit.
    pub fn result(&mut self, until: Option<Instant>) -> Option<io::Result<()>> {
        self.write.result(until)
    }

    /// True if this edit takes a checkmark away. An Undo that no longer
    /// applies to an episode has no inverse for it.
    pub fn removed_tick(&self, key: &str) -> bool {
        self.inverse
            .watched
            .iter()
            .any(|(other, before)| other == key && *before == Some(true))
    }

    pub fn abandon(&mut self) {
        self.write.abandon();
    }

    /// Restores what this edit changed, for when it can no longer be stopped.
    /// Like all that must not fail or wait, this is a decision.
    pub fn way_back(&self) -> impl FnOnce() -> io::Result<Self> + use<> {
        let (path, inverse) = (self.path.clone(), self.inverse.clone());
        move || decide(&path, None, move |prefs| inverse.apply(prefs))
    }
}

/// Waits on the writing thread until no other process has the settings. From
/// then on they belong to this process until the value is dropped, unless an
/// edit takes over the lock and releases it when it is on disk.
///
/// Every edit and write in this process uses the same lock, so whoever holds
/// this holds up other processes only.
pub(crate) struct SettingsLock {
    path: PathBuf,
    claim: Arc<Claim>,
}

struct Claim {
    wanted: AtomicBool,
    answer: Mutex<Option<io::Result<()>>>,
}

impl SettingsLock {
    pub fn request() -> io::Result<Self> {
        let path = preferences_path()?;
        let claim = Arc::new(Claim {
            wanted: AtomicBool::new(true),
            answer: Mutex::new(None),
        });
        let (target, taken, answered) = (path.clone(), Arc::clone(&claim), Arc::clone(&claim));
        let take = move || {
            let mut files = lock_for_edit(&target, LOCK_LIMIT)?;
            // Dropping it either has happened, or finds the lock.
            if !taken.wanted.load(Ordering::Acquire) {
                files.release_unused(&target);
            }
            Ok(())
        };
        queue_write(&path, take, move |result| {
            let answer = answered.answer.lock();
            *answer.unwrap_or_else(PoisonError::into_inner) = Some(result);
        })?;
        Ok(Self { path, claim })
    }

    /// None while it is still waiting. An error if the other process has kept
    /// the file too long, or if it cannot be read.
    pub fn answer(&self) -> Option<io::Result<()>> {
        let answer = self.claim.answer.lock();
        answer.unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Drop for SettingsLock {
    fn drop(&mut self) {
        self.claim.wanted.store(false, Ordering::Release);
        files().release_unused(&self.path);
    }
}

/// The edits of one file that are not on disk yet. An entry exists as long as
/// there are any.
#[derive(Default)]
struct Pending {
    changes: VecDeque<Change>,
    /// None while the file may still change under other processes.
    locked: Option<Locked>,
}

struct Locked {
    on_disk: Preferences,
    _lock: fs::File,
}

enum Change {
    /// With the revision of each mark that it stands for.
    Patch(Box<Patch>, Vec<(String, u64)>),
    Decision {
        after: Option<Receipt>,
        decide: Decision,
    },
}

/// An edit that depends on the settings it finds. It runs more than once, so
/// it must not have side effects.
type Decision = Box<dyn Fn(&mut Preferences) + Send>;

impl Pending {
    fn apply_to(&self, prefs: &mut Preferences) {
        for change in &self.changes {
            change.apply(prefs);
        }
    }

    /// Even while we hold the preferences lock, a history receipt can
    /// change the answer. Project from disk once per read, as for unlocked
    /// files. Only the confirmed settings are safe to cache.
    fn current(&self) -> Option<Cow<'_, Preferences>> {
        let saved = &self.locked.as_ref()?.on_disk;
        if self.changes.is_empty() {
            return Some(Cow::Borrowed(saved));
        }
        let mut current = saved.clone();
        self.apply_to(&mut current);
        Some(Cow::Owned(current))
    }
}

impl Change {
    /// On the writer the preceding save must have succeeded. Readers may
    /// also project the decision while it is pending.
    fn ready(&self) -> bool {
        match self {
            Self::Patch(..) => true,
            Self::Decision { after, .. } => after.as_ref().is_none_or(Receipt::succeeded),
        }
    }

    fn revision(&self, key: &str) -> Option<u64> {
        match self {
            Self::Patch(_, marks) => marks.iter().find(|(k, _)| k == key).map(|(_, r)| *r),
            Self::Decision { .. } => None,
        }
    }

    fn apply(&self, prefs: &mut Preferences) {
        match self {
            Self::Patch(patch, ..) => patch.apply(prefs),
            Self::Decision { after, decide } => {
                if after.as_ref().is_none_or(|save| !save.failed()) {
                    decide(prefs);
                }
            }
        }
    }
}

/// Which checkboxes the user set. A single choice counts even if another
/// window has already set the same value. A range fills only the gaps.
pub(super) enum Marking {
    Episode(String),
    Changed,
    None,
}

/// Undo must notice a mark changed back and forth in another window, even
/// when the value is the same again. These revisions live only in this process.
pub(super) struct MarkEdits {
    pub revision: u64,
    marks: BTreeMap<String, MarkRevision>,
}

#[derive(Default)]
struct MarkRevision {
    saved: u64,
    current: u64,
    /// The last one from a single checkbox, unless that failed.
    ticked: u64,
}

impl MarkEdits {
    pub fn current(&self, key: &str) -> u64 {
        self.marks.get(key).map_or(0, |mark| mark.current)
    }

    /// Whether the user has set this checkbox by itself since `asked`. Ranges
    /// and Undo do not count. They run in the order in which they were asked
    /// for, so a later one always goes on from what they did.
    pub fn ticked_since(&self, key: &str, asked: u64) -> bool {
        self.marks.get(key).is_some_and(|mark| mark.ticked > asked)
    }

    /// `changed` holds what differs from before, and `chosen` all that the user
    /// asked for.
    fn queue(&mut self, marking: Marking, mut changed: Patch, chosen: Patch) -> Change {
        let revision = self.revision;
        let marks = match marking {
            Marking::Episode(key) => {
                self.marks.entry(key.clone()).or_default().ticked = revision;
                vec![(key, revision)]
            }
            Marking::Changed => {
                let named = |key: &String| changed.watched.iter().any(|(other, _)| other == key);
                // A range leaves the others to the edit that has set them.
                // It stands in for that one, should its write fail.
                let kept = chosen.watched.iter().filter(|(key, _)| !named(key));
                let kept = kept.map(|(key, _)| (key.clone(), self.current(key)));
                let changed = changed
                    .watched
                    .iter()
                    .map(|(key, _)| (key.clone(), revision));
                changed.chain(kept).collect()
            }
            Marking::None => Vec::new(),
        };
        for (key, revision) in &marks {
            self.marks.entry(key.clone()).or_default().current = *revision;
        }
        changed.extend(chosen);
        Change::Patch(Box::new(changed), marks)
    }

    /// `later` holds the edits of the same file that are still pending.
    fn finish(&mut self, change: Change, saved: bool, later: &VecDeque<Change>) {
        let Change::Patch(_, marks) = change else {
            return;
        };
        for (key, revision) in marks {
            let Some(mark) = self.marks.get_mut(&key) else {
                continue;
            };
            if saved {
                mark.saved = revision;
            } else {
                let mut later = later.iter().rev();
                let later = later.find_map(|change| change.revision(&key));
                mark.current = later.unwrap_or(mark.saved);
                if mark.ticked == revision {
                    mark.ticked = 0;
                }
            }
        }
    }
}

struct Files {
    pending: BTreeMap<PathBuf, Pending>,
    edits: MarkEdits,
    /// How often this process has locked a file. It writes only after that.
    locks: u64,
}

static FILES: Mutex<Files> = Mutex::new(Files {
    pending: BTreeMap::new(),
    edits: MarkEdits {
        revision: 0,
        marks: BTreeMap::new(),
    },
    locks: 0,
});

fn files() -> MutexGuard<'static, Files> {
    FILES.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Files {
    /// The last edit on its way to the disk releases the lock otherwise.
    fn release_unused(&mut self, path: &Path) {
        if self.pending.get(path).is_some_and(|p| p.changes.is_empty()) {
            self.pending.remove(path);
        }
    }

    fn locked(&self, path: &Path) -> Option<&Locked> {
        self.pending.get(path)?.locked.as_ref()
    }
}

/// The settings with every edit that this process has made. `read` returns
/// what the file holds.
fn read_with_edits<E>(
    path: &Path,
    read: impl Fn() -> Result<(Preferences, E), io::Error>,
) -> io::Result<(Preferences, Option<E>)> {
    loop {
        let locks = {
            let files = files();
            if let Some(current) = files.pending.get(path).and_then(Pending::current) {
                return Ok((current.into_owned(), None));
            }
            files.locks
        };
        // Do not hold up an edit while the disk is slow.
        let (mut prefs, extra) = read()?;
        let files = files();
        if files.locks != locks {
            // The file may hold some of the edits by now.
            continue;
        }
        if let Some(pending) = files.pending.get(path) {
            pending.apply_to(&mut prefs);
        }
        return Ok((prefs, Some(extra)));
    }
}

/// Makes sure that this process has the lock and knows what the file holds.
/// Waits for another process, but not for good.
fn lock_for_edit(path: &Path, limit: Duration) -> io::Result<MutexGuard<'static, Files>> {
    let deadline = Instant::now() + limit;
    let pause = (limit / 20).min(Duration::from_millis(10));
    let lock = loop {
        // Another thread of this process can be faster. Its lock is as good.
        let files = files();
        if files.locked(path).is_some() {
            return Ok(files);
        }
        drop(files);
        match lock_with_timeout(path, Duration::ZERO) {
            Err(error) if error.kind() == io::ErrorKind::TimedOut && Instant::now() < deadline => {
                std::thread::sleep(pause);
            }
            lock => break lock?,
        }
    };
    let on_disk: Preferences = read_json_object_or_missing(path)?;
    let mut files = files();
    files.locks += 1;
    let pending = files.pending.entry(path.to_owned()).or_default();
    pending.locked = Some(Locked {
        on_disk,
        _lock: lock,
    });
    Ok(files)
}

/// What an edit changed. If an earlier write fails, the later ones still have
/// to apply without it. So what the user chose belongs in it even where the
/// settings say so already, since they can owe that to an earlier edit.
#[derive(Clone, Debug, Default)]
pub(super) struct Patch {
    /// Replay these before changing the rule, in case an earlier write failed.
    pub completions: Vec<Completion>,
    folders: Changes<String>,
    disabled_series: Changes<()>,
    endings: Changes<u32>,
    watched: Changes<bool>,
    unticked_at: Changes<SystemTime>,
    rewatch: Changes<u64>,
    copied: Changes<String>,
    declined: Changes<String>,
    copying: Changes<String>,
}

/// The new value of each key that differs. None removes it.
type Changes<T> = Vec<(String, Option<T>)>;

fn changes<T: Clone + PartialEq>(old: &HashMap<String, T>, new: &HashMap<String, T>) -> Changes<T> {
    let removed = old.keys().filter(|key| !new.contains_key(*key));
    new.iter()
        .filter(|(key, value)| old.get(*key) != Some(value))
        .map(|(key, value)| (key.clone(), Some(value.clone())))
        .chain(removed.map(|key| (key.clone(), None)))
        .collect()
}

fn apply<T: Clone>(changes: &Changes<T>, map: &mut HashMap<String, T>) {
    for (key, value) in changes {
        match value {
            Some(value) => map.insert(key.clone(), value.clone()),
            None => map.remove(key),
        };
    }
}

fn choose<T: Clone>(changes: &mut Changes<T>, map: &HashMap<String, T>, key: &str) {
    changes.push((key.to_owned(), map.get(key).cloned()));
}

/// Each of these takes the present value as one that the user chose. Call them
/// once the edit has made its changes. Never pass on what only follows from
/// playback, because the save behind it can fail as well.
impl Patch {
    pub fn choose_mark(&mut self, prefs: &Preferences, key: &str) {
        choose(&mut self.watched, &prefs.watched, key);
        choose(&mut self.unticked_at, &prefs.unticked_at, key);
    }

    pub fn choose_rewatch(&mut self, prefs: &Preferences, key: &str) {
        choose(&mut self.rewatch, &prefs.rewatch, key);
    }

    pub fn choose_ending(&mut self, prefs: &Preferences, series: &str) {
        choose(&mut self.endings, &prefs.endings, series);
    }

    pub fn choose_folder(&mut self, prefs: &Preferences, series: &str) {
        choose(&mut self.folders, &prefs.folders, series);
    }

    pub fn choose_mode(&mut self, prefs: &Preferences, series: &str) {
        let disabled = prefs.disabled_series.contains(series).then_some(());
        self.disabled_series.push((series.to_owned(), disabled));
    }

    /// The answer about the progress of another folder.
    pub fn choose_answer(&mut self, prefs: &Preferences, series: &str) {
        choose(&mut self.copied, &prefs.copied, series);
        choose(&mut self.declined, &prefs.declined, series);
        choose(&mut self.copying, &prefs.copying, series);
    }

    fn extend(&mut self, other: Self) {
        let Self {
            completions,
            folders,
            disabled_series,
            endings,
            watched,
            unticked_at,
            rewatch,
            copied,
            declined,
            copying,
        } = other;
        self.completions.extend(completions);
        self.folders.extend(folders);
        self.disabled_series.extend(disabled_series);
        self.endings.extend(endings);
        self.watched.extend(watched);
        self.unticked_at.extend(unticked_at);
        self.rewatch.extend(rewatch);
        self.copied.extend(copied);
        self.declined.extend(declined);
        self.copying.extend(copying);
    }

    // Name every field, without `..`. A setting that a patch leaves out would
    // work until its write is done and then be gone, without an error.
    fn between(old: &Preferences, new: &Preferences) -> Self {
        let Preferences {
            folders,
            disabled_series,
            endings,
            watched,
            unticked_at,
            rewatch,
            copied,
            declined,
            copying,
            // No edit changes these. They stay as they are in the file.
            unknown: _,
        } = new;
        let added = disabled_series.difference(&old.disabled_series);
        let removed = old.disabled_series.difference(disabled_series);
        Self {
            completions: Vec::new(),
            folders: changes(&old.folders, folders),
            disabled_series: added
                .map(|key| (key.clone(), Some(())))
                .chain(removed.map(|key| (key.clone(), None)))
                .collect(),
            endings: changes(&old.endings, endings),
            watched: changes(&old.watched, watched),
            unticked_at: changes(&old.unticked_at, unticked_at),
            rewatch: changes(&old.rewatch, rewatch),
            copied: changes(&old.copied, copied),
            declined: changes(&old.declined, declined),
            copying: changes(&old.copying, copying),
        }
    }

    fn apply(&self, prefs: &mut Preferences) {
        let Self {
            completions,
            folders,
            disabled_series,
            endings,
            watched,
            unticked_at,
            rewatch,
            copied,
            declined,
            copying,
        } = self;
        super::apply_completions(prefs, completions);
        apply(folders, &mut prefs.folders);
        for (key, value) in disabled_series {
            match value {
                Some(()) => prefs.disabled_series.insert(key.clone()),
                None => prefs.disabled_series.remove(key),
            };
        }
        apply(endings, &mut prefs.endings);
        apply(watched, &mut prefs.watched);
        apply(unticked_at, &mut prefs.unticked_at);
        apply(rewatch, &mut prefs.rewatch);
        apply(copied, &mut prefs.copied);
        apply(declined, &mut prefs.declined);
        apply(copying, &mut prefs.copying);
    }
}

pub(super) fn preferences_path() -> io::Result<PathBuf> {
    Ok(app_data_dir()?.join("series_preferences.json"))
}

/// For decisions that lead to an edit. A damaged file is an error.
pub(super) fn read_strictly(path: &Path) -> io::Result<Preferences> {
    let read = || Ok((read_json_object_or_missing(path)?, ()));
    Ok(read_with_edits(path, read)?.0)
}

/// Marks that the user sets from now on have a later revision than this.
pub(crate) fn mark_revision() -> u64 {
    files().edits.revision
}

/// `look` sees which checkboxes were set last.
pub(super) fn with_mark_edits<T>(look: impl FnOnce(&MarkEdits) -> T) -> T {
    look(&files().edits)
}

pub(super) fn read_preferences() -> Preferences {
    playback_preferences(preferences_path()).0
}

pub(super) fn playback_preferences(path: io::Result<PathBuf>) -> (Preferences, Option<io::Error>) {
    let path = match path {
        Ok(path) => path,
        Err(error) => return state_file::playback_preferences(Err(error), salvage),
    };
    let read = || Ok(state_file::playback_preferences(Ok(path.clone()), salvage));
    match read_with_edits(&path, read) {
        Ok((prefs, error)) => (prefs, error.flatten()),
        Err(error) => (Preferences::default(), Some(error)),
    }
}

/// The settings in a damaged file that can still be read.
fn salvage(mut raw: serde_json::Value) -> Preferences {
    let mut take = |name| {
        let settings = raw.as_object_mut();
        settings
            .and_then(|all| all.remove(name))
            .unwrap_or_default()
    };
    Preferences {
        folders: valid_entries(&take("folders")),
        disabled_series: take("disabled_series")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect(),
        endings: valid_entries(&take("endings")),
        watched: valid_entries(&take("watched")),
        unticked_at: valid_entries(&take("unticked_at")),
        rewatch: valid_entries(&take("rewatch")),
        copied: valid_entries(&take("copied")),
        declined: valid_entries(&take("declined")),
        copying: valid_entries(&take("copying")),
        // Last, when only what this version does not know is left.
        unknown: raw.as_object().cloned().unwrap_or_default(),
    }
}

/// Lets edits work again after the file was damaged. See `state_file::repair`.
pub(crate) fn repair_preferences() -> io::Result<Option<Repair>> {
    repair_at(&preferences_path()?, unix_seconds())
}

pub(super) fn repair_at(path: &Path, stamp: u64) -> io::Result<Option<Repair>> {
    // An edit on its way to the disk could read the file, and has its lock.
    if files().locked(path).is_some() {
        return Ok(None);
    }
    state_file::repair(path, stamp, salvage)
}

/// For an edit that the user asked for. It is refused at once if the file is
/// damaged, and with `WouldBlock` while another process has it. `update` also
/// names what the user chose, see `Patch`.
pub(super) fn try_edit_preferences(
    path: &Path,
    update: impl FnOnce(&mut Preferences, &MarkEdits, &mut Patch) -> io::Result<Marking>,
) -> io::Result<PreferenceEdit> {
    // If our own writer is reading the file, use the same path as for
    // another process. Retrying here would sleep on the GTK thread.
    let files = lock_for_edit(path, Duration::ZERO).map_err(|error| match error.kind() {
        io::ErrorKind::TimedOut => io::ErrorKind::WouldBlock.into(),
        _ => error,
    })?;
    edit_locked(files, path, update)
}

fn edit_locked(
    mut files: MutexGuard<'static, Files>,
    path: &Path,
    update: impl FnOnce(&mut Preferences, &MarkEdits, &mut Patch) -> io::Result<Marking>,
) -> io::Result<PreferenceEdit> {
    let gone = || io::Error::other("the pending preferences are gone");
    let files = &mut *files;
    let edits = &mut files.edits;
    let pending = files.pending.get_mut(path).ok_or_else(gone)?;
    let current = pending.current().ok_or_else(gone)?;
    let mut value = current.as_ref().clone();
    let mut chosen = Patch::default();
    edits.revision += 1;
    // It cannot run before `files` is released.
    let started = update(&mut value, edits, &mut chosen).and_then(|marking| {
        let write = start_write(path)?;
        Ok((write, marking))
    });
    match started {
        Ok((write, marking)) => {
            let patch = Patch::between(&current, &value);
            let inverse = Patch::between(&value, &current);
            pending
                .changes
                .push_back(edits.queue(marking, patch, chosen));
            let path = path.to_owned();
            Ok(PreferenceEdit {
                path,
                write,
                inverse,
            })
        }
        Err(error) => {
            files.release_unused(path);
            Err(error)
        }
    }
}

/// For a choice that does not depend on the settings it finds. Readers see it
/// at once and the writer takes the lock for it, so nothing waits here while
/// another process has the file. If that process keeps it, the write fails.
pub(super) fn queue_choice(
    path: &Path,
    marking: Marking,
    chosen: Patch,
) -> io::Result<PreferenceEdit> {
    let files = &mut *files();
    // It cannot run before `files` is released.
    let write = start_write(path)?;
    files.edits.revision += 1;
    let change = files.edits.queue(marking, Patch::default(), chosen);
    let pending = files.pending.entry(path.to_owned()).or_default();
    pending.changes.push_back(change);
    Ok(PreferenceEdit {
        path: path.to_owned(),
        write,
        inverse: Patch::default(),
    })
}

/// For what follows from playback. Returns at once, whatever the disk or
/// another process does. If `after` is a write that fails, the decision is
/// dropped without an error of its own.
pub(super) fn decide(
    path: &Path,
    after: Option<Receipt>,
    decision: impl Fn(&mut Preferences) + Send + 'static,
) -> io::Result<PreferenceEdit> {
    let mut files = files();
    // It cannot run before `files` is released.
    let write = start_write(path)?;
    let pending = files.pending.entry(path.to_owned()).or_default();
    pending.changes.push_back(Change::Decision {
        after,
        decide: Box::new(decision),
    });
    Ok(PreferenceEdit {
        path: path.to_owned(),
        write,
        inverse: Patch::default(),
    })
}

fn start_write(path: &Path) -> io::Result<PendingWrite> {
    let target = path.to_owned();
    PendingWrite::start(path, move || write_next(&target))
}

/// Runs once for each change, in their order.
fn write_next(path: &Path) -> io::Result<()> {
    let result = write_first_change(path);
    let files = &mut *files();
    let Some(pending) = files.pending.get_mut(path) else {
        return Err(io::Error::other("the pending preferences are gone"));
    };
    if let Some(change) = pending.changes.pop_front() {
        files.edits.finish(change, result.is_ok(), &pending.changes);
    }
    if pending.changes.is_empty() {
        // Readers go back to the file and other processes can lock it.
        files.pending.remove(path);
        return result.map(drop);
    }
    if let (Some(value), Some(locked)) = (result?, &mut pending.locked) {
        locked.on_disk = value;
    }
    Ok(())
}

/// Returns the new contents, or None if there was nothing to change.
fn write_first_change(path: &Path) -> io::Result<Option<Preferences>> {
    let changed = |files: &Files, prefs: &Preferences| {
        let mut value = prefs.clone();
        let first = files.pending.get(path).and_then(|p| p.changes.front());
        if let Some(change) = first {
            change.apply(&mut value);
        }
        // An edit by the user also brings the file into its present form.
        let wanted = !matches!(first, Some(Change::Decision { .. })) || value != *prefs;
        wanted.then_some(value)
    };
    let locked = {
        let files = files();
        let first = files.pending.get(path).and_then(|p| p.changes.front());
        if first.is_none_or(|change| !change.ready()) {
            return Ok(None);
        }
        files.locked(path).is_some()
    };
    if !locked {
        // Most decisions change nothing. They need no lock, and a damaged file
        // is no reason to complain about them.
        let prefs = state_file::playback_preferences(Ok(path.to_owned()), salvage).0;
        if changed(&files(), &prefs).is_none() {
            return Ok(None);
        }
    }
    let value = {
        let files = lock_for_edit(path, LOCK_LIMIT)?;
        files
            .locked(path)
            .and_then(|locked| changed(&files, &locked.on_disk))
    };
    if let Some(value) = &value {
        atomic_write(path, &serde_json::to_vec(value).map_err(io::Error::other)?)?;
    }
    Ok(value)
}
