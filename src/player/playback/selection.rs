// SPDX-License-Identifier: GPL-3.0-or-later
//! A menu ID names a stream in the video on screen. A checked source
//! names an input. Both can change the same switch while it is in flight.

use super::*;
use replace::Change;
use subtitles::SubtitleSource;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Selection {
    Live,
    Read(String),
    Switch(SubtitleChoice),
}

impl Playback {
    /// Changing between two enabled tracks can stay live. Adding or
    /// removing playsink's text branch mid-GOP can interrupt the next seek.
    pub(super) fn selection(&self, source: SubtitleSource, enabled: bool) -> Selection {
        let enable = !matches!(source, SubtitleSource::Off);
        let hidden = self.hidden();
        match source {
            SubtitleSource::Detached(uri) => Selection::Read(uri),
            SubtitleSource::Attached(uri) if hidden || (!enabled && self.can_hold()) => {
                Selection::Read(uri)
            }
            _ if !hidden && enabled == enable => Selection::Live,
            SubtitleSource::Off => Selection::Switch(SubtitleChoice::Off),
            _ => Selection::Switch(SubtitleChoice::Default),
        }
    }
}

impl Driver<'_> {
    pub(in crate::player) fn select_subtitle(&self, id: Option<&str>) -> bool {
        if self.playback.closed() {
            return false;
        }
        let inner = &self.player.0;
        if self.playback.hold_tracks() && !self.playback.hidden() {
            if !inner.tracks.borrow_mut().hold_subtitle(id) {
                return false;
            }
            if let Some(load_id) = inner.subtitles.hold_selection(id) {
                // Off needs no file, so a waiting load can continue now.
                self.discovered(load_id, SubtitleChoice::Off);
            }
            return true;
        }
        if !self.choose_track(id) {
            return false;
        }
        inner.tracks.borrow_mut().drop_held_subtitle();
        true
    }

    pub(in crate::player) fn choose_track(&self, id: Option<&str>) -> bool {
        let player = self.player;
        let source = if let Some(id) = id {
            let Some(source) = player.subtitle_source(id, self.playback.held_track(id)) else {
                return false;
            };
            source
        } else {
            SubtitleSource::Off
        };
        match self
            .playback
            .selection(source, player.0.subtitles.enabled())
        {
            Selection::Read(uri) => {
                // Keep the current input until the file has passed its check.
                player.set_external_subtitle(&uri);
                true
            }
            Selection::Switch(choice) => self.select(id, choice) || player.select_listed(id),
            Selection::Live => player.select_listed(id),
        }
    }

    /// Enter here only after a requested file has passed its readability
    /// check. Resolve Off and an available embedded default by stable ID.
    pub(in crate::player) fn change_source(&self, choice: SubtitleChoice) {
        let player = self.player;
        let subtitles = &player.0.subtitles;
        if choice == SubtitleChoice::Off {
            self.select_subtitle(None);
            return;
        }
        if choice == SubtitleChoice::Default
            && !subtitles.enabled()
            && player.external_subtitle_uri().is_none()
            && let Some(id) = player.first_subtitle_id()
        {
            self.select_subtitle(Some(&id));
            return;
        }
        if let SubtitleChoice::External(uri) = &choice
            && let Some(id) = player.detached_track(uri)
            && self.select(Some(&id), choice.clone())
        {
            return;
        }
        if !subtitles.needs_reload(&choice, || self.playback.can_hold()) {
            return player.select_attached(choice);
        }
        if let Some(media) = self.playback.snapshot() {
            let request = LoadRequest::reopen(
                media,
                player.history_position(),
                self.playback.steady_intent.get(),
                Some(choice),
            );
            self.replace(Change::Input, request);
        }
    }
}
