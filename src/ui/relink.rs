//! The window in which a song whose file is gone is linked to a file by hand
//! (`library::relink`): the songs that are missing, and for the one that is chosen
//! the files of the library it may have gone to, each with where it lies, its album,
//! its length and what it is made of, to be listened to and to be linked. The same
//! window on a desk and on a phone.
use super::{Action, AppEvent, OneumApp, Toast, ToastAction, theme};
use crate::i18n::format_time;
use crate::library::relink::{Candidate, Likeness, Relinked};
use crate::model::{Track, TrackId};
use eframe::egui::{self, RichText, Sense};
use std::sync::Arc;

/// The window while it is open.
pub(super) struct RelinkWindow {
    /// The song whose candidates show; `None`: the list of the missing songs.
    chosen: Option<TrackId>,
    /// The candidates of `chosen`, once they were found.
    candidates: Option<Vec<Candidate>>,
    /// A link was asked for and has not come back yet: no other is asked for
    /// meanwhile (a second press would ask for a song that is gone by then).
    linking: bool,
    /// What shows is shown from its top in the first frame after it changed.
    from_top: bool,
    /// Where what can be pressed was drawn last, by a name (for verification).
    shown: Vec<(String, egui::Rect)>,
}

/// A file as it is told of here: what it is made of ("FLAC · 24 bit · 96 kHz").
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

/// The folder a file lies in and its name, as they are shown.
fn place(track: &Track) -> String {
    track.path.display().to_string()
}

impl OneumApp {
    /// The songs whose file is gone (see `Library::missing_tracks`), as of the
    /// library that shows.
    pub(super) fn missing_songs(&mut self) -> &[Arc<Track>] {
        if self.missing.0 != Some(self.lib_generation) {
            self.missing = (
                Some(self.lib_generation),
                self.core.library.missing_tracks(),
            );
        }
        &self.missing.1
    }

    /// How many songs are missing (as of the library that shows), without listing
    /// them.
    pub(super) fn missing_count(&mut self) -> usize {
        if self.missing_count.0 != Some(self.lib_generation) {
            self.missing_count = (Some(self.lib_generation), self.core.library.missing_count());
        }
        self.missing_count.1
    }

    /// Whether a song is one of the missing songs: not a song of a folder that is
    /// away, which comes back with its folder.
    pub(super) fn is_missing_song(&self, id: TrackId) -> bool {
        self.core.library.is_missing_song(id)
    }

    /// Opens the window: on the list of the missing songs, or on one of them.
    pub(super) fn open_relink(&mut self, song: Option<TrackId>) {
        self.relink = Some(RelinkWindow {
            chosen: None,
            candidates: None,
            linking: false,
            from_top: true,
            shown: Vec::new(),
        });
        if let Some(song) = song {
            self.relink_choose(song);
        }
    }

    /// Whether the window is open.
    pub(super) fn relink_open(&self) -> bool {
        self.relink.is_some()
    }

    /// Shows the candidates of a missing song: they are looked for off the UI
    /// thread (the database is asked, and a few files are read).
    fn relink_choose(&mut self, song: TrackId) {
        let Some(window) = self.relink.as_mut() else {
            return;
        };
        window.chosen = Some(song);
        window.candidates = None;
        window.from_top = true;
        self.edit(move |library| {
            Some(AppEvent::RelinkCandidates(
                song,
                library.relink_candidates(song),
            ))
        });
    }

    /// The candidates of a song were found.
    pub(super) fn relink_found(&mut self, song: TrackId, found: Vec<Candidate>) {
        if let Some(window) = self.relink.as_mut()
            && window.chosen == Some(song)
        {
            window.candidates = Some(found);
        }
    }

    /// A link was made: it is said, with a way to take it back. The link is kept
    /// too, so that the window can take it back when the notice is gone (another
    /// notice takes its place, or it is put away).
    pub(super) fn relinked(&mut self, linked: Relinked) {
        let linked = Arc::new(linked);
        let text = self.lang.relinked(&linked.title);
        self.toast = Some(Toast {
            text,
            warning: false,
            action: Some((
                self.s().undo.into(),
                ToastAction::UndoRelink(Arc::clone(&linked)),
            )),
            expires: None,
        });
        self.last_relink = Some(linked);
        if let Some(window) = self.relink.as_mut() {
            window.chosen = None;
            window.candidates = None;
            window.linking = false;
            window.from_top = true;
        }
    }

    /// A link could not be made (the song or the file is not what it was when the
    /// window listed it): that is said, and the window shows what there is now.
    pub(super) fn relink_failed(&mut self, error: &crate::library::LibraryError) {
        tracing::warn!("a missing song could not be linked: {error}");
        self.warn_toast(self.s().relink_failed);
        if let Some(window) = self.relink.as_mut() {
            window.chosen = None;
            window.candidates = None;
            window.linking = false;
            window.from_top = true;
        }
    }

    /// Takes a link back: the button of [`Self::relinked`]'s notice, and of the
    /// window.
    pub(super) fn undo_relink(&mut self, linked: Arc<Relinked>) {
        self.undoing_relink = Some(Arc::clone(&linked));
        self.edit(move |library| {
            let done = library.unlink(&linked);
            Some(AppEvent::RelinkUndone(linked, done))
        });
    }

    /// A link was taken back, or there was none to take back any more (it was
    /// taken back already, the file left the library, it cannot be: see
    /// `Library::unlink`). Where it could not be for a reason that may pass (the
    /// database was busy), it is still there to be taken back: the notice says so and
    /// offers it again, and so does the window. Only the link it was for is let go:
    /// one made since stays the one the window can take back.
    pub(super) fn relink_undone(
        &mut self,
        linked: Arc<Relinked>,
        done: Result<(), crate::library::LibraryError>,
    ) {
        let last = self
            .last_relink
            .as_ref()
            .is_some_and(|last| Arc::ptr_eq(last, &linked));
        if self
            .undoing_relink
            .as_ref()
            .is_some_and(|undoing| Arc::ptr_eq(undoing, &linked))
        {
            self.undoing_relink = None;
        }
        match done {
            Ok(()) => {
                if last {
                    self.last_relink = None;
                }
                self.info_toast(if linked.is_copy() {
                    self.s().dup_back_in
                } else {
                    self.s().relink_undone
                });
            }
            Err(crate::library::LibraryError::NotFound) => {
                if last {
                    self.last_relink = None;
                }
                self.warn_toast(if linked.is_copy() {
                    self.s().dup_undo_failed
                } else {
                    self.s().relink_undo_failed
                });
            }
            Err(error) => {
                tracing::warn!("a link could not be taken back: {error}");
                self.toast = Some(Toast {
                    text: self.s().relink_undo_again.into(),
                    warning: true,
                    action: Some((
                        self.s().notice_retry.into(),
                        ToastAction::UndoRelink(linked),
                    )),
                    expires: None,
                });
            }
        }
    }

    /// What a dump of the app's state tells of the window (`null`: not open).
    pub(super) fn relink_state(&self) -> serde_json::Value {
        let Some(window) = self.relink.as_ref() else {
            return serde_json::Value::Null;
        };
        // (As the window listed them in its last frame.)
        let missing: Vec<TrackId> = self.missing.1.iter().map(|t| t.id).collect();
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
        let candidates = window.candidates.as_ref().map(|found| {
            found
                .iter()
                .map(|c| serde_json::json!([c.track.id, format!("{:?}", c.likeness)]))
                .collect::<Vec<_>>()
        });
        serde_json::json!({
            "missing": missing,
            "last": self.last_relink.as_ref().map(|linked| linked.gone),
            "chosen": window.chosen,
            "candidates": candidates,
            "shown": shown,
        })
    }

    /// The words for why a file is offered.
    fn likeness_words(&self, likeness: Likeness) -> &'static str {
        let s = self.s();
        match likeness {
            Likeness::SameSound => s.relink_same_sound,
            Likeness::SameFile => s.relink_same_file,
            Likeness::SameShape => s.relink_same_shape,
            Likeness::SameTitle => s.relink_same_title,
        }
    }

    pub(super) fn relink_window(&mut self, ctx: &egui::Context) {
        if self.relink.is_none() {
            return;
        }
        let missing: Vec<Arc<Track>> = self.missing_songs().to_vec();
        let Some(mut window) = self.relink.take() else {
            return;
        };
        let s = self.s();
        let touch = self.phone_mode;
        // (A song that is no longer missing has no candidates to show: linked from
        // another place, or its file came back.)
        if window
            .chosen
            .is_some_and(|id| !missing.iter().any(|t| t.id == id))
        {
            window.chosen = None;
            window.candidates = None;
        }
        let modal = self.modal(ctx, egui::Id::unique("oneum-relink"));
        let width = 540.0_f32.min(ctx.content_rect().width() - if touch { 32.0 } else { 56.0 });
        let around = if touch { 150.0 } else { 170.0 };
        let room = if touch {
            let gap = super::dialogs::phone_dialog_gap(ctx);
            super::dialogs::phone_dialog_room(ctx, gap) - around
        } else {
            ctx.content_rect().height() - around - 100.0
        }
        .max(120.0);
        let row = if touch { 58.0 } else { 46.0 };
        let (mut close, mut back) = (false, false);
        let last = self.last_relink.clone();
        let mut undo = false;
        let mut choose = None;
        let mut preview = None;
        let mut link = None;
        let from_top = std::mem::take(&mut window.from_top);
        window.shown.clear();
        let dim = |ui: &egui::Ui| theme::dim(ui);
        // A song, as it is told of: its title, who it is by and on what, where its
        // file lies (or lay), how long it is and what it is made of.
        let song = |ui: &mut egui::Ui, track: &Track, strong: bool| {
            let title =
                RichText::new(&track.title).font(theme::semibold(if touch { 16.0 } else { 14.0 }));
            ui.add(egui::Label::new(if strong { title.strong() } else { title }).wrap());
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
            ui.add(egui::Label::new(RichText::new(place(track)).small().color(dim(ui))).wrap());
            ui.label(
                RichText::new(format!(
                    "{} · {}",
                    format_time(track.duration_ms),
                    quality(track)
                ))
                .small()
                .color(dim(ui)),
            );
        };
        let shown = modal.show(ctx, |ui| {
            ui.set_width(width);
            // (On a phone every button is as high as a finger needs: 44 points.)
            if touch {
                ui.spacing_mut().button_padding = egui::vec2(14.0, 13.0);
            }
            ui.label(
                RichText::new(s.relink_title)
                    .font(theme::semibold(if touch { 18.0 } else { 16.0 }))
                    .strong(),
            );
            ui.add_space(6.0);
            let chosen = window
                .chosen
                .and_then(|id| missing.iter().find(|t| t.id == id).cloned());
            // The link made last, and the way to take it back: here for as long as
            // the app runs, whatever became of the notice that said it.
            // (Not while a link is being made: the link that comes of it is the last
            // one then; nor while one is being taken back.)
            let linking = window.linking || self.undoing_relink.is_some();
            let last_link =
                |ui: &mut egui::Ui, shown: &mut Vec<(String, egui::Rect)>, undo: &mut bool| {
                    let Some(linked) = &last else {
                        return;
                    };
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(self.lang.relink_last(&linked.title)).small());
                        let take_back = ui.add_enabled(!linking, egui::Button::new(s.undo));
                        shown.push(("undo".into(), take_back.rect));
                        *undo = take_back.clicked();
                    });
                };
            match chosen {
                None if missing.is_empty() => {
                    ui.label(RichText::new(s.relink_none).color(dim(ui)));
                    last_link(ui, &mut window.shown, &mut undo);
                    ui.add_space(8.0);
                }
                None => {
                    ui.add(
                        egui::Label::new(RichText::new(s.relink_hint).small().color(dim(ui)))
                            .wrap(),
                    );
                    ui.add_space(6.0);
                    let mut area = egui::ScrollArea::vertical()
                        .id_salt("relink-missing")
                        .max_height(room)
                        .auto_shrink([false, true]);
                    if from_top {
                        area = area.vertical_scroll_offset(0.0);
                    }
                    area.show(ui, |ui| {
                        for track in &missing {
                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(ui.available_width(), row),
                                Sense::click(),
                            );
                            let name = format!("{} — {}", track.title, track.artist);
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
                                egui::Label::new(
                                    RichText::new(&track.title).font(theme::semibold(14.0)),
                                )
                                .truncate()
                                .selectable(false),
                            );
                            let artist = if track.artist.is_empty() {
                                s.unknown_artist
                            } else {
                                track.artist.as_str()
                            };
                            inner.add(
                                egui::Label::new(
                                    RichText::new(format!("{artist} — {}", track.album))
                                        .small()
                                        .color(dim(ui)),
                                )
                                .truncate()
                                .selectable(false),
                            );
                            if response.clicked() {
                                choose = Some(track.id);
                            }
                            window.shown.push((format!("song-{}", track.id), rect));
                        }
                    });
                    ui.add_space(6.0);
                    ui.add(
                        egui::Label::new(RichText::new(s.relink_note).small().color(dim(ui)))
                            .wrap(),
                    );
                    last_link(ui, &mut window.shown, &mut undo);
                }
                Some(track) => {
                    let list = ui.button(format!("‹ {}", s.relink_back));
                    window.shown.push(("back".into(), list.rect));
                    back = list.clicked();
                    ui.add_space(6.0);
                    let mut area = egui::ScrollArea::vertical()
                        .id_salt("relink-candidates")
                        .max_height(room)
                        .auto_shrink([false, true]);
                    if from_top {
                        area = area.vertical_scroll_offset(0.0);
                    }
                    area.show(ui, |ui| {
                        ui.label(
                            RichText::new(s.relink_missing_song)
                                .small()
                                .strong()
                                .color(dim(ui)),
                        );
                        song(ui, &track, true);
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(s.relink_candidates)
                                .small()
                                .strong()
                                .color(dim(ui)),
                        );
                        match &window.candidates {
                            None => {
                                ui.label(RichText::new(s.relink_searching).color(dim(ui)));
                            }
                            Some(found) if found.is_empty() => {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(s.relink_no_candidates).color(dim(ui)),
                                    )
                                    .wrap(),
                                );
                            }
                            Some(found) => {
                                for (index, candidate) in found.iter().enumerate() {
                                    ui.add_space(4.0);
                                    super::widgets::card(ui, |ui| {
                                        let sure = candidate.likeness == Likeness::SameSound;
                                        let why =
                                            RichText::new(self.likeness_words(candidate.likeness))
                                                .small()
                                                .strong();
                                        ui.label(if sure {
                                            why.color(theme::accent(ui.visuals().dark_mode))
                                        } else {
                                            why
                                        });
                                        song(ui, &candidate.track, false);
                                        ui.add_space(4.0);
                                        ui.horizontal_wrapped(|ui| {
                                            let listen = ui.button(s.relink_preview);
                                            window
                                                .shown
                                                .push((format!("preview-{index}"), listen.rect));
                                            if listen.clicked() {
                                                preview = Some(candidate.track.id);
                                            }
                                            let take = ui.add_enabled(
                                                !window.linking,
                                                egui::Button::new(s.relink_link),
                                            );
                                            window.shown.push((format!("link-{index}"), take.rect));
                                            if take.clicked() {
                                                link = Some((track.id, candidate.track.id));
                                            }
                                        });
                                    });
                                }
                            }
                        }
                    });
                }
            }
            ui.add_space(8.0);
            // (A row of its own height: a layout that takes what is left of the
            // window would keep the window as tall as it ever was.)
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
            window.candidates = None;
            window.from_top = true;
        }
        if link.is_some() {
            window.linking = true;
        }
        if !close {
            self.relink = Some(window);
        }
        if undo && let Some(linked) = last {
            self.undo_relink(linked);
        }
        if let Some(song) = choose {
            self.relink_choose(song);
        }
        if let Some(id) = preview {
            // (As a double-click on the song would: it plays now, at the volume that
            // is set.)
            self.apply(Action::PlayTracks(vec![id], 0));
        }
        if let Some((gone, to)) = link {
            self.edit(move |library| {
                Some(AppEvent::Relinked(
                    library.link_missing(gone, to).map(Box::new),
                ))
            });
        }
    }
}
