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

/// Check that a local sidecar is readable before handing it to GstPlay.
/// Run on a worker thread because opening a file on a remote mount can block.
/// Non-native URIs bypass this check. If the size is unavailable, opening the
/// file for reading is sufficient.
///
/// Empty files cannot contain cues and can block GstPlay during teardown.
/// This check does not validate subtitle syntax. If the file disappears before
/// GStreamer opens it, playback can still block while retrying without it.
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
