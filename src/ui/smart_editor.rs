//! The editor of a smart playlist: its search set with buttons and a few fields
//! instead of typed (`library::smart` reads a search into the conditions shown here
//! and writes them back). The same window on a desk and on a phone; on a phone it
//! stands in the upper part of the screen and scrolls above the keyboard.
use super::{ListState, Nav, OneumApp, theme};
use crate::app::settings::{
    MAX_SMART_NAME_CHARS, MAX_SMART_PLAYLISTS, MAX_SMART_QUERY_CHARS, Pin, Settings, SmartPlaylist,
    kept_search, tidy_text,
};
use crate::i18n::Lang;
use crate::library::SortKey;
use crate::library::smart::{ORDERS, Plays, Rules, Stars};
use eframe::egui::{self, RichText};
use std::collections::HashMap;

/// How many of the library's genres are offered to be chosen with a tap.
const GENRES_OFFERED: usize = 8;
/// How many of the library's codecs are offered (after lossless and lossy).
const CODECS_OFFERED: usize = 6;

/// The editor while it is open.
pub(super) struct SmartEditor {
    name: String,
    /// The smart playlist that is being changed, by its name; `None`: a new one.
    original: Option<String>,
    rules: Rules,
    /// The years as they stand in their fields.
    year_from: String,
    year_to: String,
    /// The minutes of the length as they stand in their fields.
    length_from: String,
    length_to: String,
    /// The name's field takes the keyboard when the editor opens (a new playlist on a
    /// desk; on a phone the keyboard would cover half of what there is to choose).
    focus: bool,
    /// The conditions are shown from their top in the first frame: the place they
    /// were scrolled to is kept by their id, from the editor that was open before.
    from_top: bool,
    /// The genres of the library with the most songs.
    genres: Vec<String>,
    /// The codecs of the library with the most songs: as shown, and as searched for.
    codecs: Vec<(String, String)>,
    /// How many songs a search finds: the search, the library generation it was
    /// counted in, and the count.
    counted: Option<(String, u64, usize)>,
    /// Where what can be pressed was drawn last, by a name (for verification).
    shown: Vec<(String, egui::Rect)>,
}

impl SmartEditor {
    /// The search the editor's conditions make, whole: one that is longer than a
    /// search can be kept is not cut (its end, where the order and the number of
    /// songs stand, would go, or be left as a stray word) but cannot be saved.
    fn query(&self) -> String {
        tidy_text(&self.rules.query(), usize::MAX)
    }

    /// What a dump of the app's state tells of the open editor.
    pub(super) fn state(&self) -> serde_json::Value {
        let shown: serde_json::Map<String, serde_json::Value> = self
            .shown
            .iter()
            .map(|(name, rect)| {
                (
                    name.clone(),
                    serde_json::json!([rect.left(), rect.top(), rect.width(), rect.height()]),
                )
            })
            .collect();
        serde_json::json!({
            "name": self.name,
            "original": self.original,
            "query": self.query(),
            "songs": self.counted.as_ref().map(|(_, _, songs)| *songs),
            "too_long": too_long(&self.query()),
            "shown": shown,
        })
    }
}

/// The codecs of a library with the most songs first (of as many, by name): as they
/// are shown, and as a `format:` value. The kinds of DSD are one.
fn codec_entries(tracks: &[std::sync::Arc<crate::model::Track>]) -> Vec<(String, String)> {
    let mut found: Vec<(String, usize)> = Vec::new();
    for track in tracks {
        let codec = if track.codec.starts_with("DSD") {
            "DSD"
        } else {
            track.codec.trim()
        };
        if codec.is_empty() {
            continue;
        }
        match found.iter_mut().find(|(known, _)| known == codec) {
            Some((_, songs)) => *songs += 1,
            None => found.push((codec.to_string(), 1)),
        }
    }
    found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    found
        .into_iter()
        .map(|(codec, _)| {
            let value = crate::library::normalize(&codec);
            (codec, value)
        })
        .collect()
}

/// A `format:` value as the format row knows it: lowercase, and the other words for
/// lossless, lossy and hi-res as the ones the row writes.
fn format_value(text: &str) -> String {
    match crate::library::normalize(text.trim()).as_str() {
        "무손실" => "lossless".into(),
        "손실" => "lossy".into(),
        "hi-res" | "하이레조" | "고해상도" => "hires".into(),
        other => other.to_string(),
    }
}

/// A field of the editor that is typed into: `hint` shows while it is empty, `name` is
/// what a screen reader says it is.
fn text_field(
    ui: &mut egui::Ui,
    text: &mut String,
    hint: &str,
    name: &str,
    key: &str,
    width: f32,
    touch: bool,
) -> egui::Response {
    let mut edit = egui::TextEdit::singleline(text)
        .hint_text(hint)
        .desired_width(width)
        .id(egui::Id::unique(("oneum-smart", key.to_string())));
    if touch {
        edit = edit
            .font(egui::FontId::proportional(17.0))
            .margin(egui::Margin::symmetric(10, 9));
    }
    let response = ui.add(edit);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, name));
    response
}

/// Whether a search is longer than one can be kept.
fn too_long(query: &str) -> bool {
    kept_search(query).is_err()
}

/// What is said of a search that is too long to keep, with its length.
fn too_long_text(lang: Lang, length: usize) -> String {
    format!(
        "{} ({length} / {MAX_SMART_QUERY_CHARS})",
        lang.strings().smart_too_long
    )
}

/// What a row of choices says for a number of days.
fn days_label(lang: Lang, days: u32) -> String {
    match (lang, days) {
        (Lang::Ko, 365) => "1년".into(),
        (Lang::Ko, 180) => "6개월".into(),
        (Lang::Ko, days) => format!("{days}일"),
        (Lang::En, 365) => "1 year".into(),
        (Lang::En, 180) => "6 months".into(),
        (Lang::En, 1) => "1 day".into(),
        (Lang::En, days) => format!("{days} days"),
    }
}

/// What the row "last played over" says for a number of days.
fn over_label(lang: Lang, days: u32) -> String {
    let span = days_label(lang, days);
    match lang {
        Lang::Ko => format!("{span} 넘음"),
        Lang::En => format!("{span} ago"),
    }
}

/// A row of choices of which one holds: a button each, the one that holds filled.
/// Says whether another was chosen.
fn choices<T: PartialEq + Clone>(
    ui: &mut egui::Ui,
    touch: bool,
    key: &str,
    shown: &mut Vec<(String, egui::Rect)>,
    current: &mut T,
    options: &[(String, T)],
) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
        for (nth, (label, value)) in options.iter().enumerate() {
            let selected = current == value;
            let button = egui::Button::selectable(selected, label.as_str())
                .min_size(egui::vec2(0.0, if touch { 36.0 } else { 24.0 }));
            let response = ui.add(button);
            shown.push((format!("{key}:{nth}"), response.rect));
            if response.clicked() && !selected {
                *current = value.clone();
                changed = true;
            }
        }
    });
    changed
}

/// Takes the smart playlist `name` out of what the window keeps: the playlist itself,
/// its pin, the state of its list, and its place among the views Back leads to. (The
/// Back button is there while there is something to go back to: a playlist deleted
/// while an album reached from it was open stayed among those, and the button was
/// shown for it and did nothing. A deleted playlist is taken out the same way when
/// the library tells of it.)
fn forget_smart(
    name: &str,
    settings: &mut Settings,
    views: &mut HashMap<Nav, ListState>,
    history: &mut Vec<Nav>,
) {
    let gone = Nav::Smart(name.to_string());
    settings
        .pinned
        .retain(|pin| *pin != Pin::Smart(name.to_string()));
    settings.smart_playlists.retain(|smart| smart.name != name);
    views.remove(&gone);
    history.retain(|nav| *nav != gone);
}

impl OneumApp {
    /// Opens the editor: for the smart playlist of that name, or for a new one.
    pub(super) fn open_smart_editor(&mut self, original: Option<&str>) {
        let existing = original.and_then(|name| {
            self.settings
                .smart_playlists
                .iter()
                .find(|smart| smart.name == name)
                .cloned()
        });
        let rules = Rules::of(existing.as_ref().map_or("", |smart| smart.query.as_str()));
        let year = |year: Option<u16>| year.map(|year| year.to_string()).unwrap_or_default();
        let mut codecs = codec_entries(&self.snapshot.tracks);
        codecs.truncate(CODECS_OFFERED);
        let mut genres = super::lists::name_entries(&self.snapshot.tracks, super::NameKind::Genre);
        // (Stable: those with as many songs stay in the order of their names.)
        genres.sort_by_key(|genre| std::cmp::Reverse(genre.songs));
        self.smart_editor = Some(SmartEditor {
            name: existing
                .as_ref()
                .map(|smart| smart.name.clone())
                .unwrap_or_default(),
            original: existing.map(|smart| smart.name),
            year_from: year(rules.year_from),
            year_to: year(rules.year_to),
            length_from: year(rules.length_from),
            length_to: year(rules.length_to),
            rules,
            focus: original.is_none() && !self.phone_mode,
            from_top: true,
            genres: genres
                .into_iter()
                .take(GENRES_OFFERED)
                .map(|genre| genre.name)
                .collect(),
            codecs,
            counted: None,
            shown: Vec::new(),
        });
    }

    /// Whether the editor is open.
    pub(super) fn smart_editor_open(&self) -> bool {
        self.smart_editor.is_some()
    }

    /// A form is open over the window (a smart playlist's conditions, a network
    /// folder): it takes the keys and the gestures, as a dialog does.
    pub(super) fn form_open(&self) -> bool {
        self.smart_editor.is_some()
            || self.folder_form.is_some()
            || self.relink_open()
            || self.duplicates_open()
            || self.correct_open()
    }

    /// What a dump of the app's state tells of the editor (`null`: not open).
    pub(super) fn smart_editor_state(&self) -> serde_json::Value {
        self.smart_editor
            .as_ref()
            .map_or(serde_json::Value::Null, SmartEditor::state)
    }

    /// The ＋ of a search field (on a desk and on a phone): asks under which name the
    /// search is to be kept as a smart playlist. The search is kept as it was typed:
    /// one that is too long is not cut to fit (the list would hold other songs than
    /// the search showed), it stays in the field and its length is told.
    pub(super) fn offer_to_keep_search(&mut self, typed: &str) {
        match kept_search(typed) {
            Ok(query) if query.is_empty() => {}
            Ok(query) => {
                self.dialog = Some(super::Dialog::smart_playlist(&query, query.clone(), None));
            }
            Err(length) => self.warn_toast(too_long_text(self.lang, length)),
        }
    }

    /// Deletes the smart playlist of that name (asked first: see `Dialog::DeleteSmart`),
    /// its pin with it; a page that shows it goes back to all songs.
    pub(super) fn delete_smart(&mut self, name: String) {
        forget_smart(
            &name,
            &mut self.settings,
            &mut self.views,
            &mut self.history,
        );
        if self.nav == Nav::Smart(name) {
            self.go(Nav::Songs);
        }
    }

    /// Keeps a smart playlist as the editor leaves it. One that was changed keeps its
    /// place in the list (and its pin, under a new name too). (A name another one has
    /// is not taken: the editor does not save it.)
    fn save_smart(&mut self, name: &str, query: &str, original: Option<String>) {
        let name = tidy_text(name, MAX_SMART_NAME_CHARS);
        // (A search that is too long is not cut to fit: the editor does not save it.)
        let Ok(query) = kept_search(query) else {
            return;
        };
        if name.is_empty() || query.is_empty() {
            return;
        }
        let list = &mut self.settings.smart_playlists;
        match original.filter(|old| list.iter().any(|smart| &smart.name == old)) {
            Some(old) => {
                list.retain(|smart| smart.name != name || smart.name == old);
                if let Some(smart) = list.iter_mut().find(|smart| smart.name == old) {
                    smart.name = name.clone();
                    smart.query = query;
                }
                if old != name {
                    super::repoint_pin(
                        &mut self.settings.pinned,
                        &Pin::Smart(old.clone()),
                        Pin::Smart(name.clone()),
                    );
                    self.views.remove(&Nav::Smart(old));
                }
            }
            None => {
                list.retain(|smart| smart.name != name);
                if list.len() < MAX_SMART_PLAYLISTS {
                    list.push(SmartPlaylist {
                        name: name.clone(),
                        query,
                    });
                }
            }
        }
        if self.phone_mode {
            self.phone_open(Nav::Smart(name));
        } else {
            self.go(Nav::Smart(name));
        }
    }

    /// Draws the editor, if it is open.
    pub(super) fn smart_editor_window(&mut self, ctx: &egui::Context) {
        let Some(mut editor) = self.smart_editor.take() else {
            return;
        };
        let s = self.s();
        let lang = self.lang;
        let touch = self.phone_mode;
        // (A new one beyond the most that are kept would be lost without a word.)
        let full = !self
            .settings
            .smart_playlist_fits(&editor.name, editor.original.as_deref());
        // (Saved under another one's name, that one would be lost without a word.)
        let taken = self
            .settings
            .smart_name_taken(&editor.name, editor.original.as_deref());
        let modal = self.modal(ctx, egui::Id::unique("oneum-smart-editor"));
        let width = 460.0_f32.min(ctx.content_rect().width() - 56.0);
        // What is above and below the conditions (the title, the search and the
        // buttons) always shows; the conditions scroll where they do not fit: in a
        // low window, and on a phone above its keyboard.
        let around = if touch { 260.0 } else { 150.0 };
        let room = if touch {
            let gap = super::dialogs::phone_dialog_gap(ctx);
            super::dialogs::phone_dialog_room(ctx, gap) - around
        } else {
            ctx.content_rect().height() - around - 100.0
        }
        .max(96.0);
        let (mut cancel, mut save) = (false, false);
        editor.shown.clear();
        let dim = |ui: &egui::Ui| theme::dim(ui);
        let shown = modal.show(ctx, |ui| {
            ui.set_width(width);
            ui.label(
                RichText::new(if editor.original.is_some() {
                    s.smart_playlist
                } else {
                    s.smart_new
                })
                .font(theme::semibold(if touch { 18.0 } else { 16.0 }))
                .strong(),
            );
            ui.add_space(8.0);
            // A field that is typed into: its rectangle is noted, and it is brought
            // into what shows when it takes the keyboard. A screen reader is told
            // `name`, which says what the field is for where the hint alone does not
            // (two fields that both say "From").
            let field = |ui: &mut egui::Ui,
                         shown: &mut Vec<(String, egui::Rect)>,
                         text: &mut String,
                         hint: &str,
                         name: &str,
                         key: &str,
                         width: f32| {
                let response = text_field(ui, text, hint, name, key, width, touch);
                if response.gained_focus() {
                    response.scroll_to_me(Some(egui::Align::Center));
                }
                shown.push((key.to_string(), response.rect));
                response
            };
            let name = field(
                ui,
                &mut editor.shown,
                &mut editor.name,
                s.smart_name,
                s.smart_name,
                "name",
                f32::INFINITY,
            );
            if editor.focus {
                editor.focus = false;
                name.request_focus();
            }
            ui.add_space(8.0);
            let heading = |ui: &mut egui::Ui, text: &str| {
                ui.add_space(8.0);
                ui.label(RichText::new(text).small().strong().color(dim(ui)));
                ui.add_space(2.0);
            };
            let mut conditions = egui::ScrollArea::vertical()
                .id_salt("oneum-smart-conditions")
                .max_height(room)
                .auto_shrink([false, true]);
            if std::mem::take(&mut editor.from_top) {
                conditions = conditions.vertical_scroll_offset(0.0);
            }
            conditions.show(ui, |ui| {
                let rules = &mut editor.rules;
                let shown = &mut editor.shown;
                ui.label(RichText::new(s.smart_words).small().strong().color(dim(ui)));
                ui.add_space(2.0);
                field(
                    ui,
                    shown,
                    &mut rules.words,
                    s.smart_words_hint,
                    s.smart_words_hint,
                    "words",
                    f32::INFINITY,
                );
                heading(ui, s.col_artist);
                field(
                    ui,
                    shown,
                    &mut rules.artist,
                    s.smart_text_hint,
                    &format!("{}: {}", s.col_artist, s.smart_text_hint),
                    "artist",
                    f32::INFINITY,
                );
                heading(ui, s.col_genre);
                field(
                    ui,
                    shown,
                    &mut rules.genre,
                    s.smart_text_hint,
                    &format!("{}: {}", s.col_genre, s.smart_text_hint),
                    "genre",
                    f32::INFINITY,
                );
                if !editor.genres.is_empty() {
                    // The library's own genres, to be taken with a tap; the one
                    // that stands in the field is the one that holds.
                    ui.add_space(4.0);
                    let options: Vec<(String, String)> = editor
                        .genres
                        .iter()
                        .map(|genre| (genre.clone(), genre.clone()))
                        .collect();
                    let mut current = rules.genre.trim().to_string();
                    if choices(ui, touch, "genre_pick", shown, &mut current, &options) {
                        rules.genre = current;
                    }
                }
                heading(ui, s.col_format);
                // Lossless, lossy, and the library's own codecs; one that was
                // typed into the search and is none of these is offered too.
                let mut options = vec![
                    (s.smart_any.to_string(), String::new()),
                    (s.smart_lossless.to_string(), "lossless".to_string()),
                    (s.smart_lossy.to_string(), "lossy".to_string()),
                    (s.smart_hires.to_string(), "hires".to_string()),
                ];
                options.extend(editor.codecs.iter().cloned());
                let mut current = format_value(&rules.format);
                if !options.iter().any(|(_, value)| *value == current) {
                    options.push((rules.format.trim().to_string(), current.clone()));
                }
                if choices(ui, touch, "format", shown, &mut current, &options) {
                    rules.format = current;
                }

                // Two spans typed as numbers: the years, and the length in minutes.
                let width = if touch { 92.0 } else { 64.0 };
                for (title, from, to, keys, unit) in [
                    (
                        s.col_year,
                        &mut editor.year_from,
                        &mut editor.year_to,
                        ["year_from", "year_to"],
                        None,
                    ),
                    (
                        s.smart_length,
                        &mut editor.length_from,
                        &mut editor.length_to,
                        ["length_from", "length_to"],
                        Some(s.smart_minutes),
                    ),
                ] {
                    heading(ui, title);
                    ui.horizontal(|ui| {
                        for (nth, (text, hint)) in
                            [(from, s.smart_year_from), (to, s.smart_year_to)]
                                .into_iter()
                                .enumerate()
                        {
                            let name = match unit {
                                Some(unit) => format!("{title}: {hint} ({unit})"),
                                None => format!("{title}: {hint}"),
                            };
                            field(ui, shown, text, hint, &name, keys[nth], width);
                            // (Digits, four at most: a year, or minutes.)
                            text.retain(|c| c.is_ascii_digit());
                            text.truncate(4);
                            if nth == 0 {
                                ui.label("–");
                            }
                        }
                        if let Some(unit) = unit {
                            ui.label(RichText::new(unit).color(dim(ui)));
                        }
                    });
                }
                rules.year_from = editor.year_from.parse().ok();
                rules.year_to = editor.year_to.parse().ok();
                rules.length_from = editor.length_from.parse().ok();
                rules.length_to = editor.length_to.parse().ok();

                heading(ui, s.col_rating);
                let mut stars = vec![(s.smart_any.to_string(), Stars::Any)];
                stars.extend((1..=5u8).map(|least| {
                    let label = if least == 5 {
                        "★5".to_string()
                    } else {
                        lang.at_least(&format!("★{least}"))
                    };
                    (label, Stars::AtLeast(least))
                }));
                stars.push((s.rating_none.to_string(), Stars::Unrated));
                choices(ui, touch, "stars", shown, &mut rules.stars, &stars);

                heading(ui, s.favorites);
                let favorite = [
                    (s.smart_any.to_string(), None),
                    (s.smart_fav_yes.to_string(), Some(true)),
                    (s.smart_fav_no.to_string(), Some(false)),
                ];
                choices(ui, touch, "favorite", shown, &mut rules.favorite, &favorite);

                heading(ui, s.smart_plays);
                let mut plays = vec![
                    (s.smart_any.to_string(), Plays::Any),
                    (s.smart_never_played.to_string(), Plays::Never),
                ];
                let mut counts = vec![1u32, 5, 10];
                if let Plays::AtLeast(least) = rules.plays
                    && !counts.contains(&least)
                {
                    counts.push(least);
                    counts.sort_unstable();
                }
                plays.extend(
                    counts
                        .into_iter()
                        .map(|least| (lang.plays_at_least(least), Plays::AtLeast(least))),
                );
                choices(ui, touch, "plays", shown, &mut rules.plays, &plays);

                for (title, key, days) in [
                    (s.smart_added, "added", &mut rules.added_days),
                    (s.smart_played, "played", &mut rules.played_days),
                ] {
                    heading(ui, title);
                    let mut spans = vec![7u32, 30, 90, 365];
                    if let Some(own) = days.filter(|own| !spans.contains(own)) {
                        spans.push(own);
                        spans.sort_unstable();
                    }
                    let mut options = vec![(s.smart_any.to_string(), None)];
                    options.extend(
                        spans
                            .into_iter()
                            .map(|span| (days_label(lang, span), Some(span))),
                    );
                    choices(ui, touch, key, shown, days, &options);
                }

                // Played, but not lately: songs to come back to.
                heading(ui, s.smart_unplayed);
                let mut spans = vec![30u32, 90, 180, 365];
                if let Some(own) = rules.unplayed_days.filter(|own| !spans.contains(own)) {
                    spans.push(own);
                    spans.sort_unstable();
                }
                let mut options = vec![(s.smart_any.to_string(), None)];
                options.extend(
                    spans
                        .into_iter()
                        .map(|span| (over_label(lang, span), Some(span))),
                );
                choices(
                    ui,
                    touch,
                    "unplayed",
                    shown,
                    &mut rules.unplayed_days,
                    &options,
                );

                heading(ui, s.smart_order);
                let mut key: Option<SortKey> = rules.order.map(|(key, _)| key);
                let mut options = vec![(s.smart_order_default.to_string(), None)];
                options.extend(ORDERS.iter().map(|(order, _)| {
                    let label = match order {
                        SortKey::Title => s.col_title,
                        SortKey::Artist => s.col_artist,
                        SortKey::Album => s.col_album,
                        SortKey::Year => s.col_year,
                        SortKey::Duration => s.col_duration,
                        SortKey::PlayCount => s.col_plays,
                        SortKey::DateAdded => s.col_added,
                        SortKey::LastPlayed => s.col_last_played,
                        SortKey::Rating => s.col_rating,
                        _ => s.col_format,
                    };
                    (label.to_string(), Some(*order))
                }));
                if choices(ui, touch, "order", shown, &mut key, &options) {
                    rules.order = key.map(|key| (key, false));
                }
                if let Some((_, turned)) = rules.order.as_mut() {
                    ui.add_space(4.0);
                    // (A button like the choices above it: as easy to hit.)
                    let button = egui::Button::selectable(*turned, s.smart_reversed)
                        .min_size(egui::vec2(0.0, if touch { 36.0 } else { 24.0 }));
                    let response = ui.add(button);
                    shown.push(("reversed".into(), response.rect));
                    if response.clicked() {
                        *turned = !*turned;
                    }
                }

                heading(ui, s.smart_limit);
                let mut most = vec![25usize, 50, 100, 200];
                if let Some(own) = rules.limit.filter(|own| !most.contains(own)) {
                    most.push(own);
                    most.sort_unstable();
                }
                let mut options = vec![(s.smart_any.to_string(), None)];
                options.extend(most.into_iter().map(|n| (lang.song_count(n), Some(n))));
                choices(ui, touch, "limit", shown, &mut rules.limit, &options);
                ui.add_space(4.0);
            });

            // The search these make, as it is kept (and as it can be typed into the
            // search field), and how many songs it finds now.
            // (Counted again when the library changes too: a rescan may bring songs
            // that the search finds.)
            let query = editor.query();
            let generation = self.lib_generation;
            if editor
                .counted
                .as_ref()
                .is_none_or(|(counted, of, _)| *counted != query || *of != generation)
            {
                let songs = if query.is_empty() {
                    0
                } else {
                    self.snapshot.search(&query).len()
                };
                editor.counted = Some((query.clone(), generation, songs));
            }
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(4.0);
            if query.is_empty() {
                ui.label(RichText::new(s.smart_empty).small().color(dim(ui)));
            } else {
                ui.label(RichText::new(&query).monospace().small().weak());
                let songs = editor.counted.as_ref().map_or(0, |(_, _, songs)| *songs);
                ui.label(RichText::new(lang.song_count(songs)).small().color(dim(ui)));
            }
            let too_long = too_long(&query);
            if let Err(length) = kept_search(&query) {
                ui.label(
                    RichText::new(too_long_text(lang, length))
                        .small()
                        .color(ui.visuals().warn_fg_color),
                );
            }
            if full {
                ui.label(
                    RichText::new(s.smart_full)
                        .small()
                        .color(ui.visuals().warn_fg_color),
                );
            }
            if taken {
                ui.label(
                    RichText::new(s.smart_name_taken)
                        .small()
                        .color(ui.visuals().warn_fg_color),
                );
            }
            let can_save =
                !editor.name.trim().is_empty() && !query.is_empty() && !too_long && !full && !taken;
            ui.add_space(10.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let dark = ui.visuals().dark_mode;
                let ink = if dark {
                    egui::Color32::from_rgb(0x14, 0x14, 0x18)
                } else {
                    egui::Color32::WHITE
                };
                let size = if touch {
                    egui::vec2((ui.available_width() - 8.0) / 2.0, 46.0)
                } else {
                    egui::vec2(76.0, 28.0)
                };
                let keep = egui::Button::new(RichText::new(s.queue_save).strong().color(ink))
                    .fill(theme::accent(dark))
                    .min_size(size);
                let response = ui.add_enabled(can_save, keep);
                editor.shown.push(("save".into(), response.rect));
                if response.clicked() {
                    save = true;
                }
                let response = ui.add(egui::Button::new(s.cancel).min_size(size));
                editor.shown.push(("cancel".into(), response.rect));
                if response.clicked() {
                    cancel = true;
                }
            });
        });
        if save {
            let query = editor.query();
            self.save_smart(&editor.name, &query, editor.original);
            return;
        }
        if cancel || shown.should_close() {
            return;
        }
        self.smart_editor = Some(editor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A smart playlist that is deleted is gone from everything the window keeps of
    /// it: the list of them, the pins, and the views Back leads to. (Deleted from the
    /// sidebar while an album reached from it was open, it stayed among those: the
    /// Back button was shown for it, and did nothing when it was pressed.) The other
    /// views to go back to stay, in their order.
    #[test]
    fn a_deleted_smart_playlist_is_not_one_to_go_back_to() {
        let smart = |name: &str| SmartPlaylist {
            name: name.into(),
            query: "rating:5".into(),
        };
        let mut settings = Settings {
            smart_playlists: vec![smart("Loved"), smart("Drive")],
            pinned: vec![Pin::Smart("Drive".into()), Pin::Smart("Loved".into())],
            ..Settings::default()
        };
        let mut views: HashMap<Nav, ListState> = HashMap::new();
        views.insert(Nav::Smart("Drive".into()), ListState::default());
        views.insert(Nav::Smart("Loved".into()), ListState::default());
        // Drive, then an artist reached from it, then one of the artist's albums.
        let mut history = vec![Nav::Smart("Drive".into()), Nav::Artist("Someone".into())];
        forget_smart("Drive", &mut settings, &mut views, &mut history);
        assert_eq!(settings.smart_playlists, [smart("Loved")]);
        assert_eq!(settings.pinned, [Pin::Smart("Loved".into())]);
        assert!(!views.contains_key(&Nav::Smart("Drive".into())));
        assert!(views.contains_key(&Nav::Smart("Loved".into())));
        assert_eq!(history, [Nav::Artist("Someone".into())]);
        // The only view to go back to: nothing is left, and the button goes.
        let mut history = vec![Nav::Smart("Loved".into())];
        forget_smart("Loved", &mut settings, &mut views, &mut history);
        assert!(history.is_empty());
        assert!(settings.smart_playlists.is_empty() && settings.pinned.is_empty());
    }

    /// A search is too long one character past what can be kept, and the editor says
    /// how long that is in both languages.
    #[test]
    fn a_search_too_long_to_keep_is_told() {
        assert!(!too_long(&"가".repeat(MAX_SMART_QUERY_CHARS)));
        assert!(too_long(&"가".repeat(MAX_SMART_QUERY_CHARS + 1)));
        for lang in [Lang::Ko, Lang::En] {
            let said = lang.strings().smart_too_long;
            assert!(said.contains(&MAX_SMART_QUERY_CHARS.to_string()), "{said}");
        }
    }

    /// What a screen reader is told of a field: its name, not the hint that both fields
    /// of a span share.
    #[test]
    fn a_field_tells_a_screen_reader_its_name() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut text = String::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            text_field(
                ui,
                &mut text,
                "From",
                "Length: From (min)",
                "t",
                64.0,
                false,
            );
        });
        // (The font texture is not drawn anywhere here.)
        output.textures_delta.clear();
        let update = output
            .platform_output
            .accesskit_update
            .take()
            .expect("an accessibility tree");
        let labels: Vec<String> = update
            .nodes
            .iter()
            .filter(|(_, node)| node.role() == egui::accesskit::Role::TextInput)
            .map(|(_, node)| node.label().unwrap_or_default().to_string())
            .collect();
        assert_eq!(labels, ["Length: From (min)"]);
    }
}
