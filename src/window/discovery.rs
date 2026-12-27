//! What the user's file or folder turns out to be: a video on its own, part
//! of a series, or something that needs folder access first. Reads folders
//! and settings, so it runs on a worker thread and never touches GTK.
use std::{io, sync::Arc};

use gtk::prelude::*;

use crate::{
    media_identity::{get_file_location, is_single_file_grant, resolve_document_open},
    series::{Series, VideoSeries},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StartMode {
    Normal,
    Paused,
    Resume,
    /// Correct the current episode at a newly copied position.
    Copied,
}

impl StartMode {
    pub(super) fn resumes(self) -> bool {
        matches!(self, Self::Resume | Self::Copied)
    }
}

pub(super) enum OpenSource {
    Video(gio::File, StartMode),
    Folder(gio::File),
    Enable {
        video: gio::File,
        folder: Option<gio::File>,
    },
}

pub(super) enum Discovery {
    Video(gio::File, VideoSeries, StartMode, Option<io::Error>),
    Folder(Option<Arc<Series>>),
    Attach(Arc<Series>, usize),
    RequestAccess(Option<gio::File>),
    OfferSeriesFolder,
    WrongFolder,
}

pub(super) enum OpenError {
    Video(gio::File, io::Error),
    Folder(glib::Error),
}

impl OpenSource {
    pub(super) fn discover(self, cancel: &gio::Cancellable) -> Result<Discovery, OpenError> {
        match self {
            Self::Video(file, mode) => {
                let file =
                    resolve_document_open(&file).map_err(|error| OpenError::Video(file, error))?;
                let (found, error) = Series::for_video_with_mode(&file, Some(cancel));
                Ok(Discovery::Video(file, found, mode, error))
            }
            Self::Folder(folder) => Series::discover_checked(&folder, true, Some(cancel))
                .map(Discovery::Folder)
                .map_err(OpenError::Folder),
            Self::Enable { video, folder } => folder_around(&video, folder, cancel),
        }
    }
}

fn folder_around(
    video: &gio::File,
    folder: Option<gio::File>,
    cancel: &gio::Cancellable,
) -> Result<Discovery, OpenError> {
    // Only the picker gets a host path hint. Read files through the
    // existing grant or a new folder grant returned by the portal.
    let request_access = || Discovery::RequestAccess(get_file_location(video).parent());
    let explicit = folder.is_some();
    let single = is_single_file_grant(video);
    if single && get_file_location(video).equal(video) {
        // Older document portals don't report the host path. A separate
        // folder grant cannot prove which file is playing, even by name.
        return Ok(Discovery::OfferSeriesFolder);
    }
    if !explicit && single {
        // The parent is a document ID, not a directory grant. A saved
        // folder is usable only if it still resolves to this exact video.
        if let Some(grant) = Series::remembered_folder(video)
            && let Ok(Some(series)) = Series::discover_checked(&grant, true, Some(cancel))
            && let Some(index) = series.episode_index(video)
        {
            return Ok(Discovery::Attach(series, index));
        }
        return Ok(request_access());
    }
    let Some(folder) = folder.or_else(|| video.parent()) else {
        return Ok(Discovery::WrongFolder);
    };
    let series = match Series::discover_checked(&folder, true, Some(cancel)) {
        Err(error) if !explicit && error.matches(gio::IOErrorEnum::PermissionDenied) => {
            return Ok(request_access());
        }
        result => result.map_err(OpenError::Folder)?,
    };
    if let Some(series) = series
        && let Some(index) = series.episode_index(video)
    {
        return Ok(Discovery::Attach(series, index));
    }
    Ok(Discovery::WrongFolder)
}
