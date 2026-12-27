// SPDX-License-Identifier: GPL-3.0-or-later
//! Which subtitle choice still has to be applied, and which answers about a
//! file are still wanted. A choice waits until the transport has settled. A
//! file is then read on a worker first, which can take seconds. Meanwhile the
//! user can choose again, and the input can be replaced.

use crate::player::load::SubtitleChoice;
use std::cell::{Cell, RefCell};

#[derive(Default)]
pub(in crate::player) struct Requests {
    // Kept until the worker returns, so that a restart of the same video can
    // carry it to the replacement input.
    waiting: RefCell<Option<SubtitleChoice>>,
    scheduled: Cell<bool>,
    reading: Cell<bool>,
    // Changes whenever a request or the input is replaced, so that a read
    // that finishes late is dropped.
    generation: Cell<u64>,
    load_read: Cell<Option<LoadRead>>,
}

/// A read for a video that is already open.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct LiveRead {
    uri: String,
    generation: u64,
}

/// A read that a load waits for. A reload of the same video reuses the media
/// ID. The read belongs only to that particular input, even across rapid menu
/// changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LoadRead {
    load: u64,
    generation: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Next {
    /// Nothing waits, or it has to wait longer.
    Nothing,
    Read(LiveRead),
    Apply(SubtitleChoice),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Answer {
    /// Another request or input has replaced this one.
    Outdated,
    Unreadable,
    Apply(SubtitleChoice),
    /// Schedule the choice again. The transport is busy.
    Wait,
}

impl LiveRead {
    pub(super) fn uri(&self) -> &str {
        &self.uri
    }
}

impl Requests {
    /// The latest choice replaces any other, and any read for one.
    pub(super) fn ask(&self, choice: SubtitleChoice) {
        self.supersede();
        self.waiting.replace(Some(choice));
    }

    pub(super) fn cancel(&self) {
        self.waiting.take();
        self.supersede();
    }

    /// Drop any read still under way. A waiting choice stays.
    pub(super) fn supersede(&self) {
        self.reading.set(false);
        self.generation.set(self.generation.get().wrapping_add(1));
    }

    /// The input is being replaced. A waiting choice is for the video, so it
    /// goes on to the next input.
    pub(super) fn replace_input(&self) {
        self.supersede();
        self.scheduled.set(false);
        self.load_read.set(None);
    }

    pub(in crate::player) fn waiting(&self) -> bool {
        self.waiting.borrow().is_some()
    }

    /// Take the waiting choice, to forget it or to hand it to another load.
    pub(in crate::player) fn take(&self) -> Option<SubtitleChoice> {
        self.waiting.take()
    }

    /// Undo `take`, unless there is a newer choice.
    pub(in crate::player) fn restore(&self, choice: SubtitleChoice) {
        self.waiting.borrow_mut().get_or_insert(choice);
    }

    /// Returns true if the caller has to arrange for `next`.
    pub(super) fn schedule(&self) -> bool {
        self.waiting() && !self.reading.get() && !self.scheduled.replace(true)
    }

    /// The scheduled moment has come. `ready` tells whether the transport has
    /// settled.
    pub(super) fn next(&self, ready: bool) -> Next {
        self.scheduled.set(false);
        if !ready || self.reading.get() {
            return Next::Nothing;
        }
        let choice = self.waiting.borrow().clone();
        match choice {
            None => Next::Nothing,
            Some(SubtitleChoice::External(uri)) => {
                self.reading.set(true);
                Next::Read(LiveRead {
                    uri,
                    generation: self.generation.get(),
                })
            }
            Some(choice) => {
                self.waiting.take();
                Next::Apply(choice)
            }
        }
    }

    pub(super) fn answer(
        &self,
        read: LiveRead,
        readable: bool,
        ready: impl FnOnce() -> bool,
    ) -> Answer {
        if self.generation.get() != read.generation {
            return Answer::Outdated;
        }
        self.reading.set(false);
        if !readable {
            self.waiting.take();
            Answer::Unreadable
        } else if ready() {
            self.waiting.take();
            Answer::Apply(SubtitleChoice::External(read.uri))
        } else {
            Answer::Wait
        }
    }

    /// The load holds until this read is done.
    pub(super) fn begin_load_read(&self, load: u64) -> LoadRead {
        let read = LoadRead {
            load,
            generation: self.generation.get(),
        };
        self.load_read.set(Some(read));
        read
    }

    pub(super) fn holds_load(&self) -> bool {
        self.load_read.get().is_some()
    }

    /// The load that waits need not wait any longer.
    pub(super) fn release_load(&self) -> Option<u64> {
        self.load_read.take().map(|read| read.load)
    }

    /// Whether this is still the read that the load waits for. Only once.
    pub(super) fn finish_load_read(&self, read: LoadRead) -> bool {
        let wanted = self.load_read.get() == Some(read);
        if wanted {
            self.load_read.set(None);
        }
        wanted
    }

    /// Whether the user has chosen something else during this read. That
    /// takes precedence over a file that was found automatically.
    pub(super) fn overtaken(&self, read: LoadRead) -> bool {
        self.generation.get() != read.generation
    }
}
