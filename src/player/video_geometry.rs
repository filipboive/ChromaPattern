// SPDX-License-Identifier: GPL-3.0-or-later
//! Provisional sizing from the demuxer. Playback never depends on a hint.

use gstreamer as gst;

/// Only enough information to choose the window's initial default size.
/// The decoded video determines the actual aspect ratio and resize policy.
#[derive(Clone, Copy, Debug)]
pub struct VideoGeometryHint {
    aspect: f64,
    height: i32,
}

impl VideoGeometryHint {
    pub fn new((width, height): (i32, i32), pixel_aspect: Option<(i32, i32)>) -> Option<Self> {
        // These limits only restrict speculative sizing. Unusual formats
        // still get the normal MediaInfo path, including very wide panoramas.
        const MAX_DIMENSION: i32 = 32_768;
        const MAX_RATIO: f64 = 8.0;
        let dimension = 1..=MAX_DIMENSION;
        let ratio = (1.0 / MAX_RATIO)..=MAX_RATIO;
        let (num, den) = pixel_aspect.unwrap_or((1, 1));
        if !dimension.contains(&width) || !dimension.contains(&height) || num <= 0 || den <= 0 {
            return None;
        }
        // Widen before multiplying. Even i32::MAX in a fraction fits
        // exactly in these products and their conversion to f64.
        let x = i64::from(width) * i64::from(num);
        let y = i64::from(height) * i64::from(den);
        let aspect = x as f64 / y as f64;
        if !ratio.contains(&(f64::from(num) / f64::from(den))) || !ratio.contains(&aspect) {
            return None;
        }
        Some(Self { aspect, height })
    }

    pub fn aspect(self) -> f64 {
        self.aspect
    }

    pub fn height(self) -> i32 {
        self.height
    }

    pub(super) fn from_streams(collection: &gst::StreamCollection) -> Option<Self> {
        let mut videos = collection
            .iter()
            .filter(|stream| stream.stream_type().contains(gst::StreamType::VIDEO));
        let stream = videos.next()?;
        if videos.next().is_some()
            || stream.stream_type() != gst::StreamType::VIDEO
            || stream
                .stream_flags()
                .intersects(gst::StreamFlags::SPARSE | gst::StreamFlags::UNSELECT)
            || stream
                .tags()
                .is_some_and(|tags| tags.get::<gst::tags::ImageOrientation>().is_some())
        {
            return None;
        }
        let caps = stream.caps()?;
        let fields = caps.structure(0)?;
        if !caps.is_fixed() || !fields.name().starts_with("video/") {
            return None;
        }
        let width = fields.get::<i32>("width").ok()?;
        let height = fields.get::<i32>("height").ok()?;
        let par = fields
            .get_optional::<gst::Fraction>("pixel-aspect-ratio")
            .ok()?;
        Self::new((width, height), par.map(|f| (f.numer(), f.denom())))
    }
}
