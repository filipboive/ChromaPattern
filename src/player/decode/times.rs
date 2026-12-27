// SPDX-License-Identifier: GPL-3.0-or-later
//! Presentation times of the pictures most recently given to the decoder.
//! An exact seek passes the preceding picture on its way to the target, so a
//! backward step can seek straight to it instead of looking for it in reverse.

use gst::ClockTime;
use gstreamer as gst;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

/// More than the decoder and the queues behind it can hold back.
const KEPT: usize = 96;

#[derive(Clone, Default)]
pub struct PictureTimes(Arc<Mutex<Times>>);

#[derive(Default)]
struct Times {
    segment: Option<gst::FormattedSegment<ClockTime>>,
    /// Stream times in decoding order.
    recent: VecDeque<ClockTime>,
    /// The first picture after a flush. Those shown before it may be missing.
    entry: Option<ClockTime>,
}

impl PictureTimes {
    pub(in crate::player) fn clear(&self) {
        *self.0.lock().unwrap() = Times::default();
    }

    pub(super) fn begin(&self, segment: &gst::Segment) {
        *self.0.lock().unwrap() = Times {
            segment: segment
                .downcast_ref::<ClockTime>()
                .filter(|s| s.rate() > 0.0)
                .cloned(),
            ..Times::default()
        };
    }

    pub(super) fn saw(&self, pts: Option<ClockTime>) {
        let mut times = self.0.lock().unwrap();
        let Some(segment) = times.segment.as_ref() else {
            return;
        };
        let time = pts
            .and_then(|pts| segment.to_stream_time_full(pts))
            .and_then(|time| time.positive());
        let Some(time) = time else {
            // Without every time, the nearest known one proves nothing.
            *times = Times::default();
            return;
        };
        times.entry.get_or_insert(time);
        if times.recent.len() == KEPT {
            times.recent.pop_front();
        }
        times.recent.push_back(time);
    }

    /// The picture shown before the one on screen at this position.
    pub fn before(&self, position: ClockTime) -> Option<ClockTime> {
        // A seek can clip the start of the current picture.
        self.find(|latest| latest(position, true).and_then(|current| latest(current, false)))
    }

    /// Where the picture on screen at this position starts.
    pub(in crate::player) fn current(&self, position: ClockTime) -> Option<ClockTime> {
        self.find(|latest| latest(position, true))
    }

    /// The last picture that starts before this time. Only after a seek to
    /// that time, when everything shown until then has been decoded.
    pub(in crate::player) fn preceding(&self, position: ClockTime) -> Option<ClockTime> {
        self.find(|latest| latest(position, false))
    }

    fn find(
        &self,
        search: impl FnOnce(&dyn Fn(ClockTime, bool) -> Option<ClockTime>) -> Option<ClockTime>,
    ) -> Option<ClockTime> {
        let times = self.0.lock().unwrap();
        let entry = times.entry?;
        // Decoding order reaches a little further back than what is kept.
        let oldest = if times.recent.len() == KEPT {
            *times.recent.iter().take(KEPT / 4).max()?
        } else {
            entry
        };
        let latest = |limit: ClockTime, inclusive: bool| {
            let found = times.recent.iter().copied();
            found
                .filter(|t| *t < limit || inclusive && *t == limit)
                .max()
        };
        search(&latest).filter(|t| *t >= oldest)
    }
}
