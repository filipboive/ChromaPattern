//! Embedded chapters form a time index. Starts are unique and sorted, and
//! each interval ends at or before the next start. A gap has no active title
//! or action, but its preceding mark still counts for chapter navigation.

mod toc;

use std::cmp::Reverse;

use gstreamer as gst;

// Embedded TOCs come from media files. Bound both nesting and total traversal
// work so an unusually large or deeply nested TOC cannot consume unbounded
// stack, memory, or CPU while building timeline marks.
const MAX_TOC_DEPTH: usize = 64;
const MAX_TOC_ENTRIES: usize = 10_000;
// A tag can hold megabytes of text, which labels, menus and MPRIS clients would
// have to lay out and saved subtitle choices would have to keep.
const MAX_TITLE_CHARS: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChapterKind {
    Intro,
    Credits,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chapter {
    pub start_ns: u64,
    pub stop_ns: Option<u64>,
    pub title: String,
    pub kind: ChapterKind,
}

/// The part of an embedded title that Showtime uses. Every title goes through
/// this when it is read from the file. Limiting it again changes nothing, so
/// a title that was saved in full can be compared with one from the file.
pub fn limit_title(title: &str) -> &str {
    title
        .char_indices()
        .nth(MAX_TITLE_CHARS)
        .map_or(title, |(end, _)| &title[..end])
}

/// Divide a table produced by `parse` at the first mark after this point.
/// Only the last started interval can still be active.
fn split(chapters: &[Chapter], position_ns: u64) -> (&[Chapter], &[Chapter]) {
    let next = chapters.partition_point(|chapter| chapter.start_ns <= position_ns);
    chapters.split_at(next)
}

pub fn navigation_target(chapters: &[Chapter], position_ns: u64, forward: bool) -> Option<u64> {
    // Previous restarts the current chapter once playback is well inside it.
    const RESTART_AFTER_NS: u64 = 2_000_000_000;
    let (started, upcoming) = split(chapters, position_ns);
    let target = if forward {
        upcoming.first()?
    } else {
        let (current, earlier) = started.split_last()?;
        if position_ns - current.start_ns >= RESTART_AFTER_NS {
            current
        } else {
            earlier.last()?
        }
    };
    Some(target.start_ns)
}

/// The action a chapter can offer at a particular playback or seek position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cue {
    Intro { end_ns: u64 },
    Credits,
}

pub fn cue_at(chapters: &[Chapter], position_ns: u64, duration_ns: Option<u64>) -> Option<Cue> {
    let (started, _) = split(chapters, position_ns);
    let chapter = started.last()?;
    let end_ns = chapter.stop_ns.or(duration_ns)?;
    if position_ns >= end_ns {
        return None;
    }
    match chapter.kind {
        // Never offer to skip the rest of the video. A stop supplied by
        // duration alone cannot pass this test.
        ChapterKind::Intro if end_ns < duration_ns? => Some(Cue::Intro { end_ns }),
        ChapterKind::Credits => Some(Cue::Credits),
        _ => None,
    }
}

/// Hover includes the right endpoint. If two chapters meet there, the
/// earlier chapter's title wins unless it is blank.
pub fn title_at(chapters: &[Chapter], position_ns: u64, duration_ns: u64) -> Option<&str> {
    let (started, _) = split(chapters, position_ns);
    let endpoint = position_ns == duration_ns;
    let from = started.len().saturating_sub(if endpoint { 2 } else { 1 });
    started[from..].iter().find_map(|chapter| {
        let visible = chapter
            .stop_ns
            .is_none_or(|stop| position_ns < stop || (endpoint && stop == duration_ns));
        let title = chapter.title.trim();
        (visible && !title.is_empty()).then_some(title)
    })
}

/// Only the last credits mark contributes to history. An earlier chapter
/// called "Credits" can be opening credits.
pub fn credits_start_ns(chapters: &[Chapter]) -> Option<u64> {
    chapters
        .iter()
        .rfind(|chapter| chapter.kind == ChapterKind::Credits)
        .map(|chapter| chapter.start_ns)
}

struct Candidate {
    chapter: Chapter,
    priority: (u8, bool, usize),
}

impl Candidate {
    fn read((entry, depth): (&gst::TocEntryRef, usize)) -> Option<Self> {
        if entry.entry_type() != gst::TocEntryType::Chapter {
            return None;
        }
        let (start, stop) = entry.start_stop_times()?;
        let start_ns = u64::try_from(start).ok()?;
        let title = entry
            .tags()
            .and_then(|tags| {
                let title = tags.get::<gst::tags::Title>()?;
                Some(limit_title(title.get()).to_owned())
            })
            .unwrap_or_default();
        let kind = classify(&title);
        Some(Self {
            priority: (kind_rank(kind, start_ns), !title.trim().is_empty(), depth),
            chapter: Chapter {
                start_ns,
                stop_ns: u64::try_from(stop).ok(),
                title,
                kind,
            },
        })
    }
}

/// Keep one mark per valid start. Rank by kind, title and depth, retaining
/// TOC order for ties. Only the winning entry can supply an explicit stop.
pub fn parse(toc: &gst::TocRef, duration_ns: Option<u64>) -> Vec<Chapter> {
    let mut candidates: Vec<_> = toc::entries(toc).filter_map(Candidate::read).collect();
    candidates.sort_by_key(|c| (c.chapter.start_ns, Reverse(c.priority)));
    candidates.dedup_by_key(|c| c.chapter.start_ns);

    let mut chapters: Vec<_> = candidates.into_iter().map(|c| c.chapter).collect();
    let mut next = None;
    for chapter in chapters.iter_mut().rev() {
        chapter.stop_ns = safe_stop(chapter.start_ns, chapter.stop_ns, next, duration_ns);
        next = Some(chapter.start_ns);
    }
    chapters
}

fn safe_stop(
    start: u64,
    explicit: Option<u64>,
    next: Option<u64>,
    duration: Option<u64>,
) -> Option<u64> {
    [explicit, next, duration]
        .into_iter()
        .flatten()
        .filter(|stop| *stop > start)
        .min()
}

/// Rank a chapter kind for same-start selection; higher wins. Any specific kind
/// beats `Other`. Intro and Credits can share a start, so the start decides:
/// at the very start of the file Intro wins (Skip Intro applies there), and
/// anywhere else Credits wins (it marks where the episode ends).
fn kind_rank(kind: ChapterKind, start_ns: u64) -> u8 {
    match (kind, start_ns == 0) {
        (ChapterKind::Intro, true) | (ChapterKind::Credits, false) => 2,
        (ChapterKind::Intro, false) | (ChapterKind::Credits, true) => 1,
        (ChapterKind::Other, _) => 0,
    }
}

fn classify(title: &str) -> ChapterKind {
    let normalized = title
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase();
    match normalized.as_str() {
        "intro" | "opening" | "opening credits" | "op" => ChapterKind::Intro,
        "credits" | "closing credits" | "end credits" | "ending credits" | "ed" => {
            ChapterKind::Credits
        }
        _ => ChapterKind::Other,
    }
}
