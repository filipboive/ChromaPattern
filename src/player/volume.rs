// SPDX-License-Identifier: GPL-3.0-or-later
//! What the volume is, and how it reaches GstPlay. Native getters and setters
//! can wait on the audio server, so a worker calls them off the GTK thread.
//! Callers see their own change at once. What GstPlay reports later counts
//! unless the user has changed the volume again.

use gst_play::prelude::*;
use gstreamer as gst;
use gstreamer_play as gst_play;
use std::{
    cell::Cell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

const UPDATE_INTERVAL: Duration = Duration::from_millis(32);
const DEFAULT_UNMUTE_LEVEL: f64 = 0.5;
// PulseAudio quantizes gain when reading back an applied volume.
const NATIVE_TOLERANCE: f64 = 0.0001;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Level {
    Audible(f64),
    Silent { restore: f64 },
}

impl Level {
    fn from_level(level: f64) -> Self {
        if level == 0.0 {
            Self::Silent {
                restore: DEFAULT_UNMUTE_LEVEL,
            }
        } else {
            Self::Audible(level)
        }
    }

    fn effective(self) -> f64 {
        match self {
            Self::Audible(level) => level,
            Self::Silent { .. } => 0.0,
        }
    }

    fn toggled(self) -> Self {
        match self {
            Self::Audible(level) => Self::Silent { restore: level },
            Self::Silent { restore } => Self::Audible(restore),
        }
    }

    fn from_native(level: f64, muted: bool) -> Self {
        let level = level.clamp(0.0, 1.0);
        if muted && level > 0.0 {
            Self::Silent { restore: level }
        } else {
            Self::from_level(level)
        }
    }

    fn native(self) -> (f64, bool) {
        match self {
            Self::Audible(level) => (level, false),
            Self::Silent { restore } => (restore, true),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Update {
    Read,
    Write,
}

impl Update {
    /// Returns the level that was read.
    fn run(self, play: &gst_play::Play, desired: Level) -> Option<Level> {
        match self {
            Self::Read => {
                let level = play.volume();
                level
                    .is_finite()
                    .then(|| Level::from_native(level, play.is_muted()))
            }
            Self::Write => {
                let (level, muted) = desired.native();
                let was_muted = play.is_muted();
                if muted && !was_muted {
                    play.set_mute(true);
                }
                if play.volume() != level {
                    play.set_volume(level);
                }
                if !muted && was_muted {
                    play.set_mute(false);
                }
                None
            }
        }
    }
}

pub(super) struct Volume(Rc<State>);

struct State {
    level: Cell<Level>,
    pending: Cell<Option<Update>>,
    worker_running: Cell<bool>,
    read_on_preroll: Cell<bool>,
    load_id: Arc<AtomicU64>,
    // Weak, because the worker keeps this state while it reports a change. The
    // player can be dropped then, and `release::Native` must be the last owner.
    play: glib::WeakRef<gst_play::Play>,
    pipeline: glib::WeakRef<gst::Element>,
    changed: Box<dyn Fn(f64)>,
}

impl Volume {
    /// `changed` gets every new effective level. `load_id` tells a level read
    /// from an input that has since been replaced.
    pub(super) fn new(
        play: &gst_play::Play,
        pipeline: &gst::Element,
        load_id: Arc<AtomicU64>,
        changed: impl Fn(f64) + 'static,
    ) -> Self {
        Self(Rc::new(State {
            level: Cell::new(Level::Audible(1.0)),
            pending: Cell::new(None),
            worker_running: Cell::new(false),
            read_on_preroll: Cell::new(false),
            load_id,
            play: play.downgrade(),
            pipeline: pipeline.downgrade(),
            changed: Box::new(changed),
        }))
    }

    pub(super) fn level(&self) -> f64 {
        self.0.level.get().effective()
    }

    pub(super) fn set(&self, level: f64) {
        if level.is_nan() {
            return;
        }
        self.change(Level::from_level(level.clamp(0.0, 1.0)));
    }

    pub(super) fn adjust(&self, delta: f64) {
        let current = self.level();
        let target = (current + delta).clamp(0.0, 1.0);
        // Repeated keyboard and wheel steps can leave a rounding residue at zero.
        let target = if delta < 0.0 && target <= f64::EPSILON {
            0.0
        } else {
            target
        };
        if target != current {
            self.set(target);
        }
    }

    pub(super) fn toggle_mute(&self) {
        self.change(self.0.level.get().toggled());
    }

    /// GstPlay reports another level, for example from the system's mixer.
    pub(super) fn native_changed(&self) {
        self.queue(Update::Read);
    }

    /// A new video can have a level of its own, known once it has prerolled.
    pub(super) fn expect_own_level(&self) {
        self.0.read_on_preroll.set(true);
    }

    pub(super) fn prerolled(&self) {
        if self.0.read_on_preroll.replace(false) {
            self.queue(Update::Read);
        }
    }

    /// Forget what has not been sent yet.
    pub(super) fn cancel(&self) {
        // Name every field, without `..`, as `Playback::retire` does.
        let State {
            pending,
            // A closed player still answers with its last level.
            level: _,
            // The worker clears it when it finds nothing more to do.
            worker_running: _,
            // A closed player does not preroll again.
            read_on_preroll: _,
            // These live as long as the player.
            load_id: _,
            play: _,
            pipeline: _,
            changed: _,
        } = &*self.0;
        pending.take();
    }

    fn change(&self, level: Level) {
        self.queue(Update::Write);
        self.0.publish(level);
    }

    fn queue(&self, update: Update) {
        if !self.0.request(update) {
            return;
        }
        let weak = Rc::downgrade(&self.0);
        glib::MainContext::default().spawn_local(async move {
            loop {
                glib::timeout_future(UPDATE_INTERVAL).await;
                let Some(state) = weak.upgrade() else { break };
                let Some(update) = state.next() else { break };
                let (Some(play), Some(pipeline)) = (state.play.upgrade(), state.pipeline.upgrade())
                else {
                    break;
                };
                let desired = state.level.get();
                let load_id = state.load_id.load(Ordering::SeqCst);
                let update = pipeline.call_async_future(move |_| update.run(&play, desired));
                drop((state, pipeline));
                let observed = update.await;

                let Some(state) = weak.upgrade() else { break };
                if let Some(level) = observed
                    && state.accepts(level, load_id)
                {
                    state.publish(level);
                }
                if state.finished() {
                    break;
                }
            }
        });
    }
}

impl State {
    /// Consecutive slider and mixer events share one worker and one update.
    /// Returns true if the worker has to be started.
    fn request(&self, update: Update) -> bool {
        // A user action takes priority over an observation of the older native state.
        if self.pending.get() != Some(Update::Write) {
            self.pending.set(Some(update));
        }
        !self.worker_running.replace(true)
    }

    /// Without an update left the worker ends.
    fn next(&self) -> Option<Update> {
        let update = self.pending.take();
        self.worker_running.set(update.is_some());
        update
    }

    fn finished(&self) -> bool {
        let finished = self.pending.get().is_none();
        self.worker_running.set(!finished);
        finished
    }

    fn accepts(&self, observed: Level, load_id: u64) -> bool {
        let (level, muted) = observed.native();
        let (current, current_mute) = self.level.get().native();
        self.pending.get() != Some(Update::Write)
            && load_id == self.load_id.load(Ordering::SeqCst)
            && (muted != current_mute || (level - current).abs() > NATIVE_TOLERANCE)
    }

    fn publish(&self, level: Level) {
        let previous = self.level.replace(level).effective();
        let effective = level.effective();
        if previous != effective {
            (self.changed)(effective);
        }
    }
}
