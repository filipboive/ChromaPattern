//! Progress that a series has in another folder, from before it was moved or
//! renamed. Hides how that folder is recognised and which gaps it can fill.
//!
//! Keys are hashes, so the old path has to be known and is only believed if it
//! hashes to the stored key. A folder that can still be seen was copied, not
//! moved. One on an unplugged disk looks the same as one that is gone.
use super::{
    ChangedMark, History, MarkEdits, Marking, Patch, Preferences, Series, WatchedChange, decide,
    get_file_location, preferences_path, read_strictly, record_completions, try_edit_preferences,
    with_mark_edits,
};
use crate::{
    episode_name::{names_part_of_show, names_show},
    history::{Completion, CopyWrite, NEW_VIEWING_NS, Receipt},
    media_identity::{host_form, host_paths, key_on_host},
    series::PreferenceEdit,
};
use gio::prelude::*;
use std::{collections::HashMap, io, path::PathBuf};

/// Another folder with progress for the episodes of a series.
#[derive(Clone, Debug)]
pub(crate) struct Former {
    /// The end of its path, for the user.
    pub name: String,
    /// How many of its episodes were watched.
    pub watched: usize,
    /// The series was already watched where it is now. That is newer, so the
    /// old folder only adds what is missing and there is nothing to ask.
    pub underway: bool,
    key: String,
    /// What each episode of the series would be remembered as in that folder.
    keys: Vec<String>,
}

/// The preference edit knows which positions to propose. The history lock
/// decides which of them still have a gap to fill.
pub(crate) struct Marked {
    undo: Undo,
    proposed: Vec<(String, String)>,
}

impl Marked {
    /// The marks are there already, so take them back if this fails. None if
    /// there is no position to copy.
    pub fn start_positions(&self, history: &mut History) -> io::Result<Option<Receipt>> {
        history.start_copy(&self.proposed)
    }

    pub fn added(self, positions: CopyWrite) -> Added {
        Added {
            undo: self.undo,
            positions,
        }
    }

    /// Leaves the preferences as they were before the copy, except for what was
    /// changed since. The user can be asked again. Never waits, and changes
    /// nothing if the marks of the copy fail in the end.
    pub fn take_back(&self) -> io::Result<PreferenceEdit> {
        let mut undo = self.undo.clone();
        with_mark_edits(|edits| {
            let ours = |change: &ChangedMark| edits.current(&change.key) == change.revision;
            undo.marks.0.retain(ours);
        });
        decide(&preferences_path()?, None, move |prefs| {
            // Only what still holds the answer of this copy.
            if prefs.copied.get(&undo.series) != Some(&undo.old) {
                return;
            }
            for change in &undo.marks.0 {
                change.restore(prefs);
            }
            if undo.ending.is_some() && prefs.endings.get(&undo.series) == undo.ending.as_ref() {
                prefs.endings.remove(&undo.series);
            }
            let answers = [
                (&mut prefs.copied, &undo.copied),
                (&mut prefs.declined, &undo.declined),
                (&mut prefs.copying, &undo.copying),
            ];
            for (map, before) in answers {
                match before {
                    Some(key) => map.insert(undo.series.clone(), key.clone()),
                    None => map.remove(&undo.series),
                };
            }
        })
    }
}

/// What a copy added, with what Undo needs to take it out again.
#[derive(Clone)]
pub(crate) struct Added {
    undo: Undo,
    pub positions: CopyWrite,
}

#[derive(Clone)]
struct Undo {
    series: String,
    old: String,
    marks: WatchedChange,
    ending: Option<u32>,
    /// What the preferences said about earlier copies.
    copied: Option<String>,
    declined: Option<String>,
    copying: Option<String>,
    /// This copy has an entry in `copying`.
    noted: bool,
}

impl Undo {
    fn restore(&self, prefs: &mut Preferences, edits: &MarkEdits, chosen: &mut Patch) {
        self.marks.restore(prefs, edits, chosen);
        if self.ending.is_some() && prefs.endings.get(&self.series) == self.ending.as_ref() {
            prefs.endings.remove(&self.series);
            chosen.choose_ending(prefs, &self.series);
        }
    }
}

impl Added {
    pub fn is_empty(&self) -> bool {
        self.undo.marks.0.is_empty() && self.undo.ending.is_none() && self.positions.is_empty()
    }

    pub fn position_keys(&self) -> Vec<String> {
        self.positions.destinations().cloned().collect()
    }

    /// Notes that nothing is missing any more, once the positions are on disk.
    pub fn finish(&self) -> io::Result<Option<PreferenceEdit>> {
        if !self.undo.noted {
            return Ok(None);
        }
        let (series, old) = (self.undo.series.clone(), self.undo.old.clone());
        let finished = move |prefs: &mut Preferences| {
            if prefs.copying.get(&series) == Some(&old) {
                prefs.copying.remove(&series);
            }
        };
        let written = self.positions.receipt.clone();
        decide(&preferences_path()?, written, finished).map(Some)
    }

    /// Takes back all but the positions, and does not offer them again. What
    /// was changed since then stays.
    pub fn undo(&self) -> io::Result<PreferenceEdit> {
        let undo = &self.undo;
        try_edit_preferences(&preferences_path()?, |prefs, edits, chosen| {
            undo.restore(prefs, edits, chosen);
            prefs.copied.remove(&undo.series);
            prefs.copying.remove(&undo.series);
            prefs.declined.insert(undo.series.clone(), undo.old.clone());
            chosen.choose_answer(prefs, &undo.series);
            Ok(Marking::None)
        })
    }
}

impl Former {
    pub fn keys(&self) -> &[String] {
        &self.keys
    }
}

impl Series {
    /// Asks the document portal and the disk, so it runs on a worker.
    pub(crate) fn find_former(&self, history: &History) -> Option<Former> {
        let prefs = read_strictly(&preferences_path().ok()?).ok()?;
        let flatpak = std::env::var_os("FLATPAK_ID").is_some();
        self.find_former_with(&prefs, history, flatpak, host_paths)
    }

    fn find_former_with(
        &self,
        prefs: &Preferences,
        history: &History,
        flatpak: bool,
        locate: impl FnOnce(&[&str]) -> Vec<Option<PathBuf>>,
    ) -> Option<Former> {
        let others = prefs.folders.iter().filter(|(key, _)| **key != self.key);
        let (keys, uris): (Vec<_>, Vec<_>) = others.map(|(k, uri)| (k, uri.as_str())).unzip();
        if keys.is_empty() || prefs.declined.contains_key(&self.key) {
            return None;
        }
        let here = get_file_location(&self.folder).path()?;
        let names: Vec<_> = self.episodes.iter().map(|e| e.basename()).collect();
        let names: Vec<PathBuf> = names.into_iter().collect::<Option<_>>()?;
        let underway = self.is_underway(history, prefs);
        let candidates = keys.into_iter().zip(&uris).zip(locate(&uris));
        let known = candidates.filter_map(|((key, uri), path)| {
            let path = path.filter(|path| key_on_host(path, flatpak) == *key)?;
            let old = Former {
                name: short_name(&path),
                watched: 0,
                underway,
                key: key.clone(),
                keys: names
                    .iter()
                    .map(|name| key_on_host(&path.join(name), flatpak))
                    .collect(),
            };
            let remembered =
                |key: &String| history.get(key).is_some() || prefs.watched.contains_key(key);
            let shared = old.keys.iter().zip(&names).filter(|(k, _)| remembered(k));
            let mut shared = shared.map(|(_, name)| name).peekable();
            shared.peek()?;
            // Every series has an S01E01.mkv.
            let same_show = shared.any(|name| names_show(&name.to_string_lossy()))
                || same_folder_name(&host_form(&path, flatpak), &here);
            same_show.then_some((old, uri))
        });
        let known = known.map(|(old, uri)| {
            let last_played = old.keys.iter().filter_map(|key| history.rank(key)).max();
            (old, uri, last_played)
        });
        let known: Vec<_> = known.collect();
        // The answer in one folder about another shows that the series was in
        // both. Playback shows which came last, as it can also move back.
        let answered = |here: &Former, about: &Former| {
            let answers = [prefs.copied.get(&here.key), prefs.declined.get(&here.key)];
            answers.contains(&Some(&about.key))
        };
        let left = |(old, _, last): &(Former, _, Option<usize>)| {
            known.iter().any(|(other, _, other_last)| {
                if last.is_some() && other_last.is_some() {
                    other_last > last && (answered(other, old) || answered(old, other))
                } else {
                    answered(other, old)
                }
            })
        };
        let mut found = known.iter().filter(|folder| {
            let (old, uri, _) = folder;
            let gone = || !gio::File::for_uri(uri).query_exists(gio::Cancellable::NONE);
            !left(folder) && self.fill_gaps(old, history, &mut prefs.clone()).is_some() && gone()
        });
        // With several of them, a guess could be the wrong one.
        let (old, ..) = found.next()?;
        if found.next().is_some() {
            return None;
        }
        let mut old = old.clone();
        let ending = prefs.endings.get(&old.key).copied();
        let watched = |key: &String| {
            let saved = history.get(key);
            let finished = saved.is_some_and(|saved| Self::is_finished(saved, ending));
            prefs.mark(key).watched.unwrap_or(finished)
        };
        old.watched = old.keys.iter().filter(|key| watched(key)).count();
        Some(old)
    }

    /// Whether any episode was watched in this folder, beyond a first look.
    fn is_underway(&self, history: &History, prefs: &Preferences) -> bool {
        let ending = prefs.endings.get(&self.key).copied();
        self.keys().iter().any(|key| {
            let mark = prefs.mark(key);
            let played = history.get(key).is_some_and(|saved| {
                // A cleared episode keeps its position until it is played again.
                mark.rewatch != Some(saved.position_ns)
                    && (saved.position_ns >= NEW_VIEWING_NS || Self::is_finished(saved, ending))
            });
            mark.watched == Some(true) || played
        })
    }

    /// Adds what the old folder knows and this one doesn't, except positions.
    /// What this folder knows already is newer and stays. Only the place in an
    /// episode that was just begun gives way, unless the series is underway.
    ///
    /// Returns the positions to copy, as pairs of an old and a new key, or None
    /// if the old folder has nothing to add.
    fn fill_gaps(
        &self,
        old: &Former,
        history: &History,
        prefs: &mut Preferences,
    ) -> Option<Vec<(String, String)>> {
        let ending = prefs.endings.get(&old.key).copied();
        if let Some(seconds) = ending
            && !prefs.endings.contains_key(&self.key)
        {
            // Keep completions in this folder under the rule that earned them.
            record_completions(&self.key, prefs, self.saved_positions(history));
            prefs.endings.insert(self.key.clone(), seconds);
        }
        let gives_way = self.first_looks_give_way(old, history, prefs);
        let unfinished = prefs.copying.get(&self.key) == Some(&old.key);
        let (mut gains, mut positions) = (false, Vec::new());
        for (from, to) in old.keys.iter().zip(self.keys()) {
            let saved = history.get(from);
            let (before, there) = (prefs.mark(to), prefs.mark(from));
            let here = history.get(to);
            let finished = saved.is_some_and(|saved| Self::is_finished(saved, ending));
            let watched = there.watched.or(finished.then_some(true));
            // The first attempt at this copy can have left its mark here.
            let own = before.watched.is_some()
                && !(unfinished
                    && (before.watched, before.unticked_at) == (watched, there.unticked_at));
            let position = saved.filter(|saved| {
                here.is_none_or(|here| gives_way && !own && here.gives_way_to(saved.position_ns))
            });
            let played_here = here.is_some() && position.is_none();
            let mut mark = before.clone();
            // An old "not watched" says nothing about a newer viewing.
            if before.watched.is_none() && (watched == Some(true) || !played_here) {
                mark.watched = watched;
                mark.unticked_at = there.unticked_at;
            }
            // It refers to the position that comes with it.
            if position.is_some() {
                mark.rewatch = there.rewatch;
                positions.push((from.clone(), to.clone()));
            }
            prefs.restore_mark(to, &mark);
            gains |= mark != before || position.is_some();
        }
        gains.then_some(positions)
    }

    /// Whether a place that was only just begun here makes room. The user can
    /// start over here after a copy, so it does not once that is complete.
    fn first_looks_give_way(&self, old: &Former, history: &History, prefs: &Preferences) -> bool {
        let from_old = |answers: &HashMap<String, String>| answers.get(&self.key) == Some(&old.key);
        if !from_old(&prefs.copying) {
            return !from_old(&prefs.copied) && !old.underway;
        }
        // All positions of a copy arrive together. If one is here, only the
        // note about it could not be removed.
        let mut pairs = old.keys.iter().zip(self.keys());
        !pairs.any(|(from, to)| {
            let here = history.get(to);
            here.is_some() && here == history.get(from)
        })
    }

    /// The positions that it returns still have to be copied, after the marks.
    pub(crate) fn copy_marks<'a>(
        &self,
        old: &Former,
        history: &History,
        pending: impl IntoIterator<Item = &'a Completion>,
    ) -> io::Result<(PreferenceEdit, Marked)> {
        let mut undo = Undo {
            series: self.key.clone(),
            old: old.key.clone(),
            marks: WatchedChange(Vec::new()),
            ending: None,
            copied: None,
            declined: None,
            copying: None,
            noted: false,
        };
        let mut proposed = Vec::new();
        let edit = try_edit_preferences(&preferences_path()?, |prefs, edits, chosen| {
            let had_ending = prefs.endings.contains_key(&self.key);
            if !had_ending && prefs.endings.contains_key(&old.key) {
                self.keep_finished(pending, prefs, chosen);
            }
            let before: Vec<_> = self.keys().iter().map(|key| prefs.mark(key)).collect();
            undo.copied = prefs.copied.get(&self.key).cloned();
            undo.declined = prefs.declined.get(&self.key).cloned();
            undo.copying = prefs.copying.get(&self.key).cloned();
            let gives_way = self.first_looks_give_way(old, history, prefs);
            let positions = self.fill_gaps(old, history, prefs);
            proposed = positions.unwrap_or_default();
            if !had_ending {
                undo.ending = prefs.endings.get(&self.key).copied();
            }
            for (key, before) in self.keys().iter().zip(before) {
                let after = prefs.mark(key);
                if after != before {
                    undo.marks.0.push(ChangedMark {
                        key: key.clone(),
                        before,
                        after,
                        revision: edits.current(key),
                    });
                }
            }
            prefs.copied.insert(self.key.clone(), old.key.clone());
            // With the marks here, a first look would pass for a new start if
            // the positions never arrived.
            let first_look = proposed.iter().any(|(_, to)| history.has_place(to));
            let unfinished = undo.copying.as_ref() == Some(&old.key);
            undo.noted = gives_way && (first_look || unfinished) && !proposed.is_empty();
            if undo.noted {
                prefs.copying.insert(self.key.clone(), old.key.clone());
            } else {
                prefs.copying.remove(&self.key);
            }
            // The user can change their mind.
            prefs.declined.remove(&self.key);
            chosen.choose_answer(prefs, &self.key);
            Ok(Marking::None)
        })?;
        Ok((edit, Marked { undo, proposed }))
    }

    /// The user does not want the progress of another folder here.
    pub(crate) fn decline(&self, old: &Former) -> io::Result<PreferenceEdit> {
        try_edit_preferences(&preferences_path()?, |prefs, _, chosen| {
            prefs.declined.insert(self.key.clone(), old.key.clone());
            chosen.choose_answer(prefs, &self.key);
            Ok(Marking::None)
        })
    }
}

/// Include the parent folder to distinguish season folders with the same name.
fn short_name(path: &std::path::Path) -> String {
    let parts: Vec<_> = path.iter().filter(|part| *part != "/").collect();
    let end = &parts[parts.len().saturating_sub(2)..];
    let end: PathBuf = end.iter().collect();
    end.to_string_lossy().into_owned()
}

/// `Season 1` in another show is not the same folder.
fn same_folder_name(old: &std::path::Path, new: &std::path::Path) -> bool {
    let part = new
        .file_name()
        .is_some_and(|name| names_part_of_show(&name.to_string_lossy()));
    let compared = if part { 2 } else { 1 };
    old.iter()
        .rev()
        .take(compared)
        .eq(new.iter().rev().take(compared))
}
