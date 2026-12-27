//! The way back after a jump: a mark on the seek bar at the place the user left.
//! `rules` decide when there is one, `mark` draws it and `choice` remembers for
//! which series it is turned on.
mod choice;
mod mark;
mod rules;

pub(super) use choice::{WayBackChoice, pending_write};

use super::timeline::timestamp;
use adw::prelude::*;
use mark::Mark;
use rules::Rules;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

const LABEL: Duration = Duration::from_secs(4);
/// The pointer often crosses the mark on its way to the bar.
const REST: Duration = Duration::from_millis(150);
/// From the drop to a button at the other end of its label.
const LEAVE: Duration = Duration::from_millis(200);

pub(super) struct WayBack {
    rules: RefCell<Rules>,
    mark: Mark,
    /// Available while there is a spot.
    action: gio::SimpleAction,
    /// The times under the bar. The open label can lie over one of them.
    times: [gtk::Widget; 2],
    duration: Cell<u64>,
    placed: Cell<Option<(u64, u64)>>,
    pointed: Cell<bool>,
    /// A small window has no room below the bar.
    compact: Cell<bool>,
    label_timer: RefCell<Option<glib::SourceId>>,
    pointer_timer: RefCell<Option<glib::SourceId>>,
}

impl WayBack {
    pub(super) fn new(
        scale: &gtk::Scale,
        times: [gtk::Widget; 2],
        action: &gio::SimpleAction,
    ) -> Rc<Self> {
        Rc::new_cyclic(|weak: &std::rc::Weak<Self>| {
            let removed = weak.clone();
            let mark = Mark::new(scale, move || {
                if let Some(way) = removed.upgrade() {
                    way.update(Rules::dismiss);
                }
            });
            let motion = gtk::EventControllerMotion::new();
            let entered = weak.clone();
            motion.connect_enter(move |_, _, _| Self::point(&entered, true, REST));
            let left = weak.clone();
            motion.connect_leave(move |_| Self::point(&left, false, LEAVE));
            mark.add_controller(motion);
            let focus = gtk::EventControllerFocus::new();
            let entered = weak.clone();
            focus.connect_enter(move |_| Self::point(&entered, true, Duration::ZERO));
            let left = weak.clone();
            focus.connect_leave(move |_| Self::point(&left, false, Duration::ZERO));
            mark.add_controller(focus);
            Self {
                rules: RefCell::default(),
                mark,
                action: action.clone(),
                times,
                duration: Cell::default(),
                placed: Cell::default(),
                pointed: Cell::default(),
                compact: Cell::default(),
                label_timer: RefCell::default(),
                pointer_timer: RefCell::default(),
            }
        })
    }

    pub(super) fn attach(&self, overlay: &gtk::Overlay) {
        self.mark.attach(overlay);
    }

    /// Fades with the controls.
    pub(super) fn widget(&self) -> &gtk::Widget {
        self.mark.upcast_ref()
    }

    pub(super) fn open_video(self: &Rc<Self>) {
        self.update(Rules::open);
    }

    pub(super) fn enable(self: &Rc<Self>, enabled: bool) {
        self.update(|rules| rules.enable(enabled));
    }

    pub(super) fn set_compact(self: &Rc<Self>, compact: bool) {
        self.compact.set(compact);
        self.update(|_| {});
    }

    /// The label had its moment. The mark comes back with the controls.
    pub(super) fn controls_hidden(self: &Rc<Self>) {
        stop(&self.pointer_timer);
        self.pointed.set(false);
        self.update(Rules::end_label);
    }

    pub(super) fn press(self: &Rc<Self>, origin: u64) {
        self.update(|rules| rules.press(origin));
    }

    pub(super) fn drag(self: &Rc<Self>, to: u64, duration: u64) {
        self.duration.set(duration);
        self.update(|rules| rules.drag(to, duration));
    }

    pub(super) fn release(self: &Rc<Self>) {
        self.update(Rules::release);
    }

    pub(super) fn jump(self: &Rc<Self>, from: u64, to: u64, duration: u64) {
        self.duration.set(duration);
        self.update(|rules| rules.jump(from, to, duration));
    }

    pub(super) fn played(self: &Rc<Self>, position: u64) {
        self.update(|rules| rules.played(position));
    }

    pub(super) fn spot(&self) -> Option<u64> {
        self.rules.borrow().spot()
    }

    /// Only an accepted seek ends the way back.
    pub(super) fn returned(self: &Rc<Self>) {
        self.update(Rules::clear);
    }

    fn point(weak: &std::rc::Weak<Self>, pointed: bool, wait: Duration) {
        let Some(way) = weak.upgrade() else { return };
        stop(&way.pointer_timer);
        let weak = weak.clone();
        let timer = glib::timeout_add_local_once(wait, move || {
            if let Some(way) = weak.upgrade() {
                way.pointer_timer.take();
                way.pointed.set(pointed);
                way.update(|_| {});
            }
        });
        way.pointer_timer.replace(Some(timer));
    }

    fn update(self: &Rc<Self>, change: impl FnOnce(&mut Rules)) {
        let (spot, label) = {
            let mut rules = self.rules.borrow_mut();
            change(&mut rules);
            (rules.spot(), rules.label())
        };
        self.time_label(label);
        if spot.is_none() {
            self.pointed.set(false);
        }
        self.action.set_enabled(spot.is_some());
        let duration = self.duration.get();
        if let Some(spot) = spot
            && self.placed.replace(Some((spot, duration))) != Some((spot, duration))
        {
            let place = spot as f64 / duration.max(1) as f64;
            self.mark.place(place, &timestamp(spot));
        }
        let present = spot.is_some() && !self.compact.get();
        let open = present && (label || self.pointed.get());
        self.mark.show(present, open);
        for time in &self.times {
            if open && self.mark.covers(time) {
                time.add_css_class("covered");
            } else {
                time.remove_css_class("covered");
            }
        }
    }

    fn time_label(self: &Rc<Self>, label: bool) {
        if !label {
            stop(&self.label_timer);
        } else if self.label_timer.borrow().is_none() {
            let weak = Rc::downgrade(self);
            let timer = glib::timeout_add_local_once(LABEL, move || {
                if let Some(way) = weak.upgrade() {
                    way.label_timer.take();
                    way.update(Rules::end_label);
                }
            });
            self.label_timer.replace(Some(timer));
        }
    }
}

fn stop(timer: &RefCell<Option<glib::SourceId>>) {
    if let Some(timer) = timer.take() {
        timer.remove();
    }
}

impl Drop for WayBack {
    fn drop(&mut self) {
        stop(&self.label_timer);
        stop(&self.pointer_timer);
    }
}
