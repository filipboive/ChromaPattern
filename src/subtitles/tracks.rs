//! Match the user's choice by language and kind across episode-specific
//! stream IDs, filenames and track order. Never promote an unknown language.
use super::{
    Candidate, Selection, SelectionStatus, SubtitleMode, SubtitleVariant,
    filename::{TagWord, is_sdh, normalize_stem, strip_extension, tag_words},
    language::{language_name, normalize_language},
    selection,
};
use crate::{chapters::limit_title, player::SubtitleTrack};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Only used to break ties *within* a language and variant. A name is never
/// treated as a URI or as evidence that a file belongs to another episode.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum TrackHint {
    Embedded {
        title: Option<String>,
        duplicate: Option<(usize, usize)>,
    },
    File {
        name: String,
        numbered: Option<(usize, usize)>,
    },
}

fn known_language(value: &str) -> Option<String> {
    let code = normalize_language(value.split(['-', '_']).next()?.trim());
    language_name(&code).map(|_| code)
}

pub fn track_language(track: &SubtitleTrack) -> Option<String> {
    if track.external_uri.is_some() {
        return None;
    }
    // Some dual-audio releases tag the full English track with the audio
    // language. An explicit "English Subtitles" title is more specific.
    let title = normalize_stem(track.title.as_deref().unwrap_or_default());
    let named = title.split_whitespace().find_map(|word| {
        let code = known_language(word)?;
        language_name(&code)?
            .eq_ignore_ascii_case(word)
            .then_some(code)
    });
    named.or_else(|| track.language.as_deref().and_then(known_language))
}

fn track_variant(track: &SubtitleTrack) -> SubtitleVariant {
    let title = normalize_stem(track.title.as_deref().unwrap_or_default());
    if title
        .split_whitespace()
        .any(|word| matches!(word, "forced" | "signs" | "foreign"))
    {
        SubtitleVariant::Forced
    } else if title.split_whitespace().any(is_sdh) || title.contains("hearing impaired") {
        SubtitleVariant::Sdh
    } else {
        SubtitleVariant::Default
    }
}

/// Only use an ordinal for embedded tracks with indistinguishable metadata.
/// It is relative to that group, so other languages can move freely.
fn duplicate_positions(tracks: &[SubtitleTrack]) -> HashMap<&str, (usize, usize)> {
    let mut groups = HashMap::new();
    for track in tracks {
        if let Some(language) = track_language(track) {
            groups
                .entry((language, &track.title))
                .or_insert_with(Vec::new)
                .push(track.id.as_str());
        }
    }
    let mut positions = HashMap::new();
    for group in groups.values().filter(|group| group.len() > 1) {
        for (index, id) in group.iter().enumerate() {
            positions.insert(*id, (index, group.len()));
        }
    }
    positions
}

fn track_number(candidate: &Candidate) -> Option<u32> {
    let (prefix, _) = candidate.label.split_once('_')?;
    prefix.parse().ok()
}

/// Some packs renumber all their tracks between episodes. Only compare
/// relative positions in a group of uniquely numbered, otherwise equal tracks.
fn numbered_group<'a>(group: &[&'a Candidate]) -> Option<Vec<&'a Candidate>> {
    let mut numbered = group
        .iter()
        .map(|c| Some((track_number(c)?, *c)))
        .collect::<Option<Vec<_>>>()?;
    numbered.sort_unstable_by_key(|(number, _)| *number);
    if numbered.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return None;
    }
    Some(numbered.into_iter().map(|(_, c)| c).collect())
}

impl SubtitleMode {
    pub fn from_file(file: &Candidate, candidates: &[Candidate]) -> Option<Self> {
        let language = known_language(file.language.as_deref()?)?;
        let group = candidates
            .iter()
            .filter(|c| c.language == file.language && c.variant == file.variant)
            .collect::<Vec<_>>();
        let numbered = numbered_group(&group).and_then(|tracks| {
            let index = tracks.iter().position(|c| c.uri == file.uri)?;
            Some((index, tracks.len()))
        });
        Some(Self::Preferred {
            language: Some(language),
            variant: file.variant.clone(),
            track: Some(TrackHint::File {
                name: file_hint(file),
                numbered,
            }),
        })
    }

    pub fn from_embedded(track: &SubtitleTrack, tracks: &[SubtitleTrack]) -> Option<Self> {
        Some(Self::Preferred {
            language: Some(track_language(track)?),
            variant: track_variant(track),
            track: Some(TrackHint::Embedded {
                title: track.title.clone(),
                duplicate: duplicate_positions(tracks).get(track.id.as_str()).copied(),
            }),
        })
    }

    /// For the same file only: a track without a known language is found again
    /// by its place among the embedded ones.
    pub fn from_place(track: &SubtitleTrack, tracks: &[SubtitleTrack]) -> Option<Self> {
        let mut embedded = tracks.iter().filter(|t| t.external_uri.is_none());
        let count = embedded.clone().count();
        let index = embedded.position(|t| t.id == track.id)?;
        Some(Self::Preferred {
            language: None,
            variant: SubtitleVariant::Any,
            track: Some(TrackHint::Embedded {
                title: track.title.clone(),
                duplicate: Some((index, count)),
            }),
        })
    }

    pub fn embedded_match<'a>(&self, tracks: &'a [SubtitleTrack]) -> Option<&'a SubtitleTrack> {
        let Self::Preferred {
            language,
            variant,
            track,
        } = self
        else {
            return None;
        };
        let Some(language) = language else {
            let Some(TrackHint::Embedded {
                title,
                duplicate: Some((index, count)),
            }) = track
            else {
                return None;
            };
            let mut embedded = tracks.iter().filter(|t| t.external_uri.is_none());
            return (embedded.clone().count() == *count)
                .then(|| embedded.nth(*index))
                .flatten()
                .filter(|t| t.title == *title);
        };
        let language = normalize_language(language);
        let mut matching = tracks
            .iter()
            .filter(|candidate| {
                track_language(candidate).as_ref() == Some(&language)
                    && (*variant == SubtitleVariant::Any || track_variant(candidate) == *variant)
            })
            .collect::<Vec<_>>();
        if *variant == SubtitleVariant::Any
            && matching
                .iter()
                .any(|c| track_variant(c) == SubtitleVariant::Default)
        {
            matching.retain(|c| track_variant(c) == SubtitleVariant::Default);
        }
        if let [only] = matching.as_slice() {
            return Some(only);
        }
        let Some(TrackHint::Embedded { title, duplicate }) = track else {
            return None;
        };
        // Compare saved and embedded titles at the same length limit.
        let title = title.as_deref().map(limit_title);
        matching.retain(|candidate| candidate.title.as_deref() == title);
        if let [only] = matching.as_slice() {
            return Some(only);
        }
        let (index, count) = (*duplicate)?;
        if count != matching.len() {
            return None;
        }
        matching.get(index).copied()
    }
}

pub(super) fn preferred_file(
    candidates: &[Candidate],
    language: Option<&str>,
    variant: &SubtitleVariant,
    track: Option<&TrackHint>,
) -> Selection {
    let language = language.map(normalize_language);
    let mut matching = candidates
        .iter()
        .filter(|c| {
            language.as_ref().is_none_or(|wanted| {
                c.language.as_deref().map(normalize_language).as_ref() == Some(wanted)
            }) && (*variant == SubtitleVariant::Any || c.variant == *variant)
        })
        .collect::<Vec<_>>();
    if language.is_some()
        && *variant == SubtitleVariant::Any
        && matching
            .iter()
            .any(|c| c.variant == SubtitleVariant::Default)
    {
        matching.retain(|c| c.variant == SubtitleVariant::Default);
    }
    let selected = match matching.as_slice() {
        [] => return selection(SelectionStatus::Missing, None),
        [only] => Some(*only),
        _ if language.is_some() => break_file_tie(&matching, track),
        _ => None,
    };
    match selected {
        Some(file) => selection(SelectionStatus::Preferred, Some(file.clone())),
        None => selection(SelectionStatus::Ambiguous, None),
    }
}

// Preserve language-region suffixes (e.g. pt-BR vs pt-PT) without
// carrying episode titles forward to the next file.
fn file_hint(file: &Candidate) -> String {
    let name = normalize_stem(strip_extension(&file.label));
    let words = name.split_whitespace().collect::<Vec<_>>();
    let tags = tag_words(&words);
    let start = tags
        .iter()
        .rposition(|t| matches!(t, TagWord::Other))
        .map_or(0, |i| i + 1);
    if track_number(file).is_some() || start == words.len() {
        name
    } else {
        words[start..].join(" ")
    }
}

fn break_file_tie<'a>(group: &[&'a Candidate], hint: Option<&TrackHint>) -> Option<&'a Candidate> {
    if let Some(TrackHint::File { name, numbered }) = hint {
        let mut named = group
            .iter()
            .copied()
            .filter(|file| file_hint(file) == *name);
        if let Some(first) = named.next() {
            return named.next().is_none().then_some(first);
        }
        let (index, count) = (*numbered)?;
        if count == group.len() {
            return numbered_group(group)?.get(index).copied();
        }
        return None;
    }
    // A language-only choice on a numbered pack starts with its first
    // ordinary track. Never guess between unrelated unnumbered files.
    if group
        .iter()
        .all(|file| file.variant == SubtitleVariant::Default)
    {
        return numbered_group(group)?.first().copied();
    }
    None
}

pub fn embedded_labels(tracks: &[SubtitleTrack]) -> Vec<String> {
    let duplicates = duplicate_positions(tracks);
    tracks
        .iter()
        .enumerate()
        .map(|(index, track)| {
            let label = embedded_label(track, index);
            match duplicates.get(track.id.as_str()) {
                Some((position, _)) => format!("{label} · {}", position + 1),
                None => label,
            }
        })
        .collect()
}

fn embedded_label(track: &SubtitleTrack, index: usize) -> String {
    let name = track_language(track).as_deref().and_then(language_name);
    match (name, track.title.as_deref()) {
        (Some(name), Some(title)) if !title.to_lowercase().contains(&name.to_lowercase()) => {
            format!("{name} — {title}")
        }
        (_, Some(title)) => title.to_owned(),
        (Some(name), None) => name.to_owned(),
        _ => format!("Track {}", index + 1),
    }
}

pub fn file_labels(candidates: &[Candidate]) -> Vec<(String, &Candidate)> {
    let mut counts = HashMap::new();
    for file in candidates {
        *counts.entry((&file.language, &file.variant)).or_insert(0) += 1;
    }
    let mut files = candidates
        .iter()
        .map(|file| {
            let duplicate = counts[&(&file.language, &file.variant)] > 1;
            (file_label(file, duplicate), file)
        })
        .collect::<Vec<_>>();
    files.sort_by_cached_key(|(label, file)| {
        (
            file_label(file, false).to_lowercase(),
            track_number(file),
            label.to_lowercase(),
        )
    });
    files
}

fn file_label(file: &Candidate, duplicate: bool) -> String {
    let Some(name) = file.language.as_deref().and_then(language_name) else {
        return file.label.clone();
    };
    let label = match file.variant {
        SubtitleVariant::Sdh => format!("{name} (SDH)"),
        SubtitleVariant::Forced => format!("{name} (Forced)"),
        _ => name.to_owned(),
    };
    if duplicate {
        return match track_number(file) {
            Some(number) => format!("{label} · {number}"),
            None => format!("{label} — {}", file.label),
        };
    }
    label
}
