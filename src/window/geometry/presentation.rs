//! GTK exposes separate properties for fullscreen and maximization. The
//! compositor reports both together, including tiling on maximized windows.
//! Decide how to leave a mode from that single observation.

use gtk::gdk::ToplevelState;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Mode {
    #[default]
    Floating,
    Tiled,
    Maximized,
    Fullscreen,
}

impl Mode {
    pub(super) fn from_state(state: ToplevelState) -> Self {
        if state.contains(ToplevelState::FULLSCREEN) {
            Self::Fullscreen
        } else if state.contains(ToplevelState::MAXIMIZED) {
            Self::Maximized
        } else if state.intersects(
            ToplevelState::TILED
                | ToplevelState::TOP_TILED
                | ToplevelState::RIGHT_TILED
                | ToplevelState::BOTTOM_TILED
                | ToplevelState::LEFT_TILED,
        ) {
            Self::Tiled
        } else {
            Self::Floating
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Change {
    Unchanged,
    Constrained,
    Unmaximize,
    NativeRestore,
    PlayerRestore,
}

#[derive(Default)]
pub(super) struct Presentation {
    pub(super) mode: Mode,
    requested: Option<Instant>,
}

impl Presentation {
    pub(super) fn request_restore(&mut self, now: Instant) {
        self.requested = Some(now);
    }

    pub(super) fn observe(&mut self, state: ToplevelState, now: Instant) -> Change {
        let next = Mode::from_state(state);
        if state.contains(ToplevelState::MINIMIZED) || next == self.mode {
            return Change::Unchanged;
        }
        let old = std::mem::replace(&mut self.mode, next);
        // A compositor can decline a request. Don't mistake a later desktop
        // gesture for its acknowledgement. No timer drives a size change.
        let requested = self
            .requested
            .take()
            .filter(|at| now.duration_since(*at) < Duration::from_secs(2));
        match (old, next) {
            // Fullscreen may have covered a maximized window. Only a player
            // command asks to leave both states in one action.
            (Mode::Fullscreen, Mode::Maximized) if requested.is_some() => {
                self.requested = requested;
                Change::Unmaximize
            }
            (Mode::Fullscreen, Mode::Floating) => Change::PlayerRestore,
            (Mode::Maximized, Mode::Floating) if requested.is_some() => Change::PlayerRestore,
            (_, Mode::Floating) => Change::NativeRestore,
            _ => Change::Constrained,
        }
    }
}
