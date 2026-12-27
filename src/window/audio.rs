//! With which audio track the open video starts, and what a click on another one
//! is remembered for. Hides the lookup and the order of the writes.
use super::{
    notice::Notices,
    session::{MediaId, Session},
};
use crate::{
    audio_choice::{self, AudioChoice},
    player::{AudioTrack, Player},
    subtitles::SubtitleScope,
};
use adw::prelude::*;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

/// A click that is not on disk, with a number to tell it from later ones.
type Unsaved = (u64, Option<AudioChoice>);

thread_local! {
    // Like subtitle choices, written off GTK and in click order across windows.
    // Closing the sender wakes the next one, even if the write failed.
    static LAST_WRITE: RefCell<Option<async_channel::Receiver<()>>> = const { RefCell::new(None) };
    // By the name under which it is saved. The next video must neither wait for
    // the disk nor start with an older choice. After a failed save this lasts
    // until the end of the session.
    static UNSAVED: RefCell<HashMap<String, Unsaved>> = RefCell::default();
    static CLICKS: Cell<u64> = const { Cell::new(0) };
}

pub(super) fn pending_write() -> Option<async_channel::Receiver<()>> {
    LAST_WRITE.with_borrow(|last| last.clone().filter(|done| !done.is_closed()))
}

fn save_name(scope: &SubtitleScope) -> Option<&str> {
    scope.keys().next()
}

pub(super) struct Audio {
    app: adw::Application,
    player: Player,
    session: Rc<Session>,
    notices: Rc<Notices>,
    tracks: RefCell<Vec<AudioTrack>>,
    /// Anything that makes an earlier lookup or its result obsolete counts.
    lookup: Cell<u64>,
}

impl Audio {
    pub(super) fn new(
        app: &adw::Application,
        player: &Player,
        session: &Rc<Session>,
        notices: &Rc<Notices>,
    ) -> Rc<Self> {
        Rc::new(Self {
            app: app.clone(),
            player: player.clone(),
            session: session.clone(),
            notices: notices.clone(),
            tracks: RefCell::default(),
            lookup: Cell::default(),
        })
    }

    /// Looks for the saved choice while the player opens the session's new
    /// video. Playback does not wait for it.
    pub(super) fn open_video(self: &Rc<Self>, video: MediaId, scope: Option<SubtitleScope>) {
        self.tracks.take();
        let lookup = self.supersede();
        let Some(scope) = scope else {
            return;
        };
        let unsaved = UNSAVED.with_borrow(|unsaved| {
            let (_, choice) = unsaved.get(save_name(&scope)?)?;
            Some(choice.clone())
        });
        if let Some(choice) = unsaved {
            if let Some(choice) = choice {
                self.prefer(choice, lookup);
            }
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let found = gio::spawn_blocking(move || audio_choice::load(&scope)).await;
            let Some(audio) = weak.upgrade() else {
                return;
            };
            let Ok((choice, error)) = found else {
                return;
            };
            if !audio.session.is_open(video) {
                return;
            }
            if let Some(choice) = choice
                && audio.lookup.get() == lookup
            {
                audio.prefer(choice, lookup);
            }
            if let Some(error) = error {
                audio.notices.unreadable_settings(
                    audio_choice::FILE_NAME,
                    "Could not read all audio settings",
                    error,
                    audio_choice::repair_choices,
                );
            }
        });
    }

    fn supersede(&self) -> u64 {
        self.lookup.set(self.lookup.get().wrapping_add(1));
        self.lookup.get()
    }

    fn prefer(self: &Rc<Self>, choice: AudioChoice, lookup: u64) {
        let weak = Rc::downgrade(self);
        self.player.prefer_audio(move |tracks, default| {
            weak.upgrade()
                .filter(|audio| audio.lookup.get() == lookup)?;
            Some(choice.find(tracks, default)?.id.clone())
        });
    }

    /// The video now belongs to a series, or no longer does. What is playing
    /// stays, also if the lookup has yet to finish.
    pub(super) fn series_changed(&self) {
        self.supersede();
    }

    pub(super) fn set_tracks(&self, tracks: &[AudioTrack]) {
        self.tracks.replace(tracks.to_vec());
    }

    /// A click in the menu. Nothing else is ever remembered, neither a default
    /// nor what the player restores.
    pub(super) fn select(self: &Rc<Self>, id: &str, scope: Option<SubtitleScope>) -> bool {
        if !self.player.select_audio_id(id) {
            return false;
        }
        self.supersede();
        if let Some(scope) = scope {
            self.remember(id, scope);
        }
        true
    }

    /// A track without a known language cannot be found in other episodes, but
    /// it ends the choice of another one. Otherwise a series whose usual track
    /// has no language could never return to it.
    fn remember(self: &Rc<Self>, id: &str, scope: SubtitleScope) {
        let Some(name) = save_name(&scope).map(str::to_owned) else {
            return;
        };
        let single = scope.is_single_video();
        let choice = {
            let tracks = self.tracks.borrow();
            if !tracks.iter().any(|track| track.id == id) {
                return;
            }
            if single {
                AudioChoice::in_file(id, &tracks)
            } else {
                AudioChoice::in_series(id, &tracks)
            }
        };
        let click = CLICKS.get().wrapping_add(1);
        CLICKS.set(click);
        UNSAVED.with_borrow_mut(|unsaved| {
            unsaved.insert(name.clone(), (click, choice.clone()));
        });
        let (complete, done) = async_channel::bounded::<()>(1);
        let previous = LAST_WRITE.replace(Some(done));
        let weak = Rc::downgrade(self);
        let hold = self.app.hold();
        glib::spawn_future_local(async move {
            let _hold = hold;
            if let Some(previous) = previous {
                let _ = previous.recv().await;
            }
            let result = gio::spawn_blocking(move || audio_choice::save(&scope, choice))
                .await
                .unwrap_or_else(|_| Err(std::io::Error::other("Audio save failed")));
            drop(complete);
            if result.is_ok() {
                UNSAVED.with_borrow_mut(|unsaved| {
                    if unsaved.get(&name).is_some_and(|(last, _)| *last == click) {
                        unsaved.remove(&name);
                    }
                });
            } else if let Some(audio) = weak.upgrade() {
                audio.notices.toast(if single {
                    "Could not save the audio choice for this video"
                } else {
                    "Could not save the audio choice for this series"
                });
            }
        });
    }
}
