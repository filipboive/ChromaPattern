//! The card that asks a question about a series: which episode to continue with,
//! or whether to keep progress from another folder. Hides how the answers look
//! and that only the question on the card can be answered. The buttons own what
//! an answer runs, so dismissing the card also drops the episodes it refers to.

use std::cell::RefCell;

use gtk::prelude::*;

pub(super) struct Question<'a> {
    /// The key of the series.
    pub folder: &'a str,
    pub heading: &'a str,
    pub body: &'a str,
    /// What may help to decide.
    pub detail: &'a str,
    pub other: Answer,
    /// Stands out, and gets the focus with `focus_suggested`.
    pub suggested: Answer,
    /// The way out of Series Mode, smaller and below the others.
    pub turn_off: Option<Answer>,
}

pub(super) struct Answer {
    label: &'static str,
    /// It can fail and leave the question up, so it may run again.
    run: Box<dyn Fn()>,
}

impl Answer {
    pub(super) fn new(label: &'static str, run: impl Fn() + 'static) -> Self {
        let run = Box::new(run);
        Self { label, run }
    }
}

pub(super) struct ContinuationPrompt {
    pub(super) card: gtk::Box,
    heading: gtk::Label,
    message: gtk::Label,
    detail: gtk::Label,
    actions: gtk::Box,
    secondary: gtk::Box,
    /// The series in question.
    folder: RefCell<Option<String>>,
    /// Hidden while the question is up.
    background: gtk::Stack,
}

impl ContinuationPrompt {
    pub(super) fn new(background: &gtk::Stack) -> Self {
        // Let GTK measure the wrapped message at the card's actual width.
        // Only the text may be shortened. Keep every action in view.
        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .margin_top(48)
            .margin_bottom(8)
            .margin_start(8)
            .margin_end(8)
            .visible(false)
            .build();
        card.add_css_class("continuation");

        let heading = gtk::Label::new(None);
        heading.add_css_class("title-2");
        heading.set_ellipsize(gtk::pango::EllipsizeMode::End);
        card.append(&heading);
        let message = gtk::Label::new(None);
        message.set_max_width_chars(44);
        message.set_wrap(true);
        message.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        message.set_justify(gtk::Justification::Center);
        message.set_lines(3);
        message.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        card.append(&message);
        let detail = gtk::Label::new(None);
        detail.set_wrap(true);
        detail.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        detail.set_lines(3);
        detail.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        detail.set_justify(gtk::Justification::Center);
        detail.set_margin_top(6);
        detail.add_css_class("dimmed");
        card.append(&detail);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.add_css_class("choices");
        card.append(&actions);
        let secondary = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        secondary.set_halign(gtk::Align::Center);
        secondary.set_margin_top(6);
        card.append(&secondary);
        Self {
            card,
            heading,
            message,
            detail,
            actions,
            secondary,
            folder: RefCell::default(),
            background: background.clone(),
        }
    }

    pub(super) fn show(&self, question: Question) {
        self.folder.replace(Some(question.folder.to_owned()));
        self.heading.set_text(question.heading);
        // Pango applies the line limit per paragraph. A filename can contain
        // line breaks, so keep each text in a single paragraph.
        let line_breaks = ['\r', '\n', '\u{2028}', '\u{2029}'];
        self.detail
            .set_text(&question.detail.replace(line_breaks, " "));
        self.show_detail();
        self.message
            .set_text(&question.body.replace(line_breaks, " "));
        let other = self.button(question.other);
        other.set_can_shrink(true);
        let suggested = self.button(question.suggested);
        suggested.add_css_class("suggested-action");
        for button in [other, suggested] {
            button.set_hexpand(true);
            self.actions.append(&button);
        }
        if let Some(turn_off) = question.turn_off {
            let disable = self.button(turn_off);
            let description = "Play the selected video and turn off Series Mode for this folder";
            disable.set_tooltip_text(Some(description));
            disable.update_property(&[gtk::accessible::Property::Description(description)]);
            disable.add_css_class("flat");
            disable.add_css_class("caption");
            self.secondary.append(&disable);
        }
        self.background.set_visible(false);
        self.card.set_visible(true);
    }

    fn button(&self, answer: Answer) -> gtk::Button {
        let button = gtk::Button::with_label(answer.label);
        let card = self.card.downgrade();
        button.connect_clicked(move |button| {
            // Another question, or none, can have taken its place.
            if card.upgrade().is_some_and(|card| button.is_ancestor(&card)) {
                (answer.run)();
            }
        });
        button
    }

    /// Call it once the window has been presented.
    pub(super) fn focus_suggested(&self) {
        if let Some(button) = self.actions.last_child() {
            button.grab_focus();
        }
    }

    /// A short window has no room for it. Then the heading is hidden too.
    fn show_detail(&self) {
        let text = !self.detail.text().is_empty();
        self.detail.set_visible(text && self.heading.get_visible());
    }

    pub(super) fn asks_about(&self, folder: &str) -> bool {
        self.folder.borrow().as_deref() == Some(folder)
    }

    pub(super) fn dismiss(&self) {
        self.folder.take();
        self.card.set_visible(false);
        for group in [&self.actions, &self.secondary] {
            while let Some(child) = group.first_child() {
                group.remove(&child);
            }
        }
        self.message.set_text("");
        self.background.set_visible(true);
    }

    pub(super) fn set_layout(&self, compact: bool, width: i32, height: i32) {
        if compact {
            self.card.add_css_class("compact");
        } else {
            self.card.remove_css_class("compact");
        }
        if width < 300 {
            self.card.add_css_class("narrow");
        } else {
            self.card.remove_css_class("narrow");
        }
        let tiny = height < 180;
        if tiny {
            self.card.add_css_class("tiny");
        } else {
            self.card.remove_css_class("tiny");
        }
        self.card.set_margin_top(if tiny { 42 } else { 48 });
        self.card.set_margin_bottom(if tiny { 2 } else { 8 });
        self.secondary.set_margin_top(if tiny { 0 } else { 6 });
        let short = height < 220;
        self.heading.set_visible(!short);
        self.show_detail();
        self.message.set_lines(if short {
            1
        } else if compact {
            2
        } else {
            3
        });
    }
}
