//! Keep the file and both readings together until the final order is known.
//! Only then can the first name supply a header and the other rows omit it.
use super::{
    meaningful_folder_name, normalise_prefix,
    syntax::{Form, Parts, Readings},
};
use std::{cmp::Ordering, collections::HashMap, path::PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct EpisodeNumber(pub String, pub u32, pub u32);

/// For grouping, an implicit season and season zero have the same number.
/// Bare files such as 01.mkv need a denser sequence than Episode 01.mkv.
pub(crate) struct Candidate {
    pub(super) number: EpisodeNumber,
    bare: bool,
}

impl Candidate {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Self::from_parts(Readings::read(name).identity()?)
    }

    fn from_parts(parts: &Parts) -> Option<Self> {
        if parts.form == Form::Ambiguous {
            return None;
        }
        let prefix = normalise_prefix(parts.prefix.as_deref().unwrap_or_default());
        let bare = prefix.is_empty() && !parts.marked();
        Some(Self {
            number: EpisodeNumber(prefix, parts.season().unwrap_or_default(), parts.episode),
            bare,
        })
    }

    fn same_group(&self, other: &Self) -> bool {
        self.number.0 == other.number.0 && self.bare == other.bare
    }
}

struct Entry {
    path: PathBuf,
    name: String,
    candidate: Option<Candidate>,
    display: Option<Parts>,
}

impl Entry {
    fn read(path: PathBuf, name: String, opened: Option<&Candidate>) -> Self {
        let readings = Readings::read(&name);
        let candidate = readings
            .identity()
            .and_then(Candidate::from_parts)
            .filter(|item| opened.is_none_or(|wanted| wanted.same_group(item)));
        Self {
            path,
            name,
            candidate,
            display: readings.display(),
        }
    }

    fn ordinal(&self) -> Option<(u32, u32)> {
        let number = &self.candidate.as_ref()?.number;
        Some((number.1, number.2))
    }
}

/// Automatic groups can omit unrelated files. Explicit folder selection
/// includes every file, even those without a recognizable episode number.
pub(crate) fn arrange_episodes(
    folder: &gio::File,
    names: Vec<(PathBuf, String)>,
    selected: bool,
    opened: Option<&Candidate>,
) -> Option<(Vec<PathBuf>, EpisodeDisplay)> {
    let mut entries: Vec<_> = names
        .into_iter()
        .map(|(path, name)| Entry::read(path, name, opened))
        .filter(|entry| selected || entry.candidate.is_some())
        .collect();
    if entries.is_empty() {
        return None;
    }
    if !numbered_order(&mut entries) {
        if !selected {
            return None;
        }
        entries = natural_order(entries);
    }
    let (paths, names) = entries
        .into_iter()
        .map(|entry| (entry.path, (entry.name, entry.display)))
        .unzip();
    Some((paths, EpisodeDisplay::new(folder, names)))
}

fn numbered_order(entries: &mut [Entry]) -> bool {
    let Some(first) = entries.first().and_then(|item| item.candidate.as_ref()) else {
        return false;
    };
    if entries.len() < 2
        || !entries
            .iter()
            .all(|e| e.candidate.as_ref().is_some_and(|c| first.same_group(c)))
    {
        return false;
    }
    let bare = first.bare;
    entries.sort_by_key(Entry::ordinal);
    // In a single group, duplicates are now adjacent.
    if !entries.is_sorted_by(|a, b| a.ordinal() < b.ordinal()) {
        return false;
    }
    if !bare {
        return true;
    }
    let low = entries[0].ordinal().unwrap().1;
    let high = entries[entries.len() - 1].ordinal().unwrap().1;
    high - low < 2 * entries.len() as u32
}

/// Fold case once per name, and only if this folder needs natural order.
/// Original spelling breaks ties between numeric runs with different padding.
fn natural_order(entries: Vec<Entry>) -> Vec<Entry> {
    let mut keyed: Vec<_> = entries
        .into_iter()
        .map(|entry| (entry.name.to_lowercase(), entry))
        .collect();
    keyed.sort_by(|(a, left), (b, right)| {
        natural_cmp(a, b).then_with(|| left.name.cmp(&right.name))
    });
    keyed.into_iter().map(|(_, entry)| entry).collect()
}

/// Compare folded names. Compare digit runs by magnitude without an integer
/// conversion, even for a very long sequence of digits.
pub(super) fn natural_cmp(a: &str, b: &str) -> Ordering {
    fn number(bytes: &[u8]) -> (&[u8], &[u8]) {
        let len = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
        let (digits, rest) = bytes.split_at(len);
        let zeros = digits.iter().take_while(|&&b| b == b'0').count();
        (&digits[zeros..], rest)
    }

    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    while let ([x, xs @ ..], [y, ys @ ..]) = (a, b) {
        let order = if x.is_ascii_digit() && y.is_ascii_digit() {
            let (left, rest_a) = number(a);
            let (right, rest_b) = number(b);
            (a, b) = (rest_a, rest_b);
            left.len().cmp(&right.len()).then_with(|| left.cmp(right))
        } else {
            (a, b) = (xs, ys);
            x.cmp(y)
        };
        if !order.is_eq() {
            return order;
        }
    }
    a.len().cmp(&b.len())
}

const EPISODE_PREFIX: &str = "Episode ";

/// Separate the ordinal so the list can keep it visible when a title wraps.
/// These strings stay with the snapshot, including for rows never bound by GTK.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EpisodeDisplayLabel {
    pub number: Option<Box<str>>,
    pub title: Option<Box<str>>,
}

impl EpisodeDisplayLabel {
    /// A title supplies the context for a short ordinal. In a number-only
    /// row keep "Episode", and always keep an explicit season.
    pub fn row_text(&self) -> (Option<&str>, &str) {
        let title = self.title.as_deref().unwrap_or_default();
        let number = self.number.as_deref().map(|number| {
            if title.is_empty() {
                number
            } else {
                number.strip_prefix(EPISODE_PREFIX).unwrap_or(number)
            }
        });
        (number, title)
    }
}

#[derive(Debug)]
pub(crate) struct EpisodeDisplay {
    pub header: Option<String>,
    pub labels: Box<[EpisodeDisplayLabel]>,
    pub has_titles: bool,
}

impl EpisodeDisplay {
    pub(super) fn new(folder: &gio::File, names: Vec<(String, Option<Parts>)>) -> Self {
        let shared = shared_prefix(&names);
        // Here S00 and no season are displayed differently, so they don't
        // collide. Include the filename for both cuts of a duplicated number.
        let numbers = names
            .iter()
            .filter_map(|(_, parts)| parts.as_ref().map(Parts::display_number));
        let mut counts = HashMap::new();
        // The usual numbered series needs no table. Check the actual display
        // numbers since a title can have a different reading for grouping.
        if !numbers.clone().is_sorted_by(|a, b| a < b) {
            for number in numbers {
                *counts.entry(number).or_insert(0) += 1;
            }
        }
        let labels: Box<[_]> = names
            .into_iter()
            .map(|(name, parts)| {
                let Some(parts) = parts else {
                    return EpisodeDisplayLabel {
                        number: None,
                        title: Some(name.into_boxed_str()),
                    };
                };
                let duplicate = counts.get(&parts.display_number()).is_some_and(|&n| n > 1);
                parts.label(name, shared.is_some(), duplicate)
            })
            .collect();
        Self {
            header: shared.or_else(|| meaningful_folder_name(folder)),
            has_titles: labels.iter().any(|label| label.title.is_some()),
            labels,
        }
    }
}

fn shared_prefix(names: &[(String, Option<Parts>)]) -> Option<String> {
    if names.len() < 2 {
        return None;
    }
    let first = names[0].1.as_ref()?.prefix.as_deref()?;
    let key = normalise_prefix(first);
    for (_, parts) in &names[1..] {
        let prefix = parts.as_ref()?.prefix.as_deref()?;
        if prefix != first && normalise_prefix(prefix) != key {
            return None;
        }
    }
    Some(first.trim().to_string())
}

impl Parts {
    fn display_number(&self) -> (Option<u32>, u32) {
        (self.season(), self.episode)
    }

    fn label(self, filename: String, shared: bool, duplicate: bool) -> EpisodeDisplayLabel {
        let ambiguous = !shared && !self.marked() && self.prefix.is_some();
        let number = (!ambiguous).then(|| match self.season() {
            Some(season) => format!("S{season:02}E{:02}", self.episode),
            None => format!("{EPISODE_PREFIX}{:02}", self.episode),
        });
        let title = if duplicate || ambiguous {
            Some(filename)
        } else if shared {
            self.title
        } else {
            match (self.prefix, self.title) {
                (Some(prefix), Some(title)) => Some(format!("{prefix} — {title}")),
                (Some(prefix), None) => Some(prefix),
                (None, title) => title,
            }
        };
        EpisodeDisplayLabel {
            number: number.map(String::into_boxed_str),
            title: title.map(String::into_boxed_str),
        }
    }
}
