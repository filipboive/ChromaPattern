// SPDX-License-Identifier: GPL-3.0-or-later
//! Autoplay waits for both the window reveal and the current decoded frame.
//! Neither the order of the paints nor how the window was sized matters.

use super::{paint::after_picture_paint, transport::TransportIntent};
use std::{cell::Cell, time::Duration};

// Allow time for the 1.2 s fallback that presents without a size.
const WINDOW_LIMIT: Duration = Duration::from_millis(1500);
const FRAME_LIMIT: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(super) struct StartupAutoplay {
    pending: Cell<Option<PendingPaints>>,
}

#[derive(Clone, Copy)]
struct PendingPaints {
    // Subtitle retries keep the same window, but need their own first frame.
    open_id: u64,
    window_revealed: bool,
    painted_attempt: Option<u64>,
}

#[derive(Clone, Copy)]
pub(super) enum Paint {
    Window,
    FirstFrame { attempt: u64 },
}

impl StartupAutoplay {
    fn begin(&self, open_id: u64) {
        self.pending.set(Some(PendingPaints {
            open_id,
            window_revealed: false,
            painted_attempt: None,
        }));
    }

    pub(super) fn pending_open(&self) -> Option<u64> {
        self.pending.get().map(|pending| pending.open_id)
    }

    pub(super) fn cancel(&self) {
        self.pending.take();
    }

    /// Hold autoplay of this open. `painted` gets every paint that may end the
    /// hold, and passes it to `should_play_after`. Without a picture nothing
    /// will be painted, so there is no hold.
    pub(super) fn wait_for_window(
        &self,
        open_id: u64,
        picture: Option<gtk::Picture>,
        reveal: Duration,
        painted: impl Fn(u64, Paint) + 'static,
    ) {
        self.begin(open_id);
        let Some(picture) = picture else {
            return self.cancel();
        };
        after_picture_paint(&picture, WINDOW_LIMIT, reveal, move || {
            painted(open_id, Paint::Window);
        });
    }

    /// The window may already have painted an empty picture, especially with
    /// animations disabled. Give the decoded frame its own paint.
    pub(super) fn wait_for_frame(
        &self,
        attempt: u64,
        picture: impl FnOnce() -> Option<gtk::Picture>,
        painted: impl Fn(u64, Paint) + 'static,
    ) {
        let Some(open_id) = self.pending_open() else {
            return;
        };
        let Some(picture) = picture() else {
            return self.cancel();
        };
        after_picture_paint(&picture, FRAME_LIMIT, Duration::ZERO, move || {
            painted(open_id, Paint::FirstFrame { attempt });
        });
    }

    /// Consume the hold once, even when Pause wins. A later explicit Play
    /// must never wait for a callback that has already run.
    pub(super) fn should_play_after(
        &self,
        open_id: u64,
        paint: Paint,
        current_attempt: u64,
        intent: TransportIntent,
        ready: bool,
    ) -> bool {
        let Some(mut pending) = self.pending.get().filter(|p| p.open_id == open_id) else {
            return false;
        };
        match paint {
            Paint::Window => pending.window_revealed = true,
            Paint::FirstFrame { attempt } if attempt == current_attempt => {
                pending.painted_attempt = Some(attempt);
            }
            Paint::FirstFrame { .. } => return false,
        }
        if !pending.window_revealed || pending.painted_attempt != Some(current_attempt) {
            self.pending.set(Some(pending));
            return false;
        }
        self.cancel();
        ready && intent == TransportIntent::Play
    }
}
