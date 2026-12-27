//! How buttons on top of the video look, so that they stay readable over any
//! picture and match each other.
use crate::commands::Command;
use adw::prelude::*;

pub(super) fn icon_button(icon: &str, tooltip: &str, command: Command) -> gtk::Button {
    let image = gtk::Image::from_icon_name(icon);
    let button = gtk::Button::new();
    button.set_child(Some(&image));
    button.set_tooltip_text(Some(tooltip));
    button.set_action_name(Some(command.detailed()));
    button.add_css_class("circular");
    button.add_css_class("highlighted");
    button.add_css_class("overlaid");
    button
}

pub(super) fn chapter_button(label: &str, command: Command) -> gtk::Button {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    content.append(&gtk::Label::new(Some(label)));
    content.append(&gtk::Image::from_icon_name("media-skip-forward-symbolic"));
    let button = gtk::Button::new();
    button.set_child(Some(&content));
    button.set_action_name(Some(command.detailed()));
    button.add_css_class("chapter-action");
    button.set_visible(false);
    button
}

pub(super) fn restore_button(icon: &str, label: &str) -> gtk::Button {
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    box_.set_margin_top(9);
    box_.set_margin_bottom(9);
    box_.set_margin_start(18);
    box_.set_margin_end(18);
    let image = gtk::Image::from_icon_name(icon);
    image.add_css_class("overlaid");
    box_.append(&image);
    let text = gtk::Label::new(Some(label));
    text.add_css_class("overlaid");
    box_.append(&text);
    let button = gtk::Button::new();
    button.set_child(Some(&box_));
    button.add_css_class("overlaid");
    button.add_css_class("highlighted");
    button
}
