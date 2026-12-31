// SPDX-License-Identifier: GPL-3.0-or-later

//! The seek bar with its times and the preview above it. Turns a drag into
//! seeks, and decides when playback can go on after one.

use super::{
    seek_scale::{self, Track},
    session::Session,
    timeline::SeekWidgets,
};
use crate::{chapters::Chapter, player::Player};
use adw::prelude::*;
use gstreamer as gst;
use gtk::gdk;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

const SCRUB_DELAY: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Destination {
    position: u64,
    revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scrub {
    Idle,
    Pressed,
    Held { seek: Destination, confirmed: bool },
    Released(Destination),
    Painting(Destination),
}

impl Scrub {
    fn dragging(self) -> bool {
        matches!(self, Self::Pressed | Self::Held { .. })
    }

    fn repeats(self, destination: Destination) -> bool {
        matches!(self, Self::Held { seek, .. } if seek == destination)
    }

    fn waiting_for_picture(self, revision: u64, preroll_pending: impl FnOnce() -> bool) -> bool {
        match self {
            Self::Held { seek, .. } | Self::Released(seek) => {
                seek.revision == revision && preroll_pending()
            }
            // A completion just before the deadline still needs its paint cycle.
            Self::Painting(seek) => seek.revision == revision,
            _ => false,
        }
    }

    // Release and the final SeekDone can arrive in either order.
    fn release(self) -> Self {
        match self {
            Self::Pressed => Self::Idle,
            Self::Held {
                seek,
                confirmed: true,
            } => Self::Painting(seek),
            Self::Held { seek, .. } => Self::Released(seek),
            _ => self,
        }
    }

    fn seek_done(self, position: Option<u64>) -> Self {
        match self {
            Self::Held { seek, .. } => Self::Held {
                seek,
                confirmed: position == Some(seek.position),
            },
            Self::Released(seek) if position == Some(seek.position) => Self::Painting(seek),
            Self::Painting(seek) if position != Some(seek.position) => Self::Idle,
            _ => self,
        }
    }
}

/// What a scrub drag does to playback. Non-seekable media cannot be moved, so
/// a drag there must leave playback running. An unknown seekability (no media
/// info yet) keeps the drag's usual pause-and-seek path; GstPlay decides then.
#[derive(Debug, PartialEq, Eq)]
enum ScrubAction {
    ResyncOnly,
    PauseAndSeek,
}

fn scrub_action(seekable: Option<bool>) -> ScrubAction {
    if seekable == Some(false) {
        ScrubAction::ResyncOnly
    } else {
        ScrubAction::PauseAndSeek
    }
}

/// Works directly on the player: a drag is a conversation with it about
/// seeks, landings and pictures, which nothing else needs to follow.
pub(super) struct SeekBar {
    widgets: Rc<SeekWidgets>,
    player: Player,
    preview_uri: RefCell<Option<String>>,
    session: Rc<Session>,
    has_next: Cell<bool>,
    compact: Cell<bool>,
    scrub: Cell<Scrub>,
    /// Ends a drag whose picture never comes.
    fallback: RefCell<Option<glib::SourceId>>,
}

impl SeekBar {
    pub(super) fn new(
        widgets: &Rc<SeekWidgets>,
        player: &Player,
        session: &Rc<Session>,
    ) -> Rc<Self> {
        Rc::new(Self {
            widgets: widgets.clone(),
            player: player.clone(),
            preview_uri: RefCell::default(),
            session: session.clone(),
            has_next: Cell::new(false),
            compact: Cell::new(false),
            scrub: Cell::new(Scrub::Idle),
            fallback: RefCell::new(None),
        })
    }

    pub(super) fn connect(self: &Rc<Self>) {
        // SeekDone can arrive before GTK receives the new picture. Let
        // the paintable finish updating before snapshotting that frame.
        let weak = Rc::downgrade(self);
        self.player
            .paintable()
            .connect_invalidate_contents(move |_| {
                let Some(bar) = weak.upgrade() else {
                    return;
                };
                let revision = bar.player.transport_revision();
                if let Some(capture) = bar.widgets.preview.reserve_frame(revision) {
                    let weak = weak.clone();
                    glib::idle_add_local_once(move || {
                        if let Some(bar) = weak.upgrade() {
                            bar.widgets.preview.capture_frame(&bar.player, capture);
                        }
                    });
                }
            });
        let seek = &self.widgets.scale;
        // Observe the sequence before GtkRange changes the value without
        // claiming it from the scale's own drag gesture.
        let drag = gtk::EventControllerLegacy::new();
        drag.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        drag.connect_event(move |_, event| {
            if let Some(bar) = weak.upgrade() {
                let primary = || {
                    event
                        .downcast_ref::<gdk::ButtonEvent>()
                        .is_some_and(|button| button.button() == 1)
                        || event
                            .downcast_ref::<gdk::TouchEvent>()
                            .is_some_and(|touch| touch.is_emulating_pointer())
                };
                match event.event_type() {
                    gdk::EventType::ButtonPress | gdk::EventType::TouchBegin if primary() => {
                        bar.begin();
                    }
                    gdk::EventType::ButtonRelease | gdk::EventType::TouchEnd if primary() => {
                        bar.release();
                    }
                    gdk::EventType::TouchCancel | gdk::EventType::GrabBroken => {
                        bar.cancel();
                    }
                    _ => {}
                }
            }
            glib::Propagation::Proceed
        });
        seek.add_controller(drag);
        let weak = Rc::downgrade(self);
        seek.connect_unmap(move |_| {
            if let Some(bar) = weak.upgrade() {
                bar.cancel();
            }
        });
        let weak = Rc::downgrade(self);
        seek.connect_change_value(move |_, scroll, value| {
            if let Some(bar) = weak.upgrade() {
                bar.scrub_to(scroll, value);
            }
            glib::Propagation::Proceed
        });
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            if let Some(bar) = weak.upgrade() {
                bar.hover(x, y);
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(bar) = weak.upgrade() {
                bar.clear_preview();
            }
        });
        seek.add_controller(motion);
    }

    pub(super) fn set_compact(&self, compact: bool) {
        self.compact.set(compact);
        self.widgets.way_back.set_compact(compact);
    }

    /// Shows the time left instead of the duration.
    pub(super) fn show_remaining(&self, remaining: bool) {
        let position = self.player.position().map_or(0, |time| time.nseconds());
        self.widgets
            .show_remaining(remaining, position, self.duration().unwrap_or(0));
    }

    /// A reported landing or step takes precedence over the native clock.
    /// Movement can invalidate an end position before the scale is available.
    pub(super) fn update_position(&self, reported: Option<gst::ClockTime>) {
        let Some(time) = reported.or_else(|| self.player.position()) else {
            return;
        };
        let position = time.nseconds();
        let duration = self.duration().filter(|&duration| duration != 0);
        self.session.moved_to(position, duration);
        // Until a jump lands, the clock can still tell where it began.
        if !self.player.seeking() {
            self.widgets.way_back.played(position);
        }
        let Some(duration) = duration else { return };
        self.widgets
            .display(position, duration, self.has_next.get());
    }

    fn duration(&self) -> Option<u64> {
        self.player.duration().map(|time| time.nseconds())
    }

    pub(super) fn set_chapters(&self, chapters: &Rc<[Chapter]>) {
        self.refresh_actions(Some(chapters));
    }

    pub(super) fn set_has_next(&self, has_next: bool) {
        self.has_next.set(has_next);
        if self.widgets.has_chapters() {
            self.refresh_actions(None);
        }
    }

    // A table or a series change can arrive while paused or before preroll.
    // Consult the current clock for offers without moving the scale.
    fn refresh_actions(&self, replacement: Option<&Rc<[Chapter]>>) {
        let position = self.player.position().map_or(0, |time| time.nseconds());
        let duration = self.duration();
        if let Some(chapters) = replacement {
            self.widgets.replace(chapters);
        }
        self.widgets
            .refresh_actions(position, duration, self.has_next.get());
    }

    /// Every open replaces the thumbnail source, even at the same URI.
    pub(super) fn set_video(&self, uri: Option<&str>) {
        *self.preview_uri.borrow_mut() = uri.map(str::to_owned);
        self.has_next.set(false);
        self.reset();
        self.preview_hidden(self.widgets.preview.reopen());
    }

    pub(super) fn rotated(&self) {
        self.widgets.preview.rotation_changed(&self.player);
    }

    /// Puts the slider back. GTK moves it to the dragged value after the
    /// change-value handler returns, so wait until that has happened.
    fn resync_after_drag(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(bar) = weak.upgrade() {
                bar.update_position(None);
            }
        });
    }

    fn begin(self: &Rc<Self>) {
        self.cancel();
        self.clear_preview_image();
        self.scrub.set(Scrub::Pressed);
        if let Some(origin) = self.player.seek_origin() {
            self.widgets.way_back.press(origin.nseconds());
        }
    }

    fn release(self: &Rc<Self>) {
        self.widgets.way_back.release();
        if self.fallback.borrow().is_none() {
            self.cancel();
        } else {
            self.player.settle_scrub();
            self.advance(self.scrub.get().release());
        }
    }

    pub(super) fn seek_done(self: &Rc<Self>, position: Option<u64>) {
        self.advance(self.scrub.get().seek_done(position));
    }

    fn advance(self: &Rc<Self>, next: Scrub) {
        if self.scrub.replace(next) == next {
            return;
        }
        let Scrub::Painting(seek) = next else {
            return;
        };
        if self.player.transport_revision() != seek.revision {
            return;
        }
        let weak = Rc::downgrade(self);
        // Keep the fallback armed in case the picture is unmapped or
        // another command invalidates this callback before the paint.
        self.player.after_scrub_paint(SCRUB_DELAY, move || {
            if let Some(bar) = weak.upgrade()
                && bar.scrub.get() == next
                && bar.player.transport_revision() == seek.revision
                && bar.widgets.picture.is_mapped()
            {
                bar.reset();
                bar.finish();
            }
        });
    }

    fn cancel(self: &Rc<Self>) {
        self.widgets.way_back.release();
        self.player.settle_scrub();
        if matches!(self.scrub.replace(Scrub::Idle), Scrub::Held { .. })
            && self.fallback.borrow().is_none()
        {
            // The fallback expired while the pointer was still down.
            self.finish();
        }
    }

    fn finish(&self) {
        // Automatic resume is part of this click, even if the fallback
        // runs before a slow seek has produced its first picture.
        let player = &self.player;
        let previous = player.transport_revision();
        player.finish_scrub();
        self.widgets
            .preview
            .resumed(previous, player.transport_revision());
    }

    pub(super) fn reset(&self) {
        self.scrub.set(Scrub::Idle);
        self.stop_fallback();
    }

    fn stop_fallback(&self) {
        if let Some(id) = self.fallback.borrow_mut().take() {
            id.remove();
        }
    }

    fn scrub_to(self: &Rc<Self>, scroll: gtk::ScrollType, value: f64) {
        if self.widgets.updating.get() {
            return;
        }
        let player = &self.player;
        if scrub_action(player.media_seekable()) == ScrubAction::ResyncOnly {
            // A drag cannot move non-seekable media. Put the slider back
            // once GTK has moved it.
            self.resync_after_drag();
            return;
        }
        let Some(duration) = player.duration() else {
            return;
        };
        let target = seek_scale::target(value, duration.nseconds());
        self.session.note_seek();
        self.widgets.cancel_skip();

        let scrub = self.scrub.get();
        let dragging = scroll == gtk::ScrollType::Jump && scrub.dragging();
        // The accepted seek advances the revision. Compare against the
        // previous one before sending it and remember the new one after.
        let destination = || Destination {
            position: target,
            revision: player.transport_revision(),
        };
        // Repeated values must not postpone the exact seek while the
        // pointer is stationary over an approximate preview.
        if dragging && scrub.repeats(destination()) {
            return;
        }
        self.clear_preview_image();
        let position = gst::ClockTime::from_nseconds(target);
        let origin = player.seek_origin();
        let accepted = if dragging {
            let previous = match scrub {
                Scrub::Held { seek, .. } if seek.revision == player.transport_revision() => {
                    Some(gst::ClockTime::from_nseconds(seek.position))
                }
                _ => None,
            };
            player.drag_scrub(position, previous)
        } else {
            player.scrub(position)
        };
        if !accepted {
            self.resync_after_drag();
            return;
        }
        let way_back = &self.widgets.way_back;
        if dragging {
            way_back.drag(target, duration.nseconds());
        } else if let Some(origin) = origin {
            way_back.jump(origin.nseconds(), target, duration.nseconds());
        }
        if dragging && scrub == Scrub::Pressed && !self.compact.get() {
            let chapter = self.widgets.title_at(target, duration.nseconds());
            self.widgets.preview.follow_click(
                target,
                player.transport_revision(),
                chapter.as_deref(),
            );
        }
        self.scrub.set(if dragging {
            Scrub::Held {
                seek: destination(),
                confirmed: false,
            }
        } else {
            Scrub::Idle
        });

        self.stop_fallback();
        let weak = Rc::downgrade(self);
        // Keep the ordinary 250 ms fallback. When a slow seek is still
        // preparing video, starting the clock now can skip its first frame.
        // Recheck at most three times so a lost completion cannot hang Play.
        let mut retries = 3;
        let timer = glib::timeout_add_local(SCRUB_DELAY, move || {
            let Some(bar) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            // A stationary pointer needs the exact picture even if the
            // user keeps holding the slider.
            bar.player.settle_scrub();
            let scrub = bar.scrub.get();
            if retries > 0
                && bar.player.can_resume_scrub()
                && bar.widgets.picture.is_mapped()
                && scrub.waiting_for_picture(bar.player.transport_revision(), || {
                    bar.player.scrub_preroll_pending()
                })
            {
                retries -= 1;
                return glib::ControlFlow::Continue;
            }
            bar.fallback.borrow_mut().take();
            match scrub {
                Scrub::Held { .. } => return glib::ControlFlow::Break,
                Scrub::Pressed => {}
                _ => bar.scrub.set(Scrub::Idle),
            }
            bar.finish();
            glib::ControlFlow::Break
        });
        *self.fallback.borrow_mut() = Some(timer);
    }

    fn hover(&self, x: f64, y: f64) {
        let seek = &self.widgets.scale;
        let Some(duration) = self.duration() else {
            self.clear_preview();
            return;
        };
        let Some(position) = Track::read(seek).hover(x, y, seek.value(), duration) else {
            self.clear_preview();
            return;
        };
        seek.add_css_class("seek-hover");
        self.widgets.track.point_at(Some(position));
        let preview = &self.widgets.preview;
        let changed = if self.compact.get() {
            preview.update(x, position, None, None)
        } else {
            let click = preview.clicked_position(x, self.player.transport_revision());
            let position = click.unwrap_or(position);
            let uri = if self.scrub.get().dragging() || click.is_some() {
                None
            } else {
                self.preview_uri.borrow().clone()
            };
            let chapter_title = self.widgets.title_at(position, duration);
            preview.update(x, position, chapter_title.as_deref(), uri)
        };
        if changed {
            self.widgets.video.queue_allocate();
        }
    }

    fn clear_preview_image(&self) {
        self.widgets.preview.clear_image();
    }

    pub(super) fn controls_hidden(&self) {
        self.clear_preview();
        self.widgets.way_back.controls_hidden();
    }

    pub(super) fn clear_preview(&self) {
        self.preview_hidden(self.widgets.preview.clear());
    }

    fn preview_hidden(&self, changed: bool) {
        if changed {
            self.widgets.video.queue_allocate();
        }
        self.widgets.scale.remove_css_class("seek-hover");
        self.widgets.track.point_at(None);
    }
}
