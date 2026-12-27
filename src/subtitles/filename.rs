//! What the name of a subtitle or a video says: its words, its episode, and the
//! language and kind that the tags of a subtitle give. Everything here works on
//! names alone.
use super::{SubtitleVariant, language::canonical_language};
use crate::episode_name::EpisodeMarker;
use gio::prelude::*;
use std::path::Path;

pub(crate) const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "ssa", "ass", "vtt"];

pub(super) fn is_subtitle(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|extension| {
        let extension = extension.to_string_lossy().to_ascii_lowercase();
        SUBTITLE_EXTENSIONS.contains(&extension.as_str())
    })
}

pub(super) fn uri_basename(uri: &str) -> Option<String> {
    gio::File::for_uri(uri)
        .basename()
        .map(|name| name.to_string_lossy().into_owned())
}

pub(super) fn strip_extension(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// The name of a subtitle file, read once.
#[derive(Clone, Debug)]
pub(super) struct SubtitleName {
    pub(super) label: String,
    /// The name without its tags, normalized.
    pub(super) core: String,
    pub(super) identity: Option<EpisodeIdentity>,
    pub(super) language: Option<String>,
    pub(super) variant: SubtitleVariant,
    /// The whole subtitle name, normalized and before tag stripping.
    normalized_stem: String,
    /// One flag per word of normalized_stem: true when the word is inside
    /// brackets or parentheses. A bracketed word never sets the language, and an
    /// anchored match needs each one in the video name.
    word_brackets: Vec<bool>,
}

impl SubtitleName {
    pub(super) fn read(name: &str) -> Self {
        let stem = strip_extension(name);
        let (core, language, variant) = subtitle_tags(stem);
        let words = normalized_words(stem);
        Self {
            label: name.to_string(),
            core: normalize_stem(&core),
            identity: episode_identity(&core),
            language,
            variant,
            normalized_stem: words
                .iter()
                .map(|(word, _)| word.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            word_brackets: words.iter().map(|(_, bracketed)| *bracketed).collect(),
        }
    }

    /// Possible video titles, longest first. Only a whole word can end a title.
    /// Check the tags only for prefixes that actually name a video in scope.
    pub(super) fn title_prefixes(&self) -> impl Iterator<Item = &str> {
        let stem = self.normalized_stem.as_str();
        std::iter::once(stem).chain(stem.rmatch_indices(' ').map(|(end, _)| &stem[..end]))
    }

    /// For an unnumbered video, all bracketed words must belong to the title.
    pub(super) fn title_language(&self, video: &str) -> Option<Option<String>> {
        self.anchored_remainder(video)
            .filter(|_| self.brackets_within_video(video))
    }

    /// Match a normalized video stem followed only by language, region and
    /// variant tags. An exact match without a language returns `Some(None)`
    /// so a language word inside the video title stays part of the title.
    ///
    /// Known naming limits: Movie.mkv.en.srt does not match Movie.mkv, and
    /// Movie.2019.srt does not match Movie.2019.1080p.mkv, because the extra word is
    /// not a tag.
    pub(super) fn anchored_remainder(&self, video: &str) -> Option<Option<String>> {
        if video.is_empty() {
            return None;
        }
        let suffix = self.normalized_stem.strip_prefix(video)?;
        if suffix.is_empty() {
            return Some(None);
        }
        let remainder: Vec<_> = suffix.strip_prefix(' ')?.split(' ').collect();
        // A separate uppercase sequel number belongs to the title. Preserve
        // exact matches and dotted language tags such as Movie.ii.srt.
        if remainder.first().is_some_and(|word| word.len() == 2) {
            let stem = strip_extension(&self.label);
            for (at, _) in stem.match_indices(char::is_whitespace) {
                let next = stem[at..]
                    .trim_start()
                    .split(|ch: char| !ch.is_alphanumeric())
                    .next();
                if matches!(
                    next,
                    Some("II" | "IV" | "VI" | "IX" | "XI" | "XV" | "XX" | "XL" | "LX" | "XC")
                ) && normalize_stem(&stem[..at]) == video
                {
                    return None;
                }
            }
        }
        let start = self.word_brackets.len().checked_sub(remainder.len())?;
        let flags = &self.word_brackets[start..];
        let mut language = None;
        for (tag, bracketed) in tag_words_with_brackets(&remainder, flags)
            .into_iter()
            .zip(flags.iter().copied())
        {
            match tag {
                // A bracketed word can match the name, but it never sets the language.
                TagWord::Language(code) => {
                    if !bracketed && language.is_none() {
                        language = Some(code);
                    }
                }
                TagWord::Region | TagWord::Variant(_) => {}
                TagWord::Other => return None,
            }
        }
        Some(language)
    }

    /// True when every bracketed word of the subtitle is also a word of the video's
    /// name. "The Show (US).srt" therefore does not match "The Show.mkv", and
    /// "The Show (US).mkv" still claims it.
    fn brackets_within_video(&self, video: &str) -> bool {
        self.normalized_stem
            .split(' ')
            .zip(&self.word_brackets)
            .filter(|(_, bracketed)| **bracketed)
            .all(|(word, _)| video.split(' ').any(|video_word| video_word == word))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct EpisodeIdentity {
    pub(super) prefix: String,
    pub(super) season: u32,
    pub(super) episode: u32,
}

impl EpisodeIdentity {
    pub(super) fn number(&self) -> (u32, u32) {
        (self.season, self.episode)
    }

    pub(super) fn contains_episode(&self, video: &Self) -> bool {
        self.season == video.season
            && self.episode == video.episode
            && (self.prefix.is_empty() || self.prefix == video.prefix)
    }

    pub(super) fn matches(&self, other: &Self) -> bool {
        self.prefix == other.prefix
            && self.season == other.season
            && self.episode == other.episode
            && !self.prefix.is_empty()
    }
}

/// Parse only well-delimited episode tokens. Deliberately does not apply a
/// fuzzy title similarity score.
pub(super) fn episode_identity(name: &str) -> Option<EpisodeIdentity> {
    let marker = EpisodeMarker::single(name)?;
    Some(EpisodeIdentity {
        prefix: normalize_stem(marker.prefix),
        season: marker.season.unwrap_or_default(),
        episode: marker.episode,
    })
}

pub(super) fn normalize_stem(value: &str) -> String {
    let mut normalized = String::new();
    let mut separator = false;
    for ch in value.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            if separator && !normalized.is_empty() {
                normalized.push(' ');
            }
            normalized.push(ch);
            separator = false;
        } else {
            separator = true;
        }
    }
    normalized
}

fn subtitle_tags(stem: &str) -> (String, Option<String>, SubtitleVariant) {
    let tokens: Vec<String> = stem
        .split(['.', '_', '-', ' '])
        .filter(|token| !token.is_empty())
        .map(|token| token.to_lowercase())
        .collect();
    let words: Vec<&str> = tokens.iter().map(String::as_str).collect();
    let tags = tag_words(&words);
    let mut keep = tokens.len();
    let mut variant = SubtitleVariant::Default;
    let mut language = None;
    // Strip tags from the right. The last remaining token is the title and is never stripped.
    while keep > 1 {
        match &tags[keep - 1] {
            TagWord::Variant(kind) => variant = kind.clone(),
            TagWord::Language(code) => {
                // A trailing tag takes priority over short title words
                // such as "Is" in "Winter Is Coming.en".
                language.get_or_insert_with(|| code.clone());
            }
            TagWord::Region => {}
            TagWord::Other => break,
        }
        keep -= 1;
    }
    let core = tokens[..keep].join(" ");
    (core, language.or_else(|| subtitle_language(stem)), variant)
}

/// A word of a subtitle name after the video or episode part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TagWord {
    /// A language, as a canonical code.
    Language(String),
    /// A two-letter word right after a language, such as "US" in "en-US". It is
    /// consumed and does not set the language.
    Region,
    /// SDH, forced, foreign or signs.
    Variant(SubtitleVariant),
    /// Any other word.
    Other,
}

/// Classify lowercase words from left to right. A region follows a language word.
pub(super) fn tag_words(words: &[&str]) -> Vec<TagWord> {
    tag_words_with_brackets(words, &[])
}

/// Classify words as tag_words does. `bracketed[i]` is true when word i is inside
/// brackets or parentheses. A bracketed language word still classifies as a
/// language, but it does not make the next word a region: "Movie en (en) fr"
/// reads fr.
fn tag_words_with_brackets(words: &[&str], bracketed: &[bool]) -> Vec<TagWord> {
    let mut after_language = false;
    words
        .iter()
        .enumerate()
        .map(|(index, &word)| {
            let after = std::mem::take(&mut after_language);
            if is_sdh(word) {
                TagWord::Variant(SubtitleVariant::Sdh)
            } else if matches!(word, "forced" | "foreign" | "signs") {
                TagWord::Variant(SubtitleVariant::Forced)
            } else if after && is_region_or_script(word) {
                TagWord::Region
            } else if is_language(word) {
                after_language = !bracketed.get(index).copied().unwrap_or(false);
                TagWord::Language(canonical_language(word).to_string())
            } else {
                TagWord::Other
            }
        })
        .collect()
}

/// The language of a subtitle name: the first language word after its episode
/// token, or from the start of the name when it has none.
fn subtitle_language(stem: &str) -> Option<String> {
    let start = EpisodeMarker::single(stem).map_or(0, |marker| marker.end);
    // split_brackets keeps one output character per input character, so brackets
    // opened before the token still apply to the text after it.
    let after: String = split_brackets(stem)
        .0
        .chars()
        .skip(stem[..start].chars().count())
        .collect();
    let rest = normalize_stem(&after);
    let words: Vec<&str> = rest.split(' ').filter(|word| !word.is_empty()).collect();
    tag_words(&words).into_iter().find_map(|tag| match tag {
        TagWord::Language(language) => Some(language),
        _ => None,
    })
}

/// The words of a name, normalized as normalize_stem does, each with a flag
/// that is true when the word is inside brackets or parentheses. Brackets
/// separate words, so no word spans a bracket.
fn normalized_words(stem: &str) -> Vec<(String, bool)> {
    fn finish(words: &mut Vec<(String, bool)>, current: &mut String, bracketed: bool) {
        if !current.is_empty() {
            words.push((std::mem::take(current), bracketed));
        }
    }
    let mut words = Vec::new();
    let mut current = String::new();
    let mut current_bracketed = false;
    let mut depth = 0usize;
    for ch in stem.chars() {
        match ch {
            '(' | '[' | '{' => {
                finish(&mut words, &mut current, current_bracketed);
                depth += 1;
                continue;
            }
            ')' | ']' | '}' => {
                finish(&mut words, &mut current, current_bracketed);
                depth = depth.saturating_sub(1);
                continue;
            }
            _ => {}
        }
        for lower in ch.to_lowercase() {
            if lower.is_alphanumeric() {
                if current.is_empty() {
                    current_bracketed = depth > 0;
                }
                current.push(lower);
            } else {
                finish(&mut words, &mut current, current_bracketed);
            }
        }
    }
    finish(&mut words, &mut current, current_bracketed);
    words
}

/// Split a name into the text outside brackets and the text inside them. Each
/// part keeps the other's positions as spaces, so the two never join.
fn split_brackets(stem: &str) -> (String, String) {
    let mut outside = String::with_capacity(stem.len());
    let mut inside = String::with_capacity(stem.len());
    let mut depth = 0usize;
    for ch in stem.chars() {
        match ch {
            '(' | '[' | '{' => {
                depth += 1;
                outside.push(' ');
                inside.push(' ');
            }
            ')' | ']' | '}' if depth > 0 => {
                depth -= 1;
                outside.push(' ');
                inside.push(' ');
            }
            _ if depth > 0 => {
                outside.push(' ');
                inside.push(ch);
            }
            _ => {
                outside.push(ch);
                inside.push(' ');
            }
        }
    }
    (outside, inside)
}

/// SDH and hearing-impaired tags. "hi" is the dominant scene tag
/// (Movie.en.hi.srt), so it is SDH and never a language. A Hindi subtitle
/// tagged only ".hi" is therefore not identified as Hindi. This is a known
/// limitation.
pub(super) fn is_sdh(token: &str) -> bool {
    matches!(
        token,
        "sdh" | "hi" | "cc" | "hearingimpaired" | "hearing-impaired" | "closedcaption"
    )
}

/// A language word: any two-letter token (as on the base, which also accepted
/// "bp", "us" and "gb"), "und", or a name that canonical_language maps.
/// Some two-letter tokens are also title words or country-like words:
/// "Call It One.srt" reads "it", and "The Show UK.srt" reads
/// "uk". Those names still match their title. This is a known limitation.
fn is_language(token: &str) -> bool {
    canonical_language(token) != token
        || token == "und"
        || (token.len() == 2 && token.bytes().all(|byte| byte.is_ascii_alphabetic()))
}

/// A region or script after a language token. It is consumed and never sets
/// the language: a two-letter region (en-US, pt-BR), a three-digit region
/// (es-419), or a four-letter script from a short list (zh-Hans, zh-Hant). A
/// list is used for scripts so that release tags such as hdtv do not match.
/// A three-digit token after a language is always consumed, so Movie.en.264.srt
/// matches Movie.mkv. This is a known limitation.
/// Scripts that are not on the list, such as hang, hira, kana and thai, are a
/// known limitation: Movie.ko-Hang.srt is not matched by name. On the SxxEyy path
/// its language still reads ko.
fn is_region_or_script(word: &str) -> bool {
    match word.len() {
        2 => word.bytes().all(|byte| byte.is_ascii_alphabetic()),
        3 => word.bytes().all(|byte| byte.is_ascii_digit()),
        4 => matches!(
            word,
            "hans" | "hant" | "latn" | "cyrl" | "arab" | "deva" | "grek" | "hebr" | "jpan" | "kore"
        ),
        _ => false,
    }
}
