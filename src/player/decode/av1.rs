// SPDX-License-Identifier: GPL-3.0-or-later
//! AV1 bitstreams as containers store them, in open bitstream units (OBUs).

use gstreamer as gst;
use gstreamer::prelude::*;

// Kinds of units.
const SEQUENCE: u8 = 1;
const DELIMITER: u8 = 2;
const FRAME_HEADER: u8 = 3;
const TILE_GROUP: u8 = 4;
const FRAME: u8 = 6;

fn kind(head: u8) -> u8 {
    head >> 3 & 15
}

// Matroska and MP4 leave out the delimiter between temporal units. When
// av1parse 1.28.10 splits units into frames, it then takes every shown frame
// for the start of another unit and discards the timestamp it had for this one.
// The decoder is left to count from the frame rate, so a file with a variable
// one drifts away from its sound. Put the delimiter back.
pub(super) fn delimit_units(parser_sink: &gst::Pad) {
    parser_sink.add_probe(gst::PadProbeType::BUFFER, |pad, info| {
        let whole = pad.current_caps().is_some_and(|caps| {
            caps.structure(0).is_some_and(|s| {
                s.has_name("video/x-av1")
                    && s.get::<&str>("alignment") == Ok("tu")
                    && s.get::<&str>("stream-format") == Ok("obu-stream")
            })
        });
        let mut head = [0];
        if whole
            && let Some(buffer) = info.buffer_mut()
            && buffer.copy_to_slice(0, &mut head).is_ok()
            && kind(head[0]) != DELIMITER
        {
            let delimiter = gst::Memory::from_slice([DELIMITER << 3 | 2, 0]);
            buffer.make_mut().prepend_memory(delimiter);
        }
        gst::PadProbeReturn::Ok
    });
}

/// The next OBU's type and payload. Answers None unless it is complete and
/// belongs to no particular layer.
fn next_unit<'a>(data: &mut &'a [u8]) -> Option<(u8, &'a [u8])> {
    let (&head, mut rest) = data.split_first()?;
    // The forbidden bit, an extension naming the layer, no size, the reserved bit.
    if head & 0b1000_0111 != 0b10 {
        return None;
    }
    let size = usize::try_from(leb128(&mut rest)?).ok()?;
    let (unit, rest) = rest.split_at_checked(size)?;
    *data = rest;
    Some((kind(head), unit))
}

fn leb128(data: &mut &[u8]) -> Option<u32> {
    let mut value = 0;
    for shift in (0..28).step_by(7) {
        let (&byte, rest) = data.split_first()?;
        *data = rest;
        value |= u32::from(byte & 127) << shift;
        if byte < 128 {
            return Some(value);
        }
    }
    None
}

struct Bits<'a> {
    data: &'a [u8],
    position: usize,
}

impl Bits<'_> {
    fn new(data: &[u8]) -> Bits<'_> {
        Bits { data, position: 0 }
    }

    fn take(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.data.get(self.position / 8)?;
            value = value << 1 | u32::from(byte >> (7 - self.position % 8) & 1);
            self.position += 1;
        }
        Some(value)
    }

    fn flag(&mut self) -> Option<bool> {
        self.take(1).map(|bit| bit == 1)
    }
}

/// What it takes to find a frame header's reference updates. Only exists for
/// streams without anything that isn't understood here.
#[derive(Debug, PartialEq)]
pub(super) struct Sequence {
    choose_screen_content: bool,
    screen_content: bool,
    choose_integer_motion: bool,
    order_hint_bits: usize,
}

impl Sequence {
    /// Keep up with a stream's sequence headers. Forgets the last one when any
    /// of this buffer is unclear, because it could have held another.
    pub(super) fn follow(current: &mut Option<Self>, caps: &gst::CapsRef, buffer: &gst::BufferRef) {
        let Some(data) = readable(caps, buffer) else {
            *current = None;
            return;
        };
        let mut data = data.as_slice();
        while !data.is_empty() {
            match next_unit(&mut data) {
                Some((SEQUENCE, unit)) => *current = Self::parse(unit),
                Some(_) => (),
                None => {
                    *current = None;
                    return;
                }
            }
        }
    }

    // Section 5.5 of the AV1 specification.
    fn parse(data: &[u8]) -> Option<Self> {
        let mut bits = Bits::new(data);
        bits.take(3)?; // profile
        // Still pictures have a shorter header and nothing to skip.
        if bits.take(2)? != 0 {
            return None;
        }
        if bits.flag()? {
            bits.take(32)?; // units in a tick
            bits.take(32)?; // time scale
            if bits.flag()? {
                // Ticks per picture, as an Exp-Golomb code.
                let mut zeros = 0;
                while !bits.flag()? {
                    zeros += 1;
                }
                if zeros > 31 {
                    return None;
                }
                bits.take(zeros)?;
            }
            // A decoder model adds fields to every frame header.
            if bits.flag()? {
                return None;
            }
        }
        let delays = bits.flag()?;
        for _ in 0..=bits.take(5)? {
            // An operating point that selects layers.
            if bits.take(12)? != 0 {
                return None;
            }
            if bits.take(5)? > 7 {
                bits.take(1)?; // tier
            }
            if delays && bits.flag()? {
                bits.take(4)?;
            }
        }
        let width_bits = bits.take(4)? as usize + 1;
        let height_bits = bits.take(4)? as usize + 1;
        bits.take(width_bits)?;
        bits.take(height_bits)?;
        // Frame numbers let the decoder notice missing frames.
        if bits.flag()? {
            return None;
        }
        // Superblock size, two intra tools and four inter tools.
        bits.take(7)?;
        let order_hints = bits.flag()?;
        if order_hints {
            bits.take(2)?;
        }
        let choose_screen_content = bits.flag()?;
        let screen_content = choose_screen_content || bits.flag()?;
        let choose_integer_motion = screen_content && {
            let choose = bits.flag()?;
            if !choose {
                bits.take(1)?;
            }
            choose
        };
        let order_hint_bits = if order_hints {
            bits.take(3)? as usize + 1
        } else {
            0
        };
        Some(Self {
            choose_screen_content,
            screen_content,
            choose_integer_motion,
            order_hint_bits,
        })
    }

    /// Whether this frame header shows an ordinary picture and leaves every
    /// reference as it was. Section 5.9 of the specification.
    fn changes_nothing(&self, header: &[u8]) -> Option<bool> {
        let mut bits = Bits::new(header);
        // Showing an existing frame can restore a keyframe's whole state, and
        // takes no decoding to speak of.
        if bits.flag()? {
            return None;
        }
        let inter = bits.take(2)? == 1;
        let shown = bits.flag()?;
        // An error resilient frame can declare references missing.
        let resilient = bits.flag()?;
        if !inter || !shown || resilient {
            return None;
        }
        bits.take(1)?; // disable_cdf_update
        let screen_content = if self.choose_screen_content {
            bits.flag()?
        } else {
            self.screen_content
        };
        if screen_content && self.choose_integer_motion {
            bits.take(1)?;
        }
        bits.take(1)?; // frame_size_override_flag
        bits.take(self.order_hint_bits)?;
        bits.take(3)?; // primary_ref_frame
        // Film grain, probabilities, segmentation and motion vectors for later
        // frames are all stored along with the references, or not at all.
        Some(bits.take(8)? == 0)
    }

    /// See `access::disposable`.
    pub(super) fn disposable(&self, caps: &gst::CapsRef, buffer: &gst::BufferRef) -> bool {
        let Some(data) = readable(caps, buffer) else {
            return false;
        };
        let mut data = data.as_slice();
        let mut picture = false;
        while !data.is_empty() {
            let known = match next_unit(&mut data) {
                Some((DELIMITER, _)) => !picture,
                Some((FRAME_HEADER | FRAME, header)) => {
                    let first = !picture;
                    picture = true;
                    first && self.changes_nothing(header) == Some(true)
                }
                Some((TILE_GROUP, _)) => picture,
                // Sequence headers and metadata can outlast the picture.
                _ => false,
            };
            if !known {
                return false;
            }
        }
        picture
    }
}

fn readable<'a>(
    caps: &gst::CapsRef,
    buffer: &'a gst::BufferRef,
) -> Option<gst::BufferMap<'a, gst::buffer::Readable>> {
    let s = caps.structure(0)?;
    let supported = s.has_name("video/x-av1")
        && matches!(s.get::<&str>("alignment"), Ok("tu" | "frame"))
        && s.get::<&str>("stream-format") == Ok("obu-stream");
    supported.then(|| buffer.map_readable().ok()).flatten()
}
