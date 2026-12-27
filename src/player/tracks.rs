// SPDX-License-Identifier: GPL-3.0-or-later
//! What the track menus list, what the user chose from them, and what has to
//! wait until the input can take it. A click can arrive after Stop, or while
//! GstPlay has locked the streams for a URI handoff. The choice is then held by
//! stream ID, because the replacement may list its streams in another order.

use crate::chapters::limit_title;
use gst_play::prelude::*;
use gstreamer as gst;
use gstreamer_play as gst_play;
use std::rc::Rc;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioTrack {
    pub id: String,
    pub label: String,
    pub title: Option<String>,
    /// A code, unless the file only has a name.
    pub language: Option<String>,
}

/// Only an accepted change can leave samples of another track in the queue.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AudioSelection {
    AlreadySelected,
    Switched,
}

/// Names the track to play among those listed, given the file's own default if
/// it states one. None leaves the choice to the file.
pub(super) type AudioPreference = Rc<dyn Fn(&[AudioTrack], Option<&str>) -> Option<String>>;

#[derive(Default)]
pub(super) struct Tracks {
    audio: Vec<String>,
    subtitles: Vec<String>,
    held_audio: Option<String>,
    // The inner None turns subtitles off.
    held_subtitle: Option<Option<String>>,
    // The file's own default, where GstPlay would pick another track.
    default_audio: Option<String>,
    // The same, also after it has been applied.
    file_default: Option<String>,
    // Asked until it names a track or the user picks one.
    preferred_audio: Option<AudioPreference>,
    // GstPlay clears its audio stream ID on every URI handoff, including
    // the internal reload needed to attach a live subtitle.
    chosen_audio: Option<ChosenAudio>,
}

struct ChosenAudio {
    uri: String,
    id: String,
}

impl Tracks {
    /// Opening the same file again keeps its audio track.
    pub(super) fn open(&mut self, uri: &str) {
        // Name every field, without `..`, as `Playback::retire` does.
        let Self {
            audio,
            subtitles,
            held_audio,
            held_subtitle,
            default_audio,
            file_default,
            preferred_audio,
            chosen_audio,
        } = self;
        audio.clear();
        subtitles.clear();
        *held_audio = None;
        *held_subtitle = None;
        *default_audio = None;
        *file_default = None;
        *preferred_audio = None;
        chosen_audio.take_if(|chosen| chosen.uri != uri);
    }

    /// The next input states its own default.
    pub(super) fn replace_input(&mut self) {
        self.default_audio = None;
        self.file_default = None;
    }

    pub(super) fn list(&mut self, audio: Vec<String>, subtitles: Vec<String>) {
        self.audio = audio;
        self.subtitles = subtitles;
    }

    pub(super) fn subtitles(&self) -> &[String] {
        &self.subtitles
    }

    /// Returns false for a track that is not in the menu.
    pub(super) fn hold_audio(&mut self, id: &str) -> bool {
        let listed = self.audio.iter().any(|track| track == id);
        if listed {
            self.held_audio = Some(id.to_owned());
            self.preferred_audio = None;
        }
        listed
    }

    pub(super) fn held_audio(&self) -> Option<String> {
        self.held_audio.clone()
    }

    /// The input has taken the user's track, picked now or an earlier time.
    pub(super) fn choose_audio(&mut self, uri: String, id: &str) {
        self.held_audio = None;
        self.preferred_audio = None;
        self.chosen_audio = Some(ChosenAudio {
            uri,
            id: id.to_owned(),
        });
    }

    /// The user's track, for a new input of the same file. A newer held one
    /// goes first.
    pub(super) fn audio_to_restore(&self) -> Option<String> {
        self.chosen_audio
            .as_ref()
            .filter(|_| self.held_audio.is_none())
            .map(|chosen| chosen.id.clone())
    }

    /// The new input does not list the user's track yet.
    pub(super) fn retry_audio(&mut self, id: String) {
        self.held_audio = Some(id);
    }

    pub(super) fn offer_default_audio(&mut self, id: String) {
        self.file_default = Some(id.clone());
        self.default_audio = Some(id);
    }

    pub(super) fn file_default(&self) -> Option<String> {
        self.file_default.clone()
    }

    pub(super) fn prefer_audio(&mut self, preference: AudioPreference) {
        self.preferred_audio = Some(preference);
    }

    pub(super) fn preferred_audio(&self) -> Option<AudioPreference> {
        self.preferred_audio.clone()
    }

    /// Automatic choices must never replace an explicit one.
    pub(super) fn default_audio(&self) -> Option<String> {
        self.default_audio
            .clone()
            .filter(|_| self.chosen_audio.is_none() && self.held_audio.is_none())
    }

    pub(super) fn default_audio_taken(&mut self) {
        self.default_audio = None;
    }

    /// Returns false for a track that is not in the menu. None is Off.
    pub(super) fn hold_subtitle(&mut self, id: Option<&str>) -> bool {
        let known = id.is_none_or(|id| self.subtitles.iter().any(|track| track == id));
        if known {
            self.held_subtitle = Some(id.map(str::to_owned));
        }
        known
    }

    /// Hold what is on screen now, whatever the menu lists.
    pub(super) fn keep_subtitle(&mut self, id: &str) {
        self.held_subtitle = Some(Some(id.to_owned()));
    }

    pub(super) fn held_subtitle(&self) -> Option<Option<String>> {
        self.held_subtitle.clone()
    }

    /// The input has taken it, or another choice replaces it.
    pub(super) fn drop_held_subtitle(&mut self) {
        self.held_subtitle = None;
    }
}

pub(super) fn audio_tracks(info: &gst_play::PlayMediaInfo) -> Vec<AudioTrack> {
    gst_play::Play::audio_streams(info)
        .iter()
        .enumerate()
        .map(|(index, track)| AudioTrack {
            id: track.stream_id().to_string(),
            label: audio_label(track, index),
            title: stream_title(track.tags()),
            language: track
                .tags()
                .and_then(|tags| Some(tags.get::<gst::tags::LanguageCode>()?.get().to_owned()))
                .or_else(|| track.language().map(Into::into)),
        })
        .collect()
}

/// The track to select in place of GstPlay's own choice, if the file asks for one.
pub(super) fn default_audio_id(collection: &gst::StreamCollection) -> Option<String> {
    let mut skipped_disabled = false;
    let mut first_enabled = None;
    for stream in collection.iter() {
        let flags = stream.stream_flags();
        if stream.stream_type() != gst::StreamType::AUDIO
            || flags.contains(gst::StreamFlags::SPARSE)
        {
            continue;
        }
        if flags.contains(gst::StreamFlags::UNSELECT) {
            skipped_disabled = true;
            continue;
        }
        if flags.contains(gst::StreamFlags::SELECT) {
            return stream.stream_id().map(String::from);
        }
        // qtdemux marks disabled tracks UNSELECT and leaves enabled
        // tracks unflagged. Only intervene if the first track was disabled.
        first_enabled.get_or_insert_with(|| (skipped_disabled, stream.stream_id()));
    }
    first_enabled
        .and_then(|(override_first, id)| override_first.then_some(id).flatten().map(String::from))
}

pub(super) fn stream_index(
    selected: &str,
    mut ids: impl Iterator<Item = impl AsRef<str>>,
) -> Option<u32> {
    ids.position(|id| id.as_ref() == selected)
        .and_then(|index| u32::try_from(index).ok())
}

pub(super) fn stream_title(tags: Option<gst::TagList>) -> Option<String> {
    tags.and_then(|tags| tags.get::<gst::tags::Title>())
        .map(|value| limit_title(value.get()).to_owned())
}

fn audio_label(stream: &gst_play::PlayAudioInfo, index: usize) -> String {
    stream_title(stream.tags())
        .or_else(|| stream.language().map(|value| value.to_string()))
        .unwrap_or_else(|| format!("Track {}", index + 1))
}
