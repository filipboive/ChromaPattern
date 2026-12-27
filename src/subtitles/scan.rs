//! Which folders are searched for the subtitle files of a video, and how far.
//!
//! Discovery is deliberately bounded to the video directory, an explicitly
//! selected subtitle directory, conventional `Subs`/`Subtitles` children, and
//! a matching episode-named child. It never walks an arbitrary tree.
//!
//! Symbolic links are followed. A link to a subtitle or a folder is read as its
//! target, which may lie outside the chosen folder. Discovery only reads
//! (metadata, canonical paths and directory listings), and the Flatpak manifest
//! grants no broad filesystem access. On Linux, a link that loops on itself (ELOOP)
//! is skipped like a dangling link. Elsewhere the scan is marked incomplete.
//!
//! Two notes on the scan result. Files are deduplicated by canonical path. When
//! several names reach one file, the name read first is kept. If that name was
//! not inside an episode folder and a later one is, the file also takes that
//! folder's episode identity and prefixless flag, and keeps the earlier name. A
//! later name from a Subs, language or selected folder can still set the
//! prefixless flag, and a name inside an episode folder always carries it.
//! Directory order is not sorted, so which name is read first can differ between
//! scans. A subtitle-looking name that is not UTF-8 makes the scan incomplete,
//! which turns off automatic choice for every episode in that folder.

use super::{
    Episode, SubtitlePreferences, SubtitleVariant,
    filename::{
        EpisodeIdentity, SUBTITLE_EXTENSIONS, SubtitleName, TagWord, episode_identity, is_subtitle,
        normalize_stem, strip_extension, tag_words,
    },
    language::{canonical_language, language_name},
};
use gio::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
};

/// Subtitle files and accepted directories read per scan.
const MAX_ENTRIES_PER_SCAN: usize = 4096;
/// Every directory entry read per scan, including ones that are skipped.
const MAX_RAW_ENTRIES_PER_SCAN: usize = 65_536;
pub(super) const MAX_SUBTITLE_FILES: usize = 2048;
const MAX_SCAN_ROOTS: usize = 64;
/// Linux errno for "too many levels of symbolic links". std has no stable
/// ErrorKind for it, so the check is Linux-only.
#[cfg(target_os = "linux")]
const ELOOP: i32 = 40;

/// True when a metadata error means the link loops on itself. Other platforms
/// have no check here, so their loops are reported as an incomplete scan.
#[cfg(target_os = "linux")]
fn is_symlink_loop(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ELOOP)
}

#[cfg(not(target_os = "linux"))]
fn is_symlink_loop(_error: &io::Error) -> bool {
    false
}

#[derive(Clone, Debug)]
pub(super) struct SubtitleFile {
    pub(super) uri: String,
    pub(super) name: SubtitleName,
    pub(super) directory_identity: Option<EpisodeIdentity>,
    pub(super) allow_prefixless_identity: bool,
    pub(super) folder_language: Option<String>,
    /// The variant that the name gives, or else the folder's.
    pub(super) variant: SubtitleVariant,
}

// Prove the narrow standalone layout during the existing bounded scan.
// Unknown siblings (including other video formats), links, extra roots
// and nested folders all defeat this fallback.
struct MovieFolder {
    video: PathBuf,
    found_video: bool,
    subs: Option<PathBuf>,
}

impl MovieFolder {
    fn accepts(&mut self, path: &Path, kind: fs::FileType) -> bool {
        if path == self.video {
            self.found_video = kind.is_file();
            return self.found_video;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        if kind.is_dir()
            && self.subs.is_none()
            && (name.eq_ignore_ascii_case("subs") || name.eq_ignore_ascii_case("subtitles"))
        {
            self.subs = Some(path.to_owned());
            return true;
        }
        if !kind.is_file() || path.parent() != self.subs.as_deref() || !is_subtitle(name) {
            return false;
        }
        // Full language names only. An optional track number is common
        // in extracted subtitle packs (e.g. 2_English.srt).
        let stem = strip_extension(name);
        let word = stem
            .split_once('_')
            .filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .map_or(stem, |(_, word)| word);
        language_name(canonical_language(word))
            .is_some_and(|language| language.eq_ignore_ascii_case(word))
    }
}

pub(super) struct Scan {
    pub(super) files: Vec<SubtitleFile>,
    /// A limit was reached or a location could not be read.
    pub(super) incomplete: bool,
    /// One unnumbered video was asked for, and its folder holds only that video
    /// and a Subs folder of files named after languages.
    pub(super) dedicated: bool,
}

pub(super) fn collect_subtitle_files(
    episodes: &[Episode],
    preferences: &SubtitlePreferences,
    target: Option<&EpisodeIdentity>,
) -> Scan {
    let mut movie = match episodes {
        [episode]
            if target.is_none() && preferences.folder.is_none() && preferences.seed.is_none() =>
        {
            gio::File::for_uri(&episode.uri)
                .path()
                .map(|video| MovieFolder {
                    video,
                    found_video: false,
                    subs: None,
                })
        }
        _ => None,
    };
    let mut roots = Vec::new();
    let mut seen_roots = HashSet::new();
    let mut explicitly_selected_roots = HashSet::new();
    let mut incomplete = false;
    for episode in episodes {
        let file = gio::File::for_uri(&episode.uri);
        if let Some(parent) = file.parent()
            && let Some(path) = parent.path()
        {
            incomplete |= !add_scan_root(&mut roots, &mut seen_roots, path, false);
        }
    }
    if let Some(folder_uri) = preferences.folder.as_deref() {
        let folder = gio::File::for_uri(folder_uri);
        if let Some(path) = folder.path() {
            explicitly_selected_roots.insert(path.clone());
            incomplete |= !add_scan_root(&mut roots, &mut seen_roots, path, true);
        }
    }
    if let Some(seed_uri) = preferences
        .seed
        .as_ref()
        .map(|seed| seed.subtitle_uri.as_str())
    {
        let seed_file = gio::File::for_uri(seed_uri);
        if let Some(parent) = seed_file.parent()
            && let Some(path) = parent.path()
        {
            incomplete |= !add_scan_root(&mut roots, &mut seen_roots, path, true);
        }
    }

    // Visit at most two directory levels. Child folders are accepted only
    // when they are conventional subtitle folders or carry an episode token.
    #[derive(Clone, Default)]
    struct Directory {
        path: PathBuf,
        depth: u8,
        episode: Option<EpisodeIdentity>,
        prefixless: bool,
        language: Option<String>,
        variant: SubtitleVariant,
    }
    let mut queue: Vec<Directory> = roots
        .into_iter()
        .map(|path| Directory {
            prefixless: explicitly_selected_roots.contains(&path),
            path,
            ..Directory::default()
        })
        .collect();
    let mut cursor = 0;
    let mut visited = HashSet::new();
    // Every entry read, bounded by MAX_RAW_ENTRIES_PER_SCAN.
    let mut raw_entries = 0usize;
    // Subtitle files and accepted directories, bounded by MAX_ENTRIES_PER_SCAN.
    let mut counted_entries = 0usize;
    let mut files: Vec<SubtitleFile> = Vec::new();
    let mut file_index = HashMap::<PathBuf, usize>::new();
    while cursor < queue.len() && files.len() < MAX_SUBTITLE_FILES {
        let directory = queue[cursor].clone();
        let root = &directory.path;
        cursor += 1;
        // Symlinked directories can lead back to a scanned directory; the
        // canonical path makes such a loop terminate.
        let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        if !visited.insert((
            canonical_root,
            directory.episode.clone(),
            directory.prefixless,
        )) {
            continue;
        }
        let Ok(entries) = fs::read_dir(root) else {
            incomplete = true;
            continue;
        };
        for entry in entries {
            if raw_entries >= MAX_RAW_ENTRIES_PER_SCAN
                || counted_entries >= MAX_ENTRIES_PER_SCAN
                || files.len() >= MAX_SUBTITLE_FILES
            {
                incomplete = true;
                break;
            }
            raw_entries += 1;
            let Ok(entry) = entry else {
                incomplete = true;
                continue;
            };
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                incomplete = true;
                continue;
            };
            if movie
                .as_mut()
                .is_some_and(|folder| !folder.accepts(&path, kind))
            {
                movie = None;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                // A name that is not UTF-8 cannot be matched. Only one that
                // looks like a subtitle can hide a candidate, so only that
                // makes the scan incomplete. This is a trade-off: that folder
                // gets no automatic choice for any episode in it.
                incomplete |= path.extension().is_some_and(|ext| {
                    SUBTITLE_EXTENSIONS
                        .iter()
                        .any(|known| ext.eq_ignore_ascii_case(known))
                });
                continue;
            };
            // DirEntry::file_type does not follow links. Metadata does, so a
            // symlinked file or Subs directory is classified by its target.
            let kind = if kind.is_symlink() {
                match fs::metadata(&path) {
                    Ok(target) => target.file_type(),
                    // A dangling link, or one that loops on itself, has no content.
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound || is_symlink_loop(&error) =>
                    {
                        continue;
                    }
                    Err(_) => {
                        incomplete = true;
                        continue;
                    }
                }
            } else {
                kind
            };
            if kind.is_dir() && directory.depth < 2 {
                let normalized = normalize_stem(name);
                let directory_identity = episode_identity(name);
                let conventional = matches!(
                    normalized.as_str(),
                    "subs" | "sub" | "subtitle" | "subtitles"
                );
                if directory_identity
                    .as_ref()
                    .zip(target)
                    .is_some_and(|(folder, video)| !folder.contains_episode(video))
                {
                    continue;
                }
                let mut child = Directory {
                    path,
                    depth: directory.depth + 1,
                    prefixless: true,
                    ..directory.clone()
                };
                if let Some(identity) = directory_identity {
                    child.episode = Some(identity);
                } else if !conventional {
                    if !directory.prefixless {
                        continue;
                    }
                    match tag_words(&[&normalized]).pop() {
                        Some(TagWord::Language(language)) => child.language = Some(language),
                        Some(TagWord::Variant(variant)) => child.variant = variant,
                        _ => continue,
                    }
                }
                counted_entries += 1;
                queue.push(child);
                continue;
            }
            if !kind.is_file() || name.starts_with('.') || !is_subtitle(name) {
                continue;
            }
            let subtitle_stem = strip_extension(name);
            // In a shared Subs folder other episodes can exhaust the file
            // budget. The raw entry bound still applies to every name.
            if let Some(video) = target
                && let Some(subtitle) = episode_identity(subtitle_stem)
                && (subtitle.episode != video.episode
                    || (subtitle.season != 0 && subtitle.season != video.season))
            {
                continue;
            }
            counted_entries += 1;
            // GIO enumerated this mounted path, so this URI preserves the
            // portal document grant used for the read.
            let uri = gio::File::for_path(&path).uri().to_string();
            // Deduplicate by the resolved file, so one file reached through a
            // symlink loop or a link is listed once. When several names reach one
            // file, the name read first is kept. A name found inside an episode
            // folder then also gives the file that folder's identity and flag.
            // Directory order can change which name is read first.
            let resolved = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let name = SubtitleName::read(name);
            let record = SubtitleFile {
                uri,
                directory_identity: directory.episode.clone(),
                allow_prefixless_identity: directory.prefixless,
                folder_language: directory.language.clone(),
                variant: if name.variant == SubtitleVariant::Default
                    && directory.variant != SubtitleVariant::Any
                {
                    directory.variant.clone()
                } else {
                    name.variant.clone()
                },
                name,
            };
            if let Some(index) = file_index.get(&resolved).copied() {
                if files[index].directory_identity.is_none() && record.directory_identity.is_some()
                {
                    // Keep the earlier name. Only the folder's episode identity and
                    // prefixless flag come from this name, so a symlink in an episode
                    // folder cannot hide a match that the root-level name gives.
                    files[index].directory_identity = record.directory_identity;
                    files[index].allow_prefixless_identity = true;
                } else if !files[index].allow_prefixless_identity
                    && record.allow_prefixless_identity
                {
                    files[index].allow_prefixless_identity = true;
                }
            } else {
                file_index.insert(resolved, files.len());
                files.push(record);
            }
        }
    }
    if cursor < queue.len() {
        incomplete = true;
    }
    let dedicated =
        !incomplete && movie.is_some_and(|folder| folder.found_video && folder.subs.is_some());
    Scan {
        files,
        incomplete,
        dedicated,
    }
}

fn add_scan_root(
    roots: &mut Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
    path: PathBuf,
    optional: bool,
) -> bool {
    if seen.contains(&path) {
        return true;
    }
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        // A deleted optional folder cannot hide a second candidate. A
        // permission error or an interrupted scan still can.
        Err(error) => return optional && error.kind() == io::ErrorKind::NotFound,
    };
    if roots.len() >= MAX_SCAN_ROOTS || !metadata.is_dir() {
        return false;
    }
    seen.insert(path.clone());
    roots.push(path);
    true
}
