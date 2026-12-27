//! Observe the windows in the registry. GTK can change focus before a
//! controller exists and can remove a root while the controller is still
//! alive. Neither notification tells us which players are available.

use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

use adw::prelude::*;

use super::{Inner, WINDOWS, Window, unregister};
use crate::player::{Player, PlayerEvent};

pub(crate) struct WeakWindow(Weak<Inner>);

impl WeakWindow {
    pub(crate) fn upgrade(&self) -> Option<Window> {
        let inner = self.0.upgrade()?;
        // A dialog or a caller of close_all can still hold a detached window.
        let attached = inner.removed_handler.borrow().is_some();
        attached.then_some(Window(inner))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum WindowEvent<'a> {
    WindowsChanged,
    Fullscreen,
    Playback(&'a Player, &'a PlayerEvent),
}

pub(crate) struct WindowWatch {
    app: adw::Application,
    notify: Rc<dyn Fn(WindowEvent<'_>)>,
    focus: Option<glib::SignalHandlerId>,
}

// Take a cheap snapshot for delivery. A callback may close a window or
// subscribe again, including during synchronous playback commands.
thread_local! {
    static WATCHES: RefCell<Rc<Vec<Weak<WindowWatch>>>> = RefCell::default();
}

impl WindowWatch {
    pub(crate) fn new(
        app: &adw::Application,
        notify: impl Fn(WindowEvent<'_>) + 'static,
    ) -> Rc<Self> {
        let notify = Rc::new(notify);
        let changes = Rc::downgrade(&notify);
        let focus = app.connect_active_window_notify(move |_| {
            if let Some(send) = changes.upgrade() {
                send(WindowEvent::WindowsChanged);
            }
        });
        let watch = Rc::new(Self {
            app: app.clone(),
            notify,
            focus: Some(focus),
        });
        WATCHES.with_borrow_mut(|watches| Rc::make_mut(watches).push(Rc::downgrade(&watch)));
        watch
    }
}

impl Drop for WindowWatch {
    fn drop(&mut self) {
        if let Some(focus) = self.focus.take() {
            self.app.disconnect(focus);
        }
        WATCHES.with_borrow_mut(|watches| {
            Rc::make_mut(watches).retain(|watch| watch.strong_count() != 0);
        });
    }
}

impl Window {
    pub(crate) fn downgrade(&self) -> WeakWindow {
        WeakWindow(Rc::downgrade(&self.0))
    }

    pub(super) fn register(&self) {
        WINDOWS.with_borrow_mut(|windows| windows.push(self.0.clone()));
        let weak = self.downgrade();
        self.0.ui.root.connect_fullscreened_notify(move |_| {
            if let Some(window) = weak.upgrade() {
                window.publish(WindowEvent::Fullscreen);
            }
        });
        let weak = self.downgrade();
        self.0.player.connect_event(move |event| {
            if let Some(window) = weak.upgrade() {
                window.publish(WindowEvent::Playback(&window.0.player, event));
            }
        });
        self.publish(WindowEvent::WindowsChanged);
    }

    pub(super) fn detach(&self) {
        if WINDOWS
            .with(|windows| unregister(windows, &Rc::downgrade(&self.0)))
            .is_some()
        {
            self.publish(WindowEvent::WindowsChanged);
        }
    }

    fn publish(&self, event: WindowEvent<'_>) {
        let watches = WATCHES.with_borrow(Clone::clone);
        for watch in watches.iter().filter_map(Weak::upgrade) {
            if watch.app == self.0.app {
                (watch.notify)(event);
            }
        }
    }
}
