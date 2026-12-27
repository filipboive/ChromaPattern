//! On-disk mechanics shared by playback history and preference files.
//! Callers choose their schema, lock policy and recovery behavior.
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::{self, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// How long to wait for a lock or disk that may never answer. It must neither
/// freeze a window for good nor strand a process without one.
pub(crate) const STALL_LIMIT: Duration = Duration::from_secs(5);

/// How long to wait for the lock of a file that another process is editing.
pub(crate) const LOCK_LIMIT: Duration = Duration::from_secs(2);

pub(crate) fn stall_deadline() -> Option<Instant> {
    Some(Instant::now() + STALL_LIMIT)
}

/// Nothing is left to freeze once the last window has closed, and a sleeping
/// hard disk can need longer than that to answer.
pub(crate) fn exit_deadline() -> Option<Instant> {
    Some(Instant::now() + Duration::from_secs(30))
}

/// A durable write on another thread. While something else writes hard to the
/// same disk, one fsync can take hundreds of milliseconds, and the picture must
/// not wait for it.
///
/// Writes to one folder run one at a time, in the order in which they were
/// started. After a crash the disk therefore never holds a later one without
/// those before it, except for writes that failed.
#[derive(Debug)]
pub(crate) struct PendingWrite {
    result: mpsc::Receiver<io::Result<()>>,
    written: Written,
    abandoned: bool,
}

/// A successful write no longer needs a wait when its owner goes away.
#[derive(Clone, Debug, Default)]
pub(crate) struct Written(Arc<AtomicBool>);

impl Written {
    pub(crate) fn succeeded(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// The jobs waiting for the one that is running, by folder. A folder without a
/// running job has no entry.
static QUEUES: Mutex<BTreeMap<PathBuf, VecDeque<Job>>> = Mutex::new(BTreeMap::new());

fn queues() -> MutexGuard<'static, BTreeMap<PathBuf, VecDeque<Job>>> {
    QUEUES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn enqueue(folder: &Path, job: Job) -> io::Result<()> {
    let mut queues = queues();
    if let Some(waiting) = queues.get_mut(folder) {
        waiting.push_back(job);
        return Ok(());
    }
    std::thread::Builder::new()
        .name("state-writer".into())
        .spawn({
            let folder = folder.to_owned();
            move || run_queue(&folder, job)
        })?;
    queues.insert(folder.to_owned(), VecDeque::new());
    Ok(())
}

fn run_queue(folder: &Path, mut job: Job) {
    loop {
        job();
        let mut queues = queues();
        let Some(next) = queues.get_mut(folder).and_then(VecDeque::pop_front) else {
            queues.remove(folder);
            return;
        };
        job = next;
    }
}

static WRITE_FINISHED: OnceLock<fn()> = OnceLock::new();

/// Counts the results, so that a thread can wait for the next one of any kind.
static EVENTS: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());

/// There is something new to collect.
pub(crate) fn announce() {
    *EVENTS.0.lock().unwrap_or_else(PoisonError::into_inner) += 1;
    EVENTS.1.notify_all();
    if let Some(finished) = WRITE_FINISHED.get() {
        finished();
    }
}

/// Ask for it before looking for results. None can then slip through before
/// `wait_for_event`.
pub(crate) fn event_count() -> u64 {
    *EVENTS.0.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits until there have been more results than `seen`, or until the limit.
pub(crate) fn wait_for_event(seen: u64, until: Option<Instant>) {
    let mut count = EVENTS.0.lock().unwrap_or_else(PoisonError::into_inner);
    while *count == seen {
        let left = until.map(|until| until.saturating_duration_since(Instant::now()));
        count = match left {
            Some(Duration::ZERO) => return,
            Some(left) => {
                let waited = EVENTS.1.wait_timeout(count, left);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
            None => EVENTS.1.wait(count).unwrap_or_else(PoisonError::into_inner),
        };
    }
}

/// `finished` runs on the writing thread whenever a result can be collected.
pub(crate) fn on_write_finished(finished: fn()) {
    let _ = WRITE_FINISHED.set(finished);
}

/// Deliver one result, including a panic, before notifying GTK or running the
/// next job in the folder. The owner chooses how much to keep of the result.
pub(crate) fn queue_write<T>(
    path: &Path,
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
    deliver: impl FnOnce(io::Result<T>) + Send + 'static,
) -> io::Result<()> {
    let folder = path
        .parent()
        .ok_or_else(|| io::Error::other("state path has no parent"))?;
    let job = move || {
        let result = catch_unwind(AssertUnwindSafe(work))
            .unwrap_or_else(|_| Err(io::Error::other("the state writer stopped")));
        deliver(result);
        announce();
    };
    enqueue(folder, Box::new(job))
}

impl PendingWrite {
    /// `work` replaces the file at `path`.
    pub(crate) fn start(
        path: &Path,
        work: impl FnOnce() -> io::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        let (sender, result) = mpsc::channel();
        let written = Written::default();
        let status = written.clone();
        queue_write(path, work, move |result| {
            status.0.store(result.is_ok(), Ordering::Release);
            let _ = sender.send(result);
        })?;
        Ok(Self {
            result,
            written,
            abandoned: false,
        })
    }

    pub(crate) fn written(&self) -> &Written {
        &self.written
    }

    /// None if the write is still running at `until`. No limit waits for it.
    pub(crate) fn result(&mut self, until: Option<Instant>) -> Option<io::Result<()>> {
        let result = match until {
            Some(until) => self
                .result
                .recv_timeout(until.saturating_duration_since(Instant::now())),
            None => self
                .result
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match result {
            Ok(result) => Some(result),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Some(Err(io::Error::other("the state writer stopped")))
            }
        }
    }

    /// Give up on it, so that exiting does not wait any longer.
    pub(crate) fn abandon(&mut self) {
        self.abandoned = true;
    }
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        // Nothing may still be writing once its owner is gone.
        if !self.abandoned && !self.written().succeeded() {
            let _ = self.result.recv();
        }
    }
}

/// Read the latest file, apply one edit and return the value actually saved.
/// Callers that serialize updates must hold the lock across this entire call.
/// A failed read or edit must leave the original file untouched.
pub(crate) fn update_json_object<T>(
    path: &Path,
    edit: impl FnOnce(&mut T) -> io::Result<()>,
) -> io::Result<T>
where
    T: serde::de::DeserializeOwned + Default + serde::Serialize,
{
    let mut value = read_json_object_or_missing(path)?;
    edit(&mut value)?;
    atomic_write(path, &serde_json::to_vec(&value).map_err(io::Error::other)?)?;
    Ok(value)
}

/// The state directory, following the XDG base directory rules: an empty or
/// relative `XDG_DATA_HOME` is treated as unset. `HOME` is used only when it is
/// absolute. glib::home_dir() returns a set `HOME` verbatim and reaches the
/// passwd entry only when `HOME` is unset, so an empty or relative `HOME` fails
/// with InvalidInput. Saved state must never land relative to the current
/// directory.
pub(crate) fn app_data_dir() -> io::Result<PathBuf> {
    app_data_dir_from(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        || Some(glib::home_dir()),
    )
}

fn app_data_dir_from(
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
    fallback_home: impl FnOnce() -> Option<PathBuf>,
) -> io::Result<PathBuf> {
    let absolute = |value: Option<&OsStr>| value.map(PathBuf::from).filter(|p| p.is_absolute());
    let data_home = absolute(xdg_data_home)
        .or_else(|| absolute(home).map(|home| home.join(".local/share")))
        .or_else(|| {
            fallback_home()
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".local/share"))
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "no absolute data directory: XDG_DATA_HOME and HOME are unset or relative",
            )
        })?;
    Ok(data_home.join("showtime-rust"))
}

/// Atomically replaces the file at `path`. A save through a symlink writes into
/// the link's target, which must already exist, and the link is left as it is.
/// That is the intended behaviour for state files kept behind a link: any
/// existing JSON object or empty target is updated in place. A dangling link
/// fails with NotFound and is left in place.
///
/// The link is resolved once, so a link swapped during the write can still
/// change the target. Writing the data directory already requires the same
/// user, so this does not cross a trust boundary. The rename gives the target
/// the temporary file's 0600 mode, as it does for any plain state file.
pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    atomic_write_if(path, data, || true)
}

/// Asks `proceed` once the new contents are on disk and only have to take the
/// place of the old ones.
fn atomic_write_if(path: &Path, data: &[u8], proceed: impl FnOnce() -> bool) -> io::Result<()> {
    // Renaming over a symlink would replace the link itself and leave its
    // target stale. Write the target instead, next to where it lives.
    let path = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => fs::canonicalize(path)?,
        _ => path.to_path_buf(),
    };
    let path = path.as_path();
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("state path has no parent"))?;
    fs::create_dir_all(parent)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temporary = parent.join(format!(".tmp-{}-{stamp}", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let result = (|| {
        file.write_all(data)?;
        file.sync_all()?;
        if !proceed() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    } else {
        sync_folder(parent);
    }
    result
}

/// After a power cut a folder can still list the file from before the rename
/// unless it is synced as well. The new contents are in place by now, so a file
/// system that cannot do this is not a failed save.
fn sync_folder(folder: &Path) {
    let result = fs::File::open(folder).and_then(|folder| folder.sync_all());
    drop(result);
}

/// A damaged preference file may still contain useful independent entries.
/// This fallback is for playback only. Edits always require a strict read.
pub(crate) fn playback_preferences<T: Default + serde::de::DeserializeOwned>(
    path: io::Result<PathBuf>,
    salvage: impl FnOnce(serde_json::Value) -> T,
) -> (T, Option<io::Error>) {
    let path = match path {
        Ok(path) => path,
        Err(error) => return (salvage(serde_json::Value::Null), Some(error)),
    };
    match read_json_object_or_missing(&path) {
        Ok(settings) => (settings, None),
        Err(error) => {
            let raw = if error.kind() == io::ErrorKind::InvalidData {
                read_json_object_or_missing(&path).unwrap_or_default()
            } else {
                serde_json::Value::Null
            };
            (salvage(raw), Some(error))
        }
    }
}

pub(crate) fn valid_entries<T: serde::de::DeserializeOwned>(
    raw: &serde_json::Value,
) -> std::collections::HashMap<String, T> {
    raw.as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.clone(), T::deserialize(value).ok()?)))
        .collect()
}

pub(crate) fn read_json_object_or_missing<T>(path: &Path) -> io::Result<T>
where
    T: serde::de::DeserializeOwned + Default,
{
    Ok(read_json_object_if_present(path)?.unwrap_or_default())
}

/// Reads a JSON object state file. A missing file, or one that is empty or
/// whitespace-only, returns None: there is nothing to preserve. A leading UTF-8
/// BOM is ignored. Anything else that is not a JSON object is an InvalidData
/// error, and callers must never write over such a file.
pub(crate) fn read_json_object_if_present<T>(path: &Path) -> io::Result<Option<T>>
where
    T: serde::de::DeserializeOwned,
{
    let raw = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A dangling symlink also produces NotFound. Preserve that path entry.
            return match fs::symlink_metadata(path) {
                Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(None),
                Ok(_) => Err(error),
                Err(metadata_error) => Err(metadata_error),
            };
        }
        Err(error) => return Err(error),
    };
    let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    if text.trim().is_empty() {
        return Ok(None);
    }
    // Serde's derived struct readers also accept positional arrays. State files
    // are JSON objects, so reject other shapes before deserializing.
    if !text.trim_ascii_start().starts_with('{') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a JSON object",
        ));
    }
    serde_json::from_str(text)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// A damaged file that has been replaced.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Repair {
    /// Where the damaged file is now.
    pub kept: PathBuf,
    /// Nothing in it could be read.
    pub nothing_left: bool,
}

/// Replaces a damaged file by what `salvage` can still read and keeps it as
/// `<name>.corrupt-<stamp>`. None if the file is readable or missing once this
/// has the lock, because another window or process was faster. If anything
/// fails, the damaged file is still in its place.
///
/// Edits of a symlink reach its target, so this does too and leaves the link as
/// it is. A target outside the link's folder is refused, so that no file is
/// moved there. A dangling link fails with NotFound and is left in place.
pub(crate) fn repair<T: Default + serde::de::DeserializeOwned + serde::Serialize>(
    path: &Path,
    stamp: u64,
    salvage: impl FnOnce(serde_json::Value) -> T,
) -> io::Result<Option<Repair>> {
    repair_if(path, stamp, salvage, |_| true)
}

/// `proceed` has the last word, when nothing slow is left to do. It gets the
/// new name of the damaged file. After a no this fails with `TimedOut`.
pub(crate) fn repair_if<T: Default + serde::de::DeserializeOwned + serde::Serialize>(
    path: &Path,
    stamp: u64,
    salvage: impl FnOnce(serde_json::Value) -> T,
    proceed: impl FnOnce(&Path) -> bool,
) -> io::Result<Option<Repair>> {
    let _lock = lock_state_file(path)?;
    let target = match (fs::symlink_metadata(path), path.parent()) {
        (Ok(metadata), Some(folder)) if metadata.file_type().is_symlink() => {
            let target = fs::canonicalize(path)?;
            if !target.starts_with(fs::canonicalize(folder)?) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "the link {} points outside the data directory; move it manually",
                        path.display()
                    ),
                ));
            }
            target
        }
        _ => path.to_path_buf(),
    };
    let damaged = |error: &io::Error| error.kind() == io::ErrorKind::InvalidData;
    match read_json_object_if_present::<T>(&target) {
        Err(error) if damaged(&error) => {}
        result => return result.map(|_| None),
    }
    let raw = match read_json_object_or_missing(&target) {
        Err(error) if damaged(&error) => serde_json::Value::Null,
        raw => raw?,
    };
    let to_json = |value: &T| serde_json::to_vec(value).map_err(io::Error::other);
    let data = to_json(&salvage(raw))?;
    let nothing_left = data == to_json(&T::default())?;
    let kept = keep_copy(&target, stamp)?;
    if let Err(error) = atomic_write_if(&target, &data, || proceed(&kept)) {
        let _ = fs::remove_file(kept);
        return Err(error);
    }
    Ok(Some(Repair { kept, nothing_left }))
}

/// Renames a damaged file to `<name>.corrupt-<stamp>`.
pub(crate) fn move_aside(path: &Path, stamp: u64) -> io::Result<PathBuf> {
    let kept = keep_copy(path, stamp)?;
    fs::remove_file(path)?;
    Ok(kept)
}

/// Gives a damaged file the second name `<name>.corrupt-<stamp>`. A hard link
/// fails rather than replacing an existing file, so earlier `.corrupt-*` copies
/// are never overwritten.
fn keep_copy(path: &Path, stamp: u64) -> io::Result<PathBuf> {
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::other("state path has no filename"))?
        .to_string_lossy()
        .into_owned();
    let mut attempt = 0_u32;
    loop {
        let suffix = if attempt == 0 {
            String::new()
        } else {
            format!("-{attempt}")
        };
        let candidate = path.with_file_name(format!("{file_name}.corrupt-{stamp}{suffix}"));
        match fs::hard_link(path, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Takes the exclusive lock that serializes read-modify-write of one state file.
/// The lock file sits beside the path, so every process that opens the same
/// path uses the same lock. The lock is released when the returned file closes.
pub(crate) fn lock_state_file(path: &Path) -> io::Result<fs::File> {
    lock_with_timeout(path, LOCK_LIMIT)
}

pub(crate) fn lock_with_timeout(path: &Path, timeout: Duration) -> io::Result<fs::File> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("state path has no parent"))?;
    fs::create_dir_all(parent)?;
    let filename = path
        .file_name()
        .ok_or_else(|| io::Error::other("state path has no filename"))?
        .to_string_lossy();
    let lock_path = parent.join(format!(".{filename}.lock"));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(lock_path)?;
    let deadline = Instant::now() + timeout;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(fs::TryLockError::Error(error)) => return Err(error),
            Err(fs::TryLockError::WouldBlock) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "state file is busy",
                    ));
                }
                std::thread::sleep(left.min(Duration::from_millis(10)));
            }
        }
    }
}

/// A crash can leave an unfinished atomic write. Only sweep our own naming
/// pattern in the app directory, leaving recent writes by other instances alone.
pub(crate) fn discard_old_temporary_files(dir: &Path) {
    let Ok(files) = fs::read_dir(dir) else { return };
    for file in files.flatten() {
        let name = file.file_name();
        let Some((pid, stamp)) = name
            .to_str()
            .and_then(|name| name.strip_prefix(".tmp-"))
            .and_then(|name| name.split_once('-'))
        else {
            continue;
        };
        if pid.parse::<u32>().is_ok()
            && stamp.parse::<u128>().is_ok()
            && let Ok(info) = file.metadata()
            && info.is_file()
            && let Ok(modified) = info.modified()
            && modified
                .elapsed()
                .is_ok_and(|age| age >= Duration::from_hours(24))
        {
            let _ = fs::remove_file(file.path());
        }
    }
}
