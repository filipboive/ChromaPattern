// SPDX-License-Identifier: GPL-3.0-or-later
//! Which of several errors explains a failure, and the words for it. GstPlay
//! often reports only that a state change failed. The element that knows why
//! has posted its own error before that, on a streaming thread.

use super::trace::ErrorCode;
use gio::prelude::FileExt;
use gst::prelude::*;
use gstreamer as gst;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

const UNEXPLAINED: &str = "Playback failed. Try again or open a different video.";

/// What to tell the user, and the details to copy into a report. The details
/// name the file. Only the code may go into the log.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Explanation {
    pub(super) message: String,
    pub(super) details: String,
    pub(super) code: ErrorCode,
}

/// The error that best explains why the current load failed, if one was
/// posted. A clone is another handle to the same record.
#[derive(Clone)]
pub(super) struct Diagnosis {
    load_id: Arc<AtomicU64>,
    error: Arc<Mutex<Option<PipelineError>>>,
}

#[derive(Clone)]
struct PipelineError {
    load_id: u64,
    uri: Option<String>,
    source_uri: Option<String>,
    reason: Option<&'static str>,
    details: String,
    code: ErrorCode,
}

impl Diagnosis {
    pub(super) fn new(load_id: Arc<AtomicU64>) -> Self {
        Self {
            load_id,
            error: Arc::default(),
        }
    }

    /// A new load has nothing to explain yet.
    pub(super) fn clear(&self) {
        *self.error.lock().unwrap() = None;
    }

    /// Take an ERROR message in the thread that posts it.
    pub(super) fn record(&self, message: &gst::Message, pipeline: &gst::Element) {
        let load_id = self.load_id.load(Ordering::SeqCst);
        let gst::MessageView::Error(error_message) = message.view() else {
            return;
        };
        let error = error_message.error();
        let debug = error_message
            .debug()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
        let uri = pipeline
            .find_property("current-uri")
            .and_then(|_| pipeline.property::<Option<String>>("current-uri"));
        let source = message
            .src()
            .map(|source| source.path_string().to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        let source_uri = uri_source_bin_uri(message);
        let details = format!(
            "GStreamer pipeline error\nDomain: {}\nCode: {}\nMessage: {}\nSource: {}\nSource URI: {}\nDebug: {}",
            error.domain().as_str(),
            error.code(),
            error,
            source,
            source_uri.as_deref().unwrap_or("(unavailable)"),
            debug.as_deref().unwrap_or("(not provided)")
        );
        self.store(PipelineError {
            load_id,
            uri,
            source_uri,
            reason: reason(&error),
            details,
            code: error_code(&error, message.src().map(|source| source.type_().name())),
        });
    }

    // Compare while holding the lock. A new load can start while the
    // posting thread is collecting the diagnostic, even for the same URI.
    fn store(&self, error: PipelineError) {
        let mut stored = self.error.lock().unwrap();
        if self.load_id.load(Ordering::SeqCst) != error.load_id {
            return;
        }
        // A file source posts its reason first. The subsequent state change
        // failure carries no explanation and would hide the actionable error.
        if error.reason.is_none()
            && stored.as_ref().is_some_and(|previous| {
                previous.load_id == error.load_id
                    && previous.uri == error.uri
                    && previous.reason.is_some()
            })
        {
            return;
        }
        *stored = Some(error);
    }

    /// Whether this load of `uri` failed while reading `source_uri`, which is
    /// one of its files.
    pub(super) fn blames(&self, load_id: u64, uri: &str, source_uri: &str) -> bool {
        self.error.lock().unwrap().as_ref().is_some_and(|error| {
            error.load_id == load_id
                && error.uri.as_deref() == Some(uri)
                && error.source_uri.as_deref() == Some(source_uri)
        })
    }

    /// Explain the error GstPlay reported for `uri`.
    pub(super) fn explain(&self, error: &glib::Error, uri: Option<&str>) -> Explanation {
        let mut message = reason(error);
        let mut code = error_code(error, None);
        let load_id = self.load_id.load(Ordering::SeqCst);
        let cause = self.error.lock().unwrap().clone();
        let mut details = format!(
            "Chroma Pattern playback error\nAttempted URI: {}\nGStreamer version: {}\nHeadline: {}",
            uri.unwrap_or("(unavailable)"),
            gst::version_string(),
            error
        );
        if let Some(uri) = uri
            && let Some(path) = gio::File::for_uri(uri).path()
        {
            details.push_str(&format!("\nNative path: {}", path.display()));
        }
        match cause {
            Some(cause)
                if cause.load_id == load_id && cause.uri.is_some() && cause.uri.as_deref() == uri =>
            {
                message = cause.reason.or(message);
                code = cause.code;
                if let Some(source_uri) = cause.source_uri {
                    details.push_str("\nSubtitle/source URI: ");
                    details.push_str(&source_uri);
                }
                details.push_str("\n\n");
                details.push_str(&cause.details);
            }
            _ => details.push_str(
                "\n\nNo matching low-level pipeline error was available when this error was reported.",
            ),
        }
        Explanation {
            message: message.unwrap_or(UNEXPLAINED).to_owned(),
            details,
            code,
        }
    }
}

/// An element's own name says less than its type.
fn error_code(error: &glib::Error, element: Option<&'static str>) -> ErrorCode {
    ErrorCode {
        domain: error.domain().as_str(),
        code: error.code(),
        element: element.unwrap_or("GstPlay"),
    }
}

// GstPlay may only report a failed state change. Use the underlying structured
// error code, never an unbounded or localized diagnostic as the page text.
fn reason(error: &glib::Error) -> Option<&'static str> {
    use gst::{ResourceError as R, StreamError as S};
    match error.kind::<R>() {
        Some(R::NotFound) => {
            Some("The file could not be found. It may have been moved or deleted.")
        }
        Some(R::NotAuthorized) => Some("You don’t have permission to read this file."),
        Some(R::OpenRead | R::OpenReadWrite) => {
            Some("Choose a video file and check that you have permission to read it.")
        }
        Some(R::Read) => {
            Some("The file could not be read. Check that the drive is still connected.")
        }
        Some(R::Busy) => Some("The device is in use. Close any other app using it and try again."),
        Some(R::Seek) => Some("The player could not reach this position in the file."),
        _ => match error.kind::<S>() {
            Some(S::TypeNotFound | S::WrongType | S::Format | S::CodecNotFound) => {
                Some("The player doesn’t recognize this file format.")
            }
            Some(S::Decode | S::Demux) => {
                Some("The video could not be decoded. The file may be damaged or incomplete.")
            }
            Some(S::Decrypt | S::DecryptNokey) => {
                Some("The player can’t open this protected video.")
            }
            _ => None,
        },
    }
}

fn uri_source_bin_uri(message: &gst::Message) -> Option<String> {
    let mut source = message.src()?.clone();
    loop {
        if let Ok(element) = source.clone().downcast::<gst::Element>()
            && element
                .factory()
                .is_some_and(|factory| factory.name() == "urisourcebin")
            && element.find_property("uri").is_some()
        {
            return element.property::<Option<String>>("uri");
        }
        source = source.parent()?;
    }
}
