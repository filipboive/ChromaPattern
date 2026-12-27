//! Whether the open video has a way back after jumps, and what a click on the
//! menu item is remembered for. Off, unless this series or film turned it on.
use super::WayBack;
use crate::{
    subtitles::SubtitleScope,
    way_back_choice,
    window::{
        notice::Notices,
        session::{MediaId, Session},
    },
};
use adw::prelude::*;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

thread_local! {
    // Written off GTK and in click order across windows, like audio choices.
    static LAST_WRITE: RefCell<Option<async_channel::Receiver<()>>> = const { RefCell::new(None) };
    // The clicks of this session, by the name under which they are saved. The
    // next episode neither waits for the disk nor depends on a failed save.
    static CLICKED: RefCell<HashMap<String, bool>> = RefCell::default();
}

pub(in crate::window) fn pending_write() -> Option<async_channel::Receiver<()>> {
    LAST_WRITE.with_borrow(|last| last.clone().filter(|done| !done.is_closed()))
}

fn save_name(scope: &SubtitleScope) -> Option<&str> {
    scope.keys().next()
}

pub(in crate::window) struct WayBackChoice {
    app: adw::Application,
    session: Rc<Session>,
    notices: Rc<Notices>,
    way_back: Rc<WayBack>,
    /// The menu item.
    action: gio::SimpleAction,
    /// Anything that makes an earlier lookup obsolete counts.
    lookup: Cell<u64>,
}

impl WayBackChoice {
    pub(in crate::window) fn new(
        app: &adw::Application,
        session: &Rc<Session>,
        notices: &Rc<Notices>,
        way_back: &Rc<WayBack>,
        action: &gio::SimpleAction,
    ) -> Rc<Self> {
        Rc::new(Self {
            app: app.clone(),
            session: session.clone(),
            notices: notices.clone(),
            way_back: way_back.clone(),
            action: action.clone(),
            lookup: Cell::default(),
        })
    }

    fn apply(&self, enabled: bool) {
        self.action.set_state(&enabled.to_variant());
        self.way_back.enable(enabled);
    }

    fn supersede(&self) -> u64 {
        self.lookup.set(self.lookup.get().wrapping_add(1));
        self.lookup.get()
    }

    pub(in crate::window) fn open_video(
        self: &Rc<Self>,
        video: MediaId,
        scope: Option<SubtitleScope>,
    ) {
        self.way_back.open_video();
        self.apply(false);
        self.look_up(video, scope);
    }

    /// The video now belongs to a series, or no longer does. A spot stays if
    /// the choice there is the same.
    pub(in crate::window) fn series_changed(self: &Rc<Self>, scope: Option<SubtitleScope>) {
        if let Some(video) = self.session.video() {
            self.look_up(video.id, scope);
        }
    }

    fn look_up(self: &Rc<Self>, video: MediaId, scope: Option<SubtitleScope>) {
        let lookup = self.supersede();
        self.action.set_enabled(scope.is_some());
        let Some(scope) = scope else {
            self.apply(false);
            return;
        };
        let clicked = CLICKED.with_borrow(|all| all.get(save_name(&scope)?).copied());
        if let Some(enabled) = clicked {
            self.apply(enabled);
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let found = gio::spawn_blocking(move || way_back_choice::load(&scope)).await;
            let (Some(choice), Ok((enabled, error))) = (weak.upgrade(), found) else {
                return;
            };
            if !choice.session.is_open(video) {
                return;
            }
            if choice.lookup.get() == lookup {
                choice.apply(enabled);
            }
            if let Some(error) = error {
                choice.notices.unreadable_settings(
                    way_back_choice::FILE_NAME,
                    "Could not read all settings for jumps",
                    error,
                    way_back_choice::repair_choices,
                );
            }
        });
    }

    /// A click in the menu.
    pub(in crate::window) fn change(self: &Rc<Self>, enabled: bool, scope: Option<SubtitleScope>) {
        let Some(scope) = scope else { return };
        let Some(name) = save_name(&scope).map(str::to_owned) else {
            return;
        };
        self.supersede();
        self.apply(enabled);
        CLICKED.with_borrow_mut(|all| all.insert(name, enabled));
        let (complete, done) = async_channel::bounded::<()>(1);
        let previous = LAST_WRITE.replace(Some(done));
        let weak = Rc::downgrade(self);
        let hold = self.app.hold();
        glib::spawn_future_local(async move {
            let _hold = hold;
            if let Some(previous) = previous {
                let _ = previous.recv().await;
            }
            let single = scope.is_single_video();
            let saved = gio::spawn_blocking(move || way_back_choice::save(&scope, enabled)).await;
            drop(complete);
            if !matches!(saved, Ok(Ok(())))
                && let Some(choice) = weak.upgrade()
            {
                choice.notices.toast(if single {
                    "Could not save this setting for the video"
                } else {
                    "Could not save this setting for the series"
                });
            }
        });
    }
}
