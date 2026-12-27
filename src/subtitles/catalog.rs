//! Evidence for one episode. A file chosen outside the scan can be offered
//! and explicitly selected, but never enters the automatic candidate set.

use super::{
    Candidate, Episode, EpisodeMatches, Selection, SelectionStatus, SubtitleOverride,
    SubtitlePreferences, checked_candidate, discover, resolve, selection,
};
use std::{
    collections::{HashMap, hash_map::Entry},
    rc::Rc,
};

pub struct EpisodeFiles {
    discovered: EpisodeMatches,
    checked: Option<CheckedFile>,
}

// Remember a negative answer too, so a missing file ends the check.
enum CheckedFile {
    Available(Candidate),
    Missing(String),
}

impl CheckedFile {
    fn read(uri: &str) -> Self {
        match checked_candidate(uri) {
            Some(file) => Self::Available(file),
            None => Self::Missing(uri.to_owned()),
        }
    }

    fn uri(&self) -> &str {
        match self {
            Self::Available(file) => &file.uri,
            Self::Missing(uri) => uri,
        }
    }
}

impl EpisodeMatches {
    pub(super) fn find(&self, uri: &str) -> Option<&Candidate> {
        self.candidates
            .iter()
            .chain(&self.seed_suggestions)
            .find(|file| file.uri == uri)
    }
}

impl EpisodeFiles {
    pub(super) fn read(discovered: EpisodeMatches, preferences: &SubtitlePreferences) -> Self {
        let mut files = Self {
            discovered,
            checked: None,
        };
        let choice = preferences.overrides.get(&files.discovered.episode_key);
        if let Some(SubtitleOverride::File { uri }) = choice
            && files.needs_check(uri)
        {
            files.checked = Some(CheckedFile::read(uri));
        }
        files
    }

    fn needs_check(&self, uri: &str) -> bool {
        self.checked.as_ref().map(CheckedFile::uri) != Some(uri)
            && self.discovered.find(uri).is_none()
    }

    fn extra(&self) -> Option<&Candidate> {
        match &self.checked {
            Some(CheckedFile::Available(file)) => Some(file),
            _ => None,
        }
    }

    pub fn choices(&self) -> impl Iterator<Item = &Candidate> {
        self.discovered.candidates.iter().chain(self.extra())
    }

    pub fn suggestions(&self) -> &[Candidate] {
        &self.discovered.seed_suggestions
    }

    pub fn selection(&self, preferences: &SubtitlePreferences) -> Selection {
        let key = &self.discovered.episode_key;
        let choice = resolve(key, &self.discovered, preferences);
        if choice.status == SelectionStatus::Unavailable
            && let Some(file) = self.extra()
            && let Some(SubtitleOverride::File { uri }) = preferences.overrides.get(key)
            && *uri == file.uri
        {
            return selection(SelectionStatus::Manual, Some(file.clone()));
        }
        choice
    }

    /// Keep explicit files in the menu even when series Off masks them. Only
    /// a confirmed suggestion can appear here, labelled as a manual file.
    pub(super) fn menu(self, choice: Option<&SubtitleOverride>) -> Vec<Candidate> {
        let mut candidates = self.discovered.candidates;
        let suggestions = self.discovered.seed_suggestions;
        if let Some(SubtitleOverride::File { uri }) = choice {
            if let Some(CheckedFile::Available(file)) = self.checked
                && file.uri == *uri
            {
                candidates.push(file);
            } else if suggestions.iter().any(|c| c.uri == *uri)
                && let Some(file) = checked_candidate(uri)
            {
                candidates.push(file);
            }
        }
        candidates
    }
}

/// One scan for all the cards. Only a folder or seed change needs another
/// scan. A card coming back into view resolves the current draft on demand.
pub struct Catalog {
    rows: Vec<EpisodeFiles>,
    by_key: HashMap<String, usize>,
    unique_suggestions: Vec<usize>,
}

impl Catalog {
    pub fn scan(episodes: &[Episode], preferences: &SubtitlePreferences) -> Self {
        let mut by_key = HashMap::with_capacity(episodes.len());
        let rows: Vec<_> = discover(episodes, preferences)
            .into_iter()
            .enumerate()
            .map(|(index, found)| {
                // Distinct portal entries can have one persistent key. As in
                // the preference map, the last row for a key wins.
                by_key.insert(found.episode_key.clone(), index);
                EpisodeFiles::read(found, preferences)
            })
            .collect();
        // Bulk acceptance must use the same row as a visible card.
        let unique_suggestions = by_key
            .values()
            .copied()
            .filter(|&index| {
                let row = &rows[index].discovered;
                !row.incomplete && row.candidates.is_empty() && row.seed_suggestions.len() == 1
            })
            .collect();
        Self {
            rows,
            by_key,
            unique_suggestions,
        }
    }

    pub fn episode(&self, key: &str) -> Option<&EpisodeFiles> {
        self.by_key.get(key).map(|&index| &self.rows[index])
    }

    pub fn languages(&self) -> impl Iterator<Item = &str> {
        self.rows
            .iter()
            .flat_map(|files| files.choices().chain(files.suggestions()))
            .filter_map(|file| file.language.as_deref())
    }

    fn suggestions(&self) -> impl Iterator<Item = (&str, &str)> {
        self.unique_suggestions.iter().map(|&index| {
            let row = &self.rows[index].discovered;
            let file = &row.seed_suggestions[0];
            (row.episode_key.as_str(), file.uri.as_str())
        })
    }

    pub fn suggestion_count(&self, draft: &SubtitlePreferences) -> usize {
        self.suggestions()
            .filter(|(key, _)| !draft.overrides.contains_key(*key))
            .count()
    }

    pub fn accept_suggestions(&self, draft: &mut SubtitlePreferences) -> usize {
        let mut accepted = 0;
        for (key, uri) in self.suggestions() {
            if let Entry::Vacant(slot) = draft.overrides.entry(key.to_owned()) {
                slot.insert(SubtitleOverride::File {
                    uri: uri.to_owned(),
                });
                accepted += 1;
            }
        }
        accepted
    }
}

/// One dialog's search. A generation lasts through the folder scan and any
/// file checks it still needs. Only a complete catalog becomes visible.
#[derive(Default)]
pub struct CatalogSearch {
    generation: u64,
    current: Option<Rc<Catalog>>,
}

pub enum Publication {
    Superseded,
    Verify(Verification),
    Ready(Rc<Catalog>),
}

impl CatalogSearch {
    pub fn begin(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.current = None;
        self.generation
    }

    pub fn current(&self) -> Option<Rc<Catalog>> {
        self.current.clone()
    }

    pub fn receive<E>(
        &mut self,
        generation: u64,
        result: Result<Catalog, E>,
        draft: &SubtitlePreferences,
    ) -> Result<Publication, E> {
        if self.generation != generation || self.current.is_some() {
            return Ok(Publication::Superseded);
        }
        let catalog = result?;
        // Old dropdowns are still live during the search. A file just
        // selected from one can be outside the new scan.
        let mut pending = Vec::new();
        for (key, choice) in &draft.overrides {
            if let SubtitleOverride::File { uri } = choice
                && let Some(&index) = catalog.by_key.get(key)
                && catalog.rows[index].needs_check(uri)
            {
                pending.push((index, uri.clone()));
            }
        }
        if !pending.is_empty() {
            return Ok(Publication::Verify(Verification { catalog, pending }));
        }
        let ready = Rc::new(catalog);
        self.current = Some(ready.clone());
        Ok(Publication::Ready(ready))
    }
}

/// Send just the unchecked URIs back with the unpublished catalog. The
/// worker doesn't need to copy the draft or walk the episode list again.
pub struct Verification {
    catalog: Catalog,
    pending: Vec<(usize, String)>,
}

impl Verification {
    pub fn run(mut self) -> Catalog {
        for (index, uri) in self.pending {
            self.catalog.rows[index].checked = Some(CheckedFile::read(&uri));
        }
        self.catalog
    }
}
