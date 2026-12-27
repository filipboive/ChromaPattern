//! Floating size, compositor constraints and video fit belong to one window.
//! Only the window owns this controller. Signals, animations and timers hold
//! weak references, and none of them need the player or media session.

use adw::prelude::*;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

mod presentation;
use presentation::{Change, Mode, Presentation};

mod sizing;
use sizing::{Allocation, Job, Restore, Sizing, Work};

type Size = (i32, i32);

pub(super) const BASE_MINIMUM: Size = (240, 135);

/// A demuxer hint can size the first window. Only a decoded video
/// establishes the shape to keep through later resizes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum VideoSize {
    Hint { aspect: f64, height: i32 },
    Decoded { aspect: f64, height: i32 },
}

impl VideoSize {
    pub(super) fn decoded(
        (width, height): Size,
        pixel_aspect_ratio: Option<(i32, i32)>,
        paintable_aspect: Option<f64>,
    ) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let pixel_aspect = pixel_aspect_ratio
            .filter(|(numerator, denominator)| *numerator > 0 && *denominator > 0)
            .map(|(numerator, denominator)| numerator as f64 / denominator as f64)
            .unwrap_or(1.0);
        let aspect = paintable_aspect.unwrap_or(width as f64 * pixel_aspect / height as f64);
        Some(Self::Decoded { aspect, height })
    }
}

#[derive(Clone, Copy, Debug)]
enum ResizeEdge {
    Right,
    Bottom,
    Corner,
}

impl ResizeEdge {
    // A corner drag and a native resize both follow the dominant axis.
    // Native allocations need a threshold for changes caused by rounding.
    fn dominant(previous: Size, current: Size, threshold: f64) -> Self {
        let change = |old: i32, new: i32| new.abs_diff(old) as f64 / old.max(1) as f64;
        let dw = change(previous.0, current.0);
        let dh = change(previous.1, current.1);
        if dw > dh * 1.35 && dw > threshold {
            Self::Right
        } else if dh > dw * 1.35 && dh > threshold {
            Self::Bottom
        } else {
            Self::Corner
        }
    }

    fn fit(self, (width, height): Size, aspect: f64, minimum: Size) -> Size {
        match self {
            Self::Right => {
                let width = width.max(minimum.0);
                (width.max(1), (width as f64 / aspect).round() as i32)
            }
            Self::Bottom => {
                let height = height.max(minimum.1);
                ((height as f64 * aspect).round() as i32, height.max(1))
            }
            Self::Corner => fit_size_with_minimum(aspect, (width.max(1), height.max(1)), minimum),
        }
    }
}

#[derive(Clone, Copy)]
struct ResizeStart {
    width: i32,
    height: i32,
    edge: ResizeEdge,
}

impl ResizeStart {
    fn target(self, dx: f64, dy: f64, aspect: f64, minimum: Size) -> Size {
        let size = (
            (self.width as f64 + dx).round() as i32,
            (self.height as f64 + dy).round() as i32,
        );
        let edge = match self.edge {
            ResizeEdge::Corner => ResizeEdge::dominant((self.width, self.height), size, 0.0),
            edge => edge,
        };
        // A live edge has to respect the minimum on the other axis too.
        let (width, height) = edge.fit(size, aspect, minimum);
        match edge {
            ResizeEdge::Right => (width, height.max(minimum.1)),
            ResizeEdge::Bottom => (width.max(minimum.0), height),
            ResizeEdge::Corner => (width, height),
        }
    }
}

/// Handles are only for cancellation. The model decides what is running.
enum Running {
    Timeout(glib::SourceId),
    Animation(adw::TimedAnimation),
}

impl Running {
    fn cancel(self) {
        match self {
            Self::Timeout(timer) => timer.remove(),
            // Skipping would still apply the old final size.
            Self::Animation(animation) => animation.pause(),
        }
    }
}

pub(super) struct Geometry {
    root: adw::ApplicationWindow,
    picture: gtk::Picture,
    presentation: RefCell<Presentation>,
    sizing: RefCell<Sizing>,
    running: RefCell<Option<Running>>,
    layout_queued: Cell<bool>,
}

impl Drop for Geometry {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            running.cancel();
        }
    }
}

impl Geometry {
    pub(super) fn new(root: &adw::ApplicationWindow, picture: &gtk::Picture) -> Rc<Self> {
        Rc::new(Self {
            root: root.clone(),
            picture: picture.clone(),
            presentation: RefCell::default(),
            sizing: RefCell::default(),
            running: RefCell::default(),
            layout_queued: Cell::new(false),
        })
    }

    pub(super) fn aspect(&self) -> Option<f64> {
        self.sizing.borrow().aspect()
    }

    fn allocation(&self) -> Allocation {
        if self.constrained() {
            return Allocation::Constrained;
        }
        let size = (self.root.width(), self.root.height());
        if size.0 > 0 && size.1 > 0 {
            Allocation::Floating(size)
        } else {
            Allocation::Unallocated
        }
    }

    /// Commit the whole transition before making a GTK call. In particular
    /// a TimedAnimation can run to completion inside play().
    fn change<T>(self: &Rc<Self>, transition: impl FnOnce(&mut Sizing) -> T) -> T {
        let (result, minimum, old, new) = {
            let mut sizing = self.sizing.borrow_mut();
            let old = sizing.job();
            let minimum = sizing.minimum();
            let result = transition(&mut sizing);
            let changed = (minimum != sizing.minimum()).then_some(sizing.minimum());
            (result, changed, old, sizing.job())
        };
        if old != new
            && let Some(running) = self.running.take()
        {
            running.cancel();
        }
        if let Some((width, height)) = minimum {
            self.root.set_size_request(width, height);
        }
        if old != new
            && let Some(job) = new
        {
            // A minimum change can deliver another size change synchronously.
            let current = self.sizing.borrow().job();
            if current == Some(job) {
                self.start(job);
            }
        }
        result
    }

    pub(super) fn connect(self: &Rc<Self>, controls: impl Fn(i32, i32) + 'static) {
        self.install_aspect_resize_gesture();
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        motion.connect_enter(move |_, _, _| {
            if let Some(inner) = weak.upgrade() {
                inner.compositor_resize_ended("enter");
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_, _, _| {
            if let Some(inner) = weak.upgrade() {
                inner.compositor_resize_ended("motion");
            }
        });
        self.root.add_controller(motion);

        let controls: Rc<dyn Fn(i32, i32)> = Rc::new(controls);
        let weak = Rc::downgrade(self);
        let on_map = controls.clone();
        self.root.connect_map(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.queue_layout(&on_map);
            }
        });
        let weak = Rc::downgrade(self);
        self.root.connect_realize(move |root| {
            let Some(surface) = root.surface() else {
                return;
            };
            if let Some(toplevel) = surface.downcast_ref::<gtk::gdk::Toplevel>()
                && let Some(inner) = weak.upgrade()
            {
                inner.watch_toplevel(toplevel);
            }
            let weak = weak.clone();
            let controls = controls.clone();
            surface.connect_layout(move |_, _, _| {
                if let Some(inner) = weak.upgrade() {
                    inner.sizing.borrow_mut().surface_layout();
                    inner.queue_layout(&controls);
                }
            });
        });
    }

    fn watch_toplevel(self: &Rc<Self>, toplevel: &gtk::gdk::Toplevel) {
        let weak = Rc::downgrade(self);
        // Read-only: GtkWindow's own handler decides the size.
        toplevel.connect_compute_size(move |_, size| {
            if let Some(inner) = weak.upgrade() {
                let bounds = size.bounds();
                inner.sizing.borrow_mut().set_bounds(bounds);
            }
        });
        let weak = Rc::downgrade(self);
        toplevel.connect_state_notify(move |toplevel| {
            if let Some(inner) = weak.upgrade() {
                inner.state_changed(toplevel.state());
            }
        });
        self.state_changed(toplevel.state());
    }

    // Map and any number of surface layouts need only one pass, after GTK
    // has allocated the widgets. A map alone never admits a restore.
    fn queue_layout(self: &Rc<Self>, controls: &Rc<dyn Fn(i32, i32)>) {
        if self.layout_queued.replace(true) {
            return;
        }
        let controls = controls.clone();
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(inner) = weak.upgrade() else { return };
            inner.layout_queued.set(false);
            if inner.root.is_mapped() {
                controls(inner.root.width(), inner.root.height());
                let allocation = inner.allocation();
                if let Some(target) = inner.change(|sizing| sizing.allocated(allocation)) {
                    geometry_debug(|| format!("restore {allocation:?} to {target:?}"));
                    inner.request_size(target);
                }
            }
        });
    }

    fn constrained(&self) -> bool {
        self.presentation.borrow().mode != Mode::Floating
            || (!self.root.is_mapped() && (self.root.is_maximized() || self.root.is_fullscreen()))
    }

    /// One press must visibly restore either expanded state. Entering
    /// fullscreen from maximized can look like a missed keypress. See
    /// Presentation::observe for stacked states.
    pub(super) fn toggle_fullscreen(&self) {
        if self.root.is_fullscreen() {
            self.leave_fullscreen();
        } else if self.root.is_maximized() {
            self.presentation
                .borrow_mut()
                .request_restore(Instant::now());
            self.root.unmaximize();
        } else {
            self.root.fullscreen();
        }
    }

    pub(super) fn leave_fullscreen(&self) {
        if self.root.is_fullscreen() {
            self.presentation
                .borrow_mut()
                .request_restore(Instant::now());
            self.root.unfullscreen();
        }
    }

    /// Observe the compositor's complete state before GTK allocates the
    /// replacement size. Apply any restore in the deferred layout pass.
    fn state_changed(self: &Rc<Self>, state: gtk::gdk::ToplevelState) {
        let change = self
            .presentation
            .borrow_mut()
            .observe(state, Instant::now());
        if change == Change::Unchanged {
            return;
        }
        geometry_debug(|| format!("window state {state:?} -> {change:?}"));
        let restore = (change == Change::PlayerRestore).then(|| Restore {
            previous: self.root.default_size(),
            monitor: expanded_monitor_size(&self.root),
        });
        self.change(|sizing| sizing.mode_changed(restore));
        self.picture.set_content_fit(if self.constrained() {
            gtk::ContentFit::Contain
        } else {
            gtk::ContentFit::Cover
        });
        match change {
            Change::PlayerRestore => {
                // Request a configure even when the dimensions won't change.
                if let Some(surface) = self.root.surface() {
                    surface.request_layout();
                }
            }
            Change::Unmaximize => self.root.unmaximize(),
            _ => {}
        }
    }

    fn request_size(&self, target: Size) {
        self.root.set_default_size(target.0, target.1);
    }

    pub(super) fn reset_video(self: &Rc<Self>) {
        self.change(Sizing::reset_video);
    }

    pub(super) fn startup_size(self: &Rc<Self>, video: VideoSize) {
        let allocation = if self.constrained() {
            Allocation::Constrained
        } else {
            Allocation::Unallocated
        };
        self.size_video(video, allocation);
    }

    pub(super) fn video_changed(self: &Rc<Self>, video: VideoSize) {
        self.size_video(video, self.allocation());
    }

    fn size_video(self: &Rc<Self>, video: VideoSize, allocation: Allocation) {
        let monitor = monitor_size(&self.root);
        if let Some(target) = self.change(|sizing| sizing.video(video, allocation, monitor)) {
            geometry_debug(|| format!("new video: {allocation:?} -> {target:?} at once"));
            self.request_size(target);
        }
    }

    pub(super) fn rotated(self: &Rc<Self>, aspect: Option<f64>) {
        if let Some(aspect) = aspect {
            let monitor = monitor_size(&self.root);
            let allocation = self.allocation();
            self.change(|sizing| sizing.rotated(aspect, monitor, allocation));
        }
    }

    fn install_aspect_resize_gesture(self: &Rc<Self>) {
        let drag = gtk::GestureDrag::new();
        drag.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        drag.connect_drag_begin(move |gesture, x, y| {
            let Some(inner) = weak.upgrade() else { return };
            let allocation = inner.allocation();
            let edge = inner.change(|sizing| sizing.begin_drag(allocation, x, y));
            geometry_debug(|| format!("press at ({x:.0}, {y:.0}) in {allocation:?}: {edge:?}"));
            if edge.is_some() {
                gesture.set_state(gtk::EventSequenceState::Claimed);
            } else {
                decline_press(gesture);
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |_, dx, dy| {
            let Some(inner) = weak.upgrade() else { return };
            let target = inner.sizing.borrow().drag(dx, dy);
            if let Some(target) = target {
                inner.request_size(target);
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_end(move |_, _, _| {
            if let Some(inner) = weak.upgrade() {
                inner.change(Sizing::end_drag);
                geometry_debug(|| format!("app-driven drag ended at {:?}", inner.allocation()));
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_cancel(move |_, _| {
            if let Some(inner) = weak.upgrade() {
                inner.change(Sizing::end_drag);
            }
        });
        self.root.add_controller(drag);
    }

    fn compositor_resize_ended(self: &Rc<Self>, cause: &str) {
        let waiting = self.sizing.borrow().waiting();
        if let Some(job) = waiting {
            geometry_debug(|| format!("compositor resize ended ({cause})"));
            let allocation = self.allocation();
            self.change(|sizing| sizing.finish(job, allocation));
        }
    }

    /// The source itself has finished. Forget it without trying to remove
    /// it from GLib. A late callback must not take its successor's handle.
    fn finished(self: &Rc<Self>, job: Job) {
        if self.sizing.borrow().job() != Some(job) {
            return;
        }
        self.running.take();
        let allocation = self.allocation();
        self.change(|sizing| sizing.finish(job, allocation));
    }

    fn frame(&self, job: Job, progress: f64) {
        let target = self.sizing.borrow().frame(job, progress);
        if let Some(target) = target {
            self.request_size(target);
        }
    }

    fn start(self: &Rc<Self>, job: Job) {
        let weak = Rc::downgrade(self);
        match job.work {
            Work::WaitForRelease => {
                // A native grab can swallow the release. Cover keyboard and
                // touch resizes where the pointer may never return.
                let timer = glib::timeout_add_local_once(Duration::from_millis(600), move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.finished(job);
                    }
                });
                self.running.replace(Some(Running::Timeout(timer)));
            }
            Work::Snap { from, to } => {
                // libadwaita handles disabled animations, but GTK also has a
                // separate reduced-motion preference.
                if prefers_reduced_motion(&self.root) {
                    geometry_debug(|| format!("snap to {to:?} (reduced motion)"));
                    self.frame(job, 1.0);
                    self.finished(job);
                    return;
                }
                geometry_debug(|| format!("snap animation {from:?} -> {to:?}"));
                let step = adw::CallbackAnimationTarget::new(move |progress| {
                    if let Some(inner) = weak.upgrade() {
                        inner.frame(job, progress);
                    }
                });
                let animation =
                    adw::TimedAnimation::new(&self.root, 0.0, 1.0, SNAP_ANIMATION_MS, step);
                animation.set_easing(adw::Easing::EaseOutCubic);
                let weak = Rc::downgrade(self);
                animation.connect_done(move |_| {
                    if let Some(inner) = weak.upgrade() {
                        inner.finished(job);
                        geometry_debug(|| "snap animation done".to_owned());
                    }
                });
                self.running
                    .replace(Some(Running::Animation(animation.clone())));
                animation.play();
            }
        }
    }
}

fn within_rounding(a: (i32, i32), b: (i32, i32)) -> bool {
    (a.0 - b.0).abs() <= 2 && (a.1 - b.1).abs() <= 2
}

fn monitor_sizes(display: &gtk::gdk::Display) -> impl Iterator<Item = Size> {
    let monitors = display.monitors();
    (0..monitors.n_items()).filter_map(move |index| {
        let monitor = monitors.item(index)?.downcast::<gtk::gdk::Monitor>().ok()?;
        let geometry = monitor.geometry();
        Some((geometry.width(), geometry.height()))
    })
}

fn expanded_monitor_size(root: &adw::ApplicationWindow) -> Size {
    // On a rapid exit the old floating window's shadow can still be on
    // another output. Prefer an exact screen-sized allocation during the
    // transition. A maximized window may instead occupy just the work area.
    let expanded = (root.width(), root.height());
    let display = gtk::prelude::WidgetExt::display(root);
    monitor_sizes(&display)
        .find(|&size| size == expanded)
        .unwrap_or_else(|| monitor_size(root))
}

pub(super) fn monitor_size(root: &adw::ApplicationWindow) -> Size {
    let display = gtk::prelude::WidgetExt::display(root);
    // GTK can map before the first allocation. A second media update
    // must still use the safe startup bounds until placement is known.
    if root.is_mapped()
        && root.width() > 0
        && root.height() > 0
        && let Some(surface) = root.surface()
        && let Some(monitor) = display.monitor_at_surface(&surface)
    {
        let geometry = monitor.geometry();
        return (geometry.width(), geometry.height());
    }
    monitor_sizes(&display)
        .reduce(|(w, h), (next_w, next_h)| (w.min(next_w), h.min(next_h)))
        .unwrap_or((1280, 800))
}

pub(super) fn fit_size_inside(aspect: f64, bounds: (i32, i32)) -> (i32, i32) {
    if !aspect.is_finite() || aspect <= 0.0 || bounds.0 <= 0 || bounds.1 <= 0 {
        return (bounds.0.max(1), bounds.1.max(1));
    }
    let width = (bounds.0 as f64).min(bounds.1 as f64 * aspect).floor() as i32;
    let height = ((width as f64 / aspect).round() as i32).min(bounds.1);
    (width.max(1), height.max(1))
}

pub(super) fn size_matches_aspect(size: (i32, i32), aspect: f64) -> bool {
    if size.0 <= 0 || size.1 <= 0 || !aspect.is_finite() || aspect <= 0.0 {
        return false;
    }
    let fitted = fit_size_inside(aspect, size);
    within_rounding(fitted, size)
}

fn startup_video_size(aspect: f64, video_height: i32, monitor: (i32, i32)) -> (i32, i32) {
    let natural_width = video_height as f64 * aspect;
    let natural_height = video_height as f64;
    let longest = natural_width.max(natural_height);
    let shortest = natural_width.min(natural_height);
    let monitor_bounds = (
        (monitor.0 as f64 * 0.82).floor() as i32,
        (monitor.1 as f64 * 0.82).floor() as i32,
    );
    if video_height <= 0 {
        return fit_size_inside(aspect, monitor_bounds);
    }
    let aspect_minimum = window_minimum_for_aspect(aspect, monitor);
    let minimum_scale = (aspect_minimum.0 as f64 / natural_width)
        .max(aspect_minimum.1 as f64 / natural_height)
        .max(360.0 / longest)
        .max(202.0 / shortest.max(1.0))
        .max(1.0);
    let scale = minimum_scale
        .min(monitor_bounds.0 as f64 / natural_width)
        .min(monitor_bounds.1 as f64 / natural_height);
    fit_size_inside(
        aspect,
        (
            (natural_width * scale).floor() as i32,
            (natural_height * scale).floor() as i32,
        ),
    )
}

fn restore_limit(monitor: Size) -> Size {
    (
        (monitor.0 as f64 * 0.60).floor() as i32,
        (monitor.1 as f64 * 0.60).floor() as i32,
    )
}

pub(super) fn fullscreen_restore_size(
    aspect: Option<f64>,
    previous: Option<Size>,
    monitor: Size,
) -> Size {
    let cap = restore_limit(monitor);
    let bounds = previous.map_or(cap, |size| (size.0.min(cap.0), size.1.min(cap.1)));
    let aspect = aspect.or_else(|| {
        previous
            .filter(|(width, height)| *width > 0 && *height > 0)
            .map(|(width, height)| width as f64 / height as f64)
    });
    aspect.map_or(bounds, |aspect| {
        let minimum = window_minimum_for_aspect(aspect, monitor);
        // Re-fitting a rounded aspect can shave off a pixel on every trip.
        if previous == Some(bounds) && size_matches_aspect(bounds, aspect) {
            return bounds;
        }
        fit_size_with_minimum(aspect, bounds, minimum)
    })
}

fn window_minimum_for_aspect(aspect: f64, monitor: Size) -> Size {
    let (width, height) = BASE_MINIMUM;
    let minimum_width = width.max((height as f64 * aspect).ceil() as i32);
    let minimum_height = height.max((width as f64 / aspect).ceil() as i32);
    let cap = restore_limit(monitor);
    if minimum_width <= cap.0 && minimum_height <= cap.1 {
        (minimum_width, minimum_height)
    } else {
        fit_size_inside(aspect, cap)
    }
}

fn fit_size_with_minimum(aspect: f64, bounds: (i32, i32), minimum: (i32, i32)) -> (i32, i32) {
    let fit = fit_size_inside(aspect, bounds);
    if minimum.0 > bounds.0 || minimum.1 > bounds.1 {
        return fit;
    }
    let width = fit.0.max(minimum.0);
    let height = ((width as f64 / aspect).round() as i32).min(bounds.1);
    (width.min(bounds.0), height.max(minimum.1))
}

fn adjust_size_for_drag(aspect: f64, previous: Option<Size>, size: Size, minimum: Size) -> Size {
    let edge = match previous {
        Some(start) if start.0 > 0 && start.1 > 0 => ResizeEdge::dominant(start, size, 0.005),
        _ => ResizeEdge::Corner,
    };
    edge.fit(size, aspect, minimum)
}

/// Keep an aspect-correct size inside the compositor's work-area bounds.
fn clamp_to_bounds(aspect: f64, size: (i32, i32), bounds: Option<(i32, i32)>) -> (i32, i32) {
    match bounds {
        Some(bounds) if size.0 > bounds.0 || size.1 > bounds.1 => {
            fit_size_inside(aspect, (size.0.min(bounds.0), size.1.min(bounds.1)))
        }
        _ => size,
    }
}

/// Window geometry diagnostics, enabled with SHOWTIME_GEOMETRY_DEBUG=1 like
/// SHOWTIME_STEP_DEBUG. The timestamp is CLOCK_MONOTONIC in microseconds, comparable
/// with screen captures. The message is only built when the log is enabled.
fn geometry_debug(message: impl FnOnce() -> String) {
    if std::env::var_os("SHOWTIME_GEOMETRY_DEBUG").is_some() {
        eprintln!("geometry {} {}", glib::monotonic_time(), message());
    }
}

/// Stop tracking a press this gesture does not handle. If the press starts a
/// compositor-driven resize (GTK's own edge handler, or a window move), the compositor
/// grabs the pointer and the release never reaches the app. A gesture still tracking
/// that press would ignore every later press, so the right and bottom handles would
/// silently fall back to compositor resizing. GtkWindow resets its own resize gesture
/// after `begin_resize` for the same reason. The reset waits until the press has
/// finished propagating: resetting during it keeps GTK's edge handler from seeing it.
fn decline_press(gesture: &gtk::GestureDrag) {
    let gesture = gesture.downgrade();
    glib::idle_add_local_once(move || {
        if let Some(gesture) = gesture.upgrade() {
            gesture.reset();
        }
    });
}

const SNAP_ANIMATION_MS: u32 = 200;

/// GTK 4.22's `gtk-interface-reduced-motion`, read by name: the bindings expose it
/// only with a newer feature level than this crate enables.
fn prefers_reduced_motion(widget: &impl IsA<gtk::Widget>) -> bool {
    const PROPERTY: &str = "gtk-interface-reduced-motion";
    let settings = widget.as_ref().settings();
    if settings.find_property(PROPERTY).is_none() {
        return false;
    }
    let value = settings.property_value(PROPERTY);
    glib::EnumValue::from_value(&value).is_some_and(|(_, value)| value.nick() == "reduce")
}
