//! The window that corrects the album details of many songs at once
//! (`library::correct`): the album, the album artist and the disc number, each left
//! as it is, set to one value for all the songs, or given back to what each file
//! says; and before anything is changed, every song with what it has now and what it
//! will have. The corrections are kept in the library: no music file is written to.
//! What was changed can be taken back from the notice that says it. The same window
//! on a desk and on a phone.
use super::{AppEvent, Nav, OneumApp, Toast, ToastAction, theme};
use crate::library::correct::{AlbumChange, Corrected, FieldChange};
use crate::model::TrackId;
use eframe::egui::{self, RichText};
use std::sync::Arc;

/// The most songs the window takes at once.
pub(super) const MAX_SONGS: usize = 5_000;
/// The most songs whose change is listed (the rest are counted).
const MAX_LISTED: usize = 300;

/// What becomes of one field, as the window's switch says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Keep,
    Set,
    FromFile,
}

/// One field of the window: what becomes of it, and the value typed for it.
#[derive(Debug, Clone)]
struct Field {
    mode: Mode,
    text: String,
    /// How many values the songs have of it now (1: all the same).
    values: usize,
}

/// A song's change, as the window lists it.
#[derive(Debug, Clone)]
struct Line {
    title: String,
    /// What changes: the field's name, what it says now, what it will say.
    changes: Vec<(&'static str, String, String)>,
}

/// The window while it is open.
pub(super) struct CorrectWindow {
    songs: Vec<TrackId>,
    album: Field,
    album_artist: Field,
    disc: Field,
    /// The change asked for, and the lines it makes (made again when it changes).
    preview: Option<(AlbumChange, Vec<Line>, usize)>,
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
    fn of(values: &[String]) -> Self {
        let mut distinct: Vec<&String> = values.iter().collect();
        distinct.sort();
        distinct.dedup();
        Self {
            mode: Mode::Keep,
            text: match distinct.as_slice() {
                [one] => (*one).clone(),
                _ => String::new(),
            },
            values: distinct.len(),
        }
    }
}

/// A disc number as it is typed: empty for none, else a number from 1 to 999.
/// `Err` for anything else.
fn parse_disc(text: &str) -> Result<Option<u32>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<u32>() {
        Ok(disc) if (1..=999).contains(&disc) => Ok(Some(disc)),
        _ => Err(()),
    }
}

fn disc_words(disc: Option<u32>) -> String {
    disc.map_or_else(|| "—".to_string(), |disc| disc.to_string())
}

impl CorrectWindow {
    /// The change the window asks for; `Err` when the disc number typed is none.
    fn change(&self) -> Result<AlbumChange, ()> {
        let text = |field: &Field| match field.mode {
            Mode::Keep => FieldChange::Keep,
            Mode::Set => FieldChange::Set(field.text.trim().to_string()),
            Mode::FromFile => FieldChange::FromFile,
        };
        let disc = match self.disc.mode {
            Mode::Keep => FieldChange::Keep,
            Mode::Set => FieldChange::Set(parse_disc(&self.disc.text)?),
            Mode::FromFile => FieldChange::FromFile,
        };
        Ok(AlbumChange {
            album: text(&self.album),
            album_artist: text(&self.album_artist),
            disc,
        })
    }
}

impl OneumApp {
    /// Opens the window for these songs (songs of media servers are left out: they
    /// are not the library's).
    pub(super) fn open_correct(&mut self, songs: Vec<TrackId>) {
        let songs: Vec<TrackId> = songs
            .into_iter()
            .filter(|id| *id >= 0 && self.snapshot.get(*id).is_some())
            .take(MAX_SONGS)
            .collect();
        if songs.is_empty() {
            return;
        }
        let tracks: Vec<_> = songs
            .iter()
            .filter_map(|id| self.snapshot.get(*id).cloned())
            .collect();
        let values = |pick: &dyn Fn(&crate::model::Track) -> String| -> Vec<String> {
            tracks.iter().map(|track| pick(track)).collect()
        };
        let from_album = match &self.nav {
            Nav::Album(key) => Some(*key),
            _ => None,
        };
        self.correct = Some(CorrectWindow {
            album: Field::of(&values(&|t| t.album.clone())),
            album_artist: Field::of(&values(&|t| t.album_artist.clone())),
            disc: Field::of(&values(&|t| {
                t.disc_no.map(|d| d.to_string()).unwrap_or_default()
            })),
            songs,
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
    fn correct_lines(&self, songs: &[TrackId], change: &AlbumChange) -> (Vec<Line>, usize) {
        let s = self.s();
        let library = &self.core.library;
        let mut lines = Vec::new();
        let mut changed = 0;
        for id in songs {
            let Some(track) = self.snapshot.get(*id) else {
                continue;
            };
            let before = library.correction(*id).unwrap_or_default();
            let (album, album_artist, disc) = match library.file_album(*id) {
                Some(file) => (file.album, file.album_artist, file.disc_no),
                None => (
                    track.album.clone(),
                    track.album_artist.clone(),
                    track.disc_no,
                ),
            };
            let after = change.applied(&before).beyond(&album, &album_artist, disc);
            let new_album = after.album.clone().unwrap_or(album);
            let new_artist = after.album_artist.clone().unwrap_or(album_artist);
            let new_disc = after.disc.unwrap_or(disc);
            let mut changes = Vec::new();
            if new_album != track.album {
                changes.push((s.correct_album, track.album.clone(), new_album));
            }
            if new_artist != track.album_artist {
                changes.push((
                    s.correct_album_artist,
                    track.album_artist.clone(),
                    new_artist,
                ));
            }
            if new_disc != track.disc_no {
                changes.push((
                    s.correct_disc,
                    disc_words(track.disc_no),
                    disc_words(new_disc),
                ));
            }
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
        // (The album page the window was opened from follows the songs.)
        if let (Some(old), Some(now)) = (from_album, done.album_key)
            && old != now
            && self.nav == Nav::Album(old)
        {
            self.go(Nav::Album(now));
        }
        let done = Arc::new(done);
        self.toast = Some(Toast {
            text: self.lang.corrected(done.before.len()),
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
        tracing::warn!("album details could not be corrected: {error}");
        if let Some(window) = self.correct.as_mut() {
            window.applying = false;
        }
        self.warn_toast(self.s().correct_failed);
    }

    /// Takes a correction back: the button of [`Self::corrected`]'s notice.
    pub(super) fn undo_correction(&mut self, done: Arc<Corrected>) {
        self.edit(move |library| {
            let result = library.restore_corrections(&done);
            Some(AppEvent::CorrectionUndone(done, result))
        });
    }

    /// A correction was taken back, or could not be (it is offered again).
    pub(super) fn correction_undone(
        &mut self,
        done: Arc<Corrected>,
        result: Result<(), crate::library::LibraryError>,
    ) {
        match result {
            Ok(()) => self.info_toast(self.s().correct_undone),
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
        serde_json::json!({
            "shown": shown,
            "songs": window.songs,
            "album": field(&window.album),
            "album_artist": field(&window.album_artist),
            "disc": field(&window.disc),
            "lines": lines,
            "changed": changed,
            "applying": window.applying,
        })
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
        let around = 330.0;
        let room = if touch {
            let gap = super::dialogs::phone_dialog_gap(ctx);
            super::dialogs::phone_dialog_room(ctx, gap) - around
        } else {
            ctx.content_rect().height() - around - 100.0
        }
        .max(90.0);
        let (mut close, mut apply) = (false, false);
        window.shown.clear();
        let dim = |ui: &egui::Ui| theme::dim(ui);
        let songs = window.songs.len();
        let shown = modal.show(ctx, |ui| {
            ui.set_width(width);
            if touch {
                ui.spacing_mut().button_padding = egui::vec2(14.0, 13.0);
            }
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
            ui.add_space(8.0);
            let modes = [
                (Mode::Keep, s.correct_keep),
                (Mode::Set, s.correct_set),
                (Mode::FromFile, s.correct_from_file),
            ];
            let field_row = |ui: &mut egui::Ui,
                             field: &mut Field,
                             name: &str,
                             key: &str,
                             shown: &mut Vec<(String, egui::Rect)>| {
                ui.label(RichText::new(name).strong());
                ui.horizontal_wrapped(|ui| {
                    super::widgets::segmented(
                        ui,
                        &format!("correct-{key}"),
                        &mut field.mode,
                        &modes,
                    );
                    if field.values > 1 {
                        ui.label(
                            RichText::new(self.lang.correct_values(field.values))
                                .small()
                                .color(dim(ui)),
                        );
                    }
                });
                if field.mode == Mode::Set {
                    let mut edit = egui::TextEdit::singleline(&mut field.text)
                        .desired_width(ui.available_width())
                        .id(egui::Id::unique(("oneum-correct", key.to_string())));
                    if key == "disc" {
                        edit = edit.hint_text(s.correct_disc_hint);
                    }
                    if touch {
                        edit = edit
                            .font(egui::FontId::proportional(17.0))
                            .margin(egui::Margin::symmetric(10, 9));
                    }
                    let response = ui.add(edit);
                    response.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::TextInput, true, name)
                    });
                    shown.push((format!("{key}-text"), response.rect));
                }
                ui.add_space(6.0);
            };
            field_row(
                ui,
                &mut window.album,
                s.correct_album,
                "album",
                &mut window.shown,
            );
            field_row(
                ui,
                &mut window.album_artist,
                s.correct_album_artist,
                "album_artist",
                &mut window.shown,
            );
            field_row(
                ui,
                &mut window.disc,
                s.correct_disc,
                "disc",
                &mut window.shown,
            );
            if change.is_err() {
                ui.label(
                    RichText::new(s.correct_disc_wrong)
                        .small()
                        .color(ui.visuals().error_fg_color),
                );
            }
            ui.add_space(4.0);
            let changed = window
                .preview
                .as_ref()
                .map_or(0, |(_, _, changed)| *changed);
            ui.label(
                RichText::new(self.lang.correct_preview(changed))
                    .small()
                    .strong()
                    .color(dim(ui)),
            );
            egui::ScrollArea::vertical()
                .id_salt("correct-preview")
                .max_height(room)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if let Some((_, lines, changed)) = &window.preview {
                        for line in lines {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&line.title).font(theme::semibold(13.0)),
                                )
                                .truncate(),
                            );
                            for (name, before, after) in &line.changes {
                                let before = if before.is_empty() { "—" } else { before };
                                let after = if after.is_empty() { "—" } else { after };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("{name}: {before} → {after}"))
                                            .small()
                                            .color(dim(ui)),
                                    )
                                    .wrap(),
                                );
                            }
                            ui.add_space(3.0);
                        }
                        if *changed > lines.len() {
                            ui.label(
                                RichText::new(self.lang.correct_more(*changed - lines.len()))
                                    .small()
                                    .color(dim(ui)),
                            );
                        }
                    }
                });
            ui.add_space(6.0);
            ui.add(egui::Label::new(RichText::new(s.correct_note).small().color(dim(ui))).wrap());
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

    /// Script commands of the window, as its controls do them (for verification):
    /// `first_album`, `set <field> <text>` (field: album, album_artist, disc),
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
        let field = match name {
            "album" => Some(&mut window.album),
            "album_artist" => Some(&mut window.album_artist),
            "disc" => Some(&mut window.disc),
            _ => None,
        };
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

    #[test]
    fn a_disc_number_is_a_number_or_none() {
        assert_eq!(parse_disc(""), Ok(None));
        assert_eq!(parse_disc(" 2 "), Ok(Some(2)));
        assert_eq!(parse_disc("0"), Err(()));
        assert_eq!(parse_disc("1000"), Err(()));
        assert_eq!(parse_disc("two"), Err(()));
    }

    #[test]
    fn a_field_begins_with_what_all_the_songs_say() {
        let same = Field::of(&["A".into(), "A".into()]);
        assert_eq!((same.text.as_str(), same.values), ("A", 1));
        let mixed = Field::of(&["A".into(), "B".into(), "A".into()]);
        assert_eq!((mixed.text.as_str(), mixed.values), ("", 2));
        assert_eq!(mixed.mode, Mode::Keep);
    }
}
