// SPDX-License-Identifier: GPL-3.0-or-later
//! How to tell that GTK has painted a picture. GTK only says when a frame
//! starts, and says nothing at all while a window is hidden.

use gtk::prelude::*;
use std::{cell::Cell, rc::Rc, time::Duration};

/// GTK ticks precede paint. Allow a full cycle for the sink's GTK handoff,
/// then yield to paint before letting the clock or next step replace the frame.
/// Hidden or occluded windows may never receive ticks.
pub(super) fn after_picture_paint(
    picture: &gtk::Picture,
    limit: Duration,
    reveal: Duration,
    resume: impl Fn() + 'static,
) {
    let resume = Rc::new(resume);
    let tick = Rc::new(Cell::new(None::<gtk::TickCallbackId>));
    let fallback_tick = tick.clone();
    let fallback_resume = resume.clone();
    let fallback = glib::timeout_add_local_once(limit, move || {
        if let Some(tick) = fallback_tick.take() {
            tick.remove();
        }
        fallback_resume();
    });
    let fallback = Cell::new(Some(fallback));
    let frame_started = Cell::new(false);
    tick.set(Some(picture.add_tick_callback(move |_, _| {
        if !frame_started.replace(true) {
            return glib::ControlFlow::Continue;
        }
        if let Some(fallback) = fallback.take() {
            fallback.remove();
        }
        let resume = resume.clone();
        if reveal.is_zero() {
            glib::idle_add_local_once(move || resume());
        } else {
            glib::timeout_add_local_once(reveal, move || resume());
        }
        glib::ControlFlow::Break
    })));
}
