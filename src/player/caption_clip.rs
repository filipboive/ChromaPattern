// SPDX-License-Identifier: GPL-3.0-or-later
//! Captions that began before the point playback was sent to.
//!
//! Only GStreamer's plain text renderer cuts such a caption to the part that
//! remains. The picture renderer drops it. The ASS renderer moves its start
//! but keeps its length, so it stays on screen for too long.

use gst::prelude::*;
use gstreamer::{self as gst, ClockTime};

pub(super) fn watch(pipeline: &gst::Element) {
    let Some(bin) = pipeline.downcast_ref::<gst::Bin>() else {
        return;
    };
    bin.connect_deep_element_added(|_, _, element| {
        let input = match element.factory().as_ref().map(|f| f.name()).as_deref() {
            Some("assrender") => "text_sink",
            Some("dvdspu") => "subpicture",
            _ => return,
        };
        let Some(pad) = element.static_pad(input) else {
            return;
        };
        pad.add_probe(gst::PadProbeType::BUFFER, |pad, info| {
            if let Some(buffer) = info.buffer_mut()
                && let Some(start) = forward_start(pad)
            {
                let vobsub = pad
                    .current_caps()
                    .and_then(|caps| Some(caps.structure(0)?.name() == "subpicture/x-dvd"));
                clip(buffer, start, vobsub == Some(true));
            }
            gst::PadProbeReturn::Ok
        });
    });
}

fn forward_start(pad: &gst::Pad) -> Option<ClockTime> {
    let event = pad.sticky_event::<gst::event::Segment>(0)?;
    let segment = event.segment().downcast_ref::<ClockTime>()?;
    (segment.rate() > 0.0).then(|| segment.start())?
}

/// Without a duration, a later packet ends the caption.
fn clip(buffer: &mut gst::Buffer, start: ClockTime, vobsub: bool) {
    let Some(late) = buffer.pts().and_then(|pts| start.checked_sub(pts)) else {
        return;
    };
    let left = buffer.duration().map(|length| length.saturating_sub(late));
    if late.is_zero() || left == Some(ClockTime::ZERO) {
        return;
    }
    let buffer = buffer.make_mut();
    buffer.set_pts(start);
    buffer.set_duration(left);
    if vobsub && let Ok(mut data) = buffer.map_writable() {
        advance_vobsub(&mut data, late);
    }
}

/// A DVD caption holds its own timetable, relative to its start. Each block of
/// commands begins with a delay and the offset of the next block. The last one
/// refers to itself.
fn advance_vobsub(data: &mut [u8], late: ClockTime) {
    let word = |data: &[u8], at: usize| {
        let bytes = data.get(at..at + 2)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    };
    // A packet split into several buffers has no complete timetable here.
    if word(data, 0).map(usize::from) != Some(data.len()) {
        return;
    }
    let late = u16::try_from(late.mseconds() * 90 / 1024).unwrap_or(u16::MAX);
    let mut at = 0;
    while let Some(next) = word(data, at + 2).map(usize::from)
        && next > at
        && let Some(delay) = word(data, next)
    {
        data[next..next + 2].copy_from_slice(&delay.saturating_sub(late).to_be_bytes());
        at = next;
    }
}
