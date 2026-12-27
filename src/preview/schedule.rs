// SPDX-License-Identifier: GPL-3.0-or-later
//! Picture selection for one seek bar. Time enters as data. GTK only needs
//! the next deadline and the change to make to the picture.

use super::{MAX_WIDTH, Orientation, Precision, PreviewDecoder, PreviewFrame};
use gstreamer as gst;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

// Sample hover input before submitting work. Updating the queued target
// does not cancel a decode that is about to finish.
const REFRESH_INTERVAL: Duration = Duration::from_millis(40);
// Keep fine moves accurate. Use the previous hover granularity (250 ms)
// only to decide when keyframes are useful, never as a cache key.
const MIN_KEYFRAME_MOVE_NS: u64 = 250_000_000;
const QUIET_INTERVAL: Duration = Duration::from_millis(25);
const MAX_DISTANT_HOLD: Duration = Duration::from_millis(500);
// At most 1.37 MiB of packed RGBA pixels per window.
const CACHE_SIZE: usize = 16;
const EXACT_TIMEOUT: Duration = Duration::from_secs(2);
const HALF_IMAGE_WIDTH: f64 = MAX_WIDTH as f64 / 2.0;

/// Nonblocking commands for the single thumbnail worker.
pub(crate) trait Decoder {
    fn request(&self, uri: String, position: gst::ClockTime, precision: Precision) -> u64;
    fn try_recv(&self) -> Option<PreviewFrame>;
    fn set_orientation(&self, orientation: Option<Orientation>);
    fn cancel(&self);
    fn reset(&self);
}

#[derive(Clone)]
struct Target {
    uri: String,
    position: u64,
    x: f64,
    at: Instant,
}

impl Target {
    // None means the current exact seek is still useful. Let it finish
    // while the pointer stays nearby, but never postpone a stationary target.
    fn next_seek(&self, previous: &Self, decoding: bool, now: Instant) -> Option<Precision> {
        if self.uri != previous.uri || now.duration_since(self.at) >= QUIET_INTERVAL {
            return Some(Precision::Exact);
        }
        if decoding && (self.x - previous.x).abs() < MAX_WIDTH as f64 / 4.0 {
            return None;
        }
        if self.position.abs_diff(previous.position) < MIN_KEYFRAME_MOVE_NS {
            return Some(Precision::Exact);
        }
        Some(Precision::Keyframe {
            from: gst::ClockTime::from_nseconds(previous.position),
        })
    }

    fn matches(&self, other: &Self) -> bool {
        self.uri == other.uri && self.position == other.position
    }
}

/// A change to apply after releasing the preview session.
#[derive(Debug, PartialEq)]
pub(crate) enum Picture<Image> {
    Keep,
    Hide,
    Show(f64, Image),
}

enum Seek {
    Exact { id: u64, expires: Instant },
    Keyframe { id: u64 },
    Approximate,
    Settled,
}

impl Seek {
    fn request_id(&self) -> Option<u64> {
        match *self {
            Self::Exact { id, .. } | Self::Keyframe { id } => Some(id),
            Self::Approximate | Self::Settled => None,
        }
    }

    fn needs_refinement(&self) -> bool {
        matches!(self, Self::Keyframe { .. } | Self::Approximate)
    }
}

struct Hover {
    target: Target,
    seek: Seek,
    sample_at: Instant,
    pending: Option<Target>,
}

impl Hover {
    fn expires(&self) -> Option<Instant> {
        match self.seek {
            Seek::Exact { expires, .. } => Some(expires),
            _ => None,
        }
    }

    // An exact seek needs a sampling tick only when the pointer moves
    // again. A keyframe always needs one, even if no picture arrives.
    fn sampling(&self) -> bool {
        self.pending.is_some() || self.seek.needs_refinement()
    }

    fn deadline(&self) -> Option<Instant> {
        match (self.sampling(), self.expires()) {
            (true, Some(expires)) => Some(expires.min(self.sample_at)),
            (true, None) => Some(self.sample_at),
            (false, expires) => expires,
        }
    }
}

/// An invalidation of the main paintable belongs to this particular capture.
/// Automatic resume changes the transport revision without replacing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Capture {
    serial: u64,
    pub(crate) position: u64,
}

struct Click {
    capture: Capture,
    revision: u64,
    paint: Paint,
}

#[derive(PartialEq, Eq)]
enum Paint {
    Waiting,
    Queued,
    Finished,
}

#[derive(Default)]
enum Source {
    #[default]
    Labels,
    Hover(Hover),
    Click(Click),
}

/// One owner for both sources of seek-bar pictures. Only exact worker
/// pictures enter the cache. Image is a cheap handle to a rendered texture.
pub(crate) struct Schedule<Image, D = PreviewDecoder> {
    decoder: D,
    source: Source,
    cursor: Option<f64>,
    displayed: Option<(f64, Instant)>,
    cache: VecDeque<(Target, Image)>,
    capture_serial: u64,
}

impl<Image, D: Default> Default for Schedule<Image, D> {
    fn default() -> Self {
        Self {
            decoder: D::default(),
            source: Source::Labels,
            cursor: None,
            displayed: None,
            cache: VecDeque::new(),
            capture_serial: 0,
        }
    }
}

impl<Image> Schedule<Image> {
    pub(crate) fn notifications(&self) -> async_channel::Receiver<()> {
        self.decoder.result_notifications()
    }
}

impl<Image: Clone, D: Decoder> Schedule<Image, D> {
    pub(crate) fn cursor(&self) -> Option<f64> {
        self.cursor
    }

    pub(crate) fn displayed(&mut self, x: f64, now: Instant) {
        self.displayed = Some((x, now));
    }

    /// Move the overlay immediately. A label-only update during a drag can
    /// still follow a click, but must never start a second decoder.
    pub(crate) fn point(
        &mut self,
        x: f64,
        position: u64,
        uri: Option<String>,
        now: Instant,
    ) -> (bool, Picture<Image>) {
        let previous = self.cursor;
        let moved = previous.map(f64::round) != Some(x.round());
        if moved {
            self.cursor = Some(x);
        }
        let Some(uri) = uri else {
            let picture = if matches!(self.source, Source::Hover(_)) {
                self.clear_image()
            } else {
                Picture::Keep
            };
            return (moved, picture);
        };
        let target = Target {
            uri,
            position,
            x,
            at: now,
        };
        let jumped = previous.is_some_and(|old| (x - old).abs() > HALF_IMAGE_WIDTH);
        (moved, self.hover(target, jumped))
    }

    fn hover(&mut self, target: Target, jumped: bool) -> Picture<Image> {
        let now = target.at;
        let x = target.x;
        if let Some((_, image)) = self.cache.iter().find(|(old, _)| old.matches(&target)) {
            let image = image.clone();
            self.clear_image();
            self.source = Source::Hover(Hover {
                target,
                seek: Seek::Settled,
                sample_at: now,
                pending: None,
            });
            return Picture::Show(x, image);
        }

        // Carry the picture through adjacent samples, but never across a
        // jump or far from its original location for more than half a second.
        let distant = self.displayed.is_some_and(|(old, since)| {
            (x - old).abs() > HALF_IMAGE_WIDTH && now.duration_since(since) > MAX_DISTANT_HOLD
        });
        let picture = if jumped || distant || matches!(self.source, Source::Click(_)) {
            self.displayed = None;
            Picture::Hide
        } else {
            Picture::Keep
        };
        if !jumped && let Source::Hover(hover) = &mut self.source {
            if hover.target.matches(&target) {
                hover.pending = None;
                return picture;
            }
            // Pointer delivery can run before an overdue tick. Keep sampling
            // on that tick with the latest point, even under main-loop load.
            if now < hover.sample_at || hover.sampling() {
                hover.pending = Some(target);
                return picture;
            }
        }
        self.submit(target, Precision::Exact, now);
        picture
    }

    fn submit(&mut self, target: Target, precision: Precision, now: Instant) {
        let id = self.decoder.request(
            target.uri.clone(),
            gst::ClockTime::from_nseconds(target.position),
            precision,
        );
        let (seek, delay) = match precision {
            Precision::Exact => (
                Seek::Exact {
                    id,
                    expires: now + EXACT_TIMEOUT,
                },
                REFRESH_INTERVAL,
            ),
            Precision::Keyframe { .. } => (
                Seek::Keyframe { id },
                REFRESH_INTERVAL
                    .saturating_sub(now.duration_since(target.at))
                    .max(QUIET_INTERVAL),
            ),
        };
        self.source = Source::Hover(Hover {
            target,
            seek,
            sample_at: now + delay,
            pending: None,
        });
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        match &self.source {
            Source::Hover(hover) => hover.deadline(),
            _ => None,
        }
    }

    pub(crate) fn wake(&mut self, now: Instant) -> Picture<Image> {
        let Source::Hover(hover) = &mut self.source else {
            return Picture::Keep;
        };
        if hover.expires().is_some_and(|until| now >= until) {
            // The timeout belongs to the submitted seek. Preserve the newer
            // pointer sample even when the main loop missed a sampling tick.
            if let Some(target) = hover.pending.take() {
                self.submit(target, Precision::Exact, now);
                self.displayed = None;
                return Picture::Hide;
            }
            return self.clear_image();
        }
        if now < hover.sample_at {
            return Picture::Keep;
        }
        if let Some(next) = hover.pending.take() {
            let decoding = matches!(hover.seek, Seek::Exact { .. });
            let Some(precision) = next.next_seek(&hover.target, decoding, now) else {
                hover.pending = Some(next);
                hover.sample_at = now + REFRESH_INTERVAL;
                return Picture::Keep;
            };
            self.submit(next, precision, now);
        } else if hover.seek.needs_refinement() {
            let target = hover.target.clone();
            self.submit(target, Precision::Exact, now);
        }
        Picture::Keep
    }

    /// A notification can outlive the result it announced. Check before
    /// allocating a texture and release the borrow for the allocation.
    pub(crate) fn receive(&self) -> Option<PreviewFrame> {
        let frame = self.decoder.try_recv()?;
        let Source::Hover(hover) = &self.source else {
            return None;
        };
        let target = &hover.target;
        if hover.seek.request_id() != Some(frame.request_id)
            || frame.uri != target.uri
            || frame.position.nseconds() != target.position
            || !frame.is_packed()
        {
            return None;
        }
        Some(frame)
    }

    pub(crate) fn decoded(&mut self, id: u64, image: Image) -> Picture<Image> {
        let Source::Hover(hover) = &mut self.source else {
            return Picture::Keep;
        };
        if hover.seek.request_id() != Some(id) {
            return Picture::Keep;
        }
        let target = &hover.target;
        if matches!(hover.seek, Seek::Exact { .. }) {
            hover.seek = Seek::Settled;
            if self.cache.len() == CACHE_SIZE {
                self.cache.pop_front();
            }
            self.cache.push_back((target.clone(), image.clone()));
        } else {
            hover.seek = Seek::Approximate;
        }
        if self
            .cursor
            .is_some_and(|x| (x - target.x).abs() <= HALF_IMAGE_WIDTH)
        {
            Picture::Show(target.x, image)
        } else {
            Picture::Keep
        }
    }

    pub(crate) fn clear_image(&mut self) -> Picture<Image> {
        if let Source::Hover(hover) = &self.source
            && hover.seek.request_id().is_some()
        {
            self.decoder.cancel();
        }
        self.source = Source::Labels;
        self.displayed = None;
        Picture::Hide
    }

    pub(crate) fn leave(&mut self) -> bool {
        self.clear_image();
        self.cursor.take().is_some()
    }

    /// A new open ends the lifetime of both the cache and the warm playbin.
    pub(crate) fn reopen(&mut self) -> bool {
        self.decoder.reset();
        self.cache.clear();
        self.source = Source::Labels;
        self.displayed = None;
        self.cursor.take().is_some()
    }

    pub(crate) fn rotate(
        &mut self,
        orientation: Option<Orientation>,
        now: Instant,
    ) -> Picture<Image> {
        self.decoder.set_orientation(orientation);
        self.cache.clear();
        self.displayed = None;
        match std::mem::take(&mut self.source) {
            Source::Hover(hover) => {
                let target = hover.pending.unwrap_or(hover.target);
                self.submit(target, Precision::Exact, now);
            }
            Source::Click(click) => {
                self.follow_click(click.capture.position, click.revision);
            }
            Source::Labels => {}
        }
        Picture::Hide
    }

    pub(crate) fn follow_click(&mut self, position: u64, revision: u64) -> Option<f64> {
        let x = self.cursor?;
        self.clear_image();
        self.capture_serial = self.capture_serial.wrapping_add(1);
        self.source = Source::Click(Click {
            capture: Capture {
                serial: self.capture_serial,
                position,
            },
            revision,
            paint: Paint::Waiting,
        });
        Some(x)
    }

    /// Layout can synthesize motion while playback moves the slider.
    pub(crate) fn clicked_position(
        &mut self,
        x: f64,
        revision: u64,
    ) -> (Option<u64>, Picture<Image>) {
        let Source::Click(click) = &self.source else {
            return (None, Picture::Keep);
        };
        if click.revision == revision && self.cursor.map(f64::round) == Some(x.round()) {
            (Some(click.capture.position), Picture::Keep)
        } else {
            (None, self.clear_image())
        }
    }

    pub(crate) fn resumed(&mut self, previous: u64, revision: u64) {
        if let Source::Click(click) = &mut self.source
            && click.revision == previous
        {
            click.revision = revision;
        }
    }

    /// Several invalidations can precede the same idle. Reserve the capture
    /// before scheduling it so only one callback snapshots this paintable.
    pub(crate) fn reserve_frame(&mut self, revision: u64) -> Option<Capture> {
        let Source::Click(click) = &mut self.source else {
            return None;
        };
        if click.revision != revision || click.paint != Paint::Waiting {
            return None;
        }
        click.paint = Paint::Queued;
        Some(click.capture)
    }

    pub(crate) fn queued_frame(&self, revision: u64) -> Option<Capture> {
        let Source::Click(click) = &self.source else {
            return None;
        };
        (click.revision == revision && click.paint == Paint::Queued).then_some(click.capture)
    }

    /// Check again after snapshotting the main paintable. An unrelated frame
    /// ends the wait unless a step can still deliver the requested picture.
    pub(crate) fn captured(
        &mut self,
        capture: Capture,
        revision: u64,
        matches: bool,
        stepping: bool,
    ) -> Option<f64> {
        let Source::Click(click) = &mut self.source else {
            return None;
        };
        if click.capture != capture || click.revision != revision || click.paint != Paint::Queued {
            return None;
        }
        click.paint = if !matches && stepping {
            Paint::Waiting
        } else {
            Paint::Finished
        };
        self.cursor.filter(|_| matches)
    }
}
