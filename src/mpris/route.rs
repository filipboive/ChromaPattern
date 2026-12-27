//! Focus and playback are different. An empty window can be raised and
//! report fullscreen while the desktop controls another window's player.

use std::{cell::RefCell, time::Instant};

use crate::{
    player::{PlayerId, PlayerState},
    window::{WeakWindow, Window},
};

struct Target {
    id: PlayerId,
    window: WeakWindow,
}

#[derive(Default)]
pub(super) struct Route(RefCell<Option<Target>>);

impl Route {
    pub(super) fn window(&self) -> Option<Window> {
        self.0.borrow().as_ref()?.window.upgrade()
    }

    pub(super) fn id(&self) -> Option<PlayerId> {
        self.0.borrow().as_ref().map(|target| target.id)
    }

    /// Reconsider on focus, membership or playback eligibility changes.
    /// Never keep a window alive between commands.
    pub(super) fn refresh(&self, app: &adw::Application) -> bool {
        let previous = self.id();
        let window = select(
            Window::active(app),
            || Window::registered(app),
            |window| {
                let player = window.player();
                player.has_media().then(|| Priority {
                    playing: player.state() == PlayerState::Playing,
                    incumbent: previous == Some(player.id()),
                    activity: player.last_playback_activity(),
                })
            },
        );
        let next = window.map(|window| Target {
            id: window.player().id(),
            window: window.downgrade(),
        });
        if next.as_ref().map(|target| target.id) == previous {
            return false;
        }
        self.0.replace(next);
        true
    }
}

// Playing takes precedence. Keep the same player when two are advancing,
// then prefer the most recent confirmed activity and finally the newer
// window (max_by_key takes the last tie in registration order).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Priority {
    playing: bool,
    incumbent: bool,
    activity: Option<Instant>,
}

fn select<T>(
    foreground: Option<T>,
    windows: impl FnOnce() -> Vec<T>,
    priority: impl Fn(&T) -> Option<Priority>,
) -> Option<T> {
    if foreground.as_ref().is_some_and(|w| priority(w).is_some()) {
        return foreground;
    }
    windows()
        .into_iter()
        .filter_map(|window| Some((priority(&window)?, window)))
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, window)| window)
        .or(foreground)
}
