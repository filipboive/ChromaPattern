//! Ordered, atomic, Python-format-compatible per-episode playback history.
use crate::state_file::{
    PendingWrite, app_data_dir, atomic_write, lock_state_file, move_aside,
    read_json_object_if_present, read_json_object_or_missing, repair_if, unix_seconds,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{
    collections::{HashMap, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Instant, SystemTime},
};

mod journal;
mod recovery;
pub(crate) use journal::Receipt;
use journal::{Change, Effect, Fresh, Journal, Plan, Write};
use recovery::Recovery;

const MAX_HISTORY_ITEMS: usize = 1000;
const BROWSING_PREFIX: &str = "browse:";
/// From here on a new viewing counts more than a position from another folder.
pub(crate) const NEW_VIEWING_NS: u64 = 60_000_000_000;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybackPosition {
    #[serde(default, rename = "position")]
    pub position_ns: u64,
    #[serde(default, rename = "duration")]
    pub duration_ns: u64,
    #[serde(default, rename = "credits_start")]
    pub credits_start_ns: Option<u64>,
    /// An interrupted viewing can be resumed but is not a completion.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recovered: bool,
}
impl PlaybackPosition {
    /// Only just begun, while another folder has a place further on.
    pub fn gives_way_to(&self, there_ns: u64) -> bool {
        self.position_ns < NEW_VIEWING_NS && self.position_ns < there_ns
    }

    pub fn resume_at(&self) -> u64 {
        if self.duration_ns > 0 && self.position_ns >= self.duration_ns {
            0
        } else {
            self.position_ns
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LoadStatus {
    Ok,
    #[default]
    Missing,
    Unreadable(io::ErrorKind, String),
}

#[derive(Debug, Default)]
pub struct History {
    items: Vec<(String, PlaybackPosition)>,
    /// Position in `items` of the first entry for each key. It is rebuilt whenever
    /// `items` is replaced, so lookups do not scan the whole history.
    index: HashMap<String, usize>,
    // Local to this application. Never serialize a process's monotonic clock.
    saved_activity: Activity,
    load_status: LoadStatus,
    saving: Journal,
    save_errors: VecDeque<io::Error>,
    /// A save has reached the disk since `take_saved` last asked.
    saved: bool,
    recovery: Option<Recovery>,
    recovery_error: Option<io::Error>,
    recovery_lost: Option<io::Error>,
}

/// Where a damaged history went, see `History::start_new`.
pub(crate) type Moved = Arc<Mutex<Option<io::Result<Option<PathBuf>>>>>;

/// When each video was last played in this session.
type Activity = HashMap<String, Instant>;
type Item = (String, PlaybackPosition);
type Sample = (String, PlaybackPosition, Instant);

#[derive(Clone, Debug, Default)]
struct Records {
    items: Vec<Item>,
    activity: Activity,
}

/// One position on its way to the disk. Memory shows it at once. The writer
/// adds it to what the file holds when its turn comes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Save {
    key: String,
    saved: PlaybackPosition,
    activity: Option<Instant>,
}

/// A video that was played to its end, whose watched mark is not on disk. The
/// position that showed it can be gone by now. Recovery hands these to the next
/// session, which decides again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Completion {
    /// The folder of the series, whose settings say what counts as the end.
    pub series: String,
    pub key: String,
    /// The position that this viewing replaced.
    pub previous: Option<PlaybackPosition>,
    pub saved: PlaybackPosition,
    /// When and where actual playback began.
    pub viewing: Option<(SystemTime, u64)>,
}

/// The copies actually made under the history lock, with the write that must
/// succeed before they may be undone. No proposals means no write.
#[derive(Clone, Debug, Default)]
pub(crate) struct CopyWrite {
    copies: Vec<Copied>,
    pub receipt: Option<Receipt>,
}

/// One copied record. In a full history the copy takes the place of its
/// original, so Undo needs all of that entry.
#[derive(Clone, Debug)]
pub(crate) struct Copied {
    from: String,
    pub to: String,
    pub saved: PlaybackPosition,
    original: Entry,
}

impl CopyWrite {
    /// `write` is one that readers have seen.
    pub fn of(write: Receipt) -> Self {
        Self {
            copies: write.copies(),
            receipt: Some(write),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.copies.is_empty()
    }

    pub fn copies(&self) -> &[Copied] {
        &self.copies
    }

    pub fn destinations(&self) -> impl Iterator<Item = &String> {
        self.copies.iter().map(|copy| &copy.to)
    }

    /// None if there is nothing to take out.
    pub fn start_undo(&self, history: &mut History) -> io::Result<Option<Receipt>> {
        if self.is_empty() || !self.receipt.as_ref().is_some_and(Receipt::succeeded) {
            return Ok(None);
        }
        history.start_removal(&self.copies).map(Some)
    }
}

impl Records {
    fn get(&self, key: &str) -> Option<&PlaybackPosition> {
        self.items.iter().find(|(k, _)| k == key).map(|(_, p)| p)
    }
}

impl Save {
    /// Only playback in this session can be ordered against other checkpoints.
    fn into_sample(self) -> Option<Sample> {
        Some((self.key, self.saved, self.activity?))
    }

    /// The same ordering applies in memory and under the file lock. A window
    /// closed late belongs before any episode played more recently.
    fn place<T>(&self, items: &mut Vec<(String, T)>, activity: &mut Activity, value: T) {
        replace_at(items, self.key.clone(), value, |others| {
            let Some(at) = self.activity else { return 0 };
            others
                .iter()
                .position(|(key, _)| activity.get(key).is_some_and(|time| *time > at))
                .unwrap_or(others.len())
        });
        if let Some(at) = self.activity {
            activity.insert(self.key.clone(), at);
        }
    }

    fn project(&self, items: &mut Vec<Item>, activity: &mut Activity) {
        self.place(items, activity, self.saved.clone());
        let before = items.len();
        trim(items, |_, _| {});
        if items.len() < before {
            forget_missing(activity, items);
        }
    }

    /// Returns the position it replaced and the records that had to go.
    fn insert_into(
        &self,
        history: &mut OrderedHistory,
        activity: &mut Activity,
    ) -> (Option<u64>, Vec<Item>) {
        let replaced = history.get(&self.key).map(|record| record.position_ns);
        self.place(&mut history.0, activity, Entry::new(self.saved.clone()));
        let evicted = history.trim();
        // Other processes may also have removed records since the last save.
        forget_missing(activity, &history.0);
        (replaced, evicted)
    }
}

impl History {
    /// Media identities are hex digests. A prefixed key can share the ordered
    /// history file without ever matching a series episode identity.
    pub fn browsing_key(key: &str) -> String {
        format!("{BROWSING_PREFIX}{key}")
    }

    fn with_items(items: Vec<Item>, load_status: LoadStatus) -> Self {
        let mut history = Self {
            items,
            load_status,
            ..Self::default()
        };
        history.reindex();
        history
    }

    fn reindex(&mut self) {
        let mut index = std::mem::take(&mut self.index);
        index.clear();
        index.reserve(self.items.len());
        for (position, (key, _)) in self.iter().enumerate() {
            index.entry(key.to_owned()).or_insert(position);
        }
        self.index = index;
    }

    pub fn start_session() -> Self {
        let recovery = app_data_dir().and_then(|dir| Recovery::open(&dir));
        let mut history = Self::load();
        match recovery {
            Ok((recovery, lost)) => {
                history.recovery = Some(recovery);
                history.recovery_lost = lost;
            }
            Err(error) => history.recovery_error = Some(error),
        }
        history
    }

    /// What the last session left, and what `owe` has been told since.
    pub fn owed(&self) -> &[Completion] {
        let recovery = self.recovery.as_ref();
        recovery.map_or(&[], |recovery| recovery.owed())
    }

    /// Keeps these for the next session until it is told otherwise.
    pub fn owe(&mut self, completions: &[Completion]) {
        let Some(recovery) = &mut self.recovery else {
            return;
        };
        recovery.owe(completions);
        if self.saving.confirmed().is_none()
            && let Err(error) = recovery.flush(&self.items, &self.saved_activity)
        {
            self.recovery_error = Some(error);
        }
    }

    pub fn take_recovery_error(&mut self) -> Option<io::Error> {
        self.recovery_error.take()
    }

    /// The last session was interrupted, but its checkpoint is damaged.
    pub fn take_recovery_lost(&mut self) -> Option<io::Error> {
        self.recovery_lost.take()
    }

    /// A save that failed after `save_progress` returned. There can be more, so
    /// ask again until there is none.
    pub fn take_save_error(&mut self) -> Option<io::Error> {
        self.save_errors.pop_front()
    }

    /// True once after a save that reached the disk.
    pub fn take_saved(&mut self) -> bool {
        std::mem::take(&mut self.saved)
    }

    pub fn checkpoint_batch(&mut self, samples: impl IntoIterator<Item = Sample>) {
        let Some(recovery) = &mut self.recovery else {
            return;
        };
        let confirmed = self.saving.confirmed();
        for sample in samples {
            let key = &sample.0;
            let (activity, previous) = match confirmed {
                Some(records) => (&records.activity, records.get(key)),
                None => {
                    let previous = self.index.get(key).map(|&i| &self.items[i].1);
                    (&self.saved_activity, previous)
                }
            };
            recovery.record(sample, activity, previous);
        }
        if confirmed.is_none()
            && let Err(error) = recovery.flush(&self.items, &self.saved_activity)
        {
            self.recovery_error = Some(error);
        }
    }

    /// Collects finished writes and starts whatever waited for them. Waits for
    /// all of it, but no longer than `until`. Returns false if some is left.
    pub fn settle(&mut self, until: Option<Instant>) -> bool {
        let mut fresh = None;
        let records = self.saving.collect(until, |result| match result {
            // The caller of `start_new` reports how that went.
            Ok(Effect {
                change: Change::Fresh(contents),
                ..
            }) => fresh = contents,
            Ok(effect) => {
                self.saved = true;
                if let Some(recovery) = &mut self.recovery {
                    recovery.saved(&effect);
                }
            }
            Err(error) => self.save_errors.push_back(error),
        });
        let changed = records.is_some();
        if let Some(records) = records {
            self.show(records);
        }
        if let Some(fresh) = fresh {
            self.take_fresh(fresh);
        }
        if self.is_saving() {
            return false;
        }
        let Some(recovery) = &mut self.recovery else {
            return true;
        };
        if changed && let Err(error) = recovery.flush(&self.items, &self.saved_activity) {
            self.recovery_error = Some(error);
        }
        if let Err(error) = recovery.settle(&self.items, &self.saved_activity, until) {
            self.recovery_error = Some(error);
        }
        recovery.is_idle()
    }

    pub fn is_saving(&self) -> bool {
        self.saving.len() != 0
    }

    /// The write admitted by the most recent successful submission.
    pub fn save_written(&self) -> Option<Receipt> {
        self.saving.latest_write()
    }

    /// The saves on their way to the disk, oldest first.
    pub fn outstanding(&self) -> Vec<Receipt> {
        self.saving.receipts().cloned().collect()
    }

    /// Whether the result of this write has not been collected yet.
    pub fn awaits(&self, write: &Receipt) -> bool {
        self.saving.receipts().any(|other| other.same(write))
    }

    /// The write of the latest position under this key, if it is on its way.
    pub fn latest_save(&self, key: &str) -> Option<Receipt> {
        self.saving.latest_save(key)
    }

    /// Whether the position under one of these keys can still turn out to be a
    /// different one.
    pub fn saves_any(&self, keys: &[String]) -> bool {
        self.saving.saves_any(&keys.iter().collect::<Vec<_>>())
    }

    fn show(&mut self, records: Records) {
        self.items = records.items;
        self.saved_activity = records.activity;
        self.reindex();
    }

    /// The process exits although the disk has not answered.
    pub fn abandon_writes(&mut self) {
        self.saving.abandon();
        if let Some(recovery) = &mut self.recovery {
            recovery.abandon_write();
        }
    }

    pub fn load() -> Self {
        match app_data_dir() {
            Ok(dir) => Self::load_path(&dir.join("playback_history.json")),
            Err(error) => Self::with_items(
                Vec::new(),
                LoadStatus::Unreadable(error.kind(), error.to_string()),
            ),
        }
    }
    fn load_path(path: &Path) -> Self {
        // Deserialize in map visitation order so the newest saved episode remains
        // the last entry, matching the Python history behavior.
        match read_json_object_if_present::<OrderedHistory>(path) {
            Ok(Some(history)) => Self::with_items(history.into_records(), LoadStatus::Ok),
            Ok(None) => Self::default(),
            Err(error) => Self::with_items(
                Vec::new(),
                LoadStatus::Unreadable(error.kind(), error.to_string()),
            ),
        }
    }
    pub fn load_status(&self) -> &LoadStatus {
        &self.load_status
    }
    /// Starts a fresh history after the user asks for one. An unreadable file is
    /// moved aside to `playback_history.json.corrupt-<unix-ts>` and an empty
    /// history takes its place. Memory then matches the file, together with the
    /// saves that come later. `moved` gets the moved-aside path, or None when
    /// the file was missing or readable, so nothing was moved.
    pub fn start_new(&mut self, moved: &Moved) -> io::Result<Receipt> {
        let folder = app_data_dir()?;
        let path = folder.join("playback_history.json");
        let (target, stamp) = (path.clone(), unix_seconds());
        let (moved, wants_recovery) = (Arc::clone(moved), self.recovery.is_none());
        let tell = move |result| {
            *moved.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
        };
        let plan = move |proceed: &dyn Fn() -> bool| {
            // The rest follows whether or not this has worked.
            match start_new_at(&target, stamp, |_| proceed()) {
                Ok(None) if !proceed() => return Err(io::ErrorKind::TimedOut.into()),
                result => tell(result),
            }
            let recovery = wants_recovery.then(|| Recovery::open(&folder));
            let Self {
                items, load_status, ..
            } = Self::load_path(&target);
            let fresh = Fresh {
                load_status,
                recovery,
            };
            Ok((items, fresh))
        };
        let (items, activity) = (&self.items, &self.saved_activity);
        let write = Write::Fresh(Box::new(plan));
        self.saving.submit(&path, items, activity, write)
    }

    fn take_fresh(&mut self, fresh: Fresh) {
        self.load_status = fresh.load_status;
        match fresh.recovery {
            Some(Ok((recovery, lost))) if self.recovery.is_none() => {
                self.recovery = Some(recovery);
                self.recovery_lost = lost;
            }
            Some(Err(error)) => self.recovery_error = Some(error),
            _ => {}
        }
    }

    pub fn get(&self, key: &str) -> Option<&PlaybackPosition> {
        self.index.get(key).map(|&position| &self.items[position].1)
    }
    /// Whether this video would have a place after a crash.
    pub fn has_place(&self, key: &str) -> bool {
        let recovery = self.recovery.as_ref();
        self.get(key).is_some() || recovery.is_some_and(|recovery| recovery.has(key))
    }
    /// Counts up with the time when a video was last played.
    pub fn rank(&self, key: &str) -> Option<usize> {
        self.index.get(key).copied()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&str, &PlaybackPosition)> {
        self.items.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Apply the same decision to the watched mark and the resume position.
    /// Merely restoring a paused episode cannot refresh an existing record.
    fn can_save_progress(&self, key: &str, activity: Option<Instant>) -> bool {
        match activity {
            Some(at) => self.saved_activity.get(key).is_none_or(|last| at >= *last),
            None => !self.index.contains_key(key),
        }
    }

    /// Memory has the new record at once. Everything else is left to a thread:
    /// it locks the file, adds the record to what the file holds by then and
    /// writes. Saves reach the disk in the order in which they were started. See
    /// `take_save_error` for one that fails.
    ///
    /// Returns None if there was nothing to save. Otherwise `before` first sees
    /// the record that is about to be replaced. What it saves is on disk before
    /// the record is gone.
    pub fn save_progress(
        &mut self,
        key: String,
        saved: PlaybackPosition,
        activity: Option<Instant>,
        before: impl FnOnce(Option<&PlaybackPosition>),
    ) -> io::Result<Option<Receipt>> {
        let path = app_data_dir()?.join("playback_history.json");
        if self.save_progress_after(&path, key, saved, activity, before)? {
            Ok(self.save_written())
        } else {
            Ok(None)
        }
    }

    fn save_progress_after(
        &mut self,
        path: &Path,
        key: String,
        saved: PlaybackPosition,
        activity: Option<Instant>,
        before: impl FnOnce(Option<&PlaybackPosition>),
    ) -> io::Result<bool> {
        let save = Save {
            key,
            saved,
            activity,
        };
        // The end of a video, the next one and closing can each save this.
        if self.saving.repeated(&save) || !self.can_save_progress(&save.key, activity) {
            return Ok(false);
        }
        let previous = self.get(&save.key);
        before(previous);
        let write = Write::Playback {
            save: Arc::new(save.clone()),
            predicted: previous.map(|record| record.position_ns),
        };
        let started = self
            .saving
            .submit(path, &self.items, &self.saved_activity, write)
            .map(|_| true);
        if started.is_ok() {
            save.project(&mut self.items, &mut self.saved_activity);
            self.reindex();
        }
        // A save is a checkpoint until it succeeds. Record it in playback
        // order so that a late failure cannot replace a more recent pause.
        self.checkpoint_batch(save.into_sample());
        started
    }

    /// Unlike a save this depends on what the file holds by its turn. Memory
    /// follows as soon as that is certain, see `Receipt::shown`. `keys` names
    /// the records that it is about.
    fn start_merge(&mut self, keys: &[&String], plan: Plan) -> io::Result<Receipt> {
        if self.saving.saves_any(keys) {
            // Whoever proposed this can have seen a place that is not saved yet.
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "an earlier save is not finished",
            ));
        }
        let path = app_data_dir()?.join("playback_history.json");
        let (items, activity) = (&self.items, &self.saved_activity);
        self.saving
            .submit(&path, items, activity, Write::Merge(plan))
    }

    /// Saves records under a second key as well, given as pairs of an old and a
    /// new key. A record of the new key stays unless it gives way. Finish
    /// earlier saves of these first. Returns None if there are no pairs.
    ///
    /// A copy is as old as its original. In a full history it takes the place of
    /// the original, because it must not push out the progress of other videos.
    pub fn start_copy(&mut self, keys: &[(String, String)]) -> io::Result<Option<Receipt>> {
        if keys.is_empty() {
            return Ok(None);
        }
        let concerned: Vec<_> = keys.iter().flat_map(|(from, to)| [from, to]).collect();
        let pairs = keys.to_vec();
        let plan = move |history: &mut OrderedHistory| {
            let (mut replaced, mut copies) = (Vec::new(), Vec::new());
            for (from, to) in &pairs {
                let Some((index, saved)) = history.find(from) else {
                    continue;
                };
                // Another process may have played it since.
                let here = history.get(to);
                if here.is_some_and(|here| !here.gives_way_to(saved.position_ns)) {
                    continue;
                }
                let saved = saved.clone();
                let copy = (to.clone(), Entry::new(saved.clone()));
                let items = &mut history.0;
                copies.push(Copied {
                    from: from.clone(),
                    to: to.clone(),
                    saved,
                    original: items[index].1.clone(),
                });
                // It gives way, or it cannot be read and the user sees a gap.
                if let Some(here) = items.iter_mut().find(|(key, _)| key == to) {
                    *here = copy;
                    continue;
                }
                let browsing = |key: &str| key.starts_with(BROWSING_PREFIX);
                let ordinary = items.iter().filter(|(key, _)| !browsing(key)).count();
                if ordinary < MAX_HISTORY_ITEMS {
                    items.insert(index + 1, copy);
                } else {
                    let (key, entry) = std::mem::replace(&mut items[index], copy);
                    replaced.extend(entry.saved.map(|saved| (key, saved)));
                }
            }
            let positions = copies
                .iter()
                .map(|copy| (copy.to.clone(), copy.saved.clone()))
                .collect();
            let start = Instant::now();
            (replaced, (Change::Copy { start, positions }, copies))
        };
        self.start_merge(&concerned, Box::new(plan)).map(Some)
    }

    /// Pass only copies of a successful write. An episode that was played since
    /// keeps its record. An original that had to make room for its copy, or
    /// went after that, takes the place of the copy again.
    fn start_removal(&mut self, copies: &[Copied]) -> io::Result<Receipt> {
        let concerned: Vec<_> = copies.iter().flat_map(|c| [&c.from, &c.to]).collect();
        let copies = copies.to_vec();
        let plan = move |history: &mut OrderedHistory| {
            let (mut removed, mut restored) = (Vec::new(), Vec::new());
            for copy in &copies {
                let Some((index, here)) = history.find(&copy.to) else {
                    continue;
                };
                if *here != copy.saved {
                    continue;
                }
                removed.push((copy.to.clone(), copy.saved.clone()));
                if history.0.iter().any(|(key, _)| *key == copy.from) {
                    history.0.remove(index);
                } else {
                    history.0[index] = (copy.from.clone(), copy.original.clone());
                    restored.push((copy.from.clone(), copy.saved.clone()));
                }
            }
            (removed, (Change::Undo { restored }, Vec::new()))
        };
        self.start_merge(&concerned, Box::new(plan))
    }

    /// The records alone, for another thread or for a look back.
    pub fn snapshot(&self) -> Self {
        Self::with_items(self.items.clone(), LoadStatus::Ok)
    }
}

/// A record that is gone must not keep an older place from being saved.
fn forget_missing<T>(activity: &mut Activity, items: &[(String, T)]) {
    let known: std::collections::HashSet<_> = items.iter().map(|(key, _)| key).collect();
    activity.retain(|key, _| known.contains(key));
}

/// One entry of the file. An edit writes back every entry that it does not
/// replace as it was, whether or not this version can read all of it.
#[derive(Clone, Debug)]
struct Entry {
    /// None if this version cannot read it. Readers then see no position.
    saved: Option<PlaybackPosition>,
    /// Its text in the file. None for a new record.
    raw: Option<Box<RawValue>>,
}

impl Entry {
    fn new(saved: PlaybackPosition) -> Self {
        Self {
            saved: Some(saved),
            raw: None,
        }
    }
}

impl From<Box<RawValue>> for Entry {
    fn from(raw: Box<RawValue>) -> Self {
        Self {
            saved: read_position(&raw),
            raw: Some(raw),
        }
    }
}

impl Serialize for Entry {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.raw {
            Some(raw) => raw.serialize(serializer),
            None => self.saved.serialize(serializer),
        }
    }
}

/// The first versions wrote a bare number.
fn read_position(raw: &RawValue) -> Option<PlaybackPosition> {
    let value: serde_json::Value = serde_json::from_str(raw.get()).ok()?;
    let number = |value: &serde_json::Value| value.as_u64().filter(|n| *n < u64::MAX);
    if value.is_number() {
        return Some(PlaybackPosition {
            position_ns: number(&value)?,
            duration_ns: 0,
            credits_start_ns: None,
            recovered: false,
        });
    }
    let field = |name| value.get(name).and_then(number);
    Some(PlaybackPosition {
        position_ns: field("position")?,
        duration_ns: field("duration").unwrap_or(0),
        credits_start_ns: field("credits_start"),
        recovered: value
            .get("recovered")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    })
}

/// The file in its order, oldest entry first.
#[derive(Default)]
struct OrderedHistory(Vec<(String, Entry)>);

impl From<Vec<(String, PlaybackPosition)>> for OrderedHistory {
    fn from(records: Vec<(String, PlaybackPosition)>) -> Self {
        let entries = records.into_iter();
        Self(
            entries
                .map(|(key, saved)| (key, Entry::new(saved)))
                .collect(),
        )
    }
}

impl<'de> Deserialize<'de> for OrderedHistory {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = OrderedHistory;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a playback history object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut items = Vec::new();
                while let Some((key, raw)) = map.next_entry::<String, Box<RawValue>>()? {
                    items.push((key, raw.into()));
                }
                Ok(OrderedHistory(items))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}
impl Serialize for OrderedHistory {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

fn start_new_at(
    path: &Path,
    stamp: u64,
    proceed: impl FnOnce(&Path) -> bool,
) -> io::Result<Option<PathBuf>> {
    let repair = repair_if(path, stamp, |_| OrderedHistory::default(), proceed)?;
    Ok(repair.map(|repair| repair.kept))
}

struct HistoryEdit {
    items: Vec<Item>,
    evicted: Vec<Item>,
    pending: PendingEdit,
}

/// The new contents of the history, and the lock under which they were made.
struct PendingEdit {
    data: Vec<u8>,
    _lock: fs::File,
}

impl PendingEdit {
    /// Consumes the edit, so the lock is released before anyone hears of it.
    fn write(self, path: &Path) -> io::Result<()> {
        atomic_write(path, &self.data)
    }
}

/// `change` returns the records that it dropped, and what else its caller
/// learned under the lock.
fn edit_history<T>(
    path: &Path,
    change: impl FnOnce(&mut OrderedHistory) -> (Vec<Item>, T),
) -> io::Result<(HistoryEdit, T)> {
    let lock = lock_state_file(path)?;
    let mut history: OrderedHistory = read_json_object_or_missing(path)?;
    let (evicted, found) = change(&mut history);
    let data = serde_json::to_vec(&history).map_err(io::Error::other)?;
    let edit = HistoryEdit {
        items: history.into_records(),
        evicted,
        pending: PendingEdit { data, _lock: lock },
    };
    Ok((edit, found))
}

impl OrderedHistory {
    fn insert(
        &mut self,
        key: String,
        saved: PlaybackPosition,
        insert_at: impl FnOnce(&[(String, Entry)]) -> usize,
    ) {
        replace_at(&mut self.0, key, Entry::new(saved), insert_at);
    }

    /// What readers see under this key, and its place in the file.
    fn find(&self, key: &str) -> Option<(usize, &PlaybackPosition)> {
        let mut entries = self.0.iter().enumerate();
        entries.find_map(|(index, (existing, entry))| {
            (existing == key).then_some((index, entry.saved.as_ref()?))
        })
    }

    fn get(&self, key: &str) -> Option<&PlaybackPosition> {
        self.find(key).map(|(_, saved)| saved)
    }

    fn into_records(self) -> Vec<(String, PlaybackPosition)> {
        let entries = self.0.into_iter();
        entries
            .filter_map(|(key, entry)| Some((key, entry.saved?)))
            .collect()
    }

    fn trim(&mut self) -> Vec<Item> {
        let mut evicted = Vec::new();
        trim(&mut self.0, |key, entry| {
            if let Some(saved) = &entry.saved {
                evicted.push((key.to_owned(), saved.clone()));
            }
        });
        evicted
    }
}

fn replace_at<T>(
    items: &mut Vec<(String, T)>,
    key: String,
    value: T,
    insert_at: impl FnOnce(&[(String, T)]) -> usize,
) {
    items.retain(|(existing, _)| existing != &key);
    items.insert(insert_at(items), (key, value));
}

/// Discard the oldest excess records in each namespace independently.
/// Browsing a large folder must leave series progress intact. Entries
/// that cannot be read count too, or they would stay for good.
fn trim<T>(items: &mut Vec<(String, T)>, mut evicted: impl FnMut(&str, &T)) {
    if items.len() <= MAX_HISTORY_ITEMS {
        return;
    }
    let mut browsing = items
        .iter()
        .filter(|(key, _)| key.starts_with(BROWSING_PREFIX))
        .count();
    let mut ordinary = items.len() - browsing;
    items.retain(|(key, value)| {
        let count = if key.starts_with(BROWSING_PREFIX) {
            &mut browsing
        } else {
            &mut ordinary
        };
        if *count > MAX_HISTORY_ITEMS {
            evicted(key, value);
            *count -= 1;
            return false;
        }
        true
    });
}
