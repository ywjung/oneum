//! The library's automatic copies in the settings, on a desk and on a phone: when the
//! last was made, and the way to bring back what one of them knew (see
//! `library::restore`).
use super::{AppEvent, OneumApp, widgets};
use crate::i18n::{Lang, Strings};
use crate::library::stats::date_and_time;
use crate::storage::backups::Backup;
use eframe::egui;
use std::time::{Duration, Instant};

/// The folder of the copies is read again after this long, while the rows show.
const READ_EVERY: Duration = Duration::from_secs(3);

/// What the window knows of the copies.
#[derive(Default)]
pub(super) struct Backups {
    list: Vec<Backup>,
    /// When the list was read last.
    read: Option<Instant>,
    /// The copies are listed one by one.
    open: bool,
    /// One is being taken in: no other is asked for meanwhile.
    busy: bool,
    /// Where the buttons were drawn last, the one that lists the copies first (for
    /// verification).
    shown: Vec<egui::Rect>,
}

/// What was pressed.
enum Asked {
    /// List the copies, or no longer.
    Turn,
    BringBack(Backup),
}

/// When a copy was made, by the clock on the wall.
pub(super) fn made(at: i64) -> String {
    date_and_time(at, crate::platform::clock::utc_offset_secs_at(at))
}

impl Backups {
    /// Reads the folder again where that is some time ago.
    fn look(&mut self, library: &crate::library::Library) {
        if self.read.is_none_or(|read| read.elapsed() >= READ_EVERY) {
            self.list = library.backups();
            self.read = Some(Instant::now());
        }
    }

    /// The rows, inside a card of the settings. Returns what was pressed, and where the
    /// buttons are.
    fn rows(&self, ui: &mut egui::Ui, s: &Strings, lang: Lang) -> (Option<Asked>, Vec<egui::Rect>) {
        let (mut asked, mut shown) = (None, Vec::new());
        let last = self.list.first().map(|backup| made(backup.made_at));
        let button = |ui: &mut egui::Ui, text: &str, enabled: bool| {
            let button = egui::Button::new(text).min_size(egui::vec2(0.0, 26.0));
            ui.add_enabled(enabled, button)
        };
        widgets::setting_row(
            ui,
            s.backup_row,
            Some(&lang.last_backup(last.as_deref())),
            true,
            |ui| {
                let text = if self.open {
                    s.backup_close
                } else {
                    s.backup_open
                };
                let response = button(ui, text, !self.list.is_empty());
                shown.push(response.rect);
                if response.clicked() {
                    asked = Some(Asked::Turn);
                }
            },
        );
        if !self.open {
            return (asked, shown);
        }
        let now = crate::library::unix_now();
        for backup in &self.list {
            widgets::row_divider(ui);
            ui.push_id(backup.made_at, |ui| {
                let about = lang.backup_about(now - backup.made_at, backup.bytes);
                widgets::setting_row(ui, &made(backup.made_at), Some(&about), true, |ui| {
                    let response = button(ui, s.backup_restore, !self.busy);
                    shown.push(response.rect);
                    if response.clicked() {
                        asked = Some(Asked::BringBack(backup.clone()));
                    }
                });
            });
        }
        (asked, shown)
    }
}

impl Backups {
    /// For the scripted runs (see `automation`).
    pub(super) fn state(&self) -> serde_json::Value {
        let shown: Vec<[f32; 4]> = (self.shown.iter())
            .map(|rect| [rect.left(), rect.top(), rect.width(), rect.height()])
            .collect();
        serde_json::json!({
            "made": self.list.iter().map(|backup| backup.made_at).collect::<Vec<_>>(),
            "open": self.open,
            "busy": self.busy,
            "shown": shown,
        })
    }
}

impl OneumApp {
    /// The card of the copies, with what they are for below it.
    pub(super) fn backups_card(&mut self, ui: &mut egui::Ui, hint: &str) {
        ui.add_space(14.0);
        self.backups.look(&self.core.library);
        let (s, lang) = (self.s(), self.lang);
        let mut asked = None;
        widgets::card(ui, |ui| {
            (asked, self.backups.shown) = self.backups.rows(ui, s, lang);
        });
        widgets::section_note(ui, hint);
        match asked {
            Some(Asked::Turn) => self.backups.open = !self.backups.open,
            Some(Asked::BringBack(backup)) => self.bring_back(backup),
            None => {}
        }
    }

    /// Brings back what `backup` knew, on the edit thread.
    pub(super) fn bring_back(&mut self, backup: Backup) {
        if std::mem::replace(&mut self.backups.busy, true) {
            return;
        }
        self.edit(move |library| Some(AppEvent::BroughtBack(library.bring_back(&backup))));
    }

    /// A copy was taken in, or could not be.
    pub(super) fn brought_back(
        &mut self,
        result: Result<crate::library::backup::DataImport, crate::library::LibraryError>,
    ) {
        self.backups.busy = false;
        match result {
            Ok(result) => {
                let searches = self.data_came_in(&result);
                self.info_toast(self.lang.backup_result(&result, searches));
            }
            Err(error) => {
                tracing::warn!("a copy of the library could not be taken in: {error}");
                self.warn_toast(self.s().notice_backup_failed);
            }
        }
    }

    /// Library data was merged into the library: what the settings keep of it follows.
    /// Returns how many saved searches came with it.
    pub(super) fn data_came_in(&mut self, result: &crate::library::backup::DataImport) -> usize {
        self.settings.follow_album_keys(&result.album_keys_changed);
        let searches = self.take_in_searches(&result.searches);
        self.playlists_generation = self.core.library.playlists_generation();
        self.playlists = self.core.library.playlists();
        searches
    }
}
