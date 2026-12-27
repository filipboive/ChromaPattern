//! Present the clock and chapters together. A new table or a change of series
//! can affect the buttons without supplying a new position for the scale.
use super::{
    buttons::chapter_button,
    seek_preview::SeekPreview,
    seek_scale::{self, STEPS},
    seek_track::SeekTrack,
    way_back::WayBack,
};
use crate::{
    chapters::{Chapter, Cue, credits_start_ns, cue_at, navigation_target, title_at},
    commands::Command,
};
use adw::prelude::*;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const SECOND: u64 = 1_000_000_000;

/// A point in the video as the window writes it.
pub(super) fn timestamp(ns: u64) -> String {
    format_seconds(ns / SECOND)
}

fn format_seconds(seconds: u64) -> String {
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EndLabel {
    seconds: u64,
    remaining: bool,
}

impl EndLabel {
    fn text(self) -> String {
        let time = format_seconds(self.seconds);
        if self.remaining {
            format!("-{time}")
        } else {
            time
        }
    }
}

/// The labels have one-second resolution. The pointer and actions use the
/// original nanoseconds even when neither label needs changing.
#[derive(Clone, Copy, Default)]
struct Readout {
    elapsed: u64,
    end: EndLabel,
    intro: bool,
    next: bool,
}

#[derive(Debug, PartialEq)]
enum Change {
    Chapters,
    Slider(f64),
    Elapsed(u64),
    End(EndLabel),
    Intro(bool),
    Next(bool),
}

#[derive(Default)]
struct Timeline {
    chapters: Rc<[Chapter]>,
    // A later TOC can omit credits. Keep a known boundary for history.
    credits_start: Option<u64>,
    skip_pending_until: Option<u64>,
    // Chapters follow the displayed seek scale. A cached history duration
    // does not establish the scale for a newly opened video.
    track_duration: u64,
    redraw: bool,
    slider: Option<f64>,
    remaining: bool,
    wanted: Readout,
    shown: Readout,
}

impl Timeline {
    fn new(credits_start: Option<u64>) -> Self {
        Self {
            credits_start,
            ..Self::default()
        }
    }

    fn open(&mut self, credits_start: Option<u64>) {
        // Keep the painted times until the first usable clock. Drop even a
        // partially painted update for the old video, including its offers.
        *self = Self {
            remaining: self.remaining,
            shown: self.shown,
            wanted: Readout {
                elapsed: self.shown.elapsed,
                end: self.shown.end,
                ..Readout::default()
            },
            redraw: true,
            ..Self::new(credits_start)
        };
    }

    fn credits_start(&self) -> Option<u64> {
        self.credits_start
    }

    fn replace_chapters(&mut self, chapters: &Rc<[Chapter]>) {
        self.chapters = Rc::clone(chapters);
        self.credits_start = credits_start_ns(chapters).or(self.credits_start);
        self.redraw = true;
    }

    fn display(&mut self, position: u64, duration: u64, has_next: bool) {
        self.redraw |= self.track_duration != duration;
        self.track_duration = duration;
        // Always restore the slider, even at the same time. GTK may have
        // moved it independently during a rejected drag.
        self.slider = Some(seek_scale::value(position, duration));
        self.wanted.elapsed = position / SECOND;
        self.set_end(position, duration);
        self.refresh_actions(position, Some(duration), has_next);
    }

    fn set_end(&mut self, position: u64, duration: u64) {
        let time = if self.remaining {
            duration.saturating_sub(position)
        } else {
            duration
        };
        self.wanted.end = EndLabel {
            seconds: time / SECOND,
            remaining: self.remaining,
        };
    }

    fn refresh_actions(&mut self, position: u64, duration: Option<u64>, has_next: bool) {
        (self.wanted.intro, self.wanted.next) = self.actions(position, duration, has_next);
    }

    // Commit one property before calling GTK. A callback may change any of
    // the others, including replacing the video altogether.
    fn next_change(&mut self) -> Option<Change> {
        if std::mem::take(&mut self.redraw) {
            return Some(Change::Chapters);
        }
        if let Some(value) = self.slider.take() {
            return Some(Change::Slider(value));
        }
        if self.shown.elapsed != self.wanted.elapsed {
            self.shown.elapsed = self.wanted.elapsed;
            return Some(Change::Elapsed(self.shown.elapsed));
        }
        if self.shown.end != self.wanted.end {
            self.shown.end = self.wanted.end;
            return Some(Change::End(self.shown.end));
        }
        if self.shown.intro != self.wanted.intro {
            self.shown.intro = self.wanted.intro;
            return Some(Change::Intro(self.shown.intro));
        }
        if self.shown.next != self.wanted.next {
            self.shown.next = self.wanted.next;
            return Some(Change::Next(self.shown.next));
        }
        None
    }

    fn skipping_to(&mut self, target: u64) {
        self.skip_pending_until = Some(target);
        self.wanted.intro = false;
    }

    fn cancel_skip(&mut self) {
        self.skip_pending_until = None;
    }

    fn preview_title(&self, position: u64, duration: u64) -> Option<&str> {
        title_at(&self.chapters, position, duration)
    }

    fn skip_target(
        &self,
        duration: Option<u64>,
        position: impl FnOnce() -> Option<u64>,
    ) -> Option<u64> {
        if self.skip_pending_until.is_some() {
            return None;
        }
        match cue_at(&self.chapters, position()?, duration)? {
            Cue::Intro { end_ns } => Some(end_ns),
            Cue::Credits => None,
        }
    }

    fn actions(&mut self, position: u64, duration: Option<u64>, has_next: bool) -> (bool, bool) {
        if self
            .skip_pending_until
            .is_some_and(|target| position >= target)
        {
            self.cancel_skip();
        }
        let (intro, next) = chapter_cta_state(&self.chapters, position, duration, has_next);
        (intro && self.skip_pending_until.is_none(), next)
    }
}

fn chapter_cta_state(
    chapters: &[Chapter],
    position: u64,
    duration: Option<u64>,
    has_next: bool,
) -> (bool, bool) {
    match cue_at(chapters, position, duration) {
        Some(Cue::Intro { .. }) => (true, false),
        Some(Cue::Credits) => (false, has_next),
        None => (false, false),
    }
}

/// The scale, times, chapters and chapter buttons share one timeline.
pub(super) struct SeekWidgets {
    /// The slider above the painted track.
    pub(super) row: gtk::Overlay,
    pub(super) scale: gtk::Scale,
    pub(super) times: gtk::Box,
    position: gtk::Label,
    pub(super) end: gtk::Button,
    pub(super) preview: Rc<SeekPreview>,
    pub(super) way_back: Rc<WayBack>,
    pub(super) video: gtk::Overlay,
    pub(super) picture: gtk::Picture,
    timeline: RefCell<Timeline>,
    /// Changing the slider for playback must never submit a seek.
    pub(super) updating: Cell<bool>,
    pub(super) track: SeekTrack,
    buttons: gtk::Box,
    skip_action: gio::SimpleAction,
    skip_intro: gtk::Button,
    next_episode: gtk::Button,
}

impl SeekWidgets {
    pub(super) fn new(
        video: &gtk::Overlay,
        picture: &gtk::Picture,
        remaining: bool,
        skip_action: &gio::SimpleAction,
        return_action: &gio::SimpleAction,
    ) -> Rc<Self> {
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, STEPS, 1.0);
        scale.set_hexpand(true);
        scale.set_draw_value(false);
        scale.add_css_class("highlighted");
        scale.add_css_class("overlaid");
        scale.add_css_class("seek");
        let track = SeekTrack::new(&scale);
        let row = gtk::Overlay::new();
        row.set_hexpand(true);
        row.set_child(Some(&track));
        row.add_overlay(&scale);
        row.set_measure_overlay(&scale, true);
        scale.update_property(&[gtk::accessible::Property::Label("Playback Position")]);
        let times = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        times.set_margin_bottom(3);
        let position = gtk::Label::new(Some("0:00"));
        position.set_halign(gtk::Align::Start);
        position.set_hexpand(true);
        position.add_css_class("caption-heading");
        position.add_css_class("numeric");
        position.add_css_class("timestamp");
        position.add_css_class("overlaid");
        times.append(&position);
        let end = gtk::Button::with_label("0:00");
        end.set_has_frame(false);
        end.add_css_class("caption-heading");
        end.add_css_class("numeric");
        end.add_css_class("timestamp");
        end.add_css_class("highlighted");
        end.add_css_class("overlaid");
        times.append(&end);
        let way_back = WayBack::new(
            &scale,
            [position.clone().upcast(), end.clone().upcast()],
            return_action,
        );
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let skip_intro = chapter_button("Skip Intro", Command::SkipIntro);
        buttons.append(&skip_intro);
        let next_episode = chapter_button("Next Episode", Command::NextEpisode);
        buttons.append(&next_episode);
        Rc::new(Self {
            row,
            scale,
            times,
            position,
            end,
            preview: SeekPreview::new(),
            way_back,
            video: video.clone(),
            picture: picture.clone(),
            timeline: RefCell::new(Timeline {
                remaining,
                ..Timeline::default()
            }),
            updating: Cell::new(false),
            track,
            buttons,
            skip_action: skip_action.clone(),
            skip_intro,
            next_episode,
        })
    }

    pub(super) fn attach_buttons(&self, video: &gtk::Overlay, title: &gtk::Box, seek: &gtk::Box) {
        // The menu remains usable even when the whole row is hidden.
        self.skip_action
            .bind_property("enabled", &self.skip_intro, "visible")
            .sync_create()
            .build();
        attach_above_rows(video, &self.buttons, title, seek);
    }

    fn render(&self, update: impl FnOnce(&mut Timeline)) {
        update(&mut self.timeline.borrow_mut());
        loop {
            let Some(change) = self.timeline.borrow_mut().next_change() else {
                break;
            };
            match change {
                Change::Chapters => {
                    let (chapters, duration) = {
                        let timeline = self.timeline.borrow();
                        (Rc::clone(&timeline.chapters), timeline.track_duration)
                    };
                    self.track.show_chapters(&chapters, duration);
                }
                Change::Slider(value) => self.set_slider(value),
                Change::Elapsed(seconds) => self.position.set_text(&format_seconds(seconds)),
                Change::End(end) => self.end.set_label(&end.text()),
                Change::Intro(enabled) => self.skip_action.set_enabled(enabled),
                Change::Next(visible) => self.next_episode.set_visible(visible),
            }
        }
    }

    pub(super) fn set_slider(&self, value: f64) {
        let previous = self.updating.replace(true);
        self.scale.set_value(value);
        self.updating.set(previous);
    }

    pub(super) fn open_video(&self, credits_start: Option<u64>) {
        self.render(|timeline| timeline.open(credits_start));
    }

    pub(super) fn has_chapters(&self) -> bool {
        !self.timeline.borrow().chapters.is_empty()
    }

    // Stage the table with the redraw of its track. The next refresh
    // publishes it together with the actions for the new intervals.
    pub(super) fn replace(&self, chapters: &Rc<[Chapter]>) {
        self.timeline.borrow_mut().replace_chapters(chapters);
    }

    pub(super) fn credits_start(&self) -> Option<u64> {
        self.timeline.borrow().credits_start()
    }

    pub(super) fn display(&self, position: u64, duration: u64, has_next: bool) {
        self.render(|timeline| timeline.display(position, duration, has_next));
    }

    pub(super) fn show_remaining(&self, remaining: bool, position: u64, duration: u64) {
        self.render(|timeline| {
            timeline.remaining = remaining;
            timeline.set_end(position, duration);
        });
    }

    pub(super) fn title_at(&self, position: u64, duration: u64) -> Option<String> {
        let timeline = self.timeline.borrow();
        timeline
            .preview_title(position, duration)
            .map(str::to_owned)
    }

    /// The chapter before or after a position.
    pub(super) fn neighbor(&self, position: u64, forward: bool) -> Option<u64> {
        navigation_target(&self.timeline.borrow().chapters, position, forward)
    }

    pub(super) fn end_of_intro(
        &self,
        duration: Option<u64>,
        position: impl FnOnce() -> Option<u64>,
    ) -> Option<u64> {
        self.timeline.borrow().skip_target(duration, position)
    }

    /// Only an accepted seek takes the intro button away.
    pub(super) fn skipping_to(&self, target: u64) {
        self.render(|timeline| timeline.skipping_to(target));
    }

    pub(super) fn cancel_skip(&self) {
        self.timeline.borrow_mut().cancel_skip();
    }

    pub(super) fn refresh_actions(&self, position: u64, duration: Option<u64>, has_next: bool) {
        self.render(|timeline| timeline.refresh_actions(position, duration, has_next));
    }

    pub(super) fn show_buttons(&self, shown: bool) {
        self.buttons.set_visible(shown);
    }
}

fn attach_above_rows(
    overlay: &gtk::Overlay,
    actions: &gtk::Box,
    title: &gtk::Box,
    seek: &gtk::Box,
) {
    overlay.add_overlay(actions);
    let actions = actions.downgrade();
    let title = title.downgrade();
    let seek = seek.downgrade();
    overlay.connect_get_child_position(move |overlay, child| {
        if child != actions.upgrade()?.upcast_ref::<gtk::Widget>() {
            return None;
        }
        // The rows keep their allocation when the controls fade. Anchor to
        // their trailing edge so revealing the controls never moves the target.
        let row = title
            .upgrade()
            .filter(|row| row.is_visible())
            .or_else(|| seek.upgrade())?;
        let bounds = row.compute_bounds(overlay)?;
        let width = child.measure(gtk::Orientation::Horizontal, -1).1;
        let height = child.measure(gtk::Orientation::Vertical, width).1;
        let left = if row.direction() == gtk::TextDirection::Rtl {
            bounds.x().round() as i32
        } else {
            (bounds.x() + bounds.width()).round() as i32 - width
        };
        let top = bounds.y().floor() as i32 - height - 16;
        Some(gtk::gdk::Rectangle::new(left, top, width, height))
    });
}
