// SPDX-License-Identifier: GPL-3.0-or-later
//! The overlay above the seek track and the GTK end of the preview clock.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use adw::prelude::*;
use gstreamer as gst;
use gtk::gdk;

use super::{geometry::fit_size_inside, timeline::timestamp};
use crate::{
    player::Player,
    preview::{Capture, MAX_HEIGHT, MAX_WIDTH, Picture, PreviewFrame, Schedule},
};

pub(super) struct SeekPreview {
    pub(super) container: gtk::Box,
    pub(super) image: gtk::Picture,
    pub(super) chapter: gtk::Label,
    pub(super) timestamp: gtk::Label,
    schedule: RefCell<Schedule<gdk::MemoryTexture>>,
    alarm: Cell<Option<(Instant, glib::SourceId)>>,
}

impl SeekPreview {
    pub(super) fn new() -> Rc<Self> {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 6);
        container.add_css_class("seek-preview");
        container.set_halign(gtk::Align::Start);
        container.set_valign(gtk::Align::Start);
        container.set_can_target(false);
        container.set_focusable(false);
        container.set_visible(false);
        container.add_css_class("seek-preview-content");

        let image = gtk::Picture::new();
        // A timestamp or chapter may be wider than a portrait frame.
        image.set_halign(gtk::Align::Center);
        image.set_can_target(false);
        image.set_focusable(false);
        image.set_visible(false);
        container.append(&image);

        let chapter = gtk::Label::new(None);
        chapter.add_css_class("seek-preview-chapter");
        chapter.set_wrap(true);
        chapter.set_max_width_chars(28);
        chapter.set_lines(2);
        chapter.set_ellipsize(gtk::pango::EllipsizeMode::End);
        chapter.set_xalign(0.0);
        chapter.set_can_target(false);
        chapter.set_focusable(false);
        chapter.set_visible(false);
        container.append(&chapter);

        let timestamp = gtk::Label::new(None);
        timestamp.add_css_class("tooltip");
        timestamp.set_can_target(false);
        timestamp.set_focusable(false);
        container.append(&timestamp);

        let preview = Rc::new(Self {
            container,
            image,
            chapter,
            timestamp,
            schedule: RefCell::default(),
            alarm: Cell::default(),
        });
        let notifications = preview.schedule.borrow().notifications();
        let weak = Rc::downgrade(&preview);
        glib::MainContext::default().spawn_local(async move {
            while notifications.recv().await.is_ok() {
                let Some(preview) = weak.upgrade() else {
                    break;
                };
                let Some(frame) = preview.schedule.borrow().receive() else {
                    continue;
                };
                let id = frame.request_id;
                let image = texture(frame);
                let picture = preview.schedule.borrow_mut().decoded(id, image);
                preview.apply(picture);
            }
        });
        preview
    }

    /// Update the visible preview. Returns whether its overlay allocation changed.
    pub(super) fn update(
        self: &Rc<Self>,
        x: f64,
        position: u64,
        chapter_title: Option<&str>,
        uri: Option<String>,
    ) -> bool {
        if let Some(title) = chapter_title {
            if self.chapter.text().as_str() != title {
                self.chapter.set_text(title);
            }
            self.chapter.set_visible(true);
        } else {
            self.chapter.set_visible(false);
        }
        self.timestamp.set_text(&timestamp(position));
        let (changed, picture) = self
            .schedule
            .borrow_mut()
            .point(x, position, uri, Instant::now());
        self.apply(picture);
        if !self.container.is_visible() {
            self.container.set_visible(true);
        }
        changed
    }

    pub(super) fn attach(self: &Rc<Self>, overlay: &gtk::Overlay, seek: &gtk::Scale) {
        overlay.add_overlay(&self.container);
        overlay.set_measure_overlay(&self.container, false);
        let preview = Rc::downgrade(self);
        let seek = seek.downgrade();
        overlay.connect_get_child_position(move |overlay, child| {
            let preview = preview.upgrade()?;
            if child != preview.container.upcast_ref::<gtk::Widget>() {
                return None;
            }
            let x = preview.schedule.borrow().cursor()?;
            let seek = seek.upgrade()?;
            let track = seek.range_rect();
            let point = seek.compute_point(
                overlay,
                &gtk::graphene::Point::new(x as f32, track.y() as f32),
            )?;
            let width = preview
                .container
                .measure(gtk::Orientation::Horizontal, -1)
                .1
                .max(1);
            let height = preview
                .container
                .measure(gtk::Orientation::Vertical, -1)
                .1
                .max(1);
            let left = ((point.x() as f64 - width as f64 / 2.0).round() as i32)
                .clamp(0, (overlay.width() - width).max(0));
            let top = ((point.y() as f64 - height as f64 - 10.0).round() as i32)
                .clamp(0, (overlay.height() - height).max(0));
            Some(gtk::gdk::Rectangle::new(left, top, width, height))
        });
    }

    pub(super) fn follow_click(
        self: &Rc<Self>,
        position: u64,
        revision: u64,
        chapter: Option<&str>,
    ) {
        let x = self.schedule.borrow_mut().follow_click(position, revision);
        if let Some(x) = x {
            self.hide_image();
            self.update(x, position, chapter, None);
        }
    }

    pub(super) fn clicked_position(self: &Rc<Self>, x: f64, revision: u64) -> Option<u64> {
        let (position, picture) = self.schedule.borrow_mut().clicked_position(x, revision);
        if !matches!(picture, Picture::Keep) {
            self.apply(picture);
        }
        position
    }

    pub(super) fn resumed(&self, previous: u64, revision: u64) {
        self.schedule.borrow_mut().resumed(previous, revision);
    }

    pub(super) fn reserve_frame(&self, revision: u64) -> Option<Capture> {
        self.schedule.borrow_mut().reserve_frame(revision)
    }

    pub(super) fn capture_frame(&self, player: &Player, capture: Capture) {
        let revision = player.transport_revision();
        if self.schedule.borrow().queued_frame(revision) != Some(capture) {
            return;
        }
        let matches = player.frame_contains(gst::ClockTime::from_nseconds(capture.position));
        let stepping = !matches && player.frame_step_pending();
        let texture = matches.then(|| self.thumbnail(player)).flatten();
        let revision = player.transport_revision();
        let x = self
            .schedule
            .borrow_mut()
            .captured(capture, revision, matches, stepping);
        if let (Some(x), Some(texture)) = (x, texture) {
            self.show_image(x, &texture);
        }
    }

    fn thumbnail(&self, player: &Player) -> Option<gdk::Texture> {
        let aspect = player.video_aspect_ratio()?;
        let renderer = self.image.native()?.renderer()?;
        let (w, h) = fit_size_inside(aspect, (MAX_WIDTH, MAX_HEIGHT));
        let snapshot = gtk::Snapshot::new();
        player.paintable().snapshot(&snapshot, w as f64, h as f64);
        // Keep only a thumbnail. Retaining the render node itself can
        // pin a full-size texture or a hardware decoder buffer.
        let node = snapshot.to_node()?;
        let viewport = gtk::graphene::Rect::new(0.0, 0.0, w as f32, h as f32);
        Some(renderer.render_texture(&node, Some(&viewport)))
    }

    pub(super) fn rotation_changed(self: &Rc<Self>, player: &Player) {
        let orientation = player.rotation_override();
        let now = Instant::now();
        let picture = self.schedule.borrow_mut().rotate(orientation, now);
        self.apply(picture);
        if let Some(capture) = self.reserve_frame(player.transport_revision()) {
            self.capture_frame(player, capture);
        }
    }

    pub(super) fn clear_image(self: &Rc<Self>) {
        let picture = self.schedule.borrow_mut().clear_image();
        self.apply(picture);
    }

    pub(super) fn clear(self: &Rc<Self>) -> bool {
        let changed = self.schedule.borrow_mut().leave();
        self.apply(Picture::Hide);
        self.container.set_visible(false);
        changed
    }

    pub(super) fn reopen(self: &Rc<Self>) -> bool {
        let changed = self.schedule.borrow_mut().reopen();
        self.apply(Picture::Hide);
        self.container.set_visible(false);
        changed
    }

    fn apply(self: &Rc<Self>, picture: Picture<gdk::MemoryTexture>) {
        self.arm();
        match picture {
            Picture::Keep => {}
            Picture::Hide => self.hide_image(),
            Picture::Show(x, image) => self.show_image(x, &image),
        }
    }

    fn hide_image(&self) {
        self.image.set_visible(false);
        self.image.set_paintable(None::<&gdk::Paintable>);
    }

    pub(super) fn show_image(&self, x: f64, texture: &impl IsA<gdk::Texture>) {
        self.schedule.borrow_mut().displayed(x, Instant::now());
        // A low-resolution source can negotiate a smaller texture. Keep
        // its preview readable without upscaling the cached pixels.
        let aspect = f64::from(texture.width()) / f64::from(texture.height());
        let (width, height) = fit_size_inside(aspect, (MAX_WIDTH, MAX_HEIGHT));
        self.image.set_size_request(width, height);
        self.image.set_paintable(Some(texture.as_ref()));
        self.image.set_visible(true);
    }

    // Motion can replace a pending sample many times before the same tick.
    // Keep that source. A wakeup never captures a request or a target.
    fn arm(self: &Rc<Self>) {
        let deadline = self.schedule.borrow().deadline();
        if let Some((at, timer)) = self.alarm.take() {
            if deadline == Some(at) {
                self.alarm.set(Some((at, timer)));
                return;
            }
            timer.remove();
        }
        let Some(at) = deadline else { return };
        let wait = at.saturating_duration_since(Instant::now());
        // GLib uses whole milliseconds. Round up to avoid an early tick.
        let delay = Duration::from_millis(wait.as_nanos().div_ceil(1_000_000) as u64);
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(delay, move || {
            if let Some(preview) = weak.upgrade() {
                preview.alarm.take();
                let picture = preview.schedule.borrow_mut().wake(Instant::now());
                preview.apply(picture);
            }
        });
        self.alarm.set(Some((at, timer)));
    }
}

impl Drop for SeekPreview {
    fn drop(&mut self) {
        if let Some((_, timer)) = self.alarm.take() {
            timer.remove();
        }
    }
}

fn texture(frame: PreviewFrame) -> gdk::MemoryTexture {
    let bytes = glib::Bytes::from_owned(frame.rgba);
    gdk::MemoryTexture::new(
        frame.width as i32,
        frame.height as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        frame.width as usize * 4,
    )
}
