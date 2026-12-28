//! The settings window. Nothing here is required to start listening.
//!
//! Layout: a header with the tabs, then groups of rows in rounded cards — what a setting
//! is on the left, its control on the right. The window keeps one size for all tabs.
use super::dialogs::Dialog;
use super::icons::Icon;
use super::{OneumApp, markdown, theme, widgets};
use crate::app::settings::ThemeChoice;
use crate::audio::ReplayGainMode;
use crate::i18n::LanguageChoice;
use crate::platform::finder;
use crate::playback::Command;
use eframe::egui::{self, Align, Layout, RichText, Sense};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Tab {
    General,
    Library,
    Playback,
    Shortcuts,
    About,
}

/// The playback speeds offered, in percent of a song's own.
const SPEEDS: [u16; 6] = [50, 75, 100, 125, 150, 200];
const LICENSE_NOTICES: &str = include_str!("../../THIRD_PARTY_NOTICES.md");
/// The notices are small print: a size below the rest of Settings.
const NOTICES_LOOK: markdown::Look = markdown::Look {
    body: 12.5,
    heading: 14.0,
    heading_gap: 14.0,
};

/// The open source notices, parsed once.
fn license_notices() -> &'static [markdown::Block] {
    static NOTICES: std::sync::OnceLock<Vec<markdown::Block>> = std::sync::OnceLock::new();
    NOTICES.get_or_init(|| markdown::parse(LICENSE_NOTICES))
}
const APP_ICON_PNG: &[u8] = include_bytes!("../../assets/icon-160.png");

/// Size of the window where there is room for it. In a small window, or one zoomed in
/// (⌘+), it shrinks to what there is and its body scrolls.
const WIDTH: f32 = 620.0;
const BODY_HEIGHT: f32 = 404.0;
const MIN_WIDTH: f32 = 360.0;
const MIN_BODY_HEIGHT: f32 = 120.0;
/// Space kept free around the window when it has to shrink.
const EDGE: f32 = 12.0;
/// Where there is room the window sits this much above the centre.
const LIFT: f32 = 20.0;
/// Height of the header (title, tabs, divider) until it has been measured.
const HEADER_GUESS: f32 = 92.0;
const SIDE_MARGIN: f32 = 20.0;

/// The settings window's width, body height and lift above the centre for a window
/// content area of `screen` points, with a header `header` points tall.
fn fit(screen: egui::Vec2, header: f32) -> (f32, f32, f32) {
    let width = WIDTH.min(screen.x - 2.0 * EDGE).max(MIN_WIDTH);
    let room = screen.y - 2.0 * EDGE - header;
    let body = BODY_HEIGHT.min(room).max(MIN_BODY_HEIGHT);
    let lift = ((room - body) / 2.0).clamp(0.0, LIFT);
    (width, body, lift)
}

/// A table of keys and what they do, in groups under their titles.
fn shortcut_table(ui: &mut egui::Ui, groups: &[(&str, &[(&str, &str)])]) {
    for (index, (title, rows)) in groups.iter().enumerate() {
        if index > 0 {
            ui.add_space(12.0);
        }
        widgets::section_title(ui, title);
        widgets::card(ui, |ui| {
            for (row, (keys, what)) in rows.iter().enumerate() {
                if row > 0 {
                    widgets::row_divider(ui);
                }
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), Sense::hover());
                let mut keys_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                widgets::key_caps(&mut keys_ui, keys);
                let left = keys_ui.min_rect().left();
                let text_rect = egui::Rect::from_min_max(
                    egui::pos2(rect.left(), rect.center().y - 7.0),
                    egui::pos2(left - 10.0, rect.bottom()),
                );
                let mut text_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(text_rect)
                        .layout(Layout::top_down(Align::Min)),
                );
                // Menu titles end in "…" where they open a panel; a reference does not.
                text_ui.add(egui::Label::new(what.trim_end_matches('…')).truncate());
            }
        });
    }
}

/// What a device is called where it is shown: its name, or a word for one that has
/// none (a chosen device that was never seen connected).
fn device_label(s: &'static crate::i18n::Strings, name: &str) -> String {
    match name.trim() {
        "" => s.device_sound_unnamed.to_string(),
        name => name.to_string(),
    }
}

impl OneumApp {
    pub(super) fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let s = self.s();
        let style = ctx.global_style();
        let dark = style.visuals.dark_mode;
        let body_fill = if dark {
            egui::Color32::from_rgb(0x1E, 0x1E, 0x23)
        } else {
            egui::Color32::from_rgb(0xF4, 0xF4, 0xF7)
        };
        let frame = egui::Frame::window(&style)
            .inner_margin(0)
            .corner_radius(12.0)
            .fill(body_fill);
        let mut close = false;
        // Dim what is behind and let a click there close the window, like a sheet.
        let screen = ctx.content_rect();
        let backdrop = egui::Area::new(egui::Id::unique("settings-backdrop"))
            .order(egui::Order::Background)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                // (Clicked, not focused: Tab does not stop on the dimmed window.)
                let response = ui.allocate_rect(screen, Sense::CLICK);
                let alpha = if dark { 120 } else { 70 };
                ui.painter()
                    .rect_filled(screen, 0.0, egui::Color32::from_black_alpha(alpha));
                response.clicked()
            });
        // The keyboard stays in the sheet as the pointer does: Tab does not walk on
        // into the window behind it, where Space and Return would press what is dimmed.
        ctx.memory_mut(|memory| memory.set_modal_layer(backdrop.response.layer_id));
        let backdrop_clicked = backdrop.inner;
        // (A click beside the sheet closes it, as Escape does.)
        let beside = backdrop_clicked && self.dialog.is_none();
        // The header's height depends on the font size; it is measured as it is laid out
        // and used from the next frame on.
        let header_id = egui::Id::unique("settings-header-height");
        let header = ctx
            .data(|d| d.get_temp::<f32>(header_id))
            .unwrap_or(HEADER_GUESS);
        let (width, body_height, lift) = fit(screen.size(), header);
        egui::Window::new(s.settings)
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .frame(frame)
            .fixed_size([width, 0.0])
            .anchor(egui::Align2::CENTER_CENTER, [0.0, -lift])
            .show(ctx, |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing.y = 0.0;
                let top = ui.cursor().top();
                close |= self.settings_header(ui);
                widgets::row_divider(ui);
                let measured = ui.cursor().top() - top;
                if (measured - header).abs() > 0.5 {
                    ctx.data_mut(|d| d.insert_temp(header_id, measured));
                    ctx.request_repaint();
                }
                egui::ScrollArea::vertical()
                    .id_salt(("settings-body", self.settings_tab))
                    .max_height(body_height)
                    .min_scrolled_height(body_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_space(14.0);
                        ui.horizontal(|ui| {
                            ui.add_space(SIDE_MARGIN);
                            ui.vertical(|ui| {
                                ui.set_width(width - SIDE_MARGIN * 2.0);
                                ui.spacing_mut().item_spacing.y = 4.0;
                                match self.settings_tab {
                                    Tab::General => self.settings_general(ui),
                                    Tab::Library => self.settings_library(ui),
                                    Tab::Playback => self.settings_playback(ui),
                                    Tab::Shortcuts => self.settings_shortcuts(ui),
                                    Tab::About => self.settings_about(ui),
                                }
                            });
                        });
                        ui.add_space(16.0);
                    });
            });
        // (Its close button as much as a click beside it: not while a correction is
        // edited in it.)
        if close || beside {
            self.close_settings_unless_editing();
        }
    }

    /// Title, close button and the tab bar. Returns true when the window should close.
    fn settings_header(&mut self, ui: &mut egui::Ui) -> bool {
        let s = self.s();
        let mut close = false;
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_space(SIDE_MARGIN);
            ui.label(
                RichText::new(s.settings)
                    .font(theme::semibold(16.0))
                    .color(ui.visuals().strong_text_color()),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(12.0);
                if widgets::icon_button(ui, Icon::Close, s.close_settings, 26.0, false).clicked() {
                    close = true;
                }
            });
        });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.add_space(SIDE_MARGIN - 4.0);
            ui.spacing_mut().item_spacing.x = 4.0;
            for (tab, icon, label) in [
                (Tab::General, Icon::Gear, s.settings_general),
                (Tab::Library, Icon::Folder, s.settings_library),
                (Tab::Playback, Icon::Volume, s.settings_playback),
                (Tab::Shortcuts, Icon::Keyboard, s.settings_shortcuts),
                (Tab::About, Icon::Info, s.settings_about),
            ] {
                if widgets::tab_button(ui, self.settings_tab == tab, icon, label).clicked() {
                    self.settings_tab = tab;
                }
            }
        });
        ui.add_space(10.0);
        close
    }

    pub(super) fn settings_general(&mut self, ui: &mut egui::Ui) {
        let s = self.s();
        widgets::section_title(ui, s.settings_section_display);
        widgets::card(ui, |ui| {
            let before = self.settings.language;
            widgets::setting_row(ui, s.language, Some(s.language_desc), true, |ui| {
                let text = match before {
                    LanguageChoice::System => s.language_system,
                    LanguageChoice::Korean => "한국어",
                    LanguageChoice::English => "English",
                };
                egui::ComboBox::from_id_salt("language")
                    .selected_text(text)
                    .width(190.0)
                    .show_ui(ui, |ui| {
                        for (choice, label) in [
                            (LanguageChoice::System, s.language_system),
                            (LanguageChoice::Korean, "한국어"),
                            (LanguageChoice::English, "English"),
                        ] {
                            ui.selectable_value(&mut self.settings.language, choice, label);
                        }
                    });
            });
            if self.settings.language != before {
                self.lang = self.settings.language.resolve(self.system_prefers_korean);
                let ctx = ui.ctx().clone();
                self.install_menu(&ctx);
            }
            widgets::row_divider(ui);
            let before = self.settings.theme;
            widgets::setting_row(ui, s.theme, Some(s.theme_desc), true, |ui| {
                widgets::segmented(
                    ui,
                    "theme",
                    &mut self.settings.theme,
                    &[
                        (ThemeChoice::System, s.theme_system_short),
                        (ThemeChoice::Light, s.theme_light),
                        (ThemeChoice::Dark, s.theme_dark),
                    ],
                );
            });
            if self.settings.theme != before {
                theme::apply_choice(ui.ctx(), self.settings.theme);
            }
        });

        // The song table and its columns are the desk's.
        if !self.phone_mode {
            ui.add_space(14.0);
            widgets::section_title(ui, s.settings_section_lists);
            widgets::card(ui, |ui| {
                widgets::setting_row(
                    ui,
                    s.show_format_title,
                    Some(s.show_format_desc),
                    true,
                    |ui| {
                        widgets::toggle(
                            ui,
                            &mut self.settings.show_format_column,
                            s.show_format_title,
                        );
                    },
                );
            });
        }

        // Lyrics from the internet: the one thing here that asks something of a
        // service out there, and only for who switches it on.
        ui.add_space(14.0);
        widgets::section_title(ui, s.info_lyrics);
        let mut online = self.settings.online_lyrics;
        widgets::card(ui, |ui| {
            widgets::setting_row(
                ui,
                s.online_lyrics_row,
                Some(s.online_lyrics_desc),
                true,
                |ui| {
                    widgets::toggle(ui, &mut online, s.online_lyrics_row);
                },
            );
        });
        widgets::section_note(ui, s.online_lyrics_hint);
        if online != self.settings.online_lyrics {
            self.set_online_lyrics(online);
        }
    }

    pub(super) fn settings_library(&mut self, ui: &mut egui::Ui) {
        let s = self.s();
        let dim = theme::dim(ui);
        let roots = self.core.library.roots();
        let scan = self.core.library.scan_status();

        ui.horizontal(|ui| {
            ui.add_space(4.0);
            ui.label(
                RichText::new(s.music_folders)
                    .font(theme::semibold(12.0))
                    .color(dim),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(4.0);
                let summary = format!(
                    "{} · {} · {}",
                    self.lang.song_count(self.snapshot.len()),
                    self.lang.album_count(self.snapshot.albums().len()),
                    self.lang.artist_count(self.snapshot.artists().len()),
                );
                ui.label(RichText::new(summary).small().color(dim));
            });
        });
        ui.add_space(4.0);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        widgets::card(ui, |ui| {
            if roots.is_empty() {
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), 64.0),
                    Layout::centered_and_justified(egui::Direction::LeftToRight),
                    |ui| {
                        ui.label(RichText::new(s.no_music_folders).color(dim));
                    },
                );
            }
            for (index, root) in roots.iter().enumerate() {
                if index > 0 {
                    widgets::row_divider(ui);
                }
                let name = root.path.file_name().map_or_else(
                    || root.path.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                );
                // "~/Music/…" reads better than the full home path (and shows no user name).
                let shown_path = match home
                    .as_ref()
                    .and_then(|home| root.path.strip_prefix(home).ok())
                {
                    Some(rest) => format!("~/{}", rest.display()),
                    None => root.path.display().to_string(),
                };
                let scanned = match root.last_scan_at {
                    Some(at) => self.lang.scanned_ago(now - at),
                    None => s.folder_never_scanned.to_string(),
                };
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(ui.available_width(), 54.0), Sense::hover());
                let icon_rect = egui::Rect::from_center_size(
                    egui::pos2(rect.left() + 12.0, rect.center().y),
                    egui::Vec2::splat(20.0),
                );
                let icon_color = if root.online {
                    theme::accent(ui.visuals().dark_mode)
                } else {
                    dim
                };
                super::icons::paint(ui.painter(), icon_rect, Icon::Folder, icon_color);

                let mut controls = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                let remove_label = format!("{} — {name}", s.remove_folder);
                if widgets::icon_button(&mut controls, Icon::Trash, &remove_label, 28.0, false)
                    .clicked()
                {
                    self.dialog = Some(Dialog::RemoveFolder(
                        root.id,
                        root.path.display().to_string(),
                    ));
                }
                let reveal_label = format!("{} — {name}", s.show_in_finder);
                if widgets::icon_button(&mut controls, Icon::Search, &reveal_label, 28.0, false)
                    .clicked()
                {
                    finder::reveal(&root.path);
                }
                controls.add_space(6.0);
                if root.online {
                    controls.label(
                        RichText::new(format!(
                            "{} · {scanned}",
                            self.lang.song_count(root.track_count)
                        ))
                        .small()
                        .color(dim),
                    );
                } else {
                    controls.label(
                        RichText::new(s.folder_offline)
                            .small()
                            .color(controls.visuals().warn_fg_color),
                    );
                }
                let controls_left = controls.min_rect().left();

                let text_rect = egui::Rect::from_min_max(
                    egui::pos2(icon_rect.right() + 12.0, rect.center().y - 17.0),
                    egui::pos2(controls_left - 10.0, rect.bottom()),
                );
                let mut text_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(text_rect)
                        .layout(Layout::top_down(Align::Min)),
                );
                text_ui.spacing_mut().item_spacing.y = 0.0;
                text_ui.add(
                    egui::Label::new(RichText::new(&name).font(theme::semibold(13.5))).truncate(),
                );
                text_ui
                    .add(egui::Label::new(RichText::new(&shown_path).small().color(dim)).truncate())
                    .on_hover_text(root.path.display().to_string());
            }
        });
        widgets::section_note(ui, s.music_folders_hint);

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let dark = ui.visuals().dark_mode;
            let ink = if dark {
                egui::Color32::from_rgb(0x14, 0x14, 0x18)
            } else {
                egui::Color32::WHITE
            };
            let add = egui::Button::new(
                RichText::new(format!("＋  {}…", s.add_music_folder))
                    .strong()
                    .color(ink),
            )
            .fill(theme::accent(dark))
            .min_size(egui::vec2(0.0, 30.0));
            if ui.add(add).clicked() {
                self.pick_folder();
            }
            let rescan = egui::Button::new(s.rescan).min_size(egui::vec2(0.0, 30.0));
            if ui
                .add_enabled(!scan.running && !roots.is_empty(), rescan)
                .clicked()
            {
                super::reach_linked_folders(&self.events_tx);
                self.announce_scan = true;
                self.core.library.rescan();
            }
            if scan.running {
                ui.add_space(4.0);
                widgets::working(ui, 14.0);
                ui.label(
                    RichText::new(self.lang.scan_progress(scan.files_done))
                        .small()
                        .color(dim),
                );
            }
        });

        // Songs that were removed stay out of every scan: this is the way back. Always
        // there, also with nothing to bring back: a row that comes and goes is not found.
        let removed = self.core.library.removed_count();
        ui.add_space(12.0);
        widgets::card(ui, |ui| {
            widgets::setting_row(
                ui,
                s.restore_removed,
                Some(s.restore_removed_desc),
                true,
                |ui| {
                    let button =
                        egui::Button::new(s.restore_removed_button).min_size(egui::vec2(0.0, 26.0));
                    if ui
                        .add_enabled(removed > 0 && !scan.running, button)
                        .clicked()
                    {
                        self.announce_scan = true;
                        // Waits for the database: on the edit thread, not in a frame.
                        self.edit(|library| {
                            library.restore_removed();
                            None
                        });
                    }
                    ui.label(
                        RichText::new(self.lang.song_count(removed))
                            .small()
                            .color(dim),
                    );
                },
            );
        });

        ui.add_space(18.0);
        if self.check_card(ui) && self.settings_may_close() {
            self.settings_open = false;
            self.show_search(super::Nav::Songs, "check:damaged");
        }

        ui.add_space(14.0);
        widgets::section_title(ui, s.import_title);
        let mut import = false;
        widgets::card(ui, |ui| {
            widgets::setting_row(
                ui,
                s.apple_import_row,
                Some(s.apple_import_desc),
                true,
                |ui| {
                    let button =
                        egui::Button::new(s.apple_import_button).min_size(egui::vec2(0.0, 26.0));
                    import = ui.add(button).clicked();
                },
            );
        });
        widgets::section_note(ui, s.apple_import_hint);
        if import {
            self.pick_apple_library();
        }

        // The library's own data, to keep or to take to another device.
        ui.add_space(14.0);
        widgets::section_title(ui, s.data_title);
        let (mut export_data, mut import_data) = (false, false);
        widgets::card(ui, |ui| {
            widgets::setting_row(
                ui,
                s.data_export_row,
                Some(s.data_export_desc),
                true,
                |ui| {
                    let button =
                        egui::Button::new(s.data_export_button).min_size(egui::vec2(0.0, 26.0));
                    export_data = ui.add(button).clicked();
                },
            );
            widgets::row_divider(ui);
            widgets::setting_row(
                ui,
                s.data_import_row,
                Some(s.data_import_desc),
                true,
                |ui| {
                    let button =
                        egui::Button::new(s.apple_import_button).min_size(egui::vec2(0.0, 26.0));
                    import_data = ui.add(button).clicked();
                },
            );
        });
        widgets::section_note(ui, s.data_hint);
        self.backups_card(ui, s.backup_hint);
        if export_data {
            self.pick_data_export();
        }
        if import_data {
            self.pick_data_import();
        }
    }

    /// The file check: start or stop it, what it found, and the way to the damaged files.
    /// True when the damaged files were asked for: where they are shown is the caller's.
    pub(super) fn check_card(&mut self, ui: &mut egui::Ui) -> bool {
        let s = self.s();
        let library = self.core.library.clone();
        let status = library.check_status();
        // (Counted over every song: once for a state of the library, not in every
        // frame the card is on screen.)
        let [waiting, checked, damaged] = self.counted("check", |snapshot| {
            let (mut waiting, mut checked, mut damaged) = (0usize, 0usize, 0usize);
            for track in &snapshot.tracks {
                match track.check {
                    Some(check) => {
                        checked += 1;
                        damaged +=
                            usize::from(check.verdict == crate::model::CheckVerdict::Damaged);
                    }
                    None => waiting += usize::from(track.available),
                }
            }
            [waiting, checked, damaged]
        });
        let text = if status.running {
            self.lang.check_progress(
                true,
                status.done,
                status.total,
                status.damaged,
                status.failed,
            )
        } else if waiting > 0 {
            self.lang.check_waiting(waiting)
        } else if status.done > 0 {
            self.lang.check_progress(
                false,
                status.done,
                status.total,
                status.damaged,
                status.failed,
            )
        } else {
            s.check_none.to_string()
        };
        widgets::section_title(ui, s.check_title);
        let mut show_damaged = false;
        widgets::card(ui, |ui| {
            widgets::setting_row(ui, s.check_row, Some(&text), true, |ui| {
                let label = if status.running {
                    s.check_stop
                } else {
                    s.check_start
                };
                let button = egui::Button::new(label).min_size(egui::vec2(0.0, 26.0));
                if ui
                    .add_enabled(status.running || waiting > 0, button)
                    .clicked()
                {
                    if status.running {
                        library.cancel_check();
                    } else {
                        library.check_files();
                    }
                }
            });
            if status.running {
                let fraction = status.done as f32 / status.total.max(1) as f32;
                ui.add(egui::ProgressBar::new(fraction).desired_height(4.0));
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(250));
            }
            if checked > 0 {
                widgets::row_divider(ui);
                let summary = format!(
                    "{} · {}",
                    self.lang.song_count(checked),
                    self.lang
                        .check_progress(false, checked as u64, checked as u64, damaged as u64, 0)
                        .split(" · ")
                        .nth(1)
                        .unwrap_or_default()
                        .trim_end_matches('.')
                );
                widgets::setting_row(ui, s.check_results, Some(&summary), !status.running, |ui| {
                    let forget = egui::Button::new(s.check_forget).min_size(egui::vec2(0.0, 26.0));
                    if ui.add(forget).clicked() {
                        // Waits for the database: on the edit thread, not in a frame.
                        self.edit(|library| {
                            library.forget_checks();
                            None
                        });
                    }
                    if damaged > 0 {
                        let show =
                            egui::Button::new(s.check_show_damaged).min_size(egui::vec2(0.0, 26.0));
                        if ui.add(show).clicked() {
                            show_damaged = true;
                        }
                    }
                });
            }
        });
        widgets::section_note(ui, s.check_hint);
        show_damaged
    }

    /// Which output device to play on.
    fn settings_output_device(&mut self, ui: &mut egui::Ui) {
        let s = self.s();
        let player = self.core.player.clone();
        widgets::section_title(ui, s.settings_section_output);
        let before = self.settings.output_device.clone();
        let selected_text = match &before {
            None => s.output_system_default.to_string(),
            Some(id) => match self
                .devices
                .as_ref()
                .map(|all| all.iter().find(|d| &d.id == id))
            {
                Some(Some(device)) => device.name.clone(),
                Some(None) => format!("{id} {}", s.output_missing),
                // The system has not said yet what is connected.
                None => "…".to_string(),
            },
        };
        let now_playing_on = match &self.player.output_device {
            Some(name) => self.lang.output_now(name, self.player.output_sample_rate),
            None => s.output_device_desc_idle.to_string(),
        };
        widgets::card(ui, |ui| {
            widgets::setting_row(ui, s.output_device, Some(&now_playing_on), true, |ui| {
                egui::ComboBox::from_id_salt("output-device")
                    .selected_text(selected_text)
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.settings.output_device,
                            None,
                            s.output_system_default,
                        );
                        for device in self.devices.iter().flatten() {
                            ui.selectable_value(
                                &mut self.settings.output_device,
                                Some(device.id.clone()),
                                &device.name,
                            );
                        }
                    });
            });
            // The device the sound goes to (or would go to) can have sound settings
            // of its own (see `app::settings::SoundSettings`).
            widgets::row_divider(ui);
            let device = self.sound_device.clone();
            let mut own = self.device_has_own_sound();
            let was_own = own;
            let about = match &device {
                Some(device) => {
                    // (A chosen device that is not connected has no name to be
                    // asked for: the one it was last seen under, if it was.)
                    let kept = self
                        .settings
                        .device_sounds
                        .iter()
                        .find(|kept| kept.id == device.id)
                        .map_or("", |kept| kept.name.as_str());
                    let name = match device.name.trim() {
                        "" => kept,
                        name => name,
                    };
                    self.lang.device_sound_desc(&device_label(s, name), own)
                }
                None => s.device_sound_none.to_string(),
            };
            widgets::setting_row(
                ui,
                s.device_sound_own,
                Some(&about),
                device.is_some(),
                |ui| {
                    widgets::toggle(ui, &mut own, s.device_sound_own);
                },
            );
            if own != was_own {
                self.set_device_own_sound(own);
            }
        });
        if self.settings.output_device != before {
            player.send(Command::SetOutputDevice(
                self.settings.output_device.clone(),
            ));
        }
        widgets::section_note(ui, s.output_hint);
        // The other devices that have their own: each can give them up from here
        // (a device that is no longer used would keep them for ever otherwise).
        let now = self.sound_device.as_ref().map(|device| device.id.clone());
        let others: Vec<(String, String)> = self
            .settings
            .device_sounds
            .iter()
            .filter(|device| Some(&device.id) != now.as_ref())
            .map(|device| (device.id.clone(), device_label(s, &device.name)))
            .collect();
        if !others.is_empty() {
            ui.add_space(14.0);
            widgets::section_title(ui, s.device_sound_others);
            let mut forget = None;
            widgets::card(ui, |ui| {
                for (index, (id, name)) in others.iter().enumerate() {
                    if index > 0 {
                        widgets::row_divider(ui);
                    }
                    let missing = self
                        .devices
                        .as_ref()
                        .is_some_and(|all| !all.iter().any(|device| &device.id == id));
                    let state = missing.then_some(s.output_missing);
                    widgets::setting_row(ui, name, state, true, |ui| {
                        let button = ui.button(s.device_sound_forget).on_hover_text(name);
                        if button.clicked() {
                            forget = Some(id.clone());
                        }
                    });
                }
            });
            if let Some(id) = forget {
                self.forget_device_sound(&id);
            }
        }
        widgets::section_note(ui, s.device_sound_hint);
    }

    pub(super) fn settings_playback(&mut self, ui: &mut egui::Ui) {
        let s = self.s();
        let player = self.core.player.clone();
        // A phone sends its sound where the system says (speaker, headphones, AirPlay):
        // there is no device to choose, and none whose rate or access could be set.
        let phone = crate::platform::PHONE;
        if !phone {
            self.refresh_devices();
            self.settings_output_device(ui);
            ui.add_space(14.0);
        }
        widgets::section_title(ui, s.settings_section_quality);
        let before = self.settings.output;
        widgets::card(ui, |ui| {
            // Changing the device's rate and taking it exclusively is macOS-only.
            let device_control = crate::platform::DEVICE_CONTROL;
            let describe = |text: &'static str| {
                Some(if device_control {
                    text
                } else {
                    s.out_macos_only
                })
            };
            if phone && !crate::platform::RATE_CONTROL {
                // The system cannot be asked for a rate (Android): nothing to switch.
            } else if phone {
                // The system is asked for the song's rate and decides: the built-in
                // output follows between 44.1 and 48 kHz, a USB DAC as far as it can.
                widgets::setting_row(
                    ui,
                    s.out_match_rate,
                    Some(s.phone_match_rate_desc),
                    true,
                    |ui| {
                        widgets::toggle(
                            ui,
                            &mut self.settings.output.match_sample_rate,
                            s.out_match_rate,
                        );
                    },
                );
                widgets::row_divider(ui);
                widgets::setting_row(
                    ui,
                    s.out_upsample,
                    Some(s.phone_upsample_desc),
                    true,
                    |ui| {
                        widgets::toggle(ui, &mut self.settings.output.upsample, s.out_upsample);
                    },
                );
                widgets::row_divider(ui);
            } else {
                widgets::setting_row(
                    ui,
                    s.out_match_rate,
                    describe(s.out_match_rate_desc),
                    device_control,
                    |ui| {
                        widgets::toggle(
                            ui,
                            &mut self.settings.output.match_sample_rate,
                            s.out_match_rate,
                        );
                    },
                );
                widgets::row_divider(ui);
                widgets::setting_row(
                    ui,
                    s.out_exclusive,
                    describe(s.out_exclusive_desc),
                    device_control,
                    |ui| {
                        widgets::toggle(ui, &mut self.settings.output.exclusive, s.out_exclusive);
                    },
                );
                widgets::row_divider(ui);
                widgets::setting_row(
                    ui,
                    s.out_upsample,
                    describe(s.out_upsample_desc),
                    device_control,
                    |ui| {
                        widgets::toggle(ui, &mut self.settings.output.upsample, s.out_upsample);
                    },
                );
                widgets::row_divider(ui);
            }
            // (Where the system cannot be asked for a rate the output is never at a
            // whole multiple of a song's: the filter would have nothing to do.)
            if !phone || crate::platform::RATE_CONTROL {
                widgets::setting_row(ui, s.out_filter, Some(s.out_filter_desc), true, |ui| {
                    use crate::audio::upsample::Filter;
                    widgets::segmented(
                        ui,
                        "upsampling-filter",
                        &mut self.settings.output.filter,
                        &[
                            (Filter::Sharp, s.filter_sharp),
                            (Filter::Slow, s.filter_slow),
                            (Filter::Minimum, s.filter_minimum),
                        ],
                    );
                });
                widgets::row_divider(ui);
            }
            widgets::setting_row(ui, s.out_memory, Some(s.out_memory_desc), true, |ui| {
                widgets::toggle(ui, &mut self.settings.output.memory_playback, s.out_memory);
            });
        });
        if !phone || crate::platform::RATE_CONTROL {
            widgets::section_note(ui, s.out_filter_hint);
        }
        if phone && !crate::platform::RATE_CONTROL {
            widgets::section_note(ui, s.phone_quality_hint_fixed);
        } else if phone {
            widgets::section_note(ui, s.phone_quality_hint);
        } else {
            widgets::section_note(ui, s.out_quality_hint);
        }
        if self.settings.output != before {
            player.send(Command::SetOutput(self.settings.output));
        }

        ui.add_space(14.0);
        widgets::section_title(ui, s.replaygain);
        let before = self.settings.replaygain;
        widgets::card(ui, |ui| {
            widgets::setting_row(ui, s.rg_mode, Some(s.rg_mode_desc), true, |ui| {
                widgets::segmented(
                    ui,
                    "replaygain-mode",
                    &mut self.settings.replaygain.mode,
                    &[
                        (ReplayGainMode::Off, s.rg_off),
                        (ReplayGainMode::Track, s.rg_track),
                        (ReplayGainMode::Album, s.rg_album),
                    ],
                );
            });
            let enabled = self.settings.replaygain.mode != ReplayGainMode::Off;
            widgets::row_divider(ui);
            widgets::setting_row(ui, s.rg_preamp, Some(s.rg_preamp_desc), enabled, |ui| {
                let value = self.settings.replaygain.preamp_db;
                ui.allocate_ui_with_layout(
                    egui::vec2(58.0, 20.0),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        ui.label(RichText::new(format!("{value:+.1} dB")).small());
                    },
                );
                ui.spacing_mut().slider_width = 150.0;
                let slider =
                    egui::Slider::new(&mut self.settings.replaygain.preamp_db, -12.0..=12.0)
                        .step_by(0.5)
                        .show_value(false);
                let response = ui.add(slider);
                response.widget_info(|| {
                    egui::WidgetInfo::slider(enabled, f64::from(value), s.rg_preamp)
                });
                // Double-click returns to no extra gain.
                if response.double_clicked() {
                    self.settings.replaygain.preamp_db = 0.0;
                }
            });
            widgets::row_divider(ui);
            widgets::setting_row(
                ui,
                s.rg_prevent_clipping,
                Some(s.rg_clip_desc),
                enabled,
                |ui| {
                    widgets::toggle(
                        ui,
                        &mut self.settings.replaygain.prevent_clipping,
                        s.rg_prevent_clipping,
                    );
                },
            );
        });
        if self.settings.replaygain != before {
            player.send(Command::SetReplayGain(self.settings.replaygain));
        }
        self.loudness_card(ui);
        widgets::section_note(ui, s.rg_hint);
        self.room_card(ui);

        ui.add_space(14.0);
        widgets::section_title(ui, s.play_order);
        let order_before = (
            self.settings.shuffle_by_album,
            self.settings.resume_long_tracks,
        );
        let by_rating_before = self.settings.shuffle_by_rating;
        widgets::card(ui, |ui| {
            widgets::setting_row(
                ui,
                s.shuffle_by_album_row,
                Some(s.shuffle_by_album_desc),
                true,
                |ui| {
                    widgets::toggle(
                        ui,
                        &mut self.settings.shuffle_by_album,
                        s.shuffle_by_album_row,
                    );
                },
            );
            widgets::row_divider(ui);
            widgets::setting_row(
                ui,
                s.resume_long_row,
                Some(s.resume_long_desc),
                true,
                |ui| {
                    widgets::toggle(ui, &mut self.settings.resume_long_tracks, s.resume_long_row);
                },
            );
            widgets::row_divider(ui);
            widgets::setting_row(
                ui,
                s.shuffle_by_rating_row,
                Some(s.shuffle_by_rating_desc),
                true,
                |ui| {
                    widgets::toggle(
                        ui,
                        &mut self.settings.shuffle_by_rating,
                        s.shuffle_by_rating_row,
                    );
                },
            );
        });
        widgets::section_note(ui, s.play_order_hint);
        if self.settings.shuffle_by_rating != by_rating_before {
            player.send(Command::SetShuffleByRating(self.settings.shuffle_by_rating));
        }
        if self.settings.shuffle_by_album != order_before.0 {
            player.send(Command::SetShuffleByAlbum(self.settings.shuffle_by_album));
        }
        if self.settings.resume_long_tracks != order_before.1 {
            player.send(Command::SetResumeLongTracks(
                self.settings.resume_long_tracks,
            ));
        }

        ui.add_space(14.0);
        // Crossfade between songs that follow each other by themselves.
        widgets::section_title(ui, s.crossfade);
        let crossfade_before = self.settings.crossfade_secs;
        widgets::card(ui, |ui| {
            widgets::setting_row(ui, s.crossfade_row, Some(s.crossfade_desc), true, |ui| {
                widgets::segmented(
                    ui,
                    "crossfade",
                    &mut self.settings.crossfade_secs,
                    &[
                        (0, s.rg_off),
                        (2, s.crossfade_2),
                        (4, s.crossfade_4),
                        (6, s.crossfade_6),
                        (10, s.crossfade_10),
                    ],
                );
            });
        });
        widgets::section_note(ui, s.crossfade_hint);
        if self.settings.crossfade_secs != crossfade_before {
            player.send(Command::SetCrossfade(self.settings.crossfade_secs));
        }

        ui.add_space(14.0);
        // How fast songs go, at their own pitch.
        widgets::section_title(ui, s.speed);
        let speed_before = self.settings.speed_percent;
        let speeds = SPEEDS.map(|percent| (percent, crate::i18n::Lang::speed_label(percent)));
        let choices: Vec<(u16, &str)> = speeds
            .iter()
            .map(|(percent, label)| (*percent, label.as_str()))
            .collect();
        widgets::card(ui, |ui| {
            widgets::setting_row(ui, s.speed_row, Some(s.speed_desc), true, |ui| {
                widgets::segmented(ui, "speed", &mut self.settings.speed_percent, &choices);
            });
        });
        widgets::section_note(ui, s.speed_hint);
        if self.settings.speed_percent != speed_before {
            player.send(Command::SetSpeed(self.settings.speed_percent));
        }

        ui.add_space(14.0);
        widgets::section_title(ui, s.equalizer);
        let mut open_equalizer = false;
        widgets::card(ui, |ui| {
            let state = if self.settings.eq.is_active() {
                s.eq_row_on
            } else {
                s.eq_row_off
            };
            widgets::setting_row(ui, state, Some(s.eq_row_desc), true, |ui| {
                let button = egui::Button::new(s.open_guide).min_size(egui::vec2(0.0, 26.0));
                open_equalizer = ui.add(button).clicked();
            });
        });
        if open_equalizer {
            self.open_equalizer();
        }

        ui.add_space(14.0);
        widgets::section_title(ui, s.crossfeed);
        let crossfeed_before = self.settings.crossfeed;
        // Virtual speakers take the crossfeed's place while they are on: its row
        // keeps what it is set to, and cannot be changed meanwhile.
        let mut spatial = self.settings.spatial;
        widgets::card(ui, |ui| {
            widgets::setting_row(
                ui,
                s.crossfeed_row,
                Some(s.crossfeed_desc),
                !spatial,
                |ui| {
                    use crate::audio::Crossfeed;
                    ui.add_enabled_ui(!spatial, |ui| {
                        widgets::segmented(
                            ui,
                            "crossfeed",
                            &mut self.settings.crossfeed,
                            &[
                                (Crossfeed::Off, s.rg_off),
                                (Crossfeed::Light, s.crossfeed_light),
                                (Crossfeed::Medium, s.crossfeed_medium),
                                (Crossfeed::Strong, s.crossfeed_strong),
                            ],
                        );
                    });
                },
            );
            widgets::row_divider(ui);
            widgets::setting_row(ui, s.spatial_row, Some(s.spatial_desc), true, |ui| {
                widgets::toggle(ui, &mut spatial, s.spatial_row);
            });
        });
        widgets::section_note(ui, s.crossfeed_hint);
        widgets::section_note(ui, s.spatial_hint);
        if self.settings.crossfeed != crossfeed_before {
            player.send(Command::SetCrossfeed(self.settings.crossfeed));
        }
        if spatial != self.settings.spatial {
            self.set_spatial(spatial);
        }

        ui.add_space(14.0);
        self.correction_card(ui);

        ui.add_space(14.0);
        widgets::section_title(ui, s.radio);
        let radio_before = self.settings.radio;
        widgets::card(ui, |ui| {
            widgets::setting_row(ui, s.radio_row, Some(s.radio_desc), true, |ui| {
                widgets::toggle(ui, &mut self.settings.radio, s.radio_row);
            });
        });
        widgets::section_note(ui, s.radio_hint);
        if self.settings.radio != radio_before {
            player.send(Command::SetRadio(self.settings.radio));
        }
    }

    /// Room correction: the impulse response that was imported, whether it is
    /// applied, importing another and taking it away.
    fn room_card(&mut self, ui: &mut egui::Ui) {
        let s = self.s();
        ui.add_space(14.0);
        widgets::section_title(ui, s.room);
        let kept = self.settings.room.clone();
        let (mut import, mut remove) = (false, false);
        let mut on = kept.as_ref().is_some_and(|room| room.enabled);
        widgets::card(ui, |ui| {
            let desc = kept
                .as_ref()
                .map_or(s.room_none_desc, |room| room.name.as_str());
            widgets::setting_row(ui, s.room_row, Some(desc), kept.is_some(), |ui| {
                ui.add_enabled_ui(kept.is_some(), |ui| {
                    widgets::toggle(ui, &mut on, s.room_row);
                });
            });
            widgets::row_divider(ui);
            widgets::setting_row(ui, s.room_file_row, Some(s.room_file_desc), true, |ui| {
                let button = |text: &str| egui::Button::new(text).min_size(egui::vec2(0.0, 26.0));
                import = ui.add(button(s.correction_import)).clicked();
                remove = ui.add_enabled(kept.is_some(), button(s.delete)).clicked();
            });
        });
        widgets::section_note(ui, s.room_hint);
        if import {
            self.pick_room_file();
        } else if remove {
            self.remove_room();
        } else if kept.is_some_and(|room| room.enabled != on) {
            self.set_room_enabled(on);
        }
    }

    /// Headphone correction: which imported profile is applied, importing a file, and
    /// removing the selected profile.
    fn correction_card(&mut self, ui: &mut egui::Ui) {
        let s = self.s();
        let player = self.core.player.clone();
        widgets::section_title(ui, s.correction);
        let before = self.settings.correction.clone();
        let rate = self.player.output_sample_rate.unwrap_or(48_000);
        let summary = self.settings.active_correction().map(|p| {
            self.lang
                .correction_summary(p.filters.len(), p.preamp_db, p.peak_db(rate))
        });
        let mut import = false;
        let mut remove = false;
        // (begin anew, begin from the selected profile)
        let mut edit = (false, false);
        let mut toggle_values = false;
        let values_open = self.correction_values_open;
        let editing = self.peq_edit.is_some();
        widgets::card(ui, |ui| {
            let desc = summary.as_deref().unwrap_or(s.correction_none_desc);
            widgets::setting_row(ui, s.correction_row, Some(desc), true, |ui| {
                let selected = before.clone().unwrap_or_else(|| s.rg_off.to_string());
                // (While a profile is being made on screen, that one is heard:
                // another cannot be chosen under it.)
                ui.add_enabled_ui(!editing, |ui| {
                    egui::ComboBox::from_id_salt("correction-profile")
                        .selected_text(selected)
                        .width(200.0)
                        .height(320.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.settings.correction, None, s.rg_off);
                            let group = |ui: &mut egui::Ui, title: &str| {
                                ui.separator();
                                ui.label(RichText::new(title).small().weak());
                            };
                            // The user's own first, then the ones that come with the app.
                            let imported: Vec<String> = self
                                .settings
                                .corrections
                                .iter()
                                .map(|p| p.name.clone())
                                .collect();
                            if !imported.is_empty() {
                                group(ui, s.correction_group_imported);
                            }
                            for name in &imported {
                                ui.selectable_value(
                                    &mut self.settings.correction,
                                    Some(name.clone()),
                                    name,
                                );
                            }
                            group(ui, s.correction_group_builtin);
                            for profile in crate::audio::peq::builtin_profiles() {
                                // One of the same name that the user imported stands for it.
                                if imported.contains(&profile.name) {
                                    continue;
                                }
                                ui.selectable_value(
                                    &mut self.settings.correction,
                                    Some(profile.name.clone()),
                                    &profile.name,
                                );
                            }
                        });
                });
            });
            widgets::row_divider(ui);
            widgets::setting_row(
                ui,
                s.correction_file_row,
                Some(s.correction_file_desc),
                true,
                |ui| {
                    let button =
                        |text: &str| egui::Button::new(text).min_size(egui::vec2(0.0, 26.0));
                    import = ui
                        .add_enabled(!editing, button(s.correction_import))
                        .clicked();
                    // Removes the selected profile, if it is one that was imported.
                    remove = ui
                        .add_enabled(
                            self.settings.correction_is_imported() && !editing,
                            button(s.delete),
                        )
                        .clicked();
                },
            );
            widgets::row_divider(ui);
            widgets::setting_row(
                ui,
                s.correction_edit_row,
                Some(s.correction_edit_desc),
                true,
                |ui| {
                    let button =
                        |text: &str| egui::Button::new(text).min_size(egui::vec2(0.0, 26.0));
                    edit.0 = ui.add_enabled(!editing, button(s.correction_new)).clicked();
                    edit.1 = ui
                        .add_enabled(
                            !editing && self.settings.correction.is_some(),
                            button(s.correction_edit),
                        )
                        .clicked();
                },
            );
            widgets::row_divider(ui);
            widgets::setting_row(
                ui,
                s.correction_values_row,
                Some(s.correction_values_desc),
                true,
                |ui| {
                    let label = if values_open {
                        s.correction_values_hide
                    } else {
                        s.correction_values_show
                    };
                    // (While a profile is edited its values are in the editor.)
                    toggle_values = ui
                        .add_enabled(
                            !editing && self.settings.correction.is_some(),
                            egui::Button::new(label).min_size(egui::vec2(0.0, 26.0)),
                        )
                        .clicked();
                },
            );
        });
        if toggle_values {
            self.correction_values_open = !values_open;
        }
        if edit.0 || edit.1 {
            self.peq_edit_begin(edit.1);
        }
        self.correction_editor(ui, rate);
        self.correction_values(ui, rate);
        widgets::section_note(ui, s.correction_hint);
        // (Asked first: the bands of a profile that was made by hand are in no file.)
        if remove && let Some(name) = &before {
            self.dialog = Some(super::dialogs::Dialog::DeleteCorrection(name.clone()));
        }
        // (While a profile is edited, what is edited is what is heard.)
        if self.settings.correction != before && self.peq_edit.is_none() {
            player.send(Command::SetCorrection(
                self.settings.active_correction().cloned(),
            ));
        }
        if import {
            self.pick_correction_file();
        }
    }

    /// The profile whose values are shown now: the chosen one, where the listener asked
    /// to see its values and no profile is being edited (the editor shows its own).
    pub(super) fn correction_values_shown(&self) -> Option<&crate::audio::PeqProfile> {
        if !self.correction_values_open || self.peq_edit.is_some() {
            return None;
        }
        self.settings.active_correction()
    }

    /// The values of the chosen correction profile, to be read: its response as a
    /// curve, the preamp, and a line for each band as the profile has it (kind,
    /// frequency, gain, Q). Those of the profiles that come with the app too, which
    /// could be seen nowhere else. Nothing here until the listener asks for it.
    fn correction_values(&self, ui: &mut egui::Ui, rate: u32) {
        let s = self.s();
        let Some(profile) = self.correction_values_shown() else {
            return;
        };
        let touch = theme::touch(ui.ctx());
        let dim = theme::dim(ui);
        ui.add_space(10.0);
        widgets::section_title(
            ui,
            &format!("{} · {}", s.correction_values_row, profile.name),
        );
        widgets::card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.add_space(6.0);
            // What the preamp and the bands do together, as the player applies them
            // (a preamp that had to give way shows beside the one in the profile).
            let applied = profile.clone().sanitized();
            let (curve, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), if touch { 130.0 } else { 150.0 }),
                egui::Sense::hover(),
            );
            super::equalizer::paint_response(ui, curve, true, |hz| applied.response_db(rate, hz));
            let size = if touch { 15.0 } else { 13.0 };
            let number = |text: String| RichText::new(text).font(egui::FontId::monospace(size));
            ui.horizontal(|ui| {
                ui.label(RichText::new(s.correction_preamp).color(dim));
                ui.label(number(gain_text(profile.preamp_db)));
                if applied.preamp_db < profile.preamp_db - 0.05 {
                    ui.label(
                        RichText::new(format!("→ {}", gain_text(applied.preamp_db)))
                            .small()
                            .color(dim),
                    );
                }
            });
            egui::Grid::new("correction-values")
                .num_columns(5)
                .spacing(egui::vec2(if touch { 14.0 } else { 22.0 }, 6.0))
                .show(ui, |ui| {
                    let head = |ui: &mut egui::Ui, text: &str| {
                        ui.label(RichText::new(text).small().color(dim));
                    };
                    head(ui, "#");
                    head(ui, s.correction_col_kind);
                    head(ui, s.correction_col_hz);
                    head(ui, s.correction_col_gain);
                    head(ui, "Q");
                    ui.end_row();
                    for (at, band) in profile.filters.iter().enumerate() {
                        let [kind, hz, gain, q] = band_texts(s, band);
                        ui.label(RichText::new((at + 1).to_string()).color(dim));
                        ui.label(RichText::new(kind).size(size));
                        // (Each number as wide as the widest of its column, so that
                        // the digits stand under one another.)
                        ui.label(number(format!("{hz:>9}")));
                        ui.label(number(format!("{gain:>8}")));
                        ui.label(number(q));
                        ui.end_row();
                    }
                });
            ui.add_space(6.0);
        });
        widgets::section_note(ui, s.correction_values_hint);
    }

    /// The correction profile that is being made or changed on screen: its name, its
    /// response as a curve, the preamp, and a line for each band (kind, frequency,
    /// gain, Q). Nothing here while no profile is being edited.
    fn correction_editor(&mut self, ui: &mut egui::Ui, rate: u32) {
        use crate::audio::{PeqFilter, PeqKind};
        let s = self.s();
        let Some(mut edit) = self.peq_edit.take() else {
            return;
        };
        let touch = super::theme::touch(ui.ctx());
        let (mut save, mut cancel) = (false, false);
        ui.add_space(10.0);
        widgets::section_title(ui, s.correction_editor);
        widgets::card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.horizontal(|ui| {
                ui.label(RichText::new(s.correction_name).color(super::theme::dim(ui)));
                ui.add(
                    egui::TextEdit::singleline(&mut edit.profile.name)
                        .desired_width(ui.available_width().min(260.0))
                        .char_limit(crate::audio::peq::MAX_NAME_CHARS),
                )
                .widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::TextInput, true, s.correction_name)
                });
            });
            // What the bands and the preamp do together, as the player applies them
            // (a preamp that had to give way shows here).
            let applied = edit.profile.clone().sanitized();
            let (curve, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), if touch { 130.0 } else { 150.0 }),
                egui::Sense::hover(),
            );
            super::equalizer::paint_response(ui, curve, true, |hz| applied.response_db(rate, hz));
            ui.horizontal(|ui| {
                ui.label(RichText::new(s.correction_preamp).color(super::theme::dim(ui)));
                let preamp = f64::from(edit.profile.preamp_db);
                ui.add(
                    egui::DragValue::new(&mut edit.profile.preamp_db)
                        .range(-24.0..=12.0)
                        .speed(0.1)
                        .fixed_decimals(1)
                        .suffix(" dB"),
                )
                .widget_info(|| named_value(preamp, s.correction_preamp));
                if applied.preamp_db < edit.profile.preamp_db - 0.05 {
                    ui.label(
                        RichText::new(format!("→ {:.1} dB", applied.preamp_db))
                            .small()
                            .color(super::theme::dim(ui)),
                    );
                }
            });
            let mut removed = None;
            for (at, filter) in edit.profile.filters.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let kind = match filter.kind {
                        PeqKind::Peak => s.correction_kind_peak,
                        PeqKind::LowShelf => s.correction_kind_low,
                        PeqKind::HighShelf => s.correction_kind_high,
                    };
                    // What a screen reader says of each field: which band, and what of
                    // it (the numbers alone would not tell one band from another).
                    let band = format!("{} {}", s.correction_band, at + 1);
                    let named = |what: &str| format!("{band}: {what}");
                    let kind_name = format!("{}, {kind}", named(s.correction_col_kind));
                    egui::ComboBox::from_id_salt(("correction-band-kind", at))
                        .selected_text(kind)
                        .width(if touch { 86.0 } else { 104.0 })
                        .show_ui(ui, |ui| {
                            for (value, label) in [
                                (PeqKind::Peak, s.correction_kind_peak),
                                (PeqKind::LowShelf, s.correction_kind_low),
                                (PeqKind::HighShelf, s.correction_kind_high),
                            ] {
                                ui.selectable_value(&mut filter.kind, value, label);
                            }
                        })
                        .response
                        .widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::ComboBox, true, &kind_name)
                        });
                    let (hz, gain, q) = (
                        f64::from(filter.hz),
                        f64::from(filter.gain_db),
                        f64::from(filter.q),
                    );
                    // (The higher the frequency, the wider a step of the drag.)
                    let step = f64::from(filter.hz) * 0.01;
                    ui.add(
                        egui::DragValue::new(&mut filter.hz)
                            .range(20.0..=20_000.0)
                            .speed(step)
                            .fixed_decimals(0)
                            .suffix(" Hz"),
                    )
                    .widget_info(|| named_value(hz, &named(s.correction_col_hz)));
                    ui.add(
                        egui::DragValue::new(&mut filter.gain_db)
                            .range(-24.0..=24.0)
                            .speed(0.1)
                            .fixed_decimals(1)
                            .suffix(" dB"),
                    )
                    .widget_info(|| named_value(gain, &named(s.correction_col_gain)));
                    ui.add(
                        egui::DragValue::new(&mut filter.q)
                            .range(0.1..=10.0)
                            .speed(0.01)
                            .fixed_decimals(2)
                            .prefix("Q "),
                    )
                    .widget_info(|| named_value(q, &named("Q")));
                    if widgets::icon_button(
                        ui,
                        super::icons::Icon::Close,
                        s.correction_remove_band,
                        if touch { 30.0 } else { 20.0 },
                        false,
                    )
                    .clicked()
                    {
                        removed = Some(at);
                    }
                });
            }
            if let Some(at) = removed {
                edit.profile.filters.remove(at);
            }
            ui.horizontal(|ui| {
                let button = |text: &str| egui::Button::new(text).min_size(egui::vec2(0.0, 26.0));
                let room = edit.profile.filters.len() < crate::audio::peq::MAX_FILTERS;
                if ui
                    .add_enabled(room, button(s.correction_add_band))
                    .clicked()
                {
                    edit.profile.filters.push(PeqFilter {
                        kind: PeqKind::Peak,
                        hz: 1_000.0,
                        gain_db: 0.0,
                        q: 1.0,
                    });
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    save = ui.add(button(s.correction_save)).clicked();
                    cancel = ui.add(button(s.cancel)).clicked();
                });
            });
        });
        widgets::section_note(ui, s.correction_edit_hint);
        self.peq_edit = Some(edit);
        if save {
            self.peq_edit_save();
        } else if cancel {
            self.peq_edit_cancel();
        } else {
            self.peq_edit_listen();
        }
    }

    /// Measuring the loudness of songs without leveling tags: how many are waiting,
    /// a button to start or stop, the progress, and a way to forget what was measured.
    fn loudness_card(&mut self, ui: &mut egui::Ui) {
        let s = self.s();
        let library = self.core.library.clone();
        let status = library.loudness_status();
        let [waiting, measured, _] = self.counted("loudness", |snapshot| {
            let measured = snapshot.tracks.iter().filter(|t| t.measured.is_some());
            let waiting = crate::library::songs_to_measure(&snapshot.tracks);
            [waiting, measured.count(), 0]
        });
        let text = if status.running {
            self.lang
                .loudness_progress(true, status.done, status.total, status.failed)
        } else if waiting > 0 {
            self.lang.loudness_waiting(waiting)
        } else if status.done > 0 {
            self.lang
                .loudness_progress(false, status.done, status.total, status.failed)
        } else {
            s.rg_measure_none.to_string()
        };
        ui.add_space(8.0);
        widgets::card(ui, |ui| {
            widgets::setting_row(ui, s.rg_measure, Some(&text), true, |ui| {
                let label = if status.running {
                    s.rg_measure_stop
                } else {
                    s.rg_measure_start
                };
                let button = egui::Button::new(label).min_size(egui::vec2(0.0, 26.0));
                if ui
                    .add_enabled(status.running || waiting > 0, button)
                    .clicked()
                {
                    if status.running {
                        library.cancel_loudness();
                    } else {
                        library.measure_loudness();
                    }
                }
            });
            if status.running {
                let fraction = status.done as f32 / status.total.max(1) as f32;
                ui.add(egui::ProgressBar::new(fraction).desired_height(4.0));
                // The numbers move without any input.
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(250));
            }
            if measured > 0 {
                widgets::row_divider(ui);
                let count = self.lang.song_count(measured);
                widgets::setting_row(ui, s.rg_measured, Some(&count), !status.running, |ui| {
                    let button = egui::Button::new(s.rg_forget).min_size(egui::vec2(0.0, 26.0));
                    if ui.add(button).clicked() {
                        // Waits for the database: on the edit thread, not in a frame.
                        self.edit(|library| {
                            library.forget_loudness();
                            None
                        });
                    }
                });
            }
        });
    }

    /// A reference of the keyboard shortcuts, grouped the way people look for them.
    fn settings_shortcuts(&mut self, ui: &mut egui::Ui) {
        let s = self.s();
        let mut window = vec![
            ("⌘ U", s.menu_show_queue),
            ("⌘ I", s.menu_show_info),
            ("⇧ ⌘ U", s.menu_show_meter),
            ("⇧ ⌘ P", s.menu_mini_player),
            ("⌘ E", s.equalizer),
            ("⌘ +   ⌘ −   ⌘ 0", s.shortcut_zoom),
            ("⌘ ,", s.menu_settings),
            ("⌘ W", s.menu_close_window),
            ("⌘ Q", s.menu_quit),
        ];
        // (On Windows the window is closed by quitting: there is no key for closing
        // it alone.)
        if cfg!(windows) {
            window.retain(|(keys, _)| *keys != "⌘ W");
        }
        let groups: [(&str, &[(&str, &str)]); 4] = [
            (
                s.settings_playback,
                &[
                    ("Space", s.menu_play_pause),
                    ("⌘ →", s.menu_next),
                    ("⌘ ←", s.menu_previous),
                    ("⌥ ⌘ →", s.menu_seek_forward),
                    ("⌥ ⌘ ←", s.menu_seek_back),
                    ("⇧ ⌘ .", s.menu_stop_after_current),
                    ("⌘ B", s.shortcut_repeat_section),
                    ("⌘ ↑", s.menu_volume_up),
                    ("⌘ ↓", s.menu_volume_down),
                    ("⇧ ⌘ M", s.menu_mute),
                    ("⌘ S", s.menu_toggle_shuffle),
                    ("⇧ ⌘ R", s.menu_cycle_repeat),
                ],
            ),
            (
                s.menu_song,
                &[
                    ("Return", s.shortcut_play_selected),
                    ("⌘ Return", s.play_next),
                    ("⇧ ⌘ Return", s.add_to_queue),
                    ("⌘ D", s.menu_song_favorite),
                    ("⇧ ⌘ F", s.show_in_finder),
                    ("⌥ ⌘ I", s.song_info),
                    ("↑ ↓   ⇧ ↑ ↓", s.shortcut_move_selection),
                    ("⌘ A", s.menu_select_all),
                    ("Delete", s.shortcut_remove),
                    ("⌥ ↑   ⌥ ↓", s.shortcut_reorder_queue),
                ],
            ),
            (
                s.library,
                &[
                    ("⌘ F", s.menu_find),
                    ("Esc", s.shortcut_clear_search),
                    ("⌘ L", s.menu_go_to_current),
                    ("⌘ O", s.menu_open_files),
                    ("⇧ ⌘ O", s.menu_add_folder),
                    ("⌘ N", s.menu_new_playlist),
                    ("⌘ R", s.menu_rescan),
                ],
            ),
            (s.shortcuts_group_window, &window),
        ];
        shortcut_table(ui, &groups);
        widgets::section_note(ui, s.shortcuts_note);
    }

    /// The keys of a keyboard that work on the phone screens (where the phone passes
    /// keys on): those of the menu commands that have a meaning there.
    pub(super) fn phone_settings_shortcuts(&mut self, ui: &mut egui::Ui) {
        let s = self.s();
        let groups: [(&str, &[(&str, &str)]); 4] = [
            (
                s.settings_playback,
                &[
                    ("Space", s.menu_play_pause),
                    ("⌘ →", s.menu_next),
                    ("⌘ ←", s.menu_previous),
                    ("⌥ ⌘ →", s.menu_seek_forward),
                    ("⌥ ⌘ ←", s.menu_seek_back),
                    ("⇧ ⌘ .", s.menu_stop_after_current),
                    ("⌘ B", s.shortcut_repeat_section),
                    ("⌘ ↑", s.menu_volume_up),
                    ("⌘ ↓", s.menu_volume_down),
                    ("⇧ ⌘ M", s.menu_mute),
                    ("⌘ S", s.menu_toggle_shuffle),
                    ("⇧ ⌘ R", s.menu_cycle_repeat),
                ],
            ),
            (
                s.phone_shortcuts_song,
                &[
                    ("⌘ D", s.menu_song_favorite),
                    ("⌘ I", s.song_info),
                    ("⌘ L", s.phone_show_in_songs),
                    ("⇧ ⌘ F", s.show_in_finder),
                ],
            ),
            (
                s.phone_shortcuts_screen,
                &[
                    ("⌘ F", s.menu_find),
                    ("⌘ U", s.menu_show_queue),
                    ("⇧ ⌘ U", s.menu_show_meter),
                    ("⌘ E", s.equalizer),
                    ("⌘ ,", s.menu_settings),
                    ("Esc", s.phone_shortcut_back),
                ],
            ),
            (
                s.library,
                &[
                    ("⌘ O", s.menu_open_files),
                    ("⇧ ⌘ O", s.menu_add_folder),
                    ("⌘ N", s.menu_new_playlist),
                    ("⌘ R", s.menu_rescan),
                ],
            ),
        ];
        shortcut_table(ui, &groups);
        widgets::section_note(ui, s.phone_shortcuts_note);
    }

    pub(super) fn settings_about(&mut self, ui: &mut egui::Ui) {
        let s = self.s();
        let dim = theme::dim(ui);
        if self.about_icon.is_none()
            && let Ok(image) = image::load_from_memory(APP_ICON_PNG)
        {
            let rgba = image.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            let pixels = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
            self.about_icon = Some(ui.ctx().load_texture(
                "app-icon",
                pixels,
                egui::TextureOptions::LINEAR,
            ));
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(76.0), Sense::hover());
            if let Some(texture) = &self.about_icon {
                egui::Image::new(egui::load::SizedTexture::new(texture.id(), rect.size()))
                    .paint_at(ui, rect);
            }
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.add_space(8.0);
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(
                    RichText::new(s.app_name)
                        .font(theme::semibold(22.0))
                        .color(ui.visuals().strong_text_color()),
                );
                ui.label(
                    RichText::new(format!(
                        "{} {} · {} {}",
                        s.version,
                        crate::app::VERSION,
                        s.built,
                        crate::app::BUILT
                    ))
                    .color(dim),
                );
                ui.label(RichText::new(s.about_body).small().color(dim));
            });
        });

        ui.add_space(14.0);
        let mut open_guide = false;
        let mut save_log = false;
        let log_dir = self.core.paths.log_dir.clone();
        let data_dir = self.core.paths.data_dir.clone();
        widgets::card(ui, |ui| {
            let button = |ui: &mut egui::Ui, text: &str| {
                ui.add(egui::Button::new(text).min_size(egui::vec2(0.0, 26.0)))
                    .clicked()
            };
            // On a phone the guide is a page of its own in Settings, and there is no
            // file manager to show the app's folders in.
            if !self.phone_mode {
                widgets::setting_row(
                    ui,
                    s.menu_user_guide,
                    Some(s.about_guide_desc),
                    true,
                    |ui| {
                        open_guide = button(ui, s.open_guide);
                    },
                );
                widgets::row_divider(ui);
            }
            if !crate::platform::PHONE {
                widgets::setting_row(ui, s.log_folder, Some(s.log_folder_desc), true, |ui| {
                    if button(ui, s.show_in_finder) {
                        finder::reveal(&log_dir);
                    }
                });
                widgets::row_divider(ui);
                widgets::setting_row(ui, s.data_folder, Some(s.data_folder_desc), true, |ui| {
                    if button(ui, s.show_in_finder) {
                        finder::reveal(&data_dir);
                    }
                });
                widgets::row_divider(ui);
            } else {
                // A phone's app folders cannot be looked into: a copy of the log is
                // handed out instead.
                widgets::setting_row(ui, s.log_save, Some(s.log_folder_desc), true, |ui| {
                    save_log = button(ui, s.log_save_button);
                });
                widgets::row_divider(ui);
            }
            let toggle = if self.licenses_shown {
                s.licenses_hide
            } else {
                s.licenses_show
            };
            widgets::setting_row(ui, s.licenses, Some(s.licenses_desc), true, |ui| {
                if button(ui, toggle) {
                    self.licenses_shown = !self.licenses_shown;
                }
            });
        });

        if open_guide {
            self.open_guide();
        }
        if save_log {
            self.save_log();
        }

        // A phone: what earlier runs left of their errors, to be read here (and passed
        // on) without getting a file off the phone first.
        let mut copy_record = false;
        if crate::platform::PHONE {
            let errors = self.past_errors().to_vec();
            if !errors.is_empty() {
                ui.add_space(14.0);
                widgets::card(ui, |ui| {
                    ui.label(egui::RichText::new(s.past_errors).strong());
                    ui.label(
                        egui::RichText::new(s.past_errors_desc)
                            .small()
                            .color(super::theme::dim(ui)),
                    );
                    ui.add_space(6.0);
                    // All of it at once, and more than fits here: to be pasted where
                    // the problem is reported, instead of a photo of this page.
                    copy_record |= ui
                        .add(egui::Button::new(s.copy_record).min_size(egui::vec2(0.0, 30.0)))
                        .clicked();
                    ui.add_space(6.0);
                    for line in &errors {
                        ui.add(
                            egui::Label::new(egui::RichText::new(line).monospace().small()).wrap(),
                        );
                        ui.add_space(4.0);
                    }
                });
            }
        }

        if let Some(reading) = super::memory::latest() {
            ui.add_space(14.0);
            widgets::section_title(ui, s.memory_section);
            widgets::card(ui, |ui| {
                ui.label(
                    egui::RichText::new(s.memory_desc)
                        .small()
                        .color(super::theme::dim(ui)),
                );
                ui.add_space(6.0);
                widgets::setting_row(ui, s.copy_record, Some(s.copy_record_desc), true, |ui| {
                    copy_record |= ui
                        .add(egui::Button::new(s.copy_short).min_size(egui::vec2(0.0, 26.0)))
                        .clicked();
                });
                // What the screen is drawn with (a phone's driver has been the cause
                // of what this card was made to show).
                if let Some(adapter) = super::renderer::adapter() {
                    ui.add_space(6.0);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("{}: {adapter}", s.graphics_now))
                                .small()
                                .color(super::theme::dim(ui)),
                        )
                        .wrap(),
                    );
                }
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!(
                            "{reading} (of {} mappings)",
                            super::memory::MAPPINGS_ALLOWED
                        ))
                        .monospace()
                        .small(),
                    )
                    .wrap(),
                );
            });
            // The numbers are read every two seconds.
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs(1));
        }

        if copy_record {
            let report = self.error_report();
            self.copy_text(ui.ctx(), report);
        }

        // The privacy policy, a page of the project's site. Google Play asks for a
        // link to it inside the app as well as on the store's page.
        if cfg!(target_os = "android") {
            ui.add_space(14.0);
            let mut open = false;
            widgets::card(ui, |ui| {
                widgets::setting_row(
                    ui,
                    s.privacy_policy,
                    Some(s.privacy_policy_desc),
                    true,
                    |ui| {
                        open = ui
                            .add(
                                egui::Button::new(s.privacy_policy_open)
                                    .min_size(egui::vec2(0.0, 26.0)),
                            )
                            .clicked();
                    },
                );
            });
            if open {
                crate::platform::open_web_page(privacy_policy_address(self.lang));
            }
        }

        if self.licenses_shown {
            // The notices themselves (THIRD_PARTY_NOTICES.md), below the card.
            ui.add_space(14.0);
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                markdown::show(ui, license_notices(), NOTICES_LOOK, |_, _| {});
            });
        }
    }
}

/// Where the privacy policy is, in the language of the app (site/privacy.html and
/// site/en/privacy.html, published as the project's pages).
pub(super) fn privacy_policy_address(lang: crate::i18n::Lang) -> &'static str {
    match lang {
        crate::i18n::Lang::Ko => "https://ywjung.github.io/oneum/privacy.html",
        crate::i18n::Lang::En => "https://ywjung.github.io/oneum/en/privacy.html",
    }
}

/// A gain as it is read: one decimal, with its sign ("+6.6 dB", "-4.5 dB", "0.0 dB").
pub(super) fn gain_text(db: f32) -> String {
    // (What rounds to nothing has no sign.)
    if db.abs() < 0.05 {
        "0.0 dB".to_string()
    } else {
        format!("{db:+.1} dB")
    }
}

/// A band of a correction profile as it is read in the list of the profile's values:
/// its kind, frequency, gain and Q.
pub(super) fn band_texts(s: &crate::i18n::Strings, band: &crate::audio::PeqFilter) -> [String; 4] {
    use crate::audio::PeqKind;
    let kind = match band.kind {
        PeqKind::Peak => s.correction_kind_peak,
        PeqKind::LowShelf => s.correction_kind_low,
        PeqKind::HighShelf => s.correction_kind_high,
    };
    // A whole number of Hz as files give it, with a decimal only where one is there.
    let hz = if (band.hz - band.hz.round()).abs() < 0.05 {
        format!("{} Hz", crate::i18n::group_digits(band.hz.round() as usize))
    } else {
        format!("{:.1} Hz", band.hz)
    };
    [
        kind.to_string(),
        hz,
        gain_text(band.gain_db),
        format!("{:.2}", band.q),
    ]
}

/// What a screen reader is told of a number that is set by dragging: its name and
/// its value (a field that says only "12.0" does not say what it is).
fn named_value(value: f64, name: &str) -> egui::WidgetInfo {
    egui::WidgetInfo {
        label: Some(name.to_string()),
        ..egui::WidgetInfo::drag_value(true, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use markdown::{Block, Span, web_address};

    fn plain(spans: &[Span]) -> String {
        spans.iter().map(|s| s.text.as_str()).collect()
    }

    /// The privacy policy the About page opens is a page of the project's site, in
    /// each language: an address the app will pass on to the browser, and a file that
    /// is there to be published.
    #[test]
    fn the_privacy_policy_of_each_language_is_a_page_of_the_site() {
        let site = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("site");
        for (lang, file) in [
            (crate::i18n::Lang::Ko, "privacy.html"),
            (crate::i18n::Lang::En, "en/privacy.html"),
        ] {
            let address = privacy_policy_address(lang);
            assert!(crate::platform::is_web_address(address), "{address}");
            let page = address
                .strip_prefix("https://ywjung.github.io/oneum/")
                .expect("a page of the project's site");
            assert_eq!(page, file);
            assert!(site.join(page).is_file(), "site/{page} is not there");
        }
    }

    /// A band's values as the list of a profile's values shows them: the kind by its
    /// name, the frequency with grouped digits (a decimal only where there is one),
    /// the gain with its sign and one decimal, Q with two.
    #[test]
    fn the_values_of_a_band_as_they_are_read() {
        use crate::audio::{PeqFilter, PeqKind};
        let s = crate::i18n::Lang::En.strings();
        let band = |kind, hz, gain_db, q| PeqFilter {
            kind,
            hz,
            gain_db,
            q,
        };
        assert_eq!(
            band_texts(s, &band(PeqKind::LowShelf, 105.0, 6.6, 0.7)),
            ["Low Shelf", "105 Hz", "+6.6 dB", "0.70"]
        );
        assert_eq!(
            band_texts(s, &band(PeqKind::Peak, 12_500.0, -4.5, 2.5)),
            ["Peak", "12,500 Hz", "-4.5 dB", "2.50"]
        );
        assert_eq!(
            band_texts(s, &band(PeqKind::HighShelf, 62.5, 0.0, 1.414)),
            ["High Shelf", "62.5 Hz", "0.0 dB", "1.41"]
        );
        let ko = crate::i18n::Lang::Ko.strings();
        assert_eq!(
            band_texts(ko, &band(PeqKind::Peak, 1_000.0, 1.0, 1.0))[0],
            "피크"
        );
        // What rounds to nothing has no sign.
        assert_eq!(gain_text(-0.04), "0.0 dB");
        assert_eq!(gain_text(-6.2), "-6.2 dB");
        assert_eq!(gain_text(3.0), "+3.0 dB");
    }

    #[test]
    fn the_window_fits_small_and_zoomed_windows() {
        let header = 92.0;
        // Room enough: full size, a little above the centre.
        assert_eq!(
            fit(egui::vec2(1180.0, 760.0), header),
            (WIDTH, BODY_HEIGHT, LIFT)
        );
        // The smallest main window (760 × 480): narrower body, whole window inside.
        let (width, body, lift) = fit(egui::vec2(760.0, 480.0), header);
        assert_eq!(width, WIDTH);
        assert!(header + body + 2.0 * EDGE <= 480.0, "{body}");
        assert_eq!(lift, 0.0);
        // Zoomed to 150 %: 760 × 480 pixels are about 507 × 320 points.
        let (width, body, _) = fit(egui::vec2(507.0, 320.0), header);
        assert!(width <= 507.0 - 2.0 * EDGE);
        assert!(header + body + 2.0 * EDGE <= 320.0, "{body}");
        assert!(body >= MIN_BODY_HEIGHT);
    }

    /// The notices that ship: all of the document is understood, the tables are whole.
    #[test]
    fn the_open_source_notices_are_fully_understood() {
        let blocks = license_notices();
        let headings: Vec<&str> = blocks
            .iter()
            .filter_map(|b| match b {
                Block::Heading(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(headings, ["License summary", "Crates", "Data"]);
        let tables: Vec<_> = blocks
            .iter()
            .filter_map(|b| match b {
                Block::Table { head, rows } => Some((head, rows)),
                _ => None,
            })
            .collect();
        // The crates, and the data that is compiled in without being a crate.
        let [(head, rows), (data_head, data_rows)] = tables[..] else {
            panic!("two tables expected, found {}", tables.len());
        };
        let names: Vec<String> = data_head.iter().map(|c| plain(c)).collect();
        assert_eq!(names, ["Data", "License", "Source"]);
        // The headphone corrections, and the head responses of the virtual speakers.
        let expected = [("AutoEq", "Jaakko Pasanen"), ("SADIE II", "Apache-2.0")];
        assert_eq!(data_rows.len(), expected.len());
        for (row, (what, license)) in data_rows.iter().zip(expected) {
            assert_eq!(row.len(), 3, "{row:?}");
            assert!(plain(&row[0]).contains(what), "{row:?}");
            assert!(plain(&row[1]).contains(license), "{row:?}");
            assert!(web_address(&row[2]).is_some(), "{row:?}");
        }
        let names: Vec<String> = head.iter().map(|c| plain(c)).collect();
        assert_eq!(names, ["Crate", "Version", "License", "Source"]);
        // As many rows as the document says there are crates.
        let stated = LICENSE_NOTICES
            .lines()
            .find_map(|l| l.strip_prefix("Crates: "))
            .and_then(|n| n.trim().parse::<usize>().ok())
            .expect("the crate count is stated");
        assert_eq!(rows.len(), stated);
        assert!(rows.len() > 100);
        for row in rows {
            assert_eq!(row.len(), 4, "{row:?}");
            assert!(row.iter().all(|cell| !plain(cell).is_empty()), "{row:?}");
            // Where the crate comes from is a link.
            assert!(web_address(&row[3]).is_some(), "{row:?}");
        }
        // One line per license in the summary, each with the license as code.
        let licenses = blocks
            .iter()
            .filter(
                |b| matches!(b, Block::Item { text, .. } if text.first().is_some_and(|s| s.code)),
            )
            .count();
        assert!(licenses >= 10);
        // Nothing is left as markup.
        for block in blocks {
            let texts: Vec<String> = match block {
                Block::Title(t) | Block::Heading(t) => vec![t.clone()],
                Block::Paragraph(s) | Block::Item { text: s, .. } => vec![plain(s)],
                Block::Table { head, rows } => head
                    .iter()
                    .chain(rows.iter().flatten())
                    .map(|c| plain(c))
                    .collect(),
                Block::Flow(_) => panic!("the notices have no diagrams"),
            };
            for text in texts {
                assert!(
                    !text.contains('`') && !text.contains("**") && !text.starts_with(['#', '|']),
                    "markup left in: {text}"
                );
            }
        }
    }
}
