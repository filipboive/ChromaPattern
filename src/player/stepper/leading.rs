// SPDX-License-Identifier: GPL-3.0-or-later
//! A reverse decoder can discard the B pictures preceding an open-GOP key.
//! Retain their presentation times only. A forward seek can still decode them.

use gstreamer::{self as gst, ClockTime, prelude::*};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub(super) struct Leading {
    probe: Option<Probe>,
    pictures: Arc<Mutex<Pictures>>,
}

struct Probe(gst::Pad, Option<gst::PadProbeId>);

impl Drop for Probe {
    fn drop(&mut self) {
        if let Some(id) = self.1.take() {
            self.0.remove_probe(id);
        }
    }
}

#[derive(Default)]
struct Pictures {
    key: Option<ClockTime>,
    times: BTreeSet<ClockTime>,
    // Matroska withholds a key beyond the segment's end, but not the pictures
    // which follow it. The parser can then mark the first of them as a key.
    // Remember where the first run of input starts, and all its pictures.
    start: Option<ClockTime>,
    opening: BTreeSet<ClockTime>,
    opened: bool,
    segment: Option<gst::FormattedSegment<ClockTime>>,
}

impl Pictures {
    fn observe(&mut self, pts: Option<ClockTime>, flags: gst::BufferFlags) {
        use gst::BufferFlags as F;
        if flags.contains(F::DISCONT) || !flags.contains(F::DELTA_UNIT) {
            self.key = None;
        }
        self.opened |= flags.contains(F::DISCONT) && self.start.is_some();
        let Some(pts) = pts else { return };
        if flags.intersects(F::CORRUPTED | F::GAP | F::DECODE_ONLY) {
            return;
        }
        if !self.opened {
            self.start.get_or_insert(pts);
            self.opening.insert(pts);
            if self.opening.len() > 32 {
                self.opening.pop_first();
            }
        }
        if !flags.contains(F::DELTA_UNIT) {
            self.key = Some(pts);
        } else if self.key.is_some_and(|key| pts < key) && self.times.len() < 32 {
            // Only reordered leading pictures can fill a hole. Bound storage
            // even if a malformed file has arbitrarily many out-of-order PTS.
            self.times.insert(pts);
        }
    }
}

impl Leading {
    pub(super) fn watch(&mut self, pipeline: &gst::Element, seq: gst::Seqnum) {
        self.stop();
        let Some(bin) = pipeline.downcast_ref::<gst::Bin>() else {
            return;
        };
        let mut decoders = bin
            .iterate_recurse()
            .into_iter()
            .map_while(Result::ok)
            .filter(|e| e.is::<gstreamer_video::VideoDecoder>());
        let Some(pad) = decoders.next().and_then(|e| e.static_pad("sink")) else {
            return;
        };
        // Do not mix timestamps from different tracks or individual slices.
        if decoders.next().is_some()
            || !pad.current_caps().is_some_and(|caps| {
                caps.structure(0).is_some_and(|s| {
                    matches!(s.name().as_str(), "video/x-h264" | "video/x-h265")
                        && s.get::<&str>("alignment") == Ok("au")
                })
            })
        {
            return;
        }
        self.observe_pad(pad, seq);
    }

    fn observe_pad(&mut self, pad: gst::Pad, seq: gst::Seqnum) {
        let pictures = self.pictures.clone();
        let mask = gst::PadProbeType::BUFFER
            | gst::PadProbeType::EVENT_DOWNSTREAM
            | gst::PadProbeType::EVENT_FLUSH;
        let id = pad.add_probe(mask, move |_, info| {
            let mut pictures = pictures.lock().unwrap();
            if let Some(event) = info.event() {
                match event.view() {
                    gst::EventView::Segment(event)
                        if event.seqnum() == seq && event.segment().rate() < 0.0 =>
                    {
                        pictures.segment = event.segment().downcast_ref::<ClockTime>().cloned();
                    }
                    // The initial matching flush precedes this step. A later
                    // flush or replacement stream cancels its observations.
                    gst::EventView::FlushStart(_) | gst::EventView::FlushStop(_)
                        if event.seqnum() == seq && pictures.segment.is_none() => {}
                    gst::EventView::FlushStart(_)
                    | gst::EventView::FlushStop(_)
                    | gst::EventView::StreamStart(_)
                    | gst::EventView::Segment(_) => {
                        *pictures = Pictures::default();
                    }
                    _ => {}
                }
            } else if let Some(buffer) = info.buffer()
                && let Some(segment) = &pictures.segment
            {
                // The step's segment ends at the current picture. If that is
                // itself a leading picture, its key lies beyond the end.
                let pts = segment
                    .to_stream_time_full(buffer.pts())
                    .and_then(|time| time.positive());
                pictures.observe(pts, buffer.flags());
            }
            gst::PadProbeReturn::Ok
        });
        self.probe = Some(Probe(pad, id));
    }

    pub(super) fn stop(&mut self) {
        if self.probe.take().is_some() {
            // No callback still unwinding on the old pad may update a new step.
            let times = std::mem::take(&mut self.pictures.lock().unwrap().times);
            self.pictures = Arc::new(Mutex::new(Pictures {
                times,
                ..Default::default()
            }));
        }
    }

    /// A seek can land inside a picture. The step's target is then later than
    /// the start of that picture, which must not count as a skipped one.
    pub(super) fn shown(&self, start: ClockTime) {
        let mut pictures = self.pictures.lock().unwrap();
        pictures.times.retain(|&t| t < start);
        pictures.opening.retain(|&t| t < start);
    }

    pub(super) fn skipped(&self, native: ClockTime, target: ClockTime) -> Option<ClockTime> {
        let mut pictures = self.pictures.lock().unwrap();
        pictures.times.retain(|&t| t < target);
        pictures.opening.retain(|&t| t < target);
        // Once the decoder has shown the start of the run it had its key, so
        // the native step cannot have crossed a discarded picture there.
        let opening = pictures
            .start
            .filter(|&start| native < start)
            .and_then(|_| pictures.opening.last());
        pictures
            .times
            .last()
            .max(opening)
            .copied()
            .filter(|&t| t > native)
    }
}
