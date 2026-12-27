//! The painted bar under the handle of the seek scale: one segment per chapter.
//! Pointing at the bar grows every segment, and the one pointed at more.
use super::seek_scale::{STEPS, Segment, Track};
use crate::chapters::Chapter;
use adw::{prelude::*, subclass::prelude::*};
use std::{
    cell::{Cell, OnceCell, RefCell},
    rc::Rc,
};

const REST: f64 = 4.0;
const HOVERED: f64 = 6.0;
const POINTED_AT: f64 = 9.0;
const GROWTH_MS: u32 = 160;
/// How much of the colour is left where the video has not played yet.
const UNPLAYED: f32 = 0.36;

fn heights(segments: &[Segment], pointer: Option<u64>) -> Vec<f64> {
    let Some(time) = pointer else {
        return vec![REST; segments.len()];
    };
    let next = segments.partition_point(|segment| segment.start_ns <= time);
    (1..=segments.len())
        .map(|n| if n == next { POINTED_AT } else { HOVERED })
        .collect()
}

/// Heights on their way from one set to another.
#[derive(Default)]
struct Growth {
    from: Vec<f64>,
    to: Vec<f64>,
    progress: f64,
}

impl Growth {
    fn now(&self) -> Vec<f64> {
        self.from
            .iter()
            .zip(&self.to)
            .map(|(from, to)| from + (to - from) * self.progress)
            .collect()
    }

    /// Whether there is a way to go. Other segments, as after a resize or with
    /// a new table, take their heights at once.
    fn turn_to(&mut self, heights: Vec<f64>) -> bool {
        if heights == self.to {
            return false;
        }
        let moves = heights.len() == self.to.len();
        self.from = if moves { self.now() } else { heights.clone() };
        self.to = heights;
        self.progress = if moves { 0.0 } else { 1.0 };
        moves
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct SeekTrack {
        pub(super) scale: glib::WeakRef<gtk::Scale>,
        pub(super) chapters: RefCell<Rc<[Chapter]>>,
        pub(super) duration: Cell<u64>,
        /// The time under the pointer.
        pub(super) pointer: Cell<Option<u64>>,
        pub(super) growth: RefCell<Growth>,
        pub(super) animation: OnceCell<adw::TimedAnimation>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SeekTrack {
        const NAME: &'static str = "ShowtimeSeekTrack";
        type Type = super::SeekTrack;
        type ParentType = gtk::Widget;

        fn class_init(class: &mut Self::Class) {
            class.set_css_name("seektrack");
            class.set_accessible_role(gtk::AccessibleRole::Presentation);
        }
    }

    impl ObjectImpl for SeekTrack {}

    impl WidgetImpl for SeekTrack {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let Some(scale) = self.scale.upgrade() else {
                return;
            };
            let track = Track::read(&scale);
            let segments = self.segments(&track);
            {
                // Already on the way there, except after a resize.
                let mut growth = self.growth.borrow_mut();
                if growth.turn_to(heights(&segments, self.pointer.get())) {
                    growth.progress = 1.0;
                }
            }
            let obj = self.obj();
            let Some(origin) = scale.compute_point(&*obj, &gtk::graphene::Point::zero()) else {
                return;
            };
            snapshot.translate(&origin);
            let played = obj.color();
            let unplayed = played.with_alpha(played.alpha() * UNPLAYED);
            let (begin, end) = track.played(scale.value() / STEPS);
            for (segment, height) in segments.iter().zip(self.growth.borrow().now()) {
                let area = |from: f64, to: f64| {
                    gtk::graphene::Rect::new(
                        from as f32,
                        (track.center_y() - height / 2.0) as f32,
                        (to - from).max(0.0) as f32,
                        height as f32,
                    )
                };
                let bounds = area(segment.from, segment.to);
                let radius = (height.min(segment.to - segment.from) / 2.0) as f32;
                snapshot.push_rounded_clip(&gtk::gsk::RoundedRect::from_rect(bounds, radius));
                snapshot.append_color(&unplayed, &bounds);
                snapshot.append_color(&played, &area(segment.from.max(begin), segment.to.min(end)));
                snapshot.pop();
            }
        }
    }

    impl SeekTrack {
        pub(super) fn segments(&self, track: &Track) -> Vec<Segment> {
            let chapters = self.chapters.borrow();
            let starts = chapters.iter().map(|chapter| chapter.start_ns);
            track.segments(starts, self.duration.get())
        }
    }
}

glib::wrapper! {
    pub struct SeekTrack(ObjectSubclass<imp::SeekTrack>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl SeekTrack {
    /// Follows the value and the geometry of the scale, which lies above it.
    pub(super) fn new(scale: &gtk::Scale) -> Self {
        let track: Self = glib::Object::new();
        track.set_can_target(false);
        track.imp().scale.set(Some(scale));
        let weak = track.downgrade();
        scale.connect_value_changed(move |_| {
            if let Some(track) = weak.upgrade() {
                track.queue_draw();
            }
        });
        let weak = track.downgrade();
        let step = adw::CallbackAnimationTarget::new(move |progress| {
            if let Some(track) = weak.upgrade() {
                track.imp().growth.borrow_mut().progress = progress;
                track.queue_draw();
            }
        });
        let animation = adw::TimedAnimation::new(&track, 0.0, 1.0, GROWTH_MS, step);
        let _ = track.imp().animation.set(animation);
        track
    }

    pub(super) fn show_chapters(&self, chapters: &Rc<[Chapter]>, duration: u64) {
        let imp = self.imp();
        *imp.chapters.borrow_mut() = Rc::clone(chapters);
        imp.duration.set(duration);
        self.queue_draw();
    }

    /// Grows for a pointer at a time in the video, and shrinks without one.
    pub(super) fn point_at(&self, time: Option<u64>) {
        let imp = self.imp();
        imp.pointer.set(time);
        let Some(scale) = imp.scale.upgrade() else {
            return;
        };
        let heights = heights(&imp.segments(&Track::read(&scale)), time);
        let moves = imp.growth.borrow_mut().turn_to(heights);
        // Playing can finish at once, for example with animations turned off.
        if moves && let Some(animation) = imp.animation.get() {
            animation.play();
        }
        self.queue_draw();
    }
}
