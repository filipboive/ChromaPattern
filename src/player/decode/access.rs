// SPDX-License-Identifier: GPL-3.0-or-later
//! Verify a parser's proposed random access point. An intra slice, parameter
//! sets or an SEI message alone do not establish a usable reference picture.

use gstreamer as gst;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Entry {
    Independent,
    Dependent,
    H264Slice { reference: bool, kind: Slice },
    Headers,
    // H.264 recovery_frame_cnt counts reference pictures until recovery.
    Recovery(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Slice {
    Intra,
    Bidirectional,
    Other,
}

#[derive(Clone, Copy)]
enum Layout {
    AnnexB,
    Packetized(usize),
}

fn layout(s: &gst::StructureRef, hevc: bool) -> Option<Layout> {
    if s.get::<&str>("alignment") != Ok("au") {
        return None;
    }
    match (hevc, s.get::<&str>("stream-format").ok()?) {
        (_, "byte-stream") if s.get::<bool>("parsed") == Ok(true) => Some(Layout::AnnexB),
        (false, "avc" | "avc3") | (true, "hvc1" | "hev1") => {
            let config = s.get::<gst::Buffer>("codec_data").ok()?;
            let mut header = [0; 23];
            let len = if hevc { 23 } else { 5 };
            if config.size() < len
                || config.copy_to_slice(0, &mut header[..len]).is_err()
                || header[0] != 1
            {
                return None;
            }
            let prefix = usize::from(header[if hevc { 21 } else { 4 }] & 3) + 1;
            (prefix != 3).then_some(Layout::Packetized(prefix))
        }
        _ => None,
    }
}

// Only inspect a bounded prefix, even when a corrupt stream claims a huge
// length. The unit itself may extend well past the prefix on a normal frame.
fn next_unit<'a>(data: &mut &'a [u8], layout: Layout, remaining: &mut usize) -> Option<&'a [u8]> {
    let (unit, rest) = match layout {
        Layout::AnnexB => {
            let bytes = data
                .strip_prefix(&[0, 0, 0, 1])
                .or_else(|| data.strip_prefix(&[0, 0, 1]))?;
            let end = bytes
                .windows(3)
                .position(|w| w == [0, 0, 1])
                .unwrap_or(bytes.len());
            bytes.split_at(end)
        }
        Layout::Packetized(prefix) => {
            let (length, bytes) = data.split_at_checked(prefix)?;
            let len = length.iter().fold(0usize, |n, &b| n << 8 | usize::from(b));
            if len == 0 || len > remaining.checked_sub(prefix)? {
                return None;
            }
            bytes.split_at(len.min(bytes.len()))
        }
    };
    *remaining -= data.len() - rest.len();
    *data = rest;
    Some(unit)
}

// H.264 recovery_point SEI, payload type 6. Only accept a complete short
// payload. Neither this counter nor malformed messages can cause an
// unbounded wait. Other messages are not evidence of random access.
fn recovery_distance(bytes: &[u8]) -> Option<u8> {
    // SEI payload sizes count bytes after emulation-prevention removal.
    let mut data = bytes
        .iter()
        .copied()
        .scan(0, |zeros, byte| {
            let skip = *zeros == 2 && byte == 3;
            *zeros = if byte == 0 { *zeros + 1 } else { 0 };
            Some((!skip).then_some(byte))
        })
        .flatten();
    loop {
        let kind = sei_value(&mut data)?;
        let size = sei_value(&mut data)?;
        if kind == 6 {
            if !(1..=3).contains(&size) {
                return None;
            }
            let mut payload = [0; 4];
            for byte in &mut payload[..size] {
                *byte = data.next()?;
            }
            let mut bits = u32::from_be_bytes(payload);
            let width = 2 * bits.leading_zeros() + 1;
            let distance = unsigned(&mut bits)?;
            return (width + 4 <= size as u32 * 8).then_some(distance);
        }
        for _ in 0..size {
            data.next()?;
        }
    }
}

fn sei_value(bytes: &mut impl Iterator<Item = u8>) -> Option<usize> {
    let mut value = 0;
    loop {
        let byte = bytes.next()?;
        value += usize::from(byte);
        if byte < 255 {
            return Some(value);
        }
    }
}

fn unsigned(bits: &mut u32) -> Option<u8> {
    // The two fields queried here are deliberately limited to 255.
    let zeros = bits.leading_zeros();
    if zeros > 8 {
        return None;
    }
    let width = 2 * zeros + 1;
    let value = (*bits >> (32 - width)) - 1;
    *bits <<= width;
    u8::try_from(value).ok()
}

fn slice_kind(unit: &[u8]) -> Slice {
    // Skip first_mb_in_slice to reach slice_type. A type from five upward
    // makes the same statement about every slice of the picture.
    let mut prefix = [0; 4];
    let size = unit.len().min(4);
    prefix[..size].copy_from_slice(&unit[..size]);
    let mut bits = u32::from_be_bytes(prefix);
    match unsigned(&mut bits).and_then(|_| unsigned(&mut bits)) {
        Some(1 | 6) => Slice::Bidirectional,
        Some(2 | 7) => Slice::Intra,
        _ => Slice::Other,
    }
}

pub(super) fn entry(caps: &gst::CapsRef, buffer: &gst::BufferRef) -> Entry {
    let Some(s) = caps.structure(0) else {
        return Entry::Independent;
    };
    let hevc = s.has_name("video/x-h265");
    if !hevc && !s.has_name("video/x-h264") {
        return Entry::Independent;
    }
    let Some(layout) = layout(s, hevc) else {
        return Entry::Independent;
    };
    let mut prefix = [0; 8192];
    let mut remaining = buffer.size();
    let len = remaining.min(prefix.len());
    if len == 0 || buffer.copy_to_slice(0, &mut prefix[..len]).is_err() {
        return Entry::Independent;
    }
    let mut bytes = &prefix[..len];
    let mut recovery = None;
    for _ in 0..32 {
        let Some(unit) = next_unit(&mut bytes, layout, &mut remaining) else {
            break;
        };
        let Some(&first) = unit.first().filter(|b| **b & 0x80 == 0) else {
            break;
        };
        if hevc {
            if first & 1 != 0 || !matches!(unit, [_, 1..=7, _, ..]) {
                break;
            }
            match first >> 1 {
                16..=21 => return Entry::Independent, // BLA, IDR, CRA
                0..=9 if unit[2] & 0x80 != 0 => return Entry::Dependent,
                32..=40 => (),
                _ => break,
            }
        } else {
            match first & 31 {
                5 => return Entry::Independent,
                1..=4 => {
                    return recovery.map_or_else(
                        || Entry::H264Slice {
                            reference: first & 0x60 != 0,
                            kind: slice_kind(&unit[1..]),
                        },
                        Entry::Recovery,
                    );
                }
                6 => recovery = recovery.or_else(|| recovery_distance(&unit[1..])),
                7..=12 => (),
                _ => break,
            }
        }
        if remaining == 0 {
            return Entry::Headers;
        }
    }
    // A malformed or unrecognized access unit supplies no proof either way.
    // Let the codec parser decide, without treating config-only data as sync.
    if buffer.flags().contains(gst::BufferFlags::HEADER) {
        Entry::Headers
    } else {
        Entry::Independent
    }
}

/// Whether no other picture can need anything in this buffer, so that leaving
/// it out of the decoder changes nothing but the absence of its own picture.
/// Answers no when unsure.
pub(super) fn disposable(caps: &gst::CapsRef, buffer: &gst::BufferRef) -> bool {
    let Some(s) = caps.structure(0) else {
        return false;
    };
    let hevc = s.has_name("video/x-h265");
    if !hevc && !s.has_name("video/x-h264") {
        return false;
    }
    // One field of a frame can be a reference when the other is not.
    if s.get::<&str>("interlace-mode")
        .is_ok_and(|mode| mode != "progressive")
    {
        return false;
    }
    let Some(layout) = layout(s, hevc) else {
        return false;
    };
    // HEVC only rules out references within the picture's own temporal layer.
    // The configuration record says which layer is the last.
    let last_layer = if hevc {
        let mut byte = [0];
        let Ok(config) = s.get::<gst::Buffer>("codec_data") else {
            return false;
        };
        if config.copy_to_slice(21, &mut byte).is_err() {
            return false;
        }
        match (byte[0] >> 3) & 7 {
            0 => return false,
            layers => layers,
        }
    } else {
        0
    };
    // Dropping the buffer drops all of it. Parameter sets or an end of sequence
    // matter to later pictures, so every unit has to be known, not just a slice.
    let Ok(data) = buffer.map_readable() else {
        return false;
    };
    let mut bytes = data.as_slice();
    let mut remaining = bytes.len();
    let mut slices = false;
    while remaining > 0 {
        let Some(&[first, second, ..]) = next_unit(&mut bytes, layout, &mut remaining) else {
            return false;
        };
        let slice = if hevc {
            // Only the base layer is judged here.
            if first & 1 != 0 || second >> 3 != 0 {
                return false;
            }
            match first >> 1 {
                // The even types below 16 are the non-reference pictures.
                kind @ 0..=15 if kind % 2 == 0 && second & 7 == last_layer => true,
                // Delimiter, filler, SEI, and Dolby Vision data for this picture.
                35 | 38..=40 | 62 | 63 => false,
                _ => return false,
            }
        } else {
            match first & 31 {
                1 if first & 0x60 == 0 => true,
                6 | 9 | 12 => false,
                _ => return false,
            }
        };
        slices |= slice;
    }
    slices
}
