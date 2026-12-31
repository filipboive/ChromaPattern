// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared decoder policy for the picture and seek-bar previews.

mod access;
mod av1;
mod demux;
mod mpeg;
use access::{Entry, Slice};
pub use demux::SeekRecovery;
mod times;
pub use times::PictureTimes;

use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use gstreamer as gst;
use gstreamer_video::{VideoDecoder, prelude::*};

#[derive(Clone, Copy)]
pub enum VideoPipeline {
    Playback,
    Thumbnail,
}

/// Install before setting the URI. Both playbins create (and replace) decoders
/// dynamically, sometimes several bins deep.
pub fn protect_video_decoders(pipeline: &gst::Element, purpose: VideoPipeline) -> SeekRecovery {
    let recovery = SeekRecovery::default();
    let policy = recovery.clone();
    let Some(bin) = pipeline.downcast_ref::<gst::Bin>() else {
        return recovery;
    };
    bin.connect_deep_element_added(move |_, _, element| {
        if let Some(factory) = element.factory() {
            match factory.name().as_str() {
                // Splitting AV1 temporal units into frames leaves hidden frames
                // without a timestamp. Reject dependent units while they still
                // carry the container's.
                "av1parse" => {
                    if let Some(sink) = element.static_pad("sink") {
                        guard_seek_start(&sink, Input::Av1Parser, purpose, policy.clone());
                        av1::delimit_units(&sink);
                    }
                    return;
                }
                "dav1ddec" => enable_av1_filters(element),
                "h264parse" | "h265parse" => return repeat_byte_stream_headers(element),
                "tsdemux" => {
                    return demux::watch(element, demux::Source::Transport(policy.clone()));
                }
                "mpegpsdemux" => {
                    return demux::watch(element, demux::Source::Program(policy.clone()));
                }
                "flvdemux" => return demux::watch(element, demux::Source::Flv),
                "matroskademux" => {
                    return demux::watch(element, demux::Source::Matroska(policy.clone()));
                }
                _ => (),
            }
        }
        let Some(decoder) = element.downcast_ref::<VideoDecoder>() else {
            return;
        };
        decoder.set_discard_corrupted_frames(true);

        // A bad seek index can start decoding without reference pictures.
        // Hardware decoders in particular may conceal this with unflagged gray.
        guard_seek_start(decoder.sink_pad(), Input::Decoder, purpose, policy.clone());
    });
    recovery
}

// The bundled dav1d plugin defaults to no in-loop filtering. The filtered
// pictures are also the references for subsequent frames. Older plugins
// without this property retain their own decoder settings.
fn enable_av1_filters(element: &gst::Element) {
    const KEY: &str = "inloop-filters";
    if let Some(flags) = element
        .find_property(KEY)
        .and_then(|p| glib::FlagsClass::with_type(p.value_type()))
        && let Some(builder) = flags.builder_with_value(element.property_value(KEY))
        && let Some(value) = builder
            .set_by_nick("deblock")
            .set_by_nick("cdef")
            .set_by_nick("restoration")
            .build()
    {
        element.set_property_from_value(KEY, &value);
    }
}

// A parser can bundle the only in-band parameter sets with a dependent
// picture at a seek. Ask it to repeat them at random access points when
// supplying Annex B, so rejecting that picture cannot strand a new decoder.
// Leave packetized output (which has codec_data) at its original setting.
fn repeat_byte_stream_headers(parser: &gst::Element) {
    let Some(src) = parser.static_pad("src") else {
        return;
    };
    let original = parser.property::<i32>("config-interval");
    src.connect_caps_notify(move |pad| {
        if let Some(parser) = pad.parent_element() {
            let repeat = pad
                .current_caps()
                .is_some_and(|caps| caps.structure(0).is_some_and(is_parsed_byte_stream));
            parser.set_property("config-interval", if repeat { -1 } else { original });
        }
    });
}

fn is_parsed_byte_stream(s: &gst::StructureRef) -> bool {
    matches!(s.name().as_str(), "video/x-h264" | "video/x-h265")
        && s.get::<&str>("alignment") == Ok("au")
        && s.get::<&str>("stream-format") == Ok("byte-stream")
        && s.get::<bool>("parsed") == Ok(true)
}

#[derive(Default)]
struct Recovery {
    reverse: bool,
    phase: Phase,
    seek: Option<gst::Seqnum>,
    segment_start: Option<gst::ClockTime>,
    gap_end: Option<gst::ClockTime>,
    reported: bool,
    rejected: u16,
    unmarked: Unmarked,
}

impl Recovery {
    // Only a new stream forgets how the file marks its random access points.
    fn restart(&mut self, unmarked: Unmarked) {
        *self = Self {
            unmarked,
            ..Self::default()
        };
    }
}

/// Some H.264 files start each group with a plain intra picture, without an
/// IDR or a recovery point message. Others use intra pictures at scene cuts,
/// where the following pictures can still refer to earlier ones. Nothing in
/// the picture tells them apart. Prefer a marked entry point, but don't leave
/// a file without any picture when it has none.
#[derive(Clone, Copy, Default, PartialEq)]
enum Unmarked {
    /// Nothing precedes the first pictures of a stream.
    #[default]
    Start,
    Refuse,
    Accept,
}

impl Unmarked {
    fn after_flush(self) -> Self {
        match self {
            Self::Accept => Self::Accept,
            _ => Self::Refuse,
        }
    }
}

/// When a seek may settle for an unmarked intra picture.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fallback {
    /// An earlier start may still find a marked entry point.
    Never,
    /// Nothing else is left to try except the rest of the file.
    Count,
    Now,
}

impl Fallback {
    fn allows(self, rejected: u16) -> bool {
        match self {
            Self::Never => false,
            Self::Count => rejected >= MAX_REJECTED,
            Self::Now => true,
        }
    }
}

// Longer than the usual 250-picture limit between marked entry points. This
// covers sources that can't be asked to start earlier.
const MAX_REJECTED: u16 = 300;

#[derive(Clone, Copy, Default, PartialEq)]
enum Phase {
    #[default]
    Waiting,
    Refresh(u8),
    /// The entry point's time, and what followed it.
    Leading(Option<gst::ClockTime>, Followed),
    Ready,
}

#[derive(Clone, Copy, PartialEq)]
enum Followed {
    Nothing,
    /// By its second field or an ordinary picture.
    Second,
    /// By leading pictures after the second field.
    Leading,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Decision {
    Pass,
    Hide,
    Reject,
}

impl Phase {
    fn inspect(
        &mut self,
        entry: Entry,
        pts: Option<gst::ClockTime>,
        accept_intra: bool,
    ) -> Decision {
        use Decision::*;
        match entry {
            Entry::Headers => return Pass,
            Entry::Independent => *self = Self::Ready,
            Entry::Recovery(0) => *self = Self::Leading(pts, Followed::Nothing),
            Entry::Recovery(distance) => {
                *self = Self::Refresh(distance);
                return Hide;
            }
            Entry::H264Slice { reference, kind } => match *self {
                Self::Refresh(left) => {
                    let remaining = left - u8::from(reference);
                    if remaining > 0 {
                        *self = Self::Refresh(remaining);
                        return Hide;
                    }
                    *self = Self::Leading(pts, Followed::Nothing);
                }
                Self::Leading(key, followed) => {
                    // Leading B pictures can reference an earlier GOP. Keep
                    // reference bookkeeping in the decoder, withhold display.
                    // Without times, as in AVI, those after a second picture
                    // are most likely ordinary ones.
                    let b_slice = kind == Slice::Bidirectional;
                    let untimed = b_slice && followed != Followed::Second;
                    if key.zip(pts).map_or(untimed, |(key, t)| t < key) {
                        if followed == Followed::Second {
                            *self = Self::Leading(key, Followed::Leading);
                        }
                        return Hide;
                    }
                    // A field-coded entry point is two access units. The
                    // leading pictures only start after its second field.
                    *self = if followed == Followed::Nothing {
                        Self::Leading(key, Followed::Second)
                    } else {
                        Self::Ready
                    };
                }
                Self::Waiting if accept_intra && kind == Slice::Intra => {
                    *self = Self::Leading(pts, Followed::Nothing);
                }
                _ => return Reject,
            },
            Entry::Dependent => {
                *self = Self::Waiting;
                return Reject;
            }
        }
        Pass
    }
}

#[derive(Clone, Copy)]
enum Input {
    Decoder,
    Av1Parser,
}

impl Input {
    fn can_filter(self, caps: Option<&gst::CapsRef>) -> bool {
        // A parser may receive arbitrary fragments. Only complete AV1
        // frames or temporal units have meaningful container sync flags.
        match self {
            Self::Decoder => true,
            Self::Av1Parser => caps.and_then(|c| c.structure(0)).is_some_and(|s| {
                s.has_name("video/x-av1")
                    && matches!(s.get::<&str>("alignment"), Ok("tu" | "frame"))
            }),
        }
    }
}

/// An exact seek decodes everything from the preceding keyframe and shows none
/// of it until the target. Most of the pictures on the way are not references,
/// so the decoder can do without them.
#[derive(Default)]
struct SkipAhead {
    /// The target. Zero when there is nothing to skip.
    start: AtomicU64,
    /// AV1 describes its frame headers in the stream.
    sequence: Mutex<Option<av1::Sequence>>,
}

impl SkipAhead {
    /// The picture on screen at the target starts before it. Keep some more.
    const MARGIN: gst::ClockTime = gst::ClockTime::from_mseconds(100);
    /// Matroska rounds times to a millisecond.
    const ROUNDING: gst::ClockTime = gst::ClockTime::from_mseconds(1);

    fn clear(&self) {
        self.start.store(0, Ordering::Relaxed);
    }

    fn begin(&self, segment: &gst::Segment) {
        let start = segment
            .downcast_ref::<gst::ClockTime>()
            .filter(|s| s.rate() > 0.0)
            .and_then(|s| s.start())
            .map_or(0, |start| start.nseconds());
        // Data that wasn't looked at may have replaced it.
        *self.sequence.lock().unwrap() = None;
        self.start.store(start, Ordering::Relaxed);
    }

    /// Looks at everything given to the decoder until the target.
    fn follow(&self, caps: &gst::CapsRef, buffer: &gst::BufferRef) {
        if self.start.load(Ordering::Relaxed) > 0 && is_av1(caps) {
            av1::Sequence::follow(&mut self.sequence.lock().unwrap(), caps, buffer);
        }
    }

    fn drops(&self, pad: &gst::Pad, info: &gst::PadProbeInfo) -> bool {
        let start = self.start.load(Ordering::Relaxed);
        if start == 0 {
            return false;
        }
        let until = start.saturating_sub(Self::MARGIN.nseconds());
        let Some((buffer, caps)) = info.buffer().zip(pad.current_caps()) else {
            return false;
        };
        self.follow(&caps, buffer);
        let Some(pts) = buffer.pts() else {
            return false;
        };
        // Of unknown length, it could well be the picture at the target.
        let end = pts.saturating_add(buffer.duration().unwrap_or(gst::ClockTime::SECOND));
        if until == 0 || end.nseconds() > until {
            // Reordered pictures can still precede the target after this one.
            if pts.nseconds() > until + gst::ClockTime::SECOND.nseconds() {
                self.clear();
            }
            return false;
        }
        if is_av1(&caps) {
            let sequence = self.sequence.lock().unwrap();
            sequence
                .as_ref()
                .is_some_and(|sequence| sequence.disposable(&caps, buffer))
        } else {
            access::disposable(&caps, buffer)
        }
    }

    /// Rounded times can make a picture seem to last just into the next one. A
    /// seek to the next one's own time, as in stepping back, would show it.
    fn end_at_target(&self, info: &mut gst::PadProbeInfo) {
        let start = gst::ClockTime::from_nseconds(self.start.load(Ordering::Relaxed));
        let Some(buffer) = info.buffer_mut() else {
            return;
        };
        if let Some(pts) = buffer.pts().filter(|pts| *pts < start)
            && let Some(end) = buffer.duration().map(|length| pts.saturating_add(length))
            && end > start
            && end - start <= Self::ROUNDING
        {
            buffer.make_mut().set_duration(start - pts);
        }
    }
}

fn is_av1(caps: &gst::CapsRef) -> bool {
    caps.structure(0).is_some_and(|s| s.has_name("video/x-av1"))
}

// FLUSH_STOP, stream starts, segments and buffers are serialized on this pad.
// Keep the common path down to one atomic load. Discard unusable
// input *before* the decoder sees it. Otherwise a seek past the last usable
// keyframe can cause a fatal "no valid frames decoded" error at EOS.
fn guard_seek_start(pad: &gst::Pad, input: Input, purpose: VideoPipeline, policy: SeekRecovery) {
    let waiting = AtomicBool::new(true);
    let skip = SkipAhead::default();
    // An AV1 parser and its decoder would both report the same pictures.
    let times = match input {
        Input::Decoder => policy.times(),
        Input::Av1Parser => PictureTimes::default(),
    };
    let missing = mpeg::MissingTimes::default();
    let recovery = Mutex::new(Recovery::default());
    let mask = gst::PadProbeType::EVENT_DOWNSTREAM
        | gst::PadProbeType::EVENT_FLUSH
        | gst::PadProbeType::BUFFER;
    pad.add_probe(mask, move |pad, info| {
        if let Some(event) = info.event() {
            match event.view() {
                gst::EventView::StreamStart(_) => {
                    times.clear();
                    missing.restart();
                    recovery.lock().unwrap().restart(Unmarked::Start);
                    waiting.store(true, Ordering::Relaxed);
                    discard_flagged(pad, true);
                }
                gst::EventView::Caps(event) => missing.caps(event.caps()),
                gst::EventView::FlushStop(_) => {
                    skip.clear();
                    times.clear();
                    missing.restart();
                    let mut state = recovery.lock().unwrap();
                    let unmarked = state.unmarked.after_flush();
                    state.restart(unmarked);
                    drop(state);
                    waiting.store(true, Ordering::Relaxed);
                    discard_flagged(pad, true);
                }
                gst::EventView::Segment(event) => {
                    let segment = event.segment();
                    missing.segment(segment);
                    if matches!(input, Input::Decoder) {
                        skip.begin(segment);
                        times.begin(segment);
                    }
                    let mut state = recovery.lock().unwrap();
                    // The decoder loses references on a flush, not on a new
                    // segment. FLV and TS may update timing in either direction
                    // without replacing the decoder's reference pictures.
                    if segment.rate() < 0.0 {
                        // Reverse groups arrive in reverse packet order. They
                        // supply timing only, never a picture for presentation.
                        waiting.store(false, Ordering::Relaxed);
                    } else if state.reverse {
                        let unmarked = state.unmarked.after_flush();
                        state.restart(unmarked);
                        waiting.store(true, Ordering::Relaxed);
                    }
                    state.reverse = segment.rate() < 0.0;
                    state.seek = Some(event.seqnum());
                    state.segment_start = segment
                        .downcast_ref::<gst::ClockTime>()
                        .and_then(|segment| segment.start());
                }
                _ => (),
            }
            return gst::PadProbeReturn::Ok;
        }
        if !waiting.load(Ordering::Relaxed) {
            missing.fill(info);
            // AV1 decodes some references ahead of the picture that shows them.
            if let Some(buffer) = info.buffer()
                && !buffer.flags().contains(gst::BufferFlags::DECODE_ONLY)
            {
                times.saw(buffer.pts());
            }
            if skip.drops(pad, info) {
                return gst::PadProbeReturn::Drop;
            }
            skip.end_at_target(info);
            return gst::PadProbeReturn::Ok;
        }
        let Some(buffer) = info.buffer() else {
            return gst::PadProbeReturn::Ok;
        };
        let flags = buffer.flags();
        let caps = pad.current_caps();
        if !input.can_filter(caps.as_deref()) {
            waiting.store(false, Ordering::Relaxed);
            return gst::PadProbeReturn::Ok;
        }
        let mut state = recovery.lock().unwrap();
        let delta = flags.contains(gst::BufferFlags::DELTA_UNIT);
        let examine = !delta
            || flags.contains(gst::BufferFlags::HEADER)
            || !matches!(state.phase, Phase::Waiting);
        let entry = if flags.contains(gst::BufferFlags::CORRUPTED) || !examine {
            Entry::Dependent
        } else {
            match caps.as_deref().map(|caps| access::entry(caps, buffer)) {
                Some(Entry::Independent) | None if delta => Entry::Dependent,
                Some(entry) => entry,
                None => Entry::Independent,
            }
        };
        let pts = buffer.pts();
        let late = pts
            .zip(state.segment_start)
            .is_some_and(|(pts, start)| pts > start);
        let intra = !delta
            && state.phase == Phase::Waiting
            && matches!(
                entry,
                Entry::H264Slice {
                    kind: Slice::Intra,
                    ..
                }
            );
        if intra
            && state.unmarked == Unmarked::Refuse
            && state
                .seek
                .map_or(Fallback::Count, |seq| policy.fallback(seq))
                .allows(state.rejected)
        {
            state.unmarked = Unmarked::Accept;
        }
        let accept = intra && state.unmarked != Unmarked::Refuse;
        let headers = entry == Entry::Headers;
        let decision = state.phase.inspect(entry, pts, accept);
        if decision == Decision::Reject {
            state.rejected = state.rejected.saturating_add(1);
        }
        if let Some(seq) = state.seek {
            if !state.reported && (decision != Decision::Pass || late) {
                policy.rejected(seq);
                state.reported = true;
            }
            if intra && !accept && !late {
                policy.saw_unmarked(seq);
            }
        }
        if decision == Decision::Pass {
            waiting.store(state.phase != Phase::Ready, Ordering::Relaxed);
            drop(state);
            // Nothing precedes this picture that could supply its time.
            missing.time(buffer);
            if let Some(caps) = &caps {
                skip.follow(caps, buffer);
            }
            if !headers && !flags.contains(gst::BufferFlags::DECODE_ONLY) {
                times.saw(pts);
            }
            if accept {
                discard_flagged(pad, false);
            }
            skip.end_at_target(info);
            return gst::PadProbeReturn::Ok;
        }
        // Only playback has an audio queue that could stall preroll.
        // Release the lock before sending events into a pad.
        let gap = match purpose {
            VideoPipeline::Playback => video_gap(buffer, &mut state),
            VideoPipeline::Thumbnail => None,
        };
        drop(state);
        if let Some(gap) = gap {
            pad.send_event(gap);
        }
        if decision == Decision::Hide {
            info.buffer_mut()
                .unwrap()
                .make_mut()
                .set_flags(gst::BufferFlags::DECODE_ONLY);
            gst::PadProbeReturn::Ok
        } else {
            gst::PadProbeReturn::Drop
        }
    });
}

// libav flags every picture as corrupted until an IDR or a recovery point
// message. After an unmarked entry point it would never show anything. The
// guard has already withheld the pictures that lack their references.
fn discard_flagged(pad: &gst::Pad, discard: bool) {
    if let Some(decoder) = pad.parent_element().and_downcast::<VideoDecoder>()
        && decoder.property::<bool>("discard-corrupted-frames") != discard
    {
        decoder.set_discard_corrupted_frames(discard);
    }
}

// Let short gaps preroll the next picture. After one second of missing
// media time (not wall time), audio may fill its queue before video is
// ready. GstPlay must reach PAUSED before it can issue another seek.
// A single GAP releases the initial preroll but leaves a subsequent pause
// waiting for video while audio is stopped. Keep reporting missing time in
// short, non-overlapping intervals until the first usable picture.
fn video_gap(buffer: &gst::BufferRef, state: &mut Recovery) -> Option<gst::Event> {
    let start = state.segment_start?;
    let (start, minimum) = if let Some(end) = state.gap_end {
        (start.max(end), gst::ClockTime::from_mseconds(100))
    } else {
        (start, gst::ClockTime::SECOND)
    };
    let Some(end) = buffer.pts().or_else(|| buffer.dts()) else {
        // Without timestamps only one open-ended gap is meaningful.
        if state.gap_end.is_some() {
            return None;
        }
        state.gap_end = Some(start);
        return Some(gst::event::Gap::new(start, None));
    };
    let span = end.saturating_sub(start);
    if span < minimum {
        return None;
    }
    state.gap_end = Some(end);
    Some(gst::event::Gap::new(start, span))
}
