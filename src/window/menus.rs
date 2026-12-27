//! What the menus of a window offer, and where the one for a right click opens.
//! The rows for subtitles come from the `subtitles` module.

use std::{cell::RefCell, rc::Rc};

use gtk::prelude::*;

use crate::{
    app_info::APP_NAME,
    commands::{Actions, AppCommand, Command, LOOPING, SERIES_MODE, Target, WAY_BACK},
    player::{AudioTrack, SUPPORTED_RATES},
};

pub(super) struct Menus {
    pub(super) primary: gio::Menu,
    /// Everything in one menu, for a small window.
    pub(super) compact: gio::Menu,
    pub(super) options: gio::Menu,
    audio: gio::Menu,
    select_audio: Target<String>,
    audio_tracks: RefCell<Option<Vec<AudioTrack>>>,
}

impl Menus {
    pub(super) fn new(subtitles: &gio::Menu, actions: &Actions) -> Rc<Self> {
        let audio = gio::Menu::new();
        let options = playback_options(&audio, subtitles, actions);
        Rc::new(Self {
            primary: file_and_window_menu(false),
            compact: compact_playback_menu(&options),
            options,
            audio,
            select_audio: actions.audio.clone(),
            audio_tracks: RefCell::new(None),
        })
    }

    pub(super) fn set_audio(&self, tracks: &[AudioTrack]) {
        if self.audio_tracks.borrow().as_deref() == Some(tracks) {
            return;
        }
        self.audio_tracks.replace(Some(tracks.to_vec()));
        self.audio.remove_all();
        if tracks.is_empty() {
            self.audio
                .append(Some("No Audio"), Some("nonexistent.action"));
        }
        for track in tracks {
            let label = track.label.replace('_', "__");
            self.audio
                .append_item(&self.select_audio.item(&label, &track.id));
        }
    }

    /// Opens the playback options at a point in the video.
    pub(super) fn popup_options(&self, overlay: &gtk::Overlay, x: i32, y: i32) {
        let popover = gtk::PopoverMenu::from_model(Some(&self.options));
        popover.set_has_arrow(false);
        popover.set_valign(gtk::Align::Start);
        popover.connect_realize(|popover| {
            let Some(surface) = popover.surface() else {
                return;
            };
            let popover = popover.downgrade();
            // GTK may change the natural size after the popup is mapped.
            surface.connect_layout(move |_, _, _| {
                let popover = popover.clone();
                glib::idle_add_local_once(move || {
                    if let Some(popover) = popover.upgrade() {
                        fit_context_popover(&popover);
                    }
                });
            });
        });
        popover.connect_closed(|popover| {
            let popover = popover.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(popover) = popover.upgrade()
                    && let Some(overlay) = popover.parent().and_downcast::<gtk::Overlay>()
                {
                    overlay.remove_overlay(&popover);
                }
            });
        });
        let opens_right = x < overlay.width() / 2;
        let left_is_start = popover.direction() != gtk::TextDirection::Rtl;
        popover.set_halign(if opens_right == left_is_start {
            gtk::Align::Start
        } else {
            gtk::Align::End
        });
        popover.set_position(if y >= overlay.height() / 2 {
            gtk::PositionType::Top
        } else {
            gtk::PositionType::Bottom
        });
        overlay.add_overlay(&popover);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x, y, 1, 1)));
        popover.popup();
        if !popover.is_mapped() {
            overlay.remove_overlay(&popover);
        }
    }
}

fn playback_options(audio: &gio::Menu, subtitles: &gio::Menu, actions: &Actions) -> gio::Menu {
    let options = gio::Menu::new();
    let tracks = gio::Menu::new();
    tracks.append_submenu(Some("_Language"), audio);
    tracks.append_submenu(Some("_Subtitles"), subtitles);
    options.append_section(None, &tracks);
    let rotation = gio::Menu::new();
    Command::RotateLeft.append(&rotation, "Rotate Left");
    Command::RotateRight.append(&rotation, "Rotate Right");
    options.append_section(Some("Rotate"), &rotation);
    let speeds = gio::Menu::new();
    for rate in SUPPORTED_RATES {
        let label = if rate.fract() == 0.0 {
            format!("{rate:.1}×")
        } else {
            format!("{rate}×")
        };
        speeds.append_item(&actions.rate.item(&label, &rate));
    }
    options.append_section(Some("Playback Speed"), &speeds);
    options
}

// Repeat is rarely used and one click turns it on, so it stays out of the
// options, where it would sit right below the track menus.
fn append_modes(menu: &gio::Menu) {
    SERIES_MODE.append(menu, "Series _Mode for This Folder");
    WAY_BACK.append(menu, "Remember Spot When _Jumping");
    LOOPING.append(menu, "_Repeat");
}

fn file_and_window_menu(compact: bool) -> gio::Menu {
    let menu = gio::Menu::new();
    AppCommand::NewWindow.append(&menu, "_New Window");
    Command::OpenVideo.append(&menu, "_Open…");
    if !compact {
        append_modes(&menu);
    }
    Command::OpenSeriesFolder.append(&menu, "Open Series _Folder…");
    Command::SeriesEnding.append(&menu, "_Episode Completion…");
    Command::ShowInFiles.append(&menu, "Show in _Files");
    Command::Screenshot.append(&menu, "Take _Screenshot");
    AppCommand::Shortcuts.append(&menu, "_Keyboard Shortcuts");
    Command::CrashDetails.append(&menu, "Crash Details…");
    Command::About.append(&menu, &format!("_About {APP_NAME}"));
    menu
}

fn compact_playback_menu(options: &gio::Menu) -> gio::Menu {
    let menu = gio::Menu::new();
    Command::AdjustVolume.append(&menu, "Adjust _Volume…");
    append_modes(&menu);
    menu.append_submenu(Some("Playback _Options"), options);
    let navigation = gio::Menu::new();
    Command::ToggleEpisodes.append(&navigation, "_Episodes");
    Command::PreviousEpisode.append(&navigation, "_Previous Episode");
    Command::NextEpisode.append(&navigation, "_Next Episode");
    Command::SkipIntro.append(&navigation, "_Skip Intro");
    Command::PreviousChapter.append(&navigation, "Previous _Chapter");
    Command::NextChapter.append(&navigation, "Next C_hapter");
    Command::ReturnToSpot.append(&navigation, "Go Back to _Where You Were");
    Command::Backwards.append(&navigation, "Go _Back 5 Seconds");
    Command::Forwards.append(&navigation, "Go _Forward 5 Seconds");
    menu.append_submenu(Some("_Navigate"), &navigation);
    Command::ToggleFullscreen.append(&menu, "_Fullscreen");
    menu.append_submenu(Some("_File and Window"), &file_and_window_menu(true));
    menu
}

fn fit_context_popover(popover: &gtk::PopoverMenu) {
    if !popover.is_mapped() {
        return;
    }
    let (Some(parent), Some(menu)) = (popover.parent(), popover.child()) else {
        return;
    };
    // The compositor can shorten a scrolling menu to fit at its current
    // offset. Feeding that allocation back into placement can alternate
    // between two offsets indefinitely.
    let (_, width, _, _) = menu.measure(gtk::Orientation::Horizontal, -1);
    let (_, height, _, _) = menu.measure(gtk::Orientation::Vertical, width);
    // Bound long submenus to the video once the main page has been styled.
    // A tiny player shouldn't make the main page itself scroll.
    if let Some(scroller) = menu.downcast_ref::<gtk::ScrolledWindow>()
        && scroller.max_content_height() < 0
    {
        scroller.set_max_content_height(parent.height().max(height));
    }
    let (_, anchor) = popover.pointing_to();
    // Use the requested anchor so any compositor flips do not compound the offset.
    let opens_right =
        (popover.halign() == gtk::Align::Start) == (popover.direction() != gtk::TextDirection::Rtl);
    let left = if opens_right {
        anchor.x()
    } else {
        anchor.x() + anchor.width() - width
    };
    let top = if popover.position() == gtk::PositionType::Top {
        anchor.y() - height
    } else {
        anchor.y() + anchor.height()
    };
    let fit_offset = |origin: i32, size: i32, available: i32| {
        if size > 0 && size <= available {
            origin.clamp(0, available - size) - origin
        } else {
            0
        }
    };
    let x = fit_offset(left, width, parent.width());
    let y = fit_offset(top, height, parent.height());
    if (x, y) != popover.offset() {
        popover.set_offset(x, y);
    }
}
