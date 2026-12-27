//! What a video or subtitle filename says about its show, season and episode.
//! One reading feeds grouping and labels. A shared show key also depends on
//! the location of the video, even when it is the only file we can see.
use crate::media_identity::{get_file_location, identity_checksum};
use gio::prelude::*;

mod list;
mod marker;
mod syntax;

pub(crate) use list::{Candidate, EpisodeDisplay, EpisodeDisplayLabel, arrange_episodes};
pub(crate) use marker::EpisodeMarker;
use syntax::{Form, Readings};

/// Comparison key for series prefixes: lowercase, with `.`, `_`, `-` and runs of
/// spaces treated as one separator.
fn normalise_prefix(prefix: &str) -> String {
    let mut words = String::with_capacity(prefix.len());
    let separator = |c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-');
    for word in prefix.split(separator).filter(|word| !word.is_empty()) {
        if !words.is_empty() {
            words.push(' ');
        }
        words.push_str(word);
    }
    // Lowercase the whole string so contextual mappings in existing keys
    // (e.g. a final Greek sigma) stay unchanged.
    words.to_lowercase()
}

/// Whether a word of a normalised name can stand in front of any show's
/// episodes. So can every number.
fn is_generic(word: &str) -> bool {
    #[rustfmt::skip]
    const GENERIC: &[&str] = &[
        "", "s", "e", "season", "seasons", "series", "staffel", "saison", "temporada", "stagione",
        "seizoen", "sezon", "säsong", "sæson", "sesong", "kausi", "ep", "episode", "episodes",
        "folge", "avsnitt", "afsnit", "aflevering", "episodio", "épisode", "odcinek", "jakso",
        "part", "pt", "teil", "del", "parte", "partie", "chapter", "kapitel", "volume", "vol",
        "book", "disc", "disk", "cd", "dvd", "video", "movie", "film", "clip", "file", "title",
        "track", "lesson", "lecture", "special", "specials", "extra", "extras", "bonus", "ova",
        "complete", "first", "second", "third", "one", "two", "three", "four", "five", "six",
        "seven", "eight", "nine", "ten",
    ];
    GENERIC.contains(&word.trim_matches(|c: char| !c.is_alphabetic()))
}

/// Whether the filename holds the title of its show, and not only numbers and
/// words like "Episode".
pub(crate) fn names_show(file_name: &str) -> bool {
    Readings::read(file_name)
        .identity()
        .and_then(|parts| parts.prefix.as_deref())
        .is_some_and(|prefix| !normalise_prefix(prefix).split(' ').all(is_generic))
}

/// Whether the folder name may only say which part of a show it holds, such as
/// "Season 2", "S02 1080p" or "Specials".
pub(crate) fn names_part_of_show(folder_name: &str) -> bool {
    let name = normalise_prefix(folder_name);
    let mut words = name.split(' ');
    let first = words.next().unwrap_or_default();
    // Also "Whatever 2", for the words of other languages.
    let short_number = |text: &str| {
        let digits = text.len() - text.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        (1..=2).contains(&digits)
    };
    is_generic(first)
        || short_number(first)
        || words
            .next()
            .is_some_and(|word| word.len() <= 2 && short_number(word))
}

/// Identify a named show without needing to enumerate siblings (including
/// when the document portal grants just one episode). A title alone is too
/// broad: only join seasons inside the same library location.
pub(crate) fn show_key(video: &gio::File) -> Option<String> {
    let readings = Readings::read(video.basename()?.to_str()?);
    let parts = readings.identity()?;
    let Form::Marked(season) = parts.form else {
        return None;
    };
    let folder = get_file_location(video).parent()?;
    let folder_name = normalise_prefix(folder.basename()?.to_str()?);
    let parent = folder.parent()?;
    let parent_name = normalise_prefix(parent.basename()?.to_str()?);
    let mut title = normalise_prefix(parts.prefix.as_deref().unwrap_or_default());
    let mut root = &folder;
    if let Some(season) = season {
        // Show/Season 2, Show/S02 and Show/Show.S02.<release tags>.
        let suffix = folder_name
            .strip_prefix(&title)
            .and_then(|rest| rest.strip_prefix(' '))
            .unwrap_or(&folder_name);
        let season_folder = suffix
            .strip_prefix("season ")
            .or_else(|| suffix.strip_prefix('s'))
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse::<u32>().ok())
            == Some(season);
        if season_folder || title == parent_name {
            root = &parent;
            if title.is_empty() && season_folder {
                title = parent_name;
            }
        }
    }
    if title.is_empty() {
        return None;
    }
    let digest = identity_checksum(&format!("{}\n{title}", root.uri()));
    Some(format!("show:{digest}"))
}

fn meaningful_folder_name(folder: &gio::File) -> Option<String> {
    let name = folder.basename()?.to_string_lossy().trim().to_string();
    if name.is_empty()
        || matches!(
            name.to_lowercase().as_str(),
            "documents" | "files" | "document portal"
        )
    {
        None
    } else {
        Some(name)
    }
}
