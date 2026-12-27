//! For which films and series the user wants a way back after a jump. It is off
//! until it is turned on, so the file only lists those where it is on.
use crate::{
    state_file::{
        Repair, app_data_dir, lock_state_file, playback_preferences, repair, unix_seconds,
        update_json_object, valid_entries,
    },
    subtitles::SubtitleScope,
};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

pub(crate) const FILE_NAME: &str = "way_back_preferences.json";

type Choices = HashMap<String, bool>;

fn path() -> io::Result<PathBuf> {
    Ok(app_data_dir()?.join(FILE_NAME))
}

/// A damaged choice counts as off, and the others stay in use.
pub(crate) fn load(scope: &SubtitleScope) -> (bool, Option<io::Error>) {
    load_at(path(), scope)
}

fn load_at(path: io::Result<PathBuf>, scope: &SubtitleScope) -> (bool, Option<io::Error>) {
    let (all, error): (Choices, _) = playback_preferences(path, |raw| valid_entries(&raw));
    let choice = scope.keys().find_map(|key| all.get(key));
    (choice.copied().unwrap_or(false), error)
}

pub(crate) fn save(scope: &SubtitleScope, enabled: bool) -> io::Result<()> {
    save_at(&path()?, scope, enabled)
}

fn save_at(path: &Path, scope: &SubtitleScope, enabled: bool) -> io::Result<()> {
    let _lock = lock_state_file(path)?;
    update_json_object(path, |all: &mut Choices| {
        for key in scope.keys() {
            all.remove(key);
        }
        if let (Some(key), true) = (scope.keys().next(), enabled) {
            all.insert(key.to_owned(), true);
        }
        Ok(())
    })?;
    Ok(())
}

/// Lets edits work again after the file was damaged. See `state_file::repair`.
pub(crate) fn repair_choices() -> io::Result<Option<Repair>> {
    repair(&path()?, unix_seconds(), |raw| -> Choices {
        valid_entries(&raw)
    })
}
