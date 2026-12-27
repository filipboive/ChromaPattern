// SPDX-License-Identifier: GPL-3.0-or-later
//! The line that a failure or a missing answer leaves in the log. It has to
//! explain a report that says no more than "it froze".

use super::{
    load::LoadPhase,
    transport::{PlayerState, TransportIntent},
    watchdog::Waiting,
};
use gstreamer as gst;

/// The code of an error and the kind of element that posted it. The text of an
/// error can name the file, so there is deliberately no room for it here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ErrorCode {
    pub(super) domain: &'static str,
    pub(super) code: i32,
    pub(super) element: &'static str,
}

/// What went wrong. Like `Moment`, this must never tell what the user
/// watches: no path, URI, title or name of a track, so no text that was
/// made while running.
#[derive(Clone, Copy)]
pub(super) enum Trouble {
    /// Audio had filled its queue before video had a picture.
    QueueWidened,
    /// The file does not arrive. Playback goes on by itself if it does.
    Starved,
    StopUnanswered,
    Reloading(Waiting),
    GivingUp(Waiting),
    Failed(ErrorCode),
}

/// What the player was doing, taken before anything is done about it.
#[derive(Clone, Copy)]
pub(super) struct Moment {
    pub(super) load: Option<LoadPhase>,
    pub(super) intent: TransportIntent,
    pub(super) state: PlayerState,
    /// The current and pending state of the pipeline.
    pub(super) native: (gst::State, gst::State),
    pub(super) position: Option<gst::ClockTime>,
    pub(super) destination: Option<gst::ClockTime>,
}

fn line(trouble: Trouble, moment: &Moment) -> String {
    let what = match trouble {
        Trouble::QueueWidened => {
            "a paused seek waited for video, so its queue got more room".into()
        }
        Trouble::Starved => "playback stands still, no data from the file".into(),
        Trouble::StopUnanswered => "no answer to Stop, treated as stopped".into(),
        Trouble::Reloading(wait) => format!("no answer to {wait:?}, loading the video again"),
        Trouble::GivingUp(wait) => format!("no answer to {wait:?}, giving up"),
        Trouble::Failed(error) => format!(
            "{} error {} from {}",
            error.domain, error.code, error.element
        ),
    };
    let load = match moment.load {
        None => "none".into(),
        Some(LoadPhase::Seeking(target)) => format!("Seeking to {target:.3}"),
        Some(phase) => format!("{phase:?}"),
    };
    let time = |time: Option<gst::ClockTime>| {
        time.map_or_else(|| "unknown".into(), |time| format!("{time:.3}"))
    };
    let (current, pending) = moment.native;
    let (major, minor, micro, _) = gst::version();
    format!(
        "Playback problem: {what} (Chroma Pattern {}, GStreamer {major}.{minor}.{micro}; load {load}; \
         wanted {:?}, shown {:?}, pipeline {current:?} pending {pending:?}; position {}, \
         destination {})",
        env!("CARGO_PKG_VERSION"),
        moment.intent,
        moment.state,
        time(moment.position),
        time(moment.destination),
    )
}

pub(super) fn log(trouble: Trouble, moment: &Moment) {
    let line = line(trouble, moment);
    eprintln!("{line}");
}
