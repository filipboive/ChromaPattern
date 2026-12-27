use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::Arc,
};

use adw::prelude::*;

use crate::{commands::Command, series::Series};

use super::{
    buttons::icon_button,
    range_selection::{Preview, RangeSelection},
};

const EPISODE_PANEL_GAP: i32 = 8;
// Leave space for a full row even when its title needs both lines.
const EPISODE_PANEL_MIN_LIST_HEIGHT: i32 = 60;
const EPISODE_PANEL_TOP_CLEARANCE: i32 = 48;
const EPISODE_PANEL_COMPACT_TOP_CLEARANCE: i32 = 12;
const EPISODE_PANEL_SIDE_INSET: i32 = 12;
const EPISODE_PANEL_COMPACT_INSET: i32 = 8;

pub(super) struct EpisodeRow {
    pub(super) container: gtk::Box,
    open: gtk::Button,
    pub(super) watched: gtk::CheckButton,
    filename: String,
}

impl EpisodeRow {
    fn set_current(&self, current: bool) {
        let label = if current {
            self.container.add_css_class("episode-row-current");
            format!("Current episode: {}", self.filename)
        } else {
            self.container.remove_css_class("episode-row-current");
            format!("Play {}", self.filename)
        };
        self.open.set_tooltip_text(Some(&label));
        self.open
            .update_property(&[gtk::accessible::Property::Label(&label)]);
    }

    /// `change` is the mark this row would get, if it differs from the current one.
    fn set_preview(&self, preview: Preview, index: usize, change: Option<bool>) {
        for (class, set) in [
            ("in-range", preview.contains(index)),
            ("range-end", preview.target == Some(index)),
            ("will-check", change == Some(true)),
            ("will-uncheck", change == Some(false)),
        ] {
            if set {
                self.container.add_css_class(class);
            } else {
                self.container.remove_css_class(class);
            }
        }
        // The name can't be opened now, so don't offer to play it.
        self.open.set_has_tooltip(!preview.selecting);
    }
}

pub(super) struct EpisodePanel {
    widget: gtk::Box,
    title: gtk::Label,
    columns: gtk::Box,
    episode_column: gtk::Label,
    scroller: gtk::ScrolledWindow,
    list: gtk::ListView,
    range: Rc<RangeSelection>,
    rows: RefCell<Option<Rc<EpisodePanelRows>>>,
}

pub(super) struct EpisodePanelCallbacks {
    pub(super) on_open: Rc<dyn Fn(usize)>,
    /// Marks all episodes through this one. The list follows by itself.
    pub(super) on_range: Rc<MarkRange>,
    pub(super) on_watched: Rc<MarkEpisode>,
}

/// Hears whether the range was marked. That can take until the disk answers.
pub(super) type RangeMarked = Box<dyn FnOnce(bool)>;

type MarkRange = dyn Fn(usize, bool, RangeMarked);

/// Takes an episode, its new mark and its title. Returns whether the change could
/// be made.
type MarkEpisode = dyn Fn(&Series, usize, bool, &str) -> bool;

pub(super) struct EpisodePanelRows {
    series: Arc<Series>,
    watched: Vec<Cell<bool>>,
    current: Cell<Option<usize>>,
    // The model is immutable. Only positions currently bound by GTK own widgets.
    pub(super) bound: RefCell<HashMap<usize, EpisodeRow>>,
    preview: Cell<Preview>,
    on_range: Rc<MarkRange>,
}

impl EpisodePanel {
    pub(super) fn new() -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 12);
        widget.add_css_class("episodes-panel");
        // Keep short lists at their natural height above the Episodes button.
        // When a list is taller than that space, the scroller uses the
        // remaining height and keeps the episode rows reachable.
        widget.set_vexpand(false);
        widget.set_visible(false);

        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = gtk::Label::new(Some("Episodes"));
        title.add_css_class("title-4");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_max_width_chars(24);
        title.set_single_line_mode(true);

        heading.append(&title);
        let close = icon_button(
            "window-close-symbolic",
            "Close Episodes",
            Command::CloseEpisodes,
        );
        close.add_css_class("flat");
        heading.append(&close);
        widget.append(&heading);

        let columns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let episode_column = gtk::Label::new(Some("Episode"));
        episode_column.add_css_class("dim-label");
        episode_column.set_margin_start(10);
        columns.append(&episode_column);
        let watched_column = gtk::Label::new(Some("Watched"));
        watched_column.add_css_class("dim-label");
        watched_column.set_halign(gtk::Align::End);
        watched_column.set_xalign(1.0);
        watched_column.set_hexpand(true);
        watched_column.set_margin_end(8);
        columns.append(&watched_column);
        widget.append(&columns);

        let scroller = gtk::ScrolledWindow::new();
        scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroller.set_overlay_scrolling(false);
        scroller.set_vexpand(true);
        scroller.set_propagate_natural_height(true);
        scroller.set_has_frame(false);
        let list = gtk::ListView::builder()
            .tab_behavior(gtk::ListTabBehavior::All)
            .build();
        scroller.set_child(Some(&list));
        widget.append(&scroller);
        let range = RangeSelection::new(&widget, &scroller, &list);

        Self {
            widget,
            title,
            columns,
            episode_column,
            scroller,
            list,
            range,
            rows: RefCell::new(None),
        }
    }

    pub(super) fn attach_above(
        &self,
        overlay: &gtk::Overlay,
        opener: &gtk::Button,
        compact_anchor: &gtk::Box,
    ) {
        overlay.add_overlay(&self.widget);
        overlay.set_measure_overlay(&self.widget, false);
        let panel = self.widget.downgrade();
        let episode_column = self.episode_column.downgrade();
        let scroller = self.scroller.downgrade();
        let opener = opener.clone().upcast::<gtk::Widget>().downgrade();
        let compact_anchor = compact_anchor.clone().upcast::<gtk::Widget>().downgrade();
        overlay.connect_get_child_position(move |overlay, child| {
            let panel = panel.upgrade()?;
            if child != panel.upcast_ref::<gtk::Widget>() {
                return None;
            }
            let opener = opener
                .upgrade()
                .filter(gtk::prelude::WidgetExt::is_mapped)
                .or_else(|| compact_anchor.upgrade())?;
            let opener_bounds = opener.compute_bounds(overlay)?;
            // Size the whole list once per allocation. The set of rows bound
            // by the virtualized list changes as the user scrolls.
            let preferred = if episode_column.upgrade()?.get_visible() {
                (overlay.width() * 2 / 5).clamp(320, 460)
            } else {
                280
            };
            let width = preferred.min((overlay.width() - 2 * EPISODE_PANEL_SIDE_INSET).max(0));
            let top_clearance = if overlay.height() > 230 {
                EPISODE_PANEL_TOP_CLEARANCE
            } else {
                EPISODE_PANEL_COMPACT_TOP_CLEARANCE
            };
            let above_opener = opener_bounds.y().floor() as i32 - EPISODE_PANEL_GAP;
            let (minimum_height, natural_height, _, _) =
                panel.measure(gtk::Orientation::Vertical, width);
            let list_minimum = scroller
                .upgrade()?
                .measure(gtk::Orientation::Vertical, width)
                .0;
            // The scroller can keep rows reachable below its preferred minimum.
            let heading_height = minimum_height - list_minimum;
            let usable_height = natural_height.min(heading_height + EPISODE_PANEL_MIN_LIST_HEIGHT);
            let (top_limit, bottom) = if above_opener - top_clearance >= usable_height {
                (top_clearance, above_opener)
            } else {
                // A very short window needs the whole video area for a usable list.
                (
                    EPISODE_PANEL_COMPACT_INSET,
                    overlay.height() - EPISODE_PANEL_COMPACT_INSET,
                )
            };
            let height = natural_height.min((bottom - top_limit).max(0));
            let left = if opener.direction() == gtk::TextDirection::Rtl {
                opener_bounds.x().floor() as i32
            } else {
                (opener_bounds.x() + opener_bounds.width()).ceil() as i32 - width
            }
            .clamp(
                EPISODE_PANEL_SIDE_INSET,
                (overlay.width() - width - EPISODE_PANEL_SIDE_INSET).max(EPISODE_PANEL_SIDE_INSET),
            );
            Some(gtk::gdk::Rectangle::new(
                left,
                bottom - height,
                width,
                height,
            ))
        });
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.widget
    }

    pub(super) fn range(&self) -> &Rc<RangeSelection> {
        &self.range
    }

    pub(super) fn set_layout(&self, height: i32) {
        let short = height < 520;
        self.columns.set_visible(height >= 380);
        self.widget.set_spacing(if short { 4 } else { 12 });
        if short {
            self.widget.add_css_class("short");
        } else {
            self.widget.remove_css_class("short");
        }
    }

    pub(super) fn clear(&self) {
        if self.rows.take().is_some() {
            self.list.set_model(gtk::SelectionModel::NONE);
            self.list.set_factory(gtk::ListItemFactory::NONE);
        }
        self.title.set_text("Episodes");
        self.title.set_tooltip_text(None);
    }

    /// Takes the width that the list will have, so that the panel does not
    /// jump when the episodes appear.
    pub(super) fn show_loading(&self, series: &Series) {
        self.clear();
        self.title.set_text("Loading Episodes…");
        self.episode_column.set_visible(series.has_episode_titles());
    }

    pub(super) fn refresh<F>(
        &self,
        series: &Arc<Series>,
        current: Option<usize>,
        statuses: Vec<bool>,
        make_callbacks: F,
    ) where
        F: FnOnce() -> EpisodePanelCallbacks,
    {
        let rows = self.rows.borrow().clone();
        if let Some(rows) = rows
            && (Arc::ptr_eq(&rows.series, series) || rows.series.same_episodes(series))
        {
            self.show_marks(&rows, current, statuses);
            return;
        }

        let (series_title, _) = series.display_labels();
        self.episode_column.set_visible(series.has_episode_titles());
        self.title
            .set_text(series_title.as_deref().unwrap_or("Episodes"));
        self.title.set_tooltip_text(series_title.as_deref());

        let callbacks = make_callbacks();
        let rows = Rc::new(EpisodePanelRows {
            series: series.clone(),
            watched: statuses.into_iter().map(Cell::new).collect(),
            current: Cell::new(current),
            bound: RefCell::default(),
            preview: Cell::default(),
            on_range: Rc::clone(&callbacks.on_range),
        });
        let model = gio::ListStore::new::<gio::File>();
        model.extend_from_slice(series.episodes());
        self.list.set_model(gtk::SelectionModel::NONE);
        self.list.set_factory(Some(&rows.factory(callbacks)));
        self.list
            .set_model(Some(&gtk::NoSelection::new(Some(model))));
        self.range.set_rows(&rows);
        self.rows.replace(Some(rows));
    }

    fn show_marks(&self, rows: &EpisodePanelRows, current: Option<usize>, statuses: Vec<bool>) {
        rows.refresh(current, statuses);
        // The marks decide what the preview would change.
        rows.show_preview(rows.preview.get());
        self.range.update();
    }

    /// Shows other marks for the same episodes.
    pub(super) fn update_marks(&self, series: &Series, statuses: Vec<bool>) {
        let rows = self.rows.borrow().clone();
        if let Some(rows) = rows.filter(|rows| rows.series.same_episodes(series)) {
            self.show_marks(&rows, rows.current.get(), statuses);
        }
    }

    pub(super) fn focus_current(&self) -> Option<gtk::Button> {
        let current = self.rows.borrow().as_ref()?.current.get();
        self.focus_row(current.unwrap_or(0))
    }

    pub(super) fn focus_row(&self, index: usize) -> Option<gtk::Button> {
        let rows = self.rows.borrow().clone()?;
        self.list
            .scroll_to(index as u32, gtk::ListScrollFlags::FOCUS, None);
        rows.bound.borrow().get(&index).map(|row| row.open.clone())
    }
}

impl EpisodePanelRows {
    fn refresh(&self, current: Option<usize>, statuses: Vec<bool>) {
        let previous = self.current.replace(current);
        for (status, watched) in self.watched.iter().zip(statuses) {
            status.set(watched);
        }
        for (&index, row) in self.bound.borrow().iter() {
            if previous != current && (previous == Some(index) || current == Some(index)) {
                row.set_current(current == Some(index));
            }
            let watched = self.watched[index].get();
            if row.watched.is_active() != watched {
                row.watched.set_active(watched);
            }
        }
    }

    /// What a range ending at this episode would set. A gap is filled first.
    pub(super) fn range_mark(&self, last: usize) -> bool {
        !self.watched[..=last].iter().all(Cell::get)
    }

    pub(super) fn mark_range(&self, last: usize, done: RangeMarked) {
        (self.on_range)(last, self.range_mark(last), done);
    }

    pub(super) fn show_preview(&self, preview: Preview) {
        self.preview.set(preview);
        let mark = self.previewed_mark();
        for (&index, row) in self.bound.borrow().iter() {
            self.preview_row(index, row, mark);
        }
    }

    fn previewed_mark(&self) -> Option<bool> {
        let preview = self.preview.get();
        let last = preview.target.filter(|_| !preview.applied)?;
        Some(self.range_mark(last))
    }

    fn preview_row(&self, index: usize, row: &EpisodeRow, mark: Option<bool>) {
        let preview = self.preview.get();
        let change =
            mark.filter(|mark| preview.contains(index) && self.watched[index].get() != *mark);
        row.set_preview(preview, index, change);
    }

    fn factory(self: &Rc<Self>, callbacks: EpisodePanelCallbacks) -> gtk::SignalListItemFactory {
        let factory = gtk::SignalListItemFactory::new();
        let rows = self.clone();
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let index = item.position() as usize;
            item.set_activatable(false);
            item.set_focusable(false);
            let row = rows.build_row(index, &callbacks);
            item.set_child(Some(&row.container));
            rows.bound.borrow_mut().insert(index, row);
        });
        let rows = self.clone();
        factory.connect_unbind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            rows.bound.borrow_mut().remove(&(item.position() as usize));
            item.set_child(gtk::Widget::NONE);
        });
        factory
    }

    fn build_row(self: &Rc<Self>, index: usize, callbacks: &EpisodePanelCallbacks) -> EpisodeRow {
        let series = &self.series;
        let file = &series.episodes()[index];
        let filename = file
            .basename()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("Episode {}", index + 1));
        let filename_title = filename
            .rsplit_once('.')
            .map_or(filename.as_str(), |(name, _)| name);
        let (_, labels) = series.display_labels();
        let (number, title) = labels[index].row_text();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.add_css_class("episode-row");
        let button_contents = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        if let Some(number) = number {
            let number_label = gtk::Label::new(Some(number));
            number_label.add_css_class("episode-number");
            if !title.is_empty() {
                number_label.add_css_class("ordinal");
            }
            number_label.set_xalign(0.0);
            number_label.set_single_line_mode(true);
            button_contents.append(&number_label);
        }
        if !title.is_empty() {
            let title_label = gtk::Label::new(Some(title));
            title_label.add_css_class("episode-name");
            title_label.set_xalign(0.0);
            title_label.set_ellipsize(if number.is_some() {
                gtk::pango::EllipsizeMode::End
            } else {
                gtk::pango::EllipsizeMode::Middle
            });
            title_label.set_wrap(true);
            title_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            title_label.set_lines(2);
            title_label.set_hexpand(true);
            button_contents.append(&title_label);
        }
        let open = gtk::Button::new();
        open.set_child(Some(&button_contents));
        open.add_css_class("flat");
        open.add_css_class("episode-title");
        open.set_hexpand(true);
        open.set_halign(gtk::Align::Fill);
        let rows = Rc::downgrade(self);
        let on_open = Rc::clone(&callbacks.on_open);
        open.connect_clicked(move |_| {
            if rows.upgrade().is_some() {
                on_open(index);
            }
        });
        row.append(&open);
        let watched = gtk::CheckButton::new();
        watched.set_tooltip_text(Some(&format!(
            "Mark {filename} as watched or unwatched. Shift-click to include all earlier episodes."
        )));
        watched.update_property(&[gtk::accessible::Property::Label(&format!(
            "Watched: {filename}"
        ))]);
        watched.set_active(self.watched[index].get());
        let rows = Rc::downgrade(self);
        let watched_title = filename_title.to_owned();
        let on_watched = Rc::clone(&callbacks.on_watched);
        watched.connect_toggled(move |button| {
            let Some(rows) = rows.upgrade() else { return };
            // Refresh and rollback set the button to the already known value.
            let saved = &rows.watched[index];
            if saved.get() == button.is_active() {
                return;
            }
            if on_watched(&rows.series, index, button.is_active(), &watched_title) {
                saved.set(button.is_active());
            } else {
                button.set_active(saved.get());
            }
        });
        row.append(&watched);
        let row = EpisodeRow {
            container: row,
            open,
            watched,
            filename,
        };
        row.set_current(self.current.get() == Some(index));
        self.preview_row(index, &row, self.previewed_mark());
        row
    }
}
