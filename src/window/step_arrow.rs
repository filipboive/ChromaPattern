//! The arrow in the corner that confirms a step to the next or previous frame.
//! The overlay controls decide how long it stays.

use std::rc::Rc;

use gtk::prelude::*;

pub(super) struct StepArrow {
    revealer: gtk::Revealer,
    icon: gtk::Image,
}

impl StepArrow {
    pub(super) fn new(video: &gtk::Overlay) -> Rc<Self> {
        let revealer = gtk::Revealer::new();
        revealer.set_halign(gtk::Align::End);
        revealer.set_valign(gtk::Align::Start);
        revealer.set_margin_top(52);
        revealer.set_margin_end(12);
        revealer.set_transition_type(gtk::RevealerTransitionType::Crossfade);
        revealer.set_transition_duration(160);
        let icon = gtk::Image::from_icon_name("media-skip-forward-symbolic");
        icon.set_pixel_size(18);
        icon.add_css_class("frame-step-icon");
        revealer.set_child(Some(&icon));
        video.add_overlay(&revealer);
        Rc::new(Self { revealer, icon })
    }

    pub(super) fn show(&self, step: Option<bool>) {
        if let Some(forward) = step {
            self.icon.set_icon_name(Some(if forward {
                "media-skip-forward-symbolic"
            } else {
                "media-skip-backward-symbolic"
            }));
        }
        self.revealer.set_reveal_child(step.is_some());
    }
}
