//! Which audio track the user picked for a film or a series, and how to find it
//! again when the film is opened another time or in another episode.
//!
//! The choices have a file of their own. Older versions leave it alone, and
//! neither its damage nor its edits can reach the subtitle settings.
use crate::{
    player::AudioTrack,
    state_file::{
        Repair, app_data_dir, lock_state_file, playback_preferences, repair, unix_seconds,
        update_json_object, valid_entries,
    },
    subtitles::{SubtitleScope, language::normalize_language},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

pub(crate) const FILE_NAME: &str = "audio_preferences.json";

type Choices = HashMap<String, AudioChoice>;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct AudioChoice {
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    /// The place among tracks that share language and title, and their number.
    #[serde(skip_serializing_if = "Option::is_none")]
    duplicate: Option<(usize, usize)>,
    /// What the file itself calls the track. Episodes number theirs differently,
    /// so a choice for a series does not have it.
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<String>,
    /// Details from a newer version.
    #[serde(flatten)]
    unknown: serde_json::Map<String, serde_json::Value>,
}

/// GStreamer builds an ID from a hash of the URI and what the demuxer adds. The
/// hash differs between two grants for one file. The rest is from the file: the
/// number and UID of a Matroska track, the ID of an MP4 track or a PID.
fn stream_in_file(id: &str) -> Option<&str> {
    id.split_once('/').map(|(_, rest)| rest)
}

/// The order of the demuxer. GStreamer puts the default tracks of a file first
/// once an external subtitle is attached, so the order of the list says nothing.
fn in_file_order(tracks: &[AudioTrack]) -> Vec<&AudioTrack> {
    let mut tracks: Vec<_> = tracks.iter().collect();
    tracks.sort_by(|a, b| a.id.cmp(&b.id));
    tracks
}

fn language(track: &AudioTrack) -> Option<String> {
    let code = track.language.as_deref()?.split(['-', '_']).next()?.trim();
    let code = normalize_language(code);
    let unknown = matches!(code.as_str(), "" | "und" | "unk" | "mis" | "mul" | "zxx");
    (!unknown).then_some(code)
}

/// A commentary or a description of the picture. Only a click may lead there.
fn is_supplement(track: &AudioTrack) -> bool {
    // Languages build words around these, as in "Synbeskrivning" and "Komentář".
    const PARTS: [&str; 15] = [
        "comment",
        "comentari",
        "comentári",
        "komment",
        "koment",
        "комментар",
        "コメンタリ",
        "解説",
        "descri",
        "audiodes",
        "beskriv",
        "beschreib",
        "syntolk",
        "synstolk",
        "hörfilm",
    ];
    let title = track.title.as_deref().unwrap_or_default().to_lowercase();
    PARTS.iter().any(|part| title.contains(part))
        || title
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| matches!(word, "ad" | "dvs" | "blind" | "impaired"))
}

impl AudioChoice {
    /// For the same file only.
    pub(crate) fn in_file(id: &str, tracks: &[AudioTrack]) -> Option<Self> {
        let choice = Self {
            stream: stream_in_file(id).map(str::to_owned),
            ..Self::of(id, tracks)?
        };
        (choice.stream.is_some() || choice.language.is_some()).then_some(choice)
    }

    /// For any episode. Without a language there is nothing to look for there.
    pub(crate) fn in_series(id: &str, tracks: &[AudioTrack]) -> Option<Self> {
        Self::of(id, tracks).filter(|choice| choice.language.is_some())
    }

    fn of(id: &str, tracks: &[AudioTrack]) -> Option<Self> {
        let picked = tracks.iter().find(|track| track.id == id)?;
        let code = language(picked);
        let mut same = in_file_order(tracks)
            .into_iter()
            .filter(|track| track.title == picked.title && language(track) == code);
        let count = same.clone().count();
        let index = same.position(|track| track.id == id)?;
        Some(Self {
            language: code,
            title: picked.title.clone(),
            duplicate: (count > 1).then_some((index, count)),
            ..Self::default()
        })
    }

    /// The track to play, or None for the file's own default. `default` is that
    /// default, where the file names one.
    pub(crate) fn find<'a>(
        &self,
        tracks: &'a [AudioTrack],
        default: Option<&str>,
    ) -> Option<&'a AudioTrack> {
        let same_stream = |track: &&AudioTrack| {
            self.stream.is_some()
                && stream_in_file(&track.id) == self.stream.as_deref()
                && self.agrees(track)
        };
        if let Some(track) = tracks.iter().find(same_stream) {
            return Some(track);
        }
        let wanted = self.language.as_ref()?;
        let spoken: Vec<_> = in_file_order(tracks)
            .into_iter()
            .filter(|track| language(track).as_ref() == Some(wanted))
            .collect();
        let mut alike = spoken.clone();
        alike.retain(|track| track.title == self.title);
        if let Some((index, count)) = self.duplicate
            && alike.len() == count
        {
            return alike.get(index).copied();
        }
        if alike.is_empty() {
            alike = spoken;
            alike.retain(|track| !is_supplement(track));
        }
        let by_default = alike
            .iter()
            .find(|track| Some(track.id.as_str()) == default);
        by_default.or(alike.first()).copied()
    }

    /// Another file at the same path can number its tracks the same way. Tags
    /// can also arrive late, so a missing one says nothing.
    fn agrees(&self, track: &AudioTrack) -> bool {
        fn differ<T: PartialEq>(ours: &Option<T>, theirs: &Option<T>) -> bool {
            ours.is_some() && theirs.is_some() && ours != theirs
        }
        // The language came with the tags, so then there was no title either.
        let was_plain = self.language.is_some() && self.title.is_none();
        !differ(&self.language, &language(track))
            && !differ(&self.title, &track.title)
            && !(was_plain && is_supplement(track))
    }
}

fn path() -> io::Result<PathBuf> {
    Ok(app_data_dir()?.join(FILE_NAME))
}

/// A damaged choice counts as none, and the others stay in use.
pub(crate) fn load(scope: &SubtitleScope) -> (Option<AudioChoice>, Option<io::Error>) {
    load_at(path(), scope)
}

fn load_at(
    path: io::Result<PathBuf>,
    scope: &SubtitleScope,
) -> (Option<AudioChoice>, Option<io::Error>) {
    let (all, error): (Choices, _) = playback_preferences(path, |raw| valid_entries(&raw));
    (scope.keys().find_map(|key| all.get(key).cloned()), error)
}

/// None forgets what was saved.
pub(crate) fn save(scope: &SubtitleScope, choice: Option<AudioChoice>) -> io::Result<()> {
    save_at(&path()?, scope, choice)
}

fn save_at(path: &Path, scope: &SubtitleScope, choice: Option<AudioChoice>) -> io::Result<()> {
    let _lock = lock_state_file(path)?;
    update_json_object(path, |all: &mut Choices| {
        // The folder's own choice counts only while the show has none.
        for key in scope.keys() {
            all.remove(key);
        }
        if let (Some(key), Some(choice)) = (scope.keys().next(), choice) {
            all.insert(key.to_owned(), choice);
        }
        Ok(())
    })?;
    Ok(())
}

/// Lets edits work again after the file was damaged. See `state_file::repair`.
pub(crate) fn repair_choices() -> io::Result<Option<Repair>> {
    repair(&path()?, unix_seconds(), |raw| -> Choices {
        valid_entries(&raw)
    })
}
