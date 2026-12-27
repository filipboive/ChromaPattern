//! What should be on the picture, and when to reconsider it. Time comes from
//! the caller. A wake-up only samples the current deadlines, so extending one
//! never requires withdrawing a callback that's already on its way.

use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use super::OverlayState;

const HIDE_DELAY: Duration = Duration::from_secs(2);
const TITLE_DELAY: Duration = Duration::from_secs(1);
const STEP_DELAY: Duration = Duration::from_millis(340);
// The pointer can leave both native surfaces while crossing between them.
const HOVER_GRACE: Duration = Duration::from_millis(250);

/// Only crossing between a normal and a compact row moves widgets.
/// Shorter rows can also lose spacing or the floating chapter actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Layout {
    #[default]
    Unallocated,
    Normal,
    Compact,
    Short,
    Tiny,
}

impl Layout {
    pub fn for_size(width: i32, height: i32) -> Self {
        // GTK logical pixels. Keep the actions available in the compact
        // menu when there is no room for buttons above the seek bar.
        if height < 180 {
            Self::Tiny
        } else if height <= 230 {
            Self::Short
        } else if width < 560 || height < 280 {
            Self::Compact
        } else {
            Self::Normal
        }
    }

    pub fn compact(self) -> bool {
        matches!(self, Self::Compact | Self::Short | Self::Tiny)
    }

    pub fn spacing(self) -> i32 {
        if matches!(self, Self::Short | Self::Tiny) {
            4
        } else {
            8
        }
    }
}

/// Only a transient popup can be waiting for the pointer to cross the
/// gap. A drag holds either slider, and cannot outlive a layout change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Slider {
    #[default]
    Idle,
    Dragging,
    Popup,
    Crossing(Instant),
    Pinned,
}

impl Slider {
    fn close_at(self) -> Option<Instant> {
        match self {
            Self::Crossing(at) => Some(at),
            _ => None,
        }
    }
}

/// Facts that can change without an input here. Sample them at expiry.
#[derive(Default)]
pub(super) struct Activity {
    pub using_controls: bool,
    pub using_volume: bool,
    pub paused: bool,
    pub question_open: bool,
}

/// GTK can synchronously report another input while carrying out any one
/// of these changes. Commit and deliver just one, then look again.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Change {
    Layout { layout: Layout, reparent: bool },
    Popup(bool),
    Overlay(OverlayState),
    Chapters(bool),
    Title(Option<Rc<str>>),
    Step(Option<bool>),
}

#[derive(Default)]
struct Presented {
    layout: Layout,
    popup: bool,
    overlay: OverlayState,
    chapters: bool,
    title: Option<Rc<str>>,
    step: Option<bool>,
}

#[derive(Default)]
pub(super) struct Interaction {
    pub(super) overlay: OverlayState,
    layout: Layout,
    row_hidden: bool,
    pointer: Option<(f64, f64)>,
    pub(super) hide_at: Option<Instant>,
    slider: Slider,
    title: Option<Rc<str>>,
    show_title_at: Option<Instant>,
    step_keys: [Option<u32>; 2],
    step: Option<(bool, Instant)>,
    presented: Presented,
}

impl Interaction {
    pub fn compact(&self) -> bool {
        self.layout.compact()
    }

    fn popup(&self) -> bool {
        self.compact() && self.slider != Slider::Idle
    }

    pub fn row_visible(&mut self, visible: bool) {
        self.row_hidden = !visible;
    }

    fn chapters(&self) -> bool {
        !self.row_hidden
            && !matches!(self.layout, Layout::Unallocated | Layout::Tiny)
            && self.overlay != OverlayState::InspectingFrame
    }

    pub fn pointer(&self) -> Option<(f64, f64)> {
        self.pointer
    }

    pub fn enter(&mut self, point: (f64, f64), now: Instant) {
        self.pointer = Some(point);
        self.reveal(now);
    }

    pub fn motion(&mut self, point: (f64, f64), now: Instant) {
        // GTK repeats the same motion after layout changes. A control might
        // have moved away from the pointer, but the viewer hasn't moved it.
        if self.pointer == Some(point) {
            self.recheck(now);
        } else {
            self.enter(point, now);
        }
    }

    pub fn leave(&mut self, now: Instant) {
        self.pointer = None;
        self.restart_hiding(now);
    }

    pub fn deactivate(&mut self) {
        self.pointer = None;
        self.step_keys = [None; 2];
        // A grab can end in another window without a release here.
        if !self.compact() {
            self.slider = Slider::Idle;
        }
    }

    pub fn reveal(&mut self, now: Instant) {
        self.overlay = OverlayState::Visible;
        self.restart_hiding(now);
    }

    pub fn restart_hiding(&mut self, now: Instant) {
        if self.overlay == OverlayState::Visible {
            self.hide_at = Some(now + HIDE_DELAY);
        }
    }

    /// An expired wait may have left the controls up. Never extend a live
    /// wait or bring back a faded overlay just because something moved.
    pub fn recheck(&mut self, now: Instant) {
        if self.hide_at.is_none() {
            self.restart_hiding(now);
        }
    }

    pub fn cancel_hiding(&mut self) {
        self.hide_at = None;
    }

    pub fn hide(&mut self, question_open: bool) {
        if !question_open {
            self.clear_picture(OverlayState::Hidden);
        }
    }

    fn clear_picture(&mut self, state: OverlayState) {
        self.cancel_hiding();
        if self.popup() {
            self.slider = Slider::Idle;
        }
        self.overlay = state;
    }

    /// Queue each tap, but let a held key advance only as quickly as the
    /// player. Capture alone must not reveal controls or announce a step.
    pub fn suppress_repeat(&mut self, forward: bool, code: u32, pending: bool) -> bool {
        self.step_keys[usize::from(forward)].replace(code) == Some(code) && pending
    }

    pub fn key_released(&mut self, code: u32) {
        self.step_keys = self.step_keys.map(|key| key.filter(|&held| held != code));
    }

    pub fn stepped(&mut self, forward: bool, question_open: bool, now: Instant) {
        if !question_open {
            self.clear_picture(OverlayState::InspectingFrame);
        }
        self.step = Some((forward, now + STEP_DELAY));
    }

    pub fn clear_step(&mut self) {
        self.step = None;
    }

    pub fn end_inspection(&mut self, question_open: bool) {
        if self.overlay == OverlayState::InspectingFrame {
            self.hide(question_open);
        }
    }

    pub fn playing(&mut self, stepping: bool, question_open: bool, now: Instant) {
        // Playback can resume from outside this window. Leave the picture
        // clear when inspection ends, even if no motion follows.
        if !stepping {
            self.end_inspection(question_open);
        }
        self.recheck(now);
    }

    pub fn paused(&mut self, active: bool, now: Instant) {
        if active && self.compact() && self.overlay != OverlayState::InspectingFrame {
            self.reveal(now);
        }
    }

    pub fn resize(&mut self, layout: Layout, active_and_paused: bool, now: Instant) {
        let moving = self.compact() != layout.compact();
        if moving {
            self.dismiss_volume(now);
            self.slider = Slider::Idle;
        }
        self.layout = layout;
        if moving {
            self.paused(active_and_paused, now);
        }
        // A resize can leave compact pause or move a control away from a
        // stationary pointer after the previous timeout expired.
        self.recheck(now);
    }

    pub fn open_volume(&mut self, from_menu: bool, now: Instant) {
        if !self.compact() {
            return;
        }
        if from_menu {
            self.slider = Slider::Pinned;
        } else if matches!(self.slider, Slider::Idle | Slider::Crossing(_)) {
            self.slider = Slider::Popup;
        }
        self.reveal(now);
    }

    pub fn enter_volume(&mut self) {
        if matches!(self.slider, Slider::Crossing(_)) {
            self.slider = Slider::Popup;
        }
    }

    pub fn leave_volume(&mut self, now: Instant) {
        if matches!(self.slider, Slider::Popup | Slider::Crossing(_)) {
            self.slider = Slider::Crossing(now + HOVER_GRACE);
        }
    }

    pub fn adjust_volume(&mut self, held: bool, now: Instant) {
        if self.compact() && self.slider == Slider::Idle {
            return;
        }
        if self.slider != Slider::Pinned {
            self.slider = if held {
                Slider::Dragging
            } else if self.compact() {
                Slider::Crossing(now + HOVER_GRACE)
            } else {
                Slider::Idle
            };
        }
        self.reveal(now);
    }

    pub fn slider_unmapped(&mut self, now: Instant) {
        if self.slider == Slider::Dragging {
            self.dismiss_volume(now);
            self.slider = Slider::Idle;
            self.recheck(now);
        }
    }

    pub fn dismiss_volume(&mut self, now: Instant) {
        if self.popup() {
            self.slider = Slider::Idle;
            self.restart_hiding(now);
        }
    }

    /// GTK can dismiss the popup itself. Its notification counts only for
    /// a popup we actually asked it to show, and needs no second popdown.
    pub fn popup_closed(&mut self, now: Instant) {
        if self.presented.popup {
            self.presented.popup = false;
            self.dismiss_volume(now);
        }
    }

    pub fn await_title(&mut self, file_name: String, now: Instant) {
        self.title = Some(Rc::from(file_name));
        self.show_title_at = Some(now + TITLE_DELAY);
    }

    pub fn set_title(&mut self, title: &str) {
        self.title = Some(Rc::from(title));
        self.show_title_at = None;
    }

    fn visible_title(&self) -> Option<&Rc<str>> {
        self.title.as_ref().filter(|_| self.show_title_at.is_none())
    }

    fn arrow(&self) -> Option<bool> {
        self.step.map(|(forward, _)| forward)
    }

    pub fn deadline(&self) -> Option<Instant> {
        [
            self.hide_at,
            self.slider.close_at(),
            self.step.map(|(_, until)| until),
            self.show_title_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn hide_due(&self, now: Instant) -> bool {
        self.hide_at.is_some_and(|at| at <= now)
    }

    pub fn close_due(&self, now: Instant) -> bool {
        self.slider.close_at().is_some_and(|at| at <= now)
    }

    pub fn needed(&self, activity: &Activity) -> bool {
        activity.using_controls
            || self.slider != Slider::Idle
            || (self.compact() && activity.paused)
    }

    pub fn wake(&mut self, now: Instant, activity: Activity) {
        if self.step.is_some_and(|(_, until)| until <= now) {
            self.clear_step();
        }
        if self.show_title_at.is_some_and(|at| at <= now) {
            self.show_title_at = None;
        }
        // Closing the slider starts a fresh idle wait, even if the old wait
        // would have run out at this very instant.
        if self.close_due(now) {
            if activity.using_volume {
                self.enter_volume();
            } else {
                self.dismiss_volume(now);
            }
        }
        if self.hide_due(now) {
            self.cancel_hiding();
            if !self.needed(&activity) {
                self.hide(activity.question_open);
            }
        }
    }

    pub fn next_change(&mut self) -> Option<Change> {
        if self.presented.layout != self.layout {
            let reparent = self.presented.layout.compact() != self.compact();
            self.presented.layout = self.layout;
            if reparent {
                // Moving the slider also dismisses any popup, preserving focus.
                self.presented.popup = false;
            }
            return Some(Change::Layout {
                layout: self.layout,
                reparent,
            });
        }
        // Expose the button before opening its popup. Close the popup before
        // hiding the button so GTK can still hand focus back to it.
        if self.presented.popup && !self.popup() {
            self.presented.popup = false;
            return Some(Change::Popup(false));
        }
        if self.presented.overlay != self.overlay {
            self.presented.overlay = self.overlay;
            return Some(Change::Overlay(self.overlay));
        }
        if !self.presented.popup && self.popup() {
            self.presented.popup = true;
            return Some(Change::Popup(true));
        }
        if self.presented.chapters != self.chapters() {
            self.presented.chapters = self.chapters();
            return Some(Change::Chapters(self.presented.chapters));
        }
        if self.presented.step != self.arrow() {
            self.presented.step = self.arrow();
            return Some(Change::Step(self.presented.step));
        }
        if self.presented.title.as_ref() != self.visible_title() {
            self.presented.title = self.visible_title().cloned();
            return Some(Change::Title(self.presented.title.clone()));
        }
        None
    }
}
