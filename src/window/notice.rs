//! What the window says in passing: toasts, the offer to undo a change and
//! short notes above the video. Hides how one message makes room for another.
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    io,
    rc::Rc,
    time::Duration,
};

use adw::prelude::*;

use crate::state_file::Repair;

thread_local! {
    static UNREADABLE_FILES: RefCell<HashSet<&'static str>> = RefCell::default();
}

// AdwToast titles are Pango markup unless disabled. Callers interpolate file
// names and error text, so the title is always plain text.
pub(super) fn plain_toast(text: &str) -> adw::Toast {
    adw::Toast::builder().title(text).use_markup(false).build()
}

fn plain_dialog(heading: &str, body: &str) -> adw::AlertDialog {
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .body_use_markup(false)
        .build();
    dialog.add_response("close", "Close");
    dialog
}

fn present_dialog(dialog: &adw::AlertDialog, toasts: &glib::WeakRef<adw::ToastOverlay>) {
    if let Some(root) = toasts.upgrade().and_then(|toasts| toasts.root()) {
        dialog.present(Some(&root));
    }
}

/// Another process can hold the lock for a while, so this does not wait on the
/// GTK thread.
async fn repair_settings(
    toasts: glib::WeakRef<adw::ToastOverlay>,
    file: &'static str,
    repair: fn() -> io::Result<Option<Repair>>,
) {
    let result = gio::spawn_blocking(repair)
        .await
        .unwrap_or_else(|_| Err(io::Error::other("the repair stopped")));
    // Whatever came of it, a file that cannot be read from now on is news.
    UNREADABLE_FILES.with_borrow_mut(|shown| shown.remove(file));
    let cause = result.as_ref().err();
    let cause = cause.map_or_else(String::new, |error| format!(": {error}"));
    let (heading, body) = match result {
        Ok(Some(Repair { kept, nothing_left })) => {
            let outcome = if nothing_left {
                "Nothing in the file could be read, so these settings start again from their defaults."
            } else {
                "The settings that could still be read were kept. The others are back at their defaults."
            };
            let kept = kept.display();
            let body =
                format!("{outcome} Changes are saved again.\n\nThe damaged file is now\n{kept}");
            ("Settings Repaired", body)
        }
        Ok(None) => (
            "Nothing to Repair",
            "The file is no longer damaged, so Chroma Pattern left it unchanged.".to_owned(),
        ),
        Err(error) => (
            "Could Not Repair the Settings",
            format!(
                "The damaged file is still in its place. Chroma Pattern offers the repair again \
                 when you open the next video.\n\n{error}"
            ),
        ),
    };
    // Without the body, because the log carries no paths.
    eprintln!("{file}: {heading}{cause}");
    present_dialog(&plain_dialog(heading, &body), &toasts);
}

pub(super) struct Notices {
    toasts: adw::ToastOverlay,
    undo: RefCell<Option<adw::Toast>>,
    video: gtk::Overlay,
    note: gtk::Revealer,
    note_text: gtk::Label,
    note_timer: Cell<Option<glib::SourceId>>,
    /// Fills the place of the short notes while there is none.
    lasting: Cell<Option<&'static str>>,
}

impl Notices {
    pub(super) fn new(video: &gtk::Overlay, header: &gtk::WindowHandle) -> Rc<Self> {
        let note_text = gtk::Label::builder()
            .css_classes(["video-notice"])
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        Rc::new(Self {
            toasts: adw::ToastOverlay::new(),
            undo: RefCell::default(),
            video: video.clone(),
            note: attach_note(video, header, &note_text),
            note_text,
            note_timer: Cell::new(None),
            lasting: Cell::new(None),
        })
    }

    /// Toasts belong at the lower edge of their overlay, where a video has its
    /// controls. So give them one of their own at the top, no larger than they
    /// are, below the header and a note that is shown there. If they would cover
    /// an open panel, they move aside as far as needed, or to the lower edge if
    /// there is no room beside it.
    pub(super) fn attach_toasts(
        &self,
        window: &gtk::Overlay,
        header: &gtk::WindowHandle,
        panel: &gtk::Widget,
    ) {
        window.add_overlay(&self.toasts);
        let layer = self.toasts.downgrade();
        let (header, note) = (header.downgrade(), self.note.downgrade());
        let panel = panel.downgrade();
        window.connect_get_child_position(move |window, child| {
            if child != layer.upgrade()?.upcast_ref::<gtk::Widget>() {
                return None;
            }
            let note = note.upgrade()?;
            let shown = note.is_mapped() && note.reveals_child();
            let top = header.upgrade()?.height() + if shown { 6 + note.height() } else { 0 };
            let natural = child.measure(gtk::Orientation::Horizontal, -1).1;
            let width = natural.min(window.width().max(1));
            let height = child.measure(gtk::Orientation::Vertical, width).1;
            let panel = panel.upgrade().filter(|panel| panel.is_mapped());
            let panel = panel.and_then(|panel| panel.compute_bounds(window));
            let centered = (window.width() - width) / 2;
            let place = gtk::gdk::Rectangle::new(centered, top, width, height);
            let covered = panel.filter(|panel| {
                let place = gtk::graphene::Rect::new(
                    centered as f32,
                    top as f32,
                    width as f32,
                    height as f32,
                );
                panel.intersection(&place).is_some()
            });
            let Some(panel) = covered else {
                return Some(place);
            };
            let beside = panel.x() as i32 - width;
            Some(if beside >= 0 {
                gtk::gdk::Rectangle::new(beside, top, width, height)
            } else {
                gtk::gdk::Rectangle::new(centered, window.height() - height, width, height)
            })
        });
        let window = window.downgrade();
        self.note.connect_reveal_child_notify(move |_| {
            if let Some(window) = window.upgrade() {
                window.queue_allocate();
            }
        });
    }

    pub(super) fn toast(&self, text: &str) {
        self.add_toast(plain_toast(text));
    }

    pub(super) fn add_toast(&self, toast: adw::Toast) {
        // The Undo message has no timeout and would hold back the next one.
        self.dismiss_undo();
        self.toasts.add_toast(toast);
    }

    /// Reports each unreadable settings file once per session. Damage can be
    /// repaired, unlike a missing permission, so it is reported again after
    /// `repair` has run or the details were closed without it.
    pub(super) fn unreadable_settings(
        &self,
        file: &'static str,
        title: &'static str,
        error: io::Error,
        repair: fn() -> io::Result<Option<Repair>>,
    ) {
        if !UNREADABLE_FILES.with_borrow_mut(|shown| shown.insert(file)) {
            return;
        }
        eprintln!("Could not read {file}: {error}");
        let toast = plain_toast(title);
        toast.set_timeout(0);
        toast.set_button_label(Some("Details"));
        let parent = self.toasts.downgrade();
        toast.connect_button_clicked(move |_| {
            let path = crate::state_file::app_data_dir().map_or_else(
                |_| file.to_owned(),
                |dir| dir.join(file).display().to_string(),
            );
            let damaged = error.kind() == io::ErrorKind::InvalidData;
            let advice = if damaged {
                "The file is damaged. Chroma Pattern uses the settings that it can still read, but \
                 cannot save changes. Repair keeps those settings and lets you make changes \
                 again. The damaged file is kept next to it under another name."
            } else {
                "Some settings may be unavailable. Chroma Pattern left the file unchanged. \
                 Check its permissions or restore a working copy, then reopen the video."
            };
            let dialog = plain_dialog(title, &format!("{advice}\n\n{path}\n{error}"));
            if damaged {
                dialog.add_response("repair", "Repair");
                dialog.set_response_appearance("repair", adw::ResponseAppearance::Suggested);
                let parent = parent.clone();
                dialog.connect_response(Some("repair"), move |_, _| {
                    glib::spawn_future_local(repair_settings(parent.clone(), file, repair));
                });
                dialog.connect_response(Some("close"), move |_, _| {
                    UNREADABLE_FILES.with_borrow_mut(|shown| shown.remove(file));
                });
            }
            present_dialog(&dialog, &parent);
        });
        self.add_toast(toast);
    }

    /// The offer stays for this many seconds, or with 0 until there is something
    /// newer to say or its subject is no longer in view.
    pub(super) fn offer_undo(self: &Rc<Self>, text: &str, seconds: u32, undo: impl Fn() + 'static) {
        let toast = plain_toast(text);
        toast.set_timeout(seconds);
        // Another message without a timeout must not keep this one waiting.
        toast.set_priority(adw::ToastPriority::High);
        toast.set_button_label(Some("Undo"));
        let weak = Rc::downgrade(self);
        toast.connect_button_clicked(move |_| {
            if let Some(notices) = weak.upgrade() {
                // The button also dismisses the message, once it has faded out.
                notices.undo.take();
                undo();
            }
        });
        let weak = Rc::downgrade(self);
        toast.connect_dismissed(move |toast| {
            if let Some(notices) = weak.upgrade() {
                notices.undo.borrow_mut().take_if(|shown| shown == toast);
            }
        });
        self.add_toast(toast.clone());
        self.undo.replace(Some(toast));
    }

    pub(super) fn dismiss_undo(&self) {
        let toast = self.undo.take();
        if let Some(toast) = toast {
            toast.dismiss();
        }
    }

    /// Whether a widget picked in the window belongs to the Undo message.
    pub(super) fn is_undo(&self, picked: &gtk::Widget) -> bool {
        self.undo.borrow().is_some() && picked.is_ancestor(&self.toasts)
    }

    /// A short note above the video controls and subtitles.
    pub(super) fn show_note(self: &Rc<Self>, text: &str, duration: Duration) {
        // Held keys must not queue notes or repeat an accessibility announcement.
        if self.note.reveals_child() && self.note_text.text() == text {
            return;
        }
        self.cancel_note_timer();
        self.note_text.set_text(text);
        self.note.set_reveal_child(true);
        self.video
            .announce(text, gtk::AccessibleAnnouncementPriority::Low);
        let weak = Rc::downgrade(self);
        self.note_timer
            .set(Some(glib::timeout_add_local_once(duration, move || {
                if let Some(notices) = weak.upgrade() {
                    notices.note_timer.take();
                    notices.show_lasting_note();
                }
            })));
    }

    /// Ends a short note early.
    pub(super) fn dismiss_note(&self) {
        self.cancel_note_timer();
        self.show_lasting_note();
    }

    /// A note that stays for as long as it is true. Short notes go first, and
    /// it comes back after them without another announcement.
    pub(super) fn set_lasting_note(&self, text: Option<&'static str>) {
        if self.lasting.replace(text) == text {
            return;
        }
        let timer = self.note_timer.take();
        let short_note = timer.is_some();
        self.note_timer.set(timer);
        if !short_note {
            self.show_lasting_note();
        }
        if let Some(text) = text {
            self.video
                .announce(text, gtk::AccessibleAnnouncementPriority::Low);
        }
    }

    fn show_lasting_note(&self) {
        let text = self.lasting.get();
        // Leave the old words in place while they fade out.
        if let Some(text) = text {
            self.note_text.set_text(text);
        }
        self.note.set_reveal_child(text.is_some());
    }

    fn cancel_note_timer(&self) {
        if let Some(timer) = self.note_timer.take() {
            timer.remove();
        }
    }

    pub(super) fn set_compact(&self, compact: bool) {
        if compact {
            self.note_text.add_css_class("compact");
        } else {
            self.note_text.remove_css_class("compact");
        }
    }
}

fn attach_note(
    overlay: &gtk::Overlay,
    header: &gtk::WindowHandle,
    label: &gtk::Label,
) -> gtk::Revealer {
    let note = gtk::Revealer::builder()
        .can_target(false)
        .transition_type(gtk::RevealerTransitionType::Crossfade)
        .transition_duration(160)
        .child(label)
        .build();
    overlay.add_overlay(&note);
    let target = note.downgrade();
    let header = header.downgrade();
    overlay.connect_get_child_position(move |overlay, child| {
        if child != target.upgrade()?.upcast_ref::<gtk::Widget>() {
            return None;
        }
        // The header retains its allocation when faded. Keep the note
        // beneath it without enlarging the draggable or clickable area.
        let top = header.upgrade()?.height() + 6;
        let natural = child.measure(gtk::Orientation::Horizontal, -1).1;
        let width = natural.min((overlay.width() - 16).max(1));
        let height = child.measure(gtk::Orientation::Vertical, width).1;
        let left = (overlay.width() - width) / 2;
        Some(gtk::gdk::Rectangle::new(left, top, width, height))
    });
    note
}
