// SPDX-License-Identifier: GPL-3.0-or-later
//! Notices playback that has come to a standstill because its file does not
//! arrive, as when a disk stalls. GStreamer reports nothing then: it waits for
//! the read, shows the last picture and stays Playing.
//!
//! A position that stands still is no proof. The picture can also be held up on
//! its way from the decoder to the screen. But GStreamer reads ahead as fast as
//! it can until its queues are full or the file has ended. Queues that are empty
//! although the file goes on mean that nothing arrives.

use gstreamer::{self as gst, prelude::*};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

pub(super) const LIMIT: Duration = Duration::from_secs(2);
pub(super) const CHECK: Duration = Duration::from_millis(500);

/// The queue of one audio or video stream between the file and its decoder.
#[derive(Clone, Copy)]
struct Input {
    empty: bool,
    ended: bool,
}

/// Both must hold at the same time, for all streams that go on.
fn starved(inputs: &[Input]) -> bool {
    let mut open = inputs.iter().filter(|input| !input.ended).peekable();
    open.peek().is_some() && open.all(|input| input.empty)
}

/// Subtitles are left out. They have long gaps, and cues can wait in their
/// queue for a video that does not come.
fn inputs(pipeline: &gst::Element) -> Vec<Input> {
    let Some(bin) = pipeline.downcast_ref::<gst::Bin>() else {
        return Vec::new();
    };
    // If decodebin is rebuilding, the next check sees the result.
    bin.iterate_recurse()
        .into_iter()
        .map_while(Result::ok)
        .filter(|element| element.factory().is_some_and(|f| f.name() == "multiqueue"))
        .flat_map(|queue| queue.sink_pads())
        .filter(|pad| {
            pad.current_caps().is_some_and(|caps| {
                caps.structure(0).is_some_and(|kind| {
                    kind.name().starts_with("video/") || kind.name().starts_with("audio/")
                })
            })
        })
        .map(|pad| Input {
            empty: pad.property::<u32>("current-level-buffers") == 0,
            ended: pad.pad_flags().contains(gst::PadFlags::EOS),
        })
        .collect()
}

pub(super) fn file_starved(pipeline: &gst::Element) -> bool {
    starved(&inputs(pipeline))
}

#[derive(Default)]
pub(super) struct Standstill {
    scheduled: Cell<bool>,
    moved: Cell<Option<Instant>>,
    reported: Cell<bool>,
}

impl Standstill {
    /// Start checking, unless that is under way.
    pub(super) fn schedule(&self, tick: impl FnMut() -> glib::ControlFlow + 'static) {
        self.moved.set(None);
        if !self.scheduled.replace(true) {
            glib::timeout_add_local(CHECK, tick);
        }
    }

    pub(super) fn finished(&self) {
        self.scheduled.set(false);
    }

    /// GstPlay reports a position only if it differs from the one before.
    pub(super) fn moved(&self, now: Instant) {
        self.moved.set(Some(now));
    }

    /// `steady` is whether playback runs and nothing else has been asked for.
    /// Time spent on a seek or a step does not count.
    pub(super) fn stands_still(
        &self,
        steady: bool,
        now: Instant,
        starved: impl FnOnce() -> bool,
    ) -> bool {
        let Some(moved) = self.moved.get().filter(|_| steady) else {
            self.moved.set(Some(now));
            return false;
        };
        now.saturating_duration_since(moved) >= LIMIT && starved()
    }

    /// Whether this is news.
    pub(super) fn report(&self, standing: bool) -> bool {
        self.reported.replace(standing) != standing
    }
}
