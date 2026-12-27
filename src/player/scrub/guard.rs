// SPDX-License-Identifier: GPL-3.0-or-later
//! Keep a sparse keyframe from being painted before we can inspect the
//! seek completion. The probe applies only to this preview's segment.

use gstreamer::{self as gst, ClockTime, prelude::*};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(super) struct PreviewGuard {
    pad: gst::Pad,
    id: Option<gst::PadProbeId>,
    skipped: Arc<AtomicBool>,
}

impl PreviewGuard {
    pub(super) fn install(sink: &gst::Element, seq: gst::Seqnum, floor: ClockTime) -> Option<Self> {
        let pad = sink.static_pad("sink")?;
        let skipped = Arc::new(AtomicBool::new(false));
        let flag = skipped.clone();
        let id = pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some(event) = pad.sticky_event::<gst::event::Segment>(0)
                && event.seqnum() == seq
                && let Some(segment) = event.segment().downcast_ref::<ClockTime>()
                && let Some(buffer) = info.buffer()
                && let Some(position) = buffer.pts().and_then(|pts| segment.to_stream_time(pts))
                && before_floor(position, buffer.duration(), floor)
            {
                flag.store(true, Ordering::Relaxed);
                return gst::PadProbeReturn::Drop;
            }
            gst::PadProbeReturn::Ok
        })?;
        Some(Self {
            pad,
            id: Some(id),
            skipped,
        })
    }

    pub(super) fn skipped(&self) -> bool {
        self.skipped.load(Ordering::Relaxed)
    }
}

impl Drop for PreviewGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.pad.remove_probe(id);
        }
    }
}

// Keep the frame containing the destination, including on variable-rate media.
fn before_floor(position: ClockTime, duration: Option<ClockTime>, floor: ClockTime) -> bool {
    position < floor && position.saturating_add(duration.unwrap_or_default()) <= floor
}
