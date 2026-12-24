//! The window that corrects the details of songs, of one or of many at once
//! (`library::correct`): the artist, album, album artist, genre, year and disc number,
//! and of a single song its title and track number; each left as it is, set to one
//! value for all the songs, or given back to what each file says; and before anything
//! is changed, every song with what it has now and what it will have. The corrections
//! are kept in the library: no music file is written to. What was changed can be taken
//! back from the notice that says it. The same window on a desk and on a phone.
use super::{AppEvent, Nav, OneumApp, Toast, ToastAction, theme};
use crate::app::settings::{Pin, Settings};
use crate::i18n::Strings;
use crate::library::correct::{Change, Corrected, FieldChange};
use crate::model::{FileText, Track, TrackId};
use eframe::egui::{self, RichText};
use std::sync::Arc;

/// The most songs the window takes at once.
pub(super) const MAX_SONGS: usize = 5_000;
/// The room that is kept for the line that says how many songs were left out (two
/// lines of small text on a phone).
const LEFT_OUT_HEIGHT: f32 = 36.0;
/// In less height than this (a small window that is zoomed in, a phone on its side) only
/// the buttons stay in their place, and all the rest scrolls.
const LOW: f32 = 400.0;
/// In a narrower window than this a field's name stands above its choices, not beside
/// them.
const NARROW: f32 = 420.0;
/// The most songs whose change is listed (the rest are counted).
const MAX_LISTED: usize = 300;

/// What becomes of one field, as the window's switch says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Keep,
    Set,
    FromFile,
}

/// A detail of a song that the window corrects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Title,
    Artist,
    Album,
    AlbumArtist,
    Genre,
    Year,
    Disc,
    Track,
}

impl Part {
    /// All of them, in the order the window has them.
    const ALL: [Part; 8] = [
        Part::Title,
        Part::Artist,
        Part::Album,
        Part::AlbumArtist,
        Part::Genre,
        Part::Year,
        Part::Disc,
        Part::Track,
    ];

    /// Its name in the script commands and in a dump of the state.
    fn key(self) -> &'static str {
        match self {
            Part::Title => "title",
            Part::Artist => "artist",
            Part::Album => "album",
            Part::AlbumArtist => "album_artist",
            Part::Genre => "genre",
            Part::Year => "year",
            Part::Disc => "disc",
            Part::Track => "track",
        }
    }

    fn name(self, s: &Strings) -> &'static str {
        match self {
            Part::Title => s.correct_song_title,
            Part::Artist => s.correct_artist,
            Part::Album => s.correct_album,
            Part::AlbumArtist => s.correct_album_artist,
            Part::Genre => s.correct_genre,
            Part::Year => s.correct_year,
            Part::Disc => s.correct_disc,
            Part::Track => s.correct_track,
        }
    }

    /// Whether every song has its own: it is asked for one song only.
    fn of_one_song(self) -> bool {
        matches!(self, Part::Title | Part::Track)
    }

    fn is_number(self) -> bool {
        matches!(self, Part::Year | Part::Disc | Part::Track)
    }

    /// What `track` has of it, as it is typed.
    fn of(self, track: &Track) -> String {
        let number = |number: Option<u32>| number.map(|n| n.to_string()).unwrap_or_default();
        match self {
            Part::Title => track.title.clone(),
            Part::Artist => track.artist.clone(),
            Part::Album => track.album.clone(),
            Part::AlbumArtist => track.album_artist.clone(),
            Part::Genre => track.genre.clone(),
            Part::Year => track.year.map(|year| year.to_string()).unwrap_or_default(),
            Part::Disc => number(track.disc_no),
            Part::Track => number(track.track_no),
        }
    }
}

/// Why what is typed in the window cannot be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wrong {
    /// A year or a number that is none.
    Number,
    /// A song without a title would be a line without a name in every list.
    EmptyTitle,
}

/// One field of the window: what becomes of it, and the value typed for it.
#[derive(Debug, Clone)]
struct Field {
    part: Part,
    mode: Mode,
    text: String,
    /// How many values the songs have of it now (1: all the same).
    values: usize,
    /// The value they all have, if they have one.
    now: Option<String>,
}

/// A song's change, as the window lists it.
#[derive(Debug, Clone)]
struct Line {
    title: String,
    /// What changes: the field's name, what it says now, what it will say.
    changes: Vec<(&'static str, String, String)>,
}

/// A correction that was made, for the notice that takes it back.
pub(super) struct Done {
    corrected: Corrected,
    /// The pins as they were and as they became, where a pinned album is another one
    /// by the correction.
    pins: Option<(Vec<Pin>, Vec<Pin>)>,
}

impl Done {
    /// A pinned album that is gone by the correction is pinned as the one its songs
    /// are on now.
    fn new(corrected: Corrected, settings: &mut Settings) -> Self {
        let before = settings.pinned.clone();
        let pins = settings
            .follow_album_keys(&corrected.album_keys_changed)
            .then(|| (before, settings.pinned.clone()));
        Self { corrected, pins }
    }

    /// The correction was taken back, and the albums `changed` are gone by that. The
    /// pins are what they were before the correction, if they were left alone since
    /// (two that had become one album are two again); else each follows its album.
    fn pins_undone(&self, changed: &[(u64, u64)], settings: &mut Settings) {
        match &self.pins {
            Some((before, after)) if settings.pinned == *after => {
                settings.pinned.clone_from(before);
            }
            _ => {
                settings.follow_album_keys(changed);
            }
        }
    }
}

/// The songs the window takes of those it is opened for (songs that are not in the
/// library cannot be corrected), and how many of the library's it leaves out because
/// they are more than it takes at once.
fn songs_taken(songs: Vec<TrackId>, in_library: impl Fn(TrackId) -> bool) -> (Vec<TrackId>, usize) {
    let mut taken: Vec<TrackId> = songs
        .into_iter()
        .filter(|id| *id >= 0 && in_library(*id))
        .collect();
    let left_out = taken.len().saturating_sub(MAX_SONGS);
    taken.truncate(MAX_SONGS);
    (taken, left_out)
}

/// The window while it is open.
pub(super) struct CorrectWindow {
    songs: Vec<TrackId>,
    /// How many more songs it was opened for than it takes.
    left_out: usize,
    /// The details that can be corrected of these songs.
    fields: Vec<Field>,
    /// The change asked for, and the lines it makes (made again when it changes).
    preview: Option<(Change, Vec<Line>, usize)>,
    /// The change was asked for and has not come back yet.
    applying: bool,
    /// The page the window was opened from was this album's, to follow the songs to
    /// where they are once they are corrected.
    from_album: Option<u64>,
    /// Where what can be pressed was drawn last, by a name (for verification).
    shown: Vec<(String, egui::Rect)>,
}

impl Field {
    /// A field the songs have `values` of: what they all say is what is typed to
    /// begin with.
    fn of(part: Part, values: &[String]) -> Self {
        let mut distinct: Vec<&String> = values.iter().collect();
        distinct.sort();
        distinct.dedup();
        Self {
            part,
            mode: Mode::Keep,
            text: match distinct.as_slice() {
                [one] => (*one).clone(),
                _ => String::new(),
            },
            values: distinct.len(),
            now: match distinct.as_slice() {
                [one] => Some((*one).clone()),
                _ => None,
            },
        }
    }
}

/// Whether the window is a low one (see `LOW`), and the height of what scrolls in it:
/// `there` is the height the window can have.
fn scroll_room(there: f32, touch: bool, left_out: bool) -> (bool, f32) {
    let low = there < LOW;
    // What stays in its place takes the rest: the buttons, and with more height the
    // heading, the note and some room above and below the window too.
    let around = match (low, touch) {
        (true, true) => 96.0,
        (true, false) => 84.0,
        (false, true) => 210.0,
        (false, false) => 280.0,
    };
    let line = if left_out && !low {
        LEFT_OUT_HEIGHT
    } else {
        0.0
    };
    (low, (there - around - line).clamp(60.0, 560.0))
}

/// A number as it is typed: empty for none, else one from 1 to `most`.
fn parse_number(text: &str, most: u32) -> Result<Option<u32>, Wrong> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<u32>() {
        Ok(number) if (1..=most).contains(&number) => Ok(Some(number)),
        _ => Err(Wrong::Number),
    }
}

impl CorrectWindow {
    /// The change the window asks for.
    fn change(&self) -> Result<Change, Wrong> {
        let mut change = Change::default();
        for field in &self.fields {
            let text = match field.mode {
                Mode::Keep => continue,
                Mode::Set => Some(field.text.trim()),
                Mode::FromFile => None,
            };
            let name = || match text {
                Some(text) => FieldChange::Set(text.to_string()),
                None => FieldChange::FromFile,
            };
            let number = |most| {
                Ok(match text {
                    Some(text) => FieldChange::Set(parse_number(text, most)?),
                    None => FieldChange::FromFile,
                })
            };
            match field.part {
                Part::Title if text == Some("") => return Err(Wrong::EmptyTitle),
                Part::Title => change.title = name(),
                Part::Artist => change.artist = name(),
                Part::Album => change.album = name(),
                Part::AlbumArtist => change.album_artist = name(),
                Part::Genre => change.genre = name(),
                Part::Year => {
                    change.year = match number(9999)? {
                        FieldChange::Set(year) => FieldChange::Set(year.map(u32::cast_signed)),
                        _ => FieldChange::FromFile,
                    }
                }
                Part::Disc => change.disc = number(999)?,
                Part::Track => change.track = number(999)?,
            }
        }
        Ok(change)
    }

    fn field(&mut self, key: &str) -> Option<&mut Field> {
        self.fields.iter_mut().find(|field| field.part.key() == key)
    }
}

impl OneumApp {
    /// Opens the window for these songs (songs of media servers are left out: they
    /// are not the library's).
    pub(super) fn open_correct(&mut self, songs: Vec<TrackId>) {
        let (songs, left_out) = songs_taken(songs, |id| self.snapshot.get(id).is_some());
        if songs.is_empty() {
            return;
        }
        let tracks: Vec<_> = songs
            .iter()
            .filter_map(|id| self.snapshot.get(*id).cloned())
            .collect();
        let fields = Part::ALL
            .into_iter()
            .filter(|part| tracks.len() == 1 || !part.of_one_song())
            .map(|part| {
                let values: Vec<String> = tracks.iter().map(|track| part.of(track)).collect();
                Field::of(part, &values)
            })
            .collect();
        // (On a phone `nav` is what was opened last: the player may be up, or another
        // tab be open.)
        let from_album = match &self.nav {
            Nav::Album(key) if !self.phone_mode || self.phone.shows(&self.nav) => Some(*key),
            _ => None,
        };
        self.correct = Some(CorrectWindow {
            fields,
            songs,
            left_out,
            preview: None,
            applying: false,
            from_album,
            shown: Vec::new(),
        });
    }

    /// Whether the window is open.
    pub(super) fn correct_open(&self) -> bool {
        self.correct.is_some()
    }

    /// The lines of a change: each song that it changes, with what changes; and
    /// how many songs it changes.
    fn correct_lines(&self, songs: &[TrackId], change: &Change) -> (Vec<Line>, usize) {
        let s = self.s();
        let library = &self.core.library;
        let mut lines = Vec::new();
        let mut changed = 0;
        for id in songs {
            let Some(track) = self.snapshot.get(*id) else {
                continue;
            };
            let before = library.correction(*id).unwrap_or_default();
            let file = match library.file_text(*id) {
                Some(file) => file,
                None => Arc::new(FileText::of(track)),
            };
            let after = change.applied(&before).beyond(&file);
            let mut corrected = (**track).clone();
            file.put_back(&mut corrected);
            after.lay_over(&mut corrected, false);
            let changes: Vec<_> = Part::ALL
                .into_iter()
                .map(|part| (part.name(s), part.of(track), part.of(&corrected)))
                .filter(|(_, now, then)| now != then)
                .collect();
            if changes.is_empty() {
                continue;
            }
            changed += 1;
            if lines.len() < MAX_LISTED {
                lines.push(Line {
                    title: track.title.clone(),
                    changes,
                });
            }
        }
        (lines, changed)
    }

    /// The songs were corrected: it is said, with a way to take it back.
    pub(super) fn corrected(&mut self, done: Corrected) {
        let from_album = self.correct.as_ref().and_then(|window| window.from_album);
        self.correct = None;
        if done.before.is_empty() {
            self.info_toast(self.s().correct_nothing);
            return;
        }
        // The pages of an album that is gone by it are those of the one its songs are on
        // now. One that is still there (some of its songs went) stays where Back leads:
        // the page the window was opened from is followed by that of the songs.
        for &moved in &done.album_keys_changed {
            self.album_pages_follow(moved);
        }
        if let (Some(old), Some(now)) = (from_album, done.album_key)
            && old != now
            && self.nav == Nav::Album(old)
        {
            self.go(Nav::Album(now));
        }
        let songs = done.before.len();
        let done = Arc::new(Done::new(done, &mut self.settings));
        self.toast = Some(Toast {
            text: self.lang.corrected(songs),
            warning: false,
            action: Some((
                self.s().undo.into(),
                ToastAction::UndoCorrection(Arc::clone(&done)),
            )),
            expires: None,
        });
    }

    /// The songs could not be corrected (the database would not take it).
    pub(super) fn correct_failed(&mut self, error: &crate::library::LibraryError) {
        tracing::warn!("details could not be corrected: {error}");
        if let Some(window) = self.correct.as_mut() {
            window.applying = false;
        }
        self.warn_toast(self.s().correct_failed);
    }

    /// Takes a correction back: the button of [`Self::corrected`]'s notice.
    pub(super) fn undo_correction(&mut self, done: Arc<Done>) {
        self.edit(move |library| {
            let result = library.restore_corrections(&done.corrected);
            Some(AppEvent::CorrectionUndone(done, result))
        });
    }

    /// A correction was taken back, or could not be (it is offered again).
    pub(super) fn correction_undone(
        &mut self,
        done: Arc<Done>,
        result: Result<Vec<(u64, u64)>, crate::library::LibraryError>,
    ) {
        match result {
            Ok(changed) => {
                done.pins_undone(&changed, &mut self.settings);
                for moved in changed {
                    self.album_pages_follow(moved);
                }
                self.info_toast(self.s().correct_undone);
            }
            Err(error) => {
                tracing::warn!("a correction could not be taken back: {error}");
                self.toast = Some(Toast {
                    text: self.s().correct_undo_failed.into(),
                    warning: true,
                    action: Some((
                        self.s().notice_retry.into(),
                        ToastAction::UndoCorrection(done),
                    )),
                    expires: None,
                });
            }
        }
    }

    /// What a dump of the app's state tells of the window (`null`: not open).
    pub(super) fn correct_state(&self) -> serde_json::Value {
        let Some(window) = self.correct.as_ref() else {
            return serde_json::Value::Null;
        };
        let field = |field: &Field| {
            serde_json::json!({
                "mode": format!("{:?}", field.mode),
                "text": field.text,
                "values": field.values,
            })
        };
        let (lines, changed) = match &window.preview {
            Some((_, lines, changed)) => (
                lines
                    .iter()
                    .map(|line| {
                        serde_json::json!({
                            "title": line.title,
                            "changes": line.changes.iter().map(|(_, a, b)| [a, b]).collect::<Vec<_>>(),
                        })
                    })
                    .collect::<Vec<_>>(),
                *changed,
            ),
            None => (Vec::new(), 0),
        };
        let shown: serde_json::Map<String, serde_json::Value> = window
            .shown
            .iter()
            .map(|(name, rect)| {
                (
                    name.clone(),
                    serde_json::json!([rect.left(), rect.top(), rect.width(), rect.height()]),
                )
            })
            .collect();
        let mut state = serde_json::json!({
            "shown": shown,
            "songs": window.songs,
            "left_out": window.left_out,
            "lines": lines,
            "changed": changed,
            "applying": window.applying,
        });
        for shown in &window.fields {
            state[shown.part.key()] = field(shown);
        }
        state
    }

    pub(super) fn correct_window(&mut self, ctx: &egui::Context) {
        let Some(mut window) = self.correct.take() else {
            return;
        };
        let s = self.s();
        let touch = self.phone_mode;
        // The lines of the change asked for, made again when it changed.
        let change = window.change();
        if let Ok(change) = &change
            && window
                .preview
                .as_ref()
                .is_none_or(|(made_of, _, _)| made_of != change)
        {
            let (lines, changed) = self.correct_lines(&window.songs, change);
            window.preview = Some((change.clone(), lines, changed));
        }
        let modal = self.modal(ctx, egui::Id::unique("oneum-correct"));
        let width = 560.0_f32.min(ctx.content_rect().width() - if touch { 32.0 } else { 56.0 });
        // The fields and the songs that change scroll together: the heading, the note
        // and the buttons stay.
        let there = if touch {
            super::dialogs::phone_dialog_room(ctx, super::dialogs::phone_dialog_gap(ctx))
        } else {
            ctx.content_rect().height()
        };
        let (low, room) = scroll_room(there, touch, window.left_out > 0);
        let (mut close, mut apply) = (false, false);
        window.shown.clear();
        let dim = |ui: &egui::Ui| theme::dim(ui);
        let songs = window.songs.len();
        let shown = modal.show(ctx, |ui| {
            ui.set_width(width);
            if touch {
                ui.spacing_mut().button_padding = egui::vec2(14.0, 13.0);
            }
            let left_out = window.left_out;
            let heading = |ui: &mut egui::Ui, shown: &mut Vec<(String, egui::Rect)>| {
                ui.label(
                    RichText::new(s.correct_title)
                        .font(theme::semibold(if touch { 18.0 } else { 16.0 }))
                        .strong(),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(self.lang.correct_songs(songs))
                            .small()
                            .color(dim(ui)),
                    )
                    .wrap(),
                );
                if left_out > 0 {
                    let words = self.lang.correct_left_out(songs, left_out);
                    let line = egui::Label::new(RichText::new(words).small()).wrap();
                    shown.push(("left-out".into(), ui.add(line).rect));
                }
                ui.add_space(8.0);
            };
            let note = |ui: &mut egui::Ui| {
                ui.add_space(6.0);
                let words = RichText::new(s.correct_note).small().color(dim(ui));
                ui.add(egui::Label::new(words).wrap());
            };
            if !low {
                heading(ui, &mut window.shown);
            }
            let modes = [
                (Mode::Keep, s.correct_keep),
                (Mode::Set, s.correct_set),
                (Mode::FromFile, s.correct_from_file),
            ];
            let mut changed = 0;
            egui::ScrollArea::vertical()
                .id_salt("correct-fields")
                .max_height(room)
                .min_scrolled_height(room.min(64.0))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if low {
                        heading(ui, &mut window.shown);
                    }
                    for field in &mut window.fields {
                        self.correct_field(ui, field, &modes, &mut window.shown);
                    }
                    if let Err(wrong) = &change {
                        let text = match wrong {
                            Wrong::Number => s.correct_number_wrong,
                            Wrong::EmptyTitle => s.correct_title_empty,
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(text)
                                    .small()
                                    .color(ui.visuals().error_fg_color),
                            )
                            .wrap(),
                        );
                    }
                    ui.add_space(4.0);
                    if let Some((_, lines, count)) = &window.preview {
                        changed = *count;
                        self.correct_preview(ui, lines, *count);
                    }
                    if low {
                        note(ui);
                    }
                });
            if !low {
                note(ui);
            }
            ui.add_space(8.0);
            let line = ui.spacing().interact_size.y + if touch { 14.0 } else { 4.0 };
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), line),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    let go = ui.add_enabled(
                        changed > 0 && change.is_ok() && !window.applying,
                        egui::Button::new(self.lang.correct_apply(changed)),
                    );
                    window.shown.push(("apply".into(), go.rect));
                    apply = go.clicked();
                    let cancel = ui.button(s.cancel);
                    window.shown.push(("cancel".into(), cancel.rect));
                    close = cancel.clicked();
                },
            );
        });
        if shown.should_close() {
            close = true;
        }
        if apply && let Ok(change) = change {
            window.applying = true;
            let songs = window.songs.clone();
            self.edit(move |library| {
                Some(AppEvent::Corrected(
                    library.correct(&songs, &change).map(Box::new),
                ))
            });
        }
        if !close {
            self.correct = Some(window);
        }
    }

    /// A field of the window: its name, what the songs have in it now, what becomes of
    /// it, and its value when it is changed.
    fn correct_field(
        &self,
        ui: &mut egui::Ui,
        field: &mut Field,
        modes: &[(Mode, &str)],
        shown: &mut Vec<(String, egui::Rect)>,
    ) {
        let s = self.s();
        let touch = self.phone_mode;
        let key = field.part.key();
        let name = field.part.name(s);
        let dim = theme::dim(ui);
        // What the songs have now: the value they share, or how many they have.
        let now = match &field.now {
            Some(value) if value.is_empty() => "—".to_string(),
            Some(value) => value.clone(),
            None => self.lang.correct_values(field.values),
        };
        let now = |ui: &mut egui::Ui| {
            ui.add(egui::Label::new(RichText::new(&now).small().color(dim)).truncate());
        };
        let choice = |ui: &mut egui::Ui, field: &mut Field| {
            super::widgets::segmented(ui, &format!("correct-{key}"), &mut field.mode, modes);
        };
        if touch || ui.available_width() < NARROW {
            ui.horizontal(|ui| {
                ui.label(RichText::new(name).strong());
                now(ui);
            });
            ui.horizontal_wrapped(|ui| choice(ui, field));
        } else {
            // (The names have a column of their own beside the choices.)
            ui.horizontal(|ui| {
                let size = egui::vec2(120.0, ui.spacing().interact_size.y);
                ui.allocate_ui_with_layout(
                    size,
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_min_width(size.x);
                        ui.add(egui::Label::new(RichText::new(name).strong()).truncate());
                    },
                );
                choice(ui, field);
                ui.add_space(4.0);
                now(ui);
            });
        }
        if field.mode == Mode::Set {
            let mut edit = egui::TextEdit::singleline(&mut field.text)
                .desired_width(ui.available_width())
                .id(egui::Id::unique(("oneum-correct", key)));
            if field.part.is_number() {
                edit = edit.hint_text(s.correct_number_hint);
            }
            if touch {
                edit = edit
                    .font(egui::FontId::proportional(17.0))
                    .margin(egui::Margin::symmetric(10, 9));
            }
            let response = ui.add(edit);
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, name));
            shown.push((format!("{key}-text"), response.rect));
        }
        ui.add_space(6.0);
    }

    /// The songs that change, each with what it has now and what it will have.
    fn correct_preview(&self, ui: &mut egui::Ui, lines: &[Line], changed: usize) {
        let dim = theme::dim(ui);
        let small = |text: String| RichText::new(text).small().color(dim);
        ui.label(small(self.lang.correct_preview(changed)).strong());
        for line in lines {
            let title = RichText::new(&line.title).font(theme::semibold(13.0));
            ui.add(egui::Label::new(title).truncate());
            for (name, before, after) in &line.changes {
                let before = if before.is_empty() { "—" } else { before };
                let after = if after.is_empty() { "—" } else { after };
                let text = small(format!("{name}: {before} → {after}"));
                ui.add(egui::Label::new(text).wrap());
            }
            ui.add_space(3.0);
        }
        if changed > lines.len() {
            ui.label(small(self.lang.correct_more(changed - lines.len())));
        }
    }

    /// Script commands of the window, as its controls do them (for verification):
    /// `first_album`, `set <field> <text>` (a field by its `Part::key`),
    /// `file <field>`, `keep <field>`, and `apply`.
    pub(super) fn correct_script(&mut self, command: &str) {
        // (`first_album`: opens the window for the songs of the first album, as the
        // button of the album's page does.)
        if command == "first_album" {
            let songs: Option<Vec<TrackId>> = self.snapshot.albums().first().map(|album| {
                album
                    .tracks
                    .iter()
                    .filter_map(|&i| self.snapshot.tracks.get(i as usize).map(|t| t.id))
                    .collect()
            });
            if let Some(songs) = songs {
                self.open_correct(songs);
            }
            return;
        }
        let Some(window) = self.correct.as_mut() else {
            return;
        };
        let (verb, rest) = command.split_once(' ').unwrap_or((command, ""));
        let (name, text) = rest.split_once(' ').unwrap_or((rest, ""));
        let field = window.field(name);
        match (verb, field) {
            ("set", Some(field)) => {
                field.mode = Mode::Set;
                field.text = text.to_string();
            }
            ("file", Some(field)) => field.mode = Mode::FromFile,
            ("keep", Some(field)) => field.mode = Mode::Keep,
            ("apply", _) => {
                if let Ok(change) = window.change()
                    && !window.applying
                {
                    window.applying = true;
                    let songs = window.songs.clone();
                    self.edit(move |library| {
                        Some(AppEvent::Corrected(
                            library.correct(&songs, &change).map(Box::new),
                        ))
                    });
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(fields: Vec<Field>) -> CorrectWindow {
        CorrectWindow {
            songs: vec![1],
            left_out: 0,
            fields,
            preview: None,
            applying: false,
            from_album: None,
            shown: Vec::new(),
        }
    }

    /// More songs than the window takes at once are not left out without a word; songs
    /// that are not the library's are none of them.
    #[test]
    fn songs_beyond_what_the_window_takes_are_counted() {
        let all = |_| true;
        let count = |(taken, left_out): (Vec<TrackId>, usize)| (taken.len(), left_out);
        let most = MAX_SONGS as TrackId;
        assert_eq!(count(songs_taken((0..most).collect(), all)), (MAX_SONGS, 0));
        let more: Vec<TrackId> = (-3..most + 2).collect();
        assert_eq!(count(songs_taken(more.clone(), all)), (MAX_SONGS, 2));
        assert_eq!(count(songs_taken(more, |id| id < 7)), (7, 0));
    }

    /// The pins follow the albums on a correction and on its way back, also where two
    /// pinned albums become one by it.
    #[test]
    fn pins_follow_a_correction_and_its_undo() {
        let corrected = || Corrected {
            before: Vec::new(),
            album_key: Some(9),
            album_keys_changed: vec![(1, 9), (2, 9)],
        };
        let pins = vec![Pin::Album(1), Pin::Artist("Band".into()), Pin::Album(2)];
        let mut settings = Settings {
            pinned: pins.clone(),
            ..Settings::default()
        };
        let done = Done::new(corrected(), &mut settings);
        assert_eq!(settings.pinned[0], Pin::Album(9));
        assert_eq!(settings.pinned[2], Pin::Album(9));
        done.pins_undone(&[(9, 1)], &mut settings);
        assert_eq!(settings.pinned, pins);
        // Pinned otherwise meanwhile, that stays: the album is followed by its key.
        let done = Done::new(corrected(), &mut settings);
        settings.pinned = vec![Pin::Album(9), Pin::Album(5)];
        done.pins_undone(&[(9, 1)], &mut settings);
        assert_eq!(settings.pinned, [Pin::Album(1), Pin::Album(5)]);
        // A correction that takes no pinned album along leaves the pins alone.
        settings.pinned = vec![Pin::Album(5)];
        let done = Done::new(corrected(), &mut settings);
        assert!(done.pins.is_none());
        done.pins_undone(&[(9, 1)], &mut settings);
        assert_eq!(settings.pinned, [Pin::Album(5)]);
    }

    /// The buttons are in the window whatever its size and zoom: what scrolls leaves them
    /// their place. (With the least window at twice its size they lay below its edge.)
    #[test]
    fn what_scrolls_leaves_room_for_the_buttons() {
        for (height, touch) in [(760.0, false), (480.0, false), (802.0, true), (330.0, true)] {
            for percent in [100.0, 125.0, 150.0, 200.0, 300.0] {
                let there: f32 = height * 100.0 / percent;
                for left_out in [false, true] {
                    let (low, room) = super::scroll_room(there, touch, left_out);
                    let least = if low { 80.0 } else { 200.0 };
                    assert!(room >= 60.0);
                    if there >= 150.0 {
                        assert!(room + least <= there, "{there}: {room}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_number_is_a_number_or_none() {
        assert_eq!(parse_number("", 999), Ok(None));
        assert_eq!(parse_number(" 2 ", 999), Ok(Some(2)));
        assert_eq!(parse_number("0", 999), Err(Wrong::Number));
        assert_eq!(parse_number("1000", 999), Err(Wrong::Number));
        assert_eq!(parse_number("1000", 9999), Ok(Some(1000)));
        assert_eq!(parse_number("two", 999), Err(Wrong::Number));
    }

    #[test]
    fn a_field_begins_with_what_all_the_songs_say() {
        let same = Field::of(Part::Album, &["A".into(), "A".into()]);
        assert_eq!((same.text.as_str(), same.values), ("A", 1));
        let mixed = Field::of(Part::Album, &["A".into(), "B".into(), "A".into()]);
        assert_eq!((mixed.text.as_str(), mixed.values), ("", 2));
        assert_eq!(mixed.mode, Mode::Keep);
    }

    #[test]
    fn the_change_is_what_the_fields_ask_for() {
        let set = |part, text: &str| Field {
            mode: Mode::Set,
            ..Field::of(part, &[text.to_string()])
        };
        let mut open = window(vec![
            Field::of(Part::Artist, &["Kept".into()]),
            set(Part::Title, " Right "),
            set(Part::Year, "1999"),
            set(Part::Track, ""),
        ]);
        open.fields.push(Field {
            mode: Mode::FromFile,
            ..Field::of(Part::Genre, &["Pop".into()])
        });
        assert_eq!(
            open.change(),
            Ok(Change {
                title: FieldChange::Set("Right".into()),
                genre: FieldChange::FromFile,
                year: FieldChange::Set(Some(1999)),
                track: FieldChange::Set(None),
                ..Change::default()
            })
        );
        open.field("year").expect("shown").text = "12345".into();
        assert_eq!(open.change(), Err(Wrong::Number));
        // A title cannot be taken away from a song.
        open.field("title").expect("shown").text = "  ".into();
        assert_eq!(open.change(), Err(Wrong::EmptyTitle));
    }
}
