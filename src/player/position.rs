// SPDX-License-Identifier: GPL-3.0-or-later
//! A requested destination can guide the next jump immediately. History
//! needs a confirmed point, even if a flush, Stop or rate change intervenes.

use super::transport::PlayerState;
use gstreamer::{ClockTime, Seqnum};
use std::{cell::Cell, time::Instant};

#[derive(Clone, Copy)]
pub(super) enum PendingSeek {
    Position(ClockTime),
    RateChange,
}

#[derive(Default)]
pub(super) struct TransportPosition {
    // A prepared transport accepts playback samples newer than this boundary.
    position_after: Cell<Option<Seqnum>>,
    pending: Cell<Option<PendingSeek>>,
    submission: Cell<Option<(Seqnum, Seqnum)>>,
    confirmed: Cell<Option<ClockTime>>,
    failed_position: Cell<Option<ClockTime>>,
    activity: Cell<Option<Instant>>,
}

impl TransportPosition {
    pub(super) fn reset_activity(&self) {
        self.activity.set(None);
    }

    pub(super) fn note_activity(&self) {
        self.activity.set(Some(Instant::now()));
    }

    pub(super) fn last_activity(&self) -> Option<Instant> {
        self.activity.get()
    }

    pub(super) fn ready(&self) -> bool {
        self.position_after.get().is_some()
    }

    /// True on the first arm after preparation or Stop.
    pub(super) fn arm(&self) -> bool {
        if self.ready() {
            return false;
        }
        self.position_after.set(Some(Seqnum::next()));
        true
    }

    pub(super) fn disarm(&self) {
        self.position_after.set(None);
        self.clear_seek();
    }

    /// After a playback failure the snapshot is discarded, but the window
    /// can still save this last confirmed point until the next load.
    pub(super) fn fail(&self, position: Option<ClockTime>) {
        self.invalidate();
        self.failed_position.set(position);
    }

    /// A new media load cannot inherit progress, even for the same URI.
    pub(super) fn invalidate(&self) {
        self.disarm();
        self.confirmed.set(None);
        self.failed_position.set(None);
    }

    pub(super) fn begin_seek(&self, seek: PendingSeek) {
        self.pending.set(Some(seek));
    }

    /// A speed change has no destination of its own. Preserve the latest
    /// explicit target until GstPlay acknowledges it.
    pub(super) fn rate_request(&self) -> PendingSeek {
        self.pending.get().unwrap_or(PendingSeek::RateChange)
    }

    pub(super) fn changing_rate(&self) -> bool {
        matches!(self.pending.get(), Some(PendingSeek::RateChange))
    }

    pub(super) fn clear_seek(&self) -> Option<PendingSeek> {
        self.submission.set(None);
        let seek = self.pending.take();
        if seek.is_some() && self.ready() {
            // A queued position from before the landing is no longer current.
            self.position_after.set(Some(Seqnum::next()));
        }
        seek
    }

    pub(super) fn destination(&self) -> Option<ClockTime> {
        self.seek_origin(|| None)
    }

    // GstPlay creates a fresh application message for SeekDone. Its sequence
    // number orders message creation, not the seek event or landing timestamp.
    // Mark the actual submission, not a drag that may still need its anchor.
    pub(super) fn submit(&self, send: impl FnOnce()) {
        let before = Seqnum::next();
        send();
        self.submission.set(Some((before, Seqnum::next())));
    }

    pub(super) fn accepts_completion(
        &self,
        seq: Seqnum,
        position: Option<ClockTime>,
        retry: impl FnOnce(ClockTime),
    ) -> bool {
        let Some((before, after)) = self.submission.get() else {
            return false;
        };
        if seq < before {
            return false;
        }
        // An old reply can race the call itself while GstPlay holds its
        // lock. Reassert the destination once in that narrow case. A normal
        // reply may be rounded, clamped or missing a position altogether.
        if seq < after
            && let Some(target) = self.destination()
            && position != Some(target)
        {
            let boundary = Seqnum::next();
            self.submission.set(Some((boundary, boundary)));
            retry(target);
            return false;
        }
        true
    }

    pub(super) fn seeking(&self) -> bool {
        self.pending.get().is_some()
    }

    pub(super) fn seek_origin(
        &self,
        current: impl FnOnce() -> Option<ClockTime>,
    ) -> Option<ClockTime> {
        match self.pending.get() {
            Some(PendingSeek::Position(target)) => Some(target),
            _ => current(),
        }
    }

    /// A read error may shut down the pipeline before the error handler
    /// can query it. Keep a fallback from settled playback on this load.
    pub(super) fn observe_playing(&self, seq: Seqnum, position: ClockTime) {
        if self.seeking() || self.position_after.get().is_none_or(|after| seq <= after) {
            return;
        }
        self.position_after.set(Some(seq));
        self.observe(Some(position));
        self.note_activity();
    }

    /// A missing sample during a bus update must leave the prior point intact.
    pub(super) fn observe(&self, sample: Option<ClockTime>) {
        if let Some(position) = sample {
            self.confirmed.set(Some(position));
        }
    }

    /// Before an explicit flush, retain precisely what a save would use now.
    pub(super) fn checkpoint(&self, position: Option<ClockTime>) {
        self.confirmed.set(position);
    }

    pub(super) fn for_history(
        &self,
        prepared: bool,
        state: PlayerState,
        current: impl FnOnce() -> Option<ClockTime>,
    ) -> Option<ClockTime> {
        if !prepared {
            return self.failed_position.get();
        }
        let last = self.confirmed.get();
        if self.ready() && !self.seeking() && (state == PlayerState::Playing || last.is_some()) {
            current().or(last)
        } else {
            last
        }
    }
}
