//! The report from the previous run stays local. Only an explicit copy
//! puts the edited text on the clipboard.
use std::cell::OnceCell;

use adw::prelude::*;

use super::{Command, Ui, WINDOWS, Window, plain_toast};
use crate::crash;

thread_local! {
    static NOTICE: OnceCell<glib::WeakRef<adw::Toast>> = const { OnceCell::new() };
}

/// The first window and the background read can finish in either order.
pub(super) fn on_map(ui: &Ui) {
    let available = crash::latest().is_some();
    ui.actions.get(Command::CrashDetails).set_enabled(available);
    if available {
        offer_review(ui);
    }
}

pub(crate) fn refresh_crash_details() {
    let available = crash::latest().is_some();
    let windows = WINDOWS.with_borrow(Clone::clone);
    for inner in &windows {
        let ui = &inner.ui;
        ui.actions.get(Command::CrashDetails).set_enabled(available);
        if !available
            && let Some(dialog) = ui.root.visible_dialog()
            && dialog.widget_name() == "crash-details"
        {
            dialog.close();
        }
    }
    if available {
        if let Some(inner) = windows
            .iter()
            .filter(|inner| inner.ui.root.is_mapped())
            .max_by_key(|inner| inner.ui.root.is_active())
        {
            offer_review(&inner.ui);
        }
    } else if let Some(toast) = NOTICE.with(|n| n.get().and_then(glib::WeakRef::upgrade)) {
        toast.dismiss();
    }
}

fn offer_review(ui: &Ui) {
    let toast = plain_toast("Chroma Pattern closed unexpectedly last time");
    if NOTICE.with(|n| n.set(toast.downgrade()).is_err()) {
        return;
    }
    toast.set_button_label(Some("Review"));
    toast.set_action_name(Some(Command::CrashDetails.detailed()));
    toast.set_timeout(8);
    ui.notices.add_toast(toast);
}

pub(super) fn review(window: &Window) {
    let Some(report) = crash::latest() else {
        return;
    };
    let editor = gtk::TextView::builder()
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(10)
        .right_margin(10)
        .top_margin(10)
        .bottom_margin(10)
        .build();
    editor.update_property(&[gtk::accessible::Property::Label("Edit crash details")]);
    let buffer = editor.buffer();
    buffer.set_text(&report);
    buffer.place_cursor(&buffer.start_iter());
    let preview = gtk::ScrolledWindow::builder()
        .has_frame(true)
        .min_content_height(200)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&editor)
        .build();

    let dialog = adw::AlertDialog::builder()
        .heading("Crash Details")
        .body("This report may contain file paths and other private information. Remove anything you don’t want to share. Edits affect only the copy.")
        .extra_child(&preview)
        .build();
    dialog.set_widget_name("crash-details");
    dialog.add_response("discard", "Discard Report");
    dialog.add_response("close", "Close");
    dialog.add_response("copy", "Copy Crash Details");
    dialog.set_close_response("close");
    dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
    dialog.set_response_appearance("copy", adw::ResponseAppearance::Suggested);
    let weak = window.downgrade();
    dialog.connect_response(None, move |_, response| {
        let Some(window) = weak.upgrade() else { return };
        let ui = &window.0.ui;
        if !ui.actions.get(Command::CrashDetails).is_enabled() {
            return;
        }
        match response {
            "copy" => {
                let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
                ui.root.clipboard().set_text(&text);
                ui.notices.toast("Crash details copied");
            }
            "discard" => {
                crash::dismiss();
                refresh_crash_details();
            }
            _ => {}
        }
    });
    dialog.present(Some(&window.0.ui.root));
}
