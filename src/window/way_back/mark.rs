//! How the way back looks: a drop below the seek bar that opens into a label.
//! Both are one shape. The drop is the label folded up.
use crate::{commands::Command, window::seek_scale::Track};
use adw::{prelude::*, subclass::prelude::*};
use gtk::{gdk, graphene, gsk};
use std::cell::{Cell, OnceCell};

/// From the middle of the bar to the point of the drop.
const BELOW_BAR: f64 = 11.0;
/// The point above the open label.
const POINT: f32 = 7.0;
const DROP_TOP: f32 = 6.0;
const DROP_RADIUS: f32 = 6.0;
const RADIUS: f32 = 12.0;
/// How far the label may reach past the ends of the bar. The point always
/// stays above the straight part of its edge.
const OVERHANG: f64 = 18.0;
/// Around the drop, for the pointer.
const REACH: f64 = 14.0;
const FOLD_MS: u32 = 240;
const FADE_MS: u32 = 250;

fn lerp(from: f32, to: f32, progress: f32) -> f32 {
    from + (to - from) * progress
}

/// The shape leaves the drop quickly and the text follows. On the way back the
/// text goes first.
fn stages(fold: f64) -> (f32, f32) {
    let shape = 1.0 - (1.0 - fold).powi(3);
    let text = ((fold - 0.4) / 0.6).clamp(0.0, 1.0);
    (shape as f32, text as f32)
}

/// Where the label starts, for a spot at `x`.
fn label_start(x: f64, (start, end): (f64, f64), width: f64) -> f64 {
    let first = start - OVERHANG;
    let last = (end + OVERHANG - width).max(first);
    (x - width / 2.0).clamp(first, last)
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Mark {
        pub(super) content: gtk::Box,
        pub(super) text: gtk::Label,
        pub(super) scale: glib::WeakRef<gtk::Scale>,
        /// The place of the spot in the video, from 0 to 1.
        pub(super) spot: Cell<f64>,
        /// The point, from the left edge of the widget.
        pub(super) point: Cell<f64>,
        pub(super) presence: Cell<f64>,
        pub(super) fold: Cell<f64>,
        pub(super) fading: OnceCell<adw::TimedAnimation>,
        pub(super) folding: OnceCell<adw::TimedAnimation>,
        pub(super) present: Cell<bool>,
        pub(super) open: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Mark {
        const NAME: &'static str = "ShowtimeWayBackMark";
        type Type = super::Mark;
        type ParentType = gtk::Widget;

        fn class_init(class: &mut Self::Class) {
            class.set_css_name("wayback");
            class.set_accessible_role(gtk::AccessibleRole::Group);
        }
    }

    impl ObjectImpl for Mark {
        fn dispose(&self) {
            self.content.unparent();
        }
    }

    impl WidgetImpl for Mark {
        fn measure(&self, orientation: gtk::Orientation, size: i32) -> (i32, i32, i32, i32) {
            let vertical = orientation == gtk::Orientation::Vertical;
            let natural = self.content.measure(orientation, size.max(-1)).1;
            let size = natural + if vertical { POINT as i32 } else { 0 };
            (size, size, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, _baseline: i32) {
            let point = POINT as i32;
            let area = gtk::Allocation::new(0, point, width, (height - point).max(0));
            self.content.size_allocate(&area, -1);
        }

        /// Children take the pointer themselves while the label is open.
        fn contains(&self, x: f64, y: f64) -> bool {
            let obj = self.obj();
            let drop = (x - self.point.get()).abs() <= REACH && (0.0..=2.0 * REACH).contains(&y);
            drop || self.open.get()
                && (0.0..obj.width() as f64).contains(&x)
                && (POINT as f64..obj.height() as f64).contains(&y)
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let color = obj.color();
            let point = self.point.get() as f32;
            let (shape, text) = stages(self.fold.get());
            let left = lerp(point - DROP_RADIUS, 0.0, shape);
            let right = lerp(point + DROP_RADIUS, obj.width() as f32, shape);
            let top = lerp(DROP_TOP, POINT, shape);
            let bottom = lerp(DROP_TOP + 2.0 * DROP_RADIUS, obj.height() as f32, shape);
            let body = gsk::RoundedRect::from_rect(
                graphene::Rect::new(left, top, right - left, bottom - top),
                lerp(DROP_RADIUS, RADIUS, shape),
            );
            snapshot.push_opacity(self.presence.get());
            // The top of the drop, down to the middle of its round part.
            let tip = gsk::PathBuilder::new();
            let x = |offset: f32| point + offset;
            tip.move_to(x(0.0), 0.5);
            tip.cubic_to(x(0.9), 0.5, x(1.1), 1.7, x(1.9), 3.2);
            tip.cubic_to(x(3.3), 5.9, x(6.0), 8.4, x(6.0), 12.0);
            tip.line_to(x(-6.0), 12.0);
            tip.cubic_to(x(-6.0), 8.4, x(-3.3), 5.9, x(-1.9), 3.2);
            tip.cubic_to(x(-1.1), 1.7, x(-0.9), 0.5, x(0.0), 0.5);
            tip.close();
            snapshot.append_fill(&tip.to_path(), gsk::FillRule::Winding, &color);
            snapshot.push_rounded_clip(&body);
            snapshot.append_color(&color, body.bounds());
            if text > 0.0 {
                snapshot.push_opacity(text as f64);
                obj.snapshot_child(&self.content, snapshot);
                snapshot.pop();
            }
            snapshot.pop();
            snapshot.pop();
        }
    }
}

glib::wrapper! {
    pub struct Mark(ObjectSubclass<imp::Mark>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Mark {
    pub(super) fn new(scale: &gtk::Scale, remove: impl Fn() + 'static) -> Self {
        let mark: Self = glib::Object::new();
        let imp = mark.imp();
        imp.scale.set(Some(scale));

        let go = gtk::Button::new();
        go.set_action_name(Some(Command::ReturnToSpot.detailed()));
        go.set_hexpand(true);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&gtk::Image::from_icon_name("edit-undo-symbolic"));
        imp.text.add_css_class("numeric");
        row.append(&imp.text);
        go.set_child(Some(&row));
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.set_tooltip_text(Some("Remove Mark"));
        close.connect_clicked(move |_| remove());
        for button in [&go, &close] {
            button.add_css_class("flat");
        }
        imp.content.append(&go);
        imp.content
            .append(&gtk::Separator::new(gtk::Orientation::Vertical));
        imp.content.append(&close);
        imp.content.set_can_target(false);
        imp.content.set_parent(&mark);

        // The drop itself, and the point of an open label. Below that the
        // buttons get the click, which this one would take from them.
        let click = gtk::GestureClick::new();
        let weak = mark.downgrade();
        click.connect_pressed(move |click, _, _, y| {
            let on_label = weak
                .upgrade()
                .is_some_and(|mark| mark.imp().open.get() && y >= f64::from(POINT));
            click.set_state(if on_label {
                gtk::EventSequenceState::Denied
            } else {
                gtk::EventSequenceState::Claimed
            });
        });
        let weak = mark.downgrade();
        click.connect_released(move |_, _, x, y| {
            if let Some(mark) = weak.upgrade()
                && mark.contains(x, y)
            {
                let _ = mark.activate_action(Command::ReturnToSpot.detailed(), None);
            }
        });
        mark.add_controller(click);

        let animation = |length, step: fn(&imp::Mark, f64)| {
            let weak = mark.downgrade();
            let target = adw::CallbackAnimationTarget::new(move |value| {
                if let Some(mark) = weak.upgrade() {
                    step(mark.imp(), value);
                    mark.queue_draw();
                }
            });
            let animation = adw::TimedAnimation::new(&mark, 0.0, 1.0, length, target);
            animation.set_easing(adw::Easing::Linear);
            animation
        };
        let fading = animation(FADE_MS, |imp, value| imp.presence.set(value));
        let weak = mark.downgrade();
        fading.connect_done(move |_| {
            if let Some(mark) = weak.upgrade()
                && !mark.imp().present.get()
            {
                mark.set_visible(false);
            }
        });
        let _ = imp.fading.set(fading);
        let folding = animation(FOLD_MS, |imp, value| imp.fold.set(value));
        let _ = imp.folding.set(folding);
        mark.set_visible(false);
        mark
    }

    /// `spot` is the place in the video, from 0 to 1.
    pub(super) fn place(&self, spot: f64, time: &str) {
        let imp = self.imp();
        imp.spot.set(spot);
        imp.text.set_text(&format!("Back to {time}"));
        self.queue_resize();
    }

    /// Fades in or out, and opens or folds up.
    pub(super) fn show(&self, present: bool, open: bool) {
        let imp = self.imp();
        if imp.present.replace(present) != present {
            if present {
                self.set_visible(true);
            }
            turn(imp.fading.get(), imp.presence.get(), present);
        }
        if imp.open.replace(open) != open {
            imp.content.set_can_target(open);
            turn(imp.folding.get(), imp.fold.get(), open);
        }
    }

    /// The allocation in the overlay. Also says where the point is in it.
    fn allocation(&self, overlay: &impl IsA<gtk::Widget>) -> Option<gdk::Rectangle> {
        let imp = self.imp();
        let scale = imp.scale.upgrade()?;
        let track = Track::read(&scale);
        let within = |x: f64| {
            let point = graphene::Point::new(x as f32, track.center_y() as f32);
            scale.compute_point(overlay, &point)
        };
        let point = within(track.center(imp.spot.get()))?;
        let (start, end) = track.ends();
        let ends = (within(start)?.x() as f64, within(end)?.x() as f64);
        let width = self.measure(gtk::Orientation::Horizontal, -1).1;
        let height = self.measure(gtk::Orientation::Vertical, width).1;
        let left = label_start(point.x() as f64, ends, width as f64).round();
        imp.point.set(point.x() as f64 - left);
        let top = (point.y() as f64 + BELOW_BAR).round() as i32;
        Some(gdk::Rectangle::new(left as i32, top, width, height))
    }

    pub(super) fn attach(&self, overlay: &gtk::Overlay) {
        overlay.add_overlay(self);
        overlay.set_measure_overlay(self, false);
        let mark = self.downgrade();
        overlay.connect_get_child_position(move |overlay, child| {
            let mark = mark.upgrade()?;
            if child != mark.upcast_ref::<gtk::Widget>() {
                return None;
            }
            mark.allocation(overlay)
        });
    }

    /// Whether the open label would lie over a widget next to it.
    pub(super) fn covers(&self, widget: &gtk::Widget) -> bool {
        let covered = || {
            let overlay = self.parent()?;
            let label = self.allocation(&overlay)?;
            let bounds = widget.compute_bounds(&overlay)?;
            let (left, right) = (bounds.x(), bounds.x() + bounds.width());
            Some(left < (label.x() + label.width()) as f32 && right > label.x() as f32)
        };
        covered().unwrap_or(false)
    }
}

fn turn(animation: Option<&adw::TimedAnimation>, from: f64, on: bool) {
    let Some(animation) = animation else { return };
    // Finishes at once with animations turned off.
    animation.pause();
    animation.set_value_from(from);
    animation.set_value_to(f64::from(u8::from(on)));
    animation.reset();
    animation.play();
}
