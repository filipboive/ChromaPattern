//! Decide what can be attached now and what has to wait for stream tags.

use super::{
    Candidate, Episode, EpisodeFiles, Selection, SelectionStatus, SubtitleMode,
    SubtitlePreferences, discover_for_episode, tracks::TrackHint,
};
use crate::player::{SubtitleChoice, SubtitleTrack};

#[derive(Debug, PartialEq, Eq)]
pub enum PlaybackSelection {
    Direct(SubtitleChoice),
    Embedded {
        mode: SubtitleMode,
        fallback: Option<String>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum PlaybackAction {
    Set(SubtitleChoice),
    SelectId(String),
    AwaitTags(PlaybackSelection),
}

impl Episode {
    /// Called on the lookup worker, once the scope's pending writes finish.
    pub fn for_playback(
        &self,
        series_uris: &[String],
        preferences: SubtitlePreferences,
    ) -> (Vec<Candidate>, PlaybackSelection) {
        let matches = discover_for_episode(self, series_uris, &preferences);
        let files = EpisodeFiles::read(matches, &preferences);
        let selection = files.selection(&preferences);
        let menu = files.menu(preferences.overrides.get(&self.key));
        (menu, PlaybackSelection::new(preferences.mode, selection))
    }
}

impl PlaybackSelection {
    fn new(mode: SubtitleMode, choice: Selection) -> Self {
        // Only an inferred choice may give way to an embedded track.
        if matches!(
            choice.status,
            SelectionStatus::Off | SelectionStatus::Unavailable
        ) {
            return Self::Direct(SubtitleChoice::Off);
        }
        let file = choice.selected.map(|candidate| candidate.uri);
        if choice.status != SelectionStatus::Manual
            && let SubtitleMode::Preferred {
                language, track, ..
            } = &mode
            && (matches!(track, Some(TrackHint::Embedded { .. }))
                || (language.is_some() && file.is_none()))
        {
            return Self::Embedded {
                mode,
                fallback: file,
            };
        }
        Self::Direct(match file {
            Some(uri) => SubtitleChoice::External(uri),
            None if mode == SubtitleMode::Automatic => SubtitleChoice::Default,
            None => SubtitleChoice::Off,
        })
    }

    pub fn before_preroll(&self) -> SubtitleChoice {
        match self {
            Self::Direct(choice) => choice.clone(),
            Self::Embedded { .. } => SubtitleChoice::EmbeddedPreference,
        }
    }

    /// A file accepted before preroll needs no second switch. An embedded
    /// preference always needs a stream list, even after an early handoff.
    pub fn deferred(self, accepted: bool) -> Option<Self> {
        (!accepted || matches!(self, Self::Embedded { .. })).then_some(self)
    }

    /// No command until the first list. With a list, preselect the matching
    /// ID or suppress the wrong default track. Keep the plan for later tags.
    pub fn before_resume<'a>(&self, tracks: &'a [SubtitleTrack]) -> Option<Option<&'a str>> {
        let Self::Embedded { mode, .. } = self else {
            return None;
        };
        if tracks.is_empty() {
            return None;
        }
        Some(mode.embedded_match(tracks).map(|track| track.id.as_str()))
    }

    pub fn after_preroll(self, tracks: &[SubtitleTrack]) -> PlaybackAction {
        let (mode, fallback) = match self {
            Self::Direct(choice) => return PlaybackAction::Set(choice),
            Self::Embedded { mode, fallback } => (mode, fallback),
        };
        if let Some(track) = mode.embedded_match(tracks) {
            PlaybackAction::SelectId(track.id.clone())
        } else if let Some(uri) = fallback {
            PlaybackAction::Set(SubtitleChoice::External(uri))
        } else {
            PlaybackAction::AwaitTags(Self::Embedded {
                mode,
                fallback: None,
            })
        }
    }
}
