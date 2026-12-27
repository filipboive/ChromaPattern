// SPDX-License-Identifier: GPL-3.0-or-later
//! An external subtitle file: whether it can be read, and which stream
//! GStreamer turns it into.

use gio::prelude::FileExt;
use gstreamer::{self as gst, prelude::*};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// A read on an unresponsive mount can take minutes to fail. Allow a sleeping
/// disk to start, then continue without the file.
const READ_LIMIT: Duration = Duration::from_secs(5);

/// Whether this process can open a local external subtitle, and whether it can
/// hold a cue. The open can block on a FUSE, document-portal or network mount,
/// so this must run on a worker thread. Remote URIs are not probed and count as
/// readable. The URI is opened as given, so no permission beyond the one the app
/// already holds is needed.
///
/// A local file is rejected when it cannot be read, or when its size is 0. An
/// empty file contains no cues, and an empty sidecar reaches the GstPlay teardown
/// defect. When the size cannot be queried, the file is judged by the
/// read alone.
///
/// Residual race: the file can disappear between this check and
/// GStreamer opening it. The retry fallback still handles that case, but it
/// inherits the GstPlay teardown defect. A non-empty file that does not parse is
/// not detected here.
pub fn external_subtitle_readable(uri: &str) -> bool {
    debug_assert!(
        !glib::MainContext::default().is_owner(),
        "external subtitle readability must not run on the GTK main thread"
    );
    let file = gio::File::for_uri(uri);
    if !file.is_native() {
        return true;
    }
    // Check size first. A local FIFO has size zero, but trying to
    // open it first can hold the media load until a writer connects.
    let empty = file
        .query_info(
            gio::FILE_ATTRIBUTE_STANDARD_SIZE,
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .is_ok_and(|info| info.size() == 0);
    !empty && file.read(gio::Cancellable::NONE).is_ok()
}

/// The worker cannot be interrupted while it waits for the mount. After the
/// limit it is left to finish by itself and nothing receives its answer.
pub(super) async fn read_in_time(uri: String) -> bool {
    let read = gio::spawn_blocking(move || external_subtitle_readable(&uri));
    glib::future_with_timeout(READ_LIMIT, read)
        .await
        .is_ok_and(|result| result.unwrap_or(false))
}

/// The stream of a file. Its ID follows from the URI.
#[derive(Clone)]
pub(super) struct SidecarStream(String);

impl SidecarStream {
    pub(super) fn of(uri: &str) -> Self {
        // GstElement's stream-ID decorator hashes the URI with SHA-256 in the
        // pinned GStreamer 1.28.10 source (gst/gstutils.c).
        let mut checksum = glib::Checksum::new(glib::ChecksumType::Sha256)
            .expect("GChecksum SHA-256 is always available");
        checksum.update(uri.as_bytes());
        Self(
            checksum
                .string()
                .expect("a completed SHA-256 checksum has a string"),
        )
    }

    pub(super) fn matches(&self, stream_id: &str) -> bool {
        stream_id
            .strip_prefix(&self.0)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

/// A sidecar whose stream is still expected in MediaInfo. Replacing the
/// pending application (a new load or a new sidecar choice) replaces this
/// state, so the not-selected warning is sent once per pending sidecar.
#[derive(Clone)]
pub(super) struct ExpectedSidecar {
    stream: SidecarStream,
    unmatched_reported: bool,
}

impl ExpectedSidecar {
    pub(super) fn new(uri: &str) -> Self {
        let stream = SidecarStream::of(uri);
        Self {
            stream,
            unmatched_reported: false,
        }
    }

    pub(super) fn stream(&self) -> &SidecarStream {
        &self.stream
    }

    /// Returns true the first time only. The expectation stays pending, so a
    /// later MediaInfo update can still match the stream.
    pub(super) fn unmatched_report_due(&mut self) -> bool {
        !std::mem::replace(&mut self.unmatched_reported, true)
    }
}

// GstPlay exposes the requested ID even when the last native confirmation
// contains video without text. A seek on that graph cannot restore a cue.
// Observe only this preroll. A late signal cannot alter a newer load.
pub(super) struct SidecarPreroll {
    bus: gst::Bus,
    handler: glib::SignalHandlerId,
    missing: Arc<AtomicBool>,
}

impl SidecarPreroll {
    pub(super) fn watch(bus: &gst::Bus, expected: SidecarStream) -> Self {
        let missing = Arc::new(AtomicBool::new(false));
        let observed = missing.clone();
        let handler = bus.connect_sync_message(Some("streams-selected"), move |_, msg| {
            let gst::MessageView::StreamsSelected(selected) = msg.view() else {
                return;
            };
            if selected
                .streams()
                .any(|stream| stream.stream_type().contains(gst::StreamType::VIDEO))
            {
                let active = selected.streams().any(|stream| {
                    stream.stream_type().contains(gst::StreamType::TEXT)
                        && stream.stream_id().is_some_and(|id| expected.matches(&id))
                });
                observed.store(!active, Ordering::Release);
            }
        });
        Self {
            bus: bus.clone(),
            handler,
            missing,
        }
    }

    /// Whether GStreamer confirmed the video without this file.
    pub(super) fn missing(&self) -> bool {
        self.missing.load(Ordering::Acquire)
    }

    pub(super) fn disconnect(self) {
        self.bus.disconnect(self.handler);
    }
}
