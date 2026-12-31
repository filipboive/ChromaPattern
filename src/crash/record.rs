//! Never run GTK, an allocator or a lock in a signal handler. The primary
//! process owns one private descriptor for its lifetime. No paths or playback
//! data are written to it unless a fatal signal arrives.
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Seek, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        io::IntoRawFd,
    },
    path::Path,
    ptr,
    sync::atomic::{AtomicI32, AtomicPtr, Ordering},
};

// The on-disk signature identifies the report format across app names.
const HEADER: &str = "Showtime crash report v1\n";
const LIMIT: usize = 16384;
static FD: AtomicI32 = AtomicI32::new(-1);
static VERSION: Slot = Slot::new();
static PLAYBACK: Slot = Slot::new();
static FAILURE: Slot = Slot::new();

// Each swap transfers sole ownership, including if a signal interrupts a
// publisher on this same thread. Only ordinary code ever frees a String.
struct Slot(AtomicPtr<String>);
impl Slot {
    const fn new() -> Self {
        Self(AtomicPtr::new(ptr::null_mut()))
    }

    fn publish(&self, value: String) {
        let old = self
            .0
            .swap(Box::into_raw(Box::new(value)), Ordering::AcqRel);
        if !old.is_null() {
            // SAFETY: this swap exclusively removed a pointer from Box::into_raw.
            drop(unsafe { Box::from_raw(old) });
        }
    }

    fn emit(&self, fd: i32) {
        let owned = self.0.swap(ptr::null_mut(), Ordering::Acquire);
        if !owned.is_null() {
            // SAFETY: sole owner until process death. Do not drop here.
            emit(fd, unsafe { (*owned).as_bytes() });
        }
    }
}

fn emit(fd: i32, bytes: &[u8]) {
    // SAFETY: write is async-signal-safe. A partial record is better than
    // retrying on a broken device while handling a fatal signal.
    unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
}

pub(super) fn playback(text: String) {
    PLAYBACK.publish(text);
}

fn signal_name(signal: i32) -> &'static str {
    match signal {
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGFPE => "SIGFPE",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        _ => "Unknown",
    }
}

// Rust can already have a stack overflow handler for these two signals.
// Give it the original fault on return, including its address and context.
static SEGV: AtomicPtr<libc::sigaction> = AtomicPtr::new(ptr::null_mut());
static BUS: AtomicPtr<libc::sigaction> = AtomicPtr::new(ptr::null_mut());

extern "C" fn fatal(signal: i32, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    let fd = FD.swap(-1, Ordering::AcqRel);
    if fd >= 0 {
        emit(fd, HEADER.as_bytes());
        emit(fd, signal_name(signal).as_bytes());
        emit(fd, b"\n");
        VERSION.emit(fd);
        FAILURE.emit(fd);
        PLAYBACK.emit(fd);
    }
    // SA_RESETHAND has restored the default action. For a synchronous
    // memory fault with an earlier handler, retry the fault under it.
    if matches!(signal, libc::SIGSEGV | libc::SIGBUS) && !info.is_null() {
        let slot = if signal == libc::SIGSEGV { &SEGV } else { &BUS };
        let previous = slot.load(Ordering::Acquire);
        // SAFETY: kernel supplied siginfo and immutable process-lifetime
        // previous action. Both sigaction and raise are async-signal-safe.
        unsafe {
            if !previous.is_null()
                && (*info).si_code > 0
                && libc::sigaction(signal, previous, ptr::null_mut()) == 0
            {
                return;
            }
        }
    }
    // SAFETY: blocked until this handler returns. Preserve the original
    // termination signal and the system's normal core-dump policy.
    unsafe { libc::raise(signal) };
}

fn watch(signal: i32) {
    // SAFETY: valid actions with initialized masks. Install only once, in
    // the primary instance. Leave ignored or privately handled signals alone.
    unsafe {
        let mut previous: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(signal, ptr::null(), &mut previous) != 0
            || previous.sa_sigaction == libc::SIG_IGN
        {
            return;
        }
        if previous.sa_sigaction != libc::SIG_DFL {
            let slot = match signal {
                libc::SIGSEGV => &SEGV,
                libc::SIGBUS => &BUS,
                _ => return,
            };
            slot.store(Box::into_raw(Box::new(previous)), Ordering::Release);
        }
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESETHAND | libc::SA_ONSTACK;
        action.sa_sigaction = fatal as *const () as usize;
        libc::sigaction(signal, &action, ptr::null_mut());
    }
}

fn prepare(dir: &Path) -> io::Result<(std::fs::File, Option<String>)> {
    fs::create_dir_all(dir)?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("last-crash.txt"))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    file.try_lock()?;
    let mut saved = String::new();
    let previous = if meta.len() <= LIMIT as u64
        && (&mut file)
            .take(LIMIT as u64)
            .read_to_string(&mut saved)
            .is_ok()
        && let Some(report) = saved.strip_prefix(HEADER)
        && let Some((signal, _)) = report.split_once('\n')
        && signal.starts_with("SIG")
        && !report.contains('\0')
    {
        let modified = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|age| glib::DateTime::from_unix_utc(age.as_secs() as i64).ok())
            .and_then(|time| time.format("%F %T UTC").ok());
        Some(format!(
            "{}\n{report}",
            modified.as_deref().unwrap_or("Time unavailable")
        ))
    } else {
        None
    };
    file.set_len(0)?;
    file.rewind()?;
    Ok((file, previous))
}

pub(super) fn start(dir: &Path) -> io::Result<Option<String>> {
    let (file, previous) = prepare(dir)?;
    let (major, minor, patch, _) = gstreamer::version();
    VERSION.publish(format!(
        "Chroma Pattern {} • GStreamer {major}.{minor}.{patch} • {} {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    FD.store(file.into_raw_fd(), Ordering::Release);
    for signal in [
        libc::SIGABRT,
        libc::SIGBUS,
        libc::SIGSEGV,
        libc::SIGFPE,
        libc::SIGILL,
        libc::SIGTRAP,
    ] {
        watch(signal);
    }

    // GLib prints its assertion before aborting. Keep just that line. Do
    // not redirect the player's stderr or collect unrelated log output.
    glib::set_printerr_handler(|message| {
        if let Some(line) = message
            .lines()
            .find(|line| line.contains("assertion failed") && line.contains("ERROR:"))
        {
            FAILURE.publish(format!("{}\n", super::plain(line, 1024)));
        }
        let _ = io::stderr().write_all(message.as_bytes());
    });
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(at) = info.location() {
            FAILURE.publish(format!(
                "Last Rust panic at {}\n",
                super::plain(&at.to_string(), 512)
            ));
        }
        default_hook(info);
    }));
    Ok(previous)
}
