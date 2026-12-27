// SPDX-License-Identifier: GPL-3.0-or-later
//! Keep the position used to start decoding separate from the requested
//! presentation time. Audio, video and text must use the same segment.

use std::sync::{Arc, Mutex};

use super::Fallback;
use gstreamer::{self as gst, ClockTime, prelude::*};

// How far before the target each further attempt starts reading. The first
// covers one normal skip. Input before the first usable picture is discarded
// without decoding it, so an attempt that finds none costs little more than
// reading the file. The last still bounds the decoding a seek can ask for.
const PREROLL: [ClockTime; 3] = [
    ClockTime::from_seconds(10),
    ClockTime::from_seconds(30),
    ClockTime::from_seconds(90),
];

// A program stream has no index, and its demuxer starts at the target itself
// instead of the keyframe before it. The first picture would then be that of
// the next keyframe. Pictures are also stored up to a second ahead of their
// time. DVD groups last about half a second.
const PROGRAM_PREROLL: ClockTime = ClockTime::from_seconds(2);

// Only the owner of a local seek may request another attempt.
// The streaming threads merely record which seek hit unusable input.
// Never call back into the pipeline while holding either lock.
#[derive(Clone, Default)]
pub struct SeekRecovery(Arc<Mutex<Option<Attempt>>>, super::PictureTimes);

struct Attempt {
    /// Unknown for a speed change until its seek arrives. GstPlay picks the
    /// position itself.
    target: Option<ClockTime>,
    /// The newest event submitted for this target.
    seq: Option<gst::Seqnum>,
    preroll: Preroll,
    missing: bool,
    /// Pictures were refused, but no demuxer has passed the seek on. Those of
    /// a kind that `protect_video_decoders` does not list never do.
    unwatched: bool,
    /// The shortest attempt to pass an intra picture without a marked entry
    /// point. Starting there again would at least restore a picture.
    unmarked: Option<usize>,
    /// Events up to this one belong to an attempt that already failed.
    failed: Option<gst::Seqnum>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Preroll {
    /// The demuxer's own choice of starting point.
    Native,
    Earlier(usize),
    /// Read from the same point again and accept an unmarked intra picture.
    Unmarked(usize),
}

impl Preroll {
    fn distance(self) -> Option<ClockTime> {
        match self {
            Self::Native => None,
            Self::Earlier(step) | Self::Unmarked(step) => Some(PREROLL[step]),
        }
    }
}

impl Attempt {
    fn next(&self) -> Option<Preroll> {
        let step = match self.preroll {
            Preroll::Native => 0,
            Preroll::Earlier(step) => step + 1,
            Preroll::Unmarked(_) => return None,
        };
        let from_start = self
            .preroll
            .distance()
            .zip(self.target)
            .is_some_and(|(distance, target)| distance >= target);
        // A plain intra picture is a poor substitute for a marked one, but
        // half a minute without either makes it the likely entry point.
        if let Some(found) = self.unmarked
            && (from_start || step + 1 >= PREROLL.len())
        {
            return Some(Preroll::Unmarked(found));
        }
        (!from_start && step < PREROLL.len()).then_some(Preroll::Earlier(step))
    }
}

impl SeekRecovery {
    pub fn times(&self) -> super::PictureTimes {
        self.1.clone()
    }

    pub fn begin(&self, target: ClockTime) {
        self.start(Some(target));
    }

    /// The next seek decides the target. Later ones have to repeat it.
    pub(crate) fn begin_at_next_seek(&self) {
        self.start(None);
    }

    fn start(&self, target: Option<ClockTime>) {
        *self.0.lock().unwrap() = Some(Attempt {
            target,
            seq: None,
            preroll: Preroll::Native,
            missing: false,
            unwatched: false,
            unmarked: None,
            failed: None,
        });
    }

    pub(crate) fn cancel(&self) {
        *self.0.lock().unwrap() = None;
    }

    pub(crate) fn missing(&self) -> Option<ClockTime> {
        let attempt = self.0.lock().unwrap();
        attempt.as_ref().filter(|a| a.missing)?.target
    }

    /// Returns how far before the target this seek should start reading.
    fn on_seek(&self, seq: gst::Seqnum, target: ClockTime) -> Option<ClockTime> {
        let mut attempt = self.0.lock().unwrap();
        let attempt = attempt
            .as_mut()
            .filter(|a| a.target.is_none_or(|expected| expected == target))?;
        // The transport may reassert a request when a stale completion
        // races submission. Keep the same retry budget across both.
        if attempt.failed.is_some_and(|failed| seq <= failed)
            || attempt.seq.is_some_and(|old| seq <= old)
        {
            return None;
        }
        attempt.target = Some(target);
        attempt.seq = Some(seq);
        attempt.missing = false;
        attempt.preroll.distance()
    }

    fn active<T>(&self, seq: gst::Seqnum, f: impl FnOnce(&mut Attempt) -> T) -> Option<T> {
        let mut attempt = self.0.lock().unwrap();
        attempt.as_mut().filter(|a| a.seq == Some(seq)).map(f)
    }

    pub(super) fn rejected(&self, seq: gst::Seqnum) {
        match self.0.lock().unwrap().as_mut() {
            Some(attempt) if attempt.seq == Some(seq) => attempt.missing = true,
            Some(attempt) if attempt.seq.is_none() && attempt.failed.is_none() => {
                attempt.unwatched = true;
            }
            _ => {}
        }
    }

    /// The seek may have missed its picture, but cannot be repeated from an
    /// earlier start in this container.
    pub(crate) fn unsupported(&self) -> bool {
        let attempt = self.0.lock().unwrap();
        attempt.as_ref().is_some_and(|attempt| attempt.unwatched)
    }

    /// An intra picture before the target could not be verified.
    pub(super) fn saw_unmarked(&self, seq: gst::Seqnum) {
        self.active(seq, |attempt| {
            if let Preroll::Earlier(step) = attempt.preroll {
                attempt.unmarked.get_or_insert(step);
            }
        });
    }

    pub(super) fn fallback(&self, seq: gst::Seqnum) -> Fallback {
        self.active(seq, |attempt| match attempt.preroll {
            Preroll::Unmarked(_) => Fallback::Now,
            _ if attempt.next().is_some() => Fallback::Never,
            _ => Fallback::Count,
        })
        .unwrap_or(Fallback::Count)
    }

    pub fn retry(&self, target: ClockTime) -> bool {
        let mut attempt = self.0.lock().unwrap();
        let Some(attempt) = attempt
            .as_mut()
            .filter(|a| a.missing && a.target == Some(target))
        else {
            return false;
        };
        let Some(next) = attempt.next() else {
            return false;
        };
        attempt.preroll = next;
        attempt.failed = attempt.seq.take();
        attempt.missing = false;
        true
    }
}

pub(super) enum Source {
    Flv,
    Matroska(SeekRecovery),
    Transport(SeekRecovery),
    Program(SeekRecovery),
}

pub(super) fn watch(demux: &gst::Element, source: Source) {
    let source = Arc::new(source);
    let clip = Arc::new(Mutex::new(None));
    demux.connect_pad_added(move |element, pad| {
        // In push mode the byte source or adaptive streaming element owns
        // seeking. Do not change how it handles segments or byte ranges.
        if matches!(*source, Source::Transport(_) | Source::Program(_))
            && !element
                .static_pad("sink")
                .is_some_and(|p| p.mode() == gst::PadMode::Pull)
        {
            return;
        }
        let clip = clip.clone();
        let source = source.clone();
        pad.add_probe(
            gst::PadProbeType::EVENT_UPSTREAM | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                if let Some(event) = info.event_mut() {
                    adjust(&mut clip.lock().unwrap(), &source, event);
                }
                gst::PadProbeReturn::Ok
            },
        );
    });
}

struct Clip {
    seq: gst::Seqnum,
    target: ClockTime,
    preroll: Option<ClockTime>,
    started: bool,
}

fn adjust(clip: &mut Option<Clip>, source: &Source, event: &mut gst::Event) {
    let segment = match event.view() {
        gst::EventView::Seek(seek) => {
            let seq = seek.seqnum();
            if clip.as_ref().is_some_and(|c| seq < c.seq) {
                return;
            }
            let Some(target) = destination(seek) else {
                *clip = None;
                return;
            };
            let (rate, mut flags, _, _, stop_type, stop) = seek.get();
            // Audio and video may forward duplicate copies of the same event.
            // Use the same read position for both, even after receiving data.
            if clip.as_ref().is_none_or(|c| c.seq != seq) {
                let preroll = match source {
                    Source::Flv => None,
                    Source::Matroska(policy) | Source::Transport(policy) => {
                        policy.on_seek(seq, target)
                    }
                    Source::Program(policy) => {
                        Some(policy.on_seek(seq, target).unwrap_or(PROGRAM_PREROLL))
                    }
                };
                if preroll.is_none()
                    && (flags.contains(gst::SeekFlags::KEY_UNIT)
                        || matches!(source, Source::Matroska(_)))
                {
                    *clip = None;
                    return;
                }
                *clip = Some(Clip {
                    seq,
                    target,
                    preroll,
                    started: false,
                });
            }
            let active = clip.as_ref().unwrap();
            if matches!(source, Source::Flv) || active.target != target {
                return;
            }
            // tsdemux samples a single packet at each backward scan position,
            // missing whole GOPs. Use its normal PCR lookup and clip output to
            // the requested time. Only a failed attempt reads earlier.
            flags.remove(gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE);
            flags.set(
                gst::SeekFlags::ACCURATE,
                matches!(source, Source::Matroska(_) | Source::Program(_)),
            );
            let start = target.saturating_sub(active.preroll.unwrap_or_default());
            *event =
                gst::event::Seek::builder(rate, flags, gst::SeekType::Set, start, stop_type, stop)
                    .seqnum(seq)
                    .running_time_offset(event.running_time_offset())
                    .build();
            return;
        }
        gst::EventView::Segment(segment) => segment,
        _ => return,
    };
    let Some(active) = clip.as_mut().filter(|c| c.seq == segment.seqnum()) else {
        return;
    };
    let Some(native) = segment.segment().downcast_ref::<ClockTime>() else {
        return;
    };
    // FLV may correct its timestamp after the first keyframe. Decide once
    // for all tracks whether the landing is close enough to keep.
    if matches!(source, Source::Flv)
        && !active.started
        && native
            .time()
            .is_none_or(|t| active.target.saturating_sub(t) > PREROLL[0])
    {
        *clip = None;
        return;
    }
    active.started = true;
    // tsdemux creates a fresh segment without RESET after a plain seek.
    // Match its sequence number above, not the flag, for that case.
    if let Some(clipped) = clip_start(
        native,
        active.target,
        matches!(source, Source::Transport(_)),
    ) {
        *event = gst::event::Segment::builder(&clipped)
            .seqnum(active.seq)
            .running_time_offset(event.running_time_offset())
            .build();
    }
}

// Only normal forward seeks and our snap-before previews are eligible.
// GstPlay adds TRICKMODE at non-unit rates. It does not request keyframes
// only. Reverse steps and bounded segments have separate semantics.
fn destination(seek: &gst::event::Seek) -> Option<ClockTime> {
    let (
        rate,
        flags,
        gst::SeekType::Set,
        gst::GenericFormattedValue::Time(start),
        _,
        gst::GenericFormattedValue::Time(None),
    ) = seek.get()
    else {
        return None;
    };
    let allowed = gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE | gst::SeekFlags::TRICKMODE;
    let preview = gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE;
    start.filter(|t| {
        !t.is_zero()
            && rate > 0.0
            && flags.contains(gst::SeekFlags::FLUSH)
            && (allowed.contains(flags) || flags == preview)
    })
}

fn clip_start(
    segment: &gst::FormattedSegment<ClockTime>,
    target: ClockTime,
    transport: bool,
) -> Option<gst::FormattedSegment<ClockTime>> {
    if (!transport && !segment.flags().contains(gst::SegmentFlags::RESET))
        || segment.rate() <= 0.0
        || segment.applied_rate() != 1.0
        || segment.offset() != Some(ClockTime::ZERO)
        || segment.time()? >= target
    {
        return None;
    }
    let start = segment.start()?.checked_add(target - segment.time()?)?;
    if segment.stop().is_some_and(|stop| start >= stop) {
        return None;
    }
    let mut clipped = segment.clone();
    clipped.set_start(start);
    clipped.set_time(target);
    clipped.set_position(start);
    Some(clipped)
}
