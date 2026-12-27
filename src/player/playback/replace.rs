// SPDX-License-Identifier: GPL-3.0-or-later
//! What survives a replacement. Only this module makes new load requests.
//! An input can change without a new video, and a native retry can even
//! keep the very same request (including its one-retry allowance).

use super::*;

static NEXT_MEDIA_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    /// New open, even if this URI was already playing.
    Open,
    /// Rebuild the text branch, or restart it after Stop.
    Input,
    /// Change selection behind the picture already on screen.
    Select,
    /// A command was lost. Keep a choice waiting for the transport.
    Recover,
    /// Fence off a preroll or initial seek that can still reply.
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Picture {
    Keep,
    Freeze,
    Hide,
    Restore,
}

impl Change {
    fn resets_rate(self) -> bool {
        matches!(self, Self::Open | Self::Stop)
    }

    fn picture(self, request: &LoadRequest, held: bool) -> Picture {
        if request.subtitle_switch.is_some() {
            match self {
                Self::Stop => Picture::Restore,
                Self::Select if !held => Picture::Freeze,
                _ => Picture::Keep,
            }
        } else if request.resume_at.is_some_and(|saved| !saved.is_zero()) {
            Picture::Hide
        } else if held {
            Picture::Restore
        } else {
            Picture::Keep
        }
    }
}

impl LoadRequest {
    pub(super) fn open(
        uri: String,
        resume_at: Option<gst::ClockTime>,
        intent: TransportIntent,
        subtitle_choice: Option<SubtitleChoice>,
    ) -> Self {
        Self {
            id: NEXT_MEDIA_ID.fetch_add(1, Ordering::Relaxed),
            uri,
            intent,
            resume_at,
            live_position: false,
            navigated: false,
            subtitle_choice,
            subtitle_switch: None,
        }
    }

    /// A live position can legitimately be the last instant of the video.
    pub(super) fn reopen(
        media: MediaSnapshot,
        resume_at: Option<gst::ClockTime>,
        intent: TransportIntent,
        subtitle_choice: Option<SubtitleChoice>,
    ) -> Self {
        Self {
            id: media.id,
            uri: media.uri,
            intent,
            resume_at,
            live_position: true,
            navigated: false,
            subtitle_choice,
            subtitle_switch: None,
        }
    }

    /// A destination in flight wins over the displayed position, but it
    /// must never supply the confirmed point exposed during the rebuild.
    pub(super) fn behind(mut self, video: SubtitleSwitch, target: Option<gst::ClockTime>) -> Self {
        self.resume_at = target.or(self.resume_at);
        self.navigated = target.is_some();
        self.subtitle_switch = Some(video);
        self
    }

    /// Replacing a switch inherits even a Stop or Play Again that arrived
    /// while its native seek was on the way.
    pub(super) fn select(mut self, id: Option<&str>, choice: SubtitleChoice) -> Option<Self> {
        self.subtitle_switch.as_mut()?.selected = id.map(str::to_owned);
        self.subtitle_choice = Some(choice);
        Some(self)
    }
}

impl Playback {
    /// Commit the new input before showing anything to a callback. The
    /// URI barrier belongs to the native submission, so replacing the
    /// logical request cannot release it.
    pub(super) fn install(&self, change: Change, request: LoadRequest) -> Picture {
        self.supersede();
        let picture = change.picture(&request, self.hidden());
        if change == Change::Open {
            self.transport.reset_activity();
            self.startup.cancel();
            self.watch.reset();
        }
        self.transport.invalidate();
        self.pending_missing.take();
        if request.subtitle_switch.is_none() {
            self.media.take();
        }
        if change == Change::Recover {
            self.load.borrow_mut().recover(request);
        } else {
            self.load.borrow_mut().replace(request);
        }
        if change.resets_rate() {
            self.desired_rate.set(1.0);
        }
        picture
    }

    /// Never infer an acknowledgement from URI equality alone. While a
    /// handoff or discovery is outstanding there is nothing safe to retry.
    pub(super) fn recovery(
        &self,
        steady: impl FnOnce(MediaSnapshot) -> Option<LoadRequest>,
    ) -> Option<LoadRequest> {
        let media = self.media.borrow().clone()?;
        if self.inactive()
            || self.active_uri.borrow().as_deref() != Some(media.uri.as_str())
            || !is_local_file(&media.uri)
            || (media.ready && !media.seekable)
            || !self.pending_missing.borrow().is_empty()
        {
            return None;
        }
        if let Some(load) = self.load.borrow().request() {
            return (load.id == media.id && load.subtitle_choice.is_some()).then(|| load.clone());
        }
        steady(media)
    }

    /// An unanswered jump is still the destination. Without one, prefer
    /// the progress we could save, then the displayed frame. Starting from
    /// zero is safe only if this video has never advanced.
    pub(super) fn recovery_position(
        &self,
        confirmed: Option<gst::ClockTime>,
        frame: impl FnOnce() -> Option<gst::ClockTime>,
    ) -> Option<gst::ClockTime> {
        self.transport
            .destination()
            .or(confirmed)
            .or_else(frame)
            .or_else(|| {
                self.transport
                    .last_activity()
                    .is_none()
                    .then_some(gst::ClockTime::ZERO)
            })
    }

    /// A diagnosed sidecar failure gets a fresh logical ID. Use the latest
    /// plan, not the autoplay and resume settings at the time of attachment.
    pub(super) fn without_sidecar(
        &self,
        uri: String,
        choice: SubtitleChoice,
        steady: impl FnOnce() -> (Option<gst::ClockTime>, TransportIntent),
    ) -> LoadRequest {
        if let Some(pending) = self.load.borrow().request() {
            let mut request =
                LoadRequest::open(uri, pending.resume_at, pending.intent, Some(choice));
            request.live_position = pending.live_position;
            request.navigated = pending.navigated;
            request
        } else {
            let (position, intent) = steady();
            let mut request = LoadRequest::open(uri, position, intent, Some(choice));
            request.live_position = true;
            request
        }
    }
}

impl Player {
    pub(in crate::player) fn open_mode(
        &self,
        uri: &str,
        resume_at: Option<gst::ClockTime>,
        autoplay: bool,
        choice: Option<SubtitleChoice>,
    ) -> u64 {
        let intent = if autoplay {
            TransportIntent::Play
        } else {
            TransportIntent::Pause
        };
        let request = LoadRequest::open(uri.to_owned(), resume_at, intent, choice);
        let id = request.id;
        self.playback().replace(Change::Open, request);
        id
    }
}

impl Driver<'_> {
    /// A stopped playbin must not activate an attached text branch before
    /// the video. A waiting file still needs its off-thread readability check.
    pub(super) fn restart(&self, intent: TransportIntent) {
        let player = self.player;
        let Some(media) = self.playback.snapshot() else {
            return;
        };
        let id = media.id;
        let pending = player.0.subtitles.requests.take();
        let current = pending.is_none().then(|| player.stopped_subtitle_choice());
        let request = LoadRequest::reopen(media, None, intent, current);
        self.replace(Change::Input, request);
        if let Some(choice) = pending {
            player.finish_subtitle_discovery(id, choice);
        }
    }

    pub(super) fn select(&self, id: Option<&str>, choice: SubtitleChoice) -> bool {
        let player = self.player;
        let pending = self.playback.load.borrow().request().cloned();
        let request = if let Some(request) = pending {
            request
        } else {
            let intent = self.playback.steady_intent.get();
            if intent == TransportIntent::Stop
                || !self.playback.transport.ready()
                || !self.playback.can_hold()
            {
                return false;
            }
            let Some(media) = self.playback.snapshot() else {
                return false;
            };
            let Some(tracks) = player.switchable_tracks() else {
                return false;
            };
            let confirmed = player.history_position();
            let Some(position) = confirmed.or_else(|| player.position()) else {
                return false;
            };
            let video = SubtitleSwitch {
                position,
                confirmed,
                tracks,
                selected: None,
            };
            LoadRequest::reopen(media, Some(position), intent, None)
                .behind(video, self.playback.transport.destination())
        };
        let Some(request) = request.select(id, choice) else {
            return false;
        };
        self.replace(Change::Select, request);
        true
    }

    pub(super) fn recover(&self) -> bool {
        let Some(request) = self.recovery_request() else {
            return false;
        };
        self.replace(Change::Recover, request);
        true
    }

    pub(super) fn recovery_request(&self) -> Option<LoadRequest> {
        self.playback.recovery(|media| self.steady_recovery(media))
    }

    fn steady_recovery(&self, media: MediaSnapshot) -> Option<LoadRequest> {
        let player = self.player;
        let confirmed = player.history_position();
        let position = self
            .playback
            .recovery_position(confirmed, || frame_position(&player.0.sink))?;
        let choice = player.current_subtitle_choice();
        let selected = (choice == SubtitleChoice::Default)
            .then(|| player.selected_subtitle_id().map(String::from))
            .flatten();
        let video = SubtitleSwitch {
            position: confirmed.unwrap_or_default(),
            confirmed,
            tracks: player
                .0
                .tracks
                .borrow()
                .subtitles()
                .iter()
                .map(|id| id.as_str().into())
                .collect(),
            selected,
        };
        Some(
            LoadRequest::reopen(
                media,
                Some(position),
                self.playback.steady_intent.get(),
                Some(choice),
            )
            .behind(video, self.playback.transport.destination()),
        )
    }

    pub(super) fn try_without_sidecar(&self) -> bool {
        let player = self.player;
        let attempt = self.playback.attempt();
        let (Some(uri), Some(file)) = (
            self.playback.active_uri(),
            player.0.subtitles.sidecar_at(attempt),
        ) else {
            return false;
        };
        if !player.0.diagnosis.blames(attempt, &uri, &file) {
            return false;
        }
        player.hold_embedded_selection();
        let fallback = match player.current_subtitle_choice() {
            SubtitleChoice::Off => SubtitleChoice::Off,
            _ => SubtitleChoice::Default,
        };
        let request = self.playback.without_sidecar(uri, fallback, || {
            (player.history_position(), self.playback.steady_intent.get())
        });
        self.replace(Change::Input, request);
        player.warn_unreadable_sidecar();
        true
    }

    pub(super) fn replace(&self, change: Change, request: LoadRequest) {
        let player = self.player;
        if self.playback.closed() {
            return;
        }
        let inner = &player.0;
        let subtitles = &inner.subtitles;
        let pending = match change {
            Change::Open => {
                inner.tracks.borrow_mut().open(&request.uri);
                subtitles.requests.take();
                None
            }
            Change::Select => {
                if let Some(held) = &request.subtitle_switch {
                    subtitles.detach_sidecar(request.id, &held.tracks);
                }
                subtitles.requests.take();
                None
            }
            Change::Recover => subtitles.requests.take(),
            Change::Input | Change::Stop => None,
        };
        subtitles.reset_input();
        let revision = self.next_command();
        player.reset_steps();
        let picture = self.playback.install(change, request);
        let current = self.playback.continuation();
        // Publish only after the new load owns all reads, including reads
        // from synchronous paintable notifications.
        match picture {
            Picture::Keep => {}
            Picture::Freeze => {
                if let Some(picture) = inner.picture.upgrade() {
                    picture.set_paintable(Some(&inner.paintable.current_image()));
                }
            }
            Picture::Hide => player.hide_picture(),
            Picture::Restore => player.restore_picture(),
        }
        if !current() {
            return;
        }
        if !self.playback.hidden() {
            player.emit(PlayerEvent::MediaInvalidated);
        }
        if current() && (change == Change::Stop || !self.playback.hidden()) {
            self.set_stalled(false);
        }
        if current() && change.resets_rate() {
            player.emit(PlayerEvent::RateChanged(player.rate()));
        }
        if current() {
            self.advance();
        }
        if player.transport_revision() == revision
            && let Some(choice) = pending
        {
            subtitles.requests.restore(choice);
        }
    }
}
