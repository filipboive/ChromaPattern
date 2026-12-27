//! Read a video basename once. Most names have one reading. Parentheses
//! after a trailing number can give different evidence for filing and display.
use super::marker::{EpisodeMarker, SEPARATORS, digits};
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Form {
    Marked(Option<u32>),
    Plain,
    /// A title after an unmarked number without a dash, as in Show 02 (Pilot).
    Ambiguous,
}

#[derive(Debug)]
pub(super) struct Parts {
    pub prefix: Option<String>,
    pub form: Form,
    pub episode: u32,
    pub title: Option<String>,
}

impl Parts {
    fn new(prefix: &str, form: Form, episode: u32, suffix: &str) -> Self {
        let title = display_suffix(suffix);
        let release = title.is_some_and(is_release_suffix);
        Self {
            prefix: episode_prefix(prefix),
            form: match form {
                Form::Ambiguous if release => Form::Plain,
                _ => form,
            },
            episode,
            title: title.filter(|_| !release).map(str::to_owned),
        }
    }

    pub fn season(&self) -> Option<u32> {
        match self.form {
            Form::Marked(season) => season,
            Form::Plain | Form::Ambiguous => None,
        }
    }

    pub fn marked(&self) -> bool {
        matches!(self.form, Form::Marked(_))
    }
}

pub(super) enum Readings {
    Shared(Option<Parts>),
    Split {
        identity: Option<Parts>,
        display: Option<Parts>,
    },
}

impl Readings {
    pub fn identity(&self) -> Option<&Parts> {
        match self {
            Self::Shared(parts)
            | Self::Split {
                identity: parts, ..
            } => parts.as_ref(),
        }
    }

    pub fn display(self) -> Option<Parts> {
        match self {
            Self::Shared(parts) | Self::Split { display: parts, .. } => parts,
        }
    }

    pub fn read(filename: &str) -> Self {
        let stem = filename.rsplit_once('.').map_or(filename, |(s, _)| s);
        let stem = strip_leading_groups(stem);
        if let Some(marker) = EpisodeMarker::first(&stem) {
            return Self::Shared(Some(Parts::new(
                marker.prefix,
                Form::Marked(marker.season),
                marker.episode,
                after_revision(&stem[marker.end..]),
            )));
        }

        // Keep film titles like "8 Mile (2002)" and dates out of a sequence.
        if !stem.contains(" - ")
            && stem
                .split(|c: char| !c.is_alphanumeric())
                .any(looks_like_year)
        {
            return Self::Shared(None);
        }
        let first = stem.bytes().take_while(u8::is_ascii_digit).count();
        let (leading, suffix) = stem.split_at(first);
        if first > 0
            && (first <= 3 || suffix.is_empty() || suffix.starts_with(" - "))
            && !looks_like_year(leading)
            && (suffix.is_empty() || suffix.starts_with(SEPARATORS))
            && !is_decimal_point(stem.as_bytes(), first)
        {
            let number = leading.parse().ok();
            return Self::Shared(number.map(|n| Parts::new("", Form::Plain, n, suffix)));
        }

        let (text, tags) = stem.split_once('[').unwrap_or((&stem, ""));
        let text = text.trim_end();
        // In "Show - 05 - Part 2", the interior number wins over the tail.
        for (at, _) in text.match_indices(" - ") {
            let number = &text[at + 3..];
            if let Some((episode, rest)) = digits(number, usize::MAX)
                && rest.starts_with(" - ")
            {
                let token = &number[..number.len() - rest.len()];
                let parts = (!looks_like_year(token))
                    .then(|| Parts::new(&text[..at], Form::Plain, episode, rest));
                return Self::Shared(parts);
            }
        }
        // The bracket in "Ocean's 11 [2001]" is evidence against an episode.
        if tags.split(']').next().is_some_and(is_bare_year) {
            return Self::Shared(None);
        }
        Self::trailing(text)
    }

    fn trailing(text: &str) -> Self {
        // A nested title can be shown in full without admitting another file
        // into a group. For identity keep the last " (" as the boundary.
        let last = text.strip_suffix(')').and_then(|s| s.rfind(" ("));
        let outer = parenthesized_title_start(text);
        let display = trailing_number(text, outer);
        if last == outer {
            Self::Shared(display)
        } else {
            Self::Split {
                identity: trailing_number(text, last),
                display,
            }
        }
    }
}

fn trailing_number(text: &str, title: Option<usize>) -> Option<Parts> {
    let simple = match title {
        Some(at) if !is_bare_year(&text[at + 2..text.len() - 1]) => text[..at].trim_end(),
        _ => text,
    };
    let start = simple.rfind(SEPARATORS).map_or(0, |i| i + 1);
    let (prefix, token) = simple.split_at(start);
    let number = match token.split_once(['v', 'V']) {
        Some((number, revision))
            if !revision.is_empty() && revision.bytes().all(|b| b.is_ascii_digit()) =>
        {
            number
        }
        _ => token,
    };
    let dash = prefix.trim_end().ends_with(" -");
    if (number.len() > 3 && !dash && start > 0)
        || looks_like_year(number)
        || !number.bytes().all(|b| b.is_ascii_digit())
        || (start > 0 && is_decimal_point(text.as_bytes(), start - 1))
    {
        return None;
    }
    let form = if simple.len() < text.len() && !dash {
        Form::Ambiguous
    } else {
        Form::Plain
    };
    let episode = number.parse().ok()?;
    Some(Parts::new(prefix, form, episode, &text[simple.len()..]))
}

/// Normalise the leading brackets of a filename stem. A bracket followed directly
/// by ` - ` and an episode number is a title: `[Show] - 05` becomes `Show - 05`,
/// so its text is the prefix. Any other leading bracket is a release group and is
/// stripped, one at a time: `[Group] 05 - Show` becomes `05 - Show`.
fn strip_leading_groups(name_stem: &str) -> Cow<'_, str> {
    let mut stem = name_stem.trim_start();
    loop {
        let Some(rest) = stem.strip_prefix('[') else {
            return Cow::Borrowed(stem);
        };
        let Some(close) = rest.find(']') else {
            return Cow::Borrowed(stem);
        };
        let inner = &rest[..close];
        let after = &rest[close + 1..];
        if after.strip_prefix(" - ").is_some_and(starts_episode_token) {
            return Cow::Owned(format!("{inner}{after}"));
        }
        stem = after.trim_start();
    }
}

/// Only an explicit marker consumes at most three revision digits.
fn after_revision(suffix: &str) -> &str {
    suffix
        .strip_prefix(['v', 'V'])
        .and_then(|revision| digits(revision, 3))
        .map_or(suffix, |(_, rest)| rest)
}

/// `.5` after a number marks a recap or special, not episode 5.
fn is_decimal_point(bytes: &[u8], at: usize) -> bool {
    bytes.get(at) == Some(&b'.') && bytes.get(at + 1).is_some_and(|b| b.is_ascii_digit())
}

/// An episode token right after a title bracket: a bare number (`05`) or a
/// season and episode (`S01E05`).
fn starts_episode_token(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_digit)
        || (bytes.first().is_some_and(|b| b.eq_ignore_ascii_case(&b's'))
            && bytes.get(1).is_some_and(u8::is_ascii_digit))
}

/// Prefix text for an episode: separators are trimmed at both ends. A prefix
/// that still holds a bracket is not a series name, so the episode has none.
fn episode_prefix(text: &str) -> Option<String> {
    let prefix = text.trim_matches(SEPARATORS);
    (!prefix.trim().is_empty() && !prefix.contains(['[', ']'])).then(|| prefix.to_string())
}

fn looks_like_year(text: &str) -> bool {
    text.len() == 4 && matches!(text.parse::<u32>(), Ok(1900..=2099))
}

fn is_bare_year(text: &str) -> bool {
    text.len() == 4 && text.bytes().all(|b| b.is_ascii_digit())
}

// For "Show - 03 (The Return (Part 2))", find the outer opening parenthesis.
// Using the inner one would also break the shared prefix for every other row.
fn parenthesized_title_start(text: &str) -> Option<usize> {
    let mut depth = 1;
    for (index, ch) in text.strip_suffix(')')?.char_indices().rev() {
        match ch {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    return text[..index].strip_suffix(' ').map(str::len);
                }
            }
            _ => {}
        }
    }
    None
}

fn display_suffix(suffix: &str) -> Option<&str> {
    // Bracketed release tags can follow a real title. Only unwrap parentheses
    // around the whole title so "The Return (Part 2)" stays intact.
    let mut text = suffix.trim_start_matches(SEPARATORS).trim();
    if text.starts_with('[') {
        return None;
    }
    while let Some((before, _)) = text.strip_suffix(']').and_then(|s| s.rsplit_once('[')) {
        text = before.trim_end();
    }
    let title = text
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(text)
        .trim();
    (!title.is_empty()).then_some(title)
}

// A release tag hides the title and can explain parentheses after a plain
// number. Check the boundary so that a longer word can still be a title.
fn is_release_suffix(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "480p",
        "576p",
        "720p",
        "1080i",
        "1080p",
        "2160p",
        "4320p",
        "1280x720",
        "1920x1080",
        "3840x2160",
        "x264",
        "x265",
        "h264",
        "h265",
        "h.264",
        "h.265",
        "hevc",
        "av1",
        "bdrip",
        "bluray",
        "blu-ray",
        "web-dl",
        "webrip",
        "hdtv",
        "10bit",
    ];
    MARKERS.iter().any(|tag| {
        text.get(..tag.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(tag))
            && text
                .as_bytes()
                .get(tag.len())
                .is_none_or(|c| matches!(c, b' ' | b'.' | b'_' | b'-'))
    })
}
