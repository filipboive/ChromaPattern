// SPDX-License-Identifier: GPL-3.0-or-later
//! The native handoff and the newest pending request have different lifetimes.
//! Playback reserves a handoff here before issuing its effect on the GTK thread.

use super::transport::TransportIntent;
use gstreamer as gst;
use std::rc::Rc;

/// Subtitle source requested for a media load or a live source change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SubtitleChoice {
    /// Keep GStreamer’s embedded subtitle auto-selection.
    Default,
    /// A series preference can be resolved once the stream tags arrive.
    EmbeddedPreference,
    /// Disable subtitle rendering.
    Off,
    /// Use this external subtitle URI.
    External(String),
}

/// The visible session survives a native restart. Its last confirmed position
/// and the latest requested destination have different owners.
#[derive(Clone)]
pub(super) struct SubtitleSwitch {
    pub(super) position: gst::ClockTime,
    pub(super) confirmed: Option<gst::ClockTime>,
    pub(super) tracks: Rc<[glib::GString]>,
    pub(super) selected: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoadPhase {
    Queued,
    AwaitingUri,
    InputReady,
    Preroll,
    Seeking(gst::ClockTime),
}

#[derive(Clone)]
pub(super) struct LoadRequest {
    pub(super) id: u64,
    pub(super) uri: String,
    pub(super) intent: TransportIntent,
    pub(super) resume_at: Option<gst::ClockTime>,
    // Reloading the current video can legitimately target its last instant.
    pub(super) live_position: bool,
    // The user chose `resume_at` while this load was on its way.
    pub(super) navigated: bool,
    pub(super) subtitle_choice: Option<SubtitleChoice>,
    pub(super) subtitle_switch: Option<SubtitleSwitch>,
}

struct PendingLoad {
    request: LoadRequest,
    phase: LoadPhase,
    geometry_requested: bool,
    retried_sidecar: bool,
}

pub(super) enum StopAction {
    Reload(LoadRequest),
    Hold,
    Steady,
}

pub(super) enum UriAcknowledgement<'a> {
    Stale,
    Superseded,
    Current(&'a LoadRequest),
}

/// Only one operation can own the native input slot. Replacing a logical
/// load must never cancel a set_uri or an attachment that owns this slot.
#[derive(Default)]
enum Handoff {
    #[default]
    Free,
    /// A timed-out set_uri may still answer, even for the next URI.
    NeedsMarker,
    Submitted {
        uri: String,
        after: gst::Seqnum,
    },
    /// Tearing down decodebin's pads now can deadlock stream selection.
    Attaching,
}

#[derive(Default)]
pub(super) struct LoadState {
    handoff: Handoff,
    pending: Option<PendingLoad>,
}

impl LoadState {
    pub(super) fn replace(&mut self, request: LoadRequest) {
        self.queue(request, false);
    }

    /// A lost seek and a missing text stream have independent budgets.
    /// Recovering the seek must not authorize another missing-stream retry.
    pub(super) fn recover(&mut self, request: LoadRequest) {
        self.queue(request, self.retried_sidecar());
    }

    fn queue(&mut self, request: LoadRequest, retried_sidecar: bool) {
        self.pending = Some(PendingLoad {
            request,
            phase: LoadPhase::Queued,
            geometry_requested: false,
            retried_sidecar,
        });
    }

    pub(super) fn request_geometry_hint(&mut self, id: u64) {
        if let Some(load) = self.pending.as_mut()
            && load.request.id == id
            && matches!(
                load.phase,
                LoadPhase::Queued | LoadPhase::AwaitingUri | LoadPhase::InputReady
            )
        {
            load.geometry_requested = true;
        }
    }

    /// Only inspect the first collection from the acknowledged load. If it
    /// is ambiguous, wait for MediaInfo instead of guessing on later updates.
    pub(super) fn take_geometry_request(&mut self) -> Option<u64> {
        let load = self
            .pending
            .as_mut()
            .filter(|load| load.phase == LoadPhase::Preroll)?;
        std::mem::take(&mut load.geometry_requested).then_some(load.request.id)
    }

    /// Reserve the one native URI handoff slot for the newest queued request.
    pub(super) fn begin_uri(&mut self) -> Option<String> {
        let load = self
            .pending
            .as_mut()
            .filter(|load| load.phase == LoadPhase::Queued)?;
        let uri = match self.handoff {
            Handoff::Submitted { .. } | Handoff::Attaching => return None,
            // Pass a distinct marker through the same FIFO before reusing
            // the URI. Leave the request queued so the marker never prerolls.
            Handoff::NeedsMarker => format!("showtime-reset://{}/", glib::uuid_string_random()),
            Handoff::Free => {
                load.phase = LoadPhase::AwaitingUri;
                load.request.uri.clone()
            }
        };
        self.handoff = Handoff::Submitted {
            uri: uri.clone(),
            after: gst::Seqnum::next(),
        };
        Some(uri)
    }

    /// Match the native URI-only acknowledgment against the outstanding
    /// handoff, then activate only the logical request that still owns it.
    pub(super) fn acknowledge_uri(
        &mut self,
        uri: &str,
        seq: gst::Seqnum,
    ) -> UriAcknowledgement<'_> {
        // An old message can also have left the bus before a replacement
        // was submitted. As with SeekDone, reject it by creation order.
        let Handoff::Submitted {
            uri: expected,
            after,
        } = &self.handoff
        else {
            return UriAcknowledgement::Stale;
        };
        if uri != expected || seq < *after {
            return UriAcknowledgement::Stale;
        }
        self.handoff = Handoff::Free;
        let Some(load) = self.pending.as_mut() else {
            // An abandoned native handoff may complete after its timeout.
            return UriAcknowledgement::Stale;
        };
        if load.phase != LoadPhase::AwaitingUri {
            return UriAcknowledgement::Superseded;
        }
        load.phase = LoadPhase::InputReady;
        UriAcknowledgement::Current(&load.request)
    }

    pub(super) fn phase(&self) -> Option<LoadPhase> {
        self.pending.as_ref().map(|load| load.phase)
    }

    pub(super) fn request(&self) -> Option<&LoadRequest> {
        self.pending.as_ref().map(|load| &load.request)
    }

    pub(super) fn subtitle_switch(&self) -> Option<&SubtitleSwitch> {
        self.request()?.subtitle_switch.as_ref()
    }

    /// A subtitle switch rebuilds the input behind the video on screen. Until
    /// it is complete, callers keep seeing the position, state and tracks from
    /// before, and none of the opening, pausing and seeking of the new input.
    pub(super) fn hides_input(&self) -> bool {
        self.subtitle_switch().is_some()
    }

    /// A subtitle change owns a new native load of the same logical video.
    /// A jump may replace its target even after the first seek was sent.
    /// A saved position can be replaced once the native URI is this video's.
    /// Until then the previous one still runs, and a jump belongs to that.
    pub(super) fn accepts_jump(&self) -> bool {
        self.pending.as_ref().is_some_and(|load| {
            let request = &load.request;
            let own_input = match load.phase {
                LoadPhase::Queued | LoadPhase::AwaitingUri => false,
                LoadPhase::InputReady | LoadPhase::Preroll => request.resume_at.is_some(),
                LoadPhase::Seeking(_) => true,
            };
            request.intent != TransportIntent::Stop
                && (request.subtitle_switch.is_some() || own_input)
        })
    }

    /// Where the load will start, and so the base for a relative jump.
    pub(super) fn jump_origin(
        &self,
        duration: impl FnOnce() -> Option<gst::ClockTime>,
    ) -> Option<gst::ClockTime> {
        self.accepts_jump().then(|| self.initial_target(duration))
    }

    pub(super) fn retarget(&mut self, position: gst::ClockTime) -> bool {
        if !self.accepts_jump() {
            return false;
        }
        let request = &mut self.pending.as_mut().unwrap().request;
        request.navigated = true;
        request.resume_at = Some(position);
        true
    }

    pub(super) fn pause_pending_play(&mut self) {
        if let Some(load) = self
            .pending
            .as_mut()
            .filter(|load| load.request.intent == TransportIntent::Play)
        {
            load.request.intent = TransportIntent::Pause;
        }
    }

    pub(super) fn clear_pending(&mut self) {
        self.pending.take();
        self.handoff = match self.handoff {
            Handoff::Submitted { .. } | Handoff::NeedsMarker => Handoff::NeedsMarker,
            Handoff::Attaching | Handoff::Free => Handoff::Free,
        };
    }

    pub(super) fn set_intent(&mut self, intent: TransportIntent, from_start: bool) -> bool {
        let Some(load) = self.pending.as_mut() else {
            return false;
        };
        load.request.intent = intent;
        if from_start {
            load.request.resume_at = None;
        }
        true
    }

    // Once native preparation has started, a fresh handoff fences off
    // late Paused and SeekDone messages. Earlier loads can stay in place:
    // URI and subtitle checks may finish but must not activate the input.
    pub(super) fn stop(&mut self) -> StopAction {
        let Some(load) = self.pending.as_mut() else {
            return StopAction::Steady;
        };
        load.request.intent = TransportIntent::Stop;
        // A stopped switch still owns this video's confirmed progress and
        // track choice. Play starts at zero, discarding any pending jump.
        load.request.navigated = false;
        load.geometry_requested = false;
        load.request.resume_at = None;
        match load.phase {
            LoadPhase::Preroll | LoadPhase::Seeking(_) => {
                StopAction::Reload(self.pending.take().unwrap().request)
            }
            LoadPhase::Queued | LoadPhase::AwaitingUri | LoadPhase::InputReady => StopAction::Hold,
        }
    }

    pub(super) fn accepts_discovery(&self, id: u64) -> bool {
        self.request()
            .is_some_and(|request| request.id == id && request.subtitle_choice.is_none())
    }

    pub(super) fn finish_discovery(&mut self, id: u64, choice: SubtitleChoice) -> bool {
        if !self.accepts_discovery(id) {
            return false;
        }
        self.pending.as_mut().unwrap().request.subtitle_choice = Some(choice);
        true
    }

    pub(super) fn begin_preroll(&mut self) -> Option<SubtitleChoice> {
        let load = self.pending.as_mut().filter(|load| {
            load.phase == LoadPhase::InputReady && load.request.intent != TransportIntent::Stop
        })?;
        let choice = load.request.subtitle_choice.clone()?;
        if matches!(choice, SubtitleChoice::External(_)) {
            self.handoff = Handoff::Attaching;
        }
        load.phase = LoadPhase::Preroll;
        Some(choice)
    }

    pub(super) fn sidecar_settled(&mut self) -> bool {
        if !matches!(self.handoff, Handoff::Attaching) {
            return false;
        }
        self.handoff = Handoff::Free;
        true
    }

    pub(super) fn pause_for_missing_plugins(&mut self) {
        self.pending
            .as_mut()
            .expect("preroll has a logical load")
            .request
            .intent = TransportIntent::Pause;
    }

    pub(super) fn initial_target(
        &self,
        duration: impl FnOnce() -> Option<gst::ClockTime>,
    ) -> gst::ClockTime {
        // A live jump to the end is intentional. Only stale saved resume
        // points beyond this video's duration should restart playback.
        if let Some(load) = self.request()
            && (load.live_position || load.navigated || load.subtitle_switch.is_some())
            && let Some(target) = load.resume_at
        {
            return duration().map_or(target, |end| target.min(end));
        }
        self.request()
            .and_then(|request| request.resume_at)
            .filter(|position| duration().is_none_or(|duration| *position < duration))
            .unwrap_or(gst::ClockTime::ZERO)
    }

    pub(super) fn begin_initial_seek(&mut self, target: gst::ClockTime) {
        let load = self
            .pending
            .as_mut()
            .filter(|load| matches!(load.phase, LoadPhase::Preroll | LoadPhase::Seeking(_)))
            .expect("initial seek follows preroll or replaces an earlier initial seek");
        load.phase = LoadPhase::Seeking(target);
    }

    pub(super) fn retried_sidecar(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|load| load.retried_sidecar)
    }

    // Retry native setup only. Keep the logical request, including any
    // change of intent during preroll, and never grant another attempt.
    pub(super) fn retry_sidecar(&mut self) -> bool {
        let Some(load) = self.pending.as_mut() else {
            return false;
        };
        if load.retried_sidecar
            || !matches!(load.phase, LoadPhase::Seeking(_))
            || !matches!(
                load.request.subtitle_choice,
                Some(SubtitleChoice::External(_))
            )
        {
            return false;
        }
        load.retried_sidecar = true;
        load.phase = LoadPhase::Queued;
        true
    }

    pub(super) fn complete(&mut self) -> Option<LoadRequest> {
        if !matches!(
            self.phase(),
            Some(LoadPhase::Preroll | LoadPhase::Seeking(_))
        ) {
            return None;
        }
        self.pending.take().map(|load| load.request)
    }
}
