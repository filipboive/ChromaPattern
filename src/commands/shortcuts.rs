//! The order in the dialog, including the application commands that are
//! interleaved with window commands. Install the same bindings on GTK.

use super::{AppCommand, Command, SERIES_MODE};
use adw::prelude::*;

pub(super) struct Shortcut {
    pub(super) action: &'static str,
    pub(super) title: &'static str,
    pub(super) keys: &'static [&'static str],
}

const GENERAL: &[Shortcut] = &[
    AppCommand::Shortcuts.key("Show Shortcuts", &["<Primary>question"]),
    Command::OpenVideo.key("Open Video", &["<Primary>o"]),
    Shortcut {
        action: SERIES_MODE.detailed,
        title: "Toggle Series Mode for This Folder",
        keys: &["<Primary>s"],
    },
    Command::VideoOptions.key("Video Options", &["<Shift>F10"]),
    Command::Screenshot.key("Take Screenshot", &["<Primary><Alt>s"]),
    AppCommand::NewWindow.key("New Window", &["<Primary>n"]),
    Command::CloseWindow.key("Close Window", &["<Primary>w", "q"]),
    AppCommand::Quit.key("Quit", &["<Primary>q"]),
];

const VOLUME: &[Shortcut] = &[
    Command::IncreaseVolume.key("Increase Volume", &["Up"]),
    Command::DecreaseVolume.key("Decrease Volume", &["Down"]),
    Command::ToggleMute.key("Mute/Unmute", &["m"]),
];

const VIEW: &[Shortcut] = &[
    Command::ToggleFullscreen.key("Toggle Fullscreen", &["F11", "f"]),
    Command::LeaveFullscreen.key("Exit Fullscreen", &["Escape"]),
];

const PLAYBACK: &[Shortcut] = &[
    Command::TogglePlayback.key("Play/Pause", &["p", "k"]),
    Command::Backwards.key("Go Back 5 Seconds", &["Left"]),
    Command::Forwards.key("Go Forward 5 Seconds", &["Right"]),
    Command::Backwards10.key("Go Back 10 Seconds", &["j"]),
    Command::Forwards10.key("Go Forward 10 Seconds", &["l"]),
    Command::PreviousFrame.key("Previous Frame", &["comma"]),
    Command::NextFrame.key("Next Frame", &["period"]),
    Command::PreviousChapter.key("Previous Chapter", &["<Primary>Left"]),
    Command::NextChapter.key("Next Chapter", &["<Primary>Right"]),
    Command::ReturnToSpot.key("Go Back to Where You Jumped From", &["BackSpace"]),
    Command::DecreaseRate.key("Decrease Playback Speed", &["bracketleft"]),
    Command::IncreaseRate.key("Increase Playback Speed", &["bracketright"]),
];

const SECTIONS: &[(&str, &[Shortcut])] = &[
    ("General", GENERAL),
    ("Volume", VOLUME),
    ("View", VIEW),
    ("Playback", PLAYBACK),
];

// Space can activate the focused episode checkbox. It has no dedicated
// row in the dialog.
const SPACE: Shortcut = Command::Space.key("", &["space"]);

fn bindings(prefix: &str) -> impl Iterator<Item = &'static Shortcut> {
    SECTIONS
        .iter()
        .flat_map(|(_, bindings)| bindings.iter())
        .chain([&SPACE])
        .filter(move |binding| binding.action.starts_with(prefix))
}

pub(super) fn install(app: &adw::Application, prefix: &str) {
    for binding in bindings(prefix) {
        app.set_accels_for_action(binding.action, binding.keys);
    }
}

pub(crate) fn show_shortcuts(parent: &impl IsA<gtk::Widget>) {
    let dialog = adw::ShortcutsDialog::new();
    for &(name, bindings) in SECTIONS {
        let section = adw::ShortcutsSection::new(Some(name));
        for binding in bindings {
            let item = if binding.action == Command::LeaveFullscreen.detailed() {
                adw::ShortcutsItem::new(binding.title, binding.keys[0])
            } else {
                adw::ShortcutsItem::from_action(binding.title, binding.action)
            };
            section.add(item);
        }
        dialog.add(section);
    }
    dialog.present(Some(parent));
}
