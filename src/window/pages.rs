//! Decides what fills the window: the start page, a page about a problem, or
//! the video with either its controls or the resume question over it. Callers
//! say what happened, and this keeps stacks, spinner and buttons in step.

use std::{cell::Cell, rc::Rc};

use adw::prelude::*;

use super::{buttons::restore_button, controls::Controls};
use crate::{app_info::APP_ID, commands::Command};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    /// A failed open can put the start page in place of a page about a
    /// problem. The earlier video then still `returns` if it starts playing.
    Start {
        returns: bool,
    },
    Opening,
    Video,
    MissingPlugins {
        fatal: bool,
    },
    Error,
}

impl Page {
    /// Playback can start from outside the window, behind a page that offers
    /// Try Anyway. Fatal and error pages stay.
    fn after_playing(self) -> Self {
        match self {
            Self::MissingPlugins { fatal: false } | Self::Start { returns: true } => Self::Video,
            page => page,
        }
    }

    fn after_failed_open(self) -> Self {
        match self {
            Self::Video => Self::Video,
            page => Self::Start {
                returns: page.after_playing() == Self::Video,
            },
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::Start { .. } | Self::Video => "open",
            Self::Opening => "loading",
            Self::MissingPlugins { .. } => "missing",
            Self::Error => "error",
        }
    }
}

/// What lies over the video. It can change while a page hides the video.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Front {
    Controls,
    /// Opening at a saved position. The question waits for the first picture.
    Nothing,
    ResumeQuestion,
}

pub(super) struct Pages {
    stack: gtk::Stack,
    placeholder: gtk::Stack,
    error: adw::StatusPage,
    missing: adw::StatusPage,
    resume_question: gtk::Box,
    controls: Rc<Controls>,
    screenshot: gio::SimpleAction,
    page: Cell<Page>,
}

impl Pages {
    pub(super) fn new(
        screenshot: &gio::SimpleAction,
        menu_button: &gtk::MenuButton,
        controls: &Rc<Controls>,
    ) -> Self {
        let stack = gtk::Stack::new();
        stack.set_hhomogeneous(false);
        stack.set_vhomogeneous(false);
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);

        let placeholder = gtk::Stack::new();
        placeholder.set_hhomogeneous(false);
        placeholder.set_vhomogeneous(false);
        let start = adw::StatusPage::builder()
            .icon_name(APP_ID)
            .title("Watch Videos")
            .description("Drag and drop videos here")
            .build();
        let open = gtk::Button::with_label("Open…");
        open.add_css_class("pill");
        open.add_css_class("suggested-action");
        open.set_action_name(Some(Command::OpenVideo.detailed()));
        start.set_child(Some(&open));
        placeholder.add_named(&start, Some("open"));
        let loading = gtk::Spinner::builder()
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .width_request(32)
            .height_request(32)
            .spinning(true)
            .build();
        loading.update_property(&[gtk::accessible::Property::Label("Opening video")]);
        placeholder.add_named(&loading, Some("loading"));
        let error = adw::StatusPage::builder()
            .icon_name("dialog-error-symbolic")
            .title("Unable to Play Video")
            .build();
        placeholder.add_named(&error, Some("error"));
        let missing = adw::StatusPage::builder()
            .icon_name("puzzle-piece")
            .title("Missing Plugin")
            .build();
        placeholder.add_named(&missing, Some("missing"));

        let header = adw::HeaderBar::new();
        header.pack_end(menu_button);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&placeholder));
        stack.add_named(&view, Some("placeholder"));

        let resume_question = gtk::Box::new(gtk::Orientation::Horizontal, 24);
        resume_question.set_halign(gtk::Align::Center);
        resume_question.set_valign(gtk::Align::Center);
        resume_question.set_margin_bottom(90);
        resume_question.set_visible(false);
        for (icon, label, command) in [
            ("media-playback-start-symbolic", "Resume", Command::Resume),
            (
                "arrow-circular-top-right",
                "Start Again",
                Command::PlayAgain,
            ),
        ] {
            let button = restore_button(icon, label);
            button.set_action_name(Some(command.detailed()));
            resume_question.append(&button);
        }

        Self {
            stack,
            placeholder,
            error,
            missing,
            resume_question,
            controls: controls.clone(),
            screenshot: screenshot.clone(),
            page: Cell::new(Page::Start { returns: false }),
        }
    }

    /// The widget that shows the pages, with `video` as one of them.
    pub(super) fn with_video(&self, video: &gtk::Overlay) -> &gtk::Stack {
        self.stack.add_named(video, Some("video"));
        &self.stack
    }

    pub(super) fn add_resume_question(&self, video: &gtk::Overlay) {
        video.add_overlay(&self.resume_question);
    }

    /// What a question about the whole window has to hide while it is up.
    pub(super) fn background(&self) -> &gtk::Stack {
        &self.placeholder
    }

    pub(super) fn video_shown(&self) -> bool {
        self.page.get() == Page::Video
    }

    pub(super) fn asks_to_resume(&self) -> bool {
        self.resume_question.is_visible()
    }

    /// Nothing has appeared for a while after a video was asked for.
    pub(super) fn still_opening(&self) {
        if matches!(self.page.get(), Page::Start { .. }) {
            self.show(Page::Opening);
        }
    }

    pub(super) fn open_failed(&self) {
        self.show(self.page.get().after_failed_open());
    }

    pub(super) fn open_video(&self, ask_to_resume: bool) {
        // In an existing window a crossfade from the placeholder would
        // conceal the opening frames of a quickly prepared video.
        self.stack
            .set_visible_child_full("video", gtk::StackTransitionType::None);
        self.show(Page::Video);
        self.set_front(if ask_to_resume {
            Front::Nothing
        } else {
            Front::Controls
        });
        self.controls.set_busy(true);
        self.screenshot.set_enabled(true);
    }

    /// Asks the question that `open_video` announced, or ends it.
    pub(super) fn settle_resume(&self, ask: bool) {
        self.set_front(if ask {
            Front::ResumeQuestion
        } else {
            Front::Controls
        });
    }

    pub(super) fn playing(&self) {
        self.set_front(Front::Controls);
        self.show(self.page.get().after_playing());
    }

    /// Shows the video in place of a page about it.
    pub(super) fn show_video(&self) {
        self.show(Page::Video);
    }

    pub(super) fn show_error(&self, title: &str, text: &str, buttons: &[gtk::Button]) {
        self.error.set_title(title);
        // AdwStatusPage descriptions are Pango markup; the text comes from the
        // media file via GStreamer, so escape it before display.
        let description = glib::markup_escape_text(text);
        self.error.set_description(Some(&description));
        self.error.set_child(Some(&button_column(buttons)));
        self.show(Page::Error);
        self.controls.set_busy(false);
        self.screenshot.set_enabled(false);
    }

    /// `text` can contain descriptions from the media file too.
    pub(super) fn show_missing_plugins(&self, text: &str, fatal: bool, buttons: &[gtk::Button]) {
        self.explain_missing_plugins(text);
        self.missing.set_child(Some(&button_column(buttons)));
        self.show(Page::MissingPlugins { fatal });
        self.controls.set_busy(false);
    }

    pub(super) fn explain_missing_plugins(&self, text: &str) {
        let description = glib::markup_escape_text(text);
        self.missing.set_description(Some(&description));
    }

    pub(super) fn set_compact(&self, compact: bool) {
        self.resume_question.set_orientation(if compact {
            gtk::Orientation::Vertical
        } else {
            gtk::Orientation::Horizontal
        });
        self.resume_question
            .set_spacing(if compact { 4 } else { 24 });
        self.resume_question
            .set_margin_bottom(if compact { 0 } else { 90 });
    }

    fn show(&self, page: Page) {
        self.page.set(page);
        self.placeholder.set_visible_child_name(page.placeholder());
        self.stack.set_visible_child_name(if page == Page::Video {
            "video"
        } else {
            "placeholder"
        });
    }

    fn set_front(&self, front: Front) {
        self.resume_question
            .set_visible(front == Front::ResumeQuestion);
        self.controls.set_shown(front == Front::Controls);
    }
}

fn button_column(buttons: &[gtk::Button]) -> gtk::Box {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
    column.set_halign(gtk::Align::Center);
    column.set_width_request(250);
    for button in buttons {
        column.append(button);
    }
    column
}
