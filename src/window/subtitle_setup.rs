//! Per-series subtitle review dialog.
//!
//! This is deliberately a review surface rather than a player prompt: choices
//! remain drafts until Save succeeds, and discovery never chooses an ambiguous
//! match for the user.

use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    sync::Arc,
};

use crate::series::Series;
use crate::subtitles::language::language_label;
use crate::subtitles::{
    self, Catalog, CatalogSearch, Episode, EpisodeFiles, Publication, SelectionStatus,
    SubtitleMode, SubtitleOverride, SubtitlePreferences, SubtitleVariant,
};

use adw::prelude::*;

mod cards;
use cards::Cards;

// Return false if the dialog was dismissed and cannot display a save error.
type SaveCompletion = Box<dyn FnOnce(Result<(), &str>) -> bool>;
type SaveHandler = Box<dyn Fn(SubtitlePreferences, SaveCompletion)>;

struct EpisodeCard {
    chooser: gtk::DropDown,
    status: gtk::Label,
    // Bind the visible menu indexes to URIs until its replacement is drawn.
    // A folder change can invalidate the scan while these rows are still live.
    choices: RefCell<CardChoices>,
}

#[derive(Default, PartialEq)]
struct CardChoices {
    uris: Vec<String>,
    labels: Vec<String>,
}

struct Review {
    dialog: glib::WeakRef<adw::Dialog>,
    parent: glib::WeakRef<adw::ApplicationWindow>,
    file_dialogs: gio::Cancellable,
    episodes: Arc<[Episode]>,
    current_index: usize,
    cards: Rc<Cards<EpisodeCard>>,
    draft: RefCell<SubtitlePreferences>,
    folder_label: gtk::Label,
    mode: gtk::DropDown,
    track_preferences: adw::ActionRow,
    language: gtk::DropDown,
    language_codes: RefCell<Vec<Option<String>>>,
    embedded_languages: Vec<String>,
    variant: gtk::DropDown,
    accept_suggestions: gtk::Button,
    message: gtk::Label,
    body: gtk::Box,
    cancel: gtk::Button,
    save: gtk::Button,
    on_save: SaveHandler,
    alive: Cell<bool>,
    syncing_rows: Cell<bool>,
    search: RefCell<CatalogSearch>,
}

/// Present the per-series subtitle review surface. All edits are local until
/// the caller accepts the complete draft through `on_save`. The series must
/// have its keys ready.
pub(super) fn present(
    parent: &adw::ApplicationWindow,
    file_dialogs: &gio::Cancellable,
    series: &Series,
    current_index: usize,
    embedded_languages: Vec<String>,
    preferences: SubtitlePreferences,
    on_save: impl Fn(SubtitlePreferences, SaveCompletion) + 'static,
) {
    let episodes: Arc<[_]> = series
        .episode_uris()
        .iter()
        .zip(series.keys())
        .map(|(uri, key)| Episode {
            key: key.clone(),
            uri: uri.clone(),
        })
        .collect();
    if episodes.is_empty() {
        return;
    }
    let (header, _) = series.display_labels();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
    body.set_margin_top(22);
    body.set_margin_bottom(18);
    body.set_margin_start(22);
    body.set_margin_end(22);
    let series_title = gtk::Label::new(Some(header.as_deref().unwrap_or("Series")));
    series_title.add_css_class("title-2");
    series_title.set_xalign(0.0);
    series_title.set_wrap(true);
    series_title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    body.append(&series_title);

    let preferences_group = adw::PreferencesGroup::new();

    let mode = dropdown(&["Automatic", "Off", "Preferred language"]);
    mode.set_widget_name("series-subtitle-mode");
    mode.set_selected(match &preferences.mode {
        SubtitleMode::Automatic => 0,
        SubtitleMode::Off => 1,
        SubtitleMode::Preferred { .. } => 2,
    });
    preferences_group.add(&preference_row("Mode", &mode));

    let initial_language = preferences.mode.preferred_language().map(str::to_owned);
    let mut initial_language_labels = vec!["Any language".to_owned()];
    if let Some(language) = initial_language.as_deref() {
        initial_language_labels.push(language_label(language));
    }
    let language_refs = initial_language_labels
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let language = dropdown(&language_refs);
    language.set_widget_name("series-subtitle-language");
    language.set_selected(if initial_language.is_some() { 1 } else { 0 });
    language.update_property(&[gtk::accessible::Property::Label(
        "Preferred subtitle language",
    )]);
    let variant = dropdown(&["Any variant", "Default", "Forced", "SDH"]);
    variant.set_widget_name("series-subtitle-variant");
    variant.update_property(&[gtk::accessible::Property::Label("Subtitle variant")]);
    if let SubtitleMode::Preferred {
        variant: choice, ..
    } = &preferences.mode
    {
        variant.set_selected(match choice {
            SubtitleVariant::Any => 0,
            SubtitleVariant::Default => 1,
            SubtitleVariant::Forced => 2,
            SubtitleVariant::Sdh => 3,
        });
    }
    let track_choices = adw::WrapBox::builder()
        .child_spacing(8)
        .line_spacing(8)
        .build();
    track_choices.append(&language);
    track_choices.append(&variant);
    let track_preferences = preference_row("Language and variant", &track_choices);
    preferences_group.add(&track_preferences);
    body.append(&preferences_group);

    let folder_row = adw::WrapBox::builder()
        .child_spacing(12)
        .line_spacing(8)
        .justify(adw::JustifyMode::Fill)
        .build();
    let folder_label = gtk::Label::new(Some(&folder_summary(preferences.folder.as_deref())));
    folder_label.set_xalign(0.0);
    folder_label.set_wrap(true);
    folder_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    folder_label.set_hexpand(true);
    folder_label.add_css_class("dim-label");
    folder_label.update_property(&[gtk::accessible::Property::Label("Subtitle search folder")]);
    let folder_button = gtk::Button::with_label("Choose Folder…");
    folder_button.set_widget_name("series-subtitle-choose-folder");
    folder_button.set_tooltip_text(Some("Choose an additional folder to search for subtitles"));
    let clear_folder = gtk::Button::with_label("Clear");
    clear_folder.set_widget_name("series-subtitle-clear-folder");
    clear_folder.set_tooltip_text(Some("Use the episode folder and its Subs folder"));
    clear_folder.set_visible(preferences.folder.is_some());
    let folder_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    folder_actions.append(&folder_button);
    folder_actions.append(&clear_folder);
    folder_row.append(&folder_label);
    folder_row.append(&folder_actions);
    body.append(&folder_row);

    let episode_section = gtk::Box::new(gtk::Orientation::Vertical, 10);
    let episodes_heading = adw::WrapBox::builder()
        .child_spacing(12)
        .line_spacing(8)
        .justify(adw::JustifyMode::Fill)
        .build();
    let episodes_title = gtk::Label::new(Some("Episodes"));
    episodes_title.add_css_class("title-4");
    episodes_title.set_xalign(0.0);
    episodes_title.set_hexpand(true);
    episodes_heading.append(&episodes_title);
    let accept_suggestions = gtk::Button::with_label("Use Suggested Matches");
    accept_suggestions.set_widget_name("series-subtitle-use-suggestions");
    accept_suggestions.set_tooltip_text(Some("Accept unique matches inferred from your chosen subtitle; you can still review every row before Save"));
    accept_suggestions.set_visible(false);
    accept_suggestions.set_sensitive(false);
    episodes_heading.append(&accept_suggestions);
    episode_section.append(&episodes_heading);

    let rows_box = gtk::Box::new(gtk::Orientation::Vertical, 10);
    rows_box.set_widget_name("series-subtitle-episode-list");
    rows_box.set_accessible_role(gtk::AccessibleRole::List);
    episode_section.append(&rows_box);
    body.append(&episode_section);

    let body_scroller = gtk::ScrolledWindow::new();
    body_scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    body_scroller.set_vexpand(true);
    body_scroller.set_min_content_height(36);
    body_scroller.set_overlay_scrolling(false);
    body_scroller.set_child(Some(&body));
    content.append(&body_scroller);

    let message = gtk::Label::new(None);
    message.set_xalign(0.0);
    message.set_wrap(true);
    message.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    message.add_css_class("error");
    message.set_visible(false);
    content.append(&message);

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.set_margin_top(12);
    footer.set_margin_bottom(12);
    footer.set_margin_start(22);
    footer.set_margin_end(22);
    footer.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    cancel.set_widget_name("series-subtitle-cancel");
    let save = gtk::Button::with_label("Save");
    save.set_widget_name("series-subtitle-save");
    save.add_css_class("suggested-action");
    footer.append(&cancel);
    footer.append(&save);
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    content.append(&footer);

    let dialog = adw::Dialog::builder()
        .title("Series Subtitles")
        .content_width(680)
        .content_height(560)
        .child(&content)
        .build();

    let dialog_weak = glib::WeakRef::new();
    dialog_weak.set(Some(&dialog));
    let parent_weak = glib::WeakRef::new();
    parent_weak.set(Some(parent));
    let episode_count = episodes.len();
    let review = Rc::new_cyclic(|review: &Weak<Review>| Review {
        dialog: dialog_weak,
        parent: parent_weak,
        file_dialogs: file_dialogs.clone(),
        episodes,
        current_index,
        cards: Cards::new(body_scroller, body.clone(), &rows_box, episode_count, {
            let review = review.clone();
            move |index| Some(make_episode_card(&review.upgrade()?, index))
        }),
        draft: RefCell::new(preferences),
        folder_label,
        mode,
        track_preferences,
        language,
        language_codes: RefCell::new(vec![None, initial_language]),
        embedded_languages,
        variant,
        accept_suggestions,
        message,
        body,
        cancel,
        save,
        on_save: Box::new(on_save),
        alive: Cell::new(true),
        syncing_rows: Cell::new(false),
        search: RefCell::default(),
    });

    bind_controls(&review, folder_button, clear_folder);
    review.cards.start();
    start_scan(&review);
    dialog.present(Some(parent));
}

fn bind_controls(review: &Rc<Review>, folder_button: gtk::Button, clear_folder: gtk::Button) {
    let weak = Rc::downgrade(review);
    review.save.connect_clicked(move |_| {
        let Some(review) = weak.upgrade() else { return };
        if !review.alive.get() || !review.save.is_sensitive() {
            return;
        }
        let mut draft = review.draft.borrow().clone();
        draft.mode = mode_from_controls(&review);
        review.body.set_sensitive(false);
        review.save.set_sensitive(false);
        review.save.set_label("Saving…");
        review.cancel.set_label("Close");
        let weak = Rc::downgrade(&review);
        (review.on_save)(
            draft,
            Box::new(move |result| {
                let Some(review) = weak.upgrade().filter(|review| review.alive.get()) else {
                    return false;
                };
                match result {
                    Ok(()) => {
                        review.retire();
                        if let Some(dialog) = review.dialog.upgrade() {
                            dialog.close();
                        }
                    }
                    Err(error) => {
                        review.body.set_sensitive(true);
                        review.save.set_sensitive(true);
                        review.save.set_label("Save");
                        review.cancel.set_label("Cancel");
                        show_message(&review, error);
                    }
                }
                true
            }),
        );
    });

    let weak = Rc::downgrade(review);
    review.accept_suggestions.connect_clicked(move |_| {
        let Some(review) = weak.upgrade().filter(|review| review.alive.get()) else { return };
        let Some(catalog) = review.search.borrow().current() else {
            return;
        };
        let accepted = catalog.accept_suggestions(&mut review.draft.borrow_mut());
        review.message.set_text(&format!("Accepted {accepted} unique suggestions into this draft. Review the rows and Save to apply them."));
        review.message.remove_css_class("error");
        review.message.add_css_class("dim-label");
        review.message.set_visible(true);
        review.refresh_rows(None);
    });

    let weak = Rc::downgrade(review);
    review.cancel.connect_clicked(move |_| {
        if let Some(review) = weak.upgrade() {
            review.retire();
            if let Some(dialog) = review.dialog.upgrade() {
                dialog.close();
            }
        }
    });
    // This signal keeps Review alive for the dialog's lifetime. Review stores
    // only weak references back to the dialog and parent, so it cannot cycle.
    let review_anchor = review.clone();
    let Some(dialog) = review.dialog.upgrade() else {
        return;
    };
    dialog.connect_closed(move |_| review_anchor.retire());

    let weak = Rc::downgrade(review);
    let clear_button = clear_folder.downgrade();
    folder_button.connect_clicked(move |_| {
        let Some(review) = weak.upgrade().filter(|review| review.alive.get()) else {
            return;
        };
        let dialog = gtk::FileDialog::builder()
            .title("Choose Subtitle Folder")
            .accept_label("Choose")
            .modal(false)
            .build();
        if let Some(folder) = review
            .episodes
            .first()
            .and_then(|episode| gio::File::for_uri(&episode.uri).parent())
        {
            dialog.set_initial_folder(Some(&folder));
        }
        let Some(parent) = review.parent.upgrade() else {
            return;
        };
        let weak = Rc::downgrade(&review);
        let clear_button = clear_button.clone();
        dialog.select_folder(Some(&parent), Some(&review.file_dialogs), move |result| {
            let (Some(review), Ok(folder)) = (weak.upgrade(), result) else {
                return;
            };
            if !review.alive.get() || !review.save.is_sensitive() {
                return;
            }
            review.draft.borrow_mut().folder = Some(folder.uri().to_string());
            review
                .folder_label
                .set_text(&folder_summary(review.draft.borrow().folder.as_deref()));
            if let Some(button) = clear_button.upgrade() {
                button.set_visible(true);
            }
            start_scan(&review);
        });
    });

    let weak = Rc::downgrade(review);
    clear_folder.connect_clicked(move |button| {
        let Some(review) = weak.upgrade().filter(|review| review.alive.get()) else {
            return;
        };
        review.draft.borrow_mut().folder = None;
        review.folder_label.set_text(&folder_summary(None));
        button.set_visible(false);
        start_scan(&review);
    });

    let weak = Rc::downgrade(review);
    review.mode.connect_selected_notify(move |_| {
        if let Some(review) = weak.upgrade() {
            sync_preference_visibility(&review);
            review.draft.borrow_mut().mode = mode_from_controls(&review);
            review.refresh_rows(None);
        }
    });
    let weak = Rc::downgrade(review);
    review.language.connect_selected_notify(move |_| {
        if let Some(review) = weak.upgrade() {
            if review.syncing_rows.get() {
                return;
            }
            review.draft.borrow_mut().mode = mode_from_controls(&review);
            review.refresh_rows(None);
        }
    });
    let weak = Rc::downgrade(review);
    review.variant.connect_selected_notify(move |_| {
        if let Some(review) = weak.upgrade() {
            if review.syncing_rows.get() {
                return;
            }
            review.draft.borrow_mut().mode = mode_from_controls(&review);
            review.refresh_rows(None);
        }
    });
    sync_preference_visibility(review);
}

fn sync_preference_visibility(review: &Review) {
    let preferred = review.mode.selected() == 2;
    review.track_preferences.set_visible(preferred);
}

fn mode_from_controls(review: &Review) -> SubtitleMode {
    match review.mode.selected() {
        1 => SubtitleMode::Off,
        2 => {
            let language = review
                .language_codes
                .borrow()
                .get(review.language.selected() as usize)
                .cloned()
                .flatten();
            let variant = match review.variant.selected() {
                1 => SubtitleVariant::Default,
                2 => SubtitleVariant::Forced,
                3 => SubtitleVariant::Sdh,
                _ => SubtitleVariant::Any,
            };
            let draft = review.draft.borrow();
            if let SubtitleMode::Preferred {
                language: current,
                variant: kind,
                ..
            } = &draft.mode
                && current == &language
                && kind == &variant
            {
                return draft.mode.clone();
            }
            SubtitleMode::Preferred {
                language,
                variant,
                track: None,
            }
        }
        _ => SubtitleMode::Automatic,
    }
}

// Only changes to the search roots or naming pattern supersede a scan.
// Existing dropdowns keep their own URI lists until the replacement arrives.
fn start_scan(review: &Rc<Review>) {
    let generation = review.search.borrow_mut().begin();
    update_suggestion_accept_button(review);

    let episodes = review.episodes.clone();
    let preferences = review.draft.borrow().clone();
    let weak = Rc::downgrade(review);
    glib::spawn_future_local(async move {
        let mut result = gio::spawn_blocking(move || Catalog::scan(&episodes, &preferences)).await;
        loop {
            let Some(review) = weak.upgrade().filter(|review| review.alive.get()) else {
                return;
            };
            let publication =
                review
                    .search
                    .borrow_mut()
                    .receive(generation, result, &review.draft.borrow());
            match publication {
                Ok(Publication::Superseded) => return,
                Ok(Publication::Verify(check)) => {
                    drop(review);
                    result = gio::spawn_blocking(move || check.run()).await;
                }
                Ok(Publication::Ready(catalog)) => {
                    update_languages(&review, &catalog);
                    review.refresh_rows(None);
                    return;
                }
                Err(error) => {
                    show_message(
                        &review,
                        &format!("Could not scan subtitle folders: {error:?}"),
                    );
                    return;
                }
            }
        }
    });
}

fn update_suggestion_accept_button(review: &Review) {
    let count = review.search.borrow().current().map_or(0, |catalog| {
        catalog.suggestion_count(&review.draft.borrow())
    });
    review.accept_suggestions.set_sensitive(count > 0);
    review.accept_suggestions.set_visible(count > 0);
    review
        .accept_suggestions
        .set_label(&format!("Use Suggested Matches ({count})"));
}

fn update_languages(review: &Review, catalog: &Catalog) {
    let selected = review
        .draft
        .borrow()
        .mode
        .preferred_language()
        .map(str::to_owned);
    let mut codes = vec![None];
    for language in review
        .embedded_languages
        .iter()
        .cloned()
        .chain(catalog.languages().filter_map(nonempty))
    {
        if !codes
            .iter()
            .flatten()
            .any(|code: &String| code.eq_ignore_ascii_case(&language))
        {
            codes.push(Some(language));
        }
    }
    if let Some(selected) = selected.as_deref()
        && !codes
            .iter()
            .flatten()
            .any(|code| code.eq_ignore_ascii_case(selected))
    {
        codes.push(Some(selected.to_owned()));
    }
    codes[1..].sort_by_key(|code| {
        code.as_deref()
            .map(language_label)
            .unwrap_or_default()
            .to_lowercase()
    });
    let labels = codes
        .iter()
        .map(|code| {
            code.as_deref()
                .map(language_label)
                .unwrap_or_else(|| "Any language".to_owned())
        })
        .collect::<Vec<_>>();
    let refs = labels.iter().map(String::as_str).collect::<Vec<_>>();
    let selected_index = selected
        .as_deref()
        .and_then(|selected| {
            codes.iter().position(|code| {
                code.as_deref()
                    .is_some_and(|code| code.eq_ignore_ascii_case(selected))
            })
        })
        .unwrap_or(0);
    review.language_codes.replace(codes);
    review.syncing_rows.set(true);
    review
        .language
        .set_model(Some(&gtk::StringList::new(&refs)));
    review.language.set_selected(selected_index as u32);
    review.syncing_rows.set(false);
}

impl Review {
    /// The dialog is on its way out, so nothing may change it any more.
    fn retire(&self) {
        self.alive.set(false);
        self.cards.stop();
    }

    fn refresh_rows(&self, changed: Option<&str>) {
        update_suggestion_accept_button(self);
        if self.search.borrow().current().is_none() {
            return;
        }
        for (index, card) in self.cards.built() {
            if changed.is_none_or(|key| key == self.episodes[index].key) {
                self.refresh_card(index, &card);
            }
        }
    }

    fn refresh_card(&self, index: usize, card: &EpisodeCard) {
        let key = &self.episodes[index].key;
        let contents = {
            let catalog = self.search.borrow().current();
            let files = catalog.as_ref().and_then(|catalog| catalog.episode(key));
            card_contents(files, key, &self.draft.borrow())
        };
        let syncing = self.syncing_rows.replace(true);
        card.show(contents);
        self.syncing_rows.set(syncing);
    }
}

fn make_episode_card(review: &Rc<Review>, index: usize) -> (gtk::Widget, EpisodeCard) {
    let filename = episode_label(&review.episodes[index].uri);
    let panel = gtk::Box::new(gtk::Orientation::Vertical, 8);
    panel.add_css_class("card");
    panel.add_css_class("subtitle-episode-card");
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let title = gtk::Label::new(Some(&filename));
    title.set_xalign(0.0);
    title.set_hexpand(true);
    title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    title.add_css_class("heading");
    title.update_property(&[gtk::accessible::Property::Label(&format!(
        "Subtitle choice for {filename}"
    ))]);
    top.append(&title);
    if index == review.current_index {
        let badge = gtk::Label::new(Some("Current"));
        badge.add_css_class("dim-label");
        top.append(&badge);
    }
    panel.append(&top);

    let controls = adw::WrapBox::builder()
        .child_spacing(8)
        .line_spacing(8)
        .wrap_policy(adw::WrapPolicy::Minimum)
        .justify(adw::JustifyMode::Fill)
        .justify_last_line(true)
        .build();
    let chooser = dropdown(&[]);
    chooser.set_hexpand(true);
    chooser.set_widget_name("series-subtitle-episode");
    chooser.update_property(&[gtk::accessible::Property::Label(&format!(
        "Subtitle for {filename}"
    ))]);
    let choose_file = gtk::Button::with_label("Choose File…");
    choose_file.set_widget_name("series-subtitle-choose-file");
    choose_file.set_tooltip_text(Some(
        "Choose a subtitle file for this episode and suggest sibling matches",
    ));
    controls.append(&chooser);
    controls.append(&choose_file);
    panel.append(&controls);

    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_wrap(true);
    status.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    status.add_css_class("dim-label");
    status.set_widget_name("series-subtitle-episode-status");
    status.update_property(&[gtk::accessible::Property::Label(&format!(
        "Subtitle match status for {filename}"
    ))]);
    panel.append(&status);
    let card = EpisodeCard {
        chooser,
        status,
        choices: RefCell::default(),
    };
    review.refresh_card(index, &card);
    bind_card_actions(review, index, &card.chooser, &choose_file);
    (panel.upcast(), card)
}

struct CardContents {
    choices: CardChoices,
    selected: u32,
    status: String,
}

impl EpisodeCard {
    fn show(&self, contents: CardContents) {
        if *self.choices.borrow() != contents.choices {
            let labels: Vec<_> = contents.choices.labels.iter().map(String::as_str).collect();
            let model = gtk::StringList::new(&labels);
            self.choices.replace(contents.choices);
            self.chooser.set_model(Some(&model));
        }
        self.chooser.set_selected(contents.selected);
        self.status.set_text(&contents.status);
    }
}

fn card_contents(
    files: Option<&EpisodeFiles>,
    key: &str,
    draft: &SubtitlePreferences,
) -> CardContents {
    let mut labels = vec!["Automatic choice".to_owned(), "Off".to_owned()];
    let mut uris = Vec::new();
    if let Some(files) = files {
        for file in files.choices() {
            labels.push(file.label.clone());
            uris.push(file.uri.clone());
        }
        for file in files.suggestions() {
            labels.push(format!("Review suggestion: {}", file.label));
            uris.push(file.uri.clone());
        }
    }
    let correction = draft.overrides.get(key);
    let selected = match correction {
        Some(SubtitleOverride::Off) => 1,
        Some(SubtitleOverride::File { uri }) if files.is_some() => uris
            .iter()
            .position(|known| known == uri)
            .map(|index| index as u32 + 2)
            .unwrap_or_else(|| {
                // A missing override needs its own row so choosing Automatic
                // emits a change and clears it from the draft.
                let index = labels.len() as u32;
                labels.push(format!("{} (unavailable)", episode_label(uri)));
                index
            }),
        _ => 0,
    };
    let status = match files {
        Some(files) => status_text(files, draft, correction),
        None => "Looking for subtitle files…".to_owned(),
    };
    CardContents {
        choices: CardChoices { uris, labels },
        selected,
        status,
    }
}

fn status_text(
    files: &EpisodeFiles,
    draft: &SubtitlePreferences,
    correction: Option<&SubtitleOverride>,
) -> String {
    let selection = files.selection(draft);
    match selection.status {
        SelectionStatus::Automatic if !files.suggestions().is_empty() => {
            "Possible matches from your chosen subtitle are listed for review. Choose one to confirm it.".to_owned()
        }
        SelectionStatus::Automatic => selection.candidate().map_or_else(
            || "Automatic: no subtitle match found.".to_owned(),
            |file| format!("Automatic choice: {}", file.label),
        ),
        SelectionStatus::Preferred => selection.candidate().map_or_else(
            || "No match for these preferences; no subtitle will be selected.".to_owned(),
            |file| format!("Preferred choice: {}", file.label),
        ),
        SelectionStatus::Manual => selection.candidate().map_or_else(
            || "Selected subtitle file is unavailable.".to_owned(),
            |file| format!("Selected file: {}", file.label),
        ),
        SelectionStatus::Unavailable => {
            "Saved subtitle file is unavailable. Choose a replacement or clear this episode override.".to_owned()
        }
        SelectionStatus::Off if matches!(correction, Some(SubtitleOverride::Off)) => {
            "Subtitles are turned off for this episode.".to_owned()
        }
        SelectionStatus::Off => {
            "Subtitles are turned off by the series preference; saved episode choices are retained.".to_owned()
        }
        SelectionStatus::Incomplete => {
            "Scanning was incomplete. Review any suggestions before choosing them.".to_owned()
        }
        SelectionStatus::Ambiguous => "Several possible matches need your review.".to_owned(),
        SelectionStatus::Missing if draft.mode.preferred_language().is_some() => {
            "No matching file. Embedded subtitles will be checked during playback.".to_owned()
        }
        SelectionStatus::Missing => "No matching subtitle file found.".to_owned(),
    }
}

fn bind_card_actions(
    review: &Rc<Review>,
    index: usize,
    chooser: &gtk::DropDown,
    choose_file: &gtk::Button,
) {
    let weak = Rc::downgrade(review);
    let episode_key = review.episodes[index].key.clone();
    chooser.connect_selected_notify(move |chooser| {
        let Some(review) = weak.upgrade().filter(|review| review.alive.get()) else {
            return;
        };
        if review.syncing_rows.get() {
            return;
        }
        let selected = chooser.selected();
        let mut draft = review.draft.borrow_mut();
        match selected {
            0 => {
                draft.overrides.remove(&episode_key);
            }
            1 => {
                draft
                    .overrides
                    .insert(episode_key.clone(), SubtitleOverride::Off);
            }
            n => {
                let candidate_uri = review
                    .cards
                    .built()
                    .get(&index)
                    .and_then(|card| card.choices.borrow().uris.get(n as usize - 2).cloned());
                if let Some(uri) = candidate_uri {
                    draft
                        .overrides
                        .insert(episode_key.clone(), SubtitleOverride::File { uri });
                }
            }
        }
        drop(draft);
        // GTK is still using the model of this chooser. A refresh can replace
        // it, for example once a missing file no longer needs its own row.
        let weak = weak.clone();
        let episode_key = episode_key.clone();
        glib::idle_add_local_once(move || {
            if let Some(review) = weak.upgrade().filter(|review| review.alive.get()) {
                review.refresh_rows(Some(&episode_key));
            }
        });
    });

    let weak = Rc::downgrade(review);
    let episode = review.episodes[index].clone();
    choose_file.connect_clicked(move |_| {
        let selected_episode = episode.clone();
        let Some(review) = weak.upgrade().filter(|review| review.alive.get()) else {
            return;
        };
        let dialog = gtk::FileDialog::builder()
            .title("Choose Episode Subtitle")
            .accept_label("Use Subtitle")
            .modal(false)
            .build();
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Subtitle files"));
        for suffix in subtitles::SUBTITLE_EXTENSIONS {
            filter.add_suffix(suffix);
        }
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        dialog.set_filters(Some(&filters));
        dialog.set_default_filter(Some(&filter));
        if let Some(folder) = gio::File::for_uri(&selected_episode.uri).parent() {
            dialog.set_initial_folder(Some(&folder));
        }
        let Some(parent) = review.parent.upgrade() else {
            return;
        };
        let weak = Rc::downgrade(&review);
        dialog.open(Some(&parent), Some(&review.file_dialogs), move |result| {
            let (Some(review), Ok(file)) = (weak.upgrade(), result) else {
                return;
            };
            if !review.alive.get() || !review.save.is_sensitive() {
                return;
            }
            let uri = file.uri().to_string();
            let episode_key = selected_episode.key.clone();
            let episode_uri = selected_episode.uri.clone();
            let mut draft = review.draft.borrow_mut();
            draft.overrides.insert(
                episode_key.clone(),
                SubtitleOverride::File { uri: uri.clone() },
            );
            draft.seed = Some(subtitles::SubtitleSeed {
                episode_key,
                episode_uri,
                subtitle_uri: uri,
            });
            drop(draft);
            review.message.set_text(
                "Suggested matches are ready to review. Save applies the reviewed choices.",
            );
            review.message.remove_css_class("error");
            review.message.add_css_class("dim-label");
            review.message.set_visible(true);
            start_scan(&review);
        });
    });
}

fn show_message(review: &Review, text: &str) {
    review.message.set_text(text);
    review.message.remove_css_class("dim-label");
    review.message.add_css_class("error");
    review.message.set_visible(true);
}

fn preference_row(label: &str, control: &impl IsA<gtk::Widget>) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(label)
        .use_markup(false)
        .build();
    control.set_valign(gtk::Align::Center);
    row.add_suffix(control);
    row
}

fn dropdown(items: &[&str]) -> gtk::DropDown {
    let model = gtk::StringList::new(items);
    let dropdown = gtk::DropDown::new(Some(model), None::<gtk::Expression>);
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, object| {
        let item = object.downcast_ref::<gtk::ListItem>().unwrap();
        let label = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        item.set_child(Some(&label));
    });
    factory.connect_bind(|_, object| {
        let item = object.downcast_ref::<gtk::ListItem>().unwrap();
        let label = item.child().and_downcast::<gtk::Label>().unwrap();
        let text = item
            .item()
            .and_downcast::<gtk::StringObject>()
            .unwrap()
            .string();
        label.set_text(&text);
        label.set_tooltip_text(Some(&text));
    });
    if let Some(list_factory) = dropdown.factory() {
        dropdown.set_list_factory(Some(&list_factory));
    }
    dropdown.set_factory(Some(&factory));
    dropdown
}

fn folder_summary(uri: Option<&str>) -> String {
    uri.and_then(|uri| gio::File::for_uri(uri).basename())
        .map(|name| format!("Additional folder: {}", name.to_string_lossy()))
        .unwrap_or_else(|| "Search beside episodes and in Subs folders".to_owned())
}

fn episode_label(uri: &str) -> String {
    gio::File::for_uri(uri)
        .basename()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| uri.to_owned())
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}
