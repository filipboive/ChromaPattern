//! Route each file from one bounded scan to the videos it can name.
//!
//! A target gets a row. A sibling contributes to ambiguity, title ownership
//! and seed recognition, but never gets a row or contributes a search root.

use super::{
    Candidate, Episode, EpisodeMatches, SubtitlePreferences, SubtitleSeed, SubtitleVariant,
    filename::{
        EpisodeIdentity, SubtitleName, episode_identity, normalize_stem, strip_extension,
        uri_basename,
    },
    scan::{SubtitleFile, collect_subtitle_files},
};
use std::collections::HashMap;

/// Review all the targets together, preserving their order and keys.
pub(super) fn discover(
    episodes: &[Episode],
    preferences: &SubtitlePreferences,
) -> Vec<EpisodeMatches> {
    search(episodes, std::iter::empty(), preferences)
}

/// Only search the current episode's folders, even in a very large series.
pub(super) fn discover_for_episode(
    episode: &Episode,
    series_uris: &[String],
    preferences: &SubtitlePreferences,
) -> EpisodeMatches {
    let siblings = series_uris
        .iter()
        .map(String::as_str)
        .filter(|uri| *uri != episode.uri);
    search(std::slice::from_ref(episode), siblings, preferences)
        .pop()
        .expect("one row per target")
}

struct Video<'a> {
    uri: &'a str,
    stem: String,
    identity: Option<EpisodeIdentity>,
}

impl<'a> Video<'a> {
    fn read(uri: &'a str) -> Self {
        let name = uri_basename(uri).unwrap_or_default();
        let stem = strip_extension(&name);
        Self {
            uri,
            stem: normalize_stem(stem),
            identity: episode_identity(stem),
        }
    }
}

fn search<'s>(
    targets: &[Episode],
    siblings: impl Iterator<Item = &'s str>,
    preferences: &SubtitlePreferences,
) -> Vec<EpisodeMatches> {
    let videos: Vec<_> = targets.iter().map(|e| Video::read(&e.uri)).collect();
    let single = match videos.as_slice() {
        [video] => video.identity.as_ref(),
        _ => None,
    };
    let scan = collect_subtitle_files(targets, preferences, single);
    let mut rows: Vec<_> = targets
        .iter()
        .map(|target| EpisodeMatches {
            episode_key: target.key.clone(),
            candidates: Vec::new(),
            seed_suggestions: Vec::new(),
            incomplete: scan.incomplete,
        })
        .collect();
    if scan.files.is_empty() {
        return rows;
    }

    let seed = preferences.seed.as_ref();
    let mut index = Index::new(&videos, seed);
    let mut dedicated = scan.dedicated;
    for uri in siblings {
        dedicated = false;
        index.observe_sibling(uri, seed);
    }
    for file in &scan.files {
        if dedicated {
            // The scan proved this is a lone movie with a language-only pack.
            let stem = &videos[0].stem;
            let language = file
                .name
                .title_language(stem)
                .unwrap_or_else(|| file.name.language.clone());
            rows[0].candidates.push(file.candidate(language));
        } else {
            index.route(file, &mut rows);
        }
    }
    for row in &mut rows {
        row.candidates.sort_by_key(|c| c.label.to_lowercase());
        row.seed_suggestions.sort_by_key(|c| c.label.to_lowercase());
    }
    rows
}

#[derive(Clone, Copy)]
struct EpisodeTarget<'a> {
    row: usize,
    stem: &'a str,
    identity: &'a EpisodeIdentity,
}

#[derive(Default)]
struct EpisodeGroup<'a> {
    count: usize,
    targets: Vec<EpisodeTarget<'a>>,
}

impl<'a> EpisodeGroup<'a> {
    /// Most numbers have just one video. If several series share a number,
    /// keep only the unambiguous prefixes, in lookup order. A bare number
    /// isn't a series name, so two bare numbers don't form a named group.
    fn index_prefixes(&mut self) {
        if self.targets.len() < 2 {
            return;
        }
        self.targets.sort_unstable_by_key(|t| &t.identity.prefix);
        self.targets = self
            .targets
            .chunk_by(|a, b| a.identity.matches(b.identity))
            .filter_map(|group| match group {
                [only] => Some(*only),
                _ => None,
            })
            .collect();
    }

    fn named(&self, prefix: &str) -> &[EpisodeTarget<'a>] {
        match self
            .targets
            .binary_search_by_key(&prefix, |target| target.identity.prefix.as_str())
        {
            Ok(index) => std::slice::from_ref(&self.targets[index]),
            Err(_) => &[],
        }
    }

    /// The directory supplied this number when present. An episode inside
    /// that folder may omit the season, but can't name a different episode.
    fn recipients(&self, file: &SubtitleFile) -> &[EpisodeTarget<'a>] {
        let directory = file.directory_identity.as_ref();
        if let Some(name) = &file.name.identity {
            if let Some(folder) = directory
                && (name.episode != folder.episode
                    || (name.season != 0 && name.season != folder.season))
            {
                return &[];
            }
            if !name.prefix.is_empty() {
                return self.named(&name.prefix);
            }
        }
        match directory {
            Some(folder) if !folder.prefix.is_empty() => self.named(&folder.prefix),
            Some(_) => &self.targets,
            None if file.allow_prefixless_identity && self.count == 1 => &self.targets,
            None => &[],
        }
    }
}

#[derive(Default)]
struct Index<'a> {
    /// Even two cuts of one numbered episode can have distinct exact names.
    exact: HashMap<&'a str, Vec<EpisodeTarget<'a>>>,
    /// Only unambiguous identities participate in inference by number.
    numbers: HashMap<(u32, u32), EpisodeGroup<'a>>,
    /// A title with no rows still prevents a shorter title from claiming it.
    titles: HashMap<String, Vec<usize>>,
    alias: Option<SeedAlias>,
}

impl<'a> Index<'a> {
    fn new(videos: &'a [Video], seed: Option<&SubtitleSeed>) -> Self {
        let mut index = Self::default();
        let need_titles = videos.iter().any(|video| video.identity.is_none());
        for (row, video) in videos.iter().enumerate() {
            if need_titles {
                let titles = index.titles.entry(video.stem.clone()).or_default();
                if video.identity.is_none() {
                    titles.push(row);
                }
            }
            let Some(identity) = &video.identity else {
                continue;
            };
            if let Some(seed) = seed.filter(|seed| seed.episode_uri == video.uri) {
                index.alias = SeedAlias::read(identity, seed);
            }
            let target = EpisodeTarget {
                row,
                stem: &video.stem,
                identity,
            };
            index.exact.entry(target.stem).or_default().push(target);
            let number = index.numbers.entry(identity.number()).or_default();
            number.count += 1;
            number.targets.push(target);
        }
        for number in index.numbers.values_mut() {
            number.index_prefixes();
        }
        index
    }

    /// Playback has only one target. Don't retain all the other episodes'
    /// titles or counts when only one number is of interest.
    fn observe_sibling(&mut self, uri: &str, seed: Option<&SubtitleSeed>) {
        let Some(name) = uri_basename(uri) else {
            return;
        };
        let stem = strip_extension(&name);
        if !self.titles.is_empty() {
            self.titles.entry(normalize_stem(stem)).or_default();
            return;
        }
        let Some(identity) = episode_identity(stem) else {
            return;
        };
        if let Some(number) = self.numbers.get_mut(&identity.number()) {
            number.count += 1;
            number
                .targets
                .retain(|target| !target.identity.matches(&identity));
        }
        if let Some(seed) = seed.filter(|seed| seed.episode_uri == uri) {
            self.alias = SeedAlias::read(&identity, seed);
        }
    }

    fn route(&self, file: &SubtitleFile, rows: &mut [EpisodeMatches]) {
        let token = file
            .directory_identity
            .as_ref()
            .or(file.name.identity.as_ref());
        let group = token.and_then(|id| self.numbers.get(&id.number()));

        // An exact name and a matching episode token can claim the same
        // file. Give each target just one chance, with the same folder veto.
        let core = file.name.core.as_str();
        let exact = self.exact.get(core).into_iter().flatten();
        let numbered = group
            .into_iter()
            .flat_map(|group| group.recipients(file))
            .filter(|target| target.stem != core);
        for target in exact.chain(numbered) {
            if file.in_folder_for(target.identity) {
                let candidate = file.for_episode(target.stem);
                rows[target.row].candidates.push(candidate);
            }
        }

        // The example can also suggest this file for a different series.
        if let (Some(alias), Some(group)) = (&self.alias, group)
            && let [target] = group.named(&alias.video_prefix)
            && target.stem != core
            && file.in_folder_for(target.identity)
            && alias.suggests(target.identity, file)
        {
            let candidate = file.for_episode(target.stem);
            rows[target.row].seed_suggestions.push(candidate);
        }

        if !self.titles.is_empty() {
            for prefix in file.name.title_prefixes() {
                if let Some(titles) = self.titles.get(prefix)
                    && let Some(language) = file.name.title_language(prefix)
                {
                    for &row in titles {
                        rows[row].candidates.push(file.candidate(language.clone()));
                    }
                    break;
                }
            }
        }
    }
}

impl SubtitleFile {
    fn in_folder_for(&self, video: &EpisodeIdentity) -> bool {
        self.directory_identity
            .as_ref()
            .is_none_or(|directory| directory.contains_episode(video))
    }

    fn for_episode(&self, stem: &str) -> Candidate {
        // A language word in the video title isn't a subtitle tag.
        let language = self
            .name
            .anchored_remainder(stem)
            .unwrap_or_else(|| self.name.language.clone());
        self.candidate(language)
    }

    fn candidate(&self, language: Option<String>) -> Candidate {
        Candidate {
            uri: self.uri.clone(),
            label: self.name.label.clone(),
            language: language.or_else(|| self.folder_language.clone()),
            variant: self.variant.clone(),
        }
    }
}

/// A confirmed pair only supplies suggestions within the same naming pattern.
struct SeedAlias {
    video_prefix: String,
    subtitle_prefix: String,
    language: Option<String>,
    variant: SubtitleVariant,
}

impl SeedAlias {
    fn read(video: &EpisodeIdentity, seed: &SubtitleSeed) -> Option<Self> {
        let name = SubtitleName::read(&uri_basename(&seed.subtitle_uri)?);
        let subtitle = name.identity?;
        if video.prefix.is_empty()
            || subtitle.prefix.is_empty()
            || video.number() != subtitle.number()
            || video.matches(&subtitle)
        {
            return None;
        }
        Some(Self {
            video_prefix: video.prefix.clone(),
            subtitle_prefix: subtitle.prefix,
            language: name.language,
            variant: name.variant,
        })
    }

    fn suggests(&self, video: &EpisodeIdentity, file: &SubtitleFile) -> bool {
        file.name.identity.as_ref().is_some_and(|name| {
            self.subtitle_prefix == name.prefix
                && self.language == file.name.language
                && self.variant == file.variant
                && name.number() == video.number()
        })
    }
}
