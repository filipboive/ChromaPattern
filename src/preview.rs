// SPDX-License-Identifier: GPL-3.0-or-later
//! Seek-bar pictures. The schedule on the GTK thread chooses between the
//! main paintable, a cached image and a fresh thumbnail.
//!
//! A dedicated worker reuses one playbin across hovers of the same open
//! video, seeks accurately on settled requests, and tears the pipeline down
//! after a short idle period. The sink fits square-pixel RGBA frames inside
//! the preview bounds, preserving the video's display aspect.

use std::{
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::player::{SeekRecovery, VideoPipeline, is_local_file, protect_video_decoders};
use gst::prelude::*;
use gst_video::VideoOrientationMethod as Orientation;
use gstreamer as gst;
use gstreamer_video as gst_video;

mod schedule;

use schedule::Decoder;
pub(crate) use schedule::{Capture, Picture, Schedule};

pub const MAX_WIDTH: i32 = 200;
pub const MAX_HEIGHT: i32 = 112;
// Decoding ten seconds of 4K video can take over a second. A newer request
// ends the wait early. Stay below the schedule's two-second timeout.
const SAMPLE_WAIT: Duration = Duration::from_millis(1800);
const PREROLL_SLICE: Duration = Duration::from_millis(40);
const IDLE_TEARDOWN: Duration = Duration::from_secs(4);

#[derive(Clone, Debug)]
pub struct PreviewFrame {
    /// Monotonic identity of the request which produced this frame.
    pub request_id: u64,
    /// Exact URI provided by the playback side (including document portal URIs).
    pub uri: String,
    /// Timestamp requested by the playback side.
    pub position: gst::ClockTime,
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA pixels suitable for `gdk::MemoryTexture`.
    pub rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Precision {
    Exact,
    /// Prefer a keyframe. A recovered picture must still fall between
    /// successive pointer samples.
    Keyframe {
        from: gst::ClockTime,
    },
}

struct Request {
    precision: Precision,
    id: u64,
    uri: String,
    position: gst::ClockTime,
}

#[derive(Default)]
struct Queue {
    pending: Option<Request>,
    orientation: Option<Orientation>,
    reset_pipeline: bool,
    stopping: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    latest_id: AtomicU64,
    result: Mutex<Option<PreviewFrame>>,
    result_ready: async_channel::Sender<()>,
    worker_started: std::sync::atomic::AtomicBool,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn result(&self) -> MutexGuard<'_, Option<PreviewFrame>> {
        self.result.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Replace queued work, interrupt an active pull and retire any unread
    // picture together. Only the sender takes both locks, always in this
    // order. The worker can check for interruption without taking either.
    fn replace(&self, change: impl FnOnce(&mut Queue, u64)) -> u64 {
        let mut queue = self.queue();
        let mut result = self.result();
        let id = self
            .latest_id
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        queue.pending = None;
        *result = None;
        change(&mut queue, id);
        self.wake.notify_one();
        id
    }

    fn current(&self, id: u64) -> bool {
        id == self.latest_id.load(Ordering::Acquire)
    }
}

/// Nonblocking handle to the background preview worker.
///
/// The main thread receives notifications and takes the latest available
/// frame without waiting for GStreamer.
pub struct PreviewDecoder {
    shared: Arc<Shared>,
    result_ready: async_channel::Receiver<()>,
}

impl PreviewDecoder {
    fn new() -> Self {
        let (result_ready, result_receiver) = async_channel::bounded(1);
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            latest_id: AtomicU64::new(0),
            result: Mutex::new(None),
            result_ready,
            worker_started: std::sync::atomic::AtomicBool::new(false),
        });
        Self {
            shared,
            result_ready: result_receiver,
        }
    }

    fn ensure_worker(&self) {
        if self
            .shared
            .worker_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let worker_shared = self.shared.clone();
        if thread::Builder::new()
            .name("showtime-preview".into())
            .spawn(move || worker(worker_shared))
            .is_err()
        {
            // A later hover request can retry; never panic on a UI interaction.
            self.shared.worker_started.store(false, Ordering::Release);
        }
    }

    fn result_notifications(&self) -> async_channel::Receiver<()> {
        self.result_ready.clone()
    }
}

impl Decoder for PreviewDecoder {
    /// Queue the newest hover position. Replaces any request not yet started.
    /// Returns a request identity for rejecting stale UI results.
    fn request(&self, uri: String, position: gst::ClockTime, precision: Precision) -> u64 {
        let id = enqueue_request(&self.shared, uri, position, precision);
        self.ensure_worker();
        id
    }

    fn try_recv(&self) -> Option<PreviewFrame> {
        self.shared.result().take()
    }

    fn set_orientation(&self, orientation: Option<Orientation>) {
        self.shared
            .replace(|queue, _| queue.orientation = orientation);
    }

    /// Invalidate in-flight results and clear queued work.
    fn cancel(&self) {
        cancel_request(&self.shared, false);
    }

    /// A new open can refer to different content at the same URI.
    /// Release the previous playbin on the worker before the next hover.
    fn reset(&self) {
        cancel_request(&self.shared, true);
    }
}

impl Default for PreviewDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PreviewDecoder {
    fn drop(&mut self) {
        self.shared.result_ready.close();
        self.shared.replace(|queue, _| queue.stopping = true);
    }
}

fn enqueue_request(
    shared: &Shared,
    uri: String,
    position: gst::ClockTime,
    precision: Precision,
) -> u64 {
    shared.replace(|queue, id| {
        queue.pending = Some(Request {
            id,
            uri,
            position,
            precision,
        });
    })
}

fn cancel_request(shared: &Shared, reset_pipeline: bool) {
    // Cancellation and later hovers cannot revoke an outstanding reopen.
    shared.replace(|queue, _| queue.reset_pipeline |= reset_pipeline);
}

fn publish_if_latest(shared: &Shared, frame: PreviewFrame) {
    let mut result = shared.result();
    if shared.current(frame.request_id) {
        *result = Some(frame);
        drop(result);
        let _ = shared.result_ready.try_send(());
    }
}

struct PreviewPipeline {
    uri: String,
    playbin: gst::Element,
    sink: gst::Element,
    recovery: SeekRecovery,
}

fn worker(shared: Arc<Shared>) {
    loop {
        let mut pipeline = None;
        let mut expires = None;
        while let Some(request) = take_request(&shared, expires) {
            if shared.current(request.id) {
                expires = serve_request(&mut pipeline, &request, &shared);
            }
        }
        destroy_pipeline(&mut pipeline);
        if shared.queue().stopping {
            return;
        }
    }
}

/// Return the deadline for reusing this input. Without a pipeline the worker
/// can sleep indefinitely. A pending preroll gets no idle time at all.
fn serve_request(
    pipeline: &mut Option<PreviewPipeline>,
    request: &Request,
    shared: &Shared,
) -> Option<Instant> {
    let expires = Instant::now() + IDLE_TEARDOWN;
    // An error posted between requests is only visible on the bus, so check it
    // before reusing the pipeline. Anything else requires a fresh pipeline.
    let reusable = pipeline
        .as_ref()
        .is_some_and(|p| p.uri == request.uri && !drain_bus(&p.playbin));
    if !reusable {
        destroy_pipeline(pipeline);
        // Tearing down the previous decoder can itself be slow.
        if !shared.current(request.id) {
            return None;
        }
        *pipeline = create_pipeline(&request.uri);
    }
    let active = pipeline.as_ref()?;
    let (frame, broken) = decode(active, request, &shared.latest_id);
    let abandoned = frame.is_none() && active.playbin.pending_state() == gst::State::Paused;
    if let Some(frame) = frame
        && shared.current(request.id)
    {
        let manual = shared.queue().orientation;
        let orientation = video_orientation(&active.sink, manual);
        publish_if_latest(shared, frame.oriented(orientation));
    }
    if broken || (abandoned && shared.queue().pending.is_none()) {
        destroy_pipeline(pipeline);
        None
    } else if abandoned {
        // A queued seek will flush the abandoned pull. If the user cancels
        // that seek before we take it, close the input without waiting.
        Some(Instant::now())
    } else {
        // Keep completed pulls warm even for an out-of-range keyframe.
        Some(expires)
    }
}

fn take_request(shared: &Shared, expires: Option<Instant>) -> Option<Request> {
    let mut queue = shared.queue();
    loop {
        // A new request may already be pending. Leave it queued until the
        // worker has closed the old input, even if the URI is unchanged.
        if queue.stopping || std::mem::take(&mut queue.reset_pipeline) {
            return None;
        }
        if let Some(request) = queue.pending.take() {
            return Some(request);
        }
        if let Some(expires) = expires {
            let wait = expires.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                return None;
            }
            let (next, _) = shared
                .wake
                .wait_timeout(queue, wait)
                .unwrap_or_else(|e| e.into_inner());
            queue = next;
        } else {
            queue = shared.wake.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn create_pipeline(uri: &str) -> Option<PreviewPipeline> {
    let playbin = gst::ElementFactory::make("playbin").build().ok()?;
    let recovery = protect_video_decoders(&playbin, VideoPipeline::Thumbnail);
    // Keep conversion and scaling in one element. playbin wraps custom video
    // sinks with its own converter/scaler; separate elements here made it
    // negotiate another upstream scale and pass invalid padding into our sink.
    let (bin, sink) = create_video_sink()?;

    let fakesink = gst::ElementFactory::make("fakesink").build().ok()?;
    fakesink.set_property("sync", false);
    playbin.set_property("video-sink", &bin);
    playbin.set_property("audio-sink", &fakesink);
    // GstPlayFlags::VIDEO. This prevents audio and subtitle stream selection
    // in playbin altogether; dedicated fakesinks are also installed as guards.
    playbin.set_property_from_str("flags", "video");
    if playbin.find_property("text-sink").is_some() {
        let text_sink = gst::ElementFactory::make("fakesink").build().ok()?;
        text_sink.set_property("sync", false);
        playbin.set_property("text-sink", &text_sink);
    }
    playbin.set_property("mute", true);
    playbin.set_property("uri", uri);

    let bus = playbin.bus()?;
    if playbin.set_state(gst::State::Paused).is_err() {
        let _ = playbin.set_state(gst::State::Null);
        return None;
    }
    // Best-effort wait for preroll or an error. The seek/sample path below
    // determines whether this URI can produce a preview; a timeout here is not
    // treated as validation failure. Keep the wait bounded for remote sources.
    if let Some(message) = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(2),
        &[gst::MessageType::AsyncDone, gst::MessageType::Error],
    ) && let gst::MessageView::Error(error) = message.view()
    {
        eprintln!("Preview pipeline failed: {}", error.error());
        let _ = playbin.set_state(gst::State::Null);
        return None;
    }
    Some(PreviewPipeline {
        uri: uri.to_owned(),
        playbin,
        sink,
        recovery,
    })
}

fn create_video_sink() -> Option<(gst::Bin, gst::Element)> {
    let convert_scale = gst::ElementFactory::make("videoconvertscale")
        .build()
        .ok()?;
    // With both dimensions negotiable, videoconvertscale fits the input's
    // display aspect into the bounds. Avoid adding a border for rounding.
    convert_scale.set_property("add-borders", false);
    let capsfilter = gst::ElementFactory::make("capsfilter").build().ok()?;
    let sink = gst::ElementFactory::make("appsink").build().ok()?;
    let bin = gst::Bin::new();
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "RGBA")
        .field("width", gst::IntRange::new(1, MAX_WIDTH))
        .field("height", gst::IntRange::new(1, MAX_HEIGHT))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    capsfilter.set_property("caps", &caps);
    sink.set_property("caps", &caps);
    sink.set_property("sync", false);
    sink.set_property_from_str("max-buffers", "1");
    sink.set_property("drop", true);
    if sink.find_property("wait-on-eos").is_some() {
        sink.set_property("wait-on-eos", false);
    }

    bin.add_many([&convert_scale, &capsfilter, &sink]).ok()?;
    gst::Element::link_many([&convert_scale, &capsfilter, &sink]).ok()?;
    let sink_pad = convert_scale.static_pad("sink")?;
    bin.add_pad(&gst::GhostPad::with_target(&sink_pad).ok()?)
        .ok()?;
    Some((bin, sink))
}

/// Seeks to the request, pulls one frame and drains the bus whatever the
/// outcome. The flag is true when the bus reported an error, meaning the caller
/// must discard this pipeline.
fn decode(
    pipeline: &PreviewPipeline,
    request: &Request,
    latest_id: &AtomicU64,
) -> (Option<PreviewFrame>, bool) {
    let frame = seek_and_pull(pipeline, request, latest_id);
    (frame, drain_bus(&pipeline.playbin))
}

/// Pops every queued bus message so that flushing seeks cannot accumulate.
/// Returns true if one of them was an error.
fn drain_bus(playbin: &gst::Element) -> bool {
    let Some(bus) = playbin.bus() else {
        return false;
    };
    let mut failed = false;
    while let Some(message) = bus.pop() {
        if let gst::MessageView::Error(error) = message.view() {
            eprintln!("Preview pipeline failed: {}", error.error());
            failed = true;
        }
    }
    failed
}

fn seek_and_pull(
    pipeline: &PreviewPipeline,
    request: &Request,
    latest_id: &AtomicU64,
) -> Option<PreviewFrame> {
    let current = || request.id == latest_id.load(Ordering::Acquire);
    if !current() {
        return None;
    }
    let position = request.position;
    // Round down from the later of the two positions in either direction.
    // A sparse keyframe may predate both, so verify the decoded stream time.
    let (at, flags) = match request.precision {
        Precision::Exact => (position, gst::SeekFlags::ACCURATE),
        Precision::Keyframe { from } => (
            position.max(from),
            gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE,
        ),
    };
    let recovery = is_local_file(&pipeline.uri).then_some(&pipeline.recovery);
    if let Some(policy) = recovery {
        policy.begin(at);
    }
    let seek = || {
        pipeline
            .playbin
            .seek_simple(gst::SeekFlags::FLUSH | flags, at)
            .ok()
    };
    seek()?;
    enum Preroll {
        Frame(gst::Sample),
        Retry,
    }
    let deadline = Instant::now() + SAMPLE_WAIT;
    loop {
        let sample = wait_for_preroll(
            deadline,
            current,
            |slice| {
                let sample = pipeline.sink.emit_by_name::<Option<gst::Sample>>(
                    "try-pull-preroll",
                    &[&gst::ClockTime::from_nseconds(slice.as_nanos() as u64)],
                );
                // A dropped reference near EOF can leave no sample at all.
                // An ordinary empty pull must keep waiting for delayed preroll.
                if let Some(sample) = sample {
                    return Some(Preroll::Frame(sample));
                }
                if let Some(policy) = recovery
                    && pipeline.sink.property::<bool>("eos")
                    && policy.retry(at)
                {
                    return Some(Preroll::Retry);
                }
                None
            },
            Instant::now,
            thread::sleep,
        )?;
        if let Preroll::Frame(sample) = sample {
            let buffer = sample.buffer()?;
            let actual = sample_time(&sample);
            match request.precision {
                Precision::Keyframe { from } if !(position.min(from)..=at).contains(&actual?) => {
                    if !recovery?.retry(at) {
                        return None;
                    }
                }
                // Allow frame rounding but never cache a later scene as the target.
                Precision::Exact if overshoots(position, actual, buffer.duration()) => {
                    if !recovery?.retry(at) {
                        return None;
                    }
                }
                _ => return copy_sample(&sample, request),
            }
        }
        // Retry only this still-current seek, within its original deadline.
        if !current() || Instant::now() >= deadline {
            return None;
        }
        seek()?;
    }
}

fn sample_time(sample: &gst::SampleRef) -> Option<gst::ClockTime> {
    sample
        .segment()?
        .downcast_ref::<gst::ClockTime>()?
        .to_stream_time(sample.buffer()?.pts())
}

fn overshoots(
    position: gst::ClockTime,
    actual: Option<gst::ClockTime>,
    duration: Option<gst::ClockTime>,
) -> bool {
    actual.is_some_and(|pts| pts.saturating_sub(position) > duration.unwrap_or_default())
}

fn wait_for_preroll<T>(
    deadline: Instant,
    current: impl Fn() -> bool,
    mut pull: impl FnMut(Duration) -> Option<T>,
    now: impl Fn() -> Instant,
    sleep: impl Fn(Duration),
) -> Option<T> {
    while current() {
        let start = now();
        let slice = deadline.saturating_duration_since(start).min(PREROLL_SLICE);
        if slice.is_zero() {
            break;
        }
        if let Some(sample) = pull(slice) {
            return Some(sample);
        }
        // At EOF appsink can return empty immediately. Pace retries on the
        // worker without adding a second wait to a full pull timeout.
        let remaining = (start + slice).saturating_duration_since(now());
        if !remaining.is_zero() && current() {
            sleep(remaining);
        }
    }
    None
}

/// Read the tags on the decoded video pad. A bus tag can belong to
/// another stream and preroll may have drained it before the first hover.
fn video_orientation(sink: &gst::Element, manual: Option<Orientation>) -> Option<Orientation> {
    if manual.is_some() {
        return manual;
    }
    let pad = sink.static_pad("sink")?;
    let mut global = None;
    for index in 0.. {
        let Some(event) = pad.sticky_event::<gst::event::Tag>(index) else {
            break;
        };
        if let Some(method) = Orientation::from_tag(event.tag()) {
            if event.tag().scope() == gst::TagScope::Stream {
                return Some(method);
            }
            global = Some(method);
        }
    }
    global
}

impl PreviewFrame {
    fn is_packed(&self) -> bool {
        (1..=MAX_WIDTH as u32).contains(&self.width)
            && (1..=MAX_HEIGHT as u32).contains(&self.height)
            && self.rgba.len() == self.width as usize * self.height as usize * 4
    }

    /// Rotate only the small packed copy, after releasing the source
    /// sample. Quarter turns may need to fit a wide frame to MAX_HEIGHT.
    fn oriented(mut self, orientation: Option<Orientation>) -> Self {
        let (transpose, mirror_x, mirror_y) = match orientation {
            Some(Orientation::_90r) => (true, false, true),
            Some(Orientation::_90l) => (true, true, false),
            Some(Orientation::_180) => (false, true, true),
            Some(Orientation::Horiz) => (false, true, false),
            Some(Orientation::Vert) => (false, false, true),
            Some(Orientation::UlLr) => (true, false, false),
            Some(Orientation::UrLl) => (true, true, true),
            _ => return self,
        };
        let (w, h) = (self.width, self.height);
        let (width, height) = if transpose {
            let height = w.min(MAX_HEIGHT as u32);
            (((h * height + w / 2) / w).max(1), height)
        } else {
            (w, h)
        };
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let (mut sx, mut sy) = if transpose {
                    // Sample at the center of each destination pixel.
                    (
                        (2 * y + 1) * w / (2 * height),
                        (2 * x + 1) * h / (2 * width),
                    )
                } else {
                    (x, y)
                };
                if mirror_x {
                    sx = w - 1 - sx;
                }
                if mirror_y {
                    sy = h - 1 - sy;
                }
                let start = ((sy * w + sx) * 4) as usize;
                pixels.extend_from_slice(&self.rgba[start..start + 4]);
            }
        }
        self.width = width;
        self.height = height;
        self.rgba = pixels;
        self
    }
}

fn copy_sample(sample: &gst::SampleRef, request: &Request) -> Option<PreviewFrame> {
    let buffer = sample.buffer()?;
    if buffer.flags().contains(gst::BufferFlags::CORRUPTED) {
        return None;
    }
    let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let (width, height) = (info.width(), info.height());
    if info.format() != gst_video::VideoFormat::Rgba
        || info.n_planes() != 1
        || info.par() != gst::Fraction::new(1, 1)
        || !(1..=MAX_WIDTH as u32).contains(&width)
        || !(1..=MAX_HEIGHT as u32).contains(&height)
    {
        return None;
    }
    let (offset, stride, _source) = if let Some(meta) = buffer.meta::<gst_video::VideoMeta>() {
        let expected = (info.format(), width, height, 1);
        if (meta.format(), meta.width(), meta.height(), meta.n_planes()) != expected {
            return None;
        }
        (meta.offset()[0], meta.stride()[0], "video-meta")
    } else {
        (info.offset()[0], info.stride()[0], "caps")
    };
    let map = buffer.map_readable().ok()?;
    let rgba = copy_rows(map.as_slice(), offset, stride, width, height)?;
    Some(PreviewFrame {
        request_id: request.id,
        uri: request.uri.clone(),
        position: request.position,
        width,
        height,
        rgba,
    })
}

fn copy_rows(bytes: &[u8], offset: usize, stride: i32, width: u32, height: u32) -> Option<Vec<u8>> {
    let row_bytes = width as usize * 4;
    let stride = stride as isize;
    if stride.unsigned_abs() < row_bytes {
        return None;
    }
    let last = offset.checked_add_signed(stride.checked_mul(height as isize - 1)?)?;
    let end = offset.max(last).checked_add(row_bytes)?;
    if end > bytes.len() {
        return None;
    }
    if stride == row_bytes as isize {
        return Some(bytes[offset..end].to_vec());
    }
    let mut rgba = Vec::with_capacity(row_bytes * height as usize);
    for row in 0..height as isize {
        let start = offset.checked_add_signed(stride * row)?;
        rgba.extend_from_slice(&bytes[start..start + row_bytes]);
    }
    Some(rgba)
}

fn destroy_pipeline(pipeline: &mut Option<PreviewPipeline>) {
    if let Some(active) = pipeline.take() {
        let _ = active.playbin.set_state(gst::State::Null);
    }
}
