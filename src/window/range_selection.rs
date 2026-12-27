//! Holding Shift over the episode list marks everything up to one episode.
//! The rows are virtualized, so the pointer and the key only decide a preview.
//! Each bound row derives its appearance from that single value.
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

use gtk::{gdk, glib, prelude::*};

use super::episode_panel::EpisodePanelRows;

/// Rows have a small gap between them. It belongs to the nearest one, so the
/// highlight doesn't flicker as the pointer moves along the list.
const ROW_GAP: f32 = 4.0;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Preview {
    /// Names can't be opened while Shift is held over the list.
    pub(super) selecting: bool,
    pub(super) target: Option<usize>,
    /// The range was just marked. Offering the opposite change right away
    /// would make the new checkmarks seem to vanish.
    pub(super) applied: bool,
}

impl Preview {
    pub(super) fn contains(self, index: usize) -> bool {
        self.target.is_some_and(|last| index <= last)
    }
}

pub(super) struct RangeSelection {
    scroller: glib::WeakRef<gtk::ScrolledWindow>,
    list: glib::WeakRef<gtk::ListView>,
    rows: RefCell<Weak<EpisodePanelRows>>,
    preview: Cell<Preview>,
    /// One bit for each Shift key, and one if only a pointer event reported it.
    shift: Cell<u8>,
    space_held: Cell<bool>,
    /// Position in the scroller, which stays valid as the rows move below it.
    pointer: Cell<Option<(f64, f64)>>,
    pressed: Cell<Option<usize>>,
    update_queued: Cell<bool>,
}

impl RangeSelection {
    pub(super) fn new(
        panel: &gtk::Box,
        scroller: &gtk::ScrolledWindow,
        list: &gtk::ListView,
    ) -> Rc<Self> {
        let range = Rc::new(Self {
            scroller: scroller.downgrade(),
            list: list.downgrade(),
            rows: RefCell::default(),
            preview: Cell::default(),
            shift: Cell::new(0),
            space_held: Cell::new(false),
            pointer: Cell::new(None),
            pressed: Cell::new(None),
            update_queued: Cell::new(false),
        });
        let weak = Rc::downgrade(&range);
        panel.connect_visible_notify(move |panel| {
            if !panel.get_visible()
                && let Some(range) = weak.upgrade()
            {
                range.reset();
            }
        });
        list.add_controller(range.pointer_controller());
        list.add_controller(range.click_controller());
        scroller.add_controller(range.scroll_controller());
        let weak = Rc::downgrade(&range);
        scroller.vadjustment().connect_value_changed(move |_| {
            if let Some(range) = weak.upgrade() {
                range.queue_update();
            }
        });
        range
    }

    pub(super) fn set_rows(&self, rows: &Rc<EpisodePanelRows>) {
        self.rows.replace(Rc::downgrade(rows));
        rows.show_preview(self.preview.get());
        self.update();
    }

    /// Key events arrive even if the pointer doesn't move. Shift+Space on a
    /// focused checkbox is handled here because a held key must not repeat it.
    pub(super) fn key_pressed(
        self: &Rc<Self>,
        key: gdk::Key,
        modifiers: gdk::ModifierType,
        focus: Option<gtk::Widget>,
    ) -> glib::Propagation {
        if let Some(bit) = shift_bit(key) {
            self.set_shift(self.shift.get() | bit);
        } else if key == gdk::Key::space
            && modifiers & gtk::accelerator_get_default_mod_mask() == gdk::ModifierType::SHIFT_MASK
            && let Some(index) = focus.and_then(|focus| self.checkbox_index(&focus))
        {
            if !self.space_held.replace(true) {
                self.apply(index);
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    }

    pub(super) fn key_released(&self, key: gdk::Key) {
        if let Some(bit) = shift_bit(key) {
            self.set_shift(self.shift.get() & !(bit | SHIFT_FROM_POINTER));
        } else if key == gdk::Key::space {
            self.space_held.set(false);
        }
    }

    fn reset(&self) {
        self.shift.set(0);
        self.space_held.set(false);
        self.pointer.set(None);
        self.pressed.set(None);
        self.update();
    }

    fn set_shift(&self, shift: u8) {
        self.shift.set(shift);
        self.update();
    }

    /// Shift could have changed while another window had the keyboard, so
    /// pointer events correct the state. Returns whether Shift is held.
    fn sync_shift(&self, controller: &impl IsA<gtk::EventController>) -> bool {
        if controller.current_event().is_some() {
            let held = controller
                .current_event_state()
                .contains(gdk::ModifierType::SHIFT_MASK);
            if held != (self.shift.get() != 0) {
                self.set_shift(if held { SHIFT_FROM_POINTER } else { 0 });
            }
        }
        self.shift.get() != 0
    }

    fn pointer_controller(self: &Rc<Self>) -> gtk::EventControllerMotion {
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_enter(move |motion, x, y| {
            if let Some(range) = weak.upgrade() {
                range.pointer_moved(motion, x, y);
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |motion, x, y| {
            if let Some(range) = weak.upgrade() {
                range.pointer_moved(motion, x, y);
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(range) = weak.upgrade() {
                range.pointer.set(None);
                range.update();
            }
        });
        motion
    }

    fn pointer_moved(&self, motion: &gtk::EventControllerMotion, x: f64, y: f64) {
        self.pointer.set(self.scroller_point(x, y));
        self.sync_shift(motion);
        self.update();
    }

    /// With Shift down at the press, the whole click belongs to the range. The
    /// names and checkboxes never see it, whatever happens to Shift afterwards.
    fn click_controller(self: &Rc<Self>) -> gtk::GestureClick {
        let click = gtk::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        click.connect_pressed(move |click, presses, x, y| {
            let Some(range) = weak.upgrade() else { return };
            range.pressed.set(None);
            if !range.sync_shift(click) {
                click.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            click.set_state(gtk::EventSequenceState::Claimed);
            // The rest of a double-click must not reverse the change.
            if presses == 1 {
                range.pressed.set(range.checkbox_at(x, y));
            }
        });
        let weak = Rc::downgrade(self);
        click.connect_released(move |_, _, x, y| {
            if let Some(range) = weak.upgrade()
                && let Some(index) = range.pressed.take()
                && range.checkbox_at(x, y) == Some(index)
            {
                range.apply(index);
            }
        });
        click
    }

    /// GTK turns Shift and the wheel into horizontal scrolling. The list only
    /// scrolls vertically, and a long range needs to stay reachable.
    fn scroll_controller(self: &Rc<Self>) -> gtk::EventControllerScroll {
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        scroll.connect_scroll(move |scroll, _, dy| {
            let Some(range) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let Some(scroller) = range
                .scroller
                .upgrade()
                .filter(|_| range.sync_shift(scroll))
            else {
                return glib::Propagation::Proceed;
            };
            // The same distances as GtkScrolledWindow.
            let adjustment = scroller.vadjustment();
            let step = match scroll.unit() {
                gdk::ScrollUnit::Wheel => adjustment.page_size().powf(2.0 / 3.0),
                _ => 2.5,
            };
            adjustment.set_value(adjustment.value() + dy * step);
            glib::Propagation::Stop
        });
        scroll
    }

    /// Scrolling moves the rows in the next layout. Look for the row below a
    /// still pointer once that has happened.
    fn queue_update(self: &Rc<Self>) {
        if self.pointer.get().is_none() || self.update_queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(range) = weak.upgrade() {
                range.update_queued.set(false);
                range.update();
            }
        });
    }

    pub(super) fn update(&self) {
        let pointer = self.pointer.get().filter(|_| self.shift.get() != 0);
        let target = pointer.and_then(|(_, y)| self.row_at(y as f32));
        let previous = self.preview.get();
        let preview = Preview {
            selecting: pointer.is_some(),
            target,
            applied: previous.applied && target.is_some() && target == previous.target,
        };
        if preview != previous {
            self.show(preview);
        }
    }

    fn show(&self, preview: Preview) {
        self.preview.set(preview);
        if let Some(list) = self.list.upgrade() {
            if preview.selecting {
                list.add_css_class("selecting-range");
            } else {
                list.remove_css_class("selecting-range");
            }
        }
        if let Some(rows) = self.rows() {
            rows.show_preview(preview);
        }
    }

    fn apply(self: &Rc<Self>, index: usize) {
        let Some(rows) = self.rows() else { return };
        // The marks can change before the disk has answered.
        self.set_applied(index, true);
        let weak = Rc::downgrade(self);
        let done = move |marked: bool| {
            if let Some(range) = weak.upgrade().filter(|_| !marked) {
                range.set_applied(index, false);
            }
        };
        rows.mark_range(index, Box::new(done));
    }

    /// Unless the pointer has moved on to another range.
    fn set_applied(&self, index: usize, applied: bool) {
        let preview = self.preview.get();
        if preview.target == Some(index) {
            self.show(Preview { applied, ..preview });
        }
    }

    fn rows(&self) -> Option<Rc<EpisodePanelRows>> {
        self.rows.borrow().upgrade()
    }

    fn scroller_point(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let point = gtk::graphene::Point::new(x as f32, y as f32);
        let point = self
            .list
            .upgrade()?
            .compute_point(&self.scroller.upgrade()?, &point)?;
        Some((f64::from(point.x()), f64::from(point.y())))
    }

    fn row_at(&self, y: f32) -> Option<usize> {
        let scroller = self.scroller.upgrade()?;
        let rows = self.rows()?;
        let bound = rows.bound.borrow();
        bound
            .iter()
            .filter(|(_, row)| row.container.is_mapped())
            .filter_map(|(&index, row)| {
                let bounds = row.container.compute_bounds(&scroller)?;
                let outside = (bounds.y() - y).max(y - bounds.y() - bounds.height());
                (outside <= ROW_GAP).then_some((index, outside))
            })
            .min_by(|(_, a), (_, b)| a.total_cmp(b))
            .map(|(index, _)| index)
    }

    fn checkbox_at(&self, x: f64, y: f64) -> Option<usize> {
        let picked = self.list.upgrade()?.pick(x, y, gtk::PickFlags::DEFAULT)?;
        self.checkbox_index(&picked)
    }

    fn checkbox_index(&self, widget: &gtk::Widget) -> Option<usize> {
        let rows = self.rows()?;
        let bound = rows.bound.borrow();
        bound
            .iter()
            .find(|(_, row)| {
                widget == row.watched.upcast_ref::<gtk::Widget>()
                    || widget.is_ancestor(&row.watched)
            })
            .map(|(&index, _)| index)
    }
}

const SHIFT_FROM_POINTER: u8 = 4;

fn shift_bit(key: gdk::Key) -> Option<u8> {
    match key {
        gdk::Key::Shift_L => Some(1),
        gdk::Key::Shift_R => Some(2),
        _ => None,
    }
}
