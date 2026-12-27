// SPDX-License-Identifier: GPL-3.0-or-later
//! Presentation times that an MPEG-1 or MPEG-2 stream leaves out.
//!
//! A program stream only has to give a time every 0.7 seconds. DVDs do so for
//! the first picture of each group, and other files skip pictures that share a
//! packet. The decoder then guesses each time from the previous picture. A
//! seek can't know those guesses, nor the time of the picture before its target.

use gst::ClockTime;
use gstreamer as gst;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Header {
    /// Counts the pictures of a group in the order they are shown.
    order: u16,
    bidirectional: bool,
    /// The order starts again from zero.
    new_group: bool,
}

/// Headers come before the picture's data. User data can add some more.
const SEARCHED: usize = 4096;

impl Header {
    fn parse(data: &[u8]) -> Option<Self> {
        let data = &data[..data.len().min(SEARCHED)];
        let mut header = None;
        for at in 0..data.len().saturating_sub(3) {
            if data[at..at + 3] != [0, 0, 1] {
                continue;
            }
            let unit = &data[at + 4..];
            match (data[at + 3], header.as_mut()) {
                (0xb8, None) => {
                    header = Some(Self {
                        order: 0,
                        bidirectional: false,
                        new_group: true,
                    });
                }
                (0x00, _) => {
                    let &[high, low, ..] = unit else { return None };
                    header = Some(Self {
                        order: u16::from(high) << 2 | u16::from(low) >> 6,
                        bidirectional: low >> 3 & 7 == 3,
                        new_group: header.is_some(),
                    });
                }
                // The two fields of a picture can be coded one by one.
                (0xb5, Some(_)) if unit.first().is_some_and(|b| b >> 4 == 8) => {
                    return header.filter(|_| unit.get(2).is_some_and(|b| b & 3 == 3));
                }
                (0x01..=0xaf, _) => return header,
                _ => (),
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
struct Picture {
    start: ClockTime,
    length: ClockTime,
    order: u16,
}

impl Picture {
    fn end(self) -> Option<ClockTime> {
        self.start.checked_add(self.length)
    }
}

/// The longest that the MPEG standard lets a stream go without a time. That is
/// 16 pictures of a film. An order that skips more than this is damaged, such
/// as one that is always zero. Playback would stop to wait for that picture,
/// so leave its time to the decoder, which simply counts on.
const DUE: ClockTime = ClockTime::from_mseconds(700);

/// Completes the times on the way to the decoder.
#[derive(Default)]
pub(super) struct MissingTimes {
    mpeg: AtomicBool,
    forward: AtomicBool,
    timeline: Mutex<Timeline>,
}

impl MissingTimes {
    pub(super) fn caps(&self, caps: &gst::CapsRef) {
        let mpeg = caps.structure(0).is_some_and(|s| {
            s.has_name("video/mpeg") && matches!(s.get::<i32>("mpegversion"), Ok(1 | 2))
        });
        self.mpeg.store(mpeg, Ordering::Relaxed);
    }

    pub(super) fn segment(&self, segment: &gst::Segment) {
        self.forward.store(segment.rate() > 0.0, Ordering::Relaxed);
    }

    pub(super) fn restart(&self) {
        *self.timeline.lock().unwrap() = Timeline::default();
    }

    /// Everything that the decoder gets has to pass here, in order.
    pub(super) fn time(&self, buffer: &gst::BufferRef) -> Option<ClockTime> {
        if self.mpeg.load(Ordering::Relaxed) && self.forward.load(Ordering::Relaxed) {
            self.timeline.lock().unwrap().time(buffer)
        } else {
            buffer.pts()
        }
    }

    pub(super) fn fill(&self, info: &mut gst::PadProbeInfo) {
        let time = info.buffer().and_then(|buffer| self.time(buffer));
        if time.is_some()
            && let Some(buffer) = info.buffer_mut()
            && buffer.pts().is_none()
        {
            buffer.make_mut().set_pts(time);
        }
    }
}

/// The containers and the pictures themselves can claim anything here.
#[derive(Default)]
struct Timeline {
    /// The latest picture that others can refer to. It is shown after the
    /// bidirectional ones that follow it here.
    reference: Option<Picture>,
    /// The latest picture that is shown before that one.
    shown: Option<Picture>,
    /// How long the picture before that lasts. Film on NTSC discs alternates
    /// between two and three fields.
    earlier: Option<ClockTime>,
    /// Pictures that were counted since the last time in the stream but have
    /// not come. Orders that keep skipping some would run further and further
    /// ahead.
    awaited: u64,
}

impl Timeline {
    /// The time of the next picture in decoding order, if it can be known.
    fn time(&mut self, buffer: &gst::BufferRef) -> Option<ClockTime> {
        let map = buffer.map_readable().ok();
        let header = map.and_then(|map| Header::parse(&map));
        let length = buffer.duration().filter(|d| !d.is_zero() && *d <= DUE);
        let (Some(header), Some(length)) = (header, length) else {
            *self = Self::default();
            return buffer.pts();
        };
        self.place(header, buffer.pts(), length)
    }

    fn place(
        &mut self,
        header: Header,
        pts: Option<ClockTime>,
        length: ClockTime,
    ) -> Option<ClockTime> {
        let Header { order, .. } = header;
        if !header.bidirectional {
            // The previous reference is shown now, then what lies between.
            if let Some(previous) = self.reference.take() {
                self.show(previous);
            }
            if header.new_group
                && let Some(previous) = &mut self.shown
            {
                previous.order = LAST;
            }
        }
        if pts.is_some() {
            self.awaited = 0;
        }
        let start = pts.or_else(|| {
            if header.bidirectional {
                self.before_reference(order, length)
            } else {
                self.after_shown(order, length)
            }
        });
        let Some(start) = start else {
            *self = Self::default();
            return None;
        };
        let picture = Picture {
            start,
            length,
            order,
        };
        if !header.bidirectional {
            self.reference = Some(picture);
        } else if self.shown.is_some() {
            self.show(picture);
        }
        Some(start)
    }

    fn show(&mut self, picture: Picture) {
        self.earlier = self.shown.replace(picture).map(|p| p.length);
    }

    /// The time of a reference picture. Those shown before it are yet to come.
    fn after_shown(&mut self, order: u16, length: ClockTime) -> Option<ClockTime> {
        let previous = self.shown?;
        let between = distance(previous.order, order).checked_sub(1)?;
        self.awaited += between;
        within_due(length, self.awaited)?;
        self.after(previous, between, length)
    }

    fn before_reference(&mut self, order: u16, length: ClockTime) -> Option<ClockTime> {
        let reference = self.reference?;
        let Some(previous) = self.shown else {
            // It belongs before the picture that decoding started with.
            let distance = distance(order, reference.order);
            let ahead = within_due(length, distance).filter(|t| !t.is_zero())?;
            return reference.start.checked_sub(ahead);
        };
        self.awaited = self.awaited.saturating_sub(1);
        let lost = distance(previous.order, order).checked_sub(1)?;
        // The order and the times in the stream can contradict each other.
        self.after(previous, lost, length)
            .filter(|start| *start < reference.start)
    }

    /// When this picture and that many unknown ones after it have been shown.
    fn after(&self, picture: Picture, between: u64, next: ClockTime) -> Option<ClockTime> {
        let other = self.earlier.unwrap_or(next);
        // Neither length exceeds the limit.
        let pairs = within_due(picture.length + other, between / 2)?;
        let odd = within_due(other, between % 2)?;
        picture.end()?.checked_add(pairs + odd)
    }
}

/// The order has ten bits and can pass its end within a long group.
const LAST: u16 = 1023;

/// Steps from one picture to a later one. For an earlier one it is far too
/// large to be accepted.
fn distance(from: u16, to: u16) -> u64 {
    u64::from(to.wrapping_sub(from) & LAST)
}

fn within_due(length: ClockTime, count: u64) -> Option<ClockTime> {
    length.checked_mul(count).filter(|total| *total <= DUE)
}
