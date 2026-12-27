//! GTK actions. A command has one local name for the GActionMap and one
//! qualified name for all the widgets, menus and accelerators that invoke it.

use adw::prelude::*;

/// How an action becomes available, independently of what is on screen.
/// A file can still be shown in Files after a playback error, for example.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Availability {
    Always,
    Manual,
    Series,
    Previous,
    Next,
}

#[derive(Clone, Copy)]
pub(crate) struct Binding {
    pub(crate) name: &'static str,
    detailed: &'static str,
    availability: Availability,
    hide_disabled: bool,
}

impl Binding {
    const fn enabled_when(mut self, availability: Availability) -> Self {
        self.availability = availability;
        self
    }

    const fn shown_when(mut self, availability: Availability) -> Self {
        self.hide_disabled = true;
        self.enabled_when(availability)
    }

    fn action(
        self,
        parameter: Option<&glib::VariantTy>,
        state: Option<glib::Variant>,
    ) -> gio::SimpleAction {
        let action = match state {
            Some(value) => gio::SimpleAction::new_stateful(self.name, parameter, &value),
            None => gio::SimpleAction::new(self.name, parameter),
        };
        if self.availability != Availability::Always {
            action.set_enabled(false);
        }
        action
    }

    pub(crate) fn append(self, menu: &gio::Menu, label: &str) {
        let item = gio::MenuItem::new(Some(label), Some(self.detailed));
        if self.hide_disabled {
            item.set_attribute_value("hidden-when", Some(&"action-disabled".to_variant()));
        }
        menu.append_item(&item);
    }
}

macro_rules! binding {
    ($scope:literal, $name:literal) => {
        Binding {
            name: $name,
            detailed: concat!($scope, ".", $name),
            availability: Availability::Always,
            hide_disabled: false,
        }
    };
}

mod shortcuts;
use shortcuts::Shortcut;
pub(crate) use shortcuts::show_shortcuts;

mod target;
pub(crate) use target::Target;

// Generate the enumeration and the table together. Adding a command installs
// it in every instance of its scope and requires an arm in the dispatcher.
macro_rules! commands {
    ($kind:ident, $scope:literal, {
        $($command:ident => $name:literal $($when:ident($rule:ident))?,)*
    }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum $kind {
            $($command,)*
        }

        impl $kind {
            const ALL: &[Self] = &[$(Self::$command,)*];

            const fn binding(self) -> Binding {
                match self {
                    $(Self::$command => binding!($scope, $name)$(.$when(Availability::$rule))?,)*
                }
            }

            pub(crate) const fn detailed(self) -> &'static str {
                self.binding().detailed
            }

            pub(crate) fn append(self, menu: &gio::Menu, label: &str) {
                self.binding().append(menu, label);
            }

            const fn key(self, title: &'static str, keys: &'static [&'static str]) -> Shortcut {
                Shortcut {
                    action: self.detailed(),
                    title,
                    keys,
                }
            }

            pub(crate) fn install_shortcuts(app: &adw::Application) {
                shortcuts::install(app, concat!($scope, "."));
            }
        }
    };
}

commands!(AppCommand, "app", {
    NewWindow => "new-window",
    Quit => "quit",
    Shortcuts => "shortcuts",
});

commands!(Command, "win", {
    OpenVideo => "open-video",
    VideoOptions => "video-options",
    OpenSeriesFolder => "open-series-folder",
    CloseWindow => "close-window",
    TogglePlayback => "toggle-playback",
    Space => "space",
    ToggleFullscreen => "toggle-fullscreen",
    LeaveFullscreen => "leave-fullscreen",
    ToggleEpisodes => "toggle-episodes" shown_when(Series),
    CloseEpisodes => "close-episodes",
    Backwards => "backwards",
    Forwards => "forwards",
    Backwards10 => "backwards-10",
    Forwards10 => "forwards-10",
    PreviousFrame => "previous-frame",
    NextFrame => "next-frame",
    PreviousChapter => "previous-chapter",
    NextChapter => "next-chapter",
    IncreaseVolume => "increase-volume",
    DecreaseVolume => "decrease-volume",
    ToggleMute => "toggle-mute",
    AdjustVolume => "adjust-volume",
    IncreaseRate => "increase-rate",
    DecreaseRate => "decrease-rate",
    RotateLeft => "rotate-left",
    RotateRight => "rotate-right",
    PreviousEpisode => "previous-episode" shown_when(Previous),
    NextEpisode => "next-episode" shown_when(Next),
    SkipIntro => "skip-intro" shown_when(Manual),
    ReturnToSpot => "return-to-spot" shown_when(Manual),
    SeriesEnding => "series-ending" shown_when(Series),
    Resume => "resume",
    PlayAgain => "play-again",
    Screenshot => "screenshot" enabled_when(Manual),
    ShowInFiles => "show-in-files" enabled_when(Manual),
    ChooseSubtitles => "choose-subtitles",
    SeriesSubtitleSettings => "series-subtitle-settings" enabled_when(Series),
    StartNewHistory => "start-new-history",
    CrashDetails => "crash-details" shown_when(Manual),
    About => "about",
});

impl AppCommand {
    pub(crate) fn install(app: &adw::Application, run: fn(&adw::Application, Self)) {
        for &command in Self::ALL {
            let action = command.binding().action(None, None);
            let weak = app.downgrade();
            action.connect_activate(move |_, _| {
                if let Some(app) = weak.upgrade() {
                    run(&app, command);
                }
            });
            app.add_action(&action);
        }
        Self::install_shortcuts(app);
    }
}

/// Commands that can be issued through the window action map. Only the
/// two track selectors can synchronously accept or reject a checkmark.
pub(crate) trait Handler {
    fn run_command(&self, command: Command);
    fn select_audio(&self, id: &str) -> bool;
    fn select_subtitles(&self, index: u16) -> bool;
    fn use_subtitle_file(&self, uri: &str);
    fn change_rate(&self, rate: f64);
    fn change_series_mode(&self, enabled: bool);
    fn change_way_back(&self, enabled: bool);
}

pub(crate) const SERIES_MODE: Binding =
    binding!("win", "series-mode").shown_when(Availability::Manual);
pub(crate) const LOOPING: Binding = binding!("win", "looping");
pub(crate) const WAY_BACK: Binding = binding!("win", "way-back").enabled_when(Availability::Manual);
const NO_AUDIO: String = String::new();
pub(crate) const SUBTITLES_OFF: u16 = u16::MAX;

/// Created with the controls, before there is a window to receive commands.
/// GTK can retain any of the actions beyond the window's lifetime.
pub(crate) struct Actions {
    commands: Box<[gio::SimpleAction]>,
    series_mode: gio::SimpleAction,
    /// Its state is what the open video uses.
    pub(crate) way_back: gio::SimpleAction,
    pub(crate) audio: Target<String>,
    pub(crate) subtitles: Target<u16>,
    pub(crate) external: Target<String>,
    pub(crate) rate: Target<f64>,
}

impl Actions {
    pub(crate) fn new() -> Self {
        let commands = Command::ALL
            .iter()
            .map(|command| command.binding().action(None, None))
            .collect();
        Self {
            commands,
            series_mode: SERIES_MODE.action(None, Some(false.to_variant())),
            way_back: WAY_BACK.action(None, Some(false.to_variant())),
            audio: binding!("win", "select-language")
                .choice(NO_AUDIO, |owner, id| owner.select_audio(&id)),
            subtitles: binding!("win", "select-subtitles")
                .choice(SUBTITLES_OFF, |owner, i| owner.select_subtitles(i)),
            external: binding!("win", "use-external-subtitle")
                .request(None, |owner, uri| owner.use_subtitle_file(&uri)),
            rate: binding!("win", "playback-rate")
                .request(Some(1.0), |owner, rate| owner.change_rate(rate)),
        }
    }

    pub(crate) fn get(&self, command: Command) -> &gio::SimpleAction {
        // ALL is in discriminant order, by construction.
        &self.commands[command as usize]
    }

    pub(crate) fn install<H: Handler>(
        &self,
        map: &impl IsA<gio::ActionMap>,
        owner: impl Fn() -> Option<H> + Clone + 'static,
    ) {
        for &command in Command::ALL {
            let action = self.get(command);
            let owner = owner.clone();
            action.connect_activate(move |_, _| {
                if let Some(owner) = owner() {
                    owner.run_command(command);
                }
            });
            map.add_action(action);
        }
        self.audio.install(map, owner.clone());
        self.subtitles.install(map, owner.clone());
        self.external.install(map, owner.clone());
        self.rate.install(map, owner.clone());
        let way_back_owner = owner.clone();
        self.way_back.connect_change_state(move |_, value| {
            if let Some(owner) = way_back_owner()
                && let Some(enabled) = value.and_then(|v| v.get::<bool>())
            {
                owner.change_way_back(enabled);
            }
        });
        map.add_action(&self.way_back);
        // Folder access can be cancelled and a save can fail. Only a
        // confirmed attachment changes the checkmark.
        self.series_mode.connect_change_state(move |_, value| {
            if let Some(owner) = owner()
                && let Some(enabled) = value.and_then(|v| v.get::<bool>())
            {
                owner.change_series_mode(enabled);
            }
        });
        map.add_action(&self.series_mode);
    }

    pub(crate) fn audio_track(&self, id: &String) {
        self.audio.set(id);
    }

    pub(crate) fn tracks(&self, audio: Option<&String>, subtitles: Option<u32>) {
        self.audio.set(audio.unwrap_or(&NO_AUDIO));
        let index = subtitles
            .and_then(|index| u16::try_from(index).ok())
            .unwrap_or(SUBTITLES_OFF);
        self.subtitles.set(&index);
    }

    pub(crate) fn rate_changed(&self, rate: f64) {
        self.rate.set(&rate);
    }

    pub(crate) fn series_mode(&self, attached: bool, can_enable: bool) {
        self.series_mode.set_state(&attached.to_variant());
        self.series_mode.set_enabled(attached || can_enable);
    }

    pub(crate) fn series(&self, attached: bool, previous: bool, next: bool) {
        for &command in Command::ALL {
            let enabled = match command.binding().availability {
                Availability::Series => attached,
                Availability::Previous => previous,
                Availability::Next => next,
                Availability::Always | Availability::Manual => continue,
            };
            self.get(command).set_enabled(enabled);
        }
    }
}
