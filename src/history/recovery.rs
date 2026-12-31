//! A running window's progress must not affect another window's resume
//! prompt or watched status. Only import checkpoints left by an earlier run.
use super::*;
use crate::state_file::lock_with_timeout;
use std::time::Duration;

#[derive(Debug)]
pub(super) struct Recovery {
    path: PathBuf,
    // Before the session lock, which has to outlive the last rename.
    write: Option<PendingWrite>,
    // Another bus can run its own primary. Never import live checkpoints.
    _owner: fs::File,
    pending: Vec<(Instant, Record)>,
    owed: Vec<Completion>,
    // The file does not hold `pending` and `owed` yet. A failed write must be retried even
    // if the user remains paused.
    dirty: bool,
    // A save can retire its own checkpoint before any file needs removing.
    may_exist: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    key: String,
    saved: PlaybackPosition,
    // Compare against disk under the history lock before replacing a record.
    previous: Option<PlaybackPosition>,
    // Preserve ordering against newer windows that already closed.
    before: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Snapshot<T> {
    records: T,
    // Keep subsequently appended disk entries newer than this snapshot.
    #[serde(default)]
    tail: Option<(String, PlaybackPosition)>,
    // A snapshot without completion records restores positions only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    completions: Vec<Completion>,
}

impl Recovery {
    /// Also returns an error if the file of the last session is damaged. It has
    /// then been moved aside, since it would disable every later session too.
    pub(super) fn open(dir: &Path) -> io::Result<(Self, Option<io::Error>)> {
        let path = dir.join("playback_recovery.json");
        // From here on no running process uses the file.
        let owner = lock_with_timeout(&path, Duration::ZERO)?;
        let (mut lost, mut owed) = (None, Vec::new());
        let snapshot = match read_json_object_if_present::<Snapshot<Vec<Record>>>(&path) {
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                let moved = move_aside(&path, unix_seconds())?;
                let message = format!("{error}. The file is now {}", moved.display());
                lost = Some(io::Error::new(error.kind(), message));
                None
            }
            result => result?,
        };
        if let Some(snapshot) = snapshot {
            let history = dir.join("playback_history.json");
            let _lock = lock_state_file(&history)?;
            let mut ordered: OrderedHistory =
                crate::state_file::read_json_object_or_missing(&history)?;
            // Check every baseline against the same disk snapshot. Applying
            // one checkpoint must not invalidate another in a full history.
            let mut records = snapshot.records;
            records.retain(|record| ordered.get(&record.key) == record.previous.as_ref());
            if !records.is_empty() {
                let boundary = snapshot
                    .tail
                    .as_ref()
                    .and_then(|(key, saved)| {
                        let same = |entry: &Entry| entry.saved.as_ref() == Some(saved);
                        let mut entries = ordered.0.iter();
                        entries.rposition(|(existing, entry)| existing == key && same(entry))
                    })
                    .map_or(0, |index| index + 1);
                // If the tail was removed or changed, conservatively place
                // recovered entries before the surviving disk entries. One that
                // cannot be read is never the tail, so it says nothing here.
                let external = ordered.0[boundary..]
                    .iter()
                    .filter(|(_, entry)| entry.saved.is_some())
                    .find(|(key, _)| !records.iter().any(|record| record.key == *key))
                    .map(|(key, _)| key.clone());
                for record in records {
                    let mut saved = record.saved;
                    saved.recovered = true;
                    ordered.insert(record.key, saved, |items| {
                        items
                            .iter()
                            .position(|(key, _)| {
                                Some(key) == record.before.as_ref()
                                    || Some(key) == external.as_ref()
                            })
                            .unwrap_or(items.len())
                    });
                }
                ordered.trim();
                let data = serde_json::to_vec(&ordered).map_err(io::Error::other)?;
                atomic_write(&history, &data)?;
            }
            owed = snapshot.completions;
            if owed.is_empty() {
                fs::remove_file(&path)?;
            } else {
                // They have to survive this session as well, in case it cannot
                // save them either.
                let snapshot = Snapshot::<Vec<Record>> {
                    records: Vec::new(),
                    tail: None,
                    completions: owed.clone(),
                };
                let data = serde_json::to_vec(&snapshot).map_err(io::Error::other)?;
                atomic_write(&path, &data)?;
            }
        }
        let recovery = Self {
            path,
            write: None,
            _owner: owner,
            pending: Vec::new(),
            may_exist: !owed.is_empty(),
            owed,
            dirty: false,
        };
        Ok((recovery, lost))
    }

    /// Keep the latest sample for each video against the last confirmed
    /// history. The windows already see saves that may still fail.
    pub(super) fn record(
        &mut self,
        (key, saved, at): Sample,
        activity: &Activity,
        previous: Option<&PlaybackPosition>,
    ) {
        if activity.get(&key).is_some_and(|last| *last >= at) {
            return;
        }
        if let Some((last, record)) = self.pending.iter_mut().find(|(_, r)| r.key == key) {
            if *last > at || (*last == at && record.saved == saved) {
                return;
            }
            *last = at;
            record.saved = saved;
        } else {
            self.pending.push((
                at,
                Record {
                    key,
                    saved,
                    previous: previous.cloned(),
                    before: None,
                },
            ));
        }
        self.dirty = true;
    }

    pub(super) fn owed(&self) -> &[Completion] {
        &self.owed
    }

    pub(super) fn owe(&mut self, completions: &[Completion]) {
        self.dirty |= self.owed != completions;
        self.owed = completions.to_vec();
    }

    pub(super) fn has(&self, key: &str) -> bool {
        self.pending.iter().any(|(_, record)| record.key == key)
    }

    /// Only this write can advance the baseline of a checkpoint it leaves
    /// behind. A later merge may already include another process's edit.
    pub(super) fn saved(&mut self, effect: &Effect) {
        if self.pending.is_empty() || effect.change.is_empty_copy() {
            return;
        }
        self.pending.retain_mut(|(at, record)| {
            match &effect.change {
                Change::Playback { save, retained } if save.key == record.key => {
                    if Some(*at) <= save.activity {
                        return false;
                    }
                    record.previous = retained.then(|| save.saved.clone());
                }
                Change::Copy { start, positions }
                    if let Some((_, copied)) = positions.iter().find(|(k, _)| *k == record.key) =>
                {
                    if *at <= *start && record.saved.position_ns < NEW_VIEWING_NS {
                        return false;
                    }
                    record.previous = Some(copied.clone());
                }
                // The copy took the original away, and its checkpoint since
                // then expects none. It is a newer viewing at any length.
                Change::Undo { restored }
                    if record.previous.is_none()
                        && let Some((_, original)) =
                            restored.iter().find(|(k, _)| *k == record.key) =>
                {
                    record.previous = Some(original.clone());
                }
                _ => {
                    // Only a local eviction of this exact baseline counts.
                    if effect.evicted.iter().any(|(key, value)| {
                        key == &record.key && Some(value) == record.previous.as_ref()
                    }) {
                        record.previous = None;
                    }
                }
            }
            true
        });
        self.dirty = true;
    }

    pub(super) fn is_idle(&self) -> bool {
        self.write.is_none()
    }

    pub(super) fn abandon_write(&mut self) {
        if let Some(write) = &mut self.write {
            write.abandon();
        }
    }

    /// Collects a finished write and starts the next one if there is more.
    pub(super) fn settle(
        &mut self,
        items: &[Item],
        activity: &Activity,
        until: Option<Instant>,
    ) -> io::Result<()> {
        while let Some(result) = self.write.as_mut().and_then(|write| write.result(until)) {
            self.write = None;
            if let Err(error) = result {
                // Even a removal may have failed. The next checkpoint retries.
                self.may_exist = true;
                self.dirty = true;
                return Err(error);
            }
            self.flush(items, activity)?;
        }
        Ok(())
    }

    /// Makes the file match `pending` and `owed`.
    pub(super) fn flush(&mut self, items: &[Item], activity: &Activity) -> io::Result<()> {
        // Keep at most one disk operation in flight, so an older snapshot can
        // never replace a newer one or reappear after cleanup. The latest
        // samples stay dirty until `settle` has collected the current write.
        if self.write.is_some() || !self.dirty {
            return Ok(());
        }
        let empty = self.pending.is_empty() && self.owed.is_empty();
        if empty && !self.may_exist {
            self.dirty = false;
            return Ok(());
        }
        let path = self.path.clone();
        if empty {
            let remove = move || match fs::remove_file(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            };
            self.write = Some(PendingWrite::start(&self.path, remove)?);
            self.may_exist = false;
            self.dirty = false;
            return Ok(());
        }
        self.pending.sort_by_key(|(at, _)| *at);
        let records: Vec<_> = self
            .pending
            .iter_mut()
            .map(|(at, record)| {
                record.before = items
                    .iter()
                    .find(|(key, _)| activity.get(key).is_some_and(|t| t > at))
                    .map(|(key, _)| key.to_owned());
                record
            })
            .collect();
        let tail = items.last().cloned();
        let snapshot = Snapshot {
            records,
            tail,
            completions: self.owed.clone(),
        };
        let data = serde_json::to_vec(&snapshot).map_err(io::Error::other)?;
        let write = PendingWrite::start(&self.path, move || atomic_write(&path, &data))?;
        self.write = Some(write);
        self.may_exist = true;
        self.dirty = false;
        Ok(())
    }
}
