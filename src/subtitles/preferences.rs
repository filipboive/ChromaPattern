//! Only the language choice (including Off) can follow a show across folders.
//! Grants, file overrides and seed pairs belong to the opened series folder.
//! A video outside a series has settings of its own.
use super::{SubtitleOverride, SubtitlePreferences, checked_candidate};
use crate::{
    episode_name::show_key,
    state_file::{
        Repair, app_data_dir, lock_state_file, read_json_object_or_missing, repair, unix_seconds,
        update_json_object, valid_entries,
    },
};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

type Settings = HashMap<String, SubtitlePreferences>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleScope {
    folder: Option<String>,
    shared: Option<String>,
    single: bool,
}

impl SubtitleScope {
    pub fn new(video: &gio::File, series_key: Option<&str>) -> Option<Self> {
        let shared = show_key(video);
        if series_key.is_none() && shared.is_none() {
            return None;
        }
        Some(Self {
            folder: series_key.map(str::to_owned),
            shared,
            single: false,
        })
    }

    /// One video on its own. Its key says that it is not a folder's.
    pub fn for_video(key: &str) -> Self {
        Self {
            folder: Some(format!("video:{key}")),
            shared: None,
            single: true,
        }
    }

    pub fn is_single_video(&self) -> bool {
        self.single
    }

    /// The names of its saved settings. The first one that has a choice counts.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.shared.iter().chain(&self.folder).map(String::as_str)
    }

    fn read(&self, all: &Settings) -> SubtitlePreferences {
        let mut settings = self
            .folder
            .as_ref()
            .and_then(|key| all.get(key))
            .cloned()
            .unwrap_or_default();
        // Existing folder preferences remain effective until the user makes
        // a new show-wide choice. No directory grants are read from this key.
        if let Some(shared) = self.shared.as_ref().and_then(|key| all.get(key)) {
            settings.mode = shared.mode.clone();
        }
        settings
    }

    pub fn load(&self) -> io::Result<SubtitlePreferences> {
        Ok(self.read(&read_json_object_or_missing(&preferences_path()?)?))
    }

    pub fn for_playback(&self) -> (SubtitlePreferences, Option<io::Error>) {
        self.for_playback_at(preferences_path())
    }

    fn for_playback_at(
        &self,
        path: io::Result<PathBuf>,
    ) -> (SubtitlePreferences, Option<io::Error>) {
        let mut unreadable = false;
        let (all, error) = crate::state_file::playback_preferences(path, |raw| {
            let settings: Settings = valid_entries(&raw);
            unreadable = !raw.is_object()
                || self
                    .folder
                    .iter()
                    .chain(self.shared.iter())
                    .any(|key| raw.get(key).is_some() && !settings.contains_key(key));
            settings
        });
        let mut selected = self.read(&all);
        if self.single {
            // The settings are about this one file, so a subtitle file that is
            // gone leaves the language, or else the automatic choice.
            selected.overrides.retain(|_, choice| match choice {
                SubtitleOverride::File { uri } => checked_candidate(uri).is_some(),
                SubtitleOverride::Off => true,
            });
        } else if unreadable {
            // Do not guess a track when this scope's choice is damaged.
            selected.mode = super::SubtitleMode::Off;
        }
        (selected, error)
    }

    pub fn update(
        &self,
        edit: impl FnOnce(&mut SubtitlePreferences) -> io::Result<()>,
    ) -> io::Result<()> {
        self.update_at(&preferences_path()?, edit)
    }

    fn update_at(
        &self,
        path: &Path,
        edit: impl FnOnce(&mut SubtitlePreferences) -> io::Result<()>,
    ) -> io::Result<()> {
        let _lock = lock_state_file(path)?;
        update_json_object(path, |all: &mut Settings| {
            let mut settings = self.read(all);
            edit(&mut settings)?;
            if let Some(shared) = &self.shared {
                all.entry(shared.clone()).or_default().mode = std::mem::take(&mut settings.mode);
            }
            if let Some(folder) = &self.folder {
                if settings == SubtitlePreferences::default() {
                    all.remove(folder);
                } else {
                    all.insert(folder.clone(), settings);
                }
            }
            Ok(())
        })?;
        Ok(())
    }
}

/// Lets edits work again after the file was damaged. See `state_file::repair`.
pub(crate) fn repair_preferences() -> io::Result<Option<Repair>> {
    repair_at(&preferences_path()?, unix_seconds())
}

fn repair_at(path: &Path, stamp: u64) -> io::Result<Option<Repair>> {
    repair(path, stamp, |raw| -> Settings { valid_entries(&raw) })
}

fn preferences_path() -> io::Result<PathBuf> {
    Ok(app_data_dir()?.join("subtitle_preferences.json"))
}
