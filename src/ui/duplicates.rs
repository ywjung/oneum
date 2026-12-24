//! The window of the songs that are in the library more than once
//! (`library::duplicates`): the groups, and for the one that is chosen its songs
//! side by side, each with where it lies, its album, its length and what it is made
//! of, to be listened to, and a copy to be taken out of the library (what was done
//! with it goes to the one that stays; the file is not touched). The same window on
//! a desk and on a phone.
use super::{Action, AppEvent, OneumApp, Toast, ToastAction, theme};
use crate::i18n::format_time;
use crate::library::duplicates::{Found, Group, Kinship};
use crate::library::relink::Relinked;
use crate::model::{Track, TrackId};
use eframe::egui::{self, RichText, Sense};
use std::sync::Arc;

/// The window while it is open.
pub(super) struct DuplicatesWindow {
    /// The groups, as of `found_at` (the library's generation they were looked for
    /// at); `None` while they are looked for the first time.
    groups: Option<Vec<Group>>,
    /// How many more groups there are than those.
    left_out: usize,
    found_at: Option<u64>,
    /// They are being looked for (again).
    looking: bool,
    /// The group that shows, by one of its songs; `None`: the list of the groups.
    chosen: Option<TrackId>,
    /// A song whose taking out is being asked about.
    asking: Option<TrackId>,
    /// A copy is being taken out: nothing else is asked for meanwhile.
    folding: bool,
    /// What shows is shown from its top in the first frame after it changed.
    from_top: bool,
    /// Where what can be pressed was drawn last, by a name (for verification).
    shown: Vec<(String, egui::Rect)>,
}

/// What a file is made of ("FLAC · 24 bit · 96 kHz").
fn quality(track: &Track) -> String {
    let mut parts = vec![track.codec.clone()];
    if let Some(bits) = track.bit_depth {
        parts.push(format!("{bits} bit"));
    } else if let Some(kbps) = track.bitrate_kbps {
        parts.push(format!("{kbps} kbps"));
    }
    parts.push(super::panels::kilohertz(track.sample_rate));
    parts.join(" · ")
}

/// The group a song is in.
fn group_of(groups: &[Group], song: TrackId) -> Option<&Group> {
    groups
        .iter()
        .find(|group| group.songs.iter().any(|(track, _)| track.id == song))
}

/// The song that takes over what was done with `gone` when it is taken out of its
/// group: the group's first song, or the next one where `gone` is the first.
fn keeper(group: &Group, gone: TrackId) -> Option<Arc<Track>> {
    group
        .songs
        .iter()
        .map(|(track, _)| track)
        .find(|track| track.id != gone)
        .cloned()
}

impl OneumApp {
    /// Opens the window: on the list of the groups, or on the group of a song.
    pub(super) fn open_duplicates(&mut self, song: Option<TrackId>) {
        self.duplicates = Some(DuplicatesWindow {
            groups: None,
            left_out: 0,
            found_at: None,
            looking: false,
            chosen: song,
            asking: None,
            folding: false,
            from_top: true,
            shown: Vec::new(),
        });
        self.look_for_duplicates();
    }

    /// Whether the window is open.
    pub(super) fn duplicates_open(&self) -> bool {
        self.duplicates.is_some()
    }

    /// Looks for the groups off the UI thread (the database is asked for the
    /// prints of the songs).
    fn look_for_duplicates(&mut self) {
        let generation = self.lib_generation;
        let Some(window) = self.duplicates.as_mut() else {
            return;
        };
        window.looking = true;
        window.found_at = Some(generation);
        // (The group that shows is found again, wherever it stands among the others.)
        let asked = window.chosen;
        self.edit(move |library| Some(AppEvent::DuplicatesFound(library.duplicate_groups(asked))));
    }

    /// The groups were found.
    pub(super) fn duplicates_found(&mut self, found: Found) {
        let Found { groups, left_out } = found;
        if let Some(window) = self.duplicates.as_mut() {
            window.looking = false;
            // (A song that went with the group it was in: the list shows.)
            if window
                .chosen
                .is_some_and(|song| group_of(&groups, song).is_none())
                && window.groups.is_some()
            {
                window.chosen = None;
                window.from_top = true;
            }
            window.groups = Some(groups);
            window.left_out = left_out;
        }
    }

    /// A copy was taken out of the library: it is said, with a way to take it back.
    pub(super) fn copy_folded(&mut self, folded: Relinked) {
        let folded = Arc::new(folded);
        self.toast = Some(Toast {
            text: self.lang.copy_folded(&folded.title),
            warning: false,
            action: Some((
                self.s().undo.into(),
                ToastAction::UndoRelink(Arc::clone(&folded)),
            )),
            expires: None,
        });
        if let Some(window) = self.duplicates.as_mut() {
            window.folding = false;
            window.asking = None;
        }
        self.look_for_duplicates();
    }

    /// A copy could not be taken out (it is not what the window showed any more).
    pub(super) fn fold_failed(&mut self, error: &crate::library::LibraryError) {
        tracing::warn!("a copy could not be taken out of the library: {error}");
        self.warn_toast(self.s().dup_fold_failed);
        if let Some(window) = self.duplicates.as_mut() {
            window.folding = false;
            window.asking = None;
        }
        self.look_for_duplicates();
    }

    /// What a dump of the app's state tells of the window (`null`: not open).
    pub(super) fn duplicates_state(&self) -> serde_json::Value {
        let Some(window) = self.duplicates.as_ref() else {
            return serde_json::Value::Null;
        };
        let groups = window.groups.as_ref().map(|groups| {
            groups
                .iter()
                .map(|group| {
                    group
                        .songs
                        .iter()
                        .map(|(track, kin)| serde_json::json!([track.id, format!("{kin:?}")]))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        });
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
            "groups": groups,
            "left_out": window.left_out,
            "chosen": window.chosen,
            "asking": window.asking,
            "looking": window.looking,
            "shown": shown,
        })
    }

    /// The words for how a song is related to the first one of its group.
    fn kinship_words(&self, kin: Kinship) -> &'static str {
        let s = self.s();
        match kin {
            Kinship::First => s.dup_first,
            Kinship::Copy => s.dup_copy,
            Kinship::OtherFormat => s.dup_other_format,
            Kinship::OtherEdition => s.dup_other_edition,
        }
    }

    /// A group as it is told of in the list: how many songs, of which kinds.
    fn group_summary(&self, group: &Group) -> String {
        let count = |kin: Kinship| group.songs.iter().filter(|(_, k)| *k == kin).count();
        self.lang.duplicate_summary(
            group.songs.len(),
            count(Kinship::Copy),
            count(Kinship::OtherFormat),
            count(Kinship::OtherEdition),
        )
    }

    pub(super) fn duplicates_window(&mut self, ctx: &egui::Context) {
        if self.duplicates.is_none() {
            return;
        }
        // (What was found is looked for again once the library changed: after a
        // copy was taken out, a scan, a file that came or went.)
        let stale = self.duplicates.as_ref().is_some_and(|window| {
            !window.looking && !window.folding && window.found_at != Some(self.lib_generation)
        });
        if stale {
            self.look_for_duplicates();
        }
        let Some(mut window) = self.duplicates.take() else {
            return;
        };
        let s = self.s();
        let touch = self.phone_mode;
        let modal = self.modal(ctx, egui::Id::unique("oneum-duplicates"));
        let width = 560.0_f32.min(ctx.content_rect().width() - if touch { 32.0 } else { 56.0 });
        // (With the line that says that the list was cut, where it was.)
        let around =
            if touch { 150.0 } else { 170.0 } + if window.left_out > 0 { 36.0 } else { 0.0 };
        let room = if touch {
            let gap = super::dialogs::phone_dialog_gap(ctx);
            super::dialogs::phone_dialog_room(ctx, gap) - around
        } else {
            ctx.content_rect().height() - around - 100.0
        }
        .max(120.0);
        let row = if touch { 58.0 } else { 46.0 };
        let (mut close, mut back) = (false, false);
        let mut choose = None;
        let mut preview = None;
        let mut ask = None;
        let mut fold: Option<(TrackId, TrackId)> = None;
        let mut cancel_ask = false;
        let from_top = std::mem::take(&mut window.from_top);
        window.shown.clear();
        let dim = |ui: &egui::Ui| theme::dim(ui);
        let empty = Vec::new();
        let groups = window.groups.as_ref().unwrap_or(&empty);
        let chosen = window.chosen.and_then(|song| group_of(groups, song));
        let shown = modal.show(ctx, |ui| {
            ui.set_width(width);
            if touch {
                ui.spacing_mut().button_padding = egui::vec2(14.0, 13.0);
            }
            ui.label(
                RichText::new(s.dup_title)
                    .font(theme::semibold(if touch { 18.0 } else { 16.0 }))
                    .strong(),
            );
            ui.add_space(6.0);
            match (&window.groups, chosen) {
                (None, _) => {
                    ui.label(RichText::new(s.dup_looking).color(dim(ui)));
                    ui.add_space(8.0);
                }
                (Some(_), None) if groups.is_empty() => {
                    ui.label(RichText::new(s.dup_none).color(dim(ui)));
                    ui.add_space(8.0);
                }
                (Some(_), None) => {
                    ui.add(
                        egui::Label::new(RichText::new(s.dup_hint).small().color(dim(ui))).wrap(),
                    );
                    if window.left_out > 0 {
                        let cut = self.lang.duplicates_cut(groups.len(), window.left_out);
                        let line = egui::Label::new(RichText::new(cut).small()).wrap();
                        window.shown.push(("left-out".into(), ui.add(line).rect));
                    }
                    ui.add_space(6.0);
                    let mut area = egui::ScrollArea::vertical()
                        .id_salt("duplicate-groups")
                        .max_height(room)
                        .auto_shrink([false, true]);
                    if from_top {
                        area = area.vertical_scroll_offset(0.0);
                    }
                    area.show(ui, |ui| {
                        for (index, group) in groups.iter().enumerate() {
                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(ui.available_width(), row),
                                Sense::click(),
                            );
                            let name = format!("{} — {}", group.title, group.artist);
                            response.widget_info(|| {
                                egui::WidgetInfo::labeled(egui::Role::Button, true, &name)
                            });
                            if response.hovered() || response.has_focus() {
                                ui.painter().rect_filled(
                                    rect,
                                    6.0,
                                    ui.visuals().widgets.hovered.weak_bg_fill,
                                );
                            }
                            let mut inner = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(rect.shrink2(egui::vec2(8.0, 4.0)))
                                    .layout(egui::Layout::top_down(egui::Align::Min)),
                            );
                            inner.spacing_mut().item_spacing.y = 1.0;
                            inner.add(
                                egui::Label::new(RichText::new(&name).font(theme::semibold(14.0)))
                                    .truncate()
                                    .selectable(false),
                            );
                            inner.add(
                                egui::Label::new(
                                    RichText::new(self.group_summary(group))
                                        .small()
                                        .color(dim(ui)),
                                )
                                .truncate()
                                .selectable(false),
                            );
                            if response.clicked() {
                                choose = group.songs.first().map(|(track, _)| track.id);
                            }
                            window.shown.push((format!("group-{index}"), rect));
                        }
                    });
                }
                (Some(_), Some(group)) => {
                    let list = ui.button(format!("‹ {}", s.dup_back));
                    window.shown.push(("back".into(), list.rect));
                    back = list.clicked();
                    ui.add_space(6.0);
                    let mut area = egui::ScrollArea::vertical()
                        .id_salt("duplicate-songs")
                        .max_height(room)
                        .auto_shrink([false, true]);
                    if from_top {
                        area = area.vertical_scroll_offset(0.0);
                    }
                    area.show(ui, |ui| {
                        for (index, (track, kin)) in group.songs.iter().enumerate() {
                            ui.add_space(4.0);
                            super::widgets::card(ui, |ui| {
                                let why = RichText::new(self.kinship_words(*kin)).small().strong();
                                ui.label(if *kin == Kinship::First {
                                    why.color(theme::accent(ui.visuals().dark_mode))
                                } else {
                                    why
                                });
                                let title = RichText::new(&track.title)
                                    .font(theme::semibold(if touch { 16.0 } else { 14.0 }));
                                ui.add(egui::Label::new(title).wrap());
                                let artist = if track.artist.is_empty() {
                                    s.unknown_artist
                                } else {
                                    track.artist.as_str()
                                };
                                let by = if track.album.is_empty() {
                                    artist.to_string()
                                } else {
                                    format!("{artist} — {}", track.album)
                                };
                                ui.add(egui::Label::new(RichText::new(by).small()).wrap());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(track.path.display().to_string())
                                            .small()
                                            .color(dim(ui)),
                                    )
                                    .wrap(),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "{} · {}",
                                        format_time(track.duration_ms),
                                        quality(track)
                                    ))
                                    .small()
                                    .color(dim(ui)),
                                );
                                ui.add_space(4.0);
                                let keep = keeper(group, track.id);
                                if window.asking == Some(track.id) {
                                    if let Some(keep) = &keep {
                                        let album = if keep.album.is_empty() {
                                            keep.path.display().to_string()
                                        } else {
                                            keep.album.clone()
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(
                                                    self.lang.fold_question(&keep.title, &album),
                                                )
                                                .small(),
                                            )
                                            .wrap(),
                                        );
                                    }
                                    ui.horizontal_wrapped(|ui| {
                                        let yes = ui.add_enabled(
                                            !window.folding && keep.is_some(),
                                            egui::Button::new(
                                                RichText::new(s.dup_remove_confirm)
                                                    .color(ui.visuals().error_fg_color),
                                            ),
                                        );
                                        window.shown.push((format!("confirm-{index}"), yes.rect));
                                        if yes.clicked()
                                            && let Some(keep) = &keep
                                        {
                                            fold = Some((track.id, keep.id));
                                        }
                                        let no = ui.button(s.cancel);
                                        window.shown.push((format!("cancel-{index}"), no.rect));
                                        cancel_ask = no.clicked();
                                    });
                                } else {
                                    ui.horizontal_wrapped(|ui| {
                                        let listen = ui.button(s.relink_preview);
                                        window
                                            .shown
                                            .push((format!("preview-{index}"), listen.rect));
                                        if listen.clicked() {
                                            preview = Some(track.id);
                                        }
                                        let remove = ui.add_enabled(
                                            !window.folding,
                                            egui::Button::new(s.dup_remove),
                                        );
                                        window.shown.push((format!("remove-{index}"), remove.rect));
                                        if remove.clicked() {
                                            ask = Some(track.id);
                                        }
                                    });
                                }
                            });
                        }
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(RichText::new(s.dup_note).small().color(dim(ui)))
                                .wrap(),
                        );
                    });
                }
            }
            ui.add_space(8.0);
            let line = ui.spacing().interact_size.y + if touch { 14.0 } else { 4.0 };
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), line),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    let done = ui.button(s.close);
                    window.shown.push(("close".into(), done.rect));
                    close = done.clicked();
                },
            );
        });
        if shown.should_close() {
            close = true;
        }
        if back {
            window.chosen = None;
            window.asking = None;
            window.from_top = true;
        }
        if let Some(song) = choose {
            window.chosen = Some(song);
            window.asking = None;
            window.from_top = true;
        }
        if let Some(song) = ask {
            window.asking = Some(song);
        }
        if cancel_ask {
            window.asking = None;
        }
        if fold.is_some() {
            window.folding = true;
        }
        if !close {
            self.duplicates = Some(window);
        }
        if let Some(id) = preview {
            // (As a double-click on the song would: it plays now.)
            self.apply(Action::PlayTracks(vec![id], 0));
        }
        if let Some((gone, keep)) = fold {
            self.edit(move |library| {
                Some(AppEvent::Folded(
                    library.fold_copy(gone, keep).map(Box::new),
                ))
            });
        }
    }

    /// Script commands of the window, as its buttons do them (for verification):
    /// `choose <n>` opens the n-th group, `remove <n>` asks to take out its n-th song,
    /// `confirm` takes it out, `back` goes back to the list.
    pub(super) fn duplicates_script(&mut self, command: &str) {
        let Some(window) = self.duplicates.as_mut() else {
            return;
        };
        let groups = window.groups.clone().unwrap_or_default();
        let chosen = window
            .chosen
            .and_then(|song| group_of(&groups, song))
            .cloned();
        let mut words = command.split_whitespace();
        match (
            words.next(),
            words.next().and_then(|n| n.parse::<usize>().ok()),
        ) {
            (Some("choose"), Some(n)) => {
                window.chosen = groups
                    .get(n)
                    .and_then(|group| group.songs.first())
                    .map(|(track, _)| track.id);
                window.asking = None;
            }
            (Some("remove"), Some(n)) => {
                window.asking = chosen
                    .as_ref()
                    .and_then(|group| group.songs.get(n))
                    .map(|(track, _)| track.id);
            }
            (Some("confirm"), _) => {
                let pair = window.asking.and_then(|gone| {
                    let keep = keeper(chosen.as_ref()?, gone)?;
                    Some((gone, keep.id))
                });
                if let Some((gone, keep)) = pair {
                    window.folding = true;
                    self.edit(move |library| {
                        Some(AppEvent::Folded(
                            library.fold_copy(gone, keep).map(Box::new),
                        ))
                    });
                }
            }
            (Some("back"), _) => {
                window.chosen = None;
                window.asking = None;
            }
            _ => {}
        }
    }
}
