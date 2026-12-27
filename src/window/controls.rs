//! Decides when the controls over the video are up and how they are arranged.
//! They hide after a while unless something here, or a reason that the window
//! gives, needs them. A small window gets a compact row and one menu.

use std::{
    cell::{Cell, OnceCell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use adw::prelude::*;
use gtk::gdk;

use super::{
    buttons::icon_button, episode_panel::EpisodePanel, menus::Menus, scrub::SeekBar,
    step_arrow::StepArrow, timeline::SeekWidgets,
};
use crate::{
    commands::Command,
    player::{Player, PlayerState},
};

mod interaction;
use interaction::{Activity, Change, Interaction, Layout};

mod volume;
pub(super) use volume::VolumeControls;

pub(super) const VOLUME_STEP: f64 = 0.05;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum OverlayState {
    #[default]
    Visible,
    Hidden,
    // Keep the paused picture clear, even in the compact layout.
    InspectingFrame,
}

/// Built after the video widgets. Signals keep only a weak Controls.
struct Bindings {
    player: Player,
    seek_bar: Rc<SeekBar>,
    step_arrow: Rc<StepArrow>,
    episodes: gtk::Box,
    question_open: Box<dyn Fn() -> bool>,
}

pub(super) struct Widgets {
    pub(super) row: gtk::Box,
    pub(super) shade: gtk::Box,
    pub(super) header: gtk::WindowHandle,
    pub(super) spinner: gtk::Spinner,
    pub(super) menu_button: gtk::MenuButton,
    pub(super) fullscreen_button: gtk::Button,
    pub(super) window_controls: [gtk::WindowControls; 2],
    pub(super) center: gtk::Box,
    pub(super) previous: gtk::Button,
    pub(super) skip_back: gtk::Button,
    pub(super) play: gtk::Button,
    pub(super) next: gtk::Button,
    pub(super) title_row: gtk::Box,
    pub(super) title: gtk::Label,
    pub(super) options_button: gtk::MenuButton,
    pub(super) episodes_button: gtk::Button,
    pub(super) seek_row: gtk::Box,
    pub(super) times: gtk::Box,
    way_back: gtk::Widget,
    pub(super) motion: gtk::EventControllerMotion,
}

pub(super) struct Controls {
    root: adw::ApplicationWindow,
    video: gtk::Overlay,
    widgets: Widgets,
    menus: Rc<Menus>,
    volume: Rc<VolumeControls>,
    seek: Rc<SeekWidgets>,
    bindings: OnceCell<Bindings>,
    interaction: RefCell<Interaction>,
    rendering: Cell<bool>,
    wake: Cell<Option<(Instant, glib::SourceId)>>,
    size: Cell<(i32, i32)>,
}

impl Controls {
    pub(super) fn new(
        root: &adw::ApplicationWindow,
        video: &gtk::Overlay,
        volume: &Rc<VolumeControls>,
        seek: &Rc<SeekWidgets>,
        menus: &Rc<Menus>,
    ) -> Rc<Self> {
        let widgets = build(video, volume, seek, menus);
        Rc::new(Self {
            root: root.clone(),
            video: video.clone(),
            widgets,
            menus: menus.clone(),
            volume: volume.clone(),
            seek: seek.clone(),
            bindings: OnceCell::new(),
            interaction: RefCell::default(),
            rendering: Cell::new(false),
            wake: Cell::new(None),
            size: Cell::new((0, 0)),
        })
    }

    pub(super) fn connect(
        self: &Rc<Self>,
        player: &Player,
        seek_bar: &Rc<SeekBar>,
        step_arrow: &Rc<StepArrow>,
        panel: &EpisodePanel,
        question_open: impl Fn() -> bool + 'static,
    ) {
        let _ = self.bindings.set(Bindings {
            player: player.clone(),
            seek_bar: seek_bar.clone(),
            step_arrow: step_arrow.clone(),
            episodes: panel.widget().clone(),
            question_open: Box::new(question_open),
        });
        self.connect_volume();
        let ui = &self.widgets;
        let weak = Rc::downgrade(self);
        ui.motion.connect_enter(move |_, x, y| {
            if let Some(controls) = weak.upgrade() {
                controls.update(|ui, now| ui.enter((x, y), now));
            }
        });
        let weak = Rc::downgrade(self);
        ui.motion.connect_motion(move |_, x, y| {
            if let Some(controls) = weak.upgrade() {
                controls.update(|ui, now| ui.motion((x, y), now));
            }
        });
        let weak = Rc::downgrade(self);
        ui.motion.connect_leave(move |_| {
            if let Some(controls) = weak.upgrade() {
                controls.update(Interaction::leave);
                controls.root.set_cursor_from_name(None);
            }
        });
        for button in [&ui.options_button, &ui.menu_button] {
            let weak = Rc::downgrade(self);
            button.connect_notify_local(Some("active"), move |button, _| {
                if !button.is_active()
                    && let Some(controls) = weak.upgrade()
                {
                    controls.restart_hiding();
                }
            });
        }
        let weak = Rc::downgrade(self);
        panel.widget().connect_visible_notify(move |panel| {
            if !panel.get_visible()
                && let Some(controls) = weak.upgrade()
            {
                controls.restart_hiding();
            }
        });
        let weak = Rc::downgrade(self);
        ui.row.connect_visible_notify(move |row| {
            if let Some(controls) = weak.upgrade() {
                let visible = row.get_visible();
                controls.update(|ui, _| ui.row_visible(visible));
            }
        });
        for property in ["maximized", "fullscreened"] {
            let weak = Rc::downgrade(self);
            self.root.connect_notify_local(Some(property), move |_, _| {
                if let Some(controls) = weak.upgrade() {
                    controls.update_fullscreen_button();
                }
            });
        }
        let state = self.interaction.borrow().overlay;
        self.apply_state(state);
    }

    /// Goes above the picture and below what is attached later.
    pub(super) fn attach_chapter_buttons(&self) {
        let ui = &self.widgets;
        self.seek.show_buttons(false);
        self.seek
            .attach_buttons(&self.video, &ui.title_row, &ui.seek_row);
    }

    pub(super) fn attach_panel(&self, panel: &EpisodePanel) {
        let ui = &self.widgets;
        panel.attach_above(&self.video, &ui.episodes_button, &ui.seek_row);
    }

    pub(super) fn header(&self) -> &gtk::WindowHandle {
        &self.widgets.header
    }

    pub(super) fn is_compact(&self) -> bool {
        self.interaction.borrow().compact()
    }

    /// Whether the controls are there at all. They can still be faded out.
    pub(super) fn set_shown(&self, shown: bool) {
        self.widgets.row.set_visible(shown);
    }

    pub(super) fn set_busy(&self, busy: bool) {
        let spinner = &self.widgets.spinner;
        spinner.set_visible(busy);
        if busy {
            spinner.start();
        } else {
            spinner.stop();
        }
    }

    /// The title in the file is known a moment after opening it. Leave it out
    /// until then, rather than show the file name and replace it.
    pub(super) fn await_title(self: &Rc<Self>, file_name: String) {
        self.update(|ui, now| ui.await_title(file_name, now));
    }

    pub(super) fn set_title(self: &Rc<Self>, title: &str) {
        self.update(|ui, _| ui.set_title(title));
    }

    pub(super) fn update_play_button(&self, playing: bool) {
        let play = &self.widgets.play;
        let (icon, label) = if playing {
            ("media-playback-pause-symbolic", "Pause")
        } else {
            ("media-playback-start-symbolic", "Play")
        };
        play.set_icon_name(icon);
        play.set_tooltip_text(Some(label));
        play.update_property(&[gtk::accessible::Property::Label(label)]);
    }

    pub(super) fn set_episodes(&self, count: usize) {
        let ui = &self.widgets;
        ui.previous.set_visible(count > 1);
        ui.next.set_visible(count > 1);
        ui.episodes_button.set_visible(count > 0);
    }

    /// The button that leads to the episodes in the current layout.
    fn episode_opener(&self) -> &gtk::Widget {
        let ui = &self.widgets;
        if self.is_compact() || !ui.episodes_button.get_visible() {
            ui.menu_button.upcast_ref()
        } else {
            ui.episodes_button.upcast_ref()
        }
    }

    pub(super) fn focus_episode_opener(&self) {
        self.episode_opener().grab_focus();
    }

    pub(super) fn is_episode_opener(&self, picked: &gtk::Widget) -> bool {
        let opener = self.episode_opener();
        picked == opener || picked.is_ancestor(opener)
    }

    /// Returns false if the button for them is not there.
    pub(super) fn open_options(&self) -> bool {
        let button = &self.widgets.options_button;
        if button.is_mapped() {
            button.popup();
        }
        button.is_mapped()
    }

    pub(super) fn reveal(self: &Rc<Self>) {
        self.update(Interaction::reveal);
    }

    pub(super) fn hide(self: &Rc<Self>) {
        let question = self.question_open();
        self.update(|ui, _| ui.hide(question));
    }

    pub(super) fn window_deactivated(self: &Rc<Self>) {
        self.interaction.borrow_mut().deactivate();
        self.hide();
    }

    /// Returns the propagation for keys handled here. The rest can also
    /// participate in a range selection in the episodes panel.
    pub(super) fn capture_key(
        self: &Rc<Self>,
        key: gdk::Key,
        code: u32,
        modifiers: gdk::ModifierType,
    ) -> Option<glib::Propagation> {
        if key == gdk::Key::Escape && self.volume.popup_is_open() {
            self.dismiss_volume();
            return Some(glib::Propagation::Stop);
        }
        if matches!(key, gdk::Key::comma | gdk::Key::period)
            && (modifiers & gtk::accelerator_get_default_mod_mask()).is_empty()
        {
            let pending = self.player().is_some_and(Player::frame_step_pending);
            let forward = key == gdk::Key::period;
            let held = self
                .interaction
                .borrow_mut()
                .suppress_repeat(forward, code, pending);
            return Some(if held {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            });
        }
        self.reveal();
        None
    }

    pub(super) fn key_released(&self, code: u32) {
        self.interaction.borrow_mut().key_released(code);
    }

    pub(super) fn stepped(self: &Rc<Self>, forward: bool) {
        let question = self.question_open();
        self.update(|ui, now| ui.stepped(forward, question, now));
    }

    pub(super) fn step_unavailable(self: &Rc<Self>) {
        self.update(|ui, _| ui.clear_step());
    }

    pub(super) fn end_frame_inspection(self: &Rc<Self>) {
        let question = self.question_open();
        self.update(|ui, _| ui.end_inspection(question));
    }

    pub(super) fn paused(self: &Rc<Self>) {
        let active = self.root.is_active();
        self.update(|ui, now| ui.paused(active, now));
    }

    pub(super) fn playing(self: &Rc<Self>) {
        let stepping = self.player().is_some_and(Player::frame_step_pending);
        let question = self.question_open();
        self.update(|ui, now| ui.playing(stepping, question, now));
    }

    pub(super) fn restart_hiding(self: &Rc<Self>) {
        self.update(Interaction::restart_hiding);
    }

    fn player(&self) -> Option<&Player> {
        self.bindings.get().map(|bindings| &bindings.player)
    }

    fn is_paused(&self) -> bool {
        self.player()
            .is_some_and(|player| player.state() == PlayerState::Paused)
    }

    fn question_open(&self) -> bool {
        self.bindings
            .get()
            .is_some_and(|bindings| (bindings.question_open)())
    }

    fn activity(&self) -> Activity {
        let ui = &self.widgets;
        let pointer = self.interaction.borrow().pointer();
        let using_controls = ui.options_button.is_active()
            || ui.menu_button.is_active()
            || self
                .bindings
                .get()
                .is_some_and(|bindings| bindings.episodes.is_visible())
            || pointer.is_some_and(|(x, y)| {
                self.video
                    .pick(x, y, gtk::PickFlags::DEFAULT)
                    .is_some_and(is_playback_control)
            });
        Activity {
            using_controls,
            paused: self.is_paused(),
            question_open: self.question_open(),
            ..Activity::default()
        }
    }

    fn clear_preview(&self) {
        if let Some(bindings) = self.bindings.get() {
            bindings.seek_bar.clear_preview();
        }
    }

    /// GTK can send another input in the middle of applying a change. Record
    /// it immediately, then let the outer call finish bringing the UI up to date.
    fn update(self: &Rc<Self>, change: impl FnOnce(&mut Interaction, Instant)) {
        change(&mut self.interaction.borrow_mut(), Instant::now());
        if self.rendering.replace(true) {
            return;
        }
        loop {
            let change = self.interaction.borrow_mut().next_change();
            let Some(change) = change else { break };
            self.render(change);
        }
        self.rendering.set(false);
        self.schedule();
    }

    fn schedule(self: &Rc<Self>) {
        let next = self.interaction.borrow().deadline();
        if let Some((at, source)) = self.wake.take() {
            // A burst of motion may postpone the deadline many times. Keep
            // an earlier wake-up instead of replacing a source per sample.
            if next.is_some_and(|next| at <= next) {
                self.wake.set(Some((at, source)));
                return;
            }
            source.remove();
        }
        let Some(at) = next else { return };
        let wait = at.saturating_duration_since(Instant::now());
        // GLib works in milliseconds. Avoid waking just before the deadline.
        let delay = Duration::from_millis(wait.as_nanos().div_ceil(1_000_000) as u64);
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(delay, move || {
            if let Some(controls) = weak.upgrade() {
                controls.wake.take();
                controls.wake_up();
            }
        });
        self.wake.set(Some((at, source)));
    }

    fn wake_up(self: &Rc<Self>) {
        let now = Instant::now();
        let (hide_due, close_due) = {
            let ui = self.interaction.borrow();
            (ui.hide_due(now), ui.close_due(now))
        };
        let mut activity = if hide_due {
            self.activity()
        } else {
            Activity::default()
        };
        if close_due {
            activity.using_volume = self.volume.in_use();
        }
        self.update(|ui, _| ui.wake(now, activity));
    }

    fn render(self: &Rc<Self>, change: Change) {
        match change {
            Change::Layout { layout, reparent } => {
                if reparent {
                    self.arrange(layout.compact());
                }
                let row = &self.widgets.row;
                let margin = if layout.compact() { 8 } else { 24 };
                row.set_margin_start(margin);
                row.set_margin_end(margin);
                row.set_margin_bottom(margin);
                row.set_margin_top(if layout.compact() { 0 } else { 48 });
                row.set_spacing(layout.spacing());
            }
            Change::Popup(false) => self.volume.dismiss(),
            Change::Popup(true) => {
                if !self.volume.show_popup() {
                    // GTK may refuse a popup if the button lost its surface.
                    self.dismiss_volume();
                }
            }
            Change::Overlay(state) => {
                self.apply_state(state);
                let inside = self.interaction.borrow().pointer().is_some();
                let hidden = state != OverlayState::Visible && self.root.is_active() && inside;
                self.root.set_cursor_from_name(hidden.then_some("none"));
            }
            Change::Chapters(shown) => self.seek.show_buttons(shown),
            Change::Title(title) => self.widgets.title.set_text(title.as_deref().unwrap_or("")),
            Change::Step(step) => {
                if let Some(bindings) = self.bindings.get() {
                    bindings.step_arrow.show(step);
                }
            }
        }
    }

    fn apply_state(&self, state: OverlayState) {
        let visible = state == OverlayState::Visible;
        if !visible && let Some(bindings) = self.bindings.get() {
            bindings.seek_bar.controls_hidden();
        }
        let ui = &self.widgets;
        set_overlay_style(&ui.shade, state);
        set_overlay_style(&ui.spinner, state);
        // GTK still picks transparent controls. A tap on the video should
        // reveal them without activating the control underneath it.
        for widget in [
            ui.row.upcast_ref::<gtk::Widget>(),
            ui.fullscreen_button.upcast_ref(),
            ui.window_controls[0].upcast_ref(),
            ui.window_controls[1].upcast_ref(),
            ui.menu_button.upcast_ref(),
            &ui.way_back,
        ] {
            widget.set_can_target(visible);
            set_overlay_style(widget, state);
        }
    }

    /// Returns false if the size is not new.
    pub(super) fn resize(self: &Rc<Self>, width: i32, height: i32) -> bool {
        if width <= 0 || height <= 0 || self.size.replace((width, height)) == (width, height) {
            return false;
        }
        let layout = Layout::for_size(width, height);
        let paused = layout.compact() && self.root.is_active() && self.is_paused();
        self.update(|ui, now| ui.resize(layout, paused, now));
        true
    }

    fn arrange(&self, compact: bool) {
        let ui = &self.widgets;
        let volume = self.volume.widget();
        let focus = gtk::prelude::RootExt::focus(&self.root);
        let moving_focus = focus.filter(|focus| {
            focus == ui.play.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&ui.play)
        });
        let volume_focus = self.volume.set_compact(compact);
        ui.options_button.set_active(false);
        ui.menu_button.set_active(false);
        self.clear_preview();
        if compact {
            ui.center.remove(&ui.play);
            ui.title_row.remove(volume);
            ui.seek_row.prepend(&ui.play);
            ui.seek_row.append(volume);
            ui.row.add_css_class("compact-controls");
        } else {
            ui.seek_row.remove(&ui.play);
            ui.seek_row.remove(volume);
            ui.center.insert_child_after(&ui.play, Some(&ui.skip_back));
            ui.title_row.insert_child_after(volume, Some(&ui.title));
            ui.row.remove_css_class("compact-controls");
        }
        ui.center.set_visible(!compact);
        ui.title_row.set_visible(!compact);
        ui.times.set_visible(!compact);
        ui.fullscreen_button.set_visible(!compact);
        ui.shade.set_visible(!compact);
        ui.row.set_valign(if compact {
            gtk::Align::End
        } else {
            gtk::Align::Fill
        });
        ui.menu_button.set_menu_model(Some(if compact {
            &self.menus.compact
        } else {
            &self.menus.primary
        }));
        if let Some(focus) = moving_focus.as_ref().or(volume_focus) {
            focus.grab_focus();
        }
    }

    fn update_fullscreen_button(&self) {
        let root = &self.root;
        let button = &self.widgets.fullscreen_button;
        let expanded = root.is_maximized() || root.property::<bool>("fullscreened");
        if let Some(image) = button.child().and_downcast::<gtk::Image>() {
            image.set_icon_name(Some(if expanded {
                "view-restore-symbolic"
            } else {
                "view-fullscreen-symbolic"
            }));
        }
        button.set_tooltip_text(Some(if expanded {
            "Restore Window"
        } else {
            "Enter Fullscreen"
        }));
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        if let Some((_, source)) = self.wake.take() {
            source.remove();
        }
    }
}

fn build(
    video: &gtk::Overlay,
    volume: &VolumeControls,
    seek: &SeekWidgets,
    menus: &Menus,
) -> Widgets {
    let shade = gtk::Box::new(gtk::Orientation::Vertical, 0);
    shade.add_css_class("shade");
    video.add_overlay(&shade);
    shade.set_can_target(false);

    let row = gtk::Box::new(gtk::Orientation::Vertical, 8);
    row.set_halign(gtk::Align::Fill);
    row.set_valign(gtk::Align::Fill);
    row.set_margin_start(12);
    row.set_margin_end(12);
    row.set_margin_bottom(12);
    row.set_margin_top(48);
    row.set_spacing(8);
    row.set_hexpand(true);
    video.add_overlay(&row);
    let center = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    center.set_halign(gtk::Align::Center);
    center.set_valign(gtk::Align::Center);
    center.set_vexpand(true);
    let previous = icon_button(
        "media-skip-backward-symbolic",
        "Previous Episode",
        Command::PreviousEpisode,
    );
    previous.set_visible(false);
    center.append(&previous);
    let back = icon_button("skip-backwards-5", "Go Back 5 Seconds", Command::Backwards);
    center.append(&back);
    let play = icon_button(
        "media-playback-start-symbolic",
        "Play",
        Command::TogglePlayback,
    );
    play.set_widget_name("play-button");
    center.append(&play);
    let forward = icon_button("skip-forward-5", "Go Forward 5 Seconds", Command::Forwards);
    center.append(&forward);
    let next = icon_button(
        "media-skip-forward-symbolic",
        "Next Episode",
        Command::NextEpisode,
    );
    next.set_visible(false);
    center.append(&next);
    row.append(&center);

    let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    title_row.set_hexpand(true);
    let title = gtk::Label::new(None);
    title.set_hexpand(true);
    title.set_halign(gtk::Align::Start);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.add_css_class("title-4");
    title.add_css_class("overlaid");
    title_row.append(&title);
    title_row.append(volume.widget());

    let options_button = gtk::MenuButton::builder()
        .icon_name("settings")
        .direction(gtk::ArrowType::Up)
        .tooltip_text("Playback Options")
        .build();
    options_button.add_css_class("circular");
    options_button.add_css_class("highlighted");
    options_button.add_css_class("overlaid");
    let options_pop = gtk::PopoverMenu::from_model(Some(&menus.options));
    options_pop.set_has_arrow(false);
    options_button.set_popover(Some(&options_pop));
    let episodes_button = gtk::Button::with_label("Episodes");
    episodes_button.set_action_name(Some(Command::ToggleEpisodes.detailed()));
    episodes_button.set_tooltip_text(Some("Browse Episodes"));
    episodes_button.add_css_class("pill");
    episodes_button.add_css_class("highlighted");
    episodes_button.add_css_class("overlaid");
    episodes_button.set_visible(false);
    title_row.append(&options_button);
    title_row.append(&episodes_button);
    let fullscreen_button = icon_button(
        "view-fullscreen-symbolic",
        "Enter Fullscreen",
        Command::ToggleFullscreen,
    );
    let header_start = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    header_start.set_margin_top(6);
    header_start.set_margin_bottom(3);
    header_start.set_margin_start(6);
    header_start.set_margin_end(3);
    let window_controls_start = gtk::WindowControls::new(gtk::PackType::Start);
    window_controls_start.add_css_class("overlaid");
    header_start.append(&window_controls_start);
    header_start.append(&fullscreen_button);

    let header_end = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    header_end.set_margin_top(6);
    header_end.set_margin_bottom(3);
    header_end.set_margin_start(3);
    header_end.set_margin_end(6);
    let window_controls_end = gtk::WindowControls::new(gtk::PackType::End);
    window_controls_end.add_css_class("overlaid");
    let spinner = gtk::Spinner::new();
    spinner.set_width_request(18);
    spinner.set_height_request(18);
    spinner.set_margin_end(9);
    spinner.set_can_target(false);
    spinner.set_visible(false);
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menus.primary)
        .tooltip_text("Main Menu")
        .primary(true)
        .build();
    menu_button.add_css_class("circular");
    menu_button.add_css_class("highlighted");
    menu_button.add_css_class("overlaid");
    header_end.append(&spinner);
    header_end.append(&menu_button);
    header_end.append(&window_controls_end);

    let header_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header_spacer.set_hexpand(true);
    let header_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header_row.set_hexpand(true);
    header_row.set_halign(gtk::Align::Fill);
    header_row.set_valign(gtk::Align::Start);
    header_row.append(&header_start);
    header_row.append(&header_spacer);
    header_row.append(&header_end);
    let header = gtk::WindowHandle::new();
    header.set_hexpand(true);
    header.set_halign(gtk::Align::Fill);
    header.set_valign(gtk::Align::Start);
    header.set_child(Some(&header_row));
    video.add_overlay(&header);

    row.append(&title_row);
    let seek_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    seek_row.append(&seek.row);
    row.append(&seek_row);
    row.append(&seek.times);
    let motion = gtk::EventControllerMotion::new();
    video.add_controller(motion.clone());

    Widgets {
        row,
        shade,
        header,
        spinner,
        menu_button,
        fullscreen_button,
        window_controls: [window_controls_start, window_controls_end],
        center,
        previous,
        skip_back: back,
        play,
        next,
        title_row,
        title,
        options_button,
        episodes_button,
        seek_row,
        times: seek.times.clone(),
        way_back: seek.way_back.widget().clone(),
        motion,
    }
}

fn is_playback_control(widget: gtk::Widget) -> bool {
    let mut target = Some(widget);
    while let Some(widget) = target {
        if widget.is::<gtk::Button>() || widget.is::<gtk::MenuButton>() || widget.is::<gtk::Range>()
        {
            return true;
        }
        target = widget.parent();
    }
    false
}

fn set_overlay_style(widget: &impl IsA<gtk::Widget>, state: OverlayState) {
    if state == OverlayState::InspectingFrame {
        widget.remove_css_class("overlay-fade");
    } else {
        widget.add_css_class("overlay-fade");
    }
    if state == OverlayState::Visible {
        widget.remove_css_class("overlay-hidden");
    } else {
        widget.add_css_class("overlay-hidden");
    }
}
