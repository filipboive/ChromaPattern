//! Conservative external subtitle discovery and per-series preferences.

mod catalog;
pub use catalog::{Catalog, CatalogSearch, EpisodeFiles, Publication};
mod discovery;
use discovery::{discover, discover_for_episode};
mod filename;
pub(crate) use filename::SUBTITLE_EXTENSIONS;
pub mod language;
mod playback;
pub use playback::{PlaybackAction, PlaybackSelection};
mod preferences;
pub use preferences::SubtitleScope;
pub(crate) use preferences::repair_preferences;
mod scan;
pub mod tracks;
use filename::{SubtitleName, is_subtitle};
use tracks::TrackHint;

use gio::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SubtitleMode {
    #[default]
    Automatic,
    Off,
    Preferred {
        #[serde(default)]
        language: Option<String>,
        #[serde(default)]
        variant: SubtitleVariant,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        track: Option<TrackHint>,
    },
}

impl SubtitleMode {
    pub fn preferred_language(&self) -> Option<&str> {
        match self {
            Self::Preferred { language, .. } => language.as_deref(),
            Self::Automatic | Self::Off => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleVariant {
    #[default]
    Any,
    Default,
    Forced,
    Sdh,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SubtitleOverride {
    Off,
    File { uri: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubtitleSeed {
    pub episode_key: String,
    pub episode_uri: String,
    pub subtitle_uri: String,
}

/// Per-series settings. Missing fields in older preference files use defaults.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct SubtitlePreferences {
    /// A user-selected directory URI. It may represent a portal document grant.
    pub folder: Option<String>,
    pub mode: SubtitleMode,
    /// Episode key -> an explicit Off or file choice.
    pub overrides: HashMap<String, SubtitleOverride>,
    /// A confirmed example pair; only its strict episode token pattern is used.
    pub seed: Option<SubtitleSeed>,
    /// Settings of a newer version. Every edit writes them back.
    #[serde(flatten)]
    pub unknown: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Episode {
    pub key: String,
    pub uri: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Candidate {
    /// URI retains the original portal-granted path when the file came through
    /// the document portal, so playback can reuse that grant.
    pub uri: String,
    pub label: String,
    pub language: Option<String>,
    pub variant: SubtitleVariant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EpisodeMatches {
    episode_key: String,
    /// Strong candidates that may participate in Automatic/Preferred selection.
    candidates: Vec<Candidate>,
    /// Candidates inferred from a confirmed seed. These are review-only.
    seed_suggestions: Vec<Candidate>,
    /// The bounded scan hit a limit or could not enumerate a location.
    incomplete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionStatus {
    Automatic,
    Preferred,
    Manual,
    Off,
    Ambiguous,
    Missing,
    Incomplete,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub status: SelectionStatus,
    selected: Option<Candidate>,
}

impl Selection {
    pub fn candidate(&self) -> Option<&Candidate> {
        self.selected.as_ref()
    }
}

/// Resolve a scan without I/O. EpisodeFiles can additionally supply a
/// verified correction for a file outside the scan.
fn resolve(
    episode_key: &str,
    matches: &EpisodeMatches,
    preferences: &SubtitlePreferences,
) -> Selection {
    match (&preferences.mode, preferences.overrides.get(episode_key)) {
        (SubtitleMode::Off, _) | (_, Some(SubtitleOverride::Off)) => {
            selection(SelectionStatus::Off, None)
        }
        (_, Some(SubtitleOverride::File { uri })) => match matches.find(uri) {
            Some(file) => selection(SelectionStatus::Manual, Some(file.clone())),
            None => selection(SelectionStatus::Unavailable, None),
        },
        (_, None) if matches.incomplete => selection(SelectionStatus::Incomplete, None),
        (SubtitleMode::Automatic, None) => match matches.candidates.as_slice() {
            [candidate] => selection(SelectionStatus::Automatic, Some(candidate.clone())),
            [] => selection(SelectionStatus::Missing, None),
            _ => selection(SelectionStatus::Ambiguous, None),
        },
        (
            SubtitleMode::Preferred {
                language,
                variant,
                track,
            },
            None,
        ) => tracks::preferred_file(
            &matches.candidates,
            language.as_deref(),
            variant,
            track.as_ref(),
        ),
    }
}

fn selection(status: SelectionStatus, selected: Option<Candidate>) -> Selection {
    Selection { status, selected }
}

/// Build a displayable candidate from a manually selected subtitle URI without
/// filesystem I/O. Its name alone is no evidence of a match or availability.
pub fn candidate_for_uri(uri: &str) -> Option<Candidate> {
    let label = filename::uri_basename(uri)?;
    if !is_subtitle(&label) {
        return None;
    }
    let name = SubtitleName::read(&label);
    Some(Candidate {
        uri: uri.to_string(),
        label,
        language: name.language,
        variant: name.variant,
    })
}

/// Verify an explicit file on a worker before offering it in a menu.
fn checked_candidate(uri: &str) -> Option<Candidate> {
    let candidate = candidate_for_uri(uri)?;
    let file = gio::File::for_uri(uri);
    let info = file
        .query_info(
            "standard::type",
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .ok()?;
    (info.file_type() == gio::FileType::Regular).then_some(candidate)
}
