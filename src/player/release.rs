// SPDX-License-Identifier: GPL-3.0-or-later
//! Dispose GstPlay away from GTK's thread.
//!
//! Disposal joins GstPlay's own thread, which GStreamer can deadlock, for
//! example while it takes a broken pipeline down. Waiting for that on GTK's
//! thread would freeze every window. A worker waits instead. If it never
//! returns, that one player leaks and the other windows go on.

use gstreamer as gst;
use gstreamer_play as gst_play;
use gtk::gdk;
use std::{
    cell::RefCell,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// How long a player may take to be released before a process that wants to
/// exit stops waiting for it. Healthy ones take milliseconds. Positions are
/// saved before a player is dropped, so leaving early loses no history.
const LIMIT: Duration = Duration::from_secs(10);

/// Keeps one player's native objects until everything else has let go of them.
/// It must be the last field of its owner. Fields drop in declaration order,
/// and a reference dropped later would bring the join back to GTK's thread.
pub(super) struct Native {
    player: Option<(gst_play::Play, gst::Element)>,
    // The sink paints through GTK. Both belong to GTK's thread to the end.
    sink: gst::Element,
    paintable: gdk::Paintable,
}

struct Releasing {
    started: Instant,
    done: async_channel::Receiver<()>,
    _sink: gst::Element,
    _paintable: gdk::Paintable,
}

thread_local! {
    static RELEASING: RefCell<Vec<Releasing>> = const { RefCell::new(Vec::new()) };
}

impl Native {
    pub(super) fn new(
        play: &gst_play::Play,
        pipeline: &gst::Element,
        sink: &gst::Element,
        paintable: &gdk::Paintable,
    ) -> Self {
        Self {
            player: Some((play.clone(), pipeline.clone())),
            sink: sink.clone(),
            paintable: paintable.clone(),
        }
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        let player = self.player.take();
        // Closed by the worker, or by a failure to start it.
        let (finished, done) = async_channel::bounded::<()>(1);
        let entry = Releasing {
            started: Instant::now(),
            done: done.clone(),
            _sink: self.sink.clone(),
            _paintable: self.paintable.clone(),
        };
        if RELEASING
            .try_with(|releasing| releasing.borrow_mut().push(entry))
            .is_err()
        {
            // The thread is already ending, so the process is as well.
            return std::mem::forget(player);
        }
        // Without a worker the closure is dropped here, on GTK's thread. That
        // still works for a healthy player.
        let _ = thread::Builder::new()
            .name("player-release".into())
            .spawn(move || {
                drop(player);
                drop(finished);
            });
        glib::spawn_future_local(async move {
            let _ = done.recv().await;
            let released = RELEASING.with_borrow_mut(|releasing| {
                releasing
                    .iter()
                    .position(|entry| entry.done.same_channel(&done))
                    .map(|index| releasing.swap_remove(index))
            });
            drop(released);
        });
    }
}

/// Wait for players that are still being released, so that the process does
/// not exit in the middle of GStreamer's own teardown. Call this on GTK's
/// thread once its main loop has ended.
pub fn finish_releases() {
    finish_within(LIMIT, exit_after_stuck_release);
}

/// Every player gets the limit from its own start. One that has long been
/// stuck neither delays the exit nor cuts short a release that just began.
pub(super) fn finish_within(limit: Duration, on_timeout: impl Fn() + Clone + Send + 'static) {
    // The sink sends its GTK work to whoever owns this context. Without an
    // owner that is GstPlay's own thread, where touching a GTK object aborts
    // the process. The sink also waits for some of that work, so do it here.
    let context = glib::MainContext::default();
    let _owner = context.acquire();
    let pending = || {
        RELEASING.with_borrow(|releasing| {
            let newest = releasing.iter().map(|entry| entry.started).max();
            (releasing.len(), newest)
        })
    };
    while let (count, Some(newest)) = pending() {
        let left = limit.saturating_sub(newest.elapsed());
        let _watchdog = Watchdog::arm(left, on_timeout.clone());
        while pending().0 == count {
            context.iteration(true);
        }
    }
}

/// Runs an action unless it is dropped in time.
struct Watchdog {
    // Dropping the sender wakes the watchdog thread and disarms it.
    _disarm: mpsc::Sender<()>,
}

impl Watchdog {
    fn arm(limit: Duration, on_timeout: impl FnOnce() + Send + 'static) -> Option<Self> {
        let (disarm, disarmed) = mpsc::channel::<()>();
        thread::Builder::new()
            .name("teardown-watchdog".into())
            .spawn(move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) = disarmed.recv_timeout(limit) {
                    on_timeout();
                }
            })
            .ok()?;
        Some(Self { _disarm: disarm })
    }
}

fn exit_after_stuck_release() {
    eprintln!(
        "A player was not released within {} s; GStreamer appears deadlocked. Exiting.",
        LIMIT.as_secs()
    );
    unsafe extern "C" {
        // Skips atexit handlers, which could wait on locks the stuck threads hold.
        fn _exit(status: std::ffi::c_int) -> !;
    }
    // SAFETY: `_exit` takes a plain status code and never returns. Saved state
    // is already on disk, written atomically, and stderr is unbuffered.
    unsafe { _exit(1) }
}
