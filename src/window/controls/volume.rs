//! GTK input and focus transfer for the volume button and its slider.
//! The controls share the slider's lifetime and deadlines with the overlay.

use std::{cell::Cell, rc::Rc};

use adw::prelude::*;
use gtk::{gdk, graphene};

use super::{Controls, Interaction, VOLUME_STEP};

pub(in crate::window) struct VolumeControls {
    widget: gtk::Overlay,
    button: gtk::ToggleButton,
    scale: gtk::Scale,
    popover: gtk::Popover,
    inline: gtk::Box,
    button_motion: gtk::EventControllerMotion,
    popup_motion: gtk::EventControllerMotion,
    syncing: Cell<bool>,
}

impl VolumeControls {
    pub(in crate::window) fn new() -> Rc<Self> {
        let widget = gtk::Overlay::new();
        let inline = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let button = gtk::ToggleButton::builder()
            .icon_name("audio-volume-high-symbolic")
            .tooltip_text("Mute")
            .build();
        for class in ["circular", "highlighted", "overlaid", "volume-button"] {
            button.add_css_class(class);
        }
        button.update_property(&[gtk::accessible::Property::Label("Mute")]);
        inline.append(&button);

        let adjustment = gtk::Adjustment::new(1.0, 0.0, 1.0, VOLUME_STEP, 0.1, 0.0);
        let scale = gtk::Scale::new(gtk::Orientation::Horizontal, Some(&adjustment));
        scale.set_draw_value(false);
        scale.set_width_request(112);
        scale.add_css_class("overlaid");
        scale.update_property(&[gtk::accessible::Property::Label("Volume")]);
        inline.append(&scale);
        widget.set_child(Some(&inline));

        // GTK asks the compositor to flip a below-button popup above its
        // anchor if the display boundary leaves too little room below.
        let popover = gtk::Popover::builder()
            .position(gtk::PositionType::Bottom)
            .halign(gtk::Align::End)
            .autohide(false)
            .width_request(176)
            .build();
        widget.add_overlay(&popover);
        widget.set_measure_overlay(&popover, false);

        let button_motion = gtk::EventControllerMotion::new();
        button.add_controller(button_motion.clone());
        let popup_motion = gtk::EventControllerMotion::new();
        popover.add_controller(popup_motion.clone());

        Rc::new(Self {
            widget,
            button,
            scale,
            popover,
            inline,
            button_motion,
            popup_motion,
            syncing: Cell::new(false),
        })
    }

    pub(in crate::window) fn widget(&self) -> &gtk::Overlay {
        &self.widget
    }

    /// Capture the new focus target before closing the popup. Focus can
    /// return to it once the controls have moved to their new parents.
    pub(super) fn set_compact(&self, compact: bool) -> Option<&gtk::Widget> {
        let slider_focused = self.scale.has_focus();
        let focus = if slider_focused && !compact {
            Some(self.scale.upcast_ref())
        } else if slider_focused || self.button.has_focus() {
            Some(self.button.upcast_ref())
        } else {
            None
        };
        self.dismiss();
        if compact {
            self.inline.remove(&self.scale);
            self.scale.remove_css_class("overlaid");
            self.popover.set_child(Some(&self.scale));
        } else {
            self.popover.set_child(None::<&gtk::Widget>);
            self.scale.add_css_class("overlaid");
            self.inline.append(&self.scale);
        }
        focus
    }

    pub(in crate::window) fn sync(&self, volume: f64) {
        let muted = volume == 0.0;
        self.syncing.set(true);
        self.scale.set_value(volume);
        self.button.set_active(muted);
        self.syncing.set(false);
        self.button
            .set_tooltip_text(Some(if muted { "Unmute" } else { "Mute" }));
        let icon = if muted {
            "audio-volume-muted-symbolic"
        } else if volume > 0.7 {
            "audio-volume-high-symbolic"
        } else if volume > 0.3 {
            "audio-volume-medium-symbolic"
        } else {
            "audio-volume-low-symbolic"
        };
        if self.button.icon_name().as_deref() != Some(icon) {
            self.button.set_icon_name(icon);
        }
    }

    pub(in crate::window) fn toggle_mute(&self) {
        self.button.set_active(!self.button.is_active());
    }

    pub(super) fn popup_is_open(&self) -> bool {
        self.popover.is_mapped()
    }

    fn outside(&self, surface: Option<gdk::Surface>, root: &gtk::Widget, x: f64, y: f64) -> bool {
        let point = graphene::Point::new(x as f32, y as f32);
        let on_button = || {
            self.button
                .compute_bounds(root)
                .is_some_and(|bounds| bounds.contains_point(&point))
        };
        self.popover.is_mapped() && surface != self.popover.surface() && !on_button()
    }

    pub(super) fn in_use(&self) -> bool {
        self.button_motion.contains_pointer()
            || self.popup_motion.contains_pointer()
            || (self.focus_is_visible() && (self.button.has_focus() || self.scale.has_focus()))
    }

    fn focus_is_visible(&self) -> bool {
        self.button
            .root()
            .and_downcast::<gtk::Window>()
            .is_some_and(|window| window.gets_focus_visible())
    }

    pub(super) fn show_popup(&self) -> bool {
        // Revealing the controls can itself change the layout or surface.
        if !self.button.is_mapped() {
            return false;
        }
        if !self.popover.is_visible() {
            self.popover.popup();
        }
        self.popover.is_mapped()
    }

    pub(in crate::window) fn dismiss(&self) {
        if self.popover.is_visible() {
            if self.scale.has_focus() {
                self.button.grab_focus();
            }
            self.popover.popdown();
        }
    }
}

impl Controls {
    pub(in crate::window) fn open_volume(self: &Rc<Self>) {
        if self.is_compact() && self.volume.button.is_mapped() {
            self.widgets.menu_button.set_active(false);
            if self.request_volume(true) {
                self.volume.scale.grab_focus();
            }
        }
    }

    fn request_volume(self: &Rc<Self>, from_menu: bool) -> bool {
        if !self.volume.button.is_mapped() {
            return false;
        }
        self.update(|ui, now| ui.open_volume(from_menu, now));
        self.volume.popup_is_open()
    }

    pub(in crate::window) fn dismiss_volume(self: &Rc<Self>) {
        self.update(Interaction::dismiss_volume);
    }

    pub(in crate::window) fn pressed_outside_volume(
        self: &Rc<Self>,
        surface: Option<gdk::Surface>,
        x: f64,
        y: f64,
    ) {
        if self.volume.outside(surface, self.root.upcast_ref(), x, y) {
            self.dismiss_volume();
        }
    }

    pub(super) fn connect_volume(self: &Rc<Self>) {
        let volume = &self.volume;
        let weak = Rc::downgrade(self);
        volume.button.connect_toggled(move |_| {
            if let Some(controls) = weak.upgrade()
                && !controls.volume.syncing.get()
                && let Some(player) = controls.player()
            {
                player.toggle_mute();
                controls.reveal();
            }
        });
        let weak = Rc::downgrade(self);
        volume.scale.connect_value_changed(move |scale| {
            if let Some(controls) = weak.upgrade()
                && !controls.volume.syncing.get()
                && let Some(player) = controls.player()
            {
                player.set_volume(scale.value());
            }
        });
        let scroll = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::DISCRETE,
        );
        let weak = Rc::downgrade(self);
        scroll.connect_scroll(move |_, _, dy| {
            if dy == 0.0 {
                return glib::Propagation::Proceed;
            }
            if let Some(controls) = weak.upgrade()
                && let Some(player) = controls.player()
            {
                player.adjust_volume(-dy * VOLUME_STEP);
                controls.reveal();
            }
            glib::Propagation::Stop
        });
        volume.button.add_controller(scroll);

        let weak = Rc::downgrade(self);
        volume.button_motion.connect_enter(move |controller, _, _| {
            if !controller
                .current_event_device()
                .is_some_and(|device| device.source() == gdk::InputSource::Touchscreen)
                && let Some(controls) = weak.upgrade()
            {
                controls.request_volume(false);
            }
        });
        let weak = Rc::downgrade(self);
        volume.popup_motion.connect_enter(move |_, _, _| {
            if let Some(controls) = weak.upgrade() {
                controls.update(|ui, _| ui.enter_volume());
            }
        });
        for motion in [&volume.button_motion, &volume.popup_motion] {
            let weak = Rc::downgrade(self);
            motion.connect_leave(move |_| {
                if let Some(controls) = weak.upgrade() {
                    controls.update(Interaction::leave_volume);
                }
            });
        }

        let weak = Rc::downgrade(self);
        volume.button.connect_has_focus_notify(move |button| {
            if let Some(controls) = weak.upgrade() {
                if button.has_focus() && controls.volume.focus_is_visible() {
                    // Dismissal hands focus back before popping down.
                    if !controls.volume.popover.is_visible() {
                        controls.request_volume(false);
                    }
                } else {
                    controls.update(Interaction::leave_volume);
                }
            }
        });
        let weak = Rc::downgrade(self);
        volume.scale.connect_has_focus_notify(move |scale| {
            if !scale.has_focus()
                && let Some(controls) = weak.upgrade()
            {
                controls.update(Interaction::leave_volume);
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if key == gdk::Key::Tab
                && (modifiers & gtk::accelerator_get_default_mod_mask()).is_empty()
                && let Some(controls) = weak.upgrade()
                && controls.request_volume(false)
                && controls.volume.scale.grab_focus()
            {
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        volume.button.add_controller(keys);

        let drag = gtk::EventControllerLegacy::new();
        drag.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        drag.connect_event(move |_, event| {
            if let Some(controls) = weak.upgrade() {
                match event.event_type() {
                    gdk::EventType::ButtonPress | gdk::EventType::TouchBegin => {
                        controls.update(|ui, now| ui.adjust_volume(true, now));
                    }
                    gdk::EventType::ButtonRelease
                    | gdk::EventType::TouchEnd
                    | gdk::EventType::TouchCancel
                    | gdk::EventType::GrabBroken => {
                        controls.update(|ui, now| ui.adjust_volume(false, now));
                    }
                    _ => {}
                }
            }
            glib::Propagation::Proceed
        });
        volume.scale.add_controller(drag);
        let weak = Rc::downgrade(self);
        volume.scale.connect_unmap(move |_| {
            if let Some(controls) = weak.upgrade() {
                controls.update(Interaction::slider_unmapped);
            }
        });
        let weak = Rc::downgrade(self);
        volume.popover.connect_closed(move |_| {
            if let Some(controls) = weak.upgrade() {
                controls.update(Interaction::popup_closed);
            }
        });
    }
}
